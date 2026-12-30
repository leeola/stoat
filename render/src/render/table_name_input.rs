use crate::render::{self, chrome, cursor_popup, editor};
use ratatui::buffer::Buffer;
use stoat_state::{app::Stoat, theme::scope};
use stoat_widgets::ApcScene;

/// The cells the table name prompt takes inside its border, one row as wide
/// as the catalog panel's room.
const PROMPT_SIZE: (u16, u16) = (24, 1);

/// Paint the table name prompt over the focused table view's catalog panel.
/// Renders the embedded [`stoat_state::input_view::InputView`] inside a
/// bordered popup titled "new table".
///
/// The box is as wide as the panel and hangs under the pane's first row, the
/// row of the panel's database, which stays in view above it. No-op when no
/// table name prompt is open or the focused pane is not a table view. Returns
/// whether it painted the popup.
pub(crate) fn render_table_name_input(
    stoat: &mut Stoat,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) -> bool {
    let Some(editor_id) = stoat.table_name_input.as_ref().map(|input| input.editor_id) else {
        return false;
    };
    let ws = stoat.active_workspace();
    if ws.focused_table_id().is_none() {
        return false;
    }
    let area = ws.panes.pane(ws.panes.focus()).area;

    let modal_style = stoat.theme.get(scope::UI_MODAL_HINTS);
    let popup_area = cursor_popup::popup_rect(area, (area.x, area.y), PROMPT_SIZE, true);

    render::clear_modal(popup_area, buf, &stoat.theme, modal_style);
    let inner = chrome::modal_frame(
        buf,
        popup_area,
        Some(" new table "),
        modal_style,
        &stoat.theme,
        scene,
    );

    let theme = stoat.theme.clone();
    let frame_chrome = stoat.chrome.as_ref().map(|(_, chrome)| chrome);

    // `active_workspace_mut` borrows the whole of `stoat`, which would end the
    // chrome read above. Indexing the field keeps the two disjoint.
    let ws = &mut stoat.workspaces[stoat.active_workspace];
    if let Some(prompt) = ws.editors.get_mut(editor_id) {
        editor::render_editor_row(prompt, inner, modal_style, &theme, frame_chrome, buf, true);
    }
    true
}
