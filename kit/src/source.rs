//! Where a query's rows come from, the relations its sources name and the
//! catalog that resolves those names.

use crate::{
    doc::{Doc, NodeRef},
    run::Match,
    span::Span,
    value::{Value, Whole},
};
use std::{collections::HashMap, iter, sync::Arc};

pub mod stream;

/// How many records a source reads between two ticks of its stream.
pub const TICK_RECORDS: u64 = 1024;

/// One record as a step sees it, with the node it came from.
///
/// `origin` survives the steps that keep a record's provenance, so a
/// mutation can write back to the file. `@key`, `@path` and the other fields
/// that tell a place in a file read it too, since a `value` that a step made is
/// in no file. `depth` counts the levels below the start of the `**` descent that
/// reached the record, which `@depth` answers. `parent` is the record that the
/// last `at` or `flatten` read to make the row, which `@parent` answers. A row
/// that no such step made has none.
///
/// `elements` holds the elements of a file that `flatten` steps put in the place
/// of their lists, in the order of the steps. A step that keeps `origin` keeps
/// them, also one that hides them from `value`, so a mutation writes the element
/// of the row and not the whole list.
///
/// `matches` holds the file values that made each filter true for the row, in
/// the order of the filters, when [`RunOptions::matches`] asks for them. A
/// filter that no file value made true adds nothing. A row that `flatten` makes
/// keeps the matches of its record, and one that `at`, `distinct`, `group`,
/// `aggregate`, or `join` makes starts with none.
///
/// [`RunOptions::matches`]: crate::run::RunOptions::matches
#[derive(Clone, Debug)]
pub struct Row {
    pub value: Value,
    pub origin: Option<NodeRef>,
    pub depth: Option<u32>,
    pub parent: Option<Parent>,
    pub elements: Vec<Element>,
    pub matches: Vec<Match>,
    /// The source records a regrouped row stands for, or `None` for a row with one origin or
    /// none.
    ///
    /// They stay with a row through each step that gives one row for it, also a `select` that
    /// drops the key fields. A row of an `at`, a `join`, or a `flatten` over a list has none, nor
    /// has one that a SQL engine regrouped.
    pub behind: Option<Arc<Behind>>,
}

impl Row {
    /// The row that `record`, a default record of a file, gives before any step.
    fn record(record: NodeRef) -> Row {
        Row {
            value: Value::Node(record.clone()),
            origin: Some(record),
            depth: None,
            parent: None,
            elements: Vec::new(),
            matches: Vec::new(),
            behind: None,
        }
    }

    /// The row with each node that it holds from a chunk of the text replaced by
    /// the same node of `whole`.
    ///
    /// The rows of one group share what stands behind them. `regrouped` keeps each
    /// that has moved, by the address it had, so the moved rows share it too.
    fn moved_to(
        self,
        whole: &mut Whole<'_>,
        regrouped: &mut HashMap<*const Behind, Arc<Behind>>,
    ) -> Row {
        let Row {
            value,
            origin,
            depth,
            parent,
            mut elements,
            mut matches,
            behind,
        } = self;
        for element in &mut elements {
            element.node = whole.node(&element.node);
        }
        for hit in matches.iter_mut().flat_map(|found| &mut found.hits) {
            hit.node = whole.node(&hit.node);
        }

        Row {
            value: value.moved_to(whole),
            origin: origin.map(|origin| whole.node(&origin)),
            depth,
            parent: parent.map(|parent| parent.moved_to(whole)),
            elements,
            matches,
            behind: behind.map(|behind| {
                let moved = regrouped
                    .entry(Arc::as_ptr(&behind))
                    .or_insert_with(|| Arc::new(behind.moved_to(whole)));
                Arc::clone(moved)
            }),
        }
    }
}

/// The record that an `at` or a `flatten` read to make a row.
///
/// It holds the origin of the row that the record was in as well. A step before the
/// `at` can have made the record, as a `derive` does, and `@parent.@key` reads the
/// place of such a parent from there.
#[derive(Clone, Debug)]
pub struct Parent {
    pub value: Value,
    pub origin: Option<NodeRef>,
}

impl Parent {
    /// The parent with each node that it holds from a chunk of the text replaced by the same
    /// node of `whole`.
    fn moved_to(&self, whole: &mut Whole<'_>) -> Parent {
        Parent {
            value: self.value.moved_to(whole),
            origin: self.origin.as_ref().map(|origin| whole.node(origin)),
        }
    }
}

