//! Reads CSV and TSV text into a [`Doc`] whose records are its rows.
//!
//! The cells follow RFC 4180. Each column takes the one kind most of its
//! cells parse as, so a stray cell such as `n/a` in a number column stays a
//! string, which a numeric comparison then skips and counts.
//!
//! One number with a leading zero or a leading `+` makes its whole column
//! text, so an identifier such as the postal code `00123` or the phone number
//! `+15550100` keeps each of its characters. A minus sign marks nothing, so a
//! column of negative amounts stays numeric.

use crate::{
    doc::{Doc, DocBuilder, DocColumn, DocError, Format, after_bom, check_size},
    temporal::Temporal,
    value::{Kind, Scalar},
};
use rust_decimal::Decimal;
use std::{borrow::Cow, collections::HashSet, iter, ops::Range, str::FromStr, sync::Arc};

pub mod chunk;

/// The share of a column's cells, in tenths, that must parse as a kind for
/// the column to take that kind.
const INFER_TENTHS: usize = 9;

/// The bytes [`detect_delimiter`] weighs, in the order that breaks a tie
/// between them.
const DELIMITERS: [u8; 4] = *b",\t;|";

/// How many lines that hold bytes [`detect_delimiter`] reads from the top
/// of a text.
const SAMPLE_LINES: usize = 10;

/// How a CSV text lays out its cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CsvOptions {
    /// The byte between cells, `,` for CSV and a tab for TSV.
    pub delimiter: u8,
    /// Whether the first row names the columns rather than holding a record.
    pub header: bool,
}

/// One cell as the text spells it.
struct Cell<'a> {
    /// The cell as written, its quotes included.
    span: Range<usize>,
    /// The cell's text, with its quotes read.
    content: Cow<'a, str>,
    quoted: bool,
}

/// The cells of one line, a record or the header.
struct Row<'a> {
    span: Range<usize>,
    cells: Vec<Cell<'a>>,
}

/// Splits a text into rows of cells, one row at a time.
struct Scanner<'a> {
    text: &'a str,
    delimiter: u8,
    /// The offset the next row is read from.
    at: usize,
}

/// What a cell's text reads as, before its column's kind decides what the
/// cell holds.
enum Read {
    Int(i64),
    Decimal(Decimal),
    Date(Temporal),
    Bool(bool),
}

/// The count of a column's cells that read as each kind, which decides the
/// column's kind.
#[derive(Default)]
struct Tally {
    cells: usize,
    ints: usize,
    decimals: usize,
    dates: usize,
    bools: usize,
    /// Whether a cell is a [`marked`] number.
    marked: bool,
}

impl Default for CsvOptions {
    fn default() -> CsvOptions {
        CsvOptions {
            delimiter: b',',
            header: true,
        }
    }
}

impl<'a> Scanner<'a> {
    /// Reads the next row, past each line that holds no bytes, or answers `None`
    /// at the end of the text.
    ///
    /// The scanner then stands past the row's line break.
    fn row(&mut self) -> Option<Result<Row<'a>, DocError>> {
        let bytes = self.text.as_bytes();
        while let Some(next) = blank_line(bytes, self.at) {
            self.at = next;
        }
        if self.at >= bytes.len() {
            return None;
        }

        let start = self.at;
        let mut cells = Vec::new();
        loop {
            let (cell, end) = match cell(self.text, self.at, self.delimiter) {
                Ok(read) => read,
                Err(error) => return Some(Err(error)),
            };
            cells.push(cell);
            self.at = end;
            if bytes.get(self.at) != Some(&self.delimiter) {
                break;
            }
            self.at += 1;
        }

        let end = cells.last().map_or(start, |cell| cell.span.end);
        if bytes.get(self.at) == Some(&b'\n') {
            self.at += 1;
        }
        Some(Ok(Row {
            span: start..end,
            cells,
        }))
    }
}

impl Tally {
    /// The first of int, decimal, date, and bool that most of the cells read
    /// as, with ints counting toward decimal, else string.
    ///
    /// One [`marked`] cell makes it string, whatever the other cells read as.
    fn kind(&self) -> Kind {
        if self.marked {
            return Kind::String;
        }

        let most = |count: usize| self.cells > 0 && count * 10 >= self.cells * INFER_TENTHS;
        if most(self.ints) {
            Kind::Int
        } else if most(self.ints + self.decimals) {
            Kind::Decimal
        } else if most(self.dates) {
            Kind::Date
        } else if most(self.bools) {
            Kind::Bool
        } else {
            Kind::String
        }
    }
}

