//! Reads a CSV text a chunk of rows at a time.
//!
//! The kind of a column follows from all of its cells, so no row reads as a record until
//! the whole text has been read once. A large file therefore reads in two passes. The
//! first, [`Infer`], counts what the cells of each column read as and keeps no row. The
//! second, [`chunks`], builds a sequence of small documents, and a query can drop each one
//! before the next.

use crate::doc::{
    ChunkStart, Doc, DocBuilder, DocColumn, DocError, Format, after_bom,
    csv::{self, CsvOptions, Scanner, Tally},
    json::chunk::CHUNK_RECORDS,
    line_starts, offset,
};
use std::{iter, mem, ops::Range, sync::Arc};

/// What the first pass over a CSV text found, which [`chunks`] reads the text by.
pub struct Inference {
    options: CsvOptions,
    columns: Vec<DocColumn>,
    /// The offset the first data row starts at, the end of a text that has none.
    data: usize,
}

/// The first pass over a CSV text, which infers its columns.
///
/// Any cell can change the kind of its column, so the chunks of a text agree on the kinds
/// only once every row is read. A step reads a bounded number of rows and keeps none of
/// them, so a caller can report progress or stop between two steps over a large file.
pub struct Infer {
    text: Arc<str>,
    options: CsvOptions,
    /// The offset the next step reads from.
    at: usize,
    /// The names in the header with the bytes of their cells, once a step has read it.
    header: Option<Vec<(Arc<str>, Range<usize>)>>,
    /// The offset of the first data row, once a step has read it.
    data: Option<usize>,
    /// What the cells of each column read as, for as many columns as the widest data row
    /// has.
    tallies: Vec<Tally>,
}

/// The documents that [`chunks`] reads from a text.
pub struct Chunks {
    name: Arc<str>,
    text: Arc<str>,
    inference: Arc<Inference>,
    lines: Arc<[u32]>,
    /// The offset the next chunk reads from.
    at: usize,
    /// Where the next chunk starts in the whole document.
    start: ChunkStart,
    /// Whether the next chunk is the text's first.
    first: bool,
}

impl Inference {
    /// The columns of the text, as [`Doc::columns`] of its whole document answers them.
    pub fn columns(&self) -> &[DocColumn] {
        &self.columns
    }
}

impl Infer {
    /// The pass over `text`, before its first step.
    ///
    /// A text past 4 GiB is an error, and so is a delimiter that is not one ASCII
    /// character.
    pub fn new(text: Arc<str>, options: CsvOptions) -> Result<Infer, DocError> {
        csv::check(&text, options)?;
        Ok(Infer {
            at: after_bom(&text),
            text,
            options,
            header: None,
            data: None,
            tallies: Vec::new(),
        })
    }

    /// Reads up to `rows` more rows, the header among them.
    ///
    /// A step that finds fewer before the end of the text answers what the pass found.
    ///
    /// A quote still open at the end of the text is an error at the quote, the one that
    /// [`csv::parse`] answers.
    pub fn step(&mut self, rows: usize) -> Result<Option<Inference>, DocError> {
        let mut scanner = Scanner {
            text: &self.text,
            delimiter: self.options.delimiter,
            at: self.at,
        };
        for _ in 0..rows {
            let row = scanner.row().transpose()?;
            self.at = scanner.at;

            match row {
                Some(row) if self.options.header && self.header.is_none() => {
                    self.header = Some(csv::header_cells(&row));
                },
                Some(row) => {
                    self.data.get_or_insert(row.span.start);
                    csv::tally(&mut self.tallies, &row);
                },
                None => {
                    let header = self.header.as_deref().unwrap_or_default();
                    return Ok(Some(Inference {
                        options: self.options,
                        columns: csv::doc_columns(header, &self.tallies),
                        data: self.data.unwrap_or(self.text.len()),
                    }));
                },
            }
        }
        Ok(None)
    }

    /// How many bytes of the text the steps have read.
    pub fn read_bytes(&self) -> usize {
        self.at
    }
}

/// Reads `text`, the file `name`, a chunk of its data rows at a time, in text order.
///
/// `inference` is what [`Infer`] found in the same text. A chunk holds up to
/// [`CHUNK_RECORDS`] rows and has the columns of the whole text, so a cell holds the value
/// that it has in the document that [`csv::parse`] answers. A node of a chunk also answers
/// the id, the span, the line, the position, and the path that it has there.
///
/// A chunk's root holds the records of the chunk alone. A text with no data row gives one
/// chunk with no record, and every other chunk holds at least one.
pub fn chunks(name: &str, text: Arc<str>, inference: Arc<Inference>) -> Chunks {
    Chunks {
        name: Arc::from(name),
        lines: line_starts(&text),
        text,
        at: inference.data,
        inference,
        start: ChunkStart::default(),
        first: true,
    }
}

impl Iterator for Chunks {
    type Item = Arc<Doc>;