impl From<&Row> for Parent {
    fn from(row: &Row) -> Parent {
        Parent {
            value: row.value.clone(),
            origin: row.origin.clone(),
        }
    }
}

/// The source records that a `group`, `distinct`, or `aggregate` made into one row.
///
/// See also:
/// - [`drill::back`] for the query that reads these records.
///
/// [`drill::back`]: crate::drill::back
#[derive(Clone, Debug, PartialEq)]
pub struct Behind {
    /// How many source records the row stands for.
    ///
    /// Each row that the step read counts as one, or as the records behind it where an earlier
    /// step regrouped it. The rows that one group gave share their records, which count once.
    ///
    /// The count is too high where a step between that group and this one spread its rows over
    /// several groups. Its records then count once for each of these, since a row keeps how many
    /// records stand behind it and not which ones.
    pub count: u64,
    /// The value of each key of the step, in the order of the keys, `None` where the records
    /// miss it.
    ///
    /// A `distinct` with no field has the whole record as its one key, and an `aggregate` has
    /// none.
    pub keys: Vec<Option<Value>>,
}

impl Behind {
    /// The records with each node that a key holds from a chunk of the text replaced by the same
    /// node of `whole`.
    fn moved_to(&self, whole: &mut Whole<'_>) -> Behind {
        let keys = self
            .keys
            .iter()
            .map(|key| key.as_ref().map(|key| key.moved_to(whole)));
        Behind {
            count: self.count,
            keys: keys.collect(),
        }
    }
}

/// An element that a `flatten` took from a list of a file.
///
/// The node alone does not tell which field of the row gave the element. A
/// `derive` can copy a list under another name, and the copy holds the very nodes
/// of the list, which stays whole beside it.
#[derive(Clone, Debug)]
pub struct Element {
    /// The keys from the row's value down to the list, as the `flatten` read them.
    pub path: Arc<[Arc<str>]>,
    pub node: NodeRef,
}

/// What a relation's stream yields.
#[derive(Clone, Debug)]
pub enum Scanned {
    Row(Row),
    /// The source has read [`TICK_RECORDS`] more records, and this many bytes of its text so
    /// far, 0 for a source with no text.
    Tick(u64),
    /// The source does not read, for this reason, which ends the stream.
    Failed(String),
}

/// A set of rows a source names, such as a parsed file.
pub trait Relation: Send + Sync {
    /// The name the relation is known by, such as its file's name.
    fn name(&self) -> &str;

    /// The count of rows, when the relation knows it without a scan.
    fn count(&self) -> Option<u64>;

    /// The names of the relation's columns, for a source with a header, which
    /// a result that keeps no rows still shows.
    fn columns(&self) -> Vec<Arc<str>> {
        Vec::new()
    }

    /// The rows, in the relation's order.
    fn scan(self: Arc<Self>) -> Box<dyn Iterator<Item = Row> + Send>;

    /// The rows of [`Relation::scan`] with ticks between them.
    ///
    /// A long scan can go through many rows that no filter keeps. A caller that reads the
    /// stream can report progress at each tick, and it stops the scan by dropping the stream.
    fn stream(self: Arc<Self>) -> Box<dyn Iterator<Item = Scanned> + Send> {
        ticking(self.scan())
    }

    /// The size in bytes of the text the relation reads, which its ticks count towards, or
    /// `None` for a source with no text.
    fn bytes(&self) -> Option<u64> {
        None
    }

    /// The relation as a table a SQL engine holds, when it is one.
    ///
    /// A run reads such a relation through one statement, which runs the
    /// leading steps of its plan that the engine runs with Kit's meaning,
    /// and never through [`Relation::scan`].
    fn sql(&self) -> Option<&dyn SqlRelation> {
        None
    }

    /// Whether the rows come in an order the relation defines, as a file's
    /// records come in the file's order.
    ///
    /// The rows of a SQL engine's table come in no defined order, so a `take`
    /// of them may keep others in the next run.
    fn ordered(&self) -> bool {
        self.sql().is_none()
    }
}

/// A relation that a SQL engine holds, which reads its rows by running a
/// statement over its table.
pub trait SqlRelation: Send + Sync {
    /// The table as the engine holds it, which a statement names and reads.
    fn table(&self) -> &SqlTable;

