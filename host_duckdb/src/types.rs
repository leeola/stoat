//! DuckDB column types as a tree, read from the type text DuckDB gives a
//! column.
//!
//! DuckDB describes a column's type only as text, such as
//! `STRUCT("name" VARCHAR, tags VARCHAR[])`. The tree tells apart the parts of
//! a value the host reads natively and the parts it reads as text, and
//! [`DuckType::readable`] written back as text is the cast that makes a whole
//! value readable. [`DuckType::sql_type`] says which steps of a Kit query may
//! run in DuckDB over a column of the type.

use std::{
    fmt::{self, Display, Formatter},
    str::FromStr,
    sync::Arc,
};
use stoat_kit::source::SqlType;

/// The spellings DuckDB writes for the natively read types that take no
/// parameters.
const SCALARS: [(&str, DuckType); 22] = [
    ("BOOLEAN", DuckType::Boolean),
    ("TINYINT", DuckType::TinyInt),
    ("SMALLINT", DuckType::SmallInt),
    ("INTEGER", DuckType::Integer),
    ("BIGINT", DuckType::BigInt),
    ("HUGEINT", DuckType::HugeInt),
    ("UTINYINT", DuckType::UTinyInt),
    ("USMALLINT", DuckType::USmallInt),
    ("UINTEGER", DuckType::UInteger),
    ("UBIGINT", DuckType::UBigInt),
    ("UHUGEINT", DuckType::UHugeInt),
    ("FLOAT", DuckType::Float),
    ("DOUBLE", DuckType::Double),
    ("VARCHAR", DuckType::Varchar),
    ("JSON", DuckType::Json),
    ("DATE", DuckType::Date),
    ("TIME", DuckType::Time),
    ("TIMESTAMP", DuckType::Timestamp),
    ("TIMESTAMP_S", DuckType::TimestampS),
    ("TIMESTAMP_MS", DuckType::TimestampMs),
    ("TIMESTAMP_NS", DuckType::TimestampNs),
    ("TIMESTAMP WITH TIME ZONE", DuckType::TimestampTz),
];

/// The widest DECIMAL every value of which the host reads as a kit decimal,
/// since a kit decimal holds any 28 digits.
const EXACT_DECIMAL_WIDTH: u8 = 28;

/// A DuckDB column type, as far as the host reads it natively.
///
/// Every type the host has a kit value for has a variant of its own. Any other
/// type, such as `INTERVAL`, `UUID`, an `ENUM`, or a `UNION`, is
/// [`DuckType::Other`] wherever it sits in the tree, so the types around it
/// still read natively.
///
/// [`Display`] writes a text DuckDB parses back to the same type, which makes
/// it a cast target. It quotes every struct field name, because which names
/// DuckDB itself quotes depends on its keyword list.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum DuckType {
    Boolean,
    TinyInt,
    SmallInt,
    Integer,
    BigInt,
    HugeInt,
    UTinyInt,
    USmallInt,
    UInteger,
    UBigInt,
    UHugeInt,
    Float,
    Double,
    /// A decimal of `width` digits, `scale` of them after the point.
    Decimal {
        width: u8,
        scale: u8,
    },
    Varchar,
    Json,
    Date,
    Time,
    /// A date and time of day to the microsecond, in no time zone.
    Timestamp,
    /// A [`DuckType::Timestamp`] to the second.
    TimestampS,
    /// A [`DuckType::Timestamp`] to the millisecond.
    TimestampMs,
    /// A [`DuckType::Timestamp`] to the nanosecond.
    TimestampNs,
    /// An instant to the microsecond, which DuckDB spells
    /// `TIMESTAMP WITH TIME ZONE`.
    TimestampTz,
    /// A list of any length.
    List(Box<DuckType>),
    /// A list of exactly the given length.
    Array(Box<DuckType>, u32),
    /// Named fields in declared order.
    Struct(Vec<(String, DuckType)>),
    /// Keys of the first type, each with a value of the second.
    Map(Box<DuckType>, Box<DuckType>),
    /// A type the host does not read natively, with DuckDB's text for it.
    Other(String),
}

