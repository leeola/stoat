//! The derived state of each display row of a diff, as the diff and conflict
//! bodies and the changes view's minimap read it.
//!
//! A row's kind, status, bars, pairing, and change spans come from the display
//! snapshot alone, and an editor holds a [`DiffRowCache`] of them between
//! frames. They hold no paint of their own, so they sit with the state that
//! holds them.

use crate::{
    diff_map::{ChangeKind, DiffHunk, DiffHunkStatus, DiffStatus, GutterMark, ProseChange},
    display_map::{Block, BlockPlacement, BlockRowKind, DisplaySnapshot},
};
use std::{
    cmp::Ordering,
    hash::{DefaultHasher, Hash, Hasher},
};
use stoat_buffer::text_drift::TextDrift;
use stoat_text::Point;

/// What one display row is, without borrowing the snapshot it came from.
///
/// [`BlockRowKind`] holds a reference to the block a row belongs to, which ties
/// it to one snapshot and keeps it out of a cache that spans frames. Neither the
/// diff body nor the conflict body reads that block, so only the discriminant,
/// the block row's offset, and the buffer row survive here.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DiffRowKind {
    /// A row of a spliced block. A deleted base line is a block of its own, so
    /// `segment` is which of its wrapped rows this is, zero for the first. A
    /// paired base line's overflow block carries on past the segments its live
    /// line showed, so its rows start past zero.
    Block {
        segment: u32,
    },
    BufferRow {
        buffer_row: u32,
    },
}

/// One display row's derived state, as the diff and conflict bodies read it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DiffRowState {
    pub kind: DiffRowKind,
    /// The row that a lookup in the diff map takes for this row.
    ///
    /// The diff numbers rows by the text it ran against, and the live text can
    /// be a few edits ahead. `None` for a block row, and for a row that those
    /// edits opened, which reads as unchanged with no base line until the next
    /// diff lands.
    pub diff_row: Option<u32>,
    pub status: DiffStatus,
    /// The status bars a live row paints, `None` for a row no hunk covers.
    pub mark: Option<GutterMark>,
    /// The base line that the row shows, or `None` for a row that shows none.
    ///
    /// A block row shows the removed line it was spliced for, and an unchanged
    /// row mirrors its own line. Where the layout pairs, a modified row shows
    /// the line it replaced, as far as its hunk's base text reaches. An added
    /// row, a moved one, and a row that the diff does not know show none.
    pub base_line: Option<u32>,
    /// Whether this row is a soft-wrap continuation of the buffer row above.
    ///
    /// A continuation carries the row's text and its line's status bars, with
    /// no line number and no base line of its own.
    pub continuation: bool,
    /// Whether a `Modified` hunk with token detail covers this `Modified` row,
    /// so the chars outside its change spans are unchanged text.
    ///
    /// An empty detail counts, so a whitespace-only row reads as text whole.
    /// The test is the hunk and not a non-empty [`Self::change_spans`]. A wrap
    /// continuation of a refined line holds no span when the change falls on
    /// another of its rows, and its chars are still unchanged text. False for a
    /// block row.
    pub refined: bool,
    /// Whether the right column marks this block row with a removal tick.
    ///
    /// Only the first row of a pure removal ticks, and only when the live rows
    /// beside the gap carry no bar. False for every live row.
    pub removal_tick: bool,
    /// Display-column ranges to mark, each with its kind and its
    /// [`ProseChange`]. Empty for a row no hunk refines.
    ///
    /// Only the part of each span that falls on this display row, so a wrapped
    /// line's rows each mark their own cells.
    pub change_spans: Vec<(std::ops::Range<usize>, ChangeKind, ProseChange)>,
}

/// The visible rows' derived state, held across repaints.
///
/// Every entry costs a block-tree descent to classify the row and a hunk-tree
/// seek for its status, its staged flag and its change spans, and the diff and
/// conflict bodies asked for all of that per row per frame. None of it moves
/// while the buffer, the display map, the diff and the painted window stand
/// still, which is the ordinary case between two frames.
pub struct DiffRowCache {
    key: u64,
    rows: Vec<DiffRowState>,
}

