//! Unchanged-region preprocessing for the structural diff.
//!
//! Difftastic's diff is Dijkstra over an edit graph; the search space is
//! enormous on real files, so before running the search a preprocessing
//! pass tags every node that is *trivially* unchanged. The preprocessing
//! cost is `O(n)` (plus a histogram diff over top-level [`ContentId`]s
//! that runs in `O(n+m)` memory); the savings are substantial because
//! the Dijkstra walk only sees the novel regions.
//!
//! Over each list of children, three steps:
//!
//! 1. **Shrink at endpoints.** Walk both sides from the front, pairing children with matching
//!    `ContentId`, and stop on the first mismatch. Repeat from the back. The matched ranges are
//!    tagged [`ChangeKind::Unchanged`] recursively.
//!
//! 2. **LCS anchors.** Over the remaining middle, diff child `ContentId`s to recover the matched
//!    subsequence. Each match is an anchor, marked unchanged along with its subtree. In a middle
//!    whose two node counts multiply to at most 2,000, a matched atom anchors nothing and stays in
//!    its section, so one shared operator or comma does not split a small edit apart.
//!
//! 3. **Emit sections.** The unmatched run between two consecutive anchors is a changed section. A
//!    lone same-kind list on each side recurses into its children instead, so a small edit inside a
//!    container drills down to its changed statement. A list that holds its counterpart whole stays
//!    one section, because the search aligns a wrap or an unwrap and recursing would pair the
//!    wrapper's delimiters with the wrapped list's. A longer run first peels each pair at its ends
//!    that shares at least four subtrees unique on their own side. A middle too large to search
//!    whole then pairs its members by the equal subtrees they share. Each peeled or shared pair
//!    recurses the same way, and every other non-empty run is a section. A run with members on one
//!    side only moves onto the later copy when that copy repeats the members before it, as
//!    [`repeat_shift`] describes. The move re-pairs the closing anchor or the suffix pairs that
//!    follow the run, so those stay unmarked.
//!
//! After this pass, every node carries a [`ChangeKind`] in a side [`ChangeMap`], and the changed
//! sections are collected in [`PreprocessResult::sections`]. The Dijkstra search then runs over one
//! section at a time rather than the whole file.
//!
//! The pass follows `split_unchanged` in `references/difftastic/src/diff/unchanged.rs`, but
//! sibling matching runs imara-diff's histogram over child [`ContentId`]s rather than `wu_diff`.
//! The peel is `split_mostly_unchanged_toplevel`, which difftastic applies to the top level alone
//! and this pass applies to every run. The pairing is the bottom-up phase of
//! `references/omnidiff/src/diff/solve_bottom_up_propagation.rs`, applied to one sibling run.

use super::{
    Side,
    arena::{Syntax, SyntaxArena, SyntaxId},
    content_id::ContentId,
    fx::FxBuildHasher,
    graph,
    moves::MAX_AMBIGUITY,
};
use imara_diff::{Algorithm, Diff, InternedInput, Interner};
use smallvec::SmallVec;
use std::{
    cell::OnceCell,
    collections::{HashMap, HashSet},
};

/// The product of a middle's node counts, lhs times rhs, at or under which a
/// matched atom anchors no split.
///
/// One shared atom splits a small edit apart. The `||` of an edited
/// left-nested chain splits `[a, ||, b]` against `[x || b, ||, c]` into
/// sections that pair `a` with `x || b` and `b` with `c`, so the two `b` land
/// in different sections and the search marks each one novel. Inside its
/// section, the atom pairs wherever the search finds the cheapest alignment. A
/// chain that only grew holds the old chain whole, so it stays one section and
/// never reaches the anchors.
///
/// The bound is a product because the search costs about two vertices per node
/// of the product, as [`PAIRING_THRESHOLD`] records. So a middle at the budget
/// searches about 4,000 vertices, a few milliseconds. A large middle needs its
/// atoms. With no budget, the comma between two changed top-level pairs of
/// json-ipfs-ipfs-desktop-only-update-version-strings stops splitting them, and
/// one section of 198,000 nodes a side passes the vertex cap.
///
/// A reordered list pays for the rule. In `{a::B, C, D}` against `{D, C, a::B}`,
/// the search keeps the larger `a::B` and marks `C` and the commas, where the
/// anchors kept `C` and the commas and marked the two names that moved.
const ATOM_ANCHOR_BUDGET: u64 = 2_000;

/// The count of subtrees, each unique on its own side, that two unmatched
/// sibling lists must share to recurse as a pair before the search.
///
/// The value is difftastic's. A unique subtree that both lists hold is a
/// landmark that pins them together, and four of them separate a list that
/// kept most of its body from two lists that share only boilerplate.
const MOSTLY_UNCHANGED_MIN_COMMON_CHILDREN: usize = 4;

/// The atom leaves that the second child of two lists must hold for the lists
/// to pair by their head before the search.
///
/// A head of one token names nothing about the body that follows it. Two `fn`
/// items of one name, or two `let` statements of one name, share such a head,
/// and the count of shared subtrees still decides for them.
const SAME_HEAD_MIN_LEAVES: u32 = 3;

/// The product of a run's node counts, lhs times rhs, above which the run pairs
/// its members by shared content before the search.
///
/// The search costs about two vertices per node of the product and about one
/// microsecond per vertex. Over the fixture corpus, a product of 15,000 took
/// 29,000 vertices and 10 ms, 60,000 took 82,000 and 34 ms, and 151,000 took
/// 334,000 and 190 ms. A run under the threshold therefore searches whole near
/// 100 ms and keeps the optimal alignment. A larger run grows toward
/// [`super::dijkstra::DEFAULT_GRAPH_LIMIT`], where the search gives up on the
/// whole section.
const PAIRING_THRESHOLD: u64 = 50_000;

/// The atom leaves a subtree needs to weigh in [`pair_by_shared_content`], so a
/// `;` or a `)` that every member holds weighs nothing.
const PAIRING_MIN_LEAVES: u32 = 3;

/// What the preprocessing pass concluded about a node. The diff search
/// only walks `Pending` nodes; `Unchanged` and `Moved` are terminal tags
/// that downstream passes respect as already-paired.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    /// Bytes are byte-for-byte unchanged on the other side, in the same
    /// relative position. Paired by either the shrink-from-endpoints pass,
    /// the LCS-over-siblings pass, or the Dijkstra search.
    Unchanged,
    /// Preprocessing was unable to pair this node; the diff algorithm
    /// (or a later pass like [`super::moves::find_moves`]) must decide.
    Pending,
    /// Bytes are byte-for-byte equal on the other side but at a different
    /// relative position. Paired by the post-Dijkstra move pass; the
    /// provenance metadata lives in a side table owned by that pass.
    Moved,
}

/// Side-table mapping [`SyntaxId`] -> [`ChangeKind`]. Backed by a dense
/// `Vec` indexed by [`SyntaxId`] for O(1) access with no hashing.
#[derive(Clone, Debug, Default)]
pub struct ChangeMap {
    data: Vec<ChangeKind>,
}

impl ChangeMap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_len(n: usize) -> Self {
        Self {
            data: vec![ChangeKind::Pending; n],
        }
    }

    pub fn get(&self, id: SyntaxId) -> ChangeKind {
        self.data.get(id.0).copied().unwrap_or(ChangeKind::Pending)
    }

    pub fn mark(&mut self, id: SyntaxId, kind: ChangeKind) {
        if id.0 >= self.data.len() {
            self.data.resize(id.0 + 1, ChangeKind::Pending);
        }
        self.data[id.0] = kind;
    }

    pub fn len(&self) -> usize {
        self.data.len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
}

/// Result of [`mark_unchanged`]. Holds one [`ChangeMap`] per side plus the
/// changed sections the caller runs the Dijkstra search over.
///
/// A section is a `(lhs_run, rhs_run)` pair of consecutive unmatched children
/// between two unchanged anchors. The search runs per section rather than over
/// the whole file, so a small edit only explores its own region. A section
/// empty on one side is a pure insertion or deletion the caller leaves for the
/// change collector.
#[derive(Clone, Debug, Default)]
pub struct PreprocessResult {
    pub lhs_changes: ChangeMap,
    pub rhs_changes: ChangeMap,
    pub sections: Vec<(Vec<SyntaxId>, Vec<SyntaxId>)>,
    /// The `(lhs, rhs)` node pairs matched whole, each a subtree equal on both
    /// sides.
    ///
    /// The change maps say which nodes are unchanged but not what each one
    /// matched, which a consumer aligning the two sides by content needs.
    pub pairs: Vec<(SyntaxId, SyntaxId)>,
    /// The `(lhs, rhs)` list pairs the pass recursed into, each two lists of
    /// one kind that differ, whose children it paired against each other.
    ///
    /// They stay apart from [`Self::pairs`], because only a pair matched whole
    /// pairs its children one for one. A consumer that climbs from a matched
    /// token through the structure around it reads both.
    pub entered: Vec<(SyntaxId, SyntaxId)>,
}

/// How many times each content id occurs in one arena.
type IdCounts = HashMap<ContentId, u32, FxBuildHasher>;

/// The node count and the atom leaf count of each subtree of one arena, as
/// [`SyntaxArena::subtree_counts`] gives them.
type SubtreeCounts = Vec<(u32, u32)>;

/// The facts about both arenas that the anchor and run handling read, lhs
/// first.
///
/// Each table forms on its first read, once per [`mark_unchanged`]. A diff
/// whose runs all pair one to one never pays for the hashing pass over both
/// arenas.
#[derive(Default)]
struct ArenaFacts {
    /// The occurrences of each content id, which tell
    /// [`is_mostly_unchanged_pair`] which subtrees are unique on their side.
    ///
    /// It takes a hash per node, and only a run with members on both sides and
    /// two or more on one side reads it.
    ids: OnceCell<(IdCounts, IdCounts)>,
    /// The node and atom leaf counts of each subtree.
    ///
    /// They size a middle for [`ATOM_ANCHOR_BUDGET`] and a run for
    /// [`PAIRING_THRESHOLD`], weigh what [`pair_by_shared_content`] finds, and
    /// bound the walk of [`wraps`]. Every run of one member per side reads
    /// them, so nearly every diff builds them, in one pass with no hashing.
    sizes: OnceCell<(SubtreeCounts, SubtreeCounts)>,
}

