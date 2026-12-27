//! How far a run over a large source has read, and when it says so.
//!
//! A run over a small source ends before a reader looks for it. One over a file of
//! gigabytes stays out for many seconds, and without a word a pane would look stuck.
//! Such a run reports its scan at a steady beat, behind the rows that it has kept up to
//! there. A reader who has seen enough can stop it, and those rows stay.

use crate::{
    cell_text,
    table::{STREAM_BYTES, TableState, scoped},
};
use std::time::Duration;
use stoat_kit::{chip::Chip, run::Progress, source::Relation};

/// How long a run goes on before its first report, so that one which ends sooner never
/// shows a scan that is gone at once.
const SCAN_DELAY: Duration = Duration::from_millis(200);

/// The time from one report of a run to the next.
///
/// Each report takes a turn of the run loop and a repaint, and so do the rows that go out
/// with it.
const SCAN_EVERY: Duration = Duration::from_millis(100);

/// The [`ScanLimits::records`] that the program runs with.
const SCAN_RECORDS: u64 = 100_000;

/// The size past which a table's run reads its file as a stream and reports its scan.
#[derive(Clone, Copy, Debug)]
pub struct ScanLimits {
    /// The size of a file's text in bytes past which a run reads it as a stream, so that
    /// rows come while it reads, rather than whole before it starts.
    ///
    /// A run over such a text reports its scan, whether it streams the text or finds it
    /// parsed. Tests set a small limit, so a text of a few bytes streams.
    pub stream_bytes: usize,
    /// The count of records past which a run over a shorter text reports its scan too.
    pub records: u64,
    /// Where each run that reports its scan stops, or `None` for runs that read on to
    /// their end.
    pub held: Option<HeldScan>,
}

impl ScanLimits {
    /// The size in bytes of the text that `relation` reads, or `None` for a source whose
    /// run reports no scan, since it holds no text or a small one.
    pub(super) fn sizable(&self, relation: &dyn Relation) -> Option<u64> {
        let total = relation.bytes()?;
        let long = total > self.stream_bytes as u64;
        let many = || relation.count().is_some_and(|count| count > self.records);
        (long || many()).then_some(total)
    }
}

impl Default for ScanLimits {
    fn default() -> ScanLimits {
        ScanLimits {
            stream_bytes: STREAM_BYTES,
            records: SCAN_RECORDS,
            held: None,
        }
    }
}

/// Where a run stops to read and stays out, with the time it says it took.
///
/// A test and a fixture show a scan in the middle by it, which a run that reads on would
/// pass at the speed of the machine.
#[derive(Clone, Copy, Debug)]
pub struct HeldScan {
    /// The records to read before the stop, which comes at the next tick of the source.
    pub records: u64,
    pub elapsed: Duration,
}

/// How far a run has read, while it is out or where the reader stopped it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Scan {
    pub progress: Progress,
    /// The size in bytes of the text that the run reads, which [`Progress::bytes`] counts
    /// up to.
    pub total: u64,
    /// The time since the run started.
    pub elapsed: Duration,
    /// Whether the reader stopped the run there.
    pub stopped: bool,
}

impl Scan {
    /// The share of the text that the run has read, rounded to a whole percent.
    ///
    /// It is 99 at most. The rows of a `sort` still come once the text is read, and a full
    /// share would say that the run has ended.
    pub fn percent(&self) -> u64 {
        let percent = (self.progress.bytes * 100 + self.total / 2).checked_div(self.total);
        percent.unwrap_or(0).min(99)
    }

    /// The size read out of the size of the text, such as `1.1 / 2.4 GB`.
    ///
    /// Both read in the unit of the whole, so that the first grows toward the second.
    pub fn sizes(&self) -> String {
        let total = decimal_size(self.total);
        let read = self.progress.bytes;
        match unit_of(self.total) {
            Some((unit, _)) => format!("{:.1} / {total}", read as f64 / unit),
            None => format!("{read} / {total}"),
        }
    }