/// A reading position in a type text.
struct Cursor<'a> {
    text: &'a str,
    at: usize,
}

impl DuckType {
    /// Read the type text DuckDB gives a column, as `DESCRIBE` and
    /// `duckdb_columns()` spell it.
    ///
    /// Reading never fails. A text that is not one whole type, such as one cut
    /// off before its closing parenthesis, is [`DuckType::Other`] of the whole
    /// text. Only the spellings DuckDB writes are read, so an alias such as
    /// `TEXT` is `Other` too.
    pub fn parse(text: &str) -> DuckType {
        let mut cursor = Cursor { text, at: 0 };
        match cursor.ty() {
            Some(ty) if cursor.at == text.len() => ty,
            _ => Self::Other(text.to_string()),
        }
    }

    /// This type with every part the host does not read natively replaced by
    /// `VARCHAR`.
    ///
    /// Written with [`Display`], it is the cast that turns a value of this type
    /// into one the host reads whole. A struct's `INTERVAL` field becomes its
    /// text, and the struct's other fields keep their types.
    pub fn readable(&self) -> DuckType {
        match self {
            Self::List(element) => Self::List(Box::new(element.readable())),
            Self::Array(element, size) => Self::Array(Box::new(element.readable()), *size),
            Self::Struct(fields) => Self::Struct(
                fields
                    .iter()
                    .map(|(name, ty)| (name.clone(), ty.readable()))
                    .collect(),
            ),
            Self::Map(key, value) => {
                Self::Map(Box::new(key.readable()), Box::new(value.readable()))
            },
            Self::Other(_) => Self::Varchar,
            native => native.clone(),
        }
    }

    /// Whether the host reads every part of this type natively, so a value of
    /// it needs no cast.
    pub fn is_readable(&self) -> bool {
        match self {
            Self::List(element) | Self::Array(element, _) => element.is_readable(),
            Self::Struct(fields) => fields.iter().all(|(_, ty)| ty.is_readable()),
            Self::Map(key, value) => key.is_readable() && value.is_readable(),
            Self::Other(_) => false,
            _ => true,
        }
    }

    /// The type a Kit statement sees in a column of this type.
    ///
    /// A type is [`SqlType::Other`], over which no step runs in DuckDB, unless
    /// DuckDB holds every value of it as the one kit value the host reads. A
    /// struct maps field by field, so a field of type `Other` leaves the other
    /// fields their types.
    pub fn sql_type(&self) -> SqlType {
        match self {
            Self::Boolean => SqlType::Bool,
            Self::TinyInt
            | Self::SmallInt
            | Self::Integer
            | Self::UTinyInt
            | Self::USmallInt
            | Self::UInteger => SqlType::Int { wide: false },
            Self::BigInt => SqlType::Int { wide: true },
            Self::Double => SqlType::Float,
            Self::Decimal { width, scale } if *width <= EXACT_DECIMAL_WIDTH => SqlType::Decimal {
                width: *width,
                scale: *scale,
            },
            Self::Varchar => SqlType::Text,
            Self::Date => SqlType::Date,
            Self::Time => SqlType::Time,
            Self::Timestamp => SqlType::Timestamp,
            Self::TimestampTz => SqlType::TimestampTz,
            Self::Struct(fields) => SqlType::Struct(
                fields
                    .iter()
                    .map(|(name, ty)| (Arc::from(name.as_str()), ty.sql_type()))
                    .collect(),
            ),
            // A FLOAT reads as its shortest text and not as its stored value.
            // A UBIGINT, a HUGEINT, a UHUGEINT, and a DECIMAL wider than kit's
            // decimals each read as an int, a decimal, or a float by size. A
            // comparison in DuckDB can disagree with kit's over any of them,
            // and no step runs over the other types in DuckDB.
            Self::Float
            | Self::HugeInt
            | Self::UBigInt
            | Self::UHugeInt
            | Self::Decimal { .. }
            | Self::Json
            | Self::TimestampS
            | Self::TimestampMs
            | Self::TimestampNs
            | Self::List(_)
            | Self::Array(..)
            | Self::Map(..)
            | Self::Other(_) => SqlType::Other,
        }
    }

