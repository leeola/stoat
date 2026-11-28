use crate::{
    app::{Stoat, UpdateEffect},
    editor_state::EditorId,
    host::ClipboardKind,
    paths,
    register::Register,
};
use std::ops::Range;
use stoat_text::{Bias, LineEnding, Point, SelectionGoal};

/// Copy every non-collapsed selection's content into the
/// caller-selected register (or unnamed when none is set),
/// joined with newlines in start-offset order so a later paste
/// can split back per-line.
///
/// [`write_fragments_to_register`] routes by variant and reports a register
/// that refuses the write. No-op when every selection is collapsed or the
/// focused pane is not an editor.
pub(super) fn yank(stoat: &mut Stoat) -> UpdateEffect {
    let target = stoat.active_register();
    let Some(fragments) = selection_fragments(stoat) else {
        return UpdateEffect::None;
    };
    // A collapsed selection yields an empty fragment rather than no fragment,
    // so a set that is only collapsed arrives here as a vector of empty
    // strings. Copying that would overwrite the register with nothing.
    if fragments.iter().all(|f| f.is_empty()) {
        return UpdateEffect::None;
    }
    let count = fragments.len();
    if write_fragments_to_register(stoat, target, fragments) {
        let plural = if count == 1 { "" } else { "s" };
        stoat.set_status(format!(
            "yanked {count} selection{plural} to register {}",
            target.name()
        ));
    }
    UpdateEffect::Redraw
}

/// Write per-selection `fragments` to `target`, and report when the register
/// refuses them. Returns whether the write landed.
///
/// The clipboard receives the fragments joined with newlines, and the search
/// register takes the first as the pattern the next repeat looks for. The
/// blackhole swallows them, which counts as landing: a reader who names it
/// asked for the text to go nowhere.
///
/// Shared by yank and by delete, which yanks the removed text before deleting
/// it, so a refusal is reported once for either.
pub(crate) fn write_fragments_to_register(
    stoat: &mut Stoat,
    target: Register,
    fragments: Vec<String>,
) -> bool {
    match target {
        Register::Clipboard(kind) => {
            let joined = stoat.registers.shadow_clipboard(kind, fragments);
            crate::host::clipboard_copy(
                stoat.clipboard_host().as_ref(),
                stoat.env_host().as_ref(),
                kind,
                &joined,
            );
        },
        Register::Blackhole => {},
        Register::Unnamed | Register::Named(_) => {
            stoat.registers.write(target, fragments);
        },
        // A search holds one pattern where a yank offers one fragment per
        // selection, so the first is the one that counts.
        Register::Search => {
            let pattern = fragments.into_iter().next().unwrap_or_default();
            super::search::set_pattern(stoat, pattern);
        },
        Register::SelectionIndex => {
            stoat.set_status("register # does not support writing");
            return false;
        },
        Register::SelectionContents => {
            stoat.set_status("register . does not support writing");
            return false;
        },
        Register::DocumentPath => {
            stoat.set_status("register % does not support writing");
            return false;
        },
        Register::Command => {
            stoat.set_status("register : does not support writing");
            return false;
        },
    }
    true
}

pub(super) fn select_register(stoat: &mut Stoat) -> UpdateEffect {
    stoat.pending_register_select = true;
    UpdateEffect::Redraw
}

pub(super) fn insert_register(stoat: &mut Stoat) -> UpdateEffect {
    stoat.pending_insert_register = true;
    UpdateEffect::Redraw
}

/// Apply the consumed-char keypress to the pending
/// [`crate::app::Stoat::pending_register_select`] chord.
///
/// The char names the register through [`register_for_char`], so every
/// printable char reaches one. Escape and the other non-char keys cancel the
/// chord before they get here.
pub fn execute_select_register(stoat: &mut Stoat, ch: char) {
    stoat.selected_register = Some(register_for_char(ch));
}

/// The chars a register chord takes, each with the label its hint row reads.
///
/// The rows follow the arms of [`register_for_char`]. `any` stands for every
/// other char, each of which names a register of its own. The `SelectRegister`
/// chord, the insert-mode `InsertRegister` chord, and the `ReplayMacro` chord
/// share the table. `@`, the register that `Q` records into when no register
/// is selected, falls under the `any` row.
pub const REGISTER_HINTS: &[(&str, &str)] = &[
    ("\"", "unnamed"),
    ("+", "system clipboard"),
    ("*", "primary clipboard"),
    ("/", "search"),
    ("_", "blackhole"),
    ("#", "selection index"),
    (".", "selection contents"),
    ("%", "document path"),
    (":", "command"),
    ("any", "named register"),
];

