//! Writes the rows a query's `into` sends to a file, as the text of the file's
//! format, which the caller previews and then writes through its host.

use crate::{
    diag::{Code, Diagnostic},
    doc::{
        Format, after_bom, csv,
        json::{self, Dialect},
    },
    edit, mutate,
    plan::IntoMode,
    shape,
    source::Row,
    span::Span,
    value::{Kind, Value},
};
use std::{
    borrow::Borrow,
    collections::HashMap,
    fmt::{self, Write as _},
    sync::Arc,
};

/// The format of a file an `into` writes, which the file's extension gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileFormat {
    Json,
    Ndjson,
    Csv,
}

impl FileFormat {
    /// The format that the extension of `path` gives in either letter case, or
    /// `None` for any other path.
    pub fn of(path: &str) -> Option<FileFormat> {
        let (_, extension) = path.rsplit_once('.')?;
        [
            ("json", FileFormat::Json),
            ("ndjson", FileFormat::Ndjson),
            ("csv", FileFormat::Csv),
        ]
        .into_iter()
        .find_map(|(name, format)| extension.eq_ignore_ascii_case(name).then_some(format))
    }
}

/// The text an `into` a file writes, one spelled record per entry of
/// `records`, and for a CSV file the header's `columns`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileOutput {
    /// The path as the query writes it, which the caller resolves.
    pub path: Arc<str>,
    pub format: FileFormat,
    pub mode: IntoMode,
    /// The span of the option that sets `mode`, if the `into` holds one.
    pub mode_at: Option<Span>,
    /// The span of the `into` step, which marks an error the write meets.
    pub step: Span,
    /// The names of a CSV file's columns, the fields of its first record in their
    /// order.
    ///
    /// It is empty for a CSV file of no record and for a file of another format.
    pub columns: Vec<Arc<str>>,
    /// Each record in the file's format, with no line break at its end.
    ///
    /// A record of a JSON or an NDJSON file is one line. One of a CSV file can
    /// hold line breaks in its quoted cells.
    pub records: Vec<String>,
}

impl FileOutput {
    /// The whole text of the file.
    ///
    /// A JSON file is one array with each record indented on a line of its own.
    /// An NDJSON file is the records alone, and a CSV file the header over them.
    /// With no record a JSON file is an empty array and any other file is empty.
    pub fn text(&self) -> String {
        if self.format == FileFormat::Json {
            return match self.records.as_slice() {
                [] => "[]\n".to_string(),
                records => format!("[\n  {}\n]\n", records.join(",\n  ")),
            };
        }

        let header = (!self.columns.is_empty()).then(|| csv_header(&self.columns));
        let mut text = String::new();
        for line in header.iter().chain(&self.records) {
            text.push_str(line);
            text.push('\n');
        }
        text
    }

    /// The refusal of a create whose target `exists`, with the fix that makes it a
    /// replace, or `None` where the mode allows the write.
    pub fn needs_mode(&self, exists: bool) -> Option<Diagnostic> {
        if self.mode != IntoMode::Create || !exists {
            return None;
        }

        let message = format!(
            "{} exists \u{2192} needs a mode: into mode:replace or append. Format follows the \
             extension (.json, .ndjson, .csv).",
            self.path
        );
        let edit = edit::set_option(self.step, "into", self.mode_at, "mode:replace");
        Some(
            Diagnostic::new(Code::Arg, self.step, message).with_fix("add mode:replace", Some(edit)),
        )
    }

