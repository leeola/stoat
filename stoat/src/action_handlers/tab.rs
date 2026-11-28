use crate::{
    action_handlers::pane::{dispose_view, EditorDisposal},
    app::{Stoat, UpdateEffect},
    pane::View,
};
use stoat_config::{LineNumbers, TabBarMode};

/// Switch to the 1-based tab `index`, reporting a miss in the status line.
pub(crate) fn goto_tab(stoat: &mut Stoat, index: usize) -> UpdateEffect {
    let Some(target) = index.checked_sub(1) else {
        stoat.set_status("no tab 0");
        return UpdateEffect::Redraw;
    };
    if target >= stoat.active_workspace().tabs.len() {
        stoat.set_status(format!("no tab {index}"));
        return UpdateEffect::Redraw;
    }
    stoat.active_workspace_mut().switch_tab(target);
    relayout(stoat);
    UpdateEffect::Redraw
}

/// Append a tab on a fresh scratch buffer and switch to it.
pub(super) fn new_tab(stoat: &mut Stoat) -> UpdateEffect {
    let executor = stoat.executor.clone();
    stoat.active_workspace_mut().new_tab(&executor);
    relayout(stoat);
    UpdateEffect::Redraw
}

/// Switch to the next tab in display order, wrapping past the last.
pub(super) fn next_tab(stoat: &mut Stoat) -> UpdateEffect {
    cycle_tab(stoat, 1)
}

/// Switch to the previous tab in display order, wrapping past the first.
pub(super) fn prev_tab(stoat: &mut Stoat) -> UpdateEffect {
    cycle_tab(stoat, -1)
}

/// Move the active tab one place left in display order, keeping it active.
pub(super) fn move_tab_left(stoat: &mut Stoat) -> UpdateEffect {
    shift_tab(stoat, -1)
}

/// Move the active tab one place right in display order, keeping it active.
pub(super) fn move_tab_right(stoat: &mut Stoat) -> UpdateEffect {
    shift_tab(stoat, 1)
}

/// Trade the active tab's place with its neighbor `dir` (`-1` left, `+1`
/// right), reporting at the bar's edge rather than wrapping.
///
/// A held key parks the tab at the end of the bar, and does not carry it
/// around to the other end. The shown tree does not change, so no relayout
/// runs.
fn shift_tab(stoat: &mut Stoat, dir: i32) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    let to = ws.active_tab as i32 + dir;
    if to < 0 || to as usize >= ws.tabs.len() {
        stoat.set_status(match dir < 0 {
            true => "tab already first",
            false => "tab already last",
        });
        return UpdateEffect::Redraw;
    }
    ws.move_tab(to as usize);
    UpdateEffect::Redraw
}

/// Step the active tab by `dir` (`+1` next, `-1` previous) with wraparound,
/// reporting when the workspace has no other tab to move to.
fn cycle_tab(stoat: &mut Stoat, dir: i32) -> UpdateEffect {
    let ws = stoat.active_workspace_mut();
    let len = ws.tabs.len();
    if len < 2 {
        stoat.set_status("no other tab");
        return UpdateEffect::Redraw;
    }

    let step = if dir >= 0 { 1 } else { len - 1 };
    let target = (ws.active_tab + step) % len;
    ws.switch_tab(target);
    relayout(stoat);
    UpdateEffect::Redraw
}

/// Switch back to the previously active tab, reporting when there is none.
pub(super) fn toggle_tab(stoat: &mut Stoat) -> UpdateEffect {
    if !stoat.active_workspace_mut().toggle_tab() {
        stoat.set_status("no previous tab");
        return UpdateEffect::Redraw;
    }
    relayout(stoat);
    UpdateEffect::Redraw
}

