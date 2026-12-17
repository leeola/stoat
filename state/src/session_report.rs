//! JSON reports of live session state for the `stoat api` clients, built on
//! the event loop.

use crate::{
    app::Stoat,
    buffer::BufferId,
    buffer_registry::OpenOrigin,
    display_map::DisplayPoint,
    keymap_state,
    pane::{DockSide, DockVisibility, FocusTarget, PaneTree, View},
    workspace::{self, LayoutSlot, Workspace, WorkspaceId, WorkspaceUid},
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process,
    time::UNIX_EPOCH,
};
use stoat_text::{Bias, Point};

/// The `session-info` report on the workspace that `uid` names.
///
/// It names the session, where it is rooted, whether it is on screen, when it
/// was last active, and the file in its focused pane. The `uid` field is the
/// hex form that `STOAT_SESSION` carries. An unknown `uid` reports an error
/// object.
pub fn session_info(stoat: &Stoat, uid: WorkspaceUid) -> Value {
    let Some((id, ws)) = stoat.workspaces.iter().find(|(_, ws)| ws.uid == uid) else {
        return json!({ "error": "unknown session" });
    };

    let focus = ws
        .focused_editor()
        .and_then(|(_, buffer)| ws.buffers.path_for(buffer));
    let last_active_ms = ws
        .last_active
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64);

    json!({
        "uid": uid.to_string(),
        "pid": process::id(),
        "name": ws.display_name(),
        "git_root": ws.git_root,
        "repo_root": ws.repo_root,
        "active": id == stoat.active_workspace,
        "last_active_ms": last_active_ms,
        "tab": ws.active_tab,
        "tabs": ws.tabs.len(),
        "workspaces": stoat.workspaces.len(),
        "focus": focus,
    })
}

/// The `focus` report on what has focus in the workspace that `uid` names, and
/// on what its focused editor shows.
///
/// A modal belongs to the process rather than to a workspace, so only the
/// workspace on screen reports one. `dock` names the side of a focused dock.
/// `editor` follows the focus into a dock, and it is null when the focused view
/// is no editor. With `with_text`, the editor report also carries the text of
/// its lines on screen. `walkthrough` names the open tour and the reader's place
/// in it, and is null with none. An unknown `uid` reports an error object.
pub fn focus(stoat: &mut Stoat, uid: WorkspaceUid, with_text: bool) -> Value {
    let Some(ws_id) = workspace_id(stoat, uid) else {
        return json!({ "error": "unknown session" });
    };
    let active = ws_id == stoat.active_workspace;
    let modal = active
        .then(|| keymap_state::active_modal(stoat))
        .flatten()
        .map(|modal| modal.context_str());

    let ws = &mut stoat.workspaces[ws_id];
    let editor = editor_report(ws, with_text);
    let walkthrough = walkthrough_report(ws);
    let pane = ws.panes.pane(ws.panes.focus());
    let dock = match ws.focus {
        FocusTarget::Dock(dock_id) => ws.docks.get(dock_id).map(|dock| dock_side_name(dock.side)),
        FocusTarget::SplitPane => None,
    };

    json!({
        "workspace": {
            "uid": uid.to_string(),
            "name": ws.display_name(),
            "git_root": ws.git_root,
            "active": active,
        },
        "tab": {
            "index": ws.active_tab,
            "title": ws.tab_title(ws.active_tab),
            "count": ws.tabs.len(),
        },
        "pane": { "index": pane.index, "kind": workspace::view_kind(&pane.view) },
        "dock": dock,
        "modal": modal,
        "walkthrough": walkthrough,
        "editor": editor,
    })
}