    /// The share read, the records read, the rows kept and the time left, such as
    /// `46% · 8.9 M lines · 3,140 matches · ~9 s left`.
    ///
    /// `noun` is the word for one record, such as `line`. The words have no time left until
    /// the first bytes are read, since that goes by the rate of the run so far.
    pub fn words(&self, noun: &str) -> String {
        let records = match self.progress.records {
            1 => format!("1 {noun}"),
            records => format!("{} {noun}s", short_count(records)),
        };
        let matches = self.matches();

        let share = format!("{}%", self.percent());
        [Some(share), Some(records), Some(matches), self.time_left()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" \u{b7} ")
    }

    /// Where the reader stopped the run and the rows it had kept by then, such as
    /// `stopped at 46% · 3,140 matches`.
    pub fn stopped_words(&self) -> String {
        format!("stopped at {}% \u{b7} {}", self.percent(), self.matches())
    }

    /// The count of the rows kept, such as `3,140 matches`.
    fn matches(&self) -> String {
        match self.progress.matched {
            1 => "1 match".to_string(),
            matched => format!("{} matches", short_count(matched)),
        }
    }

    /// The time that the rest of the text takes at the rate of the run so far, such as
    /// `~9 s left`, or `None` while no byte is read.
    ///
    /// From two minutes on it reads in whole minutes.
    fn time_left(&self) -> Option<String> {
        let read = self.progress.bytes;
        if read == 0 {
            return None;
        }

        let rest = self.total.saturating_sub(read);
        let seconds = (self.elapsed.as_secs_f64() * rest as f64 / read as f64).round() as u64;
        Some(match seconds {
            0..120 => format!("~{seconds} s left"),
            _ => format!("~{} min left", (seconds + 30) / 60),
        })
    }
}

/// When a run over a sizable source reports its scan.
pub(super) struct ScanReport {
    total: u64,
    held: Option<HeldScan>,
    started: Duration,
    /// The time that the next report waits for.
    due: Duration,
    /// The [`Progress::bytes`] that a held run had read short of its stop.
    short: u64,
}

impl ScanReport {
    /// The reports of a run over a text of `total` bytes that starts at `now`.
    pub(super) fn new(total: u64, held: Option<HeldScan>, now: Duration) -> ScanReport {
        ScanReport {
            total,
            held,
            started: now,
            due: now + SCAN_DELAY,
            short: 0,
        }
    }

    /// The scan to report at `now` of a run that has come as far as `progress`, or `None`
    /// while the next report is not due.
    ///
    /// A held run reports at its stop alone, whatever the time.
    pub(super) fn at(&mut self, now: Duration, progress: Progress) -> Option<Scan> {
        let elapsed = match self.held {
            Some(held) if progress.records < held.records => {
                self.short = progress.bytes;
                return None;
            },
            // The bytes read move at a tick alone. The rows ahead of the tick can fill a
            // batch, whose scan would hold the records of the stop and too few bytes.
            Some(_) if progress.bytes == self.short => return None,
            Some(held) => held.elapsed,
            None if now < self.due => return None,
            None => {
                self.due = now + SCAN_EVERY;
                now.saturating_sub(self.started)
            },
        };

        Some(Scan {
            progress,
            total: self.total,
            elapsed,
            stopped: false,
        })
    }
}

impl TableState {
    /// The words that say which step of the query keeps the rows of a scan back, and why.
    ///
    /// They are the step's lead, such as `sort holds rows`, and the rest of its sentence,
    /// such as ` until the scan ends: it needs every match to know the newest 200.`
    ///
    /// Such a step gives no row before it has read every match, and the steps after it wait
    /// with it, so the first one in the query speaks for them. The rows of a query with no
    /// such step come while the run reads, so it has no words, and neither does a query whose
    /// run is not out as [`Self::scans`] says.
    pub fn holding(&self) -> Option<[String; 2]> {
        if !self.scans() {
            return None;
        }

        let (step, need) = self.chips.iter().enumerate().find_map(|(at, step)| {
            let need = need_of(step, &self.chips[at + 1..])?;
            Some((step.keyword, need))
        })?;
        Some([
            format!("{step} holds rows"),
            format!(" until the scan ends: it needs every match to {need}."),
        ])
    }
}

/// `bytes` in the largest of the units GB, MB and KB, each a power of 1000, that it fills,
/// to one decimal place, such as `2.4 GB`.
///
/// Fewer than 1000 bytes read as a whole number, such as `999 B`.
pub fn decimal_size(bytes: u64) -> String {
    match unit_of(bytes) {
        Some((unit, word)) => format!("{:.1} {word}", bytes as f64 / unit),
        None => format!("{bytes} B"),
    }
}

