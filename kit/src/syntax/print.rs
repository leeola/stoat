use crate::syntax::ast::{
    BinaryOp, Expr, ExprKind, Ident, Item, JoinOn, Lit, Opt, Path, Query, Rows, SegmentKind,
    Source, SourceKind, Step, StepKind, Target, Tuple, UnaryOp,
};
use std::fmt::{self, Display, Formatter, Write};

/// Writes the query canonically, each `let`, the source, and each step on a
/// line of its own.
///
/// A query in parentheses writes on one line, its parts joined by ` | `.
impl Display for Query {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write_query(f, self, "\n")
    }
}

/// Writes the step's keyword, then its options, then its argument.
impl Display for Step {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let Some(keyword) = self.kind.keyword() else {
            return f.write_str("<error>");
        };
        f.write_str(keyword)?;
        for option in &self.options {
            write!(f, " {option}")?;
        }

        match &self.kind {
            StepKind::At(path) | StepKind::Flatten(path) => write!(f, " {path}"),
            StepKind::Filter(expr) | StepKind::Take(expr) => write!(f, " {expr}"),
            StepKind::Sort(tuple)
            | StepKind::Select(tuple)
            | StepKind::Derive(tuple)
            | StepKind::Distinct(Some(tuple))
            | StepKind::Aggregate(tuple)
            | StepKind::Set(tuple)
            | StepKind::Unset(tuple)
            | StepKind::Rename(tuple) => write!(f, " {tuple}"),
            StepKind::Exclude(tuple) => write!(f, " !{tuple}"),
            StepKind::Group { by, pipeline } => {
                write!(f, " {by} ")?;
                write_nested(f, pipeline)
            },
            StepKind::Join { source, on } => write!(f, " {source} ({on})"),
            StepKind::Insert(rows) | StepKind::Upsert(rows) => write!(f, " {rows}"),
            StepKind::Into(target) => write!(f, " {target}"),
            StepKind::Distinct(None) | StepKind::Delete | StepKind::Error => Ok(()),
        }
    }
}

impl Display for Source {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if let Some(alias) = &self.alias {
            write!(f, "{alias} = ")?;
        }
        match &self.kind {
            SourceKind::Name(parts) => write_dotted(f, parts)?,
            SourceKind::File(path) => write_string(f, path)?,
            SourceKind::Query(query) => write_nested(f, query)?,
        }
        for option in &self.options {
            write!(f, " {option}")?;
        }
        Ok(())
    }
}

/// Writes `name:value`, with no blank around the colon.
impl Display for Opt {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.name, self.value)
    }
}

/// Writes the items in braces when they stood in braces.
impl Display for Tuple {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if self.braced {
            f.write_char('{')?;
        }
        for (i, item) in self.items.iter().enumerate() {
            if i > 0 {
                f.write_str(", ")?;
            }
            write_item(f, item, false)?;
        }
        if self.braced {
            f.write_char('}')?;
        }
        Ok(())
    }
}

/// Writes the condition without its parentheses, as `==field` for the same
/// field on both sides.
impl Display for JoinOn {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            JoinOn::Expr(expr) => write!(f, "{expr}"),
            JoinOn::Same(path) => write!(f, "=={path}"),
        }
    }
}

impl Display for Rows {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Rows::Record(expr) | Rows::List(expr) => write!(f, "{expr}"),
            Rows::Source(source) => write!(f, "{source}"),
        }
    }
}

impl Display for Target {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Target::Name(parts) => write_dotted(f, parts),
            Target::File(path) => write_string(f, path),
        }
    }
}

/// Writes the expression canonically on one line, the form the formatter
/// emits.
///
/// Parentheses appear only where an [`ExprKind::Paren`] node stands, so the
/// text parses back to the same tree.
impl Display for Expr {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write_expr(f, self, false)
    }
}

impl Display for Item {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write_item(f, self, false)
    }
}

