//! Helix-parity textobject selection: `m a <type>` and `m i <type>`.
//!
//! Pattern mirrors `surround`: the action arms a pending state; the
//! next char keypress is intercepted by [`crate::app::Stoat::handle_key`]
//! and dispatched to [`execute_select_textobject`]. Type chars follow
//! Helix's defaults: `f` (function), `t` (class / type), `p` (paragraph),
//! `a` (parameter), `c` (comment), `T` (test), `e` (entry), `w` (word),
//! `W` (WORD), `m` (closest surrounding pair), and any non-alphanumeric
//! char as its own literal pair (e.g. `(`, `"`).
//!
//! Tree-sitter-driven types use the language's `textobjects_query`
//! (compiled from `textobjects.scm`), then pick the smallest capture
//! containing the cursor. Languages without a textobjects query
//! (json, markdown) no-op for those types. Paragraph is line-based
//! and does not require tree-sitter.

use crate::{
    action_handlers::{movement::BlankRows, pane_editor_ids},
    app::{Stoat, UpdateEffect},
};
use std::collections::HashMap;
use stoat_text::{Bias, CharCategory, Point, Rope, SelectionGoal};

/// The type chars an armed textobject chord takes, each with the label its
/// hint row reads.
///
/// The rows follow the type-char match in `find_textobject`. The tree-sitter
/// types are listed whether or not the buffer's grammar answers them, since
/// the chord takes their chars either way. The seven pair chars share the
/// `pair` label, so the hints box folds them into one row.
pub(crate) const TEXTOBJECT_HINTS: &[(&str, &str)] = &[
    ("w", "word"),
    ("W", "WORD"),
    ("p", "paragraph"),
    ("f", "function"),
    ("t", "class"),
    ("a", "parameter"),
    ("c", "comment"),
    ("T", "test"),
    ("e", "entry"),
    ("x", "xml element"),
    ("g", "change"),
    ("m", "closest pair"),
    ("(", "pair"),
    ("[", "pair"),
    ("{", "pair"),
    ("<", "pair"),
    ("\"", "pair"),
    ("'", "pair"),
    ("`", "pair"),
];

/// Around / inside selection mode for the active textobject chord.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextobjectMode {
    Around,
    Inner,
}

impl TextobjectMode {
    /// The title of the hints box an armed chord of this mode shows.
    pub(crate) fn hint_title(self) -> &'static str {
        match self {
            TextobjectMode::Around => "around",
            TextobjectMode::Inner => "inside",
        }
    }

    fn capture_suffix(self) -> &'static str {
        match self {
            TextobjectMode::Around => "around",
            TextobjectMode::Inner => "inside",
        }
    }
}

/// One selection, in the two forms an object resolves against.
///
/// `cursor` is the single offset most types resolve around, which for a wide
/// selection is the character its head sits on. `span` is everything the
/// selection covers, which only the closest-pair type reads, to reach past a
/// pair the selection already holds.
struct SelectionOffsets {
    cursor: usize,
    span: std::ops::Range<usize>,
}

/// Whether a resolved object comes out in the direction the selection had.
///
/// A pair object keeps it. The object has an opening end and a closing end, and
/// the direction is what says which of them the cursor sits on, so a backward
/// selection over a pair means something a forward one does not. Every other
/// object comes out forward, having no two ends to tell apart that way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ObjectDirection {
    Keep,
    Forward,
}

pub(super) fn select_textobject_around(stoat: &mut Stoat) -> UpdateEffect {
    let count = super::arming_count(stoat);
    stoat.pending_textobject_select = Some((TextobjectMode::Around, count));
    UpdateEffect::Redraw
}

pub(super) fn select_textobject_inner(stoat: &mut Stoat) -> UpdateEffect {
    let count = super::arming_count(stoat);
    stoat.pending_textobject_select = Some((TextobjectMode::Inner, count));
    UpdateEffect::Redraw
}