/// Reads `text`, the file `name`, into a document whose default records are
/// its data rows.
///
/// Each data row is a record of its cells under their columns' names. An
/// empty unquoted cell is null, and a cell that parses as its column's kind
/// holds that value. Any other cell holds its text as a string. A row longer
/// than the header names its extra cells by position, and a shorter row lacks
/// its last fields, which read as missing.
///
/// A byte order mark at the start of the text, which spreadsheets write into
/// their exports, belongs to no cell.
///
/// A quote still open at the end of the text is an error at the quote. So is
/// a text past 4 GiB, and a delimiter that is not one ASCII character.
pub fn parse(name: &str, text: Arc<str>, options: CsvOptions) -> Result<Arc<Doc>, DocError> {
    check(&text, options)?;
    let rows = scan(&text, options.delimiter)?;
    let (header, data) = match (options.header, rows.split_first()) {
        (true, Some((first, rest))) => (Some(first), rest),
        _ => (None, &rows[..]),
    };
    let columns = {
        let mut tallies = Vec::new();
        for row in data {
            tally(&mut tallies, row);
        }
        doc_columns(&header.map(header_cells).unwrap_or_default(), &tallies)
    };

    let mut builder = DocBuilder::new(name, Arc::clone(&text));
    builder.set_format(Format::Delimited(options.delimiter));
    builder.open_list(None, 0);
    for row in data {
        add_row(&mut builder, row, &columns);
    }
    builder.close(text.len());
    builder.set_columns(columns);
    Ok(builder.finish())
}

/// The content of `text`, one cell as a CSV text spells it, as [`parse`]
/// reads the cell.
///
/// A quoted cell loses its quotes, each `""` inside them reads as one `"`,
/// and the text after the closing quote joins the content. An unquoted cell
/// reads as written, and so does a quoted one whose quote never closes.
pub fn content(text: &str) -> Cow<'_, str> {
    if !text.starts_with('"') {
        return Cow::Borrowed(text);
    }
    match quoted(text, 0) {
        Ok((content, after)) => joined(content, &text[after..]),
        Err(_) => Cow::Borrowed(text),
    }
}

/// The content of each cell in the first row of `text`, the header of a file that has
/// one, and the text from that row's line break on.
///
/// An empty or a repeated name stays as it is, where [`parse`] gives the column another
/// one. The answer is `None` for a text of no row, and for a row with a quote that never
/// closes.
pub(crate) fn first_row(text: &str, delimiter: u8) -> Option<(Vec<Cow<'_, str>>, &str)> {
    let mut scanner = Scanner {
        text,
        delimiter,
        at: after_bom(text),
    };
    let row = scanner.row()?.ok()?;
    let rest = &text[row.span.end..];
    let cells = row.cells.into_iter().map(|cell| cell.content);
    Some((cells.collect(), rest))
}

/// `value` spelled as one cell of a CSV text whose cells `delimiter` splits,
/// so that the cell's [`content`] is `value` again.
///
/// The cell follows RFC 4180. A value that holds the delimiter, a double
/// quote, a carriage return, or a line feed is wrapped in double quotes with
/// each quote inside it doubled. Any other value stands bare, as written, and
/// an empty value spells an empty cell.
pub fn field(value: &str, delimiter: char) -> Cow<'_, str> {
    if !value.contains([delimiter, '"', '\r', '\n']) {
        return Cow::Borrowed(value);
    }
    Cow::Owned(format!("\"{}\"", value.replace('"', "\"\"")))
}

