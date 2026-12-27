use crate::{
    diag::{Code, Diagnostic},
    edit::TextEdit,
    span::Span,
    syntax::{
        ast::{
            Arm, BinaryOp, DurationUnit, Expr, ExprKind, Ident, Item, Lit, MetaField, Path,
            Segment, SegmentKind, UnaryOp,
        },
        parser::Parser,
        token::{Token, TokenKind},
    },
    temporal::Temporal,
};
use rust_decimal::Decimal;
use std::{mem, ops::Range, str::CharIndices};

/// The deepest nesting the parser reads, past which an expression or a query
/// becomes an `Error`, so deep text cannot overflow the stack of the thread
/// parsing it.
pub(super) const MAX_DEPTH: u32 = 128;

/// The most levels that the operators of an expression nest to the left, past
/// which the tree leaves the rest of them out.
///
/// A chain such as `a + b + c` nests one level per operator. The parser reads it
/// in a loop, so [`MAX_DEPTH`] does not count those levels, but every walk of the
/// tree recurses through them. A query runs on a thread with 2 MiB of stack, and
/// a walk that overflows its stack ends the process.
///
/// A release build takes more stack per level than a debug build does. It plans a
/// chain at this limit, inside joins nested to [`MAX_DEPTH`], in about 1.8 MiB, so
/// a higher limit can end the process there while the tests still pass.
const MAX_OPERATORS: u32 = 1000;

/// The binding power of prefix `!`, looser than the comparisons and tighter
/// than `&&`, so `!a == b` negates the comparison.
const NOT: u8 = 4;

/// The binding power of prefix `-`, tighter than every infix operator, so
/// `-a * b` negates only `a`.
const NEG: u8 = 12;

