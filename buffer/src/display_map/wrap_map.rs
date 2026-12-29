use super::{
    fold_map::FoldOffset,
    highlights::{Chunk, HighlightCursor, HighlightEndpoints},
    tab_map::{self, TabChunks, TabPoint, TabSnapshot},
};
use std::{
    borrow::Cow,
    cmp::Ordering,
    collections::VecDeque,
    future::Future,
    mem,
    ops::{Deref, Range},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use stoat_scheduler::{Executor, Task};
use stoat_text::{
    Bias, ContextLessSummary, Cursor, Dimension, Dimensions, Item, SeekTarget, SumTree,
    patch::{Edit, Patch},
};
use tokio::sync::Notify;

#[derive(Copy, Clone, Default, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WrapPoint(pub TabPoint);

impl WrapPoint {
    pub fn new(row: u32, column: u32) -> Self {
        Self(TabPoint::new(row, column))
    }

    pub fn row(&self) -> u32 {
        self.0.row()
    }

    pub fn column(&self) -> u32 {
        self.0.column()
    }
}

impl From<TabPoint> for WrapPoint {
    fn from(point: TabPoint) -> Self {
        Self(point)
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum WrapRowKind {
    Primary,
    Continuation,
}

#[derive(Clone, Debug, Default)]
struct TransformSummary {
    input_rows: u32,
    output_rows: u32,
}

impl ContextLessSummary for TransformSummary {
    fn add_summary(&mut self, other: &Self) {
        self.input_rows += other.input_rows;
        self.output_rows += other.output_rows;
    }
}

/// One wrapped line's breaks, or a run of consecutive rows that do not wrap.
///
/// Which of the two a transform is shows in `wrap_columns`. A non-empty list
/// belongs to exactly one line, so `input_rows` is 1 and `output_rows` is the
/// number of sub-rows. An empty list is a run covering `input_rows` rows one
/// output row each, and carries no payload at all.
///
/// Runs are what keep the tree small. Most lines in a file do not wrap, and
/// with wrapping off none of them do, so a row-per-transform tree holds tens of
/// megabytes of empty payload on a large file. A single unwrapped row is a run
/// of one, which is why the two cases need no separate spelling.
#[derive(Clone, Debug)]
struct Transform {
    summary: TransformSummary,
    /// Tab column each sub-row of this line starts at, or empty for a run.
    ///
    /// Read it through [`Transform::wrap_column`] and
    /// [`Transform::next_wrap_column`], which answer a run as the single row
    /// starting at column 0 that it is.
    wrap_columns: Vec<u32>,
    /// The wrapped line's tab-expanded length. Zero on a run, whose rows are
    /// measured through the tab layer instead.
    tab_line_len: u32,
    /// Display columns each continuation row is indented by, the line's
    /// leading whitespace plus [`CONTINUATION_INDENT`] capped at half the wrap
    /// width. Zero on a non-wrapping or single-row transform. Baked into the
    /// display columns of every `sub_row > 0`, so the synthetic margin needs no
    /// special casing downstream.
    indent: u32,
}

impl Transform {
    /// Tab column `sub_row` starts at.
    ///
    /// Sub-row 0 of a non-wrapping line starts at column 0, which the empty
    /// `wrap_columns` leaves implicit.
    fn wrap_column(&self, sub_row: usize) -> u32 {
        self.wrap_columns.get(sub_row).copied().unwrap_or(0)
    }

    /// Tab column the row after `sub_row` starts at, or `None` when `sub_row`
    /// runs to the end of the line.
    fn next_wrap_column(&self, sub_row: usize) -> Option<u32> {
        self.wrap_columns.get(sub_row + 1).copied()
    }

    /// The sub-row holding `tab_col`.
    fn sub_row_at(&self, tab_col: u32) -> usize {
        self.wrap_columns
            .partition_point(|&c| c <= tab_col)
            .saturating_sub(1)
    }

    /// Whether this transform covers a run of unwrapped rows.
    fn is_run(&self) -> bool {
        self.wrap_columns.is_empty()
    }

    /// Split an offset from this transform's first output row into the input
    /// row it lands on and the sub-row within that line.
    ///
    /// A run advances the input row and stays on sub-row 0. A wrapped line
    /// holds one input row and reads the offset as its sub-row.
    fn split(&self, output_offset: u32) -> (u32, usize) {
        if self.is_run() {
            (output_offset, 0)
        } else {
            (0, output_offset as usize)
        }
    }

    /// The reverse of [`Transform::split`], from an offset into this
    /// transform's input rows and the tab column asked about.
    fn locate(&self, input_offset: u32, tab_col: u32) -> (u32, usize) {
        if self.is_run() {
            (input_offset, 0)
        } else {
            let sub_row = self.sub_row_at(tab_col);
            (sub_row as u32, sub_row)
        }
    }
}

/// Append `rows` unwrapped rows, merging them into the last transform when it
/// is a run.
///
/// Nothing distinguishes one run of unwrapped rows from the next, so two
/// adjacent runs grow the tree for no reason. Zero rows push nothing, which is
/// what lets callers hand over a gap without checking it first.
fn push_run(transforms: &mut SumTree<Transform>, rows: u32) {
    if rows == 0 {
        return;
    }

    let mut merged = false;
    transforms.update_last(
        |last| {
            if last.is_run() {
                last.summary.input_rows += rows;
                last.summary.output_rows += rows;
                merged = true;
            }
        },
        (),
    );

    if !merged {
        transforms.push(
            Transform {
                summary: TransformSummary {
                    input_rows: rows,
                    output_rows: rows,
                },
                wrap_columns: Vec::new(),
                tab_line_len: 0,
                indent: 0,
            },
            (),
        );
    }
}

impl Item for Transform {
    type Summary = TransformSummary;

    fn summary(&self, _cx: ()) -> TransformSummary {
        self.summary.clone()
    }
}

#[derive(Copy, Clone, Default, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct InputRow(u32);

impl<'a> Dimension<'a, TransformSummary> for InputRow {
    fn zero(_cx: ()) -> Self {
        InputRow(0)
    }

    fn add_summary(&mut self, summary: &'a TransformSummary, _cx: ()) {
        self.0 += summary.input_rows;
    }
}

#[derive(Copy, Clone, Default, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct OutputRow(u32);

impl<'a> Dimension<'a, TransformSummary> for OutputRow {
    fn zero(_cx: ()) -> Self {
        OutputRow(0)
    }

    fn add_summary(&mut self, summary: &'a TransformSummary, _cx: ()) {
        self.0 += summary.output_rows;
    }
}

impl<'a> SeekTarget<'a, TransformSummary, Dimensions<InputRow, OutputRow>> for OutputRow {
    fn cmp(&self, cursor_location: &Dimensions<InputRow, OutputRow>, _cx: ()) -> Ordering {
        Ord::cmp(&self.0, &cursor_location.1.0)
    }
}

/// Rows an edit may span and still rewrap on the run loop.
const WRAP_SYNC_THRESHOLD: u32 = 100;

/// Bytes an edit may span and still rewrap on the run loop.
///
/// A row count alone lets one keystroke in a multi-megabyte line rewrap the
/// whole line inline, that line being a single row. What the rewrap costs is
/// the text it walks, so the gate reads both.
const WRAP_SYNC_MAX_BYTES: usize = 64 * 1024;

/// Cells a continuation row stands past its line's leading whitespace.
///
/// The cells set the row off from the start of its line, and the last two of
/// them leave room for the Wrap Mark and the space after it.
const CONTINUATION_INDENT: u32 = 4;

/// The Wrap Mark, U+21B3, which opens a continuation row two cells before its
/// text so a reader tells the row from a new line.
pub const WRAP_MARK: &str = "\u{21b3}";

pub struct WrapMap {
    snapshot: WrapSnapshot,
    pending_edits: VecDeque<(TabSnapshot, Patch<u32>)>,
    interpolated_edits: Patch<u32>,
    edits_since_sync: Patch<u32>,
    wrap_width: Option<u32>,
    background_task: Option<Task<(WrapSnapshot, Patch<u32>)>>,
    /// How many entries [`Self::pending_edits`] held when the running task was
    /// spawned, which is exactly what it will have applied when it finishes.
    ///
    /// The queue keeps growing while the task runs, so its result covers only
    /// this prefix. Dropping the rest would strand an edit, or a wrap-width
    /// change queued in the same call that polled the task to completion.
    background_edits_taken: usize,
    executor: Executor,
    /// Woken when a background rewrap finishes.
    ///
    /// Nothing else moves when one lands. The buffer, fold, and inlay versions
    /// are all unchanged, so without this the settled wrapping would wait for
    /// whatever the user happened to do next while long lines rendered
    /// unwrapped.
    redraw: Arc<Notify>,
    /// Counts syncs that produced rows different from the ones before them.
    ///
    /// Unlike the fold layer's version, which counts fold operations, this
    /// counts *output* changes, because that is what something caching a
    /// painted pane needs to key on. A settled background rewrap moves it even
    /// though no buffer, fold, or inlay version did, which is exactly the case
    /// a version below this layer cannot report.
    version: u64,
    /// Counts the background rewraps that landed, which [`Self::version`] does
    /// not tell from an edit.
    landed_rewraps: u64,
}

#[derive(Clone)]
pub struct WrapSnapshot {
    tab_snapshot: TabSnapshot,
    transforms: SumTree<Transform>,
    wrap_width: Option<u32>,
    total_rows: u32,
    pub interpolated: bool,
    /// The [`WrapMap`] version this snapshot was handed out at.
    ///
    /// Only meaningful on a snapshot that came back from [`WrapMap::sync`],
    /// which stamps it. The ones the rebuild helpers construct carry zero until
    /// then, since a snapshot that never left the map has nobody to compare it
    /// against.
    version: u64,
}

impl Deref for WrapSnapshot {
    type Target = TabSnapshot;
    fn deref(&self) -> &TabSnapshot {
        &self.tab_snapshot
    }
}

impl WrapMap {
    pub fn new(
        tab_snapshot: TabSnapshot,
        wrap_width: Option<u32>,
        executor: Executor,
        redraw: Arc<Notify>,
    ) -> (Self, Arc<WrapSnapshot>) {
        let snapshot = build_snapshot(tab_snapshot, wrap_width);
        let snapshot_arc = Arc::new(snapshot.clone());
        let map = WrapMap {
            snapshot,
            pending_edits: VecDeque::new(),
            interpolated_edits: Patch::empty(),
            edits_since_sync: Patch::empty(),
            wrap_width,
            background_task: None,
            background_edits_taken: 0,
            executor,
            redraw,
            version: 0,
            landed_rewraps: 0,
        };
        (map, snapshot_arc)
    }

    /// Whether the displayed wrapping is still provisional.
    ///
    /// True while a background rewrap is running, and while the snapshot only
    /// carries interpolated edits, which is the state a large edit batch leaves
    /// behind. Callers that cache a snapshot must re-sync while this holds,
    /// since the settled wrapping arrives with no version change to notice.
    pub fn background_pending(&self) -> bool {
        self.background_task.is_some() || self.snapshot.interpolated
    }

    /// How many background rewraps landed.
    pub fn landed_rewraps(&self) -> u64 {
        self.landed_rewraps
    }

    pub fn sync(
        &mut self,
        tab_snapshot: TabSnapshot,
        tab_edits: &Patch<u32>,
    ) -> (Arc<WrapSnapshot>, Patch<u32>) {
        let wrap_width_changed = self.wrap_width != self.snapshot.wrap_width;
        let new_fold_ver = tab_snapshot.fold_snapshot().version();
        let new_buf_ver = tab_snapshot.fold_snapshot().inlay_snapshot().version();
        let new_inlay_ver = tab_snapshot.fold_snapshot().inlay_snapshot().inlay_version;
        let old_fold_ver = self.snapshot.tab_snapshot.fold_snapshot().version();
        let old_buf_ver = self
            .snapshot
            .tab_snapshot
            .fold_snapshot()
            .inlay_snapshot()
            .version();
        let old_inlay_ver = self
            .snapshot
            .tab_snapshot
            .fold_snapshot()
            .inlay_snapshot()
            .inlay_version;
        let version_changed = new_fold_ver != old_fold_ver
            || new_buf_ver != old_buf_ver
            || new_inlay_ver != old_inlay_ver;

        let needs_full_rebuild = wrap_width_changed || (version_changed && tab_edits.is_empty());

        if self.should_defer_rewrap(tab_snapshot.line_count()) {
            if self.background_task.is_none() {
                self.queue_rewrap(tab_snapshot);
            } else if !tab_edits.is_empty() {
                // A rewrap is already running for an earlier width. Its result
                // will be re-checked against the current one when it lands, but
                // any text edited meanwhile still has to be carried.
                self.pending_edits
                    .push_back((tab_snapshot, tab_edits.clone()));
            }
            self.flush_edits();
        } else if needs_full_rebuild {
            // A rewrap still on the pool started from an older tab snapshot,
            // so its result holds rows from before this rebuild. The rebuild
            // covers every edit the queue holds, so the rewrap, its queue,
            // and the provisional edits it reported all go.
            self.background_task = None;
            self.background_edits_taken = 0;
            self.pending_edits.clear();
            self.interpolated_edits = Patch::empty();
            let old_line_count = self.snapshot.line_count();
            self.snapshot = build_snapshot(tab_snapshot, self.wrap_width);
            let new_line_count = self.snapshot.line_count();
            self.edits_since_sync = self.edits_since_sync.compose([Edit {
                old: 0..old_line_count,
                new: 0..new_line_count,
            }]);
        } else if !tab_edits.is_empty() && self.wrap_width.is_some() {
            self.pending_edits
                .push_back((tab_snapshot, tab_edits.clone()));
            self.flush_edits();
        } else if !tab_edits.is_empty() {
            // No wrapping: apply identity
            let interpolated = self.snapshot.interpolate(tab_snapshot, tab_edits);
            self.edits_since_sync = self
                .edits_since_sync
                .compose(interpolated.edits().iter().cloned());
            self.snapshot.interpolated = false;
        } else if self.background_pending() {
            // A finished background rewrap is only picked up by flush_edits, and
            // nothing new arrives to trigger it. Without this the settled
            // wrapping would wait for the user's next edit.
            self.flush_edits();
        }

        // Every path above composes what it changed into `edits_since_sync`
        // before returning, so this one place sees all of them, and a sync that
        // changed nothing leaves the version where it was.
        let edits = mem::take(&mut self.edits_since_sync);
        if edits.edits().iter().any(|edit| !edit.is_empty()) {
            self.version += 1;
        }
        self.snapshot.version = self.version;

        (Arc::new(self.snapshot.clone()), edits)
    }

    /// Whether the wanted width differs from the snapshot's by enough work to
    /// be worth deferring.
    ///
    /// Rewrapping a large file is an O(file) walk, and a pane drag emits a
    /// width change per resize event, so running it inline stalls the UI thread
    /// repeatedly. Deferring ships the current frame first and sends the walk
    /// to the blocking pool, where it costs the run loop nothing.
    ///
    /// Turning wrapping off never qualifies. [`Self::flush_edits`] does nothing
    /// without a width, so a queued entry would never run and the snapshot
    /// would stay interpolated forever.
    ///
    /// Turning it on does, above the threshold. The first width an editor gets
    /// arrives this way, so excluding it meant every open wrapped its whole
    /// file on the run loop. Deferring instead shows the file unwrapped for one
    /// beat before it settles. That trade is only worth making for a file large
    /// enough to stall on, so a small one still arrives wrapped on its first
    /// frame.
    ///
    /// `tab_rows` is the file about to be wrapped rather than the one the
    /// snapshot holds, which differ only when a sync brings new content and a
    /// new width together. The work being weighed is over the incoming file.
    fn should_defer_rewrap(&self, tab_rows: u32) -> bool {
        self.wrap_width != self.snapshot.wrap_width
            && self.wrap_width.is_some()
            && tab_rows >= WRAP_SYNC_THRESHOLD
    }

    /// Queue a full rebuild at the wanted width as an ordinary pending edit.
    ///
    /// A full-range identity patch makes `sync_incremental` rebuild every row
    /// at the width [`Self::flush_edits`] passes it, which is transform for
    /// transform what [`build_snapshot`] would produce.
    ///
    /// The snapshot's own width is deliberately left alone. It describes the
    /// wrapping the transforms actually carry, and claiming the new one early
    /// would hide the change if this entry were ever dropped. Marking the
    /// snapshot interpolated is what keeps [`Self::flush_edits`] from draining
    /// the entry as already-applied, since a width change moves no version.
    ///
    /// The entry goes ahead of every edit that waits. Those edits start from
    /// the snapshot's rows, which are the rows this entry rebuilds, and behind
    /// them it would count rows that they have already changed.
    fn queue_rewrap(&mut self, tab_snapshot: TabSnapshot) {
        let old_tab_rows = self.snapshot.tab_snapshot.line_count();
        let new_tab_rows = tab_snapshot.line_count();
        self.snapshot.interpolated = true;
        self.pending_edits.push_front((
            tab_snapshot,
            Patch::new(vec![Edit {
                old: 0..old_tab_rows,
                new: 0..new_tab_rows,
            }]),
        ));
    }

    fn flush_edits(&mut self) {
        self.poll_background_task();

        if !self.snapshot.interpolated {
            let (snap_fold, snap_buf, snap_inlay) = tab_versions(&self.snapshot.tab_snapshot);
            let mut to_remove = 0;
            for (tab_snapshot, _) in &self.pending_edits {
                let (fold, buf, inlay) = tab_versions(tab_snapshot);
                if fold <= snap_fold && buf <= snap_buf && inlay <= snap_inlay {
                    to_remove += 1;
                } else {
                    break;
                }
            }
            self.pending_edits.drain(..to_remove);
        }

        if self.pending_edits.is_empty() {
            return;
        }

        if let Some(wrap_width) = self.wrap_width {
            if self.background_task.is_none() {
                let is_small = self.pending_edits.len() == 1
                    && self
                        .pending_edits
                        .back()
                        .map(|(tab_snapshot, edits)| {
                            let fold = tab_snapshot.fold_snapshot();
                            edits.edits().iter().all(|e| {
                                if e.new.end.saturating_sub(e.new.start) >= WRAP_SYNC_THRESHOLD {
                                    return false;
                                }
                                // Bounded by the row gate above, and each row's
                                // length is a summary read rather than a walk.
                                let bytes: usize = (e.new.start..e.new.end)
                                    .map(|row| fold.output_line_len(row) as usize)
                                    .sum();
                                bytes < WRAP_SYNC_MAX_BYTES
                            })
                        })
                        .unwrap_or(false);

                if is_small {
                    let (tab_snapshot, tab_edits) = self
                        .pending_edits
                        .pop_back()
                        .expect("pending_edits.len() == 1");
                    let wrap_edits = sync_incremental(
                        &self.snapshot,
                        tab_snapshot,
                        &tab_edits,
                        Some(wrap_width),
                    );
                    self.snapshot = wrap_edits.0;
                    self.edits_since_sync = self
                        .edits_since_sync
                        .compose(wrap_edits.1.edits().iter().cloned());
                    return;
                }

                let mut snapshot = self.snapshot.clone();
                let pending = self.pending_edits.clone();
                self.background_edits_taken = pending.len();
                // The walk goes to the blocking pool, not to a spawned future.
                // Every spawned future is pumped on the run-loop thread, and
                // one width change queues a single whole-file entry, so a
                // yield between entries never breaks up the walk that matters.
                let walk = self.executor.spawn_blocking(move || {
                    let mut edits = Patch::empty();
                    for (tab_snapshot, tab_edits) in pending {
                        let (new_snap, wrap_edits) =
                            sync_incremental(&snapshot, tab_snapshot, &tab_edits, Some(wrap_width));
                        snapshot = new_snap;
                        edits = edits.compose(wrap_edits.edits().iter().cloned());
                    }
                    (snapshot, edits)
                });
                // A thin outer task so the redraw wake still fires when the
                // walk lands, and so `poll_background_task` polls one thing.
                let task = self.executor.spawn_with_redraw(self.redraw.clone(), walk);
                self.background_task = Some(task);
            }

            // Apply interpolated edits for any remaining pending
            let was_interpolated = self.snapshot.interpolated;
            let (snap_fold, snap_buf, snap_inlay) = tab_versions(&self.snapshot.tab_snapshot);
            let mut to_remove = 0;
            for (tab_snapshot, edits) in &self.pending_edits {
                let (fold, buf, inlay) = tab_versions(tab_snapshot);
                if fold <= snap_fold && buf <= snap_buf && inlay <= snap_inlay {
                    to_remove += 1;
                } else {
                    let interpolated = self.snapshot.interpolate(tab_snapshot.clone(), edits);
                    self.edits_since_sync = self
                        .edits_since_sync
                        .compose(interpolated.edits().iter().cloned());
                    self.interpolated_edits = self
                        .interpolated_edits
                        .compose(interpolated.edits().iter().cloned());
                }
            }
            if !was_interpolated {
                self.pending_edits.drain(..to_remove);
            }
        }
    }

    fn poll_background_task(&mut self) {
        if let Some(ref mut task) = self.background_task {
            let waker = stoat_scheduler::notify_waker(&self.redraw);
            let mut cx = Context::from_waker(&waker);
            if let Poll::Ready((snapshot, edits)) = Pin::new(task).poll(&mut cx) {
                let mut inverted = mem::take(&mut self.interpolated_edits);
                inverted.invert();
                self.edits_since_sync = self
                    .edits_since_sync
                    .compose(inverted.edits().iter().cloned())
                    .compose(edits.edits().iter().cloned());
                self.snapshot = snapshot;
                self.landed_rewraps += 1;
                self.background_task = None;
                let taken = self.background_edits_taken.min(self.pending_edits.len());
                self.pending_edits.drain(..taken);
                self.background_edits_taken = 0;

                // The result carries the width the task was spawned with, which
                // a drag may already have moved past. Re-queue against the
                // wanted width rather than settling on one the user left behind.
                if self.should_defer_rewrap(self.snapshot.tab_snapshot.line_count()) {
                    let tab_snapshot = self.snapshot.tab_snapshot.clone();
                    self.queue_rewrap(tab_snapshot);
                } else if self.wrap_width != self.snapshot.wrap_width {
                    // The wanted width moved somewhere deferral cannot follow,
                    // turning wrapping off being the case that matters, since
                    // `flush_edits` does nothing without a width and a queued
                    // entry would never run. Installing the finished wrapping
                    // here would put a width back that was already turned off,
                    // over a snapshot an earlier sync had rebuilt correctly.
                    let old_line_count = self.snapshot.line_count();
                    let tab_snapshot = self.snapshot.tab_snapshot.clone();
                    self.snapshot = build_snapshot(tab_snapshot, self.wrap_width);
                    let new_line_count = self.snapshot.line_count();
                    self.edits_since_sync = self.edits_since_sync.compose([Edit {
                        old: 0..old_line_count,
                        new: 0..new_line_count,
                    }]);
                }

                self.flush_edits();
            }
        }
    }

    pub fn set_wrap_width(&mut self, width: Option<u32>) {
        self.wrap_width = width;
    }

    pub fn wrap_width(&self) -> Option<u32> {
        self.wrap_width
    }
}

/// The `(fold, buffer, inlay)` version tuple a tab snapshot carries.
///
/// A wrapped snapshot already reflects a pending edit only when its own tuple is
/// at least the edit's in every component. Folding advances the fold version
/// alone and a buffer edit the buffer version alone, so comparing any single
/// component would miss the other kind of change and drop an unapplied edit.
fn tab_versions(tab: &TabSnapshot) -> (usize, u64, usize) {
    let inlay = tab.fold_snapshot().inlay_snapshot();
    (
        tab.fold_snapshot().version(),
        inlay.version(),
        inlay.inlay_version,
    )
}

fn build_snapshot(tab_snapshot: TabSnapshot, wrap_width: Option<u32>) -> WrapSnapshot {
    let tab_line_count = tab_snapshot.line_count();

    let Some(width) = wrap_width else {
        return passthrough_snapshot(tab_snapshot, tab_line_count);
    };

    let mut transforms = SumTree::new(());

    // A row's characters are wanted twice, to expand its tabs and to place its
    // wrap breaks, and each want opened its own cursor over the same line.
    // Decoding once into a buffer the loop reuses leaves one cursor walk per
    // row and two reads of a slice. This runs over the whole file on open, on
    // resize, and on every wrap-width change.
    let mut chars: Vec<char> = Vec::new();

    // Rows that do not wrap gather here and land as one run, so a file whose
    // lines mostly fit holds a handful of transforms rather than one per line.
    let mut run = 0u32;

    for tab_row in 0..tab_line_count {
        chars.clear();
        // `FoldLineChars` ends at the row's newline, so this stops there.
        chars.extend(tab_snapshot.fold_snapshot().fold_line_chars(tab_row));

        // The tab layer measures the row the same way, bounding itself by the
        // fold layer's length rather than the decoded chars' byte sum, which
        // can come out short of it. Asking it directly also takes the chunked
        // path, where doing the expansion here would decode the row twice.
        let tab_line_len = tab_snapshot.line_len(tab_row);

        let (wrap_columns, indent) = compute_wrap_columns(
            chars.iter().copied(),
            tab_line_len,
            width,
            tab_snapshot.tab_size(),
            tab_snapshot.max_expansion_column(),
        );

        if wrap_columns.is_empty() {
            run += 1;
            continue;
        }

        push_run(&mut transforms, mem::take(&mut run));
        transforms.push(
            Transform {
                summary: TransformSummary {
                    input_rows: 1,
                    output_rows: wrap_columns.len() as u32,
                },
                wrap_columns,
                tab_line_len,
                indent,
            },
            (),
        );
    }
    push_run(&mut transforms, run);

    let total_rows = transforms.summary().output_rows;

    WrapSnapshot {
        tab_snapshot,
        transforms,
        wrap_width,
        total_rows,
        interpolated: false,
        version: 0,
    }
}

/// A snapshot for the unwrapped mode, where one tab row is one wrap row.
///
/// Every query on such a snapshot answers from the tab layer before it reaches
/// a transform, so the whole file is one run holding nothing but the row count.
/// That is also what lets this skip the per-row character decode that placing
/// wrap breaks needs.
fn passthrough_snapshot(tab_snapshot: TabSnapshot, tab_line_count: u32) -> WrapSnapshot {
    let mut transforms = SumTree::new(());
    push_run(&mut transforms, tab_line_count);

    WrapSnapshot {
        tab_snapshot,
        transforms,
        wrap_width: None,
        total_rows: tab_line_count,
        interpolated: false,
        version: 0,
    }
}

/// Open the region rebuilt for `edit`, answering the old and new output rows
/// its start lands on.
///
/// The prefix the cursor hands over ends on a transform boundary, so a run
/// straddling the edit's start gives back the rows before it. That gap is
/// measured on the new side rather than the old, because a cursor left parked
/// mid-run by the previous edit otherwise re-counts rows that edit emitted.
fn open_edit_region(
    new_transforms: &mut SumTree<Transform>,
    cursor: &mut Cursor<'_, '_, Transform, Dimensions<InputRow, OutputRow>>,
    edit: &Edit<u32>,
) -> (u32, u32) {
    // Bias::Right so the prefix keeps every input row before the edit,
    // including the transform ending exactly at edit.old.start. Bias::Left
    // stops one row short and drops that row from the rebuilt tree.
    new_transforms.append(cursor.slice(&InputRow(edit.old.start), Bias::Right), ());

    // Only a run spans more than one input row, so only a run straddles the
    // edit, and inside one the output row advances with the input row.
    let old_output_start = cursor.start().1.0 + (edit.old.start - cursor.start().0.0);
    push_run(
        new_transforms,
        edit.new.start - new_transforms.summary().input_rows,
    );

    (old_output_start, new_transforms.summary().output_rows)
}

/// Close the region rebuilt for `edit`, answering the old and new output rows
/// its end lands on.
///
/// A run straddling the edit's end gives back the rows past it, which is what
/// keeps the reported patch to the rows that actually changed. When the next
/// edit falls inside that same run the cursor stays on it instead, and the next
/// region's head hands back the rows between the two.
fn close_edit_region(
    new_transforms: &mut SumTree<Transform>,
    cursor: &mut Cursor<'_, '_, Transform, Dimensions<InputRow, OutputRow>>,
    edit: &Edit<u32>,
    next_old_start: Option<u32>,
) -> (u32, u32) {
    cursor.seek_forward(&InputRow(edit.old.end), Bias::Right);

    let straddled = edit.old.end - cursor.start().0.0;
    let old_output_end = cursor.start().1.0 + straddled;
    let new_output_end = new_transforms.summary().output_rows;

    if straddled > 0 {
        let run_end = cursor.start().0.0 + cursor.item().map_or(0, |t| t.summary.input_rows);
        if next_old_start.is_none_or(|start| start >= run_end) {
            push_run(new_transforms, run_end - edit.old.end);
            cursor.next();
        }
    }

    (old_output_end, new_output_end)
}

fn sync_incremental(
    old: &WrapSnapshot,
    tab_snapshot: TabSnapshot,
    tab_edits: &Patch<u32>,
    wrap_width: Option<u32>,
) -> (WrapSnapshot, Patch<u32>) {
    let mut new_transforms = SumTree::new(());
    let mut cursor = old.transforms.cursor::<Dimensions<InputRow, OutputRow>>(());
    let mut wrap_edits = Patch::empty();
    let mut edits = tab_edits.edits().iter().peekable();

    while let Some(edit) = edits.next() {
        let (old_output_start, new_output_start) =
            open_edit_region(&mut new_transforms, &mut cursor, edit);

        match wrap_width {
            // Unwrapped rows answer every query from the tab layer, so the
            // whole span lands as one run carrying nothing.
            None => push_run(&mut new_transforms, edit.new.end - edit.new.start),
            Some(width) => {
                let mut run = 0u32;
                for tab_row in edit.new.start..edit.new.end {
                    let tab_line_len = tab_snapshot.line_len(tab_row);
                    let chars = tab_snapshot.fold_snapshot().fold_line_chars(tab_row);
                    let (wrap_columns, indent) = compute_wrap_columns(
                        chars,
                        tab_line_len,
                        width,
                        tab_snapshot.tab_size(),
                        tab_snapshot.max_expansion_column(),
                    );

                    if wrap_columns.is_empty() {
                        run += 1;
                        continue;
                    }

                    push_run(&mut new_transforms, mem::take(&mut run));
                    new_transforms.push(
                        Transform {
                            summary: TransformSummary {
                                input_rows: 1,
                                output_rows: wrap_columns.len() as u32,
                            },
                            wrap_columns,
                            tab_line_len,
                            indent,
                        },
                        (),
                    );
                }
                push_run(&mut new_transforms, run);
            },
        }

        let (old_output_end, new_output_end) = close_edit_region(
            &mut new_transforms,
            &mut cursor,
            edit,
            edits.peek().map(|next| next.old.start),
        );

        wrap_edits.push(Edit {
            old: old_output_start..old_output_end,
            new: new_output_start..new_output_end,
        });
    }

    new_transforms.append(cursor.suffix(), ());

    let total_rows = new_transforms.summary().output_rows;

    let snapshot = WrapSnapshot {
        tab_snapshot,
        transforms: new_transforms,
        wrap_width,
        total_rows,
        interpolated: false,
        version: 0,
    };

    (snapshot, wrap_edits)
}

/// Break a tab-expanded line into sub-row start columns and its continuation
/// indent.
///
/// A returned non-empty column list starts with `0`, and each later entry is
/// the tab column a continuation row begins at. A line that fits, or any line
/// with wrapping off, comes back empty rather than as `[0]`, which is the
/// allocation-free spelling of the same single row (see
/// [`Transform::wrap_columns`]).
///
/// The indent is the line's leading-whitespace display width plus
/// [`CONTINUATION_INDENT`], capped at `width / 2` so a narrow pane still shows
/// text on a continuation row. Continuation rows wrap at `width - indent`, so
/// the indent plus the text fills the pane. The indent is zero when the line
/// does not wrap.
fn compute_wrap_columns(
    chars: impl Iterator<Item = char>,
    tab_line_len: u32,
    width: u32,
    tab_size: u32,
    max_expansion_column: u32,
) -> (Vec<u32>, u32) {
    if width == 0 || tab_line_len <= width {
        return (Vec::new(), 0);
    }

    let mut breaks = vec![0u32];
    let mut expanded_col = 0u32;
    let mut last_break_candidate: Option<u32> = None;
    let mut wide_escape: Option<u32> = None;
    let mut leading_ws = 0u32;
    let mut in_leading = true;

    for ch in chars {
        let char_width = if ch == '\t' {
            if expanded_col >= max_expansion_column {
                1
            } else {
                tab_size - (expanded_col % tab_size)
            }
        } else {
            super::display_width(ch)
        };

        if in_leading {
            if ch.is_whitespace() {
                leading_ws += char_width;
            } else {
                in_leading = false;
            }
        }

        if ch == ' ' || ch == '\t' || ch == '-' {
            last_break_candidate = Some(expanded_col + char_width);
        }
        // Separate from the test above rather than chained onto it. A tab is at
        // once a place a reader would break and a span too wide to split, so it
        // needs the escape as well as the candidate. The column after a tab can
        // lie past the pane, and then only the escape is reachable.
        if char_width >= 2 {
            // CJK and other wide characters can break at any boundary, so one
            // that would overrun the row can start the next instead of being
            // split down the middle. Recorded before the character rather than
            // after it, which is what makes it an escape from an overrun and
            // not a place a reader would choose to break.
            wide_escape = Some(expanded_col);
        }

        expanded_col += char_width;

        // The indent is finalized well before the first break, since a break
        // needs `width` columns and the indent caps at half of it.
        let indent = continuation_indent(leading_ws, width);
        let continuation_budget = width - indent;
        let budget = if breaks.len() == 1 {
            width
        } else {
            continuation_budget
        };
        let segment_start = *breaks.last().expect("breaks starts with [0]");
        if expanded_col - segment_start >= budget {
            // A word boundary is where a reader would break, so it wins
            // whenever there is one that fits. A candidate past the budget is
            // not one, since breaking there would leave cells on a row too
            // narrow to show them. Nor is one whose text after it already
            // fills a continuation row. A break there leaves no cell for the
            // next character, which then runs past the pane. Failing that, a
            // character ending exactly on the budget fills the row rather than
            // overrunning it and keeps its place, and only one that would
            // overrun falls back to starting the next row.
            let break_at = match last_break_candidate {
                Some(b)
                    if b > segment_start
                        && b <= segment_start + budget
                        && expanded_col - b < continuation_budget =>
                {
                    b
                },
                _ if expanded_col - segment_start == budget => expanded_col,
                _ => match wide_escape {
                    Some(b) if b > segment_start => b,
                    _ => expanded_col,
                },
            };
            breaks.push(break_at);
            // A character that moves down whole and fills the row it starts
            // ends that row too, so the character after it opens the next row
            // rather than running past the pane.
            if expanded_col - break_at >= continuation_budget {
                breaks.push(expanded_col);
            }
            last_break_candidate = None;
            wide_escape = None;
        }
    }

    if breaks.len() > 1 && *breaks.last().expect("breaks starts with [0]") >= tab_line_len {
        breaks.pop();
    }

    let indent = continuation_indent(leading_ws, width);
    (breaks, indent)
}

/// The continuation indent of a line whose leading whitespace spans
/// `leading_ws` columns.
fn continuation_indent(leading_ws: u32, width: u32) -> u32 {
    (leading_ws + CONTINUATION_INDENT).min(width / 2)
}

/// The width a wrap snapshot breaks its lines at, and the tab rule its columns
/// count by.
///
/// Text the wrap map does not hold, such as a base line the diff view shows in
/// a block, breaks by this so it breaks where the same text breaks as a live
/// line beside it.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Hash)]
pub struct WrapGeometry {
    pub(crate) width: u32,
    pub(crate) tab_size: u32,
    pub(crate) max_expansion_column: u32,
}

impl WrapGeometry {
    /// The geometry `snapshot` wraps by, or `None` while wrapping is off.
    pub(crate) fn of(snapshot: &WrapSnapshot) -> Option<Self> {
        let tabs = snapshot.tab_snapshot();
        snapshot.wrap_width().map(|width| Self {
            width,
            tab_size: tabs.tab_size(),
            max_expansion_column: tabs.max_expansion_column(),
        })
    }

    /// The byte span of each row `line` breaks into, and the columns a
    /// continuation row is indented by.
    ///
    /// A line that fits answers one span over all of it and no indent.
    ///
    /// See also:
    /// - [`Self::layout`] for the tab column each row starts at as well.
    pub(crate) fn windows(&self, line: &str) -> (Vec<Range<usize>>, u32) {
        let layout = self.layout(line);
        let windows = layout.rows.into_iter().map(|(window, _)| window).collect();
        (windows, layout.indent)
    }

    /// The rows `line` breaks into, each with the tab column it starts at, and
    /// the columns a continuation row is indented by.
    ///
    /// A line that fits answers one row over all of it and no indent.
    ///
    /// See also:
    /// - [`compute_wrap_columns`] for the rule itself, in tab columns.
    pub fn layout(&self, line: &str) -> BaseLineLayout {
        let char_width = |ch: char, column: u32| match ch {
            '\t' if column >= self.max_expansion_column => 1,
            '\t' => self.tab_size - column % self.tab_size,
            _ => super::display_width(ch),
        };
        let tab_line_len = line
            .chars()
            .fold(0, |column, ch| column + char_width(ch, column));
        let (breaks, indent) = compute_wrap_columns(
            line.chars(),
            tab_line_len,
            self.width,
            self.tab_size,
            self.max_expansion_column,
        );
        // The first break is the line's own start. Every other break falls
        // between two chars, so the walk meets each one at the boundary it
        // names.
        let mut rows = Vec::with_capacity(breaks.len().max(1));
        let mut next_break = breaks.iter().skip(1).peekable();
        let (mut start, mut start_column) = (0, 0);
        let mut column = 0;
        for (byte, ch) in line.char_indices() {
            if next_break.next_if(|&&at| column >= at).is_some() {
                rows.push((start..byte, start_column));
                (start, start_column) = (byte, column);
            }
            column += char_width(ch, column);
        }
        rows.push((start..line.len(), start_column));

        let indent = match rows.len() {
            1 => 0,
            _ => indent,
        };
        BaseLineLayout { rows, indent }
    }
}

/// The rows a line breaks into under a [`WrapGeometry`], for text the wrap map
/// does not hold.
///
/// Each row carries the tab column it starts at. A painter that shows one row
/// at a time expands the row's tabs from that column, so it gets the stops the
/// whole line gives them without a walk over the bytes before the row.
#[derive(Debug, PartialEq, Eq)]
pub struct BaseLineLayout {
    /// Each row's byte span of the line, with the tab column the span starts at.
    pub rows: Vec<(Range<usize>, u32)>,
    /// Columns a continuation row is indented by, zero for a line of one row.
    pub indent: u32,
}

impl WrapSnapshot {
    /// Cheap approximation: replaces edited regions with 1:1 identity transforms
    /// (no wrapping). Fast but inaccurate -- sets `interpolated = true`.
    fn interpolate(&mut self, new_tab_snapshot: TabSnapshot, tab_edits: &Patch<u32>) -> Patch<u32> {
        let mut new_transforms = SumTree::new(());
        let mut cursor = self
            .transforms
            .cursor::<Dimensions<InputRow, OutputRow>>(());
        let mut wrap_edits = Patch::empty();
        let mut edits = tab_edits.edits().iter().peekable();

        while let Some(edit) = edits.next() {
            let (old_output_start, new_output_start) =
                open_edit_region(&mut new_transforms, &mut cursor, edit);

            // The approximation is that every edited row occupies one row, which
            // is a run whatever the wrap width. Its rows measure through the tab
            // layer, so there is no payload left to fill in.
            push_run(&mut new_transforms, edit.new.end - edit.new.start);

            let (old_output_end, new_output_end) = close_edit_region(
                &mut new_transforms,
                &mut cursor,
                edit,
                edits.peek().map(|next| next.old.start),
            );

            wrap_edits.push(Edit {
                old: old_output_start..old_output_end,
                new: new_output_start..new_output_end,
            });
        }

        new_transforms.append(cursor.suffix(), ());
        drop(cursor);

        self.total_rows = new_transforms.summary().output_rows;
        self.tab_snapshot = new_tab_snapshot;
        self.transforms = new_transforms;
        self.interpolated = true;

        wrap_edits
    }

    pub fn tab_snapshot(&self) -> &TabSnapshot {
        &self.tab_snapshot
    }

    pub fn wrap_width(&self) -> Option<u32> {
        self.wrap_width
    }

    /// Counts the syncs that changed the rows this layer paints.
    ///
    /// Two snapshots sharing this number were produced from the same wrapping,
    /// so anything derived from those rows can be reused across them. The
    /// converse does not hold as tightly. A sync that produced a patch moves
    /// the number whether or not the patch changed what a given row looks like,
    /// so an unequal pair may still paint the same.
    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn to_tab_point(&self, wrap_point: WrapPoint) -> TabPoint {
        if self.wrap_width.is_none() {
            return TabPoint::new(wrap_point.row(), wrap_point.column());
        }

        let target = OutputRow(wrap_point.row() + 1);
        let mut cursor = self
            .transforms
            .cursor::<Dimensions<InputRow, OutputRow>>(());
        cursor.seek(&target, Bias::Left);

        let Dimensions(input_start, output_start, _) = cursor.start();
        let output_offset = wrap_point.row() - output_start.0;

        if let Some(transform) = cursor.item() {
            let (input_offset, sub_row) = transform.split(output_offset);
            // A continuation row's display columns are shifted right by the
            // indent, and columns inside the synthetic margin resolve to the
            // start of the continuation's text.
            let text_col = if sub_row > 0 {
                wrap_point.column().saturating_sub(transform.indent)
            } else {
                wrap_point.column()
            };
            let tab_col = transform.wrap_column(sub_row) + text_col;
            TabPoint::new(input_start.0 + input_offset, tab_col)
        } else {
            let last_tab_row = input_start.0.saturating_sub(1);
            TabPoint::new(last_tab_row, wrap_point.column())
        }
    }

    pub fn to_wrap_point(&self, tab_point: TabPoint) -> WrapPoint {
        if self.wrap_width.is_none() {
            return WrapPoint::new(tab_point.row(), tab_point.column());
        }

        let target = InputRow(tab_point.row() + 1);
        let mut cursor = self
            .transforms
            .cursor::<Dimensions<InputRow, OutputRow>>(());
        cursor.seek(&target, Bias::Left);

        let Dimensions(input_start, output_start, _) = cursor.start();

        if let Some(transform) = cursor.item() {
            let tab_col = tab_point.column();
            let (output_offset, sub_row) =
                transform.locate(tab_point.row() - input_start.0, tab_col);
            let text_col = tab_col - transform.wrap_column(sub_row);
            let wrap_col = if sub_row > 0 {
                text_col + transform.indent
            } else {
                text_col
            };
            WrapPoint::new(output_start.0 + output_offset, wrap_col)
        } else {
            WrapPoint::new(output_start.0, tab_point.column())
        }
    }

    pub fn classify_row(&self, wrap_row: u32) -> WrapRowKind {
        if self.wrap_width.is_none() {
            return WrapRowKind::Primary;
        }

        let target = OutputRow(wrap_row + 1);
        let mut cursor = self
            .transforms
            .cursor::<Dimensions<InputRow, OutputRow>>(());
        cursor.seek(&target, Bias::Left);

        let output_offset = wrap_row - cursor.start().1.0;
        let sub_row = match cursor.item() {
            Some(transform) => transform.split(output_offset).1,
            None => output_offset as usize,
        };
        if sub_row == 0 {
            WrapRowKind::Primary
        } else {
            WrapRowKind::Continuation
        }
    }

    /// Move `point` to the nearest position a caret can occupy, preferring the
    /// side `bias` names.
    ///
    /// Descends into the tab layer, so the result also clears tab expansions,
    /// fold placeholders, and inlays. The result lands on the row of the
    /// position it chose, which a fold placeholder straddling a wrap break
    /// makes a different row than the one asked about.
    ///
    /// A position on a soft-wrap break column has a candidate on each side of
    /// the break. `Bias::Left` answers the last cell of the row asked about,
    /// and `Bias::Right` the first cell of the continuation below it.
    pub fn clip_point(&self, point: WrapPoint, bias: Bias) -> WrapPoint {
        let max_row = self.total_rows.saturating_sub(1);
        let row = point.row().min(max_row);
        let (max_col, wraps_after) = self.row_extent(row);
        // A continuation row's synthetic indent margin holds no text, so a
        // column inside it clamps up to the first real cell.
        let min_col = self.soft_wrap_indent(row).min(max_col);
        let mut col = point.column().clamp(min_col, max_col);

        // A break column belongs to the row after the break, so a position
        // there resolves onto the continuation. That is the answer a rightward
        // clip wants. A leftward one wants the cell before the break, which is
        // the last one this row owns, so it steps back before descending.
        if bias == Bias::Left && wraps_after && col == max_col && col > min_col {
            col -= 1;
        }

        // A fold placeholder can straddle a wrap break, and a clip lands on the
        // whole placeholder, so the snap can leave the row it started on.
        // Converting back finds the row the tab column now belongs to, and
        // re-applies that row's indent, rather than forcing the result onto the
        // row asked about at a fixed distance from where it started.
        let snapped = self
            .tab_snapshot
            .clip_point(self.to_tab_point(WrapPoint::new(row, col)), bias);
        self.to_wrap_point(snapped)
    }

    pub fn line_len(&self, wrap_row: u32) -> u32 {
        self.row_extent(wrap_row).0
    }

    /// Display width of `wrap_row`, and whether a soft-wrap break ends it.
    ///
    /// The second answer separates a break from a real line end, which the two
    /// clip biases resolve to different rows. Both come out of one transform
    /// lookup, so the clip path pays for a single walk of the tree.
    fn row_extent(&self, wrap_row: u32) -> (u32, bool) {
        if self.wrap_width.is_none() {
            return (self.tab_snapshot.line_len(wrap_row), false);
        }

        let target = OutputRow(wrap_row + 1);
        let mut cursor = self
            .transforms
            .cursor::<Dimensions<InputRow, OutputRow>>(());
        cursor.seek(&target, Bias::Left);

        let Dimensions(input_start, output_start, _) = cursor.start();
        let output_offset = wrap_row - output_start.0;

        let Some(transform) = cursor.item() else {
            return (0, false);
        };
        let (input_offset, sub_row) = transform.split(output_offset);
        // A run carries no measurement, its rows being whole tab rows.
        if transform.is_run() {
            return (
                self.tab_snapshot.line_len(input_start.0 + input_offset),
                false,
            );
        }
        (
            transform_sub_row_len(transform, sub_row),
            transform.next_wrap_column(sub_row).is_some(),
        )
    }

    pub fn soft_wrap_indent(&self, wrap_row: u32) -> u32 {
        if self.wrap_width.is_none() {
            return 0;
        }

        let target = OutputRow(wrap_row + 1);
        let mut cursor = self
            .transforms
            .cursor::<Dimensions<InputRow, OutputRow>>(());
        cursor.seek(&target, Bias::Left);

        let output_offset = wrap_row - cursor.start().1.0;
        cursor
            .item()
            .map_or(0, |transform| match transform.split(output_offset).1 {
                0 => 0,
                _ => transform.indent,
            })
    }

    /// Appends the text wrap row `wrap_row` shows to `buf`.
    ///
    /// A continuation row opens with its indent as spaces. The Wrap Mark that
    /// the chunk stream yields in the indent is paint only, so the minimap
    /// strips and the other readers of display text count no glyph there.
    pub fn write_display_line(&self, buf: &mut String, wrap_row: u32) {
        if self.wrap_width.is_none() {
            self.tab_snapshot.write_expand_line(buf, wrap_row);
            return;
        }

        let target = OutputRow(wrap_row + 1);
        let mut cursor = self
            .transforms
            .cursor::<Dimensions<InputRow, OutputRow>>(());
        cursor.seek(&target, Bias::Left);

        let Dimensions(input_start, output_start, _) = cursor.start();
        let output_offset = wrap_row - output_start.0;

        let Some(transform) = cursor.item() else {
            self.tab_snapshot.write_expand_line(buf, input_start.0);
            return;
        };

        let (input_offset, sub_row) = transform.split(output_offset);
        if sub_row > 0 {
            for _ in 0..transform.indent {
                buf.push(' ');
            }
        }
        // A run's rows each cover a whole tab row, which the column window a
        // wrapped line carries spells as the whole line anyway.
        self.tab_snapshot.write_expand_line_range(
            buf,
            input_start.0 + input_offset,
            transform.wrap_column(sub_row),
            transform.next_wrap_column(sub_row),
        );
    }

    pub fn display_line(&self, wrap_row: u32) -> String {
        let mut result = String::new();
        self.write_display_line(&mut result, wrap_row);
        result
    }

    /// Stream [`Chunk`]s covering the given wrap-row range.
    ///
    /// Fast path: when `wrap_width` is `None`, delegates directly to
    /// [`TabSnapshot::chunks`] over the matching fold-offset range.
    ///
    /// Wrapped path: re-streams each tab row's chunks via
    /// [`TabSnapshot::chunks`], slicing the per-chunk text to the wrap row's
    /// display-column window so highlights and tab expansion are preserved
    /// across the wrap boundary.
    pub fn chunks<'a>(
        &'a self,
        rows: Range<u32>,
        endpoints: Arc<HighlightEndpoints>,
    ) -> WrapChunks<'a> {
        self.chunks_seeded(rows, endpoints, None)
    }

    /// Like [`Self::chunks`], resuming an endpoint replay from `seed`.
    ///
    /// For a caller streaming one row at a time down the same buffer, where each
    /// range would otherwise re-derive its opening styles from the first
    /// endpoint. The wrapped path adopts the seed as its own running replay, so
    /// the saving reaches a wrapped buffer as well as a plain one.
    pub fn chunks_seeded<'a>(
        &'a self,
        rows: Range<u32>,
        endpoints: Arc<HighlightEndpoints>,
        seed: Option<&HighlightCursor>,
    ) -> WrapChunks<'a> {
        if self.wrap_width.is_none() {
            // wrap row = tab row = fold row in this mode. Compute the matching
            // fold-offset range. The range spans from the start of the first
            // row to the end of the last row's content (excluding the trailing
            // newline). Intermediate newlines between rows are included
            // naturally from the rope.
            let fold = self.tab_snapshot.fold_snapshot();
            let (start, end) = if rows.start >= rows.end {
                (FoldOffset(0), FoldOffset(0))
            } else {
                let start = fold.row_start_offset(rows.start);
                let last_row = rows.end - 1;
                let line_count = fold.line_count();
                let end = if last_row >= line_count {
                    fold.len()
                } else {
                    let last_start = fold.row_start_offset(last_row);
                    FoldOffset(last_start.0 + fold.output_line_len(last_row) as usize)
                };
                (start, end)
            };
            return WrapChunks::Passthrough {
                tab_chunks: Box::new(self.tab_snapshot.chunks_seeded(
                    start..end,
                    0,
                    endpoints,
                    seed,
                )),
            };
        }

        WrapChunks::Wrapped(Box::new(WrappedChunksInner {
            snapshot: self,
            endpoints,
            rows: rows.clone(),
            current_row: rows.start,
            row_state: None,
            pending_newline: false,
            cursor: seed.cloned().unwrap_or_default(),
            viewport_end: self.rows_end(&rows),
        }))
    }

    /// The fold offset where the tab row under `rows`'s last wrap row ends,
    /// short of its line break.
    fn rows_end(&self, rows: &Range<u32>) -> FoldOffset {
        let fold = self.tab_snapshot.fold_snapshot();
        if rows.start >= rows.end {
            return FoldOffset(0);
        }
        let last = (rows.end - 1).min(self.total_rows.saturating_sub(1));
        let tab_row = self.to_tab_point(WrapPoint::new(last, 0)).row();
        if tab_row >= fold.line_count() {
            return fold.len();
        }
        FoldOffset(fold.row_start_offset(tab_row).0 + fold.output_line_len(tab_row) as usize)
    }

    pub fn line_count(&self) -> u32 {
        self.total_rows
    }

    pub fn wrap_point_cursor(&self) -> WrapPointCursor<'_> {
        WrapPointCursor {
            cursor: self
                .transforms
                .cursor::<Dimensions<InputRow, OutputRow>>(()),
            wrap_width: self.wrap_width,
        }
    }
}

