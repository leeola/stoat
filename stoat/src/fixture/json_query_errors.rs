//! The `json-query-errors` fixture, the orders that the JsonQueryErrors board queries.
//!
//! The board shows what a query says when it goes wrong. Its file holds the odd records
//! that each message counts, among orders that every query can read.

use crate::fixture::{FixtureError, FixtureRepo};
use std::path::Path;

/// Commit the orders of [`orders`].
pub(super) fn materialize(dest: &Path) -> Result<(), FixtureError> {
    let mut repo = FixtureRepo::init(dest)?;
    repo.commit("initial commit", &[("orders.json", &orders())])?;
    Ok(())
}

/// The `orders.json` of the fixture.
///
/// It lists 24 orders from the id 10241 on, each on a line of its own. What sets them apart
/// repeats every eight orders. So three have a string for their total, which a comparison
/// with a number skips, three have a null `shipped_at`, and three have none at all.
///
/// The paid orders are nine gold ones, six silver and three bronze, so a filter that asks
/// them for another tier keeps none.
///
/// No line passes 120 characters, so none wraps in a lone pane of 160 columns.
fn orders() -> String {
    let orders: Vec<String> = (0..24)
        .map(|index| {
            let (id, amount, turn) = (10241 + index, 52 + index, index % 8);
            let status = match turn {
                3 | 7 => "refunded",
                _ => "paid",
            };
            let tier = match turn {
                0 | 2 | 4 => "gold",
                6 => "bronze",
                _ => "silver",
            };

            let total = match turn {
                1 => format!(r#""{amount}.00""#),
                _ => format!("{amount}.00"),
            };
            let shipped = match turn {
                5 => "",
                7 => r#", "shipped_at": null"#,
                _ => r#", "shipped_at": "2026-01-04""#,
            };

            format!(
                r#"  {{"order_id": {id}, "status": "{status}", "customer": {{"tier": "{tier}"}}, "total": {total}{shipped}}}"#
            )
        })
        .collect();
    format!("[\n{}\n]\n", orders.join(",\n"))
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    /// The orders stand one to a line. Each odd value stands in three of them, and the paid
    /// ones count nine, six and three over the three tiers.
    #[test]
    fn orders_hold_each_odd_value_three_times() {
        let text = super::orders();
        let lines: Vec<&str> = text.lines().collect();
        let orders: Vec<Value> = serde_json::from_str(&text).unwrap();

        let places = |odd: fn(&Value) -> bool| -> Vec<usize> {
            (0..orders.len())
                .filter(|&place| odd(&orders[place]))
                .collect()
        };
        let paid = ["gold", "silver", "bronze"].map(|tier| {
            orders
                .iter()
                .filter(|order| order["status"] == "paid" && order["customer"]["tier"] == tier)
                .count()
        });

        assert_eq!(
            (
                (orders.len(), lines.len()),
                lines.iter().map(|line| line.len()).max(),
                [lines[0], lines[1], lines[25]],
                places(|order| order["total"].is_string()),
                places(|order| order.get("shipped_at").is_none()),
                places(|order| order.get("shipped_at").is_some_and(Value::is_null)),
                paid,
            ),
            (
                (24, 26),
                Some(120),
                [
                    "[",
                    r#"  {"order_id": 10241, "status": "paid", "customer": {"tier": "gold"}, "total": 52.00, "shipped_at": "2026-01-04"},"#,
                    "]",
                ],
                vec![1, 9, 17],
                vec![5, 13, 21],
                vec![7, 15, 23],
                [9, 6, 3],
            ),
        );
    }
}
