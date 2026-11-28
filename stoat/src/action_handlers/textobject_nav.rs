//! Helix-parity goto-next/prev navigation for tree-sitter textobjects.
//!
//! Bound to `] f` / `[ f` (function) and `] t` / `[ t` (class) in the
//! `bracket_next` / `bracket_prev` modes. Each selection reads the active
//! buffer's textobjects query from its own cursor, filters the matches by
//! direction, and takes the whole object it lands on rather than the keyword
//! that opens it.
//!
//! Selection (`m a` / `m i`) lives in the sibling
//! [`crate::action_handlers::textobject`] module; this file is the
//! directional cousin (jump rather than expand-around).

use crate::{
    action_handlers::{movement, pane_editor_ids},
    app::{Stoat, UpdateEffect},
    buffer::BufferId,
    workspace::Workspace,
};
use std::{cmp::Reverse, collections::HashMap, ops::Range, ptr};
use stoat_language::{ObjectWindow, SyntaxLayer, Tree};
use stoat_text::{Bias, Rope, Selection, SelectionGoal};

/// Object kinds the unimpaired menu steps between.
///
/// Each names a capture prefix in a language's textobjects query. A language
/// whose query lacks one answers no matches, so its motion is a no-op there
/// rather than an error.
#[derive(Debug, Clone, Copy)]
pub(crate) enum NavKind {
    Function,
    Class,
    Parameter,
    Comment,
    Test,
    Entry,
    XmlElement,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum NavDirection {
    Next,
    Prev,
}

impl NavKind {
    fn capture_name(self) -> &'static str {
        match self {
            NavKind::Function => "function.around",
            NavKind::Class => "class.around",
            NavKind::Parameter => "parameter.around",
            NavKind::Comment => "comment.around",
            NavKind::Test => "test.around",
            NavKind::Entry => "entry.around",
            NavKind::XmlElement => "xml-element.around",
        }
    }
}

pub(crate) fn goto_textobject(
    stoat: &mut Stoat,
    kind: NavKind,
    direction: NavDirection,
) -> UpdateEffect {
    let count = stoat.take_pending_count().unwrap_or(1).max(1);
    goto_textobject_impl(stoat, kind, direction, count)
}

/// [`goto_textobject`] with its count supplied rather than read from the
/// pending keypress, so a replay repeats the count the motion was made with.
pub(crate) fn goto_textobject_impl(
    stoat: &mut Stoat,
    kind: NavKind,
    direction: NavDirection,
    count: u32,
) -> UpdateEffect {
    stoat.last_motion = Some(crate::action_handlers::LastMotion::TsObject {
        kind,
        dir: direction,
        count,
    });
    let extend = stoat.in_select_mode();
    let ws = stoat.active_workspace_mut();
    let Some((editor_id, buffer_id)) = pane_editor_ids(ws) else {
        return UpdateEffect::None;
    };

    if ws.buffers.syntax_map(buffer_id).is_none() {
        stoat.set_status("Syntax-tree is not available in current buffer");
        return UpdateEffect::Redraw;
    }
    let cursors: Vec<(usize, usize)> = {
        let editor = ws.editors.get_mut(editor_id).expect("editor");
        let snapshot = editor.display_map.snapshot();
        let buffer_snapshot = snapshot.buffer_snapshot();
        let rope = buffer_snapshot.rope();
        editor
            .selections
            .all_anchors()
            .iter()
            .map(|sel| {
                let tail = buffer_snapshot.resolve_anchor(&sel.tail());
                let head = buffer_snapshot.resolve_anchor(&sel.head());
                (sel.id, stoat_text::cursor_offset(rope, tail, head))
            })
            .collect()
    };

    // Every selection reads from its own cursor, so a multi-cursor set walks to
    // one object each rather than sharing whichever cursor happened to be
    // newest.
    let landings = object_ranges(ws, buffer_id, cursors, kind, direction, count);

    // The origin goes on the jumplist before the motion lands, so the jump back
    // returns to the reading position rather than to the object. It goes on
    // even when no object lies ahead, as Helix's motion pushes on every press
    // in a buffer with a syntax tree.
    crate::action_handlers::jump::push_jump(stoat);

    if landings.is_empty() {
        return UpdateEffect::None;
    }

    let editor = crate::action_handlers::focused_editor_mut(stoat).expect("editor still exists");
    let snapshot = editor.display_map.snapshot();
    let buffer_snapshot = snapshot.buffer_snapshot();
    editor
        .selections
        .transform_resolved(buffer_snapshot, |sel, _head_offset, tail_offset| {
            let Some(target) = landings.get(&sel.id) else {
                return sel.clone();
            };

            let (start, end, reversed) = if extend {
                movement::extend_span(buffer_snapshot.rope(), tail_offset, target)
            } else {
                // The walk sets the direction, so a forward step leaves its
                // cursor at the object's end and a backward step at its start.
                // A repeat then carries on the way it went.
                (
                    target.start,
                    target.end,
                    matches!(direction, NavDirection::Prev),
                )
            };

            Selection {
                id: sel.id,
                start: buffer_snapshot.anchor_at(start, Bias::Right),
                end: buffer_snapshot.anchor_at(end, Bias::Left),
                reversed,
                goal: SelectionGoal::None,
            }
        });
    UpdateEffect::Redraw
}

