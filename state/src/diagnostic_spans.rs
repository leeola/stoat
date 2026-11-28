//! Diagnostics resolved from what a language server published to where the text
//! is now, and the queries the editor asks of them.
//!
//! A server publishes a diagnostic against the text it last saw, and the reader
//! edits that text afterward. [`crate::diagnostics`] anchors each published
//! range so it follows its text. This module resolves those anchors to byte
//! offsets once per (set, buffer) version and caches the result, so the
//! per-frame paint and the mouse both binary-search a settled slice instead of
//! re-resolving.
//!
//! The paint is one caller among several. Nothing here draws.

use crate::editor_state::EditorState;
use lsp_types::{DiagnosticSeverity, DiagnosticTag};
use std::{collections::HashSet, ops::Range, path::Path, sync::Arc};
use stoat_text::{Anchor, Bias};

/// A diagnostic resolved to byte offsets once per (set, buffer) version, so the
/// per-frame render paths binary-search a cached slice instead of re-resolving
/// and re-scanning the whole list every frame.
///
/// `index` is the position in `set.get(path)`, so a consumer can recover the
/// original diagnostic (its message, tags) after locating a span. `start_line`/
/// `end_line` are the diagnostic's LSP rows, kept so the cursor-line query stays
/// line-based rather than reinterpreting byte ranges at line boundaries.
#[derive(Clone, Copy, Debug)]
pub struct ResolvedDiag {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) severity: DiagnosticSeverity,
    pub(crate) unnecessary: bool,
    pub(crate) start_line: u32,
    pub(crate) end_line: u32,
    pub index: usize,
}

/// A diagnostic still in the anchors [`crate::diagnostics`] published it with.
///
/// Held instead of byte offsets so an edit does not stale the cache. Anchors
/// follow their text, so the same pair answers for every buffer version, and a
/// query resolves the few it actually returns.
#[derive(Clone, Copy, Debug)]
pub struct AnchoredDiag {
    pub(crate) start: Anchor,
    pub(crate) end: Anchor,
    pub(crate) severity: DiagnosticSeverity,
    pub(crate) unnecessary: bool,
    /// The position in `set.get(path)`, so a caller recovers the diagnostic's
    /// message and tags after locating it.
    pub(crate) index: usize,
}

/// Per-editor cache of the diagnostics for one path, in publish anchors.
///
/// Keyed on the path's own diagnostic version alone. A buffer edit leaves it
/// standing, because anchors already describe where the text went, so typing in
/// a file full of diagnostics costs nothing here. Transient render state, not
/// persisted.
pub struct DiagnosticSpanCache {
    set_version: u64,
    /// Sorted by start offset as resolved when the cache was built.
    ///
    /// One consistent resolve settles the order, and anchors move monotonically
    /// from there, so no later edit reorders them. That is what lets every
    /// query binary-search without resolving the whole list again.
    pub spans: Vec<AnchoredDiag>,
    /// Running argmax of [`Self::spans`]' ends, one entry per span.
    ///
    /// The spans are sorted by start, so their ends are not, and a viewport's
    /// lower bound is not searchable directly. Entry `i` names the span
    /// with the greatest end among `0..=i`, which is enough to prove every span
    /// up to `i` ends at or before an offset. An index rather than an offset,
    /// since the end it stands for has to be resolved against the snapshot the
    /// query asks about rather than the one that built this.
    prefix_max_end: Vec<u32>,
    /// The cursor line the readout last answered for, and the diagnostic it
    /// found there.
    ///
    /// The readout runs on every frame the cursor sits inside a diagnostic, and
    /// the answer only moves when the cursor changes line. Keyed on the buffer
    /// version too, unlike the spans, because a line number means something
    /// different after an edit above it.
    cursor_line_diag: Option<(u32, u64, Option<ResolvedDiag>)>,
    /// The first line of each diagnostic's message, by its index in
    /// `set.get(path)`.
    ///
    /// A painter off the run loop holds the text without the set. The cache
    /// rebuilds once for each publish and not for each buffer version, so a
    /// keystroke allocates no string.
    pub(crate) messages: Arc<[Box<str>]>,
}

impl DiagnosticSpanCache {
    /// The index range of [`Self::spans`] that bounds every overlap with
    /// `byte_range`.
    ///
    /// Resolves O(log n) probe anchors rather than every span.
    ///
    /// Spans in the range still need a per-span end check. Some end at or
    /// before `byte_range.start` and ride along under the max end of a span
    /// that encloses the range from earlier.
    pub(crate) fn overlapping(
        &self,
        byte_range: &Range<usize>,
        snapshot: &crate::multi_buffer::MultiBufferSnapshot,
    ) -> Range<usize> {
        let resolve = |anchor: &Anchor| snapshot.resolve_anchor(anchor);

        let hi = {
            let (mut left, mut right) = (0, self.spans.len());
            while left < right {
                let mid = left + (right - left) / 2;
                if resolve(&self.spans[mid].start) < byte_range.end {
                    left = mid + 1;
                } else {
                    right = mid;
                }
            }
            left
        };

        let (mut left, mut right) = (0, hi);
        while left < right {
            let mid = left + (right - left) / 2;
            let max_end = &self.spans[self.prefix_max_end[mid] as usize].end;
            if resolve(max_end) > byte_range.start {
                right = mid;
            } else {
                left = mid + 1;
            }
        }
        left..hi
    }