    /// Run `sql`, one `SELECT`, and answer its rows whole, one value per
    /// output column.
    ///
    /// It blocks until the statement ends.
    fn select(&self, sql: &str) -> Result<SqlResult, SqlError>;
}

/// A table of a SQL engine, which a compiled statement reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlTable {
    /// The identity that two tables must share to join in one statement.
    pub database: Arc<str>,
    pub schema: Arc<str>,
    pub name: Arc<str>,
    /// The table's columns, in their declared order.
    pub columns: Vec<SqlColumn>,
    /// Whether the engine numbers the table's rows in their order under the
    /// name `rowid`.
    pub row_ids: bool,
}

/// A column of a [`SqlTable`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlColumn {
    pub name: Arc<str>,
    pub ty: SqlType,
}

/// What a compiled step must know of a column's type to keep Kit's meaning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SqlType {
    Bool,
    /// An integer type, which is not `wide` when every value it holds is
    /// below 2^32 in size.
    Int {
        wide: bool,
    },
    /// A 64-bit float.
    Float,
    Decimal {
        width: u8,
        scale: u8,
    },
    Text,
    Date,
    Time,
    Timestamp,
    TimestampTz,
    /// A record of named fields, in their declared order.
    Struct(Vec<(Arc<str>, SqlType)>),
    /// A type that no step compares, sorts, or folds in the engine.
    Other,
}

/// The rows a statement gave.
#[derive(Clone, Debug, PartialEq)]
pub struct SqlResult {
    /// The engine's type text of each output column, such as `DECIMAL(10,2)`.
    pub types: Vec<String>,
    /// Each row's values, one per output column.
    pub rows: Vec<Vec<Value>>,
}

/// Why a statement gave no rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SqlError {
    /// The engine refused or failed the statement, for the reason its message
    /// gives.
    Failed(String),
    /// A cancel stopped the statement before it ended.
    Interrupted,
}

/// A parsed file as a relation, whose rows are its default records.
pub struct DocRelation(pub Arc<Doc>);

/// A relation that holds no row, standing for a source whose data the reader
/// of a query does not have.
pub struct EmptyRelation {
    name: String,
}

/// Resolves the sources a query names.
pub trait Catalog {
    /// The relation a query with no `from` reads, such as the file a grid
    /// shows.
    fn implied(&self) -> Option<Arc<dyn Relation>>;

    /// The relation `source` names, read with `options`.
    fn resolve(
        &self,
        source: SourceName<'_>,
        options: &[SourceOption],
    ) -> Result<Arc<dyn Relation>, SourceError>;
}

/// A catalog in which every source exists and holds no record.
///
/// A language server sees a query's text and not the sources it reads, which
/// belong to the editor session that runs the query. Under this catalog no
/// source is unknown, ambiguous, or unreadable, whatever its options, so a
/// plan's refusals come from the text alone.
pub struct EmptyCatalog;

/// What a `from` names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceName<'a> {
    /// A name the catalog knows, one string per dotted part, such as
    /// `crm.orders`.
    Name(&'a [String]),
    /// A file path in quotes.
    File(&'a str),
}

/// A source's `name:value` option, its value lowered to a constant.
///
/// A bare word reads as a string, a duration as its text, such as
/// `10seconds`, and a range as the list of its two bounds.
#[derive(Clone, Debug, PartialEq)]
pub struct SourceOption {
    pub name: String,
    pub value: Value,
    pub span: Span,
}

/// Why a catalog cannot resolve a source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceError {
    /// No source has the name.
    Unknown,
    /// Several sources match the name, which these name.
    Ambiguous(Vec<String>),
    /// The source refuses an option, for the reason the message gives.
    Option(String),
    /// The source exists but cannot be read, for the reason the message
    /// gives.
    Failed(String),
}

impl Relation for DocRelation {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn count(&self) -> Option<u64> {
        u64::try_from(self.0.record_count()).ok()
    }

    fn columns(&self) -> Vec<Arc<str>> {
        self.0
            .columns()
            .iter()
            .map(|column| Arc::clone(&column.name))
            .collect()
    }

    fn scan(self: Arc<Self>) -> Box<dyn Iterator<Item = Row> + Send> {
        let doc = Arc::clone(&self.0);
        Box::new(
            (0..doc.record_count())
                .filter_map(move |index| doc.record(index))
                .map(Row::record),
        )
    }

