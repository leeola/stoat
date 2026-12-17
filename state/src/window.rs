//! The windows one stoat process paints, in the order the screen shows them.
//!
//! The main window is the terminal stoat runs in. Every other window is an
//! Extended Window with a layout of its own.

use crate::{pane::PaneId, surface::Surface, workspace::LayoutSlot};
use std::mem;

/// The id a window carries on the wire.
///
/// Ids are never reused within a process, so a message about a closed window
/// cannot reach a window opened after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WindowId(pub u32);

/// The id of the main window, the terminal stoat runs in.
pub const MAIN_WINDOW: WindowId = WindowId(0);

/// The name of the main window, which [`Windows::default_name`] never hands out.
pub const MAIN_WINDOW_NAME: &str = "main";

/// One window of the process and the surface it keeps while another is seated.
pub struct Window {
    pub id: WindowId,
    pub name: String,
    /// The window's surface while another window is seated.
    ///
    /// While this window is seated its surface lives in
    /// [`crate::Stoat::surface`], and this one is empty.
    pub surface: Surface,
}

impl Window {
    /// Which of a workspace's layouts this window shows.
    pub fn slot(&self) -> LayoutSlot {
        match self.id == MAIN_WINDOW {
            true => LayoutSlot::Main,
            false => LayoutSlot::Window(self.name.clone()),
        }
    }
}

/// A pane of one window's layout.
///
/// A [`PaneId`] is a key of one layout's own map, so two windows hold equal
/// ids, and only the pair says which pane is meant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaneRef {
    pub window: WindowId,
    pub pane: PaneId,
}

/// The registry of the process's windows, in Window order.
///
/// Window order is the position in the list, which the screen shows 1-based.
/// The main window opens first and never closes. Any window can take any
/// position through [`Self::set_order`], so the main window is found by its
/// id and never by its position.
///
/// Every window id comes from the registry, so one id never identifies two
/// windows.
pub struct Windows {
    list: Vec<Window>,
    /// The window that holds the process's one focused pane.
    pub focused: WindowId,
    /// The window whose surface and layout the process state has swapped in.
    pub seated: WindowId,
    next_id: u32,
}

impl Windows {
    /// A registry holding the main window alone, seated and focused.
    pub fn new() -> Self {
        Self {
            list: vec![Window {
                id: MAIN_WINDOW,
                name: MAIN_WINDOW_NAME.to_owned(),
                surface: Surface::default(),
            }],
            focused: MAIN_WINDOW,
            seated: MAIN_WINDOW,
            next_id: 1,
        }
    }

    /// Adds a window named `name` last in Window order.
    pub fn open(&mut self, name: String) -> WindowId {
        let id = WindowId(self.reserve_id());
        self.list.push(Window {
            id,
            name,
            surface: Surface::default(),
        });
        id
    }

    /// Removes the window `id` and returns it.
    ///
    /// Returns `None` for the main window, which never closes, and for an id
    /// the registry does not hold. [`Self::focused`] and [`Self::seated`] are
    /// left to the caller, which moves them off the closed window.
    pub fn close(&mut self, id: WindowId) -> Option<Window> {
        if id == MAIN_WINDOW {
            return None;
        }
        let index = self.index_of(id)?;
        Some(self.list.remove(index))
    }

    /// Renames the window `id` to `name` and returns the name it had.
    ///
    /// Returns `None` and changes nothing for the main window, for an id the
    /// registry does not hold, and when another window has `name`. The main
    /// window's name is the fixed key its layout and docks are kept under, so
    /// it does not change.
    pub fn rename(&mut self, id: WindowId, name: String) -> Option<String> {
        let taken = self.by_name(&name).is_some_and(|other| other != id);
        if id == MAIN_WINDOW || taken {
            return None;
        }

        let window = self.get_mut(id)?;
        Some(mem::replace(&mut window.name, name))
    }

    /// Puts the window `id` at the 1-based Window order `order`, and the
    /// windows between its old and new places shift by one.
    ///
    /// Returns `false` and leaves the order as it was for an order of 0, an
    /// order past the last window, and an id the registry does not hold.
    pub fn set_order(&mut self, id: WindowId, order: usize) -> bool {
        if order == 0 || order > self.list.len() {
            return false;
        }
        let Some(from) = self.index_of(id) else {
            return false;
        };

        let window = self.list.remove(from);
        self.list.insert(order - 1, window);
        true
    }

    pub fn get(&self, id: WindowId) -> Option<&Window> {
        self.list.iter().find(|window| window.id == id)
    }

    pub fn get_mut(&mut self, id: WindowId) -> Option<&mut Window> {
        self.list.iter_mut().find(|window| window.id == id)
    }

    /// The windows in Window order.
    pub fn iter(&self) -> impl Iterator<Item = &Window> {
        self.list.iter()
    }

    /// The ids of the Extended Windows, every window but the main one, in
    /// Window order.
    pub fn extended_ids(&self) -> Vec<WindowId> {
        self.list
            .iter()
            .filter(|window| window.id != MAIN_WINDOW)
            .map(|window| window.id)
            .collect()
    }

    pub fn len(&self) -> usize {
        self.list.len()
    }

