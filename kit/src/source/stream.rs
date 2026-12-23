//! A relation that reads a file's records from its text while a run pulls them.
//!
//! A file read whole gives no row before its last record is read, and its tree takes many
//! times the memory of its text. A run over a large file can read a [`StreamRelation`]
//! instead, which gives rows while it reads and holds the tree of one chunk of them.

use crate::{
    doc::{
        Doc, DocError, NodeRef,
        csv::{
            self, CsvOptions,
            chunk::{Infer, Inference},
        },
        json::{self, Dialect},
    },
    source::{Relation, Row, Scanned, TICK_RECORDS},
};
use std::{
    collections::VecDeque,
    mem,
    sync::{Arc, OnceLock},
};

/// The grammar a [`StreamRelation`] reads its text under.
#[derive(Clone, Copy, Debug)]
pub enum StreamFormat {
    Json(Dialect),
    Csv(CsvOptions),
}

/// A file's records, read from its text a chunk at a time.
///
/// Its rows are those of a [`DocRelation`] over the same text, and their nodes answer where
/// they stand in the whole file. It knows no count of them. The document of a row holds the
/// records of its chunk alone, so a query with a path from `$` needs the whole document
/// instead.
///
/// A JSON text whose root is no list is one chunk, which gives no row before the text is
/// read whole.
///
/// A chunk where the reader had to guess what the text means, as [`Doc::guessed`] decides,
/// gives no row and ends the stream with the place of the guess. A CSV text that does not
/// read ends its stream before the first row. A scan ends there too, and has no way to say
/// why.
///
/// The kind of a CSV column follows from all of its cells, so a CSV text is read once for
/// its columns before its first row comes. In a stream that makes this first pass, each of
/// the two passes counts for half of the bytes, so the ticks rise to the size of the text
/// once. Later streams over the same relation skip it.
///
/// [`DocRelation`]: crate::source::DocRelation
pub struct StreamRelation {
    name: Arc<str>,
    text: Arc<str>,
    format: StreamFormat,
    /// What the first pass over a CSV text answered, once one has ended.
    inference: OnceLock<Result<Arc<Inference>, DocError>>,
}

impl StreamRelation {
    /// The records of `text`, the file `name`, none of which is read yet.
    pub fn new(name: &str, text: Arc<str>, format: StreamFormat) -> StreamRelation {
        StreamRelation {
            name: Arc::from(name),
            text,
            format,
            inference: OnceLock::new(),
        }
    }

    /// What the first pass over a CSV text answers. It runs here when none has ended.
    fn inferred(&self, options: CsvOptions) -> &Result<Arc<Inference>, DocError> {
        self.inference.get_or_init(|| {
            let mut infer = Infer::new(Arc::clone(&self.text), options)?;
            loop {
                if let Some(inference) = infer.step(usize::MAX)? {
                    return Ok(Arc::new(inference));
                }
            }
        })
    }

    /// The phase that comes after a first pass which answered `inferred`.
    fn second_pass(&self, inferred: &Result<Arc<Inference>, DocError>) -> Phase {
        match inferred {
            Ok(inference) => Phase::Chunks(Box::new(csv::chunk::chunks(
                &self.name,
                Arc::clone(&self.text),
                Arc::clone(inference),
            ))),
            Err(error) => Phase::Failed(error.to_string()),
        }
    }
}

impl Relation for StreamRelation {
    fn name(&self) -> &str {
        &self.name
    }

    fn count(&self) -> Option<u64> {
        None
    }

    /// The names of a CSV text's columns, none for a text that does not read.
    ///
    /// Any row can hold one more column, so the first call reads the whole text, unless a
    /// stream has read it before.
    fn columns(&self) -> Vec<Arc<str>> {
        let StreamFormat::Csv(options) = self.format else {
            return Vec::new();
        };
        self.inferred(options)
            .iter()
            .flat_map(|inference| inference.columns())
            .map(|column| Arc::clone(&column.name))
            .collect()
    }

    fn scan(self: Arc<Self>) -> Box<dyn Iterator<Item = Row> + Send> {
        Box::new(self.stream().filter_map(|item| match item {
            Scanned::Row(row) => Some(row),
            Scanned::Tick(_) | Scanned::Failed(_) => None,
        }))
    }

    fn stream(self: Arc<Self>) -> Box<dyn Iterator<Item = Scanned> + Send> {
        Box::new(Stream::new(self))
    }

    fn bytes(&self) -> Option<u64> {
        u64::try_from(self.text.len()).ok()
    }
}

