use crate::{
    buffer::{BufferId, SharedBuffer, TextBufferSnapshot},
    diff_map::DiffMap,
    display_map::BlockPlacement,
};
use std::{
    collections::BTreeMap,
    ops::Range,
    sync::{
        Arc, OnceLock,
        atomic::{self, AtomicU64},
    },
};
use stoat_text::{
    Anchor, Bias, Point, Rope,
    patch::{Edit, Patch},
};

/// The epoch the next [`ShownSet`] takes.
///
/// One counter serves every surface, so a set made after a clear never repeats
/// the epoch of a table a display map still holds. A repeat would let
/// [`MultiBuffer::layer_snapshot`] reuse that table for different ranges.
static NEXT_SHOWN_EPOCH: AtomicU64 = AtomicU64::new(0);

/// One text buffer behind the display pipeline's buffer-facing surface.
///
/// Sits between a [`DisplayMap`](crate::display_map::DisplayMap) and the
/// [`TextBuffer`](crate::buffer::TextBuffer) it shows, handing out immutable
/// [`MultiBufferSnapshot`] values the fold, wrap, and block layers read.
/// Holding the buffer behind a snapshot is what lets those layers work from a
/// consistent view while an edit lands on the live buffer.
///
/// The surface can show chosen ranges of the buffer in place of the whole of
/// it, which is how a filter shows only the records that match. The display
/// layers then read the shown rows, in the order they were listed, while every
/// other reader keeps the whole buffer.
///
/// See also:
/// - [`Self::set_shown_ranges`] to choose the ranges.
/// - [`Self::layer_snapshot`] for the snapshot the display layers read.
pub struct MultiBuffer {
    buffer: SharedBuffer,
    shown: Option<ShownSet>,
}

impl MultiBuffer {
    /// A surface over the whole of `buffer`.
    ///
    /// The name records that this surface could once hold several excerpts of
    /// several files. Nothing ever asked it to, so it holds one whole buffer.
    pub fn singleton(buffer: SharedBuffer) -> Self {
        Self {
            buffer,
            shown: None,
        }
    }

    pub fn buffer_version(&self) -> u64 {
        let buffer = self.buffer.read().expect("buffer lock poisoned");
        buffer.version()
    }

    /// Version of the buffer's diff map, or 0 when it has none.
    ///
    /// The display-map snapshot cache reads this to catch diff-map mutations,
    /// which do not bump the buffer's edit version.
    pub fn diff_version(&self) -> usize {
        let buffer = self.buffer.read().expect("buffer lock poisoned");
        buffer.diff_map.as_ref().map(|d| d.version()).unwrap_or(0)
    }

    /// The whole buffer, whatever ranges are shown.
    pub fn snapshot(&self) -> MultiBufferSnapshot {
        let buffer = self.buffer.read().expect("buffer lock poisoned");
        MultiBufferSnapshot {
            buffer_snapshot: buffer.snapshot.clone(),
            text_cache: OnceLock::new(),
            diff_map: buffer.diff_map.clone(),
            shown: None,
        }
    }

    /// The snapshot the display layers read, which holds only the shown rows,
    /// joined in list order.
    ///
    /// It is [`Self::snapshot`] when no range is set, and when every range set
    /// has lost its rows to edits.
    ///
    /// `prior` is the layer snapshot the caller last synced from. Its rows are
    /// reused while the ranges and the text stand still. Otherwise its text
    /// becomes the old side of the whole replacement that
    /// [`MultiBufferSnapshot::edits_since`] answers.
    pub fn layer_snapshot(&self, prior: Option<&MultiBufferSnapshot>) -> MultiBufferSnapshot {
        let whole = self.snapshot();
        let Some(set) = &self.shown else {
            return whole;
        };

        let shown = match prior {
            Some(prior) if prior.shown_table_id() == Some((set.epoch, whole.version())) => {
                prior.shown.clone()
            },
            _ => build_table(set, &whole.buffer_snapshot, prior),
        };
        MultiBufferSnapshot { shown, ..whole }
    }

    /// Show the display layers only `ranges` of the buffer, in list order.
    ///
    /// Each range shows every row it touches, whole. It is anchored so that text
    /// typed at either edge of it, or a line opened above or below it, stays
    /// inside it.
    ///
    /// A range with no bytes shows nothing. One that shares a row with a range
    /// listed before it is dropped with its label, since two records on one
    /// line cannot both own it.
    ///
    /// `tail_label` is the text of the hidden-run row drawn under the last
    /// range.
    pub fn set_shown_ranges(&mut self, ranges: Vec<ShownRange>, tail_label: Option<Arc<str>>) {
        let whole = self.snapshot();
        let rope = whole.rope();
        let len = rope.len();
        let max_row = rope.max_point().row;

        let ranges = ranges
            .into_iter()
            .filter_map(|ShownRange { range, label_above }| {
                let end = range.end.min(len);
                if range.start >= end {
                    return None;
                }

                let first_row = rope.offset_to_point(range.start).row;
                let last_row = rope.offset_to_point(end - 1).row;
                let start =
                    whole.anchor_at(rope.point_to_offset(Point::new(first_row, 0)), Bias::Left);

                // Past the last row's newline rather than before it, so a range
                // whose last row is empty still ends on that row, and one whose
                // rows were all deleted resolves to no row. The last row of the
                // text has no newline to sit past.
                let end = if last_row < max_row {
                    let next_row = rope.point_to_offset(Point::new(last_row + 1, 0));
                    whole.anchor_at(next_row, Bias::Left)
                } else {
                    whole.anchor_at(len, Bias::Right)
                };
                Some((start..end, label_above))
            })
            .collect();

        self.shown = Some(ShownSet {
            ranges,
            tail_label,
            epoch: NEXT_SHOWN_EPOCH.fetch_add(1, atomic::Ordering::Relaxed),
        });
    }

    /// Show the display layers the whole buffer again.
    pub fn clear_shown_ranges(&mut self) {
        self.shown = None;
    }

