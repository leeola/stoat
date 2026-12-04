//! Tree-aware structural diff entry points.
//!
//! [`prepare_per_file`] runs the stages that one file needs. It parses both
//! sides, lowers each tree into a [`SyntaxArena`], and tags the trivially
//! unchanged subtrees with [`mark_unchanged`], which leaves the rest as changed
//! sections. Each section gets a search of its own, [`shortest_path`], under a
//! vertex cap and a cancel flag. Then [`fix_all_sliders`] moves each ambiguous
//! boundary next to a structural cue.
//!
//! [`finalize_per_file`] turns one prepared file and its move records into a
//! [`DiffResult`]. It collects each side's change map into [`DiffChange`]s,
//! pairs the replaced atoms, and refines the prose pairs. The move records come
//! from [`finalize_single`] for one file, and from [`diff_changeset_from_slots`]
//! across every file of a changeset.
//!
//! A side that fails to parse, or that is over [`DEFAULT_BYTE_LIMIT`], gets no
//! prepared file, so the caller takes the line diff.

use super::{
    arena::{Syntax, SyntaxArena, SyntaxId},
    dijkstra::{populate_change_map, shortest_path, PathPairs, SearchOutcome, DEFAULT_GRAPH_LIMIT},
    fx::FxBuildHasher,
    graph::{is_comment_atom, is_string_atom},
    line_diff,
    lower::lower_tree,
    moves::{find_moves_changeset, ChangesetMoveRecord, FileMoveInput},
    sliders::fix_all_sliders,
    unchanged::{mark_unchanged, ChangeKind, ChangeMap},
    BufferRef, ChangeKind as DiffChangeKind, DiffChange, DiffResult, FileDiffInput, MatchedPair,
    MatchedPairs, MoveMetadata, MoveSource, Side,
};
use crate::{parse, Language};
use std::{
    collections::{HashMap, VecDeque},
    marker::PhantomData,
    ops::Range,
    sync::{atomic::AtomicBool, Arc, Mutex, MutexGuard},
};
use tree_sitter::Tree;

/// The size in bytes above which a side skips the tree pass and diffs by lines.
///
/// Parsing, lowering, and searching cost time and memory in proportion to the
/// file. A data file of a few megabytes costs a second or more and hundreds of
/// megabytes per diff. The editor repeats that diff after each settled edit.
/// At this size a diff costs about 0.2 s and 100 MB, and the value matches
/// difftastic's default.
pub const DEFAULT_BYTE_LIMIT: usize = 1_000_000;

/// Run the structural diff of two source strings, with moves found within the
/// one file and the matched token pairs collected.
///
/// Returns `None` when either side fails to parse or is over
/// [`DEFAULT_BYTE_LIMIT`], so the caller falls back to [`super::diff_lines`].
/// A section whose search passes the vertex cap keeps the preprocessing's
/// answer, and [`DiffResult::unsearched`] lists its bytes.
///
/// See also:
/// - [`super::diff_with_language_or_lines`] for the diff and its fallback in one call.
/// - [`diff_with_language_cancellable`] to cancel the search, reuse a parsed tree, or skip the
///   token pairs.
pub fn diff_with_language(language: &Arc<Language>, lhs: &str, rhs: &str) -> Option<DiffResult> {
    diff_with_language_cancellable(language, lhs, rhs, None, None, None, MatchedPairs::Collect)
}

/// Parsed trees kept by the text they came from, so a side that has not
/// changed is parsed once across the diffs that read it.
///
/// Two repeats make this worth keeping. A review refresh re-diffs files whose
/// base commit has not moved, and a three-way merge diffs both sides against
/// one ancestor, so the base text arrives already parsed more often than not.
/// Parsing dominates the per-file cost, which turns the repeat into a hash.
///
/// A base also keeps its lowered arena beside its tree. An editor diffs its
/// buffer against one base after every settled edit, and lowering the base
/// costs about as much as lowering the buffer. A diff takes the arena out for
/// its search and puts it back when its prepared file drops.
#[derive(Default)]
pub struct TreeMemo {
    entries: VecDeque<(TreeKey, Tree, Option<LoweredBase>)>,
}

/// A base side's lowered arena and root, kept in a [`TreeMemo`] beside the
/// base's tree.
///
/// Its sibling links are the ones [`SyntaxArena::link_siblings`] sets. A search
/// relinks the runs it walks, so a prepared file restores the links before it
/// puts the arena back.
struct LoweredBase {
    arena: SyntaxArena,
    root: SyntaxId,
}

/// A shared [`TreeMemo`]. Callers that want hits across separate diffs hold
/// one and hand it to each.
pub type TreeCache = Arc<Mutex<TreeMemo>>;

/// The text a tree was parsed from, plus the language that parsed it. Two
/// languages over identical text produce different trees, so the name is part
/// of the key.
type TreeKey = ([u8; 32], &'static str);

/// How many trees a memo holds before the oldest is dropped.
///
/// A diff reads one base per file, and the runs that repeat are a refresh over
/// the files on screen or a merge over one ancestor, so the working set is
/// small. Trees are large enough that keeping more of them to catch a rarer
/// hit is the wrong trade.
///
/// An entry for a base also holds its lowered arena, about 110 bytes per node
/// and a copy of the text, so a base the size of app.rs adds about 8 MB.
const MEMO_CAPACITY: usize = 8;

impl TreeMemo {
    /// How many trees the memo holds, at most `MEMO_CAPACITY`.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn get(&self, key: &TreeKey) -> Option<Tree> {
        self.entries
            .iter()
            .find(|(entry, _, _)| entry == key)
            .map(|(_, tree, _)| tree.clone())
    }

    fn insert(&mut self, key: TreeKey, tree: Tree) {
        if self.entries.iter().any(|(entry, _, _)| *entry == key) {
            return;
        }
        if self.entries.len() == MEMO_CAPACITY {
            self.entries.pop_front();
        }
        self.entries.push_back((key, tree, None));
    }

    /// Take the lowered arena of `key`'s entry, which leaves the slot empty
    /// while one diff searches the arena.
    fn take_lowered(&mut self, key: &TreeKey) -> Option<LoweredBase> {
        self.entries
            .iter_mut()
            .find(|(entry, _, _)| entry == key)?
            .2
            .take()
    }

    /// Put `lowered` in the slot of `key`'s entry.
    ///
    /// Two diffs of one base that run at once each lower an arena. The one that
    /// gets back first fills the slot, and the other arena drops. An entry that
    /// the memo dropped meanwhile takes nothing.
    fn return_lowered(&mut self, key: &TreeKey, lowered: LoweredBase) {
        let entry = self.entries.iter_mut().find(|(entry, _, _)| entry == key);
        if let Some((_, _, slot)) = entry
            && slot.is_none()
        {
            *slot = Some(lowered);
        }
    }
}

/// Parse `text`, answering from `memo` when it has already parsed that exact
/// text with that language.
///
/// The parse runs outside the lock, which a miss holds only long enough to
/// look up and to store. Callers run several diffs at once on a blocking pool
/// over one memo, and parsing under the lock queues every one of them behind
/// whichever got there first.
///
/// Two diffs missing at once both parse, which is the price. Identical text and
/// language give identical trees, so whichever lands first is kept.
///
/// A text over [`DEFAULT_BYTE_LIMIT`] parses but stays out of the memo. A tree
/// takes many times the memory of its text, so one large file kept here holds
/// hundreds of megabytes after its diff ends.
pub fn parse_memoized(
    language: &Arc<Language>,
    text: &str,
    memo: Option<&TreeCache>,
) -> Option<Tree> {
    parse_memoized_within(language, text, memo, DEFAULT_BYTE_LIMIT)
}

/// [`parse_memoized`] with `retain_limit` as the size above which a tree stays
/// out of `memo`.
fn parse_memoized_within(
    language: &Arc<Language>,
    text: &str,
    memo: Option<&TreeCache>,
    retain_limit: usize,
) -> Option<Tree> {
    match MemoSlot::new(language, text, memo, retain_limit) {
        Some(slot) => slot.parse(language, text),
        None => parse(language, text, None),
    }
}

/// Where a [`TreeMemo`] keeps the tree of one text, and its lowered arena when
/// the text is a base.
struct MemoSlot {
    memo: TreeCache,
    key: TreeKey,
}

impl MemoSlot {
    /// The slot of `text` parsed as `language` in `memo`, or `None` when there is
    /// no memo or `text` is over `retain_limit`.
    ///
    /// A text over the limit is never stored, so a lookup for it always misses.
    fn new(
        language: &Language,
        text: &str,
        memo: Option<&TreeCache>,
        retain_limit: usize,
    ) -> Option<Self> {
        let memo = memo.filter(|_| text.len() <= retain_limit)?;
        Some(Self {
            memo: Arc::clone(memo),
            key: (blake3::hash(text.as_bytes()).into(), language.name),
        })
    }

    /// Parse `text`, answering from the memo when the slot holds a tree, and
    /// filling the slot when it does not.
    fn parse(&self, language: &Arc<Language>, text: &str) -> Option<Tree> {
        if let Some(tree) = self.lock().get(&self.key) {
            return Some(tree);
        }

        let tree = parse(language, text, None)?;
        self.lock().insert(self.key, tree.clone());
        Some(tree)
    }

    fn take_lowered(&self) -> Option<LoweredBase> {
        self.lock().take_lowered(&self.key)
    }

    /// Put `lowered` back in the slot.
    ///
    /// A poisoned lock drops `lowered` instead, which costs the next diff only
    /// its head start. This runs from a drop, and a panic in a drop during an
    /// unwind aborts the process.
    fn return_lowered(&self, lowered: LoweredBase) {
        if let Ok(mut memo) = self.memo.lock() {
            memo.return_lowered(&self.key, lowered);
        }
    }

    fn lock(&self) -> MutexGuard<'_, TreeMemo> {
        self.memo.lock().expect("tree memo poisoned")
    }
}

/// Variant of [`diff_with_language`] that accepts an optional
/// cancellation flag. The Dijkstra search polls the flag periodically
/// and returns `ExceededGraphLimit` on cancel, which cleanly drops
/// through to the preprocessing-only diff. Intended for
/// cancel-on-edit scheduling: the caller sets the flag when a newer
/// edit supersedes the in-flight job.
///
/// Either side over [`DEFAULT_BYTE_LIMIT`] answers `None` before any parse,
/// as a parse failure does.
///
/// `memo` retains the parsed `lhs` tree, so a caller diffing the same base
/// repeatedly parses it once. Pass [`None`] to parse both sides every call.
///
/// `rhs_tree` is an already-parsed tree for the exact bytes of `rhs`, which
/// spares the call the parse that dominates its cost. A tree from a different
/// grammar is ignored rather than trusted, so a caller whose language and tree
/// disagree gets a correct diff at full price. Pass [`None`] to parse `rhs`.
///
/// `pairs` says whether [`DiffResult::matched`] is filled. A caller that reads
/// only the changes passes [`MatchedPairs::Skip`] and pays no pairing walk.
pub fn diff_with_language_cancellable(
    language: &Arc<Language>,
    lhs: &str,
    rhs: &str,
    cancel: Option<&AtomicBool>,
    memo: Option<&TreeCache>,
    rhs_tree: Option<&Tree>,
    pairs: MatchedPairs,
) -> Option<DiffResult> {
    let prepared = prepare_diff(language, lhs, rhs, cancel, memo, rhs_tree)?;
    Some(finalize_single(&prepared, pairs))
}

/// A parsed-and-preprocessed file diff, retained across the two finalize
/// passes it can feed. The single-file [`finalize_single`] and the
/// cross-file [`diff_changeset_from_slots`] both consume it, so the
/// expensive per-file stages run once even when a file needs both.
///
/// The `'a` lifetime ties the value to the source texts it was prepared
/// from, which finalizing reads to refine each replaced pair. Dropping the
/// value puts a memoized base's lowered arena back in its memo.
pub struct PreparedDiff<'a> {
    pub(super) prepared: PreparedFile<'a>,
    _marker: PhantomData<&'a str>,
}

/// Run the parse / lower / preprocess / Dijkstra / slider stages for one
/// file and retain the result. Returns `None` if either side is over
/// [`DEFAULT_BYTE_LIMIT`] or fails to parse, mirroring the
/// [`diff_with_language`] fallback contract.
///
/// The retained value can be finalized once per pass it participates in,
/// so a file that is both streamed on its own and folded into a changeset
/// pays the per-file stages a single time.
pub fn prepare_diff<'a>(
    language: &Arc<Language>,
    lhs: &'a str,
    rhs: &'a str,
    cancel: Option<&AtomicBool>,
    memo: Option<&TreeCache>,
    rhs_tree: Option<&Tree>,
) -> Option<PreparedDiff<'a>> {
    prepare_per_file(language, lhs, rhs, cancel, memo, rhs_tree, Limits::DEFAULT).map(|prepared| {
        PreparedDiff {
            prepared,
            _marker: PhantomData,
        }
    })
}

/// Finalize one prepared file on its own, detecting moves within that
/// file only.
///
/// The single-file move pass runs on clones of the change maps, so the
/// prepared maps stay pristine and the same [`PreparedDiff`] can still
/// feed a later [`diff_changeset_from_slots`] cross-file pass.
///
/// `pairs` says whether [`DiffResult::matched`] is filled.
pub fn finalize_single(prepared: &PreparedDiff<'_>, pairs: MatchedPairs) -> DiffResult {
    finalize_single_parts(prepared, pairs).0
}

