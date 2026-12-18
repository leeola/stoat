use crate::render::{
    cursor_popup,
    text::{truncate_to_width, write_cell},
};
use ratatui::{buffer::Buffer, style::Modifier};
use stoat_state::app::Stoat;

/// Paint the signature-help popup anchored to the focused editor's primary
/// cursor, emphasizing the active parameter within the signature line and
/// showing the signature's documentation dimmed below it. A control char of
/// either draws as its picture.
///
/// No-op when there is no pending signature help, when the completion popup is
/// open (it takes precedence so the two never overlap), when the focused pane
/// is not an editor, or when the cursor is off-screen. Returns whether it
/// painted the popup.
pub(crate) fn render_signature_help(
    stoat: &mut Stoat,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) -> bool {
    if stoat.pending_completion.is_some() {
        return false;
    }
    let anchor_offset = match &stoat.pending_signature_help {
        Some(p) => p.anchor_offset,
        None => return false,
    };

    let Some((content_area, cursor_screen)) =
        cursor_popup::focused_editor_popup_ctx(stoat, anchor_offset)
    else {
        return false;
    };

    let modal_style = stoat.theme.get(stoat_state::theme::scope::UI_MODAL_HINTS);

    let interior_width = content_area.width.saturating_sub(2);
    if interior_width == 0 {
        return false;
    }

    let popup = match stoat.pending_signature_help.as_ref() {
        Some(p) => p,
        None => return false,
    };
    let label = truncate_to_width(&popup.label, interior_width as usize);
    let doc = popup
        .doc
        .as_ref()
        .map(|d| truncate_to_width(d, interior_width as usize));

    let max_line_width = label
        .chars()
        .count()
        .max(doc.as_ref().map(|d| d.chars().count()).unwrap_or(0)) as u16;
    let line_count = 1 + doc.is_some() as u16;
    let popup_area = cursor_popup::popup_rect(
        content_area,
        cursor_screen,
        (max_line_width, line_count),
        true,
    );

    let rise = cursor_popup::popup_rise(stoat, popup_area, scene);
    if let Some(rise) = rise {
        rise.raise(scene);
    }
    crate::render::clear_modal(popup_area, buf, &stoat.theme, modal_style);
    let inner = crate::render::chrome::modal_frame(
        buf,
        popup_area,
        Some(" signature "),
        modal_style,
        &stoat.theme,
        scene,
    );

    let label_row = inner.y;
    for (col_idx, ch) in label.chars().enumerate() {
        let col = inner.x + col_idx as u16;
        if col >= inner.x + inner.width {
            break;
        }
        let style = match &popup.active_param {
            Some(range) if range.contains(&col_idx) => modal_style.add_modifier(Modifier::BOLD),
            _ => modal_style,
        };
        write_cell(buf, col, label_row, ch, style);
    }

    if let Some(doc) = &doc {
        let doc_row = inner.y + 1;
        if doc_row < inner.y + inner.height {
            let doc_style = modal_style.add_modifier(Modifier::DIM);
            for (col_idx, ch) in doc.chars().enumerate() {
                let col = inner.x + col_idx as u16;
                if col >= inner.x + inner.width {
                    break;
                }
                write_cell(buf, col, doc_row, ch, doc_style);
            }
        }
    }
    if let Some(rise) = rise {
        rise.lower(scene);
    }
    true
}