    /// Whether ranges are set, counting a set whose rows were all deleted.
    pub fn shows_ranges(&self) -> bool {
        self.shown.is_some()
    }

    pub fn as_singleton(&self) -> Option<&SharedBuffer> {
        Some(&self.buffer)
    }
}

/// Ends the lead of a hidden-run label, the part a paint draws apart from the
/// words after it.
///
/// The char itself never draws. A label with neither it nor a
/// [`LIVE_LEAD_END`] has no lead.
pub const LEAD_END: char = '\u{1f}';

/// Ends the lead of a hidden-run label whose rows are still arriving, as
/// [`LEAD_END`] ends any other lead.
pub const LIVE_LEAD_END: char = '\u{1e}';

/// A part of the buffer for a [`MultiBuffer`] to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShownRange {
    /// Real byte offsets, end exclusive.
    ///
    /// Every row the range touches is shown whole, so a range ending at column
    /// 0 of a row ends on the row before.
    pub range: Range<usize>,
    /// The text of the hidden-run row drawn above the range, which opens with a
    /// lead when it holds a [`LEAD_END`] or a [`LIVE_LEAD_END`].
    pub label_above: Option<Arc<str>>,
}

/// An immutable view of a buffer's text, taken at one edit version.
///
/// The fold, wrap, and block layers each read one of these rather than the
/// live buffer, so a pass over the pipeline sees one consistent text even
/// while an edit lands underneath it.
///
/// A layer snapshot of a surface showing ranges reads as the shown rows joined,
/// and every offset, point, and row it takes or answers is a position in that
/// joined text. Anchors stay real, so one made here resolves in the whole
/// buffer. An anchor on a hidden row resolves to the start of the next shown
/// range in real order, or to the end of the previous one when none follows.
#[derive(Clone)]
pub struct MultiBufferSnapshot {
    buffer_snapshot: TextBufferSnapshot,
    text_cache: OnceLock<String>,
    pub diff_map: Option<DiffMap>,
    shown: Option<Arc<ShownTable>>,
}

impl MultiBufferSnapshot {
    pub fn empty() -> Self {
        Self {
            buffer_snapshot: TextBufferSnapshot::empty(),
            text_cache: OnceLock::new(),
            diff_map: None,
            shown: None,
        }
    }

    pub fn rope(&self) -> &Rope {
        match &self.shown {
            Some(table) => &table.rope,
            None => &self.buffer_snapshot.visible_text,
        }
    }

    pub fn line_count(&self) -> u32 {
        self.rope().max_point().row + 1
    }

    pub fn text(&self) -> &str {
        self.text_cache.get_or_init(|| self.rope().to_string())
    }

    pub fn lines(&self) -> impl Iterator<Item = &str> {
        self.text().split('\n')
    }

    pub fn line_at_row(&self, row: u32) -> String {
        self.rope().line_at_row(row)
    }

    pub fn anchor_at(&self, offset: usize, bias: Bias) -> Anchor {
        let real = match &self.shown {
            Some(table) => table.real_offset(offset),
            None => offset,
        };
        self.buffer_snapshot.anchor_at(real, bias)
    }

    pub fn resolve_anchor(&self, anchor: &Anchor) -> usize {
        let real = self.buffer_snapshot.resolve_anchor(anchor);
        match &self.shown {
            Some(table) => table.nearest_layer_offset(real),
            None => real,
        }
    }

    pub fn point_for_anchor(&self, anchor: &Anchor) -> Point {
        self.rope().offset_to_point(self.resolve_anchor(anchor))
    }

    pub fn resolve_anchors_batch(&self, anchors: &[Anchor]) -> Vec<usize> {
        let mut offsets = self.buffer_snapshot.resolve_anchors_batch(anchors);
        if let Some(table) = &self.shown {
            for offset in &mut offsets {
                *offset = table.nearest_layer_offset(*offset);
            }
        }
        offsets
    }

    /// Anchors for every offset, in one walk rather than a root descent apiece.
    ///
    /// The counterpart to [`Self::resolve_anchors_batch`], for a caller holding
    /// offsets it needs to hand on as anchors.
    pub fn anchors_at_batch(&self, offsets: &[usize], bias: Bias) -> Vec<Anchor> {
        let Some(table) = &self.shown else {
            return self.buffer_snapshot.anchors_at_batch(offsets, bias);
        };
        let real: Vec<usize> = offsets
            .iter()
            .map(|&offset| table.real_offset(offset))
            .collect();
        self.buffer_snapshot.anchors_at_batch(&real, bias)
    }

    pub fn points_for_anchors_batch(&self, anchors: &[Anchor]) -> Vec<Point> {
        self.rope()
            .offsets_to_points_batch(&self.resolve_anchors_batch(anchors))
    }

    pub fn is_anchor_valid(&self, anchor: &Anchor) -> bool {
        self.buffer_snapshot.is_anchor_valid(anchor)
    }

    /// Order two anchors by where they stand in this snapshot's text.
    ///
    /// With shown ranges that is the layer order, where a range listed first
    /// stands first wherever it sits in the file. Anchors standing at one
    /// layer position, as hidden ones moved onto one range's edge do, keep
    /// their real order.
    pub fn cmp_anchors(&self, a: &Anchor, b: &Anchor) -> std::cmp::Ordering {
        if self.shown.is_none() {
            return self.buffer_snapshot.cmp_anchors(a, b);
        }
        self.resolve_anchor(a)
            .cmp(&self.resolve_anchor(b))
            .then_with(|| self.buffer_snapshot.cmp_anchors(a, b))
    }

    /// The edits since `since_version`, in this snapshot's offsets.
    ///
    /// A layer snapshot with shown ranges answers one whole replacement of the
    /// prior snapshot's text, the one handed to
    /// [`MultiBuffer::layer_snapshot`], and nothing for its own version. So a
    /// change of ranges with no buffer edit moves no patch.
    pub fn edits_since(&self, since_version: u64) -> Patch<usize> {
        let Some(table) = &self.shown else {
            return self.buffer_snapshot.edits_since(since_version);
        };
        if since_version >= self.version() {
            return Patch::empty();
        }
        Patch::new(vec![Edit {
            old: 0..table.prior_len,
            new: 0..table.rope.len(),
        }])
    }

