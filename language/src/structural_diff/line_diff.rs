//! Line-level diff fallback used by [`super::diff`], and the safety net
//! for inputs that fail to parse or exceed the structural-diff graph cap.
//!
//! Interns each input's lines into token streams and runs imara-diff's
//! histogram algorithm over them. Git's slider heuristics, with the
//! indentation rule, then place each region whose lines fit at more than one
//! place, so an inserted function marks its own lines rather than the closing
//! braces above it. Each change region then maps to Lhs/Rhs
//! [`DiffChange`]s. A region that touches both sides is tagged
//! [`super::ChangeKind::Replaced`] (one side replaces the other); a
//! one-sided region is [`super::ChangeKind::Novel`].
//!
//! The histogram pass runs in `O(n + m)` memory over the line count,
//! unlike a subsequence DP table that is quadratic in space, so it stays
//! cheap even on the large or unparseable files this fallback exists for.

use super::{ChangeKind, DiffChange, DiffResult, Side};
use imara_diff::{Algorithm, Diff, InternedInput, TokenSource, sources};
use std::{iter::Map, ops::Range, slice::Iter};

/// Compute a line-level diff between `lhs` and `rhs`. The returned
/// changes carry rope byte ranges (relative to each input) so they can
/// be threaded directly into [`crate`]'s `DiffMap` scaffolding.
pub fn diff_lines(lhs: &str, rhs: &str) -> DiffResult {
    let lhs_lines = lines_with_offsets(lhs);
    let rhs_lines = lines_with_offsets(rhs);

    let input = InternedInput::new(sources::lines(lhs), sources::lines(rhs));
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);

    let mut sink = ChangeSink {
        lhs_lines: &lhs_lines,
        rhs_lines: &rhs_lines,
        changes: Vec::new(),
        next_pair_id: 0,
    };
    for hunk in diff.hunks() {
        sink.push_change(hunk.before, hunk.after);
    }
    let mut changes = sink.changes;
    let unchanged_lines = super::refine::refine_replaced_pairs(&mut changes, lhs, rhs);

    DiffResult {
        changes,
        fell_back_to_line_diff: true,
        matched: Vec::new(),
        unchanged_lines,
        unsearched: Vec::new(),
    }
}

/// The changed regions of a line diff between `lhs` and `rhs`, as the lhs
/// and rhs byte ranges of each region in ascending order.
///
/// Each range covers whole lines with their newlines, so replacing every lhs
/// range with its rhs text, from the last region to the first, turns `lhs`
/// into `rhs`, and the lines between the regions stay as they are. A region
/// that one side lacks has an empty range on that side, at the start of the
/// line it sits before. The regions come from the histogram pass
/// [`diff_lines`] runs.
pub fn line_hunks(lhs: &str, rhs: &str) -> Vec<(Range<usize>, Range<usize>)> {
    let lhs_lines = lines_with_offsets(lhs);
    let rhs_lines = lines_with_offsets(rhs);

    let input = InternedInput::new(sources::lines(lhs), sources::lines(rhs));
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);

    diff.hunks()
        .map(|hunk| {
            (
                line_bytes(&lhs_lines, lhs.len(), hunk.before),
                line_bytes(&rhs_lines, rhs.len(), hunk.after),
            )
        })
        .collect()
}

/// The bytes of the lines `lines` names, newlines included, in a text `len`
/// bytes long whose lines are `records`.
///
/// A line index past the last record is the text's end. That index names an
/// insertion after a last line with no newline of its own.
fn line_bytes(records: &[LineRecord], len: usize, lines: Range<u32>) -> Range<usize> {
    let start_of = |line: u32| {
        records
            .get(line as usize)
            .map_or(len, |record| record.start)
    };
    start_of(lines.start)..start_of(lines.end)
}