impl Parser<'_> {
    /// Reads one expression.
    pub(super) fn expr(&mut self) -> Expr {
        self.expr_at(0)
    }

    /// Reads an expression whose infix operators bind at `min` or tighter.
    fn expr_at(&mut self, min: u8) -> Expr {
        if self.depth >= MAX_DEPTH {
            let token = self.peek();
            self.error(token.span, "this expression nests too deeply");
            return error_at(token.span.start);
        }

        self.depth += 1;
        let expr = self.operand(|parser| parser.climb(min));
        self.depth -= 1;
        expr
    }

    /// Reads with `read` an operand that stands beside what the expression around
    /// it has read so far.
    ///
    /// The operand nests under none of the `operators` read before it, so it counts
    /// its own from none. An operator that follows nests over both, so the count
    /// goes on from the higher of the two.
    fn operand(&mut self, read: impl FnOnce(&mut Self) -> Expr) -> Expr {
        let before = mem::take(&mut self.operators);
        let expr = read(self);
        self.operators = self.operators.max(before);
        expr
    }

    /// Reads infix operators from the loosest that binds at `min` up, so each
    /// operand holds only tighter ones.
    ///
    /// Comparisons, `in`, and `~=` do not chain. A second one at the same level
    /// gets a diagnostic, and the two then group left to right. A `=` read as
    /// `==` gets one too, whose fix writes the `==`.
    ///
    /// A query after `in` is the whole right side, since no other operator takes
    /// a query as an operand. An operator that binds tighter than `in` and
    /// follows the query gets a diagnostic, where it would join the right side
    /// of any other test.
    ///
    /// Past [`MAX_OPERATORS`] an operator and its right side stay out of the tree.
    /// They are still read, so the read ends where the expression does.
    fn climb(&mut self, min: u8) -> Expr {
        let mut left = self.prefix(min);
        let mut last = None;

        while let Some(op) = self.infix() {
            let power = power(op);
            if power < min {
                break;
            }
            let token = self.bump();
            if !self.nests(token, 1) {
                self.leave_out(|parser| parser.right_side(op));
                continue;
            }
            if token.kind == TokenKind::Eq {
                self.diagnose(misplaced_assignment(token.span));
            }
            if !chains(op) && last == Some(power) {
                let message = format!(
                    "`{}` does not chain, so group the two with parentheses",
                    self.text(token)
                );
                self.error(token.span, message);
            }
            if tests_query(&left) && last < Some(power) {
                let message = format!(
                    "a query after `in` stands alone, so `{}` cannot follow it",
                    self.text(token)
                );
                self.error(token.span, message);
            }

            left = binary(op, left, self.right_side(op));
            last = Some(power);
        }
        left
    }

    /// Counts the `levels` that the operator at `token` nests over what stands left
    /// of it, and returns whether they stay within [`MAX_OPERATORS`].
    ///
    /// The first operator past the limit gets a diagnostic, and the ones after it
    /// none, so a chain gets one however long it is.
    fn nests(&mut self, token: Token, levels: u32) -> bool {
        let was_within = self.operators <= MAX_OPERATORS;
        self.operators += levels;

        let is_within = self.operators <= MAX_OPERATORS;
        if was_within && !is_within {
            self.error(token.span, "this expression chains too many operators");
        }
        is_within
    }

    /// Reads past a part of the text that the tree leaves out, without the
    /// diagnostics it gives.
    fn leave_out(&mut self, read: impl FnOnce(&mut Self) -> Expr) {
        let reported = self.diagnostics.len();
        read(self);
        self.diagnostics.truncate(reported);
    }

    /// Reads the right side of `op`.
    fn right_side(&mut self, op: BinaryOp) -> Expr {
        if op == BinaryOp::In && self.opens_query() {
            return self.query_operand();
        }

        // `??` groups to the right, so its right side may hold another `??`.
        let min = if op == BinaryOp::Coalesce {
            power(op)
        } else {
            power(op) + 1
        };
        self.expr_at(min)
    }

    /// Reads the query in parentheses that is the right side of an `in`.
    fn query_operand(&mut self) -> Expr {
        let open = self.peek().span;
        let query = self.nested_query();
        Expr {
            kind: ExprKind::Query(Box::new(query)),
            span: open.to(self.last()),
        }
    }

    /// The infix operator at the next token, with the word `in` read as one,
    /// and a `=` read as `==` where only a comparison can stand.
    fn infix(&self) -> Option<BinaryOp> {
        let token = self.peek();
        Some(match token.kind {
            TokenKind::Coalesce => BinaryOp::Coalesce,
            TokenKind::OrOr => BinaryOp::Or,
            TokenKind::AndAnd => BinaryOp::And,
            TokenKind::EqEq => BinaryOp::Eq,
            TokenKind::NotEq => BinaryOp::NotEq,
            TokenKind::Lt => BinaryOp::Lt,
            TokenKind::LtEq => BinaryOp::LtEq,
            TokenKind::Gt => BinaryOp::Gt,
            TokenKind::GtEq => BinaryOp::GtEq,
            TokenKind::Ident if self.text(token) == "in" => BinaryOp::In,
            TokenKind::Match => BinaryOp::Match,
            TokenKind::Concat => BinaryOp::Concat,
            TokenKind::Plus => BinaryOp::Add,
            TokenKind::Minus => BinaryOp::Sub,
            TokenKind::Star => BinaryOp::Mul,
            TokenKind::Slash => BinaryOp::Div,
            TokenKind::Eq if self.compare_eq => BinaryOp::Eq,
            _ => return None,
        })
    }

    /// Reads a prefix `!` or `-` and its operand, or else an application.
    ///
    /// `!` binds looser than the comparisons. Where only a tighter operand
    /// fits, as in `a == !b`, it gets a diagnostic and negates that operand.
    ///
    /// A `-` that starts a range is the sign of its low end, since a range has
    /// no negation.
    fn prefix(&mut self, min: u8) -> Expr {
        let op = match self.peek().kind {
            TokenKind::Bang => UnaryOp::Not,
            TokenKind::Minus if self.starts_range() => return self.range(),
            TokenKind::Minus => UnaryOp::Neg,
            _ => return self.application(),
        };
        let token = self.bump();
        let power = match op {
            UnaryOp::Neg => NEG,
            UnaryOp::Not if min > NOT => {
                self.error(
                    token.span,
                    "`!` binds looser than comparisons, so it needs parentheses here",
                );
                min
            },
            UnaryOp::Not => NOT,
        };

        let operand = self.expr_at(power);
        unary(op, token, operand)
    }

    /// Reads a primary, and the call that applies it when it is a plain path
    /// followed by an argument.
    fn application(&mut self) -> Expr {
        let head = self.primary();
        match head.kind {
            ExprKind::Path(func) if is_plain(&func) && self.starts_argument() => {
                let args = self.arguments();
                let end = args.last().map_or(func.span, |arg| arg.span);
                Expr {
                    span: head.span.to(end),
                    kind: ExprKind::Call { func, args },
                }
            },
            kind => Expr {
                kind,
                span: head.span,
            },
        }
    }

    /// Reads the arguments of a call, each a primary, while the next token can
    /// start one.
    fn arguments(&mut self) -> Vec<Expr> {
        let mut args = Vec::new();
        while self.starts_argument() {
            args.push(self.primary());
        }
        args
    }

    /// Whether the next token can start an argument.
    ///
    /// The word `in` cannot, so `x in xs` stays a membership test. Nor can a
    /// `[` that touches the token before it, which keeps `x[0]` an index while
    /// `tag "Drop" [8, 24]` passes a list. Nor can a `(` that opens a query, so
    /// `group rep (aggregate {...})` groups by `rep` and runs the query.
    fn starts_argument(&self) -> bool {
        let token = self.peek();
        match token.kind {
            TokenKind::Ident => self.text(token) != "in",
            TokenKind::LBracket => !self.touching(),
            TokenKind::LParen => !self.opens_query(),
            TokenKind::Quoted
            | TokenKind::Meta
            | TokenKind::Int
            | TokenKind::Float
            | TokenKind::Decimal
            | TokenKind::Duration
            | TokenKind::Date
            | TokenKind::Str
            | TokenKind::FStr
            | TokenKind::StarStar
            | TokenKind::Dollar
            | TokenKind::DotDot
            | TokenKind::LBrace => true,
            _ => false,
        }
    }

    /// Whether the next token can start an expression.
    pub(super) fn starts_expr(&self) -> bool {
        matches!(
            self.peek().kind,
            TokenKind::Ident
                | TokenKind::Quoted
                | TokenKind::Meta
                | TokenKind::Int
                | TokenKind::Float
                | TokenKind::Decimal
                | TokenKind::Duration
                | TokenKind::Date
                | TokenKind::Str
                | TokenKind::FStr
                | TokenKind::StarStar
                | TokenKind::Dollar
                | TokenKind::DotDot
                | TokenKind::LParen
                | TokenKind::LBracket
                | TokenKind::LBrace
                | TokenKind::Bang
                | TokenKind::Minus
                | TokenKind::Error
        )
    }

    /// Reads a literal, a range, a path, a lambda, a `case`, or a bracketed
    /// expression.
    pub(super) fn primary(&mut self) -> Expr {
        let token = self.peek();
        match token.kind {
            TokenKind::Ident => match self.text(token) {
                "true" => self.literal(Lit::Bool(true)),
                "false" => self.literal(Lit::Bool(false)),
                "null" => self.literal(Lit::Null),
                "case" if self.opens_arms() => self.case(),
                _ if self.nth(1).kind == TokenKind::Arrow => self.lambda(),
                _ => self.path(),
            },
            TokenKind::Quoted
            | TokenKind::Meta
            | TokenKind::StarStar
            | TokenKind::Dollar
            | TokenKind::DotDot => self.path(),
            TokenKind::Int
            | TokenKind::Float
            | TokenKind::Decimal
            | TokenKind::Duration
            | TokenKind::Date => {
                if self.starts_range() {
                    self.range()
                } else {
                    self.scalar()
                }
            },
            TokenKind::Str => self.string(),
            TokenKind::FStr => self.fstring(),
            TokenKind::LParen if self.opens_query() => self.misplaced_query(),
            TokenKind::LParen => self.paren(),
            TokenKind::LBracket => self.list(),
            TokenKind::LBrace => self.record(),
            TokenKind::Error => {
                self.bump();
                self.error(token.span, unreadable(self.text(token)));
                Expr {
                    kind: ExprKind::Error,
                    span: token.span,
                }
            },
            _ => {
                self.error(token.span, "expected an expression");
                error_at(token.span.start)
            },
        }
    }

    /// Reads a `(` that opens a query anywhere in an expression but after `in`,
    /// as an `Error` node that reaches its `)`.
    ///
    /// A step word after `(` always opens a query, so a field that carries a
    /// step's name needs backticks there.
    fn misplaced_query(&mut self) -> Expr {
        let open = self.bump();
        self.diagnose(
            Diagnostic::new(
                Code::Syntax,
                open.span,
                "a `(` before a step word opens a query, which stands in an expression only after \
                 `in`",
            )
            .with_fix("quote the name in backticks", None),
        );

        self.quiet += 1;
        self.skip_to(TokenKind::RParen);
        self.quiet -= 1;
        Expr {
            kind: ExprKind::Error,
            span: open.span.to(self.last()),
        }
    }

    fn literal(&mut self, lit: Lit) -> Expr {
        let token = self.bump();
        Expr {
            kind: ExprKind::Lit(lit),
            span: token.span,
        }
    }

    /// Whether the next tokens are the two ends of a range around its `..`.
    fn starts_range(&self) -> bool {
        self.bound_len(0).is_some_and(|low| {
            self.nth(low).kind == TokenKind::DotDot && self.bound_len(low + 1).is_some()
        })
    }

    /// The number of tokens in the end of a range that starts `at` tokens
    /// ahead, or `None` when none starts there.
    fn bound_len(&self, at: usize) -> Option<usize> {
        let sign = usize::from(self.nth(at).kind == TokenKind::Minus);
        is_bound(self.nth(at + sign).kind).then_some(sign + 1)
    }

    /// Reads the range that [`Self::starts_range`] found.
    fn range(&mut self) -> Expr {
        let low = self.bound();
        self.bump();
        let high = self.bound();
        Expr {
            span: low.span.to(high.span),
            kind: ExprKind::Range {
                low: Box::new(low),
                high: Box::new(high),
            },
        }
    }

    /// Reads one end of a range, a number, a date or a duration with the `-`
    /// before it when it has one.
    fn bound(&mut self) -> Expr {
        if !self.at(TokenKind::Minus) {
            return self.scalar();
        }
        let sign = self.bump();
        let literal = self.scalar();
        unary(UnaryOp::Neg, sign, literal)
    }

    /// Reads a number, a date, or a duration into its value.
    ///
    /// A value that does not fit, or a date that names no real day or time,
    /// becomes an `Error` node with a diagnostic. A decimal written with a `d`
    /// keeps its node beside its diagnostic.
    fn scalar(&mut self) -> Expr {
        let token = self.bump();
        let text = self.text(token);
        let read = match token.kind {
            TokenKind::Int => int(text)
                .map(Lit::Int)
                .ok_or("this number does not fit in 64 bits"),
            TokenKind::Float => text
                .strip_suffix('f')
                .unwrap_or(text)
                .replace('_', "")
                .parse::<f64>()
                .ok()
                .map(|value| Lit::Float {
                    value,
                    text: text.to_string(),
                })
                .ok_or("this number cannot be read"),
            TokenKind::Decimal => decimal(text)
                .map(Lit::Decimal)
                .ok_or("this decimal does not fit in 28 digits"),
            TokenKind::Date => Temporal::parse(&text[1..])
                .map(|value| Lit::Date {
                    value,
                    text: text.to_string(),
                })
                .ok_or("this is not a real date, time, or timestamp"),
            TokenKind::Duration => duration(text).ok_or("this duration does not fit in 64 bits"),
            _ => Err("expected a literal"),
        };

        match read {
            Ok(lit) => {
                if token.kind == TokenKind::Decimal && text.ends_with('d') {
                    self.diagnose(decimal_suffix(token.span));
                }
                Expr {
                    kind: ExprKind::Lit(lit),
                    span: token.span,
                }
            },
            Err(message) => {
                self.error(token.span, message);
                Expr {
                    kind: ExprKind::Error,
                    span: token.span,
                }
            },
        }
    }

    /// Reads a string and its escapes.
    ///
    /// An unknown escape makes the string an `Error` node, with a diagnostic on
    /// the escape.
    pub(super) fn string(&mut self) -> Expr {
        let token = self.bump();
        let quoted = token.span.range();
        let value = self.unescaped(quoted.start + 1..quoted.end - 1, false);
        Expr {
            kind: value.map_or(ExprKind::Error, |value| ExprKind::Lit(Lit::Str(value))),
            span: token.span,
        }
    }

    /// The text at `range` with its escapes read, or `None` with a diagnostic
    /// on the first one that does not read.
    ///
    /// `braced` says that the text is an f-string's, where a brace is written
    /// twice.
    pub(super) fn unescaped(&mut self, range: Range<usize>, braced: bool) -> Option<String> {
        let body = &self.text[range.clone()];
        let bad = match unescape(body, braced) {
            Ok(value) => return Some(value),
            Err(bad) => bad,
        };

        let message = match &body[bad.clone()] {
            "\\u" => {
                "a `\\u{...}` escape takes one to six hex digits that name a character".to_string()
            },
            "}" => "a `}` in an f-string is written `}}`".to_string(),
            escape => format!("`{escape}` is not an escape"),
        };
        self.error(
            Span::new(range.start + bad.start, range.start + bad.end),
            message,
        );
        None
    }

    /// Reads a path, its first segment and then each `.`, `..`, or `[` that
    /// touches the token before it.
    ///
    /// A `..` misspells the descent `**`, and the path reads on past it with a
    /// diagnostic. A segment that cannot be read makes the whole path an `Error`
    /// node, since the path without it would name another field.
    pub(super) fn path(&mut self) -> Expr {
        let start = self.peek().span;
        let mut segments = Vec::new();
        let first = if self.at(TokenKind::DotDot) {
            self.dotted_descent(true)
                .map(|descent| segments.extend(descent))
        } else {
            self.segment(true).map(|segment| segments.push(segment))
        };
        let mut readable = first.is_some();

        while self.touching() {
            let read = match self.peek().kind {
                TokenKind::Dot => {
                    self.bump();
                    self.segment(false).map(|segment| segments.push(segment))
                },
                TokenKind::DotDot => self
                    .dotted_descent(false)
                    .map(|descent| segments.extend(descent)),
                TokenKind::LBracket => self.index_segment().map(|segment| segments.push(segment)),
                _ => break,
            };
            readable &= read.is_some();
        }

        let span = start.to(self.last());
        if !readable {
            return Expr {
                kind: ExprKind::Error,
                span,
            };
        }
        Expr {
            kind: ExprKind::Path(Path { segments, span }),
            span,
        }
    }

    /// Reads a descent misspelled `..name` or `..*` as the segments that
    /// `**.name` or `**` holds, and reports it with a fix that writes the `**`.
    ///
    /// `lead` says that the `..` opens its path, where the `**` needs no `.`
    /// before it. A `..` with no segment after it is no descent, so it earns the
    /// error of the missing segment and no fix.
    fn dotted_descent(&mut self, lead: bool) -> Option<Vec<Segment>> {
        let dots = self.bump().span;
        let star = self.touching() && self.at(TokenKind::Star);
        let span = if star {
            dots.to(self.bump().span)
        } else {
            dots
        };

        let mut segments = vec![Segment {
            kind: SegmentKind::Descent,
            span,
        }];
        if !star {
            segments.push(self.segment(false)?);
        }

        self.diagnose(misspelled_descent(span, lead, star));
        Some(segments)
    }

    /// Reads one segment, which is a name, a backtick name, a meta field, or a
    /// `**`.
    ///
    /// A `*` is a segment after a `.`, and `this` and `$` only at the start of a
    /// path.
    fn segment(&mut self, first: bool) -> Option<Segment> {
        let token = self.peek();
        let text = self.text(token);
        let kind = match token.kind {
            TokenKind::Ident if first && text == "this" => SegmentKind::This,
            TokenKind::Ident => SegmentKind::Field(ident(text, false, token.span)),
            TokenKind::Quoted => {
                SegmentKind::Field(ident(&text[1..text.len() - 1], true, token.span))
            },
            TokenKind::Meta => match MetaField::parse(&text[1..]) {
                Some(field) => SegmentKind::Meta(field),
                None => {
                    self.bump();
                    self.error(token.span, format!("`{text}` is not a meta field"));
                    return None;
                },
            },
            TokenKind::StarStar => SegmentKind::Descent,
            TokenKind::Dollar if first => SegmentKind::Root,
            TokenKind::Star if !first => SegmentKind::Wildcard,
            _ => {
                self.error(token.span, "expected a field name");
                return None;
            },
        };

        self.bump();
        Some(Segment {
            kind,
            span: token.span,
        })
    }

    /// Reads an index segment, `[n]`, `[-n]`, or `[*]`.
    fn index_segment(&mut self) -> Option<Segment> {
        let open = self.bump();
        self.quiet += 1;
        let token = self.peek();
        let kind = match token.kind {
            TokenKind::Star => {
                self.bump();
                Some(SegmentKind::Spread)
            },
            TokenKind::Int => {
                self.bump();
                self.position(token, false)
            },
            TokenKind::Minus if self.nth(1).kind == TokenKind::Int => {
                self.bump();
                let digits = self.bump();
                self.position(digits, true)
            },
            _ => {
                self.error(token.span, "expected an index or `*`");
                None
            },
        };

        let close = self.close(open);
        self.quiet -= 1;
        Some(Segment {
            kind: kind?,
            span: open.span.to(close),
        })
    }

    /// The index an integer token names, counted from the back when `back` is
    /// set.
    fn position(&mut self, token: Token, back: bool) -> Option<SegmentKind> {
        let Some(value) = int(self.text(token)) else {
            self.error(token.span, "this index does not fit in 64 bits");
            return None;
        };
        Some(SegmentKind::Index(if back { -value } else { value }))
    }

    /// Reads a lambda, whose body after the `->` runs as far as an expression
    /// can.
    fn lambda(&mut self) -> Expr {
        let token = self.bump();
        self.bump();
        let param = ident(self.text(token), false, token.span);
        let body = self.expr();
        Expr {
            span: token.span.to(body.span),
            kind: ExprKind::Lambda {
                param,
                body: Box::new(body),
            },
        }
    }

    /// Reads `( expr )`, where each `| head args` before the `)` pipes the
    /// value so far into a call.
    fn paren(&mut self) -> Expr {
        let open = self.bump();
        self.quiet += 1;
        let inner = self.operand(Self::piped);
        let close = self.close(open);
        self.quiet -= 1;

        Expr {
            span: open.span.to(close),
            kind: ExprKind::Paren(Box::new(inner)),
        }
    }

    /// Reads an expression and the pipes after it.
    ///
    /// Each pipe nests two levels, its call and the [`ExprKind::Paren`] around the
    /// value that the call takes.
    fn piped(&mut self) -> Expr {
        let mut value = self.expr();
        while self.at(TokenKind::Pipe) {
            let token = self.bump();
            if self.nests(token, 2) {
                value = self.pipe(value);
            } else {
                self.leave_out(|parser| parser.pipe(error_at(token.span.start)));
            }
        }
        value
    }

    /// Reads the `head args` after a `|` as a call of `head` with `value` as
    /// its last argument.
    ///
    /// A value that would not read back as one argument is wrapped in a
    /// [`ExprKind::Paren`], so the call prints as text that parses to the same
    /// tree.
    fn pipe(&mut self, value: Expr) -> Expr {
        let token = self.peek();
        let head = match token.kind {
            TokenKind::Ident | TokenKind::Quoted => self.primary(),
            _ => error_at(token.span.start),
        };
        let func = match head.kind {
            ExprKind::Path(func) if is_plain(&func) => func,
            _ => {
                self.error(token.span, "expected a function name after `|`");
                return value;
            },
        };

        let mut args = self.arguments();
        let span = value.span.to(args.last().map_or(func.span, |arg| arg.span));
        args.push(argument(value));
        Expr {
            span,
            kind: ExprKind::Call { func, args },
        }
    }

    fn list(&mut self) -> Expr {
        let open = self.bump();
        let (elements, close) = self.delimited(open, Self::expr);
        Expr {
            span: open.span.to(close),
            kind: ExprKind::List(elements),
        }
    }

    fn record(&mut self) -> Expr {
        let open = self.bump();
        let compare_eq = mem::replace(&mut self.compare_eq, false);
        let (items, close) = self.delimited(open, Self::item);
        self.compare_eq = compare_eq;

        Expr {
            span: open.span.to(close),
            kind: ExprKind::Record(items),
        }
    }

    /// Whether the word `case` at the next token opens the arms of a `case`.
    ///
    /// Its `[` stands apart from the word, since a `[` that touches a name is
    /// an index, as in `case[0]`.
    fn opens_arms(&self) -> bool {
        let open = self.nth(1);
        open.kind == TokenKind::LBracket && !self.peek().span.touches(open.span)
    }

    fn case(&mut self) -> Expr {
        let word = self.bump();
        let open = self.bump();
        let (arms, close) = self.delimited(open, Self::arm);
        if arms.is_empty() {
            self.error(
                open.span,
                "`case` takes one or more arms, such as \
                 `case [qty > 1 => \"many\", true => \"one\"]`",
            );
        }

        Expr {
            span: word.span.to(close),
            kind: ExprKind::Case(arms),
        }
    }

    /// Reads one arm of a `case`, whose value is an [`ExprKind::Error`] where
    /// its `=>` is missing.
    fn arm(&mut self) -> Arm {
        let when = self.expr();
        let then = if self.eat(TokenKind::FatArrow) {
            self.expr()
        } else {
            let found = self.peek().span;
            self.error(found, "expected `=>` and the arm's value");
            error_at(found.start)
        };

        Arm {
            span: when.span.to(then.span),
            when,
            then,
        }
    }

    /// Reads the comma-separated elements of the bracket `open` started, a
    /// trailing comma allowed, and returns them with the span of the closer.
    pub(super) fn delimited<T>(
        &mut self,
        open: Token,
        mut element: impl FnMut(&mut Self) -> T,
    ) -> (Vec<T>, Span) {
        self.quiet += 1;
        let mut elements = Vec::new();
        while self.starts_expr() {
            elements.push(element(self));
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        let close = self.close(open);
        self.quiet -= 1;
        (elements, close)
    }

    /// Reads a record entry, which names its value when it starts with a path
    /// and `=`.
    pub(super) fn item(&mut self) -> Item {
        let expr = self.expr();
        match expr.kind {
            ExprKind::Path(name) if self.at(TokenKind::Eq) => {
                self.bump();
                let value = self.expr();
                Item {
                    span: name.span.to(value.span),
                    name: Some(name),
                    value,
                }
            },
            kind => Item {
                name: None,
                value: Expr {
                    kind,
                    span: expr.span,
                },
                span: expr.span,
            },
        }
    }
}