/// The focused editor's file, state, cursor, and lines on screen, or null when
/// the focused view is no editor.
///
/// Lines and columns are 1-based, and a column counts bytes. The cursor is the
/// block-cursor cell the status line reports. `visible` is null for an editor
/// that no paint has sized, such as one in a workspace not yet shown.
fn editor_report(ws: &mut Workspace, with_text: bool) -> Value {
    let Some((editor_id, buffer_id)) = ws.focused_editor() else {
        return Value::Null;
    };
    let (path, relative_path) = buffer_paths(ws, buffer_id);
    let dirty = ws
        .buffers
        .get(buffer_id)
        .is_some_and(|buffer| buffer.read().expect("buffer poisoned").dirty);
    let Some(editor) = ws.editors.get_mut(editor_id) else {
        return Value::Null;
    };

    let snapshot = editor.display_map.snapshot();
    let buffer = snapshot.buffer_snapshot();
    let rope = buffer.rope();
    let cursor = {
        let selection = editor.selections.newest_anchor();
        let offset = stoat_text::cursor_offset(
            rope,
            buffer.resolve_anchor(&selection.tail()),
            buffer.resolve_anchor(&selection.head()),
        );
        let point = rope.offset_to_point(offset);
        json!({ "line": point.row + 1, "col": point.column + 1 })
    };

    // A block's own row maps to no buffer line, so each end scans in from its
    // screen edge to the nearest row that does.
    let visible = editor.viewport_rows.and_then(|rows| {
        let screen = editor.scroll_row..(editor.scroll_row + rows).min(snapshot.line_count());
        let buffer_row = |row: u32| {
            snapshot
                .display_to_buffer(DisplayPoint::new(row, 0))
                .map(|point| point.row)
        };
        Some((
            screen.clone().find_map(buffer_row)?,
            screen.rev().find_map(buffer_row)?,
        ))
    });

    let mut report = json!({
        "path": path,
        "relative_path": relative_path,
        "dirty": dirty,
        "mode": editor.mode,
        "pinned": editor.pinned,
        "diff_view": editor.diff_view,
        "line_count": rope.max_point().row + 1,
        "cursor": cursor,
        "visible": visible.map(|(first, last)| json!({ "first": first + 1, "last": last + 1 })),
    });
    if with_text {
        let line_start = |row: u32| {
            if row > rope.max_point().row {
                rope.len()
            } else {
                rope.point_to_offset(Point::new(row, 0))
            }
        };
        let text = visible.map(|(first, last)| {
            rope.slice(line_start(first)..line_start(last + 1))
                .to_string()
        });
        report["visible_text"] = json!(text);
    }
    report
}

/// The open tour's slug and title and the reader's place in it, or null with
/// no tour open.
///
/// Each `index` counts from 1, as the player's status line does. The stop's
/// `title` is its own, null for an untitled stop. `annotation` is null while
/// the reader is on the stop's own focus.
fn walkthrough_report(ws: &Workspace) -> Value {
    let Some(run) = ws.walkthrough.as_ref() else {
        return Value::Null;
    };
    let stop = run.current_stop();
    let (index, count) = run.progress();
    let annotation = run.current_annotation().zip(run.annotation_progress()).map(
        |(annotation, (index, count))| {
            json!({
                "id": annotation.id,
                "label": annotation.label,
                "index": index,
                "count": count,
            })
        },
    );

    json!({
        "slug": run.walkthrough.slug,
        "title": run.walkthrough.title,
        "stop": {
            "id": stop.id,
            "index": index,
            "count": count,
            "title": stop.title,
        },
        "annotation": annotation,
    })
}

/// The `selection` report on every selection of the focused editor in the
/// workspace that `uid` names.
///
/// Each selection gives `start` and `end` as inclusive points, where `end` is
/// the first byte of the last covered character, and `range` in the
/// walkthrough grammar, so a reported range feeds back into a walkthrough stop.
/// The inclusive grammar has no empty form, so a zero-width selection reports
/// `start`, `end`, and `cursor` at one point and sets `empty`. The selections
/// come in the editor's own order. With `with_text`, each one also carries the
/// bytes it covers. An unknown `uid`, or a focused view that is no editor,
/// reports an error object.
pub fn selection(stoat: &Stoat, uid: WorkspaceUid, with_text: bool) -> Value {
    let Some(ws) = workspace_id(stoat, uid).map(|id| &stoat.workspaces[id]) else {
        return json!({ "error": "unknown session" });
    };
    let Some((editor, buffer_id)) = ws
        .focused_editor()
        .and_then(|(editor_id, buffer_id)| Some((ws.editors.get(editor_id)?, buffer_id)))
    else {
        return json!({ "error": "no editor has focus" });
    };
    let (path, relative_path) = buffer_paths(ws, buffer_id);

    let buffer = editor.display_map.buffer_snapshot();
    let rope = buffer.rope();
    let position = |offset: usize| {
        let point = rope.offset_to_point(offset);
        (point.row + 1, point.column + 1)
    };
    let primary = editor.selections.primary_index();
    let selections: Vec<Value> = editor
        .selections
        .resolved_reads(&buffer)
        .iter()
        .enumerate()
        .map(|(index, read)| {
            let (start, end) = (read.head.min(read.tail), read.head.max(read.tail));
            let empty = start == end;
            let last = if empty {
                start
            } else {
                rope.clip_offset(end - 1, Bias::Left)
            };
            let cursor = stoat_text::cursor_offset(rope, read.tail, read.head);
            let [start_point, end_point, cursor_point] = [start, last, cursor].map(position);

            let mut report = json!({
                "primary": index == primary,
                "reversed": read.reversed,
                "empty": empty,
                "start": point_json(start_point),
                "end": point_json(end_point),
                "cursor": point_json(cursor_point),
                "range": format!(
                    "{}:{}-{}:{}",
                    start_point.0, start_point.1, end_point.0, end_point.1
                ),
            });
            if with_text {
                report["text"] = json!(rope.slice(start..end).to_string());
            }
            report
        })
        .collect();

    json!({
        "path": path,
        "relative_path": relative_path,
        "mode": editor.mode,
        "count": selections.len(),
        "selections": selections,
    })
}