/// The byte that splits the cells of `text`, a file named `.csv` that may
/// stand its cells apart by tabs, semicolons, or pipes rather than commas.
///
/// The first 10 lines that hold bytes decide, a byte order mark aside. Each of
/// `,`, tab, `;`, and `|` counts on each line, outside double quotes. A byte
/// stands when its count is the same on every line and above 0, so a decimal
/// comma in a semicolon file does not stand. The byte that stands with the
/// highest count wins, the earlier of that order on a tie, and `,` wins when
/// none stands.
pub fn detect_delimiter(text: &str) -> u8 {
    let lines = delimiter_counts(text);
    let first = lines.first().copied().unwrap_or_default();
    let mut found: Option<(u8, usize)> = None;
    for (i, delimiter) in DELIMITERS.into_iter().enumerate() {
        let count = first[i];
        let agreed = count > 0 && lines.iter().all(|counts| counts[i] == count);
        if agreed && found.is_none_or(|(_, most)| count > most) {
            found = Some((delimiter, count));
        }
    }
    found.map_or(b',', |(delimiter, _)| delimiter)
}

/// The count of each of [`DELIMITERS`] outside double quotes on each of the
/// first [`SAMPLE_LINES`] lines of `text` that hold bytes.
///
/// Lines split as [`scan`] splits rows, so a line break inside quotes stays
/// in its line.
fn delimiter_counts(text: &str) -> Vec<[usize; DELIMITERS.len()]> {
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    let mut at = after_bom(text);
    while at < bytes.len() && lines.len() < SAMPLE_LINES {
        if let Some(next) = blank_line(bytes, at) {
            at = next;
            continue;
        }

        let mut counts = [0; DELIMITERS.len()];
        let mut quoted = false;
        while let Some(&byte) = bytes.get(at) {
            at += 1;
            match byte {
                b'"' => quoted = !quoted,
                b'\n' if !quoted => break,
                _ if quoted => {},
                _ => {
                    if let Some(i) = DELIMITERS.iter().position(|&delimiter| delimiter == byte) {
                        counts[i] += 1;
                    }
                },
            }
        }
        lines.push(counts);
    }
    lines
}

/// Refuses a text past the size a document holds, and a delimiter that is not
/// one ASCII character.
fn check(text: &str, options: CsvOptions) -> Result<(), DocError> {
    check_size(text)?;
    if !options.delimiter.is_ascii() {
        return Err(DocError::at(
            text,
            0,
            "the delimiter must be one ASCII character",
        ));
    }
    Ok(())
}

/// Splits `text` into rows of cells, skipping each line that holds no bytes and
/// the byte order mark that can start the text.
fn scan(text: &str, delimiter: u8) -> Result<Vec<Row<'_>>, DocError> {
    let mut scanner = Scanner {
        text,
        delimiter,
        at: after_bom(text),
    };
    iter::from_fn(|| scanner.row()).collect()
}

/// The offset past the line at `at` when it holds no bytes, or `None`.
fn blank_line(bytes: &[u8], at: usize) -> Option<usize> {
    match bytes[at..] {
        [b'\n', ..] => Some(at + 1),
        [b'\r', b'\n', ..] => Some(at + 2),
        _ => None,
    }
}

/// Reads the cell at `at`, and returns it with the offset of what ends it, a
/// delimiter, a line break, or the end of the text.
///
/// Text after a quoted cell's closing quote joins its content, up to the
/// delimiter or the line break.
fn cell(text: &str, at: usize, delimiter: u8) -> Result<(Cell<'_>, usize), DocError> {
    let bytes = text.as_bytes();
    if bytes.get(at) != Some(&b'"') {
        let end = cell_end(bytes, at, delimiter);
        let span = at..drop_return(bytes, at, end);
        let cell = Cell {
            content: Cow::Borrowed(&text[span.clone()]),
            span,
            quoted: false,
        };
        return Ok((cell, end));
    }

    let (content, after) = quoted(text, at)?;
    let end = cell_end(bytes, after, delimiter);
    let span_end = drop_return(bytes, after, end);
    let content = joined(content, &text[after..span_end]);
    let cell = Cell {
        span: at..span_end,
        content,
        quoted: true,
    };
    Ok((cell, end))
}

/// The offset of the next delimiter or line break from `at`, or the end of
/// the text.
fn cell_end(bytes: &[u8], at: usize, delimiter: u8) -> usize {
    bytes[at..]
        .iter()
        .position(|&byte| byte == delimiter || byte == b'\n')
        .map_or(bytes.len(), |i| at + i)
}