impl ArenaFacts {
    fn ids(&self, lhs_arena: &SyntaxArena, rhs_arena: &SyntaxArena) -> &(IdCounts, IdCounts) {
        self.ids
            .get_or_init(|| (count_ids(lhs_arena), count_ids(rhs_arena)))
    }

    fn sizes(
        &self,
        lhs_arena: &SyntaxArena,
        rhs_arena: &SyntaxArena,
    ) -> &(SubtreeCounts, SubtreeCounts) {
        self.sizes
            .get_or_init(|| (lhs_arena.subtree_counts(), rhs_arena.subtree_counts()))
    }
}

/// Run the three-phase preprocessing pass on `(lhs_root, rhs_root)`,
/// returning a [`PreprocessResult`] that tags every node either
/// [`ChangeKind::Unchanged`] or [`ChangeKind::Pending`].
pub fn mark_unchanged(
    lhs_arena: &SyntaxArena,
    lhs_root: SyntaxId,
    rhs_arena: &SyntaxArena,
    rhs_root: SyntaxId,
) -> PreprocessResult {
    let mut result = PreprocessResult {
        lhs_changes: ChangeMap::with_len(lhs_arena.len()),
        rhs_changes: ChangeMap::with_len(rhs_arena.len()),
        sections: Vec::new(),
        pairs: Vec::new(),
        entered: Vec::new(),
    };

    // Top-level: roots are always lists in practice (they wrap the
    // whole document). If they share content_ids, every descendant is
    // unchanged and we can return early.
    if lhs_arena.get(lhs_root).content_id() == rhs_arena.get(rhs_root).content_id() {
        match_subtrees(lhs_arena, rhs_arena, lhs_root, rhs_root, &mut result);
        return result;
    }

    // The roots differ structurally. Compare their children.
    let lhs_children = list_children(lhs_arena, lhs_root);
    let rhs_children = list_children(rhs_arena, rhs_root);
    pair_children(
        lhs_arena,
        rhs_arena,
        &lhs_children,
        &rhs_children,
        &ArenaFacts::default(),
        &mut result,
    );

    result
}

/// Pair two child lists via shrink-then-LCS, marking matched subtrees
/// [`ChangeKind::Unchanged`] and collecting the changed runs between anchors
/// into `out.sections`.
///
/// A run with members on one side only moves onto a later copy when
/// [`repeat_shift`] accepts the move, and [`emit_shifted`] emits a moved run.
///
/// The unmatched run between two consecutive anchors is a changed section. A
/// run of exactly one same-kind [`Syntax::List`] on each side recurses into
/// its children instead, so a small edit inside a container drills down to the
/// changed statement rather than emitting the whole container. Such a pair in
/// which one list holds the other whole stays one section, as [`emit_pair`]
/// describes. A longer run first peels the mostly unchanged pairs at its ends,
/// and a large middle pairs its members by shared content, as [`emit_run`]
/// describes. Every other non-empty run goes to `out.sections` for the
/// per-section Dijkstra search.
fn pair_children(
    lhs_arena: &SyntaxArena,
    rhs_arena: &SyntaxArena,
    lhs: &[SyntaxId],
    rhs: &[SyntaxId],
    facts: &ArenaFacts,
    out: &mut PreprocessResult,
) {
    // Phase 1a: shrink common prefix.
    let mut prefix = 0usize;
    while prefix < lhs.len()
        && prefix < rhs.len()
        && lhs_arena.get(lhs[prefix]).content_id() == rhs_arena.get(rhs[prefix]).content_id()
    {
        match_subtrees(lhs_arena, rhs_arena, lhs[prefix], rhs[prefix], out);
        prefix += 1;
    }

    // Phase 1b: shrink common suffix. The pairs are marked only once phase 3
    // decides how many of them stay.
    let mut suffix = 0usize;
    while prefix + suffix < lhs.len()
        && prefix + suffix < rhs.len()
        && lhs_arena.get(lhs[lhs.len() - 1 - suffix]).content_id()
            == rhs_arena.get(rhs[rhs.len() - 1 - suffix]).content_id()
    {
        suffix += 1;
    }

    let lhs_mid = &lhs[prefix..lhs.len() - suffix];
    let rhs_mid = &rhs[prefix..rhs.len() - suffix];

    // Phase 2: LCS anchors over the middle. Matched pairs are byte-for-byte
    // equal. Phase 3 marks each one once the run before it is decided, since a
    // moved run re-pairs the anchor that closes it.
    let anchors = if !lhs_mid.is_empty() && !rhs_mid.is_empty() {
        let pairs = lcs_pairs(lhs_arena, rhs_arena, lhs_mid, rhs_mid);
        splitting_anchors(lhs_arena, rhs_arena, lhs_mid, rhs_mid, pairs, facts)
    } else {
        Vec::new()
    };

    // Phase 3: each unmatched run between consecutive anchors (and before the
    // first / after the last) goes to emit_run, or to emit_shifted when it
    // moves onto a later copy. A sentinel anchor past the end of both middles
    // closes the final run, which the suffix pairs follow.
    let mut lhs_cursor = 0usize;
    let mut rhs_cursor = 0usize;
    let mut suffix_undone = 0;
    let boundaries = anchors
        .iter()
        .copied()
        .chain(std::iter::once((lhs_mid.len(), rhs_mid.len())));
    for (lhs_anchor, rhs_anchor) in boundaries {
        let lhs_run = &lhs_mid[lhs_cursor..lhs_anchor];
        let rhs_run = &rhs_mid[rhs_cursor..rhs_anchor];
        let anchor =
            (lhs_anchor < lhs_mid.len()).then(|| (lhs_mid[lhs_anchor], rhs_mid[rhs_anchor]));
        let after = match anchor {
            None => suffix,
            Some((lhs_id, _)) if matches!(lhs_arena.get(lhs_id), Syntax::List(_)) => 1,
            Some(_) => 0,
        };

        let shift = OneSidedRun::new(
            (prefix + lhs_cursor, prefix + rhs_cursor),
            (lhs_run.len(), rhs_run.len()),
            after,
        )
        .and_then(|run| {
            repeat_shift(lhs_arena, rhs_arena, lhs, rhs, run).map(|undone| (run, undone))
        });
        match shift {
            Some(shift) => emit_shifted(lhs_arena, rhs_arena, lhs, rhs, shift, facts, out),
            None => emit_run(lhs_arena, rhs_arena, lhs_run, rhs_run, facts, out),
        }

        let undone = shift.map_or(0, |(_, undone)| undone);
        match anchor {
            Some((lhs_id, rhs_id)) if undone == 0 => {
                match_subtrees(lhs_arena, rhs_arena, lhs_id, rhs_id, out);
            },
            Some(_) => {},
            None => suffix_undone = undone,
        }
        lhs_cursor = lhs_anchor + 1;
        rhs_cursor = rhs_anchor + 1;
    }

    for k in suffix_undone..suffix {
        let lhs_id = lhs[lhs.len() - suffix + k];
        let rhs_id = rhs[rhs.len() - suffix + k];
        match_subtrees(lhs_arena, rhs_arena, lhs_id, rhs_id, out);
    }
}

/// A run between two boundaries of [`pair_children`] that holds members on one
/// side only, with the pairs right behind it that match whole.
///
/// `fronts` gives, per side, the index in the full child list where the run
/// starts. On the empty side it is the index of the first member after the
/// gap. Pair `j` behind the run matches the empty side's member `j` places
/// after its front with the member `j` places after the run's end.
///
/// A move undoes at most the first `after` of those pairs. They are the suffix
/// pairs when the run closes the middles, and the closing anchor alone when
/// that anchor is a list. An atom anchor offers none. An atom re-pairs only
/// with an identical atom, so a move across it only rotates the run.
#[derive(Clone, Copy)]
struct OneSidedRun {
    side: Side,
    fronts: (usize, usize),
    len: usize,
    after: usize,
}

impl OneSidedRun {
    /// The run of `lens` members per side from `fronts`, or `None` unless
    /// exactly one side holds members.
    fn new(fronts: (usize, usize), lens: (usize, usize), after: usize) -> Option<Self> {
        let (side, len) = match lens {
            (0, 0) => return None,
            (0, len) => (Side::Rhs, len),
            (len, 0) => (Side::Lhs, len),
            _ => return None,
        };
        Some(Self {
            side,
            fronts,
            len,
            after,
        })
    }
}

