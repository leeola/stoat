use crate::{ActionKind, ActionPriority, action::define_action};

define_action!(
    SpawnClaudeDef,
    SpawnClaude,
    "SpawnClaude",
    ActionKind::SpawnClaude,
    "spawn claude",
    "Launch a Claude agent session in the focused pane.",
    ActionPriority::Common,
    command_name = "claude"
);
