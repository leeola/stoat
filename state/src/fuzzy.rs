//! Shared fuzzy-matching helpers used by every picker.
//!
//! Centralises the [`nucleo`] matcher, the
//! [`Pattern::parse`] empty-atoms guard, and the
//! score-plus-indices loop so the file finder, command palette,
//! and completion popup all see the same ranking and
//! highlighting. Future bonuses (in-order tokens, basename
//! preference) layer on here so they apply uniformly.

pub(crate) use nucleo::pattern::Pattern;
use nucleo::{
    Matcher, Utf32Str, chars,
    pattern::{AtomKind, CaseMatching, Normalization},
};
use std::{
    borrow::Cow,
    cell::RefCell,
    cmp::Ordering,
    mem,
    sync::atomic::{AtomicBool, Ordering as AtomicOrdering},
};
use unicode_normalization::{IsNormalized, UnicodeNormalization};
use unicode_segmentation::UnicodeSegmentation;

/// How many candidates one [`score_candidates`] pass scores between reads of
/// its cancel flag.
///
/// An atomic load per candidate costs more than the score it guards on a short
/// haystack. A stride this wide still answers a keystroke within a fraction of
/// a frame on any list a picker holds.
const CANCEL_STRIDE: usize = 1_024;

thread_local! {
    static MATCHER: RefCell<Matcher> = RefCell::new(Matcher::default());
}

/// Run `f` against this thread's `nucleo` matcher.
///
/// [`Matcher`] carries scratch state and is not [`Sync`], so it cannot simply be
/// shared. One per thread rather than one behind a lock is what lets a
/// background scan and the UI thread match at the same time instead of
/// serialising on each other.
///
/// It is reused rather than constructed per call because constructing one
/// eagerly allocates a matrix slab of some 135KB, which a caller matching a few
/// hundred rows per keystroke would otherwise pay for every time.
///
/// Do not call this from inside `f`. The matcher is behind a [`RefCell`], so a
/// nested call panics rather than handing out a second mutable borrow.
fn with_matcher<R>(f: impl FnOnce(&mut Matcher) -> R) -> R {
    MATCHER.with(|matcher| f(&mut matcher.borrow_mut()))
}

/// Parses `text` into a [`Pattern`]. Returns `None` when there are
/// no usable atoms -- empty input, whitespace-only input, or input
/// that the parser drops entirely. Callers treat `None` as "no
/// active query, use the picker's default ordering".
///
/// Smart-case matching applies (`CaseMatching::Smart`,
/// `Normalization::Smart`): all-lowercase queries are
/// case-insensitive; queries containing uppercase trigger
/// case-sensitive matching against that atom.
///
/// An accent matches whether it is part of its letter's char or a char of its
/// own, in `text` and in the haystack.
pub fn parse_query(text: &str) -> Option<Pattern> {
    if text.is_empty() {
        return None;
    }
    let pattern = Pattern::parse(&composed(text), CaseMatching::Smart, Normalization::Smart);
    if pattern.atoms.is_empty() {
        return None;
    }
    Some(pattern)
}

/// Parses text of a document into a [`Pattern`], `None` where it has no usable
/// atoms.
///
/// A `!`, `^`, `'` or `$` in it stands for itself, where [`parse_query`] reads
/// an operator.
pub fn parse_literal(text: &str) -> Option<Pattern> {
    let pattern = Pattern::new(
        &composed(text),
        CaseMatching::Smart,
        Normalization::Smart,
        AtomKind::Fuzzy,
    );
    (!pattern.atoms.is_empty()).then_some(pattern)
}

/// Whether `query` extends `previous` and can only match haystacks that
/// `previous` matches too.
///
/// A picker that knows this holds can answer the longer query by re-scoring
/// only the rows the shorter one matched. An ordinary atom gets harder as
/// characters arrive, so the subset relation normally falls out for free.
///
/// Three constructs invert it. A negated atom rejects what it matches, so `!ab`
/// excludes strictly more than `!abc` does and extending it widens the result.
/// A trailing backslash escapes the space that follows it, joining two atoms
/// into one whose needle is not an extension of either. A `$` at the end of an
/// atom asks for haystacks that end there. A character behind it makes it one
/// to look for, so `users.$` rejects a `users.$id.rs` that `users.$i` matches.
/// Only a space behind it ends the atom and leaves the `$` as it is.
///
/// Smart case is not one of them. Appending an uppercase character flips an
/// atom to case-sensitive, but every haystack matching it case-sensitively
/// already matched case-insensitively.
///
/// A mark at the end can make another letter of the last one, as U+0306 makes
/// U+0439 of U+0438. Such a query does not extend `previous`, so the two are
/// compared as the matcher reads them.
pub(crate) fn extension_narrows(previous: &str, query: &str) -> bool {
    let [previous, query] = [previous, query].map(composed);
    let Some(appended) = query.strip_prefix(&*previous) else {
        return false;
    };

    let reopens_atom = previous.ends_with('$') && appended.starts_with(|next| next != ' ');
    if reopens_atom || query.contains('\\') {
        return false;
    }

    parse_query(&query).is_none_or(|pattern| !pattern.atoms.iter().any(|atom| atom.negative))
}

/// One scored match returned by [`match_and_rank`].
///
/// `haystack` is returned alongside the original `item` so callers
/// can use it for tie-break ordering without having to recompute it.
/// `matched_indices` holds char offsets of `haystack`, sorted and deduplicated
/// so renderers can do `binary_search` lookups when painting cells.
pub struct RankedMatch<'a, T> {
    pub item: T,
    pub haystack: &'a str,
    pub score: u32,
    pub matched_indices: Vec<u32>,
}

