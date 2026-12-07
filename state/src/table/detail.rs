//! The detail rows an open table row lists under it.
//!
//! A DuckDB relation keeps each STRUCT, list, MAP, and JSON value as one grid
//! column, whose cell has room for a one-line preview alone. An open row lists
//! what each such value holds one level down, the fields of a STRUCT or a JSON
//! object and the elements of a list, a MAP, or a JSON array, each part a row
//! under its column's own row, as the StructTable board draws them.

use super::EngineType;
use crate::host::duckdb::types::DuckType;
use stoat_kit::{
    shape::{self, Column},
    source::Row,
    value::{Kind, Value},
};

/// One row of an open table row's detail block, a nested column's own row or
/// one part of its value.
#[derive(Clone, Debug, PartialEq)]
pub struct DetailRow {
    /// 0 for a nested column's own row and 1 for a part of its value.
    pub depth: u8,
    /// The column's name on its own row, and a part's field name or its place
    /// in its list as `[i]`.
    pub label: String,
    /// The value's type as the block reads it.
    ///
    /// A column's own row reads `STRUCT`, `JSON`, or a list's, an array's, or a
    /// map's Type Tag and its count. A part reads its DuckDB type's tag, a
    /// STRUCT element its field names in braces, and a part inside JSON the
    /// type a tree row reads.
    pub kind: String,
    /// The value the row shows, `None` on a column's own row when parts of it
    /// follow.
    pub value: Option<Value>,
    /// The index of the result column the row belongs to, which the cursor's
    /// column is while the cursor stands on the row.
    pub column: usize,
    /// The Kit text of the row's place in its result row, such as `customer`,
    /// `customer.tier`, or `items[0]`.
    pub path: String,
}

/// The detail rows of result row `row`, whose columns are `columns`, with each
/// column's DuckDB type in `engine` by its path.
///
/// Each column whose type is nested and whose cell holds a value other than
/// null lists its own row, then the parts of its value. One level opens, so a
/// part that is itself a record or a list shows the whole of it as its value.
pub(super) fn rows(columns: &[Column], engine: &[EngineType], row: &Row) -> Vec<DetailRow> {
    let mut rows = Vec::new();
    for (index, column) in columns.iter().enumerate() {
        let ty = engine
            .iter()
            .find(|engine| engine.path == column.path)
            .map(|engine| &engine.ty)
            .filter(|ty| ty.nested());
        let value = shape::cell(row, column).filter(|value| value.kind() != Kind::Null);
        let (Some(ty), Some(value)) = (ty, value) else {
            continue;
        };

        let parts = parts(ty, &value, column, index);
        rows.push(DetailRow {
            depth: 0,
            label: column.name.clone(),
            kind: own_kind(ty, &value),
            value: parts.is_empty().then_some(value),
            column: index,
            path: column.name.clone(),
        });
        rows.extend(parts);
    }
    rows
}

/// The type a nested column's own row reads for its `value` of type `ty`.
fn own_kind(ty: &DuckType, value: &Value) -> String {
    match ty {
        DuckType::Struct(_) => "STRUCT".to_string(),
        DuckType::Json => "JSON".to_string(),
        _ => format!("{} \u{b7} {}", ty.tag(), value.len().unwrap_or_default()),
    }
}

