//! Show a range an agent names in the user's editor.
//!
//! An agent that read or wrote a range points the user at it with
//! `stoat api goto`, and the range lands selected and framed in an editor pane.
//! The user is often in the agent's own pane, typing the next message. So
//! keyboard focus stays where it is, and no pane that runs a process takes the
//! file. Neither does the pane of the conflict view, because the picks the user
//! made there end with the view.

use crate::{
    app::{MessageKind, Stoat},
    buffer_lifecycle,
    buffer_registry::OpenOrigin,
    fold_reveal, jumplist,
    pane::{Axis, PaneId, View},
    paths::display_name,
    table::{self, derived},
    view_lifecycle::{self, FullWindowScreen},
    walkthrough,
    walkthrough::{Point, Range, RangeSpec},
    workspace::Workspace,
};
use serde_json::{Value, json};
use std::{ops, path::Path};
use stoat_scheduler::Executor;
use stoat_text::{Bias, Rope, SelectionGoal};

/// Show `path` in the active workspace with the range `spec` names selected
/// and framed on screen, and return the reply for the request.
///
/// The file shows in the pane [`target_pane`] picks, which never shows the
/// agent, a shell, a run, or the conflict view. Keyboard focus stays where it
/// is, and the goto sets no mode. So a conflict view that fills the tab covers
/// the file until the user leaves the view, and the status row says so.
///
/// A query hosted behind the file's text keeps the keys the user types into it,
/// and so does the editor over a cell of its rows. The query's result then stays
/// in front of the text, with the range selected beneath. A table that shows in
/// place of the text moves its cursor to the cell of the range's last byte, unless
/// a cell's editor is open, as [`table::follow_jumps`] has it.
///
/// The folds that hide the end of the range open, so the range shows.
///
/// A pane that showed an editor records where it was on its jumplist, so a
/// backward jump there returns to it.
///
/// The reply names the absolute path and the range selected, in the form the
/// `selection` report gives. A path with no file, a file that opens as no
/// text, and a range the text does not have each reply an error.
pub fn goto(stoat: &mut Stoat, path: &Path, spec: RangeSpec) -> Value {
    let absolute = buffer_lifecycle::absolute_path(stoat, path);
    // The open of a missing path makes an empty buffer, which replaces the
    // pane's view and fits no range.
    let known = stoat
        .active_workspace()
        .buffers
        .id_for_path(&absolute)
        .is_some()
        || matches!(stoat.fs_host.metadata(&absolute), Ok(Some(_)));
    if !known {
        return json!({ "error": format!("no file {}", absolute.display()) });
    }

    let cannot_open = || json!({ "error": format!("cannot open {} as text", absolute.display()) });
    let target = {
        let executor = stoat.executor.clone();
        let ws = stoat.active_workspace_mut();
        let pane = target_pane(ws, executor);
        push_jump(ws, pane);
        pane
    };
    note_covered(stoat, target, &absolute);
    let opened = table::keep_query(stoat, target, |stoat| {
        buffer_lifecycle::open_file_in_pane_now(stoat, target, &absolute, OpenOrigin::Named)
    });
    if opened.is_none() {
        return cannot_open();
    }

    let scrolloff = stoat.settings.scrolloff.unwrap_or(3);
    let ws = stoat.active_workspace_mut();
    let View::Editor(editor_id) = ws.panes.pane(target).view else {
        return cannot_open();
    };
    let Some(editor) = ws.editors.get_mut(editor_id) else {
        return cannot_open();
    };

    let buffer = editor.display_map.buffer_snapshot();
    let rope = buffer.rope();
    let span = match span_in(rope, spec) {
        Ok(span) => span,
        Err(reason) => return json!({ "error": reason }),
    };
    let selected = Range {
        start: point_at(rope, span.start),
        end: point_at(rope, rope.clip_offset(span.end - 1, Bias::Left)),
    };

    editor.selections.set_single_range(
        buffer.anchor_at(span.start, Bias::Left),
        buffer.anchor_at(span.end, Bias::Right),
        false,
        SelectionGoal::None,
    );
    fold_reveal::reveal_cursors(ws, editor_id);
    if let Some(editor) = ws.editors.get_mut(editor_id) {
        walkthrough::frame_lines(editor, selected, scrolloff, false);
    }

    json!({
        "reply": "goto",
        "path": absolute,
        "range": format!(
            "{}:{}-{}:{}",
            selected.start.line, selected.start.col, selected.end.line, selected.end.col
        ),
    })
}

