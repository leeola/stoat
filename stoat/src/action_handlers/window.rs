use crate::{
    apc_emit,
    app::{Stoat, UpdateEffect},
    window::MAIN_WINDOW,
};

/// Open an Extended Window named `name`, or the next free `w<n>` without one.
///
/// Refused with a status message unless stoatty can give the window a screen
/// of its own, and when another window has the name. The new window's terminal
/// takes the theme's default colors.
pub(super) fn new_window(stoat: &mut Stoat, name: Option<&str>) -> UpdateEffect {
    if !stoat.extended_windows_on() {
        stoat.set_status("needs stoatty");
        return UpdateEffect::Redraw;
    }

    let name = name.map_or_else(|| stoat.windows.default_name(), str::to_owned);
    if stoat.windows.by_name(&name).is_some() {
        stoat.set_status(format!("window {name} exists"));
        return UpdateEffect::Redraw;
    }

    stoat.open_window(name);
    apc_emit::emit_theme_default_colors(stoat);
    UpdateEffect::Redraw
}

/// Close the Extended Window that holds the focus, which hands the focus to
/// the main window.
///
/// Refused with a status message unless stoatty can give a window a screen of
/// its own, and while the main window holds the focus, since quitting stoat
/// is what closes the main window.
pub(super) fn close_window(stoat: &mut Stoat) -> UpdateEffect {
    if !stoat.extended_windows_on() {
        stoat.set_status("needs stoatty");
        return UpdateEffect::Redraw;
    }

    let focused = stoat.windows.focused;
    if focused == MAIN_WINDOW {
        stoat.set_status("the main window cannot close");
        return UpdateEffect::Redraw;
    }

    stoat.close_window(focused);
    UpdateEffect::Redraw
}

/// Rename the Extended Window that holds the focus to `name`, trimmed.
///
/// Refused with a status message unless stoatty can give a window a screen of
/// its own, for a name that trims to nothing, while the main window holds the
/// focus, and for a name in use. The main window keeps `main`, the fixed key
/// its layout and docks are kept under. A name is in use while a window has
/// it or while a loaded workspace parks a layout under it, since that layout
/// belongs to the window of that name. A rename to the window's own name
/// changes nothing and reports nothing.
pub(super) fn rename_window(stoat: &mut Stoat, name: &str) -> UpdateEffect {
    if !stoat.extended_windows_on() {
        stoat.set_status("needs stoatty");
        return UpdateEffect::Redraw;
    }

    let name = name.trim();
    if name.is_empty() {
        stoat.set_status("window name is empty");
        return UpdateEffect::Redraw;
    }

    let focused = stoat.windows.focused;
    if focused == MAIN_WINDOW {
        stoat.set_status("the main window keeps its name");
        return UpdateEffect::Redraw;
    }
    if stoat.windows.by_name(name) == Some(focused) {
        return UpdateEffect::Redraw;
    }

    let parked = stoat
        .workspaces
        .values()
        .any(|ws| ws.window_layouts.contains_key(name));
    if stoat.windows.by_name(name).is_some() || parked {
        stoat.set_status(format!("window {name} exists"));
        return UpdateEffect::Redraw;
    }

    stoat.rename_window(focused, name.to_owned());
    stoat.save_windows_state();
    UpdateEffect::Redraw
}

/// Put the window that holds the focus at position `order` of Window order.
///
/// Refused with a status message unless stoatty can give a window a screen of
/// its own, and for an order of 0 or past the last window. The order the
/// window already has changes nothing and reports nothing.
pub(super) fn set_window_order(stoat: &mut Stoat, order: usize) -> UpdateEffect {
    if !stoat.extended_windows_on() {
        stoat.set_status("needs stoatty");
        return UpdateEffect::Redraw;
    }

    if order == 0 || order > stoat.windows.len() {
        stoat.set_status(format!("no window order {order}"));
        return UpdateEffect::Redraw;
    }

    let focused = stoat.windows.focused;
    if stoat.windows.order_of(focused) == Some(order) {
        return UpdateEffect::Redraw;
    }

    stoat.windows.set_order(focused, order);
    stoat.save_windows_state();
    UpdateEffect::Redraw
}