    /// The spans the bounds keep for `byte_range`, resolved to offsets.
    ///
    /// One batch resolve over the spans the bounds kept, so the cost follows
    /// what the viewport covers rather than what the file holds.
    pub(crate) fn resolve_overlapping(
        &self,
        byte_range: &Range<usize>,
        snapshot: &crate::multi_buffer::MultiBufferSnapshot,
    ) -> Vec<ResolvedDiag> {
        let bounds = self.overlapping(byte_range, snapshot);
        resolve_span_range(&self.spans[bounds], snapshot)
    }

    /// Every span, resolved to offsets.
    ///
    /// It serves a reader that paints rows outside the viewport. It keeps the
    /// zero-width spans at the two ends of the file, which the bounds of
    /// [`Self::resolve_overlapping`] drop.
    pub(crate) fn resolve_all(
        &self,
        snapshot: &crate::multi_buffer::MultiBufferSnapshot,
    ) -> Vec<ResolvedDiag> {
        resolve_span_range(&self.spans, snapshot)
    }

    /// The worst-severity diagnostic whose rows straddle `line`.
    ///
    /// The answer for one line is kept, so a frame whose cursor has not changed
    /// line reads it back rather than searching again.
    ///
    /// Ties go to the earliest span, matching a scan of the whole slice, since
    /// the bounds below preserve the order the spans are sorted in.
    pub(crate) fn cursor_line_diagnostic(
        &mut self,
        line: u32,
        snapshot: &crate::multi_buffer::MultiBufferSnapshot,
    ) -> Option<ResolvedDiag> {
        let buffer_version = snapshot.version();
        if let Some((cached_line, cached_version, found)) = self.cursor_line_diag
            && cached_line == line
            && cached_version == buffer_version
        {
            return found;
        }

        // A diagnostic ending at column 0 of a line still counts as reaching
        // that line, so the probe covers the line's own bytes and the byte
        // before it.
        let rope = snapshot.rope();
        let line_start = rope.point_to_offset(stoat_text::Point::new(line, 0));
        let probe = line_start.saturating_sub(1)..line_start + rope.line_len(line) as usize + 1;

        let found = self
            .resolve_overlapping(&probe, snapshot)
            .into_iter()
            .filter(|s| s.start_line <= line && line <= s.end_line)
            .min_by_key(|s| severity_rank(s.severity));

        self.cursor_line_diag = Some((line, buffer_version, found));
        found
    }
}

/// Cached gutter severity map for one diagnostic set against one buffer.
///
/// `map` is the worst severity per buffer row, over the whole buffer, because
/// the page gutter and the minimap read rows outside the viewport. The paint
/// rebuilds it when the version or the buffer moves, not every frame.
///
/// The buffer version belongs in the key because the rows come from spans
/// shifted through the edits since each diagnostic was published, so typing
/// moves them without the server saying anything.
pub struct GutterSeverityCache {
    pub(crate) version: u64,
    pub(crate) buffer_version: u64,
    pub map: Arc<RowSeverity>,
    /// Every diagnostic of the buffer, resolved against the cache's buffer
    /// version, in start order.
    ///
    /// A pooled page renders off the run loop, where the anchored
    /// [`DiagnosticSpanCache`] does not reach, so the page paints its diagnostic
    /// spans from this list.
    pub spans: Arc<[ResolvedDiag]>,
}

/// The severity each buffer row carries, held as the runs it comes in rather
/// than a row at a time.
///
/// A diagnostic covers a contiguous run, and one over a `#[cfg]`-excluded block
/// or a test module covers thousands of rows. The map this replaced held an
/// entry for each, and it is rebuilt on every buffer version because the
/// anchors move under typing, so a keystroke paid for every covered row.
#[derive(Default, Clone, PartialEq, Eq, Debug)]
pub struct RowSeverity {
    /// Sorted by start row and disjoint, so a lookup is one partition point.
    runs: Vec<(Range<u32>, DiagnosticSeverity)>,
}

impl RowSeverity {
    pub(crate) fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    /// The severity at `row`, or `None` where no diagnostic reaches it.
    pub(crate) fn at(&self, row: u32) -> Option<DiagnosticSeverity> {
        let index = self.runs.partition_point(|(rows, _)| rows.end <= row);
        let (rows, severity) = self.runs.get(index)?;
        rows.contains(&row).then_some(*severity)
    }

    /// Build from single rows, for a caller naming the rows directly rather
    /// than the spans they came from.
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_rows(rows: impl IntoIterator<Item = (u32, DiagnosticSeverity)>) -> Self {
        let mut runs: Vec<(Range<u32>, DiagnosticSeverity)> = rows
            .into_iter()
            .map(|(row, severity)| (row..row + 1, severity))
            .collect();
        runs.sort_unstable_by_key(|(rows, _)| rows.start);
        Self { runs }
    }