/// Hash what the cached rows are derived from.
///
/// A change to any of these misses and rebuilds. The theme, the tints and the
/// column geometry are deliberately absent, none of them reaching the state
/// being cached.
///
/// The wrap version is separate from the map version because a width change
/// moves no fold, yet it moves which rows are continuations and where each
/// change span falls.
fn diff_row_key(
    scroll_row: u32,
    visible: u32,
    buffer_version: u64,
    map_version: usize,
    wrap_version: u64,
    diff_version: usize,
    paired: bool,
) -> u64 {
    let mut hasher = DefaultHasher::new();
    scroll_row.hash(&mut hasher);
    visible.hash(&mut hasher);
    buffer_version.hash(&mut hasher);
    map_version.hash(&mut hasher);
    wrap_version.hash(&mut hasher);
    diff_version.hash(&mut hasher);
    paired.hash(&mut hasher);
    hasher.finish()
}

/// The derived state of `rows`, rebuilding into `cache` only when its key moved.
///
/// The rows are borrowed from the cache rather than handed back by value, a
/// copy per frame being the cost this exists to avoid. A caller with no cache of
/// its own passes a local one, which builds once and drops with the paint.
pub fn diff_row_states<'c>(
    snapshot: &DisplaySnapshot,
    rows: std::ops::Range<u32>,
    cache: &'c mut Option<DiffRowCache>,
) -> &'c [DiffRowState] {
    let key = diff_row_key(
        rows.start,
        rows.end - rows.start,
        snapshot.buffer_snapshot().version(),
        snapshot.version(),
        snapshot.wrap_snapshot().version(),
        snapshot.diff_map().map_or(0, |dm| dm.version()),
        snapshot.pairs_modified_hunks(),
    );
    if cache.as_ref().is_none_or(|c| c.key != key) {
        *cache = Some(DiffRowCache {
            key,
            rows: build_diff_row_states(snapshot, rows),
        });
    }
    &cache.as_ref().expect("filled just above").rows
}

fn build_diff_row_states(
    snapshot: &DisplaySnapshot,
    rows: std::ops::Range<u32>,
) -> Vec<DiffRowState> {
    let mut hunk_scratch: Vec<&DiffHunk> = Vec::new();
    let drift = snapshot
        .diff_map()
        .map(|dm| dm.drift(snapshot.buffer_snapshot()))
        .unwrap_or_default();
    rows.map(|display_row| {
        let buffer_row = match snapshot.classify_row(display_row) {
            BlockRowKind::BufferRow { buffer_row } => buffer_row,
            BlockRowKind::Block { block, line_index } => {
                let segment = block.0.first_segment + line_index;
                return DiffRowState {
                    kind: DiffRowKind::Block { segment },
                    diff_row: None,
                    status: DiffStatus::Unchanged,
                    mark: None,
                    base_line: block.0.base_line,
                    continuation: segment > 0,
                    refined: false,
                    removal_tick: takes_removal_tick(snapshot, display_row, block),
                    change_spans: Vec::new(),
                };
            },
        };
        let mut change_spans = Vec::new();
        write_buffer_row_change_spans(
            snapshot,
            display_row,
            buffer_row,
            &drift,
            &mut hunk_scratch,
            &mut change_spans,
        );
        let diff_row = drift.earlier_row(buffer_row);
        let status = diff_row
            .map(|row| snapshot.line_diff_status(row))
            .unwrap_or_default();
        let refined = status == DiffStatus::Modified
            && hunk_scratch
                .iter()
                .any(|hunk| hunk.status == DiffHunkStatus::Modified && hunk.token_detail.is_some());
        // Every row a hunk covers bars its status. The row below a removal and a
        // row only a staged mark holds stay bare, since the left column marks
        // those beside their base lines.
        let mark = diff_row
            .filter(|row| {
                hunk_scratch
                    .iter()
                    .any(|hunk| hunk.buffer_line_range.contains(row))
            })
            .and_then(|row| snapshot.diff_map()?.gutter_mark_for_line(row));
        // One column has no place beside a modified row, so its hunk's base
        // lines stand in blocks.
        let base_line = match snapshot.diff_map() {
            Some(_) if status == DiffStatus::Modified && !snapshot.pairs_modified_hunks() => None,
            Some(diff_map) => diff_row.and_then(|row| diff_map.base_line_beside(row)),
            None => Some(buffer_row),
        };
        DiffRowState {
            kind: DiffRowKind::BufferRow { buffer_row },
            diff_row,
            status,
            mark,
            base_line,
            continuation: snapshot.is_wrap_continuation(display_row),
            refined,
            removal_tick: false,
            change_spans,
        }
    })
    .collect()
}