    /// The whole text that the write leaves in a target that holds `existing`, or in a
    /// new file for `None`.
    ///
    /// A replace leaves [`Self::text`], and so does any mode in a new file or over a
    /// target that holds only blank space. A create over any other target is the refusal
    /// of [`Self::needs_mode`].
    ///
    /// An append leaves `existing` with the records at its end, on lines that end as the
    /// lines there do. They go inside the array of a JSON file, which keeps its commas
    /// and its comments, and under a CSV header of the same names. A JSON or a CSV file
    /// with no such place is `E-shape` at the `into`. An append of no records leaves any
    /// target as it is.
    ///
    /// An append checks no row of a CSV file below the header and no line of an NDJSON
    /// file, so a fault there stays. It parses the whole of a JSON file, which takes time
    /// for a large one.
    pub fn onto(&self, existing: Option<&str>) -> Result<String, Diagnostic> {
        let Some(existing) = existing.filter(|text| !text[after_bom(text)..].trim().is_empty())
        else {
            return Ok(self.text());
        };
        if let Some(refusal) = self.needs_mode(true) {
            return Err(refusal);
        }
        if self.mode == IntoMode::Replace {
            return Ok(self.text());
        }
        if self.records.iter().all(String::is_empty) {
            return Ok(existing.to_string());
        }

        let appended = match self.format {
            FileFormat::Json => self.append_to_array(existing),
            FileFormat::Ndjson => Ok(self.append_lines(existing, line_break(&[existing]))),
            FileFormat::Csv => self.append_rows(existing),
        };
        appended.map_err(|reason| Diagnostic::new(Code::Shape, self.step, reason))
    }

    /// The JSON file `existing` with the records behind the last item of its array, or
    /// why it has no such place.
    ///
    /// Only the tree tells the place. A comment can hold a `]` or stand beside the last
    /// item, and a comma can follow that item already.
    fn append_to_array(&self, existing: &str) -> Result<String, String> {
        let doc = json::read(&self.path, Arc::from(existing), Dialect::Json);
        let root = doc.root();
        let is_array = root.kind() == Kind::List && doc.guessed().is_none();
        let Some(close) = root.close_bracket().filter(|_| is_array) else {
            return Err(format!("`{}` holds no JSON array to append to", self.path));
        };

        let (items, rest) = existing.split_at(close.start);
        let mut text = items.trim_end().to_string();
        if let Some(last) = root.at(-1).filter(|last| last.separator().is_none()) {
            text.insert(last.span().end, ',');
        }

        let line_break = line_break(&[existing]);
        let records = self.records.join(&format!(",{line_break}  "));
        Ok(format!("{text}{line_break}  {records}{line_break}{rest}"))
    }

    /// The CSV file `existing` with the records below its rows, or why its columns are
    /// not theirs.
    fn append_rows(&self, existing: &str) -> Result<String, String> {
        let Some((names, rows)) = csv::first_row(existing, b',') else {
            return Err(format!(
                "`{}` holds no CSV header to append under",
                self.path
            ));
        };
        let [found, header] = [csv_header(&names), csv_header(&self.columns)];
        if found != header {
            return Err(format!(
                "`{}` has the columns {found}, not {header}",
                self.path
            ));
        }

        // A quoted name can hold a line break that ends no line, so the header comes last.
        Ok(self.append_lines(existing, line_break(&[rows, existing])))
    }

    /// `existing` with each record on a line of its own below the last one, which ends
    /// in `line_break`.
    fn append_lines(&self, existing: &str, line_break: &str) -> String {
        let mut text = existing.to_string();
        if !text.ends_with('\n') {
            text.push_str(line_break);
        }
        for record in &self.records {
            text.push_str(record);
            text.push_str(line_break);
        }
        text
    }
}

/// Spells the rows of a run as the records of the file its `into` writes.
pub(crate) struct Writer {
    output: FileOutput,
    /// The index of each of the output's `columns` by its name.
    places: HashMap<Arc<str>, usize>,
}

impl Writer {
    /// The writer of the file at `path` for the `into` at `step`.
    ///
    /// It panics when the extension of `path` gives no [`FileFormat`], which
    /// planning refuses.
    pub(crate) fn new(path: Arc<str>, mode: IntoMode, mode_at: Option<Span>, step: Span) -> Writer {
        let format = FileFormat::of(&path).expect("planning refuses a file of no format");

        Writer {
            output: FileOutput {
                path,
                format,
                mode,
                mode_at,
                step,
                columns: Vec::new(),
                records: Vec::new(),
            },
            places: HashMap::new(),
        }
    }