/// Select the textobject the type-char + mode chord names around every cursor.
///
/// Each selection resolves its own object from its own cursor, so cursors in
/// different words or pairs each take theirs. A selection whose object does not
/// resolve keeps the range it had. The chord is a no-op when the type char names
/// no textobject, or when no cursor is inside one.
///
/// `count` names the Nth enclosing pair for the pair types, and that many
/// paragraphs for `p`. The word, tree-sitter, and change types have no meaning
/// to give it.
///
/// Cursors resolving to the same object end as one selection, the collection
/// merging selections that overlap.
pub(crate) fn execute_select_textobject(
    stoat: &mut Stoat,
    mode: TextobjectMode,
    ch: char,
    count: usize,
) -> UpdateEffect {
    stoat.last_motion = Some(crate::action_handlers::LastMotion::TextObject { mode, ch, count });
    let ws = stoat.active_workspace_mut();
    let Some((editor_id, _)) = pane_editor_ids(ws) else {
        return UpdateEffect::None;
    };

    let (buffer_id, cursors, change_hunks) = {
        let editor = ws.editors.get_mut(editor_id).expect("editor");
        let buffer_id = editor.buffer_id;
        let display_snapshot = editor.display_map.snapshot();
        let buffer_snapshot = display_snapshot.buffer_snapshot();
        let cursors: Vec<(usize, SelectionOffsets)> = editor
            .selections
            .all_anchors()
            .iter()
            .map(|sel| {
                let tail_off = buffer_snapshot.resolve_anchor(&sel.tail());
                let head_off = buffer_snapshot.resolve_anchor(&sel.head());
                let cursor = stoat_text::cursor_offset(buffer_snapshot.rope(), tail_off, head_off);
                let span = buffer_snapshot.resolve_anchor(&sel.start)
                    ..buffer_snapshot.resolve_anchor(&sel.end);
                (sel.id, SelectionOffsets { cursor, span })
            })
            .collect();

        // Resolving every hunk's anchors is the work the gutter does per frame,
        // so only the one chord that reads hunks pays for it. None here means
        // the buffer has no diff at all, which the change object refuses over.
        let change_hunks = (ch == 'g').then(|| {
            display_snapshot.diff_map().map(|diff_map| {
                diff_map
                    .live_hunks(buffer_snapshot)
                    .in_range(0..u32::MAX)
                    .map(|(_, rows)| rows)
                    .collect::<Vec<_>>()
            })
        });
        (buffer_id, cursors, change_hunks)
    };

    let change_hunks = match change_hunks {
        Some(None) => {
            stoat.set_status("no diff for this buffer");
            return UpdateEffect::None;
        },
        Some(Some(hunks)) => hunks,
        None => Vec::new(),
    };
    let ws = stoat.active_workspace_mut();

    // The closest-pair object is the one that reads skip zones, and collecting
    // them walks the tree over a window tens of kilobytes wide. Every cursor
    // asks the same question of the same tree, so they ask it once between
    // them.
    let mut scans = (ch == 'm')
        .then(|| super::surround::shared_pair_scans(cursors.iter().map(|(_, at)| at.cursor)));

    let targets: HashMap<usize, (std::ops::Range<usize>, ObjectDirection)> = cursors
        .iter()
        .filter_map(|(id, at)| {
            find_textobject(
                ws,
                buffer_id,
                at,
                ObjectRequest { mode, ch, count },
                &change_hunks,
                scans.as_mut(),
            )
            .map(|target| (*id, target))
        })
        .collect();
    // The scans borrow the workspace, and the transform below needs it back.
    drop(scans);

    if targets.is_empty() {
        return UpdateEffect::None;
    }

    let editor = ws.editors.get_mut(editor_id).expect("editor still exists");
    let new_display = editor.display_map.snapshot();
    let new_buf = new_display.buffer_snapshot();
    editor.selections.transform(new_buf, |sel| {
        let Some((range, direction)) = targets.get(&sel.id) else {
            return sel.clone();
        };
        let mut new = sel.clone();
        new.start = new_buf.anchor_at(range.start, Bias::Right);
        new.end = new_buf.anchor_at(range.end, Bias::Left);
        new.reversed = match direction {
            ObjectDirection::Keep => sel.reversed,
            ObjectDirection::Forward => false,
        };
        new.goal = SelectionGoal::None;
        new
    });
    UpdateEffect::Redraw
}