/// Whether `display_row`, a row of `block`, is where the right column ticks a
/// pure removal.
///
/// Each removed base line is a block of its own. The blocks of one removal sit
/// together below one live row, or above row 0, so only the first row of the
/// run ticks. The tick marks a gap that the right column leaves blank. It stays
/// off when the row that the diff has above or below the gap carries a bar,
/// because that bar already marks the spot.
fn takes_removal_tick(snapshot: &DisplaySnapshot, display_row: u32, block: &Block) -> bool {
    let Some(placement) = block.0.diff_placement else {
        return false;
    };
    if block.0.diff_status != Some(DiffHunkStatus::Deleted) {
        return false;
    }

    let opens_run = display_row == 0
        || matches!(
            snapshot.classify_row(display_row - 1),
            BlockRowKind::BufferRow { .. }
        );
    let row = placement.start();
    let mut beside = match placement {
        BlockPlacement::Above(_) => row..row + 1,
        _ => row..row + 2,
    };
    opens_run && beside.all(|row| snapshot.line_diff_status(row) == DiffStatus::Unchanged)
}

/// Write into `out` the display-column ranges to wash on `display_row`, one of
/// the rows buffer `buffer_row` shows in the diff view's right column, each
/// tagged with its [`ChangeKind`], taken from the buffer spans of any hunk
/// covering the row.
///
/// The hunks' rows and the token detail's byte ranges are those of the text the
/// diff ran against. `drift` finds the row there and carries each span to the
/// live text, so a span stays on its text while the reader types before the
/// next diff lands. Each is then clamped to the row and mapped through
/// [`DisplaySnapshot::buffer_to_display`], so tab expansion in the painted
/// chunks stays aligned.
///
/// A soft-wrapped line spreads a span over several display rows, so each row
/// takes only its own part of it. A part that continues from the row above
/// starts past the continuation's indent, and one that runs on below ends at
/// the row's end.
///
/// Both vectors belong to the caller and are reused across the rows of one
/// paint, so each is cleared before being filled. A row no hunk refines leaves
/// `out` empty rather than carrying the previous row's spans.
fn write_buffer_row_change_spans<'a>(
    snapshot: &'a DisplaySnapshot,
    display_row: u32,
    buffer_row: u32,
    drift: &TextDrift,
    hunks: &mut Vec<&'a DiffHunk>,
    out: &mut Vec<(std::ops::Range<usize>, ChangeKind, ProseChange)>,
) {
    out.clear();
    hunks.clear();

    let (Some(diff_map), Some(diff_row)) = (snapshot.diff_map(), drift.earlier_row(buffer_row))
    else {
        return;
    };
    diff_map.hunks_in_range_into(diff_row..diff_row + 1, hunks);
    if hunks.is_empty() {
        return;
    }

    let buffer_snapshot = snapshot.buffer_snapshot();
    let rope = buffer_snapshot.rope();
    let line_start = rope.point_to_offset(Point::new(buffer_row, 0));
    let line_end = line_start + rope.line_len(buffer_row) as usize;
    let row_start = snapshot.soft_wrap_indent(display_row) as usize;
    let row_end = snapshot.line_len(display_row) as usize;

    for hunk in hunks.iter() {
        let Some(detail) = &hunk.token_detail else {
            continue;
        };
        for span in &detail.buffer_spans {
            let start = drift.later_offset(span.byte_range.start).max(line_start);
            let end = drift.later_offset(span.byte_range.end).min(line_end);
            if start >= end {
                continue;
            }
            let start = snapshot.buffer_to_display(rope.offset_to_point(start));
            let end = snapshot.buffer_to_display(rope.offset_to_point(end));
            let from = match start.row.cmp(&display_row) {
                Ordering::Less => row_start,
                Ordering::Equal => start.column as usize,
                Ordering::Greater => continue,
            };
            let to = match end.row.cmp(&display_row) {
                Ordering::Less => continue,
                Ordering::Equal => end.column as usize,
                Ordering::Greater => row_end,
            };
            if from < to {
                out.push((from..to, span.kind.clone(), span.prose));
            }
        }
    }
    // Spans arrive per hunk and are not otherwise ordered. Start-sorting them
    // makes the painter's monotonic span cursor correct.
    out.sort_by_key(|(range, ..)| range.start);
}