/// The changed regions of a diff between `lhs` and `rhs`, narrowed to the
/// chars that differ, as the lhs and rhs byte ranges of each region in
/// ascending order.
///
/// The regions start from [`line_hunks`]. A region of a few lines on each side
/// splits into the runs of chars that differ, so the text a rewrite keeps
/// inside a changed line stays out of every region. Replacing every lhs range
/// with its rhs text, from the last region to the first, turns `lhs` into
/// `rhs`.
///
/// A region stays whole when it only inserts or only deletes, when its sides
/// hold over 200 lines between them, when its rhs has over five times the
/// lines of its lhs, or when its lhs has over ten lines and over five times
/// the lines of its rhs. Those regions are rewrites, whose char diff costs
/// much and keeps little.
pub fn char_hunks(lhs: &str, rhs: &str) -> Vec<(Range<usize>, Range<usize>)> {
    let mut hunks = Vec::new();
    let mut chars = InternedInput::default();
    let mut diff = Diff::default();
    let (mut lhs_offsets, mut rhs_offsets) = (Vec::new(), Vec::new());

    for (before, after) in line_hunks(lhs, rhs) {
        let (old, new) = (&lhs[before.clone()], &rhs[after.clone()]);
        let lines = |text: &str| text.split_inclusive('\n').count();
        if !char_diffed(lines(old), lines(new)) {
            hunks.push((before, after));
            continue;
        }

        // Chars recur far more than lines do, which leaves the histogram pass
        // few rare tokens to anchor on, so the chars take Myers.
        chars.clear();
        chars.update_before(old.chars());
        chars.update_after(new.chars());
        diff.compute_with(
            Algorithm::Myers,
            &chars.before,
            &chars.after,
            chars.interner.num_tokens(),
        );

        fill_char_offsets(&mut lhs_offsets, old, before.start);
        fill_char_offsets(&mut rhs_offsets, new, after.start);
        hunks.extend(diff.hunks().map(|hunk| {
            (
                lhs_offsets[hunk.before.start as usize]..lhs_offsets[hunk.before.end as usize],
                rhs_offsets[hunk.after.start as usize]..rhs_offsets[hunk.after.end as usize],
            )
        }));
    }
    hunks
}

/// Whether a line region of `before` lhs lines and `after` rhs lines takes a
/// char diff, by the limits [`char_hunks`] gives.
fn char_diffed(before: usize, after: usize) -> bool {
    before > 0
        && after > 0
        && after <= 5 * before
        && !(before > 10 && 5 * after < before)
        && before + after <= 200
}

/// Refill `offsets` with the byte offset of each char of `text`, which starts
/// at `base`, and of its end, so a char index of `text` reads off its offset.
fn fill_char_offsets(offsets: &mut Vec<usize>, text: &str, base: usize) {
    offsets.clear();
    offsets.extend(text.char_indices().map(|(at, _)| base + at));
    offsets.push(base + text.len());
}

/// For each line of `new`, the line of `base` that it keeps, or `None` for a
/// line in a region that the line diff from `base` changed.
///
/// A line keeps an older commit for as long as each diff leaves it alone.
pub fn line_origins(base: &str, new: &str) -> Vec<Option<u32>> {
    let new_lines = new.split_inclusive('\n').count();
    let mut origins: Vec<Option<u32>> = Vec::with_capacity(new_lines);
    let mut base_line = 0;
    for (base_bytes, new_bytes) in line_hunks(base, new) {
        let kept = boundary_line(new, new_bytes.start) as usize - origins.len();
        origins.extend((base_line..).take(kept).map(Some));
        origins.resize(boundary_line(new, new_bytes.end) as usize, None);
        base_line = boundary_line(base, base_bytes.end);
    }

    let kept = new_lines - origins.len();
    origins.extend((base_line..).take(kept).map(Some));
    origins
}

/// The line that a region boundary at byte `offset` of `text` comes before.
///
/// A region covers whole lines, so a boundary is the start of a line or the
/// end of the text. The end comes after the last line even when that line has
/// no newline. A count of the newlines before the end misses that line.
fn boundary_line(text: &str, offset: usize) -> u32 {
    if offset == text.len() {
        return text.split_inclusive('\n').count() as u32;
    }
    text.as_bytes()[..offset]
        .iter()
        .filter(|&&byte| byte == b'\n')
        .count() as u32
}

