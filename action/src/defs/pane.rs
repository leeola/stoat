use crate::{
    Action, ActionDef, ActionKind, ActionPriority, ParamDef, ParamKind, ValueSource,
    action::{define_action, define_action_def},
};
use std::any::Any;

define_action!(
    SplitRightDef,
    SplitRight,
    "SplitRight",
    ActionKind::SplitRight,
    "split pane right",
    "Split the focused pane vertically, creating a new pane to the right.",
    ActionPriority::Common
);
define_action!(
    SplitDownDef,
    SplitDown,
    "SplitDown",
    ActionKind::SplitDown,
    "split pane down",
    "Split the focused pane horizontally, creating a new pane below.",
    ActionPriority::Common
);
define_action!(
    SplitNewRightDef,
    SplitNewRight,
    "SplitNewRight",
    ActionKind::SplitNewRight,
    "split pane right with new buffer",
    "Split the focused pane vertically, opening a new empty scratch buffer in the new pane.",
    ActionPriority::Common
);
define_action!(
    SplitNewDownDef,
    SplitNewDown,
    "SplitNewDown",
    ActionKind::SplitNewDown,
    "split pane down with new buffer",
    "Split the focused pane horizontally, opening a new empty scratch buffer in the new pane.",
    ActionPriority::Common
);
define_action!(
    FocusLeftDef,
    FocusLeft,
    "FocusLeft",
    ActionKind::FocusLeft,
    "focus pane left",
    "Move focus to the pane to the left of the current pane."
);
define_action!(
    FocusRightDef,
    FocusRight,
    "FocusRight",
    ActionKind::FocusRight,
    "focus pane right",
    "Move focus to the pane to the right of the current pane."
);
define_action!(
    FocusUpDef,
    FocusUp,
    "FocusUp",
    ActionKind::FocusUp,
    "focus pane up",
    "Move focus to the pane above the current pane."
);
define_action!(
    FocusDownDef,
    FocusDown,
    "FocusDown",
    ActionKind::FocusDown,
    "focus pane down",
    "Move focus to the pane below the current pane."
);
define_action!(
    FocusNextDef,
    FocusNext,
    "FocusNext",
    ActionKind::FocusNext,
    "focus next pane",
    "Move focus to the next pane in traversal order, wrapping around."
);
define_action!(
    FocusPrevDef,
    FocusPrev,
    "FocusPrev",
    ActionKind::FocusPrev,
    "focus previous pane",
    "Move focus to the previous pane in traversal order, wrapping around."
);
define_action!(
    MovePaneLeftDef,
    MovePaneLeft,
    "MovePaneLeft",
    ActionKind::MovePaneLeft,
    "move the pane left",
    "Swap the focused pane's content with the pane to its left, following it \
     there. Pane numbers and layout stay put; only the content moves. Reports \
     when there is no pane in that direction."
);
define_action!(
    MovePaneDownDef,
    MovePaneDown,
    "MovePaneDown",
    ActionKind::MovePaneDown,
    "move the pane down",
    "Swap the focused pane's content with the pane below it, following it \
     there. Pane numbers and layout stay put; only the content moves. Reports \
     when there is no pane in that direction."
);
define_action!(
    MovePaneUpDef,
    MovePaneUp,
    "MovePaneUp",
    ActionKind::MovePaneUp,
    "move the pane up",
    "Swap the focused pane's content with the pane above it, following it \
     there. Pane numbers and layout stay put; only the content moves. Reports \
     when there is no pane in that direction."
);
define_action!(
    MovePaneRightDef,
    MovePaneRight,
    "MovePaneRight",
    ActionKind::MovePaneRight,
    "move the pane right",
    "Swap the focused pane's content with the pane to its right, following it \
     there. Pane numbers and layout stay put; only the content moves. Reports \
     when there is no pane in that direction."
);
define_action!(
    MovePaneNextDef,
    MovePaneNext,
    "MovePaneNext",
    ActionKind::MovePaneNext,
    "swap the pane with the next one",
    "Swap the focused pane's content with the next pane in traversal order, \
     wrapping around, and follow it there. Pane numbers and layout stay put; \
     only the content moves. Reports when there is no other pane."
);
define_action!(
    MovePanePrevDef,
    MovePanePrev,
    "MovePanePrev",
    ActionKind::MovePanePrev,
    "swap the pane with the previous one",
    "Swap the focused pane's content with the previous pane in traversal order, \
     wrapping around, and follow it there. Pane numbers and layout stay put; \
     only the content moves. Reports when there is no other pane."
);
define_action!(
    DetachPaneDef,
    DetachPane,
    "DetachPane",
    ActionKind::DetachPane,
    "detach pane into a window",
    "Open an Extended Window and move the focused pane into it with its buffer, cursor and history. Requires stoatty; a layout's last split pane and a floating pane do not detach."
);
define_action!(
    ReattachPaneDef,
    ReattachPane,
    "ReattachPane",
    ActionKind::ReattachPane,
    "move pane to the main window",
    "Move the focused pane from an Extended Window to the main window's layout. The window it leaves stays open and shows an empty pane once its last pane is gone."
);
define_action!(
    FloatToggleDef,
    FloatToggle,
    "FloatToggle",
    ActionKind::FloatToggle,
    "float or dock the pane",
    "Float the focused split pane over the layout on a plate, or dock the focused floating \
     pane back into the split layout beside the split focus. The last split pane does not \
     float."
);