/// The `buffers` report on every buffer of the workspace that `uid` names, and
/// on where each one shows.
///
/// The list holds every buffer the workspace has, including the ones a
/// navigation only passed through and scratch buffers, which report a null
/// `path`. Path-bound buffers come first, by path. `shown` lists each tab and
/// split pane, then each Extended Window and pane, then each dock, whose editor
/// holds the buffer. An unknown `uid` reports an error object.
pub fn buffers(stoat: &Stoat, uid: WorkspaceUid) -> Value {
    let Some(ws) = workspace_id(stoat, uid).map(|id| &stoat.workspaces[id]) else {
        return json!({ "error": "unknown session" });
    };

    let buffers: Vec<Value> = ws
        .buffers
        .summaries()
        .into_iter()
        .map(|summary| {
            let (path, relative_path) = buffer_paths(ws, summary.id);
            let origin = match summary.origin {
                OpenOrigin::Named => "named",
                OpenOrigin::Visited => "visited",
            };
            json!({
                "path": path,
                "relative_path": relative_path,
                "dirty": summary.dirty,
                "origin": origin,
                "preview": summary.preview,
                "read_only": summary.read_only,
                "shown": shown_in(ws, summary.id),
            })
        })
        .collect();
    json!({ "count": buffers.len(), "buffers": buffers })
}

/// Where `buffer_id` shows in `ws`, as each tab and split or floating pane
/// whose editor holds it, in tab order, then each Extended Window and pane in
/// window name order, then each dock whose editor holds it.
fn shown_in(ws: &Workspace, buffer_id: BufferId) -> Vec<Value> {
    let holds = |view: &View| match view {
        View::Editor(id) => ws
            .editors
            .get(*id)
            .is_some_and(|editor| editor.buffer_id == buffer_id),
        _ => false,
    };

    let mut shown = Vec::new();
    for tab in 0..ws.tabs.len() {
        let Some(tree) = ws.tab_tree(tab) else {
            continue;
        };
        for (_, pane) in tree.shown_panes() {
            if holds(&pane.view) {
                shown.push(json!({ "tab": tab, "pane": pane.index }));
            }
        }
    }

    for (name, tree) in ws.window_trees() {
        for (_, pane) in tree.shown_panes() {
            if holds(&pane.view) {
                shown.push(json!({ "window": name, "pane": pane.index }));
            }
        }
    }

    for dock in ws.docks.values() {
        if holds(&dock.view) {
            shown.push(json!({ "dock": dock_side_name(dock.side) }));
        }
    }
    shown
}