/// Iterator returned by [`WrapSnapshot::chunks`].
pub enum WrapChunks<'a> {
    /// No wrapping: a thin wrapper around [`TabChunks`].
    Passthrough { tab_chunks: Box<TabChunks<'a>> },
    /// Wrapping active: emits row-by-row using the expanded display line text.
    Wrapped(Box<WrappedChunksInner<'a>>),
}

#[doc(hidden)]
pub struct WrappedChunksInner<'a> {
    snapshot: &'a WrapSnapshot,
    endpoints: Arc<HighlightEndpoints>,
    rows: Range<u32>,
    current_row: u32,
    row_state: Option<RowChunksState<'a>>,
    pending_newline: bool,
    /// One endpoint replay for the whole run, seeding each row's stream.
    ///
    /// Rows are visited in ascending order, so the replay only ever moves
    /// forward and each endpoint in the viewport is applied once rather than
    /// once per row below it.
    cursor: HighlightCursor,
    /// Where the tab row under the last wrap row ends, which every stream runs
    /// to.
    ///
    /// A stream that runs past its own row lets the rows below read on from
    /// it. Opening one per row costs a transform seek, a tab expansion walk,
    /// and a fresh chunk stack each, about a third of a pane paint.
    viewport_end: FoldOffset,
}

/// Streaming state for the tab row under the iterator, carried across every
/// wrap row it produces and on into the tab rows below it.
///
/// Holds an open [`TabChunks`] that runs to the iteration's end, plus the
/// running display column in the current tab row. Chunks pulled from it are
/// sliced to the `[target_start, target_end)` window before being yielded, and
/// the window moves as the rows advance.
///
/// The stream outlives a wrap row because a wrapped line's sub-rows read one
/// continuous run of the same text, and the line break at a tab row's end
/// leaves the stream where the next tab row starts.
struct RowChunksState<'a> {
    tab_chunks: TabChunks<'a>,
    /// Tab row the stream sits in, which decides whether the next wrap row
    /// reads on from the stream or opens one of its own.
    tab_row: u32,
    column: u32,
    target_start: u32,
    target_end: Option<u32>,
    done: bool,
    /// Blank cells still to yield before this continuation row's Wrap Mark, or
    /// before its text when the row takes no mark. Zero on a primary row.
    indent: u32,
    /// The part of the row's Wrap Mark still to yield. The mark and the space
    /// after it fill the last two cells of the indent, so the text starts at
    /// the row's continuation indent.
    mark: MarkStep,
    /// The part of the last chunk that fell past this sub-row's window or its
    /// line break.
    ///
    /// A window that ends mid-chunk leaves bytes that open the next sub-row,
    /// and a line break mid-chunk leaves bytes that open the next tab row.
    /// Held here so the stream does not have to be rewound to recover them.
    carried: Option<Chunk<'a>>,
    /// Whether the stream passed this tab row's line break, which leaves it at
    /// the start of the next tab row.
    line_ended: bool,
}