    /// Whether a value of this type holds values a table row opens into, as a
    /// STRUCT, a MAP, or a JSON value does, or a list or an array of any of
    /// those or of lists.
    ///
    /// A list of scalars is not nested, since a grid cell's preview shows it
    /// whole.
    pub fn nested(&self) -> bool {
        match self {
            Self::Struct(_) | Self::Map(..) | Self::Json => true,
            Self::List(element) | Self::Array(element, _) => matches!(
                **element,
                Self::Struct(_) | Self::Map(..) | Self::Json | Self::List(_) | Self::Array(..)
            ),
            _ => false,
        }
    }

    /// This type as a table's header writes it after a column's name.
    ///
    /// DuckDB's text for a nested type spells the type of every part, which a
    /// header has no room for. A struct lists its field names alone, as in
    /// `STRUCT(name, tier)`, and a struct or a map inside a list, an array, or
    /// a map is the bare word `STRUCT` or `MAP`, so a list of structs is
    /// `STRUCT[]`. Every other part keeps the text `DESCRIBE` spells, such as
    /// `VARCHAR[]` or `DECIMAL(10,2)`.
    pub fn tag(&self) -> String {
        match self {
            Self::Struct(fields) => {
                let names: Vec<&str> = fields.iter().map(|(name, _)| name.as_str()).collect();
                format!("STRUCT({})", names.join(", "))
            },
            Self::Map(key, value) => format!("MAP({}, {})", key.bare(), value.bare()),
            _ => self.bare(),
        }
    }

    /// This type with each struct and map in it written as the bare word
    /// `STRUCT` or `MAP`, as [`Self::tag`] writes a part inside another type.
    fn bare(&self) -> String {
        match self {
            Self::Struct(_) => "STRUCT".to_string(),
            Self::Map(..) => "MAP".to_string(),
            Self::List(element) => format!("{}[]", element.bare()),
            Self::Array(element, size) => format!("{}[{size}]", element.bare()),
            _ => self.to_string(),
        }
    }
}

impl Display for DuckType {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Decimal { width, scale } => write!(f, "DECIMAL({width},{scale})"),
            Self::List(element) => write!(f, "{element}[]"),
            Self::Array(element, size) => write!(f, "{element}[{size}]"),
            Self::Map(key, value) => write!(f, "MAP({key}, {value})"),
            Self::Struct(fields) => {
                f.write_str("STRUCT(")?;
                for (i, (name, ty)) in fields.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "\"{}\" {ty}", name.replace('"', "\"\""))?;
                }
                f.write_str(")")
            },
            Self::Other(text) => f.write_str(text),
            scalar => {
                let spelling = SCALARS
                    .iter()
                    .find_map(|(spelling, ty)| (ty == scalar).then_some(*spelling))
                    .expect("SCALARS spells every type without parameters");
                f.write_str(spelling)
            },
        }
    }
}