/// The byte range of the textobject `ch` names around one cursor, or `None`
/// when the chord names no type or nothing of that type encloses the cursor.
///
/// Taking a single cursor is what lets every selection resolve its own object.
/// The tree-sitter types therefore run their query once per cursor, which is
/// the cost of the objects being per cursor at all.
///
/// `change_hunks` carries the live diff rows the `g` type reads, and is empty
/// for every other type. The caller resolves them once for the whole chord.
///
/// `span` is what the selection covers now, which only the closest-pair type
/// reads, to reach past a pair the selection already holds.
///
/// Each arm names the direction its object comes out in, so the rule stays with
/// the type that decides it rather than in a second table beside this one.
/// The object one press asked for, as typed.
#[derive(Clone, Copy)]
struct ObjectRequest {
    mode: TextobjectMode,
    /// The object key: `f` for a function, `m` for the closest enclosing pair,
    /// a bracket for that bracket.
    ch: char,
    /// How many objects out to reach, so a count of two takes the pair around
    /// the one a count of one would.
    count: usize,
}

fn find_textobject<'a>(
    ws: &'a crate::workspace::Workspace,
    buffer_id: crate::buffer::BufferId,
    at: &SelectionOffsets,
    request: ObjectRequest,
    change_hunks: &[std::ops::Range<u32>],
    scans: Option<&mut super::surround::PairScans<'a>>,
) -> Option<(std::ops::Range<usize>, ObjectDirection)> {
    let ObjectRequest { mode, ch, count } = request;
    let SelectionOffsets { cursor, span } = at;
    let cursor = *cursor;
    let skip = count.saturating_sub(1);
    let forward = |range: std::ops::Range<usize>| (range, ObjectDirection::Forward);
    match ch {
        'p' => {
            let buffer = ws.buffers.get(buffer_id).expect("buffer");
            let guard = buffer.read().expect("poisoned");
            find_textobject_paragraph(guard.rope(), cursor, mode, count).map(forward)
        },
        'f' | 't' | 'a' | 'c' | 'T' | 'e' | 'x' => {
            let kind = match ch {
                'f' => "function",
                't' => "class",
                'a' => "parameter",
                'c' => "comment",
                'T' => "test",
                'e' => "entry",
                'x' => "xml-element",
                _ => unreachable!(),
            };
            find_textobject_treesitter(ws, buffer_id, cursor, kind, mode).map(forward)
        },
        'g' => {
            let buffer = ws.buffers.get(buffer_id).expect("buffer");
            let guard = buffer.read().expect("poisoned");
            find_textobject_change(guard.rope(), cursor, change_hunks).map(forward)
        },
        'm' => {
            let rope = {
                let buffer = ws.buffers.get(buffer_id).expect("buffer");
                buffer.read().expect("poisoned").rope().clone()
            };
            let snapshot = ws.buffers.syntax_map(buffer_id).map(|m| m.snapshot());
            let tree = super::surround::deepest_tree_at(snapshot, cursor);
            // A caller with no shared scans collects one for this cursor, which
            // is what a single-cursor path wants anyway.
            let owned;
            let scan = match scans {
                Some(scans) => scans.scan_for(tree, cursor),
                None => {
                    owned = crate::action_handlers::movement::PairScan::around(tree, cursor);
                    &owned
                },
            };
            super::surround::closest_surround_pair(&rope, cursor, scan, skip, span.clone()).map(
                |(open, close, open_off, close_off)| {
                    (
                        pair_to_range(open, close, open_off, close_off, mode),
                        ObjectDirection::Keep,
                    )
                },
            )
        },
        'w' | 'W' => {
            let buffer = ws.buffers.get(buffer_id).expect("buffer");
            let guard = buffer.read().expect("poisoned");
            find_textobject_word(guard.rope(), cursor, mode, ch == 'W').map(forward)
        },
        pair if !pair.is_ascii_alphanumeric() => {
            let (open, close) = super::surround::surround_pair_for(pair);
            super::surround::surround_pair_at(ws, buffer_id, cursor, open, close, skip).map(
                |(open_off, close_off)| {
                    (
                        pair_to_range(open, close, open_off, close_off, mode),
                        ObjectDirection::Keep,
                    )
                },
            )
        },
        _ => None,
    }
}

