use crate::{
    review,
    review::{ReviewRow, ReviewSide},
};
use std::{collections::HashSet, ops::Range, sync::Arc};
use stoat_host_git::ConflictedFile;
use stoat_language::{
    Language,
    structural_diff::{self, TreeCache},
};
use stoat_text::LineEnding;

/// The lines around the marker block of a chunk.
const OURS_MARKER: &str = "<<<<<<< ours";
const THEIRS_MARKER: &str = ">>>>>>> theirs";

/// One row of the three-column merge view, aligning the common ancestor with
/// the two sides of a conflict.
///
/// A row either pairs a single ancestor line with the ours and theirs lines
/// that descend from it (`base` set), or carries an inserted line with no
/// ancestor line (`base` None), of one side or of both. A line that both insert
/// differs at most in its whitespace.
///
/// `conflict` is set where the two sides change the text at this row in
/// different ways, and on the rows of a change that conflicts as a whole, except
/// where both sides have the same line. It is set too on a line that one side adds
/// to a block that the other side indents anew.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeRow {
    pub base: Option<ReviewSide>,
    pub ours: Option<ReviewSide>,
    pub theirs: Option<ReviewSide>,
    pub conflict: bool,
    /// Set on the lines of a change that conflicts as a whole, and on the rows of
    /// [`line_up`] in conflict. A chunk with such a row never resolves by itself. It
    /// can hold one half of the change and another chunk the rest, a line of theirs
    /// beside an ancestor line that the line does not stand for, or a line whose place
    /// is open, see [`contest_moves`] and [`place_lines`].
    whole: bool,
    /// The line that one side adds at this row, at the indentation of the block
    /// around it that the other side indents anew.
    reindented: Option<String>,
}

/// Align `ancestor` against `ours` and `theirs` into three-column merge rows.
///
/// Each side is diffed against the ancestor, then the two aligned walks are
/// merged on their shared ancestor lines. Rows for the same ancestor line pair
/// into one [`MergeRow`], and insertions interleave after their preceding
/// ancestor line with ours before theirs. A change that both sides make is in the
/// rows once, even where their diffs put it at different places. Only a short one
/// can be in them twice, with unchanged lines between those places.
///
/// A row is a conflict when both sides changed the ancestor line it covers and
/// not alike. The lines that both sides insert at one place conflict where they
/// differ. A change of one side that replaces lines by more or fewer lines
/// conflicts as a whole where the other side changes something in it, because
/// its lines do not stand for the ancestor's lines one by one.
///
/// A line that one side adds to a block that the other side indents anew is in
/// conflict too, because it would fall out of the block at its own indentation.
/// The change of the other side conflicts as a whole where nothing tells whether
/// the line belongs to the block.
///
/// Both sides can indent a line alike and still put it under different lines. Their
/// changes around it then conflict as a whole, because the line can have only one
/// of the two places.
pub fn build_merge_rows(
    ancestor: &str,
    ours: &str,
    theirs: &str,
    language: Option<&Arc<Language>>,
) -> Vec<MergeRow> {
    // Both walks diff against the same ancestor, so the memo is what stops it
    // being parsed twice. It lives only as long as this call, since the two
    // walks are the whole repeat.
    let ancestor_tree = TreeCache::default();
    let ours_rows = review::aligned_rows(ancestor, ours, language, Some(&ancestor_tree));
    let theirs_rows = review::aligned_rows(ancestor, theirs, language, Some(&ancestor_tree));

    let mut rows = Vec::new();
    let mut i = 0;
    let mut j = 0;

    loop {
        let mut added = insertions(&ours_rows[i..], Side::Ours);
        let theirs_added = insertions(&theirs_rows[j..], Side::Theirs);
        i += added.len();
        j += theirs_added.len();
        let both_insert = !added.is_empty() && !theirs_added.is_empty();
        added.extend(theirs_added);
        rows.extend(if both_insert { line_up(&added) } else { added });

        let (Some(ours_row), Some(theirs_row)) = (ours_rows.get(i), theirs_rows.get(j)) else {
            break;
        };
        let (base, ours_side, _) = row_parts(ours_row);
        let (_, theirs_side, _) = row_parts(theirs_row);
        let mut row = MergeRow {
            base: base.cloned(),
            ours: ours_side.cloned(),
            theirs: theirs_side.cloned(),
            conflict: false,
            whole: false,
            reindented: None,
        };
        row.conflict = sides_differ(&row)
            && changes_line(&row, Side::Ours)
            && changes_line(&row, Side::Theirs);
        rows.push(row);
        i += 1;
        j += 1;
    }

    line_up_shared_changes(&mut rows);
    line_up_distant_changes(&mut rows);
    contest_moves(&mut rows);
    place_lines(&mut rows, Side::Ours);
    place_lines(&mut rows, Side::Theirs);

    // A change that conflicts as a whole can reach into a change of the other
    // side, which then conflicts too.
    let in_conflict = |rows: &[MergeRow]| rows.iter().filter(|row| row.conflict).count();
    loop {
        let before = in_conflict(&rows);
        widen_conflicts(&mut rows, Side::Ours);
        widen_conflicts(&mut rows, Side::Theirs);
        if in_conflict(&rows) == before {
            return rows;
        }
    }
}

/// The lines that `side` inserts at the start of its `rows`, in a row each.
fn insertions(rows: &[ReviewRow], side: Side) -> Vec<MergeRow> {
    rows.iter()
        .map_while(|row| match row_parts(row) {
            (None, Some(line), _) => Some(inserted(line, side)),
            _ => None,
        })
        .collect()
}

/// The row of a `line` that `side` inserts and the other side does not.
fn inserted(line: &ReviewSide, side: Side) -> MergeRow {
    let line_of = |of: Side| (side == of).then(|| line.clone());
    MergeRow {
        base: None,
        ours: line_of(Side::Ours),
        theirs: line_of(Side::Theirs),
        conflict: false,
        whole: false,
        reindented: None,
    }
}

/// Line up the changes that both sides make but whose lines stand in different
/// rows.
///
/// Each side is diffed on its own, so a change that both make can come out at two
/// places when one side also changes something beside it. The merge would have an
/// inserted line twice then, and lose both of two equal lines where each side
/// deletes one.
///
/// A run of changed rows has such a change when the two sides have more lines in
/// common than its rows show. An unchanged row ends a run, because an equal line
/// behind one is often a change of its own. [`line_up_distant_changes`] looks past
/// it for longer changes.
fn line_up_shared_changes(rows: &mut Vec<MergeRow>) {
    let is_changed =
        |row: &MergeRow| changes_line(row, Side::Ours) || changes_line(row, Side::Theirs);

    let mut end = rows.len();
    while let Some(last) = rows[..end].iter().rposition(is_changed) {
        let kept = rows[..last].iter().rposition(|row| !is_changed(row));
        let start = kept.map_or(0, |row| row + 1);
        end = start;

        if let Some(lined_up) = line_up_for(1, &rows[start..=last]) {
            rows.splice(start..=last, lined_up);
        }
    }
}

/// Line up the changes that both sides make but whose lines stand in different
/// rows with unchanged rows between them.
///
/// The merge would have such a change twice, a whole function included. A
/// comparison of the two sides with each other finds the lines that stand in two
/// rows. The rows between line up if that brings at least two lines more in common.
/// One more is not enough, because two separate changes often have a line such as a
/// closing brace in common.
fn line_up_distant_changes(rows: &mut Vec<MergeRow>) {
    let mut spans: Vec<Range<usize>> = Vec::new();
    for (ours, theirs) in rows_in_common(rows) {
        let (first, last) = (ours.min(theirs), ours.max(theirs));
        match spans.last_mut() {
            Some(span) if first < span.end => span.end = last + 1,
            _ if first < last => spans.push(first..last + 1),
            _ => {},
        }
    }

    for span in spans.into_iter().rev() {
        if let Some(lined_up) = line_up_for(2, &rows[span.clone()]) {
            rows.splice(span, lined_up);
        }
    }
}

/// `part` lined up, if the two sides then have at least `more` lines in common
/// beyond those of its rows.
///
/// Both sides have to change something in `part`. What one side alone moves or
/// wraps is no change of the other side, although they have its lines in common.
fn line_up_for(more: usize, part: &[MergeRow]) -> Option<Vec<MergeRow>> {
    let changed_by = |side: Side| part.iter().any(|row| changes_line(row, side));
    if !changed_by(Side::Ours) || !changed_by(Side::Theirs) {
        return None;
    }

    let lined_up = line_up(part);
    (lines_in_common(&lined_up) >= lines_in_common(part) + more).then_some(lined_up)
}

/// How many of `rows` have a line on both sides that differs at most in its
/// indentation.
fn lines_in_common(rows: &[MergeRow]) -> usize {
    rows.iter()
        .filter_map(|row| side_line(row, Side::Ours).zip(side_line(row, Side::Theirs)))
        .filter(|(ours, theirs)| ours.trim() == theirs.trim())
        .count()
}

/// The lines of `rows` with each line that both sides have in one row, whatever
/// its indentation.
///
/// The lines between two of those stand ours before theirs, so a pick of both
/// sides keeps each side's lines in one piece. An ancestor line stays beside the
/// line that ours has for it.
///
/// Every row in which the sides differ conflicts and never resolves by itself.
/// The line of theirs can stand for another ancestor line than the one beside it,
/// so nothing tells whether theirs only indents it.
fn line_up(rows: &[MergeRow]) -> Vec<MergeRow> {
    let mut lined_up = Vec::with_capacity(rows.len());
    let (mut ours_from, mut theirs_from) = (0, 0);
    let end = (rows.len(), rows.len());
    for (ours_to, theirs_to) in rows_in_common(rows).into_iter().chain([end]) {
        let ours_alone = rows[ours_from..ours_to]
            .iter()
            .filter(|row| row.base.is_some() || row.ours.is_some())
            .map(|row| MergeRow {
                theirs: None,
                ..row.clone()
            });
        let theirs_alone = rows[theirs_from..theirs_to]
            .iter()
            .filter_map(|row| row.theirs.as_ref())
            .map(|line| inserted(line, Side::Theirs));
        lined_up.extend(ours_alone.chain(theirs_alone));

        if let (Some(row), Some(other)) = (rows.get(ours_to), rows.get(theirs_to)) {
            lined_up.push(MergeRow {
                theirs: other.theirs.clone(),
                ..row.clone()
            });
        }
        (ours_from, theirs_from) = (ours_to + 1, theirs_to + 1);
    }

    for row in &mut lined_up {
        row.conflict = sides_differ(row);
        row.whole = row.conflict;
    }
    lined_up
}

