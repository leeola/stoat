//! The paint of an [`InputView`], the editor behind each compact text-input
//! surface, with the modeline it shows outside prompt mode.

use crate::render::{
    editor::{ResolvedChrome, render_editor, render_editor_row},
    pane::mode_segment,
    text::write_str,
};
use ratatui::{buffer::Buffer, layout::Rect};
use slotmap::SlotMap;
use stoat_state::{
    editor_state::{EditorId, EditorState},
    input_view::InputView,
    theme::{Theme, scope},
};

/// Draw the editor into `area`. Splits off a single modeline row when the
/// current mode is not `"prompt"`, so prompt-mode inputs look like a bare
/// field while modal modes expose the mode indicator. Takes the editor
/// slotmap directly (not `&mut Workspace`) so callers that already hold
/// split borrows of workspace fields - like
/// [`crate::render::pane::render_pane`] via [`crate::render::PaneCtx`] -
/// can reuse their existing borrow without conflict.
///
/// A text longer than a field of one row shows the part around its cursor, as
/// [`render_editor_row`] fits it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_input(
    view: &InputView,
    editors: &mut SlotMap<EditorId, EditorState>,
    area: Rect,
    is_focused: bool,
    current_mode: &str,
    theme: &Theme,
    chrome: &ResolvedChrome,
    mode_badges: &std::collections::BTreeMap<String, String>,
    buf: &mut Buffer,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let show_status = current_mode != "prompt" && area.height >= 2;
    let (body_area, status_area) = if show_status {
        (
            Rect::new(area.x, area.y, area.width, area.height - 1),
            Some(Rect::new(area.x, area.y + area.height - 1, area.width, 1)),
        )
    } else {
        (area, None)
    };

    let fallback = theme.get(scope::UI_TEXT);
    if let Some(editor) = editors.get_mut(view.editor_id) {
        let paint = match body_area.height {
            1 => render_editor_row,
            _ => render_editor,
        };
        paint(
            editor,
            body_area,
            fallback,
            theme,
            Some(chrome),
            buf,
            is_focused,
        );
    }

    if let Some(status_area) = status_area {
        render_input_status(
            editors,
            view.editor_id,
            status_area,
            current_mode,
            theme,
            mode_badges,
            buf,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn render_input_status(
    editors: &mut SlotMap<EditorId, EditorState>,
    editor_id: EditorId,
    area: Rect,
    mode: &str,
    theme: &Theme,
    mode_badges: &std::collections::BTreeMap<String, String>,
    buf: &mut Buffer,
) {
    let bar_style = theme.get(scope::UI_STATUSBAR_FOCUSED);
    for col in area.x..area.x + area.width {
        buf[(col, area.y)].set_char(' ').set_style(bar_style);
    }

    let (label, color) = mode_segment(mode, theme, mode_badges);
    let mode_label_style = theme.get(scope::UI_MODE_LABEL).bg(color);
    let label_text = format!(" {label} ");
    write_str(buf, area.x, area.y, &label_text, mode_label_style);

    if let Some(editor) = editors.get_mut(editor_id)
        && let Some((row, col)) = crate::render::editor::editor_cursor_position(editor)
    {
        let pos_text = format!(" {row}:{col} ");
        let pos_len = pos_text.chars().count() as u16;
        let right_edge = area.x + area.width;
        if pos_len <= area.width {
            let start = right_edge - pos_len;
            write_str(buf, start, area.y, &pos_text, bar_style);
        }
    }
}
