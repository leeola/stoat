use crate::syntax::ast::{BinaryOp, Expr, ExprKind, Ident, Item, Lit, Path, SegmentKind, UnaryOp};
use std::fmt::{self, Display, Formatter, Write};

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
                _ if segment.descent => "..",
                _ if i == 0 => "",
                _ => ".",
            };
            f.write_str(lead)?;

            match &segment.kind {
                SegmentKind::Field(ident) => write!(f, "{ident}")?,
                SegmentKind::Index(index) => write!(f, "[{index}]")?,
                SegmentKind::Spread => f.write_str("[*]")?,
                SegmentKind::Wildcard => f.write_char('*')?,
                SegmentKind::Meta(field) => write!(f, "@{}", field.as_str())?,
                SegmentKind::This => f.write_str("this")?,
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

/// Writes strings in double quotes, decimals by their own digits, and floats
/// and dates by the text they were read from.
impl Display for Lit {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Lit::Null => f.write_str("null"),
            Lit::Bool(value) => write!(f, "{value}"),
            Lit::Int(value) => write!(f, "{value}"),
            Lit::Float { text, .. } | Lit::Date { text, .. } => f.write_str(text),
            Lit::Decimal(value) => write!(f, "{value}d"),
            Lit::Str(value) => write_string(f, value),
            Lit::Duration { amount, unit } => write!(f, "{amount}{}", unit.as_str()),
        }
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
            write!(f, " {} ", symbol(*op))?;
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
        ExprKind::Paren(inner) => {
            f.write_char('(')?;
            write_expr(f, inner, grouped)?;
            f.write_char(')')?;
        },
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

fn symbol(op: BinaryOp) -> &'static str {
    match op {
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
    }
}