/// How many of the pairs behind `run` to undo, so the run lands on the copy
/// that repeats the members before it, or `None` to leave the run in place.
///
/// The suffix shrink and the anchors pair equal members across a gap. When a
/// member was tweaked and a copy of it added after it, the old member pairs
/// with the far copy, so the tweak reads as added along with the front of the
/// copy. A reader sees the old member tweaked in place and the whole copy
/// added.
///
/// Each try undoes one more of the pairs behind the run, and fewer pairs than
/// the run holds. Each undone member of the empty side re-pairs with the run's
/// member at its offset from the front, which must be [`similar`]. The run
/// then moves as many places toward the back. A try scores the moved run's
/// members that are similar to the members right before it, member for
/// member, and a run with fewer members before it scores none.
///
/// The moved run ends with the copies of the undone members, and each copy
/// repeats the member that its original re-pairs with. Only the members in
/// front of the copies are evidence of a repeat. A try that undoes the whole
/// run has none, so a run of one member never moves. A deleted match arm is
/// similar to the arm after it, but that does not make the arm a copy.
///
/// The best try wins, the one that undoes fewest on a tie. It holds when at
/// least two thirds of its evidence members repeat, and when it scores more
/// than the run scores in place. In a list of members that all look alike,
/// such as a run of `push` calls, the run already repeats the members before
/// it, so new members inserted among them stay where they are.
///
/// A list of alike members also repeats at every distance, so a moved run in
/// it repeats its neighbors as well as its copy. The try therefore holds only
/// when more of its evidence members repeat the copy than repeat the member
/// right before them. Shell functions that call one tool with a few flags
/// changed form such a list. A block of a write and a flush does not, since
/// the write and the flush do not look alike.
fn repeat_shift(
    lhs_arena: &SyntaxArena,
    rhs_arena: &SyntaxArena,
    lhs: &[SyntaxId],
    rhs: &[SyntaxId],
    run: OneSidedRun,
) -> Option<usize> {
    let ((short_arena, short, gap), (long_arena, long, front)) = match run.side {
        Side::Rhs => (
            (lhs_arena, lhs, run.fronts.0),
            (rhs_arena, rhs, run.fronts.1),
        ),
        Side::Lhs => (
            (rhs_arena, rhs, run.fronts.1),
            (lhs_arena, lhs, run.fronts.0),
        ),
    };
    let len = run.len;
    let most = run.after.min(len.saturating_sub(1));
    if most == 0 || front + most < len {
        return None;
    }

    // The tries read only the run, the members before it, and the pairs behind
    // it, so the caches cover that span and not the whole list.
    let base = front.saturating_sub(len);
    let short_leaves: Vec<OnceCell<Vec<ContentId>>> = (0..most).map(|_| OnceCell::new()).collect();
    let long_leaves: Vec<OnceCell<Vec<ContentId>>> = (base..front + len + most)
        .map(|_| OnceCell::new())
        .collect();
    let short_at = |i: usize| Member {
        arena: short_arena,
        id: short[i],
        leaves: &short_leaves[i - gap],
    };
    let long_at = |i: usize| Member {
        arena: long_arena,
        id: long[i],
        leaves: &long_leaves[i - base],
    };

    let repeats = |start: usize| match start >= len {
        true => (0..len)
            .filter(|&i| similar(long_at(start + i), long_at(start - len + i)))
            .count(),
        false => 0,
    };
    let mut best: Option<(usize, usize)> = None;
    for undone in 1..=most {
        // Undone pair j always re-pairs the empty side's member j with the
        // run's member j, so a failed re-pair fails every later try too.
        let j = undone - 1;
        if !similar(short_at(gap + j), long_at(front + j)) {
            break;
        }
        // Most runs fail the first re-pair, so the score in place waits for it.
        let (score, _) = *best.get_or_insert_with(|| (repeats(front), 0));
        if score == len {
            break;
        }
        let moved = repeats(front + undone);
        if moved > score {
            best = Some((moved, undone));
        }
    }

    let (score, undone) = best?;
    if undone == 0 {
        return None;
    }
    let evidence = score - undone;
    let alike = (front + undone..front + len)
        .filter(|&i| similar(long_at(i), long_at(i - 1)))
        .count();
    (evidence * 3 >= (len - undone) * 2 && evidence > alike).then_some(undone)
}

/// Emit a run that [`repeat_shift`] moved, given with the count of pairs
/// behind it that the move undid.
///
/// Each undone pair's member on the empty side pairs with the run's member at
/// its offset from the front. An identical pair matches whole, and any other
/// pair goes to [`emit_pair`]. The moved run then becomes one section, empty
/// on the side that holds none of it.
fn emit_shifted(
    lhs_arena: &SyntaxArena,
    rhs_arena: &SyntaxArena,
    lhs: &[SyntaxId],
    rhs: &[SyntaxId],
    (run, undone): (OneSidedRun, usize),
    facts: &ArenaFacts,
    out: &mut PreprocessResult,
) {
    let (lhs_front, rhs_front) = run.fronts;
    for j in 0..undone {
        let (lhs_id, rhs_id) = (lhs[lhs_front + j], rhs[rhs_front + j]);
        if lhs_arena.get(lhs_id).content_id() == rhs_arena.get(rhs_id).content_id() {
            match_subtrees(lhs_arena, rhs_arena, lhs_id, rhs_id, out);
        } else {
            emit_pair(lhs_arena, rhs_arena, lhs_id, rhs_id, facts, out);
        }
    }

    let moved = |front: usize| front + undone..front + undone + run.len;
    out.sections.push(match run.side {
        Side::Lhs => (lhs[moved(lhs_front)].to_vec(), Vec::new()),
        Side::Rhs => (Vec::new(), rhs[moved(rhs_front)].to_vec()),
    });
}

/// One member of a run that [`repeat_shift`] tries, with its leaf ids worked
/// out on first use, since one member meets several others across the tries.
#[derive(Clone, Copy)]
struct Member<'a> {
    arena: &'a SyntaxArena,
    id: SyntaxId,
    leaves: &'a OnceCell<Vec<ContentId>>,
}

impl Member<'_> {
    fn leaves(&self) -> &[ContentId] {
        self.leaves.get_or_init(|| leaf_ids(self.arena, self.id))
    }
}

/// Whether `lhs` and `rhs` read as one member and its tweak.
///
/// Two subtrees of one content id are similar. Two lists of one kind are
/// similar when their words, as [`leaf_ids`] gives them, share a longest
/// common subsequence of more than half the longer word count. Exactly half
/// is enough when the shorter list's words all lie in it, so a tweak that only
/// adds words, such as `span` to `span.clone()`, keeps the pair. Two module
/// declarations that share only `pub` are not similar. Two atoms that differ
/// are never similar.
fn similar(lhs: Member<'_>, rhs: Member<'_>) -> bool {
    let (lhs_node, rhs_node) = (lhs.arena.get(lhs.id), rhs.arena.get(rhs.id));
    if lhs_node.content_id() == rhs_node.content_id() {
        return true;
    }
    if !same_kind_lists(lhs_node, rhs_node) {
        return false;
    }

    let (lhs_leaves, rhs_leaves) = (lhs.leaves(), rhs.leaves());
    let shorter = lhs_leaves.len().min(rhs_leaves.len());
    let longer = lhs_leaves.len().max(rhs_leaves.len());
    // The subsequence is no longer than the shorter list, so a shorter list
    // under half the longer fails before the table runs.
    if shorter * 2 < longer {
        return false;
    }
    let common = lcs_len(lhs_leaves, rhs_leaves);
    common > 0 && (common * 2 > longer || (common * 2 == longer && common == shorter))
}

/// The content ids of the words under `id`, in source order.
///
/// A word is an atom that names something. It holds a letter or a digit, it
/// is not punctuation, and it is not a keyword or an operator. A keyword such
/// as `mod` or `fn` is an anonymous token, whose kind is its own text. Every
/// member of a list of declarations shares it, so it says nothing about which
/// member is which. An empty group such as the `()` of a call with no
/// arguments lowers to one atom that holds no letter or digit.
fn leaf_ids(arena: &SyntaxArena, id: SyntaxId) -> Vec<ContentId> {
    let mut leaves = Vec::new();
    let mut stack = vec![id];
    while let Some(current) = stack.pop() {
        match arena.get(current) {
            Syntax::List(list) => stack.extend(list.children.iter().rev().copied()),
            node @ Syntax::Atom(atom) => {
                let text = arena.text(atom);
                let word = atom.kind != text && text.chars().any(char::is_alphanumeric);
                if word && !graph::probably_punctuation(arena, node) {
                    leaves.push(node.content_id());
                }
            },
        }
    }
    leaves
}

/// The length of the longest common subsequence of `a` and `b`.
///
/// The table keeps one row at a time, so its memory is the length of `b`.
fn lcs_len(a: &[ContentId], b: &[ContentId]) -> usize {
    let mut row = vec![0usize; b.len() + 1];
    for x in a {
        let mut diagonal = 0;
        for (j, y) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = if x == y {
                diagonal + 1
            } else {
                above.max(row[j])
            };
            diagonal = above;
        }
    }
    row[b.len()]
}

/// The pairs of `pairs` that anchor a split of the two middles.
///
/// Every list pair anchors. An atom pair anchors only when the node counts of
/// the two middles, the anchors counted too, multiply past
/// [`ATOM_ANCHOR_BUDGET`]. Under the budget, the atom stays in its section for
/// the search to pair.
fn splitting_anchors(
    lhs_arena: &SyntaxArena,
    rhs_arena: &SyntaxArena,
    lhs_mid: &[SyntaxId],
    rhs_mid: &[SyntaxId],
    pairs: Vec<(usize, usize)>,
    facts: &ArenaFacts,
) -> Vec<(usize, usize)> {
    let is_atom =
        |&(lhs, _): &(usize, usize)| matches!(lhs_arena.get(lhs_mid[lhs]), Syntax::Atom(_));
    // Every member holds a node, so member counts that multiply past the budget
    // put the node counts past it too, and the size table stays unread.
    let members = lhs_mid.len() as u64 * rhs_mid.len() as u64;
    if members > ATOM_ANCHOR_BUDGET || !pairs.iter().any(is_atom) {
        return pairs;
    }
    let (lhs_sizes, rhs_sizes) = facts.sizes(lhs_arena, rhs_arena);
    if node_total(lhs_sizes, lhs_mid) * node_total(rhs_sizes, rhs_mid) > ATOM_ANCHOR_BUDGET {
        return pairs;
    }
    pairs.into_iter().filter(|pair| !is_atom(pair)).collect()
}