/// Pairs the lines of one changed region, matching lines that differ only in
/// whitespace.
///
/// A reindent rewrites every line it moves, so a line diff sees the whole
/// region changed and does not say which old line each new line came from.
/// With their whitespace collapsed, the moved lines match their old selves.
/// The lines between two matches pair by position, and the longer side's extra
/// lines pair with nothing.
///
/// Each pair is `(lhs index, rhs index)`. The pairs hold every line of both
/// sides once, in order on both sides.
pub fn align_lines(lhs: &[&str], rhs: &[&str]) -> Vec<(Option<usize>, Option<usize>)> {
    let lhs_keys: Vec<String> = lhs.iter().map(|line| collapse_whitespace(line)).collect();
    let rhs_keys: Vec<String> = rhs.iter().map(|line| collapse_whitespace(line)).collect();
    let input = InternedInput::new(KeyLines(&lhs_keys), KeyLines(&rhs_keys));
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);

    let mut sink = PairSink {
        pairs: Vec::with_capacity(lhs.len().max(rhs.len())),
        lhs_at: 0,
        rhs_at: 0,
    };
    for hunk in diff.hunks() {
        sink.push_change(hunk.before, hunk.after);
    }
    sink.match_until(lhs.len());
    sink.pairs
}

/// The `(start, end)` byte offsets of one line in the source string.
/// `end` excludes the trailing newline so adjacent lines don't share a
/// boundary byte. imara-diff owns line comparison, so only the offsets
/// are retained here, for mapping change regions back to byte ranges.
struct LineRecord {
    start: usize,
    end: usize,
}

fn lines_with_offsets(text: &str) -> Vec<LineRecord> {
    let mut out = Vec::new();
    let mut start = 0usize;
    for (idx, ch) in text.char_indices() {
        if ch == '\n' {
            out.push(LineRecord { start, end: idx });
            start = idx + 1;
        }
    }
    if start <= text.len() {
        out.push(LineRecord {
            start,
            end: text.len(),
        });
    }
    out
}

/// Accumulates imara-diff's change regions into [`DiffChange`]s.
///
/// A region touching both sides becomes a [`ChangeKind::Replaced`] pair
/// sharing a fresh `pair_id`, and a one-sided region becomes a
/// [`ChangeKind::Novel`] run.
struct ChangeSink<'a> {
    lhs_lines: &'a [LineRecord],
    rhs_lines: &'a [LineRecord],
    changes: Vec<DiffChange>,
    next_pair_id: u32,
}

impl ChangeSink<'_> {
    fn push_change(&mut self, before: Range<u32>, after: Range<u32>) {
        let lhs_start = before.start as usize;
        let lhs_count = (before.end - before.start) as usize;
        let rhs_start = after.start as usize;
        let rhs_count = (after.end - after.start) as usize;

        let kind = if lhs_count > 0 && rhs_count > 0 {
            ChangeKind::Replaced
        } else {
            ChangeKind::Novel
        };
        let pair_id = if kind == ChangeKind::Replaced {
            let id = self.next_pair_id;
            self.next_pair_id += 1;
            Some(id)
        } else {
            None
        };

        if lhs_count > 0 {
            // A pure deletion anchors to the rhs line it sat before, so the
            // renderer can place the removed run.
            let deletion_rhs_anchor = if kind == ChangeKind::Novel {
                Some(after.start)
            } else {
                None
            };
            self.changes.push(DiffChange {
                side: Side::Lhs,
                byte_range: range_for_lines(self.lhs_lines, lhs_start, lhs_count),
                kind,
                move_metadata: None,
                pair_id,
                deletion_rhs_anchor,
                refined_spans: None,
                // The line pass reads no grammar, so it flags every change
                // prose. A caller that knows the file's grammar decides what
                // the flag means.
                prose: true,
            });
        }
        if rhs_count > 0 {
            self.changes.push(DiffChange {
                side: Side::Rhs,
                byte_range: range_for_lines(self.rhs_lines, rhs_start, rhs_count),
                kind,
                move_metadata: None,
                pair_id,
                deletion_rhs_anchor: None,
                refined_spans: None,
                prose: true,
            });
        }
    }
}