/// The lines of `rows` that both sides have, whatever their indentation, each as
/// the row of ours and the row of theirs that it stands in.
fn rows_in_common(rows: &[MergeRow]) -> Vec<(usize, usize)> {
    let lines_of = |side: Side| -> (Vec<usize>, Vec<&str>) {
        rows.iter()
            .enumerate()
            .filter_map(|(at, row)| Some((at, side_line(row, side)?)))
            .unzip()
    };
    let (ours_at, ours) = lines_of(Side::Ours);
    let (theirs_at, theirs) = lines_of(Side::Theirs);

    structural_diff::align_lines(&ours, &theirs)
        .into_iter()
        .filter_map(|(at, to)| at.zip(to))
        .filter(|&(at, to)| ours[at].trim() == theirs[to].trim())
        .map(|(at, to)| (ours_at[at], theirs_at[to]))
        .collect()
}

/// Put the changes in conflict that indent an ancestor line alike, but under
/// different lines.
///
/// A line is under the nearest one above that stands further to the left. One side can
/// put a line under the one above it, and the other side under one that it adds between
/// them. Or both have it under one line, and only one of them moves that line too.
///
/// The line itself then reads the same in both. Only the lines above tell that the two
/// changes are not one.
fn contest_moves(rows: &mut [MergeRow]) {
    let apart: Vec<usize> = {
        let ours = parents(rows, Side::Ours);
        let theirs = parents(rows, Side::Theirs);
        let is_apart = |&at: &usize| is_indented_alike(&rows[at]) && ours[at] != theirs[at];
        (0..rows.len()).filter(is_apart).collect()
    };

    for side in [Side::Ours, Side::Theirs] {
        let mut end = 0;
        for &at in &apart {
            if at >= end {
                let change = change_around(rows, at..at + 1, side);
                end = change.end;
                mark_whole(&mut rows[change]);
            }
        }
    }
}

/// Whether both sides indent the ancestor line of `row` anew and alike.
fn is_indented_alike(row: &MergeRow) -> bool {
    let from = indent(base_line(row));
    let to = indent(side_line(row, Side::Ours));

    from.is_some() && to != from && to == indent(side_line(row, Side::Theirs))
}

/// The row and the indentation of the line that each line of `side` is under.
fn parents(rows: &[MergeRow], side: Side) -> Vec<Option<(usize, usize)>> {
    let mut above: Vec<(usize, usize)> = Vec::new();
    rows.iter()
        .enumerate()
        .map(|(at, row)| {
            let width = indent(side_line(row, side))?.len();
            while above.last().is_some_and(|&(_, indent)| indent >= width) {
                above.pop();
            }

            let parent = above.last().copied();
            above.push((at, width));
            parent
        })
        .collect()
}

/// Let the lines that `side` adds to a block go along with it where the other side
/// indents the block anew.
///
/// Such a line comes with the ancestor's indentation, so it would fall out of the
/// block. It shifts with the lines above and below it where these shift alike. Its
/// chunk then resolves by itself.
///
/// The change of the other side conflicts as a whole where nothing tells whether the
/// line belongs to the block. A line that stands further to the left than the block
/// is none of its lines and stays as it is.
fn place_lines(rows: &mut [MergeRow], side: Side) {
    let other = side.other();
    let is_placed = |row: &MergeRow| is_added_by(row, side) || is_rewritten_once(row);

    let mut end = 0;
    while let Some(skipped) = rows[end..].iter().position(is_placed) {
        let start = end + skipped;
        let next = rows[start..].iter().position(|row| !is_placed(row));
        end = next.map_or(rows.len(), |row| start + row);

        let reindented: Option<Vec<String>> = match shift_around(rows, start..end, other) {
            Some(Shift::Stays) => continue,
            Some(shift) => rows[start..end]
                .iter()
                .map(|row| shift.apply(side_line(row, side)?))
                .collect(),
            None => None,
        };

        if let Some(lines) = reindented {
            for (row, line) in rows[start..end].iter_mut().zip(lines) {
                row.conflict = true;
                row.reindented = Some(line);
            }
            continue;
        }

        // An unchanged line between the two changes keeps them apart.
        let change = change_around(rows, start..end, other);
        let is_changed = |row: &MergeRow| changes_line(row, other);
        if rows[change.clone()].iter().any(is_changed) {
            end = change.end;
            mark_whole(&mut rows[change]);
        }
    }
}

/// Whether `side` alone adds the line at `row`, maybe in the place of a blank one.
fn is_added_by(row: &MergeRow, side: Side) -> bool {
    let line = side_line(row, side);
    let other_line = side_line(row, side.other());
    let is_blank = |line: Option<&str>| line.is_some() && indent(line).is_none();

    match base_line(row) {
        None => line.is_some() && other_line.is_none(),
        base => is_blank(base) && is_blank(other_line) && indent(line).is_some(),
    }
}

/// Whether both sides indent the ancestor line of `row` alike and one of them
/// rewrites it too.
///
/// The diff pairs lines without a match by their order. So the rewritten line can be
/// another one than the ancestor's, with an indentation of its own.
fn is_rewritten_once(row: &MergeRow) -> bool {
    is_indented_alike(row) && only_indents(row, Side::Ours) != only_indents(row, Side::Theirs)
}

/// How the lines that the other side has at `placed` shift with the block around them
/// that `side` indents anew.
///
/// They stay where neither the first nor the last of them can belong to such a block.
///
/// `None` where one can but nothing tells it. The lines above and below do not shift
/// alike then, one of the lines stands to the left of the block, or both sides have
/// indented one of them.
fn shift_around(rows: &[MergeRow], placed: Range<usize>, side: Side) -> Option<Shift<'_>> {
    let indents: Vec<&str> = rows[placed.clone()]
        .iter()
        .filter_map(|row| indent(side_line(row, side.other())))
        .collect();
    let (Some(first), Some(last)) = (indents.first(), indents.last()) else {
        return Some(Shift::Stays);
    };
    let least = indents.iter().min_by_key(|indent| indent.len())?;

    let above = || shifts(rows[..placed.start].iter().rev(), side);
    let below = || shifts(rows[placed.end..].iter(), side);
    if !may_belong(first, above()) && !may_belong(last, below()) {
        return Some(Shift::Stays);
    }

    let (_, shift) = above().next()?;
    let (_, shift_below) = below().next()?;
    let is_inside = may_belong(least, above()) || may_belong(least, below());
    let is_added = !rows[placed].iter().any(is_rewritten_once);
    shift.filter(|_| shift == shift_below && is_inside && is_added)
}

/// The indentation of each ancestor line that `side` still has in `rows`, and the
/// shift that it gives the line.
fn shifts<'a>(
    rows: impl Iterator<Item = &'a MergeRow>,
    side: Side,
) -> impl Iterator<Item = (&'a str, Option<Shift<'a>>)> {
    rows.filter(move |row| indent(side_line(row, side)).is_some())
        .filter_map(move |row| Some((indent(base_line(row))?, shift_at(row, side))))
}

/// Whether a line with the indentation `at` can belong to the block that shifts
/// beside it.
///
/// `shifts` has the lines of the block from the nearest one outward. The line cannot
/// belong to them where each of them stands further to the right. A line that is
/// rewritten at its place leaves that open, because the diff can pair the head of a
/// block with a line that comes in front of it.
fn may_belong<'a>(at: &str, shifts: impl Iterator<Item = (&'a str, Option<Shift<'a>>)>) -> bool {
    let mut is_beside = false;
    for (indent, shift) in shifts {
        let is_deeper = indent != at && indent.starts_with(at);
        match shift {
            Some(Shift::Stays) => return false,
            None => return is_beside,
            Some(_) if !is_deeper => return true,
            Some(_) => is_beside = true,
        }
    }
    false
}

/// The rows of the change that `side` makes around `rows[at]`, up to the next
/// ancestor line that it keeps.
fn change_around(rows: &[MergeRow], at: Range<usize>, side: Side) -> Range<usize> {
    let is_kept = |row: &MergeRow| row.base.is_some() && !changes_line(row, side);
    let above = rows[..at.start].iter().rposition(is_kept);
    let below = rows[at.end..].iter().position(is_kept);

    above.map_or(0, |row| row + 1)..below.map_or(rows.len(), |row| at.end + row)
}

/// Put a change of `side` in conflict as a whole where it adds or takes out
/// lines and the other side changes something in it.
///
/// The lines of such a change replace the ancestor's lines together. With only
/// some of them in conflict, a pick of the other side would leave the rest
/// behind.
///
/// A line that `side` only re-indents still stands for its ancestor line. So it
/// parts a change, and a conflict on it stays on its row. A conflict stays
/// within its part too where the other side only re-indents, because the chunk
/// resolves by itself.
fn widen_conflicts(rows: &mut [MergeRow], side: Side) {
    let changes = |row: &MergeRow| changes_line(row, side);

    for span in rows.split_mut(|row| row.base.is_some() && !changes(row)) {
        let first = span.iter().position(changes);
        let last = span.iter().rposition(changes);
        let (Some(first), Some(last)) = (first, last) else {
            continue;
        };
        let change = &mut span[first..=last];

        let mut whole = false;
        for part in change.split_mut(|row| only_indents(row, side)) {
            if is_contested(part, side) && is_reshaped(part, side) {
                whole |= indent_auto_resolution(part).is_none();
                mark_conflict(part);
            }
        }
        if whole {
            mark_whole(change);
        }
    }
}

/// Put `rows` in conflict as a change that never resolves by itself.
fn mark_whole(rows: &mut [MergeRow]) {
    mark_conflict(rows);
    for row in rows {
        row.whole = true;
    }
}

/// Put `rows` in conflict, except the lines that both sides have alike.
fn mark_conflict(rows: &mut [MergeRow]) {
    for row in rows {
        row.conflict |= sides_differ(row) || is_deleted(row);
    }
}