    /// Every row in `rows` a diagnostic reaches, in order.
    ///
    /// The minimap marks each one, so this spells a run back out into the rows
    /// it stands for. Clipped to the query, so a diagnostic covering a whole
    /// file costs only the rows asked about.
    pub fn rows_in(&self, rows: Range<u32>) -> Vec<u32> {
        let first = self.runs.partition_point(|(run, _)| run.end <= rows.start);
        self.runs[first..]
            .iter()
            .take_while(|(run, _)| run.start < rows.end)
            .flat_map(|(run, _)| run.start.max(rows.start)..run.end.min(rows.end))
            .collect()
    }
}

/// The collections [`paint_diagnostic_spans`](crate::render::editor::paint_diagnostic_spans)
/// refills on every call.
///
/// Lives on the editor rather than the paint so a frame reuses the capacity of
/// the last one. None of them carries meaning across calls, and the paint clears
/// each before use.
#[derive(Default)]
pub(crate) struct DiagnosticPaintScratch {
    /// The viewport's spans, least-severe first.
    pub(crate) ordered: Vec<ResolvedDiag>,
    /// Cells an `Unnecessary` span has already muted, so overlapping spans
    /// never blend a shared cell twice.
    pub(crate) muted_cells: HashSet<(u16, u16)>,
    /// The cell runs one span painted, as `(x, y, len)`, on their way to
    /// becoming undercurl spans. Refilled per span rather than per frame.
    pub(crate) runs: Vec<(u16, u16, u16)>,
}

/// The visible rows carrying a diagnostic, for the gutter with line numbers off.
///
/// Held rather than re-derived because resolving each visible display row to its
/// buffer row is a descent down the layer stack, and the gutter asks for every
/// row on every repaint. The line-numbers-on gutter caches the same question
/// under [`GutterGeometryCache`](crate::editor_state::GutterGeometryCache), but
/// shares no fields with this one, so mixing them would leave whichever path ran
/// last holding a half-filled entry.
pub struct DiagnosticRowsCache {
    pub(crate) key: u64,
    /// `(offset from the top of the viewport, severity)` for the rows that carry
    /// one. Rows without a diagnostic are absent, both painters skipping them.
    pub rows: Vec<(u16, DiagnosticSeverity)>,
}

/// The cursor's inputs to the end-of-line diagnostic messages.
///
/// The cursor's line reads out the worst diagnostic that reaches it from
/// anywhere. Every other line reads the worst diagnostic that starts on it, and
/// the diagnostic that the popover shows prints on no line. One value carries
/// these, so [`paint_line_diagnostics`](crate::render::editor::paint_line_diagnostics)
/// reads no cache.
#[derive(Clone, Copy, Debug)]
pub struct EolCursor {
    /// The buffer row the cursor sits on.
    pub(crate) line: u32,
    /// The diagnostic that the cursor's line reads out.
    pub(crate) readout: Option<ResolvedDiag>,
    /// The index of the diagnostic that the popover shows.
    pub(crate) suppress: Option<usize>,
}

/// Every diagnostic for `path` in its publish anchors, sorted by start.
///
/// One consistent resolve settles the order, which the anchors then carry
/// through every later edit unchanged, so this runs once per publish rather
/// than once per keystroke.
///
/// A diagnostic whose anchors are missing, or belong to another buffer, takes
/// an anchor at the buffer start, matching where
/// [`resolve_diagnostic_spans`] puts it. It has no position of its own, and one
/// at the start is what every downstream filter already expects.
fn anchored_diagnostics(
    set: &crate::diagnostics::DiagnosticSet,
    path: &Path,
    snapshot: &crate::multi_buffer::MultiBufferSnapshot,
) -> Vec<AnchoredDiag> {
    let diagnostics = set.get(path);
    let published = set.spans(path);
    let unanchored = snapshot.anchor_at(0, Bias::Right);

    let spans: Vec<AnchoredDiag> = diagnostics
        .iter()
        .enumerate()
        .map(|(index, diag)| {
            let (start, end) =
                anchors_in(published.get(index), snapshot).unwrap_or((unanchored, unanchored));
            AnchoredDiag {
                start,
                end,
                severity: diag.severity.unwrap_or(DiagnosticSeverity::ERROR),
                unnecessary: is_unnecessary(diag),
                index,
            }
        })
        .collect();

    let starts = snapshot
        .resolve_anchors_batch(&spans.iter().map(|span| span.start).collect::<Vec<Anchor>>());
    // Sorted by the start each span resolved to, which the parallel Vec above
    // holds by index, so a sort key never re-resolves.
    let mut order: Vec<usize> = (0..spans.len()).collect();
    order.sort_by_key(|&i| (starts[i], i));

    order.into_iter().map(|i| spans[i]).collect()
}

