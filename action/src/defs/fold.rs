use crate::{ActionKind, ActionPriority, action::define_action};

define_action!(
    ToggleFoldDef,
    ToggleFold,
    "ToggleFold",
    ActionKind::ToggleFold,
    "fold or unfold the range under the cursor",
    "Fold the innermost fold range around the focused editor's cursor, or \
     unfold the fold on the cursor's row. The fold ranges are the editor's \
     creases, such as a language server's folding ranges, and of those whose \
     rows hold the cursor's row, the one that starts latest folds. A cursor \
     the fold hides moves to its start, and a fold inside one that unfolds \
     stays folded. A fold also opens when a key takes a cursor or an edit \
     into its text. With no fold range at the cursor it sets a status that \
     says so.",
    ActionPriority::Common
);