/// Scores every `(item, haystack)` pair against `query` and returns
/// the matched ones with their score and matched char offsets.
///
/// Returns `None` when `query` produces no usable atoms (per
/// [`parse_query`]); the caller is expected to fall back to its
/// default ordering in that case.
///
/// The result is **not** sorted -- callers tie-break per their own
/// rules (alphabetical, priority+name, etc.) after sorting by
/// `score` descending.
pub fn match_and_rank<'a, T>(
    query: &str,
    items: impl IntoIterator<Item = (T, &'a str)>,
) -> Option<Vec<RankedMatch<'a, T>>> {
    let pattern = parse_query(query)?;
    let out = with_matcher(|matcher| {
        let mut hay_buf = Vec::new();
        let mut scratch = Scratch::default();
        let mut out: Vec<RankedMatch<'a, T>> = Vec::new();

        for (item, haystack) in items {
            let hay = matcher_units(haystack, &mut hay_buf);
            if let Some(scored) = score_with_bonuses(&pattern, haystack, hay, matcher, &mut scratch)
            {
                out.push(RankedMatch {
                    item,
                    haystack,
                    score: scored.score,
                    matched_indices: scored.indices,
                });
            }
        }

        out
    });

    Some(out)
}

/// Scores every `(item, haystack)` pair against `query`, keeping the matches.
///
/// The raw nucleo score, without the bonuses [`match_and_rank`] layers on. Both
/// of those read the matched indices, and deriving those is the score-matrix
/// traceback plus a vector per atom, so a caller that ranks by score and paints
/// its own highlights spends the bulk of a match on an answer it discards.
///
/// Dropping them is not free. The in-order-token bonus only separates
/// multi-atom queries and the basename bonus only separates haystacks holding a
/// `/`, so a caller whose queries are single atoms over haystacks without paths
/// gets the same order either way. Anything else may reshuffle.
///
/// Returns the matches unsorted, as [`match_and_rank`] does.
///
/// See also:
/// - [`rank_indexing_best`] to keep the bonuses for the rows that lead a list while skipping the
///   traceback below them.
pub(crate) fn score_only<'a, T>(
    pattern: &Pattern,
    items: impl IntoIterator<Item = (T, &'a str)>,
) -> Vec<(T, u32)> {
    with_matcher(|matcher| {
        let mut hay_buf = Vec::new();
        let mut out: Vec<(T, u32)> = Vec::new();

        for (item, haystack) in items {
            let hay = matcher_units(haystack, &mut hay_buf);
            if let Some(score) = pattern.score(hay, matcher) {
                out.push((item, score));
            }
        }

        out
    })
}

/// The `indexed` best matches ordered best-first, then every other match.
///
/// See [`rank_indexing_best`], which produces this.
pub(crate) struct Ranked<'a, T> {
    pub(crate) matches: Vec<RankedMatch<'a, T>>,
    /// How many leading matches are ordered and carry `matched_indices`.
    ///
    /// Past this the field is empty because it was never computed, which a
    /// caller deep enough to paint those rows answers with
    /// [`indices_of_parsed`]. Those rows are in no particular order either:
    /// they are the matches the block left over, and a caller wanting them
    /// ranked sorts them itself.
    pub(crate) indexed: usize,
}

/// Scores every candidate, then orders and indexes the `indexed` best of them.
///
/// Deriving matched indices is the score-matrix traceback plus a vector per
/// atom, and a list far longer than its viewport spends nearly all of that on
/// rows nobody sees. Scoring alone decides what matches, so the traceback is
/// held back for the rows that lead the list.
///
/// Only the block is ordered. Past it the matches are in no order at all, since
/// finding the block is a partition rather than a sort, and a list that runs to
/// tens of thousands of matches spends the whole difference ranking rows
/// nothing paints. A caller reading past the block sorts for itself.
///
/// The block's own ordering is exact under [`sort_ranked`], down to the bonuses
/// two of the rankings need the indices for. The block is chosen on raw score,
/// so a row the bonuses lift just far enough to belong in it stays outside
/// instead. The bonuses are bounded, so this only ever reshuffles rows across
/// that one boundary.
///
/// The block is ordered here rather than by the caller because `indexed` counts
/// positions, and a caller's own tie-break moves an unindexed row above one
/// that carries its offsets.
///
/// See also:
/// - [`match_and_rank`] for the unbounded form, which indexes every match.
/// - [`indices_of_parsed`] to derive one row's indices after the fact.
pub(crate) fn rank_indexing_best<'a, T>(
    query: &str,
    items: impl IntoIterator<Item = (T, &'a str)>,
    indexed: usize,
) -> Option<Ranked<'a, T>> {
    let pattern = parse_query(query)?;
    let scored = score_candidates(&pattern, items, None)?;
    Some(rank_scored(&pattern, scored, indexed))
}

/// The candidates `pattern` matches, in the order they arrived.
///
/// Scoring is the half of a rank that carries no shared state, so a caller with
/// more candidates than one thread scores splits them across cores. Feed each
/// thread's answer to [`rank_scored`] as one list, in the order the candidates
/// were offered, and the ranking equals the one a serial pass gives.
///
/// Returns `None` once `cancel` is set, rather than a list that stops partway.
/// A picker sets the flag when the next keystroke supersedes the query. A
/// partial answer to a question nobody asks is worse than no answer, because it
/// still costs a sort and a send and reads as a whole one.
pub(crate) fn score_candidates<'a, T>(
    pattern: &Pattern,
    items: impl IntoIterator<Item = (T, &'a str)>,
    cancel: Option<&AtomicBool>,
) -> Option<Vec<RankedMatch<'a, T>>> {
    with_matcher(|matcher| {
        let mut hay_buf = Vec::new();

        let mut scored: Vec<RankedMatch<'a, T>> = Vec::new();
        for (seen, (item, haystack)) in items.into_iter().enumerate() {
            if seen % CANCEL_STRIDE == 0
                && cancel.is_some_and(|flag| flag.load(AtomicOrdering::Relaxed))
            {
                return None;
            }

            let hay = matcher_units(haystack, &mut hay_buf);
            if let Some(score) = pattern.score(hay, matcher) {
                scored.push(RankedMatch {
                    item,
                    haystack,
                    score,
                    matched_indices: Vec::new(),
                });
            }
        }

        Some(scored)
    })
}

