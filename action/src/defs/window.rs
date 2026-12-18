use crate::{
    Action, ActionDef, ActionKind, ActionPriority, ParamDef, ParamKind, ValueSource,
    action::{define_action, define_action_def},
};
use std::any::Any;

const NEW_WINDOW_PARAMS: &[ParamDef] = &[ParamDef {
    name: "name",
    kind: ParamKind::String,
    value_source: ValueSource::None,
    required: false,
    description: "name of the window; omitted takes the next free w<n>",
}];

define_action_def!(
    NewWindowDef,
    "NewWindow",
    ActionKind::NewWindow,
    "open a new window",
    "Open another OS window of this stoat process, holding one empty pane. \
     It needs stoat to run under stoatty. With no name the window is called \
     w2, w3 and so on.",
    ActionPriority::Common,
    command_name = "window-new",
    params = NEW_WINDOW_PARAMS
);

#[derive(Debug)]
pub struct NewWindow {
    pub name: Option<String>,
}

impl NewWindow {
    pub const DEF: &NewWindowDef = &NewWindowDef;
}

impl Action for NewWindow {
    fn def(&self) -> &'static dyn ActionDef {
        Self::DEF
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

define_action!(
    CloseWindowDef,
    CloseWindow,
    "CloseWindow",
    ActionKind::CloseWindow,
    "close the focused window",
    "Close the OS window that holds the focus. The main window does not \
     close this way. Quitting stoat closes it.",
    ActionPriority::Common,
    command_name = "window-close"
);

const RENAME_WINDOW_PARAMS: &[ParamDef] = &[ParamDef {
    name: "name",
    kind: ParamKind::String,
    value_source: ValueSource::None,
    required: true,
    description: "new name of this window",
}];

define_action_def!(
    RenameWindowDef,
    "RenameWindow",
    ActionKind::RenameWindow,
    "rename this window",
    "Give this OS window, the one that takes the keys, another name. The \
     name shows in the window's chip in the bar, and each session keeps its \
     layout for the window under it. The main window keeps the name main, \
     and a name another window has is refused.",
    ActionPriority::Common,
    command_name = "window-name",
    params = RENAME_WINDOW_PARAMS
);

#[derive(Debug)]
pub struct RenameWindow {
    pub name: String,
}

impl RenameWindow {
    pub const DEF: &RenameWindowDef = &RenameWindowDef;
}

impl Action for RenameWindow {
    fn def(&self) -> &'static dyn ActionDef {
        Self::DEF
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

const SET_WINDOW_ORDER_PARAMS: &[ParamDef] = &[ParamDef {
    name: "order",
    kind: ParamKind::Number,
    value_source: ValueSource::None,
    required: true,
    description: "1-based position in Window order.",
}];

define_action_def!(
    SetWindowOrderDef,
    "SetWindowOrder",
    ActionKind::SetWindowOrder,
    "set this window's order",
    "Put this OS window, the one that takes the keys, at the given 1-based \
     position among the windows. The position is the W number in each \
     window's bar, and it orders the Pane Numbers and which window is next \
     or previous. A position past the last window is reported in the status \
     line and changes nothing.",
    ActionPriority::Common,
    command_name = "window-order",
    params = SET_WINDOW_ORDER_PARAMS
);

#[derive(Debug)]
pub struct SetWindowOrder {
    pub order: usize,
}

impl SetWindowOrder {
    pub const DEF: &SetWindowOrderDef = &SetWindowOrderDef;
}

impl Action for SetWindowOrder {
    fn def(&self) -> &'static dyn ActionDef {
        Self::DEF
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

define_action!(
    SendPaneNextWindowDef,
    SendPaneNextWindow,
    "SendPaneNextWindow",
    ActionKind::SendPaneNextWindow,
    "send pane to the next window",
    "Move the focused pane, with its buffer, cursor and history, to the \
     window after this one in Window order. The focus follows it. The last \
     window has no next window.",
    ActionPriority::Common,
    command_name = "pane-send-next"
);

define_action!(
    SendPanePrevWindowDef,
    SendPanePrevWindow,
    "SendPanePrevWindow",
    ActionKind::SendPanePrevWindow,
    "send pane to the previous window",
    "Move the focused pane, with its buffer, cursor and history, to the \
     window before this one in Window order. The focus follows it. The first \
     window has no previous window.",
    ActionPriority::Common,
    command_name = "pane-send-prev"
);

define_action!(
    TogglePaneGlobalDef,
    TogglePaneGlobal,
    "TogglePaneGlobal",
    ActionKind::TogglePaneGlobal,
    "make pane global or hand it back",
    "Lift the focused terminal, image or label pane out of its session into \
     the window's global column, where it stays while sessions switch, or \
     hand the focused Global Pane back to the session on screen. Other pane \
     kinds and floating panes stay in their session.",
    ActionPriority::Common,
    command_name = "pane-global"
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_window_def_metadata() {
        assert_eq!(
            (
                NewWindow { name: None }.kind(),
                NewWindow::DEF.name(),
                NewWindow::DEF.params().len(),
                NewWindow::DEF.command_name(),
            ),
            (ActionKind::NewWindow, "NewWindow", 1, Some("window-new")),
        );
    }

    #[test]
    fn close_window_def_metadata() {
        assert_eq!(
            (
                CloseWindow.kind(),
                CloseWindow::DEF.name(),
                CloseWindow::DEF.params().len(),
                CloseWindow::DEF.command_name(),
            ),
            (
                ActionKind::CloseWindow,
                "CloseWindow",
                0,
                Some("window-close")
            ),
        );
    }

    #[test]
    fn rename_window_def_metadata() {
        assert_eq!(
            (
                RenameWindow {
                    name: String::new()
                }
                .kind(),
                RenameWindow::DEF.name(),
                RenameWindow::DEF.params().len(),
                RenameWindow::DEF.command_name(),
            ),
            (
                ActionKind::RenameWindow,
                "RenameWindow",
                1,
                Some("window-name")
            ),
        );
    }

    #[test]
    fn set_window_order_def_metadata() {
        assert_eq!(
            (
                SetWindowOrder { order: 1 }.kind(),
                SetWindowOrder::DEF.name(),
                SetWindowOrder::DEF.params().len(),
                SetWindowOrder::DEF.command_name(),
            ),
            (
                ActionKind::SetWindowOrder,
                "SetWindowOrder",
                1,
                Some("window-order")
            ),
        );
    }

    #[test]
    fn send_pane_window_defs_metadata() {
        assert_eq!(
            [
                (
                    SendPaneNextWindow.kind(),
                    SendPaneNextWindow::DEF.name(),
                    SendPaneNextWindow::DEF.params().len(),
                    SendPaneNextWindow::DEF.command_name(),
                ),
                (
                    SendPanePrevWindow.kind(),
                    SendPanePrevWindow::DEF.name(),
                    SendPanePrevWindow::DEF.params().len(),
                    SendPanePrevWindow::DEF.command_name(),
                ),
            ],
            [
                (
                    ActionKind::SendPaneNextWindow,
                    "SendPaneNextWindow",
                    0,
                    Some("pane-send-next")
                ),
                (
                    ActionKind::SendPanePrevWindow,
                    "SendPanePrevWindow",
                    0,
                    Some("pane-send-prev")
                ),
            ],
        );
    }
}