/// The `layout` report on how the workspace that `uid` names arranges its
/// tabs, panes, and docks on the terminal.
///
/// Each tab lists the split panes of its tree, in tree order, with their kind,
/// title, and file. Only the active tab's panes carry an `area`, because a
/// parked tree's rectangles are stale until it is laid out again. An unknown
/// `uid` reports an error object.
///
/// `window` is the window that holds the focus, and the report's size and
/// focus are that window's. `windows` lists each Extended Window layout of the
/// session by window name, and only the seated one's panes carry an `area`.
pub fn layout(stoat: &Stoat, uid: WorkspaceUid) -> Value {
    let Some(ws) = workspace_id(stoat, uid).map(|id| &stoat.workspaces[id]) else {
        return json!({ "error": "unknown session" });
    };

    let tabs: Vec<Value> = ws
        .tabs
        .iter()
        .enumerate()
        .filter_map(|(idx, tab)| {
            let active = idx == ws.active_tab;
            let tree = ws.tab_tree(idx)?;
            Some(json!({
                "index": idx,
                "title": ws.tab_title(idx),
                "active": active,
                "renamed": tab.name.is_some(),
                "panes": pane_reports(ws, tree, active),
            }))
        })
        .collect();

    let windows: Vec<Value> = ws
        .window_trees()
        .into_iter()
        .map(|(name, tree)| {
            let seated = matches!(&ws.seat, LayoutSlot::Window(seat) if seat == name);
            json!({
                "name": name,
                "seated": seated,
                "panes": pane_reports(ws, tree, seated),
            })
        })
        .collect();

    let docks: Vec<Value> = ws
        .docks
        .iter()
        .map(|(dock_id, dock)| {
            let (visibility, width) = match dock.visibility {
                DockVisibility::Open { width } => ("open", Some(width)),
                DockVisibility::Minimized => ("minimized", None),
                DockVisibility::Hidden => ("hidden", None),
            };
            json!({
                "side": dock_side_name(dock.side),
                "visibility": visibility,
                "width": width,
                "kind": workspace::view_kind(&dock.view),
                "title": ws.view_title(&dock.view),
                "focused": ws.focus == FocusTarget::Dock(dock_id),
            })
        })
        .collect();

    let size = stoat.size();
    let focus = match ws.focus {
        FocusTarget::SplitPane => "pane",
        FocusTarget::Dock(_) => "dock",
    };
    json!({
        "size": { "cols": size.width, "rows": size.height },
        "window": ws.seat.window_name(),
        "active_tab": ws.active_tab,
        "focus": focus,
        "tabs": tabs,
        "windows": windows,
        "docks": docks,
    })
}

/// The split panes of `tree` in tree order and then its floats, each with its
/// kind, title, and file, and with its screen `area` when `with_area` is set.
fn pane_reports(ws: &Workspace, tree: &PaneTree, with_area: bool) -> Vec<Value> {
    tree.shown_panes()
        .map(|(pane_id, pane)| {
            let mut report = json!({
                "index": pane.index,
                "focused": pane_id == tree.focus(),
                "widened": tree.widened() == Some(pane_id),
                "kind": workspace::view_kind(&pane.view),
                "title": ws.view_title(&pane.view),
                "path": view_path(ws, &pane.view),
            });
            if with_area {
                let area = pane.area;
                report["area"] = json!({
                    "x": area.x,
                    "y": area.y,
                    "width": area.width,
                    "height": area.height,
                });
            }
            report
        })
        .collect()
}

/// The file `view` shows, as an editor's buffer path or an image's path.
fn view_path<'a>(ws: &'a Workspace, view: &'a View) -> Option<&'a Path> {
    match view {
        View::Editor(id) => ws
            .editors
            .get(*id)
            .and_then(|editor| ws.buffers.path_for(editor.buffer_id)),
        View::Image { path, .. } => Some(path),
        _ => None,
    }
}

/// The id of the open workspace that `uid` names.
fn workspace_id(stoat: &Stoat, uid: WorkspaceUid) -> Option<WorkspaceId> {
    stoat
        .workspaces
        .iter()
        .find(|(_, ws)| ws.uid == uid)
        .map(|(id, _)| id)
}

/// The path of the file `buffer_id` holds, and that path below the workspace
/// root.
///
/// The first is `None` for a scratch buffer. The second is also `None` for a
/// file outside the root.
fn buffer_paths(ws: &Workspace, buffer_id: BufferId) -> (Option<PathBuf>, Option<PathBuf>) {
    let path = ws.buffers.path_for(buffer_id).map(Path::to_path_buf);
    let relative_path = path
        .as_deref()
        .and_then(|path| path.strip_prefix(&ws.git_root).ok())
        .map(Path::to_path_buf);
    (path, relative_path)
}

fn point_json((line, col): (u32, u32)) -> Value {
    json!({ "line": line, "col": col })
}

/// The name a report gives a dock on `side`.
fn dock_side_name(side: DockSide) -> &'static str {
    match side {
        DockSide::Left => "left",
        DockSide::Right => "right",
    }
}
