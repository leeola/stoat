mod block_map;
mod crease_map;
mod fold_map;
pub mod highlights;
pub mod inlay_map;
pub mod invisibles;
#[cfg(test)]
mod sampler;
pub mod syntax_theme;
pub mod tab_map;
mod wrap_map;

use crate::{
    buffer::BufferId,
    diff_map::{DeletedBlockKey, DiffMap, DiffStatus, TokenDetail},
    multi_buffer::{MultiBuffer, MultiBufferSnapshot, ShownRange},
    text_drift::TextDrift,
};
pub use block_map::{
    Block, BlockChunks, BlockContext, BlockId, BlockMap, BlockPlacement, BlockPoint,
    BlockProperties, BlockRow, BlockRowKind, BlockSnapshot, BlockStyle, CustomBlock, CustomBlockId,
    RenderBlock,
};
pub use crease_map::{
    Crease, CreaseId, CreaseMap, CreaseMetadata, CreaseSnapshot, RenderToggleFn, RenderTrailerFn,
};
use fold_map::ValuePreview;
pub use fold_map::{
    Fold, FoldEnd, FoldId, FoldMap, FoldMetadata, FoldOffset, FoldPlaceholder, FoldPoint,
    FoldScope, FoldSnapshot, ScopeMark,
};
use highlights::{AnchorResolver, HighlightVersions};
pub use highlights::{
    BufferSemanticTokens, CachedHighlightEndpoints, Chunk, ChunkRenderer, ChunkRendererId,
    ChunkReplacement, HighlightKey, HighlightLayer, HighlightStyle, HighlightStyleId,
    HighlightStyleInterner, HighlightedChunk, Highlights, InlayHighlight, InlayHighlights,
    PreviewPart, PreviewParts, PreviewText, RowHighlightCursor, SemanticTokenHighlight,
    SemanticTokenSpans, SemanticTokensHighlights, TextHighlights,
};
pub use inlay_map::{InlayId, InlayKind, InlayMap, InlayOffset, InlayPoint, InlaySnapshot};
use std::{
    any::TypeId,
    cmp::Ordering,
    collections::{BTreeMap, HashMap},
    iter, mem,
    ops::Range,
    sync::{Arc, LazyLock},
};
use stoat_scheduler::Executor;
use stoat_text::{Anchor, Bias, CharsAt, Point, ReversedCharsAt, Rope, patch::Patch};
pub use tab_map::{TabMap, TabPoint, TabRow, TabSnapshot};
use tokio::sync::Notify;
pub use wrap_map::{BaseLineLayout, WRAP_MARK, WrapGeometry, WrapMap, WrapPoint, WrapSnapshot};

/// Columns a tab runs to in every editor's display map.
///
/// A painter that expands tabs outside a display map, such as a commit
/// preview's base text, reads this so its columns match an editor's.
pub const DEFAULT_TAB_SIZE: u32 = 4;

/// Shared empty text-highlight map, used as the `unwrap_or` fallback when an
/// endpoint build carries no text highlights. Every live caller passes its own
/// highlights, so this only spares the per-frame chunk path a throwaway
/// `Arc<HashMap>` allocation on the rare `None` case.
static EMPTY_TEXT_HIGHLIGHTS: LazyLock<TextHighlights> = LazyLock::new(|| Arc::new(HashMap::new()));

pub use stoat_text::display_width;

/// Restate `edits` in buffer rows, reading each side against the text that side
/// indexes into.
///
/// Each range widens to the rows it touches, taking the row holding the last
/// affected byte and adding one. That is the convention the inlay layer's row
/// patch uses, so the two descriptions of one edit agree on how far the rows
/// below it moved.
fn buffer_row_patch(
    edits: &Patch<usize>,
    before: &MultiBufferSnapshot,
    after: &MultiBufferSnapshot,
) -> Patch<u32> {
    let mut patch = Patch::empty();
    for edit in edits {
        let old_rope = before.rope();
        let new_rope = after.rope();
        patch.push(stoat_text::patch::Edit {
            old: old_rope.offset_to_point(edit.old.start).row
                ..old_rope.offset_to_point(edit.old.end).row + 1,
            new: new_rope.offset_to_point(edit.new.start).row
                ..new_rope.offset_to_point(edit.new.end).row + 1,
        });
    }
    patch
}

/// Rows buffer row `row` takes in `wrap_snapshot`, the rows a paired base line
/// has beside it before it overflows.
///
/// The first is the one the line's text starts on, where the paint puts the base
/// line's first segment. The last is the one above the place of a block below the
/// line, where the segments that overflow go. So the rows that a trailing inlay
/// hint or a fold's placeholder wraps onto count too.
///
/// A row a fold hides answers `u32::MAX`. Its paired base line hides with it,
/// so no segment of that line overflows into a block below the placeholder.
/// The row a fold row opens on answers the same, since its placeholder takes
/// the whole row.
fn live_line_rows(wrap_snapshot: &WrapSnapshot, row: u32) -> u32 {
    let tabs = wrap_snapshot.tab_snapshot();
    let folds = tabs.fold_snapshot();
    let fold_point = |row: u32| {
        let inlay = folds.inlay_snapshot().to_inlay_point(Point::new(row, 0));
        folds.to_fold_point(inlay, Bias::Right)
    };
    let start = fold_point(row);
    // A fold collapses the rows it hides into the fold row of its first row,
    // which keeps a row of its own with the placeholder.
    if row > 0 && start.row() == fold_point(row - 1).row() {
        return u32::MAX;
    }
    // A fold whose placeholder takes its first row whole shows none of that
    // row's text, so the row's paired base line hides as a hidden row's does.
    if folds.under_fold_row(row) {
        return u32::MAX;
    }

    let first_row = wrap_snapshot.to_wrap_point(tabs.to_tab_point(start)).row();
    let row_below = block_map::wrap_row_after_buffer_row(
        row,
        wrap_snapshot,
        &mut folds.inlay_snapshot().inlay_point_cursor(),
        &mut folds.fold_point_cursor(),
        &mut wrap_snapshot.wrap_point_cursor(),
    );
    row_below.saturating_sub(first_row).max(1)
}

/// The anchors a fold over buffer range `range` holds.
///
/// The start binds right and the end left, so text typed at either edge of
/// the fold stays outside it.
fn fold_anchors(buffer_snapshot: &MultiBufferSnapshot, range: Range<Point>) -> Range<Anchor> {
    let rope = buffer_snapshot.rope();
    offset_fold_anchors(
        buffer_snapshot,
        rope.point_to_offset(range.start)..rope.point_to_offset(range.end),
    )
}

/// The anchors a fold over buffer bytes `range` holds, bound as
/// [`fold_anchors`] binds them.
fn offset_fold_anchors(
    buffer_snapshot: &MultiBufferSnapshot,
    range: Range<usize>,
) -> Range<Anchor> {
    buffer_snapshot.anchor_at(range.start, Bias::Right)
        ..buffer_snapshot.anchor_at(range.end, Bias::Left)
}

/// `text` on one row, with each run of blanks and line breaks in it as one
/// space, or `None` where those are all it holds.
///
/// A fold draws its placeholder on one row, and a read of the map's rows panics
/// over a line break in it. A language server can send a text that holds one.
fn on_one_row(text: &str) -> Option<Arc<str>> {
    let words: Vec<&str> = text.split_whitespace().collect();
    (!words.is_empty()).then(|| words.join(" ").into())
}

/// Whether one sync's edits move the row count of some buffer line, which
/// decides where a paired base line overflows.
///
/// Typing inside a line rewrites one row in place, and the line keeps its row
/// count unless the typed text wraps it onto another row. A sync whose
/// buffer-row edits are all one-row identities, each with a wrap edit of its own
/// that keeps its length, therefore moved no row count. The layers between can
/// join the edits of two lines, and then one line can gain the row that the
/// other loses.
///
/// A fold that changes in the same sync can trade a row with an edit too, so the
/// caller has to check for one. Wrap edits with no buffer-row edit come from an
/// inlay or fold change or a settled background rewrap. Those patches do not
/// tell one line's rows from the next, so they count as moved.
fn wrap_rows_moved(wrap_edits: &Patch<u32>, buffer_row_edits: &Patch<u32>) -> bool {
    if buffer_row_edits.is_empty() {
        return !wrap_edits.is_empty();
    }
    buffer_row_edits
        .edits()
        .iter()
        .any(|edit| edit.old != edit.new || edit.old.len() != 1)
        || wrap_edits.edits().len() < buffer_row_edits.edits().len()
        || wrap_edits
            .edits()
            .iter()
            .any(|edit| edit.old.len() != edit.new.len())
}

#[derive(Copy, Clone, Default, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DisplayPoint {
    pub row: u32,
    pub column: u32,
}

impl DisplayPoint {
    pub fn new(row: u32, column: u32) -> Self {
        Self { row, column }
    }
}

#[derive(Copy, Clone, Default, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DisplayRow(pub u32);

/// Threshold for which diagnostic severities to display.
///
/// Ordered by severity: Error < Warning < Information < Hint.
/// Filtering by "max severity" means: show diagnostics where `severity <= threshold`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DiagnosticSeverity {
    Error = 1,
    Warning = 2,
    Information = 3,
    Hint = 4,
}

/// What an editor's gutter shows beside each display row.
///
/// A line number tells a reader which line a row starts, and the rows a long
/// line wraps onto carry none. A `line:column` label places every row of that
/// line too, which a view whose values wrap across many rows needs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GutterNumbering {
    /// One number per buffer line, on the line's first row.
    #[default]
    Line,
    /// The count from 1 of each line between the buffer's first line and its
    /// last, which hold no number.
    ///
    /// The text of an array with a record on each line reads its records this
    /// way, since its brackets take the first line and the last.
    Records,
    /// A `line:column` label on every text row, soft-wrap rows included, for
    /// the first real character the row shows. Both count from 1, and the
    /// column counts characters.
    LineColumn,
}

/// An inline crease, placed on the display row where the reader sees it open.
///
/// A gutter draws the crease's fold arrow on that row, and a press on the
/// arrow toggles the crease. See [`DisplaySnapshot::crease_rows`].
#[derive(Clone, Debug)]
pub struct CreaseRow {
    /// The display row that shows the character before the crease's start,
    /// the bracket that opens it.
    pub row: u32,
    /// The real bytes the crease folds.
    pub range: Range<usize>,
    /// What a fold of the crease draws in place of its bytes.
    pub placeholder: FoldPlaceholder,
    /// Whether no fold stands for the crease, as
    /// [`DisplaySnapshot::crease_fold`] finds one.
    pub open: bool,
}

/// One sync of the display layers through wrapping, and the by-products a
/// caller with more to do against the same text would otherwise rebuild.
pub struct WrapSync {
    pub snapshot: Arc<WrapSnapshot>,
    /// The wrap rows the sync changed.
    pub wrap_edits: Patch<u32>,
    /// The same edits restated in buffer rows, which is what the block map
    /// needs. Block placements are buffer rows, so a wrap-row patch cannot tell
    /// it how far an edit moved them, and by the time the wrap layer has run the
    /// buffer patch is gone.
    pub buffer_row_edits: Patch<u32>,
    /// The buffer the whole sync ran against. Building another would read the
    /// live buffer for the same answer, this sync leaving it untouched.
    pub buffer_snapshot: MultiBufferSnapshot,
}

/// One foldable region per entry, as a server named them, with the text a
/// collapsed region shows in place of its body.
///
/// In anchors so the regions follow the text through the edits that arrive
/// before the next answer does.
pub type FoldingRanges = Vec<(Range<Anchor>, Option<String>)>;