/// The binding power of an infix operator, from 1 for `??` to 11 for `*`
/// and `/`.
fn power(op: BinaryOp) -> u8 {
    match op {
        BinaryOp::Coalesce => 1,
        BinaryOp::Or => 2,
        BinaryOp::And => 3,
        BinaryOp::Eq | BinaryOp::NotEq => 5,
        BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq => 6,
        BinaryOp::In => 7,
        BinaryOp::Match => 8,
        BinaryOp::Concat => 9,
        BinaryOp::Add | BinaryOp::Sub => 10,
        BinaryOp::Mul | BinaryOp::Div => 11,
    }
}

/// Whether two of these operators in a row group left to right with no
/// diagnostic.
fn chains(op: BinaryOp) -> bool {
    !matches!(
        op,
        BinaryOp::Eq
            | BinaryOp::NotEq
            | BinaryOp::Lt
            | BinaryOp::LtEq
            | BinaryOp::Gt
            | BinaryOp::GtEq
            | BinaryOp::In
            | BinaryOp::Match
    )
}

/// Whether `expr` is a test of `in` over a query, with no parentheses around it.
fn tests_query(expr: &Expr) -> bool {
    matches!(
        &expr.kind,
        ExprKind::Binary { right, .. } if matches!(right.kind, ExprKind::Query(_))
    )
}

