use crate::{
    action_handlers::{
        movement::{window_around, PairScan, BRACKET_PAIRS},
        pane_editor_ids,
    },
    app::{Stoat, UpdateEffect},
    buffer::TextBuffer,
    render::hints::ChordHints,
};
use std::{cmp::Reverse, ops::Range, sync::Arc};
use stoat_language::Language;
use stoat_text::{Bias, Rope, SelectionGoal};

/// The chars an armed `m s` chord takes, each with the label its hint row
/// reads.
///
/// The rows follow [`surround_pair_for`] and the chord's Enter arm in
/// `handle_key`. A bracket char wraps the selection in its pair, and any other
/// char wraps it in that char on both sides. The quotes have a row of their
/// own because they are the usual case of that rule. The Enter row reads
/// `Ret`, the label that the keymap's hint boxes give that key.
///
/// The box leaves out the rarer pairs in [`BRACKET_PAIRS`] to stay short.
/// Those chars wrap in their pair too, which the `any` row does not say.
pub(crate) const SURROUND_ADD_HINTS: &[(&str, &str)] = &[
    ("(", "pair"),
    ("[", "pair"),
    ("{", "pair"),
    ("<", "pair"),
    ("\"", "quote"),
    ("'", "quote"),
    ("`", "quote"),
    ("Ret", "own line"),
    ("any", "that char both sides"),
];

/// The chars that name an existing pair, each with the label its hint row
/// reads.
///
/// An armed `m r` chord takes one as its first char, and an armed `m d`
/// chord takes one as its only char. `m` names the nearest pair of any type.
/// Every other char names its pair through [`surround_pair_for`], so a quote
/// names a pair of that quote. As in [`SURROUND_ADD_HINTS`], the box leaves
/// out the rarer pairs in [`BRACKET_PAIRS`].
pub(crate) const SURROUND_FROM_HINTS: &[(&str, &str)] = &[
    ("m", "closest pair"),
    ("(", "pair"),
    ("[", "pair"),
    ("{", "pair"),
    ("<", "pair"),
    ("\"", "pair"),
    ("'", "pair"),
    ("`", "pair"),
];

/// The chars an armed `m r` chord takes as its second char, each with the
/// label its hint row reads.
///
/// The rows are those of [`SURROUND_ADD_HINTS`] without its `Ret` row, since
/// a key other than a char cancels this stage.
pub(crate) const SURROUND_TO_HINTS: &[(&str, &str)] = &[
    ("(", "pair"),
    ("[", "pair"),
    ("{", "pair"),
    ("<", "pair"),
    ("\"", "quote"),
    ("'", "quote"),
    ("`", "quote"),
    ("any", "that char both sides"),
];

/// Two-step capture state for [`surround_replace`]: arms after the action
/// fires, transitions to [`SurroundReplaceStage::AwaitTo`] once the user
/// types the from-char, then back to [`SurroundReplaceStage::Idle`] after
/// the to-char applies the edit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SurroundReplaceStage {
    #[default]
    Idle,
    AwaitFrom,
    AwaitTo(char),
}

impl SurroundReplaceStage {
    /// The hints box for the char this stage waits on, or `None` while idle.
    pub(crate) fn hints(self) -> Option<ChordHints> {
        match self {
            SurroundReplaceStage::Idle => None,
            SurroundReplaceStage::AwaitFrom => Some(ChordHints {
                title: "replace pair",
                rows: SURROUND_FROM_HINTS,
            }),
            SurroundReplaceStage::AwaitTo(_) => Some(ChordHints {
                title: "replace with",
                rows: SURROUND_TO_HINTS,
            }),
        }
    }
}

pub(super) fn surround_add(stoat: &mut Stoat) -> UpdateEffect {
    stoat.pending_surround_add = true;
    UpdateEffect::Redraw
}

pub(super) fn surround_replace(stoat: &mut Stoat) -> UpdateEffect {
    stoat.pending_surround_count = super::arming_count(stoat);
    stoat.pending_surround_replace = SurroundReplaceStage::AwaitFrom;
    UpdateEffect::Redraw
}

pub(super) fn surround_delete(stoat: &mut Stoat) -> UpdateEffect {
    stoat.pending_surround_count = super::arming_count(stoat);
    stoat.pending_surround_delete = true;
    UpdateEffect::Redraw
}

/// Wrap every non-empty selection in the focused editor with the pair
/// [`surround_pair_for`] names, skipping collapsed ones.
pub(crate) fn execute_surround_add(stoat: &mut Stoat, ch: char) -> UpdateEffect {
    let (open, close) = surround_pair_for(ch);
    execute_surround_add_pair(stoat, &open.to_string(), &close.to_string())
}