/// The rows of the parts of `value`, of type `ty`, in the result column
/// `column` at `index`.
///
/// A MAP arrives as a list of records of a `key` and a `value`, so its parts
/// are elements as a list's are.
fn parts(ty: &DuckType, value: &Value, column: &Column, index: usize) -> Vec<DetailRow> {
    match ty {
        DuckType::Struct(fields) => fields_of(value, column, index, |key| {
            fields
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, ty)| ty.tag())
        }),
        DuckType::List(element) | DuckType::Array(element, _) => {
            let kind = element_kind(element);
            elements_of(value, column, index, |_| kind.clone())
        },
        DuckType::Map(..) => elements_of(value, column, index, |_| "{key, value}".to_string()),
        DuckType::Json => match value.kind() {
            Kind::Record => fields_of(value, column, index, |_| None),
            Kind::List => elements_of(value, column, index, shape::kind_text),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// The rows of the fields of record `value`, each typed by `field_type` of its
/// key, or as a tree row reads its value where that gives none.
fn fields_of(
    value: &Value,
    column: &Column,
    index: usize,
    field_type: impl Fn(&str) -> Option<String>,
) -> Vec<DetailRow> {
    value
        .entries()
        .into_iter()
        .map(|(key, field)| {
            let path = {
                let mut path = column.path.clone();
                path.push(key.clone());
                shape::name(&path)
            };
            DetailRow {
                depth: 1,
                label: key.to_string(),
                kind: field_type(key.as_ref()).unwrap_or_else(|| shape::kind_text(&field)),
                value: Some(field),
                column: index,
                path,
            }
        })
        .collect()
}

/// The rows of the elements of list `value`, each typed by `element_type`.
fn elements_of(
    value: &Value,
    column: &Column,
    index: usize,
    element_type: impl Fn(&Value) -> String,
) -> Vec<DetailRow> {
    value
        .children()
        .into_iter()
        .enumerate()
        .map(|(at, element)| DetailRow {
            depth: 1,
            label: format!("[{at}]"),
            kind: element_type(&element),
            value: Some(element),
            column: index,
            path: format!("{}[{at}]", column.name),
        })
        .collect()
}

/// The type a list's element of type `ty` reads, a STRUCT's field names in
/// braces and any other type's tag.
fn element_kind(ty: &DuckType) -> String {
    match ty {
        DuckType::Struct(fields) => {
            let names: Vec<&str> = fields.iter().map(|(name, _)| name.as_str()).collect();
            format!("{{{}}}", names.join(", "))
        },
        _ => ty.tag(),
    }
}

#[cfg(test)]
mod tests {
    use super::{DetailRow, rows};
    use crate::{
        host::duckdb::types::DuckType,
        table::{EngineType, SourceFormat, read_doc},
    };
    use std::{slice, sync::Arc};
    use stoat_kit::{
        shape::{self, Column},
        source::Row,
        value::{Record, Value},
    };

    /// The columns of order 10243 of the StructTable board and their DuckDB
    /// types, as a relation's run sends them.
    const ORDER_TYPES: [(&str, &str); 6] = [
        ("order_id", "BIGINT"),
        (
            "customer",
            "STRUCT(\"name\" VARCHAR, tier VARCHAR, since VARCHAR)",
        ),
        ("items", "STRUCT(sku VARCHAR, qty INTEGER)[]"),
        ("tags", "VARCHAR[]"),
        ("meta", "JSON"),
        ("total", "DECIMAL(10,2)"),
    ];

    fn string(text: &str) -> Value {
        Value::Str(Arc::from(text))
    }

    fn record(fields: Vec<(&str, Value)>) -> Value {
        let fields = fields
            .into_iter()
            .map(|(name, value)| (Arc::from(name), value))
            .collect();
        Value::Record(Arc::new(Record::new(fields)))
    }

    fn item(sku: &str, qty: i64) -> Value {
        record(vec![("sku", string(sku)), ("qty", Value::Int(qty))])
    }

    /// The detail rows of one order whose `customer`, `items`, and `meta` cells
    /// hold `customer`, `items`, and the JSON text `meta`.
    fn order_details(customer: Value, items: Value, meta: Value) -> Vec<DetailRow> {
        let row = Row {
            value: record(vec![
                ("order_id", Value::Int(10243)),
                ("customer", customer),
                ("items", items),
                ("tags", Value::List(Arc::from([string("gift")]))),
                ("meta", meta),
                ("total", Value::Float(77.5)),
            ]),
            origin: None,
            depth: None,
        };
        let engine: Vec<EngineType> = ORDER_TYPES
            .iter()
            .map(|(name, text)| {
                let ty = DuckType::parse(text);
                EngineType {
                    path: vec![Arc::from(*name)],
                    tag: ty.tag(),
                    ty,
                }
            })
            .collect();
        let whole: Vec<_> = engine.iter().map(|engine| engine.path.clone()).collect();
        let columns: Vec<Column> = shape::columns_under(slice::from_ref(&row), &whole);
        rows(&columns, &engine, &row)
    }

    fn json(text: &str) -> Value {
        let doc = read_doc("meta", Arc::from(text), SourceFormat::Json).expect("the JSON reads");
        Value::Node(doc.root())
    }

    fn detail(
        (depth, column): (u8, usize),
        label: &str,
        kind: &str,
        value: Option<Value>,
        path: &str,
    ) -> DetailRow {
        DetailRow {
            depth,
            label: label.to_string(),
            kind: kind.to_string(),
            value,
            column,
            path: path.to_string(),
        }
    }

    /// Order 10243 lists its STRUCT's fields with their types, its list of
    /// STRUCTs' elements typed by the STRUCT's field names, and its JSON
    /// object's keys typed as the tree types a value, each part under its
    /// column's own row, as the StructTable board lists them.
    #[test]
    fn a_struct_a_struct_list_and_a_json_cell_list_their_parts() {
        let kai = record(vec![
            ("name", string("Kai")),
            ("tier", string("gold")),
            ("since", string("2019")),
        ]);
        let items = Value::List(Arc::from([item("mat", 1), item("pen", 4), item("mug", 1)]));
        let meta = json(r#"{"source":"web","note":"wrap it"}"#);

        assert_eq!(
            order_details(kai, items, meta),
            [
                detail((0, 1), "customer", "STRUCT", None, "customer"),
                detail(
                    (1, 1),
                    "name",
                    "VARCHAR",
                    Some(string("Kai")),
                    "customer.name"
                ),
                detail(
                    (1, 1),
                    "tier",
                    "VARCHAR",
                    Some(string("gold")),
                    "customer.tier"
                ),
                detail(
                    (1, 1),
                    "since",
                    "VARCHAR",
                    Some(string("2019")),
                    "customer.since"
                ),
                detail((0, 2), "items", "STRUCT[] \u{b7} 3", None, "items"),
                detail(
                    (1, 2),
                    "[0]",
                    "{sku, qty}",
                    Some(item("mat", 1)),
                    "items[0]"
                ),
                detail(
                    (1, 2),
                    "[1]",
                    "{sku, qty}",
                    Some(item("pen", 4)),
                    "items[1]"
                ),
                detail(
                    (1, 2),
                    "[2]",
                    "{sku, qty}",
                    Some(item("mug", 1)),
                    "items[2]"
                ),
                detail((0, 4), "meta", "JSON", None, "meta"),
                detail(
                    (1, 4),
                    "source",
                    "string",
                    Some(string("web")),
                    "meta.source"
                ),
                detail(
                    (1, 4),
                    "note",
                    "string",
                    Some(string("wrap it")),
                    "meta.note"
                ),
            ],
        );
    }

    /// A null STRUCT and a null JSON cell list no row, and an empty list lists
    /// its own row with its value, since no part follows it.
    #[test]
    fn a_null_nested_cell_lists_nothing() {
        let empty = Value::List(Arc::from([]));

        assert_eq!(
            order_details(Value::Null, empty.clone(), Value::Null),
            [detail(
                (0, 2),
                "items",
                "STRUCT[] \u{b7} 0",
                Some(empty),
                "items"
            )],
        );
    }
}