impl Display for Path {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        for (i, segment) in self.segments.iter().enumerate() {
            let lead = match segment.kind {
                SegmentKind::Index(_) | SegmentKind::Spread => "",
                _ if i == 0 => "",
                _ => ".",
            };
            f.write_str(lead)?;

            match &segment.kind {
                SegmentKind::Field(ident) => write!(f, "{ident}")?,
                SegmentKind::Index(index) => write!(f, "[{index}]")?,
                SegmentKind::Spread => f.write_str("[*]")?,
                SegmentKind::Wildcard => f.write_char('*')?,
                SegmentKind::Descent => f.write_str("**")?,
                SegmentKind::Meta(field) => write!(f, "@{}", field.as_str())?,
                SegmentKind::This => f.write_str("this")?,
                SegmentKind::Root => f.write_char('$')?,
            }
        }
        Ok(())
    }
}

impl Display for Ident {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if self.quoted {
            write!(f, "`{}`", self.name)
        } else {
            f.write_str(&self.name)
        }
    }
}

/// Writes strings in double quotes, decimals by their own digits and always
/// with a decimal point, and floats and dates by the text they were read from.
impl Display for Lit {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Lit::Null => f.write_str("null"),
            Lit::Bool(value) => write!(f, "{value}"),
            Lit::Int(value) => write!(f, "{value}"),
            Lit::Float { text, .. } | Lit::Date { text, .. } => f.write_str(text),
            // Without a decimal point the number would read back as an int.
            Lit::Decimal(value) if value.scale() == 0 => write!(f, "{value}.0"),
            Lit::Decimal(value) => write!(f, "{value}"),
            Lit::Str(value) => write_string(f, value),
            Lit::Duration { amount, unit } => write!(f, "{amount}{}", unit.as_str()),
        }
    }
}

impl Display for BinaryOp {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            BinaryOp::Coalesce => "??",
            BinaryOp::Or => "||",
            BinaryOp::And => "&&",
            BinaryOp::Eq => "==",
            BinaryOp::NotEq => "!=",
            BinaryOp::Lt => "<",
            BinaryOp::LtEq => "<=",
            BinaryOp::Gt => ">",
            BinaryOp::GtEq => ">=",
            BinaryOp::In => "in",
            BinaryOp::Match => "~=",
            BinaryOp::Concat => "++",
            BinaryOp::Add => "+",
            BinaryOp::Sub => "-",
            BinaryOp::Mul => "*",
            BinaryOp::Div => "/",
        })
    }
}

/// Prints `expr` with every operator and call in parentheses, so a test can
/// read how the parser grouped it.
#[cfg(test)]
pub(super) fn grouped(expr: &Expr) -> String {
    struct Grouped<'a>(&'a Expr);

    impl Display for Grouped<'_> {
        fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
            write_expr(f, self.0, true)
        }
    }

    Grouped(expr).to_string()
}