impl<'a> Iterator for WrapChunks<'a> {
    type Item = Chunk<'a>;

    fn next(&mut self) -> Option<Chunk<'a>> {
        match self {
            WrapChunks::Passthrough { tab_chunks } => tab_chunks.next(),
            WrapChunks::Wrapped(inner) => inner.next(),
        }
    }
}

impl<'a> WrappedChunksInner<'a> {
    fn next(&mut self) -> Option<Chunk<'a>> {
        loop {
            if self.pending_newline {
                self.pending_newline = false;
                return Some(Chunk {
                    text: Cow::Borrowed("\n"),
                    ..Default::default()
                });
            }

            if self.row_state.is_none() {
                if self.current_row >= self.rows.end {
                    return None;
                }
                self.row_state = self.start_row(self.current_row);
                if self.row_state.is_none() {
                    self.advance_row();
                    continue;
                }
            }

            let state = self.row_state.as_mut().expect("checked Some above");
            if state.done {
                self.advance_row();
                continue;
            }

            if state.indent > 0 {
                let indent = state.indent;
                state.indent = 0;
                return Some(Chunk {
                    text: match tab_map::spaces(indent) {
                        Some(shared) => Cow::Borrowed(shared),
                        None => Cow::Owned(" ".repeat(indent as usize)),
                    },
                    ..Default::default()
                });
            }
            match state.mark {
                MarkStep::None => {},
                MarkStep::Mark => {
                    state.mark = MarkStep::Gap;
                    return Some(Chunk {
                        text: Cow::Borrowed(WRAP_MARK),
                        is_wrap_mark: true,
                        ..Default::default()
                    });
                },
                MarkStep::Gap => {
                    state.mark = MarkStep::None;
                    return Some(Chunk {
                        text: Cow::Borrowed(" "),
                        ..Default::default()
                    });
                },
            }

            let next = match state.carried.take() {
                Some(chunk) => Some(chunk),
                None => state.tab_chunks.next(),
            };
            let Some(chunk) = next else {
                self.advance_row();
                continue;
            };

            if let Some(sliced) = slice_chunk_to_window(chunk, state) {
                return Some(sliced);
            }
            // chunk fell entirely below or above the window; pull next.
        }
    }

    /// Move to the next wrap row, keeping the tab stream when it already sits
    /// where that row opens.
    ///
    /// It does for a further sub-row of the same tab row, because the sub-rows
    /// of one wrapped line read one continuous run. It does for the first
    /// sub-row of the next tab row once the stream passed the line break
    /// between them. A reopened stream costs a transform seek and a fresh chunk
    /// stack.
    fn advance_row(&mut self) {
        self.current_row += 1;
        if self.current_row >= self.rows.end {
            self.row_state = None;
            return;
        }
        self.pending_newline = true;

        match self.row_window(self.current_row) {
            Some((tab_row, window)) if self.continues_run(tab_row) => {
                let state = self.row_state.as_mut().expect("checked by continues_run");
                state.target_start = window.target_start;
                state.target_end = window.target_end;
                (state.indent, state.mark) = indent_steps(window.indent);
                state.done = false;
            },
            Some((tab_row, window)) if self.continues_line(tab_row) => {
                let state = self.row_state.as_mut().expect("checked by continues_line");
                state.tab_row = tab_row;
                state.column = 0;
                state.target_start = window.target_start;
                state.target_end = window.target_end;
                (state.indent, state.mark) = indent_steps(window.indent);
                state.done = false;
                state.line_ended = false;
            },
            _ => self.row_state = None,
        }
    }

    fn continues_run(&self, tab_row: u32) -> bool {
        self.row_state
            .as_ref()
            .is_some_and(|state| state.tab_row == tab_row)
    }

    /// Whether the stream reads on into `tab_row`, the next wrap row's tab
    /// row.
    ///
    /// It does when the stream passed the line break before `tab_row`. The
    /// stream then sits at the row's column zero, which is where a fresh stream
    /// for the row's first sub-row opens. A fold on the row does not change
    /// that, because the fold layer's row arithmetic requires that no
    /// placeholder hold a line break.
    fn continues_line(&self, tab_row: u32) -> bool {
        self.row_state
            .as_ref()
            .is_some_and(|state| state.line_ended && state.tab_row + 1 == tab_row)
    }

    /// The column window and indent wrap row `wrap_row` occupies, with the tab
    /// row it reads from.
    fn row_window(&self, wrap_row: u32) -> Option<(u32, RowWindow)> {
        let target = OutputRow(wrap_row + 1);
        let mut cursor = self
            .snapshot
            .transforms
            .cursor::<Dimensions<InputRow, OutputRow>>(());
        cursor.seek(&target, Bias::Left);

        let Dimensions(input_start, output_start, _) = cursor.start();
        let transform = cursor.item()?;
        let (input_offset, sub_row) = transform.split(wrap_row - output_start.0);

        Some((
            input_start.0 + input_offset,
            RowWindow {
                target_start: transform.wrap_column(sub_row),
                target_end: transform.next_wrap_column(sub_row),
                indent: if sub_row > 0 { transform.indent } else { 0 },
            },
        ))
    }

    fn start_row(&mut self, wrap_row: u32) -> Option<RowChunksState<'a>> {
        let (tab_row, window) = self.row_window(wrap_row)?;

        let fold = self.snapshot.tab_snapshot.fold_snapshot();
        if tab_row >= fold.line_count() {
            return None;
        }
        let row_start = fold.row_start_offset(tab_row);

        // A sub-row deep in a wrapped line starts where it starts. Opening at
        // the tab row's column zero would leave the window's own offset for
        // slice_chunk_to_window to decode and discard, a character at a time.
        let tab_snapshot = &self.snapshot.tab_snapshot;
        let target =
            tab_snapshot.to_fold_point(TabPoint::new(tab_row, window.target_start), Bias::Left);
        // Clipped, because a fold is one indivisible position: a stream opened
        // inside a placeholder emits the whole placeholder, and the window would
        // then measure the bytes before its own start as its own.
        let start_fold = fold.clip_point(target, Bias::Left);

        // A multi-row placeholder clips to a row above this one, whose offset
        // this row's start does not name. A row an inlay's newline opened clips
        // forward to the inlay's end, past inlay text the row's stream has to
        // emit. The row's own start always reads correctly, so it stands in for
        // both.
        let opens_at_clip = start_fold.row() == tab_row && start_fold <= target;
        let (start_offset, start_column) = match opens_at_clip {
            // Not target_start itself. The clip, and a left bias off a column
            // landing inside a character's width, both open the stream below the
            // column asked for.
            true => (
                FoldOffset(row_start.0 + start_fold.column() as usize),
                tab_snapshot.to_tab_point(start_fold).column(),
            ),
            false => (row_start, 0),
        };

        // Rows are visited in order, so one replay carried across them costs
        // what a single row's used to. Opening each row's stream unseeded would
        // have it re-walk every endpoint the rows above it already walked.
        self.cursor.advance_to(start_offset.0, &self.endpoints);
        let tab_chunks = tab_snapshot.chunks_seeded(
            start_offset..self.viewport_end,
            start_column,
            self.endpoints.clone(),
            Some(&self.cursor),
        );

        let (indent, mark) = indent_steps(window.indent);
        Some(RowChunksState {
            tab_chunks,
            tab_row,
            column: start_column,
            target_start: window.target_start,
            target_end: window.target_end,
            done: false,
            indent,
            mark,
            carried: None,
            line_ended: false,
        })
    }
}