/// Wrap every non-empty selection with `open` and `close`, skipping collapsed
/// ones.
///
/// Takes text rather than the pair's two chars, because a line ending is a
/// string and CRLF is two of them.
///
/// Each affected selection comes out covering the whole pair, opener through
/// closer, with the direction it had. The pair is what the operation just made,
/// so it is what a follow-up edit or a second wrap acts on. Select mode ends
/// here rather than at a binding. The char completing the chord is consumed
/// before any keymap lookup runs, so no binding sees it.
pub(crate) fn execute_surround_add_pair(
    stoat: &mut Stoat,
    open: &str,
    close: &str,
) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    let Some((editor_id, _)) = pane_editor_ids(ws) else {
        return UpdateEffect::None;
    };

    let (buffer_id, mut entries) = {
        let editor = ws.editors.get_mut(editor_id).expect("editor");
        let buffer_id = editor.buffer_id;
        let display_snapshot = editor.display_map.snapshot();
        let buffer_snapshot = display_snapshot.buffer_snapshot();
        let entries: Vec<(usize, usize, usize, bool)> = editor
            .selections
            .all_anchors()
            .iter()
            .filter_map(|sel| {
                let s = buffer_snapshot.resolve_anchor(&sel.start);
                let e = buffer_snapshot.resolve_anchor(&sel.end);
                if s == e {
                    return None;
                }
                Some((sel.id, s, e, sel.reversed))
            })
            .collect();
        (buffer_id, entries)
    };

    if entries.is_empty() {
        return UpdateEffect::None;
    }

    entries.sort_by_key(|(_, s, _, _)| *s);

    {
        let buffer = ws.buffers.get(buffer_id).expect("buffer");
        let mut guard = buffer.write().expect("poisoned");
        // The close sits past the open within a selection and the selections
        // are visited back to front, so flattening the pair per selection
        // leaves the whole sequence descending.
        let batch: Vec<(Range<usize>, &str)> = entries
            .iter()
            .rev()
            .flat_map(|(_, s, e, _)| [(*e..*e, close), (*s..*s, open)])
            .collect();
        guard.edit_batch(&batch);
    }

    let open_len = open.len();
    let close_len = close.len();
    let mut id_to_range: std::collections::HashMap<usize, (usize, usize, bool)> =
        std::collections::HashMap::with_capacity(entries.len());
    let mut shift: i64 = 0;
    for (id, s, e, reversed) in entries.iter() {
        let new_start = (*s as i64 + shift) as usize;
        let new_end = (*e as i64 + shift) as usize + open_len + close_len;
        id_to_range.insert(*id, (new_start, new_end, *reversed));
        shift += (open_len + close_len) as i64;
    }

    let editor = ws.editors.get_mut(editor_id).expect("editor still exists");
    let new_display = editor.display_map.snapshot();
    let new_buf = new_display.buffer_snapshot();

    editor.selections.transform(new_buf, |sel| {
        let mut new = sel.clone();
        if let Some(&(start_off, end_off, reversed)) = id_to_range.get(&sel.id) {
            new.start = new_buf.anchor_at(start_off, Bias::Left);
            new.end = new_buf.anchor_at(end_off, Bias::Right);
            new.reversed = reversed;
            new.goal = SelectionGoal::None;
        }
        new
    });
    stoat.set_focused_mode("normal".to_string());
    UpdateEffect::Redraw
}

/// The pair `ch` names, whichever of its two ends the user typed.
///
/// A character that opens or closes a bracket names that bracket. Anything else
/// names itself at both ends, which is what makes the quotes work and lets a
/// user wrap a selection in any character at all.
pub(crate) fn surround_pair_for(ch: char) -> (char, char) {
    BRACKET_PAIRS
        .into_iter()
        .find(|&(open, close)| ch == open || ch == close)
        .unwrap_or((ch, ch))
}

/// Apply the consumed-char keypress to the pending surround_delete
/// chord. For every selection's primary cursor, find the nearest
/// enclosing surround pair and remove its open / close. `ch` names the
/// pair type, except `m`, which means the nearest pair of any type (so a
/// literal `m...m` pair is unreachable). A count typed in front of the
/// chord reaches that far out, so `2 m d (` takes the parens around the
/// nearest ones. Nothing is edited unless every cursor names a pair of
/// its own, per [`collect_surround_pairs`].
pub(crate) fn execute_surround_delete(stoat: &mut Stoat, ch: char) -> UpdateEffect {
    let pair = (ch != 'm').then(|| surround_pair_for(ch));
    let skip = stoat.pending_surround_count.saturating_sub(1);
    let pairs = match collect_surround_pairs(stoat, pair, skip) {
        Some(p) if !p.is_empty() => p,
        _ => return UpdateEffect::None,
    };

    let buffer_id = focused_buffer_id(stoat).expect("checked by collect_surround_pairs");
    let ws = stoat.active_workspace_mut();
    let buffer = ws.buffers.get(buffer_id).expect("buffer");
    let mut guard = buffer.write().expect("poisoned");

    let edits = pairs
        .iter()
        .flat_map(|(open_off, close_off, open, close)| {
            [
                (*open_off, open.len_utf8(), ""),
                (*close_off, close.len_utf8(), ""),
            ]
        })
        .collect();
    edit_delimiters(&mut guard, edits);

    UpdateEffect::Redraw
}

/// Apply the consumed two-char keypresses to the pending
/// surround_replace chord. For every selection's primary cursor, find
/// the nearest enclosing surround pair and replace its open / close with
/// the canonical pair for `to`. `from` names the pair type, except `m`,
/// which means the nearest pair of any type. `to` is always a literal
/// pair char. A count typed in front of the chord reaches that far out,
/// so `2 m r ( [` rewrites the parens around the nearest ones. Nothing is
/// edited unless every cursor names a pair of its own, per
/// [`collect_surround_pairs`].
pub(crate) fn execute_surround_replace(stoat: &mut Stoat, from: char, to: char) -> UpdateEffect {
    let from_pair = (from != 'm').then(|| surround_pair_for(from));
    let (new_open, new_close) = surround_pair_for(to);
    let skip = stoat.pending_surround_count.saturating_sub(1);
    let pairs = match collect_surround_pairs(stoat, from_pair, skip) {
        Some(p) if !p.is_empty() => p,
        _ => return UpdateEffect::None,
    };

    let buffer_id = focused_buffer_id(stoat).expect("checked by collect_surround_pairs");
    let ws = stoat.active_workspace_mut();
    let buffer = ws.buffers.get(buffer_id).expect("buffer");
    let mut guard = buffer.write().expect("poisoned");
    let new_open_str = new_open.to_string();
    let new_close_str = new_close.to_string();

    let edits = pairs
        .iter()
        .flat_map(|(open_off, close_off, old_open, old_close)| {
            [
                (*open_off, old_open.len_utf8(), new_open_str.as_str()),
                (*close_off, old_close.len_utf8(), new_close_str.as_str()),
            ]
        })
        .collect();
    edit_delimiters(&mut guard, edits);

    UpdateEffect::Redraw
}