/// Recurse into one unmatched run between two anchors, or emit it as
/// sections.
///
/// A run of one member per side goes to [`emit_pair`]. A longer run first
/// peels, from its front and then from its back, each pair that
/// [`is_mostly_unchanged_pair`] accepts, and sends each peeled pair to
/// [`emit_pair`]. A middle of one member per side goes to [`emit_pair`] too.
/// A middle that [`pairs_by_content`] accepts goes to [`emit_paired`], and any
/// other non-empty middle is one section.
///
/// The peel and the pairing keep edited members apart, so the search runs
/// inside each member and never over the whole run as one section.
fn emit_run(
    lhs_arena: &SyntaxArena,
    rhs_arena: &SyntaxArena,
    lhs_run: &[SyntaxId],
    rhs_run: &[SyntaxId],
    facts: &ArenaFacts,
    out: &mut PreprocessResult,
) {
    if lhs_run.len() == 1 && rhs_run.len() == 1 {
        emit_pair(lhs_arena, rhs_arena, lhs_run[0], rhs_run[0], facts, out);
        return;
    }

    let peels = |lhs, rhs| is_mostly_unchanged_pair(lhs_arena, rhs_arena, lhs, rhs, facts);
    let shorter = lhs_run.len().min(rhs_run.len());
    let lead = (0..shorter)
        .take_while(|&k| peels(lhs_run[k], rhs_run[k]))
        .count();
    let lhs_last = |k: usize| lhs_run[lhs_run.len() - 1 - k];
    let rhs_last = |k: usize| rhs_run[rhs_run.len() - 1 - k];
    let trail = (0..shorter - lead)
        .take_while(|&k| peels(lhs_last(k), rhs_last(k)))
        .count();

    for k in 0..lead {
        emit_pair(lhs_arena, rhs_arena, lhs_run[k], rhs_run[k], facts, out);
    }

    let lhs_middle = &lhs_run[lead..lhs_run.len() - trail];
    let rhs_middle = &rhs_run[lead..rhs_run.len() - trail];
    if lhs_middle.len() == 1 && rhs_middle.len() == 1 {
        emit_pair(
            lhs_arena,
            rhs_arena,
            lhs_middle[0],
            rhs_middle[0],
            facts,
            out,
        );
    } else if pairs_by_content(lhs_arena, rhs_arena, lhs_middle, rhs_middle, facts) {
        emit_paired(lhs_arena, rhs_arena, lhs_middle, rhs_middle, facts, out);
    } else if !lhs_middle.is_empty() || !rhs_middle.is_empty() {
        out.sections
            .push((lhs_middle.to_vec(), rhs_middle.to_vec()));
    }

    for k in (0..trail).rev() {
        emit_pair(lhs_arena, rhs_arena, lhs_last(k), rhs_last(k), facts, out);
    }
}

/// Emit `lhs_id` and `rhs_id` as a one-member section when one of them wraps
/// the other or they are not two lists of one kind, and otherwise recurse into
/// their children.
///
/// A wrap pair stays whole because the search aligns it. It enters the
/// wrapper as a novel delimiter and matches the wrapped list whole. Recursing
/// would pair the wrapper's delimiters with the wrapped list's, and the move
/// pass would then tag the wrapped list moved against its copy inside the
/// wrapper.
fn emit_pair(
    lhs_arena: &SyntaxArena,
    rhs_arena: &SyntaxArena,
    lhs_id: SyntaxId,
    rhs_id: SyntaxId,
    facts: &ArenaFacts,
    out: &mut PreprocessResult,
) {
    if wraps(lhs_arena, rhs_arena, lhs_id, rhs_id, facts)
        || !recurse_singleton_lists(lhs_arena, rhs_arena, lhs_id, rhs_id, facts, out)
    {
        out.sections.push((vec![lhs_id], vec![rhs_id]));
    }
}

/// Whether one of `lhs` and `rhs` holds a subtree equal to the other, which
/// makes the pair a wrap or an unwrap that the search aligns whole.
fn wraps(
    lhs_arena: &SyntaxArena,
    rhs_arena: &SyntaxArena,
    lhs: SyntaxId,
    rhs: SyntaxId,
    facts: &ArenaFacts,
) -> bool {
    let (lhs_sizes, rhs_sizes) = facts.sizes(lhs_arena, rhs_arena);
    holds(
        lhs_arena,
        lhs_sizes,
        lhs,
        rhs_arena.get(rhs),
        rhs_sizes[rhs.0].0,
    ) || holds(
        rhs_arena,
        rhs_sizes,
        rhs,
        lhs_arena.get(lhs),
        lhs_sizes[lhs.0].0,
    )
}

/// Whether a descendant of `outer` equals `inner`, a subtree of `inner_nodes`
/// nodes.
///
/// An atom `inner` answers `false` without a walk. A pair with an atom never
/// recurses, so [`emit_pair`] emits it whole either way.
fn holds(
    arena: &SyntaxArena,
    sizes: &[(u32, u32)],
    outer: SyntaxId,
    inner: &Syntax,
    inner_nodes: u32,
) -> bool {
    if !matches!(inner, Syntax::List(_)) {
        return false;
    }

    let mut stack = list_children(arena, outer);
    while let Some(id) = stack.pop() {
        // A smaller subtree cannot equal `inner`, and neither can anything
        // under it, so the walk stays on the few nodes large enough.
        if sizes[id.0].0 < inner_nodes {
            continue;
        }
        let node = arena.get(id);
        if node.content_id() == inner.content_id() {
            return true;
        }
        if let Syntax::List(list) = node {
            stack.extend(list.children.iter().copied());
        }
    }
    false
}

/// Whether `lhs` and `rhs` are lists that share at least
/// [`MOSTLY_UNCHANGED_MIN_COMMON_CHILDREN`] subtrees, each unique on its own
/// side, or that kept their head as [`same_head`] reads it.
///
/// A shared subtree counts once, and the walk skips the nodes under it, so a
/// matched parent does not count again through its children. The counts span
/// each whole arena, so a subtree repeated anywhere in its file pins nothing.
///
/// The head is a second way to peel, because a construct that kept its head and
/// grew its body shares too few unique subtrees for the count. An `if` with a
/// short body that gained a statement shares its condition and its old
/// statements, and that is fewer than four.
fn is_mostly_unchanged_pair(
    lhs_arena: &SyntaxArena,
    rhs_arena: &SyntaxArena,
    lhs: SyntaxId,
    rhs: SyntaxId,
    facts: &ArenaFacts,
) -> bool {
    if !matches!(
        (lhs_arena.get(lhs), rhs_arena.get(rhs)),
        (Syntax::List(_), Syntax::List(_))
    ) {
        return false;
    }
    let (lhs_counts, rhs_counts) = facts.ids(lhs_arena, rhs_arena);
    let unique = |counts: &IdCounts, id: ContentId| counts.get(&id) == Some(&1);

    let mut rhs_unique: HashSet<ContentId, FxBuildHasher> = HashSet::default();
    let mut stack = vec![rhs];
    while let Some(id) = stack.pop() {
        let node = rhs_arena.get(id);
        if unique(rhs_counts, node.content_id()) {
            rhs_unique.insert(node.content_id());
        }
        if let Syntax::List(list) = node {
            stack.extend(list.children.iter().copied());
        }
    }

    let mut shared = 0;
    let mut stack = vec![lhs];
    while let Some(id) = stack.pop() {
        let node = lhs_arena.get(id);
        let content = node.content_id();
        if unique(lhs_counts, content) && rhs_unique.contains(&content) {
            shared += 1;
            if shared >= MOSTLY_UNCHANGED_MIN_COMMON_CHILDREN {
                return true;
            }
        } else if let Syntax::List(list) = node {
            stack.extend(list.children.iter().copied());
        }
    }
    same_head(lhs_arena, rhs_arena, lhs, rhs, facts)
}

/// Whether `lhs` and `rhs` are one construct that kept its head.
///
/// Two lists of one kind that open with the same two children are one
/// construct, such as an `if`, a `while`, or a `match` that kept its condition
/// or its scrutinee. Each list holds three children or more, so the head is
/// not the whole list, and the second child holds at least
/// [`SAME_HEAD_MIN_LEAVES`] atom leaves.
///
/// A list with one child stands for that child, so the test reads through a
/// statement that wraps one expression.
fn same_head(
    lhs_arena: &SyntaxArena,
    rhs_arena: &SyntaxArena,
    mut lhs: SyntaxId,
    mut rhs: SyntaxId,
    facts: &ArenaFacts,
) -> bool {
    let (lhs_sizes, _) = facts.sizes(lhs_arena, rhs_arena);
    loop {
        let (Syntax::List(lhs_list), Syntax::List(rhs_list)) =
            (lhs_arena.get(lhs), rhs_arena.get(rhs))
        else {
            return false;
        };
        if lhs_list.kind != rhs_list.kind {
            return false;
        }
        if lhs_list.children.len() == 1 && rhs_list.children.len() == 1 {
            lhs = lhs_list.children[0];
            rhs = rhs_list.children[0];
            continue;
        }

        let equal = |index: usize| {
            lhs_arena.get(lhs_list.children[index]).content_id()
                == rhs_arena.get(rhs_list.children[index]).content_id()
        };
        return lhs_list.children.len() >= 3
            && rhs_list.children.len() >= 3
            && equal(0)
            && equal(1)
            && lhs_sizes[lhs_list.children[1].0].1 >= SAME_HEAD_MIN_LEAVES;
    }
}

/// Whether a run pairs its members by shared content before the search.
///
/// The run needs two members or more on each side, and node counts that
/// multiply past [`PAIRING_THRESHOLD`]. A lone member on one side sometimes
/// wraps or unwraps several members of the other side, as when nested `if let`
/// statements become one let chain. Pairing it with one of them strands the
/// rest as additions, while the search descends into the wrapper and aligns
/// them all. A run that fails the member count reads no facts.
fn pairs_by_content(
    lhs_arena: &SyntaxArena,
    rhs_arena: &SyntaxArena,
    lhs_run: &[SyntaxId],
    rhs_run: &[SyntaxId],
    facts: &ArenaFacts,
) -> bool {
    if lhs_run.len() < 2 || rhs_run.len() < 2 {
        return false;
    }
    let (lhs_sizes, rhs_sizes) = facts.sizes(lhs_arena, rhs_arena);
    node_total(lhs_sizes, lhs_run) * node_total(rhs_sizes, rhs_run) > PAIRING_THRESHOLD
}