    /// Adds a record for each of `rows`, the next rows of the run.
    ///
    /// A JSON or an NDJSON file takes every row. The first row that a CSV file
    /// cannot hold is `E-shape` at the `into`. Such a row is no record, has a field
    /// that the first record lacks, or has a list or a record in a field.
    pub(crate) fn push(&mut self, rows: &[Row]) -> Result<(), Diagnostic> {
        for row in rows {
            let record = match self.output.format {
                FileFormat::Json | FileFormat::Ndjson => {
                    let mut text = String::new();
                    let _ = write_json(&mut text, &row.value);
                    text
                },
                FileFormat::Csv => self
                    .csv_record(&row.value)
                    .map_err(|reason| Diagnostic::new(Code::Shape, self.output.step, reason))?,
            };
            self.output.records.push(record);
        }
        Ok(())
    }

    /// The file with every record added.
    pub(crate) fn finish(self) -> FileOutput {
        self.output
    }

    /// `row` as the next line of a CSV file, or why the file cannot hold it.
    ///
    /// The first record gives the columns, and a later one leaves the cell of a
    /// field it lacks empty. A name that a record repeats is one column with the
    /// last of its values, the one a field read gives.
    fn csv_record(&mut self, row: &Value) -> Result<String, String> {
        let number = self.output.records.len() + 1;
        let kind = shape::held(row).kind();
        if kind != Kind::Record {
            return Err(format!(
                "row {number} holds {}, and a CSV row holds a record",
                shape::a_type(kind)
            ));
        }

        let fields = mutate::own_entries(row);
        if number == 1 {
            for (name, _) in &fields {
                let columns = &mut self.output.columns;
                self.places.entry(Arc::clone(name)).or_insert_with(|| {
                    columns.push(Arc::clone(name));
                    columns.len() - 1
                });
            }
        }

        let mut values = vec![None; self.output.columns.len()];
        for (name, value) in &fields {
            let Some(&place) = self.places.get(name) else {
                return Err(format!("`{name}` is not a column of the first record"));
            };
            values[place] = Some(value);
        }

        let cells: Result<Vec<_>, _> = self
            .output
            .columns
            .iter()
            .zip(values)
            .map(|(name, value)| match value {
                Some(value) => csv_cell(name, value),
                None => Ok(String::new()),
            })
            .collect();
        Ok(csv_line(&cells?))
    }
}

/// The rows of a run as a JSON file holds them, for a view of a result that no
/// `into` writes.
///
/// Line 0 of the text is the bracket that opens the array, so the record at index
/// `n` of `rows` stands on line `n + 1`.
///
/// The output is not one to write. No `into` gave it its path, its mode, or its
/// step.
pub fn json_output(rows: &[Row]) -> FileOutput {
    let mut writer = Writer::new(
        Arc::from("result.json"),
        IntoMode::Create,
        None,
        Span::new(0, 0),
    );
    writer
        .push(rows)
        .expect("the JSON writer takes every value");
    writer.finish()
}

/// The cell of `value` in the column `name`, or why no cell can hold it.
///
/// A record under a tag, such as `Panel(radius: 2)`, is a record here as it is to
/// a grid, which spreads it over columns. Any other tagged value is its text, such
/// as `Drop(8, 24)`.
fn csv_cell(name: &str, value: &Value) -> Result<String, String> {
    let kind = match shape::held(value).kind() {
        Kind::Record => Kind::Record,
        _ => value.kind(),
    };
    if matches!(kind, Kind::List | Kind::Record) {
        return Err(format!(
            "`{name}` holds {}, which a CSV cell cannot hold",
            shape::a_type(kind)
        ));
    }

    Ok(mutate::spell(value, Format::Delimited(b','), false))
}

