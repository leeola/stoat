//! The minimap strip of a data diff, one line per row the body shows.
//!
//! A Table Diff's row is a row pair, and a Structured Diff's is a shown row
//! with each closed fold as one. Each row draws as one bar from the strip's
//! left edge, in the color and at the length the TableDiff or the StructDiff
//! board gives the bar of a row that changes that way. The strip keeps one
//! line per row at any length. The terminal slides it over a diff longer than
//! the strip, as it slides the git status modal's strip, so no band of rows
//! folds into one strip row and no Coverage Rail stands beside it.

use super::{
    ClassTable, EdgeClass, LineRuns, MAX_COLUMNS, SYNC_BUDGET, SYNC_SLICE,
    diff_changes::mark_run,
    emit::{WEIGHTED_RUN_PROTOCOL, convert_minimap_runs},
};
use crate::{
    app::Stoat,
    data_diff::{DataDiffBody, DataDiffId, DataDiffState, StripMark},
    pool_state::non_pane_pool,
    workspace::WorkspaceId,
};
use std::time::Duration;
use stoat_widgets::pool::MinimapWindowInputs;
use stoatty_protocol::command::{self, MinimapDropCommand, MinimapLinesCommand};

/// The columns of a Table Diff's bars, an unchanged pair's, a changed pair's,
/// and a one-sided pair's.
///
/// They are 80, 70, and 90 percent of the strip, as the TableDiff board draws
/// its bars.
const TABLE_BAR_COLUMNS: [u32; 3] = [
    MAX_COLUMNS * 4 / 5,
    MAX_COLUMNS * 7 / 10,
    MAX_COLUMNS * 9 / 10,
];

/// The columns of a Structured Diff's bars, 85 percent of the strip for every
/// row as the StructDiff board draws them.
const TREE_BAR_COLUMNS: [u32; 3] = [MAX_COLUMNS * 17 / 20; 3];

/// The minimap strip of one data diff, kept in step with the diff's rows.
///
/// The terminal holds `held` lines. A landed read, an opened fold, or a new
/// class table starts a pass that sends every row a slice at a time under the
/// sync budget. The pass ends by cutting the held lines past the last row.
pub struct DataDiffStrip {
    content_id: u32,
    /// Time one sync spends building lines before it leaves the rest of a pass
    /// for the next frame.
    pub budget: Duration,
    /// The diff's [`DataDiffState::rows_version`] and the class table version
    /// the last pass started for, or `None` before the first.
    key: Option<(u64, u64)>,
    /// The lines the terminal holds.
    held: u32,
    /// The first row the pass in flight has not sent yet, or `None` once the
    /// held lines show the rows.
    next: Option<u32>,
    /// The strip that the diff's last thumb went on, or `None` before its
    /// first.
    thumb: Option<u32>,
}

impl DataDiffStrip {
    /// A strip on content store `content_id`, holding no line.
    pub(crate) fn new(content_id: u32) -> Self {
        Self {
            content_id,
            budget: SYNC_BUDGET,
            key: None,
            held: 0,
            next: None,
            thumb: None,
        }
    }

    /// The id of the strip's content store on the terminal.
    pub fn content_id(&self) -> u32 {
        self.content_id
    }

    /// Whether the last sync left rows of a pass unsent.
    pub fn build_pending(&self) -> bool {
        self.next.is_some()
    }
}

/// The minimap lines of the rows `marks` holds, one per row.
///
/// Each line is one bar from column 0 at full weight. An unchanged row's bar
/// runs `widths[0]` columns in the diff text's gray and a changed row's
/// `widths[1]` in the modified color. A row that one version lacks runs
/// `widths[2]` in the added or the removed color.
pub fn mark_lines(marks: &[StripMark], widths: [u32; 3], table: &ClassTable) -> Vec<LineRuns> {
    marks
        .iter()
        .map(|mark| {
            let (class, width) = match mark {
                StripMark::Same => (EdgeClass::DiffText, widths[0]),
                StripMark::Changed => (EdgeClass::Modified, widths[1]),
                StripMark::Added => (EdgeClass::Added, widths[2]),
                StripMark::Removed => (EdgeClass::Removed, widths[2]),
            };
            let mut line = LineRuns::default();
            if let Some(run) = mark_run(class, 0, width, table) {
                line.push(run);
            }
            line
        })
        .collect()
}

