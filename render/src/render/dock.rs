use crate::render::{FrameCtx, PaneCtx, editor::render_editor};
use ratatui::buffer::Buffer;
use stoat_state::pane::{DockPanel, View};

/// Paint a minimized dock as a line along its edge.
///
/// Returns whether it painted, which it does unless its area is empty.
pub(crate) fn render_dock_minimized(
    dock: &DockPanel,
    is_focused: bool,
    theme: &stoat_state::theme::Theme,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) -> bool {
    let area = dock.area;
    if area.width == 0 || area.height == 0 {
        return false;
    }
    let style = if is_focused {
        theme.get(stoat_state::theme::scope::UI_BORDER_FOCUSED)
    } else {
        theme.get(stoat_state::theme::scope::UI_BORDER_INACTIVE)
    };
    crate::render::chrome::vline(buf, area.x, area.y, area.height, style, scene);
    true
}

/// Paint an open dock as a framed panel over the panes.
///
/// Returns whether it painted, which it does unless its area is empty.
pub(crate) fn render_dock_open(
    dock: &DockPanel,
    is_focused: bool,
    ctx: PaneCtx<'_>,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) -> bool {
    let area = dock.area;
    if area.width == 0 || area.height == 0 {
        return false;
    }
    let theme = frame.theme;
    let border_style = if is_focused {
        theme.get(stoat_state::theme::scope::UI_BORDER_FOCUSED)
    } else {
        theme.get(stoat_state::theme::scope::UI_BORDER_INACTIVE)
    };

    // The dock holds an editor, so it clears to the editor surface as a pane
    // does, not to the window ground.
    crate::render::clear_surface(area, buf, theme);
    let inner = crate::render::chrome::modal_frame(buf, area, None, border_style, theme, scene);

    let PaneCtx { editors, .. } = ctx;

    if let View::Editor(editor_id) = &dock.view
        && let Some(editor) = editors.get_mut(*editor_id)
    {
        render_editor(
            editor,
            inner,
            border_style,
            theme,
            Some(frame.chrome),
            buf,
            is_focused,
        );
    }
    true
}