/// Order `scored` best-first and index the `indexed` best of them.
///
/// The bonuses two of the rankings need are derived here rather than during
/// scoring, because they cost a traceback per row and only the block that leads
/// the list is painted with them.
pub(crate) fn rank_scored<'a, T>(
    pattern: &Pattern,
    mut scored: Vec<RankedMatch<'a, T>>,
    indexed: usize,
) -> Ranked<'a, T> {
    let indexed = with_matcher(|matcher| {
        let mut hay_buf = Vec::new();

        // The block is a set before it is an order, and a partition names that
        // set for a linear pass. Sorting the whole list to find it costs a
        // two-character query over a large repository some forty thousand
        // comparisons per keystroke to order rows nothing paints.
        let indexed = indexed.min(scored.len());
        if indexed < scored.len() {
            scored.select_nth_unstable_by(indexed, ranked_order);
        }

        let mut buffers = Scratch::default();
        for ranked in &mut scored[..indexed] {
            let hay = matcher_units(ranked.haystack, &mut hay_buf);
            let Some(with_bonuses) =
                score_with_bonuses(pattern, ranked.haystack, hay, matcher, &mut buffers)
            else {
                continue;
            };
            ranked.score = with_bonuses.score;
            ranked.matched_indices = with_bonuses.indices;
        }
        sort_ranked(&mut scored[..indexed]);

        indexed
    });

    Ranked {
        matches: scored,
        indexed,
    }
}

/// Matched offsets for one haystack under `query`, into `out`.
///
/// Test-only. A real caller holds its parse and its scratch across the rows it
/// derives and reaches [`indices_of_parsed`] directly. This stays because the
/// property worth pinning is that a late derivation equals what indexing early
/// would have stored, and spelling out a parse and a scratch to say so would
/// make the test about neither.
#[cfg(test)]
fn indices_of(query: &str, haystack: &str, out: &mut Vec<u32>) -> bool {
    out.clear();
    let Some(pattern) = parse_query(query) else {
        return false;
    };
    indices_of_parsed(&pattern, haystack, out, &mut Scratch::default())
}

/// Matched char offsets for one haystack against an already-parsed `pattern`,
/// into `out`.
///
/// The parse and the scratch are both the caller's, so a painter deriving
/// offsets for a window of rows pays for each once. Its query is the same for
/// every row it paints, and the scratch is working memory with nothing to say
/// between rows.
///
/// `out` is cleared first. Returns whether `haystack` matched at all.
pub fn indices_of_parsed(
    pattern: &Pattern,
    haystack: &str,
    out: &mut Vec<u32>,
    scratch: &mut Scratch,
) -> bool {
    out.clear();

    with_matcher(|matcher| {
        let mut hay_buf = Vec::new();
        let hay = matcher_units(haystack, &mut hay_buf);

        match score_with_bonuses(pattern, haystack, hay, matcher, scratch) {
            Some(scored) => {
                *out = scored.indices;
                true
            },
            None => false,
        }
    })
}

/// Order matches best-first, breaking ties alphabetically by haystack.
///
/// This is the ordering a fuzzy result list wants when it has nothing to say
/// about its own candidates. Alphabetical ties are what stop equally-scored
/// rows from reshuffling between keystrokes, which is far more distracting than
/// whatever order they land in.
///
/// A list that ranks by something of its own -- the palette's command priority,
/// the workspace picker's insertion index -- sorts for itself instead.
pub(crate) fn sort_ranked<T>(matches: &mut [RankedMatch<'_, T>]) {
    matches.sort_by(ranked_order);
}

/// Where `a` ranks against `b` under [`sort_ranked`]'s order.
///
/// Named so a partition and a sort share one definition of which rows lead.
/// Falling through to the haystack makes the order total over a picker's rows,
/// so a partition names the same set a full sort puts in front.
fn ranked_order<T>(a: &RankedMatch<'_, T>, b: &RankedMatch<'_, T>) -> Ordering {
    b.score
        .cmp(&a.score)
        .then_with(|| a.haystack.cmp(b.haystack))
}

struct Scored {
    score: u32,
    indices: Vec<u32>,
}

/// Index buffers the matching reuses across candidates.
///
/// Most candidates fail to match, and each one would otherwise allocate a
/// vector per query atom before being discarded. The buffers are cleared rather
/// than replaced so their capacity survives, and only a candidate that actually
/// matches takes one away.
///
/// Holds nothing between candidates, so a caller running [`indices_of_parsed`]
/// over a set of rows keeps one for the whole set and never inspects it.
#[derive(Default)]
pub struct Scratch {
    /// Matched indices per query atom. The atom count is fixed for a whole
    /// [`match_and_rank`] call, so this settles on the first candidate.
    per_atom: Vec<Vec<u32>>,
    /// Every atom's indices merged, which a match carries off as its own.
    combined: Vec<u32>,
}

/// `text` with each letter and its marks as the one char that Unicode has for
/// them, where it has one.
///
/// A file name from macOS holds an accent as a char of its own, and a keyboard
/// gives the one char. The two are the same letter to a reader.
fn composed(text: &str) -> Cow<'_, str> {
    match unicode_normalization::is_nfc_quick(text.chars()) {
        IsNormalized::Yes => Cow::Borrowed(text),
        IsNormalized::No | IsNormalized::Maybe => Cow::Owned(text.nfc().collect()),
    }
}