/// The register a consumed-char keypress names.
///
/// Backs the `SelectRegister` chord and the pending
/// [`crate::app::Stoat::pending_insert_register`] chord.
///
/// `"` names the unnamed register and the special chars
/// (`*`/`+`/`/`/`_`/`#`/`.`) name their own variants. Every other char names an
/// ordinary register of its own, digits and punctuation included, so no
/// keypress silently falls through to the unnamed register.
pub fn register_for_char(ch: char) -> Register {
    match ch {
        '"' => Register::Unnamed,
        '+' => Register::Clipboard(ClipboardKind::System),
        '*' => Register::Clipboard(ClipboardKind::Primary),
        '/' => Register::Search,
        '_' => Register::Blackhole,
        '#' => Register::SelectionIndex,
        '.' => Register::SelectionContents,
        '%' => Register::DocumentPath,
        ':' => Register::Command,
        _ => Register::Named(ch),
    }
}

pub(super) fn paste_after(stoat: &mut Stoat) -> UpdateEffect {
    paste(stoat, PasteSide::After)
}

pub(super) fn paste_before(stoat: &mut Stoat) -> UpdateEffect {
    paste(stoat, PasteSide::Before)
}

/// Replace every non-empty selection with the caller-selected register's
/// content (or the unnamed register when none is set), following Helix's
/// `replace_with_yanked`.
///
/// Fragments distribute across the selections in start-offset order, the last
/// fragment repeating when the selections outnumber them, and the pending
/// count repeats each fragment. Each replaced selection re-covers the text it
/// received. Empty selections are left untouched and consume no fragment.
///
/// No-op when the register is empty or the focused pane is not an editor.
pub(super) fn replace_with_yanked(stoat: &mut Stoat) -> UpdateEffect {
    let count = stoat.take_pending_count().unwrap_or(1).max(1) as usize;
    let source = stoat.active_register();
    replace_selections_with(stoat, source, count)
}

/// Replace every non-empty selection with the system clipboard's content,
/// following Helix's `replace_selections_with_clipboard`.
///
/// The clipboard twin of [`replace_with_yanked`], distributing and repeating
/// the same way. The clipboard holds one value, so every selection receives it.
pub(super) fn replace_with_clipboard(stoat: &mut Stoat) -> UpdateEffect {
    let count = stoat.take_pending_count().unwrap_or(1).max(1) as usize;
    replace_selections_with(stoat, Register::Clipboard(ClipboardKind::System), count)
}

/// Replace every non-empty selection with `register`'s fragments, each repeated
/// `count` times.
fn replace_selections_with(stoat: &mut Stoat, register: Register, count: usize) -> UpdateEffect {
    let Some(fragments) = read_register_fragments(stoat, register) else {
        return UpdateEffect::None;
    };
    if fragments.is_empty() {
        return UpdateEffect::None;
    }

    let Some((editor_id, _)) = stoat.focused_editor_ids() else {
        return UpdateEffect::None;
    };
    let ws = stoat.active_workspace_mut();

    let (buffer_id, entries) = {
        let editor = ws.editors.get_mut(editor_id).expect("editor");
        let buffer_id = editor.buffer_id;
        let snapshot = editor.display_map.snapshot();
        let buf_snap = snapshot.buffer_snapshot();
        let mut entries: Vec<(usize, usize, usize)> = editor
            .selections
            .all_anchors()
            .iter()
            .map(|sel| {
                let s = buf_snap.resolve_anchor(&sel.start);
                let e = buf_snap.resolve_anchor(&sel.end);
                let (lo, hi) = if s <= e { (s, e) } else { (e, s) };
                (sel.id, lo, hi)
            })
            // Dropped before the payloads are cut so a selection covering
            // nothing consumes no fragment, rather than merely being edited
            // with one. Editing it would insert the fragment outright, since
            // there is no text in the range for it to replace.
            .filter(|(_, lo, hi)| lo < hi)
            .collect();
        entries.sort_by_key(|(_, start, _)| *start);
        (buffer_id, entries)
    };

    if entries.is_empty() {
        return UpdateEffect::None;
    }

    let payloads: Vec<String> = (0..entries.len())
        .map(|idx| fragments[idx.min(fragments.len() - 1)].repeat(count))
        .collect();

    {
        let buffer = ws.buffers.get(buffer_id).expect("buffer");
        let mut guard = buffer.write().expect("poisoned");
        let batch: Vec<(Range<usize>, &str)> = entries
            .iter()
            .enumerate()
            .rev()
            .map(|(i, (_, start, end))| (*start..*end, payloads[i].as_str()))
            .collect();
        guard.edit_batch(&batch);
    }

    // Each selection re-covers its replacement. A running length delta shifts
    // later ranges when a fragment differs in length from the text it replaced.
    let mut new_ranges: std::collections::HashMap<usize, (usize, usize)> =
        std::collections::HashMap::new();
    let mut shift = 0isize;
    for (i, (id, start, end)) in entries.iter().enumerate() {
        let new_start = (*start as isize + shift) as usize;
        let new_end = new_start + payloads[i].len();
        new_ranges.insert(*id, (new_start, new_end));
        shift += payloads[i].len() as isize - (*end - *start) as isize;
    }

    let editor = ws.editors.get_mut(editor_id).expect("editor still exists");
    let new_display = editor.display_map.snapshot();
    let new_buf = new_display.buffer_snapshot();
    editor.selections.transform(new_buf, |sel| {
        let mut new = sel.clone();
        if let Some(&(start, end)) = new_ranges.get(&sel.id) {
            new.start = new_buf.anchor_at(start, Bias::Right);
            new.end = new_buf.anchor_at(end, Bias::Right);
            new.goal = SelectionGoal::None;
        }
        new
    });
    UpdateEffect::Redraw
}