/// Close tab `index` and release every view its layout held.
///
/// Closing the active tab moves to the tab that
/// [`Workspace::close_tab`](crate::workspace::Workspace::close_tab) picks, and
/// closing another tab leaves the active one in place. The last tab stays, and
/// the status line says so.
///
/// Editors go through the referenced check rather than being dropped outright,
/// since tabs share a workspace's editors and another tab may still show one.
/// A shell or a Run pane that a pane of the tab covered ends with the tab,
/// unless another view shows it, and so does a commits list a pane covered.
pub(super) fn close_tab_at(stoat: &mut Stoat, index: usize) -> UpdateEffect {
    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let Some(closed) = ws.close_tab(index) else {
        stoat.set_status("cannot close the last tab");
        return UpdateEffect::Redraw;
    };

    let views: Vec<_> = closed
        .split_panes()
        .map(|(_, pane)| pane.view.clone())
        .collect();
    let covered: Vec<_> = closed
        .split_panes()
        .filter_map(|(_, pane)| pane.prev_view.clone())
        .collect();
    for view in views {
        dispose_view(ws, &executor, view, EditorDisposal::GcIfUnreferenced);
    }
    for view in covered {
        match view {
            View::Terminal(term_id) if !ws.term_shown(term_id) => dispose_view(
                ws,
                &executor,
                View::Terminal(term_id),
                EditorDisposal::GcIfUnreferenced,
            ),
            View::Run(run) if ws.view_location(&View::Run(run)).is_none() => dispose_view(
                ws,
                &executor,
                View::Run(run),
                EditorDisposal::GcIfUnreferenced,
            ),
            View::Commits(list) => dispose_view(
                ws,
                &executor,
                View::Commits(list),
                EditorDisposal::GcIfUnreferenced,
            ),
            View::DiffChanges(diff_changes) => dispose_view(
                ws,
                &executor,
                View::DiffChanges(diff_changes),
                EditorDisposal::GcIfUnreferenced,
            ),
            _ => {},
        }
    }

    relayout(stoat);
    UpdateEffect::Redraw
}

/// Show the tab bar when it is hidden and hide it when it is showing.
///
/// The flip is expressed as an explicit mode rather than a boolean, so a later
/// config reload changing `ui.tab_bar` does not silently invert what the user
/// asked for this session.
pub(super) fn toggle_tab_bar(stoat: &mut Stoat) -> UpdateEffect {
    let (mode, status) = if stoat.tab_bar_visible() {
        (TabBarMode::Never, "tab bar hidden")
    } else {
        (TabBarMode::Always, "tab bar shown")
    };
    stoat.tab_bar_override = Some(mode);
    stoat.set_status(status);
    UpdateEffect::Redraw
}

/// Turn the fade of unfocused panes off when it is on, and on when it is off.
///
/// The flip sets an explicit override from the fade the panes show, so a
/// later config reload that changes `ui.inactive_dim` does not invert what
/// the user asked for this session.
pub(super) fn toggle_pane_fade(stoat: &mut Stoat) -> UpdateEffect {
    let (fade, status) = if stoat.pane_fade_enabled() {
        (false, "pane fade off")
    } else {
        (true, "pane fade on")
    };
    stoat.pane_fade_override = Some(fade);
    stoat.set_status(status);
    UpdateEffect::Redraw
}

/// Turn relative line numbers off when they are on, and on when they are off.
///
/// The flip sets an explicit override from the configured mode, so a later
/// config reload that changes `editor.line_numbers` does not invert what the
/// user asked for this session. Off paints each line's own number. A toggle
/// on over `editor.line_numbers = off` shows relative numbers, as
/// `:pane-fade` fades the panes over a zero setting.
pub(super) fn toggle_relative_numbers(stoat: &mut Stoat) -> UpdateEffect {
    let (mode, status) = if stoat.relative_numbers_enabled() {
        (LineNumbers::Absolute, "relative numbers off")
    } else {
        (LineNumbers::Relative, "relative numbers on")
    };
    stoat.line_numbers_override = Some(mode);
    stoat.set_status(status);
    UpdateEffect::Redraw
}

/// Set, clear, or prompt for the active tab's title.
///
/// A `Some` name sets the override, or clears it when empty or all whitespace,
/// so the tab falls back to its derived title. `None` opens the command palette
/// seeded for `tab-rename`, which is how the bare keybinding reaches inline
/// name entry.
pub(super) fn rename_tab(stoat: &mut Stoat, name: Option<&str>) -> UpdateEffect {
    let Some(name) = name else {
        return super::palette::open_palette_seeded(stoat, "tab-rename ");
    };

    let trimmed = name.trim();
    let status = {
        let ws = stoat.active_workspace_mut();
        let active = ws.active_tab;
        if trimmed.is_empty() {
            ws.tabs[active].name = None;
            "tab name cleared".to_string()
        } else {
            ws.tabs[active].name = Some(trimmed.to_string());
            format!("tab renamed to {trimmed}")
        }
    };

    stoat.set_status(status);
    UpdateEffect::Redraw
}

/// Re-layout the newly active tab's tree to the pane layout area, so the first
/// render after a switch shows correctly-sized panes rather than the
/// zero-sized rects a parked tree was stored with.
pub(super) fn relayout(stoat: &mut Stoat) {
    let size = stoat.layout_size();
    stoat.active_workspace_mut().layout(size);
}