/// The part of a continuation row's Wrap Mark that its chunk stream still owes.
enum MarkStep {
    None,
    Mark,
    Gap,
}

/// The blank cells and the mark step that open a row indented `indent` cells.
///
/// The mark and the space after it take the indent's last two cells, so an
/// indent under two cells, which only a pane under four cells wide gives,
/// takes no mark.
fn indent_steps(indent: u32) -> (u32, MarkStep) {
    if indent < 2 {
        return (indent, MarkStep::None);
    }
    (indent - 2, MarkStep::Mark)
}

/// The display-column span one wrap row covers of its tab row, and the indent it
/// opens with.
struct RowWindow {
    target_start: u32,
    target_end: Option<u32>,
    indent: u32,
}

/// Slice `chunk` to the display-column window described by `state`. Returns
/// `None` if the chunk falls entirely outside the window. Updates
/// `state.column` to reflect the column past the consumed input and sets
/// `state.done` once the window has been exceeded or the row's line break
/// reached.
fn slice_chunk_to_window<'a>(
    chunk: Chunk<'a>,
    state: &mut RowChunksState<'a>,
) -> Option<Chunk<'a>> {
    let text: &str = chunk.text.as_ref();
    let chunk_start_col = state.column;
    let mut col = chunk_start_col;
    let mut byte_start: Option<usize> = None;
    let mut byte_end = text.len();

    for (byte_idx, ch) in text.char_indices() {
        // The stream runs on past this tab row, and its line break is where
        // the row ends. The iterator's own separator stands in for the break,
        // so the break is dropped and what follows it opens the next row.
        if ch == '\n' {
            byte_end = byte_idx;
            state.done = true;
            state.line_ended = true;
            let rest = byte_idx + 1;
            state.carried = (rest < text.len()).then(|| Chunk {
                text: match &chunk.text {
                    Cow::Borrowed(s) => Cow::Borrowed(&s[rest..]),
                    Cow::Owned(s) => Cow::Owned(s[rest..].to_string()),
                },
                ..chunk.clone()
            });
            break;
        }

        // Tab chunks are pre-expanded to ASCII spaces, so each char is one
        // display column wide. Non-tab chunks use the global width table.
        let char_width = if chunk.is_tab {
            1
        } else {
            super::display_width(ch)
        };
        let next_col = col + char_width;

        if next_col <= state.target_start {
            col = next_col;
            continue;
        }
        // A zero-width char sits at the column the char before it ended on, so
        // at a row's end it belongs to this row rather than the next. Cutting
        // here would also carry it into the remainder, where the next row's
        // start test skips it as already behind.
        let past_end = |end: u32| {
            if char_width == 0 {
                col > end
            } else {
                col >= end
            }
        };
        if let Some(end) = state.target_end
            && past_end(end)
        {
            byte_end = byte_idx;
            state.done = true;
            // These bytes belong to the next sub-row, which reads them from
            // here rather than reopening the stream to find them again.
            state.carried = Some(Chunk {
                text: match &chunk.text {
                    Cow::Borrowed(s) => Cow::Borrowed(&s[byte_idx..]),
                    Cow::Owned(s) => Cow::Owned(s[byte_idx..].to_string()),
                },
                ..chunk.clone()
            });
            break;
        }
        if byte_start.is_none() {
            byte_start = Some(byte_idx);
        }
        col = next_col;
    }
    state.column = col;

    let bs = byte_start?;
    let mut sliced = chunk;
    sliced.text = match sliced.text {
        Cow::Borrowed(s) => Cow::Borrowed(&s[bs..byte_end]),
        Cow::Owned(s) => Cow::Owned(s[bs..byte_end].to_string()),
    };
    Some(sliced)
}

pub struct WrapPointCursor<'a> {
    cursor: Cursor<'a, 'static, Transform, Dimensions<InputRow, OutputRow>>,
    wrap_width: Option<u32>,
}

impl WrapPointCursor<'_> {
    /// Wrap position of `tab_point`, carrying the cursor between calls.
    ///
    /// A point behind the cursor is answered by seeking from the root, which is
    /// the same work a fresh cursor would do. Callers that mostly ascend still
    /// have a reason to hand back an occasional earlier point, so refusing one
    /// would push the cost of a whole second pass onto them.
    pub fn map(&mut self, tab_point: TabPoint) -> WrapPoint {
        if self.wrap_width.is_none() {
            return WrapPoint::new(tab_point.row(), tab_point.column());
        }

        // The row itself has to be at or past where the cursor sits, not just
        // the seek target. A row one before the cursor's transform seeks
        // nowhere and then reads that transform, which is a different line.
        let target = InputRow(tab_point.row() + 1);
        if self.cursor.did_seek() && InputRow(tab_point.row()) >= self.cursor.start().0 {
            self.cursor.seek_forward(&target, Bias::Left);
        } else {
            self.cursor.seek(&target, Bias::Left);
        }

        let Dimensions(input_start, output_start, _) = self.cursor.start();
        if let Some(transform) = self.cursor.item() {
            let tab_col = tab_point.column();
            let (output_offset, sub_row) =
                transform.locate(tab_point.row() - input_start.0, tab_col);
            let text_col = tab_col - transform.wrap_column(sub_row);
            let wrap_col = if sub_row > 0 {
                text_col + transform.indent
            } else {
                text_col
            };
            WrapPoint::new(output_start.0 + output_offset, wrap_col)
        } else {
            WrapPoint::new(output_start.0, tab_point.column())
        }
    }
}