/// `op` over `operand`, with a span from `sign`, the operator's token.
fn unary(op: UnaryOp, sign: Token, operand: Expr) -> Expr {
    Expr {
        span: sign.span.to(operand.span),
        kind: ExprKind::Unary {
            op,
            expr: Box::new(operand),
        },
    }
}

fn binary(op: BinaryOp, left: Expr, right: Expr) -> Expr {
    Expr {
        span: left.span.to(right.span),
        kind: ExprKind::Binary {
            op,
            left: Box::new(left),
            right: Box::new(right),
        },
    }
}

/// The diagnostic of the `=` at `span`, which stands where only a comparison
/// can, with the fix that writes `==`.
fn misplaced_assignment(span: Span) -> Diagnostic {
    Diagnostic::new(
        Code::Syntax,
        span,
        "= only assigns inside { }; compare with ==",
    )
    .with_fix(
        "use ==",
        Some(TextEdit {
            range: span.range(),
            text: "==".to_string(),
        }),
    )
}

/// The diagnostic of the `..` at `span`, which stands where only a `**` can,
/// with the fix that writes it.
///
/// `lead` says that no segment stands before the `..` in its path, and `star`
/// that `span` holds the `*` of a `..*`, which ends the descent.
fn misspelled_descent(span: Span, lead: bool, star: bool) -> Diagnostic {
    let text = match (lead, star) {
        (true, false) => "**.",
        (true, true) => "**",
        (false, false) => ".**.",
        (false, true) => ".**",
    };
    Diagnostic::new(
        Code::Syntax,
        span,
        "a descent is written `**`, and `..` is only a range",
    )
    .with_fix(
        "write **",
        Some(TextEdit {
            range: span.range(),
            text: text.to_string(),
        }),
    )
}