    fn next(&mut self) -> Option<Arc<Doc>> {
        let Inference {
            options, columns, ..
        } = &*self.inference;
        let mut builder = DocBuilder::chunk(
            &self.name,
            Arc::clone(&self.text),
            Arc::clone(&self.lines),
            self.start,
        );
        builder.set_format(Format::Delimited(options.delimiter));
        builder.open_list(None, 0);

        // The first pass fails on a row that does not read, so every row reads here.
        let mut scanner = Scanner {
            text: &self.text,
            delimiter: options.delimiter,
            at: self.at,
        };
        for row in iter::from_fn(|| scanner.row()?.ok()).take(CHUNK_RECORDS) {
            csv::add_row(&mut builder, &row, columns);
        }
        self.at = scanner.at;

        builder.close(self.text.len());
        builder.set_columns(columns.clone());
        let doc = builder.finish();

        self.start.nodes += offset(doc.node_count() - 1);
        self.start.records += offset(doc.record_count());

        let first = mem::take(&mut self.first);
        (first || doc.record_count() > 0).then_some(doc)
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        doc::{
            Doc, DocColumn, DocError,
            csv::{
                self, CsvOptions,
                chunk::{self, Infer, Inference},
            },
            tests::places,
        },
        value::{Kind, Value},
    };
    use std::{iter, sync::Arc};

    /// What the first pass finds in `text`, reading a row a step.
    fn inferred(text: &str, options: CsvOptions) -> Result<Inference, DocError> {
        let mut infer = Infer::new(Arc::from(text), options)?;
        loop {
            if let Some(inference) = infer.step(1)? {
                return Ok(inference);
            }
        }
    }

    /// Asserts that the first pass over `text` answers the error of the whole read.
    fn assert_refused_as_whole(text: &str, options: CsvOptions) {
        let whole = csv::parse("t.csv", Arc::from(text), options).err();

        assert_eq!(
            (inferred(text, options).err(), whole.is_some()),
            (whole, true),
            "the first pass should refuse the text",
        );
    }

    /// In the second text the first chunk alone would read `n` as text, and the last row
    /// alone has a second column. Lines with no cell after a full chunk give no chunk of
    /// their own, and a text with no data row gives one.
    #[test]
    fn csv_chunks_answer_as_the_whole_document() {
        let orders: String = (0..300).map(|i| format!("{i},north,{}\n", i % 7)).collect();
        let (headed, headless) = (
            CsvOptions::default(),
            CsvOptions {
                delimiter: b';',
                header: false,
            },
        );

        for (text, options, records) in [
            (
                format!("order_id,region,qty\n{orders}").replace("\n5,north,5", "\n5,north,n/a"),
                headed,
                vec![128, 128, 44],
            ),
            (
                format!("n\n{}{}1,2\n", "x\n".repeat(20), "1\n".repeat(279)),
                headed,
                vec![128, 128, 44],
            ),
            (
                format!("\u{feff}a,b\r\n\r\n{}\r\n\n", "\"x\ny\",1\r\n".repeat(128)),
                headed,
                vec![128],
            ),
            ("1;x\n2;y".to_string(), headless, vec![2]),
            ("a,b\n".to_string(), headed, vec![0]),
            (String::new(), headed, vec![0]),
        ] {
            let text: Arc<str> = Arc::from(text);
            let whole = csv::parse("t.csv", Arc::clone(&text), options).expect("the text reads");
            let inference = inferred(&text, options).expect("the text reads");
            let chunks: Vec<_> = chunk::chunks("t.csv", text, Arc::new(inference)).collect();

            let values = |doc: &Arc<Doc>| doc.records().map(Value::from).collect::<Vec<_>>();
            let table = |doc: &Arc<Doc>| (doc.format(), doc.root().span(), doc.columns().to_vec());
            assert_eq!(
                (
                    chunks
                        .iter()
                        .map(|chunk| chunk.record_count())
                        .collect::<Vec<_>>(),
                    chunks.iter().flat_map(places).collect::<Vec<_>>(),
                    chunks.iter().flat_map(values).collect::<Vec<_>>(),
                    chunks.iter().map(table).collect::<Vec<_>>(),
                ),
                (
                    records,
                    places(&whole),
                    values(&whole),
                    vec![table(&whole); chunks.len()],
                ),
                "chunks should answer as the whole document",
            );
        }
    }

    /// The widest row can come after the first, and a header can hold a name that no row
    /// has a cell for.
    #[test]
    fn the_first_pass_infers_every_column() {
        let column = |name: &str, span, kind| DocColumn {
            name: Arc::from(name),
            span,
            kind,
        };
        let columns = ["n\n1\n2,3\n", "n,rep\n1\n"].map(|text| {
            let inference = inferred(text, CsvOptions::default()).expect("the text reads");
            inference.columns().to_vec()
        });

        assert_eq!(
            columns,
            [
                [
                    column("n", 0..1, Kind::Int),
                    column("column2", 0..0, Kind::Int)
                ],
                [
                    column("n", 0..1, Kind::Int),
                    column("rep", 2..5, Kind::String)
                ],
            ],
        );
    }

    #[test]
    fn an_unclosed_quote_stops_the_first_pass() {
        assert_refused_as_whole("a,b\n1,\"x\n", CsvOptions::default());
    }

    #[test]
    fn a_delimiter_past_ascii_refuses_the_first_pass() {
        let options = CsvOptions {
            delimiter: 0xc3,
            ..CsvOptions::default()
        };
        assert_refused_as_whole("a", options);
    }

    /// The header counts as a row and a blank line as none. A step past the end answers
    /// again.
    #[test]
    fn a_step_reads_a_bounded_number_of_rows() {
        let text = Arc::from("a\n1\n\n2\n3\n\n");
        let mut infer = Infer::new(text, CsvOptions::default()).expect("a comma splits cells");
        let steps: Vec<_> = iter::repeat_with(|| {
            let ended = infer.step(2).expect("the rows read").is_some();
            (ended, infer.read_bytes())
        })
        .take(4)
        .collect();

        assert_eq!(steps, [(false, 4), (false, 9), (true, 10), (true, 10)]);
    }
}