/// The byte range of the diff hunk `cursor` sits on, as whole lines.
///
/// The range runs from the start of the hunk's first row to the start of the
/// row after its last, so it carries the final row's line ending the way a
/// linewise selection does.
///
/// A deletion or move seam covers no rows of the buffer, and answers `None`
/// rather than a cursor-width range at the seam. Around and inside resolve
/// alike, since a hunk has no delimiters to sit outside of.
fn find_textobject_change(
    rope: &Rope,
    cursor: usize,
    change_hunks: &[std::ops::Range<u32>],
) -> Option<std::ops::Range<usize>> {
    let row = rope.offset_to_point(cursor).row;
    let rows = change_hunks
        .iter()
        .find(|rows| rows.start <= row && row < rows.end)?;

    let start = rope.point_to_offset(Point::new(rows.start, 0));
    let end = rope.point_to_offset(Point::new(rows.end, 0));
    Some(start..end)
}

/// Byte range for a resolved surround pair, given the delimiter chars
/// and their offsets. Inner excludes both delimiters; Around spans from
/// the open delimiter through the close.
fn pair_to_range(
    open: char,
    close: char,
    open_off: usize,
    close_off: usize,
    mode: TextobjectMode,
) -> std::ops::Range<usize> {
    match mode {
        TextobjectMode::Inner => open_off + open.len_utf8()..close_off,
        TextobjectMode::Around => open_off..close_off + close.len_utf8(),
    }
}

/// Run the focused buffer's
/// [`textobject_query_for`](stoat_language::Language::textobject_query_for)
/// `<kind>` over the deepest syntax layer covering `cursor`, looking for the
/// smallest capture named `<kind>.{around|inside}`. Returns the
/// matching byte range or `None` when the language has no textobjects
/// query, the cursor is outside any capture, or the capture name is
/// absent from the query (e.g. a language whose textobjects.scm has
/// no `class.around`).
fn find_textobject_treesitter(
    ws: &crate::workspace::Workspace,
    buffer_id: crate::buffer::BufferId,
    cursor: usize,
    kind: &str,
    mode: TextobjectMode,
) -> Option<std::ops::Range<usize>> {
    let syntax_map = ws.buffers.syntax_map(buffer_id)?;
    let snapshot = syntax_map.snapshot();
    let layer =
        snapshot
            .iter_layers()
            .fold(None::<&stoat_language::SyntaxLayer>, |acc, layer| {
                let start = layer.start_offset as usize;
                let end = layer.end_offset as usize;
                if start <= cursor && end >= cursor {
                    match acc {
                        Some(prev) if prev.depth >= layer.depth => acc,
                        _ => Some(layer),
                    }
                } else {
                    acc
                }
            })?;
    let capture_name = format!("{kind}.{}", mode.capture_suffix());
    let query = layer.language.textobject_query_for(&capture_name)?;
    let buffer = ws.buffers.get(buffer_id)?;
    let guard = buffer.read().ok()?;
    stoat_language::find_smallest_capture_at(
        query,
        layer.tree.root_node(),
        guard.rope(),
        &capture_name,
        cursor,
    )
}

/// Line-based paragraph textobject. Walks lines around `cursor`
/// finding the run of non-blank lines (a "paragraph"). Around mode
/// includes the trailing blank-line run; Inner mode trims trailing
/// blanks. A blank line is one whose [`Rope::line_len`] is zero.
///
/// A cursor on a blank line takes a neighbouring paragraph, which side
/// decided by [`blank_row_anchor`].
///
/// Returns `None` when `cursor` sits on a blank line and no
/// surrounding paragraph extends across it (i.e. the buffer has no
/// non-blank line at all, or only blank lines around the cursor).
fn find_textobject_paragraph(
    rope: &Rope,
    cursor: usize,
    mode: TextobjectMode,
    count: usize,
) -> Option<std::ops::Range<usize>> {
    let max_row = rope.max_point().row;
    let cursor_row = rope.offset_to_point(cursor).row;
    if rope.is_empty() {
        return None;
    }

    // One lookup across every scan below, so the windows it reads carry from
    // the outward search to the paragraph's ends.
    let mut blanks = BlankRows::new(rope);

    if blanks.is_blank(cursor_row) {
        let anchor_row = blank_row_anchor(cursor_row, max_row, &mut blanks)?;
        return paragraph_range_starting_from(rope, anchor_row, mode, max_row, &mut blanks, count);
    }

    paragraph_range_starting_from(rope, cursor_row, mode, max_row, &mut blanks, count)
}