/// Bring the strip of each data diff of workspace `ws_id` in step with the
/// diff's rows, and append the splices to `out`.
///
/// The strip of a diff that closed drops its store. Every other strip runs a
/// pass once its diff's read lands, a fold opens, or the class table moves.
pub(crate) fn sync_data_diff_strips(stoat: &mut Stoat, ws_id: WorkspaceId, out: &mut Vec<u8>) {
    let weighted = stoat.stoatty_protocol >= WEIGHTED_RUN_PROTOCOL;
    let Stoat {
        workspaces,
        surface,
        minimap_class_table,
        executor,
        ..
    } = stoat;
    let data_diff_strips = &mut surface.ledger.data_diff_strips;
    let Some(ws) = workspaces.get(ws_id) else {
        return;
    };

    data_diff_strips.retain(|&(strip_ws, id), strip| {
        let live = strip_ws != ws_id || ws.data_diffs.contains_key(id);
        if !live {
            let drop = MinimapDropCommand {
                content_id: strip.content_id,
            };
            command::encode_minimap_drop_into(out, &drop);
        }
        live
    });

    for (&(strip_ws, id), strip) in data_diff_strips.iter_mut() {
        let Some(state) = ws.data_diffs.get(id).filter(|_| strip_ws == ws_id) else {
            continue;
        };
        let started = executor.now();
        let budget = strip.budget;
        let spent = || executor.now().duration_since(started) >= budget;
        sync_strip(strip, state, minimap_class_table, weighted, spent, out);
    }
}

/// Place the thumb of data diff `id` in workspace `ws_id` on strip
/// `strip_id`, over the rows that the diff's last paint showed.
///
/// The thumb passes the change gate the editor thumbs pass, under a pool id of
/// its own. The first thumb a diff places on a strip skips the gate. A strip
/// that showed another diff's thumb over the same rows would hold it back
/// otherwise, though the terminal retired that thumb once the scene stopped
/// declaring the strip.
pub(crate) fn emit_data_diff_thumb(
    stoat: &mut Stoat,
    ws_id: WorkspaceId,
    id: DataDiffId,
    strip_id: u32,
    out: &mut Vec<u8>,
) {
    let Stoat {
        workspaces,
        surface,
        ..
    } = stoat;
    let smooth_scroll = &mut surface.ledger.smooth_scroll;
    let data_diff_strips = &mut surface.ledger.data_diff_strips;
    let Some(strip) = data_diff_strips.get_mut(&(ws_id, id)) else {
        return;
    };
    let Some(state) = workspaces.get(ws_id).and_then(|ws| ws.data_diffs.get(id)) else {
        return;
    };

    if strip.thumb != Some(strip_id) {
        strip.thumb = Some(strip_id);
        smooth_scroll.forget_minimap_view(strip_id);
    }
    let (top, rows) = state.strip_window();
    smooth_scroll.emit_minimap_view(
        out,
        strip_id,
        non_pane_pool::DATA_DIFF_THUMB,
        MinimapWindowInputs::new(top, state.rows_version, rows),
        || (top, rows.saturating_mul(256)),
    );
}