pub struct DisplayMap {
    multi_buffer: MultiBuffer,
    inlay_map: InlayMap,
    fold_map: FoldMap,
    tab_map: TabMap,
    wrap_map: WrapMap,
    block_map: BlockMap,
    crease_map: CreaseMap,
    text_highlights: TextHighlights,
    semantic_token_highlights: SemanticTokensHighlights,
    lsp_token_highlights: SemanticTokensHighlights,
    inlay_highlights: Arc<InlayHighlights>,
    lsp_folding_crease_ids: HashMap<BufferId, Vec<CreaseId>>,
    /// The ranges each buffer's installed folding creases were built from.
    ///
    /// Compared against a fresh response so an answer that names the same
    /// regions installs nothing. In anchors rather than offsets, matching what
    /// the creases hold, so an edit that moves a region without changing it
    /// still compares equal.
    lsp_folding_signature: HashMap<BufferId, FoldingRanges>,
    masked: bool,
    /// When false, tree-sitter syntax coloring is suppressed for this
    /// editor. [`Self::highlighted_chunks`] then withholds the semantic-
    /// token highlights that carry it, leaving text and inlay highlights
    /// (search, LSP) unaffected. Defaults to true.
    syntax_highlighting: bool,
    clip_at_line_ends: bool,
    diagnostics_max_severity: Option<DiagnosticSeverity>,
    gutter_numbering: GutterNumbering,
    last_buffer_version: u64,
    /// The buffer as of the last sync, kept so an edit patch of offsets can be
    /// restated in rows.
    ///
    /// An offset's row is only readable from the text that offset indexes into,
    /// and the old side of a patch indexes into the buffer as it was. Block
    /// placements are buffer rows, so without this the block map has no way to
    /// learn how far an edit moved them.
    last_buffer_snapshot: Option<MultiBufferSnapshot>,
    /// The blocks standing for each hunk in
    /// [`Self::inserted_diff_block_signature`], one per base line the hunk
    /// blocks.
    inserted_diff_block_ids: Vec<Vec<CustomBlockId>>,
    /// The hunks the currently installed deleted-line blocks were built from.
    ///
    /// A diff recompute stamps a new version even when it found exactly the
    /// same hunks, so the version alone cannot say whether the blocks need
    /// replacing. This can, and a refresh that matches it does nothing.
    inserted_diff_block_signature: Vec<DeletedBlockKey>,
    /// Ids of the spacer blocks the conflict view installs to pad a picked
    /// chunk whose center shrank below its taller side, tracked so each refresh
    /// replaces the previous set rather than stacking duplicates.
    conflict_padding_block_ids: Vec<CustomBlockId>,
    /// The label of each hidden-run row the shown ranges carry, by the block
    /// standing for it.
    ///
    /// Every snapshot shares it, which is how a painter tells a hidden-run row
    /// from any other block row.
    hidden_runs: Arc<HashMap<CustomBlockId, Arc<str>>>,
    /// The shown-table id the hidden-run blocks were placed for, `None` for the
    /// whole buffer.
    ///
    /// While ranges show, every edit and every change of ranges moves the id,
    /// since each replaces the layers' text whole. The blocks are then placed
    /// again on the rows of the text that replaced it.
    hidden_run_table: Option<(u64, u64)>,
    last_diff_version: usize,
    /// When false, `Deleted`/`Modified` diff hunks do not splice inline
    /// deleted-line block rows into the display. A plain editor with a populated
    /// diff map still shows gutter indicators via
    /// [`DisplaySnapshot::line_diff_status`] but gains no extra rows. The
    /// side-by-side diff view sets this to render the removed base lines.
    show_deleted_blocks: bool,
    /// Whether a modified hunk's base rows pair with its live rows rather than
    /// blocking above them.
    ///
    /// The two-column diff view pairs, putting each base row in the left column
    /// of the live row it replaced, so a block holds only the base rows that
    /// have no live row to sit beside. The unified layout has one column and so
    /// nowhere to pair into, and keeps every base row as a block row of its own.
    ///
    /// Set from the painted width, since that is what decides which layout the
    /// view is in. Off by default, which is the stacked form.
    pair_modified_hunks: bool,
    /// The `pair_modified_hunks` value applied at the last block re-splice, for
    /// the same reason as [`Self::last_show_deleted_blocks`].
    last_pair_modified_hunks: bool,
    /// The deleted-block setting applied at the last block re-splice, so a
    /// mid-session toggle re-splices even when the diff version is unchanged.
    /// Shown ranges hold it off for as long as they show.
    last_show_deleted_blocks: bool,
    /// The wrap geometry the standing blocks broke their base lines under, so a
    /// width change re-splices them even when the diff version is unchanged.
    last_wrap_geometry: Option<WrapGeometry>,
    /// The drift that the standing blocks were checked under.
    ///
    /// An edit inside one line can change which live row a row of the diff leads
    /// to, and no row of the view moves with that.
    last_drift: TextDrift,
    /// The version of the folds that the standing blocks were checked under.
    ///
    /// A fold that comes with an edit can hide a row and wrap the line it starts
    /// on onto another, which leaves the view with as many rows as before.
    last_fold_version: usize,
    cached_snapshot: Option<DisplaySnapshot>,
    /// Set when any highlight collection is mutated. Checked inside
    /// [`DisplayMap::snapshot`] so a single rebuild
    /// covers any number of highlight setters fired in the same frame.
    highlights_dirty: bool,
    /// Counts the setter calls that changed what this map paints.
    ///
    /// None of the layer versions can see these. A mask, a diagnostic
    /// threshold, or a token channel changes the painted output while every
    /// buffer, fold, inlay, wrap, and block version stands still, which is what
    /// makes a cache keyed on those alone unsound.
    ///
    /// Setters whose value compares cheaply move it only on a real change,
    /// because callers are invited to call some of them every frame. The rest
    /// carry values with no equality to lean on, a token channel or a
    /// folding-range set, and move it whenever the call does work. So
    /// installing the same tokens twice counts twice, which costs a repaint and
    /// never a wrong frame.
    settings_generation: u64,
}

impl DisplayMap {
    /// `redraw` is woken when a background rewrap settles. Nothing else marks
    /// that moment, so an editor built with a handle nobody listens to shows
    /// its long lines unwrapped until the next unrelated event.
    pub fn new(multi_buffer: MultiBuffer, executor: Executor, redraw: Arc<Notify>) -> Self {
        let buffer_snapshot = multi_buffer.snapshot();
        let version = buffer_snapshot.version();
        let (inlay_map, inlay_snapshot) = InlayMap::new(buffer_snapshot.clone());
        let (fold_map, fold_snapshot) = FoldMap::new(inlay_snapshot);
        let mut tab_map = TabMap::new(
            std::num::NonZeroU32::new(DEFAULT_TAB_SIZE).expect("DEFAULT_TAB_SIZE is non-zero"),
        );
        let (tab_snapshot, _) = tab_map.sync(fold_snapshot, Patch::empty());
        let (wrap_map, _wrap_snapshot) = WrapMap::new(tab_snapshot, None, executor, redraw);
        let block_map = BlockMap::new();

        Self {
            multi_buffer,
            inlay_map,
            fold_map,
            tab_map,
            wrap_map,
            block_map,
            crease_map: CreaseMap::new(),
            text_highlights: Arc::new(HashMap::new()),
            semantic_token_highlights: Arc::new(HashMap::new()),
            lsp_token_highlights: Arc::new(HashMap::new()),
            inlay_highlights: Arc::new(BTreeMap::new()),
            lsp_folding_crease_ids: HashMap::new(),
            lsp_folding_signature: HashMap::new(),
            masked: false,
            syntax_highlighting: true,
            clip_at_line_ends: false,
            diagnostics_max_severity: None,
            gutter_numbering: GutterNumbering::Line,
            last_buffer_version: version,
            last_buffer_snapshot: Some(buffer_snapshot),
            inserted_diff_block_ids: Vec::new(),
            inserted_diff_block_signature: Vec::new(),
            conflict_padding_block_ids: Vec::new(),
            hidden_runs: Arc::new(HashMap::new()),
            hidden_run_table: None,
            last_diff_version: 0,
            show_deleted_blocks: false,
            pair_modified_hunks: false,
            last_pair_modified_hunks: false,
            last_show_deleted_blocks: false,
            last_wrap_geometry: None,
            last_drift: TextDrift::default(),
            last_fold_version: 0,
            cached_snapshot: None,
            highlights_dirty: false,
            settings_generation: 0,
        }
    }

    /// Version of the underlying buffer's diff map, or 0 when it has none.
    ///
    /// Cheap (a buffer read, no snapshot), so the smooth-scroll page assembly can
    /// fold it into a diff-view page's content version to refill on hunk changes.
    pub fn diff_version(&self) -> usize {
        self.multi_buffer.diff_version()
    }

    /// Enable or disable inline deleted-line block rows for this editor's diff
    /// map. Off by default. The side-by-side diff view turns it on. Nulls the
    /// snapshot cache so the next snapshot re-splices under the new setting.
    pub fn set_show_deleted_blocks(&mut self, show: bool) {
        if self.show_deleted_blocks == show {
            return;
        }
        self.show_deleted_blocks = show;
        self.cached_snapshot = None;
        self.settings_generation += 1;
    }

    /// Choose whether a modified hunk's base rows pair with its live rows. See
    /// [`Self::pair_modified_hunks`]. Nulls the snapshot cache so the next
    /// snapshot re-splices the blocks under the new answer.
    pub fn set_pair_modified_hunks(&mut self, pair: bool) {
        if self.pair_modified_hunks == pair {
            return;
        }
        self.pair_modified_hunks = pair;
        self.cached_snapshot = None;
        self.settings_generation += 1;
    }

    pub fn set_masked(&mut self, masked: bool) {
        if self.masked == masked {
            return;
        }
        self.masked = masked;
        self.settings_generation += 1;
    }

    /// Enable or disable tree-sitter syntax coloring for this editor.
    ///
    /// Marks the highlight cache dirty only on a real change, so callers may
    /// invoke it every frame to keep an editor in sync with a session toggle
    /// without forcing a snapshot rebuild each time.
    pub fn set_syntax_highlighting(&mut self, on: bool) {
        if self.syntax_highlighting != on {
            self.syntax_highlighting = on;
            self.highlights_dirty = true;
            self.settings_generation += 1;
        }
    }

    pub fn set_clip_at_line_ends(&mut self, clip: bool) {
        if self.clip_at_line_ends == clip {
            return;
        }
        self.clip_at_line_ends = clip;
        self.settings_generation += 1;
    }

    pub fn set_diagnostics_max_severity(&mut self, severity: Option<DiagnosticSeverity>) {
        if self.diagnostics_max_severity == severity {
            return;
        }
        self.diagnostics_max_severity = severity;
        self.settings_generation += 1;
    }

    pub fn insert_blocks(&mut self, blocks: Vec<BlockProperties>) {
        self.block_map.insert(blocks);
        // A block insert marks the block map dirty but touches no buffer, fold,
        // or inlay version, so the cached snapshot must be dropped explicitly or
        // snapshot short-circuits to it and the new blocks stay
        // invisible until an unrelated version bump forces a rebuild.
        self.cached_snapshot = None;
    }

    /// Replace the conflict view's padding spacer blocks with `blocks`.
    ///
    /// Removes the spacers installed by the previous call before inserting the
    /// new set, so a pick that reshapes a chunk refreshes its padding without
    /// stacking stale blocks. Pass an empty vector to clear them.
    pub fn set_conflict_padding_blocks(&mut self, blocks: Vec<BlockProperties>) {
        let stale: std::collections::HashSet<CustomBlockId> =
            self.conflict_padding_block_ids.drain(..).collect();
        let had_none = stale.is_empty() && blocks.is_empty();
        self.block_map.remove(&stale);
        self.conflict_padding_block_ids = self.block_map.insert(blocks);
        self.cached_snapshot = None;
        if !had_none {
            self.settings_generation += 1;
        }
    }

    pub fn fold(&mut self, ranges: Vec<Range<Point>>) {
        let buffer_snapshot = self.multi_buffer.snapshot();
        let anchor_ranges = ranges
            .into_iter()
            .map(|range| fold_anchors(&buffer_snapshot, range))
            .collect();
        let layer = self.layer_buffer_snapshot();
        self.fold_map
            .fold(anchor_ranges, FoldPlaceholder::default(), &layer);
    }

    /// Fold each range under the placeholder beside it.
    ///
    /// [`Self::fold`] gives every range the default placeholder. A caller that
    /// names what each fold hides, as the changes view's fold rows do, passes
    /// one placeholder per range.
    pub fn fold_with(&mut self, folds: Vec<(Range<Point>, FoldPlaceholder)>) {
        let buffer_snapshot = self.multi_buffer.snapshot();
        let layer = self.layer_buffer_snapshot();
        for (range, placeholder) in folds {
            let anchors = fold_anchors(&buffer_snapshot, range);
            self.fold_map.fold(vec![anchors], placeholder, &layer);
        }
    }

    /// Fold each of `ranges` under `placeholder` and answer the new folds' ids
    /// in the order of `ranges`.
    ///
    /// The folds land in one edit of the fold tree, where [`Self::fold_with`]
    /// makes one edit per fold, so a caller installing thousands at once pays
    /// for one. Each range's anchors decide how its fold follows an edit at
    /// its edges. A start anchored with [`Bias::Right`] and an end anchored
    /// with [`Bias::Left`] keep text typed at either edge outside the fold, as
    /// [`Self::fold`] anchors its folds.
    pub fn fold_anchored(
        &mut self,
        ranges: Vec<Range<Anchor>>,
        placeholder: FoldPlaceholder,
    ) -> Vec<FoldId> {
        let layer = self.layer_buffer_snapshot();
        self.fold_map.fold(ranges, placeholder, &layer)
    }