/// The row whose paragraph a cursor on the blank row `cursor_row` selects.
///
/// A blank row directly above a paragraph belongs to the paragraph it opens, so
/// it reaches forward. Any other blank row -- one closing the buffer, or one
/// with more blanks after it -- reaches back to the paragraph behind it, and
/// looks forward only when there is nothing behind it.
///
/// `None` when the buffer holds no non-blank row at all.
fn blank_row_anchor(cursor_row: u32, max_row: u32, blanks: &mut BlankRows<'_>) -> Option<u32> {
    if cursor_row < max_row && !blanks.is_blank(cursor_row + 1) {
        return Some(cursor_row + 1);
    }

    let mut probe = cursor_row;
    while probe > 0 {
        probe -= 1;
        if !blanks.is_blank(probe) {
            return Some(probe);
        }
    }

    let mut probe = cursor_row;
    while probe < max_row {
        probe += 1;
        if !blanks.is_blank(probe) {
            return Some(probe);
        }
    }
    None
}

/// The paragraph holding `anchor_row`, and the `count - 1` paragraphs after it.
///
/// Only the end reaches for the count. The start is where the anchor's own
/// paragraph starts, whatever the count, and the blank rows between the
/// paragraphs taken stay inside the range. A count past the last paragraph
/// stops at the buffer's end rather than answering `None`.
fn paragraph_range_starting_from(
    rope: &Rope,
    anchor_row: u32,
    mode: TextobjectMode,
    max_row: u32,
    blanks: &mut BlankRows<'_>,
    count: usize,
) -> Option<std::ops::Range<usize>> {
    let mut start_row = anchor_row;
    while start_row > 0 && !blanks.is_blank(start_row - 1) {
        start_row -= 1;
    }
    let mut end_row = anchor_row;
    while end_row < max_row && !blanks.is_blank(end_row + 1) {
        end_row += 1;
    }
    for _ in 1..count {
        let Some(next_row) = next_paragraph_row(end_row, max_row, blanks) else {
            break;
        };
        end_row = next_row;
        while end_row < max_row && !blanks.is_blank(end_row + 1) {
            end_row += 1;
        }
    }
    let start = rope.point_to_offset(Point::new(start_row, 0));
    let inner_end = end_of_line_offset(rope, end_row);
    match mode {
        TextobjectMode::Inner => Some(start..inner_end),
        TextobjectMode::Around => {
            let mut tail_row = end_row;
            while tail_row < max_row && blanks.is_blank(tail_row + 1) {
                tail_row += 1;
            }
            let around_end = if tail_row == end_row {
                inner_end
            } else {
                end_of_line_offset(rope, tail_row)
            };
            Some(start..around_end)
        },
    }
}

/// The first row of the paragraph after the one ending at `end_row`, or `None`
/// when only blank rows are left.
fn next_paragraph_row(end_row: u32, max_row: u32, blanks: &mut BlankRows<'_>) -> Option<u32> {
    let mut row = end_row;
    while row < max_row {
        row += 1;
        if !blanks.is_blank(row) {
            return Some(row);
        }
    }
    None
}

fn end_of_line_offset(rope: &Rope, row: u32) -> usize {
    let max = rope.max_point();
    if row >= max.row {
        rope.len()
    } else {
        rope.point_to_offset(Point::new(row + 1, 0))
    }
}