/// The items of one stream over a [`StreamRelation`].
struct Stream {
    relation: Arc<StreamRelation>,
    phase: Phase,
    /// The records of the last chunk that are still to come.
    records: VecDeque<NodeRef>,
    /// The bytes of the tick that comes before the next record.
    tick: Option<u64>,
    /// How many rows the stream gave.
    count: u64,
    /// Whether the stream makes both passes over a CSV text, so that each counts for half
    /// of the bytes.
    halved: bool,
}

/// What a [`Stream`] does once the records it holds have gone out.
enum Phase {
    /// Goes on with the first pass over a CSV text, which gives no row.
    Inferring(Infer),
    /// Reads the next chunk.
    Chunks(Box<dyn Iterator<Item = Arc<Doc>> + Send>),
    /// Says why the text does not read, and ends.
    Failed(String),
    Ended,
}

impl Stream {
    fn new(relation: Arc<StreamRelation>) -> Stream {
        let text = Arc::clone(&relation.text);
        let phase = match relation.format {
            StreamFormat::Json(dialect) => {
                Phase::Chunks(Box::new(json::chunk::chunks(&relation.name, text, dialect)))
            },
            StreamFormat::Csv(options) => match relation.inference.get() {
                Some(inferred) => relation.second_pass(inferred),
                None => match Infer::new(text, options) {
                    Ok(infer) => Phase::Inferring(infer),
                    Err(error) => Phase::Failed(error.to_string()),
                },
            },
        };

        Stream {
            halved: matches!(phase, Phase::Inferring(_)),
            relation,
            phase,
            records: VecDeque::new(),
            tick: None,
            count: 0,
        }
    }

    /// The row of `record`, with a tick due after it when it ends a count of
    /// [`TICK_RECORDS`].
    fn row(&mut self, record: NodeRef) -> Row {
        self.count += 1;
        self.tick = self.count.is_multiple_of(TICK_RECORDS).then(|| {
            let end = record.entry_span().end as u64;
            match self.halved {
                true => self.relation.text.len() as u64 / 2 + end / 2,
                false => end,
            }
        });
        Row::record(record)
    }
}

impl Iterator for Stream {
    type Item = Scanned;

    fn next(&mut self) -> Option<Scanned> {
        loop {
            if let Some(bytes) = self.tick.take() {
                return Some(Scanned::Tick(bytes));
            }
            if let Some(record) = self.records.pop_front() {
                return Some(Scanned::Row(self.row(record)));
            }

            match &mut self.phase {
                Phase::Inferring(infer) => match infer.step(TICK_RECORDS as usize).transpose() {
                    None => return Some(Scanned::Tick(infer.read_bytes() as u64 / 2)),
                    Some(inferred) => {
                        let inferred = self
                            .relation
                            .inference
                            .get_or_init(|| inferred.map(Arc::new));
                        self.phase = self.relation.second_pass(inferred);
                    },
                },
                Phase::Chunks(chunks) => match chunks.next() {
                    Some(chunk) => match guess(&chunk) {
                        Some(reason) => self.phase = Phase::Failed(reason),
                        None => self.records.extend(chunk.records()),
                    },
                    None => self.phase = Phase::Ended,
                },
                Phase::Failed(reason) => {
                    let reason = mem::take(reason);
                    self.phase = Phase::Ended;
                    return Some(Scanned::Failed(reason));
                },
                Phase::Ended => return None,
            }
        }
    }
}

/// The first place where the reader of `chunk` had to guess what the text means, as
/// `line L, column C: message`.
fn guess(chunk: &Doc) -> Option<String> {
    let problem = chunk.guessed()?;
    let (line, column) = chunk.position(problem.span.start);
    Some(format!("line {line}, column {column}: {}", problem.message))
}

#[cfg(test)]
mod tests {
    use super::{StreamFormat, StreamRelation};
    use crate::{
        doc::{
            Doc,
            csv::{self, CsvOptions},
            json::{self, Dialect},
        },
        fixtures::SALES,
        source::{DocRelation, Relation, Scanned},
        value::Value,
    };
    use std::{ops::Range, sync::Arc};

    fn records(text: &str, dialect: Dialect) -> (Arc<StreamRelation>, Arc<Doc>) {
        let text = Arc::from(text);
        let whole = json::read("t.json", Arc::clone(&text), dialect);
        let relation = StreamRelation::new("t.json", text, StreamFormat::Json(dialect));
        (Arc::new(relation), whole)
    }

    fn sheet(text: &str) -> (Arc<StreamRelation>, Arc<Doc>) {
        let (text, options) = (Arc::from(text), CsvOptions::default());
        let whole = csv::parse("t.csv", Arc::clone(&text), options).expect("the text reads");
        let relation = StreamRelation::new("t.csv", text, StreamFormat::Csv(options));
        (Arc::new(relation), whole)
    }