/// [`finalize_single`], with the left and right change maps as the in-file
/// move pass leaves them.
///
/// A node that the maps leave `Pending` paired with nothing in this file.
/// [`super::finalize_single_with_residue`] keeps those nodes for the pairing
/// across files.
pub(super) fn finalize_single_parts(
    prepared: &PreparedDiff<'_>,
    pairs: MatchedPairs,
) -> (DiffResult, ChangeMap, ChangeMap) {
    let p = &prepared.prepared;
    let mut lhs_changes = p.lhs_changes.clone();
    let mut rhs_changes = p.rhs_changes.clone();

    let records = {
        let mut input = [FileMoveInput {
            lhs_arena: &p.lhs_arena,
            rhs_arena: &p.rhs_arena,
            lhs_changes: &mut lhs_changes,
            rhs_changes: &mut rhs_changes,
        }];
        find_moves_changeset(&mut input)
    };

    let no_buffer: [Option<&BufferRef>; 1] = [None];
    let views: [PreparedFileView<'_>; 1] = [PreparedFileView {
        lhs_arena: &p.lhs_arena,
        rhs_arena: &p.rhs_arena,
        lhs_lines: &p.lhs_lines,
        rhs_lines: &p.rhs_lines,
    }];
    let mut result = finalize_per_file(
        p,
        &lhs_changes,
        &rhs_changes,
        0,
        &records,
        &no_buffer,
        &views,
    );
    if pairs == MatchedPairs::Collect {
        result.matched = matched_atom_pairs(p, &lhs_changes, &rhs_changes);
    }
    (result, lhs_changes, rhs_changes)
}

/// Run [`diff_with_language`]-quality diffs across a multi-file
/// changeset. Move detection runs over the union of all per-file
/// arenas so a function migrating from `inputs[i].buffer` to
/// `inputs[j].buffer` is tagged [`super::ChangeKind::Moved`] (with
/// [`MoveSource::buffer`] identifying the counterpart file) instead
/// of surfacing as a deletion in `i` plus an addition in `j`.
///
/// Returns one [`DiffResult`] per input in input order. Inputs whose
/// `language` is `None`, whose side is over [`DEFAULT_BYTE_LIMIT`], or
/// whose parse fails fall back to [`super::diff_lines`] for that file and
/// do not participate in cross-file move detection.
///
/// `memo` retains each input's parsed `lhs_text`, so re-running a changeset
/// whose bases have not moved parses none of them again. Pass [`None`] to
/// parse every side afresh.
pub fn diff_changeset(inputs: Vec<FileDiffInput<'_>>, memo: Option<&TreeCache>) -> Vec<DiffResult> {
    let slots: Vec<ChangesetSlot<'_>> = inputs
        .into_iter()
        .map(|input| {
            let FileDiffInput {
                buffer,
                language,
                lhs_text,
                rhs_text,
            } = input;
            match language.as_ref() {
                Some(lang) => match prepare_diff(lang, lhs_text, rhs_text, None, memo, None) {
                    Some(prepared) => ChangesetSlot::Prepared(buffer, Box::new(prepared)),
                    None => ChangesetSlot::LineDiff {
                        lhs: lhs_text,
                        rhs: rhs_text,
                    },
                },
                None => ChangesetSlot::LineDiff {
                    lhs: lhs_text,
                    rhs: rhs_text,
                },
            }
        })
        .collect();
    diff_changeset_from_slots(slots)
}

/// One entry in a [`diff_changeset_from_slots`] call. A `Prepared` slot
/// carries a file already run through [`prepare_diff`], tagged with the
/// [`BufferRef`] that identifies it as a possible cross-file move
/// counterpart. A `LineDiff` slot falls back to a line diff and sits out
/// move detection.
pub enum ChangesetSlot<'a> {
    Prepared(BufferRef, Box<PreparedDiff<'a>>),
    LineDiff { lhs: &'a str, rhs: &'a str },
}

/// Finalize a changeset from already-prepared slots. Move detection runs
/// over the union of every `Prepared` slot's arenas, so a subtree
/// migrating between files is tagged [`super::ChangeKind::Moved`] rather
/// than surfacing as a deletion plus an addition.
///
/// Returns one [`DiffResult`] per slot in slot order. The cross-file move
/// pass mutates each prepared slot's change maps in place, so a slot must
/// not be finalized again after this call.
pub fn diff_changeset_from_slots(mut slots: Vec<ChangesetSlot<'_>>) -> Vec<DiffResult> {
    let cs_records = {
        let mut move_inputs: Vec<FileMoveInput<'_>> = Vec::new();
        for slot in slots.iter_mut() {
            if let ChangesetSlot::Prepared(_, pd) = slot {
                let p = &mut pd.prepared;
                move_inputs.push(FileMoveInput {
                    lhs_arena: &p.lhs_arena,
                    rhs_arena: &p.rhs_arena,
                    lhs_changes: &mut p.lhs_changes,
                    rhs_changes: &mut p.rhs_changes,
                });
            }
        }
        find_moves_changeset(&mut move_inputs)
    };

    // cs_records index into the Prepared-only move_inputs slice, in slot
    // order. Map each Prepared slot back to its structural index so
    // finalize_per_file can identify this file's records.
    let structural_idx: Vec<Option<usize>> = {
        let mut next_struct = 0usize;
        slots
            .iter()
            .map(|slot| match slot {
                ChangesetSlot::Prepared(..) => {
                    let i = next_struct;
                    next_struct += 1;
                    Some(i)
                },
                ChangesetSlot::LineDiff { .. } => None,
            })
            .collect()
    };

    let buffer_refs: Vec<Option<&BufferRef>> = slots
        .iter()
        .filter_map(|slot| match slot {
            ChangesetSlot::Prepared(buffer, _) => Some(Some(buffer)),
            ChangesetSlot::LineDiff { .. } => None,
        })
        .collect();

    let views: Vec<PreparedFileView<'_>> = slots
        .iter()
        .filter_map(|slot| match slot {
            ChangesetSlot::Prepared(_, pd) => {
                let p = &pd.prepared;
                Some(PreparedFileView {
                    lhs_arena: &p.lhs_arena,
                    rhs_arena: &p.rhs_arena,
                    lhs_lines: &p.lhs_lines,
                    rhs_lines: &p.rhs_lines,
                })
            },
            ChangesetSlot::LineDiff { .. } => None,
        })
        .collect();

    slots
        .iter()
        .enumerate()
        .map(|(slot_idx, slot)| match slot {
            ChangesetSlot::Prepared(_, pd) => {
                let p = &pd.prepared;
                let my_struct_idx = structural_idx[slot_idx].expect("prepared slot");
                DiffResult {
                    matched: matched_atom_pairs(p, &p.lhs_changes, &p.rhs_changes),
                    ..finalize_per_file(
                        p,
                        &p.lhs_changes,
                        &p.rhs_changes,
                        my_struct_idx,
                        &cs_records,
                        &buffer_refs,
                        &views,
                    )
                }
            },
            ChangesetSlot::LineDiff { lhs, rhs } => line_diff::diff_lines(lhs, rhs),
        })
        .collect()
}

/// Per-file output of [`prepare_per_file`], holding the
/// parsed-and-preprocessed state that the move pass mutates and that
/// [`finalize_per_file`] consumes to emit a [`DiffResult`]. The
/// identifying [`BufferRef`] travels alongside in [`ChangesetSlot`]
/// rather than here, since single-file diffs have no buffer.
pub(super) struct PreparedFile<'a> {
    pub(super) lhs_arena: SyntaxArena,
    pub(super) rhs_arena: SyntaxArena,
    lhs_root: SyntaxId,
    rhs_root: SyntaxId,
    lhs_changes: ChangeMap,
    rhs_changes: ChangeMap,
    pub(super) lhs_lines: LineIndex,
    pub(super) rhs_lines: LineIndex,
    /// The source texts the change byte ranges index into, retained so
    /// [`finalize_per_file`] can char-refine each `Replaced` pair.
    lhs_text: &'a str,
    rhs_text: &'a str,
    /// The atom pairs behind the search's replacement edges, gathered over
    /// every section. [`pair_replaced_atoms`] turns these into `Replaced`
    /// pairs, so a section whose search hit the graph limit contributes none
    /// and its runs stay `Novel`.
    replaced_atoms: Vec<(SyntaxId, SyntaxId)>,
    /// The node pairs the preprocessing and the search matched whole, each a
    /// subtree equal on both sides. [`matched_atom_pairs`] expands them into
    /// the token pairs of the result.
    matched_nodes: Vec<(SyntaxId, SyntaxId)>,
    /// The list pairs the preprocessing and the search entered together, whose
    /// children differ. [`matched_atom_pairs`] climbs through them from a token
    /// pair.
    entered_lists: Vec<(SyntaxId, SyntaxId)>,
    /// The byte spans, lhs then rhs, of the sections whose search passed the
    /// vertex cap or was cancelled, which [`DiffResult::unsearched`] reports.
    unsearched: Vec<(Range<usize>, Range<usize>)>,
    /// The memo slot of the base, which takes `lhs_arena` back when the file
    /// drops. `None` when the diff ran with no memo or the base is too large to
    /// keep.
    base_slot: Option<MemoSlot>,
}

/// The arena goes back on drop rather than when the search ends, because
/// finalizing reads `lhs_arena` after [`prepare_per_file`] returns.
impl Drop for PreparedFile<'_> {
    fn drop(&mut self) {
        let Some(slot) = self.base_slot.take() else {
            return;
        };
        // The search relinked the runs it walked, and the next diff of this base
        // walks the links that the lowering set.
        let mut arena = std::mem::take(&mut self.lhs_arena);
        arena.link_siblings();
        slot.return_lowered(LoweredBase {
            arena,
            root: self.lhs_root,
        });
    }
}

/// Borrowed view of the arenas + line indices for one prepared file.
/// Used by [`build_move_metadata_changeset`] when materialising
/// [`MoveSource`]s for cross-file moves.
pub(super) struct PreparedFileView<'a> {
    pub(super) lhs_arena: &'a SyntaxArena,
    pub(super) rhs_arena: &'a SyntaxArena,
    pub(super) lhs_lines: &'a LineIndex,
    pub(super) rhs_lines: &'a LineIndex,
}

/// The bounds that [`prepare_per_file`] runs one file under.
#[derive(Clone, Copy)]
struct Limits {
    /// The size in bytes above which a side skips the tree pass.
    bytes: usize,
    /// The vertex count past which a section's search gives up.
    vertices: usize,
}

impl Limits {
    /// The bounds of every public entry point.
    const DEFAULT: Self = Self {
        bytes: DEFAULT_BYTE_LIMIT,
        vertices: DEFAULT_GRAPH_LIMIT,
    };
}

/// Run the parse / lower / preprocess / Dijkstra / slider stages for
/// one file. Returns `None` if either side is over `limits.bytes` bytes or
/// fails to parse, mirroring the [`diff_with_language`] fallback contract.
/// The caller then routes that file through [`super::diff_lines`].
fn prepare_per_file<'a>(
    language: &Arc<Language>,
    lhs: &'a str,
    rhs: &'a str,
    cancel: Option<&AtomicBool>,
    memo: Option<&TreeCache>,
    rhs_tree: Option<&Tree>,
    limits: Limits,
) -> Option<PreparedFile<'a>> {
    if lhs.len() > limits.bytes || rhs.len() > limits.bytes {
        return None;
    }

    // Only `lhs` is memoized. It is the base in every caller, where `rhs` is
    // the buffer being edited, so retaining `rhs` would never be read back and
    // would evict live base entries.
    let base_slot = MemoSlot::new(language, lhs, memo, DEFAULT_BYTE_LIMIT);

    // A tree built from another grammar aborts the process inside tree-sitter,
    // so the guard lives here rather than at each caller. Editors reach this
    // with a tree from whatever language the buffer carries, and a language
    // override moves that away from the path-derived language used to diff.
    let parsed;
    let rhs_tree = match rhs_tree.filter(|tree| *tree.language() == language.grammar) {
        Some(tree) => tree,
        None => {
            parsed = parse(language, rhs, None)?;
            &parsed
        },
    };

    // A memoized base comes back lowered, so only a miss parses and lowers it.
    let (mut lhs_arena, lhs_root) = match base_slot.as_ref().and_then(MemoSlot::take_lowered) {
        Some(LoweredBase { arena, root }) => (arena, root),
        None => {
            let lhs_tree = match &base_slot {
                Some(slot) => slot.parse(language, lhs)?,
                None => parse(language, lhs, None)?,
            };
            lower_tree(&lhs_tree, Arc::from(lhs))
        },
    };
    let (mut rhs_arena, rhs_root) = lower_tree(rhs_tree, Arc::from(rhs));

    let mut preprocess = mark_unchanged(&lhs_arena, lhs_root, &rhs_arena, rhs_root);

    // Run the Dijkstra search per changed section rather than over the whole
    // file, so a small edit only explores its own region and only that section
    // can hit the graph cap. Take the sections out so the loop is free to
    // mutate the change maps in place.
    let sections = std::mem::take(&mut preprocess.sections);
    let mut pairs = PathPairs {
        unchanged: std::mem::take(&mut preprocess.pairs),
        entered: std::mem::take(&mut preprocess.entered),
        ..PathPairs::default()
    };
    let mut unsearched = Vec::new();
    for (lhs_run, rhs_run) in &sections {
        // A section empty on one side is a pure insertion or deletion. Its
        // nodes stay Pending, and collect_changes emits them as Novel, so there
        // is nothing to search.
        if lhs_run.is_empty() || rhs_run.is_empty() {
            continue;
        }
        // Isolate each run into its own sibling chain so the search stops at the
        // section boundary instead of walking into the rest of the file.
        lhs_arena.relink_run(lhs_run);
        rhs_arena.relink_run(rhs_run);
        match shortest_path(
            &lhs_arena,
            &rhs_arena,
            lhs_run.first().copied(),
            rhs_run.first().copied(),
            limits.vertices,
            cancel,
        ) {
            SearchOutcome::Found(path) => {
                populate_change_map(
                    &lhs_arena,
                    &rhs_arena,
                    &path,
                    &mut preprocess.lhs_changes,
                    &mut preprocess.rhs_changes,
                    &mut pairs,
                );
            },
            // A cancelled search lands here too, and its section is just as
            // unanswered.
            SearchOutcome::ExceededGraphLimit => {
                unsearched.push((run_span(&lhs_arena, lhs_run), run_span(&rhs_arena, rhs_run)));
            },
        }
    }

    fix_all_sliders(
        &lhs_arena,
        lhs_root,
        &mut preprocess.lhs_changes,
        &mut pairs.unchanged,
        Side::Lhs,
    );
    fix_all_sliders(
        &rhs_arena,
        rhs_root,
        &mut preprocess.rhs_changes,
        &mut pairs.unchanged,
        Side::Rhs,
    );

    Some(PreparedFile {
        lhs_arena,
        rhs_arena,
        lhs_root,
        rhs_root,
        lhs_changes: preprocess.lhs_changes,
        rhs_changes: preprocess.rhs_changes,
        lhs_lines: LineIndex::new(lhs),
        rhs_lines: LineIndex::new(rhs),
        lhs_text: lhs,
        rhs_text: rhs,
        replaced_atoms: pairs.replaced,
        matched_nodes: pairs.unchanged,
        entered_lists: pairs.entered,
        unsearched,
        base_slot,
    })
}