/// Apply delimiter edits given as `(offset, len, replacement)`, from the end of
/// the buffer backwards.
///
/// The offsets were read off the text as it stood before any of them ran, and
/// nested pairs interleave their four delimiters, so the outer close sits past
/// the inner pair and moves when the inner pair is edited. Taking the whole set
/// from the end means every edit only ever disturbs text already dealt with.
///
/// Delimiters at one offset collapse to a single edit. A quote can close one
/// pair and open the next, as the middle quote of `"a"b"` does for cursors on
/// either side of it, and editing that offset twice would consume the character
/// after it.
fn edit_delimiters(buffer: &mut TextBuffer, mut edits: Vec<(usize, usize, &str)>) {
    edits.sort_unstable_by_key(|&(offset, _, _)| offset);
    edits.dedup_by_key(|&mut (offset, _, _)| offset);

    let batch: Vec<(Range<usize>, &str)> = edits
        .iter()
        .rev()
        .map(|(offset, len, replacement)| (*offset..*offset + *len, *replacement))
        .collect();
    buffer.edit_batch(&batch);
}

/// One [`PairScan`] per syntax tree, built lazily and shared across the cursors
/// of one press.
///
/// Collecting a scan's skip zones walks the tree over a window tens of
/// kilobytes wide, which on a large file is milliseconds. Every cursor of a
/// multi-cursor chord asks the same question of the same tree, so the answer is
/// worth keeping.
///
/// Keyed on the tree rather than shared outright, because a cursor inside an
/// injected region reads that region's own tree and a scan over the outer one
/// says nothing about it.
pub struct PairScans<'a> {
    /// The windows this press's cursors reach, merged where they overlap, and
    /// ascending by start. A cursor reads the one holding it.
    ///
    /// Clustered rather than one window spanning them all. Cursors typing
    /// together share a scan, which is the cost this exists to avoid, while
    /// cursors at the ends of a large file share nothing and a window covering
    /// both would make either scan walk the whole tree.
    windows: Vec<Range<usize>>,
    scans: Vec<(*const stoat_language::Tree, usize, PairScan<'a>)>,
}

impl<'a> PairScans<'a> {
    /// The scan covering `cursor` in `tree`, collecting it on first ask.
    pub fn scan_for(
        &mut self,
        tree: Option<&'a stoat_language::Tree>,
        cursor: usize,
    ) -> &PairScan<'a> {
        let key = tree.map_or(std::ptr::null(), |t| t as *const _);
        let cluster = self.cluster_of(cursor);
        let idx = match self
            .scans
            .iter()
            .position(|(seen, at, _)| *seen == key && *at == cluster)
        {
            Some(idx) => idx,
            None => {
                self.scans.push((
                    key,
                    cluster,
                    PairScan::over(tree, self.windows[cluster].clone()),
                ));
                self.scans.len() - 1
            },
        };
        &self.scans[idx].2
    }

    /// The cluster whose window holds `cursor`.
    ///
    /// Every cursor the press was built from sits in one, its own window having
    /// gone into the merge. A cursor from anywhere else takes the nearest,
    /// which collects zones it does not ask about rather than answering wrongly.
    fn cluster_of(&self, cursor: usize) -> usize {
        self.windows
            .partition_point(|window| window.end <= cursor)
            .min(self.windows.len() - 1)
    }
}

/// Prepare the shared scans for a press whose cursors sit at `heads`.
///
/// Nothing is collected here. The windows are settled and the trees are met as
/// [`PairScans::scan_for`] is called, so a press whose cursors all miss their
/// pair by text alone collects nothing.
pub fn shared_pair_scans<'a>(heads: impl Iterator<Item = usize>) -> PairScans<'a> {
    let mut heads: Vec<usize> = heads.collect();
    heads.sort_unstable();

    let mut windows: Vec<Range<usize>> = Vec::with_capacity(heads.len().max(1));
    for head in heads {
        let window = window_around(head);
        match windows.last_mut() {
            Some(prev) if window.start <= prev.end => prev.end = prev.end.max(window.end),
            _ => windows.push(window),
        }
    }
    // A press with no cursors still answers, so there is always a cluster to
    // find.
    if windows.is_empty() {
        windows.push(window_around(0));
    }

    PairScans {
        windows,
        scans: Vec::new(),
    }
}
/// Walk every selection's primary cursor in the focused editor and
/// gather the enclosing surround pair per cursor, each carrying its own
/// delimiter chars as `(open_off, close_off, open, close)`. Returns the
/// pairs sorted ascending, or `None` when the focused pane is not an
/// editor.
///
/// `skip` reaches past that many pairs around every cursor, so a count of
/// two on the chord passes one.
///
/// Two cases return `None` with a status set, leaving the caller nothing
/// to edit. A cursor with no pair around it aborts the whole operation,
/// and so does a pair two cursors both name.
///
/// The `pair` argument chooses how each cursor resolves.
/// `Some((open, close))` finds the enclosing pair of that one type via
/// [`surround_pair_at`]. `None` (the `m` case) finds the innermost
/// enclosing pair of any type via [`closest_pair_at`], which may resolve
/// different types across cursors. Either way brackets inside string /
/// comment nodes are skipped when the buffer has a syntax map.
fn collect_surround_pairs(
    stoat: &mut Stoat,
    pair: Option<(char, char)>,
    skip: usize,
) -> Option<Vec<(usize, usize, char, char)>> {
    let (buffer_id, cursors) = {
        let ws = stoat.active_workspace_mut();
        let (editor_id, _) = pane_editor_ids(ws)?;
        let editor = ws.editors.get_mut(editor_id).expect("editor");
        let buffer_id = editor.buffer_id;
        let snapshot = editor.display_map.snapshot();
        let buffer_snapshot = snapshot.buffer_snapshot();
        let cursors: Vec<(usize, Range<usize>)> = editor
            .selections
            .all_anchors()
            .iter()
            .map(|sel| {
                let tail_off = buffer_snapshot.resolve_anchor(&sel.tail());
                let head_off = buffer_snapshot.resolve_anchor(&sel.head());
                let cursor = stoat_text::cursor_offset(buffer_snapshot.rope(), tail_off, head_off);
                let span = buffer_snapshot.resolve_anchor(&sel.start)
                    ..buffer_snapshot.resolve_anchor(&sel.end);
                (cursor, span)
            })
            .collect();
        (buffer_id, cursors)
    };

    let ws = stoat.active_workspace();
    let buffer = ws.buffers.get(buffer_id)?;
    let rope = buffer.read().expect("poisoned").rope().clone();
    let snapshot = ws.buffers.syntax_map(buffer_id).map(|m| m.snapshot());

    // Only the closest-pair walk reads zones, so only it collects any.
    let mut scans = shared_pair_scans(cursors.iter().map(|(head, _)| *head));

    let mut pairs: Vec<(usize, usize, char, char)> = Vec::with_capacity(cursors.len());
    let mut claimed: Vec<usize> = Vec::with_capacity(cursors.len() * 2);
    for (head, span) in cursors {
        let tree = deepest_tree_at(snapshot, head);

        let found = match pair {
            Some((open, close)) => {
                let scan = PairScan::plaintext(tree);
                find_surround_pair(&rope, head, open, close, &scan, skip)
                    .map(|(open_off, close_off)| (open_off, close_off, open, close))
            },
            None => closest_surround_pair(&rope, head, scans.scan_for(tree, head), skip, span)
                .map(|(open, close, open_off, close_off)| (open_off, close_off, open, close)),
        };
        // Both misses abort the whole operation rather than dropping the
        // cursor. A partial edit across cursors is the one outcome the user has
        // no way to undo by eye, since which cursors landed is invisible once
        // the text has changed.
        let Some(found) = found else {
            stoat.set_status("no surround pair around one of the cursors");
            return None;
        };
        if claimed.contains(&found.0) || claimed.contains(&found.1) {
            stoat.set_status("two cursors share a surround pair");
            return None;
        }
        claimed.extend([found.0, found.1]);
        pairs.push(found);
    }

    pairs.sort_unstable();
    Some(pairs)
}