/// The pane an agent's file shows in when no terminal pane names one.
///
/// The focused pane takes the file unless it shows the agent, a shell, or a
/// run, because the file then hides the process that the pane shows. The
/// conflict view keeps its pane too, because its session and the picks made in
/// it end with the view. The first split pane that shows none of those comes
/// next, and a fresh split beside the focused pane comes last. Keyboard focus
/// stays where it is.
///
/// A conflict view that has the focus goes on filling the tab, as every
/// full-window screen does, so it can cover the pane. Any other widened pane
/// gives the tab back, which puts the pane in sight.
///
/// See also:
/// - [`note_covered`] to tell the user of a file that the view covers.
pub fn target_pane(ws: &mut Workspace, executor: Executor) -> PaneId {
    let focused = ws.panes.focus();
    let free = std::iter::once(focused)
        .chain(ws.panes.split_pane_ids())
        .find(|&pane| match ws.panes.pane(pane).view {
            View::Agent(_) | View::Terminal(_) | View::Run(_) => false,
            _ => !matches!(
                view_lifecycle::full_window_screen(ws, pane),
                Some(FullWindowScreen::Conflict)
            ),
        });

    let pane = free.unwrap_or_else(|| {
        let pane = ws.panes.split(Axis::Vertical);
        // The split copies the focused view, and an open that fails keeps that
        // copy in a second pane.
        let scratch = view_lifecycle::scratch_editor_view(ws, executor);
        ws.panes.pane_mut(pane).view = scratch;
        ws.panes.set_focus(focused);
        pane
    });

    if conflict_view_has_focus(ws) {
        ws.panes.widen(focused);
    } else if ws.panes.widened().is_some_and(|widened| widened != pane) {
        // A widen covers every other pane. A focus move to a covered pane ends
        // the widen, and a file shown there ends it for the same reason.
        ws.panes.unwiden();
    }
    pane
}

/// Tell the user of a file that opens out of sight behind the conflict view.
///
/// `pane` is the pane [`target_pane`] picked for the file at `path`. When the
/// view covers that pane, a message goes to the status row. Call this ahead of
/// the open, so that an open that fails replaces the message with its own.
pub fn note_covered(stoat: &mut Stoat, pane: PaneId, path: &Path) {
    let ws = stoat.active_workspace();
    if conflict_view_has_focus(ws) && ws.panes.pane(pane).area.is_empty() {
        let name = display_name(path);
        stoat.notify(
            MessageKind::Info,
            format!("opened {name} behind the conflict view"),
        );
    }
}

fn conflict_view_has_focus(ws: &Workspace) -> bool {
    matches!(
        view_lifecycle::focused_screen(ws),
        Some(FullWindowScreen::Conflict)
    )
}

/// Record the position of the editor that `pane` shows on the pane's own
/// jumplist, with the view it sits in and its cursor's screen row.
///
/// For a pane that shows a query's result, this is the position in the file
/// beneath, which the goto moves.
///
/// The open records this too when it swaps in another file, and the list
/// absorbs the second push. A goto within the file the pane shows swaps
/// nothing, so this push is its only record, and its row is what lets the
/// jump back land the cursor where the reader left it.
fn push_jump(ws: &mut Workspace, pane: PaneId) {
    let (editor_id, pane_diff) = {
        let shown = ws.panes.pane(pane);
        match shown.view {
            View::Editor(editor_id) => (editor_id, shown.diff_mode),
            _ => return,
        }
    };
    let file = derived::file_editor(ws, editor_id);
    let Some(editor) = ws.editors.get_mut(file) else {
        return;
    };
    let entry = jumplist::pane_entry(editor, pane_diff);
    let buffers = &ws.buffers;
    ws.panes.pane_mut(pane).jumplist.push(entry, buffers);
}