    fn bytes(&self) -> Option<u64> {
        u64::try_from(self.0.text().len()).ok()
    }
}

impl EmptyRelation {
    /// An empty relation known by `name`.
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }
}

impl Relation for EmptyRelation {
    fn name(&self) -> &str {
        &self.name
    }

    fn count(&self) -> Option<u64> {
        Some(0)
    }

    fn scan(self: Arc<Self>) -> Box<dyn Iterator<Item = Row> + Send> {
        Box::new(iter::empty())
    }
}

/// Answers the relation `this` for a query with no `from`, and for a named
/// source one known by its name as the query writes it, a dotted name's parts
/// joined with `.` and a file's path.
impl Catalog for EmptyCatalog {
    fn implied(&self) -> Option<Arc<dyn Relation>> {
        Some(Arc::new(EmptyRelation::new("this")))
    }

    fn resolve(
        &self,
        source: SourceName<'_>,
        _options: &[SourceOption],
    ) -> Result<Arc<dyn Relation>, SourceError> {
        let name = match source {
            SourceName::Name(parts) => parts.join("."),
            SourceName::File(path) => path.to_string(),
        };
        Ok(Arc::new(EmptyRelation::new(name)))
    }
}

/// `rows` with each node from a chunk of `text` replaced by the same node of `doc`, a whole
/// document of that text.
///
/// The rows of a run over a [`StreamRelation`] hold nodes of its chunks, which equal no node
/// of another document and keep the chunks in memory. The moved rows hold the nodes that a run
/// over `doc` gives, and no chunk.
///
/// `text` must be the [`Arc`] that the relation reads. A copy counts as another text, whose
/// nodes stay as they are. `doc` can hold a copy of its own.
///
/// Rows that share a value share the moved one too, but only within one call. A call for each
/// row of a `flatten` would copy the parent for each of them, so the rows of a run belong in
/// one call.
///
/// See also:
/// - [`Summary::moved_to`] for the records that the notes of the run hold.
///
/// [`StreamRelation`]: stream::StreamRelation
/// [`Summary::moved_to`]: crate::run::Summary::moved_to
pub fn moved_to(rows: Vec<Row>, text: &Arc<str>, doc: &Arc<Doc>) -> Vec<Row> {
    let mut whole = Whole::new(text, doc);
    let mut regrouped = HashMap::new();
    rows.into_iter()
        .map(|row| row.moved_to(&mut whole, &mut regrouped))
        .collect()
}

/// `rows` with a tick after every [`TICK_RECORDS`] of them.
///
/// A tick holds the offset where the text of the row before it ends, 0 for a row with no
/// origin.
fn ticking(
    mut rows: Box<dyn Iterator<Item = Row> + Send>,
) -> Box<dyn Iterator<Item = Scanned> + Send> {
    let (mut count, mut tick) = (0u64, None);
    Box::new(iter::from_fn(move || {
        if let Some(bytes) = tick.take() {
            return Some(Scanned::Tick(bytes));
        }

        let row = rows.next()?;
        count += 1;
        tick = count.is_multiple_of(TICK_RECORDS).then(|| {
            let origin = row.origin.as_ref();
            origin.map_or(0, |origin| origin.entry_span().end as u64)
        });
        Some(Scanned::Row(row))
    }))
}

#[cfg(test)]
mod tests {
    use super::{
        Behind, Catalog, DocRelation, Element, EmptyCatalog, Parent, Relation, Row, Scanned,
        SourceName,
        stream::{StreamFormat, StreamRelation},
    };
    use crate::{
        doc::{
            Doc, NodeRef,
            csv::{self, CsvOptions},
            json::{self, Dialect},
        },
        source,
        value::{Record, Value},
    };
    use std::{collections::HashSet, iter, sync::Arc};

    /// The rows that `text` gives while it is read as `dialect`, and the whole document of
    /// it.
    fn streamed(text: &Arc<str>, dialect: Dialect) -> (Vec<Row>, Arc<Doc>) {
        let format = StreamFormat::Json(dialect);
        let relation = StreamRelation::new("orders.json", Arc::clone(text), format);
        let doc = json::read("orders.json", Arc::clone(text), dialect);
        (Arc::new(relation).scan().collect(), doc)
    }