const FOCUS_PANE_PARAMS: &[ParamDef] = &[ParamDef {
    name: "index",
    kind: ParamKind::Number,
    value_source: ValueSource::None,
    required: true,
    description: "1-based Pane Number, counted through the windows in Window order. 10 \
                  addresses the pane displayed as 0.",
}];

define_action_def!(
    FocusPaneDef,
    "FocusPane",
    ActionKind::FocusPane,
    "focus pane by number",
    "Move focus to the pane with the given 1-based Pane Number, the number its Pane Picker badge shows. Numbers run through the windows in Window order: each window's split panes in layout order and then its floats, and the main window's active tab only. Focusing a pane in another window raises that window. A number no pane has leaves focus unchanged and reports it.",
    ActionPriority::Rare,
    params = FOCUS_PANE_PARAMS
);

#[derive(Debug)]
pub struct FocusPane {
    pub index: usize,
}

impl FocusPane {
    pub const DEF: &FocusPaneDef = &FocusPaneDef;
}

impl Action for FocusPane {
    fn def(&self) -> &'static dyn ActionDef {
        Self::DEF
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

define_action!(
    ClosePaneDef,
    ClosePane,
    "ClosePane",
    ActionKind::ClosePane,
    "close pane",
    "Close the focused pane. Refuses if it is the last remaining pane."
);
define_action!(
    CloseOtherPanesDef,
    CloseOtherPanes,
    "CloseOtherPanes",
    ActionKind::CloseOtherPanes,
    "close other panes",
    "Close every split pane except the focused one. No-op when the focused pane is the only one."
);
define_action!(
    TogglePaneWidenDef,
    TogglePaneWiden,
    "TogglePaneWiden",
    ActionKind::TogglePaneWiden,
    "toggle pane widen",
    "Horizontally expand the focused pane to full workspace width when neighboring pane edges align, and restore it when already widened or when focus leaves.",
    ActionPriority::Normal,
    command_name = "widen"
);

define_action!(
    ToggleDockRightDef,
    ToggleDockRight,
    "ToggleDockRight",
    ActionKind::ToggleDockRight,
    "toggle right dock",
    "Cycle the right dock panel through visible, minimized, and hidden states.",
    ActionPriority::Rare,
    command_name = "dock-right"
);

define_action!(
    ToggleDockLeftDef,
    ToggleDockLeft,
    "ToggleDockLeft",
    ActionKind::ToggleDockLeft,
    "toggle left dock",
    "Cycle the left dock panel through visible, minimized, and hidden states.",
    ActionPriority::Rare,
    command_name = "dock-left"
);

define_action!(
    OpenPaneFinderDef,
    OpenPaneFinder,
    "OpenPaneFinder",
    ActionKind::OpenPaneFinder,
    "open the pane finder",
    "Open a modal that lists every view the workspace holds, with where each \
     shows. The views are the open buffers, run panes, terminals, agent panes, \
     commits lists, changes views, and image panes. Enter opens a buffer in the \
     focused pane, or moves focus to the pane, tab, window, or dock that shows \
     the picked view, raising its window. A hidden terminal goes into the \
     focused pane. Esc cancels.",
    ActionPriority::Normal,
    command_name = "panes"
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Action;

    #[test]
    fn action_kinds() {
        assert_eq!(SplitRight.kind(), ActionKind::SplitRight);
        assert_eq!(SplitDown.kind(), ActionKind::SplitDown);
        assert_eq!(SplitNewRight.kind(), ActionKind::SplitNewRight);
        assert_eq!(SplitNewDown.kind(), ActionKind::SplitNewDown);
        assert_eq!(FocusLeft.kind(), ActionKind::FocusLeft);
        assert_eq!(FocusRight.kind(), ActionKind::FocusRight);
        assert_eq!(FocusUp.kind(), ActionKind::FocusUp);
        assert_eq!(FocusDown.kind(), ActionKind::FocusDown);
        assert_eq!(FocusNext.kind(), ActionKind::FocusNext);
        assert_eq!(FocusPrev.kind(), ActionKind::FocusPrev);
        assert_eq!(ClosePane.kind(), ActionKind::ClosePane);
        assert_eq!(CloseOtherPanes.kind(), ActionKind::CloseOtherPanes);
    }

    #[test]
    fn action_names() {
        assert_eq!(SplitRight.def().name(), "SplitRight");
        assert_eq!(ClosePane.def().name(), "ClosePane");
        assert_eq!(CloseOtherPanes.def().name(), "CloseOtherPanes");
    }

    #[test]
    fn downcast() {
        let action: Box<dyn Action> = Box::new(SplitRight);
        assert!(action.as_any().downcast_ref::<SplitRight>().is_some());
    }

    #[test]
    fn focus_pane_carries_index() {
        let action = FocusPane { index: 3 };
        assert_eq!(action.kind(), ActionKind::FocusPane);
        assert_eq!(action.def().name(), "FocusPane");
        assert_eq!(action.def().params().len(), 1);
        assert_eq!(action.def().params()[0].name, "index");

        let boxed: Box<dyn Action> = Box::new(FocusPane { index: 7 });
        let recovered = boxed
            .as_any()
            .downcast_ref::<FocusPane>()
            .expect("downcast");
        assert_eq!(recovered.index, 7);
    }
}