/// Run `strip`'s pass over the rows of `state`, and append its splices to
/// `out`.
///
/// A pass starts at row 0 when the diff's rows version or the class table's
/// version differs from the strip's last pass. Each slice of at most
/// [`SYNC_SLICE`] rows replaces the held lines it lands on and extends them
/// past their end. A pass leaves the rest for the next sync once `spent`
/// answers true after a slice, and ends by cutting the held lines past the
/// last row.
fn sync_strip(
    strip: &mut DataDiffStrip,
    state: &DataDiffState,
    table: &ClassTable,
    weighted: bool,
    spent: impl Fn() -> bool,
    out: &mut Vec<u8>,
) {
    let key = (state.rows_version, table.class_version);
    if strip.key != Some(key) {
        strip.key = Some(key);
        strip.next = Some(0);
    }
    let Some(mut row) = strip.next else {
        return;
    };

    let marks = state.strip_marks();
    let widths = match &state.body {
        DataDiffBody::Tree(_) => TREE_BAR_COLUMNS,
        DataDiffBody::Table(_) | DataDiffBody::Pending | DataDiffBody::Failed(_) => {
            TABLE_BAR_COLUMNS
        },
    };
    let target = u32::try_from(marks.len()).unwrap_or(u32::MAX);
    let content_id = strip.content_id;
    let mut send = |start: u32, removed: u32, lines: Vec<LineRuns>| {
        let splice = MinimapLinesCommand {
            content_id,
            start,
            removed,
            lines: lines.into_iter().map(convert_minimap_runs).collect(),
        };
        match weighted {
            true => command::encode_minimap_runs_into(out, &splice),
            false => command::encode_minimap_lines_into(out, &splice),
        }
    };

    loop {
        let end = row.saturating_add(SYNC_SLICE).min(target);
        if end > row {
            let removed = (end - row).min(strip.held.saturating_sub(row));
            let lines = mark_lines(&marks[row as usize..end as usize], widths, table);
            send(row, removed, lines);
            strip.held = strip.held - removed + (end - row);
        }
        row = end;

        if row >= target {
            let excess = strip.held.saturating_sub(target);
            if excess > 0 {
                send(target, excess, Vec::new());
                strip.held = target;
            }
            strip.next = None;
            return;
        }
        if spent() {
            strip.next = Some(row);
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{DataDiffStrip, mark_lines, sync_strip};
    use crate::{
        buffer::BufferId,
        data_diff::{DataDiffBody, DataDiffState, StripMark, TableSides},
        minimap::{ClassTable, EdgeClass, LineRuns, Run, SYNC_SLICE},
        table::{self, SourceFormat},
        test_fixture::table::{SALES_HEAD, SALES_WORK},
        theme::Theme,
    };
    use std::sync::Arc;
    use stoatty_protocol::command::{Command, decode_stream};

    /// Each pair is one bar from column 0 at full weight, an unchanged pair's
    /// in the diff gray, a changed pair's in the modified color, and a
    /// one-sided pair's in its side's color.
    #[test]
    fn a_pair_is_one_bar_in_its_change_color() {
        let table = table();
        let bar = |len: u8, class: EdgeClass| {
            let mut line = LineRuns::default();
            line.push(Run {
                start_col: 0,
                len,
                class: table.edge_class(class),
                weight: u8::MAX,
            });
            line
        };
        let marks = [
            StripMark::Same,
            StripMark::Changed,
            StripMark::Removed,
            StripMark::Added,
        ];

        assert_eq!(
            mark_lines(&marks, [96, 84, 108], &table),
            [
                bar(96, EdgeClass::DiffText),
                bar(84, EdgeClass::Modified),
                bar(108, EdgeClass::Removed),
                bar(108, EdgeClass::Added),
            ],
        );
    }

    /// A pass sends every pair of a diff once, as one splice over the lines
    /// the strip holds. A pass over a shorter diff replaces the held lines it
    /// lands on and then cuts the rest, and a sync over the version the strip
    /// holds sends nothing.
    #[test]
    fn a_pass_sends_every_pair_and_cuts_the_rest() {
        let long = diff_of(SALES_HEAD, SALES_WORK, 1);
        let five = ids(5);
        let short = diff_of(&five, &five, 2);
        let table = table();
        let mut strip = DataDiffStrip::new(7);
        let mut pass = |state: &DataDiffState| {
            let mut out = Vec::new();
            sync_strip(&mut strip, state, &table, true, || false, &mut out);
            splices(&out)
        };

        assert_eq!(
            [pass(&long), pass(&short), pass(&short)],
            [vec![(0, 0, 22)], vec![(0, 5, 5), (5, 17, 0)], Vec::new()],
        );
    }

    /// A pass whose budget runs out sends a slice and leaves the rest for the
    /// next sync, which goes on from the pair it stopped at.
    #[test]
    fn a_pass_out_of_budget_goes_on_at_the_next_sync() {
        let rows = ids(600);
        let state = diff_of(&rows, &rows, 1);
        let table = table();
        let mut strip = DataDiffStrip::new(7);
        let mut sync = || {
            let mut out = Vec::new();
            sync_strip(&mut strip, &state, &table, true, || true, &mut out);
            (splices(&out), strip.build_pending())
        };

        assert_eq!(
            [sync(), sync()],
            [
                (vec![(0, 0, SYNC_SLICE as usize)], true),
                (vec![(SYNC_SLICE, 0, 600 - SYNC_SLICE as usize)], false),
            ],
        );
    }

    /// A diff of `head` and `work`, two csv texts, whose reads landed
    /// `version` times.
    fn diff_of(head: &str, work: &str, version: u64) -> DataDiffState {
        let read = |text: &str| {
            table::read_doc("t.csv", Arc::from(text), SourceFormat::Csv, None)
                .expect("the text reads as a table")
        };
        let mut state = DataDiffState::new(
            BufferId::new(0),
            "t.csv".to_string(),
            SourceFormat::Csv,
            None,
        );
        state.body = DataDiffBody::Table(TableSides::new(read(head), read(work)));
        state.rows_version = version;
        state
    }

    /// A csv text of one `id` column holding `count` rows, the ids from 0 on.
    fn ids(count: usize) -> String {
        let rows: String = (0..count).map(|id| format!("{id}\n")).collect();
        format!("id\n{rows}")
    }

    /// The `(start, removed, lines)` of every splice `out` holds.
    fn splices(out: &[u8]) -> Vec<(u32, u32, usize)> {
        decode_stream(out)
            .into_iter()
            .filter_map(|command| match command {
                Command::MinimapLines(splice) => {
                    Some((splice.start, splice.removed, splice.lines.len()))
                },
                _ => None,
            })
            .collect()
    }

    /// The class table of a theme that styles nothing.
    fn table() -> ClassTable {
        ClassTable::from_theme(&Theme::empty())
    }
}