/// Write every non-collapsed selection's content (joined by
/// newlines, in start-offset order) to the system clipboard via
/// the active [`crate::host::ClipboardHost`]. No-op when every
/// selection is collapsed.
pub(super) fn yank_to_clipboard(stoat: &mut Stoat) -> UpdateEffect {
    let Some(fragments) = selection_fragments(stoat) else {
        return UpdateEffect::None;
    };
    if fragments.is_empty() {
        return UpdateEffect::None;
    }
    crate::host::clipboard_copy(
        stoat.clipboard_host().as_ref(),
        stoat.env_host().as_ref(),
        ClipboardKind::System,
        &fragments.join("\n"),
    );
    UpdateEffect::None
}

/// Write only the primary selection's content to the system
/// clipboard. No-op when the primary selection is collapsed.
pub(super) fn yank_main_to_clipboard(stoat: &mut Stoat) -> UpdateEffect {
    let Some(content) = primary_selection_text(stoat) else {
        return UpdateEffect::None;
    };
    if content.is_empty() {
        return UpdateEffect::None;
    }
    crate::host::clipboard_copy(
        stoat.clipboard_host().as_ref(),
        stoat.env_host().as_ref(),
        ClipboardKind::System,
        &content,
    );
    UpdateEffect::None
}

pub(super) fn paste_clipboard_after(stoat: &mut Stoat) -> UpdateEffect {
    paste_clipboard(stoat, PasteSide::After)
}

pub(super) fn paste_clipboard_before(stoat: &mut Stoat) -> UpdateEffect {
    paste_clipboard(stoat, PasteSide::Before)
}

fn paste_clipboard(stoat: &mut Stoat, side: PasteSide) -> UpdateEffect {
    let content = match stoat.clipboard_host().get(ClipboardKind::System) {
        Ok(Some(text)) => text,
        Ok(None) => return UpdateEffect::None,
        Err(err) => {
            tracing::warn!(target: "stoat::yank", ?err, "clipboard read failed");
            return UpdateEffect::None;
        },
    };
    // The clipboard is outside the editor and can hold any line ending, while a
    // buffer holds LF whatever its file uses. Normalizing here rather than at
    // each paste site keeps the invariant a property of the read.
    let content = LineEnding::normalize(&content).into_owned();
    paste_text(stoat, &[content], side)
}

/// Extract the focused editor's primary selection content as a
/// `String`. Returns `None` when no editor takes input or the
/// primary selection is collapsed.
fn primary_selection_text(stoat: &mut Stoat) -> Option<String> {
    let (editor_id, _) = stoat.focused_editor_ids()?;
    selection_text(stoat, editor_id)
}

/// The text of the primary selection of `editor`, or `None` for a collapsed
/// selection or an editor that the workspace does not hold.
pub(crate) fn selection_text(stoat: &mut Stoat, editor: EditorId) -> Option<String> {
    let ws = stoat.active_workspace_mut();
    let editor = ws.editors.get_mut(editor)?;
    let snapshot = editor.display_map.snapshot();
    let buf_snap = snapshot.buffer_snapshot();
    let primary = editor.selections.newest_anchor();
    let start = buf_snap.resolve_anchor(&primary.start);
    let end = buf_snap.resolve_anchor(&primary.end);
    let (lo, hi) = if start <= end {
        (start, end)
    } else {
        (end, start)
    };
    if lo == hi {
        return None;
    }
    Some(buf_snap.rope().slice(lo..hi).to_string())
}