/// The nodes of the subtrees of `run`, by the counts in `sizes`.
fn node_total(sizes: &[(u32, u32)], run: &[SyntaxId]) -> u64 {
    run.iter().map(|id| u64::from(sizes[id.0].0)).sum()
}

/// Emit `lhs_run` against `rhs_run` split at the pairs that
/// [`pair_by_shared_content`] finds, or as one section when it finds none.
///
/// Each pair goes to [`emit_pair`], and each stretch between two pairs goes
/// through [`emit_run`] again.
fn emit_paired(
    lhs_arena: &SyntaxArena,
    rhs_arena: &SyntaxArena,
    lhs_run: &[SyntaxId],
    rhs_run: &[SyntaxId],
    facts: &ArenaFacts,
    out: &mut PreprocessResult,
) {
    let pairs = pair_by_shared_content(lhs_arena, rhs_arena, lhs_run, rhs_run, facts);
    if pairs.is_empty() {
        out.sections.push((lhs_run.to_vec(), rhs_run.to_vec()));
        return;
    }

    let (mut lhs_from, mut rhs_from) = (0, 0);
    for (i, j) in pairs {
        let (lhs_stretch, rhs_stretch) = (&lhs_run[lhs_from..i], &rhs_run[rhs_from..j]);
        emit_run(lhs_arena, rhs_arena, lhs_stretch, rhs_stretch, facts, out);
        emit_pair(lhs_arena, rhs_arena, lhs_run[i], rhs_run[j], facts, out);
        (lhs_from, rhs_from) = (i + 1, j + 1);
    }
    let (lhs_stretch, rhs_stretch) = (&lhs_run[lhs_from..], &rhs_run[rhs_from..]);
    emit_run(lhs_arena, rhs_arena, lhs_stretch, rhs_stretch, facts, out);
}

/// The pairs of an lhs and an rhs member of a run that share the most content,
/// in order, as `(lhs index, rhs index)`.
///
/// A pair weighs the atom leaves of the equal subtrees that its two members
/// share. Only a subtree of at least [`PAIRING_MIN_LEAVES`] leaves counts,
/// and only when at most [`MAX_AMBIGUITY`] members hold it on each side, so
/// punctuation and boilerplate repeated across the run weigh nothing. A shared
/// subtree counts once, and the walk skips the nodes under it.
///
/// The heaviest pairs of two lists of one kind win in turn, each member at
/// most once. The result is their heaviest chain whose rhs indices rise with
/// the lhs indices, so the run splits into stretches in order.
fn pair_by_shared_content(
    lhs_arena: &SyntaxArena,
    rhs_arena: &SyntaxArena,
    lhs_run: &[SyntaxId],
    rhs_run: &[SyntaxId],
    facts: &ArenaFacts,
) -> Vec<(usize, usize)> {
    let (lhs_sizes, rhs_sizes) = facts.sizes(lhs_arena, rhs_arena);
    let lhs_holders = holders(lhs_arena, lhs_run, lhs_sizes);
    let rhs_holders = holders(rhs_arena, rhs_run, rhs_sizes);
    let held_by = |id: ContentId| {
        let lhs_count = lhs_holders.get(&id).map_or(0, SmallVec::len);
        rhs_holders
            .get(&id)
            .filter(|rhs| lhs_count <= MAX_AMBIGUITY && rhs.len() <= MAX_AMBIGUITY)
    };

    let mut weights: HashMap<(usize, usize), u64, FxBuildHasher> = HashMap::default();
    for (i, &member) in lhs_run.iter().enumerate() {
        let mut stack = vec![member];
        while let Some(id) = stack.pop() {
            let leaves = lhs_sizes[id.0].1;
            if leaves < PAIRING_MIN_LEAVES {
                continue;
            }
            let node = lhs_arena.get(id);
            if let Some(rhs_members) = held_by(node.content_id()) {
                for &j in rhs_members {
                    *weights.entry((i, j as usize)).or_default() += u64::from(leaves);
                }
            } else if let Syntax::List(list) = node {
                stack.extend(list.children.iter().copied());
            }
        }
    }

    let mut candidates: Vec<(u64, usize, usize)> = weights
        .into_iter()
        .map(|((i, j), weight)| (weight, i, j))
        .collect();
    candidates.sort_unstable_by(|a, b| b.cmp(a));

    let (mut lhs_free, mut rhs_free) = (vec![true; lhs_run.len()], vec![true; rhs_run.len()]);
    let mut taken: Vec<(usize, usize, u64)> = Vec::new();
    for (weight, i, j) in candidates {
        if lhs_free[i]
            && rhs_free[j]
            && same_kind_lists(lhs_arena.get(lhs_run[i]), rhs_arena.get(rhs_run[j]))
        {
            lhs_free[i] = false;
            rhs_free[j] = false;
            taken.push((i, j, weight));
        }
    }
    taken.sort_unstable();
    heaviest_rising_chain(&taken)
}

/// Each content id under the members of `run` whose subtree holds at least
/// [`PAIRING_MIN_LEAVES`] leaves, with the indices of the members that hold
/// it, each once and in order.
///
/// A node under the minimum is skipped with all of its descendants, because
/// no subtree inside it reaches the minimum either.
fn holders(
    arena: &SyntaxArena,
    run: &[SyntaxId],
    sizes: &[(u32, u32)],
) -> HashMap<ContentId, SmallVec<[u32; 4]>, FxBuildHasher> {
    let mut holders: HashMap<ContentId, SmallVec<[u32; 4]>, FxBuildHasher> = HashMap::default();
    for (index, &member) in run.iter().enumerate() {
        let index = index as u32;
        let mut stack = vec![member];
        while let Some(id) = stack.pop() {
            if sizes[id.0].1 < PAIRING_MIN_LEAVES {
                continue;
            }
            let node = arena.get(id);
            let members = holders.entry(node.content_id()).or_default();
            if members.last() != Some(&index) {
                members.push(index);
            }
            if let Syntax::List(list) = node {
                stack.extend(list.children.iter().copied());
            }
        }
    }
    holders
}

fn same_kind_lists(lhs: &Syntax, rhs: &Syntax) -> bool {
    matches!((lhs, rhs), (Syntax::List(lhs), Syntax::List(rhs)) if lhs.kind == rhs.kind)
}

/// The heaviest chain of `pairs`, given as `(lhs index, rhs index, weight)`
/// sorted by lhs index, whose rhs indices strictly rise, as
/// `(lhs index, rhs index)`.
///
/// Each pair looks back over every earlier pair, quadratic in the pair count,
/// which stays small because a run holds at most a few thousand members.
fn heaviest_rising_chain(pairs: &[(usize, usize, u64)]) -> Vec<(usize, usize)> {
    let mut best: Vec<(u64, Option<usize>)> = Vec::with_capacity(pairs.len());
    for (k, &(_, j, weight)) in pairs.iter().enumerate() {
        let before = (0..k)
            .filter(|&p| pairs[p].1 < j)
            .max_by_key(|&p| best[p].0);
        best.push(match before {
            Some(p) => (best[p].0 + weight, Some(p)),
            None => (weight, None),
        });
    }

    let mut chain = Vec::new();
    let mut at = (0..pairs.len()).max_by_key(|&k| best[k].0);
    while let Some(k) = at {
        chain.push((pairs[k].0, pairs[k].1));
        at = best[k].1;
    }
    chain.reverse();
    chain
}

/// Recurse into a one-node-each run when both nodes are lists of the same
/// kind, splitting their children into sub-sections. Returns `true` when it
/// recursed, `false` when the caller should emit the pair as one section.
///
/// This is difftastic's singleton-list rule. A lone modified container -- a
/// function whose body changed, say -- descends so only its changed statements
/// become sections rather than the whole body.
fn recurse_singleton_lists(
    lhs_arena: &SyntaxArena,
    rhs_arena: &SyntaxArena,
    lhs_id: SyntaxId,
    rhs_id: SyntaxId,
    facts: &ArenaFacts,
    out: &mut PreprocessResult,
) -> bool {
    if let (Syntax::List(lhs_list), Syntax::List(rhs_list)) =
        (lhs_arena.get(lhs_id), rhs_arena.get(rhs_id))
        && lhs_list.kind == rhs_list.kind
    {
        let lhs_grand = lhs_list.children.clone();
        let rhs_grand = rhs_list.children.clone();
        out.entered.push((lhs_id, rhs_id));
        pair_children(lhs_arena, rhs_arena, &lhs_grand, &rhs_grand, facts, out);
        true
    } else {
        false
    }
}

fn count_ids(arena: &SyntaxArena) -> IdCounts {
    let mut counts = IdCounts::default();
    for i in 0..arena.len() {
        *counts
            .entry(arena.get(SyntaxId(i)).content_id())
            .or_default() += 1;
    }
    counts
}

/// Mark the subtrees `lhs_id` and `rhs_id` [`ChangeKind::Unchanged`] and record
/// them as a pair in `out.pairs`.
///
/// One call does both, so no matched subtree goes unrecorded.
fn match_subtrees(
    lhs_arena: &SyntaxArena,
    rhs_arena: &SyntaxArena,
    lhs_id: SyntaxId,
    rhs_id: SyntaxId,
    out: &mut PreprocessResult,
) {
    mark_subtree(
        lhs_arena,
        lhs_id,
        &mut out.lhs_changes,
        ChangeKind::Unchanged,
    );
    mark_subtree(
        rhs_arena,
        rhs_id,
        &mut out.rhs_changes,
        ChangeKind::Unchanged,
    );
    out.pairs.push((lhs_id, rhs_id));
}