    pub fn version(&self) -> u64 {
        self.buffer_snapshot.version
    }

    /// The undo step that the text stands at.
    ///
    /// The number comes back when an undo or a redo returns to the step, while
    /// [`Self::version`] only grows. The text of a step still changes until its
    /// undo group is sealed.
    pub fn revision(&self) -> usize {
        self.buffer_snapshot.revision
    }

    /// The buffer an [`Anchor`] must name to resolve here, since resolving a
    /// foreign one answers with an offset rather than an error.
    pub fn buffer_id(&self) -> BufferId {
        self.buffer_snapshot.buffer_id
    }

    /// Whether this snapshot shows chosen ranges rather than the whole buffer.
    pub fn shows_ranges(&self) -> bool {
        self.shown.is_some()
    }

    /// Whether `anchor` stands on a shown row.
    ///
    /// Every anchor does in a snapshot of the whole buffer.
    pub fn shows_anchor(&self, anchor: &Anchor) -> bool {
        let Some(table) = &self.shown else {
            return true;
        };
        table
            .layer_offset(self.buffer_snapshot.resolve_anchor(anchor))
            .is_some()
    }

    /// Whether both ends of `range` stand in one shown range.
    ///
    /// A span with an end on a hidden row, or one reaching from one shown range
    /// into another, has no single place in the joined text. Every span does
    /// in a snapshot of the whole buffer.
    pub fn shows_span(&self, range: &Range<Anchor>) -> bool {
        let Some(table) = &self.shown else {
            return true;
        };
        let start = table.slot_at(self.buffer_snapshot.resolve_anchor(&range.start));
        start.is_some() && start == table.slot_at(self.buffer_snapshot.resolve_anchor(&range.end))
    }

    /// The hidden-run labels this snapshot carries, placed on its rows.
    ///
    /// Each range's label stands above its first row, in list order, and the
    /// tail label stands below the last shown row. A snapshot of the whole
    /// buffer carries none.
    pub fn shown_labels(&self) -> Vec<(BlockPlacement, Arc<str>)> {
        let Some(table) = &self.shown else {
            return Vec::new();
        };

        let above = table.slots.iter().filter_map(|slot| {
            let label = slot.label_above.clone()?;
            Some((BlockPlacement::Above(slot.layer_row), label))
        });
        let below = table
            .tail_label
            .clone()
            .map(|label| (BlockPlacement::Below(table.rope.max_point().row), label));
        above.chain(below).collect()
    }

    /// Which rows this snapshot shows, as the epoch of its ranges and its
    /// buffer version, or `None` for the whole buffer.
    ///
    /// Two layer snapshots with one id hold the same text. A display map that
    /// sees the id move knows its layers' text was replaced, even when no edit
    /// moved the version.
    pub(crate) fn shown_table_id(&self) -> Option<(u64, u64)> {
        self.shown
            .as_ref()
            .map(|table| (table.epoch, table.version))
    }

    /// This snapshot's buffer, whole, at the same version.
    ///
    /// For a reader beside the display layers that answers in real positions,
    /// so it reads the very text the layers were built from.
    pub(crate) fn whole(&self) -> MultiBufferSnapshot {
        MultiBufferSnapshot {
            buffer_snapshot: self.buffer_snapshot.clone(),
            text_cache: OnceLock::new(),
            diff_map: self.diff_map.clone(),
            shown: None,
        }
    }

    /// The row of this snapshot's text that shows real row `real_row`, or
    /// `None` for a hidden row.
    pub(crate) fn layer_row(&self, real_row: u32) -> Option<u32> {
        match &self.shown {
            Some(table) => table.layer_row(real_row),
            None => Some(real_row),
        }
    }

    /// The list index of the shown range holding real offset `real`, or `None`
    /// for an offset on a hidden row.
    ///
    /// A range holds the cell past its last row, the newline ending that row or
    /// the end of the text. With no ranges shown the whole buffer is range 0.
    pub(crate) fn shown_slot(&self, real: usize) -> Option<usize> {
        match &self.shown {
            Some(table) => table.slot_at(real),
            None => (real <= self.rope().len()).then_some(0),
        }
    }

    /// The real bytes of the shown range at list index `slot`, through the
    /// newline ending its last row when one does.
    pub(crate) fn shown_slot_range(&self, slot: usize) -> Range<usize> {
        match &self.shown {
            Some(table) => {
                let real = &table.slots[slot].real;
                real.start..(real.end + 1).min(self.buffer_snapshot.visible_text.len())
            },
            None => 0..self.rope().len(),
        }
    }

    /// How many ranges show, the whole buffer counting as one when no ranges
    /// show.
    pub(crate) fn shown_slot_count(&self) -> usize {
        self.shown.as_ref().map_or(1, |table| table.slots.len())
    }

    /// The row of this snapshot's text that stands for real row `real_row`.
    ///
    /// A hidden row stands at the first row of the next shown range in real
    /// order, or at the last row of the previous one when none follows, the
    /// rows a hidden anchor resolves onto.
    pub(crate) fn nearest_layer_row(&self, real_row: u32) -> u32 {
        match &self.shown {
            Some(table) => table.nearest_layer_row(real_row),
            None => real_row,
        }
    }

    /// The real row that row `layer_row` of this snapshot's text shows.
    ///
    /// Columns need no mapping, since every shown range is whole rows.
    pub(crate) fn real_row(&self, layer_row: u32) -> u32 {
        match &self.shown {
            Some(table) => table.real_row(layer_row),
            None => layer_row,
        }
    }