fn transform_sub_row_len(transform: &Transform, sub_idx: usize) -> u32 {
    let text_len = match transform.next_wrap_column(sub_idx) {
        Some(next) => next - transform.wrap_column(sub_idx),
        None => transform.tab_line_len - transform.wrap_column(sub_idx),
    };
    if sub_idx > 0 {
        text_len + transform.indent
    } else {
        text_len
    }
}

#[cfg(test)]
mod tests {
    use super::{BaseLineLayout, WrapGeometry, WrapMap, WrapPoint, WrapRowKind};
    use crate::{
        buffer::{BufferId, TextBuffer},
        display_map::{
            fold_map::{FoldMap, FoldPlaceholder},
            highlights::{
                AnchorResolver, Chunk, HighlightEndpoints, HighlightKey, HighlightLayer,
                HighlightStyle, create_highlight_endpoints,
            },
            inlay_map::{InlayMap, InlaySnapshot},
            sampler::{self, Sampler},
            tab_map::{self, TabMap, TabPoint, TabSnapshot},
        },
        multi_buffer::{MultiBuffer, MultiBufferSnapshot},
    };
    use futures::{FutureExt, channel::oneshot};
    use ratatui::style::Color;
    use std::{
        borrow::Cow,
        collections::HashMap,
        ops::Range,
        sync::{Arc, RwLock},
    };
    use stoat_scheduler::{Executor, TestScheduler};
    use stoat_text::{
        Anchor, Bias, Point,
        patch::{Edit, Patch},
    };

    fn test_executor() -> Executor {
        Executor::new(Arc::new(TestScheduler::new()))
    }

    fn make_snapshot(content: &str, wrap_width: Option<u32>) -> Arc<super::WrapSnapshot> {
        let (_, wrap_snapshot) = WrapMap::new(
            make_tab_snapshot(content),
            wrap_width,
            test_executor(),
            crate::test_notify(),
        );
        wrap_snapshot
    }

    /// The tab snapshot of `content`, with no inlays or folds and four-column
    /// tabs.
    fn make_tab_snapshot(content: &str) -> TabSnapshot {
        let buffer = TextBuffer::with_text(BufferId::new(0), content);
        let shared = Arc::new(RwLock::new(buffer));
        let multi_buffer = MultiBuffer::singleton(shared);
        let buffer_snapshot = multi_buffer.snapshot();
        let (_, inlay_snapshot) = InlayMap::new(buffer_snapshot);
        let (_, fold_snapshot) = FoldMap::new(inlay_snapshot);
        let mut tab_map = TabMap::new(std::num::NonZeroU32::new(4).unwrap());
        tab_map.sync(fold_snapshot, Patch::empty()).0
    }

    /// A rewrap that lands after a poll found it running wakes the map's
    /// redraw, so the next sync installs it.
    ///
    /// The walk's own task wakes the redraw before it stores its result, and
    /// that wake sometimes goes to the sync that finds the walk still running.
    /// The task here has no wake of its own, so only the poll asks again.
    #[test]
    fn a_rewrap_polled_before_it_lands_wakes_the_redraw() {
        let scheduler = Arc::new(TestScheduler::new());
        let executor = Executor::new(scheduler.clone());
        let redraw = crate::test_notify();
        let (mut wrap_map, _) = WrapMap::new(
            make_tab_snapshot("one two three\n"),
            Some(20),
            executor.clone(),
            redraw.clone(),
        );
        let (tx, rx) = oneshot::channel();
        wrap_map.background_task =
            Some(executor.spawn(async move { rx.await.expect("the test sends the walk") }));
        wrap_map.poll_background_task();

        let walked = (wrap_map.snapshot.clone(), Patch::empty());
        assert!(tx.send(walked).is_ok(), "the walk awaits its result");
        let _ = redraw.notified().now_or_never();
        scheduler.run_until_parked();
        let asked = redraw.notified().now_or_never().is_some();
        wrap_map.poll_background_task();
        assert_eq!(
            (asked, wrap_map.background_task.is_none()),
            (true, true),
            "the landed walk wakes the redraw, and the next poll installs it",
        );
    }

    /// [`make_snapshot`] with `range` folded behind the default ellipsis, each
    /// end given as a buffer `(row, column)`.
    fn folded_snapshot(
        content: &str,
        range: Range<(u32, u32)>,
        wrap_width: Option<u32>,
    ) -> Arc<super::WrapSnapshot> {
        let buffer = TextBuffer::with_text(BufferId::new(0), content);
        let shared = Arc::new(RwLock::new(buffer));
        let multi_buffer = MultiBuffer::singleton(shared);
        let buffer_snapshot = multi_buffer.snapshot();
        let (_, inlay_snapshot) = InlayMap::new(buffer_snapshot.clone());
        let (mut fold_map, _) = FoldMap::new(inlay_snapshot.clone());

        let fold_snapshot = {
            let offset = |(row, column): (u32, u32)| {
                buffer_snapshot
                    .rope()
                    .point_to_offset(Point::new(row, column))
            };
            let anchors = buffer_snapshot.anchor_at(offset(range.start), Bias::Right)
                ..buffer_snapshot.anchor_at(offset(range.end), Bias::Left);
            fold_map.fold(vec![anchors], FoldPlaceholder::default(), &buffer_snapshot);
            fold_map.sync(inlay_snapshot, &Patch::empty(), None).0
        };

        let mut tab_map = TabMap::new(std::num::NonZeroU32::new(4).unwrap());
        let (tab_snapshot, _) = tab_map.sync(fold_snapshot, Patch::empty());
        let (_, wrap_snapshot) = WrapMap::new(
            tab_snapshot,
            wrap_width,
            test_executor(),
            crate::test_notify(),
        );
        wrap_snapshot
    }

    #[test]
    fn no_wrap_passthrough() {
        let snap = make_snapshot("hello\nworld", None);
        assert_eq!(snap.line_count(), 2);
        let tp = TabPoint::new(1, 3);
        let wp = snap.to_wrap_point(tp);
        assert_eq!(wp, WrapPoint::new(1, 3));
        let back = snap.to_tab_point(wp);
        assert_eq!(back, tp);
    }

    /// Unwrapped transforms carry a zero payload, so every query that could read
    /// one has to reach the tab layer instead. A tab keeps the rows wider than
    /// their byte length, which a leaked zero or a raw byte count would both miss.
    #[test]
    fn none_width_line_len_comes_from_the_tab_layer() {
        let snap = make_snapshot("a\tbc\nlonger line\nx", None);
        assert_eq!(snap.line_count(), 3);

        let tab = snap.tab_snapshot();
        let lens: Vec<u32> = (0..3).map(|row| snap.line_len(row)).collect();
        assert_eq!(
            lens,
            (0..3).map(|row| tab.line_len(row)).collect::<Vec<_>>(),
            "each row measures what the tab layer says",
        );
        assert_eq!(
            lens,
            [6, 11, 1],
            "the tab expands row 0 past its byte length"
        );

        let tp = TabPoint::new(0, 5);
        let wp = snap.to_wrap_point(tp);
        assert_eq!(wp, WrapPoint::new(0, 5));
        assert_eq!(
            snap.to_tab_point(wp),
            tp,
            "round trip inside the expanded tab"
        );
    }

    #[test]
    fn short_lines_no_wrap() {
        let snap = make_snapshot("ab\ncd\nef", Some(10));
        assert_eq!(snap.line_count(), 3);
        assert_eq!(
            snap.to_wrap_point(TabPoint::new(2, 1)),
            WrapPoint::new(2, 1)
        );
    }

    #[test]
    fn single_long_line_wraps() {
        let snap = make_snapshot("abcdefghij", Some(5));
        assert_eq!(snap.line_count(), 3);

        assert_eq!(
            snap.to_wrap_point(TabPoint::new(0, 0)),
            WrapPoint::new(0, 0)
        );
        assert_eq!(
            snap.to_wrap_point(TabPoint::new(0, 3)),
            WrapPoint::new(0, 3)
        );
        assert_eq!(
            snap.to_wrap_point(TabPoint::new(0, 5)),
            WrapPoint::new(1, 2)
        );
        assert_eq!(
            snap.to_wrap_point(TabPoint::new(0, 8)),
            WrapPoint::new(2, 2)
        );

        assert_eq!(snap.to_tab_point(WrapPoint::new(0, 3)), TabPoint::new(0, 3));
        assert_eq!(snap.to_tab_point(WrapPoint::new(1, 2)), TabPoint::new(0, 5));
        assert_eq!(snap.to_tab_point(WrapPoint::new(2, 2)), TabPoint::new(0, 8));
    }

    #[test]
    fn multiple_wraps_one_line() {
        let snap = make_snapshot("abcdefghijklmno", Some(5));
        assert_eq!(snap.line_count(), 5);
    }

    #[test]
    fn mixed_lines() {
        let snap = make_snapshot("ab\nabcdefghij\ncd", Some(5));
        assert_eq!(snap.line_count(), 5);

        assert_eq!(
            snap.to_wrap_point(TabPoint::new(0, 1)),
            WrapPoint::new(0, 1)
        );
        assert_eq!(
            snap.to_wrap_point(TabPoint::new(1, 7)),
            WrapPoint::new(2, 4)
        );
        assert_eq!(
            snap.to_wrap_point(TabPoint::new(2, 1)),
            WrapPoint::new(4, 1)
        );
    }

    #[test]
    fn classify_primary_and_continuation() {
        let snap = make_snapshot("abcdefghij", Some(5));
        assert_eq!(snap.classify_row(0), WrapRowKind::Primary);
        assert_eq!(snap.classify_row(1), WrapRowKind::Continuation);
    }

    #[test]
    fn line_len_no_wrap() {
        let snap = make_snapshot("hello\nhi", None);
        assert_eq!(snap.line_len(0), 5);
        assert_eq!(snap.line_len(1), 2);
    }

    #[test]
    fn line_len_wrapped() {
        let snap = make_snapshot("abcdefghij", Some(5));
        assert_eq!(snap.line_len(0), 5);
        assert_eq!(snap.line_len(1), 5);
    }

    #[test]
    fn line_len_wrapped_remainder() {
        let snap = make_snapshot("abcdefgh", Some(5));
        assert_eq!(snap.line_len(0), 5);
        assert_eq!(snap.line_len(1), 5, "the 2-cell indent and fgh");
    }

    #[test]
    fn wide_characters_filling_the_width_exactly_stay_on_the_row() {
        // Two ideographs are four columns and the width is four, so they fit
        // and the third character is what moves down.
        let snap = make_snapshot("\u{6c49}\u{6c49}x", Some(4));
        assert_eq!(snap.line_count(), 2);
        assert_eq!(snap.line_len(0), 4);
        assert_eq!(snap.line_len(1), 3, "the 2-cell indent and x");
    }

    /// A tab that would run past the pane starts the next row rather than
    /// hanging off the end of this one.
    ///
    /// A tab expands to the next stop, so it is one indivisible run of cells
    /// whose end has nothing to do with the pane width. Breaking after it puts
    /// cells on a row too narrow to show them, where a caret is never painted.
    #[test]
    fn a_tab_that_would_overrun_the_width_starts_the_next_row() {
        // The tab starts at column 5 and runs to 8 on a six-column pane. A
        // continuation row holds three cells past its indent, so the tab fills
        // one and Z starts another.
        let snap = make_snapshot("abcde\tZ", Some(6));
        let widths: Vec<u32> = (0..snap.line_count()).map(|r| snap.line_len(r)).collect();
        assert_eq!(
            widths,
            [5, 6, 4],
            "the tab moves down whole, and no row is wider than the pane",
        );
    }

    /// A tab that moves down whole and fills the continuation row it starts
    /// ends that row, so the letter after it opens a row of its own.
    #[test]
    fn a_tab_that_fills_a_continuation_row_ends_it() {
        // Three leading spaces indent a continuation row three cells on a
        // six-cell pane, so the row holds three cells, and the tab from column
        // 5 to 8 fills them.
        let snap = make_snapshot("   ab\tZ", Some(6));
        let widths: Vec<u32> = (0..snap.line_count()).map(|r| snap.line_len(r)).collect();
        assert_eq!(widths, [5, 6, 4], "no row is wider than the pane");
    }

    /// A tab ending exactly on the width fills its row rather than moving down.
    ///
    /// The escape only applies to a tab that does not fit, so the boundary
    /// between the two is worth stating. One cell narrower and this same tab
    /// overruns and moves down instead.
    #[test]
    fn a_tab_filling_the_width_exactly_stays_on_the_row() {
        // The tab starts at column 5 and runs to 8, which is the whole pane.
        let snap = make_snapshot("abcde\tZ", Some(8));
        let widths: Vec<u32> = (0..snap.line_count()).map(|r| snap.line_len(r)).collect();
        assert_eq!(widths, [8, 5], "the tab fills the row it started on");
    }

    /// A combining mark landing on the wrap break rides with its base
    /// character rather than falling between the two rows.
    ///
    /// It has zero width, so it sits at the column its base character ended on,
    /// which is the first row's end and the second row's start. A bound that
    /// treats that column as belonging to the next row cuts it from the first,
    /// and the next row's start test then skips it as already behind, so it is
    /// painted nowhere.
    #[test]
    fn a_combining_mark_on_the_wrap_break_stays_with_its_base() {
        let snap = make_snapshot("aaaae\u{301}bbb", Some(5));
        assert_eq!(snap.line_count(), 2);
        assert_eq!(
            snap.display_line(0),
            "aaaae\u{301}",
            "the accent belongs to the e that ends the row",
        );
        assert_eq!(snap.display_line(1), "  bbb");
        assert_eq!(
            format!(
                "{}{}",
                snap.display_line(0),
                snap.display_line(1).trim_start()
            ),
            "aaaae\u{301}bbb",
            "and the rows past the indent are still the source text",
        );
    }

    /// Every row's stream opens where the row starts, including rows the stream
    /// reaches only by skipping a fold.
    ///
    /// A row deep in a wrapped line opens its stream at its own offset rather
    /// than at the tab row's column zero. A fold is one indivisible position, so
    /// an offset inside one reads the whole placeholder, and a row opening there
    /// would take the bytes before its own start for its own.
    #[test]
    fn a_row_after_a_fold_reads_the_text_it_shows() {
        let line = format!("{}xyz{}", "ab".repeat(20), "cd".repeat(20));
        let endpoints = HighlightEndpoints::shared(Vec::new());

        // Swept, since only the widths whose break falls between the
        // placeholder's first and last column open a stream inside it.
        for width in 4..=12 {
            let snap = folded_snapshot(&line, (0, 10)..(0, 30), Some(width));
            assert!(
                snap.line_count() > 3,
                "width {width}: the line wraps into rows past the fold",
            );
            for row in 0..snap.line_count() {
                let recovered = display_text(snap.chunks(row..row + 1, endpoints.clone()));
                assert_eq!(
                    recovered,
                    snap.display_line(row),
                    "width {width}: row {row}'s chunks reconstruct its text",
                );
            }
        }
    }

    /// The chunk stream places the mark the same way the row text does.
    ///
    /// Row text and chunks are sliced by separate code with the same bound, so
    /// they can disagree about which row the mark lands on. A stream that cut
    /// it at the break would also carry it into the next row's remainder, where
    /// that row's start test drops it.
    #[test]
    fn chunks_agree_with_the_row_text_about_a_mark_on_the_break() {
        let snap = make_snapshot("aaaae\u{301}bbb", Some(5));
        let endpoints = HighlightEndpoints::shared(Vec::new());

        for row in 0..snap.line_count() {
            let recovered = display_text(snap.chunks(row..row + 1, endpoints.clone()));
            assert_eq!(
                recovered,
                snap.display_line(row),
                "row {row}'s chunks reconstruct its text",
            );
        }
    }

    #[test]
    fn wide_characters_pack_two_to_a_row() {
        let snap = make_snapshot("\u{6c49}\u{6c49}\u{6c49}", Some(4));
        assert_eq!(snap.line_count(), 2, "two then one, not one each");
        assert_eq!(snap.line_len(0), 4);
        assert_eq!(snap.line_len(1), 4, "the 2-cell indent and one ideograph");
    }