fn range_for_lines(lines: &[LineRecord], start: usize, count: usize) -> Range<usize> {
    if count == 0 || start >= lines.len() {
        return 0..0;
    }
    let end_line = (start + count - 1).min(lines.len() - 1);
    lines[start].start..lines[end_line].end
}

/// `line` with no leading or trailing whitespace and each inner run of
/// whitespace cut to one space, which is the form [`align_lines`] compares.
fn collapse_whitespace(line: &str) -> String {
    let mut key = String::with_capacity(line.len());
    for word in line.split_whitespace() {
        if !key.is_empty() {
            key.push(' ');
        }
        key.push_str(word);
    }
    key
}

/// A [`TokenSource`] whose tokens are lines already in the form
/// [`collapse_whitespace`] gives them.
struct KeyLines<'a>(&'a [String]);

impl<'a> TokenSource for KeyLines<'a> {
    type Token = &'a str;
    type Tokenizer = Map<Iter<'a, String>, fn(&'a String) -> &'a str>;

    fn tokenize(&self) -> Self::Tokenizer {
        self.0.iter().map(String::as_str)
    }

    fn estimate_tokens(&self) -> u32 {
        self.0.len() as u32
    }
}

/// Turns imara-diff's change regions into the line pairs [`align_lines`]
/// returns, with a matched pair for each unchanged line between two regions.
struct PairSink {
    pairs: Vec<(Option<usize>, Option<usize>)>,
    lhs_at: usize,
    rhs_at: usize,
}

impl PairSink {
    /// Pair the unchanged lines from the cursors up to lhs line `lhs_end`.
    ///
    /// The diff reports only changes, and an unchanged run between two of them
    /// has the same length on both sides, so both cursors step together.
    fn match_until(&mut self, lhs_end: usize) {
        while self.lhs_at < lhs_end {
            self.pairs.push((Some(self.lhs_at), Some(self.rhs_at)));
            self.lhs_at += 1;
            self.rhs_at += 1;
        }
    }

    fn push_change(&mut self, before: Range<u32>, after: Range<u32>) {
        self.match_until(before.start as usize);

        let lhs = before.start as usize..before.end as usize;
        let rhs = after.start as usize..after.end as usize;
        for i in 0..lhs.len().max(rhs.len()) {
            self.pairs.push((
                (i < lhs.len()).then_some(lhs.start + i),
                (i < rhs.len()).then_some(rhs.start + i),
            ));
        }
        self.lhs_at = lhs.end;
        self.rhs_at = rhs.end;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changes(lhs: &str, rhs: &str) -> Vec<DiffChange> {
        diff_lines(lhs, rhs).changes
    }

    #[test]
    fn line_origins_map_each_kept_line_to_its_base_line() {
        assert_eq!(
            [
                line_origins("a\nb\n", "a\nb\n"),
                line_origins("a\nb\n", "a\nx\nb\n"),
                line_origins("a\nb\nc\n", "a\nx\nc\n"),
                line_origins("a\nb\nc\n", "a\nc\n"),
            ],
            [
                vec![Some(0), Some(1)],
                vec![Some(0), None, Some(1)],
                vec![Some(0), None, Some(2)],
                vec![Some(0), Some(2)],
            ],
            "equal texts, an inserted line, a replaced line, a deleted line",
        );
    }

    /// Each change as its side, its kind, and the text it covers.
    fn runs<'a>(lhs: &'a str, rhs: &'a str) -> Vec<(Side, ChangeKind, &'a str)> {
        changes(lhs, rhs)
            .into_iter()
            .map(|change| {
                let text = match change.side {
                    Side::Lhs => &lhs[change.byte_range],
                    Side::Rhs => &rhs[change.byte_range],
                };
                (change.side, change.kind, text)
            })
            .collect()
    }