#[derive(Clone, Copy)]
enum PasteSide {
    After,
    Before,
}

/// Walk every selection in the focused editor in start-offset order and
/// slice each range out of the rope, one fragment per selection like Helix. A
/// collapsed selection yields an empty fragment. Returns `None` when no
/// editor takes input.
pub(super) fn selection_fragments(stoat: &mut Stoat) -> Option<Vec<String>> {
    let (editor_id, _) = stoat.focused_editor_ids()?;
    let ws = stoat.active_workspace_mut();
    let editor = ws.editors.get_mut(editor_id).expect("editor");
    let snapshot = editor.display_map.snapshot();
    let buf_snap = snapshot.buffer_snapshot();
    let rope = buf_snap.rope();
    let mut ranges: Vec<(usize, usize)> = editor
        .selections
        .all_anchors()
        .iter()
        .map(|sel| {
            let start = buf_snap.resolve_anchor(&sel.start);
            let end = buf_snap.resolve_anchor(&sel.end);
            let (lo, hi) = if start <= end {
                (start, end)
            } else {
                (end, start)
            };
            (lo, hi)
        })
        .collect();
    ranges.sort_unstable();
    let pieces: Vec<String> = ranges
        .into_iter()
        .map(|(lo, hi)| rope.slice(lo..hi).to_string())
        .collect();
    Some(pieces)
}

/// Insert the caller-selected register's content (or the
/// unnamed register when no selection is active) at every
/// selection, either at each selection's `start` (Before) or
/// `end` (After).
fn paste(stoat: &mut Stoat, side: PasteSide) -> UpdateEffect {
    let source = stoat.active_register();
    let Some(fragments) = read_register_fragments(stoat, source) else {
        return UpdateEffect::None;
    };
    paste_text(stoat, &fragments, side)
}

/// Resolve `register` to its per-selection fragments. Named and unnamed
/// registers read from the in-memory store. Clipboard and search each hold a
/// single value, so they resolve to a one-element vec. `SelectionIndex` and
/// `SelectionContents` read the active selection set, one index or one
/// fragment per selection.
///
/// Returns `None` for blackhole, for read-only registers whose backing
/// is empty, and for the selection-derived ones when the focused pane is not
/// an editor.
pub fn read_register_fragments(stoat: &mut Stoat, register: Register) -> Option<Vec<String>> {
    match register {
        Register::Unnamed | Register::Named(_) => {
            stoat.registers.read(register).map(<[String]>::to_vec)
        },
        // Normalized for the same reason as [`paste_clipboard`]: this is the
        // other place clipboard text enters, and it feeds the insert-mode
        // register insert and `replace_with_yanked`. The in-memory registers
        // below hold buffer-sourced text, which is already LF.
        Register::Clipboard(kind) => {
            let text = match stoat.clipboard_host().get(kind) {
                Ok(text) => text?,
                Err(err) => {
                    tracing::warn!(target: "stoat::yank", ?err, "clipboard read failed");
                    return None;
                },
            };
            let normalized = LineEnding::normalize(&text).into_owned();
            let shadowed = stoat
                .registers
                .clipboard_shadow(kind, &normalized)
                .map(<[String]>::to_vec);
            Some(shadowed.unwrap_or_else(|| vec![normalized]))
        },
        Register::Search => stoat
            .active_workspace()
            .last_search
            .as_ref()
            .map(|s| vec![s.query.clone()]),
        Register::Blackhole => None,
        Register::SelectionContents => selection_fragments(stoat),
        Register::SelectionIndex => selection_index_fragments(stoat),
        Register::DocumentPath => Some(vec![focused_document_name(stoat)]),
        Register::Command => {
            let history = stoat.active_workspace().palette_history.entries();
            // The history grows oldest-first where a register reads newest
            // first, so the line just run is the one a bare paste lands.
            let lines: Vec<String> = history.iter().rev().cloned().collect();
            (!lines.is_empty()).then_some(lines)
        },
    }
}

