//! Writes the rows a query's `into` sends to a file, as the text of the file's
//! format, which the caller previews and then writes through its host.

use crate::{
    diag::{Code, Diagnostic},
    doc::{
        Format, csv,
        json::{self, Dialect},
    },
    mutate,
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

        let header = (!self.columns.is_empty()).then(|| {
            let names = self.columns.iter().map(|name| csv::field(name, ','));
            csv_line(&names.collect::<Vec<_>>())
        });
        let mut text = String::new();
        for line in header.iter().chain(&self.records) {
            text.push_str(line);
            text.push('\n');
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
    pub(crate) fn new(path: Arc<str>, mode: IntoMode, step: Span) -> Writer {
        let format = FileFormat::of(&path).expect("planning refuses a file of no format");

        Writer {
            output: FileOutput {
                path,
                format,
                mode,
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
    use super::{FileFormat, FileOutput, Writer};
    use crate::{
        diag::Diagnostic,
        doc::{
            Doc, DocBuilder, Format,
            csv::{self, CsvOptions},
            json::{self, Dialect},
            ron,
        },
        plan::IntoMode,
        source::{DocRelation, Relation},
        span::Span,
        value::Scalar,
    };
    use std::sync::Arc;

    /// The file that `into "path"` writes of the records of `doc`.
    fn written(path: &str, doc: Arc<Doc>) -> Result<FileOutput, Diagnostic> {
        let mut writer = Writer::new(Arc::from(path), IntoMode::Create, Span::new(4, 9));
        let rows: Vec<_> = Arc::new(DocRelation(doc)).scan().collect();
        writer.push(&rows)?;
        Ok(writer.finish())
    }

    /// The text of the file that [`written`] gives, or the message that refuses it.
    fn text(path: &str, doc: Arc<Doc>) -> String {
        written(path, doc).map_or_else(|refused| refused.message, |output| output.text())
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
        builder.merge(22..24, "x", &["b"]);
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
}