    /// Open every fold that touches `ranges`.
    ///
    /// A value preview stays until [`Self::set_value_previews`] takes the
    /// previews back. It stands for an edit that has not landed rather than
    /// for text a reader folded away.
    pub fn unfold(&mut self, ranges: Vec<Range<Point>>) {
        self.unfold_where(ranges, |_| true);
    }

    /// Open the folds that touch `ranges` and draw.
    ///
    /// A fold whose ends do not stand in one shown range draws nothing while
    /// the ranges show and draws again once they clear. It stays, so a reader
    /// who opens the folds they see keeps the ones they cannot. With no ranges
    /// shown every fold draws, and this opens what [`Self::unfold`] opens.
    ///
    /// A value preview stays, as it does through [`Self::unfold`].
    ///
    /// See also:
    /// - [`DisplaySnapshot::shows_span`] for the test each fold must pass.
    pub fn unfold_drawn(&mut self, ranges: Vec<Range<Point>>) {
        let layer = self.layer_buffer_snapshot();
        self.unfold_where(ranges, |range| layer.shows_span(range));
    }

    fn unfold_where(&mut self, ranges: Vec<Range<Point>>, opens: impl Fn(&Range<Anchor>) -> bool) {
        let buffer_snapshot = self.multi_buffer.snapshot();
        let offset_ranges = ranges
            .into_iter()
            .map(|r| {
                let start_off = buffer_snapshot.rope().point_to_offset(r.start);
                let end_off = buffer_snapshot.rope().point_to_offset(r.end);
                start_off..end_off
            })
            .collect();
        self.fold_map
            .unfold_where(offset_ranges, &buffer_snapshot, opens);
    }

    /// Keep the folds that `keep` accepts, given each fold's id and
    /// placeholder, and drop the rest.
    ///
    /// [`Self::unfold`] drops every fold that touches a range, so a caller
    /// that replaces one fold of a nest, or drops the folds of one kind,
    /// leaves the folds around and inside them standing through this.
    pub fn retain_folds(&mut self, keep: impl FnMut(FoldId, &FoldPlaceholder) -> bool) {
        self.fold_map.retain(keep);
    }

    /// Drop every fold whose placeholder carries `tag` as its type tag.
    ///
    /// A feature that installs folds of its own tags them, so it can take them
    /// all back and leave standing the folds a reader made, which
    /// [`Self::unfold`] over the same ranges would drop as well.
    pub fn remove_folds_tagged(&mut self, tag: TypeId) {
        self.retain_folds(|_, placeholder| placeholder.type_tag != Some(tag));
    }

    /// Show the text beside each range of `previews` in place of the buffer
    /// bytes the range holds, and take back the previews shown before.
    ///
    /// Each preview is a fold whose placeholder is a value a `set` will write,
    /// so its line reads as it will once the edit lands while the buffer keeps
    /// the file's bytes. The ranges are real buffer bytes, as [`Self::fold`]
    /// takes real points. An empty list takes back every preview.
    ///
    /// No text may hold a line break, since a fold draws its placeholder on one
    /// row. A read of the map's rows panics over a text that does.
    ///
    /// The new folds' ids come back in the order of `previews`.
    ///
    /// See also:
    /// - [`Chunk::preview`] for the part of a value each chunk of a preview draws.
    pub fn set_value_previews(
        &mut self,
        previews: Vec<(Range<usize>, PreviewText)>,
    ) -> Vec<FoldId> {
        self.remove_folds_tagged(TypeId::of::<ValuePreview>());

        let buffer_snapshot = self.multi_buffer.snapshot();
        let layer = self.layer_buffer_snapshot();
        let mut ids = Vec::with_capacity(previews.len());
        for (range, text) in previews {
            let anchors = offset_fold_anchors(&buffer_snapshot, range);
            let placeholder = FoldPlaceholder::preview(text);
            ids.extend(self.fold_map.fold(vec![anchors], placeholder, &layer));
        }
        ids
    }

    pub fn toggle_fold(&mut self, ranges: Vec<Range<Point>>) {
        let layer = self.layer_buffer_snapshot();
        // A point on a hidden row is not folded, since no fold renders there.
        let any_folded = ranges.iter().any(|r| {
            layer.layer_row(r.start.row).is_some_and(|row| {
                let offset = layer
                    .rope()
                    .point_to_offset(Point::new(row, r.start.column));
                self.fold_map.is_folded_at_offset(offset, &layer)
            })
        });
        if any_folded {
            self.unfold(ranges);
        } else {
            self.fold(ranges);
        }
    }