    #[test]
    fn a_wide_character_that_would_overrun_starts_the_next_row() {
        // The escape the exact-fit case must not disturb. One column is left
        // and the ideograph needs two, so it moves rather than being split.
        // Width 4 leaves a continuation row two cells past its indent, which
        // the ideograph fills.
        let snap = make_snapshot("xxx\u{6c49}", Some(4));
        assert_eq!(snap.line_count(), 2);
        assert_eq!(snap.line_len(0), 3);
        assert_eq!(snap.line_len(1), 4);
    }

    #[test]
    fn a_word_boundary_still_wins_over_an_exact_fit() {
        // The second o lands exactly on the width, but a reader breaks at the
        // space before it rather than mid-word.
        let snap = make_snapshot("hello world", Some(8));
        assert_eq!(snap.line_count(), 3);
        assert_eq!(snap.line_len(0), 6, "hello and its space");
        assert_eq!(snap.line_len(1), 8, "the 4-cell indent and worl");
        assert_eq!(snap.line_len(2), 5, "the 4-cell indent and d");
    }

    #[test]
    fn word_boundary_wrap() {
        // Width 10 leaves a continuation row six cells, which holds each word.
        let snap = make_snapshot("hello world foo", Some(10));
        assert_eq!(snap.line_count(), 3);
        assert_eq!(snap.line_len(0), 6);
        assert_eq!(snap.line_len(1), 10);
        assert_eq!(snap.line_len(2), 7);
    }

    fn geometry(width: u32) -> WrapGeometry {
        WrapGeometry {
            width,
            tab_size: 4,
            max_expansion_column: u32::MAX,
        }
    }

    #[test]
    fn wrap_windows_break_at_a_word_and_indent_the_continuation() {
        assert_eq!(
            geometry(12).windows("  hello world"),
            (vec![0..8, 8..13], 6)
        );
    }

    #[test]
    fn wrap_windows_hard_wrap_a_word_longer_than_the_width() {
        assert_eq!(
            geometry(4).windows("abcdefghij"),
            (vec![0..4, 4..6, 6..8, 8..10], 2)
        );
    }

    /// The tabbed line crosses the cap at column 20, so its later rows start
    /// where one-column tabs leave them.
    #[test]
    fn layout_rows_agree_with_windows() {
        let geometry = WrapGeometry {
            width: 12,
            tab_size: 4,
            max_expansion_column: 20,
        };
        let lines = [
            "the quick brown fox jumps over the lazy dog",
            "function(a,b){return a.map(c=>c*b).join()}",
            "ab\tcd\tef\tgh\tij\tkl\tmn\top\tqr",
            "\u{6c49}\u{5b57}\u{6c49} \u{5b57}\u{6c49}\u{5b57}\u{6c49}\u{5b57}\u{6c49}x",
        ];
        for line in lines {
            let (windows, indent) = geometry.windows(line);
            let rows = windows
                .into_iter()
                .map(|window| {
                    let column = tab_map::expand_column(line.chars(), window.start as u32, 4, 20);
                    (window, column)
                })
                .collect();
            assert_eq!(
                geometry.layout(line),
                BaseLineLayout { rows, indent },
                "each row of {line:?} starts at its first byte's tab column",
            );
        }
    }

    #[test]
    fn word_boundary_roundtrip() {
        let snap = make_snapshot("hello world foo", Some(10));

        let wp = snap.to_wrap_point(TabPoint::new(0, 0));
        assert_eq!(wp, WrapPoint::new(0, 0));
        assert_eq!(snap.to_tab_point(wp), TabPoint::new(0, 0));

        let wp = snap.to_wrap_point(TabPoint::new(0, 5));
        assert_eq!(wp, WrapPoint::new(0, 5));

        let wp = snap.to_wrap_point(TabPoint::new(0, 6));
        assert_eq!(wp, WrapPoint::new(1, 4));
        assert_eq!(snap.to_tab_point(wp), TabPoint::new(0, 6));

        let wp = snap.to_wrap_point(TabPoint::new(0, 12));
        assert_eq!(wp, WrapPoint::new(2, 4));
        assert_eq!(snap.to_tab_point(wp), TabPoint::new(0, 12));
    }

    #[test]
    fn long_word_hard_wraps() {
        let snap = make_snapshot("abcdefghijklmno", Some(8));
        assert_eq!(snap.line_count(), 3);
        assert_eq!(snap.line_len(0), 8);
        assert_eq!(snap.line_len(1), 8, "the 4-cell indent and four letters");
        assert_eq!(snap.line_len(2), 7);
    }

    /// A word longer than a continuation row breaks on the row it starts on
    /// rather than moving down whole.
    ///
    /// The only word boundary on the first row ends the leading whitespace. A
    /// break there moves six cells of the word onto a continuation row that
    /// holds six, so the next letter runs past the pane.
    #[test]
    fn a_word_too_long_for_a_continuation_row_breaks_on_the_first_row() {
        let snap = make_snapshot("      abcdefghijklmnopqr", Some(12));
        let rows: Vec<_> = (0..snap.line_count())
            .map(|row| snap.display_line(row))
            .collect();
        assert_eq!(
            rows,
            ["      abcdef", "      ghijkl", "      mnopqr"],
            "every row fills the pane and none runs past it",
        );
    }

    #[test]
    fn soft_wrap_indent_primary() {
        let snap = make_snapshot("    hello world foo", Some(8));
        assert_eq!(snap.soft_wrap_indent(0), 0);
    }

    #[test]
    fn soft_wrap_indent_continuation() {
        // Four leading spaces plus the four continuation cells pass the width/2
        // cap at width 8, so the indent sits at the cap.
        let snap = make_snapshot("    hello world foo", Some(8));
        assert!(snap.line_count() > 1);
        assert_eq!(snap.soft_wrap_indent(1), 4);
    }

    #[test]
    fn a_continuation_row_stands_four_cells_past_the_leading_whitespace() {
        let snap = make_snapshot("  alpha beta gamma delta", Some(12));
        let rows: Vec<_> = (0..snap.line_count())
            .map(|row| snap.display_line(row))
            .collect();
        assert_eq!(
            rows,
            ["  alpha ", "      beta ", "      gamma ", "      delta"],
            "each continuation row opens 2 + 4 cells in",
        );
        let indents: Vec<_> = (0..snap.line_count())
            .map(|row| snap.soft_wrap_indent(row))
            .collect();
        assert_eq!(indents, [0, 6, 6, 6], "indent of each display row");
    }

    #[test]
    fn continuation_row_display_line_is_indented() {
        let snap = make_snapshot("    hello world example text", Some(12));
        assert!(snap.line_count() > 1);
        let indent = snap.soft_wrap_indent(1) as usize;
        assert_eq!(
            indent, 6,
            "the four leading spaces plus four, capped at half of 12"
        );

        let line = snap.display_line(1);
        assert_eq!(
            &line[..indent],
            "      ",
            "the row opens with the indent spaces"
        );
        assert_ne!(
            line.as_bytes()[indent],
            b' ',
            "real text begins right after the indent",
        );
        assert_eq!(
            line.chars().count() as u32,
            snap.line_len(1),
            "line_len counts the indent plus the text",
        );
    }

    #[test]
    fn wrap_point_round_trips_across_the_indent() {
        let snap = make_snapshot("    hello world example text", Some(12));
        let indent = snap.soft_wrap_indent(1);
        assert!(indent > 0);
        for col in [indent, indent + 2] {
            let wp = WrapPoint::new(1, col);
            let tp = snap.to_tab_point(wp);
            assert_eq!(
                snap.to_wrap_point(tp),
                wp,
                "round-trips at display column {col}"
            );
        }
    }

    #[test]
    fn clip_point_pushes_out_of_the_indent_margin() {
        let snap = make_snapshot("    hello world example text", Some(12));
        let indent = snap.soft_wrap_indent(1);
        assert!(indent > 0);
        assert_eq!(
            snap.clip_point(WrapPoint::new(1, 0), Bias::Left),
            WrapPoint::new(1, indent),
            "a column in the synthetic margin clamps to the first real cell",
        );
    }

    /// The break column of a wrapped row is the one column two rows both have
    /// a claim on, and the bias decides which of them answers.
    ///
    /// It is the row's own width, so a clamp leaves it untouched, and it is the
    /// continuation's first column, so the descent into tab space resolves it
    /// there. The leftward answer must stay above the break. The forward one
    /// moves a cursor the wrong way, and a `k` off the end of a wrapped line
    /// then lands a row below where it aimed.
    #[test]
    fn a_leftward_clip_of_a_break_column_stays_above_the_break() {
        let snap = make_snapshot(&"a".repeat(20), Some(10));
        assert_eq!(snap.line_count(), 3, "the line wraps into three rows");

        assert_eq!(
            snap.clip_point(WrapPoint::new(0, 10), Bias::Left),
            WrapPoint::new(0, 9),
            "clipping left takes the last cell the row owns",
        );
        assert_eq!(
            snap.clip_point(WrapPoint::new(0, 10), Bias::Right),
            WrapPoint::new(1, 4),
            "clipping right takes the continuation's first cell past its indent",
        );
    }

    /// A caret cannot rest inside a fold placeholder, so clipping the start of a
    /// continuation row that begins mid-placeholder has to leave the row.
    ///
    /// The ellipsis for a fold is one indivisible cell run, and a wrap break can
    /// fall inside it. Clipping left then snaps to the placeholder's start,
    /// which lies on the row before the one asked about. Nothing constrains that
    /// column to be at or after where the continuation row begins, so treating
    /// the wrap and tab columns as a fixed distance apart is what fails here.
    #[test]
    fn clip_point_leaves_a_row_that_starts_inside_a_fold() {
        // The ellipsis covers cells 8 through 10 and the width-10 break falls
        // inside it, so the continuation row starts mid-placeholder.
        let snap = folded_snapshot("aaaaaaaaXXXXbbbb", (0, 8)..(0, 12), Some(10));
        assert!(snap.line_count() > 1, "the folded line wraps");

        assert_eq!(
            snap.clip_point(WrapPoint::new(1, 0), Bias::Left),
            WrapPoint::new(0, 8),
            "clipping left reaches back to where the placeholder starts",
        );
        assert_eq!(
            snap.clip_point(WrapPoint::new(1, 0), Bias::Right),
            WrapPoint::new(1, 5),
            "clipping right steps forward onto the cell past the placeholder",
        );
    }

    #[test]
    fn deeply_indented_line_caps_the_indent() {
        // Ten leading spaces at width 8 cap the indent at width/2 = 4, and the
        // reduced-but-positive continuation budget still terminates the wrap.
        let snap = make_snapshot("          alpha beta gamma delta", Some(8));
        assert!(snap.line_count() > 1, "the line wraps");
        assert_eq!(snap.soft_wrap_indent(1), 4, "indent caps at half the width");
        assert!(snap.line_count() < 100, "wrapping still terminates");
    }

    #[test]
    fn a_continuation_row_opens_with_its_indent_then_the_wrap_mark() {
        let snap = make_snapshot("  alpha beta gamma delta", Some(12));
        let endpoints = HighlightEndpoints::shared(Vec::new());
        let chunks: Vec<_> = snap.chunks(1..2, endpoints).collect();
        assert_eq!(
            mark_runs(&chunks),
            [
                ("    ".to_string(), false),
                ("\u{21b3}".to_string(), true),
                (" beta ".to_string(), false),
            ],
            "the blank cells, the mark, then the space and the text",
        );
        assert!(
            chunks[..3]
                .iter()
                .all(|chunk| chunk.highlight_style.is_none()),
            "the synthetic indent and its mark carry no style",
        );
        assert_eq!(
            snap.display_line(1),
            "      beta ",
            "the display text holds a space where the mark paints",
        );
    }

    #[test]
    fn an_indent_under_two_cells_takes_no_wrap_mark() {
        let snap = make_snapshot("abcdef", Some(3));
        let endpoints = HighlightEndpoints::shared(Vec::new());
        let chunks: Vec<_> = snap.chunks(1..2, endpoints).collect();
        assert_eq!(mark_runs(&chunks), [(" de".to_string(), false)]);
    }

    /// The text of `chunks` with each run of neighbours that agree on
    /// [`Chunk::is_wrap_mark`] joined, tagged with that flag.
    fn mark_runs(chunks: &[Chunk<'_>]) -> Vec<(String, bool)> {
        let mut runs: Vec<(String, bool)> = Vec::new();
        for chunk in chunks {
            match runs.last_mut() {
                Some((text, mark)) if *mark == chunk.is_wrap_mark => text.push_str(&chunk.text),
                _ => runs.push((chunk.text.to_string(), chunk.is_wrap_mark)),
            }
        }
        runs
    }

    /// The text `chunks` paint, with the Wrap Mark read as the space that
    /// [`super::WrapSnapshot::display_line`] holds in its cell.
    fn display_text<'a>(chunks: impl Iterator<Item = Chunk<'a>>) -> String {
        chunks
            .map(|chunk| match chunk.is_wrap_mark {
                true => Cow::Borrowed(" "),
                false => chunk.text,
            })
            .collect()
    }

    fn make_wrap_map(
        content: &str,
        wrap_width: Option<u32>,
    ) -> (WrapMap, Arc<super::WrapSnapshot>, MultiBuffer) {
        let buffer = TextBuffer::with_text(BufferId::new(0), content);
        let shared = Arc::new(RwLock::new(buffer));
        let multi_buffer = MultiBuffer::singleton(shared);
        let buffer_snapshot = multi_buffer.snapshot();
        let (_, inlay_snapshot) = InlayMap::new(buffer_snapshot);
        let (_, fold_snapshot) = FoldMap::new(inlay_snapshot);
        let mut tab_map = TabMap::new(std::num::NonZeroU32::new(4).unwrap());
        let (tab_snapshot, _) = tab_map.sync(fold_snapshot, Patch::empty());
        let (wrap_map, wrap_snapshot) = WrapMap::new(
            tab_snapshot,
            wrap_width,
            test_executor(),
            crate::test_notify(),
        );
        (wrap_map, wrap_snapshot, multi_buffer)
    }

    fn resync(multi_buffer: &MultiBuffer, wrap_map: &mut WrapMap) -> Arc<super::WrapSnapshot> {
        resync_with(multi_buffer, wrap_map, &Patch::empty())
    }

    /// [`resync`] handing the wrap map a tab patch of its own, which is what
    /// picks between rebuilding and interpolating.
    fn resync_with(
        multi_buffer: &MultiBuffer,
        wrap_map: &mut WrapMap,
        tab_edits: &Patch<u32>,
    ) -> Arc<super::WrapSnapshot> {
        let snapshot = multi_buffer.snapshot();
        let (_, inlay_snapshot) = InlayMap::new(snapshot);
        let (_, fold_snapshot) = FoldMap::new(inlay_snapshot);
        let mut tab_map = TabMap::new(std::num::NonZeroU32::new(4).unwrap());
        let (tab_snapshot, _) = tab_map.sync(fold_snapshot, Patch::empty());
        let (wrap_snapshot, _) = wrap_map.sync(tab_snapshot, tab_edits);
        wrap_snapshot
    }

    /// The version moves when the wrapped rows change and holds when they do
    /// not, which is all a cache above this layer can key on.
    ///
    /// No version below reports a settled background rewrap, since the buffer,
    /// fold, and inlay versions are all unchanged when one lands. A cache keyed
    /// on those would paint the provisional wrapping and never repaint it.
    #[test]
    fn a_sync_that_changed_rows_moves_the_version() {
        let (mut wrap_map, _, multi_buffer) = make_wrap_map("abcdefghij\nshort\nxy", Some(5));
        let before = resync(&multi_buffer, &mut wrap_map).version();

        multi_buffer
            .as_singleton()
            .unwrap()
            .write()
            .unwrap()
            .edit(0..1, "ZZ");
        let after = resync(&multi_buffer, &mut wrap_map).version();

        assert!(
            after > before,
            "an edit rewrapped the rows, so the version moved: {before} to {after}",
        );
    }

    #[test]
    fn a_sync_with_nothing_to_do_holds_the_version() {
        let (mut wrap_map, _, multi_buffer) = make_wrap_map("abcdefghij\nshort\nxy", Some(5));
        let first = resync(&multi_buffer, &mut wrap_map).version();
        let second = resync(&multi_buffer, &mut wrap_map).version();

        assert_eq!(second, first, "nothing changed between the two syncs");
    }

    /// With wrapping off an edit is applied by interpolation rather than a
    /// rewrap, and that path composes into the same patch the others do.
    ///
    /// So it moves the version one step, not one per composed edit. A cache
    /// only compares versions for equality, but a step per edit would say the
    /// layer changed more times than it did.
    #[test]
    fn an_interpolated_sync_moves_the_version_once() {
        let (mut wrap_map, _, multi_buffer) = make_wrap_map("abcdefghij\nshort\nxy", None);
        let before = resync(&multi_buffer, &mut wrap_map).version();

        multi_buffer
            .as_singleton()
            .unwrap()
            .write()
            .unwrap()
            .edit(0..1, "ZZ");
        // A non-empty tab patch with no wrap width is what reaches the
        // interpolating arm. The rebuild arm needs an empty one.
        let tab_edits = Patch::new(vec![Edit {
            old: 0..1,
            new: 0..1,
        }]);
        let after = resync_with(&multi_buffer, &mut wrap_map, &tab_edits).version();

        assert_eq!(after, before + 1, "one interpolated sync, one step");
    }