impl Cursor<'_> {
    /// A type and any `[]` and `[size]` suffixes after it.
    fn ty(&mut self) -> Option<DuckType> {
        let mut ty = self.base()?;
        while self.eat("[") {
            ty = if self.eat("]") {
                DuckType::List(Box::new(ty))
            } else {
                let size = self.number()?;
                self.need("]")?;
                DuckType::Array(Box::new(ty), size)
            };
        }
        Some(ty)
    }

    /// A type with no suffix.
    ///
    /// A struct, map, or decimal is read part by part, and any other type is
    /// read as one run of text.
    fn base(&mut self) -> Option<DuckType> {
        if self.eat("STRUCT(") {
            return self.fields().map(DuckType::Struct);
        }
        if self.eat("MAP(") {
            let key = self.ty()?;
            self.need(", ")?;
            let value = self.ty()?;
            self.need(")")?;
            return Some(DuckType::Map(Box::new(key), Box::new(value)));
        }
        if self.eat("DECIMAL(") {
            let width = self.number()?;
            self.need(",")?;
            let scale = self.number()?;
            self.need(")")?;
            return Some(DuckType::Decimal { width, scale });
        }

        let start = self.at;
        self.skip_plain();
        let run = &self.text[start..self.at];
        if run.is_empty() {
            return None;
        }
        Some(
            match SCALARS.into_iter().find(|(spelling, _)| *spelling == run) {
                Some((_, scalar)) => scalar,
                None => DuckType::Other(run.to_string()),
            },
        )
    }

    /// A struct's fields, through its closing parenthesis.
    fn fields(&mut self) -> Option<Vec<(String, DuckType)>> {
        let mut fields = Vec::new();
        while !self.eat(")") {
            if !fields.is_empty() {
                self.need(", ")?;
            }
            let name = self.ident()?;
            self.need(" ")?;
            fields.push((name, self.ty()?));
        }
        Some(fields)
    }

    /// A field name, with the quotes of a quoted name taken off.
    fn ident(&mut self) -> Option<String> {
        if !self.eat("\"") {
            let end = self.rest().find(' ')?;
            let name = self.rest()[..end].to_string();
            self.at += end;
            return Some(name);
        }

        let mut name = String::new();
        loop {
            let end = self.rest().find('"')?;
            name.push_str(&self.rest()[..end]);
            self.at += end + 1;
            if !self.eat("\"") {
                return Some(name);
            }
            name.push('"');
        }
    }

    /// Advance over the text of a type read as one run.
    ///
    /// The run ends at the first `,`, `)`, or `[` outside parentheses and
    /// quotes, so `ENUM('a,b', 'c)')` and `TIMESTAMP WITH TIME ZONE` are each
    /// one run. A quoted text is stepped over whole. A doubled quote inside it
    /// needs no case of its own, because it reads as two adjacent quoted texts
    /// over the same characters.
    fn skip_plain(&mut self) {
        let mut depth = 0_usize;
        while let Some(&byte) = self.text.as_bytes().get(self.at) {
            match byte {
                b',' | b')' | b'[' if depth == 0 => return,
                b'(' => depth += 1,
                b')' => depth -= 1,
                b'\'' | b'"' => match self.rest()[1..].find(char::from(byte)) {
                    Some(close) => self.at += close + 1,
                    None => {
                        self.at = self.text.len();
                        return;
                    },
                },
                _ => {},
            }
            self.at += 1;
        }
    }

    /// A run of ASCII digits as a number.
    fn number<T: FromStr>(&mut self) -> Option<T> {
        let digits = self.rest().bytes().take_while(u8::is_ascii_digit).count();
        let number = self.rest()[..digits].parse().ok()?;
        self.at += digits;
        Some(number)
    }

    /// Step over `token`, or fail the read.
    fn need(&mut self, token: &str) -> Option<()> {
        self.eat(token).then_some(())
    }

    /// Step over `token` when the text continues with it.
    fn eat(&mut self, token: &str) -> bool {
        let found = self.rest().starts_with(token);
        if found {
            self.at += token.len();
        }
        found
    }

    fn rest(&self) -> &str {
        &self.text[self.at..]
    }
}

#[cfg(test)]
mod tests {
    use super::DuckType::{
        self, Array, BigInt, Decimal, Integer, List, Map, Other, Struct, TimestampTz, Varchar,
    };

    const TEXTS: [&str; 18] = [
        "BIGINT",
        "DECIMAL(10,2)",
        "TIMESTAMP WITH TIME ZONE",
        "VARCHAR[]",
        "INTEGER[3]",
        r#"STRUCT("name" VARCHAR, tier VARCHAR)"#,
        "MAP(INTEGER, STRUCT(x DECIMAL(2,1)[]))",
        r#"STRUCT("a b" INTEGER, "sel""q" INTEGER)"#,
        "ENUM('a,b', 'c)', 'it''s')",
        "STRUCT(q ENUM('a'))",
        "ENUM('a')[]",
        "UNION(num INTEGER)",
        "TIME WITH TIME ZONE",
        "STRUCT(a INTEGER",
        "",
        "STRUCT(q ENUM('c)', 'a,b'))[2][]",
        r#"UNION("a)" INTEGER)[]"#,
        "INTEGER)",
    ];