    pub fn set_wrap_width(&mut self, width: Option<u32>) {
        // The snapshot fast-path keys only off buffer, fold, and inlay versions,
        // so a wrap-width change with an otherwise-unchanged buffer would be
        // served a stale snapshot. Drop the cache when the width actually moves.
        if self
            .cached_snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.wrap_width() != width)
        {
            self.cached_snapshot = None;
        }
        if self.wrap_map.wrap_width() != width {
            self.settings_generation += 1;
        }
        self.wrap_map.set_wrap_width(width);
    }

    /// The wrap width most recently stamped by [`Self::set_wrap_width`], before
    /// the next snapshot applies it. `None` disables wrapping.
    pub fn wrap_width(&self) -> Option<u32> {
        self.wrap_map.wrap_width()
    }

    /// Choose what the gutter shows beside each display row.
    ///
    /// The mode takes effect at the next [`Self::snapshot`], and a change moves
    /// [`DisplaySnapshot::paint_version`], so a cache keyed on it repaints.
    /// Choosing the mode in force changes nothing.
    pub fn set_gutter_numbering(&mut self, numbering: GutterNumbering) {
        if self.gutter_numbering == numbering {
            return;
        }
        self.gutter_numbering = numbering;
        self.cached_snapshot = None;
        self.settings_generation += 1;
    }

    /// The gutter mode in force.
    ///
    /// Readable with no snapshot, for a measure that sizes the gutter before
    /// the wrap width, and with it the snapshot, is settled.
    pub fn gutter_numbering(&self) -> GutterNumbering {
        self.gutter_numbering
    }

    /// Whether the wrapping of the last snapshot is provisional, with a rewrap
    /// on the pool that moves its rows when it lands.
    pub fn rewrap_pending(&self) -> bool {
        self.wrap_map.background_pending()
    }

    /// How many rewraps landed from the pool, each of which moved the rows.
    ///
    /// A width that changes while a rewrap runs starts the next one as the first
    /// lands. [`Self::rewrap_pending`] stays true over that landing, so a caller
    /// that keeps a row number compares this count to learn that the row holds
    /// other text.
    pub fn landed_rewraps(&self) -> u64 {
        self.wrap_map.landed_rewraps()
    }

    /// Show only `ranges` of the buffer, joined in list order.
    ///
    /// Each range shows every row it touches, and one sharing a row with a
    /// range listed before it is dropped. A [`DisplaySnapshot`] still takes and
    /// answers real buffer positions, so its callers need no mapping of their
    /// own. Deleted-line diff blocks stand aside while ranges show.
    ///
    /// The change replaces every row the layers hold, so a custom block placed
    /// before it falls to the first row.
    ///
    /// A range's `label_above` draws as a row of its own above the range, and
    /// `tail_label` as one under the last range.
    ///
    /// See also:
    /// - [`MultiBuffer::set_shown_ranges`] for how the ranges follow edits.
    /// - [`DisplaySnapshot::hidden_run_label`] for reading a label row back.
    pub fn set_shown_ranges(&mut self, ranges: Vec<ShownRange>, tail_label: Option<Arc<str>>) {
        self.multi_buffer.set_shown_ranges(ranges, tail_label);
        // The cache checks layer versions, and ranges move those only once a
        // sync reads them.
        self.cached_snapshot = None;
        self.settings_generation += 1;
    }

    /// Show the whole buffer again.
    ///
    /// As with [`Self::set_shown_ranges`], a custom block placed before the
    /// change falls to the first row.
    pub fn clear_shown_ranges(&mut self) {
        if !self.multi_buffer.shows_ranges() {
            return;
        }
        self.multi_buffer.clear_shown_ranges();
        self.cached_snapshot = None;
        self.settings_generation += 1;
    }

    /// Whether ranges are set, counting a set whose rows were all deleted.
    pub fn shows_ranges(&self) -> bool {
        self.multi_buffer.shows_ranges()
    }

    pub fn highlight_text(
        &mut self,
        key: HighlightKey,
        ranges: Vec<Range<Anchor>>,
        style: HighlightStyle,
    ) {
        let sorted_ranges = {
            let buffer_snapshot = self.multi_buffer.snapshot();
            let starts: Vec<Anchor> = ranges.iter().map(|range| range.start).collect();

            let mut by_start: Vec<(usize, Range<Anchor>)> = buffer_snapshot
                .resolve_anchors_batch(&starts)
                .into_iter()
                .zip(ranges)
                .collect();
            by_start.sort_by_key(|(start, _)| *start);

            by_start.into_iter().map(|(_, range)| range).collect()
        };

        Arc::make_mut(&mut self.text_highlights).insert(key, Arc::new((style, sorted_ranges)));
        self.highlights_dirty = true;
        self.settings_generation += 1;
    }

    /// Remove `key`'s ranges, reporting whether anything was there to remove.
    ///
    /// Absent keys cost nothing. Every snapshot holds a clone of the text
    /// highlight map, so taking a mutable borrow of it deep-clones, and the
    /// callers that run per cursor motion mostly have nothing to clear.
    pub fn clear_highlights(&mut self, key: HighlightKey) -> bool {
        let mut cleared = false;
        if self.text_highlights.contains_key(&key) {
            cleared = Arc::make_mut(&mut self.text_highlights)
                .remove(&key)
                .is_some();
        }

        if self.inlay_highlights.contains_key(&key) {
            cleared |= Arc::make_mut(&mut self.inlay_highlights)
                .remove(&key)
                .is_some();
        }

        if cleared {
            self.highlights_dirty = true;
            self.settings_generation += 1;
        }
        cleared
    }

    pub fn set_semantic_token_highlights(
        &mut self,
        buffer_id: BufferId,
        tokens: Arc<[SemanticTokenHighlight]>,
        interner: Arc<HighlightStyleInterner>,
    ) {
        let channel = self.batched_token_channel(tokens, interner);
        self.set_semantic_token_channel(buffer_id, channel, true);
    }

    /// Build a token channel, resolving every token end in one batch.
    ///
    /// The channel's search index is an argmax over resolved ends, so building
    /// it needs each end's offset. Taken one at a time that is a root descent
    /// per token, which is what makes installing a large file's tokens
    /// expensive.
    fn batched_token_channel(
        &self,
        tokens: Arc<[SemanticTokenHighlight]>,
        interner: Arc<HighlightStyleInterner>,
    ) -> BufferSemanticTokens {
        let snapshot = self.multi_buffer.snapshot();
        let ends: Vec<Anchor> = tokens.iter().map(|token| token.range.end).collect();
        let resolved = snapshot.resolve_anchors_batch(&ends);

        BufferSemanticTokens::with_resolved_ends(tokens, interner, &resolved)
    }

    /// Install a channel the caller already built.
    ///
    /// The parse pipeline builds one channel per buffer and installs that same
    /// value into every editor viewing it, rather than having each editor
    /// rebuild it from the token list. Building it costs a resolve per token,
    /// so the rebuild was paid once per editor per keystroke.
    ///
    /// `restyled` false is the caller's word that `channel` paints exactly what
    /// the installed channel paints and indexes every token the same way. The
    /// install then moves nothing a cache compares, so the paint version and
    /// each editor's [`CachedHighlightEndpoints`] stay as they are, and only
    /// the snapshot's highlights switch to the new channel.
    pub fn set_semantic_token_channel(
        &mut self,
        buffer_id: BufferId,
        channel: BufferSemanticTokens,
        restyled: bool,
    ) {
        Arc::make_mut(&mut self.semantic_token_highlights).insert(buffer_id, channel);
        self.highlights_dirty = true;
        if restyled {
            self.settings_generation += 1;
        }
    }

    pub fn invalidate_semantic_highlights(&mut self, buffer_id: BufferId) {
        Arc::make_mut(&mut self.semantic_token_highlights).remove(&buffer_id);
        self.highlights_dirty = true;
        self.settings_generation += 1;
    }

    /// Install LSP semantic tokens for `buffer_id`, as the channel the caller
    /// already built. They render on a higher layer than the tree-sitter tokens
    /// set by [`Self::set_semantic_token_highlights`], so their styles merge
    /// over the syntactic baseline.
    ///
    /// The semantic-tokens pump builds one channel per reply and installs that
    /// same value into every editor viewing the buffer, the way the parse
    /// pipeline does for its own channel. Building it resolves every token end,
    /// so a rebuild per editor is milliseconds of the turn that paints.
    pub fn set_lsp_token_channel(&mut self, buffer_id: BufferId, channel: BufferSemanticTokens) {
        Arc::make_mut(&mut self.lsp_token_highlights).insert(buffer_id, channel);
        self.highlights_dirty = true;
        self.settings_generation += 1;
    }

    /// Re-resolve every retained token channel through `interner`.
    ///
    /// Style ids are stable across themes, so a theme switch changes what a
    /// token paints as without changing which scope it names. This recolors
    /// tokens already on screen with no reparse and no fresh LSP request.
    ///
    /// The swap moves the settings generation, because
    /// [`CachedHighlightEndpoints`] bakes a resolved style into each endpoint
    /// and checks the tree-sitter channels against that generation alone, not
    /// their `Arc` pointer.
    pub fn swap_style_interner(&mut self, interner: &Arc<HighlightStyleInterner>) {
        let reintern = |channels: &SemanticTokensHighlights| -> SemanticTokensHighlights {
            Arc::new(
                channels
                    .iter()
                    .map(|(id, channel)| (*id, channel.with_interner(interner.clone())))
                    .collect(),
            )
        };

        self.semantic_token_highlights = reintern(&self.semantic_token_highlights);
        self.lsp_token_highlights = reintern(&self.lsp_token_highlights);
        self.highlights_dirty = true;
        self.settings_generation += 1;
    }

    pub fn highlight_inlays(
        &mut self,
        key: HighlightKey,
        highlights: Vec<InlayHighlight>,
        style: HighlightStyle,
    ) {
        let entry = Arc::make_mut(&mut self.inlay_highlights)
            .entry(key)
            .or_default();
        for highlight in highlights {
            entry.insert(highlight.inlay, (style.clone(), highlight));
        }
        self.highlights_dirty = true;
    }

    /// Remove the inlays named by `remove` and add `insert` (each an anchor
    /// position, display text, and kind), returning the ids of the added
    /// inlays. A full replace passes the prior ids as `remove`.
    ///
    /// Syncs the display layers on both sides of the splice, so the added
    /// inlays are placed before control returns. [`InlayMap`] resolves a
    /// splice against the buffer as it stands and can only place those offsets
    /// while its own text still reads the same, so a splice left unsynced is
    /// stranded by the next edit and costs a rebuild of every row.
    pub fn splice_inlays(
        &mut self,
        remove: Vec<InlayId>,
        insert: Vec<(Anchor, String, InlayKind)>,
    ) -> Vec<InlayId> {
        // Brings the layers to the version the splice below resolves against.
        // Costs a refcount bump when they are already there, which is the usual
        // case, since a caller needs a snapshot to anchor the inlays it passes.
        self.snapshot();

        let ids = {
            let buffer_snapshot = self.layer_buffer_snapshot();
            self.inlay_map.splice(&buffer_snapshot, remove, insert)
        };

        // The splice bumped the inlay version, so this re-syncs rather than
        // being served the snapshot the call above cached.
        self.snapshot();
        ids
    }

    /// Add `creases` and return their ids in the order of their starts.
    ///
    /// A call that adds any moves the paint version one step, since a gutter
    /// draws a fold arrow on the first line of each crease.
    pub fn insert_creases(
        &mut self,
        creases: impl IntoIterator<Item = Crease<Anchor>>,
    ) -> Vec<CreaseId> {
        self.splice_creases([], creases)
    }

    /// Drop the creases `ids` holds.
    ///
    /// A call that drops any moves the paint version one step, as
    /// [`Self::insert_creases`] does.
    pub fn remove_creases(&mut self, ids: impl IntoIterator<Item = CreaseId>) {
        self.splice_creases(ids, []);
    }

    pub fn set_lsp_folding_ranges(&mut self, buffer_id: BufferId, ranges: FoldingRanges) {
        // A server re-answers on every settled edit, and its answer for a file
        // nobody restructured is the one already installed. Reinstalling it
        // rewrites the crease list twice, hands every crease a fresh id, and
        // bumps settings_generation, which throws away every highlight
        // endpoint cache with it.
        if self.lsp_folding_signature.get(&buffer_id) == Some(&ranges) {
            return;
        }

        let old_ids = self
            .lsp_folding_crease_ids
            .remove(&buffer_id)
            .unwrap_or_default();
        let signature = ranges.clone();
        let creases = ranges.into_iter().map(|(range, collapsed_text)| {
            Crease::inline(
                range,
                FoldPlaceholder {
                    text: Arc::from("..."),
                    collapsed_text: collapsed_text.as_deref().and_then(on_one_row),
                    ..Default::default()
                },
            )
        });
        let ids = self.splice_creases(old_ids, creases);
        self.lsp_folding_crease_ids.insert(buffer_id, ids);
        self.lsp_folding_signature.insert(buffer_id, signature);
    }

    /// Drop the creases `remove` holds, add `insert`, and return the added
    /// creases' ids in the order of their starts.
    ///
    /// A splice that changed the list moves the settings generation one step
    /// however much it changed, so a setter that replaces a set of creases
    /// counts as one change.
    fn splice_creases(
        &mut self,
        remove: impl IntoIterator<Item = CreaseId>,
        insert: impl IntoIterator<Item = Crease<Anchor>>,
    ) -> Vec<CreaseId> {
        let removed = self.crease_map.remove(remove);
        let ids = {
            let buffer_snapshot = self.multi_buffer.snapshot();
            let resolve = |a: &Anchor| buffer_snapshot.resolve_anchor(a);
            self.crease_map.insert(insert, &resolve)
        };

        // A crease change alters the crease snapshot without touching buffer,
        // fold, or inlay versions, so the cached snapshot must be dropped
        // explicitly or the new creases stay invisible.
        if !removed.is_empty() || !ids.is_empty() {
            self.cached_snapshot = None;
            self.settings_generation += 1;
        }
        ids
    }

    /// Bring the installed deleted-line blocks in line with `signature`,
    /// keeping the blocks already standing for each hunk that survived.
    ///
    /// Most refreshes change one hunk out of many. Replacing the whole set marks
    /// every one of their rows for rebuild and hands back fresh ids for blocks
    /// that never moved.
    ///
    /// A hunk's blocks, one per base line, stand or go together. They go in at
    /// the rows of the diff, and [`BlockMap::place_diff_blocks`] moves them to
    /// the live ones.
    fn resplice_diff_blocks(
        &mut self,
        signature: Vec<DeletedBlockKey>,
        diff_map: Option<&DiffMap>,
        wrap: Option<WrapGeometry>,
        live_rows: &dyn Fn(u32) -> u32,
    ) {
        let mut standing: HashMap<DeletedBlockKey, Vec<CustomBlockId>> = self
            .inserted_diff_block_signature
            .drain(..)
            .zip(self.inserted_diff_block_ids.drain(..))
            .collect();

        // Built in the same order as the signature, since both walk one filtered
        // pass over the hunks.
        let groups = match diff_map.filter(|_| self.show_deleted_blocks) {
            Some(dm) => dm.deleted_blocks(self.pair_modified_hunks, wrap, live_rows),
            None => Vec::new(),
        };

        let mut ids: Vec<Option<Vec<CustomBlockId>>> = Vec::with_capacity(signature.len());
        let mut fresh_props = Vec::new();
        let mut fresh_slots = Vec::new();
        for (slot, key) in signature.iter().enumerate() {
            match standing.remove(key) {
                Some(group) => ids.push(Some(group)),
                None => {
                    ids.push(None);
                    fresh_slots.push((slot, groups[slot].len()));
                    fresh_props.extend(groups[slot].iter().cloned());
                },
            }
        }

        self.block_map
            .remove(&standing.into_values().flatten().collect());
        let mut inserted = self.block_map.insert(fresh_props).into_iter();
        for (slot, len) in fresh_slots {
            ids[slot] = Some(inserted.by_ref().take(len).collect());
        }

        self.inserted_diff_block_ids = ids.into_iter().flatten().collect();
        self.inserted_diff_block_signature = signature;
    }

    /// Sync the layers up to wrapping, and everything that sync produced which
    /// a caller with more to do against the same text would otherwise rebuild.
    pub fn sync_through_wrap(&mut self) -> WrapSync {
        let previous = self.last_buffer_snapshot.take();
        let buffer_snapshot = self.multi_buffer.layer_snapshot(previous.as_ref());
        let since_version = self.last_buffer_version;

        // A change of shown ranges replaces the layers' text with no edit to say
        // so, and a whole snapshot taken after shown ranges answers real offsets
        // the layers never held. Either way every offset a layer keeps is void,
        // so the text is replaced whole and the layers re-sort what they hold.
        let buffer_edits = match &previous {
            Some(previous) if previous.shown_table_id() != buffer_snapshot.shown_table_id() => {
                self.inlay_map.rebuild_order();
                self.fold_map.rebuild_order();
                Patch::new(vec![stoat_text::patch::Edit {
                    old: 0..previous.rope().len(),
                    new: 0..buffer_snapshot.rope().len(),
                }])
            },
            _ => buffer_snapshot.edits_since(since_version),
        };
        let buffer_row_edits = match previous {
            Some(previous) => buffer_row_patch(&buffer_edits, &previous, &buffer_snapshot),
            None => Patch::empty(),
        };

        self.last_buffer_version = buffer_snapshot.version();
        self.last_buffer_snapshot = Some(buffer_snapshot.clone());

        let (inlay_snapshot, inlay_edits) =
            self.inlay_map.sync(buffer_snapshot.clone(), &buffer_edits);
        let (fold_snapshot, fold_edits) = self.fold_map.sync(
            inlay_snapshot,
            &inlay_edits,
            Some((&buffer_edits, since_version)),
        );
        let (tab_snapshot, tab_edits) = self.tab_map.sync(fold_snapshot, fold_edits);
        let (wrap_snapshot, wrap_edits) = self.wrap_map.sync(tab_snapshot, &tab_edits);

        WrapSync {
            snapshot: wrap_snapshot,
            wrap_edits,
            buffer_row_edits,
            buffer_snapshot,
        }
    }

    /// The buffer as it stands now, without syncing the display layers.
    ///
    /// For a caller whose question is buffer-level -- where an anchor resolves,
    /// how many lines there are -- and so needs none of the fold, wrap, or block
    /// mapping a [`DisplaySnapshot`] carries. Costs a few refcount bumps against
    /// [`Self::snapshot`]'s wrap sync, and answers about the current buffer
    /// rather than the one the display layers were last synced against. It is
    /// the whole buffer whatever ranges show.
    pub fn buffer_snapshot(&self) -> MultiBufferSnapshot {
        self.multi_buffer.snapshot()
    }

    /// The buffer as the layers read it now, the joined text of the shown
    /// ranges while ranges show.
    ///
    /// The fold and inlay layers order what they hold by offsets into this
    /// text, so a mutator placing an anchor among them resolves it here, though
    /// it makes the anchor from the whole buffer.
    fn layer_buffer_snapshot(&self) -> MultiBufferSnapshot {
        self.multi_buffer
            .layer_snapshot(self.last_buffer_snapshot.as_ref())
    }

    /// The display row count as of the buffer, its diff map, and every layer
    /// now, as a fresh [`Self::snapshot`] counts it.
    ///
    /// When no layer moved since the last sync, the count comes from the
    /// cached snapshot with no clone, so a caller that wants the count alone
    /// pays for the version checks and nothing more.
    pub fn line_count(&mut self) -> u32 {
        if self.cache_current()
            && let Some(cached) = &self.cached_snapshot
        {
            return cached.line_count();
        }
        self.snapshot().line_count()
    }

    pub fn snapshot(&mut self) -> DisplaySnapshot {
        let highlights_dirty = mem::take(&mut self.highlights_dirty);
        if self.cache_current()
            && let Some(cached) = self.cached_snapshot.clone()
        {
            // Highlights are the one thing a snapshot carries that no layer's
            // geometry depends on, so a change to them is answered by rewriting
            // those fields on the cached snapshot. A parse installs a token
            // channel per keystroke, and rebuilding five layers to receive an
            // Arc is what that used to cost.
            if !highlights_dirty {
                return cached;
            }
            let mut refreshed = cached;
            self.refresh_highlights(&mut refreshed);
            self.cached_snapshot = Some(refreshed.clone());
            return refreshed;
        }

        let WrapSync {
            snapshot: wrap_snapshot,
            wrap_edits,
            buffer_row_edits,
            buffer_snapshot,
        } = self.sync_through_wrap();
        let diff_map = buffer_snapshot.diff_map.clone();
        let diff_version = diff_map.as_ref().map(|dm| dm.version()).unwrap_or(0);
        // The width the synced rows actually wrap at, which lags the wanted
        // width while a deferred rewrap runs. Base lines break at the same
        // width as the live rows beside them, and the landing rewrap moves it.
        let wrap = WrapGeometry::of(&wrap_snapshot);
        // A deleted-line block stands on a whole-file row, which is some other
        // text in the joined rows of shown ranges.
        let show_deleted_blocks = self.show_deleted_blocks && !buffer_snapshot.shows_ranges();
        let drift = match &diff_map {
            Some(dm) if show_deleted_blocks => dm.drift(&buffer_snapshot),
            _ => TextDrift::default(),
        };
        let fold_version = wrap_snapshot.tab_snapshot().fold_snapshot().version();
        self.block_map.carry_block_placements(&buffer_row_edits);

        // A rewrap changes how many rows a paired live line takes, and with it
        // where the base line beside it overflows, while no hunk moves.
        if diff_version != self.last_diff_version
            || show_deleted_blocks != self.last_show_deleted_blocks
            || self.pair_modified_hunks != self.last_pair_modified_hunks
            || wrap != self.last_wrap_geometry
            || !drift.agrees_with(&self.last_drift, iter::empty())
            || fold_version != self.last_fold_version
            || wrap_rows_moved(&wrap_edits, &buffer_row_edits)
        {
            let pair_modified = self.pair_modified_hunks;
            // A base line paired with a row that went shows nowhere in two
            // columns, so no part of it overflows. One column blocks the line all
            // the same.
            let live_rows = |row| match drift.later_row(row) {
                Some(row) => live_line_rows(&wrap_snapshot, row),
                None if pair_modified => u32::MAX,
                None => 1,
            };
            let signature = if show_deleted_blocks {
                diff_map
                    .as_ref()
                    .map(|dm| {
                        dm.deleted_block_signature(self.pair_modified_hunks, wrap, &live_rows)
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };

            // A recompute that found the same hunks yields the same blocks, and
            // re-splicing them only mints new ids for identical content while
            // forcing the transform tree to be patched around them.
            if signature != self.inserted_diff_block_signature {
                let diff_map = diff_map.as_ref().filter(|_| show_deleted_blocks);
                self.resplice_diff_blocks(signature, diff_map, wrap, &live_rows);
            }

            self.last_diff_version = diff_version;
            self.last_show_deleted_blocks = show_deleted_blocks;
            self.last_pair_modified_hunks = self.pair_modified_hunks;
            self.last_wrap_geometry = wrap;
            self.last_fold_version = fold_version;
        }
        self.block_map.place_diff_blocks(&drift);
        self.last_drift = drift;
        self.place_hidden_runs(&buffer_snapshot);
        let block_snapshot = self.block_map.sync(wrap_snapshot, &wrap_edits);

        let snapshot = DisplaySnapshot {
            whole: buffer_snapshot
                .shows_ranges()
                .then(|| Arc::new(buffer_snapshot.whole())),
            block_snapshot,
            diff_map,
            pairs_modified_hunks: self.pair_modified_hunks,
            text_highlights: self.text_highlights.clone(),
            semantic_token_highlights: self.semantic_token_highlights.clone(),
            lsp_token_highlights: self.lsp_token_highlights.clone(),
            inlay_highlights: self.inlay_highlights.clone(),
            crease_snapshot: self.crease_map.snapshot(),
            fold_placeholder: FoldPlaceholder::default(),
            masked: self.masked,
            syntax_highlighting: self.syntax_highlighting,
            clip_at_line_ends: self.clip_at_line_ends,
            diagnostics_max_severity: self.diagnostics_max_severity,
            gutter_numbering: self.gutter_numbering,
            settings_generation: self.settings_generation,
            hidden_runs: self.hidden_runs.clone(),
        };
        self.cached_snapshot = Some(snapshot.clone());
        snapshot
    }

    /// Place a hidden-run row for each label of `buffer_snapshot`'s shown
    /// ranges, unless the rows standing were placed for its table.
    ///
    /// The rows are placed on the text the edit produced, so they go in after
    /// the standing blocks were carried over that edit.
    fn place_hidden_runs(&mut self, buffer_snapshot: &MultiBufferSnapshot) {
        let table = buffer_snapshot.shown_table_id();
        if table == self.hidden_run_table {
            return;
        }
        self.hidden_run_table = table;

        self.block_map
            .remove(&self.hidden_runs.keys().copied().collect());

        let (placements, labels): (Vec<_>, Vec<_>) =
            buffer_snapshot.shown_labels().into_iter().unzip();
        let blocks = placements
            .into_iter()
            .map(|placement| {
                BlockProperties::from_text(placement, vec![String::new()], BlockStyle::Fixed)
            })
            .collect();
        let ids = self.block_map.insert(blocks);
        self.hidden_runs = Arc::new(ids.into_iter().zip(labels).collect());
    }

    /// Rewrite `snapshot`'s highlight fields from the current ones.
    ///
    /// These are exactly the fields the construction above reads off `self`
    /// rather than off a layer, which is what makes them safe to replace on a
    /// snapshot whose geometry is still current. The two lists have to agree, so
    /// a field added to one belongs in the other.
    fn refresh_highlights(&self, snapshot: &mut DisplaySnapshot) {
        snapshot.text_highlights = self.text_highlights.clone();
        snapshot.semantic_token_highlights = self.semantic_token_highlights.clone();
        snapshot.lsp_token_highlights = self.lsp_token_highlights.clone();
        snapshot.inlay_highlights = self.inlay_highlights.clone();
        snapshot.syntax_highlighting = self.syntax_highlighting;
        snapshot.settings_generation = self.settings_generation;
    }

    /// Whether the cached snapshot still answers for the buffer, its diff map,
    /// and every layer, which lets [`Self::snapshot`] and
    /// [`Self::line_count`] read it with no sync.
    fn cache_current(&self) -> bool {
        // A settled background rewrap moves none of these versions. The check
        // fails while a rewrap is out, so the next sync lands the rewrap, and
        // the cache does not keep the interpolated wrap.
        self.multi_buffer.buffer_version() == self.last_buffer_version
            && self.multi_buffer.diff_version() == self.last_diff_version
            && self.fold_map.version_unchanged()
            && self.inlay_map.version_unchanged()
            && !self.wrap_map.background_pending()
    }
}

#[derive(Clone)]
pub struct DisplaySnapshot {
    /// The whole buffer, kept beside the layers while they read the joined
    /// rows of shown ranges, and `None` while they read the whole buffer.
    whole: Option<Arc<MultiBufferSnapshot>>,
    block_snapshot: BlockSnapshot,
    diff_map: Option<DiffMap>,
    text_highlights: TextHighlights,
    semantic_token_highlights: SemanticTokensHighlights,
    lsp_token_highlights: SemanticTokensHighlights,
    inlay_highlights: Arc<InlayHighlights>,
    crease_snapshot: CreaseSnapshot,
    fold_placeholder: FoldPlaceholder,
    masked: bool,
    syntax_highlighting: bool,
    clip_at_line_ends: bool,
    diagnostics_max_severity: Option<DiagnosticSeverity>,
    gutter_numbering: GutterNumbering,
    settings_generation: u64,
    /// The label of each hidden-run row, by the block standing for it.
    hidden_runs: Arc<HashMap<CustomBlockId, Arc<str>>>,
    /// What [`DisplayMap::pair_modified_hunks`] said when these blocks were
    /// spliced, so the paint reads the same answer the block set was built
    /// from rather than re-deriving it.
    pairs_modified_hunks: bool,
}

/// Everything that decides a snapshot's painted text, gathered so two frames
/// can be compared in one step.
///
/// Only equality is defined, along with the hash that agrees with it for a
/// cache keyed on a single scalar. There is no sense in which one of these is
/// later than another, since the parts count different things, so ordering is
/// left out rather than left to be misread.
/// The [`Default`] is what a freshly built map answers with, before any layer
/// has synced or any setter has fired.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PaintVersion {
    fold: usize,
    inlay: usize,
    wrap: u64,
    block: u64,
    settings: u64,
}