/// The endpoints of `spans` resolved against `snapshot`.
///
/// Every endpoint in one walk of the fragment tree rather than a root descent
/// apiece, then their lines in one walk of the rope.
fn resolve_span_range(
    spans: &[AnchoredDiag],
    snapshot: &crate::multi_buffer::MultiBufferSnapshot,
) -> Vec<ResolvedDiag> {
    let endpoints: Vec<Anchor> = spans
        .iter()
        .flat_map(|span| [span.start, span.end])
        .collect();
    let offsets = snapshot.resolve_anchors_batch(&endpoints);
    let points = snapshot.rope().offsets_to_points_batch(&offsets);

    spans
        .iter()
        .enumerate()
        .map(|(slot, span)| ResolvedDiag {
            start: offsets[slot * 2],
            end: offsets[slot * 2 + 1],
            severity: span.severity,
            unnecessary: span.unnecessary,
            start_line: points[slot * 2].row,
            end_line: points[slot * 2 + 1].row,
            index: span.index,
        })
        .collect()
}

/// `span`'s endpoints when they anchor into the buffer `snapshot` is for.
///
/// A span published against a different buffer resolves to a meaningless offset
/// rather than an error, since the fragment tree it names is not the one being
/// asked, so the buffer has to be checked before the anchors are used.
fn anchors_in(
    span: Option<&crate::diagnostics::PublishedSpan>,
    snapshot: &crate::multi_buffer::MultiBufferSnapshot,
) -> Option<(Anchor, Anchor)> {
    let (start, end) = span?.anchors?;
    (start.buffer_id == Some(snapshot.buffer_id())).then_some((start, end))
}

/// Rebuild `editor.diagnostic_span_cache` when the diagnostic set or buffer
/// version has moved since it was last resolved.
///
/// The paint is not the only caller. Mouse motion warms the same cache to
/// answer what the pointer is over, so a sweep across a diagnostic-heavy
/// buffer resolves the spans once rather than once per motion event.
pub fn build_diagnostic_span_cache(
    editor: &mut EditorState,
    set: &crate::diagnostics::DiagnosticSet,
    path: &Path,
    snapshot: &crate::multi_buffer::MultiBufferSnapshot,
) {
    let set_version = set.version_for(path);
    let stale = match &editor.diagnostic_span_cache {
        Some(cache) => cache.set_version != set_version,
        None => true,
    };
    if stale {
        let spans = anchored_diagnostics(set, path, snapshot);
        let messages = set
            .get(path)
            .iter()
            .map(|diag| Box::from(diag.message.lines().next().unwrap_or("")))
            .collect();
        editor.diagnostic_span_cache = Some(DiagnosticSpanCache {
            set_version,
            prefix_max_end: prefix_max_end_indices(&spans, snapshot),
            cursor_line_diag: None,
            spans,
            messages,
        });
    }
}

/// The running argmax of `spans`' ends, for
/// [`DiagnosticSpanCache::prefix_max_end`].
///
/// Entry `i` is the index of the greatest end among `0..=i`. Ties keep the
/// earlier index, which is not observable: both name a span with the same end,
/// so a search reads the same bound either way.
///
/// Resolved once here against the snapshot that builds the cache. Anchors move
/// monotonically, so the span holding the greatest end holds it for every later
/// version too, and only its offset moves.
fn prefix_max_end_indices(
    spans: &[AnchoredDiag],
    snapshot: &crate::multi_buffer::MultiBufferSnapshot,
) -> Vec<u32> {
    let ends =
        snapshot.resolve_anchors_batch(&spans.iter().map(|span| span.end).collect::<Vec<Anchor>>());

    let mut indices = Vec::with_capacity(ends.len());
    let mut max_end = 0;
    let mut max_idx = 0;

    for (i, &end) in ends.iter().enumerate() {
        if i == 0 || end > max_end {
            max_end = end;
            max_idx = i as u32;
        }
        indices.push(max_idx);
    }

    indices
}

pub(crate) fn severity_rank(sev: DiagnosticSeverity) -> u8 {
    match sev {
        DiagnosticSeverity::ERROR => 0,
        DiagnosticSeverity::WARNING => 1,
        DiagnosticSeverity::INFORMATION => 2,
        DiagnosticSeverity::HINT => 3,
        _ => 0,
    }
}

/// Whether a diagnostic carries the `Unnecessary` tag, marking dead or
/// inactive code (e.g. a `#[cfg]`-excluded region) that renders muted rather
/// than underlined.
fn is_unnecessary(diag: &lsp_types::Diagnostic) -> bool {
    diag.tags
        .as_ref()
        .is_some_and(|tags| tags.contains(&DiagnosticTag::UNNECESSARY))
}

/// The highest-severity diagnostic whose byte range contains `offset`, or
/// `None` when none do.
///
/// Resolves only the spans the cache's bounds keep for the byte `offset` sits
/// on, rather than every span before it. The worst severity wins a tie,
/// matching the gutter and the EOL message.
///
/// The resolved span comes back with the answer, so a caller that needs the
/// diagnostic's position reads it here rather than searching for it again.
pub fn diagnostic_at_offset(
    cache: &DiagnosticSpanCache,
    offset: usize,
    snapshot: &crate::multi_buffer::MultiBufferSnapshot,
) -> Option<ResolvedDiag> {
    cache
        .resolve_overlapping(&(offset..offset + 1), snapshot)
        .into_iter()
        .filter(|s| s.start < s.end && s.start <= offset && offset < s.end)
        .min_by_key(|s| severity_rank(s.severity))
}