/// `end`, moved back over a `\r` that stands before a line break, which no
/// cell keeps.
fn drop_return(bytes: &[u8], start: usize, end: usize) -> usize {
    if end > start && bytes[end - 1] == b'\r' && bytes.get(end) == Some(&b'\n') {
        end - 1
    } else {
        end
    }
}

/// Reads the quoted text that opens at `open`, up to the `"` that closes it,
/// where `""` stands for one quote, and returns its content and the offset
/// past the closing quote.
fn quoted(text: &str, open: usize) -> Result<(Cow<'_, str>, usize), DocError> {
    let bytes = text.as_bytes();
    let mut doubled: Option<String> = None;
    let mut piece = open + 1;
    loop {
        let Some(quote) = bytes[piece..]
            .iter()
            .position(|&byte| byte == b'"')
            .map(|i| piece + i)
        else {
            return Err(DocError::at(text, open, "this quote is never closed"));
        };
        if bytes.get(quote + 1) != Some(&b'"') {
            let content = match doubled {
                None => Cow::Borrowed(&text[piece..quote]),
                Some(mut content) => {
                    content.push_str(&text[piece..quote]);
                    Cow::Owned(content)
                },
            };
            return Ok((content, quote + 1));
        }
        doubled
            .get_or_insert_with(String::new)
            .push_str(&text[piece..=quote]);
        piece = quote + 2;
    }
}

/// A quoted cell's `content` with `rest`, the text between its closing quote
/// and the delimiter or line break that ends it, joined to its end.
fn joined<'a>(content: Cow<'a, str>, rest: &str) -> Cow<'a, str> {
    match rest {
        "" => content,
        rest => Cow::Owned(content.into_owned() + rest),
    }
}

/// The column name in each cell of the header row, with the cell's bytes.
///
/// An empty or repeated name reads as `column<N>` by its position from 1.
fn header_cells(header: &Row<'_>) -> Vec<(Arc<str>, Range<usize>)> {
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    for (i, cell) in header.cells.iter().enumerate() {
        let name = &*cell.content;
        let name = if name.is_empty() || !seen.insert(name) {
            column(i)
        } else {
            Arc::from(name)
        };
        names.push((name, cell.span.clone()));
    }
    names
}

/// The name of the column at index `i`, `column1` for the first.
fn column(i: usize) -> Arc<str> {
    Arc::from(format!("column{}", i + 1))
}

/// Counts the cells of the data row `row` that are not null, each in the tally
/// of its column.
///
/// A column that no row before it reached takes a fresh tally.
fn tally(tallies: &mut Vec<Tally>, row: &Row<'_>) {
    if tallies.len() < row.cells.len() {
        tallies.resize_with(row.cells.len(), Tally::default);
    }

    for (cell, tally) in row.cells.iter().zip(tallies) {
        if is_null(cell) {
            continue;
        }
        tally.cells += 1;
        tally.marked |= marked(&cell.content);
        match read(&cell.content) {
            Some(Read::Int(_)) => tally.ints += 1,
            Some(Read::Decimal(_)) => tally.decimals += 1,
            Some(Read::Date(_)) => tally.dates += 1,
            Some(Read::Bool(_)) => tally.bools += 1,
            None => {},
        }
    }
}

/// The columns of a table with the [`header_cells`] `header`, whose data rows
/// count up to `tallies`.
///
/// There are as many as the longer of the two. A column past the header takes
/// the name `column<N>` by its position from 1 and spans the empty range at the
/// start of the text. A column that no data row reaches is text.
fn doc_columns(header: &[(Arc<str>, Range<usize>)], tallies: &[Tally]) -> Vec<DocColumn> {
    (0..header.len().max(tallies.len()))
        .map(|i| {
            let (name, span) = header.get(i).cloned().unwrap_or_else(|| (column(i), 0..0));
            let kind = tallies.get(i).map_or(Kind::String, Tally::kind);
            DocColumn { name, span, kind }
        })
        .collect()
}

/// Adds the data row `row` as a default record, each cell the field of its
/// column, read as the column's kind.
fn add_row(builder: &mut DocBuilder, row: &Row<'_>, columns: &[DocColumn]) {
    let record = builder.open_record(None, row.span.start);
    builder.mark_record(record);
    for (cell, column) in row.cells.iter().zip(columns) {
        let value = value(cell, column.kind);
        builder.scalar(Some(&column.name), cell.span.clone(), value);
    }
    builder.close(row.span.end);
}

