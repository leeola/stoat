use crate::{
    ast::{
        Action, ActionExpr, Arg, Binding, Call, CallArg, CallValue, CommandBody, CommandDecl,
        CommandStatement, Config, EventBlock, EventType, Expr, FnDecl, Key, KeyPart, LetBinding,
        Predicate, PredicateBlock, RunExpr, Setting, Spanned, Statement, ThemeBlock, Value,
    },
    error::ParseError,
};
use chumsky::{
    error::{EmptyErr, Rich, RichReason},
    extra::{self, ParserExtra},
    prelude::*,
    span::SimpleSpan,
};

/// The rich extra, whose errors carry the message a reader is shown.
type Extra<'src> = extra::Err<Rich<'src, char>>;

/// What a config parser needs of its error type.
///
/// The grammar runs twice over a source that fails: once under a recognizer
/// whose errors hold nothing, and again under [`Extra`] to build the messages.
/// Every parser here is written over this so one body serves both.
///
/// chumsky's own `LabelError` has no constructor for a message the grammar
/// writes itself, which two sites here need, so that constructor lives on this
/// trait. One bound at each signature rather than two, which is what keeps
/// forty of them readable.
trait ConfigExtra<'src>: ParserExtra<'src, &'src str> + 'src {
    /// This extra's error for a message the grammar writes itself.
    ///
    /// The recognizer discards it. A source that reaches a message is already
    /// on the path that re-parses to collect them.
    fn custom(span: SimpleSpan<usize>, message: &'static str) -> Self::Error;
}

impl<'src> ConfigExtra<'src> for Extra<'src> {
    fn custom(span: SimpleSpan<usize>, message: &'static str) -> Self::Error {
        Rich::custom(span, message)
    }
}

impl<'src> ConfigExtra<'src> for extra::Default {
    fn custom(_span: SimpleSpan<usize>, _message: &'static str) -> Self::Error {
        EmptyErr::default()
    }
}

fn span_to_range(span: SimpleSpan<usize>) -> std::ops::Range<usize> {
    span.into_range()
}

fn comment<'src, E: ConfigExtra<'src>>() -> impl Parser<'src, &'src str, (), E> + Clone {
    just('#')
        .then(any().and_is(just('\n').not()).repeated().count().ignored())
        .ignored()
}

fn ws<'src, E: ConfigExtra<'src>>() -> impl Parser<'src, &'src str, (), E> + Clone {
    any()
        .filter(|c: &char| c.is_whitespace())
        .ignored()
        .or(comment())
        .repeated()
        .count()
        .ignored()
}

fn required_ws<'src, E: ConfigExtra<'src>>() -> impl Parser<'src, &'src str, (), E> + Clone {
    any()
        .filter(|c: &char| c.is_whitespace())
        .repeated()
        .at_least(1)
        .count()
        .ignored()
}

fn ident<'src, E: ConfigExtra<'src>>() -> impl Parser<'src, &'src str, String, E> + Clone {
    any()
        .filter(|c: &char| c.is_ascii_alphabetic() || *c == '_')
        .then(
            any()
                .filter(|c: &char| c.is_ascii_alphanumeric() || *c == '_')
                .repeated()
                .collect::<String>(),
        )
        .map(|(first, rest): (char, String)| {
            let mut s = String::with_capacity(rest.len() + 1);
            s.push(first);
            s.push_str(&rest);
            s
        })
}

fn spanned_ident<'src, E: ConfigExtra<'src>>()
-> impl Parser<'src, &'src str, Spanned<String>, E> + Clone {
    ident().map_with(|node, e| Spanned::new(node, span_to_range(e.span())))
}