/// Writes `expr`, wrapping each operator and call in parentheses when
/// `grouped` is set.
fn write_expr(f: &mut Formatter<'_>, expr: &Expr, grouped: bool) -> fmt::Result {
    let group = grouped
        && matches!(
            expr.kind,
            ExprKind::Call { .. } | ExprKind::Unary { .. } | ExprKind::Binary { .. }
        );
    if group {
        f.write_char('(')?;
    }

    match &expr.kind {
        ExprKind::Lit(lit) => write!(f, "{lit}")?,
        ExprKind::Path(path) => write!(f, "{path}")?,
        ExprKind::Call { func, args } => {
            write!(f, "{func}")?;
            for arg in args {
                f.write_char(' ')?;
                write_expr(f, arg, grouped)?;
            }
        },
        ExprKind::Lambda { param, body } => {
            write!(f, "{param} -> ")?;
            write_expr(f, body, grouped)?;
        },
        ExprKind::Unary { op, expr } => {
            f.write_str(match op {
                UnaryOp::Not => "!",
                UnaryOp::Neg => "-",
            })?;
            write_expr(f, expr, grouped)?;
        },
        ExprKind::Binary { op, left, right } => {
            write_expr(f, left, grouped)?;
            write!(f, " {op} ")?;
            write_expr(f, right, grouped)?;
        },
        ExprKind::Range { low, high } => {
            write_expr(f, low, grouped)?;
            f.write_str("..")?;
            write_expr(f, high, grouped)?;
        },
        ExprKind::List(elements) => {
            f.write_char('[')?;
            for (i, element) in elements.iter().enumerate() {
                if i > 0 {
                    f.write_str(", ")?;
                }
                write_expr(f, element, grouped)?;
            }
            f.write_char(']')?;
        },
        ExprKind::Record(items) => {
            f.write_char('{')?;
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    f.write_str(", ")?;
                }
                write_item(f, item, grouped)?;
            }
            f.write_char('}')?;
        },
        ExprKind::Case(arms) => {
            f.write_str("case [")?;
            for (i, arm) in arms.iter().enumerate() {
                if i > 0 {
                    f.write_str(", ")?;
                }
                write_expr(f, &arm.when, grouped)?;
                f.write_str(" => ")?;
                write_expr(f, &arm.then, grouped)?;
            }
            f.write_char(']')?;
        },
        ExprKind::Query(query) => write_nested(f, query)?,
        ExprKind::Paren(inner) => {
            f.write_char('(')?;
            write_expr(f, inner, grouped)?;
            f.write_char(')')?;
        },
        ExprKind::Format { text, .. } => f.write_str(text)?,
        ExprKind::Error => f.write_str("<error>")?,
    }

    if group {
        f.write_char(')')?;
    }
    Ok(())
}

fn write_item(f: &mut Formatter<'_>, item: &Item, grouped: bool) -> fmt::Result {
    if let Some(name) = &item.name {
        write!(f, "{name} = ")?;
    }
    write_expr(f, &item.value, grouped)
}

/// Writes the bindings, the source, and the steps of `query`, with
/// `separator` between each two.
fn write_query(f: &mut Formatter<'_>, query: &Query, separator: &str) -> fmt::Result {
    let mut parts = 0;
    let mut next = |f: &mut Formatter<'_>| {
        parts += 1;
        if parts > 1 {
            f.write_str(separator)
        } else {
            Ok(())
        }
    };

    for binding in &query.lets {
        next(f)?;
        write!(f, "let {} = ", binding.name)?;
        write_nested(f, &binding.query)?;
    }
    if let Some(source) = &query.from {
        next(f)?;
        write!(f, "from {source}")?;
    }
    for step in &query.steps {
        next(f)?;
        write!(f, "{step}")?;
    }
    Ok(())
}

/// Writes a query in parentheses, its parts on one line joined by ` | `.
fn write_nested(f: &mut Formatter<'_>, query: &Query) -> fmt::Result {
    f.write_char('(')?;
    write_query(f, query, " | ")?;
    f.write_char(')')
}

/// Writes the parts of a dotted name, such as `crm.shipments`.
fn write_dotted(f: &mut Formatter<'_>, parts: &[Ident]) -> fmt::Result {
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            f.write_char('.')?;
        }
        write!(f, "{part}")?;
    }
    Ok(())
}

/// Writes a string in double quotes, escaping each character that would end
/// it or break its line.
fn write_string(f: &mut Formatter<'_>, value: &str) -> fmt::Result {
    f.write_char('"')?;
    for c in value.chars() {
        match c {
            '"' => f.write_str("\\\"")?,
            '\\' => f.write_str("\\\\")?,
            '\n' => f.write_str("\\n")?,
            '\r' => f.write_str("\\r")?,
            '\t' => f.write_str("\\t")?,
            '\0' => f.write_str("\\0")?,
            c if c.is_control() => write!(f, "\\u{{{:x}}}", u32::from(c))?,
            c => f.write_char(c)?,
        }
    }
    f.write_char('"')
}