/// The nearest enclosing `(open, close)` pair around `cursor` in the
/// buffer's live rope, resolved against the deepest syntax layer
/// covering the cursor so brackets inside string / comment nodes are
/// skipped. `None` when no enclosing pair exists. Shared by the
/// surround delete/replace collection and the `m i`/`m a` pair-char
/// textobjects.
///
/// `skip` reaches past that many enclosing pairs, so `1` gives the pair
/// around the nearest one.
pub(crate) fn surround_pair_at(
    ws: &crate::workspace::Workspace,
    buffer_id: crate::buffer::BufferId,
    cursor: usize,
    open: char,
    close: char,
    skip: usize,
) -> Option<(usize, usize)> {
    let buffer = ws.buffers.get(buffer_id)?;
    let rope = buffer.read().expect("poisoned").rope().clone();
    let snapshot = ws.buffers.syntax_map(buffer_id).map(|m| m.snapshot());
    let tree = deepest_tree_at(snapshot, cursor);
    find_surround_pair(&rope, cursor, open, close, &PairScan::plaintext(tree), skip)
}

/// The tree of the deepest syntax layer whose byte span covers
/// `offset`, or `None` when there is no syntax map or no covering
/// layer. The pair search skips brackets inside string / comment nodes
/// of this tree.
pub fn deepest_tree_at(
    snapshot: Option<&stoat_language::SyntaxSnapshot>,
    offset: usize,
) -> Option<&stoat_language::Tree> {
    deepest_layer_at(snapshot, offset).map(|layer| &layer.tree)
}

/// The deepest syntax layer whose byte span covers `offset`.
///
/// A layer injected into another parses a region with its own grammar, so a
/// caller reading anything the grammar decides has to read it from the layer
/// the offset falls in rather than from the file's own. The tree is one such
/// thing and the language's queries are another, which is why this answers the
/// whole layer where [`deepest_tree_at`] answers only the tree.
pub(crate) fn deepest_layer_at(
    snapshot: Option<&stoat_language::SyntaxSnapshot>,
    offset: usize,
) -> Option<&stoat_language::SyntaxLayer> {
    snapshot?
        .iter_layers()
        .fold(None::<&stoat_language::SyntaxLayer>, |acc, layer| {
            let lstart = layer.start_offset as usize;
            let lend = layer.end_offset as usize;
            if lstart <= offset && lend >= offset {
                match acc {
                    Some(prev) if prev.depth >= layer.depth => acc,
                    _ => Some(layer),
                }
            } else {
                acc
            }
        })
}

/// The language whose comment tokens govern `offset`.
///
/// A fenced block parses under its own grammar, so the tokens that belong on
/// its rows are that grammar's, not the file's. This answers the innermost
/// covering layer that declares line tokens, and where none does, the innermost
/// that declares a block pair. A markup language declaring neither answers
/// `None`, which leaves the caller to fall back to the document's own language.
///
/// Line tokens win over block tokens across layers, not only within one: a rust
/// fence inside a markdown file comments with `//` even though markdown carries
/// a block pair of its own.
pub(crate) fn comment_language_at(
    snapshot: Option<&stoat_language::SyntaxSnapshot>,
    offset: usize,
) -> Option<Arc<Language>> {
    let mut line_layer: Option<&Arc<Language>> = None;
    let mut block_layer: Option<&Arc<Language>> = None;

    // Shallowest to deepest, so the last covering layer of each kind is the
    // innermost one.
    for layer in snapshot?.iter_layers() {
        let lstart = layer.start_offset as usize;
        let lend = layer.end_offset as usize;
        if lstart > offset || lend < offset {
            continue;
        }

        if !layer.language.line_comments.is_empty() {
            line_layer = Some(&layer.language);
        }
        if layer.language.block_comments.is_some() {
            block_layer = Some(&layer.language);
        }
    }

    line_layer.or(block_layer).cloned()
}

