use crate::{ActionKind, ActionPriority, action::define_action};

define_action!(
    ConflictDef,
    Conflict,
    "Conflict",
    ActionKind::Conflict,
    "resolve merge conflicts in a three-way view",
    "Open the current merge, rebase, or cherry-pick's conflicted files in a \
     three-column view of ours, an editable result, and theirs, built from the \
     on-disk index stages. From a changes view or the per-file diff it closes \
     that view first. Re-dispatch to close the view and return to the plain \
     file.",
    ActionPriority::Common,
    command_name = "conflict"
);

define_action!(
    CloseConflictDef,
    CloseConflict,
    "CloseConflict",
    ActionKind::CloseConflict,
    "close the conflict resolve view",
    "Close the three-way conflict view and return its pane to the plain file. \
     Any unwritten resolution in the center is discarded; the working file \
     and index stay untouched until an explicit apply."
);

define_action!(
    ConflictPickOursDef,
    ConflictPickOurs,
    "ConflictPickOurs",
    ActionKind::ConflictPickOurs,
    "resolve the current chunk by taking ours",
    "Replace the conflict chunk under the cursor with its whole ours side. \
     Re-picking a chunk already hand-edited to text no pick produces first \
     warns, then overwrites on an immediate repeat.",
    ActionPriority::Rare
);

define_action!(
    ConflictPickTheirsDef,
    ConflictPickTheirs,
    "ConflictPickTheirs",
    ActionKind::ConflictPickTheirs,
    "resolve the current chunk by taking theirs",
    "Replace the conflict chunk under the cursor with its whole theirs side. \
     Re-picking a chunk already hand-edited to text no pick produces first \
     warns, then overwrites on an immediate repeat.",
    ActionPriority::Rare
);

define_action!(
    ConflictPickBothDef,
    ConflictPickBoth,
    "ConflictPickBoth",
    ActionKind::ConflictPickBoth,
    "resolve the current chunk by taking both sides",
    "Replace the conflict chunk under the cursor with both sides, ours before \
     theirs on each row. Re-picking a chunk already hand-edited to text no pick \
     produces first warns, then overwrites on an immediate repeat.",
    ActionPriority::Rare
);

define_action!(
    ConflictPickOursLineDef,
    ConflictPickOursLine,
    "ConflictPickOursLine",
    ActionKind::ConflictPickOursLine,
    "toggle the ours line at the cursor into the resolution",
    "Toggle the ours line aligned with the cursor row in or out of the conflict \
     chunk's resolution, leaving the other rows as they are. On a line that only \
     theirs has, leave the line out. In a hand-edited chunk, insert the aligned \
     ours line above the cursor instead.",
    ActionPriority::Rare
);

define_action!(
    ConflictPickTheirsLineDef,
    ConflictPickTheirsLine,
    "ConflictPickTheirsLine",
    ActionKind::ConflictPickTheirsLine,
    "toggle the theirs line at the cursor into the resolution",
    "Toggle the theirs line aligned with the cursor row in or out of the \
     conflict chunk's resolution, leaving the other rows as they are. On a line \
     that only ours has, leave the line out. In a hand-edited chunk, insert the \
     aligned theirs line above the cursor instead.",
    ActionPriority::Rare
);

define_action!(
    ConflictResetChunkDef,
    ConflictResetChunk,
    "ConflictResetChunk",
    ActionKind::ConflictResetChunk,
    "reset the current chunk to its conflict markers",
    "Restore the conflict chunk under the cursor to its raw marker block, \
     discarding any pick or hand edit in that region.",
    ActionPriority::Rare
);

define_action!(
    ConflictNextChunkDef,
    ConflictNextChunk,
    "ConflictNextChunk",
    ActionKind::ConflictNextChunk,
    "move to the next conflict chunk",
    "Land the cursor on the start of the next conflict chunk below it. Stops \
     at the last chunk without wrapping.",
    ActionPriority::Rare
);

define_action!(
    ConflictPrevChunkDef,
    ConflictPrevChunk,
    "ConflictPrevChunk",
    ActionKind::ConflictPrevChunk,
    "move to the previous conflict chunk",
    "Land the cursor on the start of the previous conflict chunk above it. \
     Stops at the first chunk without wrapping.",
    ActionPriority::Rare
);

define_action!(
    ConflictNextFileDef,
    ConflictNextFile,
    "ConflictNextFile",
    ActionKind::ConflictNextFile,
    "move to the next conflicted file",
    "Show the next conflicted file in the resolve view. In-progress picks on \
     the current file are kept so returning restores them. Stops at the last \
     file without wrapping.",
    ActionPriority::Rare
);

define_action!(
    ConflictPrevFileDef,
    ConflictPrevFile,
    "ConflictPrevFile",
    ActionKind::ConflictPrevFile,
    "move to the previous conflicted file",
    "Show the previous conflicted file in the resolve view. In-progress picks \
     on the current file are kept so returning restores them. Stops at the \
     first file without wrapping.",
    ActionPriority::Rare
);

define_action!(
    ConflictApplyDef,
    ConflictApply,
    "ConflictApply",
    ActionKind::ConflictApply,
    "write the resolved file and mark it resolved",
    "Write the current file's center result to the working tree. When every \
     chunk is resolved, also mark it resolved in the index and advance to the \
     next unresolved file or close the view when all are done. A file with raw \
     conflict markers still writes, but is not marked resolved.",
    ActionPriority::Rare
);
