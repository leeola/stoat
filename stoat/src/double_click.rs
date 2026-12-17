//! A double click of the left button, told apart from two single clicks.
//!
//! Neither pointer transport reports a click count, so stoat counts presses
//! itself on the scheduler clock. Two left presses make a double click when
//! they land on the same cell no more than `mouse.double_click_interval` apart,
//! measured from press to press, and the first one put a cursor on the editor
//! and buffer offset that the second one lands on. A pair exactly the interval
//! apart counts. A second press over text that moved under the pointer, or
//! after a first press that a modal, a divider, or a Fold Button took, is a
//! plain click.
//!
//! The first press acts at once, as a single click does, so a double click is
//! a single click followed by the second press's action. A completed pair is
//! spent, so a third press starts a new pair. A key press, a wheel notch, a
//! press of another button, and a left drag to another cell each end a pending
//! pair.
//!
//! Presses are counted where they enter, never in the handlers they reach.
//! [`crate::button_repeat`] replays a held press straight into the handlers,
//! and a held left button that repeats must never read as a double click.

use crate::{
    app::{Click, PressSource, Stoat},
    button_repeat,
    editor_state::EditorId,
};
use crossterm::event::{MouseButton, MouseEventKind};
use std::time::Duration;
use stoatty_protocol::window_ipc::{MouseButton as IpcMouseButton, MouseKind};

pub const DEFAULT_INTERVAL: Duration = Duration::from_millis(500);

/// The Extended Window a gesture arrived in, `None` for the terminal's own
/// grid, and the cell it landed on there.
type PressCell = (Option<u32>, u16, u16);

/// What a pointer gesture does to a pending pair.
enum Gesture {
    LeftPress,
    LeftDrag,
    /// A press of another button, or a wheel notch, which ends the pair.
    Break,
}

/// Count a pointer gesture from a real entry toward a double click.
///
/// Every left press becomes the pending one. A left press on the pending
/// press's cell within the interval also sets [`Stoat::double_press`] for its
/// own routing, so [`landed`] can tell whether it completes the pair. A
/// release, a bare move, and a left drag inside the pressed cell change
/// nothing.
pub(crate) fn note_press(stoat: &mut Stoat, source: PressSource) {
    let Some((cell, gesture)) = classify(source) else {
        return;
    };

    match gesture {
        Gesture::LeftPress => {
            let now = stoat.executor.now();
            let interval = button_repeat::millis_or(
                stoat.settings.mouse_double_click_interval,
                DEFAULT_INTERVAL,
            );
            let pending = stoat.click.replace(Click {
                cell,
                at: now,
                placed: None,
            });
            stoat.double_press = pending
                .filter(|click| click.cell == cell && now.duration_since(click.at) <= interval)
                .and_then(|click| click.placed);
        },
        Gesture::LeftDrag => {
            if stoat.click.as_ref().is_some_and(|click| click.cell != cell) {
                stoat.click = None;
            }
        },
        Gesture::Break => {
            stoat.click = None;
            stoat.double_press = None;
        },
    }
}

/// Record that the press being routed put a cursor on `offset` of `editor`,
/// and answer whether that press completed a double click.
///
/// A press that completes a pair records no place, so the press after it
/// starts a new pair. Any other press becomes the first press of the next one.
pub(crate) fn landed(stoat: &mut Stoat, editor: EditorId, offset: usize) -> bool {
    if stoat.double_press.take() == Some((editor, offset)) {
        return true;
    }
    if let Some(click) = &mut stoat.click {
        click.placed = Some((editor, offset));
    }
    false
}

/// The cell a gesture lands on, and what the gesture does to a pending pair.
/// `None` for a gesture that leaves the pair alone.
fn classify(source: PressSource) -> Option<(PressCell, Gesture)> {
    match source {
        PressSource::Terminal(event) => {
            let gesture = match event.kind {
                MouseEventKind::Down(MouseButton::Left) => Gesture::LeftPress,
                MouseEventKind::Drag(MouseButton::Left) => Gesture::LeftDrag,
                MouseEventKind::Down(_)
                | MouseEventKind::ScrollUp
                | MouseEventKind::ScrollDown
                | MouseEventKind::ScrollLeft
                | MouseEventKind::ScrollRight => Gesture::Break,
                MouseEventKind::Up(_) | MouseEventKind::Drag(_) | MouseEventKind::Moved => {
                    return None;
                },
            };
            Some(((None, event.column, event.row), gesture))
        },
        PressSource::Window {
            window,
            kind,
            col,
            row,
            ..
        } => {
            let gesture = match kind {
                MouseKind::Press(IpcMouseButton::Left) => Gesture::LeftPress,
                MouseKind::Drag(IpcMouseButton::Left) => Gesture::LeftDrag,
                MouseKind::Press(_) | MouseKind::WheelUp | MouseKind::WheelDown => Gesture::Break,
                MouseKind::Release(_) | MouseKind::Drag(_) => return None,
            };
            Some(((Some(window), col, row), gesture))
        },
    }
}