/// The value a data cell holds in a column of `kind`.
fn value<'a>(cell: &'a Cell<'_>, kind: Kind) -> Scalar<'a> {
    if is_null(cell) {
        return Scalar::Null;
    }
    match (kind, read(&cell.content)) {
        (Kind::Int, Some(Read::Int(value))) => Scalar::Int(value),
        (Kind::Decimal, Some(Read::Int(value))) => Scalar::Decimal(Decimal::from(value)),
        (Kind::Decimal, Some(Read::Decimal(value))) => Scalar::Decimal(value),
        (Kind::Date, Some(Read::Date(value))) => Scalar::Temporal(value),
        (Kind::Bool, Some(Read::Bool(value))) => Scalar::Bool(value),
        _ => Scalar::Str(&cell.content),
    }
}

/// Whether a cell is null, as an empty cell with no quotes is.
fn is_null(cell: &Cell<'_>) -> bool {
    !cell.quoted && cell.content.is_empty()
}

/// Whether `text` is a number with a leading `+` or a leading zero, such as
/// `+1.50`, `00123`, or `-007`.
///
/// A zero leads only where another digit follows it, so `0` and `0.50` have no
/// leading zero.
fn marked(text: &str) -> bool {
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let plus = text.starts_with('+');
    let zero_led = matches!(unsigned.as_bytes(), [b'0', b'0'..=b'9', ..]);

    (plus || zero_led)
        && match unsigned.split_once('.') {
            Some((whole, fraction)) => is_digits(whole) && is_digits(fraction),
            None => is_digits(unsigned),
        }
}

/// What `text` reads as, or `None` when it reads as no kind but a string.
///
/// An int is `-?[0-9]+` that fits an `i64`. A decimal is `-?[0-9]+.[0-9]+`, or
/// an integer past 64 bits that a decimal's 28 digits hold. A date, a time, or
/// a timestamp reads as [`Temporal::parse`] reads it, and a bool is `true` or
/// `false`.
fn read(text: &str) -> Option<Read> {
    let unsigned = text.strip_prefix('-').unwrap_or(text);
    if is_digits(unsigned) {
        return match text.parse() {
            Ok(value) => Some(Read::Int(value)),
            Err(_) => Decimal::from_str(text).ok().map(Read::Decimal),
        };
    }
    if let Some((whole, fraction)) = unsigned.split_once('.')
        && is_digits(whole)
        && is_digits(fraction)
    {
        return Decimal::from_str(text).ok().map(Read::Decimal);
    }
    if let Some(value) = Temporal::parse(text) {
        return Some(Read::Date(value));
    }
    match text {
        "true" => Some(Read::Bool(true)),
        "false" => Some(Read::Bool(false)),
        _ => None,
    }
}

fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::{CsvOptions, content, detect_delimiter, field, parse};
    use crate::{
        doc::{Doc, DocError},
        fixtures::SALES,
        value::{Kind, Value},
    };
    use rust_decimal::Decimal;
    use std::{ops::Range, str::FromStr, sync::Arc};

    fn read(text: &str, options: CsvOptions) -> Arc<Doc> {
        parse("test.csv", Arc::from(text), options).expect("the text parses")
    }

    /// The value of the field `name` of data row `row`.
    fn cell(doc: &Arc<Doc>, row: i64, name: &str) -> Option<Value> {
        Value::from(doc.root()).index(row)?.field(name)
    }

    /// The name and the kind of each column.
    fn columns(doc: &Doc) -> Vec<(String, Kind)> {
        doc.columns()
            .iter()
            .map(|column| (column.name.to_string(), column.kind))
            .collect()
    }

    fn text(value: &str) -> Value {
        Value::Str(Arc::from(value))
    }

    #[test]
    fn columns_infer_their_kinds() {
        let doc = read(SALES, CsvOptions::default());
        let expected = [
            ("order_id", Kind::Int),
            ("date", Kind::Date),
            ("region", Kind::String),
            ("product", Kind::String),
            ("qty", Kind::Int),
            ("revenue", Kind::Decimal),
            ("rep", Kind::String),
        ]
        .map(|(name, kind)| (name.to_string(), kind));

        assert_eq!((columns(&doc), doc.record_count()), (expected.to_vec(), 10));
    }

    #[test]
    fn a_stray_cell_stays_a_string_in_a_typed_column() {
        let doc = read(
            &SALES.replace(",stoat tee,6,", ",stoat tee,n/a,"),
            CsvOptions::default(),
        );

        assert_eq!(
            (
                columns(&doc)[4].clone(),
                cell(&doc, 0, "qty"),
                cell(&doc, 1, "qty")
            ),
            (
                ("qty".to_string(), Kind::Int),
                Some(text("n/a")),
                Some(Value::Int(9))
            ),
        );
    }

    #[test]
    fn a_plus_sign_or_a_leading_zero_makes_a_column_text() {
        let doc = read(
            "a,b,c,d,e\n007,-5,+5,0.5,0\n1,6,7,0.50,10\n",
            CsvOptions::default(),
        );
        let expected = [
            ("a", Kind::String),
            ("b", Kind::Int),
            ("c", Kind::String),
            ("d", Kind::Decimal),
            ("e", Kind::Int),
        ]
        .map(|(name, kind)| (name.to_string(), kind));

        assert_eq!(
            (columns(&doc), cell(&doc, 0, "a")),
            (expected.to_vec(), Some(text("007"))),
        );
    }

    /// The nine cells below it give the column their kind, unless the first
    /// cell is a number with a leading `+` or a leading zero.
    #[test]
    fn one_marked_number_in_ten_makes_a_column_text() {
        let kind = |first: &str, below: &str| {
            let rows = format!("a\n{first}\n{}", format!("{below}\n").repeat(9));
            columns(&read(&rows, CsvOptions::default()))[0].1
        };
        let marked = ["+5", "+0.5", "007", "-007", "00.5", "\"007\""];
        let plain = [
            "0", "0.5", "-5", "-0.5", "-", "+x", "-1.x", "-x.1", "+1.x", "+x.1", "00.1.2", "0x1F",
            "00:30",
        ];

        assert_eq!(marked.map(|first| kind(first, "1")), [Kind::String; 6]);
        assert_eq!(plain.map(|first| kind(first, "1")), [Kind::Int; 13]);
        assert_eq!(kind("+5", "2026-01-02"), Kind::String);
    }

    #[test]
    fn an_empty_cell_is_null_and_a_quoted_empty_cell_is_a_string() {
        let doc = read("a,b\n,\"\"\n7,x\n", CsvOptions::default());

        assert_eq!(
            (
                cell(&doc, 0, "a"),
                cell(&doc, 0, "b"),
                columns(&doc)[0].clone()
            ),
            (
                Some(Value::Null),
                Some(text("")),
                ("a".to_string(), Kind::Int)
            ),
        );
    }

    #[test]
    fn a_short_row_misses_its_last_fields() {
        let doc = read("a,b,rep\n1,2,x\n3,4\n", CsvOptions::default());

        assert_eq!(
            (
                cell(&doc, 0, "rep"),
                cell(&doc, 1, "b"),
                cell(&doc, 1, "rep")
            ),
            (Some(text("x")), Some(Value::Int(4)), None),
        );
    }

    #[test]
    fn a_long_row_grows_the_header() {
        let doc = read("a,b\n1,2,3\n4,5\n", CsvOptions::default());

        assert_eq!(
            (columns(&doc), cell(&doc, 0, "column3")),
            (
                vec![
                    ("a".to_string(), Kind::Int),
                    ("b".to_string(), Kind::Int),
                    ("column3".to_string(), Kind::Int),
                ],
                Some(Value::Int(3)),
            ),
        );
    }

    #[test]
    fn quotes_carry_delimiters_newlines_and_doubled_quotes() {
        let doc = read(
            "name,note\nx,\"a, b\nc \"\"d\"\"\"\ny,plain\nz,\"q\"tail\n",
            CsvOptions::default(),
        );

        assert_eq!(
            (
                doc.record_count(),
                cell(&doc, 0, "note"),
                cell(&doc, 1, "note"),
                cell(&doc, 2, "note")
            ),
            (
                3,
                Some(text("a, b\nc \"d\"")),
                Some(text("plain")),
                Some(text("qtail"))
            ),
        );
    }

    #[test]
    fn a_tab_delimits_a_tsv() {
        let options = CsvOptions {
            delimiter: b'\t',
            ..CsvOptions::default()
        };
        let doc = read("a\tb\n1\tx, y\n", options);

        assert_eq!(
            (cell(&doc, 0, "a"), cell(&doc, 0, "b")),
            (Some(Value::Int(1)), Some(text("x, y"))),
        );
    }

    #[test]
    fn header_false_names_columns_by_position() {
        let options = CsvOptions {
            header: false,
            ..CsvOptions::default()
        };
        let doc = read("1,x\n2,y\n", options);

        assert_eq!(
            (columns(&doc), doc.record_count(), cell(&doc, 1, "column2")),
            (
                vec![
                    ("column1".to_string(), Kind::Int),
                    ("column2".to_string(), Kind::String)
                ],
                2,
                Some(text("y")),
            ),
        );
    }

    #[test]
    fn cells_span_their_source_text() {
        let doc = read("a,b\r\n\"q, r\",144.00\r\n\r\n2,x\n", CsvOptions::default());
        let first = doc.root().at(0).expect("a first row");
        let texts = ["a", "b"].map(|name| first.child(name).map(|cell| cell.text().to_string()));
        let lines: Vec<u32> = doc.records().map(|record| record.line()).collect();
        let headers: Vec<Range<usize>> = doc
            .columns()
            .iter()
            .map(|column| column.span.clone())
            .collect();

        assert_eq!(
            (texts, lines, headers),
            (
                [Some("\"q, r\"".to_string()), Some("144.00".to_string())],
                vec![2, 4],
                vec![0..1, 2..3],
            ),
        );
    }

    #[test]
    fn an_open_quote_is_an_error_at_its_start() {
        let error = parse(
            "test.csv",
            Arc::from("a,b\n1,\"open\n2,3\n"),
            CsvOptions::default(),
        )
        .err();

        assert_eq!(
            error,
            Some(DocError {
                line: 2,
                column: 3,
                message: "this quote is never closed".to_string(),
            }),
        );
    }

    #[test]
    fn ints_count_toward_a_decimal_column() {
        let doc = read("a,b\n1,true\n2.5,false\n", CsvOptions::default());
        let first = cell(&doc, 0, "a");

        assert_eq!(
            (
                columns(&doc),
                first.as_ref().map(Value::kind),
                first,
                cell(&doc, 0, "b")
            ),
            (
                vec![
                    ("a".to_string(), Kind::Decimal),
                    ("b".to_string(), Kind::Bool)
                ],
                Some(Kind::Decimal),
                Some(Value::Int(1)),
                Some(Value::Bool(true)),
            ),
        );
    }

    /// An integer too long for a decimal stays a string.
    #[test]
    fn an_integer_past_64_bits_is_a_decimal() {
        let wide = ["99999999999999999999", "-99999999999999999999"];
        let long = "9".repeat(30);
        let rows = format!("n,low,long\n1,-1,1\n{},{},{long}\n", wide[0], wide[1]);
        let doc = read(&rows, CsvOptions::default());
        let [n, low] =
            wide.map(|digits| Value::Decimal(Decimal::from_str(digits).expect("a decimal")));

        assert_eq!(
            (
                columns(&doc),
                ["n", "low", "long"].map(|name| cell(&doc, 1, name))
            ),
            (
                vec![
                    ("n".to_string(), Kind::Decimal),
                    ("low".to_string(), Kind::Decimal),
                    ("long".to_string(), Kind::String),
                ],
                [Some(n), Some(low), Some(text(&long))],
            ),
        );
    }

    #[test]
    fn an_empty_or_repeated_header_name_takes_its_position() {
        let doc = read("a,,a\n1,2,3\n", CsvOptions::default());
        let names: Vec<String> = columns(&doc).into_iter().map(|(name, _)| name).collect();

        assert_eq!(names, ["a", "column2", "column3"]);
    }

    #[test]
    fn a_byte_order_mark_belongs_to_no_cell() {
        let headless = CsvOptions {
            header: false,
            ..CsvOptions::default()
        };
        let docs = [
            read("\u{feff}\"id, no\",name\n1,a\n", CsvOptions::default()),
            read("\u{feff}1,a\n2,b\n", headless),
        ];

        assert_eq!(
            docs.map(|doc| columns(&doc)),
            [["id, no", "name"], ["column1", "column2"]].map(|[int, string]| vec![
                (int.to_string(), Kind::Int),
                (string.to_string(), Kind::String),
            ]),
        );
    }

    #[test]
    fn a_delimiter_past_ascii_is_an_error() {
        let options = CsvOptions {
            delimiter: 0xc3,
            ..CsvOptions::default()
        };

        assert_eq!(
            parse("test.csv", Arc::from("a"), options)
                .err()
                .map(|error| error.message),
            Some("the delimiter must be one ASCII character".to_string()),
        );
    }

    #[test]
    fn a_quoted_number_cell_prints_bare() {
        let doc = read("id,n\n1,\"12\"\n", CsvOptions::default());
        let shown = |name| cell(&doc, 0, name).map(|value| value.to_string());

        assert_eq!(
            (shown("id"), shown("n"), cell(&doc, 0, "n")),
            (
                Some("1".to_string()),
                Some("12".to_string()),
                Some(Value::Int(12))
            ),
        );
    }

    #[test]
    fn content_unescapes_doubled_quotes() {
        assert_eq!(
            [
                content("\"a \"\"b\"\"\""),
                content("\"q\"tail"),
                content("12"),
                content("\"open"),
            ],
            ["a \"b\"", "qtail", "12", "\"open"],
        );
    }

    #[test]
    fn field_quotes_only_when_needed() {
        assert_eq!(
            [
                field("a", ','),
                field("a,b", ','),
                field("a\tb", '\t'),
                field("a\tb", ','),
                field("say \"hi\"", ','),
                field("two\nlines", ','),
                field("cr\r", ','),
                field("", ','),
            ],
            [
                "a",
                "\"a,b\"",
                "\"a\tb\"",
                "a\tb",
                "\"say \"\"hi\"\"\"",
                "\"two\nlines\"",
                "\"cr\r\"",
                "",
            ],
        );
    }

    /// Each value reads back from its field, as the field's content and as
    /// the one cell of a row.
    #[test]
    fn a_field_reads_back_as_its_value() {
        let values = [
            "a,b",
            "say \"hi\"",
            "\"open",
            "two\nlines",
            "plain",
            " padded ",
        ];
        let read_back = values.map(|value| {
            let field = field(value, ',');
            let doc = read(&format!("v\n{field}\n"), CsvOptions::default());
            (content(&field).into_owned(), cell(&doc, 0, "v"))
        });

        assert_eq!(
            read_back,
            values.map(|value| (value.to_string(), Some(text(value)))),
        );
    }

    /// A comma, a tab, a semicolon, and a pipe file each read by their own
    /// byte, and a file of one column by a comma. A delimiter inside quotes
    /// does not count, a quoted line break stays in its line, and a comma
    /// whose count differs between lines does not stand. The higher count
    /// wins, the earlier byte on a tie, and neither a blank line nor a line
    /// past the tenth counts. A line that holds a byte order mark alone is a
    /// blank one.
    #[test]
    fn the_delimiter_is_the_one_every_line_agrees_on() {
        let past_ten = format!("{}x\n", "a;b\n".repeat(10));
        let texts = [
            SALES,
            "a\tb\n1\t2\n",
            "a;b\n1;2\n",
            "a|b\n1|2\n",
            "one column\n",
            "a;b\n\"x,y\";2\n",
            "a;b\n\"x;y\";2\n",
            "a;b\n\"x\ny\";2\n",
            "id;price, eur\n1;2\n",
            "a|b|c;d\n1|2|3;4\n",
            "a,b;c\n1,2;3\n",
            "a;b\n\n\r\n1;2\n",
            &past_ten,
            "\u{feff}\na;b\n1;2\n",
        ];

        assert_eq!(
            texts.map(detect_delimiter),
            [
                b',', b'\t', b';', b'|', b',', b';', b';', b';', b';', b'|', b',', b';', b';', b';'
            ],
        );
    }
}