    /// The decoded characters are held in one buffer reused down the rows, so
    /// each row must see only its own. A tab that follows a longer plain row is
    /// where a stale buffer would show, since the expansion would land on the
    /// letters above instead of the tab.
    #[test]
    fn each_row_expands_only_its_own_characters() {
        let (_, snapshot, _) = make_wrap_map("aaaaaaaa\n\tb", Some(100));

        assert_eq!(
            snapshot.line_len(0),
            8,
            "the plain row measures its own width",
        );
        assert_eq!(
            snapshot.line_len(1),
            5,
            "the tab row expands its tab to the next stop, then its letter",
        );
    }

    /// A run covers many input rows at once, so every query keyed by an output
    /// row has to read the offset as a row inside the run rather than as a
    /// sub-row of one wrapped line. Reading it the other way answers every row
    /// of the run for the run's first row.
    #[test]
    fn rows_inside_a_run_answer_for_themselves() {
        // Rows that fit either side of one that wraps, so a run sits on both
        // sides of a wrapped transform.
        let snap = make_snapshot("aa\nbbb\ncccc\nd\nabcdefghij\ne\nff\nggg\nhhhh", Some(5));
        assert_eq!(snap.line_count(), 11, "the long line takes three rows");

        assert_eq!(
            (0..snap.line_count())
                .map(|row| snap.display_line(row))
                .collect::<Vec<_>>(),
            [
                "aa", "bbb", "cccc", "d", "abcde", "  fgh", "  ij", "e", "ff", "ggg", "hhhh"
            ],
        );
        assert_eq!(
            (0..snap.line_count())
                .map(|row| snap.line_len(row))
                .collect::<Vec<_>>(),
            [2, 3, 4, 1, 5, 5, 4, 1, 2, 3, 4],
        );
        assert_eq!(
            (0..snap.line_count())
                .map(|row| snap.classify_row(row))
                .collect::<Vec<_>>(),
            [
                WrapRowKind::Primary,
                WrapRowKind::Primary,
                WrapRowKind::Primary,
                WrapRowKind::Primary,
                WrapRowKind::Primary,
                WrapRowKind::Continuation,
                WrapRowKind::Continuation,
                WrapRowKind::Primary,
                WrapRowKind::Primary,
                WrapRowKind::Primary,
                WrapRowKind::Primary,
            ],
        );

        // A continuation row's text starts past its indent, and a column in
        // the indent resolves to that first cell instead of itself.
        for row in 0..snap.line_count() {
            let point = WrapPoint::new(row, snap.soft_wrap_indent(row));
            assert_eq!(
                snap.to_wrap_point(snap.to_tab_point(point)),
                point,
                "row {row} round trips through the tab layer",
            );
        }
    }

    /// An edit lands inside a run, so the run has to give back the rows before
    /// it, take the edit, and give back the rows after it. Getting either end
    /// wrong duplicates rows or drops them, and failing to merge back grows the
    /// tree one transform per edit.
    #[test]
    fn an_edit_inside_a_run_splits_and_remerges_it() {
        let content = "aa\nbbb\ncccc\nd\nabcdefghij\ne\nff\nggg\nhhhh";
        let (mut wrap_map, snapshot, multi_buffer) = make_wrap_map(content, Some(5));
        assert_eq!(
            snapshot.transforms.iter().count(),
            3,
            "a run either side of the one wrapped line",
        );

        // Row 1 sits in the middle of the leading run.
        multi_buffer
            .as_singleton()
            .unwrap()
            .write()
            .unwrap()
            .edit(3..6, "BB");
        let tab_edits = Patch::new(vec![Edit {
            old: 1..2,
            new: 1..2,
        }]);
        let synced = resync_with(&multi_buffer, &mut wrap_map, &tab_edits);

        let full = {
            let buffer_snapshot = multi_buffer.snapshot();
            let (_, inlay_snapshot) = InlayMap::new(buffer_snapshot);
            let (_, fold_snapshot) = FoldMap::new(inlay_snapshot);
            let mut tab_map = TabMap::new(std::num::NonZeroU32::new(4).unwrap());
            let (tab_snapshot, _) = tab_map.sync(fold_snapshot, Patch::empty());
            super::build_snapshot(tab_snapshot, Some(5))
        };

        assert_eq!(synced.line_count(), full.line_count());
        assert_eq!(
            (0..full.line_count())
                .map(|row| synced.display_line(row))
                .collect::<Vec<_>>(),
            (0..full.line_count())
                .map(|row| full.display_line(row))
                .collect::<Vec<_>>(),
            "every row reads what a full rebuild gives",
        );
        assert_eq!(
            synced.transforms.iter().count(),
            3,
            "the split run merged back rather than leaving three pieces",
        );
    }

    #[test]
    fn incremental_sync_matches_full_rebuild() {
        let (mut wrap_map, _, multi_buffer) = make_wrap_map("abcdefghij\nshort\nxy", Some(5));

        multi_buffer
            .as_singleton()
            .unwrap()
            .write()
            .unwrap()
            .edit(0..1, "ZZ");

        let incremental = resync(&multi_buffer, &mut wrap_map);

        let full_snapshot = multi_buffer.snapshot();
        let (_, inlay_snapshot) = InlayMap::new(full_snapshot);
        let (_, fold_snapshot) = FoldMap::new(inlay_snapshot);
        let mut tab_map = TabMap::new(std::num::NonZeroU32::new(4).unwrap());
        let (tab_snapshot, _) = tab_map.sync(fold_snapshot, Patch::empty());
        let full = super::build_snapshot(tab_snapshot, Some(5));

        assert_eq!(incremental.line_count(), full.line_count());
        for row in 0..full.line_count() {
            assert_eq!(
                incremental.line_len(row),
                full.line_len(row),
                "line_len mismatch at row {row}"
            );
        }
    }

    #[test]
    fn incremental_sync_after_line_count_change() {
        let (mut wrap_map, _, multi_buffer) = make_wrap_map("abcdefghij\nshort", Some(5));

        multi_buffer
            .as_singleton()
            .unwrap()
            .write()
            .unwrap()
            .edit(5..5, "\nnewline");

        let result = resync(&multi_buffer, &mut wrap_map);

        let full_snapshot = multi_buffer.snapshot();
        let (_, inlay_snapshot) = InlayMap::new(full_snapshot);
        let (_, fold_snapshot) = FoldMap::new(inlay_snapshot);
        let mut tab_map = TabMap::new(std::num::NonZeroU32::new(4).unwrap());
        let (tab_snapshot, _) = tab_map.sync(fold_snapshot, Patch::empty());
        let full = super::build_snapshot(tab_snapshot, Some(5));

        assert_eq!(result.line_count(), full.line_count());
        for row in 0..full.line_count() {
            assert_eq!(
                result.line_len(row),
                full.line_len(row),
                "line_len mismatch at row {row}"
            );
        }
    }

    /// A non-wrapping line stores no wrap columns at all, so every reader has
    /// to resolve that to the single sub-row starting at column 0. This walks a
    /// file mixing both encodings and pins the display text, the widths, and
    /// the point conversions each reader feeds.
    #[test]
    fn lines_that_do_not_wrap_render_beside_lines_that_do() {
        // The first line wraps into "ab cd" and "ef" behind a 3-cell indent. The
        // rest each stay whole.
        let snap = make_snapshot("ab cd ef\nshort\n\nxy", Some(6));

        let rendered: Vec<String> = (0..snap.line_count())
            .map(|row| snap.display_line(row))
            .collect();
        assert_eq!(rendered, vec!["ab cd ", "   ef", "short", "", "xy"]);

        let lens: Vec<u32> = (0..snap.line_count())
            .map(|row| snap.line_len(row))
            .collect();
        assert_eq!(
            lens,
            rendered
                .iter()
                .map(|line| line.len() as u32)
                .collect::<Vec<_>>(),
            "a non-wrapping row's width is its whole line",
        );

        // The unwrapped rows are the ones with no stored columns, so their
        // conversions are what the empty encoding has to answer for.
        for (wrap_row, tab_point) in [
            (2, TabPoint::new(1, 0)),
            (2, TabPoint::new(1, 3)),
            (3, TabPoint::new(2, 0)),
            (4, TabPoint::new(3, 2)),
        ] {
            let wrap_point = snap.to_wrap_point(tab_point);
            assert_eq!(wrap_point.row(), wrap_row, "row for {tab_point:?}");
            assert_eq!(
                snap.to_tab_point(wrap_point),
                tab_point,
                "round trip for {tab_point:?}",
            );
        }
    }

    #[test]
    fn write_display_line_matches_display_line() {
        let snap = make_snapshot("abcdefghij\nshort\nxy", Some(5));
        for row in 0..snap.line_count() {
            let expected = snap.display_line(row);
            let mut buf = String::new();
            snap.write_display_line(&mut buf, row);
            assert_eq!(buf, expected, "mismatch at row {row}");
        }
    }

    #[test]
    fn incremental_sync_content_change_same_length() {
        let (mut wrap_map, _, multi_buffer) = make_wrap_map("ab cd ef gh", Some(6));

        multi_buffer
            .as_singleton()
            .unwrap()
            .write()
            .unwrap()
            .edit(2..3, "c");

        let incremental = resync(&multi_buffer, &mut wrap_map);

        let full_snapshot = multi_buffer.snapshot();
        let (_, inlay_snapshot) = InlayMap::new(full_snapshot);
        let (_, fold_snapshot) = FoldMap::new(inlay_snapshot);
        let mut tab_map = TabMap::new(std::num::NonZeroU32::new(4).unwrap());
        let (tab_snapshot, _) = tab_map.sync(fold_snapshot, Patch::empty());
        let full = super::build_snapshot(tab_snapshot, Some(6));

        assert_eq!(incremental.line_count(), full.line_count());
        for row in 0..full.line_count() {
            assert_eq!(
                incremental.display_line(row),
                full.display_line(row),
                "display_line mismatch at row {row}"
            );
        }
    }

    fn assert_incremental_matches_full(content: &str, old_width: u32, new_width: u32) {
        let (mut wrap_map, _, multi_buffer) = make_wrap_map(content, Some(old_width));
        wrap_map.set_wrap_width(Some(new_width));
        let incremental = resync(&multi_buffer, &mut wrap_map);

        let full_snapshot = multi_buffer.snapshot();
        let (_, inlay_snapshot) = InlayMap::new(full_snapshot);
        let (_, fold_snapshot) = FoldMap::new(inlay_snapshot);
        let mut tab_map = TabMap::new(std::num::NonZeroU32::new(4).unwrap());
        let (tab_snapshot, _) = tab_map.sync(fold_snapshot, Patch::empty());
        let full = super::build_snapshot(tab_snapshot, Some(new_width));

        assert_eq!(incremental.line_count(), full.line_count());
        for row in 0..full.line_count() {
            assert_eq!(
                incremental.line_len(row),
                full.line_len(row),
                "line_len mismatch at row {row}"
            );
            assert_eq!(
                incremental.display_line(row),
                full.display_line(row),
                "display_line mismatch at row {row}"
            );
        }
    }

    /// A one-row edit is judged by the bytes that row holds, not by the row.
    ///
    /// A multi-megabyte line is one row, so a row count alone would rewrap the
    /// whole line on the run loop for every keystroke in it.
    #[test]
    fn an_edit_in_a_huge_line_owes_its_rewrap_to_the_pool() {
        let one_row_edit = Patch::new(vec![Edit {
            old: 0..1,
            new: 0..1,
        }]);

        let owed = |content: &str| -> bool {
            let (mut wrap_map, _, multi_buffer) = make_wrap_map(content, Some(20));
            resync(&multi_buffer, &mut wrap_map);

            multi_buffer
                .as_singleton()
                .unwrap()
                .write()
                .unwrap()
                .edit(0..1, "ZZ");
            resync_with(&multi_buffer, &mut wrap_map, &one_row_edit);

            wrap_map.background_pending()
        };

        assert!(
            owed(&"a".repeat(super::WRAP_SYNC_MAX_BYTES + 1)),
            "a line past the byte bound owes its rewrap rather than paying it inline",
        );
        assert!(
            !owed(&"a".repeat(super::WRAP_SYNC_MAX_BYTES / 2)),
            "a line under the bound still rewraps inline",
        );
    }

    /// The rewrap walk leaves the run loop entirely.
    ///
    /// It goes to the blocking pool rather than to a spawned future, because
    /// every spawned future is pumped on the run-loop thread and one width
    /// change queues a single whole-file entry. The outer task carries the
    /// result back, so the work is still owed after the spawn and settled once
    /// the scheduler drains.
    #[test]
    fn a_deferred_rewrap_settles_off_the_run_loop() {
        let scheduler = Arc::new(TestScheduler::new());
        let executor = Executor::new(scheduler.clone());

        // Over the deferral threshold, and long enough that each row wraps.
        let content: String = (0..150)
            .map(|i| format!("line{i} aaaaaaaaaaaa\n"))
            .collect();
        let buffer = TextBuffer::with_text(BufferId::new(0), &content);
        let shared = Arc::new(RwLock::new(buffer));
        let multi_buffer = MultiBuffer::singleton(shared);
        let buffer_snapshot = multi_buffer.snapshot();
        let (_, inlay_snapshot) = InlayMap::new(buffer_snapshot);
        let (_, fold_snapshot) = FoldMap::new(inlay_snapshot);
        let mut tab_map = TabMap::new(std::num::NonZeroU32::new(4).unwrap());
        let (tab_snapshot, _) = tab_map.sync(fold_snapshot, Patch::empty());
        let (mut wrap_map, _) =
            WrapMap::new(tab_snapshot, Some(20), executor, crate::test_notify());

        let blocking_before = scheduler.blocking_calls();

        wrap_map.set_wrap_width(Some(10));
        resync(&multi_buffer, &mut wrap_map);
        assert!(
            wrap_map.background_pending(),
            "the walk is owed rather than done inline",
        );
        assert_eq!(
            scheduler.blocking_calls(),
            blocking_before + 1,
            "and it is owed to the blocking pool, not to a spawned future",
        );

        scheduler.run_until_parked();
        let snapshot = resync(&multi_buffer, &mut wrap_map);

        assert!(
            !wrap_map.background_pending(),
            "and the drained scheduler settles it",
        );
        assert_eq!(
            snapshot.wrap_width,
            Some(10),
            "the width the walk was started with is the one installed",
        );
    }

    /// Turning wrapping off while a rewrap is running does not surface the
    /// width the task was started with.
    ///
    /// A width change on a large file is deferred to the pool. The sync after
    /// wrapping turns off rebuilds the rows inline, and the result the task
    /// carries, wrapped at the width it started with, never lands over that
    /// rebuild.
    #[test]
    fn a_rewrap_landing_after_wrapping_is_turned_off_returns_unwrapped() {
        let scheduler = Arc::new(TestScheduler::new());
        let executor = Executor::new(scheduler.clone());

        // Over the deferral threshold, and long enough that each row wraps.
        let content: String = (0..150)
            .map(|i| format!("line{i} aaaaaaaaaaaa\n"))
            .collect();
        let buffer = TextBuffer::with_text(BufferId::new(0), &content);
        let shared = Arc::new(RwLock::new(buffer));
        let multi_buffer = MultiBuffer::singleton(shared);
        let buffer_snapshot = multi_buffer.snapshot();
        let (_, inlay_snapshot) = InlayMap::new(buffer_snapshot);
        let (_, fold_snapshot) = FoldMap::new(inlay_snapshot);
        let mut tab_map = TabMap::new(std::num::NonZeroU32::new(4).unwrap());
        let (tab_snapshot, _) = tab_map.sync(fold_snapshot, Patch::empty());
        let (mut wrap_map, _) =
            WrapMap::new(tab_snapshot, Some(20), executor, crate::test_notify());

        wrap_map.set_wrap_width(Some(10));
        resync(&multi_buffer, &mut wrap_map);
        assert!(
            wrap_map.background_pending(),
            "the width change was deferred to the background",
        );

        wrap_map.set_wrap_width(None);
        scheduler.run_until_parked();

        // The first sync rebuilds inline, because the wanted width no longer
        // matches the snapshot's and deferral does not apply without one. The
        // rebuild drops the rewrap still on the pool.
        let rebuilt = resync(&multi_buffer, &mut wrap_map);
        assert_eq!(rebuilt.wrap_width, None, "the inline rebuild is unwrapped");

        // Now the widths agree, so nothing forces a rebuild, and no rewrap is
        // left to land over the rebuilt rows.
        let snapshot = resync(&multi_buffer, &mut wrap_map);
        assert_eq!(
            snapshot.wrap_width, None,
            "the finished rewrap does not reinstate a width that was turned off",
        );
        assert_eq!(
            snapshot.line_count(),
            151,
            "and holds one row per buffer line, not the wrapped count",
        );
    }