/// The bytes from the start of the first node of `run` to the end of its last.
fn run_span(arena: &SyntaxArena, run: &[SyntaxId]) -> Range<usize> {
    match (run.first(), run.last()) {
        (Some(&first), Some(&last)) => {
            arena.full_byte_range(first).start..arena.full_byte_range(last).end
        },
        _ => 0..0,
    }
}

/// Convert a prepared file's residual change maps and the changeset's
/// move records into a [`DiffResult`]. `my_idx` is this file's index
/// in the structural slice (`buffer_refs` and `views`); records whose
/// `rhs_target.0` or any `lhs_sources[*].0` equals `my_idx` contribute
/// metadata for this file.
///
/// The result holds no [`MatchedPair`]s. A caller that wants them adds
/// [`matched_atom_pairs`], so a caller that reads only the changes pays no
/// pairing walk.
fn finalize_per_file(
    prepared: &PreparedFile<'_>,
    lhs_changes: &ChangeMap,
    rhs_changes: &ChangeMap,
    my_idx: usize,
    cs_records: &[ChangesetMoveRecord],
    buffer_refs: &[Option<&BufferRef>],
    views: &[PreparedFileView<'_>],
) -> DiffResult {
    let lhs_meta = build_move_metadata_changeset(cs_records, my_idx, Side::Lhs, buffer_refs, views);
    let rhs_meta = build_move_metadata_changeset(cs_records, my_idx, Side::Rhs, buffer_refs, views);

    let mut changes = Vec::new();
    collect_changes(
        &prepared.lhs_arena,
        prepared.lhs_root,
        lhs_changes,
        &lhs_meta,
        Side::Lhs,
        &mut changes,
    );
    collect_changes(
        &prepared.rhs_arena,
        prepared.rhs_root,
        rhs_changes,
        &rhs_meta,
        Side::Rhs,
        &mut changes,
    );
    changes.sort_by_key(|c| (c.byte_range.start, c.byte_range.end));
    pair_replaced_atoms(
        &mut changes,
        &prepared.replaced_atoms,
        &prepared.lhs_arena,
        &prepared.rhs_arena,
    );
    let unchanged_lines =
        super::refine::refine_replaced_pairs(&mut changes, prepared.lhs_text, prepared.rhs_text);

    DiffResult {
        changes,
        fell_back_to_line_diff: false,
        matched: Vec::new(),
        unchanged_lines,
        unsearched: prepared.unsearched.clone(),
    }
}

/// Expand each node pair matched whole into the atom pairs beneath it, in lhs
/// order, keeping only the pairs whose paired structure starts their lines.
///
/// Two matched nodes share one content id, so their subtrees share one shape,
/// and a lockstep walk pairs each atom with its counterpart. A bracket is an
/// atom child of its list, so the walk pairs delimiters too. An atom pair also
/// needs equal text, so a content id collision never pairs unequal tokens.
///
/// A pair then climbs through the list pairs around it, each entered together
/// or equal in content, to the outermost one. The walk keeps the pair only when
/// that list pair starts at or before the first non-blank byte of the token's
/// line on both sides. With no list pair around it, the token itself must start
/// there.
///
/// Line alignment pins rows by these pairs. Without the climb, a token kept
/// inside a statement that is novel on both sides pins its line. A removed line
/// then lands in the middle of the block that replaced it.
///
/// Two lists equal in content count even when the diff matched only their
/// parts. The preprocessing pairs a statement with the statement whose new `if`
/// holds its copy, and the search then matches the copy's tokens one by one.
///
/// The slider and move passes retag atoms after the pairs were recorded, so a
/// pair is dropped when either atom is no longer `Unchanged`. A zero-width atom
/// marks nothing in [`walk_emit_atoms`] and pairs nothing here.
fn matched_atom_pairs(
    prepared: &PreparedFile<'_>,
    lhs_changes: &ChangeMap,
    rhs_changes: &ChangeMap,
) -> Vec<MatchedPair> {
    let mut atoms = Vec::new();
    let mut stack = Vec::new();
    for &pair in &prepared.matched_nodes {
        stack.push(pair);
        while let Some((lhs_id, rhs_id)) = stack.pop() {
            match (
                prepared.lhs_arena.get(lhs_id),
                prepared.rhs_arena.get(rhs_id),
            ) {
                (Syntax::Atom(lhs), Syntax::Atom(rhs)) => {
                    if prepared.lhs_arena.text(lhs) == prepared.rhs_arena.text(rhs)
                        && !lhs.byte_range.is_empty()
                        && lhs_changes.get(lhs_id) == ChangeKind::Unchanged
                        && rhs_changes.get(rhs_id) == ChangeKind::Unchanged
                    {
                        atoms.push((lhs_id, rhs_id));
                    }
                },
                (Syntax::List(lhs), Syntax::List(rhs))
                    if lhs.children.len() == rhs.children.len() =>
                {
                    stack.extend(
                        lhs.children
                            .iter()
                            .copied()
                            .zip(rhs.children.iter().copied()),
                    );
                },
                _ => {},
            }
        }
    }

    let entered: HashMap<SyntaxId, SyntaxId, FxBuildHasher> =
        prepared.entered_lists.iter().copied().collect();
    let paired = |lhs: SyntaxId, rhs: SyntaxId| {
        entered.get(&lhs) == Some(&rhs)
            || prepared.lhs_arena.get(lhs).content_id() == prepared.rhs_arena.get(rhs).content_id()
    };

    let lhs_parents = prepared.lhs_arena.parents();
    let rhs_parents = prepared.rhs_arena.parents();
    let mut matched: Vec<MatchedPair> = atoms
        .into_iter()
        .filter_map(|(lhs_id, rhs_id)| {
            let (mut lhs_top, mut rhs_top) = (lhs_id, rhs_id);
            while let (Some(lhs_parent), Some(rhs_parent)) =
                (lhs_parents[lhs_top.0], rhs_parents[rhs_top.0])
                && paired(lhs_parent, rhs_parent)
            {
                (lhs_top, rhs_top) = (lhs_parent, rhs_parent);
            }

            let lhs = prepared.lhs_arena.full_byte_range(lhs_id);
            let rhs = prepared.rhs_arena.full_byte_range(rhs_id);
            let lhs_starts = prepared.lhs_arena.full_byte_range(lhs_top).start
                <= line_head(prepared.lhs_text, &prepared.lhs_lines, lhs.start);
            let rhs_starts = prepared.rhs_arena.full_byte_range(rhs_top).start
                <= line_head(prepared.rhs_text, &prepared.rhs_lines, rhs.start);
            (lhs_starts && rhs_starts).then_some(MatchedPair { lhs, rhs })
        })
        .collect();

    matched.sort_by_key(|pair| pair.lhs.start);
    matched
}

/// Walk an arena depth-first and emit one [`DiffChange`] per maximal
/// contiguous run of [`Syntax::Atom`] nodes with the same classification.
/// Pending atoms become [`DiffChangeKind::Novel`] runs (the ones the
/// search matched are paired into `Replaced` by
/// [`pair_replaced_atoms`], and the rest stay Novel); atoms tagged
/// Moved by [`find_moves`] or sitting inside a moved subtree become
/// [`DiffChangeKind::Moved`] runs with the shared
/// [`MoveMetadata`] attached. A Moved run never coalesces with a
/// Novel run even if byte-adjacent, and two adjacent Moved runs with
/// different metadata stay separate so downstream callers can offer
/// per-move jump actions.
pub(super) fn collect_changes(
    arena: &SyntaxArena,
    root: SyntaxId,
    changes: &ChangeMap,
    metadata: &HashMap<SyntaxId, Arc<MoveMetadata>>,
    side: Side,
    out: &mut Vec<DiffChange>,
) {
    let mut current: Option<Run> = None;
    walk_emit_atoms(
        arena,
        root,
        changes,
        metadata,
        &mut |kind, meta, byte_range, prose| {
            let atom = Run {
                kind,
                meta,
                byte_range,
                prose,
            };
            match &mut current {
                Some(run) => {
                    if !run.take(&atom) {
                        out.push(run.finish(side));
                        *run = atom;
                    }
                },
                None => current = Some(atom),
            }
        },
    );
    if let Some(run) = current {
        out.push(run.finish(side));
    }
}

/// A stretch of same-kind atoms being coalesced, before it becomes a
/// [`DiffChange`]. One atom is a run of length one.
struct Run {
    kind: DiffChangeKind,
    meta: Option<Arc<MoveMetadata>>,
    byte_range: Range<usize>,
    prose: bool,
}

impl Run {
    /// Take `atom` into this run, or refuse it and report false.
    ///
    /// An atom joins only where it continues the run exactly: the same kind,
    /// the same move metadata, and no byte between it and the run's end.
    ///
    /// A run stops being prose the moment it takes one code atom, because that
    /// atom carries the token boundary the changed chars can be read against.
    fn take(&mut self, atom: &Run) -> bool {
        if self.kind != atom.kind
            || !arc_opt_eq(&self.meta, &atom.meta)
            || self.byte_range.end != atom.byte_range.start
        {
            return false;
        }
        self.byte_range.end = atom.byte_range.end;
        self.prose &= atom.prose;
        true
    }

    fn finish(&self, side: Side) -> DiffChange {
        DiffChange {
            side,
            byte_range: self.byte_range.clone(),
            kind: self.kind,
            move_metadata: self.meta.clone(),
            pair_id: None,
            deletion_rhs_anchor: None,
            refined_spans: None,
            prose: self.prose,
        }
    }
}

fn arc_opt_eq(a: &Option<Arc<MoveMetadata>>, b: &Option<Arc<MoveMetadata>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => Arc::ptr_eq(x, y),
        _ => false,
    }
}

fn walk_emit_atoms(
    arena: &SyntaxArena,
    id: SyntaxId,
    changes: &ChangeMap,
    metadata: &HashMap<SyntaxId, Arc<MoveMetadata>>,
    callback: &mut impl FnMut(DiffChangeKind, Option<Arc<MoveMetadata>>, Range<usize>, bool),
) {
    match arena.get(id) {
        Syntax::Atom(atom) => {
            if atom.byte_range.start >= atom.byte_range.end {
                return;
            }
            let node = arena.get(id);
            let prose = is_comment_atom(node) || is_string_atom(node);
            match changes.get(id) {
                ChangeKind::Moved => {
                    if let Some(meta) = metadata.get(&id) {
                        callback(
                            DiffChangeKind::Moved,
                            Some(meta.clone()),
                            atom.byte_range.clone(),
                            prose,
                        );
                    }
                },
                ChangeKind::Pending => {
                    callback(DiffChangeKind::Novel, None, atom.byte_range.clone(), prose);
                },
                ChangeKind::Unchanged => {},
            }
        },
        Syntax::List(list) => {
            for child in &list.children {
                walk_emit_atoms(arena, *child, changes, metadata, callback);
            }
        },
    }
}

/// Mark as a `Replaced` pair the two runs holding each atom pair the search
/// matched through a replacement edge.
///
/// `pairs` comes from [`populate_change_map`], so a pair exists only where the
/// search decided two atoms are counterparts. A weaker rule, such as taking the
/// k-th deletion with the k-th addition, matches atoms that have nothing to do
/// with each other. The char refinement then diffs two unrelated texts.
///
/// A pair is skipped when either atom sits in no unpaired `Novel` run. The
/// slider and move passes run between the search and the run collection, so an
/// atom the search paired sometimes arrives `Unchanged` or `Moved`.
///
/// Runs also coalesce byte-adjacent atoms, so one run holds two paired atoms at
/// times and has only one `pair_id` to give. The first pair keeps it.
fn pair_replaced_atoms(
    changes: &mut [DiffChange],
    pairs: &[(SyntaxId, SyntaxId)],
    lhs_arena: &SyntaxArena,
    rhs_arena: &SyntaxArena,
) {
    let mut next_pair_id = 0u32;
    for (lhs_id, rhs_id) in pairs {
        let (Some(lhs_range), Some(rhs_range)) = (
            atom_range(lhs_arena, *lhs_id),
            atom_range(rhs_arena, *rhs_id),
        ) else {
            continue;
        };
        let (Some(lhs_idx), Some(rhs_idx)) = (
            unpaired_run_covering(changes, Side::Lhs, &lhs_range),
            unpaired_run_covering(changes, Side::Rhs, &rhs_range),
        ) else {
            continue;
        };

        for idx in [lhs_idx, rhs_idx] {
            changes[idx].kind = DiffChangeKind::Replaced;
            changes[idx].pair_id = Some(next_pair_id);
        }
        next_pair_id += 1;
    }
}

/// The byte range of the atom at `id`, or `None` when `id` names a list.
fn atom_range(arena: &SyntaxArena, id: SyntaxId) -> Option<Range<usize>> {
    match arena.get(id) {
        Syntax::Atom(atom) => Some(atom.byte_range.clone()),
        Syntax::List(_) => None,
    }
}