    /// Whether the registry holds no window, which never happens since the
    /// main window never closes.
    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// The window's 1-based position in Window order, the number the screen
    /// shows for it.
    pub fn order_of(&self, id: WindowId) -> Option<usize> {
        self.index_of(id).map(|index| index + 1)
    }

    pub fn by_name(&self, name: &str) -> Option<WindowId> {
        self.list
            .iter()
            .find(|window| window.name == name)
            .map(|window| window.id)
    }

    /// The window after `id` in Window order, or `None` at the end, since the
    /// order does not wrap.
    pub fn next(&self, id: WindowId) -> Option<WindowId> {
        let index = self.index_of(id)?;
        self.list.get(index + 1).map(|window| window.id)
    }

    /// The window before `id` in Window order, or `None` at the first window,
    /// since the order does not wrap.
    pub fn prev(&self, id: WindowId) -> Option<WindowId> {
        let index = self.index_of(id)?.checked_sub(1)?;
        self.list.get(index).map(|window| window.id)
    }

    /// The name a window opened without one takes.
    ///
    /// It is `w<n>` for the lowest n from 2 that no open window has. The count
    /// starts at 2 because the main window opens as window 1.
    pub fn default_name(&self) -> String {
        let mut n = 2;
        loop {
            let name = format!("w{n}");
            if self.by_name(&name).is_none() {
                return name;
            }
            n += 1;
        }
    }

    /// The id [`Self::reserve_id`] hands out next.
    ///
    /// A change that may still be refused, such as a detach the pane tree
    /// turns down, reads its id here and reserves it only once it lands, so
    /// a refusal consumes no id.
    pub fn upcoming_id(&self) -> u32 {
        self.next_id
    }

    /// Takes the next id from the process's one window id sequence.
    pub fn reserve_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn index_of(&self, id: WindowId) -> Option<usize> {
        self.list.iter().position(|window| window.id == id)
    }
}

impl Default for Windows {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{MAIN_WINDOW, WindowId, Windows};

    fn with_windows<const N: usize>(names: [&str; N]) -> (Windows, [WindowId; N]) {
        let mut windows = Windows::new();
        let ids = names.map(|name| windows.open(name.to_owned()));
        (windows, ids)
    }

    #[test]
    fn default_names_take_the_lowest_unused_number() {
        let mut windows = Windows::new();
        let mut open_default = || {
            let name = windows.default_name();
            windows.open(name)
        };
        let [_, second, _] = [open_default(), open_default(), open_default()];
        windows.close(second);

        assert_eq!(
            (
                windows
                    .iter()
                    .map(|window| window.name.as_str())
                    .collect::<Vec<_>>(),
                windows.default_name(),
            ),
            (vec!["main", "w2", "w4"], "w3".to_owned()),
        );
    }

    #[test]
    fn order_follows_the_list_and_a_close_shifts_it() {
        let (mut windows, [a, b, c]) = with_windows(["a", "b", "c"]);
        windows.close(b);

        assert_eq!(
            (
                [
                    windows.order_of(a),
                    windows.order_of(b),
                    windows.order_of(c)
                ],
                windows.extended_ids(),
            ),
            ([Some(2), None, Some(3)], vec![a, c]),
        );
    }

    #[test]
    fn next_and_prev_stop_at_the_ends() {
        let (windows, [a]) = with_windows(["a"]);

        assert_eq!(
            [
                windows.prev(MAIN_WINDOW),
                windows.next(MAIN_WINDOW),
                windows.next(a),
                windows.prev(a),
            ],
            [None, Some(a), None, Some(MAIN_WINDOW)],
        );
    }

    /// A window's own name is in use by no other window, so a rename to it
    /// answers that name.
    #[test]
    fn rename_answers_the_previous_name_and_refuses_main_and_a_name_in_use() {
        let (mut windows, [a, b]) = with_windows(["w2", "w3"]);

        assert_eq!(
            (
                [
                    windows.rename(a, "left".into()),
                    windows.rename(MAIN_WINDOW, "x".into()),
                    windows.rename(b, "left".into()),
                    windows.rename(b, "main".into()),
                    windows.rename(b, "w3".into()),
                    windows.rename(WindowId(99), "y".into()),
                ],
                windows
                    .iter()
                    .map(|window| window.name.as_str())
                    .collect::<Vec<_>>(),
            ),
            (
                [
                    Some("w2".to_owned()),
                    None,
                    None,
                    None,
                    Some("w3".to_owned()),
                    None
                ],
                vec!["main", "left", "w3"],
            ),
        );
    }

    #[test]
    fn set_order_places_a_window_and_shifts_the_ones_between() {
        let (mut windows, [a, b, c]) = with_windows(["a", "b", "c"]);

        assert_eq!(
            (
                [
                    windows.set_order(c, 1),
                    windows.set_order(MAIN_WINDOW, 4),
                    windows.set_order(a, 0),
                    windows.set_order(a, 5),
                    windows.set_order(WindowId(99), 1),
                ],
                windows.iter().map(|window| window.id).collect::<Vec<_>>(),
            ),
            (
                [true, true, false, false, false],
                vec![c, a, b, MAIN_WINDOW]
            ),
        );
    }

    #[test]
    fn the_main_window_does_not_close() {
        let mut windows = Windows::new();

        assert_eq!(
            (windows.close(MAIN_WINDOW).is_none(), windows.len()),
            (true, 1)
        );
    }
}