/// Every pair type the closest-pair textobject considers.
///
/// The brackets come from [`BRACKET_PAIRS`], which a bracket match walks too, so
/// the two stay one list. Four more pairs sit on top of them. Three are the
/// quotes, whose two ends are the same character. The fourth is the bars a rust
/// closure takes its parameters between.
///
/// Their delimiter characters are disjoint, so a character is a delimiter for
/// at most one entry here. That is what lets one walk serve all of them.
///
/// The bars are a known wrong answer waiting to happen. Nothing here tells a
/// closure's bars from a bitwise or, so `a | b | c` reads as a pair around `b`.
/// The syntax tree does know the difference, and consulting it is what the
/// entry needs to be right.
pub const SURROUND_PAIRS: [(char, char); BRACKET_PAIRS.len() + 4] = {
    let mut pairs = [(' ', ' '); BRACKET_PAIRS.len() + 4];
    let mut i = 0;
    while i < BRACKET_PAIRS.len() {
        pairs[i] = BRACKET_PAIRS[i];
        i += 1;
    }
    pairs[i] = ('"', '"');
    pairs[i + 1] = ('\'', '\'');
    pairs[i + 2] = ('`', '`');
    pairs[i + 3] = ('|', '|');
    pairs
};

/// The innermost enclosing pair of any surround type around `cursor`,
/// as `(open, close, open_off, close_off)`. Runs [`find_surround_pair`]
/// for each bracket and quote pair and keeps the one with the greatest
/// `open_off` (deepest enclosing). `None` when no pair type encloses
/// the cursor. Drives the `m i m` / `m a m` closest-pair textobject.
///
/// `skip` reaches past that many enclosing pairs, and it counts them
/// across types. A cursor in `([here])` resolves to the parens with `1`.
///
/// `span` is what the selection covers now. The answer has to cover it and be
/// more than it, so a selection already running from an opener through its
/// closer reaches the pair outside instead of naming its own again. That is
/// what makes a second `m a m` grow. A selection between the delimiters is not
/// the pair itself, so a second `m i m` keeps it.
pub fn closest_surround_pair(
    rope: &Rope,
    cursor: usize,
    scan: &PairScan<'_>,
    skip: usize,
    span: Range<usize>,
) -> Option<(char, char, usize, usize)> {
    let at_cursor = rope.chars_at(cursor).next();

    // A quote under the cursor cannot say which of its sides opens, so its type
    // is answered by the syntax tree rather than by walking. Deciding that here
    // keeps those types out of both walks entirely.
    let mut string_pair: [Option<(usize, usize)>; SURROUND_PAIRS.len()] = Default::default();
    let mut settled = [false; SURROUND_PAIRS.len()];
    for (i, (open, close)) in SURROUND_PAIRS.into_iter().enumerate() {
        if open == close && at_cursor == Some(open) {
            settled[i] = true;
            string_pair[i] = enclosing_delimited_pair(rope, scan.tree, cursor, open);
        }
    }

    // A pair with n others inside it has at most n of its own type inside it,
    // so the nth pair overall is within the first n of the type it belongs to.
    // Running every type that far out therefore collects every candidate in
    // contention, and ordering them by opener says which one wins.
    //
    // One level further than that, because the span filter below drops the pair
    // the selection already holds and there is only ever one of those. The extra
    // level only adds candidates that sort after the ones already collected, so
    // it changes nothing where the filter drops none.
    let mut candidates: Vec<(char, char, usize, usize)> = Vec::with_capacity(SURROUND_PAIRS.len());
    for reach in 0..=skip + 1 {
        let opens = scan_left_for_opens(rope, cursor, at_cursor, &settled, scan, reach);
        let closes = scan_right_for_closes(rope, cursor, at_cursor, &settled, scan, reach);
        for (i, (open, close)) in SURROUND_PAIRS.into_iter().enumerate() {
            // A string node has no second occurrence of its type outside it, so
            // it stands only as the innermost candidate.
            let resolved = match settled[i] {
                true if reach == 0 => string_pair[i],
                true => None,
                false => opens[i].zip(closes[i]),
            };
            if let Some((open_off, close_off)) = resolved {
                candidates.push((open, close, open_off, close_off));
            }
        }
    }

    candidates.sort_unstable_by_key(|&(_, _, open_off, _)| Reverse(open_off));
    candidates
        .into_iter()
        .filter(|&(_, close, open_off, close_off)| {
            let around_end = close_off + close.len_utf8();
            let covers = open_off <= span.start && span.end <= around_end;
            let already = open_off == span.start && span.end == around_end;
            covers && !already
        })
        .nth(skip)
}

/// Which pair type `c` is a delimiter of, if any.
fn pair_index(c: char) -> Option<usize> {
    SURROUND_PAIRS
        .iter()
        .position(|&(open, close)| c == open || c == close)
}

/// The nearest enclosing open left of `cursor`, per pair type, in one walk.
///
/// Each asymmetric type carries the depth counter its own walk carried, and
/// each symmetric type takes the first occurrence it meets. A type that has its
/// answer drops out, so the walk only continues for those still looking.
///
/// Every type applies `skip` to itself alone. It passes over that many of its
/// own opens before it takes an answer.
fn scan_left_for_opens(
    rope: &Rope,
    cursor: usize,
    at_cursor: Option<char>,
    settled: &[bool; SURROUND_PAIRS.len()],
    scan: &PairScan<'_>,
    skip: usize,
) -> [Option<usize>; SURROUND_PAIRS.len()] {
    let mut found: [Option<usize>; SURROUND_PAIRS.len()] = Default::default();
    let mut step_over = [0usize; SURROUND_PAIRS.len()];
    let mut remaining = [skip; SURROUND_PAIRS.len()];
    let mut done = *settled;

    // An open under the cursor is that type's open, without walking anywhere.
    for (i, (open, close)) in SURROUND_PAIRS.into_iter().enumerate() {
        if !done[i] && open != close && at_cursor == Some(open) && !scan.skips(cursor) {
            take_or_skip(cursor, i, &mut found, &mut done, &mut remaining);
        }
    }

    let mut pos = cursor;
    for c in rope.reversed_chars_at(cursor).take(scan.reach) {
        let Some(next) = pos.checked_sub(c.len_utf8()) else {
            break;
        };
        pos = next;

        let Some(i) = pair_index(c) else { continue };
        if done[i] || scan.skips(pos) {
            continue;
        }

        let (open, close) = SURROUND_PAIRS[i];
        if open == close || c == open && step_over[i] == 0 {
            take_or_skip(pos, i, &mut found, &mut done, &mut remaining);
        } else if c == close {
            step_over[i] += 1;
        } else {
            step_over[i] -= 1;
        }
    }
    found
}