/// The worst-severity diagnostic that starts on each of `lines`, in the order
/// given, or `None` for a line where none starts.
///
/// `spans` are resolved diagnostics in start order. A span over many lines
/// answers only for the line it starts on, so a reader that prints one message
/// per line prints a long span once. A zero-width span counts for its line.
/// Ties go to the earliest span, as in
/// [`DiagnosticSpanCache::cursor_line_diagnostic`].
///
/// It reads the resolved list alone and no anchor, so it answers off the run
/// loop as it does on it.
pub(crate) fn line_start_diagnostics(
    spans: &[ResolvedDiag],
    lines: &[u32],
) -> Vec<Option<ResolvedDiag>> {
    lines
        .iter()
        .map(|&line| {
            let first = spans.partition_point(|span| span.start_line < line);
            spans[first..]
                .iter()
                .take_while(|span| span.start_line == line)
                .min_by_key(|span| severity_rank(span.severity))
                .copied()
        })
        .collect()
}

/// Build the row severities from resolved diagnostic spans, the worst severity
/// (lowest LSP code) winning where several overlap a row.
///
/// The rows come from `spans` rather than from the diagnostics themselves so
/// they name where the text is now. A diagnostic's own rows are where the
/// server last saw it, and the reader has been typing since.
///
/// Swept over the spans' endpoints, so the cost follows how many diagnostics
/// there are rather than how many rows they cover.
pub(crate) fn row_severity_from_spans(spans: &[ResolvedDiag]) -> RowSeverity {
    // A span opens at its first row and closes past its last, so a row's
    // severities are the ones opened and not yet closed when the sweep reaches
    // it.
    let mut events: Vec<(u32, i32, DiagnosticSeverity)> = Vec::with_capacity(spans.len() * 2);
    for span in spans {
        events.push((span.start_line, 1, span.severity));
        events.push((span.end_line + 1, -1, span.severity));
    }
    events.sort_unstable_by_key(|&(row, _, _)| row);

    // Counted per rank rather than kept as a set, there being four of them.
    let mut open = [0i32; 4];
    let mut runs: Vec<(Range<u32>, DiagnosticSeverity)> = Vec::new();
    let mut index = 0;
    while index < events.len() {
        let row = events[index].0;
        while let Some(&(_, delta, severity)) = events.get(index).filter(|e| e.0 == row) {
            open[severity_rank(severity) as usize] += delta;
            index += 1;
        }

        // Nothing is open past the last event, every span having closed, so a
        // run always has the next boundary to end at.
        let Some(&(next_row, _, _)) = events.get(index) else {
            break;
        };
        let Some(rank) = open.iter().position(|&count| count > 0) else {
            continue;
        };
        let severity = SEVERITY_BY_RANK[rank];
        match runs.last_mut() {
            Some((rows, held)) if rows.end == row && *held == severity => rows.end = next_row,
            _ => runs.push((row..next_row, severity)),
        }
    }
    RowSeverity { runs }
}

/// The severities [`severity_rank`] numbers, which is how a sweep counting by
/// rank names the one it settled on.
const SEVERITY_BY_RANK: [DiagnosticSeverity; 4] = [
    DiagnosticSeverity::ERROR,
    DiagnosticSeverity::WARNING,
    DiagnosticSeverity::INFORMATION,
    DiagnosticSeverity::HINT,
];

#[cfg(test)]
mod tests {
    use lsp_types::{Diagnostic, DiagnosticSeverity, Position, Range};
    use std::path::PathBuf;
    use stoat_text::Bias;

    /// Each resolved diagnostic as `(index, start, end, start_line)`.
    fn resolved(
        set: &crate::diagnostics::DiagnosticSet,
        path: &std::path::Path,
        snapshot: &crate::multi_buffer::MultiBufferSnapshot,
    ) -> Vec<(usize, usize, usize, u32)> {
        let spans = super::anchored_diagnostics(set, path, snapshot);
        super::resolve_span_range(&spans, snapshot)
            .iter()
            .map(|s| (s.index, s.start, s.end, s.start_line))
            .collect()
    }

    /// A diagnostic nothing could anchor has no position of its own, and must
    /// not take the offsets belonging to the ones beside it.
    #[test]
    fn a_diagnostic_without_an_anchored_span_resolves_to_zero() {
        let path = PathBuf::from("/a");
        let snapshot = snapshot_over("alpha\nbravo\n");
        let mut set = crate::diagnostics::DiagnosticSet::new();
        set.replace_from_server(
            path.clone(),
            "lsp".into(),
            vec![
                span_diag(0, 5, DiagnosticSeverity::ERROR),
                span_diag(0, 5, DiagnosticSeverity::WARNING),
            ],
            vec![
                crate::diagnostics::PublishedSpan::unresolved(),
                anchored_span(&snapshot, 6..11),
            ],
        );

        assert_eq!(
            resolved(&set, &path, &snapshot),
            [(0, 0, 0, 0), (1, 6, 11, 1)],
            "the unanchored one sits at zero and the anchored one keeps its span",
        );
    }