/// The focused buffer's name, as the status row above it shows a path.
///
/// What pastes is what the reader sees named, rather than an absolute path they
/// never looked at. A buffer with no path pastes `[scratch]`, whose brackets
/// keep it apart from a file named `scratch`.
///
/// While a prompt is open, the buffer behind the prompt answers. The prompt's
/// own input is a scratch buffer that the reader did not open.
fn focused_document_name(stoat: &mut Stoat) -> String {
    let Some(buffer_id) = super::focused_editor_mut(stoat).map(|editor| editor.buffer_id) else {
        return "[scratch]".to_string();
    };
    let ws = stoat.active_workspace();
    match ws.buffers.path_for(buffer_id) {
        Some(path) => paths::display_relative(path, &ws.git_root),
        None => "[scratch]".to_string(),
    }
}

/// Build one index fragment per selection ("1", "2", ..., "N") for the
/// focused editor, so paste distributes one index to each selection.
/// Returns `None` when no editor takes input or it has no
/// selections.
fn selection_index_fragments(stoat: &mut Stoat) -> Option<Vec<String>> {
    let (editor_id, _) = stoat.focused_editor_ids()?;
    let ws = stoat.active_workspace_mut();
    let editor = ws.editors.get_mut(editor_id).expect("editor");
    let count = editor.selections.all_anchors().len();
    if count == 0 {
        return None;
    }
    Some((1..=count).map(|i| i.to_string()).collect())
}

/// One selection's share of a paste, from the selection that named it through
/// to the span it leaves behind.
///
/// The fields are filled in selection order and the entries are then sorted by
/// [`Self::insert_at`], which is why [`Self::payload`] travels here rather than
/// alongside.
struct PasteEntry {
    /// The selection this came from, which is how the pasted span finds its way
    /// back to a selection after the sort.
    id: usize,
    /// The low end of the selection before the paste. A paste from select mode
    /// moves it and [`Self::hi`] through the insertions to keep the text the
    /// selection held.
    lo: usize,
    /// The high end of the selection before the paste.
    hi: usize,
    insert_at: usize,
    payload: String,
}