/// Answer pair type `i` with the delimiter at `pos`, or spend one of the
/// type's remaining skips on it.
fn take_or_skip(
    pos: usize,
    i: usize,
    found: &mut [Option<usize>; SURROUND_PAIRS.len()],
    done: &mut [bool; SURROUND_PAIRS.len()],
    remaining: &mut [usize; SURROUND_PAIRS.len()],
) {
    if remaining[i] == 0 {
        found[i] = Some(pos);
        done[i] = true;
    } else {
        remaining[i] -= 1;
    }
}

/// The matching close right of `cursor`, per pair type, in one walk.
///
/// The mirror of [`scan_left_for_opens`], with one inherited quirk. The
/// character under the cursor counts as a close but not as an open, which is
/// what the per-type walk did by testing it before its loop began.
///
/// The cap is one budget shared by every type, where each type used to have its
/// own of the same size. Those budgets began a character apart for the two
/// families, so a symmetric type now reaches one character further than it did,
/// ten thousand characters out.
fn scan_right_for_closes(
    rope: &Rope,
    cursor: usize,
    at_cursor: Option<char>,
    settled: &[bool; SURROUND_PAIRS.len()],
    scan: &PairScan<'_>,
    skip: usize,
) -> [Option<usize>; SURROUND_PAIRS.len()] {
    let mut found: [Option<usize>; SURROUND_PAIRS.len()] = Default::default();
    let mut step_over = [0usize; SURROUND_PAIRS.len()];
    let mut remaining = [skip; SURROUND_PAIRS.len()];
    let mut done = *settled;

    for (i, (open, close)) in SURROUND_PAIRS.into_iter().enumerate() {
        if !done[i] && open != close && at_cursor == Some(close) && !scan.skips(cursor) {
            take_or_skip(cursor, i, &mut found, &mut done, &mut remaining);
        }
    }

    let mut pos = cursor + at_cursor.map_or(0, char::len_utf8);
    for c in rope.chars_at(pos).take(scan.reach) {
        if let Some(i) = pair_index(c)
            && !done[i]
            && !scan.skips(pos)
        {
            let (open, close) = SURROUND_PAIRS[i];
            if open == close || c == close && step_over[i] == 0 {
                take_or_skip(pos, i, &mut found, &mut done, &mut remaining);
            } else if c == open {
                step_over[i] += 1;
            } else {
                step_over[i] -= 1;
            }
        }
        pos += c.len_utf8();
    }
    found
}

fn focused_buffer_id(stoat: &Stoat) -> Option<crate::buffer::BufferId> {
    pane_editor_ids(stoat.active_workspace()).map(|(_, buffer_id)| buffer_id)
}

/// The nearest enclosing `(open, close)` pair around `cursor`, as the byte
/// offset of each delimiter, or `None` when none encloses it.
///
/// Asymmetric pairs use depth tracking so nested pairs do not confuse the
/// search. Symmetric pairs (`open == close`) take the nearest occurrence in
/// each direction. A cursor sitting exactly on a symmetric char has no answer
/// in the text, since neither side says which one opens, so it is read off the
/// string node the tree puts there and gives up when there is none.
///
/// `scan` decides how far the walk reaches and which delimiters it steps over.
/// The chords that name a pair type hand it
/// [`PairScan::plaintext`](crate::action_handlers::movement::PairScan::plaintext),
/// which is what makes `m d (` reach a paren inside a string literal, and what
/// Helix's own `find_nth_open_pair` does.
///
/// `skip` reaches past that many enclosing pairs, so `1` gives the
/// pair around the nearest one. A quote resolved from a string node
/// has nothing outside it of its own type, so any `skip` above zero
/// finds nothing there.
///
/// A cursor with no character boundary after it finds nothing, whatever
/// encloses it. That refuses a real pair whose closer is the buffer's last
/// character, and it is what Helix refuses too.
pub fn find_surround_pair(
    rope: &Rope,
    cursor: usize,
    open: char,
    close: char,
    scan: &PairScan<'_>,
    skip: usize,
) -> Option<(usize, usize)> {
    // A selection reaching the end of the text is refused before anything is
    // looked for, so a pair closing the buffer's last character is out of reach.
    // The cursor stands in for the selection's end, which is one boundary past
    // it for a cursor and for a forward selection alike.
    let after_cursor = cursor + rope.chars_at(cursor).next().map_or(0, char::len_utf8);
    if after_cursor >= rope.len() {
        return None;
    }

    if open == close {
        if rope.chars_at(cursor).next() == Some(open) {
            if skip > 0 {
                return None;
            }
            return enclosing_delimited_pair(rope, scan.tree, cursor, open);
        }
        let open_pos = walk_left_for_symmetric(rope, cursor, open, scan, skip)?;
        let close_pos = walk_right_for_symmetric(rope, cursor, open, scan, skip)?;
        Some((open_pos, close_pos))
    } else {
        let open_pos = walk_left_for_open(rope, cursor, open, close, scan, skip)?;
        let close_pos = walk_right_for_close(rope, cursor, open, close, scan, skip)?;
        Some((open_pos, close_pos))
    }
}