/// Word textobject over the char at `cursor`. Inner spans the run of
/// chars sharing the cursor char's category; Around also swallows the
/// trailing whitespace run, or the leading run when there is no trailing
/// whitespace. `long` (the `W` object) splits only on whitespace and
/// line endings, so a token like `foo.bar` stays whole.
///
/// Returns `None` when the cursor sits on whitespace or a line ending,
/// where there is no word to select.
fn find_textobject_word(
    rope: &Rope,
    cursor: usize,
    mode: TextobjectMode,
    long: bool,
) -> Option<std::ops::Range<usize>> {
    let word_start = find_word_boundary(rope, cursor, false, long);
    let word_end = match rope.chars_at(cursor).next() {
        Some(c)
            if !matches!(
                stoat_text::categorize_char(c),
                CharCategory::Whitespace | CharCategory::Eol
            ) =>
        {
            find_word_boundary(rope, cursor + c.len_utf8(), true, long)
        },
        _ => cursor,
    };

    // The two ends meet only where there is no word to take, which is on
    // whitespace or an end of line. The selection collapses to a cursor there.
    // Around collapses as well, since it has no word for the whitespace to sit
    // around.
    if word_start == word_end {
        return Some(word_start..word_end);
    }

    match mode {
        TextobjectMode::Inner => Some(word_start..word_end),
        TextobjectMode::Around => {
            let trailing: usize = rope
                .chars_at(word_end)
                .take_while(|c| stoat_text::categorize_char(*c) == CharCategory::Whitespace)
                .map(char::len_utf8)
                .sum();
            if trailing > 0 {
                Some(word_start..word_end + trailing)
            } else {
                let leading: usize = rope
                    .reversed_chars_at(word_start)
                    .take_while(|c| stoat_text::categorize_char(*c) == CharCategory::Whitespace)
                    .map(char::len_utf8)
                    .sum();
                Some(word_start - leading..word_end)
            }
        },
    }
}

