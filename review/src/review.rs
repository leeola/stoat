use serde::{Deserialize, Serialize};
use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};
use stoat_language::{
    Language,
    structural_diff::{
        self, BufferRef, ChangeKind as LangChangeKind, DiffChange, DiffResult, FileDiffInput,
        MatchedPair, MatchedPairs, Side, TreeCache,
    },
};

mod token_align;

/// One file's contribution to a diff. Used both by the changeset entry point
/// [`extract_review_hunks_changeset`] and as the input shape for
/// [`crate::review_session::DiffDocument::add_files`].
#[derive(Clone)]
pub struct ReviewFileInput {
    pub path: PathBuf,
    pub rel_path: String,
    pub language: Option<Arc<Language>>,
    pub base_text: Arc<String>,
    pub buffer_text: Arc<String>,
}

/// Move provenance for a single review row, recording where the moved
/// content's counterpart lives.
///
/// Set when the row participates in a
/// [`stoat_language::structural_diff::ChangeKind::Moved`] hunk. A cross-file
/// move points at a *different* file in the same session
/// ([`Self::intra_file`] false, [`Self::rel_path`] naming that file); an
/// intra-file move points within the same file ([`Self::intra_file`] true,
/// [`Self::rel_path`] empty). The renderer paints `<- {rel_path}:{line+1}`
/// for the former and a path-less `<- {line+1}` for the latter, since
/// repeating the row's own file name is noise.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveProvenance {
    pub rel_path: String,
    pub line: u32,
    /// The counterpart lives in this same file rather than another file of
    /// the session.
    #[serde(default)]
    pub intra_file: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSide {
    pub text: String,
    pub line_num: u32,
    /// Byte ranges (within `text`) that are Novel or Replaced on this
    /// side. Rendered with the side-specific add/delete highlight.
    #[serde(with = "range_vec_codec")]
    pub change_spans: Vec<Range<usize>>,
    /// Byte ranges (within `text`) that are tagged as part of a move:
    /// byte-for-byte equal to content elsewhere, just relocated.
    /// Rendered with the central [`stoat_buffer::display_map::syntax_theme::DiffTheme`]
    /// move color (cyan by default), not red/green, so users see at
    /// a glance that the change is a relocation rather than a gain or
    /// loss.
    #[serde(with = "range_vec_codec")]
    pub moved_spans: Vec<Range<usize>>,
    /// First cross-file move source covering this row, if any.
    pub move_provenance: Option<MoveProvenance>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReviewRow {
    Context {
        left: ReviewSide,
        right: ReviewSide,
    },
    Changed {
        left: Option<ReviewSide>,
        right: Option<ReviewSide>,
    },
}

// Hunk trimming asks this of the plan that names a row, per
// [`RowPlan::is_changed`], because it runs before any row is built. Only the
// tests ask it of a built row.
#[cfg(test)]
impl ReviewRow {
    fn is_changed(&self) -> bool {
        matches!(self, ReviewRow::Changed { .. })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReviewHunk {
    pub rows: Vec<ReviewRow>,
}

mod range_vec_codec {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::ops::Range;

    pub fn serialize<S: Serializer>(v: &[Range<usize>], s: S) -> Result<S::Ok, S::Error> {
        let pairs: Vec<(usize, usize)> = v.iter().map(|r| (r.start, r.end)).collect();
        pairs.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Range<usize>>, D::Error> {
        let pairs: Vec<(usize, usize)> = Vec::deserialize(d)?;
        Ok(pairs.into_iter().map(|(a, b)| a..b).collect())
    }
}

/// Multi-file entry point that runs one cross-file
/// [`structural_diff::diff_changeset`] over the union of all inputs
/// before extracting per-file hunks. Returns one `Vec<ReviewHunk>`
/// per input in input order. Cross-file [`stoat_language::structural_diff::ChangeKind::Moved`]
/// metadata produced by the diff pass survives into the returned
/// hunks via the existing
/// [`stoat_language::structural_diff::DiffChange::move_metadata`] field
/// and a per-row [`MoveProvenance`] chip that the renderer paints
/// next to cross-file moved rows.
///
/// `memo` retains each file's parsed base, so re-running the same changeset
/// after an edit reparses only the buffers that moved.
pub fn extract_review_hunks_changeset(
    files: &[ReviewFileInput],
    context: u32,
    memo: Option<&TreeCache>,
) -> Vec<Vec<ReviewHunk>> {
    let inputs: Vec<FileDiffInput<'_>> = files
        .iter()
        .map(|f| FileDiffInput {
            buffer: BufferRef {
                path: f.path.clone(),
                fingerprint: structural_diff::fingerprint_bytes(&f.buffer_text),
            },
            language: f.language.clone(),
            lhs_text: f.base_text.as_str(),
            rhs_text: f.buffer_text.as_str(),
        })
        .collect();

    let diff_results = structural_diff::diff_changeset(inputs, memo);

    files
        .iter()
        .zip(diff_results)
        .map(|(f, diff)| {
            let rel_path_for = |path: &Path| -> Option<String> {
                files
                    .iter()
                    .find(|other| other.path == path)
                    .map(|other| other.rel_path.clone())
            };
            extract_review_hunks_from_diff(
                &diff,
                &f.base_text,
                &f.buffer_text,
                context,
                &rel_path_for,
            )
        })
        .collect()
}

fn extract_review_hunks_from_diff(
    diff_result: &DiffResult,
    base_text: &str,
    buffer_text: &str,
    context: u32,
    rel_path_for: &dyn Fn(&Path) -> Option<String>,
) -> Vec<ReviewHunk> {
    walk_plans_with(
        diff_result,
        base_text,
        buffer_text,
        rel_path_for,
        |plans, lhs, rhs| extract_hunks_with_context(plans, lhs, rhs, context),
    )
}

/// The full aligned diff rows for a base/buffer pair, before trimming to hunks.
///
/// `left` on each row is the base side and `right` the buffer side. Every base
/// line appears exactly once as a `left`-Some row, so two walks that share an
/// ancestor can be paired positionally by the three-way merge view.
///
/// `memo` retains the parsed `base_text`, so two walks sharing an ancestor
/// parse it once between them.
pub(crate) fn aligned_rows(
    base_text: &str,
    buffer_text: &str,
    language: Option<&Arc<Language>>,
    memo: Option<&TreeCache>,
) -> Vec<ReviewRow> {
    let mut diff = match language {
        Some(language) => structural_diff::diff_with_language_cancellable(
            language,
            base_text,
            buffer_text,
            None,
            memo,
            None,
            MatchedPairs::Collect,
        )
        .unwrap_or_else(|| structural_diff::diff(base_text, buffer_text)),
        None => structural_diff::diff(base_text, buffer_text),
    };
    pin_kept_lines(&mut diff, base_text, buffer_text);
    walk_plans_with(
        &diff,
        base_text,
        buffer_text,
        &|_| None,
        |plans, lhs, rhs| {
            plans
                .iter()
                .map(|plan| materialize(plan, lhs, rhs))
                .collect()
        },
    )
}

/// Let a line diff decide which lines stay, so that the tokens of `diff` align
/// only the lines of a changed run.
///
/// The tokens alone can pair a line that stays with an inserted line of the same
/// shape, and one of many equal lines with another one. A diff without matched
/// tokens aligns by its lines as it is.
fn pin_kept_lines(diff: &mut DiffResult, base_text: &str, buffer_text: &str) {
    if diff.matched.is_empty() {
        return;
    }

    let (lhs_end, rhs_end) = (base_text.len(), buffer_text.len());
    let changed: Vec<_> = structural_diff::line_hunks(base_text, buffer_text)
        .into_iter()
        .chain([(lhs_end..lhs_end, rhs_end..rhs_end)])
        .collect();

    let in_one_run = |pair: &MatchedPair| {
        let next = changed.partition_point(|(lhs, _)| lhs.end <= pair.lhs.start);
        changed
            .get(next)
            .is_some_and(|(lhs, rhs)| lhs.start <= pair.lhs.start && rhs.contains(&pair.rhs.start))
    };
    diff.matched.retain(in_one_run);
    diff.unchanged_lines.retain(in_one_run);

    let (mut lhs_at, mut rhs_at) = (0, 0);
    for (lhs, rhs) in changed {
        if lhs_at < lhs.start {
            diff.matched.push(MatchedPair {
                lhs: lhs_at..lhs.start,
                rhs: rhs_at..rhs.start,
            });
        }
        (lhs_at, rhs_at) = (lhs.end, rhs.end);
    }
    diff.matched.sort_unstable_by_key(|pair| pair.lhs.start);
}

/// Run the aligned walk and hand `consume` the plans it produced together with
/// the two sides they name.
///
/// The sides borrow line, span, and provenance arrays built here, so returning
/// the plans and the sides together is impossible. A consumer keeps them
/// together instead. A caller that wants every row materializes inside, and a
/// caller that wants hunks trims inside and materializes only what it keeps.
fn walk_plans_with<T>(
    diff_result: &DiffResult,
    base_text: &str,
    buffer_text: &str,
    rel_path_for: &dyn Fn(&Path) -> Option<String>,
    consume: impl FnOnce(&[RowPlan], &WalkSide<'_>, &WalkSide<'_>) -> T,
) -> T {
    let lhs_lines = split_lines(base_text);
    let rhs_lines = split_lines(buffer_text);

    let lhs_changed = mark_changed_lines(&lhs_lines, diff_result, Side::Lhs);
    let rhs_changed = mark_changed_lines(&rhs_lines, diff_result, Side::Rhs);

    let lhs_spans = collect_line_spans(&lhs_lines, &diff_result.changes, Side::Lhs);
    let rhs_spans = collect_line_spans(&rhs_lines, &diff_result.changes, Side::Rhs);
    let lhs_moved = collect_moved_spans(&lhs_lines, &diff_result.changes, Side::Lhs);
    let rhs_moved = collect_moved_spans(&rhs_lines, &diff_result.changes, Side::Rhs);
    let lhs_prov =
        collect_moved_provenance(&lhs_lines, &diff_result.changes, Side::Lhs, rel_path_for);
    let rhs_prov =
        collect_moved_provenance(&rhs_lines, &diff_result.changes, Side::Rhs, rel_path_for);

    let lhs = WalkSide {
        lines: &lhs_lines,
        changed: &lhs_changed,
        spans: &lhs_spans,
        moved: &lhs_moved,
        provenance: &lhs_prov,
    };
    let rhs = WalkSide {
        lines: &rhs_lines,
        changed: &rhs_changed,
        spans: &rhs_spans,
        moved: &rhs_moved,
        provenance: &rhs_prov,
    };

    // The line fallback matches no tokens, and neither does a file the tree
    // diff found nothing equal in, so those align by line text.
    let plans = match diff_result.matched.is_empty() {
        true => structural_walk(&lhs, &rhs),
        false => token_align::token_aligned_plans(
            &lhs,
            &rhs,
            &diff_result.matched,
            &diff_result.unchanged_lines,
        ),
    };
    consume(&plans, &lhs, &rhs)
}

pub(crate) fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = text.split('\n').collect();
    if text.ends_with('\n') {
        lines.pop();
    }
    lines
}

pub(crate) fn line_count(text: &str) -> u32 {
    if text.is_empty() {
        return 0;
    }
    let newlines = text.bytes().filter(|&b| b == b'\n').count() as u32;
    if text.ends_with('\n') {
        newlines
    } else {
        newlines + 1
    }
}

/// Flag each line of `side` that a change touches.
///
/// A line that a refined prose pair holds equal, one of
/// [`DiffResult::unchanged_lines`], stays unflagged, though its pair's byte range
/// covers it. So a line inserted inside a long string flags alone, and the
/// string's other lines read as context.
fn mark_changed_lines(lines: &[&str], diff: &DiffResult, side: Side) -> Vec<bool> {
    let mut changed = vec![false; lines.len()];
    if lines.is_empty() {
        return changed;
    }

    let offsets = line_byte_offsets(lines);
    let unchanged = {
        let mut ranges: Vec<&Range<usize>> = diff
            .unchanged_lines
            .iter()
            .map(|pair| match side {
                Side::Lhs => &pair.lhs,
                Side::Rhs => &pair.rhs,
            })
            .collect();
        ranges.sort_unstable_by_key(|range| range.start);
        ranges
    };
    let is_unchanged = |held: Range<usize>| {
        unchanged
            .binary_search_by_key(&held.start, |range| range.start)
            .is_ok_and(|i| unchanged[i].end == held.end)
    };

    // A change of the line diff is a run of whole lines without the last
    // newline. A blank line at the end of the run has no byte in its range, and
    // starts where the range ends.
    let whole_lines = diff.fell_back_to_line_diff;

    for change in &diff.changes {
        let cr = &change.byte_range;
        if change.side != side || (cr.is_empty() && !whole_lines) {
            continue;
        }

        let first = offsets.partition_point(|&(_, end)| end < cr.start);
        for (i, &(start, end)) in offsets[first..].iter().enumerate() {
            if start > cr.end || (start == cr.end && !whole_lines) {
                break;
            }
            // The refine lists a line by the part of it that its change holds,
            // so the lookup clips the line to the change.
            let held = cr.start.max(start)..cr.end.min(end);
            if !is_unchanged(held) {
                changed[first + i] = true;
            }
        }
    }

    changed
}

fn collect_line_spans(
    lines: &[&str],
    changes: &[DiffChange],
    side: Side,
) -> Vec<Vec<Range<usize>>> {
    collect_spans_by(lines, changes, side, |kind| {
        matches!(kind, LangChangeKind::Novel | LangChangeKind::Replaced)
    })
}

fn collect_moved_spans(
    lines: &[&str],
    changes: &[DiffChange],
    side: Side,
) -> Vec<Vec<Range<usize>>> {
    collect_spans_by(lines, changes, side, |kind| {
        matches!(kind, LangChangeKind::Moved)
    })
}

/// Per-line cross-file move provenance. For each line on `side` that
/// participates in a [`LangChangeKind::Moved`] change whose first
/// `MoveSource` carries `Some(BufferRef)` for a *different* file
/// (resolved via `rel_path_for`), emit `Some(MoveProvenance { rel_path,
/// line })`. Intra-file moves and lines untouched by a Moved change get
/// `None`. The renderer paints the chip with the move-highlight style.
fn collect_moved_provenance(
    lines: &[&str],
    changes: &[DiffChange],
    side: Side,
    rel_path_for: &dyn Fn(&Path) -> Option<String>,
) -> Vec<Option<MoveProvenance>> {
    let mut out: Vec<Option<MoveProvenance>> = vec![None; lines.len()];
    if lines.is_empty() {
        return out;
    }

    let offsets = line_byte_offsets(lines);

    for change in changes {
        if change.side != side
            || change.byte_range.start >= change.byte_range.end
            || !matches!(change.kind, LangChangeKind::Moved)
        {
            continue;
        }
        let metadata = match change.move_metadata.as_ref() {
            Some(m) => m,
            None => continue,
        };
        let cross_file = metadata.sources.iter().find_map(|s| {
            let path = s.buffer.as_ref()?.path.as_path();
            let rel_path = rel_path_for(path)?;
            Some(MoveProvenance {
                rel_path,
                line: s.line_range.start,
                intra_file: false,
            })
        });
        let prov = cross_file.or_else(|| {
            metadata.sources.iter().find_map(|s| {
                s.buffer.is_none().then(|| MoveProvenance {
                    rel_path: String::new(),
                    line: s.line_range.start,
                    intra_file: true,
                })
            })
        });
        let Some(prov) = prov else {
            continue;
        };
        let cr = &change.byte_range;
        let first = offsets.partition_point(|&(_, end)| end < cr.start);
        for (i, &(line_start, _line_end)) in offsets[first..].iter().enumerate() {
            if line_start >= cr.end {
                break;
            }
            let row = first + i;
            if out[row].is_none() {
                out[row] = Some(prov.clone());
            }
        }
    }

    out
}

fn collect_spans_by(
    lines: &[&str],
    changes: &[DiffChange],
    side: Side,
    include: impl Fn(&LangChangeKind) -> bool,
) -> Vec<Vec<Range<usize>>> {
    let mut spans: Vec<Vec<Range<usize>>> = vec![Vec::new(); lines.len()];
    if lines.is_empty() {
        return spans;
    }

    let offsets = line_byte_offsets(lines);

    for change in changes {
        if change.side != side
            || change.byte_range.start >= change.byte_range.end
            || !include(&change.kind)
        {
            continue;
        }
        // A refined Replaced change carries char-refined sub-ranges. Project
        // those so the underline narrows to the changed chars. A refined pair
        // whose lines differ only in their terminators projects nothing, and an
        // unrefined change projects its whole byte range.
        let ranges: &[Range<usize>] = match &change.refined_spans {
            None => std::slice::from_ref(&change.byte_range),
            Some(spans) => spans.as_slice(),
        };
        for cr in ranges {
            if cr.start >= cr.end {
                continue;
            }
            let first = offsets.partition_point(|&(_, end)| end < cr.start);
            for (i, &(line_start, line_end)) in offsets[first..].iter().enumerate() {
                if line_start >= cr.end {
                    break;
                }
                let span_start = cr.start.max(line_start) - line_start;
                let span_end = cr.end.min(line_end) - line_start;
                if span_start < span_end {
                    spans[first + i].push(span_start..span_end);
                }
            }
        }
    }

    spans
}

pub(crate) fn line_byte_offsets(lines: &[&str]) -> Vec<(usize, usize)> {
    let mut offsets = Vec::with_capacity(lines.len());
    let mut pos = 0usize;
    for &line in lines {
        let end = pos + line.len();
        offsets.push((pos, end));
        pos = end + 1;
    }
    offsets
}

struct WalkSide<'a> {
    lines: &'a [&'a str],
    changed: &'a [bool],
    spans: &'a [Vec<Range<usize>>],
    moved: &'a [Vec<Range<usize>>],
    provenance: &'a [Option<MoveProvenance>],
}

/// One aligned row named by the lines it draws on, before those lines are
/// copied into a [`ReviewRow`].
///
/// A hunk keeps only the rows within its context margin, which on an ordinary
/// file is a handful out of thousands. Naming a row costs two integers per
/// side. Building one copies the line text and clones two span vectors. So the
/// walk plans every row and [`materialize`] pays only for the kept ones.
///
/// Every position is a `(line_index, line_num)` pair. The index reads the
/// side's arrays, and the 1-based number is what the row displays.
enum RowPlan {
    Context {
        left: (usize, u32),
        right: (usize, u32),
    },
    /// A row inside a run of changed lines. Its spans come from the walk
    /// arrays.
    Changed {
        left: Option<(usize, u32)>,
        right: Option<(usize, u32)>,
    },
    /// Lines both sides call unchanged whose text still differs, which the
    /// structural diff produces by pairing tokens across non-corresponding
    /// lines. The row reads as changed and carries no spans, since neither
    /// side marked one.
    Mismatch {
        left: Option<(usize, u32)>,
        right: Option<(usize, u32)>,
    },
}

impl RowPlan {
    fn is_changed(&self) -> bool {
        !matches!(self, RowPlan::Context { .. })
    }
}

/// Build the [`ReviewRow`] a plan names, copying line text and spans out of the
/// two sides.
fn materialize(plan: &RowPlan, lhs: &WalkSide<'_>, rhs: &WalkSide<'_>) -> ReviewRow {
    let plain = |side: &WalkSide<'_>, (index, line_num): (usize, u32)| ReviewSide {
        text: side.lines[index].to_string(),
        line_num,
        change_spans: Vec::new(),
        moved_spans: Vec::new(),
        move_provenance: None,
    };
    let marked = |side: &WalkSide<'_>, (index, line_num): (usize, u32)| ReviewSide {
        text: side.lines[index].to_string(),
        line_num,
        change_spans: side.spans[index].clone(),
        moved_spans: side.moved[index].clone(),
        move_provenance: side.provenance[index].clone(),
    };

    match plan {
        RowPlan::Context { left, right } => ReviewRow::Context {
            left: plain(lhs, *left),
            right: plain(rhs, *right),
        },
        RowPlan::Changed { left, right } => ReviewRow::Changed {
            left: left.map(|at| marked(lhs, at)),
            right: right.map(|at| marked(rhs, at)),
        },
        RowPlan::Mismatch { left, right } => ReviewRow::Changed {
            left: left.map(|at| plain(lhs, at)),
            right: right.map(|at| plain(rhs, at)),
        },
    }
}