/// `text` as the matcher reads it, the first char of each grapheme of its
/// [`composed`] form.
///
/// The matcher reads a query this way too. An accent then parts no word, and a
/// mark that goes into no char is left out on both sides. An index of a match
/// counts these units, and [`to_char_offsets`] turns it into chars.
///
/// The units of a text past ASCII are chars, even where each of them is ASCII.
/// The matcher takes a query past ASCII for chars as well, and finds none of
/// them in a text of bytes.
fn matcher_units<'a>(text: &'a str, buf: &'a mut Vec<char>) -> Utf32Str<'a> {
    if text.is_ascii() {
        return Utf32Str::Ascii(text.as_bytes());
    }

    buf.clear();
    buf.extend(chars::graphemes(&composed(text)));
    Utf32Str::Unicode(buf)
}

/// Turn `indices`, which count the units of [`matcher_units`] in ascending
/// order, into char offsets of `text`.
///
/// A unit gives the offset of each char of its grapheme, so a painter that cuts
/// a row into pieces at its matches keeps a mark with its letter.
fn to_char_offsets(text: &str, indices: &mut Vec<u32>) {
    // Each char of an ASCII text is a unit, also in a `\r\n`, which is one grapheme.
    if text.is_ascii() {
        return;
    }

    let mut matched = mem::take(indices).into_iter().peekable();
    let mut offset = 0;
    for (unit, grapheme) in (0..).zip(text.graphemes(true)) {
        let end = offset + grapheme.chars().count() as u32;
        if matched.next_if_eq(&unit).is_some() {
            indices.extend(offset..end);
        }
        offset = end;
    }
}

/// Walks `pattern.atoms` individually and combines per-atom scores
/// and indices. Layers two bonuses on the raw nucleo score:
///
/// 1. In-order-token: when each atom's first matched index strictly exceeds the previous atom's
///    last, the combined score is multiplied by 5/4 (~1.25x). Single-atom queries trivially satisfy
///    the order check.
/// 2. Basename: when every matched character lies past the last `/` in the haystack, add a fixed
///    `+50`. Lifts file-name matches above directory-prefix matches; haystacks with no `/` (e.g.
///    action names in the command palette) trivially satisfy the check.
fn score_with_bonuses(
    pattern: &Pattern,
    haystack_str: &str,
    haystack: Utf32Str<'_>,
    matcher: &mut Matcher,
    scratch: &mut Scratch,
) -> Option<Scored> {
    scratch.per_atom.resize_with(pattern.atoms.len(), Vec::new);
    for atom_indices in &mut scratch.per_atom {
        atom_indices.clear();
    }
    scratch.combined.clear();

    let mut total_score: u32 = 0;
    for (atom, atom_indices) in pattern.atoms.iter().zip(&mut scratch.per_atom) {
        let score = atom.indices(haystack, matcher, atom_indices)?;
        total_score = total_score.saturating_add(u32::from(score));
        atom_indices.sort_unstable();
        atom_indices.dedup();
    }

    if is_in_order(&scratch.per_atom) {
        total_score = total_score.saturating_mul(5) / 4;
    }

    scratch
        .combined
        .extend(scratch.per_atom.iter().flatten().copied());
    scratch.combined.sort_unstable();
    scratch.combined.dedup();
    to_char_offsets(haystack_str, &mut scratch.combined);

    if all_in_basename(&scratch.combined, haystack_str) {
        total_score = total_score.saturating_add(BASENAME_BONUS);
    }

    // The match owns its indices from here, so the buffer it grew is handed
    // over rather than copied. The next candidate starts from a fresh one.
    Some(Scored {
        score: total_score,
        indices: mem::take(&mut scratch.combined),
    })
}

/// Bonus added when every matched character is in the basename
/// (past the last `/`). Tuned to be meaningful versus nucleo's
/// per-character bonuses (8-18 each, totals around 100-300 for
/// short queries) without dominating the raw score.
const BASENAME_BONUS: u32 = 50;

fn all_in_basename(indices: &[u32], haystack: &str) -> bool {
    let Some(last_slash) = last_slash_char_pos(haystack) else {
        return true;
    };
    indices.iter().all(|&i| i > last_slash)
}

fn last_slash_char_pos(haystack: &str) -> Option<u32> {
    let mut last: Option<u32> = None;
    for (i, c) in haystack.chars().enumerate() {
        if c == '/' {
            last = Some(i as u32);
        }
    }
    last
}

