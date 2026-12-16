use crate::{
    apc_emit,
    app::{Stoat, UpdateEffect},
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