/// Whether every line of `run` is a plain change rather than a relocation.
///
/// The run-pull below realigns a one-sided in-line change. A relocated block
/// must stay gap-aligned instead, so it is skipped up front.
fn is_plain_change(side: &WalkSide<'_>, run: &[(usize, u32)]) -> bool {
    run.iter()
        .all(|&(index, _)| side.provenance[index].is_none() && side.moved[index].is_empty())
}

/// Walk both files using unchanged lines as alignment anchors. Changed
/// regions are collected and paired into side-by-side rows.
fn structural_walk(lhs: &WalkSide<'_>, rhs: &WalkSide<'_>) -> Vec<RowPlan> {
    let mut result = Vec::new();
    let mut li = 0usize;
    let mut ri = 0usize;
    let mut old_line = 1u32;
    let mut new_line = 1u32;

    while li < lhs.lines.len() || ri < rhs.lines.len() {
        let l_ok = li < lhs.lines.len();
        let r_ok = ri < rhs.lines.len();
        let l_unchanged = l_ok && !lhs.changed[li];
        let r_unchanged = r_ok && !rhs.changed[ri];

        if l_unchanged && r_unchanged && lhs.lines[li] == rhs.lines[ri] {
            result.push(RowPlan::Context {
                left: (li, old_line),
                right: (ri, new_line),
            });
            li += 1;
            ri += 1;
            old_line += 1;
            new_line += 1;
            continue;
        }

        // Collect runs of changed lines from both sides, then pair them.
        let mut left_run: Vec<(usize, u32)> = Vec::new();
        let mut right_run: Vec<(usize, u32)> = Vec::new();

        while li < lhs.lines.len() && lhs.changed[li] {
            left_run.push((li, old_line));
            li += 1;
            old_line += 1;
        }

        while ri < rhs.lines.len() && rhs.changed[ri] {
            right_run.push((ri, new_line));
            ri += 1;
            new_line += 1;
        }

        // A one-sided in-line change marks only the modified side, so one run
        // holds the plain change while the other is empty. Pull the unmarked,
        // still-mismatched lines from the empty side into its run so the modified
        // line pairs with its old text rather than leaving the cursor to cascade
        // misaligned pairs to EOF.
        //
        // The pull is committed only when it realigns the cursor. The line after
        // the pulled block must match the opposite run's resume line, or both
        // must reach EOF. A pull that runs the whole length without realigning has grabbed
        // unrelated content (a moved or consolidated block that should stay
        // gap-aligned), so it is rolled back. Restricting to a non-moved run
        // skips relocated blocks up front.
        if left_run.is_empty() && !right_run.is_empty() && is_plain_change(rhs, &right_run) {
            let (start_li, start_old) = (li, old_line);
            let mut pulled = Vec::new();
            while pulled.len() < right_run.len()
                && li < lhs.lines.len()
                && !lhs.changed[li]
                && (ri >= rhs.lines.len() || lhs.lines[li] != rhs.lines[ri])
            {
                pulled.push((li, old_line));
                li += 1;
                old_line += 1;
            }
            let resynced = !pulled.is_empty()
                && (li >= lhs.lines.len()
                    || ri >= rhs.lines.len()
                    || lhs.lines[li] == rhs.lines[ri]);
            if resynced {
                left_run = pulled;
            } else {
                li = start_li;
                old_line = start_old;
            }
        } else if right_run.is_empty() && !left_run.is_empty() && is_plain_change(lhs, &left_run) {
            let (start_ri, start_new) = (ri, new_line);
            let mut pulled = Vec::new();
            while pulled.len() < left_run.len()
                && ri < rhs.lines.len()
                && !rhs.changed[ri]
                && (li >= lhs.lines.len() || rhs.lines[ri] != lhs.lines[li])
            {
                pulled.push((ri, new_line));
                ri += 1;
                new_line += 1;
            }
            let resynced = !pulled.is_empty()
                && (ri >= rhs.lines.len()
                    || li >= lhs.lines.len()
                    || rhs.lines[ri] == lhs.lines[li]);
            if resynced {
                right_run = pulled;
            } else {
                ri = start_ri;
                new_line = start_new;
            }
        }

        if left_run.is_empty() && right_run.is_empty() {
            if l_ok && r_ok {
                result.push(RowPlan::Mismatch {
                    left: Some((li, old_line)),
                    right: Some((ri, new_line)),
                });
                li += 1;
                ri += 1;
                old_line += 1;
                new_line += 1;
            } else if l_ok {
                result.push(RowPlan::Mismatch {
                    left: Some((li, old_line)),
                    right: None,
                });
                li += 1;
                old_line += 1;
            } else {
                result.push(RowPlan::Mismatch {
                    left: None,
                    right: Some((ri, new_line)),
                });
                ri += 1;
                new_line += 1;
            }
            continue;
        }

        // Pair left and right runs side-by-side.
        let max = left_run.len().max(right_run.len());
        for i in 0..max {
            result.push(RowPlan::Changed {
                left: left_run.get(i).copied(),
                right: right_run.get(i).copied(),
            });
        }
    }

    result
}