/// Byte offset of the word boundary reached by scanning from `pos` in
/// one direction. The scan stops at whitespace and line endings. For
/// short words (`long` false) it also stops where the char category
/// changes (e.g. word to punctuation). `forward` scans toward the end
/// of the buffer, otherwise toward the start.
fn find_word_boundary(rope: &Rope, mut pos: usize, forward: bool, long: bool) -> usize {
    let len = rope.len();
    let boundary = |category: CharCategory, prev: CharCategory, at: usize| {
        !long && category != prev && at != 0 && at != len
    };

    if forward {
        let mut prev = rope
            .reversed_chars_at(pos)
            .next()
            .map_or(CharCategory::Whitespace, stoat_text::categorize_char);
        for ch in rope.chars_at(pos) {
            match stoat_text::categorize_char(ch) {
                CharCategory::Eol | CharCategory::Whitespace => return pos,
                category => {
                    if boundary(category, prev, pos) {
                        return pos;
                    }
                    pos += ch.len_utf8();
                    prev = category;
                },
            }
        }
    } else {
        let mut prev = rope
            .chars_at(pos)
            .next()
            .map_or(CharCategory::Whitespace, stoat_text::categorize_char);
        for ch in rope.reversed_chars_at(pos) {
            match stoat_text::categorize_char(ch) {
                CharCategory::Eol | CharCategory::Whitespace => return pos,
                category => {
                    if boundary(category, prev, pos) {
                        return pos;
                    }
                    pos = pos.saturating_sub(ch.len_utf8());
                    prev = category;
                },
            }
        }
    }
    pos
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rope_of(s: &str) -> Rope {
        let mut r = Rope::new();
        r.push(s);
        r
    }

    #[test]
    fn paragraph_inner_selects_run_of_nonblank_lines() {
        let r = rope_of("alpha\nbeta\n\ngamma\n");
        let range =
            find_textobject_paragraph(&r, 2, TextobjectMode::Inner, 1).expect("paragraph found");
        assert_eq!(range, 0..11);
    }

    #[test]
    fn paragraph_around_includes_trailing_blank() {
        let r = rope_of("alpha\nbeta\n\ngamma\n");
        let range =
            find_textobject_paragraph(&r, 2, TextobjectMode::Around, 1).expect("paragraph found");
        assert_eq!(range, 0..12);
    }

    /// The blank row between the two stays in. One count step takes a run of
    /// text rows and then the blank run after it.
    #[test]
    fn paragraph_count_takes_that_many_paragraphs() {
        let r = rope_of("alpha\n\nbeta\n\ngamma\n");
        let range =
            find_textobject_paragraph(&r, 0, TextobjectMode::Inner, 2).expect("paragraph found");
        assert_eq!(range, 0..12);
    }

    #[test]
    fn paragraph_count_around_keeps_the_trailing_blanks() {
        let r = rope_of("alpha\n\nbeta\n\ngamma\n");
        let range =
            find_textobject_paragraph(&r, 0, TextobjectMode::Around, 2).expect("paragraph found");
        assert_eq!(range, 0..13);
    }

    #[test]
    fn paragraph_count_past_the_last_stops_at_the_buffer_end() {
        let r = rope_of("alpha\n\nbeta\n\ngamma\n");
        let range =
            find_textobject_paragraph(&r, 0, TextobjectMode::Inner, 9).expect("paragraph found");
        assert_eq!(range, 0..19, "every paragraph, not None");
    }

    #[test]
    fn paragraph_cursor_on_blank_line_takes_the_paragraph_it_opens() {
        let r = rope_of("alpha\n\nbeta\n");
        let range = find_textobject_paragraph(&r, 6, TextobjectMode::Inner, 1)
            .expect("neighbour paragraph found");
        assert_eq!(range, 7..12, "the paragraph below, not the one above");
    }

    /// A blank row closing the buffer opens nothing, so it reaches back.
    #[test]
    fn paragraph_cursor_on_the_last_blank_line_reaches_back() {
        let r = rope_of("alpha\n\n");
        let range = find_textobject_paragraph(&r, 6, TextobjectMode::Inner, 1)
            .expect("neighbour paragraph found");
        assert_eq!(range, 0..6);
    }

    /// The forward rule claims the row above a paragraph alone. A blank row
    /// with another blank after it is not that row.
    #[test]
    fn paragraph_cursor_inside_a_run_of_blanks_reaches_back() {
        let r = rope_of("alpha\n\n\nbeta\n");
        let range = find_textobject_paragraph(&r, 6, TextobjectMode::Inner, 1)
            .expect("neighbour paragraph found");
        assert_eq!(range, 0..6);
    }

    #[test]
    fn paragraph_empty_buffer_is_none() {
        let r = rope_of("");
        assert_eq!(
            find_textobject_paragraph(&r, 0, TextobjectMode::Inner, 1),
            None
        );
    }

    #[test]
    fn paragraph_no_blank_lines_selects_whole_buffer() {
        let r = rope_of("alpha\nbeta\ngamma\n");
        let range =
            find_textobject_paragraph(&r, 7, TextobjectMode::Inner, 1).expect("paragraph found");
        assert_eq!(range, 0..17);
    }

    #[test]
    fn word_inner_selects_word() {
        let r = rope_of("hello world\n");
        assert_eq!(
            find_textobject_word(&r, 2, TextobjectMode::Inner, false),
            Some(0..5)
        );
    }

    #[test]
    fn word_around_includes_trailing_space() {
        let r = rope_of("hello world\n");
        assert_eq!(
            find_textobject_word(&r, 2, TextobjectMode::Around, false),
            Some(0..6)
        );
    }

    #[test]
    fn word_inner_selects_punctuation_run() {
        let r = rope_of("a::b\n");
        assert_eq!(
            find_textobject_word(&r, 1, TextobjectMode::Inner, false),
            Some(1..3)
        );
    }

    #[test]
    fn long_word_spans_punctuation() {
        let r = rope_of("foo.bar\n");
        assert_eq!(
            find_textobject_word(&r, 2, TextobjectMode::Inner, true),
            Some(0..7)
        );
    }

    #[test]
    fn word_on_whitespace_collapses_to_a_cursor() {
        let r = rope_of("a b\n");
        assert_eq!(
            find_textobject_word(&r, 1, TextobjectMode::Inner, false),
            Some(1..1)
        );
        assert_eq!(
            find_textobject_word(&r, 1, TextobjectMode::Around, false),
            Some(1..1),
            "no word for the whitespace to sit around"
        );
    }

    #[test]
    fn word_around_uses_leading_when_no_trailing() {
        let r = rope_of("a bb\n");
        assert_eq!(
            find_textobject_word(&r, 3, TextobjectMode::Around, false),
            Some(1..4)
        );
    }
}