#[cfg(test)]
mod tests {
    use super::{DiffRowKind, diff_row_key, diff_row_states, write_buffer_row_change_spans};
    use crate::{
        buffer::{BufferId, TextBuffer},
        diff_map::{
            ChangeKind, ChangeSpan, DiffHunk, DiffHunkStatus, DiffMap, DiffStatus, ProseChange,
            TokenDetail,
        },
        editor_state::EditorState,
        test_fixture::diff_rows::{diff_editor, diff_editor_and_buffer, diff_editor_with_map},
    };
    use std::sync::{Arc, RwLock};
    use stoat_buffer::text_drift::TextDrift;
    use stoat_scheduler::{Executor, TestScheduler};

    /// A repaint that changed nothing reuses the derived rows, and a change to
    /// anything they were derived from rebuilds them.
    ///
    /// Reuse is what the cache is for, and every input in the key is there
    /// because the rows would otherwise be stale against it. A key missing one
    /// of them shows as a diff view that keeps painting the state before the
    /// edit, so each is moved on its own and checked to rebuild.
    #[test]
    fn row_states_are_reused_until_something_they_read_moves() {
        let mut editor = diff_editor("a\nb\nc\nd\n", "a\nB\nc\nD\n");
        let snapshot = editor.display_map.snapshot();
        let rows = 0..snapshot.line_count();

        let mut cache = None;
        diff_row_states(&snapshot, rows.clone(), &mut cache);
        let key = cache.as_ref().expect("built").key;

        // Marking the held entry with a status this text cannot produce for row
        // zero is what distinguishes reuse from a rebuild that lands on the same
        // answer. Comparing the rows alone would pass either way.
        cache.as_mut().expect("built").rows[0].status = DiffStatus::Moved;
        assert_eq!(
            diff_row_states(&snapshot, rows.clone(), &mut cache)[0].status,
            DiffStatus::Moved,
            "a repeat paint rebuilt the entry instead of reusing it",
        );
        assert_eq!(cache.as_ref().expect("held").key, key, "under the same key");

        // A narrower window is a different set of rows, so it must not be served
        // from the entry built for the wider one.
        diff_row_states(&snapshot, rows.start..rows.end - 1, &mut cache);
        assert_ne!(
            cache.as_ref().expect("held").key,
            key,
            "a shorter viewport rebuilds",
        );

        // The versions cannot be moved through the snapshot without rebuilding
        // one, so they are checked where the key is formed. Each is in it
        // because the rows go stale against it, and a key that dropped one would
        // keep painting the state from before that change.
        let base = diff_row_key(3, 20, 7, 11, 17, 13, true);
        for moved in [
            diff_row_key(4, 20, 7, 11, 17, 13, true),
            diff_row_key(3, 21, 7, 11, 17, 13, true),
            diff_row_key(3, 20, 8, 11, 17, 13, true),
            diff_row_key(3, 20, 7, 12, 17, 13, true),
            diff_row_key(3, 20, 7, 11, 18, 13, true),
            diff_row_key(3, 20, 7, 11, 17, 14, true),
        ] {
            assert_ne!(moved, base, "an input moved without changing the key");
        }
    }