/// Trim the walk's plans to the regions a hunk covers, and build the rows of
/// those regions only.
///
/// A file's plans are almost all context, and a hunk keeps only the ones within
/// `context` lines of a change. Materializing before trimming copies every line
/// of the file to throw nearly all of them away.
fn extract_hunks_with_context(
    plans: &[RowPlan],
    lhs: &WalkSide<'_>,
    rhs: &WalkSide<'_>,
    context: u32,
) -> Vec<ReviewHunk> {
    let change_indices: Vec<usize> = plans
        .iter()
        .enumerate()
        .filter(|(_, plan)| plan.is_changed())
        .map(|(i, _)| i)
        .collect();

    if change_indices.is_empty() {
        return Vec::new();
    }

    let len = plans.len();
    let ctx = context as usize;

    let mut regions: Vec<Range<usize>> = Vec::new();
    for &ci in &change_indices {
        let start = ci.saturating_sub(ctx);
        let end = (ci + 1 + ctx).min(len);
        match regions.last_mut() {
            Some(last) if start <= last.end => last.end = last.end.max(end),
            _ => regions.push(start..end),
        }
    }

    regions
        .into_iter()
        .map(|r| ReviewHunk {
            rows: plans[r]
                .iter()
                .map(|plan| materialize(plan, lhs, rhs))
                .collect(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use stoat_language::structural_diff::MatchedPair;

    fn hunks(base: &str, buffer: &str, ctx: u32) -> Vec<ReviewHunk> {
        let inputs = vec![ReviewFileInput {
            path: PathBuf::from("test.txt"),
            rel_path: "test.txt".to_string(),
            language: None,
            base_text: Arc::new(base.to_string()),
            buffer_text: Arc::new(buffer.to_string()),
        }];
        extract_review_hunks_changeset(&inputs, ctx, None)
            .into_iter()
            .next()
            .unwrap_or_default()
    }

    /// Like [`hunks`] but drives the structural (tree-sitter) diff by tagging the
    /// input as Rust, so a one-sided in-line change is marked on one side only.
    fn hunks_rust(base: &str, buffer: &str, ctx: u32) -> Vec<ReviewHunk> {
        hunks_in("x.rs", base, buffer, ctx)
    }

    /// Like [`hunks`] but drives the structural diff of the language that
    /// `path` names.
    fn hunks_in(path: &str, base: &str, buffer: &str, ctx: u32) -> Vec<ReviewHunk> {
        use stoat_language::LanguageRegistry;
        let inputs = vec![ReviewFileInput {
            path: PathBuf::from(path),
            rel_path: path.to_string(),
            language: LanguageRegistry::standard().for_path(Path::new(path)),
            base_text: Arc::new(base.to_string()),
            buffer_text: Arc::new(buffer.to_string()),
        }];
        extract_review_hunks_changeset(&inputs, ctx, None)
            .into_iter()
            .next()
            .unwrap_or_default()
    }

    #[test]
    fn one_sided_inline_change_pairs_instead_of_cascading() {
        let base = "fn main() {\n    let x = 1;\n    draw(a, b);\n}\n\
             fn a() {}\nfn b() {}\nfn c() {}\nfn d() {}\nfn e() {}\n\
             fn f() {}\nfn g() {}\nfn h() {}\nfn i() {}\n";
        let buffer = "fn main() {\n    let x = 1;\n    draw(a, b, None);\n}\n\
             fn a() {}\nfn b() {}\nfn c() {}\nfn d() {}\nfn e() {}\n\
             fn f() {}\nfn g() {}\nfn h() {}\nfn i() {}\n";

        let hs = hunks_rust(base, buffer, 3);

        assert_eq!(hs.len(), 1, "one edit is one hunk, not a cascade to EOF");
        let rows = &hs[0].rows;
        assert_eq!(
            rows.iter().filter(|r| r.is_changed()).count(),
            1,
            "exactly one changed row, not a misaligned pair per line"
        );
        let changed = rows.iter().find(|r| r.is_changed()).expect("a changed row");
        assert!(
            matches!(changed, ReviewRow::Changed { left: Some(l), right: Some(r) }
                if l.text == "    draw(a, b);" && r.text == "    draw(a, b, None);"),
            "the change pairs the old call with the new one, got {changed:?}"
        );
    }

    /// A row side as its text and change spans.
    type SideShape<'a> = Option<(&'a str, Vec<Range<usize>>)>;

    /// Each hunk's rows as `(left, right, changed)`.
    fn shapes(hunks: &[ReviewHunk]) -> Vec<Vec<(SideShape<'_>, SideShape<'_>, bool)>> {
        fn side(side: &ReviewSide) -> (&str, Vec<Range<usize>>) {
            (side.text.as_str(), side.change_spans.clone())
        }

        hunks
            .iter()
            .map(|hunk| {
                hunk.rows
                    .iter()
                    .map(|row| match row {
                        ReviewRow::Context { left, right } => {
                            (Some(side(left)), Some(side(right)), false)
                        },
                        ReviewRow::Changed { left, right } => {
                            (left.as_ref().map(side), right.as_ref().map(side), true)
                        },
                    })
                    .collect()
            })
            .collect()
    }

    /// A row side holding `text` with one change span per `(start, end)` byte
    /// pair of `spans`.
    fn spanned<'a>(text: &'a str, spans: &[(usize, usize)]) -> SideShape<'a> {
        Some((text, spans.iter().map(|&(start, end)| start..end).collect()))
    }

    /// A call reformatted across lines with one added argument pairs its old
    /// line with the new first line, and each line holding only new tokens
    /// stands alone. Pairing by line text puts `}` beside `bar,` instead, since
    /// no other line matches.
    #[test]
    fn a_reformatted_call_aligns_by_its_tokens() {
        let base = "fn f() {\n    foo(bar, baz);\n}\n";
        let buffer = "fn f() {\n    foo(\n        bar,\n        bang,\n        baz,\n    );\n}\n";

        let side = |text, span: Option<Range<usize>>| Some((text, span.into_iter().collect()));
        assert_eq!(
            shapes(&hunks_rust(base, buffer, 1)),
            [[
                (side("fn f() {", None), side("fn f() {", None), false),
                (
                    side("    foo(bar, baz);", None),
                    side("    foo(", None),
                    true
                ),
                (None, side("        bar,", None), true),
                (None, side("        bang,", Some(8..13)), true),
                (None, side("        baz,", Some(11..12)), true),
                (None, side("    );", None), true),
                (side("}", None), side("}", None), false),
            ]],
            "the old call pairs with its first new line, and the new lines stand alone",
        );
    }

    /// A statement removed above an `if` whose body grew reads as a removal,
    /// and the `if` line between the removal and the new block stays context.
    #[test]
    fn a_statement_removed_beside_a_grown_if_leaves_the_if_line_as_context() {
        let base = concat!(
            "fn push(&mut self, keys: Keys) {\n",
            "    let page = &mut self.page;\n",
            "    D::insert(&mut page.indexes, keys, page.households.len() as u32);\n",
            "    if page.last_keys != Some(keys) {\n",
            "        D::insert(&mut self.page_indexes, keys, self.pages.len() as u32);\n",
            "        page.last_keys = Some(keys);\n",
            "    }\n",
            "}\n",
        );
        let buffer = concat!(
            "fn push(&mut self, keys: Keys) {\n",
            "    let page = &mut self.page;\n",
            "    if page.last_keys != Some(keys) {\n",
            "        let row = page.households.len() as u32;\n",
            "        if let Some(last_keys) = page.last_keys {\n",
            "            D::insert_range(&mut page.indexes, last_keys, page.run_start..row);\n",
            "        }\n",
            "        page.run_start = row;\n",
            "        D::insert(&mut self.page_indexes, keys, self.pages.len() as u32);\n",
            "        page.last_keys = Some(keys);\n",
            "    }\n",
            "}\n",
        );
        let hunks = hunks_rust(base, buffer, 1);

        let rows: Vec<(Option<&str>, Option<&str>, bool)> = shapes(&hunks)
            .concat()
            .into_iter()
            .map(|(left, right, changed)| {
                (
                    left.map(|(text, _)| text),
                    right.map(|(text, _)| text),
                    changed,
                )
            })
            .collect();
        let context = |text| (Some(text), Some(text), false);
        let removed = |text| (Some(text), None, true);
        let added = |text| (None, Some(text), true);
        assert_eq!(
            rows,
            [
                context("    let page = &mut self.page;"),
                removed("    D::insert(&mut page.indexes, keys, page.households.len() as u32);"),
                context("    if page.last_keys != Some(keys) {"),
                added("        let row = page.households.len() as u32;"),
                added("        if let Some(last_keys) = page.last_keys {"),
                added(
                    "            D::insert_range(&mut page.indexes, last_keys, page.run_start..row);"
                ),
                added("        }"),
                added("        page.run_start = row;"),
                context(
                    "        D::insert(&mut self.page_indexes, keys, self.pages.len() as u32);"
                ),
            ],
            "the removal sits above the unchanged if line, and the new block below it",
        );
    }

    /// Two statements replaced by one call across lines pair with the call
    /// from its first line down. The identifiers the call kept do not pull
    /// each removed statement beside the argument line that holds it.
    #[test]
    fn a_block_replaced_by_a_call_pairs_from_the_call_s_first_line() {
        let base = "fn f() {\n    let a = bar;\n    let b = baz;\n}\n";
        let buffer = "fn f() {\n    foo(\n        bar,\n        baz,\n    );\n}\n";

        assert_eq!(
            shapes(&hunks_rust(base, buffer, 1)),
            [[
                (spanned("fn f() {", &[]), spanned("fn f() {", &[]), false),
                (
                    spanned("    let a = bar;", &[(4, 7), (8, 9), (10, 11), (15, 16)]),
                    spanned("    foo(", &[(4, 8)]),
                    true
                ),
                (
                    spanned("    let b = baz;", &[(4, 7), (8, 9), (10, 11)]),
                    spanned("        bar,", &[(11, 12)]),
                    true
                ),
                (None, spanned("        baz,", &[(11, 12)]), true),
                (None, spanned("    );", &[(4, 5)]), true),
                (spanned("}", &[]), spanned("}", &[]), false),
            ]],
            "the removed statements pair with the call by position",
        );
    }

    /// A renamed call keeps its row beside a line inserted above it, because
    /// its argument list pairs it with the old call.
    #[test]
    fn a_renamed_call_beside_an_inserted_line_keeps_its_row() {
        let base = "fn f() {\n    old_name(a, b);\n}\n";
        let buffer = "fn f() {\n    let t = 1;\n    new_name(a, b);\n}\n";

        assert_eq!(
            shapes(&hunks_rust(base, buffer, 1)),
            [[
                (spanned("fn f() {", &[]), spanned("fn f() {", &[]), false),
                (
                    None,
                    spanned("    let t = 1;", &[(4, 7), (8, 9), (10, 11), (12, 14)]),
                    true
                ),
                (
                    spanned("    old_name(a, b);", &[(4, 12)]),
                    spanned("    new_name(a, b);", &[(4, 12)]),
                    true
                ),
                (spanned("}", &[]), spanned("}", &[]), false),
            ]],
            "the renamed call stays beside the old one",
        );
    }

    /// A removed item between two blank lines pairs the blank after it with the
    /// live blank, so every line after the removal stays beside its
    /// counterpart. The blank before the removal goes with the item.
    #[test]
    fn a_removed_block_between_two_blank_lines_keeps_the_lines_after_it_aligned() {
        let base = "struct A;\n\n/// doc\n#[repr(C)]\nstruct Gone;\n\nimpl A {\n    fn f() {}\n}\n";
        let buffer = "struct A;\n\nimpl A {\n    fn f() {}\n}\n";
        let hunks = hunks_rust(base, buffer, 4);

        let rows: Vec<Vec<_>> = shapes(&hunks)
            .into_iter()
            .map(|hunk| {
                hunk.into_iter()
                    .map(|(left, right, changed)| {
                        (
                            left.map(|(text, _)| text),
                            right.map(|(text, _)| text),
                            changed,
                        )
                    })
                    .collect()
            })
            .collect();
        assert_eq!(
            rows,
            [[
                (Some("struct A;"), Some("struct A;"), false),
                (Some(""), None, true),
                (Some("/// doc"), None, true),
                (Some("#[repr(C)]"), None, true),
                (Some("struct Gone;"), None, true),
                (Some(""), Some(""), false),
                (Some("impl A {"), Some("impl A {"), false),
                (Some("    fn f() {}"), Some("    fn f() {}"), false),
                (Some("}"), Some("}"), false),
            ]],
            "the blank after the removed item pairs with the live blank",
        );
    }

    #[test]
    fn duplicated_statement_leaves_untouched_file_clean() {
        use stoat_language::LanguageRegistry;
        let unchanged = "fn a() {\n    let x = make_thing(1, 2);\n}\n";
        let b_base = "fn b() {\n}\n";
        let b_buffer = "fn b() {\n    let x = make_thing(1, 2);\n}\n";
        let inputs = vec![
            ReviewFileInput {
                path: PathBuf::from("a.rs"),
                rel_path: "a.rs".to_string(),
                language: LanguageRegistry::standard().for_path(Path::new("a.rs")),
                base_text: Arc::new(unchanged.to_string()),
                buffer_text: Arc::new(unchanged.to_string()),
            },
            ReviewFileInput {
                path: PathBuf::from("b.rs"),
                rel_path: "b.rs".to_string(),
                language: LanguageRegistry::standard().for_path(Path::new("b.rs")),
                base_text: Arc::new(b_base.to_string()),
                buffer_text: Arc::new(b_buffer.to_string()),
            },
        ];

        let per_file = extract_review_hunks_changeset(&inputs, 3, None);

        assert!(
            per_file[0].is_empty(),
            "the untouched file gets no hunks even when its body is copied \
             elsewhere; got {:?}",
            per_file[0]
        );
        assert!(
            !per_file[1].is_empty(),
            "the file that gained the copy shows a real change"
        );
    }

    #[test]
    fn no_changes() {
        assert!(hunks("a\nb\nc\n", "a\nb\nc\n", 3).is_empty());
    }

    #[test]
    fn single_addition() {
        let hs = hunks("a\nb\n", "a\nnew\nb\n", 1);
        assert_eq!(hs.len(), 1);
        let rows = &hs[0].rows;
        assert_eq!(rows.len(), 3);
        // Row 0: context "a"
        assert!(matches!(&rows[0], ReviewRow::Context { left, right }
            if left.text == "a" && right.text == "a"
               && left.line_num == 1 && right.line_num == 1));
        // Row 1: added "new" (left=None, right=Some)
        assert!(
            matches!(&rows[1], ReviewRow::Changed { left: None, right: Some(r) }
            if r.text == "new" && r.line_num == 2)
        );
        // Row 2: context "b"
        assert!(matches!(&rows[2], ReviewRow::Context { .. }));
    }

    #[test]
    fn single_deletion() {
        let hs = hunks("a\nold\nb\n", "a\nb\n", 1);
        assert_eq!(hs.len(), 1);
        let rows = &hs[0].rows;
        assert_eq!(rows.len(), 3);
        // Row 0: context "a"
        assert!(matches!(&rows[0], ReviewRow::Context { .. }));
        // Row 1: deleted "old" (left=Some, right=None)
        assert!(
            matches!(&rows[1], ReviewRow::Changed { left: Some(l), right: None }
            if l.text == "old" && l.line_num == 2)
        );
        // Row 2: context "b"
        assert!(matches!(&rows[2], ReviewRow::Context { .. }));
    }

    #[test]
    fn modification_pairs_side_by_side() {
        let hs = hunks("a\nold\nb\n", "a\nnew\nb\n", 1);
        assert_eq!(hs.len(), 1);
        let rows = &hs[0].rows;
        // Row 1: old on left, new on right (same row)
        assert!(
            matches!(&rows[1], ReviewRow::Changed { left: Some(l), right: Some(r) }
            if l.text == "old" && r.text == "new")
        );
    }

    #[test]
    fn two_separate_hunks() {
        let hs = hunks("a\nb\nc\nd\ne\nf\ng\nh\n", "a\nB\nc\nd\ne\nF\ng\nh\n", 1);
        assert_eq!(hs.len(), 2);
        // First hunk: b→B paired
        let row = &hs[0].rows[1];
        assert!(
            matches!(row, ReviewRow::Changed { left: Some(l), right: Some(r) }
            if l.text == "b" && r.text == "B")
        );
    }

    #[test]
    fn adjacent_hunks_merge() {
        let hs = hunks("a\nb\nc\nd\ne\n", "a\nB\nc\nD\ne\n", 1);
        assert_eq!(hs.len(), 1);
    }

    #[test]
    fn empty_base() {
        let hs = hunks("", "a\nb\n", 1);
        assert_eq!(hs.len(), 1);
        assert!(hs[0].rows.iter().all(|r| matches!(
            r,
            ReviewRow::Changed {
                left: None,
                right: Some(_)
            }
        )));
    }

    #[test]
    fn empty_buffer() {
        let hs = hunks("a\nb\n", "", 1);
        assert_eq!(hs.len(), 1);
        assert!(hs[0].rows.iter().all(|r| matches!(
            r,
            ReviewRow::Changed {
                left: Some(_),
                right: None
            }
        )));
    }

    #[test]
    fn line_numbers_track_correctly() {
        let hs = hunks("a\nb\nc\nd\n", "a\nx\ny\nc\nd\n", 1);
        assert_eq!(hs.len(), 1);
        let rows = &hs[0].rows;
        // "a": context
        match &rows[0] {
            ReviewRow::Context { left, right } => {
                assert_eq!(left.line_num, 1);
                assert_eq!(right.line_num, 1);
            },
            _ => panic!("expected context"),
        }
        // "b" deleted, "x" added, "y" added → 2 changed rows
        match &rows[1] {
            ReviewRow::Changed {
                left: Some(l),
                right: Some(r),
            } => {
                assert_eq!(l.line_num, 2); // old "b"
                assert_eq!(r.line_num, 2); // new "x"
            },
            _ => panic!("expected changed with both sides"),
        }
        match &rows[2] {
            ReviewRow::Changed {
                left: None,
                right: Some(r),
            } => {
                assert_eq!(r.line_num, 3); // new "y"
            },
            _ => panic!("expected addition-only"),
        }
        // "c": context
        match &rows[3] {
            ReviewRow::Context { left, right } => {
                assert_eq!(left.line_num, 3);
                assert_eq!(right.line_num, 4);
            },
            _ => panic!("expected context"),
        }
    }

    #[test]
    fn change_spans_present_on_changed_rows() {
        let hs = hunks("let x = 1;\n", "let x = 2;\n", 0);
        assert_eq!(hs.len(), 1);
        match &hs[0].rows[0] {
            ReviewRow::Changed {
                left: Some(l),
                right: Some(r),
            } => {
                assert!(!l.change_spans.is_empty());
                assert!(!r.change_spans.is_empty());
            },
            _ => panic!("expected paired change"),
        }
    }

    #[test]
    fn mark_changed_lines_basic() {
        let text = "aaa\nbbb\nccc\n";
        let lines = split_lines(text);
        let changes = vec![DiffChange {
            side: Side::Lhs,
            byte_range: 4..7,
            kind: structural_diff::ChangeKind::Novel,
            move_metadata: None,
            pair_id: None,
            deletion_rhs_anchor: None,
            refined_spans: None,
            prose: false,
        }];
        let diff = DiffResult {
            changes,
            ..DiffResult::default()
        };
        assert_eq!(
            mark_changed_lines(&lines, &diff, Side::Lhs),
            vec![false, true, false]
        );
    }

    /// The rows behind a blank line keep their pairs when a text without a
    /// grammar gains or loses it.
    #[test]
    fn a_blank_line_changes_no_other_row_of_a_plain_text() {
        let changed = |base: &str, buffer: &str| -> Vec<(Option<String>, Option<String>)> {
            aligned_rows(base, buffer, None, None)
                .into_iter()
                .filter_map(|row| match row {
                    ReviewRow::Changed { left, right } => {
                        Some((left.map(|side| side.text), right.map(|side| side.text)))
                    },
                    ReviewRow::Context { .. } => None,
                })
                .collect()
        };
        let line = |text: &str| Some(text.to_owned());

        assert_eq!(changed("a\nb\nc\n", "a\n\nb\nc\n"), [(None, line(""))]);
        assert_eq!(changed("a\n\nb\nc\n", "a\nb\nc\n"), [(line(""), None)]);
        assert_eq!(
            changed("a\nx\n\nb\nc\n", "a\nb\nc\n"),
            [(line("x"), None), (line(""), None)],
        );
    }

    /// A refined pair flags every line it covers except the lines its refine
    /// found equal. A blank line found equal stays unflagged through its empty
    /// pair, and a blank line with no counterpart flags.
    #[test]
    fn a_refined_pair_marks_all_but_its_unchanged_lines() {
        let text = "keep\n\nedit\n\nend\n";
        let lines = split_lines(text);
        let changes = vec![DiffChange {
            side: Side::Rhs,
            byte_range: 0..15,
            kind: structural_diff::ChangeKind::Replaced,
            move_metadata: None,
            pair_id: Some(0),
            deletion_rhs_anchor: None,
            refined_spans: Some(vec![6..10, 11..12]),
            prose: true,
        }];
        let unchanged = |rhs: Range<usize>| MatchedPair {
            lhs: rhs.clone(),
            rhs,
        };
        let diff = DiffResult {
            changes,
            unchanged_lines: vec![unchanged(0..4), unchanged(5..5), unchanged(12..15)],
            ..DiffResult::default()
        };
        assert_eq!(
            mark_changed_lines(&lines, &diff, Side::Rhs),
            vec![false, false, true, true, false],
            "the equal lines read as context, the edited line and the new blank line as changed",
        );
    }

    /// Lines inserted inside a block scalar are its hunk's only changed rows.
    /// The scalar's other lines align with their old selves as context, though
    /// the scalar is one changed string.
    #[test]
    fn an_insertion_inside_a_block_scalar_leaves_the_rest_as_context() {
        let base = "filters: |\n  ci: all\n  unit: some\n  db: none\nnext: 1\n";
        let buffer = concat!(
            "filters: |\n  ci: all\n  perf: new\n  bench: new\n",
            "  unit: some\n  db: none\nnext: 1\n",
        );

        let side = |text, span: Option<Range<usize>>| Some((text, span.into_iter().collect()));
        assert_eq!(
            shapes(&hunks_in("x.yaml", base, buffer, 1)),
            [[
                (side("  ci: all", None), side("  ci: all", None), false),
                (None, side("  perf: new", Some(0..11)), true),
                (None, side("  bench: new", Some(0..12)), true),
                (
                    side("  unit: some", None),
                    side("  unit: some", None),
                    false
                ),
            ]],
            "the two new lines are the only changed rows",
        );
    }

    /// A file's last line that gains its newline stays a changed row, though its
    /// text matches, both beside an edit to the line above it and alone.
    #[test]
    fn a_last_line_that_gains_a_newline_stays_changed() {
        let side = |text, span: Option<Range<usize>>| Some((text, span.into_iter().collect()));
        assert_eq!(
            (
                shapes(&hunks("a\nx", "b\nx\n", 1)),
                shapes(&hunks("a\nx", "a\nx\n", 1)),
            ),
            (
                vec![vec![
                    (side("a", Some(0..1)), side("b", Some(0..1)), true),
                    (side("x", None), side("x", None), true),
                ]],
                vec![vec![
                    (side("a", None), side("a", None), false),
                    (side("x", None), side("x", None), true),
                ]],
            ),
            "the newline is the change, so the line it ends reads as changed",
        );
    }

    #[test]
    fn collect_spans_within_line() {
        let text = "hello world\n";
        let lines = split_lines(text);
        let changes = vec![DiffChange {
            side: Side::Rhs,
            byte_range: 6..11,
            kind: structural_diff::ChangeKind::Replaced,
            move_metadata: None,
            pair_id: None,
            deletion_rhs_anchor: None,
            refined_spans: None,
            prose: false,
        }];
        let spans = collect_line_spans(&lines, &changes, Side::Rhs);
        assert_eq!(spans, vec![vec![6..11]]);
    }

    #[test]
    fn collect_spans_projects_refined_spans_when_present() {
        let text = "one two three\n";
        let lines = split_lines(text);
        let changes = vec![DiffChange {
            side: Side::Rhs,
            byte_range: 0..13,
            kind: structural_diff::ChangeKind::Replaced,
            move_metadata: None,
            pair_id: None,
            deletion_rhs_anchor: None,
            refined_spans: Some(vec![0..3, 8..13]),
            prose: false,
        }];
        let spans = collect_line_spans(&lines, &changes, Side::Rhs);
        assert_eq!(
            spans,
            vec![vec![0..3, 8..13]],
            "each refined span narrows the underline instead of the whole byte range",
        );
    }
}