    /// The real bytes between offsets `start` and `end` of this snapshot's
    /// text, one range per shown range they reach, in this snapshot's order.
    ///
    /// `None` stands for the end of this snapshot's text. A `start` there
    /// covers nothing. An `end` there, or one past a shown range, runs through
    /// the newline ending that range's last row, as a span of whole rows does.
    /// With no ranges shown this is the one range between the two offsets.
    pub(crate) fn real_byte_ranges(
        &self,
        start: Option<usize>,
        end: Option<usize>,
    ) -> Vec<Range<usize>> {
        let Some(table) = &self.shown else {
            let len = self.rope().len();
            let span = start.unwrap_or(len)..end.unwrap_or(len);
            return vec![span];
        };
        let Some(start) = start else {
            return Vec::new();
        };
        table.real_byte_ranges(start, end, self.buffer_snapshot.visible_text.len())
    }

    /// The real bytes behind bytes `layer` of this snapshot's text, one segment
    /// per shown range they reach.
    ///
    /// Each segment pairs its real bytes with the offset of this snapshot's
    /// text where they start, and the segments come in this snapshot's order.
    /// A segment holds only its range's own text, so the newline joining two
    /// shown ranges falls in none. With no ranges shown the one segment is
    /// `layer` itself.
    pub(crate) fn shown_segments(&self, layer: Range<usize>) -> Vec<(Range<usize>, usize)> {
        match &self.shown {
            Some(table) => table.segments(layer),
            None => {
                let start = layer.start;
                vec![(layer, start)]
            },
        }
    }
}

/// The ranges a [`MultiBuffer`] shows, anchored so edits carry them along.
struct ShownSet {
    /// Each runs from the start of its first row to past its last row's
    /// newline, in list order. [`shown_rows`] reads them back.
    ranges: Vec<(Range<Anchor>, Option<Arc<str>>)>,
    tail_label: Option<Arc<str>>,
    epoch: u64,
}

/// The shown ranges resolved at one buffer version, and the text they join
/// into.
///
/// A filter shows hundreds of ranges. At that size a `Vec` of slots holding
/// their layer positions as prefix sums answers a binary search as fast as a
/// tree would, and costs none of a tree's upkeep.
struct ShownTable {
    /// In list order, which is the order the layer text holds them in.
    slots: Vec<Slot>,
    /// Indices into `slots`, in real order.
    by_real: Vec<usize>,
    /// The slots' rows joined by one `\n` per boundary, which stands for the
    /// real newline ending the slot before it.
    rope: Rope,
    tail_label: Option<Arc<str>>,
    epoch: u64,
    version: u64,
    /// The length of the layer text this table replaced, the old side of the
    /// whole replacement [`MultiBufferSnapshot::edits_since`] answers.
    prior_len: usize,
}

impl ShownTable {
    /// The index of the slot showing `real`, its last row's newline included.
    fn slot_at(&self, real: usize) -> Option<usize> {
        let after = self
            .by_real
            .partition_point(|&ix| self.slots[ix].real.start <= real);
        let ix = self.by_real[after.checked_sub(1)?];
        (real <= self.slots[ix].real.end).then_some(ix)
    }

    fn layer_offset(&self, real: usize) -> Option<usize> {
        let slot = &self.slots[self.slot_at(real)?];
        Some(slot.layer_start + (real - slot.real.start))
    }

    /// Where `real` stands in the layer text.
    ///
    /// A hidden offset stands at the start of the next slot in real order, or
    /// at the end of the previous one when none follows.
    fn nearest_layer_offset(&self, real: usize) -> usize {
        if let Some(layer) = self.layer_offset(real) {
            return layer;
        }

        let after = self
            .by_real
            .partition_point(|&ix| self.slots[ix].real.start <= real);
        match self.by_real.get(after) {
            Some(&next) => self.slots[next].layer_start,
            None => {
                let previous = &self.slots[self.by_real[after - 1]];
                previous.layer_start + previous.real.len()
            },
        }
    }

    /// The real offset that `layer` stands for.
    ///
    /// The newline joining two slots stands for the real newline ending the
    /// first. An offset past the layer text stands for the end of the last
    /// slot.
    fn real_offset(&self, layer: usize) -> usize {
        let slot = &self.slots[self.slots.partition_point(|slot| slot.layer_start <= layer) - 1];
        slot.real.start + (layer - slot.layer_start).min(slot.real.len())
    }

    /// The index of the slot showing real row `real_row`.
    fn slot_at_row(&self, real_row: u32) -> Option<usize> {
        let after = self
            .by_real
            .partition_point(|&ix| self.slots[ix].real_rows.start <= real_row);
        let ix = self.by_real[after.checked_sub(1)?];
        self.slots[ix].real_rows.contains(&real_row).then_some(ix)
    }

    fn layer_row(&self, real_row: u32) -> Option<u32> {
        let slot = &self.slots[self.slot_at_row(real_row)?];
        Some(slot.layer_row + (real_row - slot.real_rows.start))
    }

    /// The row [`Self::nearest_layer_offset`] places a hidden row's offsets on.
    fn nearest_layer_row(&self, real_row: u32) -> u32 {
        if let Some(row) = self.layer_row(real_row) {
            return row;
        }

        let after = self
            .by_real
            .partition_point(|&ix| self.slots[ix].real_rows.start <= real_row);
        match self.by_real.get(after) {
            Some(&next) => self.slots[next].layer_row,
            None => {
                let previous = &self.slots[self.by_real[after - 1]];
                previous.layer_row + (previous.real_rows.end - 1 - previous.real_rows.start)
            },
        }
    }

    /// The real row that `layer_row` shows.
    ///
    /// A row past the layer text stands for the last row of the last slot.
    fn real_row(&self, layer_row: u32) -> u32 {
        let slot = &self.slots[self
            .slots
            .partition_point(|slot| slot.layer_row <= layer_row)
            - 1];
        (slot.real_rows.start + (layer_row - slot.layer_row)).min(slot.real_rows.end - 1)
    }