    /// An inserted function has a blank line at each end, so its run fits at
    /// two places. Git's indent heuristic puts the run on the function's own
    /// lines, ending before the blank line below, and the other place starts
    /// at the blank line above.
    #[test]
    fn an_inserted_function_marks_its_own_lines() {
        let lhs = "int a(void) {\n    return 0;\n}\n\nint b(void) {\n    return 1;\n}\n";
        let rhs = "int a(void) {\n    return 0;\n}\n\nint c(void) {\n    return 2;\n}\n\n\
                   int b(void) {\n    return 1;\n}\n";
        assert_eq!(
            runs(lhs, rhs),
            [(
                Side::Rhs,
                ChangeKind::Novel,
                "int c(void) {\n    return 2;\n}\n"
            )],
        );
    }

    /// A module appended after a block ends on a closing brace, as the block
    /// does, so its run fits at two places. It starts at the blank line above
    /// the module, not at the brace that closes the block.
    #[test]
    fn an_appended_module_starts_at_its_blank_line() {
        let lhs = "fn a() {\n    if x {\n    }\n}\n";
        let rhs = "fn a() {\n    if x {\n    }\n}\n\n#[cfg(test)]\nmod test {\n    fn t() {}\n}\n";
        assert_eq!(
            runs(lhs, rhs),
            [(
                Side::Rhs,
                ChangeKind::Novel,
                "\n#[cfg(test)]\nmod test {\n    fn t() {}\n}"
            )],
        );
    }

    /// An edit higher in the file stops the common prefix short, so the
    /// histogram places the appended module itself, and it pairs the block's
    /// closing brace with the module's. The run then starts on that brace
    /// until the indent heuristic moves it down to the blank line.
    #[test]
    fn an_appended_module_behind_an_edit_starts_at_its_blank_line() {
        let lhs = "fn a() {\n    one();\n}\nfn b() {\n    if x {\n    }\n}\n";
        let rhs = "fn a() {\n    uno();\n}\nfn b() {\n    if x {\n    }\n}\n\n\
                   #[cfg(test)]\nmod test {\n    fn t() {}\n}\n";
        assert_eq!(
            runs(lhs, rhs),
            [
                (Side::Lhs, ChangeKind::Replaced, "    one();"),
                (Side::Rhs, ChangeKind::Replaced, "    uno();"),
                (
                    Side::Rhs,
                    ChangeKind::Novel,
                    "\n#[cfg(test)]\nmod test {\n    fn t() {}\n}"
                ),
            ],
        );
    }

    /// The line pass runs where nothing parsed, so the whole file is text with
    /// no token boundary anywhere in it, whatever its extension says.
    #[test]
    fn every_line_change_reports_prose() {
        let changes = changes("fn alpha() {}\nkeep\n", "fn beta() {}\nkeep\nadded\n");
        assert!(!changes.is_empty(), "the fixture produces changes");
        assert!(
            changes.iter().all(|c| c.prose),
            "every change the line pass emits reports prose"
        );
    }

    #[test]
    fn identical_inputs_produce_no_changes() {
        let lhs = "alpha\nbeta\ngamma\n";
        let rhs = "alpha\nbeta\ngamma\n";
        assert!(changes(lhs, rhs).is_empty());
    }

    /// Each hunk covers whole lines with their newlines, and the side a region
    /// lacks sits at the start of the line it comes before.
    #[test]
    fn line_hunks_cover_whole_lines() {
        let lhs = "a\nb\nc\nd\ne\n";
        assert_eq!(
            [
                line_hunks(lhs, "x\na\nb\nc\nd\ne\n"),
                line_hunks(lhs, "a\nb\nc\nd\n"),
                line_hunks(lhs, "a\nb\nX\nd\ne\n"),
            ],
            [vec![(0..0, 0..2)], vec![(8..10, 8..8)], vec![(4..6, 4..6)],],
            "an insertion at the top, a deletion at the end, and a replacement",
        );
    }