    /// An anchor names a position in one buffer's fragment tree. Resolving it
    /// against another answers with an offset rather than an error, so a span
    /// published elsewhere has to read as unanchored instead.
    #[test]
    fn a_span_anchored_in_another_buffer_resolves_to_zero() {
        use crate::{buffer::TextBuffer, multi_buffer::MultiBuffer};
        use std::sync::{Arc, RwLock};

        let path = PathBuf::from("/a");
        let other_id = stoat_text::BufferId::new(7);
        let other = MultiBuffer::singleton(Arc::new(RwLock::new(TextBuffer::with_text(
            other_id,
            "elsewhere\n",
        ))))
        .snapshot();

        let snapshot = snapshot_over("alpha\nbravo\n");
        let mut set = crate::diagnostics::DiagnosticSet::new();
        set.replace_from_server(
            path.clone(),
            "lsp".into(),
            vec![span_diag(0, 5, DiagnosticSeverity::ERROR)],
            vec![anchored_span(&other, 2..6)],
        );

        assert_eq!(resolved(&set, &path, &snapshot), [(0, 0, 0, 0)]);
    }

    fn span_diag(start: u32, end: u32, sev: DiagnosticSeverity) -> Diagnostic {
        Diagnostic {
            range: Range {
                start: Position {
                    line: 0,
                    character: start,
                },
                end: Position {
                    line: 0,
                    character: end,
                },
            },
            severity: Some(sev),
            message: String::new(),
            ..Default::default()
        }
    }

    /// A singleton multi-buffer over `content`, for tests that need a snapshot
    /// to resolve diagnostics against.
    fn snapshot_over(content: &str) -> crate::multi_buffer::MultiBufferSnapshot {
        use crate::{buffer::TextBuffer, multi_buffer::MultiBuffer};
        use std::sync::{Arc, RwLock};
        let id = stoat_text::BufferId::new(0);
        let buffer = TextBuffer::with_text(id, content);
        MultiBuffer::singleton(Arc::new(RwLock::new(buffer))).snapshot()
    }

    /// A span anchored over `range` in `snapshot`, the way a publish against
    /// that text would have anchored it.
    fn anchored_span(
        snapshot: &crate::multi_buffer::MultiBufferSnapshot,
        range: std::ops::Range<usize>,
    ) -> crate::diagnostics::PublishedSpan {
        crate::diagnostics::PublishedSpan {
            anchors: Some((
                snapshot.anchors_at_batch(&[range.start], Bias::Right)[0],
                snapshot.anchors_at_batch(&[range.end], Bias::Left)[0],
            )),
        }
    }

    #[test]
    fn diagnostic_at_offset_finds_worst_containing_span() {
        let path = PathBuf::from("/a");
        let snapshot = snapshot_over("let x = 1;\n");
        let mut set = crate::diagnostics::DiagnosticSet::new();
        // A warning over just `x` [4,5) and an error over `x = 1` [4,9).
        set.replace_from_server(
            path.clone(),
            "lsp".into(),
            vec![
                span_diag(4, 5, DiagnosticSeverity::WARNING),
                span_diag(4, 9, DiagnosticSeverity::ERROR),
            ],
            vec![
                anchored_span(&snapshot, 4..5),
                anchored_span(&snapshot, 4..9),
            ],
        );

        let cache = cache_over(
            &snapshot,
            super::anchored_diagnostics(&set, &path, &snapshot),
        );
        let at = |offset| super::diagnostic_at_offset(&cache, offset, &snapshot).map(|d| d.index);

        // Offset 4 is in both, so the worse severity (the error) wins.
        assert_eq!(at(4), Some(1));
        // Offset 7 is inside only the error span.
        assert_eq!(at(7), Some(1));
        // Offset 0 is outside both.
        assert_eq!(at(0), None);
    }

    /// A cache over spans at the given byte ranges, with a buffer long enough
    /// for each to name a real position.
    fn span_cache(
        ranges: &[(usize, usize)],
    ) -> (
        super::DiagnosticSpanCache,
        crate::multi_buffer::MultiBufferSnapshot,
    ) {
        let len = ranges.iter().map(|&(_, end)| end).max().unwrap_or(0);
        let snapshot = snapshot_over(&"a".repeat(len + 1));
        let spans = anchored(&snapshot, ranges, DiagnosticSeverity::WARNING);
        (cache_over(&snapshot, spans), snapshot)
    }

    /// Anchor each byte range against `snapshot`, in the order given.
    fn anchored(
        snapshot: &crate::multi_buffer::MultiBufferSnapshot,
        ranges: &[(usize, usize)],
        severity: DiagnosticSeverity,
    ) -> Vec<super::AnchoredDiag> {
        ranges
            .iter()
            .enumerate()
            .map(|(index, &(start, end))| super::AnchoredDiag {
                start: snapshot.anchor_at(start, Bias::Right),
                end: snapshot.anchor_at(end, Bias::Left),
                severity,
                unnecessary: false,
                index,
            })
            .collect()
    }