    /// A fold that takes a long file under the deferral threshold while its
    /// rewrap runs on the pool keeps the folded rows.
    ///
    /// The fold's sync rebuilds inline at the wanted width, since a file that
    /// short does not defer. The rewrap on the pool started from the unfolded
    /// rows, so its landing reports no edit in rows nothing above holds.
    #[test]
    fn a_fold_during_a_deferred_rewrap_keeps_the_folded_rows() {
        let mut rig = FoldRig::new();
        rig.wrap_map.set_wrap_width(Some(10));
        rig.sync(&Patch::empty());
        assert!(
            rig.wrap_map.background_pending(),
            "the width change was deferred to the pool",
        );

        let rebuilt = rig.refold(1..149, true);
        rig.scheduler.run_until_parked();
        let landed = rig.sync(&Patch::empty());
        let fresh = folded_snapshot(&rig.content, (1, 0)..(149, 0), Some(10)).line_count();
        assert_eq!(
            (
                rebuilt.line_count(),
                landed.line_count(),
                rig.wrap_map.background_pending(),
            ),
            (fresh, fresh, false),
        );
    }

    /// A rewrap queued after a fold's inline rebuild reports edits from the
    /// rebuilt rows, and none from the rewrap that the rebuild dropped.
    ///
    /// The dropped rewrap left a queued entry over the unfolded rows, and a
    /// small fold that came while it ran left the provisional edits it
    /// reported. The next deferred rewrap starts from the rebuilt rows, so
    /// neither of those enters its walk or its landing.
    #[test]
    fn a_rewrap_after_a_fold_rebuild_reports_edits_from_the_rebuilt_rows() {
        let mut rig = FoldRig::new();
        rig.wrap_map.set_wrap_width(Some(10));
        rig.sync(&Patch::empty());
        rig.refold(145..148, true);
        rig.refold(1..140, true);

        rig.wrap_map.set_wrap_width(Some(15));
        rig.refold(1..140, false);
        assert!(
            rig.wrap_map.background_pending(),
            "the unfolded width change was deferred to the pool",
        );

        rig.scheduler.run_until_parked();
        let landed = rig.sync(&Patch::empty());
        let fresh = folded_snapshot(&rig.content, (145, 0)..(148, 0), Some(15)).line_count();
        assert_eq!(
            (landed.line_count(), rig.wrap_map.background_pending()),
            (fresh, false),
        );
    }

    /// A width change during a rewrap keeps a fold that waits for the rewrap
    /// to land.
    ///
    /// The rewrap lands at a width that is not the wanted one, so another goes
    /// to the pool. The fold starts from the rows the second one rewraps, and
    /// the rows it leaves settle at the wanted width.
    #[test]
    fn a_width_change_during_a_rewrap_keeps_a_waiting_fold() {
        let mut rig = FoldRig::new();
        rig.wrap_map.set_wrap_width(Some(10));
        rig.sync(&Patch::empty());
        rig.refold(145..148, true);
        rig.wrap_map.set_wrap_width(Some(15));

        rig.scheduler.run_until_parked();
        rig.sync(&Patch::empty());
        rig.scheduler.run_until_parked();
        let settled = rig.sync(&Patch::empty());

        let fresh = folded_snapshot(&rig.content, (145, 0)..(148, 0), Some(15));
        let lines = |snapshot: &super::WrapSnapshot| {
            (0..snapshot.line_count())
                .map(|row| snapshot.display_line(row))
                .collect::<Vec<_>>()
        };

        assert_eq!(
            (lines(&settled), rig.wrap_map.background_pending()),
            (lines(&fresh), false),
        );
    }

    /// A wrap map at width 20 over 150 rows that wrap at a width of 10, with
    /// the fold and tab layers under it and the scheduler that runs its pool.
    ///
    /// `held` is the row count a layer above keeps from the edits each sync
    /// reports, which [`Self::sync`] checks every patch against.
    struct FoldRig {
        scheduler: Arc<TestScheduler>,
        content: String,
        buffer_snapshot: MultiBufferSnapshot,
        inlay_snapshot: Arc<InlaySnapshot>,
        fold_map: FoldMap,
        tab_map: TabMap,
        tab_snapshot: TabSnapshot,
        wrap_map: WrapMap,
        held: u32,
    }

    impl FoldRig {
        fn new() -> Self {
            let scheduler = Arc::new(TestScheduler::new());
            let content: String = (0..150)
                .map(|i| format!("line{i} aaaaaaaaaaaa\n"))
                .collect();
            let buffer = TextBuffer::with_text(BufferId::new(0), &content);
            let buffer_snapshot = MultiBuffer::singleton(Arc::new(RwLock::new(buffer))).snapshot();
            let (_, inlay_snapshot) = InlayMap::new(buffer_snapshot.clone());
            let (fold_map, fold_snapshot) = FoldMap::new(inlay_snapshot.clone());
            let mut tab_map = TabMap::new(std::num::NonZeroU32::new(4).unwrap());
            let (tab_snapshot, _) = tab_map.sync(fold_snapshot, Patch::empty());
            let (wrap_map, first) = WrapMap::new(
                tab_snapshot.clone(),
                Some(20),
                Executor::new(scheduler.clone()),
                crate::test_notify(),
            );
            Self {
                scheduler,
                content,
                buffer_snapshot,
                inlay_snapshot,
                fold_map,
                tab_map,
                tab_snapshot,
                wrap_map,
                held: first.line_count(),
            }
        }

        /// Fold the buffer `rows`, or unfold them, and sync the wrap map to
        /// the folds that result.
        fn refold(&mut self, rows: Range<u32>, fold: bool) -> Arc<super::WrapSnapshot> {
            let range = {
                let rope = self.buffer_snapshot.rope();
                rope.point_to_offset(Point::new(rows.start, 0))
                    ..rope.point_to_offset(Point::new(rows.end, 0))
            };
            if fold {
                let anchors = self.buffer_snapshot.anchor_at(range.start, Bias::Right)
                    ..self.buffer_snapshot.anchor_at(range.end, Bias::Left);
                self.fold_map.fold(
                    vec![anchors],
                    FoldPlaceholder::default(),
                    &self.buffer_snapshot,
                );
            } else {
                self.fold_map.unfold(vec![range], &self.buffer_snapshot);
            }

            let (fold_snapshot, fold_edits) =
                self.fold_map
                    .sync(self.inlay_snapshot.clone(), &Patch::empty(), None);
            let (tab_snapshot, tab_edits) = self.tab_map.sync(fold_snapshot, fold_edits);
            self.tab_snapshot = tab_snapshot;
            self.sync(&tab_edits)
        }

        /// Sync the wrap map to the current folds, and assert the reported
        /// edits map the rows held above onto the new snapshot's rows.
        fn sync(&mut self, tab_edits: &Patch<u32>) -> Arc<super::WrapSnapshot> {
            let (snapshot, edits) = self.wrap_map.sync(self.tab_snapshot.clone(), tab_edits);
            let rows = snapshot.line_count();
            let ranges: Vec<(Range<u32>, Range<u32>)> = edits
                .edits()
                .iter()
                .map(|edit| (edit.old.clone(), edit.new.clone()))
                .collect();
            let inside = ranges
                .iter()
                .all(|(old, new)| old.end <= self.held && new.end <= rows);
            let moved: i64 = ranges
                .iter()
                .map(|(old, new)| new.len() as i64 - old.len() as i64)
                .sum();
            assert_eq!(
                (inside, i64::from(self.held) + moved),
                (true, i64::from(rows)),
                "edits {ranges:?} map {} held rows onto {rows}",
                self.held,
            );
            self.held = rows;
            snapshot
        }
    }

    #[test]
    fn incremental_sync_on_width_increase() {
        assert_incremental_matches_full("abcdefghij\nshort\nxy", 5, 20);
    }

    #[test]
    fn incremental_sync_on_width_decrease() {
        assert_incremental_matches_full("abcdefghij\nshort\nxy", 20, 5);
    }

    #[test]
    fn wrap_respects_max_expansion_column() {
        let mut content = "x".repeat(260);
        content.push('\t');
        content.push_str("abcdef");
        // Tab at col 260 is past MAX_EXPANSION_COLUMN (256), so width = 1.
        // Total expanded length = 260 + 1 + 6 = 267, which fits in 270.
        let snap = make_snapshot(&content, Some(270));
        assert_eq!(snap.line_count(), 1);
    }

    #[test]
    fn wrapped_chunks_preserve_highlights() {
        use crate::display_map::highlights::{
            AnchorResolver, HighlightKey, HighlightLayer, HighlightStyle,
            create_highlight_endpoints,
        };
        use ratatui::style::Color;
        use std::collections::HashMap;
        use stoat_text::Anchor;

        // Wrap "abcdefghij" at width 5 -> three wrap rows, "abcde", "fgh", and
        // "ij", each continuation behind the Wrap Mark and a space. A
        // highlight on bytes 2..8 (Red) styles these chars:
        //   row 0: bytes 2..5 styled (chars c, d, e)
        //   row 1: bytes 5..8 styled (chars f, g, h), after the mark
        let snap = make_snapshot("abcdefghij", Some(5));
        assert_eq!(snap.line_count(), 3);

        let red = HighlightStyle {
            foreground: Some(Color::Red),
            ..Default::default()
        };

        let mut highlights_map = HashMap::new();
        let key = HighlightKey::new(HighlightLayer::SyntaxToken, 0);
        let mk_anchor = |offset: usize| Anchor {
            timestamp: 0,
            offset: offset as u32,
            bias: Bias::Left,
            buffer_id: None,
        };
        highlights_map.insert(
            key,
            Arc::new((red.clone(), vec![mk_anchor(2)..mk_anchor(8)])),
        );
        let highlights = Arc::new(highlights_map);
        let resolve = |a: &Anchor| a.offset as usize;
        let resolve_batch = |a: &[Anchor]| a.iter().map(&resolve).collect::<Vec<usize>>();
        let resolver = AnchorResolver {
            one: &resolve,
            many: &resolve_batch,
        };
        let endpoints = HighlightEndpoints::shared(create_highlight_endpoints(
            &(0..10),
            &highlights,
            None,
            None,
            &resolver,
        ));

        let chunks: Vec<_> = snap.chunks(0..3, endpoints).collect();
        let mut chars_with_style: Vec<(char, Option<Color>)> = Vec::new();
        for chunk in &chunks {
            let color = chunk.highlight_style.as_ref().and_then(|s| s.foreground);
            for ch in chunk.text.chars() {
                chars_with_style.push((ch, color));
            }
        }
        let recovered: String = chars_with_style.iter().map(|(c, _)| c).collect();
        assert_eq!(
            recovered, "abcde\n\u{21b3} fgh\n\u{21b3} ij",
            "wrap reconstruction must match"
        );

        // 'c','d','e' are red (bytes 2,3,4 of source) and 'f','g','h'
        // are red (bytes 5,6,7 of source, on wrap row 1 at cols 2,3,4). The
        // mark and the space after it carry no style inside the span.
        let expected_colors = [
            ('a', None),
            ('b', None),
            ('c', Some(Color::Red)),
            ('d', Some(Color::Red)),
            ('e', Some(Color::Red)),
            ('\n', None),
            ('\u{21b3}', None),
            (' ', None),
            ('f', Some(Color::Red)),
            ('g', Some(Color::Red)),
            ('h', Some(Color::Red)),
            ('\n', None),
            ('\u{21b3}', None),
            (' ', None),
            ('i', None),
            ('j', None),
        ];
        assert_eq!(
            chars_with_style.len(),
            expected_colors.len(),
            "char count mismatch"
        );
        for (idx, (got, expected)) in chars_with_style
            .iter()
            .zip(expected_colors.iter())
            .enumerate()
        {
            assert_eq!(
                got, expected,
                "char {idx}: got {got:?}, expected {expected:?}"
            );
        }
    }

    /// Spans over a few stretches of `snap`'s buffer drawn from `sampler`, each
    /// in a color of its own.
    fn random_endpoints(
        sampler: &mut Sampler,
        snap: &super::WrapSnapshot,
    ) -> Arc<HighlightEndpoints> {
        let rope = snap
            .tab_snapshot
            .fold_snapshot()
            .inlay_snapshot()
            .buffer_snapshot()
            .rope()
            .clone();
        let len = rope.len() as u32;
        let offset = |sampler: &mut Sampler| {
            rope.clip_offset(sampler.below(len + 1) as usize, Bias::Left) as u32
        };
        let anchor = |offset: u32| Anchor {
            timestamp: 0,
            offset,
            bias: Bias::Left,
            buffer_id: None,
        };

        let mut spans = HashMap::new();
        for slot in 0..1 + sampler.below(3) {
            let (a, b) = (offset(sampler), offset(sampler));
            let style = HighlightStyle {
                foreground: Some(Color::Indexed(slot as u8)),
                ..Default::default()
            };
            spans.insert(
                HighlightKey::new(HighlightLayer::SyntaxToken, slot),
                Arc::new((style, vec![anchor(a.min(b))..anchor(a.max(b))])),
            );
        }

        let resolve = |a: &Anchor| a.offset as usize;
        let resolve_batch = |a: &[Anchor]| a.iter().map(resolve).collect::<Vec<usize>>();
        HighlightEndpoints::shared(create_highlight_endpoints(
            &(0..len as usize),
            &Arc::new(spans),
            None,
            None,
            &AnchorResolver {
                one: &resolve,
                many: &resolve_batch,
            },
        ))
    }

    /// Streaming a run of rows yields what streaming each row alone does,
    /// joined by the row breaks, in text and in style, from every start row.
    ///
    /// A stream reads on from one tab row into the next, so a row's chunks come
    /// from wherever the row above left the stream, not from a stream of its
    /// own. Tabs, inlays that split a row, folds, and wraps are where the two
    /// part ways if anything does. A break's own style paints nothing, so the
    /// comparison leaves it out.
    #[test]
    fn a_run_of_rows_streams_what_each_row_streams_alone() {
        for seed in 0..256 {
            let (mut sampler, snap) = sampler::random_wrap_stack(seed);
            let endpoints = random_endpoints(&mut sampler, &snap);
            let styled = |rows: Range<u32>| -> Vec<(char, Option<Color>)> {
                snap.chunks(rows, endpoints.clone())
                    .flat_map(|chunk| {
                        let color = chunk.highlight_style.as_ref().and_then(|s| s.foreground);
                        chunk
                            .text
                            .chars()
                            .map(|ch| (ch, color.filter(|_| ch != '\n')))
                            .collect::<Vec<_>>()
                    })
                    .collect()
            };

            let rows = snap.line_count();
            let alone: Vec<Vec<(char, Option<Color>)>> =
                (0..rows).map(|row| styled(row..row + 1)).collect();
            for start in 0..rows {
                assert_eq!(
                    styled(start..rows),
                    alone[start as usize..].join(&('\n', None)),
                    "seed {seed}, rows {start}..{rows}",
                );
            }
        }
    }

    /// Clipping has to settle on a position it leaves alone, keep the two
    /// biases in the order they name, and land inside the row it answers with,
    /// past the synthetic indent a continuation row carries and no further than
    /// the row's own length. A settled point is a wrap-space image of a tab
    /// position, so converting it down and back has to return it.
    ///
    /// The row is deliberately not asserted to be preserved. A fold placeholder
    /// straddling a wrap break clips to the whole placeholder, which can move
    /// the result onto the row the placeholder ends on.
    #[test]
    fn clipping_a_wrap_point_settles_and_converts_back() {
        for seed in 0..256 {
            let (_, snap) = sampler::random_wrap_stack(seed);

            for row in 0..snap.line_count() {
                for column in 0..=snap.line_len(row) + 1 {
                    let point = WrapPoint::new(row, column);
                    let left = snap.clip_point(point, Bias::Left);
                    let right = snap.clip_point(point, Bias::Right);

                    assert!(
                        left <= right,
                        "seed {seed}: {point:?} clips to {left:?} left of {right:?} right",
                    );
                    for (clipped, bias) in [(left, Bias::Left), (right, Bias::Right)] {
                        assert_eq!(
                            snap.clip_point(clipped, bias),
                            clipped,
                            "seed {seed}: {point:?} clipped {bias:?} to {clipped:?}, which moves \
                             again",
                        );

                        let len = snap.line_len(clipped.row());
                        let indent = snap.soft_wrap_indent(clipped.row()).min(len);
                        assert!(
                            (indent..=len).contains(&clipped.column()),
                            "seed {seed}: {clipped:?} sits outside {indent}..={len}",
                        );

                        assert_eq!(
                            snap.to_wrap_point(snap.to_tab_point(clipped)),
                            clipped,
                            "seed {seed}: {clipped:?} does not survive the tab round trip",
                        );
                    }
                }
            }
        }
    }
}