/// Whether the other side changes something in `part`, a run of rows that `side`
/// changes, and not all of it in the same way.
///
/// A line that both sides delete counts where `side` has lines in its place,
/// since those can hold what the other side took out.
fn is_contested(part: &[MergeRow], side: Side) -> bool {
    let writes = part.iter().any(|row| side_line(row, side).is_some());
    let touched =
        |row: &MergeRow| row.conflict || !changes_line(row, side) || (writes && is_deleted(row));
    part.iter().any(touched) && part.iter().any(sides_differ)
}

/// Whether the lines of `side` in `part` do not stand for the ancestor's lines
/// one by one.
///
/// Equal counts are not enough. The diff pairs lines without a match by their
/// order, so a line can stand beside another ancestor line than the one it has
/// the text of.
fn is_reshaped(part: &[MergeRow], side: Side) -> bool {
    let ancestor: HashSet<&str> = part
        .iter()
        .filter_map(|row| row.base.as_ref())
        .map(|base| content_after_ws(&base.text))
        .collect();

    part.iter().any(|row| match side_line(row, side) {
        Some(line) => row.base.is_none() || ancestor.contains(content_after_ws(line)),
        None => row.base.is_some(),
    })
}

/// Whether `side` has another line than the ancestor at `row`.
///
/// Goes by the text, because a diff of the syntax can mark a token on a line
/// whose text stays.
fn changes_line(row: &MergeRow, side: Side) -> bool {
    side_line(row, side) != row.base.as_ref().map(|base| base.text.as_str())
}

/// Whether `side` keeps the ancestor line of `row` but for its indentation.
fn only_indents(row: &MergeRow, side: Side) -> bool {
    match (&row.base, side_line(row, side)) {
        (Some(base), Some(line)) => content_after_ws(&base.text) == content_after_ws(line),
        _ => false,
    }
}

fn sides_differ(row: &MergeRow) -> bool {
    side_line(row, Side::Ours) != side_line(row, Side::Theirs)
}

/// Whether both sides deleted the ancestor line of `row`.
fn is_deleted(row: &MergeRow) -> bool {
    row.ours.is_none() && row.theirs.is_none()
}

/// Split a review row into its (base side, other side, is-changed) parts. `left`
/// is the base (ancestor) side and `right` the other side; a `Context` row is
/// unchanged on both, a `Changed` row is changed with either side possibly
/// absent (a deletion or an insertion).
fn row_parts(row: &ReviewRow) -> (Option<&ReviewSide>, Option<&ReviewSide>, bool) {
    match row {
        ReviewRow::Context { left, right } => (Some(left), Some(right), false),
        ReviewRow::Changed { left, right } => (left.as_ref(), right.as_ref(), true),
    }
}

/// The three-column merge of a conflicted file.
///
/// Holds the aligned merge rows and the conflict chunks carved out of them.
/// Seeds the center column of the `:conflict` view via
/// [`Self::initial_center_text`]. Each chunk's resolution state is then derived
/// from the center text with [`ConflictChunk::classify`] rather than stored, so
/// buffer edits and undo can never desync it.
#[derive(Clone, Debug)]
pub struct MergeDoc {
    pub rows: Vec<MergeRow>,
    pub chunks: Vec<ConflictChunk>,
}

impl MergeDoc {
    /// Align the three stages into merge rows and carve the conflict chunks out
    /// of them.
    pub fn build(
        ancestor: &str,
        ours: &str,
        theirs: &str,
        language: Option<&Arc<Language>>,
    ) -> Self {
        let rows = build_merge_rows(ancestor, ours, theirs, language);

        let mut chunks = Vec::new();
        let mut start = 0;
        for run in rows.chunk_by(|a, b| a.conflict == b.conflict) {
            let row_range = start..start + run.len();
            start = row_range.end;

            // Lines that both sides delete leave nothing to pick.
            if run[0].conflict && !run.iter().all(is_deleted) {
                let auto = indent_auto_resolution(run);
                chunks.push(ConflictChunk { row_range, auto });
            }
        }

        Self { rows, chunks }
    }

    /// [`Self::build`] over a conflicted file's index stages, with an absent
    /// stage read as empty.
    ///
    /// The stages carry the file's own line endings. Each one is normalized
    /// first, or the carriage returns align as content and the chunks differ
    /// from the ones the conflict view shows.
    pub fn from_stages(stages: &ConflictedFile, language: Option<&Arc<Language>>) -> Self {
        let normalized = |side: Option<&String>| {
            LineEnding::normalize(side.map(String::as_str).unwrap_or("")).into_owned()
        };
        Self::build(
            &normalized(stages.ancestor.as_ref()),
            &normalized(stages.ours.as_ref()),
            &normalized(stages.theirs.as_ref()),
            language,
        )
    }

    /// The lines theirs changes against ours, as `(added, removed)`.
    ///
    /// A row whose theirs line differs from its ours line, or has no ours line,
    /// adds one. A row whose ours line differs from its theirs line, or has no
    /// theirs line, removes one. So a line both sides changed alike counts
    /// nothing, and a conflicting line counts once each way.
    pub fn line_counts(&self) -> (u32, u32) {
        self.rows.iter().fold((0, 0), |(added, removed), row| {
            let ours = row.ours.as_ref().map(|side| side.text.as_str());
            let theirs = row.theirs.as_ref().map(|side| side.text.as_str());
            let differs = ours != theirs;
            (
                added + u32::from(differs && theirs.is_some()),
                removed + u32::from(differs && ours.is_some()),
            )
        })
    }

    /// The initial center-column text plus the byte range each chunk occupies
    /// in it.
    ///
    /// Non-conflict rows contribute their auto-merged line, and each conflict
    /// chunk contributes one git-style marker block. The returned ranges pin
    /// each chunk's region so a later pick can reassemble just that span.
    pub fn initial_center_text(&self) -> (String, Vec<Range<usize>>) {
        let mut text = String::new();
        let mut ranges = Vec::new();

        let mut chunk_idx = 0;
        let mut i = 0;
        while i < self.rows.len() {
            if chunk_idx < self.chunks.len() && self.chunks[chunk_idx].row_range.start == i {
                let chunk = &self.chunks[chunk_idx];
                let start = text.len();
                match &chunk.auto {
                    Some(auto) => text.push_str(&render_lines(&auto.lines)),
                    None => text.push_str(&chunk.marker_text(&self.rows)),
                }
                ranges.push(start..text.len());
                i = chunk.row_range.end;
                chunk_idx += 1;
                continue;
            }
            if let Some(line) = auto_merge_line(&self.rows[i]) {
                text.push_str(line);
                text.push('\n');
            }
            i += 1;
        }

        (text, ranges)
    }

    /// One entry per line of [`Self::initial_center_text`], pairing that center
    /// line with the ours and theirs side content the three-column view aligns
    /// beside it.
    ///
    /// A non-conflict row that contributes a center line emits that row's sides.
    /// A conflict chunk emits one entry per display row of its band, its ours and
    /// theirs lines top-aligned against the center.
    ///
    /// `chunk_center_rows[i]` is chunk `i`'s current center-row span, resolved
    /// from its anchors each frame. The band is sized to the tallest of that
    /// span and the two side heights, so a pick that shrank the center below a
    /// taller side still emits a row per side line. The rows past the center
    /// span line up with the padding blocks the view installs to make room. A
    /// missing entry falls back to the marker or auto-resolution height.
    pub fn align(&self, chunk_center_rows: &[usize]) -> Vec<AlignRow> {
        let mut plan = Vec::new();
        let mut chunk_idx = 0;
        let mut i = 0;
        while i < self.rows.len() {
            if chunk_idx < self.chunks.len() && self.chunks[chunk_idx].row_range.start == i {
                let chunk = &self.chunks[chunk_idx];
                let ours: Vec<usize> = chunk
                    .row_range
                    .clone()
                    .filter(|&j| self.rows[j].ours.is_some())
                    .collect();
                let theirs: Vec<usize> = chunk
                    .row_range
                    .clone()
                    .filter(|&j| self.rows[j].theirs.is_some())
                    .collect();
                let center_lines = match &chunk.auto {
                    Some(auto) => auto.lines.len(),
                    None => ours.len() + theirs.len() + 3,
                };
                let span = chunk_center_rows
                    .get(chunk_idx)
                    .copied()
                    .unwrap_or(center_lines);
                let display_span = span.max(ours.len()).max(theirs.len());
                for b in 0..display_span {
                    plan.push(AlignRow {
                        ours: ours.get(b).copied(),
                        theirs: theirs.get(b).copied(),
                        chunk: Some(chunk_idx),
                    });
                }
                i = chunk.row_range.end;
                chunk_idx += 1;
                continue;
            }
            let row = &self.rows[i];
            if auto_merge_line(row).is_some() {
                plan.push(AlignRow {
                    ours: row.ours.as_ref().map(|_| i),
                    theirs: row.theirs.as_ref().map(|_| i),
                    chunk: None,
                });
            }
            i += 1;
        }
        plan
    }
}

/// One center line of a [`MergeDoc`] paired with the ours and theirs side
/// content the three-column conflict view aligns beside it.
///
/// The sides are recorded as indices into [`MergeDoc::rows`] rather than
/// borrows of it, so a plan can be cached alongside the doc it describes
/// instead of borrowing from it. Resolve one with
/// `doc.rows[i].ours.as_ref()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlignRow {
    pub ours: Option<usize>,
    pub theirs: Option<usize>,
    /// Index into [`MergeDoc::chunks`] when this line sits in a conflict band.
    pub chunk: Option<usize>,
}

/// A maximal run of adjacent conflict rows within a [`MergeDoc`]. A non-conflict
/// row between conflicts separates one chunk from the next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictChunk {
    pub row_range: Range<usize>,
    /// Set when the chunk is an indentation-only conflict that resolves
    /// automatically (one side re-indented, the other edited content).
    pub auto: Option<AutoResolution>,
}

/// An automatic resolution of an indentation-only conflict chunk, as the lines
/// that the center shows for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoResolution {
    pub(crate) lines: Vec<String>,
}