    /// The real bytes from layer offset `start` to `end`, one range per slot
    /// they reach, in layer order.
    ///
    /// A slot the bytes run past ends after its real newline, which the
    /// newline joining it to the next slot stands for. `real_len` bounds the
    /// slot holding the last row of the text, which has no newline.
    fn real_byte_ranges(
        &self,
        start: usize,
        end: Option<usize>,
        real_len: usize,
    ) -> Vec<Range<usize>> {
        let first = self
            .slots
            .partition_point(|slot| slot.layer_start <= start)
            .saturating_sub(1);

        let mut ranges = Vec::new();
        for slot in &self.slots[first..] {
            if end.is_some_and(|end| end <= slot.layer_start) {
                break;
            }

            let through = (slot.real.end + 1).min(real_len);
            let range_start = slot.real.start + start.saturating_sub(slot.layer_start);
            let range_end = end.map_or(through, |end| {
                (slot.real.start + (end - slot.layer_start)).min(through)
            });
            if range_start < range_end {
                ranges.push(range_start..range_end);
            }
        }
        ranges
    }

    /// The real bytes behind layer bytes `layer`, one segment per slot they
    /// reach, each with the layer offset where it starts.
    fn segments(&self, layer: Range<usize>) -> Vec<(Range<usize>, usize)> {
        let first = self
            .slots
            .partition_point(|slot| slot.layer_start <= layer.start)
            .saturating_sub(1);

        let mut segments = Vec::new();
        for slot in &self.slots[first..] {
            if layer.end <= slot.layer_start {
                break;
            }

            let start = layer.start.max(slot.layer_start);
            let end = layer.end.min(slot.layer_start + slot.real.len());
            if start < end {
                let real_start = slot.real.start + (start - slot.layer_start);
                segments.push((real_start..real_start + (end - start), start));
            }
        }
        segments
    }
}

/// One shown range, widened to whole rows.
struct Slot {
    /// From the start of the first row to the end of the last row, that row's
    /// newline excluded.
    real: Range<usize>,
    /// The rows of `real`.
    real_rows: Range<u32>,
    layer_start: usize,
    layer_row: u32,
    label_above: Option<Arc<str>>,
}

/// Resolve `set` against `whole` into the rows it shows, or `None` when no
/// range still covers a row.
fn build_table(
    set: &ShownSet,
    whole: &TextBufferSnapshot,
    prior: Option<&MultiBufferSnapshot>,
) -> Option<Arc<ShownTable>> {
    let text = &whole.visible_text;
    let ends = {
        let anchors: Vec<Anchor> = set
            .ranges
            .iter()
            .flat_map(|(range, _)| [range.start, range.end])
            .collect();
        text.offsets_to_points_batch(&whole.resolve_anchors_batch(&anchors))
    };

    // The rows of every range kept so far, keyed by first row, so a range
    // sharing a row with one listed before it is found by one lookup.
    let mut claimed: BTreeMap<u32, u32> = BTreeMap::new();
    let mut rope = Rope::new();
    let mut slots = Vec::new();
    for ((range, label_above), [start, end]) in set.ranges.iter().zip(ends.as_chunks::<2>().0) {
        let Some((first_row, last_row)) = shown_rows(*start, *end, range.end.bias) else {
            continue;
        };
        let overlaps = claimed
            .range(..=last_row)
            .next_back()
            .is_some_and(|(_, &claimed_last)| claimed_last >= first_row);
        if overlaps {
            continue;
        }
        claimed.insert(first_row, last_row);

        if !slots.is_empty() {
            rope.push("\n");
        }
        let real = text.row_byte_range(first_row).start..text.row_byte_range(last_row).end;
        slots.push(Slot {
            real: real.clone(),
            real_rows: first_row..last_row + 1,
            layer_start: rope.len(),
            layer_row: rope.max_point().row,
            label_above: label_above.clone(),
        });
        rope.append(text.slice(real));
    }
    if slots.is_empty() {
        return None;
    }

    let mut by_real: Vec<usize> = (0..slots.len()).collect();
    by_real.sort_unstable_by_key(|&ix| slots[ix].real.start);
    let prior_len = prior.map_or(rope.len(), |prior| prior.rope().len());

    Some(Arc::new(ShownTable {
        slots,
        by_real,
        rope,
        tail_label: set.tail_label.clone(),
        epoch: set.epoch,
        version: whole.version,
        prior_len,
    }))
}

/// The first and last rows a resolved range shows, or `None` once edits
/// deleted all of them.
///
/// An end anchored past its last row's newline lands at column 0 of the next
/// row, so the row before it is the last. An end that lost that newline to a
/// join, or one anchored at the end of the text, sits on its last row.
fn shown_rows(start: Point, end: Point, end_bias: Bias) -> Option<(u32, u32)> {
    let last_row = match end_bias {
        Bias::Left if end.column == 0 => end.row.checked_sub(1)?,
        _ => end.row,
    };
    (start.row <= last_row).then_some((start.row, last_row))
}

#[cfg(test)]
mod tests {
    use super::{MultiBuffer, MultiBufferSnapshot, ShownRange};
    use crate::{
        buffer::{BufferId, TextBuffer},
        display_map::BlockPlacement,
    };
    use std::{
        ops::Range,
        sync::{Arc, RwLock},
    };
    use stoat_text::{
        Point,
        patch::{Edit, Patch},
    };

    /// Rows 0 to 6, at offsets 0, 5, 9, 13, 19, 24, and 29, and 32 bytes long.
    const SEVEN: &str = "zero\none\ntwo\nthree\nfour\nfive\nsix";

    fn create_test_buffer(content: &str) -> Arc<RwLock<TextBuffer>> {
        let buffer = TextBuffer::with_text(BufferId::new(0), content);
        Arc::new(RwLock::new(buffer))
    }

    /// A surface over [`SEVEN`] showing each run of rows, end exclusive, in
    /// order.
    fn showing(runs: &[(u32, u32)]) -> MultiBuffer {
        let mut multi = MultiBuffer::singleton(create_test_buffer(SEVEN));
        let ranges = runs
            .iter()
            .map(|&(start, end)| row_span(&multi, start..end, None))
            .collect();
        multi.set_shown_ranges(ranges, None);
        multi
    }

