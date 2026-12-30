use crate::render::{
    cursor_popup,
    text::{clip_to_chars, clip_to_cols, text_width, write_str_clipped},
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
    let label = clip_to_cols(&popup.label, interior_width as usize).to_owned();
    let doc = popup
        .doc
        .as_ref()
        .map(|d| clip_to_cols(d, interior_width as usize).to_owned());

    let max_line_width = text_width(&label).max(doc.as_deref().map_or(0, text_width)) as u16;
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

    let end = inner.right();
    write_str_clipped(buf, inner.x, inner.y, &label, modal_style, end);
    if let Some(chars) = &popup.active_param {
        let head = clip_to_chars(&label, chars.start);
        let param = clip_to_chars(&label[head.len()..], chars.len());
        let x = inner.x + text_width(head) as u16;
        let bold = modal_style.add_modifier(Modifier::BOLD);
        write_str_clipped(buf, x, inner.y, param, bold, end);
    }

    if let Some(doc) = &doc {
        let doc_row = inner.y + 1;
        if doc_row < inner.y + inner.height {
            let doc_style = modal_style.add_modifier(Modifier::DIM);
            write_str_clipped(buf, inner.x, doc_row, doc, doc_style, end);
        }
    }
    if let Some(rise) = rise {
        rise.lower(scene);
    }
    true
}