    #[test]
    fn a_doc_relation_scans_its_records_with_their_origins() {
        let doc = csv::parse("sales.csv", Arc::from("qty\n3\n4\n"), CsvOptions::default())
            .expect("the text parses");
        let relation = Arc::new(DocRelation(doc));
        let rows: Vec<(Option<Value>, Option<String>)> = Arc::clone(&relation)
            .scan()
            .map(|row| {
                (
                    row.value.field("qty"),
                    row.origin.map(|origin| origin.path()),
                )
            })
            .collect();

        assert_eq!(
            (relation.name(), relation.count(), rows),
            (
                "sales.csv",
                Some(2),
                vec![
                    (Some(Value::Int(3)), Some("$[0]".to_string())),
                    (Some(Value::Int(4)), Some("$[1]".to_string())),
                ],
            ),
        );
    }

    #[test]
    fn a_document_is_ordered() {
        let doc = json::read("orders.json", Arc::from("[{\"id\": 1}]"), Dialect::Json);
        assert!(
            DocRelation(doc).ordered(),
            "a file should order its records"
        );
    }

    /// A tick follows the last row too, which ends the second 1,024. A row with no origin has
    /// no place in a text.
    #[test]
    fn a_doc_relation_ticks_after_every_1024_rows() {
        let numbers: Vec<String> = (0..2048).map(|n| n.to_string()).collect();
        let text = format!("[{}]", numbers.join(", "));
        let size = text.len() as u64;
        let doc = json::read("numbers.json", Arc::from(text), Dialect::Json);
        let relation = Arc::new(DocRelation(Arc::clone(&doc)));

        let unplaced = Arc::clone(&relation).scan().map(|row| Row {
            origin: None,
            ..row
        });
        let ticks = |stream: Box<dyn Iterator<Item = Scanned> + Send>| {
            let mut rows = 0;
            let mut ticks = Vec::new();
            for item in stream {
                match item {
                    Scanned::Row(_) => rows += 1,
                    Scanned::Tick(bytes) => ticks.push((rows, bytes)),
                    Scanned::Failed(reason) => panic!("the list reads, not {reason}"),
                }
            }
            ticks
        };

        let end = |index| doc.record(index).expect("a record").entry_span().end as u64;
        assert_eq!(
            (
                relation.bytes(),
                ticks(source::ticking(Box::new(unplaced))),
                ticks(relation.stream()),
            ),
            (
                Some(size),
                vec![(1024, 0), (2048, 0)],
                vec![(1024, end(1023)), (2048, end(2047))],
            ),
        );
    }

    #[test]
    fn a_streamed_row_moves_onto_the_whole_document() {
        let text = Arc::from("{\"a\": [1, 2]}\n{\"a\": [3]}\n");
        let (rows, doc) = streamed(&text, Dialect::Ndjson);
        let path: Arc<[Arc<str>]> = Arc::from([Arc::from("a")]);
        let derived = rows.into_iter().map(|row| {
            let list = row.value.field("a").expect("a list").children();
            let nodes = list.iter().filter_map(Value::origin).cloned();
            let elements = nodes.map(|node| Element {
                path: Arc::clone(&path),
                node,
            });

            let mut fields = row.value.entries();
            fields.push((Arc::from("b"), Value::List(list.clone().into())));
            Row {
                value: Value::Record(Arc::new(Record::new(fields))),
                elements: elements.collect(),
                ..row
            }
        });

        let moved = source::moved_to(derived.collect(), &text, &doc);
        let whole = |node: &NodeRef| Arc::ptr_eq(node.doc(), &doc);
        let origins = moved.iter().flat_map(|row| &row.origin);
        let items = moved
            .iter()
            .flat_map(|row| row.value.field("b").expect("a list").children());
        let elements = moved.iter().flat_map(|row| &row.elements);
        assert_eq!(
            (
                origins.map(|node| (whole(node), node.span())).collect(),
                items.map(|item| item.origin().map(whole)).collect(),
                elements.map(|element| whole(&element.node)).collect(),
            ),
            (
                vec![(true, 0..13), (true, 14..24)],
                vec![Some(true); 3],
                vec![true; 3],
            ),
        );
    }