/// The diagnostic of the decimal at `span`, whose text ends in a `d`, with the
/// fix that removes the `d`.
fn decimal_suffix(span: Span) -> Diagnostic {
    let end = span.range().end;
    Diagnostic::new(
        Code::Syntax,
        span,
        "a number with a decimal point is a decimal, so it takes no `d`",
    )
    .with_fix(
        "drop the d",
        Some(TextEdit {
            range: end - 1..end,
            text: String::new(),
        }),
    )
}

/// An `Error` node of empty span, for an expression missing at `offset`.
fn error_at(offset: u32) -> Expr {
    Expr {
        kind: ExprKind::Error,
        span: Span {
            start: offset,
            end: offset,
        },
    }
}

/// Whether a path can name a function, which takes named fields only and none
/// in backticks, since a backticked name is always a field.
fn is_plain(path: &Path) -> bool {
    path.segments
        .iter()
        .all(|segment| matches!(&segment.kind, SegmentKind::Field(ident) if !ident.quoted))
}

/// Whether a token is a literal that can end a range, as `10` ends `3..10`.
fn is_bound(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Int
            | TokenKind::Float
            | TokenKind::Decimal
            | TokenKind::Duration
            | TokenKind::Date
    )
}

/// Wraps `value` in a [`ExprKind::Paren`] unless it reads back as one argument
/// on its own.
fn argument(value: Expr) -> Expr {
    let alone = matches!(
        value.kind,
        ExprKind::Lit(_)
            | ExprKind::Path(_)
            | ExprKind::Range { .. }
            | ExprKind::List(_)
            | ExprKind::Record(_)
            | ExprKind::Case(_)
            | ExprKind::Paren(_)
            | ExprKind::Format { .. }
            | ExprKind::Error
    );
    if alone {
        return value;
    }
    Expr {
        span: value.span,
        kind: ExprKind::Paren(Box::new(value)),
    }
}

pub(super) fn ident(name: &str, quoted: bool, span: Span) -> Ident {
    Ident {
        name: name.to_string(),
        quoted,
        span,
    }
}

/// The message for a token the lexer could not read.
fn unreadable(text: &str) -> String {
    match text.strip_prefix('f').unwrap_or(text).chars().next() {
        Some('"' | '\'') => "this string is never closed".to_string(),
        Some('`') => "this name is never closed".to_string(),
        _ => format!("`{text}` cannot be read"),
    }
}

/// The value of an integer's digits, `_` skipped, or `None` past `i64::MAX`.
fn int(digits: &str) -> Option<i64> {
    digits
        .chars()
        .filter(|&c| c != '_')
        .try_fold(0i64, |value, c| {
            value
                .checked_mul(10)?
                .checked_add(i64::from(c.to_digit(10)?))
        })
}

/// The value of a decimal token, its `_` and a `d` at its end skipped, or
/// `None` when it needs more than 28 digits.
fn decimal(text: &str) -> Option<Decimal> {
    let digits = text.strip_suffix('d').unwrap_or(text).replace('_', "");
    Decimal::from_str_exact(&digits).ok()
}

/// The amount and unit of a duration token, or `None` when the amount
/// overflows.
fn duration(text: &str) -> Option<Lit> {
    let (amount, unit) = text.split_at(text.find(|c: char| c.is_ascii_alphabetic())?);
    Some(Lit::Duration {
        amount: int(amount)?,
        unit: DurationUnit::parse(unit)?,
    })
}