/// The bytes and the word of the unit that `bytes` read in, or `None` for fewer than 1000
/// bytes, which read as a whole number.
fn unit_of(bytes: u64) -> Option<(f64, &'static str)> {
    // A size that one decimal place would round up to 1000 reads in the next unit.
    match bytes {
        0..1_000 => None,
        1_000..999_950 => Some((1e3, "KB")),
        999_950..999_950_000 => Some((1e6, "MB")),
        _ => Some((1e9, "GB")),
    }
}

/// `count` with its thousands grouped by commas, such as `3,140`, or in millions to one
/// decimal place from a million on, such as `8.9 M`.
fn short_count(count: u64) -> String {
    match usize::try_from(count) {
        Ok(count) if count < 1_000_000 => cell_text::grouped(count),
        _ => format!("{:.1} M", count as f64 / 1e6),
    }
}

/// What the step of the chip `step` needs every match for before it gives its first row, or
/// `None` for a step that gives its rows while the run reads.
///
/// `after` holds the chips that follow in the query.
fn need_of(step: &Chip, after: &[Chip]) -> Option<String> {
    Some(match step.keyword {
        "sort" => sort_need(step, after),
        "group" => "fill each group".to_string(),
        "aggregate" => "total them".to_string(),
        "distinct" => "tell which repeat".to_string(),
        _ => return None,
    })
}

/// What a `sort` by the key of the chip `key` needs every match for.
///
/// A `take` among the chips `after` it keeps the records up to one, such as the newest 200.
/// They are the newest where a time runs down, and the first of the order by any other key.
fn sort_need(key: &Chip, after: &[Chip]) -> String {
    let last = after
        .iter()
        .find(|chip| chip.keyword == "take")
        .and_then(|take| take.label.rsplit([' ', '.']).next()?.parse::<u64>().ok());
    let Some(last) = last else {
        return "order them".to_string();
    };

    let runs_down = key.label.starts_with('\u{2193}');
    let name = key.column.as_deref().and_then(scoped::last_name);
    match runs_down && name.is_some_and(|name| reads_as_time(&name)) {
        true => format!("know the newest {last}"),
        false => format!("know the first {last}"),
    }
}

/// Whether `name` is one that a field with a time in it goes by, such as `ts` or `created_at`.
fn reads_as_time(name: &str) -> bool {
    matches!(name, "ts" | "time" | "timestamp" | "date")
        || ["_at", "_ts"].iter().any(|end| name.ends_with(end))
}

#[cfg(test)]
mod tests {
    use super::{HeldScan, Scan, ScanLimits, ScanReport, decimal_size};
    use crate::test_fixture::table::over;
    use std::{sync::Arc, time::Duration};
    use stoat_kit::{
        doc::json::{self, Dialect},
        run::Progress,
        source::{DocRelation, EmptyRelation, Relation},
    };

    /// A run that has read `records` records of 31 bytes and kept two.
    fn read(records: u64) -> Progress {
        Progress {
            records,
            bytes: records * 31,
            matched: 2,
        }
    }

    /// The words of the step of `query` that holds rows back, over a scan that is out or that
    /// the reader `stopped`.
    fn holding(query: &str, stopped: bool) -> Option<[String; 2]> {
        let mut table = over("events.json", query);
        table.scan = Some(Scan {
            progress: read(1),
            total: 62,
            elapsed: Duration::ZERO,
            stopped,
        });
        table.holding()
    }

    #[test]
    fn a_scan_reports_after_200_ms_then_every_100_ms() {
        let start = Duration::from_secs(5);
        let mut report = ScanReport::new(63_488, None, start);
        let elapsed = [0, 199, 200, 250, 299, 300, 450].map(|ms| {
            let scan = report.at(start + Duration::from_millis(ms), read(1));
            scan.map(|scan| scan.elapsed.as_millis())
        });

        assert_eq!(
            elapsed,
            [None, None, Some(200), None, None, Some(300), Some(450)],
        );
    }