    #[test]
    fn a_node_of_another_text_stays() {
        let [text, copy] = ["[1]", "[1]"].map(Arc::<str>::from);
        let (_, doc) = streamed(&text, Dialect::Json);
        let other = json::read("other.json", copy, Dialect::Json);

        let rows = Arc::new(DocRelation(Arc::clone(&other))).scan().collect();
        let moved = source::moved_to(rows, &text, &doc);
        let origins: Vec<Option<NodeRef>> = moved.into_iter().map(|row| row.origin).collect();
        assert_eq!(origins, [other.record(0)]);
    }

    /// Two chunks hold the records of a list this long. The root of the first ends with its
    /// last record, so it is not the root of the whole list.
    #[test]
    fn the_records_of_every_chunk_move_and_a_shorter_root_stays() {
        let text = Arc::from(format!("[{}0]", "0, ".repeat(200)));
        let (mut rows, doc) = streamed(&text, Dialect::Json);
        let root = rows[0].value.origin().expect("a record").doc().root();
        rows[0].origin = Some(root.clone());

        let moved = source::moved_to(rows, &text, &doc);
        let origins: Vec<NodeRef> = moved.into_iter().flat_map(|row| row.origin).collect();
        let expected: Vec<NodeRef> = iter::once(root).chain(doc.records().skip(1)).collect();
        assert_eq!(origins, expected);
    }

    /// Two chunks hold the records of a list this long.
    #[test]
    fn a_record_has_one_place_in_a_chunk_and_in_the_whole_document() {
        let text = Arc::from(format!("[{}0]", "0, ".repeat(200)));
        let (rows, doc) = streamed(&text, Dialect::Json);
        let origins = rows.into_iter().flat_map(|row| row.origin);

        assert_eq!(
            origins.map(|node| node.place()).collect::<Vec<_>>(),
            doc.records().map(|node| node.place()).collect::<Vec<_>>(),
        );
    }

    /// Every row that `flatten` makes of a record has that record as its parent, and every row
    /// of a group has the same records behind it. A copy for each row would take memory by the
    /// square of the list.
    #[test]
    fn rows_that_share_a_value_share_the_moved_one() {
        let text = Arc::from("{\"a\": 1}\n{\"a\": 2}\n");
        let (rows, doc) = streamed(&text, Dialect::Ndjson);
        let records: Arc<[Value]> = rows.iter().map(|row| row.value.clone()).collect();
        let behind = Arc::new(Behind {
            count: 2,
            keys: vec![Some(rows[0].value.clone())],
        });
        let sharing = |row: Row| Row {
            parent: Some(Parent {
                value: Value::List(Arc::clone(&records)),
                origin: None,
            }),
            behind: Some(Arc::clone(&behind)),
            ..row
        };
        let rows = rows.into_iter().map(sharing).collect();
        drop((records, behind));

        let moved = source::moved_to(rows, &text, &doc);
        let parents = moved.iter().map(|row| match &row.parent {
            Some(Parent {
                value: Value::List(records),
                ..
            }) => Arc::as_ptr(records),
            other => panic!("the parent should stay a list, not {other:?}"),
        });
        let behind = moved.iter().flat_map(|row| &row.behind).map(Arc::as_ptr);
        let distinct: (HashSet<*const [Value]>, HashSet<*const Behind>) =
            (parents.collect(), behind.collect());
        assert_eq!(
            (distinct.0.len(), distinct.1.len()),
            (1, 1),
            "the rows should share one moved list and what moved behind them"
        );
    }

    /// The empty catalog answers a relation for a query with no `from`, for a
    /// dotted name, and for a file, each known by the name the query writes and
    /// holding no row.
    #[test]
    fn the_empty_catalog_answers_every_source_with_no_rows() {
        let catalog = EmptyCatalog;
        let parts = ["crm".to_string(), "orders".to_string()];
        let relations = [
            catalog.implied().expect("a relation for no `from`"),
            catalog
                .resolve(SourceName::Name(&parts), &[])
                .expect("a relation for a name"),
            catalog
                .resolve(SourceName::File("reps.csv"), &[])
                .expect("a relation for a file"),
        ];

        assert_eq!(
            relations.map(|relation| {
                let name = relation.name().to_string();
                (name, relation.count(), relation.scan().count())
            }),
            [
                ("this".to_string(), Some(0), 0),
                ("crm.orders".to_string(), Some(0), 0),
                ("reps.csv".to_string(), Some(0), 0),
            ],
        );
    }
}