impl DisplaySnapshot {
    pub fn version(&self) -> usize {
        self.fold_snapshot().version()
    }

    /// What a pane cache compares to decide whether it may reuse its cells.
    ///
    /// Two snapshots of the same buffer version sharing this paint the same
    /// text. That is the direction a cache needs, and it holds because every
    /// layer between the buffer and the screen contributes its own count, along
    /// with the settings no layer sees.
    ///
    /// The converse is weaker. Several of the parts move on work that changed
    /// no visible row, so an unequal pair may still paint the same, costing a
    /// repaint rather than a wrong frame.
    ///
    /// The buffer version is not folded in, because a caller comparing frames
    /// already holds it, and burying it here would hide which half of the
    /// condition failed.
    pub fn paint_version(&self) -> PaintVersion {
        PaintVersion {
            fold: self.fold_snapshot().version(),
            inlay: self.inlay_snapshot().inlay_version,
            wrap: self.block_snapshot.wrap_snapshot().version(),
            block: self.block_snapshot.version(),
            settings: self.settings_generation,
        }
    }

    pub fn tab_snapshot(&self) -> &TabSnapshot {
        self.block_snapshot.wrap_snapshot().tab_snapshot()
    }

    pub fn fold_snapshot(&self) -> &FoldSnapshot {
        self.tab_snapshot().fold_snapshot()
    }

    pub fn inlay_snapshot(&self) -> &InlaySnapshot {
        self.fold_snapshot().inlay_snapshot()
    }

    pub fn fold_placeholder(&self) -> &FoldPlaceholder {
        &self.fold_placeholder
    }

    pub fn chunk_renderer_at_fold_point(&self, fold_point: FoldPoint) -> Option<ChunkRenderer> {
        self.fold_snapshot()
            .fold_id_at_point(fold_point)
            .map(|id| ChunkRenderer {
                id: ChunkRendererId::Fold(id.0),
            })
    }

    pub fn crease_snapshot(&self) -> &CreaseSnapshot {
        &self.crease_snapshot
    }

    pub fn text_highlights(&self) -> &TextHighlights {
        &self.text_highlights
    }

    pub fn semantic_token_highlights(&self) -> &SemanticTokensHighlights {
        &self.semantic_token_highlights
    }

    pub fn lsp_token_highlights(&self) -> &SemanticTokensHighlights {
        &self.lsp_token_highlights
    }

    /// The inlay highlights, as the shared handle rather than the map behind
    /// it. Two snapshots taken without an intervening highlight change hold the
    /// same allocation, which is what a caller comparing them is asking about.
    pub fn inlay_highlights(&self) -> &Arc<InlayHighlights> {
        &self.inlay_highlights
    }

    /// Whether this snapshot's editor paints syntax color.
    ///
    /// The snapshot already withholds its own token highlights when this is
    /// off. A caller reads the flag itself only for coloring that comes from
    /// somewhere else, as the diff view's base column does.
    pub fn syntax_highlighting(&self) -> bool {
        self.syntax_highlighting
    }

    pub fn is_masked(&self) -> bool {
        self.masked
    }

    pub fn wrap_snapshot(&self) -> &WrapSnapshot {
        self.block_snapshot.wrap_snapshot()
    }

    /// The buffer this snapshot displays, whole.
    ///
    /// Shown ranges leave it holding every row, so a write, a search, or an LSP
    /// position reads the real file.
    pub fn buffer_snapshot(&self) -> &MultiBufferSnapshot {
        self.whole.as_deref().unwrap_or_else(|| self.layer())
    }

    /// The buffer as the layers read it, the joined rows of the shown ranges
    /// while ranges show.
    fn layer(&self) -> &MultiBufferSnapshot {
        self.block_snapshot.buffer_snapshot()
    }

    /// Where real `point` stands in the layers' text.
    ///
    /// A point on a hidden row stands at the start of the next shown range in
    /// real order, or at the end of the previous one when none follows.
    fn to_layer(&self, point: Point) -> Point {
        if self.whole.is_none() {
            return point;
        }

        let layer = self.layer();
        let row = layer.nearest_layer_row(point.row);
        match layer.real_row(row).cmp(&point.row) {
            Ordering::Equal => Point::new(row, point.column),
            Ordering::Greater => Point::new(row, 0),
            Ordering::Less => Point::new(row, layer.rope().line_len(row)),
        }
    }