impl ConflictChunk {
    /// The ours-side lines this chunk covers, skipping rows ours deleted.
    pub fn ours_lines<'a>(&self, rows: &'a [MergeRow]) -> Vec<&'a str> {
        rows[self.row_range.clone()]
            .iter()
            .filter_map(|r| r.ours.as_ref())
            .map(|s| s.text.as_str())
            .collect()
    }

    /// The theirs-side lines this chunk covers, skipping rows theirs deleted.
    pub fn theirs_lines<'a>(&self, rows: &'a [MergeRow]) -> Vec<&'a str> {
        rows[self.row_range.clone()]
            .iter()
            .filter_map(|r| r.theirs.as_ref())
            .map(|s| s.text.as_str())
            .collect()
    }

    /// Render this chunk as a git-style marker block. The ours lines go between
    /// `<<<<<<< ours` and `=======`, then the theirs lines up to
    /// `>>>>>>> theirs`. A side that deleted its lines yields an empty section.
    /// There is no ancestor section, since the flanking columns show it.
    pub fn marker_text(&self, rows: &[MergeRow]) -> String {
        let mut out = format!("{OURS_MARKER}\n");
        for line in self.ours_lines(rows) {
            out.push_str(line);
            out.push('\n');
        }
        out.push_str("=======\n");
        for line in self.theirs_lines(rows) {
            out.push_str(line);
            out.push('\n');
        }
        out.push_str(THEIRS_MARKER);
        out.push('\n');
        out
    }

    /// Assemble the resolved lines for a per-row [`RowPick`], in merge-row order
    /// with the ours line before the theirs line on a row that takes both.
    /// `picks` has one entry per row in [`Self::row_range`].
    pub fn assembly_text(&self, rows: &[MergeRow], picks: &[RowPick]) -> String {
        let mut out = String::new();
        for (row, pick) in rows[self.row_range.clone()].iter().zip(picks) {
            if pick.ours
                && let Some(side) = &row.ours
            {
                out.push_str(&side.text);
                out.push('\n');
            }
            if pick.theirs
                && let Some(side) = &row.theirs
            {
                out.push_str(&side.text);
                out.push('\n');
            }
        }
        out
    }

    /// Render a partially-picked chunk as text.
    ///
    /// Each decided row emits its picked lines in merge-row order, ours before
    /// theirs. When any row is still undecided, one marker block follows over
    /// only those rows' present lines.
    ///
    /// A row is decided when its [`RowPick`] takes at least one side, or when
    /// it has no line to take. An undecided row (`{false, false}`) stays in the
    /// shrinking marker block.
    ///
    /// With every row decided this equals [`Self::assembly_text`]. With every
    /// row undecided it equals [`Self::marker_text`], so classify still reads
    /// an all-undecided region as [`ChunkState::Unresolved`].
    pub fn partial_text(&self, rows: &[MergeRow], picks: &[RowPick]) -> String {
        let mut out = String::new();
        for line in self.resolution_plan(rows, picks) {
            match line {
                PlanLine::Content { row, side } => {
                    if let Some(text) = side_line(&rows[row], side) {
                        out.push_str(text);
                        out.push('\n');
                    }
                },
                PlanLine::Delimiter(text) => {
                    out.push_str(text);
                    out.push('\n');
                },
            }
        }
        out
    }

    /// Map a line of the [`Self::partial_text`] rendering back to the merge row
    /// and side it came from, or `None` for a marker delimiter line or a
    /// `row_in_region` past the rendering's last line.
    ///
    /// `row_in_region` is the zero-based line offset of the cursor within the
    /// chunk's center region. `picks` must be the picks the region currently
    /// renders, so the caller derives them from the classified state rather
    /// than a possibly-stale stored vector.
    pub fn center_row_to_merge_row(
        &self,
        rows: &[MergeRow],
        picks: &[RowPick],
        row_in_region: usize,
    ) -> Option<(usize, Side)> {
        match self.resolution_plan(rows, picks).get(row_in_region)? {
            PlanLine::Content { row, side } => Some((*row, *side)),
            PlanLine::Delimiter(_) => None,
        }
    }

    /// The ordered lines [`Self::partial_text`] emits, as their source row and
    /// side or a marker delimiter. Only present sides produce a line, so the
    /// plan's length matches the rendered line count exactly, which keeps
    /// [`Self::center_row_to_merge_row`] aligned with the text.
    fn resolution_plan(&self, rows: &[MergeRow], picks: &[RowPick]) -> Vec<PlanLine> {
        let range = self.row_range.clone();
        let mut plan = Vec::new();

        for (offset, pick) in picks.iter().enumerate() {
            let row = range.start + offset;
            if pick.ours && rows[row].ours.is_some() {
                plan.push(PlanLine::Content {
                    row,
                    side: Side::Ours,
                });
            }
            if pick.theirs && rows[row].theirs.is_some() {
                plan.push(PlanLine::Content {
                    row,
                    side: Side::Theirs,
                });
            }
        }

        let undecided: Vec<usize> = picks
            .iter()
            .enumerate()
            .filter(|(_, p)| !p.ours && !p.theirs)
            .map(|(offset, _)| range.start + offset)
            .filter(|&row| !is_deleted(&rows[row]))
            .collect();
        if !undecided.is_empty() {
            plan.push(PlanLine::Delimiter(OURS_MARKER));
            for &row in &undecided {
                if rows[row].ours.is_some() {
                    plan.push(PlanLine::Content {
                        row,
                        side: Side::Ours,
                    });
                }
            }
            plan.push(PlanLine::Delimiter("======="));
            for &row in &undecided {
                if rows[row].theirs.is_some() {
                    plan.push(PlanLine::Content {
                        row,
                        side: Side::Theirs,
                    });
                }
            }
            plan.push(PlanLine::Delimiter(THEIRS_MARKER));
        }

        plan
    }

    /// A whole-side pick taking every ours line and no theirs line.
    pub fn all_ours(&self) -> Vec<RowPick> {
        vec![
            RowPick {
                ours: true,
                theirs: false
            };
            self.row_count()
        ]
    }

    /// A whole-side pick taking every theirs line and no ours line.
    pub fn all_theirs(&self) -> Vec<RowPick> {
        vec![
            RowPick {
                ours: false,
                theirs: true
            };
            self.row_count()
        ]
    }

    /// A whole-side pick taking both sides on every row.
    pub fn all_both(&self) -> Vec<RowPick> {
        vec![
            RowPick {
                ours: true,
                theirs: true
            };
            self.row_count()
        ]
    }

    /// Derive this chunk's [`ChunkState`] by matching `region_text` (trailing
    /// newlines ignored) against the candidate renderings. An indent
    /// auto-resolution matches first, then the marker block, the
    /// ours/theirs/both whole-side assemblies, and the assembly for `picks`.
    /// Anything else is [`ChunkState::Manual`].
    pub fn classify(&self, rows: &[MergeRow], picks: &[RowPick], region_text: &str) -> ChunkState {
        let target = region_text.trim_end_matches('\n');
        let matches = |candidate: &str| candidate.trim_end_matches('\n') == target;

        if let Some(auto) = &self.auto
            && matches(&render_lines(&auto.lines))
        {
            ChunkState::AutoIndent
        } else if matches(&self.marker_text(rows)) {
            ChunkState::Unresolved
        } else if matches(&self.assembly_text(rows, &self.all_ours())) {
            ChunkState::Ours
        } else if matches(&self.assembly_text(rows, &self.all_theirs())) {
            ChunkState::Theirs
        } else if matches(&self.assembly_text(rows, &self.all_both())) {
            ChunkState::Both
        } else if matches(&self.partial_text(rows, picks)) {
            ChunkState::Picked
        } else {
            ChunkState::Manual
        }
    }

    /// Whether `region_text` still holds a marker block, so the chunk needs a
    /// decision.
    ///
    /// Besides the untouched block that is one over the lines that a pick of
    /// some lines left, or one that a hand edit left. A side taken whole needs
    /// none, even when its own lines read like markers.
    pub fn is_open(&self, rows: &[MergeRow], picks: &[RowPick], region_text: &str) -> bool {
        match self.classify(rows, picks, region_text) {
            ChunkState::Unresolved => true,
            ChunkState::Picked | ChunkState::Manual => region_text
                .lines()
                .any(|line| line == OURS_MARKER || line == THEIRS_MARKER),
            ChunkState::Ours | ChunkState::Theirs | ChunkState::Both | ChunkState::AutoIndent => {
                false
            },
        }
    }

    fn row_count(&self) -> usize {
        self.row_range.end - self.row_range.start
    }
}

/// Which sides a single conflict row contributes to the assembled resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowPick {
    pub ours: bool,
    pub theirs: bool,
}

/// One side of a conflict row, naming which candidate a rendered line came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Ours,
    Theirs,
}

impl Side {
    fn other(self) -> Self {
        match self {
            Side::Ours => Side::Theirs,
            Side::Theirs => Side::Ours,
        }
    }
}

/// One line of a chunk's [`ConflictChunk::partial_text`] rendering, as the merge
/// row and side it came from or a marker delimiter that maps to no row.
enum PlanLine {
    Content { row: usize, side: Side },
    Delimiter(&'static str),
}

/// The resolution state of a conflict chunk's center region, derived from its
/// text against the candidate renderings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkState {
    /// Still the raw marker block.
    Unresolved,
    /// The whole ours side.
    Ours,
    /// The whole theirs side.
    Theirs,
    /// Both sides, ours before theirs on each row.
    Both,
    /// A per-row mix that is not a whole-side pick.
    Picked,
    /// An indentation-only conflict auto-resolved at the re-indented level.
    AutoIndent,
    /// Hand-edited to text no pick produces.
    Manual,
}

/// The line a non-conflict [`MergeRow`] contributes to the auto-merged center
/// text, or `None` for a clean deletion that contributes nothing.
///
/// An insertion emits its one present side. A row with an ancestor emits
/// whichever side edited it, or the shared line when neither did.
fn auto_merge_line(row: &MergeRow) -> Option<&str> {
    match (row.base.as_ref(), row.ours.as_ref(), row.theirs.as_ref()) {
        (None, Some(side), _) | (None, None, Some(side)) => Some(side.text.as_str()),
        (Some(_), None, _) | (Some(_), _, None) => None,
        (Some(base), Some(ours), Some(theirs)) => {
            let edited = if ours.text == base.text { theirs } else { ours };
            Some(edited.text.as_str())
        },
        (None, None, None) => None,
    }
}

/// The text of `row`'s `side`, or `None` when that side deleted its line.
fn side_line(row: &MergeRow, side: Side) -> Option<&str> {
    match side {
        Side::Ours => row.ours.as_ref(),
        Side::Theirs => row.theirs.as_ref(),
    }
    .map(|s| s.text.as_str())
}

/// The text of the ancestor line of `row`.
fn base_line(row: &MergeRow) -> Option<&str> {
    row.base.as_ref().map(|base| base.text.as_str())
}