    /// Replacing each hunk's lhs bytes with its rhs bytes, from the last hunk
    /// to the first, rebuilds the rhs, a last line without a newline included.
    #[test]
    fn line_hunks_applied_in_reverse_rebuild_the_rhs() {
        let apply = |lhs: &str, rhs: &str| {
            let mut out = lhs.to_string();
            for (old, new) in line_hunks(lhs, rhs).into_iter().rev() {
                out.replace_range(old, &rhs[new]);
            }
            out
        };
        let cases = [
            (
                "l0\nl1\nl2\nl3\nl4\nl5\n",
                "NEW\nl0\nl1\nl2\nl3\nl4\nCHANGED\n",
            ),
            ("a\nb", "a\nb\nc"),
            ("a\nb\n", "a\nb"),
        ];
        assert_eq!(
            cases.map(|(lhs, rhs)| apply(lhs, rhs)),
            cases.map(|(_, rhs)| rhs.to_string()),
        );
    }

    /// Replacing each region's lhs bytes with its rhs bytes, from the last
    /// region to the first, rebuilds the rhs, through narrowed regions over
    /// multibyte chars and whole regions alike.
    #[test]
    fn char_hunks_applied_in_reverse_rebuild_the_rhs() {
        let apply = |lhs: &str, rhs: &str| {
            let mut out = lhs.to_string();
            for (old, new) in char_hunks(lhs, rhs).into_iter().rev() {
                out.replace_range(old, &rhs[new]);
            }
            out
        };
        let rewrite = |tag: &str| (0..120).map(|n| format!("{tag} {n}\n")).collect::<String>();
        let (old, new) = (rewrite("old"), rewrite("new"));
        let cases = [
            (
                "fn a() {\nlet x=1;\n    y(x);\n}\n",
                "fn a() {\n    let x = 1;\n    y(x);\n}\n",
            ),
            ("caf\u{e9} \u{1f600}\n", "cafe\u{301} \u{1f600}!\n"),
            ("a\nb", "a\nB\nc"),
            ("a\nb\nc\n", "a\nc"),
            ("a\n", "a\nb\nc\n"),
            (old.as_str(), new.as_str()),
        ];
        assert_eq!(
            cases.map(|(lhs, rhs)| apply(lhs, rhs)),
            cases.map(|(_, rhs)| rhs.to_string()),
        );
    }

    /// A line a rewrite respaces keeps every char it had, and only the spaces
    /// written into it make regions.
    #[test]
    fn char_hunks_narrow_a_respaced_line_to_its_new_spaces() {
        assert_eq!(
            char_hunks("a\nlet x=1;\nb\n", "a\nlet x = 1;\nb\n"),
            [(7..7, 7..8), (8..8, 9..10)],
        );
    }

    /// A char that moves past a run of chars that recur leaves the run in
    /// place, with the region over the moved char alone. A diff that anchors on
    /// the rare char instead rewrites the run.
    #[test]
    fn char_hunks_keep_a_recurring_run_past_a_moved_char() {
        assert_eq!(char_hunks("11x\n", "x11\n"), [(0..0, 0..1), (2..3, 3..3)]);
    }

    /// A region narrows within each limit on its line counts, and stays whole
    /// one line past it.
    #[test]
    fn char_hunks_keep_a_region_whole_past_each_limit() {
        let lines = |tag: char, count: usize| {
            (0..count)
                .map(|n| format!("{tag}{n}\n"))
                .collect::<String>()
        };
        let whole = |before: usize, after: usize| {
            let (lhs, rhs) = (lines('a', before), lines('b', after));
            char_hunks(&lhs, &rhs) == line_hunks(&lhs, &rhs)
        };

        assert_eq!(
            [
                whole(1, 5),
                whole(1, 6),
                whole(10, 1),
                whole(11, 2),
                whole(15, 3),
                whole(100, 100),
                whole(100, 101),
            ],
            [false, true, false, true, false, false, true],
        );
    }