/// The index of the `Novel` run on `side` that covers `range` and has no pair
/// yet.
fn unpaired_run_covering(
    changes: &[DiffChange],
    side: Side,
    range: &Range<usize>,
) -> Option<usize> {
    changes.iter().position(|c| {
        c.side == side
            && c.kind == DiffChangeKind::Novel
            && c.pair_id.is_none()
            && c.byte_range.start <= range.start
            && range.end <= c.byte_range.end
    })
}

/// Per-arena map of `SyntaxId` to the shared [`MoveMetadata`] for the
/// subtree it belongs to. Produced by [`build_move_metadata`]; consumed
/// by [`collect_changes`] to classify each emitted atom.
type MoveMetadataMap = HashMap<SyntaxId, Arc<MoveMetadata>>;

/// Cross-file analogue of the legacy `build_move_metadata` helper.
/// Walks the changeset's records and emits a per-atom metadata map
/// for `my_idx`'s side `side`. Cross-file [`MoveSource`]s carry the
/// source file's [`BufferRef`]; intra-file (`my_idx == other_idx`)
/// sources keep `buffer: None` per the
/// [`super::MoveSource`] documented invariant.
pub(super) fn build_move_metadata_changeset(
    cs_records: &[ChangesetMoveRecord],
    my_idx: usize,
    side: Side,
    buffer_refs: &[Option<&BufferRef>],
    views: &[PreparedFileView<'_>],
) -> MoveMetadataMap {
    let mut roots_with_sources: HashMap<SyntaxId, Vec<MoveSource>> = HashMap::new();

    for record in cs_records {
        match side {
            Side::Rhs => {
                if record.rhs_target.0 != my_idx {
                    continue;
                }
                let sources: Vec<MoveSource> = record
                    .lhs_sources
                    .iter()
                    .map(|(src_idx, src_id)| {
                        move_source_for_changeset(
                            *src_idx,
                            *src_id,
                            Side::Lhs,
                            my_idx,
                            buffer_refs,
                            views,
                        )
                    })
                    .collect();
                roots_with_sources
                    .entry(record.rhs_target.1)
                    .or_default()
                    .extend(sources);
            },
            Side::Lhs => {
                let target_source = move_source_for_changeset(
                    record.rhs_target.0,
                    record.rhs_target.1,
                    Side::Rhs,
                    my_idx,
                    buffer_refs,
                    views,
                );
                for (src_idx, src_id) in &record.lhs_sources {
                    if *src_idx != my_idx {
                        continue;
                    }
                    roots_with_sources
                        .entry(*src_id)
                        .or_default()
                        .push(target_source.clone());
                }
            },
        }
    }

    let mut out: MoveMetadataMap = HashMap::new();
    let arena = match side {
        Side::Lhs => views[my_idx].lhs_arena,
        Side::Rhs => views[my_idx].rhs_arena,
    };
    for (root, sources) in roots_with_sources {
        let meta = Arc::new(MoveMetadata { sources });
        walk_descendants(arena, root, &mut |id| {
            out.insert(id, meta.clone());
        });
    }
    out
}

fn walk_descendants(arena: &SyntaxArena, root: SyntaxId, f: &mut impl FnMut(SyntaxId)) {
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        f(id);
        if let Syntax::List(list) = arena.get(id) {
            stack.extend(list.children.iter().copied());
        }
    }
}