/// Every object of one capture in one layer, ordered for a backward step.
///
/// A backward step needs the object that ends nearest before its cursor. The
/// query walks the tree from the start of the file, so that object lies at the
/// far end of the walk, and every object before it costs the walk too. The
/// index runs the query over the whole layer once per press, and every cursor
/// and count step of the press reads from it.
///
/// See also:
/// - [`ObjectWindow`] for the forward step, which walks only the stretch its cursors cover.
struct ObjectIndex {
    /// Sorted by `(end, Reverse(start))`, because a backward step reads the
    /// bound it travels toward. An outer object starts before the one nested
    /// in it and ends after, so reading the greatest start reaches the inner
    /// object and steps over the very one containing it.
    by_end: Vec<Range<usize>>,
}

impl ObjectIndex {
    /// Run `capture_name`'s patterns over the whole of `layer` and order the
    /// result by end.
    fn build(layer: &SyntaxLayer, rope: &Rope, capture_name: &str) -> ObjectIndex {
        let Some(query) = layer.language.textobject_query_for(capture_name) else {
            return ObjectIndex { by_end: Vec::new() };
        };

        let mut by_end = stoat_language::collect_capture_ranges(
            query,
            layer.tree.root_node(),
            rope,
            capture_name,
            0..rope.len(),
        );
        by_end.sort_unstable_by_key(|r| (r.end, Reverse(r.start)));

        ObjectIndex { by_end }
    }

    /// The nearest object ending before `at`, or `None` before the first one.
    fn prev_before(&self, at: usize) -> Option<&Range<usize>> {
        let past = self.by_end.partition_point(|r| r.end < at);
        // The partition point names the first entry at or after `at`, so the
        // one before it is the last that ends strictly earlier. Sorting by
        // `(end, Reverse(start))` puts the longer of two objects sharing an end
        // first, so a tie is read off the front of the run rather than its
        // back.
        let run_end = self.by_end[..past].last()?.end;
        self.by_end[..past]
            .iter()
            .rev()
            .take_while(|r| r.end == run_end)
            .last()
    }
}

/// The cursors of one count step that stand in one layer, as
/// `(selection id, position)` pairs.
struct LayerCursors<'s> {
    layer: &'s SyntaxLayer,
    cursors: Vec<(usize, usize)>,
}