    /// The real point that `point` of the layers' text shows.
    fn to_real(&self, point: Point) -> Point {
        if self.whole.is_none() {
            return point;
        }
        Point::new(self.layer().real_row(point.row), point.column)
    }

    /// Whether this snapshot shows chosen ranges of its buffer in place of the
    /// whole of it.
    pub fn shows_ranges(&self) -> bool {
        self.whole.is_some()
    }

    /// The row of the layers' text that shows real row `buffer_row`, or `None`
    /// for a hidden row.
    ///
    /// The fold and inlay layers count rows of that text, so a caller reading
    /// them by row converts first.
    pub fn layer_row(&self, buffer_row: u32) -> Option<u32> {
        self.layer().layer_row(buffer_row)
    }

    /// The shown range holding real offset `offset`, as its index in list
    /// order, or `None` for an offset on a hidden row.
    ///
    /// A range holds the cell past its last row, the newline ending that row or
    /// the end of the text, so every cell a block cursor on a shown row covers
    /// has a range. With no ranges shown the whole buffer is range 0.
    pub fn shown_slot(&self, offset: usize) -> Option<usize> {
        self.layer().shown_slot(offset)
    }

    /// The real bytes of the shown range at list index `slot`, from the start
    /// of its first row through the newline ending its last row when one does.
    ///
    /// `slot` must be below [`Self::shown_slot_count`].
    pub fn shown_slot_range(&self, slot: usize) -> Range<usize> {
        self.layer().shown_slot_range(slot)
    }

    /// How many ranges show, the whole buffer counting as one when no ranges
    /// show.
    pub fn shown_slot_count(&self) -> usize {
        self.layer().shown_slot_count()
    }

    /// Whether both ends of `range` stand in one shown range, as a fold over
    /// `range` needs to draw.
    ///
    /// A fold with an end on a hidden row, or one that reaches from one shown
    /// range into another, draws nothing until the ranges clear. With no ranges
    /// shown every span answers true.
    ///
    /// [`Self::buffer_snapshot`] holds the whole buffer whatever ranges show,
    /// so [`MultiBufferSnapshot::shows_span`] answers true there for any span.
    pub fn shows_span(&self, range: &Range<Anchor>) -> bool {
        self.layer().shows_span(range)
    }

    /// The label display row `display_row` draws, when it is the row standing
    /// for a run of rows the shown ranges hide.
    ///
    /// `None` for a row of text and for every other block row.
    pub fn hidden_run_label(&self, display_row: u32) -> Option<&str> {
        if self.hidden_runs.is_empty() {
            return None;
        }
        match self.block_snapshot.classify_row(display_row) {
            BlockRowKind::Block { block, .. } => {
                self.hidden_runs.get(&block.0.id).map(|label| &**label)
            },
            BlockRowKind::BufferRow { .. } => None,
        }
    }

    /// The real bytes display rows `rows` show, one range per run of them
    /// inside one shown range, in display order.
    ///
    /// Each range runs from the start of its first row to the start of the
    /// real row after its last, so it holds that row's newline. A row a block
    /// draws counts from the first buffer row below it, since a block holds no
    /// buffer bytes. With no ranges shown this is the one range from the start
    /// of the first row to the start of the row after the last.
    pub fn shown_byte_ranges(&self, rows: Range<u32>) -> Vec<Range<usize>> {
        let layer = self.layer();
        let row_offset = |row: u32| {
            let point = self.block_snapshot.row_start_at_or_after(row)?;
            Some(layer.rope().point_to_offset(point))
        };
        layer.real_byte_ranges(row_offset(rows.start), row_offset(rows.end))
    }

    pub fn chunks(&self, display_rows: Range<u32>, highlights: Highlights<'_>) -> BlockChunks<'_> {
        let byte_range = self
            .block_snapshot
            .row_range_to_buffer_byte_range(display_rows.clone());
        let endpoints = self.build_endpoints(highlights, byte_range);
        self.block_snapshot.chunks(display_rows, endpoints)
    }

    /// The semantic-token highlights (tree-sitter coloring) to feed the
    /// endpoint builder, or `None` when syntax highlighting is off for this
    /// editor. Withholding them is what suppresses the coloring. The endpoint
    /// cache keys on the collection's pointer, so `None` versus `Some`
    /// invalidates it across a toggle.
    fn syntax_token_highlights(&self) -> Option<&SemanticTokensHighlights> {
        self.syntax_highlighting
            .then_some(&self.semantic_token_highlights)
    }

    /// LSP semantic tokens gated on the same syntax-highlighting toggle as
    /// [`Self::syntax_token_highlights`], since both are semantic coloring.
    fn lsp_syntax_token_highlights(&self) -> Option<&SemanticTokensHighlights> {
        self.syntax_highlighting
            .then_some(&self.lsp_token_highlights)
    }

    pub fn highlighted_chunks(&self, display_rows: Range<u32>) -> BlockChunks<'_> {
        let endpoints = self.highlighted_endpoints(display_rows.clone());
        self.highlighted_chunks_with_endpoints(display_rows, endpoints)
    }

    /// Resolve the syntax-highlight endpoints spanning `display_rows` in one
    /// pass.
    ///
    /// A caller painting a range row by row builds these once and hands each row
    /// the shared set through [`Self::highlighted_chunks_with_endpoints`],
    /// rather than rebuilding them per row.
    pub fn highlighted_endpoints(
        &self,
        display_rows: Range<u32>,
    ) -> Arc<highlights::HighlightEndpoints> {
        let highlights = Highlights {
            text_highlights: Some(&self.text_highlights),
            inlay_highlights: Some(self.inlay_highlights.as_ref()),
            semantic_token_highlights: self.syntax_token_highlights(),
            lsp_token_highlights: self.lsp_syntax_token_highlights(),
        };
        let byte_range = self
            .block_snapshot
            .row_range_to_buffer_byte_range(display_rows);
        self.build_endpoints(highlights, byte_range)
    }

    /// Like [`Self::highlighted_endpoints`] but memoizes the result in `cache`,
    /// rebuilding only when the buffer version, the identity of a highlight
    /// collection, or the byte range changes.
    ///
    /// A repaint that changed none of those, which is what a cursor blink or a
    /// glide frame is, gets the previous resolve back rather than walking the
    /// highlight maps again.
    pub fn highlighted_endpoints_cached(
        &self,
        display_rows: Range<u32>,
        cache: &mut Option<CachedHighlightEndpoints>,
    ) -> Arc<highlights::HighlightEndpoints> {
        let highlights = Highlights {
            text_highlights: Some(&self.text_highlights),
            inlay_highlights: Some(self.inlay_highlights.as_ref()),
            semantic_token_highlights: self.syntax_token_highlights(),
            lsp_token_highlights: self.lsp_syntax_token_highlights(),
        };
        let byte_range = self
            .block_snapshot
            .row_range_to_buffer_byte_range(display_rows);
        self.build_endpoints_cached(highlights, byte_range, cache)
    }