    fn cache_over(
        snapshot: &crate::multi_buffer::MultiBufferSnapshot,
        spans: Vec<super::AnchoredDiag>,
    ) -> super::DiagnosticSpanCache {
        super::DiagnosticSpanCache {
            set_version: 0,
            prefix_max_end: super::prefix_max_end_indices(&spans, snapshot),
            cursor_line_diag: None,
            spans,
            messages: Default::default(),
        }
    }

    /// Spans are ordered by start, so a long one opening above the viewport sits
    /// among short ones that close before it reaches them. Bounding the walk by
    /// the running maximum of the ends is what keeps that span while still
    /// skipping its neighbours.
    #[test]
    fn the_overlap_bound_keeps_a_span_reaching_in_from_above() {
        let (cache, snapshot) = span_cache(&[
            (0, 5),
            (10, 400),
            (20, 25),
            (30, 35),
            (200, 205),
            (500, 505),
        ]);

        assert_eq!(
            cache.overlapping(&(100..300), &snapshot),
            1..5,
            "the walk opens at the long span and closes before the one below",
        );
        assert_eq!(
            cache.overlapping(&(600..700), &snapshot),
            6..6,
            "a viewport past every span walks nothing",
        );
    }

    /// A zero-width span sits at an offset it neither starts before nor ends
    /// after, which leaves the two bounds crossed. The bound has to come back in
    /// order anyway, since the caller indexes the spans with it.
    #[test]
    fn the_overlap_bound_survives_a_zero_width_span_at_the_viewport_start() {
        let (cache, snapshot) = span_cache(&[(5, 5)]);

        assert!(cache.spans[cache.overlapping(&(5..5), &snapshot)].is_empty());
    }

    /// A cache over spans at the given `(start_line, end_line, severity)`, over
    /// a buffer of ten-byte lines so a row's start offset is `row * 10`.
    ///
    /// Each span ends at column 0 of its end row, which is the case a bound in
    /// offsets alone gets wrong.
    fn line_span_cache(
        rows: &[(u32, u32, DiagnosticSeverity)],
    ) -> (
        super::DiagnosticSpanCache,
        crate::multi_buffer::MultiBufferSnapshot,
    ) {
        let last = rows.iter().map(|&(_, end, _)| end).max().unwrap_or(0);
        let text: String = (0..=last + 1).map(|_| "aaaaaaaaa\n").collect();
        let snapshot = snapshot_over(&text);

        let spans: Vec<super::AnchoredDiag> = rows
            .iter()
            .enumerate()
            .map(
                |(index, &(start_line, end_line, severity))| super::AnchoredDiag {
                    start: snapshot.anchor_at(start_line as usize * 10, Bias::Right),
                    end: snapshot.anchor_at(end_line as usize * 10, Bias::Left),
                    severity,
                    unnecessary: false,
                    index,
                },
            )
            .collect();

        (cache_over(&snapshot, spans), snapshot)
    }

    /// A diagnostic reaching the cursor's line from above still wins the
    /// readout, and a bound in rows is what keeps it. The end offset of a span
    /// ending at column 0 is the byte the line starts at, so a bound in offsets
    /// reads it as settled and drops the span the row filter accepts.
    #[test]
    fn the_line_bound_keeps_a_span_ending_at_the_line_start() {
        let (mut cache, snapshot) = line_span_cache(&[
            (0, 3, DiagnosticSeverity::WARNING),
            (5, 5, DiagnosticSeverity::ERROR),
        ]);

        assert_eq!(
            cache.cursor_line_diagnostic(3, &snapshot).map(|d| d.index),
            Some(0),
            "the span reaching line 3 from line 0 wins it",
        );
        assert_eq!(
            cache.cursor_line_diagnostic(4, &snapshot).map(|d| d.index),
            None,
            "and the line below it is inside nothing",
        );
    }

    /// The worst severity wins a line, and ties go to the earliest span, which
    /// is what a scan of the whole slice does. The bound preserves the order the
    /// spans are sorted in, so narrowing it leaves both answers alone.
    #[test]
    fn the_worst_severity_wins_the_cursor_line() {
        let (mut cache, snapshot) = line_span_cache(&[
            (2, 2, DiagnosticSeverity::WARNING),
            (2, 2, DiagnosticSeverity::ERROR),
            (2, 2, DiagnosticSeverity::ERROR),
        ]);

        assert_eq!(
            cache.cursor_line_diagnostic(2, &snapshot).map(|d| d.index),
            Some(1),
            "the first of the two errors wins over the warning",
        );
    }

    /// A span answers for the line it starts on and for no other, so a span
    /// over many lines prints its message once. The worst severity wins a
    /// line and ties go to the earliest span. A zero-width span at the file
    /// start counts, and lines apart from each other, as a fold leaves them,
    /// answer alike.
    #[test]
    fn each_line_answers_with_the_worst_span_starting_on_it() {
        let (cache, snapshot) = line_span_cache(&[
            (0, 0, DiagnosticSeverity::WARNING),
            (1, 4, DiagnosticSeverity::HINT),
            (2, 2, DiagnosticSeverity::WARNING),
            (2, 2, DiagnosticSeverity::ERROR),
            (2, 2, DiagnosticSeverity::ERROR),
            (6, 6, DiagnosticSeverity::INFORMATION),
        ]);

        let found: Vec<Option<usize>> =
            super::line_start_diagnostics(&cache.resolve_all(&snapshot), &[0, 1, 2, 3, 6])
                .iter()
                .map(|span| span.map(|span| span.index))
                .collect();
        assert_eq!(found, [Some(0), Some(1), Some(3), None, Some(5)]);
    }