    #[test]
    fn a_held_scan_reports_at_its_records_with_its_own_time() {
        let elapsed = Duration::from_secs(8);
        let held = HeldScan {
            records: 1024,
            elapsed,
        };
        let mut report = ScanReport::new(63_488, Some(held), Duration::ZERO);
        let scans = [(900, 512), (1, 1024)]
            .map(|(ms, records)| report.at(Duration::from_millis(ms), read(records)));

        let stop = Scan {
            progress: read(1024),
            total: 63_488,
            elapsed,
            stopped: false,
        };
        assert_eq!(scans, [None, Some(stop)]);
    }

    /// The bytes read stand at those of the tick before until the next one, also after
    /// the last record ahead of the stop has come.
    #[test]
    fn a_held_scan_waits_for_the_bytes_of_its_last_record() {
        let held = HeldScan {
            records: 2048,
            elapsed: Duration::ZERO,
        };
        let mut report = ScanReport::new(63_488, Some(held), Duration::ZERO);
        let events = [
            (1024, 0),
            (1024, 1024),
            (1536, 1024),
            (2048, 1024),
            (2048, 2048),
        ];
        let bytes = events.map(|(records, ticked)| {
            let progress = Progress {
                records,
                ..read(ticked)
            };
            report
                .at(Duration::ZERO, progress)
                .map(|scan| scan.progress.bytes)
        });

        assert_eq!(bytes, [None, None, None, None, Some(2048 * 31)]);
    }

    #[test]
    fn a_share_rounds_and_never_reads_as_whole() {
        let percent = |bytes, total| {
            Scan {
                progress: Progress { bytes, ..read(1) },
                total,
                elapsed: Duration::ZERO,
                stopped: false,
            }
            .percent()
        };

        assert_eq!(
            [
                percent(0, 200),
                percent(1, 200),
                percent(92, 201),
                percent(200, 200),
                percent(0, 0),
            ],
            [0, 1, 46, 99, 0],
        );
    }

    #[test]
    fn a_scan_reads_its_share_and_the_time_left() {
        let words = |bytes, records, matched, ms| {
            let scan = Scan {
                progress: Progress {
                    records,
                    bytes,
                    matched,
                },
                total: 2_400_000_000,
                elapsed: Duration::from_millis(ms),
                stopped: false,
            };
            (scan.sizes(), scan.words("line"))
        };
        let read = |sizes: &str, words: &str| (sizes.to_string(), words.to_string());

        assert_eq!(
            [
                words(1_104_000_000, 8_900_000, 3_140, 7_667),
                words(0, 0, 0, 200),
                words(1_200_000_000, 1, 1, 119_400),
                words(1_200_000_000, 999_999, 1_000_000, 119_500),
                words(800_000_000, 2, 2, 74_999),
                words(2_400_000_000, 2, 2, 74_999),
            ],
            [
                read(
                    "1.1 / 2.4 GB",
                    "46% \u{b7} 8.9 M lines \u{b7} 3,140 matches \u{b7} ~9 s left",
                ),
                read("0.0 / 2.4 GB", "0% \u{b7} 0 lines \u{b7} 0 matches"),
                read(
                    "1.2 / 2.4 GB",
                    "50% \u{b7} 1 line \u{b7} 1 match \u{b7} ~119 s left",
                ),
                read(
                    "1.2 / 2.4 GB",
                    "50% \u{b7} 999,999 lines \u{b7} 1.0 M matches \u{b7} ~2 min left",
                ),
                read(
                    "0.8 / 2.4 GB",
                    "33% \u{b7} 2 lines \u{b7} 2 matches \u{b7} ~3 min left",
                ),
                read(
                    "2.4 / 2.4 GB",
                    "99% \u{b7} 2 lines \u{b7} 2 matches \u{b7} ~0 s left",
                ),
            ],
        );
    }

    #[test]
    fn a_stopped_scan_says_where_it_stopped() {
        let words = |bytes, matched| {
            Scan {
                progress: Progress {
                    records: 1,
                    bytes,
                    matched,
                },
                total: 200,
                elapsed: Duration::ZERO,
                stopped: true,
            }
            .stopped_words()
        };

        assert_eq!(
            [words(0, 0), words(92, 1), words(200, 3_140)],
            [
                "stopped at 0% \u{b7} 0 matches",
                "stopped at 46% \u{b7} 1 match",
                "stopped at 99% \u{b7} 3,140 matches",
            ],
        );
    }