/// Mark `id` and every transitive descendant in the same arena as `kind`.
pub(crate) fn mark_subtree(
    arena: &SyntaxArena,
    id: SyntaxId,
    changes: &mut ChangeMap,
    kind: ChangeKind,
) {
    let mut stack = vec![id];
    while let Some(current) = stack.pop() {
        changes.mark(current, kind);
        if let Syntax::List(list) = arena.get(current) {
            stack.extend(list.children.iter().copied());
        }
    }
}

fn list_children(arena: &SyntaxArena, id: SyntaxId) -> Vec<SyntaxId> {
    match arena.get(id) {
        Syntax::List(l) => l.children.clone(),
        Syntax::Atom(_) => Vec::new(),
    }
}

/// Matched index pairs `(lhs_idx, rhs_idx)` in source order over the
/// children's [`ContentId`]s: the anchors that pin the changed sections.
///
/// Interns each side's `ContentId` sequence and runs imara-diff's histogram
/// algorithm in `O(n+m)` memory. The matched anchors are the equal regions
/// between the change hunks, which advance in lockstep on both sides, so
/// [`LcsPairSink`] reconstructs the in-order pairs from them. No slider
/// heuristic runs, since a content id carries no indentation to place a
/// region by.
///
/// Histogram may under-match the true longest common subsequence on
/// degenerate repeats. The per-section Dijkstra search recovers those, so
/// the diff output is unchanged.
fn lcs_pairs(
    lhs_arena: &SyntaxArena,
    rhs_arena: &SyntaxArena,
    lhs: &[SyntaxId],
    rhs: &[SyntaxId],
) -> Vec<(usize, usize)> {
    let mut input: InternedInput<ContentId> = InternedInput {
        before: Vec::new(),
        after: Vec::new(),
        interner: Interner::new(lhs.len() + rhs.len()),
    };
    input.update_before(lhs.iter().map(|&id| lhs_arena.get(id).content_id()));
    input.update_after(rhs.iter().map(|&id| rhs_arena.get(id).content_id()));

    let diff = Diff::compute(Algorithm::Histogram, &input);
    let mut sink = LcsPairSink {
        lhs_cursor: 0,
        rhs_cursor: 0,
        pairs: Vec::new(),
    };
    for hunk in diff.hunks() {
        sink.emit_equal(hunk.before.start, hunk.after.start);
        sink.lhs_cursor = hunk.before.end;
        sink.rhs_cursor = hunk.after.end;
    }
    sink.emit_equal(lhs.len() as u32, rhs.len() as u32);
    sink.pairs
}

/// Reconstructs [`lcs_pairs`]' matched anchors from imara-diff's change
/// hunks. imara-diff reports the differing runs. The equal runs between them
/// are the matches, and they advance in lockstep on both sides, so each
/// equal token yields one `(lhs_idx, rhs_idx)` pair.
struct LcsPairSink {
    lhs_cursor: u32,
    rhs_cursor: u32,
    pairs: Vec<(usize, usize)>,
}