    /// Both sides of a view read the live text until its first diff lands.
    #[test]
    fn without_a_diff_each_row_shows_its_own_line() {
        let buffer = TextBuffer::with_text(BufferId::new(0), "a\nb\n");
        let mut editor = EditorState::new(
            BufferId::new(0),
            Arc::new(RwLock::new(buffer)),
            Executor::new(Arc::new(TestScheduler::new())),
            crate::test_notify(),
        );
        editor.set_diff_view(true);

        let snapshot = editor.display_map.snapshot();
        let lines: Vec<Option<u32>> = diff_row_states(&snapshot, 0..3, &mut None)
            .iter()
            .map(|state| state.base_line)
            .collect();
        assert_eq!(lines, [Some(0), Some(1), Some(2)]);
    }

    /// The rows of a diff hold for the text it ran against. Each mark and each
    /// base line goes with its row while lines open and go above it, and a line
    /// that the diff never saw has neither. The rows are those of the two-column
    /// layout, which shows the line that a modified row replaced beside it.
    #[test]
    fn a_row_keeps_its_mark_and_base_line_while_the_diff_is_older_than_the_text() {
        let base = "one\ngone\ntwo\nthree\nfour\nfive\nsix\n";
        let text = "one\ntwo\nthree x\nfour\nnew\nfive\n";
        let edited = |range: std::ops::Range<usize>, with: &str| {
            let (mut editor, buffer) = diff_editor_and_buffer(base, text);
            editor.display_map.set_pair_modified_hunks(true);
            editor.display_map.snapshot();
            buffer.write().expect("poisoned").edit(range, with);
            drawn(&mut editor)
        };

        assert_eq!(
            [edited(0..0, ""), edited(0..0, "open\n"), edited(4..8, "")]
                .map(|rows| rows.join("\n")),
            [
                "1 one\n2 -^ gone\n3 two\n4 ~ three[ x]\n5 four\n. + new\n6 five\n7 -^ six\n8",
                ". open\n1 one\n2 -^ gone\n3 two\n4 ~ three[ x]\n5 four\n. + new\n6 five\n7 -^ six\n8",
                "1 one\n2 -^ gone\n4 ~ three[ x]\n5 four\n. + new\n6 five\n7 -^ six\n8",
            ],
        );
    }