/// Insert each fragment at every selection and leave the inserted text
/// selected, or from select mode the original text.
///
/// Each fragment lands at its selection's `start` (Before) or `end` (After),
/// repeated by the pending count. Fragments distribute across selections in
/// selection order, and the last fragment repeats when the selections
/// outnumber them, so a single fragment lands at every selection. Each affected
/// selection ends as a range over the text it inserted, facing the way it faced
/// before.
///
/// From select mode, or from a chord menu that select mode opened, each
/// selection instead keeps the text it held, as Helix's paste does. Its bounds
/// move through the insertions the way Helix maps a range through an edit. The
/// lower end moves past an insertion at its own offset, and the upper end stays
/// before one. An empty selection moves both ends the way of the lower end, so
/// it never inverts.
///
/// No-op when every fragment is empty or no editor takes input.
fn paste_text(stoat: &mut Stoat, fragments: &[String], side: PasteSide) -> UpdateEffect {
    if fragments.iter().all(String::is_empty) {
        return UpdateEffect::None;
    }

    // Line-shaped register content (any fragment ends with a line ending)
    // pastes as a line rather than splicing mid-line. After puts it below the
    // line, Before at the line start. One line-shaped fragment settles it for
    // the whole paste, so fragments carrying no line ending land at a line
    // start too.
    let linewise = fragments.iter().any(|f| f.ends_with('\n'));

    let count = stoat.take_pending_count().unwrap_or(1).max(1) as usize;
    let keep_original = stoat.in_select_mode() || stoat.in_chord_from_select();

    let Some((editor_id, _)) = stoat.focused_editor_ids() else {
        return UpdateEffect::None;
    };
    let ws = stoat.active_workspace_mut();

    let (buffer_id, mut entries) = {
        let editor = ws.editors.get_mut(editor_id).expect("editor");
        let buffer_id = editor.buffer_id;
        let snapshot = editor.display_map.snapshot();
        let buf_snap = snapshot.buffer_snapshot();
        let rope = buf_snap.rope();
        let max_row = rope.max_point().row;
        let rope_len = rope.len();
        // Each selection takes its fragment here, where the set is still in
        // selection order, rather than after the sort below. Selections beyond
        // the fragment count reuse the last fragment.
        let entries: Vec<PasteEntry> = editor
            .selections
            .all_anchors()
            .iter()
            .enumerate()
            .map(|(idx, sel)| {
                let start = buf_snap.resolve_anchor(&sel.start);
                let end = buf_snap.resolve_anchor(&sel.end);
                let (lo, hi) = if start <= end {
                    (start, end)
                } else {
                    (end, start)
                };
                let insert_at = match (side, linewise) {
                    (PasteSide::Before, true) => {
                        let row = rope.offset_to_point(lo).row;
                        rope.point_to_offset(Point::new(row, 0))
                    },
                    (PasteSide::After, true) => {
                        // The line below the range's last content line. A range
                        // ending at column 0 consumed the previous line's ending,
                        // so its last content line is one above.
                        let hi_point = rope.offset_to_point(hi);
                        let last_line = if hi > lo && hi_point.column == 0 {
                            hi_point.row.saturating_sub(1)
                        } else {
                            hi_point.row
                        };
                        let next = last_line + 1;
                        // A buffer with no final line ending has no row after
                        // its last one, so the paste splices onto the end of
                        // that line and the two run together.
                        if next > max_row {
                            rope_len
                        } else {
                            rope.point_to_offset(Point::new(next, 0))
                        }
                    },
                    (PasteSide::Before, false) => lo,
                    (PasteSide::After, false) => {
                        if lo == hi {
                            rope.next_grapheme_boundary(hi)
                        } else {
                            hi
                        }
                    },
                };
                PasteEntry {
                    id: sel.id,
                    lo,
                    hi,
                    insert_at,
                    payload: fragments[idx.min(fragments.len() - 1)].repeat(count),
                }
            })
            .collect();
        (buffer_id, entries)
    };

    if entries.is_empty() {
        return UpdateEffect::None;
    }

    entries.sort_by_key(|entry| entry.insert_at);

    {
        let buffer = ws.buffers.get(buffer_id).expect("buffer");
        let mut guard = buffer.write().expect("poisoned");
        let batch: Vec<(Range<usize>, &str)> = entries
            .iter()
            .rev()
            .map(|entry| (entry.insert_at..entry.insert_at, entry.payload.as_str()))
            .collect();
        guard.edit_batch(&batch);
    }

    let id_to_range = if keep_original {
        original_spans(&entries)
    } else {
        pasted_spans(&entries)
    };

    let editor = ws.editors.get_mut(editor_id).expect("editor still exists");
    let new_display = editor.display_map.snapshot();
    let new_buf = new_display.buffer_snapshot();
    editor.selections.transform(new_buf, |sel| {
        let mut new = sel.clone();
        if let Some(&(start, end)) = id_to_range.get(&sel.id) {
            new.start = new_buf.anchor_at(start, Bias::Left);
            new.end = new_buf.anchor_at(end, Bias::Right);
            // The direction survives the paste, so a backward selection stays
            // backward and the next extend carries on the way it went.
            new.goal = SelectionGoal::None;
        }
        new
    });
    UpdateEffect::Redraw
}

/// The span over the text each entry inserted, keyed by selection id, for
/// `entries` sorted by [`PasteEntry::insert_at`].
fn pasted_spans(entries: &[PasteEntry]) -> std::collections::HashMap<usize, (usize, usize)> {
    let mut id_to_range: std::collections::HashMap<usize, (usize, usize)> =
        std::collections::HashMap::with_capacity(entries.len());
    let mut shift: i64 = 0;
    for entry in entries {
        let payload_len = entry.payload.len();
        let start = (entry.insert_at as i64 + shift) as usize;
        id_to_range.insert(entry.id, (start, start + payload_len));
        shift += payload_len as i64;
    }
    id_to_range
}

/// The span each entry's selection keeps over its original text once every
/// insertion lands, keyed by selection id, for `entries` sorted by
/// [`PasteEntry::insert_at`].
///
/// See [`paste_text`] for the rule that moves each end.
fn original_spans(entries: &[PasteEntry]) -> std::collections::HashMap<usize, (usize, usize)> {
    // The entries are in offset order, so the count of those ahead of an
    // offset indexes the running payload total directly.
    let running: Vec<usize> = std::iter::once(0)
        .chain(entries.iter().scan(0, |total, entry| {
            *total += entry.payload.len();
            Some(*total)
        }))
        .collect();
    let before = |offset: usize| running[entries.partition_point(|e| e.insert_at < offset)];
    let up_to = |offset: usize| running[entries.partition_point(|e| e.insert_at <= offset)];

    entries
        .iter()
        .map(|entry| {
            let lo = entry.lo + up_to(entry.lo);
            let hi = if entry.lo == entry.hi {
                lo
            } else {
                entry.hi + before(entry.hi)
            };
            (entry.id, (lo, hi))
        })
        .collect()
}