/// Offsets of the two `open` delimiters around `cursor`, or `None` where the
/// buffer has no tree and where no node around the cursor carries that pair.
///
/// A character that both opens and closes leaves a cursor on it with no side
/// to search from, so the tree answers instead. Any node the character closes
/// is a node it delimits, whatever the grammar calls it: a string, a char
/// literal, a prefixed literal whose own first byte is the prefix, or a markup
/// attribute's quoted value.
///
/// Answers the deepest such node, so a literal nested in another resolves to
/// its own delimiters.
fn enclosing_delimited_pair(
    rope: &Rope,
    tree: Option<&stoat_language::Tree>,
    cursor: usize,
    open: char,
) -> Option<(usize, usize)> {
    let mut node = tree?
        .root_node()
        .descendant_for_byte_range(cursor, cursor)?;
    loop {
        if let Some(pair) = delimiter_pair(rope, node.byte_range(), open) {
            return Some(pair);
        }
        node = node.parent()?;
    }
}

/// Offsets of the `open` closing `range` and of the first one inside it, where
/// `range` carries both.
///
/// A node ending in the delimiter is a node the delimiter closes, and the pair
/// opens at the first one inside it. That admits a prefix, so `r"..."` and
/// `b"..."` resolve to their quotes rather than to the letter they start with.
///
/// The end test is what keeps the climb honest. A node merely containing two of
/// the character, which most of the file does, closes with something else.
fn delimiter_pair(rope: &Rope, range: Range<usize>, open: char) -> Option<(usize, usize)> {
    if rope.reversed_chars_at(range.end).next() != Some(open) {
        return None;
    }
    let last = range.end.checked_sub(open.len_utf8())?;

    // The caller reaches here only with the cursor on one of the pair, so the
    // scan meets an `open` at or before it and needs no bound of its own.
    let mut pos = range.start;
    for ch in rope.chars_at(range.start) {
        if pos >= last {
            return None;
        }
        if ch == open {
            return Some((pos, last));
        }
        pos += ch.len_utf8();
    }
    None
}

fn walk_right_for_close(
    rope: &Rope,
    cursor: usize,
    open: char,
    close: char,
    scan: &PairScan<'_>,
    mut skip: usize,
) -> Option<usize> {
    let mut chars = rope.chars_at(cursor);
    let mut pos = cursor;
    let first = chars.next()?;
    if first == close && !scan.skips(pos) {
        if skip == 0 {
            return Some(pos);
        }
        skip -= 1;
    }
    pos += first.len_utf8();
    let mut step_over: usize = 0;
    // The tree is asked only where the answer is used. It is a descent from the
    // root plus an ancestor walk, and every character that is not a delimiter
    // discarded it.
    for c in chars.take(scan.reach) {
        if c == open && !scan.skips(pos) {
            step_over += 1;
        } else if c == close && !scan.skips(pos) {
            if step_over > 0 {
                step_over -= 1;
            } else if skip == 0 {
                return Some(pos);
            } else {
                skip -= 1;
            }
        }
        pos += c.len_utf8();
    }
    None
}

fn walk_left_for_open(
    rope: &Rope,
    cursor: usize,
    open: char,
    close: char,
    scan: &PairScan<'_>,
    mut skip: usize,
) -> Option<usize> {
    if rope.chars_at(cursor).next() == Some(open) && !scan.skips(cursor) {
        if skip == 0 {
            return Some(cursor);
        }
        skip -= 1;
    }
    let mut pos = cursor;
    let mut step_over: usize = 0;
    for c in rope.reversed_chars_at(cursor).take(scan.reach) {
        pos = pos.checked_sub(c.len_utf8())?;
        if c == close && !scan.skips(pos) {
            step_over += 1;
        } else if c == open && !scan.skips(pos) {
            if step_over > 0 {
                step_over -= 1;
            } else if skip == 0 {
                return Some(pos);
            } else {
                skip -= 1;
            }
        }
    }
    None
}

fn walk_right_for_symmetric(
    rope: &Rope,
    cursor: usize,
    ch: char,
    scan: &PairScan<'_>,
    mut skip: usize,
) -> Option<usize> {
    let mut pos = cursor;
    for c in rope.chars_at(cursor).take(scan.reach) {
        if c == ch && !scan.skips(pos) {
            if skip == 0 {
                return Some(pos);
            }
            skip -= 1;
        }
        pos += c.len_utf8();
    }
    None
}