/// The bytes `spec` names in `rope`, widened to whole characters.
///
/// The rules and their error text are those of
/// [`crate::walkthrough::snippet_for`] and of the walkthrough command's
/// whole-line form. A trailing newline ends the last line rather than opening
/// an empty one. A whole-line form runs from column 1 of its first line to the
/// last byte of its last line, so an empty last line has no such form.
///
/// A start inside a character moves back to the character's first byte, and
/// an end inside one moves on past its last byte, so the selection never
/// splits a character.
fn span_in(rope: &Rope, spec: RangeSpec) -> Result<ops::Range<usize>, String> {
    let lines = line_count(rope);
    let line_bytes = |line: u32| match line > lines {
        true => Err(format!("line {line} is past the {lines} lines of content")),
        false => Ok(rope.line_len(line - 1)),
    };

    let range = match spec {
        RangeSpec::Points(range) => range,
        RangeSpec::Lines { start, end } => {
            let bytes = line_bytes(end)?;
            if bytes == 0 {
                return Err(format!("line {end} is empty, so no range covers it"));
            }
            Range {
                start: Point {
                    line: start,
                    col: 1,
                },
                end: Point {
                    line: end,
                    col: bytes,
                },
            }
        },
    };

    let offset = |point: Point| -> Result<usize, String> {
        let bytes = line_bytes(point.line)?;
        if point.col > bytes {
            return Err(format!(
                "column {} is past the {bytes} bytes of line {}",
                point.col, point.line
            ));
        }
        Ok(rope.point_to_offset(stoat_text::Point::new(point.line - 1, point.col - 1)))
    };
    let (start, last) = (offset(range.start)?, offset(range.end)?);
    if last < start {
        return Err("range ends before it starts".into());
    }
    Ok(rope.clip_offset(start, Bias::Left)..rope.clip_offset(last + 1, Bias::Right))
}

/// The number of lines an editor shows for `rope`.
fn line_count(rope: &Rope) -> u32 {
    let end = rope.max_point();
    match end.column == 0 && end.row > 0 {
        true => end.row,
        false => end.row + 1,
    }
}

/// The 1-based line and byte column of the byte at `offset`.
fn point_at(rope: &Rope, offset: usize) -> Point {
    let point = rope.offset_to_point(offset);
    Point {
        line: point.row + 1,
        col: point.column + 1,
    }
}

#[cfg(test)]
mod tests {
    use super::span_in;
    use crate::walkthrough;
    use stoat_text::Rope;

    #[test]
    fn a_span_covers_whole_characters_and_refuses_what_the_text_lacks() {
        let rope = Rope::from("ab\u{e9}\n\nxyz\n");
        let span = |range: &str| span_in(&rope, walkthrough::parse_range(range).expect("a range"));

        assert_eq!(
            [
                "1:3-1:3", "1:4-1:4", "1-3", "4", "1:5-1:5", "2", "2:1-3:1", "3:1-1:1"
            ]
            .map(span),
            [
                Ok(2..4),
                Ok(2..4),
                Ok(0..9),
                Err("line 4 is past the 3 lines of content".into()),
                Err("column 5 is past the 4 bytes of line 1".into()),
                Err("line 2 is empty, so no range covers it".into()),
                Err("column 1 is past the 0 bytes of line 2".into()),
                Err("range ends before it starts".into()),
            ],
            "U+00E9 takes columns 3 and 4 of line 1, and line 2 is empty",
        );
    }
}