    /// A header and 1,500 rows.
    fn numbers() -> String {
        let rows: String = (0..1500).map(|n| format!("{n}\n")).collect();
        format!("n\n{rows}")
    }

    fn values(doc: &Arc<Doc>) -> Vec<Value> {
        doc.records().map(Value::from).collect()
    }

    /// The text of the 1,024th record of `doc`.
    fn entry(doc: &Arc<Doc>) -> Range<usize> {
        doc.record(1023).expect("the record").entry_span()
    }

    /// The values of the rows that a stream over `relation` gives, and each other item
    /// behind the count of the rows before it.
    fn streamed(relation: &Arc<StreamRelation>) -> (Vec<Value>, Vec<(usize, String)>) {
        let (mut rows, mut others) = (Vec::new(), Vec::new());
        for item in Arc::clone(relation).stream() {
            match item {
                Scanned::Row(row) => rows.push(row.value),
                Scanned::Tick(bytes) => others.push(tick(rows.len(), bytes as usize)),
                Scanned::Failed(reason) => others.push((rows.len(), format!("failed {reason}"))),
            }
        }
        (rows, others)
    }

    /// A tick at `bytes` with `rows` rows before it, as [`streamed`] answers it.
    fn tick(rows: usize, bytes: usize) -> (usize, String) {
        (rows, format!("tick {bytes}"))
    }

    /// The first pass over the CSV text counts its header as a row, so its tick stands where
    /// the 1,024th record starts.
    #[test]
    fn a_stream_gives_the_rows_a_whole_read_gives() {
        let lines: Vec<String> = (0..1500).map(|n| format!("{{\"n\": {n}}}")).collect();
        for ((relation, whole), passes) in [
            (records(&lines.join("\n"), Dialect::Ndjson), 1),
            (
                records(&format!("[{}]", lines.join(", ")), Dialect::Json),
                1,
            ),
            (sheet(&numbers()), 2),
        ] {
            let Range { start, end } = entry(&whole);
            let ticks = match passes {
                1 => vec![tick(1024, end)],
                _ => vec![
                    tick(0, start / 2),
                    tick(1024, whole.text().len() / 2 + end / 2),
                ],
            };

            assert_eq!(
                (streamed(&relation), relation.scan().count()),
                ((values(&whole), ticks), 1500),
            );
        }
    }

    #[test]
    fn a_second_stream_reads_a_csv_text_once() {
        let (relation, whole) = sheet(&numbers());
        let (rows, _) = streamed(&relation);

        assert_eq!(
            streamed(&relation),
            (rows, vec![tick(1024, entry(&whole).end)]),
            "a second stream should count the bytes of its one pass",
        );
    }

    /// The chunk with the guess gives none of its records, and no chunk comes after it.
    #[test]
    fn a_guessed_chunk_ends_the_stream_with_its_place() {
        let record = "{\"a\": 1}\n";
        for (before, guess, rows, reason) in [
            (128, "{\"a\": }", 128, "line 129, column 7: missing value"),
            (1, "{\"a\": }", 0, "line 2, column 7: missing value"),
            (1, "nope", 0, "line 2, column 1: unquoted text"),
        ] {
            let text = record.repeat(before) + guess + "\n" + &record.repeat(200);
            let (relation, whole) = records(&text, Dialect::Ndjson);

            assert_eq!(
                (streamed(&relation), relation.scan().count()),
                (
                    (
                        values(&whole)[..rows].to_vec(),
                        vec![(rows, format!("failed {reason}"))]
                    ),
                    rows,
                ),
            );
        }
    }

    /// An unclosed quote fails the first pass at its end, and a delimiter past ASCII before
    /// its start.
    #[test]
    fn a_csv_text_that_does_not_read_fails_without_a_row() {
        let options = CsvOptions::default();
        let odd = CsvOptions {
            delimiter: 0xc3,
            ..options
        };

        for (text, options) in [("a,b\n1,\"x\n", options), ("a", odd)] {
            let text = Arc::from(text);
            let error = csv::parse("t.csv", Arc::clone(&text), options).err();
            let reason = error.expect("the text does not read").to_string();
            let failed = (vec![], vec![(0, format!("failed {reason}"))]);

            let relation = StreamRelation::new("t.csv", text, StreamFormat::Csv(options));
            let relation = Arc::new(relation);
            assert_eq!(
                (streamed(&relation), relation.columns(), streamed(&relation)),
                (failed.clone(), vec![], failed),
            );
        }
    }

    #[test]
    fn a_csv_stream_names_its_columns() {
        let (relation, whole) = sheet(SALES);
        let whole = DocRelation(whole);

        assert_eq!(
            (relation.columns(), relation.bytes(), relation.count()),
            (whole.columns(), whole.bytes(), None),
        );
    }
}