/// A setting path's segment after its first, of letters, digits, `_`, and `-`
/// in any order.
///
/// A theme scope carries an index this way, such as the `1` of `vcs.lane.1`,
/// and a language server's name a hyphen, such as `rust-analyzer`. Only a
/// segment after a dot takes a leading digit or a hyphen, so a statement still
/// opens on an identifier and no other statement form reads the same text.
fn path_segment<'src, E: ConfigExtra<'src>>()
-> impl Parser<'src, &'src str, Spanned<String>, E> + Clone {
    any()
        .filter(|c: &char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .repeated()
        .at_least(1)
        .collect::<String>()
        .map_with(|node, e| Spanned::new(node, span_to_range(e.span())))
}

fn string_literal<'src, E: ConfigExtra<'src>>() -> impl Parser<'src, &'src str, String, E> + Clone {
    just('"')
        .ignore_then(
            any()
                .filter(|c: &char| *c != '"' && *c != '\\')
                .or(just('\\').ignore_then(any()))
                .repeated()
                .collect::<String>(),
        )
        .then_ignore(just('"'))
}

fn spanned_string_literal<'src, E: ConfigExtra<'src>>()
-> impl Parser<'src, &'src str, Spanned<String>, E> + Clone {
    string_literal().map_with(|node, e| Spanned::new(node, span_to_range(e.span())))
}

fn number<'src, E: ConfigExtra<'src>>() -> impl Parser<'src, &'src str, f64, E> + Clone {
    let digits = any()
        .filter(|c: &char| c.is_ascii_digit())
        .repeated()
        .at_least(1)
        .collect::<String>();

    let frac = just('.').then(digits).map(|(dot, ds)| {
        let mut s = String::with_capacity(ds.len() + 1);
        s.push(dot);
        s.push_str(&ds);
        s
    });

    just('-')
        .or_not()
        .then(digits)
        .then(frac.or_not())
        .map(|((sign, int_part), frac_part)| {
            let mut s = String::new();
            if let Some(c) = sign {
                s.push(c);
            }
            s.push_str(&int_part);
            if let Some(f) = frac_part {
                s.push_str(&f);
            }
            s
        })
        .try_map(|s, span: SimpleSpan<usize>| {
            s.parse::<f64>()
                .map_err(|_| E::custom(span, "invalid number"))
        })
}

fn enum_value<'src, E: ConfigExtra<'src>>() -> impl Parser<'src, &'src str, Value, E> + Clone {
    ident()
        .then_ignore(just("::"))
        .then(ident())
        .map(|(ty, variant)| Value::Enum { ty, variant })
}

fn value<'src, E: ConfigExtra<'src>>() -> impl Parser<'src, &'src str, Value, E> + Clone {
    recursive(|value| {
        let state_ref = just('$').ignore_then(ident()).map(Value::StateRef);

        let spanned_value = value
            .clone()
            .map_with(|node, e| Spanned::new(node, span_to_range(e.span())));

        let array = just('[')
            .ignore_then(ws())
            .ignore_then(
                spanned_value
                    .clone()
                    .separated_by(just(',').padded_by(ws()))
                    .allow_trailing()
                    .collect::<Vec<_>>(),
            )
            .then_ignore(ws())
            .then_ignore(just(']'))
            .map(Value::Array);

        let map_entry = spanned_ident()
            .then_ignore(ws())
            .then_ignore(just(':'))
            .then_ignore(ws())
            .then(spanned_value);

        let map = just('{')
            .ignore_then(ws())
            .ignore_then(
                map_entry
                    .separated_by(just(',').padded_by(ws()))
                    .allow_trailing()
                    .collect::<Vec<_>>(),
            )
            .then_ignore(ws())
            .then_ignore(just('}'))
            .map(Value::Map);

        choice((
            string_literal().map(Value::String),
            enum_value(),
            number().map(Value::Number),
            array,
            map,
            state_ref,
            ident().map(|s| match s.as_str() {
                "true" => Value::Bool(true),
                "false" => Value::Bool(false),
                _ => Value::Ident(s),
            }),
        ))
    })
}

fn spanned_value<'src, E: ConfigExtra<'src>>()
-> impl Parser<'src, &'src str, Spanned<Value>, E> + Clone {
    value().map_with(|node, e| Spanned::new(node, span_to_range(e.span())))
}

fn expr<'src, E: ConfigExtra<'src>>() -> impl Parser<'src, &'src str, Expr, E> + Clone {
    recursive(|expr| {
        let state_ref = just('$')
            .ignore_then(ident())
            .map(|s| Expr::Value(Value::StateRef(s)));

        let string_expr = string_literal().map(|s| Expr::Value(Value::String(s)));
        let num_expr = number().map(|n| Expr::Value(Value::Number(n)));
        let ident_expr = ident().map(|s| match s.as_str() {
            "true" => Expr::Value(Value::Bool(true)),
            "false" => Expr::Value(Value::Bool(false)),
            _ => Expr::Value(Value::Ident(s)),
        });

        let atom = choice((state_ref, string_expr, num_expr, ident_expr));

        let with_default = atom
            .clone()
            .then(
                ws().ignore_then(just("??"))
                    .ignore_then(ws())
                    .ignore_then(atom.clone())
                    .or_not(),
            )
            .map(|(left, right)| match right {
                Some(default) => {
                    let left_val = match left {
                        Expr::Value(v) => v,
                        _ => return left,
                    };
                    // FIXME: Default expression not yet modeled in simplified Expr
                    let _ = default;
                    Expr::Value(left_val)
                },
                None => left,
            });

        let spanned_expr = expr
            .clone()
            .map_with(|node, e| Spanned::new(node, span_to_range(e.span())));
        let spanned_pred =
            predicate_inner().map_with(|node, e| Spanned::new(node, span_to_range(e.span())));

        let if_expr = just("if")
            .ignore_then(required_ws())
            .ignore_then(spanned_pred)
            .then_ignore(ws())
            .then_ignore(just("then"))
            .then_ignore(required_ws())
            .then(spanned_expr.clone())
            .then_ignore(ws())
            .then_ignore(just("else"))
            .then_ignore(required_ws())
            .then(spanned_expr)
            .map(|((cond, then_branch), else_branch)| Expr::If {
                condition: Box::new(cond),
                then_expr: Box::new(then_branch),
                else_expr: Box::new(else_branch),
            });

        if_expr.or(with_default)
    })
}

fn spanned_expr<'src, E: ConfigExtra<'src>>()
-> impl Parser<'src, &'src str, Spanned<Expr>, E> + Clone {
    expr().map_with(|node, e| Spanned::new(node, span_to_range(e.span())))
}

const KEY_TERMINATORS: &[char] = &[' ', '{', '}', '\n', '\r', '\t', '#'];

fn is_key_char(c: &char) -> bool {
    !KEY_TERMINATORS.contains(c) && *c != '-'
}

fn key<'src, E: ConfigExtra<'src>>() -> impl Parser<'src, &'src str, Key, E> + Clone {
    let named = ident().try_map(|s, span: SimpleSpan<usize>| {
        if s.len() == 1 {
            s.chars()
                .next()
                .map(Key::Char)
                .ok_or_else(|| E::custom(span, "empty key"))
        } else {
            Ok(Key::Named(s))
        }
    });

    let punct = any()
        .filter(|c: &char| is_key_char(c) && !c.is_ascii_alphabetic() && *c != '_')
        .map(Key::Char);

    named.or(punct)
}

fn key_part<'src, E: ConfigExtra<'src>>() -> impl Parser<'src, &'src str, KeyPart, E> + Clone {
    key()
        .separated_by(just('-'))
        .at_least(1)
        .collect::<Vec<_>>()
        .map(|keys| KeyPart { keys })
}

fn spanned_key_part<'src, E: ConfigExtra<'src>>()
-> impl Parser<'src, &'src str, Spanned<KeyPart>, E> + Clone {
    key_part().map_with(|node, e| Spanned::new(node, span_to_range(e.span())))
}

fn arg<'src, E: ConfigExtra<'src>>() -> impl Parser<'src, &'src str, Spanned<Arg>, E> + Clone {
    let named = spanned_ident()
        .then_ignore(ws())
        .then_ignore(just(':'))
        .then_ignore(ws())
        .then(spanned_value())
        .map(|(name, value)| Arg::Named { name, value });

    let positional = spanned_value().map(Arg::Positional);

    named
        .or(positional)
        .map_with(|node, e| Spanned::new(node, span_to_range(e.span())))
}

fn action<'src, E: ConfigExtra<'src>>() -> impl Parser<'src, &'src str, Action, E> + Clone {
    ident()
        .then_ignore(ws())
        .then_ignore(just('('))
        .then_ignore(ws())
        .then(
            arg()
                .separated_by(just(',').padded_by(ws()))
                .allow_trailing()
                .collect::<Vec<_>>(),
        )
        .then_ignore(ws())
        .then_ignore(just(')'))
        .map(|(name, args)| Action { name, args })
}

fn spanned_action<'src, E: ConfigExtra<'src>>()
-> impl Parser<'src, &'src str, Spanned<Action>, E> + Clone {
    action().map_with(|node, e| Spanned::new(node, span_to_range(e.span())))
}

fn action_expr<'src, E: ConfigExtra<'src>>() -> impl Parser<'src, &'src str, ActionExpr, E> + Clone
{
    let sequence = just('[')
        .ignore_then(ws())
        .ignore_then(
            spanned_action()
                .separated_by(just(',').padded_by(ws()))
                .allow_trailing()
                .collect::<Vec<_>>(),
        )
        .then_ignore(ws())
        .then_ignore(just(']'))
        .map(ActionExpr::Sequence);

    sequence.or(action().map(ActionExpr::Single))
}

fn spanned_action_expr<'src, E: ConfigExtra<'src>>()
-> impl Parser<'src, &'src str, Spanned<ActionExpr>, E> + Clone {
    action_expr().map_with(|node, e| Spanned::new(node, span_to_range(e.span())))
}

fn predicate_inner<'src, E: ConfigExtra<'src>>()
-> impl Parser<'src, &'src str, Predicate, E> + Clone {
    recursive(|pred| {
        let spanned_pred = pred
            .clone()
            .map_with(|node, e| Spanned::new(node, span_to_range(e.span())));

        let parens = just('(')
            .ignore_then(ws())
            .ignore_then(spanned_pred)
            .then_ignore(ws())
            .then_ignore(just(')'));

        let matches = spanned_ident()
            .then_ignore(ws())
            .then_ignore(just('~'))
            .then_ignore(ws())
            .then(spanned_string_literal())
            .map(|(field, pattern)| Predicate::Matches(field, pattern));

        let comparison = spanned_ident()
            .then_ignore(ws())
            .then(choice((
                just("=="),
                just("!="),
                just(">="),
                just("<="),
                just(">"),
                just("<"),
            )))
            .then_ignore(ws())
            .then(spanned_value())
            .map(|((field, op), val)| match op {
                "==" => Predicate::Eq(field, val),
                "!=" => Predicate::NotEq(field, val),
                ">" => Predicate::Gt(field, val),
                "<" => Predicate::Lt(field, val),
                ">=" => Predicate::Gte(field, val),
                "<=" => Predicate::Lte(field, val),
                _ => unreachable!(),
            });

        let var = spanned_ident().map(Predicate::Bool);

        let atom = choice((
            parens,
            matches.map_with(|node, e| Spanned::new(node, span_to_range(e.span()))),
            comparison.map_with(|node, e| Spanned::new(node, span_to_range(e.span()))),
            var.map_with(|node, e| Spanned::new(node, span_to_range(e.span()))),
        ));

        // Prefix `!` binds tighter than `&&`, so it wraps a single atom. Stacked
        // negations (`!!x`) fold right into nested `Not`.
        let unary = just('!')
            .map_with(|_, e| span_to_range(e.span()))
            .then_ignore(ws())
            .repeated()
            .foldr(atom.clone(), |bang: std::ops::Range<usize>, inner| {
                let span = bang.start..inner.span.end;
                Spanned::new(Predicate::Not(Box::new(inner)), span)
            });

        let and_chain = unary.clone().foldl(
            ws().ignore_then(just("&&"))
                .ignore_then(ws())
                .ignore_then(unary.clone())
                .repeated(),
            |left, right| {
                let span = left.span.start..right.span.end;
                Spanned::new(Predicate::And(Box::new(left), Box::new(right)), span)
            },
        );

        and_chain
            .clone()
            .foldl(
                ws().ignore_then(just("||"))
                    .ignore_then(ws())
                    .ignore_then(and_chain)
                    .repeated(),
                |left, right| {
                    let span = left.span.start..right.span.end;
                    Spanned::new(Predicate::Or(Box::new(left), Box::new(right)), span)
                },
            )
            .map(|spanned| spanned.node)
    })
}

fn predicate<'src, E: ConfigExtra<'src>>()
-> impl Parser<'src, &'src str, Spanned<Predicate>, E> + Clone {
    predicate_inner().map_with(|node, e| Spanned::new(node, span_to_range(e.span())))
}

fn setting<'src, E: ConfigExtra<'src>>() -> impl Parser<'src, &'src str, Setting, E> + Clone {
    spanned_ident()
        .then(
            just('.')
                .ignore_then(path_segment())
                .repeated()
                .collect::<Vec<_>>(),
        )
        .then_ignore(ws())
        .then_ignore(just('='))
        .then_ignore(ws())
        .then(spanned_value())
        .map(|((first, rest), value)| {
            let mut path = vec![first];
            path.extend(rest);
            Setting { path, value }
        })
}

fn binding<'src, E: ConfigExtra<'src>>() -> impl Parser<'src, &'src str, Binding, E> + Clone {
    spanned_key_part()
        .then_ignore(ws())
        .then_ignore(just("->"))
        .then_ignore(ws())
        .then(spanned_action_expr())
        .then(ws().ignore_then(spanned_string_literal()).or_not())
        .map(|((key, action), label)| Binding { key, action, label })
}

fn let_stmt<'src, E: ConfigExtra<'src>>() -> impl Parser<'src, &'src str, LetBinding, E> + Clone {
    just("let")
        .ignore_then(required_ws())
        .ignore_then(spanned_ident())
        .then_ignore(ws())
        .then_ignore(just('='))
        .then_ignore(ws())
        .then(spanned_expr())
        .map(|(name, value)| LetBinding { name, value })
}

fn fn_decl<'src, E: ConfigExtra<'src>>(
    stmt: impl Parser<'src, &'src str, Spanned<Statement>, E> + Clone + 'src,
) -> impl Parser<'src, &'src str, FnDecl, E> + Clone {
    just("fn")
        .ignore_then(required_ws())
        .ignore_then(spanned_ident())
        .then_ignore(ws())
        .then_ignore(just('('))
        .then_ignore(ws())
        .then_ignore(just(')'))
        .then_ignore(ws())
        .then_ignore(just('{'))
        .then_ignore(ws())
        .then(stmt.repeated().collect::<Vec<_>>())
        .then_ignore(ws())
        .then_ignore(just('}'))
        .map(|(name, body)| FnDecl { name, body })
}

fn fn_call<'src, E: ConfigExtra<'src>>() -> impl Parser<'src, &'src str, Spanned<String>, E> + Clone
{
    spanned_ident()
        .then_ignore(ws())
        .then_ignore(just('('))
        .then_ignore(ws())
        .then_ignore(just(')'))
}

fn predicate_block<'src, E: ConfigExtra<'src>>(
    stmt: impl Parser<'src, &'src str, Spanned<Statement>, E> + Clone + 'src,
) -> impl Parser<'src, &'src str, PredicateBlock, E> + Clone {
    predicate()
        .then_ignore(ws())
        .then_ignore(just('{'))
        .then_ignore(ws())
        .then(stmt.repeated().collect::<Vec<_>>())
        .then_ignore(ws())
        .then_ignore(just('}'))
        .map(|(predicate, body)| PredicateBlock { predicate, body })
}

fn semicolon<'src, E: ConfigExtra<'src>>() -> impl Parser<'src, &'src str, (), E> + Clone {
    ws().ignore_then(just(';')).ignored()
}

fn statement<'src, E: ConfigExtra<'src>>()
-> impl Parser<'src, &'src str, Spanned<Statement>, E> + Clone {
    recursive(|stmt| {
        let fn_decl_stmt = fn_decl(stmt.clone()).map(Statement::FnDecl);
        let fn_call_stmt = fn_call().map(Statement::FnCall).then_ignore(semicolon());
        let let_binding = let_stmt().map(Statement::Let).then_ignore(semicolon());
        let predicate_block_stmt = predicate_block(stmt).map(Statement::PredicateBlock);
        let binding_stmt = binding().map(Statement::Binding).then_ignore(semicolon());
        let setting_stmt = setting().map(Statement::Setting).then_ignore(semicolon());

        choice((
            fn_decl_stmt,
            fn_call_stmt,
            let_binding,
            predicate_block_stmt,
            binding_stmt,
            setting_stmt,
        ))
        .map_with(|node, e| Spanned::new(node, span_to_range(e.span())))
        .then_ignore(ws())
    })
}

fn event_type<'src, E: ConfigExtra<'src>>() -> impl Parser<'src, &'src str, EventType, E> + Clone {
    choice((
        just("init").to(EventType::Init),
        just("buffer").to(EventType::Buffer),
        just("key").to(EventType::Key),
    ))
}

fn event_block<'src, E: ConfigExtra<'src>>()
-> impl Parser<'src, &'src str, Spanned<EventBlock>, E> + Clone {
    just("on")
        .ignore_then(required_ws())
        .ignore_then(event_type())
        .then_ignore(ws())
        .then_ignore(just('{'))
        .then_ignore(ws())
        .then(statement().repeated().collect::<Vec<_>>())
        .then_ignore(ws())
        .then_ignore(just('}'))
        .map(|(event, statements)| EventBlock { event, statements })
        .map_with(|node, e| Spanned::new(node, span_to_range(e.span())))
}

fn theme_block<'src, E: ConfigExtra<'src>>()
-> impl Parser<'src, &'src str, Spanned<ThemeBlock>, E> + Clone {
    just("theme")
        .ignore_then(required_ws())
        .ignore_then(spanned_ident())
        .then_ignore(ws())
        .then(
            just("inherits")
                .ignore_then(required_ws())
                .ignore_then(spanned_ident())
                .then_ignore(ws())
                .or_not(),
        )
        .then_ignore(just('{'))
        .then_ignore(ws())
        .then(statement().repeated().collect::<Vec<_>>())
        .then_ignore(ws())
        .then_ignore(just('}'))
        .map(|((name, parent), statements)| ThemeBlock {
            name,
            parent,
            statements,
        })
        .map_with(|node, e| Spanned::new(node, span_to_range(e.span())))
}

/// The value of a call argument.
///
/// Two or more identifiers joined by `.` read as a context reference, such
/// as `git.last_subject`. Every other value reads as [`value`] reads it, so
/// a one-word name stays an identifier.
fn call_value<'src, E: ConfigExtra<'src>>() -> impl Parser<'src, &'src str, CallValue, E> + Clone {
    let context = spanned_ident()
        .then(
            just('.')
                .ignore_then(spanned_ident())
                .repeated()
                .at_least(1)
                .collect::<Vec<_>>(),
        )
        .map(|(first, rest)| {
            let mut segments = vec![first];
            segments.extend(rest);
            CallValue::Context(segments)
        });

    context.or(value().map(CallValue::Value))
}

/// One argument of a call, as [`arg`] reads one of an action.
fn call_arg<'src, E: ConfigExtra<'src>>()
-> impl Parser<'src, &'src str, Spanned<CallArg>, E> + Clone {
    let spanned_call_value =
        call_value().map_with(|node, e| Spanned::new(node, span_to_range(e.span())));

    let named = spanned_ident()
        .then_ignore(ws())
        .then_ignore(just(':'))
        .then_ignore(ws())
        .then(spanned_call_value.clone())
        .map(|(name, value)| CallArg::Named { name, value });

    let positional = spanned_call_value.map(CallArg::Positional);

    named
        .or(positional)
        .map_with(|node, e| Spanned::new(node, span_to_range(e.span())))
}

/// A name with an optional list of arguments in parentheses.
///
/// A bare name keeps the span of its identifier, so a bare name and an empty
/// call stay apart.
fn call<'src, E: ConfigExtra<'src>>() -> impl Parser<'src, &'src str, Spanned<Call>, E> + Clone {
    let args = ws()
        .ignore_then(just('('))
        .ignore_then(ws())
        .ignore_then(
            call_arg()
                .separated_by(just(',').padded_by(ws()))
                .allow_trailing()
                .collect::<Vec<_>>(),
        )
        .then_ignore(ws())
        .then_ignore(just(')'));

    spanned_ident()
        .then(args.or_not())
        .map(|(name, args)| Call { name, args })
        .map_with(|node, e| Spanned::new(node, span_to_range(e.span())))
}

/// The steps of a `run` statement, one call or a bracketed list of calls, as
/// [`action_expr`] reads a binding's actions.
fn run_expr<'src, E: ConfigExtra<'src>>() -> impl Parser<'src, &'src str, RunExpr, E> + Clone {
    let sequence = just('[')
        .ignore_then(ws())
        .ignore_then(
            call()
                .separated_by(just(',').padded_by(ws()))
                .allow_trailing()
                .collect::<Vec<_>>(),
        )
        .then_ignore(ws())
        .then_ignore(just(']'))
        .map(RunExpr::Sequence);

    sequence.or(call().map(RunExpr::Single))
}

/// One statement of a command block, with its semicolon.
///
/// `doc`, `arg`, `run`, and `output` open a statement only here, so each
/// stays an identifier in every other place.
fn command_statement<'src, E: ConfigExtra<'src>>()
-> impl Parser<'src, &'src str, Spanned<CommandStatement>, E> + Clone {
    let doc = just("doc")
        .ignore_then(ws())
        .ignore_then(just('='))
        .ignore_then(ws())
        .ignore_then(spanned_string_literal())
        .map(CommandStatement::Doc);

    let arg = just("arg")
        .ignore_then(required_ws())
        .ignore_then(spanned_ident())
        .then_ignore(ws())
        .then_ignore(just('='))
        .then_ignore(ws())
        .then(call())
        .map(|(name, kind)| CommandStatement::Arg { name, kind });

    let run = just("run")
        .ignore_then(ws())
        .ignore_then(just('='))
        .ignore_then(ws())
        .ignore_then(run_expr())
        .map(CommandStatement::Run);

    let output = just("output")
        .ignore_then(ws())
        .ignore_then(just('='))
        .ignore_then(ws())
        .ignore_then(spanned_ident())
        .map(CommandStatement::Output);

    choice((doc, arg, run, output))
        .then_ignore(semicolon())
        .map_with(|node, e| Spanned::new(node, span_to_range(e.span())))
        .then_ignore(ws())
}

/// A top-level `command NAME` item, a block of statements or a call after
/// `=` and its semicolon.
///
/// `command` opens an item only at the top level, so it stays an identifier
/// inside a block.
fn command_item<'src, E: ConfigExtra<'src>>()
-> impl Parser<'src, &'src str, Spanned<CommandDecl>, E> + Clone {
    let block = just('{')
        .ignore_then(ws())
        .ignore_then(command_statement().repeated().collect::<Vec<_>>())
        .then_ignore(ws())
        .then_ignore(just('}'))
        .map(CommandBody::Block);

    let wrap = just('=')
        .ignore_then(ws())
        .ignore_then(call())
        .then_ignore(semicolon())
        .map(CommandBody::Wrap);

    just("command")
        .ignore_then(required_ws())
        .ignore_then(spanned_ident())
        .then_ignore(ws())
        .then(block.or(wrap))
        .map(|(name, body)| CommandDecl { name, body })
        .map_with(|node, e| Spanned::new(node, span_to_range(e.span())))
}

/// A `command` item that [`command_item`] fails to read, read to its end so the
/// items after it still parse.
///
/// The item ends at the first `;` outside braces, or at the close of its
/// first brace group. String literals and comments read whole, so a `}` or a
/// `;` inside either ends nothing. An item with no such end, such as one with
/// an unclosed brace or quote, fails as any other item does. A guess at its
/// end drops the items after it with no report.
fn bad_command<'src, E: ConfigExtra<'src>>() -> impl Parser<'src, &'src str, (), E> + Clone {
    let group = recursive(|group| {
        let inner = choice((
            string_literal().ignored(),
            comment(),
            group,
            none_of("{}\"#").ignored(),
        ));
        just('{')
            .ignore_then(inner.repeated().count().ignored())
            .then_ignore(just('}'))
    });

    let head = choice((
        string_literal().ignored(),
        comment(),
        none_of("{}\"#;").ignored(),
    ));

    just("command")
        .ignore_then(required_ws())
        .ignore_then(head.repeated().count().ignored())
        .ignore_then(just(';').ignored().or(group))
}

enum TopLevel {
    Event(Spanned<EventBlock>),
    Theme(Spanned<ThemeBlock>),
    Command(Spanned<CommandDecl>),
    /// A `command` item that did not parse. Its error stands in the parse's
    /// errors, and the config holds no entry for it.
    BadCommand,
}

fn config<'src, E: ConfigExtra<'src>>() -> impl Parser<'src, &'src str, Config, E> {
    // A bad command item reports its error and gives way to the items after
    // it. Every other item still fails the whole parse.
    let command = command_item()
        .map(TopLevel::Command)
        .recover_with(via_parser(bad_command().map(|()| TopLevel::BadCommand)));
    let item = choice((
        theme_block().map(TopLevel::Theme),
        event_block().map(TopLevel::Event),
        command,
    ));

    ws().ignore_then(item.padded_by(ws()).repeated().collect::<Vec<_>>())
        .then_ignore(end())
        .map(|items| {
            let mut blocks = Vec::new();
            let mut themes = Vec::new();
            let mut commands = Vec::new();
            for item in items {
                match item {
                    TopLevel::Event(b) => blocks.push(b),
                    TopLevel::Theme(t) => themes.push(t),
                    TopLevel::Command(c) => commands.push(c),
                    TopLevel::BadCommand => {},
                }
            }
            Config {
                blocks,
                themes,
                commands,
            }
        })
}

/// The config grammar, over either extra.
///
/// [`parse`] runs it under both: a recognizer for the answer, and [`Extra`]
/// for the messages when the recognizer finds no answer.
fn parser<'src, E: ConfigExtra<'src>>() -> impl Parser<'src, &'src str, Config, E> {
    config()
}

fn rich_to_parse_error(err: Rich<'_, char>) -> ParseError {
    let span = span_to_range(*err.span());
    let message = match err.reason() {
        RichReason::ExpectedFound { expected, found } => {
            let found_str = found
                .as_ref()
                .map(|c| format!("'{}'", **c))
                .unwrap_or_else(|| "end of input".to_string());
            if expected.is_empty() {
                format!("unexpected {found_str}")
            } else {
                let expected_strs: Vec<_> = expected.iter().map(|pat| format!("{pat}")).collect();
                format!(
                    "expected {}, found {}",
                    expected_strs.join(" or "),
                    found_str
                )
            }
        },
        RichReason::Custom(msg) => msg.clone(),
    };
    ParseError::new(span, message)
}

pub fn parse_action(source: &str) -> Result<Action, Vec<ParseError>> {
    let source = if source.contains('(') {
        source.to_string()
    } else {
        format!("{source}()")
    };
    // Recognized first, for the reason [`parse`] gives.
    if let Some(action) = action::<extra::Default>()
        .then_ignore(end())
        .parse(source.as_str())
        .into_output()
    {
        return Ok(action);
    }

    let (result, errs) = action::<Extra<'_>>()
        .then_ignore(end())
        .parse(source.as_str())
        .into_output_errors();
    if !errs.is_empty() {
        let errors = errs.into_iter().map(rich_to_parse_error).collect();
        return Err(errors);
    }
    result.ok_or_else(|| {
        vec![ParseError::new(
            0..source.len(),
            "failed to parse action".to_string(),
        )]
    })
}

pub fn parse(source: &str) -> (Option<Config>, Vec<ParseError>) {
    // Recognized first. Under the rich extra chumsky builds an error with its
    // expected-token set at every failed alternative, including the ones a
    // successful parse backtracks out of, and that bookkeeping is most of what
    // a parse of a good config costs.
    //
    // A recognizer pass that recovered from a bad command item holds an output
    // and an error with no text. So only a pass with no error answers here.
    let recognized = parser::<extra::Default>().parse(source);
    if !recognized.has_errors()
        && let Some(config) = recognized.into_output()
    {
        return (Some(config), Vec::new());
    }

    // A source that fails is parsed again for the messages. It is already on
    // an error path, where the second pass costs a reader nothing.
    let (result, errs) = parser::<Extra<'_>>().parse(source).into_output_errors();
    let errors = errs.into_iter().map(rich_to_parse_error).collect();
    (result, errors)
}
