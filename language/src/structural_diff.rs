//! Tree-aware structural diff of two source texts.
//!
//! The diff follows difftastic's design. A shortest-path search runs over an
//! edit graph whose vertices pair an lhs position, an rhs position, and the
//! stack of lists entered on the way. [`diff_with_language`] diffs one file,
//! and [`diff_changeset`] diffs several files and finds moves across them.
//!
//! Pipeline:
//!
//! ```text
//!   parse both sides (tree-sitter)
//!     -> lower each tree into a Syntax arena       (lower, arena, content_id)
//!         -> tag unchanged subtrees by content id   (unchanged)
//!             -> search each changed section        (dijkstra, graph)
//!                 -> correct sliders                (sliders)
//!                     -> detect moves               (moves)
//!                         -> collect DiffChanges    (tree_diff)
//!                             -> refine prose pairs (refine)
//! ```
//!
//! A side that fails to parse, or that is over [`DEFAULT_BYTE_LIMIT`], takes
//! the line diff, [`diff_lines`], instead. It runs imara-diff's histogram over
//! the lines, and the same refine narrows its replaced pairs.
//! [`diff_with_language_or_lines`] picks the path. A section whose search
//! passes its vertex cap keeps the preprocessing's answer, and
//! [`DiffResult::unsearched`] lists it.
//!
//! Reference: `references/difftastic/src/diff/`. Algorithm and cost values
//! are taken from there; see in-code citations on each ported piece.

mod arena;
mod content_id;
mod dijkstra;
mod fx;
mod graph;
mod line_diff;
mod lower;
mod moves;
mod refine;
mod residue;
mod sliders;
mod stack;
mod tree_diff;
mod unchanged;

#[cfg(test)]
use crate::{parse, test_util::rust_lang};
pub use arena::{Atom, List, Syntax, SyntaxArena, SyntaxId};
pub use content_id::ContentId;
pub use line_diff::{align_lines, char_hunks, diff_lines, line_hunks, line_origins};
pub use lower::lower_tree;
pub use moves::{ChangesetMoveRecord, FileMoveInput, MoveRecord, find_moves};
pub use residue::{MoveResidue, finalize_single_with_residue, pair_residues};
use std::{ops::Range, path::PathBuf, sync::Arc};
pub use tree_diff::{
    ChangesetSlot, DEFAULT_BYTE_LIMIT, PreparedDiff, TreeCache, TreeMemo, diff_changeset,
    diff_changeset_from_slots, diff_with_language, diff_with_language_cancellable, finalize_single,
    parse_memoized, prepare_diff,
};
pub use unchanged::{
    ChangeKind as PreprocessChangeKind, ChangeMap, PreprocessResult, mark_unchanged,
};

/// Side of a structural diff that a [`DiffChange`] applies to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Side {
    /// Left-hand side, typically the base / "before" version.
    Lhs,
    /// Right-hand side, typically the buffer / "after" version.
    Rhs,
}

/// Reason a region was flagged as changed.
///
/// Mirrors `difftastic::diff::changes::ChangeKind` plus a `Moved` variant
/// that difftastic doesn't model: a syntactic subtree that exists on both
/// sides with matching [`ContentId`] but at a different relative
/// position. Detected by the post-Dijkstra move pass in [`find_moves`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    /// Bytes added on this side that have no counterpart on the other.
    Novel,
    /// Bytes that replaced corresponding bytes on the other side.
    Replaced,
    /// Bytes that moved from (Lhs) or to (Rhs) an alternate location.
    /// Paired with a [`MoveMetadata`] on the owning [`DiffChange`] that
    /// identifies the counterpart location(s).
    Moved,
}