impl LcsPairSink {
    /// Emit one pair per token in the equal run from the current cursors up
    /// to `lhs_end`/`rhs_end`. The two run lengths are equal by construction.
    /// Taking `min` pairs only as far as the shorter run, so a broken
    /// invariant truncates the pairing rather than misaligning it.
    fn emit_equal(&mut self, lhs_end: u32, rhs_end: u32) {
        let len = (lhs_end - self.lhs_cursor).min(rhs_end - self.rhs_cursor);
        for k in 0..len {
            self.pairs.push((
                (self.lhs_cursor + k) as usize,
                (self.rhs_cursor + k) as usize,
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::structural_diff::lower_rust;
    use std::ops::Range;

    fn count_unchanged(arena: &SyntaxArena, root: SyntaxId, changes: &ChangeMap) -> usize {
        let mut stack = vec![root];
        let mut count = 0usize;
        while let Some(id) = stack.pop() {
            if changes.get(id) == ChangeKind::Unchanged {
                count += 1;
            }
            if let Syntax::List(l) = arena.get(id) {
                stack.extend(l.children.iter().copied());
            }
        }
        count
    }

    fn count_total(arena: &SyntaxArena, root: SyntaxId) -> usize {
        let mut stack = vec![root];
        let mut count = 0usize;
        while let Some(id) = stack.pop() {
            count += 1;
            if let Syntax::List(l) = arena.get(id) {
                stack.extend(l.children.iter().copied());
            }
        }
        count
    }

    #[test]
    fn identical_inputs_mark_every_node_unchanged() {
        let source = "fn main() { let x = 1; }";
        let (lhs_arena, lhs_root) = lower_rust(source);
        let (rhs_arena, rhs_root) = lower_rust(source);
        let result = mark_unchanged(&lhs_arena, lhs_root, &rhs_arena, rhs_root);
        let lhs_total = count_total(&lhs_arena, lhs_root);
        let rhs_total = count_total(&rhs_arena, rhs_root);
        assert_eq!(
            count_unchanged(&lhs_arena, lhs_root, &result.lhs_changes),
            lhs_total
        );
        assert_eq!(
            count_unchanged(&rhs_arena, rhs_root, &result.rhs_changes),
            rhs_total
        );
    }

    #[test]
    fn appended_function_leaves_first_unchanged() {
        // The first function is identical; the second is novel.
        let lhs = "fn main() { let x = 1; }";
        let rhs = "fn main() { let x = 1; }\nfn extra() {}";
        let (lhs_arena, lhs_root) = lower_rust(lhs);
        let (rhs_arena, rhs_root) = lower_rust(rhs);
        let result = mark_unchanged(&lhs_arena, lhs_root, &rhs_arena, rhs_root);

        // The lhs side has a single top-level function; it must be
        // marked unchanged because the rhs has the same first function.
        let lhs_unchanged = count_unchanged(&lhs_arena, lhs_root, &result.lhs_changes);
        let lhs_total = count_total(&lhs_arena, lhs_root);
        assert!(
            lhs_unchanged > lhs_total / 2,
            "lhs has {lhs_unchanged}/{lhs_total} unchanged; expected the first function tree"
        );

        // On the rhs side at least the first function's nodes should
        // be unchanged. The second function and the surrounding
        // source_file container are novel.
        let rhs_unchanged = count_unchanged(&rhs_arena, rhs_root, &result.rhs_changes);
        assert!(
            rhs_unchanged >= lhs_unchanged - 1,
            "rhs unchanged count {rhs_unchanged} should match the lhs's preserved subtree"
        );
    }

    #[test]
    fn adjacent_changed_siblings_sharing_unique_subtrees_recurse_separately() {
        let lhs = "fn a() { a1(); a2(); a3(); a4(); old_a(); }\n\
                   fn b() { b1(); b2(); b3(); b4(); old_b(); }";
        let rhs = "fn a() { a1(); a2(); a3(); a4(); new_a(); }\n\
                   fn b() { b1(); b2(); b3(); b4(); new_b(); }";

        assert_eq!(
            section_texts(lhs, rhs),
            [
                (vec!["old_a"], vec!["new_a"]),
                (vec!["old_b"], vec!["new_b"])
            ],
            "each function recurses on its own down to its changed call",
        );
    }

    #[test]
    fn adjacent_changed_siblings_sharing_nothing_stay_one_section() {
        let lhs = "fn a() { x(); }\nfn b() { y(); }";
        let rhs = "fn c() { z(); }\nfn d() { w(); }";

        assert_eq!(
            section_texts(lhs, rhs),
            [(
                vec!["fn a() { x(); }", "fn b() { y(); }"],
                vec!["fn c() { z(); }", "fn d() { w(); }"],
            )],
            "with no unique subtree in common, the run stays one section",
        );
    }

    /// An edited binary chain shares its `||` with the old one. Under the
    /// budget the `||` anchors nothing, so the old chain's three children stay
    /// in one section beside the new chain's three.
    #[test]
    fn an_atom_anchors_no_split_in_a_small_run() {
        let lhs = "fn f() { if a.is_some() || b.is_some() { go(); } }";
        let rhs = "fn f() { if a.is_none() || b.is_some() || c { go(); } }";

        assert_eq!(
            section_texts(lhs, rhs),
            [(
                vec!["a.is_some()", "||", "b.is_some()"],
                vec!["a.is_none() || b.is_some()", "||", "c"],
            )],
            "one section holds both chains",
        );
    }

    /// A chain that only grew holds the old chain whole, which makes the pair
    /// a wrap. The two chains stay one section, where the search matches the
    /// old chain whole inside the new one.
    #[test]
    fn a_list_that_holds_its_counterpart_stays_one_section() {
        let lhs = "fn f() { if a.is_some() || b.is_some() { go(); } }";
        let rhs = "fn f() { if a.is_some() || b.is_some() || c { go(); } }";

        assert_eq!(
            section_texts(lhs, rhs),
            [(
                vec!["a.is_some() || b.is_some()"],
                vec!["a.is_some() || b.is_some() || c"],
            )],
            "the grown chain holds the old chain, so the pair stays whole",
        );
    }

    /// A statement tweaked and then repeated as a new copy pairs with its tweak
    /// in place, and the copy is the insertion, as a reader sees it. Deleting
    /// such a copy mirrors it.
    ///
    /// A run stays where the shrinks leave it when its members do not repeat
    /// the members before it, here because `other();` repeats nothing (1 of 2).
    /// It stays too when it already repeats them as well as the moved run does,
    /// as two calls inserted among calls that all look alike do. It stays as
    /// well when its members repeat their neighbors as often as their copies,
    /// as two `sync` calls inserted after a `sync` call they resemble do. A run
    /// of one member always stays, such as one call inserted among such calls,
    /// or a deleted match arm that is similar to the arm after it.
    #[test]
    fn a_one_sided_run_moves_onto_the_copy_that_repeats_the_members_before_it() {
        let two = "fn f() { store.write(&geo); store.flush(span); }";
        let four = "fn f() { store.write(&geo); store.flush(span.clone()); store.write(&phi); \
                    store.flush(span); }";
        let other = "fn f() { store.write(&geo); store.flush(x); other(); store.flush(span); }";
        let pushes = "fn f() { a.push(1); a.push(2); a.push(4); }";
        let pushes_with_3 = "fn f() { a.push(1); a.push(2); a.push(3); a.push(4); }";
        let pushes_with_3_9 = "fn f() { a.push(1); a.push(2); a.push(3); a.push(9); a.push(4); }";
        let arms = "fn f() { match p { _ if x.is_empty() => {} \
                    Ok(P::Camera) => { h.set(\"camera\", p.on); } \
                    Ok(P::Restart) => { h.set(\"restart\", p.on); } } }";
        let arms_without_camera = "fn f() { match p { _ if x.is_empty() => {} \
                                   Ok(P::Restart) => { h.set(\"restart\", p.on); } } }";
        let syncs =
            "fn f() { prep(); sync(host, user, pass, gmail); sync(host6, user, pass, ipv6); }";
        let syncs_with_two = "fn f() { prep(); sync(host, user, pass, gmail); \
                              sync(host, user, pass, trash); sync(host, user, pass, inet4); \
                              sync(host6, user, pass, ipv6); }";

        assert_eq!(
            [
                section_texts(two, four),
                section_texts(four, two),
                section_texts(two, other),
                section_texts(pushes, pushes_with_3),
                section_texts(pushes, pushes_with_3_9),
                section_texts(arms, arms_without_camera),
                section_texts(syncs, syncs_with_two),
            ],
            [
                vec![
                    (vec!["span"], vec!["span.clone()"]),
                    (vec![], vec!["store.write(&phi);", "store.flush(span);"]),
                ],
                vec![
                    (vec!["span.clone()"], vec!["span"]),
                    (vec!["store.write(&phi);", "store.flush(span);"], vec![]),
                ],
                vec![(vec![], vec!["store.flush(x);", "other();"])],
                vec![(vec![], vec!["a.push(3);"])],
                vec![(vec![], vec!["a.push(3);", "a.push(9);"])],
                vec![(
                    vec!["Ok(P::Camera) => { h.set(\"camera\", p.on); }"],
                    vec![]
                )],
                vec![(
                    vec![],
                    vec![
                        "sync(host, user, pass, trash);",
                        "sync(host, user, pass, inet4);"
                    ]
                )],
            ],
        );
    }

    /// A one-sided run moves onto the later copy when another edit in the list
    /// leaves both middles holding members. The run then closes at the suffix,
    /// or at a list anchor when an edit after the copy stops the suffix shrink.
    /// Deleting such a copy mirrors it.
    #[test]
    fn a_one_sided_run_beside_another_edit_moves_onto_the_copy() {
        let edit_before = "fn f() { a(); store.write(&geo); store.flush(span); }";
        let copy_after_edit = "fn f() { b(); store.write(&geo); store.flush(span.clone()); \
                               store.write(&phi); store.flush(span); }";
        let edits_around = "fn f() { a(); x(); store.write(&geo); store.flush(span); c(); }";
        let copy_between_edits = "fn f() { b(); store.write(&geo); store.flush(span.clone()); \
                                  store.write(&phi); store.flush(span); d(); }";
        let copy = ["store.write(&phi);", "store.flush(span);"];

        assert_eq!(
            [
                section_texts(edit_before, copy_after_edit),
                section_texts(edits_around, copy_between_edits),
                section_texts(copy_between_edits, edits_around),
            ],
            [
                vec![
                    (vec!["a"], vec!["b"]),
                    (vec!["span"], vec!["span.clone()"]),
                    (vec![], copy.to_vec()),
                ],
                vec![
                    (vec!["a();", "x();"], vec!["b();"]),
                    (vec!["span"], vec!["span.clone()"]),
                    (vec![], copy.to_vec()),
                    (vec!["c"], vec!["d"]),
                ],
                vec![
                    (vec!["b();"], vec!["a();", "x();"]),
                    (vec!["span.clone()"], vec!["span"]),
                    (copy.to_vec(), vec![]),
                    (vec!["d"], vec!["c"]),
                ],
            ],
        );
    }

    /// Inside a macro's token tree, the tweaked call keeps its comma in place,
    /// and the whole second call is the insertion, since 7 of its 8 members
    /// repeat the members of the call before it.
    #[test]
    fn a_repeated_call_in_a_token_tree_is_the_insertion() {
        let lhs = "fn run() { tokio::join!(ca_store.write_versioned(&geo_households)\
                   .instrument(span),); }";
        let rhs = "fn run() { tokio::join!(ca_store.write_versioned(&geo_households)\
                   .instrument(span.clone()), ca_store.write_versioned(&provider_household_index)\
                   .instrument(span),); }";

        assert_eq!(
            section_texts(lhs, rhs),
            [
                (vec![], vec![".", "clone", "()"]),
                (
                    vec![],
                    vec![
                        "ca_store",
                        ".",
                        "write_versioned",
                        "(&provider_household_index)",
                        ".",
                        "instrument",
                        "(span)",
                        ",",
                    ],
                ),
            ],
        );
    }

    /// A list anchors at every size, so the tuple an array kept splits its two
    /// edits apart, while the commas beside it anchor nothing.
    #[test]
    fn a_list_anchors_a_split_in_a_small_run() {
        assert_eq!(
            section_texts(
                "fn f() { let a = [0, (1, 1), 2]; }",
                "fn f() { let a = [9999, (1, 1), 8888]; }",
            ),
            [
                (vec!["0", ","], vec!["9999", ","]),
                (vec![",", "2"], vec![",", "8888"])
            ],
            "the kept tuple splits the run, and each comma stays with its edit",
        );
    }

    /// Past the budget an atom anchors again, so the commas of a long array
    /// keep its first and last edits apart. The node counts decide, not the
    /// member counts, so ten members that hold eight tuples keep their commas
    /// too. Ten numbers with the same edits search as one section.
    #[test]
    fn an_atom_anchors_a_split_past_the_budget() {
        let source = |items: &[String]| format!("fn f() {{ let a = [{}]; }}", items.join(", "));
        let ends_edited = |items: Vec<String>| {
            let mut edited = items.clone();
            let last = edited.len() - 1;
            edited[0] = "9999".to_string();
            edited[last] = "8888".to_string();
            (source(&items), source(&edited))
        };
        let numbers = |len: usize| (0..len).map(|i| i.to_string()).collect::<Vec<_>>();
        let tuples = (0..10)
            .map(|i| match i {
                0 | 9 => i.to_string(),
                _ => format!("({i}, {i}, {i})"),
            })
            .collect::<Vec<_>>();

        let (lhs, rhs) = ends_edited(numbers(1501));
        assert_eq!(
            section_texts(&lhs, &rhs),
            [(vec!["0"], vec!["9999"]), (vec!["1500"], vec!["8888"])],
            "the commas of a long array keep its two edits apart",
        );

        let (lhs, rhs) = ends_edited(tuples);
        assert_eq!(
            section_texts(&lhs, &rhs),
            [(vec!["0"], vec!["9999"]), (vec!["9"], vec!["8888"])],
            "19 members holding 75 nodes a side keep their commas",
        );

        let (lhs, rhs) = ends_edited(numbers(10));
        assert_eq!(
            section_texts(&lhs, &rhs),
            [(
                vec![
                    "0", ",", "1", ",", "2", ",", "3", ",", "4", ",", "5", ",", "6", ",", "7", ",",
                    "8", ",", "9"
                ],
                vec![
                    "9999", ",", "1", ",", "2", ",", "3", ",", "4", ",", "5", ",", "6", ",", "7",
                    ",", "8", ",", "8888"
                ],
            )],
            "ten numbers and their commas search as one section",
        );
    }

    #[test]
    fn a_pair_peels_from_four_shared_unique_subtrees() {
        let three = "fn a() { a1(); a2(); old_a(); }\nfn b() { b1(); b2(); old_b(); }";
        let four = "fn a() { a1(); a2(); a3(); old_a(); }\nfn b() { b1(); b2(); b3(); old_b(); }";

        let shapes = [three, four].map(|lhs| {
            let rhs = lhs.replace("old_", "new_");
            section_texts(lhs, &rhs)
                .iter()
                .map(|(lhs_members, rhs_members)| (lhs_members.len(), rhs_members.len()))
                .collect::<Vec<_>>()
        });
        assert_eq!(
            shapes,
            [vec![(2, 2)], vec![(1, 1), (1, 1)]],
            "a name and two calls stay one section, and a name and three calls peel",
        );
    }

    /// A statement removed beside an `if` that kept its condition peels away
    /// from the `if`, so each change searches as its own section.
    #[test]
    fn a_pair_peels_from_an_equal_head() {
        let lhs = "fn f() {\n    gone(alpha, beta);\n    if ready(now) {\n        work(one, two);\n    }\n}\n";
        let rhs = "fn f() {\n    if ready(now) {\n        prep(alpha);\n        work(one, two);\n    }\n}\n";
        assert_eq!(
            section_texts(lhs, rhs),
            [
                (vec!["gone(alpha, beta);"], vec![]),
                (vec![], vec!["prep(alpha);"]),
            ],
            "the removed call and the added call search apart",
        );
    }

    #[test]
    fn a_large_run_pairs_its_members_by_shared_content() {
        let (lhs, rhs) = method_beside_new_module();
        let (lhs_arena, lhs_root) = lower_rust(&lhs);
        let (rhs_arena, rhs_root) = lower_rust(&rhs);
        let result = mark_unchanged(&lhs_arena, lhs_root, &rhs_arena, rhs_root);

        let keep = |arena: &SyntaxArena, source: &str, changes: &ChangeMap| {
            let id = (0..arena.len())
                .map(SyntaxId)
                .find(|id| {
                    arena.get(*id).kind() == "function_item"
                        && source[span(arena, *id)].starts_with("fn keep")
                })
                .expect("keep is a function");
            (count_unchanged(arena, id, changes), count_total(arena, id))
        };
        let (lhs_keep, rhs_keep) = (
            keep(&lhs_arena, &lhs, &result.lhs_changes),
            keep(&rhs_arena, &rhs, &result.rhs_changes),
        );
        assert_eq!(
            (lhs_keep.0, rhs_keep.0),
            (lhs_keep.1, rhs_keep.1),
            "every node of keep is unchanged on both sides",
        );

        let kinds = |arena: &SyntaxArena, ids: &[SyntaxId]| -> Vec<&str> {
            ids.iter().map(|id| arena.get(*id).kind()).collect()
        };
        let sections: Vec<_> = result
            .sections
            .iter()
            .map(|(l, r)| (kinds(&lhs_arena, l), kinds(&rhs_arena, r)))
            .collect();
        assert_eq!(
            sections,
            [
                (
                    vec!["use_declaration"],
                    vec!["use_declaration", "use_declaration"]
                ),
                (vec!["identifier"], vec!["identifier"]),
                (vec![], vec!["mod_item"]),
            ],
            "the two impls pair, so no section holds either",
        );
    }

    #[test]
    fn the_heaviest_rising_chain_drops_a_crossing_pair() {
        assert_eq!(
            heaviest_rising_chain(&[(0, 1, 5), (1, 0, 10), (2, 2, 3)]),
            [(1, 0), (2, 2)],
            "the heavier of two crossing pairs stays, with the pair after both",
        );
    }

    #[test]
    fn boilerplate_held_by_many_members_pairs_nothing() {
        let members = |tail: &str| -> String {
            (0..9)
                .map(|k| format!("fn f{k}() {{ common(1, 2); {tail}{k}(); }}\n"))
                .collect()
        };

        assert_eq!(
            content_pairs(&members("u"), &members("w")),
            Vec::<(usize, usize)>::new(),
            "a call that all nine members hold weighs nothing",
        );
    }

    #[test]
    fn a_shared_subtree_weighs_once_however_deep() {
        let lhs = "fn a() { outer(inner(x, y)); p1(); p2(); p3(); p4(); }\n";
        let rhs = "fn b() { outer(inner(x, y)); }\nfn c() { p1(); p2(); p3(); p4(); }\n";

        assert_eq!(
            content_pairs(lhs, rhs),
            [(0, 1)],
            "four calls of 3 leaves outweigh one statement of 10, nested calls and all",
        );
    }

    #[test]
    fn a_lone_member_against_several_skips_the_pairing() {
        let (lhs, rhs) = method_beside_new_module();
        let (lhs_arena, lhs_root) = lower_rust(&lhs);
        let (rhs_arena, rhs_root) = lower_rust(&rhs);
        let lhs_run = list_children(&lhs_arena, lhs_root);
        let rhs_run = list_children(&rhs_arena, rhs_root);
        let facts = ArenaFacts::default();

        assert_eq!(
            [&lhs_run[1..], &lhs_run[..]].map(|lhs_members| pairs_by_content(
                &lhs_arena,
                &rhs_arena,
                lhs_members,
                &rhs_run,
                &facts
            )),
            [false, true],
            "the impl alone against four members searches whole, and two members against four pair",
        );
    }

    #[test]
    fn a_use_never_pairs_with_an_impl() {
        assert_eq!(
            content_pairs("use a::b::c;\n", "impl X { fn f() { a::b::c(); } }\n"),
            Vec::<(usize, usize)>::new(),
            "the shared path weighs, but the two members are lists of different kinds",
        );
    }

    /// The pairs that [`pair_by_shared_content`] finds between the top-level
    /// items of `lhs` and `rhs`.
    fn content_pairs(lhs: &str, rhs: &str) -> Vec<(usize, usize)> {
        let (lhs_arena, lhs_root) = lower_rust(lhs);
        let (rhs_arena, rhs_root) = lower_rust(rhs);
        let lhs_run = list_children(&lhs_arena, lhs_root);
        let rhs_run = list_children(&rhs_arena, rhs_root);
        pair_by_shared_content(
            &lhs_arena,
            &rhs_arena,
            &lhs_run,
            &rhs_run,
            &ArenaFacts::default(),
        )
    }

    /// An `impl` with an unchanged 300-statement method and a changed one,
    /// against the same beside changed `use` lines and a new 300-statement
    /// module, as `(lhs, rhs)`.
    fn method_beside_new_module() -> (String, String) {
        let lets = |name: &str| -> String {
            (0..300)
                .map(|i| format!("let {name}{i} = {i};\n"))
                .collect()
        };
        let lhs = format!(
            "use crate::{{A, B}};\nimpl W {{ fn keep() {{ {} }} fn change() {{ old(); }} }}\n",
            lets("v"),
        );
        let rhs = format!(
            "use util::T;\nuse crate::{{S, A, B}};\n\
             impl W {{ fn keep() {{ {} }} fn change() {{ new(); }} }}\n\
             mod tests {{ fn t() {{ {} }} }}\n",
            lets("v"),
            lets("t"),
        );
        (lhs, rhs)
    }

    /// The sections that [`mark_unchanged`] leaves for `lhs` against `rhs`, as
    /// the texts of their members.
    fn section_texts<'a>(lhs: &'a str, rhs: &'a str) -> Vec<(Vec<&'a str>, Vec<&'a str>)> {
        let (lhs_arena, lhs_root) = lower_rust(lhs);
        let (rhs_arena, rhs_root) = lower_rust(rhs);
        let result = mark_unchanged(&lhs_arena, lhs_root, &rhs_arena, rhs_root);

        let texts = |arena: &SyntaxArena, source: &'a str, ids: &[SyntaxId]| -> Vec<&'a str> {
            ids.iter().map(|id| &source[span(arena, *id)]).collect()
        };
        result
            .sections
            .iter()
            .map(|(l, r)| (texts(&lhs_arena, lhs, l), texts(&rhs_arena, rhs, r)))
            .collect()
    }

    /// The byte span from the first atom under `id` to the last.
    fn span(arena: &SyntaxArena, id: SyntaxId) -> Range<usize> {
        match arena.get(id) {
            Syntax::Atom(atom) => atom.byte_range.clone(),
            Syntax::List(list) => {
                let first = list.children.first().expect("a lowered list has children");
                let last = list.children.last().expect("a lowered list has children");
                span(arena, *first).start..span(arena, *last).end
            },
        }
    }

    #[test]
    fn fully_distinct_inputs_have_only_pending_at_root_level() {
        // Different identifiers mean different content_ids; only nodes
        // that happen to share structure (e.g. empty parameter list) get
        // tagged unchanged. The root source_file is always pending.
        let lhs = "fn alpha() {}";
        let rhs = "fn beta() {}";
        let (lhs_arena, lhs_root) = lower_rust(lhs);
        let (rhs_arena, rhs_root) = lower_rust(rhs);
        let result = mark_unchanged(&lhs_arena, lhs_root, &rhs_arena, rhs_root);
        assert_eq!(result.lhs_changes.get(lhs_root), ChangeKind::Pending);
        assert_eq!(result.rhs_changes.get(rhs_root), ChangeKind::Pending);
    }

    #[test]
    fn lcs_pairs_in_order() {
        // Trivial sanity check on the LCS routine: input [A, B, C] and
        // [A, X, B] should produce [(0,0), (1,2)].
        let mut arena = SyntaxArena::default();
        use crate::structural_diff::{
            ContentId,
            arena::{Atom, AtomClass, Syntax},
        };
        let mk = |arena: &mut SyntaxArena, name: &str| {
            let id = ContentId::for_atom("ident", name);
            arena.alloc(Syntax::Atom(Atom {
                kind: "ident",
                class: AtomClass::Code,
                byte_range: 0..0,
                content_id: id,
                next_sibling: None,
            }))
        };
        let lhs_a = mk(&mut arena, "A");
        let lhs_b = mk(&mut arena, "B");
        let lhs_c = mk(&mut arena, "C");
        let rhs_a = mk(&mut arena, "A");
        let rhs_x = mk(&mut arena, "X");
        let rhs_b = mk(&mut arena, "B");
        let pairs = lcs_pairs(
            &arena,
            &arena,
            &[lhs_a, lhs_b, lhs_c],
            &[rhs_a, rhs_x, rhs_b],
        );
        assert_eq!(pairs, vec![(0, 0), (1, 2)]);
    }

    #[test]
    fn large_input_pairs_all_but_the_perturbation() {
        // Two 5000-element sequences differing at a single index. The DP
        // table this replaced would allocate a 25M-cell matrix. Histogram
        // stays linear in memory and pairs everything but the changed node.
        use crate::structural_diff::{
            ContentId,
            arena::{Atom, AtomClass, Syntax},
        };
        let mut arena = SyntaxArena::default();
        let mk = |arena: &mut SyntaxArena, name: &str| {
            arena.alloc(Syntax::Atom(Atom {
                kind: "ident",
                class: AtomClass::Code,
                byte_range: 0..0,
                content_id: ContentId::for_atom("ident", name),
                next_sibling: None,
            }))
        };
        let n = 5000usize;
        let mut lhs = Vec::with_capacity(n);
        let mut rhs = Vec::with_capacity(n);
        for i in 0..n {
            lhs.push(mk(&mut arena, &i.to_string()));
            let rhs_name = if i == 2500 {
                "novel".to_string()
            } else {
                i.to_string()
            };
            rhs.push(mk(&mut arena, &rhs_name));
        }
        let pairs = lcs_pairs(&arena, &arena, &lhs, &rhs);
        assert_eq!(pairs.len(), n - 1);
        assert_eq!(pairs.first(), Some(&(0, 0)));
        assert_eq!(pairs.last(), Some(&(n - 1, n - 1)));
    }
}