    /// Each display row of `editor` as the number of its base line, its mark, and
    /// its text with every change span in brackets.
    ///
    /// The mark is `~` on a modified row, `+` on an added one, and `-` on a
    /// removed line, with `^` behind it where the right column ticks.
    fn drawn(editor: &mut EditorState) -> Vec<String> {
        let snapshot = editor.display_map.snapshot();
        let mut cache = None;
        diff_row_states(&snapshot, 0..snapshot.line_count(), &mut cache)
            .iter()
            .map(|state| {
                let number = state
                    .base_line
                    .map_or(".".to_string(), |line| (line + 1).to_string());
                let (mark, text) = match state.kind {
                    DiffRowKind::Block { .. } => {
                        let removed = snapshot.diff_map().expect("the buffer holds a diff");
                        let line = state.base_line.expect("a block shows a base line");
                        let mark = if state.removal_tick { "-^" } else { "-" };
                        (
                            mark,
                            removed.base_line_text(line).unwrap_or_default().to_string(),
                        )
                    },
                    DiffRowKind::BufferRow { buffer_row } => {
                        let mark = match state.mark.map(|mark| mark.status) {
                            None => "",
                            Some(DiffHunkStatus::Added) => "+",
                            Some(DiffHunkStatus::Modified) => "~",
                            Some(status) => panic!("no {status:?} hunk"),
                        };
                        let mut text = snapshot.buffer_snapshot().line_at_row(buffer_row);
                        for (span, ..) in state.change_spans.iter().rev() {
                            text.insert(span.end, ']');
                            text.insert(span.start, '[');
                        }
                        (mark, text)
                    },
                };
                [number.as_str(), mark, &text]
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect()
    }

    #[test]
    fn a_row_without_spans_clears_what_the_row_before_it_left() {
        let detail = Arc::new(TokenDetail {
            buffer_spans: vec![ChangeSpan {
                byte_range: 3..5,
                kind: ChangeKind::Replaced,
                move_metadata: None,
                prose: ProseChange::None,
            }],
            base_spans: Vec::new(),
            tree: false,
        });
        let dm = DiffMap::from_hunks(
            [DiffHunk {
                status: DiffHunkStatus::Modified,
                unstaged_lines: std::iter::once(1..2).collect(),
                marked_rows: Vec::new(),
                relocated_rows: Vec::new(),
                buffer_start_line: 1,
                buffer_line_range: 1..2,
                base_byte_range: 0..0,
                anchor_range: None,
                token_detail: Some(detail),
            }],
            None,
        );
        let mut editor = diff_editor_with_map("aa\nbb\ncc\n", dm);
        let snapshot = editor.display_map.snapshot();

        let mut hunks = Vec::new();
        let mut spans = Vec::new();

        let still = TextDrift::default();
        write_buffer_row_change_spans(&snapshot, 1, 1, &still, &mut hunks, &mut spans);
        assert_eq!(
            spans,
            vec![(0..2, ChangeKind::Replaced, ProseChange::None)],
            "the modified row reports the span covering its changed bytes",
        );

        write_buffer_row_change_spans(&snapshot, 2, 2, &still, &mut hunks, &mut spans);
        assert_eq!(
            spans,
            Vec::new(),
            "the unmodified row after it reports nothing of its own",
        );
    }

    /// A changed span stays on its text while the reader types, before the
    /// next diff lands.
    #[test]
    fn a_span_stays_on_its_text_while_text_is_typed_before_it() {
        let mut tb = TextBuffer::with_text(BufferId::new(0), "aa\nbb::cc\n");
        let mut dm = DiffMap::from_hunks(
            [DiffHunk {
                status: DiffHunkStatus::Modified,
                unstaged_lines: std::iter::once(1..2).collect(),
                marked_rows: Vec::new(),
                relocated_rows: Vec::new(),
                buffer_start_line: 1,
                buffer_line_range: 1..2,
                base_byte_range: 0..0,
                anchor_range: None,
                token_detail: Some(Arc::new(TokenDetail {
                    buffer_spans: vec![ChangeSpan {
                        byte_range: 7..9,
                        kind: ChangeKind::Replaced,
                        move_metadata: None,
                        prose: ProseChange::None,
                    }],
                    base_spans: Vec::new(),
                    tree: false,
                })),
            }],
            None,
        );
        dm.anchor_hunks(&tb.snapshot);
        tb.diff_map = Some(dm);
        let shared = Arc::new(RwLock::new(tb));
        let executor = Executor::new(Arc::new(TestScheduler::new()));
        let mut editor = EditorState::new(
            BufferId::new(0),
            shared.clone(),
            executor,
            crate::test_notify(),
        );
        editor.set_diff_view(true);

        let mut row_spans = || {
            let snapshot = editor.display_map.snapshot();
            let drift = snapshot
                .diff_map()
                .expect("the buffer holds a diff")
                .drift(snapshot.buffer_snapshot());
            let (mut hunks, mut spans) = (Vec::new(), Vec::new());
            write_buffer_row_change_spans(&snapshot, 1, 1, &drift, &mut hunks, &mut spans);
            spans
        };
        let span = |columns| vec![(columns, ChangeKind::Replaced, ProseChange::None)];

        assert_eq!(row_spans(), span(4..6), "the span covers cc");
        shared.write().expect("poisoned").edit(0..0, "x");
        assert_eq!(
            row_spans(),
            span(4..6),
            "text typed on the row above leaves the span on cc",
        );
        shared.write().expect("poisoned").edit(4..4, "y");
        assert_eq!(
            row_spans(),
            span(5..7),
            "text typed before the span on its own row moves it",
        );
    }
}