    /// A span counts for its line from any column, not only from the line's
    /// start.
    #[test]
    fn a_span_starting_mid_line_answers_for_its_line() {
        let (cache, snapshot) = span_cache(&[(3, 3)]);

        let found = super::line_start_diagnostics(&cache.resolve_all(&snapshot), &[0]);
        assert_eq!(
            found
                .iter()
                .map(|span| span.map(|span| span.index))
                .collect::<Vec<_>>(),
            [Some(0)]
        );
    }

    /// The readout runs on every frame the cursor sits inside a diagnostic, and
    /// only a cursor that changes line changes the answer. Clearing the spans
    /// under the cache is what makes the reuse visible. A fresh search over the
    /// emptied slice finds nothing.
    #[test]
    fn a_cursor_that_stays_on_its_line_answers_from_the_memo() {
        let (mut cache, snapshot) = line_span_cache(&[(1, 1, DiagnosticSeverity::ERROR)]);

        assert_eq!(
            cache.cursor_line_diagnostic(1, &snapshot).map(|d| d.index),
            Some(0)
        );

        // Emptied together, since the bound indexes the spans through the prefix
        // maximums and a real cache never holds one without the other.
        cache.spans.clear();
        cache.prefix_max_end.clear();

        assert_eq!(
            cache.cursor_line_diagnostic(1, &snapshot).map(|d| d.index),
            Some(0),
            "the same line answers from the memo rather than searching again",
        );
        assert_eq!(
            cache.cursor_line_diagnostic(2, &snapshot).map(|d| d.index),
            None,
            "and a moved cursor searches, over the spans that are there now",
        );
    }

    /// Anchoring at publish is what makes a mark follow its text. The offsets a
    /// server named are in the coordinates of text every later edit moves, so a
    /// resolution reading them back would drift off what it marked.
    #[test]
    fn an_edit_above_a_diagnostic_carries_it_down() {
        use crate::{buffer::TextBuffer, multi_buffer::MultiBuffer};
        use std::sync::{Arc, RwLock};

        let path = PathBuf::from("/a");
        let id = stoat_text::BufferId::new(0);
        let buffer = Arc::new(RwLock::new(TextBuffer::with_text(id, "alpha\nbravo\n")));
        let multi = MultiBuffer::singleton(buffer.clone());

        // `bravo` is [6, 11), on the second line.
        let published = multi.snapshot();
        let mut set = crate::diagnostics::DiagnosticSet::new();
        set.replace_from_server(
            path.clone(),
            "lsp".into(),
            vec![span_diag(0, 5, DiagnosticSeverity::ERROR)],
            vec![anchored_span(&published, 6..11)],
        );

        assert_eq!(
            resolved(&set, &path, &published),
            [(0, 6, 11, 1)],
            "over the word it was published on",
        );

        // Nine bytes and a line inserted ahead of it, with no republish behind.
        buffer.write().expect("poisoned").edit(0..0, "inserted\n");

        assert_eq!(
            resolved(&set, &path, &multi.snapshot()),
            [(0, 15, 20, 2)],
            "and still over that word, a line further down",
        );
    }

    /// Overlapping spans of mixed severity, so the sweep has to keep the worst
    /// one inside the overlap and hand each row back to the one still open once
    /// the other closes. The gaps between them answer nothing.
    #[test]
    fn row_severity_keeps_the_worst_of_overlapping_spans() {
        let span = |start_line, end_line, severity| super::ResolvedDiag {
            start: 0,
            end: 0,
            severity,
            unnecessary: false,
            start_line,
            end_line,
            index: 0,
        };
        let severity = super::row_severity_from_spans(&[
            span(2, 8, DiagnosticSeverity::WARNING),
            span(5, 6, DiagnosticSeverity::ERROR),
            span(12, 12, DiagnosticSeverity::HINT),
        ]);

        let at: Vec<Option<DiagnosticSeverity>> = (0..14).map(|row| severity.at(row)).collect();
        let w = Some(DiagnosticSeverity::WARNING);
        let e = Some(DiagnosticSeverity::ERROR);
        let h = Some(DiagnosticSeverity::HINT);
        assert_eq!(
            at,
            vec![None, None, w, w, w, e, e, w, w, None, None, None, h, None],
            "the error wins rows 5 and 6, the warning holds either side of it",
        );

        assert_eq!(
            severity.rows_in(4..8),
            vec![4, 5, 6, 7],
            "the run spells back out to the rows asked about, clipped to them",
        );
        assert_eq!(severity.rows_in(9..12), Vec::<u32>::new(), "a gap has none");
        assert!(super::row_severity_from_spans(&[]).is_empty());
    }
}