fn walk_left_for_symmetric(
    rope: &Rope,
    cursor: usize,
    ch: char,
    scan: &PairScan<'_>,
    mut skip: usize,
) -> Option<usize> {
    let mut pos = cursor;
    for c in rope.reversed_chars_at(cursor).take(scan.reach) {
        pos = pos.checked_sub(c.len_utf8())?;
        if c == ch && !scan.skips(pos) {
            if skip == 0 {
                return Some(pos);
            }
            skip -= 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action_handlers::movement::MAX_PAIR_SCAN;

    /// `(` then `filler` then `)`, with the cursor just inside each delimiter,
    /// so each walk has the whole filler to cross before reaching its partner.
    fn spaced_pair(filler: usize) -> (Rope, usize) {
        let text = format!("({})", "x".repeat(filler));
        let len = text.len();
        (Rope::from(text.as_str()), len)
    }

    #[test]
    fn a_pair_further_apart_than_the_cap_is_not_found() {
        let (rope, len) = spaced_pair(MAX_PAIR_SCAN + 100);

        assert_eq!(
            walk_right_for_close(&rope, 1, '(', ')', &PairScan::around(None, 0), 0),
            None,
            "the close is past where the walk gives up"
        );
        assert_eq!(
            walk_left_for_open(&rope, len - 1, '(', ')', &PairScan::around(None, 0), 0),
            None,
            "and so is the open, walking the other way"
        );
    }

    /// The cap belongs to the windowed scan, whose zones are only collected for
    /// the window it stops inside. A plaintext walk has no window to stay in.
    #[test]
    fn a_pair_further_apart_than_the_cap_is_found_by_a_plaintext_walk() {
        let (rope, len) = spaced_pair(MAX_PAIR_SCAN + 100);

        assert_eq!(
            walk_right_for_close(&rope, 1, '(', ')', &PairScan::plaintext(None), 0),
            Some(len - 1),
        );
        assert_eq!(
            walk_left_for_open(&rope, len - 1, '(', ')', &PairScan::plaintext(None), 0),
            Some(0),
        );
    }

    #[test]
    fn a_pair_within_the_cap_is_still_found() {
        let filler = MAX_PAIR_SCAN - 100;
        let (rope, len) = spaced_pair(filler);

        assert_eq!(
            walk_right_for_close(&rope, 1, '(', ')', &PairScan::around(None, 0), 0),
            Some(1 + filler),
            "a close inside the cap is where it always was"
        );
        assert_eq!(
            walk_left_for_open(&rope, len - 1, '(', ')', &PairScan::around(None, 0), 0),
            Some(0),
            "and so is the open"
        );
    }

    #[test]
    fn pair_for_brackets() {
        assert_eq!(surround_pair_for('('), ('(', ')'));
        assert_eq!(surround_pair_for(')'), ('(', ')'));
        assert_eq!(surround_pair_for('['), ('[', ']'));
        assert_eq!(surround_pair_for(']'), ('[', ']'));
        assert_eq!(surround_pair_for('{'), ('{', '}'));
        assert_eq!(surround_pair_for('}'), ('{', '}'));
        assert_eq!(surround_pair_for('<'), ('<', '>'));
        assert_eq!(surround_pair_for('>'), ('<', '>'));
    }

    #[test]
    fn pair_for_quotes_doubles_char() {
        assert_eq!(surround_pair_for('"'), ('"', '"'));
        assert_eq!(surround_pair_for('\''), ('\'', '\''));
        assert_eq!(surround_pair_for('`'), ('`', '`'));
    }

    #[test]
    fn pair_for_arbitrary_char_doubles() {
        assert_eq!(surround_pair_for('*'), ('*', '*'));
        assert_eq!(surround_pair_for('|'), ('|', '|'));
    }

    fn rope(s: &str) -> Rope {
        let mut r = Rope::new();
        r.push(s);
        r
    }

    #[test]
    fn find_pair_paren_cursor_inside() {
        let r = rope("(abc)");
        assert_eq!(
            find_surround_pair(&r, 2, '(', ')', &PairScan::around(None, 0), 0),
            Some((0, 4))
        );
    }

    #[test]
    fn find_pair_paren_cursor_on_open() {
        let r = rope("(abc)");
        assert_eq!(
            find_surround_pair(&r, 0, '(', ')', &PairScan::around(None, 0), 0),
            Some((0, 4))
        );
    }

    #[test]
    fn find_pair_paren_cursor_on_close() {
        // Trailing text so the close is not the last character, which the
        // buffer-end guard refuses on its own.
        let r = rope("(abc);");
        assert_eq!(
            find_surround_pair(&r, 4, '(', ')', &PairScan::around(None, 0), 0),
            Some((0, 4))
        );
    }

    /// A pair closing the buffer's last character is out of reach, which costs
    /// a real object to keep the behavior Helix has.
    #[test]
    fn a_cursor_with_nothing_after_it_finds_no_pair() {
        let r = rope("(abc)");
        assert_eq!(
            find_surround_pair(&r, 4, '(', ')', &PairScan::around(None, 0), 0),
            None,
            "the cursor sits on the last character"
        );
        assert_eq!(
            find_surround_pair(&r, 2, '(', ')', &PairScan::around(None, 0), 0),
            Some((0, 4)),
            "a cursor with a character after it still resolves the same pair"
        );
    }

    #[test]
    fn find_pair_paren_no_match_returns_none() {
        let r = rope("abc");
        assert_eq!(
            find_surround_pair(&r, 1, '(', ')', &PairScan::around(None, 0), 0),
            None
        );
    }

    #[test]
    fn find_pair_nested_paren_finds_innermost() {
        let r = rope("((abc))");
        assert_eq!(
            find_surround_pair(&r, 3, '(', ')', &PairScan::around(None, 0), 0),
            Some((1, 5))
        );
    }

    #[test]
    fn find_pair_unbalanced_paren_returns_none() {
        let r = rope("(abc");
        assert_eq!(
            find_surround_pair(&r, 1, '(', ')', &PairScan::around(None, 0), 0),
            None
        );
    }

    #[test]
    fn find_pair_quote_cursor_inside() {
        let r = rope("\"abc\"");
        assert_eq!(
            find_surround_pair(&r, 2, '"', '"', &PairScan::around(None, 2), 0),
            Some((0, 4))
        );
    }

    #[test]
    fn find_pair_quote_cursor_on_quote_is_ambiguous() {
        let r = rope("\"abc\"");
        assert_eq!(
            find_surround_pair(&r, 0, '"', '"', &PairScan::around(None, 0), 0),
            None
        );
        assert_eq!(
            find_surround_pair(&r, 4, '"', '"', &PairScan::around(None, 4), 0),
            None
        );
    }

    #[test]
    fn find_pair_quote_no_match_returns_none() {
        let r = rope("abc");
        assert_eq!(
            find_surround_pair(&r, 1, '"', '"', &PairScan::around(None, 1), 0),
            None
        );
    }

    #[test]
    fn closest_pair_resolves_closure_bars() {
        let r = rope("|x|");
        assert_eq!(
            closest_surround_pair(&r, 1, &PairScan::around(None, 1), 0, 1..2),
            Some(('|', '|', 0, 2)),
        );
    }

    #[test]
    fn surround_pair_on_quote_no_tree_returns_none() {
        let r = rope("\"abc\"");
        assert_eq!(
            find_surround_pair(&r, 0, '"', '"', &PairScan::around(None, 0), 0),
            None
        );
        assert_eq!(
            find_surround_pair(&r, 4, '"', '"', &PairScan::around(None, 4), 0),
            None
        );
    }
}