    /// Chunk `display_rows` using endpoints already resolved by
    /// [`Self::highlighted_endpoints`], skipping the per-call endpoint build.
    ///
    /// Endpoints spanning a wider range than `display_rows` are valid because
    /// the returned [`block_map::BlockChunks`] seeks the endpoints intersecting
    /// each row, so one set built for a viewport paints any single row within it.
    pub fn highlighted_chunks_with_endpoints(
        &self,
        display_rows: Range<u32>,
        endpoints: Arc<highlights::HighlightEndpoints>,
    ) -> BlockChunks<'_> {
        self.block_snapshot.chunks(display_rows, endpoints)
    }

    /// The buffer byte offset display row `row` starts at, when it has one.
    ///
    /// `None` for a row belonging to a block, which shows text the buffer does
    /// not contain and so has no offset of its own.
    fn row_start_offset(&self, row: u32) -> Option<usize> {
        let point = self
            .block_snapshot
            .block_to_buffer(BlockPoint::new(row, 0))?;
        Some(self.layer().rope().point_to_offset(point))
    }

    /// Whether display offsets below the block layer are buffer offsets.
    ///
    /// A fold or an inlay makes the layers between renumber, and an endpoint
    /// replay measured in buffer offsets means nothing against those. Asked once
    /// by [`RowHighlightCursor`] rather than re-derived per layer per row.
    fn offsets_are_buffer_offsets(&self) -> bool {
        let fold = self
            .block_snapshot
            .wrap_snapshot()
            .tab_snapshot()
            .fold_snapshot();
        fold.fold_count() == 0 && !fold.inlay_snapshot().has_inlays()
    }

    /// Chunks for one row, resuming `cursor` rather than replaying the
    /// endpoints below the row.
    ///
    /// For a painter that walks the viewport a row at a time and cannot hold one
    /// stream open across them, because it paints other things between rows.
    /// Rows must be asked for in ascending order, which is the order such a
    /// painter visits them.
    pub fn row_chunks(&self, row: u32, cursor: &mut RowHighlightCursor) -> BlockChunks<'_> {
        let endpoints = cursor.endpoints.clone();
        let seed = cursor.seed_at(self.row_start_offset(row));
        self.block_snapshot
            .chunks_seeded(row..row + 1, endpoints, seed)
    }

    /// A replay over `endpoints` for painting this snapshot row by row.
    pub fn row_highlight_cursor(
        &self,
        endpoints: Arc<highlights::HighlightEndpoints>,
    ) -> RowHighlightCursor {
        RowHighlightCursor::new(endpoints, self.offsets_are_buffer_offsets())
    }

    /// Like [`Self::highlighted_chunks`] but memoizes the resolved endpoints in
    /// `cache`, recomputing only when the buffer version, highlight identity, or
    /// visible byte range changes.
    pub fn highlighted_chunks_cached(
        &self,
        display_rows: Range<u32>,
        cache: &mut Option<CachedHighlightEndpoints>,
    ) -> BlockChunks<'_> {
        let highlights = Highlights {
            text_highlights: Some(&self.text_highlights),
            inlay_highlights: Some(self.inlay_highlights.as_ref()),
            semantic_token_highlights: self.syntax_token_highlights(),
            lsp_token_highlights: self.lsp_syntax_token_highlights(),
        };
        let byte_range = self
            .block_snapshot
            .row_range_to_buffer_byte_range(display_rows.clone());
        let endpoints = self.build_endpoints_cached(highlights, byte_range, cache);
        self.block_snapshot.chunks(display_rows, endpoints)
    }

    fn build_endpoints(
        &self,
        highlights: Highlights<'_>,
        range: Range<usize>,
    ) -> Arc<highlights::HighlightEndpoints> {
        if let Some(whole) = &self.whole {
            return self.shown_endpoints(whole, highlights, range);
        }

        let buffer = self.layer();
        let text_highlights_ref = highlights.text_highlights.unwrap_or(&EMPTY_TEXT_HIGHLIGHTS);
        let semantic_ref = highlights.semantic_token_highlights;
        let lsp_ref = highlights.lsp_token_highlights;
        let resolve = |a: &Anchor| buffer.resolve_anchor(a);
        let resolve_batch = |a: &[Anchor]| buffer.resolve_anchors_batch(a);
        let resolver = AnchorResolver {
            one: &resolve,
            many: &resolve_batch,
        };
        let eps = highlights::create_highlight_endpoints(
            &range,
            text_highlights_ref,
            semantic_ref,
            lsp_ref,
            &resolver,
        );
        highlights::HighlightEndpoints::shared(eps)
    }

    /// Endpoint builder for [`Self::highlighted_chunks_cached`], routing through
    /// the version-keyed [`highlights::create_highlight_endpoints_cached`].
    ///
    /// While ranges show it builds afresh and empties `cache`. The cache resolves
    /// its padded window with one resolver in one offset space, and the joined
    /// text of shown ranges needs each range resolved in the file's offsets.
    fn build_endpoints_cached(
        &self,
        highlights: Highlights<'_>,
        range: Range<usize>,
        cache: &mut Option<CachedHighlightEndpoints>,
    ) -> Arc<highlights::HighlightEndpoints> {
        if let Some(whole) = &self.whole {
            *cache = None;
            return self.shown_endpoints(whole, highlights, range);
        }

        let buffer = self.layer();
        let text_highlights_ref = highlights.text_highlights.unwrap_or(&EMPTY_TEXT_HIGHLIGHTS);
        let semantic_ref = highlights.semantic_token_highlights;
        let lsp_ref = highlights.lsp_token_highlights;
        let resolve = |a: &Anchor| buffer.resolve_anchor(a);
        let resolve_batch = |a: &[Anchor]| buffer.resolve_anchors_batch(a);
        let resolver = AnchorResolver {
            one: &resolve,
            many: &resolve_batch,
        };
        let edits = cache
            .as_ref()
            .map(|cached| buffer.edits_since(cached.versions.buffer));
        highlights::create_highlight_endpoints_cached(
            HighlightVersions {
                buffer: buffer.version(),
                settings: self.settings_generation,
            },
            &range,
            text_highlights_ref,
            semantic_ref,
            lsp_ref,
            &resolver,
            edits.as_ref(),
            cache,
        )
    }

    /// [`Self::build_endpoints`] for the joined text of shown ranges.
    ///
    /// The highlight collections sit in file order and are searched by
    /// bisection, which needs offsets that rise with the anchors. The joined
    /// text's offsets fall back wherever a range shows out of file order, so each
    /// range resolves through `whole` in the file's offsets and moves to where
    /// the joined text holds it.
    fn shown_endpoints(
        &self,
        whole: &MultiBufferSnapshot,
        highlights: Highlights<'_>,
        range: Range<usize>,
    ) -> Arc<highlights::HighlightEndpoints> {
        let resolve = |a: &Anchor| whole.resolve_anchor(a);
        let resolve_batch = |a: &[Anchor]| whole.resolve_anchors_batch(a);
        let resolver = AnchorResolver {
            one: &resolve,
            many: &resolve_batch,
        };

        let endpoints = highlights::create_shown_highlight_endpoints(
            &self.layer().shown_segments(range),
            highlights.text_highlights.unwrap_or(&EMPTY_TEXT_HIGHLIGHTS),
            highlights.semantic_token_highlights,
            highlights.lsp_token_highlights,
            &resolver,
        );
        highlights::HighlightEndpoints::shared(endpoints)
    }

    /// Whether a fold covers real row `buffer_row`.
    ///
    /// A hidden row answers false, since no fold renders on it. A value preview
    /// counts as no fold. It draws the text its row will hold once an edit
    /// lands, where a fold hides text from the reader.
    pub fn is_line_folded(&self, buffer_row: u32) -> bool {
        let Some(row) = self.layer_row(buffer_row) else {
            return false;
        };
        let inlay_point = self
            .fold_snapshot()
            .inlay_snapshot()
            .to_inlay_point(Point::new(row, 0));
        self.fold_snapshot().is_line_folded(inlay_point.row())
    }

    /// The real bytes of a fold that hides `offset` and draws nothing in their
    /// place, or `None` when no such fold holds it.
    ///
    /// A fold holds the offsets from its start up to its end, so the offset
    /// just past a hidden run answers `None`. A fold that draws a placeholder
    /// answers `None` too, as does an offset on a row the snapshot does not
    /// show.
    pub fn hidden_span_at(&self, offset: usize) -> Option<Range<usize>> {
        self.folds_holding(offset)
            .into_iter()
            .find(|fold| fold.placeholder.display_text().is_empty())
            .map(|fold| self.fold_bytes(fold))
    }

    /// The parts of the real bytes `range` that no fold hides, in the order of
    /// the text.
    ///
    /// A range with no byte in view, as an empty one has none, answers the
    /// empty part at its start where the reader still sees that place. A fold
    /// over the range that draws a placeholder hides the place. A fold that
    /// draws nothing leaves the text on either side of it touching, and hides
    /// the place only where it hides text up to the end of `range`. So a range
    /// over the blanks that a layout hides keeps its place.
    ///
    /// A value preview hides its value's bytes, since the text it draws in
    /// their place is not in the file.
    ///
    /// Both ends of `range` must stand in one shown range, since the ranges can
    /// show out of the file's order.
    ///
    /// See also:
    /// - [`Self::previews_over`] for the cells that the previews over a range take.
    pub fn unfolded_parts(&self, range: Range<usize>) -> Vec<Range<usize>> {
        if self.fold_snapshot().fold_count() == 0 {
            return vec![range];
        }

        let folds = self.folds_over(&range);
        let mut parts = Vec::new();
        let mut at = range.start;
        for (_, hidden) in &folds {
            let part = at..hidden.start.min(range.end);
            if !part.is_empty() {
                parts.push(part);
            }
            at = at.max(hidden.end);
        }
        if at < range.end {
            parts.push(at..range.end);
        }
        if !parts.is_empty() {
            return parts;
        }

        let rope = self.buffer_snapshot().rope();
        let hides_place = folds.iter().any(|(fold, hidden)| {
            let mut text = rope.chunks_in_range(hidden.start..range.end);
            !fold.placeholder.display_text().is_empty()
                || text.any(|chunk| !chunk.trim().is_empty())
        });
        if hides_place {
            return Vec::new();
        }

        let place = range.start..range.start;
        vec![place]
    }

    /// Where each value preview over the real bytes `range` draws, in the order
    /// of the text.
    ///
    /// An entry holds the real bytes of the previewed value and the display
    /// positions that the preview's text runs between. A preview under another
    /// fold draws nothing, so it stays out. The previews over an empty range
    /// are those whose value holds its offset.
    ///
    /// The end is where the preview's own text ends. The display position of
    /// the value's end can stand further on, past the line break that a layout
    /// sets between the value and a closing bracket.
    ///
    /// Both ends of `range` must stand in one shown range, as for
    /// [`Self::unfolded_parts`].
    pub fn previews_over(&self, range: Range<usize>) -> Vec<(Range<usize>, Range<DisplayPoint>)> {
        let folds = self.fold_snapshot();
        let display = |at| self.tab_to_display(self.tab_snapshot().to_tab_point(at));

        self.folds_over(&range)
            .into_iter()
            .filter(|(fold, _)| fold.placeholder.is_preview())
            .filter_map(|(fold, value)| {
                let start = folds.to_fold_point(fold.range.start, Bias::Left);
                let end = folds.to_fold_point(fold.range.end, Bias::Right);
                let draws = folds.fold_id_at_point(start) == Some(fold.id);
                draws.then(|| (value, display(start)..display(end)))
            })
            .collect()
    }

    /// The folds over the real bytes `range`, each with the bytes it hides, in
    /// the order of their starts.
    ///
    /// The folds over an empty range are those that hold its offset.
    fn folds_over(&self, range: &Range<usize>) -> Vec<(&Fold, Range<usize>)> {
        let rope = self.buffer_snapshot().rope();
        let inlay_point = |offset| {
            let point = self.to_layer(rope.offset_to_point(offset));
            self.inlay_snapshot().to_inlay_point(point)
        };
        // The offset past a newline can stand in another shown range, so the
        // range's last byte places its end.
        let last = inlay_point(range.end.max(range.start + 1) - 1);
        let end = InlayPoint::new(last.row(), last.column() + 1);

        self.fold_snapshot()
            .folds_in_range(inlay_point(range.start)..end)
            .into_iter()
            .map(|fold| (fold, self.fold_bytes(fold)))
            .collect()
    }

    /// The real start of the fold that stands for the crease that starts at
    /// real `start`, or `None` where the crease stands open.
    ///
    /// That fold starts with the crease or behind blanks at the crease's front,
    /// since text typed at a fold's start stays outside the fold. A fold that
    /// starts behind any other text of the crease leaves the crease open.
    pub fn crease_fold(&self, start: usize) -> Option<usize> {
        let blanks: usize = self
            .buffer_snapshot()
            .rope()
            .chars_at(start)
            .take_while(|c| c.is_whitespace())
            .map(char::len_utf8)
            .sum();
        let front = start..=start + blanks;

        [start, start + blanks]
            .into_iter()
            .flat_map(|at| self.placeholders_over(at))
            .find(|at| front.contains(at))
    }

    /// The real start of the outermost fold that draws its placeholder over
    /// real `offset`.
    pub fn placeholder_over(&self, offset: usize) -> Option<usize> {
        self.placeholders_over(offset).into_iter().min()
    }

    /// The real start of each fold that draws a placeholder in place of its
    /// bytes and hides real `offset`.
    ///
    /// A fold that draws nothing stays out, so a caller tells a fold the reader
    /// sees from a hidden run that begins at the same byte. A value preview
    /// stays out too, as [`Self::is_line_folded`] counts one as no fold.
    fn placeholders_over(&self, offset: usize) -> Vec<usize> {
        self.folds_holding(offset)
            .into_iter()
            .filter(|fold| {
                !fold.placeholder.is_preview() && !fold.placeholder.display_text().is_empty()
            })
            .map(|fold| self.fold_bytes(fold).start)
            .collect()
    }

    /// Each inline crease that opens on display rows `rows`, in the order of
    /// their starts.
    ///
    /// A crease's range starts just past the bracket that opens it, so a
    /// crease opens on the row that shows the character before its start.
    /// Under a layout that draws one line over many rows, that row is the one
    /// its container opens on rather than its line's first. A crease inside a
    /// fold that draws opens on the fold's row.
    ///
    /// A crease that [`Self::shows_span`] refuses opens on no row, since a fold
    /// of it would draw nothing.
    pub fn crease_rows(&self, rows: Range<u32>) -> Vec<CreaseRow> {
        let buffer = self.buffer_snapshot();
        let rope = buffer.rope();
        let offset = |anchor: &Anchor| buffer.resolve_anchor(anchor);
        let creases = self.crease_snapshot();
        self.shown_byte_ranges(rows)
            .into_iter()
            .flat_map(|bytes| creases.creases_starting_in(bytes.start + 1..bytes.end + 1, &offset))
            .filter(|crease| self.shows_span(crease.range()))
            .filter_map(|crease| match crease {
                Crease::Inline {
                    range, placeholder, ..
                } => Some((offset(&range.start)..offset(&range.end), placeholder)),
                Crease::Block { .. } => None,
            })
            .map(|(range, placeholder)| {
                let bracket = rope.offset_to_point(rope.prev_grapheme_boundary(range.start));
                CreaseRow {
                    row: self.buffer_to_display(bracket).row,
                    open: self.crease_fold(range.start).is_none(),
                    placeholder: placeholder.clone(),
                    range,
                }
            })
            .collect()
    }

    /// The real bytes of each fold whose placeholder `keep` accepts, in the
    /// order of their starts.
    ///
    /// A fold that an edit emptied answers nothing, and so does one with no
    /// place in the layers' text, such as a fold over a hidden row. Nested
    /// folds each answer their own bytes.
    pub fn fold_spans(&self, keep: impl Fn(&FoldPlaceholder) -> bool) -> Vec<Range<usize>> {
        let folds = self.fold_snapshot();
        let everything = InlayPoint::default()..folds.to_inlay_point(folds.max_point());
        let mut spans: Vec<Range<usize>> = folds
            .folds_in_range(everything)
            .into_iter()
            .filter(|fold| keep(&fold.placeholder))
            .map(|fold| self.fold_bytes(fold))
            .collect();

        // The layers hold the folds in the order they show, which shown ranges can turn
        // around.
        spans.sort_by_key(|span| span.start);
        spans
    }

    /// The real bytes `fold` hides.
    pub fn fold_bytes(&self, fold: &Fold) -> Range<usize> {
        let rope = self.buffer_snapshot().rope();
        let offset = |point| {
            let point = self.inlay_snapshot().to_buffer_point(point);
            rope.point_to_offset(self.to_real(point))
        };
        offset(fold.range.start)..offset(fold.range.end)
    }

    /// The folds whose range holds real `offset`, none for an offset on a hidden
    /// row.
    ///
    /// A fold holds the offsets from its start up to its end, so the one inlay
    /// column at the offset meets exactly the folds that hold it.
    pub fn folds_holding(&self, offset: usize) -> Vec<&Fold> {
        let point = self.buffer_snapshot().rope().offset_to_point(offset);
        let Some(row) = self.layer_row(point.row) else {
            return Vec::new();
        };

        let at = self
            .inlay_snapshot()
            .to_inlay_point(Point::new(row, point.column));
        let next = InlayPoint::new(at.row(), at.column() + 1);
        self.fold_snapshot().folds_in_range(at..next)
    }

    /// Display position of real `point`.
    ///
    /// A point on a hidden row answers the start of the next shown range in
    /// real order, or the end of the previous one when none follows, so a
    /// caller drawing or scrolling to it always has a place to go.
    pub fn buffer_to_display(&self, point: Point) -> DisplayPoint {
        let block = self.block_snapshot.buffer_to_block(self.to_layer(point));
        DisplayPoint::new(block.row, block.column)
    }

    /// Tab-space position of `point`, the halfway house
    /// [`Self::buffer_to_display`] passes through.
    ///
    /// A caller stepping along a row can take this once for the row's start and
    /// accumulate the column itself, then finish with [`Self::tab_to_display`].
    /// The alternative is re-entering at the buffer each time, and the tab leg
    /// walks the row from its start to expand tabs, so doing that per character
    /// is quadratic in the row.
    pub fn buffer_to_tab_point(&self, point: Point) -> TabPoint {
        let fold_snapshot = self.fold_snapshot();
        let inlay_point = fold_snapshot
            .inlay_snapshot()
            .to_inlay_point(self.to_layer(point));
        let fold_point = fold_snapshot.to_fold_point(inlay_point, Bias::Right);
        self.tab_snapshot().to_tab_point(fold_point)
    }

    /// Display position of a tab-space position, for a caller that already
    /// knows the tab-expanded column.
    ///
    /// See [`Self::buffer_to_tab_point`] for why a caller would hold one.
    pub fn tab_to_display(&self, tab_point: TabPoint) -> DisplayPoint {
        let wrap_point = self.wrap_snapshot().to_wrap_point(tab_point);
        let block = self.block_snapshot.wrap_to_block(wrap_point);
        DisplayPoint::new(block.row, block.column)
    }

    /// The real buffer position at display `point`, or `None` on a row a block
    /// draws.
    pub fn display_to_buffer(&self, point: DisplayPoint) -> Option<Point> {
        self.block_snapshot
            .block_to_buffer(BlockPoint::new(point.row, point.column))
            .map(|point| self.to_real(point))
    }

    /// Cells `point` sits at, counted from the start of its buffer line.
    ///
    /// A character occupies as many cells as it is drawn in, one for most, two
    /// for a wide glyph, and as many as the next tab stop for a tab. That count
    /// is what a reader means by a column, where a byte offset is only the same
    /// number while every character is one byte and one cell.
    ///
    /// Counted along the buffer line rather than along a display row, so a
    /// soft-wrapped line answers one column for its whole length instead of
    /// restarting at each wrap.
    ///
    /// See also:
    /// - [`Self::buffer_column_at_visual`] for the way back.
    pub fn visual_column(&self, point: Point) -> u32 {
        let tabs = self.tab_snapshot();
        tab_map::expand_column_runs(
            self.buffer_snapshot()
                .rope()
                .measured_chunks_in_line(point.row),
            point.column,
            tabs.tab_size(),
            tabs.max_expansion_column(),
        )
    }

    /// Byte column on `row` that sits at `visual` cells from its start.
    ///
    /// A column landing inside a character resolves by `bias`, and one past the
    /// line's end gives the line's length, so a short line answers its own end
    /// rather than refusing.
    pub fn buffer_column_at_visual(&self, row: u32, visual: u32, bias: Bias) -> u32 {
        let tabs = self.tab_snapshot();
        tab_map::collapse_column_runs(
            self.buffer_snapshot().rope().measured_chunks_in_line(row),
            visual,
            tabs.tab_size(),
            bias,
            tabs.max_expansion_column(),
        )
    }

    /// What display row `display_row` draws, a buffer row named by its real
    /// row or a line of a block.
    pub fn classify_row(&self, display_row: u32) -> BlockRowKind<'_> {
        match self.block_snapshot.classify_row(display_row) {
            BlockRowKind::BufferRow { buffer_row } => BlockRowKind::BufferRow {
                buffer_row: self.to_real(Point::new(buffer_row, 0)).row,
            },
            block => block,
        }
    }

    /// The block layer's input rows above display row `display_row`.
    ///
    /// They are rows of the layers' text, so while ranges show they count
    /// shown rows and never real ones.
    ///
    /// See also:
    /// - [`BlockSnapshot::buffer_rows_above`] for how blocks and wrapping count.
    pub fn buffer_rows_above(&self, display_row: u32) -> u32 {
        self.block_snapshot.buffer_rows_above(display_row)
    }

    /// The display row that `steps` steps from row of text to row of text reach
    /// from display row `row`, upward when `steps` is negative.
    ///
    /// The rows of a block hold no text of the buffer, as a removed line of a
    /// diff and the label of a hidden run, so a step passes over them. A
    /// soft-wrapped line takes a step for each row it breaks over. A count too
    /// large stops at the first or the last row of text.
    ///
    /// The rows that a [`BlockPlacement::Replace`] block hides still take their
    /// steps, and a step onto one reaches the block.
    pub fn text_row_past(&self, row: u32, steps: i64) -> u32 {
        let last = self.wrap_snapshot().line_count().saturating_sub(1);
        let wrap_row = i64::from(self.buffer_rows_above(row))
            .saturating_add(steps)
            .clamp(0, i64::from(last)) as u32;
        self.block_snapshot
            .wrap_to_block(WrapPoint::new(wrap_row, 0))
            .row
    }

    /// How many lines show above the line on display row `display_row`.
    ///
    /// A fold leaves one line of those it closes. While ranges show, their
    /// lines alone count, in the order they show in. The rows a line wraps
    /// onto count once, and a block row counts as the line below it.
    pub fn shown_lines_above(&self, display_row: u32) -> u32 {
        let wrap_row = self.buffer_rows_above(display_row);
        self.wrap_snapshot()
            .to_tab_point(WrapPoint::new(wrap_row, 0))
            .row()
    }

    /// Real buffer position of `point`, resolved through the fold layer.
    ///
    /// The end of a row that a fold closes resolves to the end of the fold, so
    /// the lines the fold hides count as lines above the next row.
    pub fn wrap_to_buffer(&self, point: WrapPoint) -> Point {
        self.to_real(self.block_snapshot.wrap_to_buffer(point))
    }

    pub fn row_start_at_or_after(&self, display_row: u32) -> Option<Point> {
        self.block_snapshot
            .row_start_at_or_after(display_row)
            .map(|point| self.to_real(point))
    }

    /// The geometry this snapshot's rows wrap by, or `None` while wrapping is
    /// off.
    pub fn wrap_geometry(&self) -> Option<WrapGeometry> {
        WrapGeometry::of(self.wrap_snapshot())
    }

    pub fn clip_point(&self, point: DisplayPoint, bias: Bias) -> DisplayPoint {
        let bp = self
            .block_snapshot
            .clip_point(BlockPoint::new(point.row, point.column), bias);
        let mut clipped = DisplayPoint::new(bp.row, bp.column);
        if self.clip_at_line_ends {
            clipped = self.clip_point_at_line_end(clipped);
        }
        clipped
    }

    pub fn clip_ignoring_line_ends(&self, point: DisplayPoint, bias: Bias) -> DisplayPoint {
        let bp = self
            .block_snapshot
            .clip_point(BlockPoint::new(point.row, point.column), bias);
        DisplayPoint::new(bp.row, bp.column)
    }

    fn clip_point_at_line_end(&self, point: DisplayPoint) -> DisplayPoint {
        let line_len = self.line_len(point.row);
        if line_len > 0 && point.column >= line_len {
            DisplayPoint::new(point.row, line_len.saturating_sub(1))
        } else {
            point
        }
    }

    pub fn max_point(&self) -> DisplayPoint {
        let bp = self.block_snapshot.max_point();
        DisplayPoint::new(bp.row, bp.column)
    }

    pub fn line_len(&self, display_row: u32) -> u32 {
        self.block_snapshot.line_len(display_row)
    }

    pub fn line_count(&self) -> u32 {
        self.block_snapshot.total_lines()
    }

    pub fn buffer_line_count(&self) -> u32 {
        self.buffer_snapshot().line_count()
    }

    pub fn text(&self) -> &str {
        self.buffer_snapshot().text()
    }

    pub fn lines(&self) -> impl Iterator<Item = &str> {
        self.buffer_snapshot().lines()
    }

    pub fn line_diff_status(&self, buffer_line: u32) -> DiffStatus {
        self.diff_map
            .as_ref()
            .map(|dm| dm.status_for_line(buffer_line))
            .unwrap_or_default()
    }

    /// Snapshot's freshly-cloned diff map. Prefer this over reaching for
    /// `buffer_snapshot().diff_map`, which is read through the inlay/fold/
    /// tab/wrap cache chain and can lag behind buffer mutations that don't
    /// bump the buffer's edit version.
    pub fn diff_map(&self) -> Option<&DiffMap> {
        self.diff_map.as_ref()
    }

    pub fn write_display_line(&self, buf: &mut String, display_row: u32) {
        self.block_snapshot.write_display_line(buf, display_row);
    }

    pub fn display_line(&self, display_row: u32) -> String {
        let mut result = String::new();
        self.write_display_line(&mut result, display_row);
        result
    }

    pub fn display_lines(&self, range: Range<u32>) -> impl Iterator<Item = String> {
        range.map(move |row| self.display_line(row))
    }

    pub fn is_wrap_continuation(&self, display_row: u32) -> bool {
        self.block_snapshot.is_wrap_continuation(display_row)
    }

    pub fn soft_wrap_indent(&self, display_row: u32) -> u32 {
        self.block_snapshot.soft_wrap_indent(display_row)
    }

    pub fn wrap_width(&self) -> Option<u32> {
        self.block_snapshot.wrap_width()
    }

    pub fn has_deletion_after(&self, buffer_line: u32) -> bool {
        self.diff_map
            .as_ref()
            .map(|dm| dm.has_deletion_after(buffer_line, self.pairs_modified_hunks))
            .unwrap_or(false)
    }

    /// Whether this snapshot's blocks were spliced with a modified hunk's base
    /// rows paired against its live rows. See
    /// [`DisplayMap::pair_modified_hunks`].
    pub fn pairs_modified_hunks(&self) -> bool {
        self.pairs_modified_hunks
    }

    pub fn token_detail_for_line(&self, buffer_line: u32) -> Option<&TokenDetail> {
        self.diff_map.as_ref()?.token_detail_for_line(buffer_line)
    }

    pub fn buffer_chars_at(&self, point: Point) -> BufferCharsAt<'_> {
        let rope = self.buffer_snapshot().rope();
        let offset = rope.point_to_offset(point);
        BufferCharsAt {
            chars: rope.chars_at(offset),
            point,
        }
    }

    pub fn reverse_buffer_chars_at(&self, point: Point) -> ReversedBufferCharsAt<'_> {
        let rope = self.buffer_snapshot().rope();
        let offset = rope.point_to_offset(point);
        ReversedBufferCharsAt {
            chars: rope.reversed_chars_at(offset),
            point,
            rope,
        }
    }

    pub fn prev_line_boundary(&self, point: Point) -> (Point, DisplayPoint) {
        let display = self.buffer_to_display(point);
        let start = DisplayPoint::new(display.row, 0);
        let buf = self.display_to_buffer(start).unwrap_or(Point::zero());
        (buf, start)
    }

    pub fn next_line_boundary(&self, point: Point) -> (Point, DisplayPoint) {
        let display = self.buffer_to_display(point);
        let end = DisplayPoint::new(display.row, self.line_len(display.row));
        let max = self.buffer_snapshot().rope().max_point();
        let buf = self.display_to_buffer(end).unwrap_or(max);
        (buf, end)
    }

    pub fn clip_at_line_end(&self, point: DisplayPoint) -> DisplayPoint {
        let clipped = self.clip_ignoring_line_ends(point, Bias::Left);
        DisplayPoint::new(clipped.row, clipped.column.min(self.line_len(clipped.row)))
    }

    pub fn diagnostics_max_severity(&self) -> Option<DiagnosticSeverity> {
        self.diagnostics_max_severity
    }

    /// The gutter mode this snapshot was taken under. See
    /// [`DisplayMap::set_gutter_numbering`].
    pub fn gutter_numbering(&self) -> GutterNumbering {
        self.gutter_numbering
    }
}

pub struct BufferCharsAt<'a> {
    chars: CharsAt<'a>,
    point: Point,
}

impl Iterator for BufferCharsAt<'_> {
    type Item = (char, Point);

    fn next(&mut self) -> Option<(char, Point)> {
        let ch = self.chars.next()?;
        let point = self.point;
        if ch == '\n' {
            self.point.row += 1;
            self.point.column = 0;
        } else {
            self.point.column += ch.len_utf8() as u32;
        }
        Some((ch, point))
    }
}

pub struct ReversedBufferCharsAt<'a> {
    chars: ReversedCharsAt<'a>,
    point: Point,
    rope: &'a Rope,
}

impl Iterator for ReversedBufferCharsAt<'_> {
    type Item = (char, Point);

    fn next(&mut self) -> Option<(char, Point)> {
        let ch = self.chars.next()?;
        if ch == '\n' {
            self.point.row -= 1;
            self.point.column = self.rope.line_len(self.point.row);
        } else {
            self.point.column -= ch.len_utf8() as u32;
        }
        Some((ch, self.point))
    }
}

#[cfg(test)]
mod tests;