/// Build a [`MoveSource`] pointing at `(src_idx, src_id)` on `side`.
/// `viewer_idx` is the file the [`MoveMetadata`] is being assembled
/// for; when `src_idx == viewer_idx` the move is intra-file and
/// `buffer` is `None` (documented invariant). When `src_idx !=
/// viewer_idx` the source lives in a different file and `buffer` is
/// `Some(buffer_refs[src_idx])`.
fn move_source_for_changeset(
    src_idx: usize,
    src_id: SyntaxId,
    side: Side,
    viewer_idx: usize,
    buffer_refs: &[Option<&BufferRef>],
    views: &[PreparedFileView<'_>],
) -> MoveSource {
    let view = &views[src_idx];
    let (arena, lines): (&SyntaxArena, &LineIndex) = match side {
        Side::Lhs => (view.lhs_arena, view.lhs_lines),
        Side::Rhs => (view.rhs_arena, view.rhs_lines),
    };
    let byte_range = arena.full_byte_range(src_id);
    let line_range = lines.lines_for(&byte_range);
    let buffer = if src_idx == viewer_idx {
        None
    } else {
        buffer_refs[src_idx].cloned()
    };
    MoveSource {
        buffer,
        side,
        byte_range,
        line_range,
    }
}

/// Byte-offset to 0-based line-number index. Precomputed once per side
/// so every move-metadata lookup is two O(log n) binary searches.
#[derive(Clone)]
pub(super) struct LineIndex {
    /// Byte offset at the start of each line (line 0 starts at offset 0).
    line_starts: Vec<usize>,
}

impl LineIndex {
    fn new(text: &str) -> Self {
        let mut line_starts = vec![0usize];
        for (idx, byte) in text.bytes().enumerate() {
            if byte == b'\n' {
                line_starts.push(idx + 1);
            }
        }
        Self { line_starts }
    }

    fn line_of(&self, offset: usize) -> u32 {
        let idx = self
            .line_starts
            .binary_search(&offset)
            .unwrap_or_else(|insert| insert.saturating_sub(1));
        idx as u32
    }

    fn lines_for(&self, byte_range: &Range<usize>) -> Range<u32> {
        let start = self.line_of(byte_range.start);
        let end_byte = byte_range.end.saturating_sub(1).max(byte_range.start);
        let end_inclusive = self.line_of(end_byte);
        start..(end_inclusive + 1)
    }
}

/// The first byte of the line holding `byte` that is not ASCII whitespace, or
/// the line's start when the line is blank.
fn line_head(text: &str, lines: &LineIndex, byte: usize) -> usize {
    let start = lines.line_starts[lines.line_of(byte) as usize];
    text.as_bytes()[start..]
        .iter()
        .take_while(|&&b| b != b'\n')
        .position(|b| !b.is_ascii_whitespace())
        .map_or(start, |offset| start + offset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        structural_diff::{self, lower::LOWERINGS},
        test_util::rust_lang,
        LanguageRegistry,
    };
    use std::cell::Cell;

    const TEST_MODS: &str = "#[cfg(test)]\nmod a;\n#[cfg(test)]\nmod b;\n#[cfg(test)]\nmod d;\n";
    const TEST_MODS_WITH_C: &str =
        "#[cfg(test)]\nmod a;\n#[cfg(test)]\nmod b;\n#[cfg(test)]\nmod c;\n#[cfg(test)]\nmod d;\n";

    fn yaml_lang() -> Arc<Language> {
        LanguageRegistry::standard()
            .for_path(std::path::Path::new("a.yaml"))
            .unwrap()
    }

    fn ron_lang() -> Arc<Language> {
        LanguageRegistry::standard()
            .for_path(std::path::Path::new("a.ron"))
            .unwrap()
    }

    fn csv_lang() -> Arc<Language> {
        LanguageRegistry::standard()
            .for_path(std::path::Path::new("a.csv"))
            .unwrap()
    }

    fn bash_lang() -> Arc<Language> {
        LanguageRegistry::standard()
            .for_path(std::path::Path::new("a.sh"))
            .unwrap()
    }

    fn fish_lang() -> Arc<Language> {
        LanguageRegistry::standard()
            .for_path(std::path::Path::new("a.fish"))
            .unwrap()
    }

    fn markdown_lang() -> Arc<Language> {
        LanguageRegistry::standard()
            .for_path(std::path::Path::new("a.md"))
            .unwrap()
    }

    #[test]
    fn identical_sources_emit_no_changes() {
        let lang = rust_lang();
        let source = "fn main() { let x = 1; }";
        let result = diff_with_language(&lang, source, source).unwrap();
        assert!(result.changes.is_empty());
        assert!(!result.fell_back_to_line_diff);
    }

    /// Each matched pair as `(lhs text, rhs text, lhs line, rhs line)`, so a
    /// test reads which line every kept token landed on.
    fn matched_lines<'a>(
        result: &DiffResult,
        lhs: &'a str,
        rhs: &'a str,
    ) -> Vec<(&'a str, &'a str, usize, usize)> {
        let line = |text: &str, at: usize| text[..at].matches('\n').count();
        result
            .matched
            .iter()
            .map(|pair| {
                (
                    &lhs[pair.lhs.clone()],
                    &rhs[pair.rhs.clone()],
                    line(lhs, pair.lhs.start),
                    line(rhs, pair.rhs.start),
                )
            })
            .collect()
    }

    /// A call before and after a reformat across lines that adds an argument.
    const REFORMAT: (&str, &str) = (
        "fn f() {\n    foo(bar, baz);\n}\n",
        "fn f() {\n    foo(\n        bar,\n        bang,\n        baz,\n    );\n}\n",
    );

    /// A call reformatted across lines keeps all its tokens but the added
    /// argument and two commas, and each kept token pairs with itself on the
    /// line it moved to.
    #[test]
    fn matched_pairs_follow_tokens_across_a_reformat() {
        let (lhs, rhs) = REFORMAT;
        let result = diff_with_language(&rust_lang(), lhs, rhs).unwrap();

        let token = |text, lhs_line, rhs_line| (text, text, lhs_line, rhs_line);
        assert_eq!(
            matched_lines(&result, lhs, rhs),
            [
                token("fn", 0, 0),
                token("f", 0, 0),
                token("()", 0, 0),
                token("{", 0, 0),
                token("foo", 1, 1),
                token("(", 1, 1),
                token("bar", 1, 2),
                token(",", 1, 2),
                token("baz", 1, 4),
                token(")", 1, 5),
                token(";", 1, 5),
                token("}", 2, 6),
            ],
            "the kept comma stays after bar, since bang's line reads whole",
        );
    }

    /// A diff that skips the pairs leaves out the pairs and nothing else, so
    /// the editor reads the same changes a review reads.
    #[test]
    fn skipping_matched_pairs_changes_nothing_else() {
        let (lhs, rhs) = REFORMAT;
        let diff = |pairs| {
            diff_with_language_cancellable(&rust_lang(), lhs, rhs, None, None, None, pairs)
                .expect("both sides parse")
        };
        let collected = diff(MatchedPairs::Collect);
        assert!(
            !collected.matched.is_empty(),
            "the reformat keeps tokens to pair"
        );

        assert_eq!(
            diff(MatchedPairs::Skip),
            DiffResult {
                matched: Vec::new(),
                ..collected
            },
            "skipping the pairs empties them and leaves the rest of the result whole",
        );
    }

    /// The search matches what the preprocessing leaves, such as a statement
    /// wrapped in a new block, and those matches pair too.
    ///
    /// The wrapped statement is below the move pass's leaf floor, so the pass
    /// leaves it unchanged rather than retagging it moved.
    #[test]
    fn matched_pairs_include_what_the_search_matched() {
        let lhs = "fn f() {\n    a();\n    b();\n}\n";
        let rhs = "fn f() {\n    if c {\n        a();\n    }\n    b();\n}\n";
        let result = diff_with_language(&rust_lang(), lhs, rhs).unwrap();

        let token = |text, lhs_line, rhs_line| (text, text, lhs_line, rhs_line);
        assert_eq!(
            matched_lines(&result, lhs, rhs),
            [
                token("fn", 0, 0),
                token("f", 0, 0),
                token("()", 0, 0),
                token("{", 0, 0),
                token("a", 1, 2),
                token("()", 1, 2),
                token(";", 1, 2),
                token("b", 2, 4),
                token("()", 2, 4),
                token(";", 2, 4),
                token("}", 3, 5),
            ],
            "the wrapped call pairs on the line it moved to",
        );
    }

    /// An identifier kept from two statements into the arguments of a new call
    /// sits in structure that is novel on both sides, so it pins no line, and
    /// the removed statements do not thread into the call.
    #[test]
    fn a_token_kept_inside_a_novel_statement_pairs_nothing() {
        let lhs = "fn f() {\n    let a = bar;\n    let b = baz;\n}\n";
        let rhs = "fn f() {\n    foo(\n        bar,\n        baz,\n    );\n}\n";
        let result = diff_with_language(&rust_lang(), lhs, rhs).unwrap();

        let token = |text, lhs_line, rhs_line| (text, text, lhs_line, rhs_line);
        assert_eq!(
            matched_lines(&result, lhs, rhs),
            [
                token("fn", 0, 0),
                token("f", 0, 0),
                token("()", 0, 0),
                token("{", 0, 0),
                token("}", 3, 5),
            ],
            "bar and baz stay unchanged but pair nothing",
        );
    }

    /// A renamed call keeps its argument pairs beside an inserted line, because
    /// the search enters the two calls together.
    #[test]
    fn a_renamed_call_beside_an_insertion_keeps_its_argument_pairs() {
        let lhs = "fn f() {\n    old_name(a, b);\n}\n";
        let rhs = "fn f() {\n    let t = 1;\n    new_name(a, b);\n}\n";
        let result = diff_with_language(&rust_lang(), lhs, rhs).unwrap();

        let token = |text, lhs_line, rhs_line| (text, text, lhs_line, rhs_line);
        assert_eq!(
            matched_lines(&result, lhs, rhs),
            [
                token("fn", 0, 0),
                token("f", 0, 0),
                token("()", 0, 0),
                token("{", 0, 0),
                token("(", 1, 2),
                token("a", 1, 2),
                token(",", 1, 2),
                token("b", 1, 2),
                token(")", 1, 2),
                token(";", 1, 2),
                token("}", 2, 3),
            ],
            "the arguments pair the old call with the renamed one",
        );
    }

    /// The move pass runs after the pairs are recorded, and a token it retags
    /// as moved pairs with nothing, as the reader sees it marked.
    #[test]
    fn a_moved_token_carries_no_matched_pair() {
        let lhs = "fn f() {\n    a();\n    b();\n}\nfn k() {}\n";
        let rhs = "fn f() {\n    a();\n    c();\n}\nfn k() {}\nfn g() {\n    a();\n    b();\n}\n";
        let result = diff_with_language(&rust_lang(), lhs, rhs).unwrap();

        let token = |text, lhs_line, rhs_line| (text, text, lhs_line, rhs_line);
        assert_eq!(
            matched_lines(&result, lhs, rhs),
            [
                token("fn", 0, 0),
                token("f", 0, 0),
                token("()", 0, 0),
                token("fn", 4, 4),
                token("k", 4, 4),
                token("()", 4, 4),
                token("{}", 4, 4),
            ],
            "the body of f moved to g, so its braces and its calls pair nothing",
        );
    }

    /// The old `if` pairs whole with the `else if` of the new chain, so the
    /// new chain's outer `if`, its condition, its branch, and its `else` are
    /// the change, and the move pass finds no `Pending` copy to re-tag.
    #[test]
    fn a_new_first_branch_marks_only_its_own_tokens() {
        let lhs = "fn main() {\n  let number = 11;\n  if number % 2 == 0 {\n    \
                   println!(\"Even\");\n  } else {\n    println!(\"Odd\");\n  }\n}\n";
        let rhs = "fn main() {\n  let number = 11;\n  if number == 0 {\n    \
                   println!(\"Zero\");\n  } else if number % 2 == 0 {\n    \
                   println!(\"Even\");\n  } else {\n    println!(\"Odd\");\n  }\n}\n";
        let result = diff_with_language(&rust_lang(), lhs, rhs).unwrap();

        let novel = |text| (Side::Rhs, text, DiffChangeKind::Novel);
        assert_eq!(
            change_texts(&result, lhs, rhs),
            [
                novel("if"),
                novel("number"),
                novel("=="),
                novel("0"),
                novel("{"),
                novel("println!(\"Zero\");"),
                novel("}"),
                novel("else"),
            ],
            "the new branch alone, with the old `if` paired whole",
        );
    }

    /// The search pairs the old `else` block with the one that the new
    /// `else if` arm nests, so no copy of it is left to pair as a move.
    #[test]
    fn a_wrapper_around_an_unchanged_block_is_no_move() {
        let lhs = "fn f() -> u8 {\n    let v = if a() {\n        1\n    } else if b() {\n        \
                   2\n    } else {\n        (0, Kind::Remote)\n    };\n    v\n}\n";
        let rhs = "fn f() -> u8 {\n    let v = if a() {\n        1\n    } else if b() {\n        \
                   2\n    } else if c() {\n        (4, Kind::Terminal)\n    } else {\n        \
                   (0, Kind::Remote)\n    };\n    v\n}\n";
        let result = diff_with_language(&rust_lang(), lhs, rhs).unwrap();

        let changes = change_texts(&result, lhs, rhs);
        assert!(
            changes
                .iter()
                .all(|(_, _, kind)| *kind != DiffChangeKind::Moved),
            "the else block stays in place: {changes:?}",
        );
    }

    /// A block lifted out of the object that wrapped it marks the wrapper's
    /// braces, its key, and its comma removed, and nothing moved. Wrapping the
    /// block marks the same four tokens added.
    ///
    /// The search enters the wrapper's braces as novel delimiters and matches
    /// the block whole.
    #[test]
    fn a_block_lifted_out_of_its_wrapper_marks_the_wrapper_alone() {
        let wrapped = r#"fn f() {
    let q = from_value(json!({
        "query": {
            "type": "group",
            "first": { "type": "audience", "key": "age" },
            "rest": [{
                "operator": "AND",
                "type": "group",
                "first": { "type": "viewership", "networks": [{ "id": 9000 }] },
                "rest": [{ "operator": "OR", "type": "viewership", "networks": [3] }],
            }],
        },
    }));
}
"#;
        let bare = r#"fn f() {
    let q = from_value(json!({
        "type": "group",
        "first": { "type": "audience", "key": "age" },
        "rest": [{
            "operator": "AND",
            "type": "group",
            "first": { "type": "viewership", "networks": [{ "id": 9000 }] },
            "rest": [{ "operator": "OR", "type": "viewership", "networks": [3] }],
        }],
    }));
}
"#;
        let changes = |lhs, rhs| {
            let result = diff_with_language(&rust_lang(), lhs, rhs).unwrap();
            change_texts(&result, lhs, rhs)
        };
        let wrapper =
            |side| ["{", "\"query\":", ",", "}"].map(|text| (side, text, DiffChangeKind::Novel));

        assert_eq!(
            (changes(wrapped, bare), changes(bare, wrapped)),
            (wrapper(Side::Lhs).to_vec(), wrapper(Side::Rhs).to_vec()),
            "the wrapper's four tokens alone, removed and then added",
        );
    }

    /// Each change as `(side, text, kind)`, in the order the diff emits them.
    fn change_texts<'a>(
        result: &DiffResult,
        lhs: &'a str,
        rhs: &'a str,
    ) -> Vec<(Side, &'a str, DiffChangeKind)> {
        result
            .changes
            .iter()
            .map(|c| {
                let source = match c.side {
                    Side::Lhs => lhs,
                    Side::Rhs => rhs,
                };
                (c.side, &source[c.byte_range.clone()], c.kind)
            })
            .collect()
    }

    /// A binary chain that grows an operand keeps its old chain whole, so the
    /// new `||` and its operand are the only change.
    #[test]
    fn a_grown_binary_chain_marks_only_the_new_operand() {
        let lhs = "fn f() { if a.is_some() || b.is_some() { go(); } }";
        let rhs = "fn f() { if a.is_some() || b.is_some() || c { go(); } }";
        let result = diff_with_language(&rust_lang(), lhs, rhs).unwrap();

        assert_eq!(
            change_texts(&result, lhs, rhs),
            [
                (Side::Rhs, "||", DiffChangeKind::Novel),
                (Side::Rhs, "c", DiffChangeKind::Novel),
            ],
            "the lhs keeps every token, and the rhs adds the second `||` and `c`",
        );
    }

    /// An item inserted with its attribute among identical attributes leaves
    /// the old attributes on their old items, so the novel attribute is the
    /// one above the new item.
    #[test]
    fn an_inserted_attribute_marks_the_attribute_above_its_item() {
        let result = diff_with_language(&rust_lang(), TEST_MODS, TEST_MODS_WITH_C).unwrap();

        assert_eq!(
            change_rows(&result, TEST_MODS, TEST_MODS_WITH_C),
            [
                (Side::Rhs, "#[cfg(test)]", 4),
                (Side::Rhs, "mod", 5),
                (Side::Rhs, "c;", 5),
            ],
            "the attribute above mod c and mod c itself",
        );
    }

    /// A call tweaked and then repeated as a new call marks the tweak on the
    /// old call's line and the whole new call, as a reader sees the change.
    /// Inside a macro's token tree, each call keeps the comma on its own line.
    #[test]
    fn a_repeated_call_marks_the_tweak_and_the_new_call() {
        let statements = (
            "fn f() {\n    store.write(&geo);\n    store.flush(span);\n}\n",
            "fn f() {\n    store.write(&geo);\n    store.flush(span.clone());\n    \
             store.write(&phi);\n    store.flush(span);\n}\n",
        );
        let joined = (
            "fn run() {\n    tokio::join!(\n        ca_store\n            \
             .write_versioned(&geo_households)\n            .instrument(span),\n    );\n}\n",
            "fn run() {\n    tokio::join!(\n        ca_store\n            \
             .write_versioned(&geo_households)\n            .instrument(span.clone()),\n        \
             ca_store\n            .write_versioned(&provider_household_index)\n            \
             .instrument(span),\n    );\n}\n",
        );
        let rows = |(lhs, rhs): (&'static str, &'static str)| {
            let result = diff_with_language(&rust_lang(), lhs, rhs).unwrap();
            change_rows(&result, lhs, rhs)
        };

        assert_eq!(
            [rows(statements), rows(joined)],
            [
                vec![
                    (Side::Rhs, ".clone()", 2),
                    (Side::Rhs, "store.write(&phi);", 3),
                    (Side::Rhs, "store.flush(span);", 4),
                ],
                vec![
                    (Side::Rhs, ".clone()", 4),
                    (Side::Rhs, "ca_store", 5),
                    (Side::Rhs, ".write_versioned(&provider_household_index)", 6),
                    (Side::Rhs, ".instrument(span),", 7),
                ],
            ],
        );
    }

    /// An element inserted into a list written one element per line marks its
    /// own line whole, so the comma on the line above stays unchanged. When the
    /// element shares its line with others, or the list sits on one line, the
    /// slider pass moves the inserted run onto the comma before it.
    #[test]
    fn an_element_inserted_on_its_own_line_keeps_its_comma() {
        let lines = (
            "fn f() {\n    g(\n        alpha_value,\n        gamma_value,\n    );\n}\n",
            "fn f() {\n    g(\n        alpha_value,\n        beta_value,\n        \
             gamma_value,\n    );\n}\n",
        );
        let shared_line = (
            "fn f() {\n    g(\n        a,\n        c, d,\n    );\n}\n",
            "fn f() {\n    g(\n        a,\n        b, c, d,\n    );\n}\n",
        );
        let line_end = (
            "fn f() {\n    g(\n        a,\n        c,\n    );\n}\n",
            "fn f() {\n    g(\n        a, b,\n        c,\n    );\n}\n",
        );
        let one_line = ("fn f() { g(a, c); }\n", "fn f() { g(a, b, c); }\n");
        let rows = |(lhs, rhs): (&'static str, &'static str)| {
            let result = diff_with_language(&rust_lang(), lhs, rhs).unwrap();
            change_rows(&result, lhs, rhs)
        };

        assert_eq!(
            [
                rows(lines),
                rows(shared_line),
                rows(line_end),
                rows(one_line),
            ],
            [
                vec![(Side::Rhs, "beta_value,", 3)],
                vec![(Side::Rhs, ",", 2), (Side::Rhs, "b", 3)],
                vec![(Side::Rhs, ",", 2), (Side::Rhs, "b", 2)],
                vec![(Side::Rhs, ",", 0), (Side::Rhs, "b", 0)],
            ],
        );
    }

    /// A call tweaked and repeated between two other edits marks the tweak and
    /// the whole new call, though the edit after the copy keeps the suffix
    /// shrink from reaching the old call.
    #[test]
    fn a_repeated_call_between_other_edits_marks_the_whole_new_call() {
        let lhs =
            "fn f() {\n    a();\n    store.write(&geo);\n    store.flush(span);\n    c();\n}\n";
        let rhs =
            "fn f() {\n    b();\n    store.write(&geo);\n    store.flush(span.clone());\n    \
                   store.write(&phi);\n    store.flush(span);\n    d();\n}\n";
        let result = diff_with_language(&rust_lang(), lhs, rhs).unwrap();

        assert_eq!(
            change_rows(&result, lhs, rhs),
            [
                (Side::Lhs, "a", 1),
                (Side::Rhs, "b", 1),
                (Side::Rhs, ".clone()", 3),
                (Side::Lhs, "c", 4),
                (Side::Rhs, "store.write(&phi);", 4),
                (Side::Rhs, "store.flush(span);", 5),
                (Side::Rhs, "d", 6),
            ],
        );
    }

    /// The pair of an attribute that slid moves with it, so every unchanged
    /// token still pairs, each with its line on the right side.
    #[test]
    fn a_slide_keeps_the_token_pairs() {
        let result = diff_with_language(&rust_lang(), TEST_MODS, TEST_MODS_WITH_C).unwrap();

        let mut lines: Vec<(usize, usize, usize)> = Vec::new();
        for (_, _, lhs_line, rhs_line) in matched_lines(&result, TEST_MODS, TEST_MODS_WITH_C) {
            match lines.last_mut() {
                Some((lhs, rhs, tokens)) if (*lhs, *rhs) == (lhs_line, rhs_line) => *tokens += 1,
                _ => lines.push((lhs_line, rhs_line, 1)),
            }
        }
        assert_eq!(
            lines,
            [
                (0, 0, 7),
                (1, 1, 3),
                (2, 2, 7),
                (3, 3, 3),
                (4, 6, 7),
                (5, 7, 3)
            ],
            "30 pairs, with the old third attribute on the one above mod d",
        );
    }

    /// A changed method beside a new module splits from the module before the
    /// search, so the unchanged method marks nothing and the left side keeps
    /// almost all of its text.
    #[test]
    fn a_changed_method_beside_a_new_module_diffs_its_own_lines() {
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
        let result = diff_with_language(&rust_lang(), &lhs, &rhs).unwrap();

        let keep =
            |source: &str| source.find("fn keep()").unwrap()..source.find(" fn change()").unwrap();
        let (lhs_keep, rhs_keep) = (keep(&lhs), keep(&rhs));
        let in_keep: Vec<&DiffChange> = result
            .changes
            .iter()
            .filter(|c| {
                let keep = match c.side {
                    Side::Lhs => &lhs_keep,
                    Side::Rhs => &rhs_keep,
                };
                c.byte_range.start < keep.end && c.byte_range.end > keep.start
            })
            .collect();
        assert!(in_keep.is_empty(), "keep marks nothing: {in_keep:?}");

        let lhs_marked: usize = result
            .changes
            .iter()
            .filter(|c| c.side == Side::Lhs)
            .map(|c| c.byte_range.len())
            .sum();
        assert!(
            lhs_marked * 10 < lhs.len(),
            "the lhs changes cover {lhs_marked} of {} bytes",
            lhs.len(),
        );
    }

    /// Each change as `(side, text, line)`, in the order the diff emits them.
    fn change_rows<'a>(
        result: &DiffResult,
        lhs: &'a str,
        rhs: &'a str,
    ) -> Vec<(Side, &'a str, usize)> {
        result
            .changes
            .iter()
            .map(|c| {
                let source = match c.side {
                    Side::Lhs => lhs,
                    Side::Rhs => rhs,
                };
                let line = source[..c.byte_range.start].matches('\n').count();
                (c.side, &source[c.byte_range.clone()], line)
            })
            .collect()
    }

    /// A line diff has no tokens, so it names no pairs even over lines it
    /// holds unchanged.
    #[test]
    fn the_line_fallback_carries_no_matched_pairs() {
        assert!(
            line_diff::diff_lines("a\nb\n", "a\nc\n").matched.is_empty(),
            "the unchanged line pairs no tokens",
        );
    }

    /// The painter has no syntax tree to consult, so a change carries down
    /// whether it lands in text with no token boundary to read it against.
    #[test]
    fn a_change_inside_a_comment_or_a_string_reports_prose() {
        let lang = rust_lang();
        let lhs = "// x\nfn f() { let s = \"aaaa\"; }\n";
        let rhs = "// the quick brown fox jumped\nfn g() { let s = \"zzzz\"; }\n";
        let result = diff_with_language(&lang, lhs, rhs).unwrap();

        let marks: Vec<(&str, bool)> = result
            .changes
            .iter()
            .filter(|c| c.side == Side::Rhs)
            .map(|c| (&rhs[c.byte_range.clone()], c.prose))
            .collect();
        assert_eq!(
            marks,
            vec![
                ("// the quick brown fox jumped", true),
                ("g", false),
                ("zzzz", true)
            ],
            "the comment and the string report prose, the renamed function does not",
        );
    }

    /// The search pairs two similar comments through a replacement edge rather
    /// than as two unrelated runs. That pairing has to reach the reader: the
    /// pair carries down to the char refinement, which narrows it to the word
    /// that changed.
    #[test]
    fn a_one_word_edit_inside_a_similar_comment_refines_to_that_word() {
        let lhs = "// step aaa here\n";
        let rhs = "// step zzz here\n";
        let result = diff_with_language(&rust_lang(), lhs, rhs).unwrap();

        assert_eq!(
            (
                refined(&result, Side::Lhs, lhs),
                refined(&result, Side::Rhs, rhs)
            ),
            (
                (DiffChangeKind::Replaced, true, vec!["aaa"]),
                (DiffChangeKind::Replaced, true, vec!["zzz"])
            ),
            "the pair narrows to the one word that changed, on both sides"
        );
    }

    /// A doc comment past the similarity cap that kept most of its lines pairs
    /// as one prose change, so the refine marks the word that changed alone.
    #[test]
    fn a_long_comment_marks_only_its_changed_word() {
        let lines: String = (0..100)
            .map(|i| format!("* line {i:04} of a long doc comment that fills its row\n"))
            .collect();
        let lhs = format!("/**\n{lines}*/\nfn f() {{}}\n");
        let rhs = lhs.replace("line 0042 of", "line 0042 OF");
        let result = diff_with_language(&rust_lang(), &lhs, &rhs).unwrap();

        assert_eq!(
            (
                result.changes.len(),
                refined(&result, Side::Lhs, &lhs),
                refined(&result, Side::Rhs, &rhs),
            ),
            (
                2,
                (DiffChangeKind::Replaced, true, vec!["of"]),
                (DiffChangeKind::Replaced, true, vec!["OF"]),
            ),
            "one prose pair, refined to the word that changed on each side",
        );
    }

    /// Each pair gets an id of its own. The refinement keys its lookup on
    /// `pair_id`, so two pairs sharing one id collide and only one of them
    /// narrows.
    #[test]
    fn two_edited_comments_pair_separately() {
        let lhs = "// aaa one\nfn f() {}\n// bbb one\n";
        let rhs = "// aaa two\nfn f() {}\n// bbb two\n";
        let result = diff_with_language(&rust_lang(), lhs, rhs).unwrap();

        let pairs: Vec<(Option<u32>, &str, Vec<&str>)> = result
            .changes
            .iter()
            .map(|c| {
                let text = if c.side == Side::Lhs { lhs } else { rhs };
                (
                    c.pair_id,
                    &text[c.byte_range.clone()],
                    c.refined_spans
                        .iter()
                        .flatten()
                        .map(|r| &text[r.clone()])
                        .collect::<Vec<_>>(),
                )
            })
            .collect();

        assert_eq!(
            pairs,
            vec![
                (Some(0), "// aaa one", vec!["ne"]),
                (Some(0), "// aaa two", vec!["tw"]),
                (Some(1), "// bbb one", vec!["ne"]),
                (Some(1), "// bbb two", vec!["tw"]),
            ],
            "each comment narrows against its own counterpart",
        );
    }

    /// An added import has no counterpart. The search says so by giving it a
    /// Novel edge rather than a replacement edge, and nothing downstream is
    /// entitled to pair it with a deletion elsewhere in the file.
    #[test]
    fn an_inserted_import_pairs_with_nothing() {
        let lhs = "use a::{DfsId, DfsRw};\nfn f() { let memo = 1; }\n";
        let rhs = "use a::{DemoIndex, DfsId, DfsRw};\nfn f() { let x = 1; }\n";
        let result = diff_with_language(&rust_lang(), lhs, rhs).unwrap();

        let paired: Vec<(&str, DiffChangeKind, Option<u32>)> = result
            .changes
            .iter()
            .map(|c| {
                let text = if c.side == Side::Lhs { lhs } else { rhs };
                (&text[c.byte_range.clone()], c.kind, c.pair_id)
            })
            .filter(|(_, kind, _)| *kind != DiffChangeKind::Novel)
            .collect();

        assert_eq!(
            paired,
            vec![],
            "no atom here is a replacement, so nothing pairs",
        );
    }

    /// A deletion with no counterpart stays Novel while a genuine replacement
    /// beside it still pairs. Pairing by file-wide position gave `// gone` the
    /// `keep` comment's counterpart and char-diffed two unrelated comments.
    #[test]
    fn a_comment_pairs_with_its_own_counterpart_not_the_first_deletion() {
        let lhs = "// gone\nfn f() {}\n// keep aaa\n";
        let rhs = "fn f() {}\n// keep zzz\n";
        let result = diff_with_language(&rust_lang(), lhs, rhs).unwrap();

        let marks: Vec<(&str, DiffChangeKind, Vec<&str>)> = result
            .changes
            .iter()
            .map(|c| {
                let text = if c.side == Side::Lhs { lhs } else { rhs };
                (
                    &text[c.byte_range.clone()],
                    c.kind,
                    c.refined_spans
                        .iter()
                        .flatten()
                        .map(|r| &text[r.clone()])
                        .collect::<Vec<_>>(),
                )
            })
            .collect();

        assert_eq!(
            marks,
            vec![
                ("// gone", DiffChangeKind::Novel, vec![]),
                ("// keep zzz", DiffChangeKind::Replaced, vec!["zzz"]),
                ("// keep aaa", DiffChangeKind::Replaced, vec!["aaa"]),
            ],
            "the deleted comment stands alone and the edited one narrows to its word",
        );
    }

    /// A string atom takes the same replacement edge a comment does, so a word
    /// edited inside a longer literal narrows the same way.
    #[test]
    fn a_one_word_edit_inside_a_similar_string_refines_to_that_word() {
        let lhs = "fn f() { let s = \"one aaa three\"; }\n";
        let rhs = "fn f() { let s = \"one zzz three\"; }\n";
        let result = diff_with_language(&rust_lang(), lhs, rhs).unwrap();

        assert_eq!(
            (
                refined(&result, Side::Lhs, lhs),
                refined(&result, Side::Rhs, rhs)
            ),
            (
                (DiffChangeKind::Replaced, true, vec!["aaa"]),
                (DiffChangeKind::Replaced, true, vec!["zzz"])
            ),
            "the literal keeps its unchanged words out of the mark"
        );
    }

    /// A comment and an identifier are never counterparts, so the search emits
    /// no replacement edge between them and neither run is paired. Both
    /// orderings appear here, a comment before a rename and a rename before a
    /// comment, since pairing by position matched each against the other.
    #[test]
    fn a_comment_never_pairs_with_an_identifier() {
        let lhs = "// one two\nfn keep() {}\n";
        let rhs = "fn renamed() {}\n// one two three\n";
        let result = diff_with_language(&rust_lang(), lhs, rhs).unwrap();

        let pairs: Vec<(Option<u32>, &str, bool, usize)> = result
            .changes
            .iter()
            .map(|c| {
                let text = if c.side == Side::Lhs { lhs } else { rhs };
                (
                    c.pair_id,
                    &text[c.byte_range.clone()],
                    c.prose,
                    c.refined_spans.as_ref().map_or(0, Vec::len),
                )
            })
            .collect();

        assert_eq!(
            pairs,
            vec![
                (None, "// one two", true, 0),
                (None, "renamed", false, 0),
                (None, "keep", false, 0),
                (None, "// one two three", true, 0),
            ],
            "nothing here is a counterpart of anything else, so nothing pairs",
        );
    }

    /// An identifier has no internal boundary to mark against, so a rename
    /// marks the whole token. A char refinement marks `remov` and leaves the
    /// `e` unchanged, which reads as a typo rather than as an edit.
    ///
    /// The two sides stay `Novel`. Only a comment or a string takes a
    /// replacement edge, so a rename is a deletion beside an addition, and the
    /// renderers mark both the same way.
    #[test]
    fn a_renamed_identifier_marks_whole() {
        let lhs = "fn f() { remove(1); }\n";
        let rhs = "fn f() { keep(1); }\n";
        let result = diff_with_language(&rust_lang(), lhs, rhs).unwrap();

        assert_eq!(
            (
                refined(&result, Side::Lhs, lhs),
                refined(&result, Side::Rhs, rhs)
            ),
            (
                (DiffChangeKind::Novel, false, vec![]),
                (DiffChangeKind::Novel, false, vec![])
            ),
            "neither side is prose, so neither carries a sub-token span",
        );
    }

    /// One side's change, as its kind, its prose flag, and the text its refined
    /// spans cover. An unrefined change reports an empty span list.
    fn refined<'a>(
        result: &DiffResult,
        side: Side,
        text: &'a str,
    ) -> (DiffChangeKind, bool, Vec<&'a str>) {
        let change = result
            .changes
            .iter()
            .find(|c| c.side == side)
            .unwrap_or_else(|| panic!("a change on the {side:?} side"));
        (
            change.kind,
            change.prose,
            change
                .refined_spans
                .iter()
                .flatten()
                .map(|range| &text[range.clone()])
                .collect(),
        )
    }

    /// A run coalesces byte-adjacent atoms of one kind, and one code atom in it
    /// is enough to end its claim on prose.
    #[test]
    fn a_run_that_takes_a_code_atom_stops_being_prose() {
        let atom = |byte_range: Range<usize>, prose| Run {
            kind: DiffChangeKind::Novel,
            meta: None,
            byte_range,
            prose,
        };

        let mut run = atom(0..4, true);
        assert!(
            run.take(&atom(4..8, true)),
            "an adjacent atom joins the run"
        );
        assert!(run.prose, "and two prose atoms leave it prose");

        assert!(run.take(&atom(8..9, false)), "a code atom joins it too");
        assert_eq!(
            (run.prose, run.byte_range.clone()),
            (false, 0..9),
            "and takes the run's claim on prose with it",
        );

        assert!(
            !run.take(&atom(20..24, true)),
            "an atom the run does not reach is refused"
        );
    }

    /// A rename marks exactly the identifier on each side, with no surrounding
    /// bytes swept in.
    ///
    /// Both sides stay `Novel`. Only a comment or a string takes a replacement
    /// edge, so two identifiers are a deletion beside an addition rather than a
    /// pair, and the renderers mark the two kinds alike.
    #[test]
    fn renamed_function_emits_a_novel_atom_on_each_side() {
        let lhs = "fn alpha() {}";
        let rhs = "fn beta() {}";
        let result = diff_with_language(&rust_lang(), lhs, rhs).unwrap();

        let marks: Vec<(Side, &str, DiffChangeKind, Option<u32>)> = result
            .changes
            .iter()
            .map(|c| {
                let text = if c.side == Side::Lhs { lhs } else { rhs };
                (c.side, &text[c.byte_range.clone()], c.kind, c.pair_id)
            })
            .collect();

        assert_eq!(
            marks,
            vec![
                (Side::Rhs, "beta", DiffChangeKind::Novel, None),
                (Side::Lhs, "alpha", DiffChangeKind::Novel, None),
            ],
            "each side marks its renamed identifier alone, paired with nothing",
        );
    }

    #[test]
    fn changed_operator_is_a_change() {
        let lang = rust_lang();
        let lhs = "fn a() { x + y; }";
        let rhs = "fn a() { x - y; }";
        let result = diff_with_language(&lang, lhs, rhs).unwrap();
        assert!(
            !result.fell_back_to_line_diff,
            "structural pass must handle this"
        );

        let covered: Vec<&str> = result
            .changes
            .iter()
            .map(|c| match c.side {
                Side::Lhs => &lhs[c.byte_range.clone()],
                Side::Rhs => &rhs[c.byte_range.clone()],
            })
            .collect();
        assert_eq!(covered, ["+", "-"], "the operator is the whole change");
    }

    #[test]
    fn a_changed_yaml_scalar_is_the_whole_change() {
        let lhs = "a: 1\nb: 2\n";
        let rhs = "a: 1\nb: 3\n";
        let result = diff_with_language(&yaml_lang(), lhs, rhs).unwrap();
        assert!(
            !result.fell_back_to_line_diff,
            "structural pass must handle this"
        );

        let covered: Vec<&str> = result
            .changes
            .iter()
            .map(|c| match c.side {
                Side::Lhs => &lhs[c.byte_range.clone()],
                Side::Rhs => &rhs[c.byte_range.clone()],
            })
            .collect();
        assert_eq!(covered, ["2", "3"], "the scalar is the whole change");
    }

    /// A quoted YAML scalar is a string, so a changed one pairs as prose and the
    /// refine narrows each side to the chars that differ.
    #[test]
    fn a_changed_yaml_quoted_scalar_is_a_refined_prose_pair() {
        let lhs = "remote_file: \"{{ remote_tmp_dir }}/foo.txt\"\n";
        let rhs = "remote_file: \"/tmp/foo.txt\"\n";
        let result = diff_with_language(&yaml_lang(), lhs, rhs).unwrap();

        let shapes = |side| -> Vec<(DiffChangeKind, bool, bool)> {
            result
                .changes
                .iter()
                .filter(|c| c.side == side)
                .map(|c| (c.kind, c.prose, c.refined_spans.is_some()))
                .collect()
        };
        assert_eq!(
            (shapes(Side::Lhs), shapes(Side::Rhs)),
            (
                vec![(DiffChangeKind::Replaced, true, true)],
                vec![(DiffChangeKind::Replaced, true, true)],
            ),
            "the two scalars pair as prose, each refined",
        );
    }

    /// A block scalar is one string, so a word changed inside it pairs as prose
    /// and refines to that word on each side.
    #[test]
    fn a_changed_block_scalar_pairs_as_prose() {
        let lhs = "run: |\n  echo one\n  echo two\n  echo three\n  echo four\n";
        let rhs = "run: |\n  echo one\n  echo two\n  echo six\n  echo four\n";
        let result = diff_with_language(&yaml_lang(), lhs, rhs).unwrap();

        assert_eq!(
            (
                result.changes.len(),
                refined(&result, Side::Lhs, lhs),
                refined(&result, Side::Rhs, rhs),
            ),
            (
                2,
                (DiffChangeKind::Replaced, true, vec!["three"]),
                (DiffChangeKind::Replaced, true, vec!["six"]),
            ),
            "one prose pair, refined to the changed word on each side",
        );
    }

    /// Lines inserted inside a block scalar mark alone. The scalar's other
    /// lines pair as unchanged, though the scalar is one prose pair.
    #[test]
    fn an_insertion_inside_a_block_scalar_marks_only_the_new_lines() {
        let lhs = "filters: |\n  ci: all\n  unit: some\n  db: none\nnext: 1\n";
        let rhs = concat!(
            "filters: |\n  ci: all\n  perf: new\n  bench: new\n",
            "  unit: some\n  db: none\nnext: 1\n",
        );
        let result = diff_with_language(&yaml_lang(), lhs, rhs).unwrap();

        let unchanged: Vec<(&str, &str)> = result
            .unchanged_lines
            .iter()
            .map(|pair| (&lhs[pair.lhs.clone()], &rhs[pair.rhs.clone()]))
            .collect();
        assert_eq!(
            (
                result.changes.len(),
                refined(&result, Side::Lhs, lhs),
                refined(&result, Side::Rhs, rhs),
                unchanged,
            ),
            (
                2,
                (DiffChangeKind::Replaced, true, vec![]),
                (
                    DiffChangeKind::Replaced,
                    true,
                    vec!["  perf: new\n  bench: new\n"]
                ),
                vec![
                    ("|", "|"),
                    ("  ci: all", "  ci: all"),
                    ("  unit: some", "  unit: some"),
                    ("  db: none", "  db: none"),
                ],
            ),
            "one prose pair, with the new lines its only marks",
        );
    }

    /// The text of a markdown paragraph is one string, so an inserted word marks
    /// that word alone.
    #[test]
    fn a_changed_word_in_a_paragraph_marks_the_word() {
        let lhs = "The quick brown fox jumps over the dog.\n";
        let rhs = "The quick brown fox jumps over the lazy dog.\n";
        let result = diff_with_language(&markdown_lang(), lhs, rhs).unwrap();

        assert_eq!(
            (
                result.changes.len(),
                refined(&result, Side::Lhs, lhs),
                refined(&result, Side::Rhs, rhs),
            ),
            (
                2,
                (DiffChangeKind::Replaced, true, vec![]),
                (DiffChangeKind::Replaced, true, vec!["lazy "]),
            ),
            "one prose pair, and only the inserted word marks",
        );
    }

    #[test]
    fn a_changed_ron_value_is_the_whole_change() {
        let lhs = "Foo(a: 1)";
        let rhs = "Foo(a: 2)";
        let result = diff_with_language(&ron_lang(), lhs, rhs).unwrap();
        assert!(
            !result.fell_back_to_line_diff,
            "structural pass must handle this"
        );

        let covered: Vec<&str> = result
            .changes
            .iter()
            .map(|c| match c.side {
                Side::Lhs => &lhs[c.byte_range.clone()],
                Side::Rhs => &rhs[c.byte_range.clone()],
            })
            .collect();
        assert_eq!(covered, ["1", "2"], "the value is the whole change");
    }

    #[test]
    fn a_changed_csv_field_is_the_whole_change() {
        let lhs = "a,b\n1,2\n";
        let rhs = "a,b\n1,3\n";
        let result = diff_with_language(&csv_lang(), lhs, rhs).unwrap();
        assert!(
            !result.fell_back_to_line_diff,
            "structural pass must handle this"
        );

        let covered: Vec<&str> = result
            .changes
            .iter()
            .map(|c| match c.side {
                Side::Lhs => &lhs[c.byte_range.clone()],
                Side::Rhs => &rhs[c.byte_range.clone()],
            })
            .collect();
        assert_eq!(covered, ["2", "3"], "the field is the whole change");
    }

    #[test]
    fn a_changed_bash_word_is_the_whole_change() {
        let lhs = "echo a\n";
        let rhs = "echo b\n";
        let result = diff_with_language(&bash_lang(), lhs, rhs).unwrap();
        assert!(
            !result.fell_back_to_line_diff,
            "structural pass must handle this"
        );

        let covered: Vec<&str> = result
            .changes
            .iter()
            .map(|c| match c.side {
                Side::Lhs => &lhs[c.byte_range.clone()],
                Side::Rhs => &rhs[c.byte_range.clone()],
            })
            .collect();
        assert_eq!(covered, ["a", "b"], "the argument is the whole change");
    }

    #[test]
    fn a_changed_fish_word_is_the_whole_change() {
        let lhs = "echo a\n";
        let rhs = "echo b\n";
        let result = diff_with_language(&fish_lang(), lhs, rhs).unwrap();
        assert!(
            !result.fell_back_to_line_diff,
            "structural pass must handle this"
        );

        let covered: Vec<&str> = result
            .changes
            .iter()
            .map(|c| match c.side {
                Side::Lhs => &lhs[c.byte_range.clone()],
                Side::Rhs => &rhs[c.byte_range.clone()],
            })
            .collect();
        assert_eq!(covered, ["a", "b"], "the argument is the whole change");
    }

    #[test]
    fn changed_delimiter_is_a_change() {
        let lang = rust_lang();
        let lhs = "fn a() { f(x); }";
        let rhs = "fn a() { f[x]; }";
        let result = diff_with_language(&lang, lhs, rhs).unwrap();
        assert!(
            !result.fell_back_to_line_diff,
            "structural pass must handle this"
        );

        let mut covered: Vec<&str> = result
            .changes
            .iter()
            .map(|c| match c.side {
                Side::Lhs => &lhs[c.byte_range.clone()],
                Side::Rhs => &rhs[c.byte_range.clone()],
            })
            .collect();
        covered.sort_unstable();
        assert_eq!(covered, ["(", ")", "[", "]"], "both brackets on both sides");
    }

    #[test]
    fn appended_function_emits_only_rhs_novel() {
        let lang = rust_lang();
        let lhs = "fn main() {}";
        let rhs = "fn main() {}\nfn extra() {}";
        let result = diff_with_language(&lang, lhs, rhs).unwrap();
        assert!(!result.changes.is_empty());
        let lhs_runs = result
            .changes
            .iter()
            .filter(|c| c.side == Side::Lhs)
            .count();
        let rhs_runs = result
            .changes
            .iter()
            .filter(|c| c.side == Side::Rhs)
            .count();
        assert_eq!(
            lhs_runs, 0,
            "no lhs changes expected for pure addition, got {result:?}"
        );
        assert!(rhs_runs >= 1, "at least one rhs change expected");
        assert!(result.changes.iter().any(|c| {
            c.side == Side::Rhs
                && c.kind == DiffChangeKind::Novel
                && rhs[c.byte_range.clone()].contains("extra")
        }));
    }

    #[test]
    fn body_edit_inside_function_does_not_mark_signature() {
        // The function signature is unchanged; only the body's atom
        // for the literal `1` -> `2` should be marked novel. This is
        // the structural diff's headline win over line diff.
        let lang = rust_lang();
        let lhs = "fn main() { let x = 1; }";
        let rhs = "fn main() { let x = 2; }";
        let result = diff_with_language(&lang, lhs, rhs).unwrap();
        assert!(!result.changes.is_empty());

        // The lhs change should cover '1', not the whole function.
        let lhs_change = result
            .changes
            .iter()
            .find(|c| c.side == Side::Lhs)
            .expect("lhs change");
        assert_eq!(&lhs[lhs_change.byte_range.clone()], "1");
        let rhs_change = result
            .changes
            .iter()
            .find(|c| c.side == Side::Rhs)
            .expect("rhs change");
        assert_eq!(&rhs[rhs_change.byte_range.clone()], "2");
    }

    #[test]
    fn straight_move_integration() {
        // Two swapped functions: one pairs as Unchanged via LCS, the
        // other emerges as a Moved DiffChange with populated metadata.
        let lang = rust_lang();
        let lhs = "fn alpha() { let x = 1; let y = 2; let z = 3; }\n\
                   fn beta() { let p = 10; let q = 20; let r = 30; }";
        let rhs = "fn beta() { let p = 10; let q = 20; let r = 30; }\n\
                   fn alpha() { let x = 1; let y = 2; let z = 3; }";
        let result = diff_with_language(&lang, lhs, rhs).unwrap();
        assert!(!result.fell_back_to_line_diff);

        let moved_rhs: Vec<&DiffChange> = result
            .changes
            .iter()
            .filter(|c| c.side == Side::Rhs && c.kind == DiffChangeKind::Moved)
            .collect();
        assert!(
            !moved_rhs.is_empty(),
            "RHS must emit at least one Moved DiffChange"
        );

        for change in &moved_rhs {
            let meta = change
                .move_metadata
                .as_ref()
                .expect("Moved DiffChange must carry MoveMetadata");
            assert!(
                !meta.sources.is_empty(),
                "Moved metadata must list >= 1 source"
            );
            for src in &meta.sources {
                assert_eq!(src.side, Side::Lhs, "RHS moves point back to LHS sources");
                assert!(
                    src.line_range.end > src.line_range.start,
                    "line_range non-empty"
                );
            }
        }

        // Multi-atom move emits many per-atom DiffChanges that all
        // share one Arc<MoveMetadata>; check that at least two
        // Moved DiffChanges on this side are ptr-eq to prove
        // subtree-level metadata sharing.
        let first_meta = moved_rhs[0].move_metadata.as_ref().unwrap().clone();
        let sharing = moved_rhs
            .iter()
            .filter(|c| Arc::ptr_eq(c.move_metadata.as_ref().unwrap(), &first_meta))
            .count();
        assert!(
            sharing >= 2,
            "multi-atom move must emit multiple DiffChanges sharing one metadata Arc"
        );

        // A source byte_range must cover the moved function's body
        // (signature identifier + body are captured by the paired
        // function_item List; the `fn` keyword itself lives outside
        // the open_byte_range that `full_byte_range` tracks, so it
        // may or may not be included depending on lowering).
        let source_text = &lhs[first_meta.sources[0].byte_range.clone()];
        let recognizable = source_text.contains("alpha()") || source_text.contains("beta()");
        assert!(
            recognizable,
            "move source must span a moved function's signature-and-body; got {source_text:?}"
        );

        let moved_lhs: Vec<&DiffChange> = result
            .changes
            .iter()
            .filter(|c| c.side == Side::Lhs && c.kind == DiffChangeKind::Moved)
            .collect();
        assert!(
            !moved_lhs.is_empty(),
            "LHS must emit at least one Moved DiffChange"
        );
        for change in &moved_lhs {
            let meta = change
                .move_metadata
                .as_ref()
                .expect("Moved DiffChange must carry MoveMetadata");
            for src in &meta.sources {
                assert_eq!(
                    src.side,
                    Side::Rhs,
                    "LHS moves point forward to RHS targets"
                );
            }
        }
    }

    #[test]
    fn graph_limit_bailout_still_finds_moves() {
        // The per-section search matches the identical anchor functions in
        // preprocessing, so the graph cap is now forced by one giant function
        // whose body is fully rewritten -- a single changed section large
        // enough to exceed the cap. Even when that section bails to
        // preprocessing-only, the move pass still finds the relocated function
        // among the residual Pending nodes.
        let lang = rust_lang();

        let mut lhs = String::new();
        let mut rhs = String::new();
        // A few identical anchor functions give the top-level LCS a stable
        // in-order chain that excludes the relocated function.
        for i in 0..3 {
            let f = format!("fn anchor_{i}() -> u32 {{ {i} }}\n");
            lhs.push_str(&f);
            rhs.push_str(&f);
        }
        // One giant function, fully rewritten between sides, is a single
        // section whose Dijkstra search exceeds the graph cap.
        let body_a: String = (0..500).map(|i| format!("    let a{i} = {i};\n")).collect();
        let body_b: String = (0..500)
            .map(|i| format!("    let z{i} = {};\n", i * 7 + 1))
            .collect();
        lhs.push_str(&format!("fn giant() {{\n{body_a}}}\n"));
        rhs.push_str(&format!("fn giant() {{\n{body_b}}}\n"));
        // The relocated function is appended on lhs and prepended on rhs, so
        // the in-order LCS cannot pair it and the move pass must.
        lhs.push_str("fn moved_payload(a: u32) -> u32 { a * 2 + a * 3 + a * 5 }\n");
        rhs.insert_str(
            0,
            "fn moved_payload(a: u32) -> u32 { a * 2 + a * 3 + a * 5 }\n",
        );

        let result = diff_with_language(&lang, &lhs, &rhs).unwrap();
        let moved_change = result.changes.iter().find(|c| {
            c.kind == DiffChangeKind::Moved
                && (lhs[c.byte_range.clone()].contains("moved_payload")
                    || rhs[c.byte_range.clone()].contains("moved_payload"))
        });
        assert!(
            moved_change.is_some(),
            "move pass must find the relocated function even under graph cap; got {} changes",
            result.changes.len()
        );
    }

    /// The changes a diff produced, as comparable text.
    fn change_shape(result: &DiffResult) -> Vec<(Side, DiffChangeKind, Range<usize>)> {
        result
            .changes
            .iter()
            .map(|c| (c.side, c.kind, c.byte_range.clone()))
            .collect()
    }

    #[test]
    fn a_memoized_base_diffs_the_same_as_a_cold_one() {
        let lang = rust_lang();
        let base = "fn a() { one(); two(); }\nfn b() { three(); }\n";
        let memo: TreeCache = TreeCache::default();

        // Two edits against one base, which is the shape a keystroke burst
        // produces and the shape the memo exists for.
        for rhs in ["fn a() { one(); TWO(); }\nfn b() { three(); }\n", base] {
            let cold = diff_with_language(&lang, base, rhs).expect("cold diff parses");
            let warm = diff_with_language_cancellable(
                &lang,
                base,
                rhs,
                None,
                Some(&memo),
                None,
                MatchedPairs::Collect,
            )
            .expect("memoized diff parses");

            assert_eq!(
                change_shape(&warm),
                change_shape(&cold),
                "a memoized base yields the same changes as a fresh parse",
            );
            assert_eq!(warm.fell_back_to_line_diff, cold.fell_back_to_line_diff);
        }

        assert_eq!(
            memo.lock().expect("memo poisoned").entries.len(),
            1,
            "one base parsed once, however many edits are diffed against it",
        );
    }

    #[test]
    fn a_memo_separates_languages_over_identical_text() {
        // What matters is that one language's tree is never handed to another.
        // The key is what prevents it, so the key is what this reads.
        let rust = rust_lang();
        let text = "fn a() { one(); }\n";
        let memo: TreeCache = TreeCache::default();

        diff_with_language_cancellable(
            &rust,
            text,
            text,
            None,
            Some(&memo),
            None,
            MatchedPairs::Collect,
        )
        .expect("diff parses");
        let stored = memo.lock().expect("memo poisoned").entries[0].0;
        assert_eq!(
            stored.1, rust.name,
            "the key names the language that parsed"
        );
        assert_eq!(
            stored.0,
            <[u8; 32]>::from(blake3::hash(text.as_bytes())),
            "the key names the text that was parsed",
        );
    }

    #[test]
    fn a_memo_hit_is_read_rather_than_reparsed() {
        let lang = rust_lang();
        let wanted = "fn a() { one(); }\n";
        let decoy_text = "fn zzz() { }\n";
        let memo: TreeCache = TreeCache::default();

        // Seed the slot `wanted` would take with a tree parsed from other
        // text. Nothing in production can produce a memo in this state. It is
        // what makes the read observable, since parsing `wanted` afresh could
        // never yield this tree.
        let key: TreeKey = (blake3::hash(wanted.as_bytes()).into(), lang.name);
        let decoy = parse(&lang, decoy_text, None).expect("decoy parses");
        memo.lock().expect("memo poisoned").insert(key, decoy);

        let got = parse_memoized(&lang, wanted, Some(&memo)).expect("resolves");
        assert_eq!(
            got.root_node().to_sexp(),
            parse(&lang, decoy_text, None)
                .expect("decoy parses")
                .root_node()
                .to_sexp(),
            "a stored tree is handed back instead of parsing again",
        );
    }

    #[test]
    fn a_memo_drops_its_oldest_tree_past_capacity() {
        let lang = rust_lang();
        let memo: TreeCache = TreeCache::default();

        for i in 0..MEMO_CAPACITY + 2 {
            let base = format!("fn f{i}() {{ call(); }}\n");
            diff_with_language_cancellable(
                &lang,
                &base,
                "fn g() {}\n",
                None,
                Some(&memo),
                None,
                MatchedPairs::Collect,
            )
            .expect("diff parses");
        }

        let guard = memo.lock().expect("memo poisoned");
        assert_eq!(guard.entries.len(), MEMO_CAPACITY, "capacity is the bound");
        let oldest = <[u8; 32]>::from(blake3::hash(b"fn f0() { call(); }\n"));
        assert!(
            !guard.entries.iter().any(|(key, _, _)| key.0 == oldest),
            "the first base is the one evicted",
        );
    }

    /// The second diff against one base takes the lowered base from the memo,
    /// and the memo then holds that base with the links a fresh lowering sets.
    ///
    /// Each search relinks the runs it walks. A base kept with those links ends
    /// the next search early, at the end of a run of the diff before.
    #[test]
    fn a_memoized_base_is_lowered_once_and_kept_with_its_links() {
        let lang = rust_lang();
        let base = "fn a() { one(); two(); }\nfn b() { three(); }\n";
        let memo: TreeCache = TreeCache::default();
        let lowerings = || LOWERINGS.with(Cell::get);

        let before = lowerings();
        for rhs in [
            "fn a() { one(); TWO(); }\nfn b() { three(); }\n",
            "fn a() { one(); two(); }\nfn b() { THREE(); }\n",
        ] {
            prepare_diff(&lang, base, rhs, None, Some(&memo), None).expect("diff parses");
        }
        let lowered = lowerings() - before;

        let links = |arena: &SyntaxArena| -> Vec<Option<SyntaxId>> {
            (0..arena.len())
                .map(|i| arena.get(SyntaxId(i)).next_sibling())
                .collect()
        };
        let (fresh, _) = lower_tree(&parse(&lang, base, None).unwrap(), Arc::from(base));
        let guard = memo.lock().expect("memo poisoned");
        let kept = guard.entries[0]
            .2
            .as_ref()
            .expect("the memo keeps the base");
        assert_eq!(
            (lowered, links(&kept.arena)),
            (3, links(&fresh)),
            "two diffs lower the base once and each buffer once, and keep fresh links",
        );
    }

    /// A side over the limit diffs by lines before anything parses it, so a
    /// large data file costs the line pass alone.
    #[test]
    fn a_side_over_the_byte_limit_falls_back_to_the_line_diff() {
        let big = "x".repeat(DEFAULT_BYTE_LIMIT + 1);

        assert_eq!(
            structural_diff::diff_with_language_or_lines(&rust_lang(), "", &big),
            line_diff::diff_lines("", &big),
            "the oversized side gets the line diff whole, its fallback flag included",
        );
    }

    #[test]
    fn the_byte_limit_is_inclusive() {
        let lang = rust_lang();
        let (ten, eleven) = ("fn a() {}\n", "fn ab() {}\n");
        let prepares = |lhs: &str, rhs: &str| {
            prepare_per_file(
                &lang,
                lhs,
                rhs,
                None,
                None,
                None,
                Limits {
                    bytes: 10,
                    ..Limits::DEFAULT
                },
            )
            .is_some()
        };

        assert_eq!(
            [
                prepares(ten, ten),
                prepares(eleven, ten),
                prepares(ten, eleven)
            ],
            [true, false, false],
            "ten-byte sides take the tree pass at a limit of ten, and an eleven-byte side does not",
        );
    }

    #[test]
    fn parse_memoized_within_keeps_no_tree_over_the_limit() {
        let lang = rust_lang();
        let memo = TreeCache::default();
        let parse_and_count = |text: &str| {
            let parsed = parse_memoized_within(&lang, text, Some(&memo), 10).is_some();
            (parsed, memo.lock().expect("memo poisoned").len())
        };

        assert_eq!(
            [
                parse_and_count("fn ab() {}\n"),
                parse_and_count("fn a() {}\n")
            ],
            [(true, 0), (true, 1)],
            "the eleven-byte text parses but stays out, and the ten-byte text stays in",
        );
    }

    #[test]
    fn cancellation_flag_returns_preprocessing_only_result() {
        // Setting the cancel flag before the first vertex expansion
        // should not prevent a result; Dijkstra bails on the first poll
        // and we fall through to preprocessing + moves. The output may
        // be coarser, but it is still a valid DiffResult.
        let lang = rust_lang();
        let cancel = AtomicBool::new(true);
        let lhs = "fn a() { call(arg1, arg2, arg3); }";
        let rhs = "fn b() { call(arg1, arg2, arg3); }";
        let result = diff_with_language_cancellable(
            &lang,
            lhs,
            rhs,
            Some(&cancel),
            None,
            None,
            MatchedPairs::Collect,
        )
        .expect("parse succeeds even on cancel");
        assert!(!result.fell_back_to_line_diff);
        // The structural-diff pipeline completed; we got changes even
        // though Dijkstra bailed immediately.
        assert!(!result.changes.is_empty());
    }

    #[test]
    fn a_section_over_the_cap_is_reported_unsearched() {
        let (lhs, rhs) = ("fn a() { x(1, 2, 3) }", "fn a() { y(4, 5, 6) }");
        let result = diff_capped(lhs, rhs, 10);

        let spans: Vec<(&str, &str)> = result
            .unsearched
            .iter()
            .map(|(l, r)| (&lhs[l.clone()], &rhs[r.clone()]))
            .collect();
        assert_eq!(
            spans,
            [("x(1, 2, 3)", "y(4, 5, 6)")],
            "the changed call is the one section, and the cap stops its search",
        );
    }

    #[test]
    fn a_search_that_finishes_reports_nothing_unsearched() {
        let result = diff_with_language(
            &rust_lang(),
            "fn a() { x(1, 2, 3) }",
            "fn a() { y(4, 5, 6) }",
        )
        .unwrap();

        assert!(
            result.unsearched.is_empty(),
            "the search finished: {:?}",
            result.unsearched,
        );
    }

    /// [`diff_with_language`] with each section's search capped at `vertices`.
    fn diff_capped(lhs: &str, rhs: &str, vertices: usize) -> DiffResult {
        let limits = Limits {
            vertices,
            ..Limits::DEFAULT
        };
        let prepared = prepare_per_file(&rust_lang(), lhs, rhs, None, None, None, limits)
            .expect("both sides parse");
        finalize_single(
            &PreparedDiff {
                prepared,
                _marker: PhantomData,
            },
            MatchedPairs::Collect,
        )
    }

    #[test]
    fn changeset_detects_cross_file_function_migration() {
        let lang = rust_lang();
        let buf_a = BufferRef {
            path: std::path::PathBuf::from("a.rs"),
            fingerprint: [1u8; 32],
        };
        let buf_b = BufferRef {
            path: std::path::PathBuf::from("b.rs"),
            fingerprint: [2u8; 32],
        };

        let inputs = vec![
            FileDiffInput {
                buffer: buf_a.clone(),
                language: Some(lang.clone()),
                lhs_text: "fn relocated() { let x = 1; let y = 2; let z = 3; }\n\
                           fn stays_a() { call_a(); }",
                rhs_text: "fn stays_a() { call_a(); }",
            },
            FileDiffInput {
                buffer: buf_b.clone(),
                language: Some(lang.clone()),
                lhs_text: "fn stays_b() { call_b(); }",
                rhs_text: "fn stays_b() { call_b(); }\n\
                           fn relocated() { let x = 1; let y = 2; let z = 3; }",
            },
        ];

        let results = diff_changeset(inputs, None);
        assert_eq!(results.len(), 2);

        let file_a_lhs_moved: Vec<&DiffChange> = results[0]
            .changes
            .iter()
            .filter(|c| c.side == Side::Lhs && c.kind == DiffChangeKind::Moved)
            .collect();
        assert!(
            !file_a_lhs_moved.is_empty(),
            "file 0 LHS must contain Moved hunks for the migrated function; got {:?}",
            results[0].changes
        );
        let meta = file_a_lhs_moved[0]
            .move_metadata
            .as_ref()
            .expect("Moved hunk must carry metadata");
        assert!(
            meta.sources
                .iter()
                .any(|s| s.buffer.as_ref() == Some(&buf_b)),
            "file 0 LHS Moved hunk must point at file 1 via BufferRef; got sources {:?}",
            meta.sources
        );

        let file_b_rhs_moved: Vec<&DiffChange> = results[1]
            .changes
            .iter()
            .filter(|c| c.side == Side::Rhs && c.kind == DiffChangeKind::Moved)
            .collect();
        assert!(
            !file_b_rhs_moved.is_empty(),
            "file 1 RHS must contain Moved hunks for the migrated function; got {:?}",
            results[1].changes
        );
        let meta = file_b_rhs_moved[0]
            .move_metadata
            .as_ref()
            .expect("Moved hunk must carry metadata");
        assert!(
            meta.sources
                .iter()
                .any(|s| s.buffer.as_ref() == Some(&buf_a)),
            "file 1 RHS Moved hunk must point at file 0 via BufferRef; got sources {:?}",
            meta.sources
        );
    }

    #[test]
    fn changeset_intra_file_move_keeps_buffer_none() {
        // A move within a single file must keep MoveSource.buffer = None
        // even when invoked through the multi-file API. The documented
        // invariant on MoveSource is that intra-file moves carry no
        // BufferRef.
        let lang = rust_lang();
        let inputs = vec![FileDiffInput {
            buffer: BufferRef {
                path: std::path::PathBuf::from("a.rs"),
                fingerprint: [1u8; 32],
            },
            language: Some(lang),
            lhs_text: "fn alpha() { let x = 1; let y = 2; let z = 3; }\n\
                       fn beta() { let p = 10; let q = 20; let r = 30; }",
            rhs_text: "fn beta() { let p = 10; let q = 20; let r = 30; }\n\
                       fn alpha() { let x = 1; let y = 2; let z = 3; }",
        }];

        let results = diff_changeset(inputs, None);
        assert_eq!(results.len(), 1);
        let moved: Vec<&DiffChange> = results[0]
            .changes
            .iter()
            .filter(|c| c.kind == DiffChangeKind::Moved)
            .collect();
        assert!(
            !moved.is_empty(),
            "intra-file swap must produce Moved hunks"
        );
        for change in &moved {
            let meta = change.move_metadata.as_ref().expect("metadata required");
            for source in &meta.sources {
                assert!(
                    source.buffer.is_none(),
                    "intra-file MoveSource must have buffer=None; got {source:?}"
                );
            }
        }
    }
}