    /// Column types of a relation, nested and not, as a table's header tags
    /// them and its rows open them.
    const TAG_TEXTS: [&str; 10] = [
        r#"STRUCT("name" VARCHAR, tier VARCHAR, since VARCHAR)"#,
        "STRUCT(sku VARCHAR, qty INTEGER)[]",
        "VARCHAR[]",
        "JSON",
        "DECIMAL(10,2)",
        "MAP(VARCHAR, STRUCT(a INTEGER))",
        "INTEGER[3]",
        "STRUCT(a INTEGER)[][]",
        "TIMESTAMP WITH TIME ZONE",
        "UUID",
    ];

    fn list(element: DuckType) -> DuckType {
        List(Box::new(element))
    }

    fn other(text: &str) -> DuckType {
        Other(text.into())
    }

    fn struct_of<const N: usize>(fields: [(&str, DuckType); N]) -> DuckType {
        Struct(fields.map(|(name, ty)| (name.into(), ty)).into())
    }

    #[test]
    fn parse_reads_describe_spellings() {
        let tenths = Decimal { width: 2, scale: 1 };
        let quoted_enum = struct_of([("q", other("ENUM('c)', 'a,b')"))]);
        assert_eq!(
            TEXTS.map(DuckType::parse),
            [
                BigInt,
                Decimal {
                    width: 10,
                    scale: 2
                },
                TimestampTz,
                list(Varchar),
                Array(Box::new(Integer), 3),
                struct_of([("name", Varchar), ("tier", Varchar)]),
                Map(
                    Box::new(Integer),
                    Box::new(struct_of([("x", list(tenths))]))
                ),
                struct_of([("a b", Integer), ("sel\"q", Integer)]),
                other("ENUM('a,b', 'c)', 'it''s')"),
                struct_of([("q", other("ENUM('a')"))]),
                list(other("ENUM('a')")),
                other("UNION(num INTEGER)"),
                other("TIME WITH TIME ZONE"),
                other("STRUCT(a INTEGER"),
                other(""),
                list(Array(Box::new(quoted_enum), 2)),
                list(other(r#"UNION("a)" INTEGER)"#)),
                other("INTEGER)"),
            ]
        );
    }

    #[test]
    fn readable_swaps_unknown_types_for_varchar() {
        let texts = [
            "STRUCT(id INTERVAL, n INTEGER)",
            "ENUM('a', 'b')[]",
            "MAP(BLOB, UUID)",
            "VARCHAR[]",
            "MAP(VARCHAR, INTERVAL[2])",
        ];
        let expected = [
            (r#"STRUCT("id" VARCHAR, "n" INTEGER)"#, false),
            ("VARCHAR[]", false),
            ("MAP(VARCHAR, VARCHAR)", false),
            ("VARCHAR[]", true),
            ("MAP(VARCHAR, VARCHAR[2])", false),
        ];
        assert_eq!(
            texts.map(|text| {
                let ty = DuckType::parse(text);
                (ty.readable().to_string(), ty.is_readable())
            }),
            expected.map(|(text, readable)| (text.to_string(), readable))
        );
    }

    #[test]
    fn display_reparses_to_the_same_type() {
        assert_eq!(
            TEXTS.map(|text| DuckType::parse(&DuckType::parse(text).to_string())),
            TEXTS.map(DuckType::parse)
        );
    }

    #[test]
    fn a_nested_type_tags_in_the_short_form() {
        assert_eq!(
            TAG_TEXTS.map(|text| DuckType::parse(text).tag()),
            [
                "STRUCT(name, tier, since)",
                "STRUCT[]",
                "VARCHAR[]",
                "JSON",
                "DECIMAL(10,2)",
                "MAP(VARCHAR, STRUCT)",
                "INTEGER[3]",
                "STRUCT[][]",
                "TIMESTAMP WITH TIME ZONE",
                "UUID",
            ]
        );
    }

    /// A STRUCT, a MAP, and a JSON value are nested, and so is a list or an
    /// array of any of them or of lists, while a list of scalars is not.
    #[test]
    fn a_scalar_list_is_not_nested() {
        assert_eq!(
            TAG_TEXTS.map(|text| DuckType::parse(text).nested()),
            [
                true, true, false, true, false, true, false, true, false, false
            ],
        );
    }
}