/// Render resolved center lines as newline-terminated text.
fn render_lines(lines: &[String]) -> String {
    let mut out = String::new();
    for line in lines {
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// The maximal leading run of spaces and tabs in `line`.
fn leading_ws(line: &str) -> &str {
    let end = line.find(|c| c != ' ' && c != '\t').unwrap_or(line.len());
    &line[..end]
}

/// `line` with its leading whitespace removed.
fn content_after_ws(line: &str) -> &str {
    &line[leading_ws(line).len()..]
}

/// The indentation of `line`, or `None` where it has no text.
fn indent(line: Option<&str>) -> Option<&str> {
    line.filter(|line| !content_after_ws(line).is_empty())
        .map(leading_ws)
}

/// Whether the two prefixes together use both spaces and tabs, which makes a
/// literal indent swap ambiguous without tabstop math.
fn mixes_tab_and_space(a: &str, b: &str) -> bool {
    let has_space = a.contains(' ') || b.contains(' ');
    let has_tab = a.contains('\t') || b.contains('\t');
    has_space && has_tab
}

/// Where a line goes when the block that it is in gets another indentation.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shift<'a> {
    Stays,
    /// The line gets this in front.
    Right(&'a str),
    /// The line loses this at its start.
    Left(&'a str),
    /// The line gets an indentation that tells nothing about another line, because it
    /// mixes tabs and spaces or both sides indent the line in their own way.
    Apart,
}

impl<'a> Shift<'a> {
    fn between(from: &'a str, to: &'a str) -> Self {
        match (to.strip_prefix(from), from.strip_prefix(to)) {
            (Some(""), _) => Self::Stays,
            _ if mixes_tab_and_space(from, to) => Self::Apart,
            (Some(put), _) => Self::Right(put),
            (_, Some(taken)) => Self::Left(taken),
            _ => Self::Apart,
        }
    }

    /// `line` after the shift, or `None` where its indentation does not allow the
    /// shift. A blank line stays as it is.
    fn apply(self, line: &str) -> Option<String> {
        match (self, indent(Some(line))) {
            (Self::Stays, _) | (_, None) => Some(line.to_owned()),
            (Self::Right(put), Some(indent)) if !mixes_tab_and_space(put, indent) => {
                Some(format!("{put}{line}"))
            },
            (Self::Left(taken), _) => line.strip_prefix(taken).map(str::to_owned),
            _ => None,
        }
    }
}

/// How the line of the other side at `row` shifts where `side` indents the ancestor
/// line anew.
///
/// It stays where it has that indentation already. `None` where the row tells
/// nothing, because `side` rewrites the ancestor line at its place or one of the two
/// has no text.
fn shift_at(row: &MergeRow, side: Side) -> Option<Shift<'_>> {
    let from = indent(base_line(row))?;
    let to = indent(side_line(row, side))?;
    let line = indent(side_line(row, side.other())).unwrap_or(from);

    match Shift::between(from, to) {
        Shift::Stays => only_indents(row, side).then_some(Shift::Stays),
        _ if line == to => Some(Shift::Stays),
        shift if line == from => Some(shift),
        _ => Some(Shift::Apart),
    }
}

/// The side that only re-indented base over all of a chunk's `rows`, or `None`
/// when neither did.
///
/// Such a side has each base line still and adds none, so the other side's lines
/// at its indent lose nothing of it.
fn pick_indent_side(rows: &[MergeRow]) -> Option<Side> {
    [Side::Ours, Side::Theirs].into_iter().find(|&side| {
        let keeps_lines = rows.iter().all(|row| match row.base {
            Some(_) => only_indents(row, side),
            None => side_line(row, side).is_none(),
        });
        let indents = |row: &MergeRow| changes_line(row, side) || row.reindented.is_some();
        keeps_lines && rows.iter().any(indents)
    })
}

/// Attempt to auto-resolve a chunk's `rows` as an indentation-only conflict.
///
/// One side must have only re-indented base while the other edited content. The
/// content edits are re-emitted at the new indent, and so are the lines that
/// [`place_lines`] puts into the block. Returns `None` (leaving a normal conflict)
/// when a row is part of a change that conflicts as a whole, no side qualifies, the
/// other side deleted every line, a content line has an indent of its own, or a
/// space/tab conversion is involved.
fn indent_auto_resolution(rows: &[MergeRow]) -> Option<AutoResolution> {
    if rows.iter().any(|row| row.whole) {
        return None;
    }
    let side = pick_indent_side(rows)?;

    let mut lines = Vec::new();
    for row in rows {
        let Some(line) = side_line(row, side.other()) else {
            continue;
        };
        lines.push(match &row.reindented {
            Some(reindented) => reindented.clone(),
            None if indent(base_line(row)).is_some() => shift_at(row, side)?.apply(line)?,
            None => line.to_owned(),
        });
    }

    (!lines.is_empty()).then_some(AutoResolution { lines })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use stoat_language::LanguageRegistry;

    fn conflicts(rows: &[MergeRow]) -> Vec<bool> {
        rows.iter().map(|r| r.conflict).collect()
    }

    fn text(side: &Option<ReviewSide>) -> Option<&str> {
        side.as_ref().map(|s| s.text.as_str())
    }

    /// The language of a test whose lines pair by their tokens. A test that
    /// passes no language routes around the structural diff.
    fn rust() -> Arc<Language> {
        language("x.rs")
    }

    fn language(path: &str) -> Arc<Language> {
        LanguageRegistry::standard()
            .for_path(Path::new(path))
            .expect("language resolves")
    }

    /// Both walks share one memo of the ancestor's parse, so this covers the
    /// second walk reading a tree the first one stored.
    #[test]
    fn a_parsed_ancestor_merges_the_same_as_an_unparsed_one() {
        let ancestor = "fn a() {\n    one();\n    two();\n}\n";
        let ours = "fn a() {\n    ONE();\n    two();\n}\n";
        let theirs = "fn a() {\n    one();\n    TWO();\n}\n";

        let parsed = build_merge_rows(ancestor, ours, theirs, Some(&rust()));
        let unparsed = build_merge_rows(ancestor, ours, theirs, None);

        assert_eq!(
            conflicts(&parsed),
            conflicts(&unparsed),
            "the same lines conflict either way",
        );
        let ours_texts: Vec<_> = parsed.iter().map(|r| text(&r.ours)).collect();
        assert_eq!(
            ours_texts,
            unparsed.iter().map(|r| text(&r.ours)).collect::<Vec<_>>(),
            "and both walks land on the same ancestor lines",
        );
    }

    #[test]
    fn disjoint_edits_never_conflict() {
        let rows = build_merge_rows("a\nb\nc\nd\n", "a\nB\nc\nd\n", "a\nb\nc\nD\n", None);
        assert_eq!(conflicts(&rows), [false, false, false, false]);
        assert_eq!(text(&rows[1].ours), Some("B"));
        assert_eq!(text(&rows[1].theirs), Some("b"));
        assert_eq!(text(&rows[3].theirs), Some("D"));
    }

    #[test]
    fn same_line_divergent_edit_conflicts() {
        let rows = build_merge_rows(
            "1 shared header\n2 middle line\n3 shared footer\n",
            "1 shared header\n2 ours edit\n3 shared footer\n",
            "1 shared header\n2 theirs edit\n3 shared footer\n",
            None,
        );
        assert_eq!(conflicts(&rows), [false, true, false]);
        assert_eq!(text(&rows[1].base), Some("2 middle line"));
        assert_eq!(text(&rows[1].ours), Some("2 ours edit"));
        assert_eq!(text(&rows[1].theirs), Some("2 theirs edit"));

        let in_moved_block = build_merge_rows("a\nb\nc\n", "  a\nO\n  c\n", "a\nT\nc\n", None);
        assert_eq!(conflicts(&in_moved_block), [false, true, false]);
    }

    #[test]
    fn one_sided_insertion_interleaves() {
        let rows = build_merge_rows("a\nb\n", "a\nINSERT\nb\n", "a\nb\n", None);
        assert_eq!(rows.len(), 3);
        assert_eq!(
            text(&rows[1].base),
            None,
            "an insertion has no ancestor line"
        );
        assert_eq!(text(&rows[1].ours), Some("INSERT"));
        assert_eq!(text(&rows[1].theirs), None);
        assert!(!rows[1].conflict);
    }

    #[test]
    fn pure_context_pairs_three_ways() {
        let rows = build_merge_rows("x\ny\nz\n", "x\ny\nz\n", "x\ny\nz\n", None);
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|r| {
            r.base.is_some() && r.ours.is_some() && r.theirs.is_some() && !r.conflict
        }));
    }

    fn doc(ancestor: &str, ours: &str, theirs: &str) -> MergeDoc {
        MergeDoc::build(ancestor, ours, theirs, None)
    }

    fn chunk_ranges(chunks: &[ConflictChunk]) -> Vec<Range<usize>> {
        chunks.iter().map(|c| c.row_range.clone()).collect()
    }

    #[test]
    fn chunking_merges_adjacent_conflicts_and_splits_on_context() {
        let adjacent = doc("a\nb\nc\nd\n", "a\nB\nC\nd\n", "a\nX\nY\nd\n");
        assert_eq!(conflicts(&adjacent.rows), [false, true, true, false]);
        assert_eq!(adjacent.chunks.len(), 1);
        assert_eq!(adjacent.chunks[0].row_range, 1..3);

        let separated = doc("a\nb\nc\nd\ne\n", "a\nB\nc\nD\ne\n", "a\nX\nc\nY\ne\n");
        assert_eq!(
            conflicts(&separated.rows),
            [false, true, false, true, false]
        );
        assert_eq!(chunk_ranges(&separated.chunks), [1..2, 3..4]);
    }

    /// The line counts read what theirs changes against ours. The conflicting
    /// line b counts once each way, the two lines only theirs adds count as
    /// added, and the line only ours adds counts as removed.
    #[test]
    fn a_merge_doc_counts_what_theirs_changes_against_ours() {
        let merged = doc("a\nb\nc\n", "a\nB\no\nc\n", "a\nX\nc\nt\nu\n");
        assert_eq!(merged.line_counts(), (3, 2));
    }

    #[test]
    fn chunk_side_lines_read_each_side() {
        let merged = doc("a\nb1\nb2\nc\n", "a\nO1\nO2\nc\n", "a\nT1\nT2\nc\n");
        let chunk = &merged.chunks[0];
        assert_eq!(chunk.ours_lines(&merged.rows), ["O1", "O2"]);
        assert_eq!(chunk.theirs_lines(&merged.rows), ["T1", "T2"]);
    }

    #[test]
    fn initial_center_auto_takes_one_sided_edits() {
        for (ours, theirs, center) in [
            ("a\nB\nc\n", "a\nb\nC\n", "a\nB\nC\n"),
            ("a\nb\nC\n", "if\n  a\nb\nc\n", "if\n  a\nb\nC\n"),
        ] {
            let merged = doc("a\nb\nc\n", ours, theirs);
            assert_eq!(
                merged.initial_center_text(),
                (center.to_owned(), Vec::new())
            );
        }
    }

    /// A line that theirs inserts keeps its neighbors where ours adds or drops a
    /// blank line above it.
    #[test]
    fn initial_center_keeps_an_insertion_in_place_behind_a_blank_line() {
        let center =
            |[ancestor, ours, theirs]: [&str; 3]| doc(ancestor, ours, theirs).initial_center_text();

        assert_eq!(
            center(["a\nb\nc\n", "a\n\nb\nc\n", "a\nb\nX\nc\n"]),
            ("a\n\nb\nX\nc\n".to_owned(), Vec::new()),
        );
        assert_eq!(
            center(["a\n\nb\nc\n", "a\nb\nc\n", "a\n\nb\nX\nc\n"]),
            ("a\nb\nX\nc\n".to_owned(), Vec::new()),
        );
    }

    /// The two sides of a conflict as `git` marks them.
    fn block(ours: &str, theirs: &str) -> String {
        format!("<<<<<<< ours\n{ours}=======\n{theirs}>>>>>>> theirs\n")
    }

    /// Different lines at one place are a conflict, in the middle of a file as
    /// in one that both sides add. A line that both insert stands once.
    #[test]
    fn the_lines_that_both_sides_insert_at_one_place_conflict_where_they_differ() {
        let center = |[ancestor, ours, theirs]: [&str; 3]| {
            doc(ancestor, ours, theirs).initial_center_text().0
        };

        assert_eq!(
            [
                ["a\nz\n", "a\no\nz\n", "a\nt\nz\n"],
                ["", "o1\no2\n", "t\n"],
                ["a\nz\n", "a\nx\nz\n", "a\nx\nz\n"],
                ["a\nz\n", "a\nx\no\ny\nz\n", "a\nx\nt\ny\nz\n"],
                ["a\nz\n", "a\nx\nz\n", "a\nx\nt\nz\n"],
            ]
            .map(center),
            [
                format!("a\n{}z\n", block("o\n", "t\n")),
                block("o1\no2\n", "t\n"),
                "a\nx\nz\n".to_owned(),
                format!("a\nx\n{}y\nz\n", block("o\n", "t\n")),
                format!("a\nx\n{}z\n", block("", "t\n")),
            ],
        );
    }

    /// A change that both sides make stands once where one side also changes a
    /// line beside it, although the two diffs put it at different places.
    #[test]
    fn a_change_that_both_sides_make_stands_once_beside_another() {
        let rust = rust();
        let wrapped = "fn f() {\n    if ready {\n        one();\n    }\n}\n";
        let with = |lines: &str| wrapped.replace("one();\n", &format!("one();\n{lines}"));
        let two = "        two();\n";

        for (language, [ancestor, ours, theirs], center) in [
            (
                Some(&rust),
                ["fn f() {\n    one();\n}\n", wrapped, &with(two)],
                with(&block("", two)),
            ),
            (
                None,
                ["x\nz\n", "x\nx\nz\n", "x\nx\nZ\n"],
                format!("x\nx\n{}", block("z\n", "Z\n")),
            ),
            (
                None,
                ["x\nz\n", "x\nx\nz\n", "x\n  x\nZ\n"],
                format!("x\n{}", block("x\nz\n", "  x\nZ\n")),
            ),
            (
                None,
                ["x\nx\n", "O\nx\n", "x\n"],
                format!("{}x\n", block("O\n", "")),
            ),
            (
                None,
                ["x\nx\n", "x\n", "O\nx\n"],
                format!("{}x\n", block("", "O\n")),
            ),
            (None, ["x\n  x\n", "x\n", "  x\n"], block("x\n", "  x\n")),
        ] {
            let merged = MergeDoc::build(ancestor, ours, theirs, language);
            assert_eq!(merged.initial_center_text().0, center);
            assert_eq!(
                [Side::Ours, Side::Theirs].map(|side| taken(&merged, side)),
                [ours, theirs],
            );

            let shown: Vec<&str> = merged
                .rows
                .iter()
                .filter_map(|row| text(&row.base))
                .collect();
            assert_eq!(shown, ancestor.lines().collect::<Vec<_>>());
        }
    }

    /// The center of `merged` with each chunk that needs a decision taken from
    /// `side`.
    fn taken(merged: &MergeDoc, side: Side) -> String {
        let (mut text, ranges) = merged.initial_center_text();
        for (chunk, range) in merged.chunks.iter().zip(ranges).rev() {
            if chunk.auto.is_none() {
                let picks = match side {
                    Side::Ours => chunk.all_ours(),
                    Side::Theirs => chunk.all_theirs(),
                };
                text.replace_range(range, &chunk.assembly_text(&merged.rows, &picks));
            }
        }
        text
    }

    /// Check that a merge is one conflict, and that a pick of a side gives that
    /// side's text.
    #[track_caller]
    fn assert_taken_whole([ancestor, ours, theirs]: [&str; 3], language: Option<&Arc<Language>>) {
        let merged = MergeDoc::build(ancestor, ours, theirs, language);
        assert_eq!(merged.chunks.len(), 1, "{ours:?} and {theirs:?}");
        assert_eq!(
            [Side::Ours, Side::Theirs].map(|side| taken(&merged, side)),
            [ours, theirs],
        );
    }

    /// Where the changes of the two sides meet, a pick of one side gives that
    /// side's text, also when it has more lines than the other, and a pick of
    /// both keeps the lines that a side inserts in one piece.
    #[test]
    fn a_pick_of_a_side_gives_the_text_of_that_side() {
        for sides in [
            ["a\nb\nz\n", "a\nO1\nO2\nz\n", "a\nT\nz\n"],
            ["a\nb\nz\n", "a\nO\nz\n", "a\nT1\nT2\nT3\nz\n"],
            ["a\nb\nz\n", "a\nz\n", "a\nT1\nT2\nz\n"],
            ["a\nb\nc\nz\n", "a\nO\nz\n", "a\nT1\nT2\nT3\nz\n"],
            ["a\nz\n", "a\nO1\nO2\nz\n", "a\nT1\nT2\nz\n"],
            ["a\nb\nc\nz\n", "a\nif\n  b\nz\n", "a\nb\nT\nz\n"],
            ["a\nb\nc\nd\nz\n", "a\nb\nz\n", "a\nT\nd\nz\n"],
            ["a\nb\nc\nd\nz\n", "a\nO\nX\nz\n", "a\nT\nX\nz\n"],
            [
                "a\nb\nc\nd\nz\n",
                "a\nO\n  c\nD1\nD2\nz\n",
                "a\nb\nc\nd\nt\nz\n",
            ],
            [
                "a\nb\nc\nd\nz\n",
                "a\nO\n  c\nD\nN\nz\n",
                "a\nb\nc\nt\nd\nz\n",
            ],
        ] {
            assert_taken_whole(sides, None);
        }
        let string = |lines: &str| format!("const T: &str = r\"\n{lines}\";\n");
        assert_taken_whole(
            [&string("x\ny\nx\n"), &string("x\nx\n"), &string("\nx\n")],
            Some(&rust()),
        );

        let merged = doc("a\nz\n", "a\nO1\nO2\nz\n", "a\nT1\nT2\nz\n");
        let chunk = &merged.chunks[0];
        assert_eq!(
            chunk.assembly_text(&merged.rows, &chunk.all_both()),
            "O1\nO2\nT1\nT2\n",
        );
    }

    /// Where a side splits a call over lines, joins one, takes a condition off
    /// its block, or deletes a function, no line of its text stands for one line
    /// of the ancestor. The other side's edit in it puts all of it in conflict.
    #[test]
    fn a_change_that_adds_or_takes_out_lines_conflicts_as_a_whole() {
        let split =
            "fn f() {\n    call(\n        alpha,\n        beta,\n        gamma,\n    );\n}\n";
        let joined = "fn f() {\n    call(alpha, beta, gamma);\n}\n";
        let checked = "fn f() {\n    if ready {\n        one();\n        two();\n    }\n}\n";
        let two = "fn f() {\n    one();\n    two();\n}\n\nfn g() {}\n";

        for sides in [
            [joined, split, &joined.replace("beta", "other")],
            [split, joined, &split.replace("beta", "other")],
            [split, joined, &split.replace("        beta,\n", "")],
            [
                checked,
                "fn f() {\n    one();\n    two();\n}\n",
                &checked.replace("ready", "ready && set"),
            ],
            [
                two,
                "fn g() {}\n",
                &two.replace("    two();\n", "    more();\n    two();\n"),
            ],
        ] {
            assert_taken_whole(sides, Some(&rust()));
        }
    }

    /// A line under a condition that the other side adds still stands for its
    /// ancestor line, so an edit of it conflicts with nothing.
    #[test]
    fn an_edit_in_a_block_that_the_other_side_wraps_is_merged() {
        let block = "fn f() {\n    one();\n    two();\n}\n";
        let wrapped = "fn f() {\n    if ready {\n        one();\n        two();\n    }\n}\n";

        for (line, edit) in [("one();", "one(1);"), ("two();", "two(2);")] {
            let edited = block.replace(line, edit);
            let merged = MergeDoc::build(block, wrapped, &edited, Some(&rust()));
            assert_eq!(merged.initial_center_text().0, wrapped.replace(line, edit));
        }
    }

    /// A line that both sides have alike parts a conflict in two. A half in
    /// which one side only re-indents stays open with the other.
    #[test]
    fn a_half_of_a_conflict_never_resolves_by_itself() {
        let sides = ["a\nif\n  b\n  d\nE1\nE2\nz\n", "a\nT\nc\n  d\n  e\nz\n"];
        let merged = doc("a\nb\nc\nd\ne\nz\n", sides[0], sides[1]);
        assert_eq!(chunk_ranges(&merged.chunks), [1..3, 4..6]);
        assert_eq!(
            [Side::Ours, Side::Theirs].map(|side| taken(&merged, side)),
            sides,
        );
    }

    /// A line that both sides change alike, or both delete, is merged, also
    /// where one side deletes more.
    #[test]
    fn a_change_that_both_sides_make_is_no_conflict() {
        for [ours, theirs] in [
            ["a\nX\nc\nz\n", "a\nX\nc\nz\n"],
            ["a\nX\nY\nc\nz\n", "a\nX\nY\nc\nz\n"],
            ["a\nz\n", "a\nc\nz\n"],
        ] {
            let merged = doc("a\nb\nc\nz\n", ours, theirs);
            assert_eq!(merged.initial_center_text(), (ours.to_owned(), Vec::new()));
        }
    }

    /// A change that both sides make stands once where their diffs put it above and
    /// below a line that stays, at each of two places in a file.
    ///
    /// Around such a line two functions stay two, with a brace in common. A block
    /// that one side wraps stays a change of that side, next to an edit of the
    /// other.
    #[test]
    fn a_change_that_both_sides_make_stands_once_across_a_line_that_stays() {
        for ([ancestor, ours, theirs], center) in [
            (
                [
                    "a\nm\nc\n",
                    "O\na\nb\na\nm\nc\nd\nc\n",
                    "a\nb\na\nm\nT\nc\nd\nc\n",
                ],
                "O\na\nb\na\nm\nT\nc\nd\nc\n",
            ),
            (
                ["a\n", "{\nO\n}\na\n", "a\n{\nT\n}\n"],
                "{\nO\n}\na\n{\nT\n}\n",
            ),
            (
                ["a\na\nb\nc\n", "O\na\nb\nc\n", "a\na\nif\n  b\n  c\n"],
                "O\na\nif\n  b\n  c\n",
            ),
        ] {
            for (ours, theirs) in [(ours, theirs), (theirs, ours)] {
                let merged = doc(ancestor, ours, theirs);
                assert_eq!(
                    merged.initial_center_text(),
                    (center.to_owned(), Vec::new())
                );
            }
        }

        let (ours, theirs) = ("a\nb\nc\na\n", "b\nc\na\n");
        assert_taken_whole(["a\n", ours, theirs], None);
        assert_taken_whole(["a\n", theirs, ours], None);
    }

    /// Two lines that both sides replace by one put no line next to them in
    /// question. Neither does an edit or a line that both make above a line that
    /// stays.
    #[test]
    fn a_line_beside_a_change_that_both_sides_make_is_merged() {
        for [ancestor, theirs, ours] in [
            [
                "fn f() {\n    one();\n    two();\n    three();\n}\n",
                "fn f() {\n    both();\n    three();\n}\n",
                "fn f() {\n    both();\n        three();\n}\n",
            ],
            [
                "fn f() {\n    one();\n\n}\n",
                "fn f() {\n    two(0);\n\n}\n",
                "fn f() {\n    two(0);\n\n    three();\n}\n",
            ],
            [
                "fn f() {\n    one();\n    two();\n}\n",
                "fn f() {\n\n    one();\n    two();\n}\n",
                "fn f() {\n\n    one();\n    two(2);\n}\n",
            ],
        ] {
            let merged = MergeDoc::build(ancestor, ours, theirs, Some(&rust()));
            assert_eq!(merged.initial_center_text(), (ours.to_owned(), Vec::new()));
        }
    }

    #[test]
    fn initial_center_emits_marker_block_with_byte_range() {
        let merged = doc("a\nb\nc\n", "a\nO\nc\n", "a\nT\nc\n");
        let (center, ranges) = merged.initial_center_text();
        assert_eq!(
            center,
            "a\n<<<<<<< ours\nO\n=======\nT\n>>>>>>> theirs\nc\n"
        );
        assert_eq!(ranges.len(), 1);
        assert_eq!(
            merged.chunks[0].marker_text(&merged.rows),
            center[ranges[0].clone()]
        );
    }

    #[test]
    fn assembly_orders_ours_before_theirs_by_row() {
        let merged = doc("a\nb1\nb2\nc\n", "a\nO1\nO2\nc\n", "a\nT1\nT2\nc\n");
        let chunk = &merged.chunks[0];
        assert_eq!(
            chunk.assembly_text(&merged.rows, &chunk.all_both()),
            "O1\nT1\nO2\nT2\n"
        );
        let mixed = [
            RowPick {
                ours: true,
                theirs: false,
            },
            RowPick {
                ours: false,
                theirs: true,
            },
        ];
        assert_eq!(chunk.assembly_text(&merged.rows, &mixed), "O1\nT2\n");
    }

    #[test]
    fn partial_text_shrinks_the_marker_block_as_rows_are_decided() {
        let merged = doc("a\nb1\nb2\nc\n", "a\nO1\nO2\nc\n", "a\nT1\nT2\nc\n");
        let chunk = &merged.chunks[0];
        let rows = &merged.rows;

        let one_decided = [
            RowPick {
                ours: true,
                theirs: false,
            },
            RowPick {
                ours: false,
                theirs: false,
            },
        ];
        assert_eq!(
            chunk.partial_text(rows, &one_decided),
            "O1\n<<<<<<< ours\nO2\n=======\nT2\n>>>>>>> theirs\n"
        );
        assert_eq!(
            chunk.classify(rows, &one_decided, &chunk.partial_text(rows, &one_decided)),
            ChunkState::Picked
        );

        let both_decided = [
            RowPick {
                ours: true,
                theirs: false,
            },
            RowPick {
                ours: false,
                theirs: true,
            },
        ];
        assert_eq!(
            chunk.partial_text(rows, &both_decided),
            chunk.assembly_text(rows, &both_decided),
            "every row decided drops the marker block"
        );
    }

    /// A line that both sides delete leaves nothing to decide.
    #[test]
    fn partial_text_drops_the_marker_block_over_a_line_that_both_sides_delete() {
        let merged = doc("a\nb\nc\nz\n", "a\nO\nz\n", "a\nT\nz\n");
        let picks = [true, false].map(|ours| RowPick {
            ours,
            theirs: false,
        });
        assert_eq!(merged.chunks[0].partial_text(&merged.rows, &picks), "O\n");
    }

    #[test]
    fn center_row_to_merge_row_maps_result_and_marker_lines() {
        let merged = doc("a\nb1\nb2\nc\n", "a\nO1\nO2\nc\n", "a\nT1\nT2\nc\n");
        let chunk = &merged.chunks[0];
        let rows = &merged.rows;
        let picks = [
            RowPick {
                ours: true,
                theirs: false,
            },
            RowPick {
                ours: false,
                theirs: false,
            },
        ];
        let at = |row| chunk.center_row_to_merge_row(rows, &picks, row);

        assert_eq!(at(0), Some((1, Side::Ours)), "decided result line");
        assert_eq!(at(1), None, "<<<<<<< delimiter");
        assert_eq!(at(2), Some((2, Side::Ours)), "ours marker-section line");
        assert_eq!(at(3), None, "======= delimiter");
        assert_eq!(at(4), Some((2, Side::Theirs)), "theirs marker-section line");
        assert_eq!(at(5), None, ">>>>>>> delimiter");
        assert_eq!(at(6), None, "past the rendering");
    }

    #[test]
    fn classify_round_trips_every_state() {
        let merged = doc("a\nb1\nb2\nc\n", "a\nO1\nO2\nc\n", "a\nT1\nT2\nc\n");
        let chunk = &merged.chunks[0];
        let rows = &merged.rows;
        let mixed = [
            RowPick {
                ours: true,
                theirs: false,
            },
            RowPick {
                ours: false,
                theirs: true,
            },
        ];
        let cls = |region: &str| chunk.classify(rows, &mixed, region);

        assert_eq!(cls(&chunk.marker_text(rows)), ChunkState::Unresolved);
        assert_eq!(
            cls(&chunk.assembly_text(rows, &chunk.all_ours())),
            ChunkState::Ours
        );
        assert_eq!(
            cls(&chunk.assembly_text(rows, &chunk.all_theirs())),
            ChunkState::Theirs
        );
        assert_eq!(
            cls(&chunk.assembly_text(rows, &chunk.all_both())),
            ChunkState::Both
        );
        assert_eq!(cls(&chunk.assembly_text(rows, &mixed)), ChunkState::Picked);
        assert_eq!(cls("hand edited\n"), ChunkState::Manual);
        assert_eq!(
            cls("<<<<<<< ours\nO1\nO2\n=======\nT1\nT2\n>>>>>>> theirs"),
            ChunkState::Unresolved,
            "trailing newline ignored"
        );
    }

    /// A chunk needs a decision while a marker is left in its region, from a pick
    /// of some of its lines and from a hand edit too. A line of a side taken whole
    /// can read like one.
    #[test]
    fn a_chunk_is_open_while_its_region_holds_markers() {
        let half = [true, false].map(|ours| RowPick {
            ours,
            theirs: false,
        });

        for (second, region, open) in [
            ("O2", block("O1\nO2\n", "T1\nT2\n"), true),
            ("O2", format!("O1\n{}", block("O2\n", "T2\n")), true),
            ("O2", block("O1\nO2 by hand\n", "T1\n"), true),
            ("O2", "<<<<<<< ours\nO1\n".to_owned(), true),
            ("O2", "O1\n>>>>>>> theirs\n".to_owned(), true),
            (">>>>>>> theirs", "O1\n>>>>>>> theirs\n".to_owned(), false),
            ("O2", "O1\nT1\nO2\nT2\n".to_owned(), false),
            ("O2", "by hand\n".to_owned(), false),
        ] {
            let ours = format!("a\nO1\n{second}\nc\n");
            let merged = doc("a\nb1\nb2\nc\n", &ours, "a\nT1\nT2\nc\n");
            let is_open = merged.chunks[0].is_open(&merged.rows, &half, &region);
            assert_eq!(is_open, open, "{region}");
        }
    }

    #[test]
    fn delete_edit_conflict_markers_have_empty_ours_section() {
        let merged = doc("a\nb\nc\n", "a\nc\n", "a\nB\nc\n");
        assert_eq!(conflicts(&merged.rows), [false, true, false]);
        let chunk = &merged.chunks[0];
        assert_eq!(chunk.ours_lines(&merged.rows), Vec::<&str>::new());
        assert_eq!(
            chunk.marker_text(&merged.rows),
            "<<<<<<< ours\n=======\nB\n>>>>>>> theirs\n"
        );
    }

    #[test]
    fn indent_resolves_when_one_side_only_reindents() {
        let merged = doc("a\nb\nc\n", "    a\n    b\n    c\n", "a\nB\nc\n");
        let (center, _) = merged.initial_center_text();
        assert_eq!(center, "    a\n    B\n    c\n");

        let chunk = &merged.chunks[0];
        assert!(chunk.auto.is_some());
        assert_eq!(
            chunk.classify(&merged.rows, &[], "    B\n"),
            ChunkState::AutoIndent
        );
    }

    #[test]
    fn indent_reindents_absorbed_content_side_insertion() {
        let merged = doc("a\nb\nc\n", "    a\n    b\n    c\n", "a\nB\nINS\nc\n");
        let (center, _) = merged.initial_center_text();
        assert_eq!(center, "    a\n    B\n    INS\n    c\n");

        let auto = merged.chunks[0].auto.as_ref().expect("auto-resolved");
        assert_eq!(auto.lines, ["    B", "    INS"]);
        assert_eq!(merged.chunks[0].row_range, 1..3);
    }

    #[test]
    fn indent_stays_conflict_when_both_change_content() {
        let merged = doc("a\nb\nc\n", "a\nOURS\nc\n", "a\nTHEIRS\nc\n");
        assert!(merged.chunks[0].auto.is_none());
    }

    /// The indent of one side fits the lines of the other only where that side
    /// changes nothing else, and only where it gives each line an indent.
    #[test]
    fn indent_stays_conflict_where_a_change_would_be_lost() {
        for sides in [
            ["a\n  b\n  c\nz\n", "a\n  B\nz\n", "a\n    b\n    C\nz\n"],
            ["a\nb\nz\n", "a\nz\n", "a\n  b\nz\n"],
            ["a\nb\nc\nz\n", "a\nB\nC\nN\nz\n", "a\n  b\n    c\nz\n"],
        ] {
            assert_taken_whole(sides, None);
        }
    }

    #[test]
    fn indent_stays_conflict_on_tab_space_conversion() {
        let merged = doc("    x\n", "\tx\n", "    Y\n");
        assert_eq!(conflicts(&merged.rows), [true]);
        assert!(merged.chunks[0].auto.is_none());
    }

    #[test]
    fn indent_resolves_symmetric_theirs_reindents() {
        let merged = doc("a\nb\nc\n", "a\nB\nc\n", "    a\n    b\n    c\n");
        let (center, _) = merged.initial_center_text();
        assert_eq!(center, "    a\n    B\n    c\n");
        assert!(merged.chunks[0].auto.is_some());
    }

    /// The lines that one side adds to a block, or writes in it, go along with it
    /// where the other side indents the block anew. A line that both sides indent
    /// alike does not shift twice.
    #[test]
    fn indent_takes_along_the_lines_that_the_other_side_adds() {
        let yaml = language("x.yaml");
        for [ancestor, indents, adds, center] in [
            [
                "a: 1|b: 2|z: 3",
                "t:|  a: 1|  b: 2|z: 3",
                "a: 1|n: 5|b: 2|z: 3",
                "t:|  a: 1|  n: 5|  b: 2|z: 3",
            ],
            ["a|b|z", "  a|  b|z", "a|n||  m|b|z", "  a|  n||    m|  b|z"],
            ["  a|  b|z", "a|b|z", "  a|  n|  b|z", "a|n|b|z"],
            ["a||b|z", "  a||  b|z", "a|n|b|z", "  a|  n|  b|z"],
            ["a|b|z", "  a|  b|z", "A||b|z", "  A||  b|z"],
            ["a|b|c|z", "  a|  b|  c|z", "a||c|z", "  a||  c|z"],
            ["a|b|c|z", "  a|  b|  c|z", "  a|  B|  c|z", "  a|  B|  c|z"],
            ["a|  |b", "a||b", "a|  n|b", "a|  n|b"],
        ] {
            for (_, merged) in both_orders([ancestor, indents, adds], &yaml) {
                let (text, chunks) = merged.initial_center_text();
                assert_eq!((text, chunks.len()), (lines(center), 1));
            }
        }
    }

    /// A line is merged where it stands if it is outside of the block that the other
    /// side indents anew, if the lines beside it stay on the other side, and if both
    /// sides add it, put it under the same line, or do not move it.
    #[test]
    fn a_line_beside_a_block_that_the_other_side_indents_stays() {
        let yaml = language("x.yaml");
        for [ancestor, indents, adds, center] in [
            [
                "h|  a|  b|z",
                "h|    a|    b|z",
                "h|  a|  b|n|  m|z",
                "h|    a|    b|n|  m|z",
            ],
            [
                "t:|  a: 1|z: 3",
                "a: 1|z: 3",
                "t:|  a: 1|n: 5|z: 3",
                "a: 1|n: 5|z: 3",
            ],
            ["h|  a|z", "h|    a|z", "h|  a|n||  m|z", "h|    a|n||  m|z"],
            ["a||z", "  a||z", "a|||n|z", "  a|||n|z"],
            ["a|b|z", "  a|  b|z", "a||b|z", "  a||  b|z"],
            ["a|b|z", "  a|  b|n|z", "a|b|n|z", "  a|  b|n|z"],
            ["\t  a|z", "\t  a|Z", "\t    a|\t  n|z", "\t    a|\t  n|Z"],
            [
                "t|a|b|c|z",
                "t|  a|  b|  c|z",
                "t|  a|  b|c|z",
                "t|  a|  b|  c|z",
            ],
            [
                "t:|a: 1|b: 2|z: 3",
                "t:|  a: 1|  b: 2|z: 3",
                "t:|  a: 1|  n: 5|  b: 2|z: 3",
                "t:|  a: 1|  n: 5|  b: 2|z: 3",
            ],
            [
                "a||b||c|z",
                "  a||  b||  c|z",
                "a||  b||c|z",
                "  a||  b||  c|z",
            ],
            ["a|b|z", "  a|  b|  n|z", "a|b|  n|z", "  a|  b|  n|z"],
            ["a||z", "  a|  n|z", "a|  n|z", "  a|  n|z"],
            ["h|  a|z", "h|w|  a|z", "h|  a|Z", "h|w|  a|Z"],
        ] {
            for (_, merged) in both_orders([ancestor, indents, adds], &yaml) {
                assert_eq!(merged.initial_center_text(), (lines(center), Vec::new()));
            }
        }
    }

    /// A merge asks where nothing tells the indentation of a line, and where the two
    /// sides put it under different lines. A pick of a side then gives the text of
    /// that side.
    #[test]
    fn indent_stays_conflict_where_the_place_of_a_line_is_open() {
        let yaml = language("x.yaml");
        for texts in [
            [
                "a: 1|b: 2|z: 3",
                "t:|  a: 1|  b: 2|z: 3",
                "a: 1|b: 2|n: 5|z: 3",
            ],
            ["a|b|c|z", "  a|  b|  c|z", "a|for|  b|end|c|z"],
            ["a|b|z", "a|  b|z", "a|    b|z"],
            ["a|  b|z", "a|b|z", "a|    b|z"],
            ["a|b|c|z", "  a|  b|  c|z", "a|  B|c|z"],
            ["  a|  b|z", "    a|    b|z", "  a|  n|m|  b|z"],
            ["a|b|z", "  a|    b|z", "a|n|b|z"],
            ["a|  b|z", "w|    b|z", "a|  b|n|z"],
            ["a|b|z", "  a|  b|z", "n|a|m|b|z"],
            ["a|b", "  a|  b", "a|b|n"],
            ["  a|  b|z", "\ta|\tb|z", "  a|  n|  b|z"],
            ["a|b|z", "  a|  b|z", "a|\tn|b|z"],
            ["\t  a|\t  b|z", "\ta|\tb|z", "\t  a|  n|\t  b|z"],
            ["\t\ta|\t\tb|z", "\ta|\tb|z", "\t\ta| n|\t\tb|z"],
            ["  a|b|c", "    a|  b|  c", "  a|  B|c"],
            ["a:|b: 1|z: 2", "a:|  b: 1|z: 2", "a:|w:|  b: 1|z: 2"],
            [
                "a:|b: 2|c: 3|z: 4",
                "t:|  a:|  b: 2|  c: 3|z: 4",
                "a:|  b: 2|c: 3|z: 4",
            ],
            [
                "h:|  n: 1|z: 3",
                "w:|  h:|    n: 1|z: 3",
                "h:|    n: 1|z: 3",
            ],
            ["a|b|c|z", "  a|  B|  c|z", "a|  B|c|z"],
        ] {
            for (sides, merged) in both_orders(texts, &yaml) {
                let picks = [Side::Ours, Side::Theirs].map(|side| taken(&merged, side));
                assert_eq!(picks, sides);
            }
        }
    }

    /// A merge asks about a line that both sides indent alike and one of them rewrites,
    /// even with a blank line between it and the rest of the block.
    #[test]
    fn indent_stays_conflict_on_an_edited_line_beside_a_blank_one() {
        let yaml = language("x.yaml");
        for (texts, picks) in [
            (
                ["a||b|z", "  a||  b|z", "a||  B|z"],
                ["  a||  b|z", "  a||  B|z"],
            ),
            (["a||b", "  a||  b", "  A||b"], ["  a||  b", "  A||  b"]),
        ] {
            let taken = both_orders(texts, &yaml).map(|(_, merged)| taken(&merged, Side::Ours));
            assert_eq!(taken, picks.map(lines));
        }
    }

    /// The merges of two sides in both orders, each with the texts of its sides.
    fn both_orders(
        [ancestor, one, other]: [&str; 3],
        language: &Arc<Language>,
    ) -> [([String; 2], MergeDoc); 2] {
        [[one, other], [other, one]].map(|sides| {
            let sides = sides.map(lines);
            let merged = MergeDoc::build(&lines(ancestor), &sides[0], &sides[1], Some(language));
            (sides, merged)
        })
    }

    /// The text of a file, from its lines with a `|` between them.
    fn lines(text: &str) -> String {
        format!("{text}|").replace('|', "\n")
    }
}