/// One contiguous changed region of one side of the diff. Byte offsets are
/// relative to that side's input rope. [`Self::move_metadata`] is `Some` iff
/// [`Self::kind`] is [`ChangeKind::Moved`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffChange {
    pub side: Side,
    pub byte_range: Range<usize>,
    pub kind: ChangeKind,
    pub move_metadata: Option<Arc<MoveMetadata>>,
    /// Pairs an [`Lhs`](Side::Lhs) `Replaced` change with its
    /// [`Rhs`](Side::Rhs) counterpart. Within a single [`DiffResult`],
    /// a given `pair_id` appears on exactly one `Lhs` entry and one
    /// `Rhs` entry. `None` for [`ChangeKind::Novel`] (pure add/delete)
    /// and [`ChangeKind::Moved`] changes, which have other pairing
    /// machinery.
    pub pair_id: Option<u32>,
    /// For [`Lhs`](Side::Lhs)-side deletions (`kind == Novel`), the
    /// [`Rhs`](Side::Rhs) line number (0-based) where the deletion
    /// logically belongs; used to anchor deleted content at the right
    /// position in the buffer view. `None` for any other kind.
    pub deletion_rhs_anchor: Option<u32>,
    /// The chars of a prose [`ChangeKind::Replaced`] change that differ from its
    /// counterpart, so a one-word edit marks only that word.
    ///
    /// `Some` with ranges holds the sub-ranges of [`byte_range`](Self::byte_range)
    /// whose chars differ from the counterpart. A line with no counterpart
    /// marks whole, with its newline when the change holds it. `Some` and empty
    /// is a side in which the refine found no differing char, such as the old
    /// side of an insertion, or a pair whose lines differ only in their
    /// terminators. Nothing inside it marks. `None` is a change the refine never
    /// narrowed, such as a non-`Replaced` change or a code atom, and it marks its
    /// whole `byte_range`.
    ///
    /// Always `None` when [`prose`](Self::prose) is false. A code atom has a
    /// token boundary of its own, so a mark inside one claims an edit the
    /// reader never made.
    ///
    /// This is supplementary display data only. It never alters `byte_range`,
    /// the pair structure, or hunk extents.
    pub refined_spans: Option<Vec<Range<usize>>>,
    /// Every atom in the run is a string or comment atom, or the change comes
    /// from a line diff, so the changed chars sit inside text with no token
    /// boundary to mark them.
    ///
    /// A renderer marks a prose change more heavily for that reason. A run
    /// mixing prose and code atoms is not prose, because the code atom brings
    /// the boundary back.
    pub prose: bool,
}

/// A token the tree diff holds unchanged, as its byte range on each side.
///
/// A line diff pairs lines by their text, so a call reformatted across lines
/// pairs nothing, though every token in it survived. A pair names one surviving
/// token on both sides, so a consumer aligns lines by the tokens they share.
///
/// A token makes a pair only when the structure paired around it starts at or
/// before the first token of its line, on both sides. A token kept inside a
/// statement novel on both sides makes none, such as an identifier moved into
/// a new call. The lines of a replaced block then do not thread into the block
/// that replaced it.
///
/// [`DiffResult::unchanged_lines`] holds the same shape for the lines that a
/// prose pair's refine found equal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchedPair {
    pub lhs: Range<usize>,
    pub rhs: Range<usize>,
}

/// Whether a structural diff collects the [`MatchedPair`]s that line alignment
/// reads.
///
/// The pairs cost a walk over every matched subtree and a sort. A caller that
/// reads only the changes, such as the editor's diff job, skips them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchedPairs {
    /// Fill [`DiffResult::matched`].
    Collect,
    /// Leave [`DiffResult::matched`] empty.
    Skip,
}

/// Provenance for a [`ChangeKind::Moved`] region. `sources` enumerates the
/// counterpart location(s) on the other side: length 1 for unambiguous
/// moves and `> 1` when multiple candidate source locations share the
/// same [`ContentId`] (consolidation from N places into one, or an
/// ambiguous N:M pairing).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MoveMetadata {
    pub sources: Vec<MoveSource>,
}

/// One candidate source location for a [`MoveMetadata`]. `buffer` is
/// `None` for intra-file moves (both sides of the same diff refer to the
/// same logical file) and `Some` when the move crosses files inside a
/// changeset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MoveSource {
    pub buffer: Option<BufferRef>,
    pub side: Side,
    pub byte_range: Range<usize>,
    pub line_range: Range<u32>,
}

/// Identifier for the file a cross-file [`MoveSource`] points at.
///
/// `fingerprint` is the [`fingerprint_bytes`] of the file's source text, which
/// the diff treats as an opaque 32-byte key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BufferRef {
    pub path: PathBuf,
    pub fingerprint: [u8; 32],
}

/// One file's contribution to a [`diff_changeset`] call.
///
/// The text is borrowed for the call's duration. The structural pass copies
/// what it keeps into owned arenas, and only the line-diff fallback reads the
/// borrowed slices directly, so a caller can pass slices into buffers it
/// already holds rather than cloning them.
///
/// `language: None` falls back to [`diff_lines`] for that file: cross-file
/// moves require a parse on both sides, so unparsed inputs produce a normal
/// line-diff and do not participate in cross-file move detection.
#[derive(Clone)]
pub struct FileDiffInput<'a> {
    pub buffer: BufferRef,
    pub language: Option<Arc<crate::Language>>,
    pub lhs_text: &'a str,
    pub rhs_text: &'a str,
}