    /// Both sizes read in the unit of the whole text, whatever the part read would read in
    /// by itself.
    #[test]
    fn the_part_read_takes_the_unit_of_the_whole() {
        let sizes = |bytes, total| {
            Scan {
                progress: Progress { bytes, ..read(1) },
                total,
                elapsed: Duration::ZERO,
                stopped: false,
            }
            .sizes()
        };

        assert_eq!(
            [
                sizes(31, 999),
                sizes(999, 63_488),
                sizes(999_949, 999_950),
                sizes(50_000_000, 2_400_000_000),
            ],
            [
                "31 / 999 B",
                "1.0 / 63.5 KB",
                "1.0 / 1.0 MB",
                "0.1 / 2.4 GB"
            ],
        );
    }

    /// The first step that holds rows speaks, whatever stands around it. The records that a
    /// `sort` knows count up to the last one that the `take` after it keeps.
    #[test]
    fn a_holding_step_says_what_it_waits_for() {
        let says = |step: &str, need: &str| {
            Some([
                format!("{step} holds rows"),
                format!(" until the scan ends: it needs every match to {need}."),
            ])
        };

        assert_eq!(
            [
                "sort {-ts} | take 200",
                "sort {-total} | take 5",
                "sort {n}",
                "sort {-created_at} | take 3",
                "sort {-ts} | filter n > 3 | take 5..10",
                "take 9 | sort {-ts}",
                "group {level} (aggregate {k = count this})",
                "aggregate {k = count this} | sort {-ts}",
                "filter n > 3 | distinct {level}",
                "take 5",
            ]
            .map(|query| holding(query, false)),
            [
                says("sort", "know the newest 200"),
                says("sort", "know the first 5"),
                says("sort", "order them"),
                says("sort", "know the newest 3"),
                says("sort", "know the newest 10"),
                says("sort", "order them"),
                says("group", "fill each group"),
                says("aggregate", "total them"),
                says("distinct", "tell which repeat"),
                None,
            ],
        );
    }

    /// The last name of the first key says whether a sort runs down a time.
    #[test]
    fn a_sort_down_a_time_knows_the_newest() {
        let newest = |keys: &str| {
            let words = holding(&format!("sort {{{keys}}} | take 3"), false);
            words.expect("a holding sort")[1].ends_with("know the newest 3.")
        };

        let times = [
            "-ts",
            "-time",
            "-timestamp",
            "-date",
            "-sent_ts",
            "-meta.ts",
            "-ts, n",
        ];
        let others = [
            "ts", "-n, -ts", "-dated", "-ts.n", "-seat", "-cats", "-len ts",
        ];
        assert_eq!(
            (times.map(newest), others.map(newest)),
            ([true; 7], [false; 7]),
        );
    }

    #[test]
    fn a_stopped_scan_holds_no_rows_back() {
        assert_eq!(holding("sort {-ts}", true), None);
    }

    #[test]
    fn a_long_text_and_one_of_many_records_are_sizable() {
        let text = "{\"n\": 1}\n{\"n\": 2}\n{\"n\": 3}\n";
        let doc: Arc<dyn Relation> = Arc::new(DocRelation(json::read(
            "n.ndjson",
            Arc::from(text),
            Dialect::Ndjson,
        )));
        let sizable = |relation: &dyn Relation, stream_bytes, records| {
            let limits = ScanLimits {
                stream_bytes,
                records,
                held: None,
            };
            limits.sizable(relation)
        };

        let size = text.len();
        assert_eq!(
            [
                sizable(&*doc, size - 1, 3),
                sizable(&*doc, size, 2),
                sizable(&*doc, size, 3),
                sizable(&EmptyRelation::new("this"), 0, 0),
            ],
            [Some(size as u64), Some(size as u64), None, None],
        );
    }

    #[test]
    fn sizes_read_in_powers_of_1000() {
        assert_eq!(
            [999, 63_488, 999_949, 999_950, 999_950_000, 2_400_000_000].map(decimal_size),
            ["999 B", "63.5 KB", "999.9 KB", "1.0 MB", "1.0 GB", "2.4 GB"],
        );
    }
}