    /// The bytes of `rows`, the newline ending the last of them included.
    fn row_span(multi: &MultiBuffer, rows: Range<u32>, label: Option<&str>) -> ShownRange {
        let snapshot = multi.snapshot();
        let offset = |row| snapshot.rope().point_to_offset(Point::new(row, 0));
        ShownRange {
            range: offset(rows.start)..offset(rows.end),
            label_above: label.map(Arc::from),
        }
    }

    fn at(snapshot: &MultiBufferSnapshot, offset: usize) -> stoat_text::Anchor {
        snapshot.anchor_at(offset, stoat_text::Bias::Right)
    }

    fn edit(multi: &MultiBuffer, range: Range<usize>, text: &str) {
        let buffer = multi.as_singleton().expect("a singleton holds its buffer");
        buffer.write().expect("buffer lock").edit(range, text);
    }

    #[test]
    fn singleton_creation() {
        let buffer = create_test_buffer("hello\nworld");
        let multi = MultiBuffer::singleton(buffer);
        assert!(multi.as_singleton().is_some());
    }

    #[test]
    fn snapshot_line_count() {
        let buffer = create_test_buffer("line1\nline2\nline3");
        let multi = MultiBuffer::singleton(buffer);
        let snapshot = multi.snapshot();
        assert_eq!(snapshot.line_count(), 3);
    }

    #[test]
    fn snapshot_text() {
        let buffer = create_test_buffer("hello\nworld");
        let multi = MultiBuffer::singleton(buffer);
        let snapshot = multi.snapshot();
        assert_eq!(snapshot.text(), "hello\nworld");
    }

    #[test]
    fn snapshot_lines() {
        let buffer = create_test_buffer("a\nb\nc");
        let multi = MultiBuffer::singleton(buffer);
        let snapshot = multi.snapshot();
        let lines: Vec<_> = snapshot.lines().collect();
        assert_eq!(lines, vec!["a", "b", "c"]);
    }

    #[test]
    fn an_undo_and_a_redo_bring_the_revision_of_their_text_back() {
        let buffer = create_test_buffer("a");
        let multi = MultiBuffer::singleton(buffer.clone());
        let steps: [fn(&mut TextBuffer); 6] = [
            |buffer| buffer.edit(1..1, "b"),
            |buffer| buffer.edit(2..2, "c"),
            |buffer| drop(buffer.undo()),
            |buffer| drop(buffer.undo()),
            |buffer| drop(buffer.redo()),
            |buffer| buffer.edit(2..2, "d"),
        ];

        let texts = steps.map(|step| {
            step(&mut buffer.write().expect("buffer lock"));
            let snapshot = multi.snapshot();
            (snapshot.text().to_owned(), snapshot.revision())
        });
        assert_eq!(
            texts,
            [
                ("ab", 2),
                ("abc", 3),
                ("ab", 2),
                ("a", 1),
                ("ab", 2),
                ("abd", 4)
            ]
            .map(|(text, revision)| (text.to_owned(), revision)),
        );
    }

    #[test]
    fn anchor_valid_within_bounds() {
        let buffer = create_test_buffer("0123456789");
        let multi = MultiBuffer::singleton(buffer);
        let snapshot = multi.snapshot();
        let anchor = snapshot.anchor_at(5, stoat_text::Bias::Right);
        assert!(snapshot.is_anchor_valid(&anchor));
    }

    #[test]
    fn anchor_max_is_valid() {
        let buffer = create_test_buffer("hello");
        let multi = MultiBuffer::singleton(buffer);
        let snapshot = multi.snapshot();
        let anchor = snapshot.anchor_at(5, stoat_text::Bias::Left);
        assert!(snapshot.is_anchor_valid(&anchor));
    }

    #[test]
    fn stale_anchor_invalid_after_edit() {
        let buffer = create_test_buffer("hello");
        let multi = MultiBuffer::singleton(buffer);
        let snap1 = multi.snapshot();
        let anchor = snap1.anchor_at(2, stoat_text::Bias::Right);

        multi
            .as_singleton()
            .unwrap()
            .write()
            .unwrap()
            .edit(0..0, "XX");

        let snap2 = multi.snapshot();
        assert!(snap2.is_anchor_valid(&anchor));
    }

    #[test]
    fn fresh_anchor_valid() {
        let buffer = create_test_buffer("hello");
        let multi = MultiBuffer::singleton(buffer);
        let snapshot = multi.snapshot();
        let anchor = snapshot.anchor_at(3, stoat_text::Bias::Right);
        assert!(snapshot.is_anchor_valid(&anchor));
    }

    #[test]
    fn anchor_min_max_always_valid() {
        let buffer = create_test_buffer("hello");
        let multi = MultiBuffer::singleton(buffer);

        multi
            .as_singleton()
            .unwrap()
            .write()
            .unwrap()
            .edit(0..0, "XX");

        let snapshot = multi.snapshot();
        assert!(snapshot.is_anchor_valid(&stoat_text::Anchor::min()));
        assert!(snapshot.is_anchor_valid(&stoat_text::Anchor::max()));
    }