/// Result of [`diff`] / [`diff_lines`]. `fell_back_to_line_diff` is `true`
/// for the line-diff path so callers can surface that the structural
/// algorithm was not used (either by design or due to a graph-cap fall
/// through).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiffResult {
    pub changes: Vec<DiffChange>,
    pub fell_back_to_line_diff: bool,
    /// The token pairs the tree diff holds unchanged inside structure that
    /// starts both lines, in lhs order.
    ///
    /// A consumer aligns lines by them without threading a replaced block into
    /// the block that replaced it, as [`MatchedPair`] describes.
    ///
    /// The two ranges of a pair hold equal text. The line fallback pairs no
    /// tokens, so its result leaves this empty, and so does a diff run under
    /// [`MatchedPairs::Skip`].
    pub matched: Vec<MatchedPair>,
    /// Every line pair that the refine of a prose `Replaced` pair found equal,
    /// in lhs order.
    ///
    /// The refine aligns a pair's lines before it compares their chars. So
    /// lines inserted in the middle of a long string, comment, or YAML block
    /// scalar leave the lines around them equal on both sides. Those lines sit
    /// inside the pair's byte range, but they did not change. A consumer shows
    /// them as context and aligns its rows by them. A blank line pairs as two
    /// empty ranges at its start.
    ///
    /// A line counts only when nothing about it changed. So a file's last line
    /// that gained or lost its newline stays out. So does every line of a pair
    /// whose lines all match, since what changed there lies outside the text
    /// the refine compares.
    pub unchanged_lines: Vec<MatchedPair>,
    /// The byte spans, lhs then rhs, of the changed sections whose search
    /// passed the vertex cap or was cancelled.
    ///
    /// The changes inside them are the preprocessing's whole `Novel` runs and
    /// the move pass's guesses, not a search's answer. A consumer that holds a
    /// finer answer for those bytes, such as a line diff's char refinement,
    /// keeps it there. The line fallback leaves this empty.
    pub unsearched: Vec<(Range<usize>, Range<usize>)>,
}

/// 32-byte blake3 hash of `text`.
///
/// A caller keeps the hash in place of the text when it only compares texts,
/// for example in a memo key or a stored content hash. The hash also fills
/// [`BufferRef::fingerprint`], which identifies the source file of a
/// cross-file move.
pub fn fingerprint_bytes(text: &str) -> [u8; 32] {
    blake3::hash(text.as_bytes()).into()
}

/// Public entry point for callers without a language. Routes to the
/// line-diff fallback. Use [`diff_with_language_or_lines`] when a
/// language is available to get structural-quality output.
pub fn diff(lhs: &str, rhs: &str) -> DiffResult {
    diff_lines(lhs, rhs)
}

/// Best-quality diff for callers that have a [`crate::Language`].
///
/// Tries the structural path first ([`diff_with_language`]), falling
/// through to [`diff_lines`] when either side is over
/// [`DEFAULT_BYTE_LIMIT`] or fails to parse. The `fell_back_to_line_diff`
/// flag on the returned [`DiffResult`] tells the two paths apart, for a
/// host that badges a line diff as approximate.
pub fn diff_with_language_or_lines(
    language: &Arc<crate::Language>,
    lhs: &str,
    rhs: &str,
) -> DiffResult {
    match diff_with_language(language, lhs, rhs) {
        Some(result) => result,
        None => diff_lines(lhs, rhs),
    }
}

/// `source` parsed as Rust and lowered into an arena, with the root it lowered
/// to.
#[cfg(test)]
fn lower_rust(source: &str) -> (SyntaxArena, SyntaxId) {
    let lang = rust_lang();
    let tree = parse(&lang, source, None).unwrap();
    lower_tree(&tree, Arc::from(source))
}

#[cfg(test)]
mod tests {
    use super::fingerprint_bytes;

    #[test]
    fn fingerprint_differs_per_text() {
        assert_ne!(fingerprint_bytes("a"), fingerprint_bytes("b"));
        assert_eq!(fingerprint_bytes("abc"), fingerprint_bytes("abc"));
    }
}