/// Reads the escapes of a string's body, and its doubled braces as one brace
/// each when `braced` is set.
///
/// An escape that names no character, or a brace that stands alone where they
/// double, is an error, given as its byte range in `body`.
fn unescape(body: &str, braced: bool) -> Result<String, Range<usize>> {
    let mut value = String::with_capacity(body.len());
    let mut chars = body.char_indices();
    while let Some((start, c)) = chars.next() {
        if braced && matches!(c, '{' | '}') && chars.next().is_none_or(|(_, second)| second != c) {
            return Err(start..start + 1);
        }
        if c != '\\' {
            value.push(c);
            continue;
        }

        let escaped = match chars.next() {
            Some((_, 'n')) => '\n',
            Some((_, 'r')) => '\r',
            Some((_, 't')) => '\t',
            Some((_, '0')) => '\0',
            Some((_, c @ ('\\' | '"' | '\''))) => c,
            Some((_, 'u')) => unicode(&mut chars).ok_or(start..chars.offset())?,
            Some((at, other)) => return Err(start..at + other.len_utf8()),
            None => return Err(start..body.len()),
        };
        value.push(escaped);
    }
    Ok(value)
}

/// Reads the `{hex}` of a `\u{hex}` escape, one to six hex digits that name a
/// character.
fn unicode(chars: &mut CharIndices<'_>) -> Option<char> {
    let (hex, _) = chars.as_str().strip_prefix('{')?.split_once('}')?;
    if hex.is_empty() || hex.len() > 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }

    let c = char::from_u32(u32::from_str_radix(hex, 16).ok()?)?;
    chars.nth(hex.len() + 1);
    Some(c)
}

#[cfg(test)]
mod tests {
    use crate::{
        diag::{Code, Diagnostic},
        edit::TextEdit,
        span::Span,
        syntax::{
            ast::{ExprKind, Lit},
            parser::parse_expr,
            print,
        },
    };
    use rust_decimal::Decimal;
    use std::ops::Range;

    /// Prints the tree of a text that parses clean, with every operator and
    /// call in parentheses.
    fn grouped(text: &str) -> String {
        let parse = parse_expr(text);
        assert!(
            parse.diagnostics.is_empty(),
            "{text:?}: {:?}",
            parse.diagnostics
        );
        print::grouped(&parse.node)
    }

    /// Prints a text that parses clean, in canonical form.
    fn printed(text: &str) -> String {
        let parse = parse_expr(text);
        assert!(
            parse.diagnostics.is_empty(),
            "{text:?}: {:?}",
            parse.diagnostics
        );
        parse.node.to_string()
    }

    #[test]
    fn operators_bind_loosest_to_tightest() {
        for (text, expected) in [
            ("a ?? b ?? c", "(a ?? (b ?? c))"),
            ("a || b && c", "(a || (b && c))"),
            ("!a == b", "(!(a == b))"),
            ("!a && b", "((!a) && b)"),
            ("a == b < c", "(a == (b < c))"),
            ("a < b in c", "(a < (b in c))"),
            ("x in a ++ b", "(x in (a ++ b))"),
            (
                "a in (from r | select id) && b",
                "((a in (from r | select id)) && b)",
            ),
            ("a ~= b ++ c", "(a ~= (b ++ c))"),
            ("a ++ b + c", "(a ++ (b + c))"),
            ("a + b * c", "(a + (b * c))"),
            ("-a * b", "((-a) * b)"),
            ("has tags \"gift\" && x", "((has tags \"gift\") && x)"),
        ] {
            assert_eq!(grouped(text), expected, "{text:?}");
        }
    }

    /// Any other `-` negates or subtracts, and a signed end starts at its sign.
    #[test]
    fn a_minus_before_a_range_belongs_to_its_low_end() {
        for (text, expected) in [
            ("t in -10..5", "(t in (-10)..5)"),
            ("t in 1..-3 && a", "((t in 1..(-3)) && a)"),
            ("-1days..-2hours", "(-1days)..(-2hours)"),
            ("f 3..-5", "(f 3..(-5))"),
            ("t in -3", "(t in (-3))"),
            ("--3..5", "(-(-3)..5)"),
            ("a - 3..5", "(a - 3..5)"),
        ] {
            assert_eq!(grouped(text), expected, "{text:?}");
        }

        let range = parse_expr("-10 .. - 5").node;
        let ExprKind::Range { low, high } = &range.kind else {
            panic!("{range:?} should be a range");
        };
        assert_eq!(
            [range.span, low.span, high.span],
            [Span::new(0, 10), Span::new(0, 3), Span::new(7, 10)],
        );
    }

    #[test]
    fn paths_print_as_written() {
        for text in [
            "customer.tier",
            "items[0]",
            "items[*].sku",
            "meta.`odd key`",
            "this",
            "**.timeout",
            "jobs.**.timeout",
            "**",
            "**[1]",
            "items.**",
            "**.@type",
            "$",
            "$[0].customer.tier",
            "$.panels.`odd key`",
            "items[-1]",
            "shadow.@tag",
            "@doc",
        ] {
            assert_eq!(printed(text), text);
            assert!(
                matches!(parse_expr(text).node.kind, ExprKind::Path(_)),
                "{text:?}"
            );
        }
    }

    /// The fix writes the text that the tree prints as, so applying it leaves
    /// the rest of the query as it was read.
    #[test]
    fn a_dotted_descent_is_refused_with_its_star_star_spelling() {
        for (text, range, spelled) in [
            ("..timeout", 0..2, "**.timeout"),
            ("jobs..timeout", 4..6, "jobs.**.timeout"),
            ("..*", 0..3, "**"),
            ("jobs..*", 4..7, "jobs.**"),
            ("has ..sku \"lamp\"", 4..6, "has **.sku \"lamp\""),
            ("[..a]", 1..3, "[**.a]"),
        ] {
            let parse = parse_expr(text);
            let [diagnostic] = parse.diagnostics.as_slice() else {
                panic!("{text:?}: {:?}", parse.diagnostics);
            };
            let fix = diagnostic.fix.as_ref().expect("the refusal has a fix");
            let edit = fix.edit.as_ref().expect("the fix has an edit");
            let mut fixed = text.to_string();
            fixed.replace_range(edit.range.clone(), &edit.text);

            assert_eq!(
                (
                    diagnostic.code,
                    diagnostic.span.range(),
                    fix.label.as_str(),
                    fixed.as_str(),
                    parse.node.to_string().as_str(),
                ),
                (Code::Syntax, range, "write **", spelled, spelled),
                "{text:?}"
            );
        }
    }

    #[test]
    fn a_gap_ends_a_path() {
        for (text, expected) in [
            ("has **.sku \"lamp\"", "(has **.sku \"lamp\")"),
            ("tag \"Drop\" [8, 24]", "(tag \"Drop\" [8, 24])"),
            ("items[0]", "items[0]"),
            ("items [0]", "(items [0])"),
            ("count > 3", "(count > 3)"),
        ] {
            assert_eq!(grouped(text), expected, "{text:?}");
        }
    }

    #[test]
    fn literals_print_canonically() {
        assert_eq!(printed("'west'"), "\"west\"");
        for text in [
            "null",
            "true",
            "false",
            "3",
            "0.36",
            "59.00",
            "0.36f",
            "1.5e3",
            "@2026-10-31",
            "10seconds",
            "[1, 2]",
            "{sku = \"mug\", qty = 1}",
            "3..10",
            "1minutes..2minutes",
            "-10..-5",
            "-1.5..0.36f",
        ] {
            assert_eq!(printed(text), text);
        }
    }

