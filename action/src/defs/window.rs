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
}