    #[test]
    fn pure_addition_marks_rhs_novel() {
        let lhs = "alpha\nbeta\n";
        let rhs = "alpha\nbeta\ngamma\n";
        let result = changes(lhs, rhs);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].side, Side::Rhs);
        assert_eq!(result[0].kind, ChangeKind::Novel);
        // Range covers exactly "gamma".
        assert_eq!(&rhs[result[0].byte_range.clone()], "gamma");
    }

    #[test]
    fn pure_deletion_marks_lhs_novel() {
        let lhs = "alpha\nbeta\ngamma\n";
        let rhs = "alpha\ngamma\n";
        let result = changes(lhs, rhs);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].side, Side::Lhs);
        assert_eq!(result[0].kind, ChangeKind::Novel);
        assert_eq!(&lhs[result[0].byte_range.clone()], "beta");
    }

    #[test]
    fn replacement_pairs_lhs_and_rhs() {
        let lhs = "alpha\nbeta\ngamma\n";
        let rhs = "alpha\nBETA\ngamma\n";
        let result = changes(lhs, rhs);
        assert_eq!(result.len(), 2);
        let lhs_change = result.iter().find(|c| c.side == Side::Lhs).unwrap();
        let rhs_change = result.iter().find(|c| c.side == Side::Rhs).unwrap();
        assert_eq!(lhs_change.kind, ChangeKind::Replaced);
        assert_eq!(rhs_change.kind, ChangeKind::Replaced);
        assert_eq!(&lhs[lhs_change.byte_range.clone()], "beta");
        assert_eq!(&rhs[rhs_change.byte_range.clone()], "BETA");
    }

    #[test]
    fn a_pair_that_differs_only_by_its_terminator_has_no_changed_chars() {
        let summary: Vec<_> = changes("a\nb", "a\nb\n")
            .iter()
            .map(|c| (c.side, c.kind, c.refined_spans.clone()))
            .collect();
        assert_eq!(
            summary,
            [
                (Side::Lhs, ChangeKind::Replaced, Some(Vec::new())),
                (Side::Rhs, ChangeKind::Replaced, Some(Vec::new())),
            ],
            "the gained newline pairs the line with itself, and no char inside it changed"
        );
    }

    #[test]
    fn empty_inputs() {
        assert!(changes("", "").is_empty());
        let only_rhs = changes("", "hello\nworld\n");
        assert_eq!(only_rhs.len(), 1);
        assert_eq!(only_rhs[0].side, Side::Rhs);
        assert_eq!(only_rhs[0].kind, ChangeKind::Novel);

        let only_lhs = changes("hello\nworld\n", "");
        assert_eq!(only_lhs.len(), 1);
        assert_eq!(only_lhs[0].side, Side::Lhs);
        assert_eq!(only_lhs[0].kind, ChangeKind::Novel);
    }

    #[test]
    fn fell_back_flag_is_set() {
        let r = diff_lines("a\n", "b\n");
        assert!(r.fell_back_to_line_diff);
    }

    #[test]
    fn replaced_changes_share_pair_id() {
        let result = changes("alpha\nbeta\ngamma\n", "alpha\nBETA\ngamma\n");
        assert_eq!(result.len(), 2);
        let lhs_change = result.iter().find(|c| c.side == Side::Lhs).unwrap();
        let rhs_change = result.iter().find(|c| c.side == Side::Rhs).unwrap();
        assert_eq!(lhs_change.kind, ChangeKind::Replaced);
        assert_eq!(rhs_change.kind, ChangeKind::Replaced);
        assert!(lhs_change.pair_id.is_some());
        assert_eq!(lhs_change.pair_id, rhs_change.pair_id);
    }

    #[test]
    fn novel_changes_have_no_pair_id() {
        let result = changes("", "hello\n");
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].kind, ChangeKind::Novel);
        assert!(result[0].pair_id.is_none());
    }

    #[test]
    fn deletion_carries_rhs_anchor() {
        let result = changes("ctx1\nremoved\nctx2\n", "ctx1\nctx2\n");
        let lhs = result.iter().find(|c| c.side == Side::Lhs).unwrap();
        assert_eq!(lhs.kind, ChangeKind::Novel);
        assert_eq!(lhs.deletion_rhs_anchor, Some(1));
    }

    #[test]
    fn align_lines_pairs_a_reindented_line_with_its_old_self() {
        let lhs = ["    let a = 1;\n", "    let b = 2;\n"];
        let rhs = [
            "    if x {\n",
            "        let a = 1;\n",
            "        let b = 2;\n",
            "    }\n",
        ];
        assert_eq!(
            align_lines(&lhs, &rhs),
            [
                (None, Some(0)),
                (Some(0), Some(1)),
                (Some(1), Some(2)),
                (None, Some(3)),
            ],
        );
    }

    /// Inner spacing collapses too, and the lines between two matches pair by
    /// position, the longer side's extra line with nothing.
    #[test]
    fn align_lines_pairs_the_lines_between_matches_by_position() {
        let lhs = ["f(a,  b)", "x", "end"];
        let rhs = ["f(a, b)", "y", "z", "  end"];
        assert_eq!(
            align_lines(&lhs, &rhs),
            [
                (Some(0), Some(0)),
                (Some(1), Some(1)),
                (None, Some(2)),
                (Some(2), Some(3)),
            ],
        );
    }

    /// The alignment places an inserted run with the same slider heuristics as
    /// the line pass. The block above keeps its closing brace, and the
    /// appended module pairs with nothing.
    #[test]
    fn align_lines_keeps_an_appended_module_off_the_brace_above() {
        let lhs = [
            "fn a() {",
            "    one();",
            "}",
            "fn b() {",
            "    if x {",
            "    }",
            "}",
        ];
        let rhs = [
            "fn a() {",
            "    uno();",
            "}",
            "fn b() {",
            "    if x {",
            "    }",
            "}",
            "",
            "#[cfg(test)]",
            "mod test {",
            "    fn t() {}",
            "}",
        ];
        let expected: Vec<(Option<usize>, Option<usize>)> = (0..7)
            .map(|row| (Some(row), Some(row)))
            .chain((7..12).map(|row| (None, Some(row))))
            .collect();
        assert_eq!(align_lines(&lhs, &rhs), expected);
    }

    #[test]
    fn replacement_has_no_deletion_anchor() {
        let result = changes("alpha\nold\n", "alpha\nnew\n");
        let lhs = result.iter().find(|c| c.side == Side::Lhs).unwrap();
        assert_eq!(lhs.deletion_rhs_anchor, None);
    }

    #[test]
    fn pair_ids_are_distinct_per_run() {
        let result = changes("a\nA\nb\nB\nc\n", "a\nAA\nb\nBB\nc\n");
        let pair_ids: Vec<u32> = result.iter().filter_map(|c| c.pair_id).collect();
        assert_eq!(pair_ids.len(), 4);
        let mut lhs_ids: Vec<u32> = result
            .iter()
            .filter(|c| c.side == Side::Lhs)
            .filter_map(|c| c.pair_id)
            .collect();
        let mut rhs_ids: Vec<u32> = result
            .iter()
            .filter(|c| c.side == Side::Rhs)
            .filter_map(|c| c.pair_id)
            .collect();
        lhs_ids.sort_unstable();
        rhs_ids.sort_unstable();
        assert_eq!(lhs_ids, rhs_ids);
        let unique: std::collections::HashSet<_> = lhs_ids.iter().copied().collect();
        assert_eq!(unique.len(), lhs_ids.len(), "pair ids must be unique");
    }
}