    #[test]
    fn an_f_string_prints_as_written() {
        for (text, count) in [
            (r#"f"{a}-{b}""#, 3),
            (r#"f"{{x}} {customer.name}""#, 2),
            (r#"f"{x ?? "none"}""#, 1),
        ] {
            assert_eq!(printed(text), text);
            assert!(
                matches!(
                    parse_expr(text).node.kind,
                    ExprKind::Format { parts, .. } if parts.len() == count
                ),
                "{text}"
            );
        }

        assert_eq!(
            printed(r#"(f"{a}" | tag f"{b}" [f"c", "{d}"])"#),
            r#"(tag f"{b}" [f"c", "{d}"] f"{a}")"#,
        );
    }

    #[test]
    fn a_broken_f_string_names_its_fault() {
        for (text, range, message) in [
            ("f\"a}b\"", 3..4, "a `}` in an f-string is written `}}`"),
            (
                "f\"{ }\"",
                2..5,
                "an f-string part holds an expression between `{` and `}`",
            ),
            ("f\"{a: b}\"", 4..5, "expected `}` after the expression"),
            ("f\"{a}\\q\"", 5..7, "`\\q` is not an escape"),
            (
                "f\"\\u{12\"",
                2..4,
                "a `\\u{...}` escape takes one to six hex digits that name a character",
            ),
            ("f\"{a\"", 0..5, "this string is never closed"),
        ] {
            let found: Vec<_> = parse_expr(text)
                .diagnostics
                .into_iter()
                .map(|diagnostic| (diagnostic.span.range(), diagnostic.message))
                .collect();
            assert_eq!(found, [(range, message.to_string())], "{text}");
        }
    }

    #[test]
    fn a_number_takes_its_kind_from_its_spelling() {
        let float = |value: f64, text: &str| Lit::Float {
            value,
            text: text.to_string(),
        };
        for (text, lit) in [
            ("59.00", Lit::Decimal(Decimal::new(5900, 2))),
            ("1_000.5", Lit::Decimal(Decimal::new(10005, 1))),
            ("0.36f", float(0.36, "0.36f")),
            ("1_000f", float(1000.0, "1_000f")),
            ("1.5e3", float(1500.0, "1.5e3")),
            ("3", Lit::Int(3)),
        ] {
            let parse = parse_expr(text);
            assert_eq!(
                (parse.diagnostics, parse.node.kind),
                (Vec::new(), ExprKind::Lit(lit)),
                "{text}"
            );
        }
    }

    #[test]
    fn a_d_suffix_is_dropped_by_its_fix() {
        for (text, end) in [("59.00d", 6), ("5d", 2)] {
            assert_eq!(
                parse_expr(text).diagnostics,
                [Diagnostic::new(
                    Code::Syntax,
                    Span::new(0, end),
                    "a number with a decimal point is a decimal, so it takes no `d`",
                )
                .with_fix(
                    "drop the d",
                    Some(TextEdit {
                        range: end - 1..end,
                        text: String::new(),
                    }),
                )],
            );
        }
        assert_eq!(
            parse_expr("59.00d").node.to_string(),
            "59.00",
            "the literal should stay in the tree"
        );
    }

    #[test]
    fn a_decimal_past_28_digits_does_not_read() {
        let digits = format!("0.{}", "1".repeat(29));
        for text in [format!("{digits}d"), digits] {
            assert_eq!(
                parse_expr(&text).diagnostics,
                [Diagnostic::new(
                    Code::Syntax,
                    Span::new(0, text.len()),
                    "this decimal does not fit in 28 digits",
                )],
            );
        }
    }

    #[test]
    fn a_pipe_feeds_the_last_argument() {
        assert_eq!(printed("(total | as decimal)"), "(as decimal total)");
        assert_eq!(printed("(a + b | f | g x)"), "(g x (f (a + b)))");
        assert_eq!(printed("(case [a => b] | f)"), "(f case [a => b])");
    }

    #[test]
    fn a_lambda_reads_to_the_end_of_its_parentheses() {
        assert_eq!(
            grouped("any items (i -> i.sku == \"lamp\" && i.qty >= 2)"),
            "(any items (i -> ((i.sku == \"lamp\") && (i.qty >= 2))))"
        );
    }

    /// A `[` that touches the word is an index into a field of that name.
    #[test]
    fn case_reads_its_arms() {
        assert_eq!(
            [
                printed("case [qty > 1 => \"many\", true => \"one\"]"),
                grouped("case [a == 1 => b + 1]"),
                printed("case[0]"),
            ],
            [
                "case [qty > 1 => \"many\", true => \"one\"]",
                "case [(a == 1) => (b + 1)]",
                "case[0]",
            ],
        );

        let faults = ["case [a, true => 1]", "case []"].map(|text| {
            parse_expr(text)
                .diagnostics
                .into_iter()
                .map(|fault| (fault.code, fault.span.range(), fault.message))
                .collect::<Vec<_>>()
        });
        assert_eq!(
            faults,
            [
                (7..8, "expected `=>` and the arm's value"),
                (
                    5..6,
                    "`case` takes one or more arms, such as \
                     `case [qty > 1 => \"many\", true => \"one\"]`",
                ),
            ]
            .map(|(range, message)| vec![(Code::Syntax, range, message.to_string())]),
        );
    }

    #[test]
    fn line_breaks_and_comments_inside_brackets_are_blank() {
        for (text, expected) in [
            ("(a # note\n  + b)", "((a + b))"),
            ("{sku = \"mug\",\n qty = 1}", "{sku = \"mug\", qty = 1}"),
            ("(a ||\n  sort)", "((a || sort))"),
            ("[a,\n  take]", "[a, take]"),
            ("a[\n  0\n].b", "a[0].b"),
        ] {
            assert_eq!(grouped(text), expected, "{text:?}");
        }
    }

    #[test]
    fn broken_text_leaves_a_tree_and_a_diagnostic() {
        for (text, tree, expected) in [
            ("a +", "(a + <error>)", [(Code::Syntax, 3..3)]),
            ("(a", "(a)", [(Code::Syntax, 0..1)]),
            ("a < b < c", "((a < b) < c)", [(Code::Syntax, 6..7)]),
            ("\"\\q\"", "<error>", [(Code::Syntax, 1..3)]),
            ("99999999999999999999", "<error>", [(Code::Syntax, 0..20)]),
            ("@2026-13-45", "<error>", [(Code::Syntax, 0..11)]),
            ("x.@nope", "<error>", [(Code::Syntax, 2..7)]),
            ("x..5", "<error>", [(Code::Syntax, 3..4)]),
            ("-3..a", "(-3)", [(Code::Syntax, 2..4)]),
            ("3..-a", "3", [(Code::Syntax, 1..3)]),
            ("a.$", "<error>", [(Code::Syntax, 2..3)]),
            ("[a, (b]", "[a, (b)]", [(Code::Syntax, 4..5)]),
            ("a\n+ b", "a", [(Code::Syntax, 2..3)]),
            ("f\"a}b\"", "<error>", [(Code::Syntax, 3..4)]),
            ("f\"{}\"", "<error>", [(Code::Syntax, 2..4)]),
            ("f\"{a +}\"", "<error>", [(Code::Syntax, 6..6)]),
            ("`len` x", "`len`", [(Code::Syntax, 6..7)]),
            ("(x | `len`)", "(x)", [(Code::Syntax, 5..10)]),
        ] {
            let parse = parse_expr(text);
            let diagnostics: Vec<_> = parse
                .diagnostics
                .iter()
                .map(|diagnostic| (diagnostic.code, diagnostic.span.range()))
                .collect();
            assert_eq!(print::grouped(&parse.node), tree, "{text:?}");
            assert_eq!(diagnostics, expected, "{text:?}");
        }
    }

    /// An operator that binds tighter than `in` reads its operands first, and a
    /// query is no operand of it.
    #[test]
    fn a_query_stands_alone_right_of_in() {
        let read = |text: &str| {
            let parse = parse_expr(text);
            let refused: Vec<_> = parse
                .diagnostics
                .into_iter()
                .map(|diagnostic| (diagnostic.code, diagnostic.span.range(), diagnostic.message))
                .collect();
            (print::grouped(&parse.node), refused)
        };
        let alone = |range: Range<usize>, op: &str| {
            let message = format!("a query after `in` stands alone, so `{op}` cannot follow it");
            vec![(Code::Syntax, range, message)]
        };
        let elsewhere = |range: Range<usize>| {
            let message = "a `(` before a step word opens a query, which stands in an expression \
                           only after `in`";
            vec![(Code::Syntax, range, message.to_string())]
        };

        assert_eq!(
            [
                "a == (take 1)",
                "(take 1) in a",
                "a in (take 1) ++ b",
                "!a in (take 1) * 2 + b",
                "(a in (take 1)) ++ b",
                "a in (take 1) ?? b",
            ]
            .map(read),
            [
                ("(a == <error>)", elsewhere(5..6)),
                ("(<error> in a)", elsewhere(0..1)),
                ("((a in (take 1)) ++ b)", alone(14..16, "++")),
                ("(!(((a in (take 1)) * 2) + b))", alone(15..16, "*")),
                ("(((a in (take 1))) ++ b)", vec![]),
                ("((a in (take 1)) ?? b)", vec![]),
            ]
            .map(|(tree, refused)| (tree.to_string(), refused)),
        );
    }

    #[test]
    fn a_stray_token_in_a_bracket_is_skipped_to_the_closer() {
        for (text, tree, message) in [
            ("(1 2)", "(1)", "expected `)`"),
            ("[1 2]", "[1]", "expected `]`"),
            ("{1 2}", "{1}", "expected `}`"),
            ("a[0 2]", "a[0]", "expected `]`"),
        ] {
            let read = parse_expr(text);
            let stray = text.find('2').expect("a stray token");
            let expected = Diagnostic::new(Code::Syntax, Span::new(stray, stray + 1), message);
            assert_eq!(
                (
                    print::grouped(&read.node).as_str(),
                    read.node.span.range(),
                    read.diagnostics
                ),
                (tree, 0..text.len(), vec![expected]),
                "{text:?}"
            );
        }
    }

    #[test]
    fn deep_nesting_ends_in_a_diagnostic() {
        for text in ["(".repeat(1000), "!".repeat(1000), "-".repeat(1000)] {
            let first = parse_expr(&text)
                .diagnostics
                .first()
                .map(|diagnostic| (diagnostic.code, diagnostic.span.range()));
            assert_eq!(first, Some((Code::Syntax, 128..129)), "{:?}", &text[..1]);
        }

        let closed = "f\"{".repeat(1000) + "a" + &"}\"".repeat(1000);
        for (text, start, message) in [
            (closed, 192, "this expression nests too deeply"),
            (
                "case [".repeat(1000),
                768,
                "this expression nests too deeply",
            ),
            ("f\"{".repeat(100_000), 0, "this string is never closed"),
        ] {
            let first = &parse_expr(&text).diagnostics[0];
            assert_eq!((first.span.start, first.message.as_str()), (start, message));
        }

        let deepest = "f\"{".repeat(63) + "\"}\"" + &"}\"".repeat(63);
        let wide = format!("f\"{}\"", r#"{f"{"}"}"}"#.repeat(100));
        assert_eq!(
            [printed(&deepest), printed(&wide)],
            [deepest, wide],
            "parts within the limit and parts side by side should read"
        );
    }

    /// The operators nest one level each and the pipes two. Operands side by side nest
    /// no deeper than the deepest of them.
    #[test]
    fn a_long_chain_ends_in_a_diagnostic() {
        let chain = |op: &str, count: usize| format!("a{}", format!(" {op} a").repeat(count));
        let piped = |count: usize| format!("(a{})", " | f".repeat(count));

        for text in [
            chain("&&", 1000),
            chain("+", 1000),
            piped(500),
            vec!["a == a"; 1000].join(" || "),
            format!("[{0}, {0}, f {1} {1}]", chain("+", 1000), piped(500)),
        ] {
            assert_eq!(parse_expr(&text).diagnostics, [], "{:?}", &text[..20]);
        }

        for (text, op, refused) in [
            (chain("&&", 1001), "&&", 1001),
            (chain("+", 3000), "+", 1001),
            (piped(501), "|", 501),
            (format!("({0}) && {0}", chain("&&", 600)), "&&", 1001),
            (format!("{} + {}", piped(300), chain("+", 600)), "+", 401),
            (format!("f\"{{{0}}}\" + {0}", chain("+", 600)), "+", 1001),
            (
                format!("a in (filter {0}) && {0}", chain("&&", 600)),
                "&&",
                1001,
            ),
            (format!("({}) && a", chain("&&", 1001)), "&&", 1001),
            (format!("{} && (1 2)", chain("&&", 1001)), "&&", 1001),
        ] {
            let (start, op) = text
                .match_indices(op)
                .nth(refused - 1)
                .expect("the operator");
            let expected = Diagnostic::new(
                Code::Syntax,
                Span::new(start, start + op.len()),
                "this expression chains too many operators",
            );
            assert_eq!(
                parse_expr(&text).diagnostics,
                [expected],
                "{:?}",
                &text[..20]
            );
        }

        let record = |count| format!("{{v = {}, w = {}}}", chain("+", count), chain("+", 2));
        assert_eq!(
            parse_expr(&record(1500)).node.to_string(),
            record(1000),
            "the tree should hold the chain up to the limit and what follows it"
        );
    }
}