/// Byte range of the object `count` steps away from each cursor, keyed by
/// selection id. A cursor whose walk runs out of objects before its first step
/// has no entry.
///
/// Every step answers the cursors of one layer together. A forward step reads
/// the layer's [`ObjectWindow`], which walks the stretch those cursors cover
/// once, and a backward step reads the layer's [`ObjectIndex`]. Two cursors in
/// different layers read different objects, so each layer keeps its own, keyed
/// on the layer's tree.
///
/// The backward walk compares each object's end against the cursor rather than
/// its start, which is what steps past the object the cursor is already inside
/// instead of landing on that one again.
fn object_ranges(
    ws: &Workspace,
    buffer_id: BufferId,
    cursors: Vec<(usize, usize)>,
    kind: NavKind,
    direction: NavDirection,
    count: u32,
) -> HashMap<usize, Range<usize>> {
    let mut landings = HashMap::new();
    let Some(buffer) = ws.buffers.get(buffer_id) else {
        return landings;
    };
    let Ok(guard) = buffer.read() else {
        return landings;
    };
    let rope = guard.rope();
    let len = rope.len();
    let Some(syntax_map) = ws.buffers.syntax_map(buffer_id) else {
        return landings;
    };
    let snapshot = syntax_map.snapshot();
    let capture_name = kind.capture_name();

    let mut windows: Vec<(*const Tree, Option<ObjectWindow<'_>>)> = Vec::new();
    let mut indexes: Vec<(*const Tree, ObjectIndex)> = Vec::new();
    let mut stepping = cursors;
    for step in 0..count {
        if stepping.is_empty() {
            break;
        }

        // Resolved per step, because a step that crosses into an injected
        // region meets the objects that region's own grammar decides.
        let mut layers: Vec<LayerCursors<'_>> = Vec::new();
        for (id, at) in stepping.drain(..) {
            let Some(layer) = super::surround::deepest_layer_at(Some(snapshot), at) else {
                continue;
            };
            match layers.iter_mut().find(|group| ptr::eq(group.layer, layer)) {
                Some(group) => group.cursors.push((id, at)),
                None => layers.push(LayerCursors {
                    layer,
                    cursors: vec![(id, at)],
                }),
            }
        }

        for LayerCursors { layer, cursors } in layers {
            let key = &layer.tree as *const Tree;
            let positions: Vec<usize> = cursors.iter().map(|&(_, at)| at).collect();
            let answers = match direction {
                NavDirection::Next => {
                    let window = press_entry(&mut windows, key, || {
                        let query = layer.language.textobject_query_for(capture_name)?;
                        ObjectWindow::new(query, layer.tree.root_node(), rope, capture_name)
                    });
                    match window {
                        Some(window) => window.next_after_each(&positions, (count - step) as usize),
                        None => vec![None; positions.len()],
                    }
                },
                NavDirection::Prev => {
                    let index = press_entry(&mut indexes, key, || {
                        ObjectIndex::build(layer, rope, capture_name)
                    });
                    positions
                        .iter()
                        .map(|&at| index.prev_before(at).cloned())
                        .collect()
                },
            };

            for ((id, _), next) in cursors.into_iter().zip(answers) {
                // A count reaching past the last object walks as far as it goes.
                // Giving up on the step that runs out throws away the ground
                // already covered, where the press asked to go as far as the
                // objects allow.
                let Some(next) = next else { continue };
                // An object reaching the end of the buffer is refused, and the
                // next candidate does not stand in for it, so a file with no
                // trailing newline offers no object for whatever closes it. The
                // refusal comes after the winner is chosen for that reason, which
                // is where the selection side of textobjects puts it too.
                if next.start >= len || next.end >= len {
                    continue;
                }
                // Both directions resume from the last byte of the object just
                // taken. Resuming a forward step at the object's start leaves
                // everything nested inside it still ahead, so the next step
                // descends rather than moving on.
                stepping.push((id, next.end.saturating_sub(1)));
                landings.insert(id, next);
            }
        }
    }
    landings
}

/// The value `entries` keeps for the layer tree `key`, made the first time a
/// press asks for it.
fn press_entry<T>(
    entries: &mut Vec<(*const Tree, T)>,
    key: *const Tree,
    make: impl FnOnce() -> T,
) -> &mut T {
    let idx = match entries.iter().position(|(seen, _)| *seen == key) {
        Some(idx) => idx,
        None => {
            entries.push((key, make()));
            entries.len() - 1
        },
    };
    &mut entries[idx].1
}