fn is_in_order(per_atom: &[Vec<u32>]) -> bool {
    let mut last_end: Option<u32> = None;
    for indices in per_atom {
        let Some(&first) = indices.first() else {
            return false;
        };
        if let Some(end) = last_end
            && first <= end
        {
            return false;
        }
        last_end = Some(*indices.last().unwrap_or(&first));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_query_returns_none() {
        assert!(parse_query("").is_none());
    }

    #[test]
    fn whitespace_only_query_returns_none() {
        assert!(parse_query("   ").is_none());
        assert!(parse_literal("   ").is_none());
    }

    #[test]
    fn a_literal_reads_an_operator_as_itself() {
        let rows = ["!im", "im", "^im$", "'im"];
        let matched = |text: &str| {
            let pattern = parse_literal(text).expect("a literal");
            let scored = score_only(&pattern, rows.into_iter().map(|row| (row, row)));
            scored.into_iter().map(|(row, _)| row).collect::<Vec<_>>()
        };

        assert_eq!(matched("!im"), ["!im"]);
        assert_eq!(matched("^im$"), ["^im$"]);
        assert_eq!(matched("'im"), ["'im"]);
    }

    fn matched(query: &str, haystack: &str) -> Option<Vec<u32>> {
        let mut out = Vec::new();
        indices_of(query, haystack, &mut out).then_some(out)
    }

    /// The haystacks that `query` keeps.
    fn kept<'a>(query: &str, haystacks: &[&'a str]) -> Vec<&'a str> {
        let rows = haystacks.iter().map(|&haystack| ((), haystack));
        let matches = match_and_rank(query, rows).expect("a query");
        matches.iter().map(|m| m.haystack).collect()
    }

    /// A painter colors the chars at the indices of a match, so each char in
    /// front of the match counts, a mark and the parts of an emoji as well.
    #[test]
    fn a_match_behind_a_mark_is_given_by_its_chars() {
        assert_eq!(
            [
                "\u{e9} val",
                "e\u{301} val",
                "\u{65e5}e\u{301} val",
                "\u{1f468}\u{200d}\u{1f469} val",
                "e\r\n val",
            ]
            .map(|haystack| matched("val", haystack)),
            [2, 3, 4, 4, 4].map(|start| Some(vec![start, start + 1, start + 2])),
        );
    }

    /// A painter that cuts a row into pieces at its matches keeps the accent over
    /// its letter, in the color of the match.
    #[test]
    fn a_matched_letter_takes_its_marks_along() {
        assert_eq!(
            [
                matched("cafe", "cafe\u{301}s"),
                matched("d", "\u{65e5}d\u{323}\u{307}x"),
            ],
            [Some(vec![0, 1, 2, 3, 4]), Some(vec![1, 2, 3])],
        );
    }

    /// Each of the passes finds the word of an exact query, whatever else the
    /// text holds.
    #[test]
    fn a_mark_parts_no_word_of_an_exact_query() {
        let haystacks = [
            "cafe\u{301}s",
            "e\u{301} cafe\u{301}s",
            "\u{65e5}cafe\u{301}s.rs",
        ];
        let rows = || haystacks.into_iter().enumerate();

        let mut indexed = match_and_rank("'cafes", rows()).expect("a query");
        let chars: Vec<_> = indexed.iter().map(|m| m.matched_indices.clone()).collect();
        assert_eq!(chars, [0..6, 3..9, 1..7].map(Vec::from_iter));

        sort_ranked(&mut indexed);
        let ranked = rank_indexing_best("'cafes", rows(), 3).expect("a query");
        assert_eq!(shape(&ranked.matches), shape(&indexed));

        let scored = score_only(&parse_query("'cafes").expect("a query"), rows());
        assert_eq!(scored.len(), 3);
    }

    /// A match in a file's name gets its bonus behind a folder with marks, and
    /// one in such a folder gets none.
    #[test]
    fn a_mark_in_a_folder_moves_no_bonus() {
        let score = |path: String| {
            let ranked = match_and_rank("lib", [((), path.as_str())]).expect("a query");
            ranked[0].score
        };
        let scores = |mark: &str| {
            [
                score(format!("\u{65e5}e{mark}/lib")),
                score(format!("{}lib/x", format!("e{mark}").repeat(4))),
            ]
        };

        assert_eq!(scores("\u{301}"), scores(""));
    }

    /// A capital letter makes a query respect case, and its anchors hold as they do
    /// without one.
    #[test]
    fn an_anchored_query_with_a_capital_letter_finds_its_word() {
        let files = ["README.md", "docs/README.md", "state/Cargo.toml"];

        assert_eq!(
            ["^README", "!^README", "Cargo.toml$", "^README.md$"].map(|query| kept(query, &files)),
            [
                vec!["README.md"],
                vec!["docs/README.md", "state/Cargo.toml"],
                vec!["state/Cargo.toml"],
                vec!["README.md"],
            ],
        );
    }

    /// An accented letter is found by the letter without its marks, in either case
    /// and with two marks, and by no other letter.
    #[test]
    fn a_query_without_accents_finds_accented_letters() {
        let files = [
            "\u{10c}esky",
            "Vi\u{1ec7}t",
            "\u{141}\u{f3}d\u{17a}",
            "\u{1e0d}",
        ];

        assert_eq!(
            ["cesky", "Cesky", "viet", "lodz", "d", "i"].map(|query| kept(query, &files)),
            [
                vec!["\u{10c}esky"],
                vec!["\u{10c}esky"],
                vec!["Vi\u{1ec7}t"],
                vec!["\u{141}\u{f3}d\u{17a}"],
                vec!["\u{141}\u{f3}d\u{17a}", "\u{1e0d}"],
                vec!["Vi\u{1ec7}t"],
            ],
        );
    }

    /// File names from macOS hold an accent as a char of its own, and a keyboard
    /// gives it as part of its letter.
    #[test]
    fn an_accent_matches_in_either_spelling() {
        let names = ["caf\u{e9}s.rs", "cafe\u{301}s.rs", "cafe\u{e4}.rs"];

        for (query, last) in [
            ("caf\u{e9}", None),
            ("cafe\u{301}", None),
            ("cafe", Some(4)),
        ] {
            let found = [Some(4), Some(5), last].map(|chars| Some((0..chars?).collect()));
            assert_eq!(
                names.map(|name| matched(query, name)),
                found,
                "{query:?} should find the names with its letters",
            );

            let typed = parse_literal(query).expect("a literal");
            assert_eq!(
                names.map(|name| !score_only(&typed, [((), name)]).is_empty()),
                found.map(|chars| chars.is_some()),
                "{query:?} should complete to the names it finds",
            );
        }
    }

    /// Every Latin letter that Unicode takes apart into an ASCII letter and marks
    /// is found by that letter and by itself.
    #[test]
    fn each_accented_letter_matches_in_either_spelling() {
        for letter in '\u{80}'..='\u{2fff}' {
            let apart: String = letter.nfd().collect();
            let bare = apart.get(..1);
            let Some(bare) = bare.filter(|bare| bare.starts_with(char::is_alphabetic)) else {
                continue;
            };

            let whole = letter.to_string();
            let names = [whole.as_str(), &apart];
            for query in [whole.as_str(), &apart, bare] {
                assert_eq!(kept(query, &names), names, "{query:?} should find both");
            }
        }
    }

    /// A mark over an `x` and those of a keycap go into no char, the chars of flags
    /// pair up, and a syllable can come in its parts.
    #[test]
    fn a_pasted_name_finds_its_file() {
        for name in [
            "x\u{304}.md",
            "1\u{fe0f}\u{20e3}.md",
            "\u{1f1e9}\u{1f1ea}\u{1f1eb}\u{1f1f7}.md",
            "\u{1112}\u{1161}\u{11ab}.md",
        ] {
            let chars = name.chars().count() as u32;
            assert_eq!(matched(name, name), Some((0..chars).collect()), "{name:?}");
        }
    }

    #[test]
    fn an_exact_query_finds_a_word_at_the_end_of_a_non_ascii_text() {
        assert_eq!(matched("'md", "docs/\u{65e5}\u{672c}.md"), Some(vec![8, 9]));
    }

    /// A word is found wherever it stands and in either case, whatever chars it
    /// starts with.
    #[test]
    fn an_exact_query_finds_a_word_that_starts_with_no_letter() {
        let files = ["pkg/__init__.py", "a/___init__", "data/10K", "pkg/init.py"];

        assert_eq!(
            ["'__init__", "!__init__", "'10k"].map(|query| kept(query, &files)),
            [
                vec!["pkg/__init__.py", "a/___init__"],
                vec!["data/10K", "pkg/init.py"],
                vec!["data/10K"],
            ],
        );
    }

    /// A backslash makes a space part of the word. In front of any other char, and
    /// at the end, it is a char of the word itself.
    #[test]
    fn a_backslash_in_a_non_ascii_word_escapes_only_a_space() {
        let files = ["\u{65e5} x", "\u{65e5}\\x", "\u{65e5}\\", "\u{65e5}x"];

        assert_eq!(
            ["\u{65e5}\\ x", "\u{65e5}\\x", "\u{65e5}\\"].map(|query| kept(query, &files)),
            [
                vec!["\u{65e5} x"],
                vec!["\u{65e5}\\x"],
                vec!["\u{65e5}\\x", "\u{65e5}\\"],
            ],
        );
    }

    /// Of two places of a word, the one behind a space scores higher, whether the
    /// text is ASCII or not.
    #[test]
    fn a_word_is_placed_in_a_non_ascii_text_as_in_an_ascii_one() {
        let placed = |text: &str| {
            ["M", "'Ma"].map(|query| {
                let ranked = match_and_rank(query, [((), text)]).expect("a query");
                (ranked[0].matched_indices.clone(), ranked[0].score)
            })
        };

        let non_ascii = placed("\u{44f}Ma Ma");
        assert_eq!(non_ascii, placed("xMa Ma"));
        assert_eq!(non_ascii.map(|(place, _)| place), [vec![4], vec![4, 5]]);
    }

    #[test]
    fn match_and_rank_with_no_query_returns_none() {
        let items = vec![(0usize, "foo.rs")];
        assert!(match_and_rank("", items).is_none());
    }

    /// Skipping the traceback drops the two bonuses with it, and what a caller
    /// gives up has to stop there. A single-atom query over haystacks holding
    /// no path keeps both the same candidates and the same order.
    #[test]
    fn score_only_ranks_a_pathless_single_atom_query_as_the_bonuses_would() {
        let labels = [
            "apply_theme",
            "a_pretty_pear",
            "zebra_handler",
            "app",
            "unrelated",
        ];
        let pairs = || labels.iter().copied().enumerate();

        let order = |mut scored: Vec<(usize, u32)>| {
            scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| labels[a.0].cmp(labels[b.0])));
            scored
                .into_iter()
                .map(|(idx, _)| labels[idx])
                .collect::<Vec<_>>()
        };

        let bonused = match_and_rank("app", pairs()).expect("a real query");
        let raw = score_only(&parse_query("app").expect("a real query"), pairs());

        assert_eq!(
            order(bonused.iter().map(|m| (m.item, m.score)).collect()),
            order(raw.clone()),
            "the substitution has to leave completion's ordering alone"
        );
        assert_eq!(
            raw.iter().map(|&(idx, _)| labels[idx]).collect::<Vec<_>>(),
            bonused.iter().map(|m| labels[m.item]).collect::<Vec<_>>(),
            "and reject exactly what the bonused pass rejects"
        );
    }

    /// The bonuses are gone, not reimplemented. A haystack whose every matched
    /// character sits in the basename earns the flat 50 from the bonused pass
    /// and nothing from this one.
    #[test]
    fn score_only_withholds_the_bonuses_the_indices_pay_for() {
        let items = [(0usize, "src/apply.rs")];

        let bonused = match_and_rank("app", items).expect("a real query");
        let raw = score_only(&parse_query("app").expect("a real query"), items);

        assert_eq!(bonused.len(), 1);
        assert_eq!(raw.len(), 1);
        assert_eq!(bonused[0].score, raw[0].1.saturating_mul(5) / 4 + 50);
    }

    /// The index buffers are reused across candidates, so a candidate that
    /// records indices for one atom and then fails on a later one leaves them
    /// behind. What it left must not reach the candidate after it.
    #[test]
    fn a_rejected_candidate_leaves_nothing_behind_for_the_next() {
        let after_partial =
            match_and_rank("foo bar", vec![(0usize, "foo zzz"), (1usize, "xfoo bar")])
                .expect("query has atoms");
        let alone = match_and_rank("foo bar", vec![(1usize, "xfoo bar")]).expect("query has atoms");

        assert_eq!(after_partial.len(), 1, "only the second candidate matches");
        assert_eq!(after_partial[0].item, 1);
        assert_eq!(
            after_partial[0].matched_indices, alone[0].matched_indices,
            "the rejected candidate's indices must not survive into this one",
        );
        assert_eq!(
            after_partial[0].score, alone[0].score,
            "and its score must be the same as if it were scored on its own",
        );
    }

    #[test]
    fn match_and_rank_returns_matched_indices_sorted_and_deduped() {
        let items = vec![(0usize, "foo.rs")];
        let results = match_and_rank("foo", items).expect("query has atoms");
        assert_eq!(results.len(), 1);
        let m = &results[0];
        assert!(!m.matched_indices.is_empty());
        let mut sorted = m.matched_indices.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(m.matched_indices, sorted);
    }

    #[test]
    fn match_and_rank_filters_non_matches() {
        let items = vec![(0usize, "foo.rs"), (1usize, "bar.rs")];
        let results = match_and_rank("foo", items).expect("query has atoms");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].item, 0);
    }

    #[test]
    fn match_and_rank_smart_case_lowercase_query_is_insensitive() {
        let items = vec![(0usize, "Foo.rs")];
        let results = match_and_rank("foo", items).expect("query has atoms");
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn match_and_rank_smart_case_uppercase_query_is_sensitive() {
        let items = vec![(0usize, "Foo.rs"), (1usize, "foo.rs")];
        let results = match_and_rank("F", items).expect("query has atoms");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].item, 0);
    }

    #[test]
    fn match_and_rank_multi_token_matches_in_either_order() {
        let items = vec![(0usize, "src/foo.rs")];
        let forward = match_and_rank(".rs foo", items.clone()).expect("query has atoms");
        let reverse = match_and_rank("foo .rs", items).expect("query has atoms");
        assert_eq!(forward.len(), 1);
        assert_eq!(reverse.len(), 1);
    }

    #[test]
    fn match_and_rank_in_order_query_outscores_reversed() {
        let items = vec![(0usize, "src/foo.rs")];
        let in_order = match_and_rank("foo .rs", items.clone()).expect("query has atoms");
        let reversed = match_and_rank(".rs foo", items).expect("query has atoms");
        assert_eq!(in_order.len(), 1);
        assert_eq!(reversed.len(), 1);
        assert!(
            in_order[0].score > reversed[0].score,
            "expected in-order score {} > reversed score {}",
            in_order[0].score,
            reversed[0].score,
        );
    }

    #[test]
    fn match_and_rank_single_atom_receives_in_order_bonus() {
        // Query that matches as a single atom should still get the
        // bonus; the order check vacuously holds for one atom.
        let items = vec![(0usize, "foo.rs")];
        let bonus = match_and_rank("foo", items).expect("query has atoms");
        assert_eq!(bonus.len(), 1);
        assert!(bonus[0].score > 0);
    }

    #[test]
    fn match_and_rank_basename_match_outscores_directory_prefix() {
        let items = vec![(0usize, "src/foo.rs"), (1usize, "foo_helpers/util.rs")];
        let results = match_and_rank("foo", items).expect("query has atoms");
        assert_eq!(results.len(), 2);
        let basename = results
            .iter()
            .find(|m| m.item == 0)
            .expect("src/foo.rs in results");
        let prefix = results
            .iter()
            .find(|m| m.item == 1)
            .expect("foo_helpers/util.rs in results");
        assert!(
            basename.score > prefix.score,
            "expected basename score {} > directory-prefix score {}",
            basename.score,
            prefix.score,
        );
    }

    #[test]
    fn match_and_rank_basename_bonus_skips_when_match_crosses_slash() {
        // `srf` matches `s` `r` `f` at indices 0, 1, 4 in `src/foo.rs`.
        // 0 and 1 are at-or-before the slash (index 3), so the bonus
        // must not fire.
        let items = vec![(0usize, "src/foo.rs")];
        let with = match_and_rank("srf", items.clone()).expect("query has atoms");
        let basename_only = match_and_rank("foo", items).expect("query has atoms");
        // Sanity check both queries match the same haystack so we can
        // compare scoring shape: the basename-only query should be
        // strictly higher because it earns the +50 bonus.
        assert_eq!(with.len(), 1);
        assert_eq!(basename_only.len(), 1);
        assert!(
            basename_only[0].score > with[0].score,
            "basename-only score {} should exceed crossing score {}",
            basename_only[0].score,
            with[0].score,
        );
    }

    #[test]
    fn match_and_rank_basename_bonus_applies_to_no_slash_haystacks() {
        // Action-name-style haystacks (no slash) should receive the
        // bonus trivially, since "every match is in the basename"
        // is vacuously true.
        let items = vec![(0usize, "QuitAll")];
        let results = match_and_rank("quit", items).expect("query has atoms");
        assert_eq!(results.len(), 1);
        assert!(results[0].score > 0);
    }

    fn haystacks() -> Vec<String> {
        let mut out = Vec::new();
        for dir in ["src", "srv", "tests/deep"] {
            for stem in ["main", "lib", "loader", "read_me"] {
                for ext in ["rs", "md"] {
                    out.push(format!("{dir}/{stem}.{ext}"));
                }
            }
        }
        out
    }

    fn as_rows(haystacks: &[String]) -> Vec<(usize, &str)> {
        haystacks
            .iter()
            .enumerate()
            .map(|(i, h)| (i, h.as_str()))
            .collect()
    }

    fn shape(matches: &[RankedMatch<'_, usize>]) -> Vec<(usize, u32, Vec<u32>)> {
        matches
            .iter()
            .map(|m| (m.item, m.score, m.matched_indices.clone()))
            .collect()
    }

    #[test]
    fn indexing_every_row_ranks_as_the_unbounded_path_does() {
        let haystacks = haystacks();

        for query in ["ma", "main rs", "^src", "'lib", "read me"] {
            let mut unbounded =
                match_and_rank(query, as_rows(&haystacks)).expect("the query has atoms");
            sort_ranked(&mut unbounded);

            let capped = rank_indexing_best(query, as_rows(&haystacks), usize::MAX)
                .expect("the query has atoms");

            assert_eq!(
                capped.indexed,
                unbounded.len(),
                "every match is indexed for {query:?}"
            );
            assert_eq!(
                shape(&capped.matches),
                shape(&unbounded),
                "ranking or highlights differ for {query:?}"
            );
        }
    }

    #[test]
    fn the_block_leads_the_list_and_carries_the_bonuses() {
        // One row whose basename is the query outright, buried among many that
        // match it only as scattered characters across a directory prefix.
        let mut haystacks: Vec<String> = (0..600).map(|i| format!("m{i:04}/a-i-n/x.rs")).collect();
        haystacks.push("other/main.rs".to_string());

        let ranked =
            rank_indexing_best("main", as_rows(&haystacks), 512).expect("the query has atoms");

        assert_eq!(ranked.indexed, 512, "the block caps at what was asked for");
        assert_eq!(
            ranked.matches[0].item,
            haystacks.len() - 1,
            "the basename match leads, so the bonuses reached it"
        );
        assert!(
            !ranked.matches[0].matched_indices.is_empty(),
            "and it carries its offsets"
        );
        assert!(
            ranked.matches[512..]
                .iter()
                .all(|m| m.matched_indices.is_empty()),
            "rows past the block carry none"
        );
    }

    #[test]
    fn the_block_is_reordered_once_its_bonuses_are_known() {
        // The directory match scores better on the raw pass, matching at the
        // very start, but only the basename match earns the basename bonus, so
        // knowing the indices reverses them.
        let haystacks = ["abc/z.rs".to_string(), "z/qabc.rs".to_string()];

        let bonused: Vec<u32> = as_rows(&haystacks)
            .into_iter()
            .map(|(_, h)| {
                let mut one = match_and_rank("abc", std::iter::once((0usize, h)))
                    .expect("the query has atoms");
                one.pop().expect("both match").score
            })
            .collect();
        assert!(
            bonused[1] > bonused[0],
            "the basename match wins on bonused score, which is the order to reach"
        );

        let ranked =
            rank_indexing_best("abc", as_rows(&haystacks), 512).expect("the query has atoms");
        assert_eq!(
            ranked.matches[0].item, 1,
            "the block is ranked on its bonused scores, not the raw ones it was chosen by"
        );
    }

    #[test]
    fn a_row_past_the_block_derives_the_offsets_it_would_have_stored() {
        let haystacks = haystacks();
        let ranked = rank_indexing_best("ma", as_rows(&haystacks), 1).expect("the query has atoms");

        let past = &ranked.matches[1];
        assert!(
            past.matched_indices.is_empty(),
            "the fixture has to reach past the block"
        );

        let mut derived = Vec::new();
        assert!(indices_of("ma", past.haystack, &mut derived));

        let mut unbounded = match_and_rank("ma", std::iter::once((0usize, past.haystack)))
            .expect("the query has atoms");
        let stored = unbounded.pop().expect("the row matches").matched_indices;

        assert_eq!(
            derived, stored,
            "deriving late gives what indexing early would"
        );
    }

    /// The block holds the best rows in order, and the tail holds the rest.
    ///
    /// A partition names the block without ordering anything else, so the
    /// property worth pinning is two-sided. The block must be the same rows a
    /// full sort puts in front, in the same order, and no match may go missing
    /// into the tail the partition leaves behind it.
    #[test]
    fn the_block_is_the_best_rows_and_the_tail_is_the_rest() {
        let haystacks: Vec<String> = (0..2_000).map(|i| format!("src/mod_{i}.rs")).collect();

        for (query, block) in [("mod", 1), ("m r", 32), ("^src", 511), ("rs", 100)] {
            let mut sorted = match_and_rank(query, as_rows(&haystacks)).expect("atoms");
            sort_ranked(&mut sorted);
            assert!(
                sorted.len() > block,
                "the query must match more rows than the block holds, got {}",
                sorted.len(),
            );

            let ranked = rank_indexing_best(query, as_rows(&haystacks), block).expect("atoms");
            assert_eq!(ranked.indexed, block, "the block is full for {query:?}");
            assert_eq!(
                shape(&ranked.matches[..block]),
                shape(&sorted[..block]),
                "the block leads with the same rows a full sort does for {query:?}",
            );

            let mut kept: Vec<usize> = ranked.matches.iter().map(|m| m.item).collect();
            let mut all: Vec<usize> = sorted.iter().map(|m| m.item).collect();
            kept.sort_unstable();
            all.sort_unstable();
            assert_eq!(
                kept, all,
                "and the tail keeps every other match for {query:?}",
            );
        }
    }
}