    #[test]
    fn edits_since_single_edit() {
        let buffer = create_test_buffer("hello");
        let multi = MultiBuffer::singleton(buffer.clone());
        let v0 = multi.snapshot().version();
        buffer.write().unwrap().edit(0..0, "XX");
        let snap = multi.snapshot();
        let patch = snap.edits_since(v0);
        let edits = patch.edits();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].old, 0..0);
        assert_eq!(edits[0].new, 0..2);
    }

    #[test]
    fn edits_since_multiple_edits() {
        let buffer = create_test_buffer("hello world");
        let multi = MultiBuffer::singleton(buffer.clone());
        let v0 = multi.snapshot().version();
        buffer.write().unwrap().edit(0..0, "XX");
        buffer.write().unwrap().edit(8..11, "Y");
        let snap = multi.snapshot();
        let patch = snap.edits_since(v0);
        let edits = patch.edits();
        assert_eq!(edits.len(), 2);
        assert_eq!(edits[0].old, 0..0);
        assert_eq!(edits[0].new, 0..2);
        assert_eq!(edits[1].old, 6..9);
        assert_eq!(edits[1].new, 8..9);
    }

    #[test]
    fn edits_since_no_changes() {
        let buffer = create_test_buffer("hello");
        let multi = MultiBuffer::singleton(buffer);
        let snap = multi.snapshot();
        let patch = snap.edits_since(snap.version());
        assert!(patch.is_empty());
    }

    #[test]
    fn cmp_anchors_by_offset() {
        let buffer = create_test_buffer("hello world");
        let multi = MultiBuffer::singleton(buffer);
        let snapshot = multi.snapshot();
        let a = snapshot.anchor_at(3, stoat_text::Bias::Left);
        let b = snapshot.anchor_at(7, stoat_text::Bias::Left);
        assert_eq!(snapshot.cmp_anchors(&a, &b), std::cmp::Ordering::Less);
        assert_eq!(snapshot.cmp_anchors(&b, &a), std::cmp::Ordering::Greater);
        assert_eq!(snapshot.cmp_anchors(&a, &a), std::cmp::Ordering::Equal);
    }

    #[test]
    fn cmp_anchors_survives_deleting_the_text_between_them() {
        let buffer = create_test_buffer("hello world");
        let multi = MultiBuffer::singleton(buffer);

        let (a, b) = {
            let snapshot = multi.snapshot();
            (
                snapshot.anchor_at(6, stoat_text::Bias::Right),
                snapshot.anchor_at(9, stoat_text::Bias::Left),
            )
        };

        multi
            .as_singleton()
            .unwrap()
            .write()
            .unwrap()
            .edit(5..11, "");

        let snapshot = multi.snapshot();
        assert_eq!(
            snapshot.cmp_anchors(&a, &b),
            std::cmp::Ordering::Less,
            "both anchors resolve to the deletion's start, which must not reorder them"
        );
    }

    #[test]
    fn shown_ranges_join_in_list_order() {
        let multi = showing(&[(4, 6), (0, 2)]);
        let layer = multi.layer_snapshot(None);
        assert_eq!(
            (layer.text(), layer.line_count(), layer.line_at_row(2)),
            ("four\nfive\nzero\none", 4, String::from("zero"))
        );
    }

    #[test]
    fn a_range_widens_to_whole_rows() {
        let mut multi = MultiBuffer::singleton(create_test_buffer(SEVEN));
        let shown = |range| ShownRange {
            range,
            label_above: None,
        };
        let ranges = vec![
            shown(0..0),
            shown(6..11),
            shown(30..30),
            shown(13..19),
            shown(50..60),
        ];
        multi.set_shown_ranges(ranges, None);
        assert_eq!(
            multi.layer_snapshot(None).text(),
            "one\ntwo\nthree",
            "13..19 ends at column 0 of four, and the rest hold no bytes of the text"
        );
    }

    #[test]
    fn a_range_keeps_an_empty_last_row() {
        let mut multi = MultiBuffer::singleton(create_test_buffer("a\n\nb"));
        let shown = ShownRange {
            range: 0..3,
            label_above: None,
        };
        multi.set_shown_ranges(vec![shown], None);
        assert_eq!(multi.layer_snapshot(None).text(), "a\n");
    }

    #[test]
    fn a_range_overlapping_an_earlier_one_is_dropped() {
        let mut multi = MultiBuffer::singleton(create_test_buffer(SEVEN));
        let ranges = vec![
            row_span(&multi, 1..3, Some("a")),
            row_span(&multi, 2..4, Some("b")),
            row_span(&multi, 5..6, Some("c")),
        ];
        multi.set_shown_ranges(ranges, Some(Arc::from("tail")));

        let layer = multi.layer_snapshot(None);
        assert_eq!(layer.text(), "one\ntwo\nfive");
        assert_eq!(
            layer.shown_labels(),
            [
                (BlockPlacement::Above(0), Arc::from("a")),
                (BlockPlacement::Above(2), Arc::from("c")),
                (BlockPlacement::Below(2), Arc::from("tail")),
            ]
        );
    }

    #[test]
    fn hidden_anchor_resolves_to_the_next_shown_range() {
        let multi = showing(&[(4, 6), (0, 2)]);
        let whole = multi.snapshot();
        let anchors = [10, 15, 2, 25].map(|offset| at(&whole, offset));

        let layer = multi.layer_snapshot(None);
        assert_eq!(
            layer.resolve_anchors_batch(&anchors),
            [0, 0, 12, 6],
            "two and three stand at the start of four, shown first"
        );
        assert_eq!(
            layer.points_for_anchors_batch(&anchors),
            [
                Point::new(0, 0),
                Point::new(0, 0),
                Point::new(2, 2),
                Point::new(1, 1)
            ]
        );
    }

    #[test]
    fn hidden_anchor_after_the_last_range_resolves_to_its_end() {
        let multi = showing(&[(4, 6), (0, 2)]);
        let anchor = at(&multi.snapshot(), 30);

        let layer = multi.layer_snapshot(None);
        assert_eq!(
            (
                layer.resolve_anchor(&anchor),
                layer.point_for_anchor(&anchor)
            ),
            (9, Point::new(1, 4)),
            "six stands at the end of five"
        );
    }

    #[test]
    fn typing_at_a_range_edge_stays_shown() {
        let multi = showing(&[(2, 4), (6, 7)]);
        edit(&multi, 32..32, "!\nend");
        edit(&multi, 18..18, "Y\ndown");
        edit(&multi, 9..9, "up\nX");
        assert_eq!(
            multi.layer_snapshot(None).text(),
            "up\nXtwo\nthreeY\ndown\nsix!\nend"
        );
    }

    #[test]
    fn a_line_joined_into_a_shown_row_is_shown() {
        let multi = showing(&[(2, 4)]);
        edit(&multi, 18..19, "");
        assert_eq!(multi.layer_snapshot(None).text(), "two\nthreefour");
    }

    #[test]
    fn a_range_whose_rows_were_deleted_leaves_the_whole_text() {
        let multi = showing(&[(0, 1), (2, 3)]);
        edit(&multi, 9..13, "");
        edit(&multi, 0..5, "");

        let layer = multi.layer_snapshot(None);
        assert_eq!(
            (multi.shows_ranges(), layer.shows_ranges(), layer.text()),
            (true, false, "one\nthree\nfour\nfive\nsix")
        );
    }

    #[test]
    fn no_ranges_snapshot_equals_the_singleton() {
        let mut multi = showing(&[(2, 4)]);
        multi.clear_shown_ranges();
        let v0 = multi.snapshot().version();
        edit(&multi, 0..0, "XX");

        let (layer, whole) = (multi.layer_snapshot(None), multi.snapshot());
        assert_eq!(
            (layer.shows_ranges(), layer.text(), layer.edits_since(v0)),
            (false, whole.text(), whole.edits_since(v0))
        );
    }

    #[test]
    fn a_layer_offset_anchors_at_its_real_position() {
        let multi = showing(&[(4, 6), (0, 2)]);
        let (layer, whole) = (multi.layer_snapshot(None), multi.snapshot());

        let mut anchors = layer.anchors_at_batch(&[12, 9, 0, 99], stoat_text::Bias::Right);
        anchors.push(layer.anchor_at(15, stoat_text::Bias::Left));
        assert_eq!(
            whole.resolve_anchors_batch(&anchors),
            [2, 28, 19, 8, 5],
            "the joining newline stands for the one ending five"
        );
    }

    #[test]
    fn an_edit_answers_one_whole_replacement() {
        let multi = showing(&[(4, 6), (0, 2)]);
        let prior = multi.layer_snapshot(None);
        edit(&multi, 20..20, "X");

        let layer = multi.layer_snapshot(Some(&prior));
        assert_eq!(
            layer.edits_since(prior.version()),
            Patch::new(vec![Edit {
                old: 0..18,
                new: 0..19
            }])
        );
        assert_eq!(layer.edits_since(layer.version()), Patch::empty());
    }

    #[test]
    fn the_rows_are_reused_until_the_ranges_or_the_text_change() {
        let mut multi = showing(&[(4, 6)]);
        let first = multi.layer_snapshot(None);
        let reused = multi.layer_snapshot(Some(&first));

        multi.set_shown_ranges(vec![row_span(&multi, 4..6, None)], None);
        let reset = multi.layer_snapshot(Some(&reused));
        edit(&multi, 20..20, "X");
        let edited = multi.layer_snapshot(Some(&reset));

        let same = |a: &MultiBufferSnapshot, b: &MultiBufferSnapshot| {
            let table = |snapshot: &MultiBufferSnapshot| {
                snapshot.shown.clone().expect("the rows are shown")
            };
            (
                Arc::ptr_eq(&table(a), &table(b)),
                a.shown_table_id() == b.shown_table_id(),
            )
        };
        assert_eq!(
            [
                same(&first, &reused),
                same(&reused, &reset),
                same(&reset, &edited)
            ],
            [(true, true), (false, false), (false, false)]
        );
    }

    #[test]
    fn a_span_is_shown_only_inside_one_range() {
        let multi = showing(&[(4, 6), (0, 2)]);
        let (layer, whole) = (multi.layer_snapshot(None), multi.snapshot());
        let span = |start, end| at(&whole, start)..at(&whole, end);
        assert_eq!(
            [
                layer.shows_anchor(&at(&whole, 8)),
                layer.shows_anchor(&at(&whole, 10)),
                whole.shows_anchor(&at(&whole, 10)),
                layer.shows_span(&span(0, 8)),
                layer.shows_span(&span(2, 20)),
                layer.shows_span(&span(10, 12)),
                whole.shows_span(&span(2, 20)),
            ],
            [true, false, true, true, false, false, true]
        );
    }

    #[test]
    fn anchors_compare_in_layer_order() {
        let multi = showing(&[(4, 6), (0, 2)]);
        let (layer, whole) = (multi.layer_snapshot(None), multi.snapshot());
        let (zero, four) = (at(&whole, 0), at(&whole, 19));
        assert_eq!(
            [
                layer.cmp_anchors(&zero, &four),
                whole.cmp_anchors(&zero, &four),
                layer.cmp_anchors(&at(&whole, 15), &at(&whole, 10)),
            ],
            [
                std::cmp::Ordering::Greater,
                std::cmp::Ordering::Less,
                std::cmp::Ordering::Greater
            ],
            "15 and 10 both stand at the start of four and keep their real order"
        );
    }

    #[test]
    fn segments_cut_the_shown_text_at_each_range() {
        let multi = showing(&[(4, 6), (0, 2)]);
        let layer = multi.layer_snapshot(None);

        assert_eq!(
            [0..18, 6..12, 9..10].map(|bytes| layer.shown_segments(bytes)),
            [
                vec![(19..28, 0), (0..8, 10)],
                vec![(25..28, 6), (0..2, 10)],
                Vec::new(),
            ],
            "the newline at 9 joins the two ranges and falls in neither"
        );
        assert_eq!(multi.snapshot().shown_segments(5..13), [(5..13, 5)]);
    }

    #[test]
    fn rows_map_between_the_shown_text_and_the_file() {
        let layer = showing(&[(4, 6), (0, 2)]).layer_snapshot(None);
        assert_eq!(
            (0..7).map(|row| layer.layer_row(row)).collect::<Vec<_>>(),
            [Some(2), Some(3), None, None, Some(0), Some(1), None]
        );
        assert_eq!(
            (0..7)
                .map(|row| layer.nearest_layer_row(row))
                .collect::<Vec<_>>(),
            [2, 3, 0, 0, 0, 1, 1],
            "two and three go to four, six back to five"
        );
        assert_eq!(
            (0..5).map(|row| layer.real_row(row)).collect::<Vec<_>>(),
            [4, 5, 0, 1, 1],
            "a row past the text stands for the last one"
        );
    }
}
