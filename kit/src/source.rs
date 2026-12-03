//! Where a query's rows come from, the relations its sources name and the
//! catalog that resolves those names.

use crate::{
    doc::{Doc, NodeRef},
    span::Span,
    value::Value,
};
use std::sync::Arc;

/// One record as a step sees it, with the node it came from.
///
/// `origin` survives the steps that keep a record's provenance, so a
/// mutation can write back to the file. `depth` counts the levels below the
/// start of the `..` descent that reached the record, which `@depth` answers.
#[derive(Clone, Debug)]
pub struct Row {
    pub value: Value,
    pub origin: Option<NodeRef>,
    pub depth: Option<u32>,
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
}

/// A parsed file as a relation, whose rows are its default records.
pub struct DocRelation(pub Arc<Doc>);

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
                .map(|node| Row {
                    value: Value::Node(node.clone()),
                    origin: Some(node),
                    depth: None,
                }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{DocRelation, Relation};
    use crate::{
        doc::csv::{self, CsvOptions},
        value::Value,
    };
    use std::sync::Arc;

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
}
