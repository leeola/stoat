//! The `json-query-large` fixture, the log that the JsonQueryLarge board queries.
//!
//! The board shows what a pane says while a query reads a file of gigabytes. A file small
//! enough to commit is read before anyone looks, so the fixture has limits of its own, which
//! keep each run over its file out in the middle of the scan.

use crate::{
    fixture::{FixtureError, FixtureRepo},
    table::scan::{HeldScan, ScanLimits},
};
use std::{path::Path, time::Duration};

/// The count of the [`events`].
const EVENTS: usize = 4_452;

/// Commit the [`events`].
pub(super) fn materialize(dest: &Path) -> Result<(), FixtureError> {
    let mut repo = FixtureRepo::init(dest)?;
    repo.commit("initial commit", &[("events.ndjson", &events())])?;
    Ok(())
}

/// The limits that stop each run over the fixture's file at 46% of it, with about nine
/// seconds left, as the board draws its scan.
pub(super) fn limits() -> ScanLimits {
    ScanLimits {
        stream_bytes: 100_000,
        held: Some(HeldScan {
            records: 2_048,
            elapsed: Duration::from_secs(8),
        }),
        ..ScanLimits::default()
    }
}

/// The `events.ndjson` of the fixture, a log with an event for each second from 08:00:00 on.
///
/// One of each 512 events is an error, and every other error is one of the `billing` service.
/// So a filter for either keeps few events of a long scan.
///
/// The lines have one length, so the share of the events that a run has read is its share of
/// the bytes too.
fn events() -> String {
    let event = |index: usize| {
        let second = 8 * 3600 + index;
        let (hour, minute, second) = (second / 3600, second / 60 % 60, second % 60);
        let level = match index % 512 {
            7 => "error",
            _ => "debug",
        };
        let service = match index % 1024 {
            7 => "billing",
            _ => "gateway",
        };

        let event = format!(
            r#"{{"ts": "2026-07-04T{hour:02}:{minute:02}:{second:02}Z", "level": "{level}", "service": "{service}", "msg": "event {index:04}"}}"#
        );
        event + "\n"
    };
    (0..EVENTS).map(event).collect()
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    /// The events before the stop of a run hold four errors, two of them of the `billing`
    /// service, and take 46% of the text.
    #[test]
    fn a_run_stops_past_four_errors() {
        let text = super::events();
        let lines: Vec<&str> = text.lines().collect();
        let events: Vec<Value> = lines
            .iter()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();

        let stop = super::limits().held.unwrap().records as usize;
        let lines_of = |key: &str, value: &str| -> Vec<usize> {
            let read = events[..stop].iter().zip(1..);
            read.filter(|(event, _)| event[key] == value)
                .map(|(_, line)| line)
                .collect()
        };
        let read: usize = lines[..stop].iter().map(|line| line.len() + 1).sum();

        assert_eq!(
            (
                lines.len(),
                lines.iter().all(|line| line.len() == lines[0].len()),
                [lines[7], lines[4451]],
                lines_of("level", "error"),
                lines_of("service", "billing"),
                (text.len(), read * 100 / text.len()),
            ),
            (
                4452,
                true,
                [
                    r#"{"ts": "2026-07-04T08:00:07Z", "level": "error", "service": "billing", "msg": "event 0007"}"#,
                    r#"{"ts": "2026-07-04T09:14:11Z", "level": "debug", "service": "gateway", "msg": "event 4451"}"#,
                ],
                vec![8, 520, 1032, 1544],
                vec![8, 1032],
                (409_584, 46),
            ),
        );
    }
}