/// The header line of a CSV file whose columns have `names`.
fn csv_header<S: Borrow<str>>(names: &[S]) -> String {
    let cells = names.iter().map(|name| csv::field(name.borrow(), ','));
    csv_line(&cells.collect::<Vec<_>>())
}

/// The line of a CSV file with `cells`, each quoted already where it needs quotes.
///
/// A lone empty cell stands in quotes, since a reader skips a line with no text
/// and would lose the record.
fn csv_line<S: Borrow<str>>(cells: &[S]) -> String {
    match cells {
        [cell] if cell.borrow().is_empty() => "\"\"".to_string(),
        _ => cells.join(","),
    }
}

/// The line break for the lines that a file gains, the first one in the first of
/// `texts` that has any, or `\n`.
///
/// Some readers refuse a CSV file whose lines end in two ways.
fn line_break(texts: &[&str]) -> &'static str {
    let first = texts.iter().find_map(|text| text.split_once('\n'));
    match first {
        Some((line, _)) if line.ends_with('\r') => "\r\n",
        _ => "\n",
    }
}

/// Writes `value` as JSON on one line, with a space inside the braces of each
/// record.
///
/// A tagged value is its payload, or its tag in a string when it has none.
fn write_json(out: &mut String, value: &Value) -> fmt::Result {
    match value.kind() {
        Kind::List => {
            out.write_char('[')?;
            for (at, item) in value.children().iter().enumerate() {
                if at > 0 {
                    out.write_str(", ")?;
                }
                write_json(out, item)?;
            }
            out.write_char(']')
        },
        Kind::Record => {
            let fields = mutate::own_entries(value);
            if fields.is_empty() {
                return out.write_str("{}");
            }

            for (at, (name, value)) in fields.iter().enumerate() {
                out.write_str(if at == 0 { "{ " } else { ", " })?;
                json::write_string(out, name)?;
                out.write_str(": ")?;
                write_json(out, value)?;
            }
            out.write_str(" }")
        },
        _ => match value.payload() {
            Some(payload) => write_json(out, &payload),
            None => out.write_str(&mutate::spell(value, Format::Json(Dialect::Json), false)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::{FileFormat, FileOutput, Writer, json_output};
    use crate::{
        diag::{Code, Diagnostic, Fix},
        doc::{
            Doc, DocBuilder, Format,
            csv::{self, CsvOptions},
            json::{self, Dialect},
            ron,
        },
        edit::TextEdit,
        fixtures::OneDoc,
        plan::{self, IntoMode},
        run::{self, Event, RunOptions},
        source::{DocRelation, Relation, Row},
        span::Span,
        syntax::parser,
        value::Scalar,
    };
    use std::{collections::HashSet, sync::Arc};

    /// The file that `into "path"` writes of the records of `doc`.
    fn written(path: &str, doc: Arc<Doc>) -> Result<FileOutput, Diagnostic> {
        let mut writer = Writer::new(Arc::from(path), IntoMode::Create, None, Span::new(4, 9));
        let rows: Vec<_> = Arc::new(DocRelation(doc)).scan().collect();
        writer.push(&rows)?;
        Ok(writer.finish())
    }

    /// The text of the file that [`written`] gives, or the message that refuses it.
    fn text(path: &str, doc: Arc<Doc>) -> String {
        written(path, doc).map_or_else(|refused| refused.message, |output| output.text())
    }

    /// An output of `records` for the file at `path`, of the one column `a` in a CSV
    /// file.
    fn output(path: &str, mode: IntoMode, records: &[&str]) -> FileOutput {
        let format = FileFormat::of(path).expect("the path gives a format");
        FileOutput {
            path: Arc::from(path),
            format,
            mode,
            mode_at: None,
            step: Span::new(0, 14),
            columns: match format {
                FileFormat::Csv => vec![Arc::from("a")],
                _ => vec![],
            },
            records: records.iter().map(|record| record.to_string()).collect(),
        }
    }

    /// What an append of `records` leaves in the file at `path`, which holds
    /// `existing`, or the message that refuses it.
    fn appended(path: &str, records: &[&str], existing: &str) -> Result<String, String> {
        output(path, IntoMode::Append, records)
            .onto(Some(existing))
            .map_err(|refusal| refusal.message)
    }

    fn json_doc(text: &str) -> Arc<Doc> {
        json::read("a.json", Arc::from(text), Dialect::Json)
    }

    fn csv_doc(text: &str) -> Arc<Doc> {
        csv::parse("a.csv", Arc::from(text), CsvOptions::default()).expect("the CSV parses")
    }

    /// A YAML mapping `{<<: *x, b: 2}`, whose merge key brings in `a: 1`.
    fn merged_doc() -> Arc<Doc> {
        let text = "x: &x\n  a: 1\nm:\n  <<: *x\n  b: 2\n";
        let mut builder = DocBuilder::new("a.yaml", Arc::from(text));
        builder.set_format(Format::Yaml);
        builder.open_record(None, 0);
        let anchored = builder.open_record(Some("x"), 8);
        builder.anchor(anchored, "x");
        builder.scalar(Some("a"), 11..12, Scalar::Int(1));
        builder.close(12);
        let mapping = builder.open_record(Some("m"), 18);
        builder.mark_record(mapping);
        builder.merge(22..24, "x", &HashSet::from(["b"]));
        builder.scalar(Some("b"), 30..31, Scalar::Int(2));
        builder.close(31);
        builder.close(31);
        builder.finish()
    }

    /// A name that only spells a format has no extension, and a folder's
    /// extension is not its file's.
    #[test]
    fn a_format_comes_from_the_extension() {
        assert_eq!(
            [
                "a.json",
                "logs/b.NDJSON",
                "c.csv",
                "2026.10.json",
                "d.tsv",
                "csv",
                "dir.csv/f",
            ]
            .map(FileFormat::of),
            [
                Some(FileFormat::Json),
                Some(FileFormat::Ndjson),
                Some(FileFormat::Csv),
                Some(FileFormat::Json),
                None,
                None,
                None,
            ],
        );
    }

    #[test]
    fn an_output_has_the_columns_of_its_header_and_a_text_a_record() {
        assert_eq!(
            written("out/a.csv", csv_doc("id,qty\n1,\"a,b\"\n2\n")),
            Ok(FileOutput {
                path: Arc::from("out/a.csv"),
                format: FileFormat::Csv,
                mode: IntoMode::Create,
                mode_at: None,
                step: Span::new(4, 9),
                columns: vec![Arc::from("id"), Arc::from("qty")],
                records: vec!["1,\"a,b\"".to_string(), "2,".to_string()],
            }),
        );
    }

    /// Each record goes on one line whatever the source's layout, and a scalar of a
    /// JSON file keeps its spelling.
    #[test]
    fn a_json_file_writes_each_record_on_one_line() {
        let doc = || {
            json_doc(
                "[{\"a\": 1.50, \"b\\\"\": {\"c\":\n[1, {\"d\": null}, []], \"e\": {}}},\n \
                 [true, \"\\u00e9\\n\"], {}, 1e3]",
            )
        };

        assert_eq!(
            [text("a.json", doc()), text("a.ndjson", doc())],
            [
                "[\n  \
                   { \"a\": 1.50, \"b\\\"\": { \"c\": [1, { \"d\": null }, []], \"e\": {} } },\n  \
                   [true, \"\\u00e9\\n\"],\n  \
                   {},\n  \
                   1e3\n]\n",
                "{ \"a\": 1.50, \"b\\\"\": { \"c\": [1, { \"d\": null }, []], \"e\": {} } }\n\
                 [true, \"\\u00e9\\n\"]\n\
                 {}\n\
                 1e3\n",
            ],
        );
    }

    /// A string can hold an error that leaves its value clear, such as a raw tab. The
    /// file written from it holds the value and not the error, also where the string is
    /// all that the source holds.
    #[test]
    fn a_json_file_repeats_no_error_of_its_source() {
        let written = |source: &str| text("a.ndjson", json_doc(source));

        assert_eq!(
            [
                written("[{\"a\": \"x\ty\"}, {\"\\q\": [\"\\q\", 1.50]}]"),
                written("\"x\ty\""),
            ],
            [
                "{ \"a\": \"x\\ty\" }\n{ \"q\": [\"q\", 1.50] }\n",
                "\"x\\ty\"\n",
            ],
        );
    }

    /// A struct is a record whatever its name, as it is to a grid. JSON has no tags,
    /// so it takes what a tag holds, and a CSV cell the text that a grid shows.
    #[test]
    fn a_ron_struct_writes_its_fields() {
        let written = |path: &str, source: &str| {
            let doc = ron::read("a.ron", Arc::from(source));
            text(path, doc)
        };
        let flat = r#"Panel(kind: Tucked, size: Drop(8, 24), of: Some("a\"b"))"#;
        let nested = "(top: Some(Panel(radius: 2)))";

        assert_eq!(
            [
                written("a.ndjson", flat),
                written("a.csv", flat),
                written("a.ndjson", nested),
                written("a.csv", nested),
                written("a.csv", "Drop(8, 24)"),
            ],
            [
                "{ \"kind\": \"Tucked\", \"size\": [8, 24], \"of\": \"a\\\"b\" }\n",
                "kind,size,of\nTucked,\"Drop(8, 24)\",\"Some(a\"\"b)\"\n",
                "{ \"top\": { \"radius\": 2 } }\n",
                "`top` holds an object, which a CSV cell cannot hold",
                "row 1 holds an array, and a CSV row holds a record",
            ],
        );
    }

    /// The entries that a YAML merge key brings in stand in its place.
    #[test]
    fn a_merge_key_is_no_field_of_a_file() {
        assert_eq!(
            ["a.ndjson", "a.csv"].map(|path| text(path, merged_doc())),
            ["{ \"a\": 1, \"b\": 2 }\n", "a,b\n1,2\n"],
        );
    }

    /// A later record leaves the cell of a field it lacks empty, in the order of
    /// the first record's fields.
    #[test]
    fn a_csv_record_fills_the_columns_of_the_first() {
        assert_eq!(
            text(
                "a.csv",
                json_doc(r#"[{"a": 1, "b,c": "x\ny", "a": 2}, {"b,c": null, "a": "\"z\""}, {}]"#)
            ),
            "a,\"b,c\"\n2,\"x\ny\"\n\"\"\"z\"\"\",\n,\n",
        );
    }

    /// Kit's reader skips a line with no text, as others do, so a record whose
    /// one cell is empty would be lost.
    #[test]
    fn a_lone_empty_cell_keeps_its_line() {
        let output = text("a.csv", json_doc(r#"[{"": null}, {"": 1}, {}]"#));

        assert_eq!(output, "\"\"\n\"\"\n1\n\"\"\n");
        assert_eq!(csv_doc(&output).records().count(), 3);
    }

    #[test]
    fn a_file_of_no_record_has_no_header() {
        assert_eq!(
            ["a.json", "a.ndjson", "a.csv"].map(|path| text(path, csv_doc("id,qty\n"))),
            ["[]\n", "", ""],
        );
    }

    #[test]
    fn json_output_writes_a_record_a_line() {
        let query = parser::parse("group {a} (aggregate {n = count this})").node;
        let docs = OneDoc(csv_doc("a,b\n1,1\n2,1\n1,2\n"));
        let plan = plan::plan(&query, &docs).expect("the text plans");
        let rows: Vec<Row> = run::run(&plan, RunOptions::default())
            .flat_map(|event| match event {
                Event::Rows(rows) => rows,
                _ => Vec::new(),
            })
            .collect();

        assert_eq!(
            [&rows[..], &[]].map(|rows| json_output(rows).text()),
            [
                "[\n  { \"a\": 1, \"n\": 2 },\n  { \"a\": 2, \"n\": 1 }\n]\n",
                "[]\n",
            ],
        );
    }

    /// A target of blank space alone counts as one that does not exist.
    #[test]
    fn onto_follows_the_mode() {
        let onto = |mode, existing| output("o.csv", mode, &["1"]).onto(existing);

        assert_eq!(
            [
                onto(IntoMode::Create, None),
                onto(IntoMode::Create, Some("")),
                onto(IntoMode::Replace, Some("b\n9\n")),
                onto(IntoMode::Append, None),
                onto(IntoMode::Append, Some("\u{feff}\r\n")),
            ],
            [(); 5].map(|()| Ok("a\n1\n".to_string())),
        );
    }

    #[test]
    fn a_create_over_a_file_needs_a_mode() {
        assert_eq!(
            output("o.csv", IntoMode::Create, &["1"]).onto(Some("a\n0\n")),
            Err(Diagnostic {
                code: Code::Arg,
                span: Span::new(0, 14),
                message: "o.csv exists \u{2192} needs a mode: into mode:replace or append. \
                          Format follows the extension (.json, .ndjson, .csv)."
                    .to_string(),
                fix: Some(Fix {
                    label: "add mode:replace".to_string(),
                    edit: Some(TextEdit {
                        range: 4..4,
                        text: " mode:replace".to_string(),
                    }),
                }),
            }),
        );
        assert_eq!(
            [
                output("o.csv", IntoMode::Create, &[]).needs_mode(false),
                output("o.csv", IntoMode::Replace, &[]).needs_mode(true),
                output("o.csv", IntoMode::Append, &[]).needs_mode(true),
            ],
            [None, None, None],
            "only a create over a file should need a mode"
        );

        let mut last_step = output("o.csv", IntoMode::Create, &[]);
        last_step.step = Span::new(9, 23);
        let fix = last_step.needs_mode(true).and_then(|refusal| refusal.fix);
        assert_eq!(
            fix.and_then(|fix| fix.edit).map(|edit| edit.range),
            Some(13..13),
            "the mode should go behind the keyword of the step"
        );
    }

    #[test]
    fn an_append_lands_inside_each_format() {
        assert_eq!(
            [
                appended("o.json", &["{ \"a\": 2 }"], "[\n  { \"a\": 1 }\n]\n"),
                appended("o.json", &["{ \"a\": 2 }", "3"], "[]\n"),
                appended("o.ndjson", &["{ \"a\": 2 }", "3"], "{ \"a\": 1 }"),
                appended("o.csv", &["2", "3"], "a\n1"),
            ],
            [
                "[\n  { \"a\": 1 },\n  { \"a\": 2 }\n]\n",
                "[\n  { \"a\": 2 },\n  3\n]\n",
                "{ \"a\": 1 }\n{ \"a\": 2 }\n3\n",
                "a\n1\n2\n3\n",
            ]
            .map(|text| Ok(text.to_string())),
        );
    }

    /// A CSV record of no field has no text, so it adds no line either.
    #[test]
    fn an_append_of_no_records_leaves_the_target() {
        let targets = [
            ("o.json", "[\n  { \"a\": 1 }\n]\n"),
            ("o.csv", "b\n1\n"),
            ("o.ndjson", "{ \"a\": 1 }"),
        ];
        assert_eq!(
            targets.map(|(path, existing)| appended(path, &[], existing)),
            targets.map(|(_, existing)| Ok(existing.to_string())),
            "an append of no records should leave the target as it is"
        );
        assert_eq!(appended("o.csv", &["", ""], "b\n1"), Ok("b\n1".to_string()));
    }

    #[test]
    fn an_append_refuses_a_target_of_another_shape() {
        let refused = |path: &str, records: &[&str], existing: &str| {
            let answer = output(path, IntoMode::Append, records).onto(Some(existing));
            answer.map_err(|refusal| (refusal.code, refusal.span, refusal.message))
        };

        assert_eq!(
            [
                refused("o.json", &["{}"], "{\"a\": 1}"),
                refused("o.json", &["{}"], "[[1], 2"),
                refused("o.json", &["{}"], "[1] 2"),
                refused("o.csv", &["2"], "b\n1\n"),
                refused("o.csv", &["2"], "\"a\n1\n"),
            ],
            [
                "`o.json` holds no JSON array to append to",
                "`o.json` holds no JSON array to append to",
                "`o.json` holds no JSON array to append to",
                "`o.csv` has the columns b, not a",
                "`o.csv` holds no CSV header to append under",
            ]
            .map(|message| Err((Code::Shape, Span::new(0, 14), message.to_string()))),
        );
    }

    /// The comma goes right behind the last item, unless the file has one there, and
    /// a `]` in a comment closes nothing.
    #[test]
    fn an_append_keeps_the_commas_and_the_comments_of_an_array() {
        assert_eq!(
            [
                "[0, 1,]",
                "[\n  0,\n  1 // one\n]\n",
                "[\n  1, // one\n]\n",
                "[ // none\n]",
                "/* [ */ [[1]] // ]\n",
            ]
            .map(|existing| appended("o.json", &["2"], existing)),
            [
                "[0, 1,\n  2\n]",
                "[\n  0,\n  1, // one\n  2\n]\n",
                "[\n  1, // one\n  2\n]\n",
                "[ // none\n  2\n]",
                "/* [ */ [[1],\n  2\n] // ]\n",
            ]
            .map(|text| Ok(text.to_string())),
        );
    }

    /// Some readers refuse a CSV file whose lines end in two ways.
    #[test]
    fn an_append_ends_its_lines_as_the_target_does() {
        assert_eq!(
            [
                appended("o.json", &["2", "3"], "[\r\n  1\r\n]\r\n"),
                appended("o.ndjson", &["2", "3"], "0\r\n1"),
                appended("o.csv", &["2", "3"], "a\r\n\"0\n1\""),
                appended("o.csv", &["2", "3"], "\r\na"),
            ],
            [
                "[\r\n  1,\r\n  2,\r\n  3\r\n]\r\n",
                "0\r\n1\r\n2\r\n3\r\n",
                "a\r\n\"0\n1\"\r\n2\r\n3\r\n",
                "\r\na\r\n2\r\n3\r\n",
            ]
            .map(|text| Ok(text.to_string())),
        );
    }

    /// The names of the columns count, and not the quotes, the byte order mark and the
    /// blank lines around them.
    #[test]
    fn an_append_goes_under_a_header_of_the_same_names() {
        assert_eq!(
            [
                "\u{feff}\"a\"\n1\n",
                "\n\na\n",
                "A\n1\n",
                "a;b\n1;2\n",
                "\"a,b\"\n1\n",
            ]
            .map(|existing| appended("o.csv", &["2"], existing)),
            [
                Ok("\u{feff}\"a\"\n1\n2\n".to_string()),
                Ok("\n\na\n2\n".to_string()),
                Err("`o.csv` has the columns A, not a".to_string()),
                Err("`o.csv` has the columns a;b, not a".to_string()),
                Err("`o.csv` has the columns \"a,b\", not a".to_string()),
            ],
        );
    }

    /// The columns of a file that an `into` wrote are those of its next append,
    /// whatever their names. A line break in a name ends no line.
    #[test]
    fn an_append_goes_under_its_own_header() {
        let doc = json_doc(r#"[{"": 1, "a \"b\"": 2, "c,\nd": 3}]"#);
        let mut output = written("o.csv", doc).expect("the record is flat");
        output.mode = IntoMode::Append;

        let header = ",\"a \"\"b\"\"\",\"c,\nd\"";
        assert_eq!(
            [
                output.onto(Some(&output.text())),
                output.onto(Some(&format!("{header}\r\n"))),
            ],
            [
                Ok(format!("{header}\n1,2,3\n1,2,3\n")),
                Ok(format!("{header}\r\n1,2,3\r\n")),
            ],
        );
    }
}
