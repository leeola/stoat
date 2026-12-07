use crate::{ActionKind, ActionPriority, action::define_action};

define_action!(
    AddSelectionBelowDef,
    AddSelectionBelow,
    "AddSelectionBelow",
    ActionKind::AddSelectionBelow,
    "copy selection below",
    "Copy each selection's shape onto the next line below, preserving its width and direction. Lines too short to hold the selection's columns are skipped rather than clamped onto.",
    ActionPriority::Rare
);

define_action!(
    AddSelectionAboveDef,
    AddSelectionAbove,
    "AddSelectionAbove",
    ActionKind::AddSelectionAbove,
    "copy selection above",
    "Copy each selection's shape onto the next line above, preserving its width and direction. Lines too short to hold the selection's columns are skipped rather than clamped onto.",
    ActionPriority::Rare
);

define_action!(
    SplitSelectionOnNewlineDef,
    SplitSelectionOnNewline,
    "SplitSelectionOnNewline",
    ActionKind::SplitSelectionOnNewline,
    "split selections on newlines",
    "Split each multi-line selection at newline boundaries so every covered line becomes its own selection. Selections without newlines and empty selections are kept as-is.",
    ActionPriority::Rare
);

define_action!(
    AlignSelectionsDef,
    AlignSelections,
    "AlignSelections",
    ActionKind::AlignSelections,
    "align selections in column",
    "Insert spaces at the start of each selection so every selection's head sits in the same display column. Selections that span multiple display rows are rejected and the action is a no-op. When several selections live on the same line, the n-th selection on each line aligns with the n-th selection on every other line.",
    ActionPriority::Rare
);

define_action!(
    IncrementDef,
    Increment,
    "Increment",
    ActionKind::Increment,
    "increment the selected number",
    "Increment the number each selection covers by one, or by the count. The selection's whole text must be the number, so a selection holding anything else stays where it is and its neighbours still move. Reads decimal with no prefix, and base 2, 8, and 16 behind `0b`, `0o`, and `0x`. The written form survives: a leading zero keeps its width, hex keeps its case, and `_` separators go back where they were. A decimal goes negative where a radix literal stops at zero. A selection spelling no number is read as a date or a time instead, where a date counts in days and anything carrying a time counts in minutes. Select mode ends once an edit lands.",
    ActionPriority::Rare
);

define_action!(
    DecrementDef,
    Decrement,
    "Decrement",
    ActionKind::Decrement,
    "decrement the selected number",
    "Decrement the number each selection covers by one, or by the count. The selection's whole text must be the number, so a selection holding anything else stays where it is and its neighbours still move. Reads decimal with no prefix, and base 2, 8, and 16 behind `0b`, `0o`, and `0x`. The written form survives: a leading zero keeps its width, hex keeps its case, and `_` separators go back where they were. A decimal goes negative where a radix literal stops at zero. A selection spelling no number is read as a date or a time instead, where a date counts in days and anything carrying a time counts in minutes. Select mode ends once an edit lands.",
    ActionPriority::Rare
);

define_action!(
    DeleteSelectionDef,
    DeleteSelection,
    "DeleteSelection",
    ActionKind::DeleteSelection,
    "delete selected text",
    "Delete the contents of every non-empty selection and collapse each to a cursor at the deletion start. Cursor-only selections (empty ranges) are left as-is.",
    ActionPriority::Rare
);

define_action!(
    DeleteSelectionNoYankDef,
    DeleteSelectionNoYank,
    "DeleteSelectionNoYank",
    ActionKind::DeleteSelectionNoYank,
    "delete selected text without yanking",
    "Delete the contents of every non-empty selection and collapse each to a cursor at the deletion start, without copying the removed text to any register. Cursor-only selections (empty ranges) are left as-is.",
    ActionPriority::Rare
);

define_action!(
    ChangeSelectionDef,
    ChangeSelection,
    "ChangeSelection",
    ActionKind::ChangeSelection,
    "change selected text",
    "Yank and delete every non-empty selection, then, when every selection covered whole lines, open a fresh auto-indented line above the deletion so the following insert types on its own line. A partial-line selection is deleted in place. Pair with entering insert mode.",
    ActionPriority::Rare
);

define_action!(
    ChangeSelectionNoYankDef,
    ChangeSelectionNoYank,
    "ChangeSelectionNoYank",
    ActionKind::ChangeSelectionNoYank,
    "change selected text without yanking",
    "Delete every non-empty selection without copying the removed text to any register, then, when every selection covered whole lines, open a fresh auto-indented line above the deletion so the following insert types on its own line. A partial-line selection is deleted in place. Pair with entering insert mode.",
    ActionPriority::Rare
);

define_action!(
    UndoDef,
    Undo,
    "Undo",
    ActionKind::Undo,
    "undo last edit",
    "Reverse the most recent edit on the focused buffer. Repeat to walk further back through edit history; no-ops once history is empty. Anchor-based selections re-validate against the post-undo snapshot.",
    ActionPriority::Common
);

define_action!(
    EarlierDef,
    Earlier,
    "Earlier",
    ActionKind::Earlier,
    "go to the previous buffer state",
    "Take the buffer to the state it held before the newest one, in the order the states were made rather than up the undo history. A state undone away from and left behind by a later edit is reachable this way, where undo alone cannot return to it. Repeat, or give a count, to walk further back.",
    ActionPriority::Rare
);

define_action!(
    LaterDef,
    Later,
    "Later",
    ActionKind::Later,
    "go to the next buffer state",
    "Take the buffer to the state made after the current one, the counterpart of Earlier. Repeat, or give a count, to walk further forward. No-ops once the newest state is the one in hand.",
    ActionPriority::Rare
);

define_action!(
    RedoDef,
    Redo,
    "Redo",
    ActionKind::Redo,
    "redo last undone edit",
    "Re-apply the most recently undone edit on the focused buffer. Repeat to walk forward through the redo stack; no-ops once it is empty. Any new edit clears the redo stack per standard undo/redo semantics.",
    ActionPriority::Common
);

define_action!(
    CommitUndoCheckpointDef,
    CommitUndoCheckpoint,
    "CommitUndoCheckpoint",
    ActionKind::CommitUndoCheckpoint,
    "place undo checkpoint",
    "Break the focused buffer's undo history at the current position. Edits made before the press and edits made after it undo as two separate steps rather than one, which lets a long insert run be undone in pieces. Outside an insert run there is nothing pending to break and the press leaves later edits undoing as they would anyway.",
    ActionPriority::Rare
);

define_action!(
    IndentSelectionDef,
    IndentSelection,
    "IndentSelection",
    ActionKind::IndentSelection,
    "indent selected lines",
    "Insert a tab character at the start of every line covered by any selection. Multi-cursor scope: each distinct row receives the indent at most once.",
    ActionPriority::Rare
);

define_action!(
    UnindentSelectionDef,
    UnindentSelection,
    "UnindentSelection",
    ActionKind::UnindentSelection,
    "unindent selected lines",
    "Remove one indent level from the start of every line covered by any selection. Removes a leading tab if present, otherwise up to four leading spaces. Lines without leading whitespace are left untouched.",
    ActionPriority::Rare
);

define_action!(
    ToggleCommentsDef,
    ToggleComments,
    "ToggleComments",
    ActionKind::ToggleComments,
    "toggle line comments",
    "Comment or uncomment every line touched by any selection, skipping empty and whitespace-only ones. Buffers whose language declares no `line_comments` are a no-op. The set decides together rather than line by line: one line that is not already commented commits the whole set to commenting, so a mixed block converges instead of inverting. Commenting inserts the language's first token and a space at the shallowest line's indent, which keeps the block's relative indentation. Uncommenting removes from each line the longest of the language's tokens it starts with, so a rust doc comment gives up `///` rather than the `//` inside it, plus one space when every line has one.",
    ActionPriority::Rare
);

define_action!(
    ToggleLineCommentsDef,
    ToggleLineComments,
    "ToggleLineComments",
    ActionKind::ToggleLineComments,
    "toggle line comments only",
    "Like `ToggleComments`, but never chooses the block syntax for a language that has line tokens. A language with only block tokens still uses those, since it has nothing else to comment with.",
    ActionPriority::Rare
);

define_action!(
    ToggleBlockCommentsDef,
    ToggleBlockComments,
    "ToggleBlockComments",
    ActionKind::ToggleBlockComments,
    "toggle block comments only",
    "Wrap each line touched by any selection in the language's block-comment pair, or unwrap the lines already wrapped. A language with no block tokens falls back to its line tokens, since it has nothing else to comment with.",
    ActionPriority::Rare
);

define_action!(
    ToggleSyntaxHighlightDef,
    ToggleSyntaxHighlight,
    "ToggleSyntaxHighlight",
    ActionKind::ToggleSyntaxHighlight,
    "toggle syntax highlighting",
    "Turn tree-sitter syntax coloring off or on for the session. When off, code renders in the default foreground while search matches, diagnostics, and other text highlights stay. Applies to every open editor and to editors opened afterward; the setting is not persisted across restarts.",
    ActionPriority::Rare,
    command_name = "syntax-highlight"
);

define_action!(
    ToggleLspStatusDef,
    ToggleLspStatus,
    "ToggleLspStatus",
    ActionKind::ToggleLspStatus,
    "toggle the LSP status popout",
    "Pin the detailed LSP status popout open or closed above the focused status bar. When open it lists each in-flight work-done operation across servers, freshest first, or one idle row per running server when nothing is in flight. Opens and closes instantly; the setting is not persisted across restarts.",
    ActionPriority::Rare,
    command_name = "lsp-status"
);

define_action!(
    ToggleInlayHintsDef,
    ToggleInlayHints,
    "ToggleInlayHints",
    ActionKind::ToggleInlayHints,
    "toggle LSP inlay hints",
    "Turn LSP inlay hints off or on for the session. When on, type and parameter hints for the visible region of the focused editor are requested from the language server and rendered inline. No-op when the server does not advertise inlay hints.",
    ActionPriority::Rare,
    command_name = "inlay-hints"
);

define_action!(
    MoveLeftDef,
    MoveLeft,
    "MoveLeft",
    ActionKind::MoveLeft,
    "move cursor left",
    "Move every cursor one grapheme to the left and collapse any selection.",
    ActionPriority::Rare
);

define_action!(
    MoveRightDef,
    MoveRight,
    "MoveRight",
    ActionKind::MoveRight,
    "move cursor right",
    "Move every cursor one grapheme to the right and collapse any selection.",
    ActionPriority::Rare
);

define_action!(
    MoveUpDef,
    MoveUp,
    "MoveUp",
    ActionKind::MoveUp,
    "move cursor up",
    "Move every cursor one display line up, preserving the goal column.",
    ActionPriority::Rare
);

define_action!(
    MoveDownDef,
    MoveDown,
    "MoveDown",
    ActionKind::MoveDown,
    "move cursor down",
    "Move every cursor one display line down, preserving the goal column.",
    ActionPriority::Rare
);

define_action!(
    MoveLineUpDef,
    MoveLineUp,
    "MoveLineUp",
    ActionKind::MoveLineUp,
    "move cursor up one text line",
    "Move every cursor one line of the buffer up, landing on the first display row of that line at the goal column. A soft-wrapped line is one step whatever it takes to draw, where `MoveUp` steps a single display row. Unbound by default.",
    ActionPriority::Rare
);

define_action!(
    MoveLineDownDef,
    MoveLineDown,
    "MoveLineDown",
    ActionKind::MoveLineDown,
    "move cursor down one text line",
    "Move every cursor one line of the buffer down, landing on the first display row of that line at the goal column. A soft-wrapped line is one step whatever it takes to draw, where `MoveDown` steps a single display row. Unbound by default.",
    ActionPriority::Rare
);

define_action!(
    ExtendLineUpDef,
    ExtendLineUp,
    "ExtendLineUp",
    ActionKind::ExtendLineUp,
    "extend up one text line",
    "Like `MoveLineUp` but extends each selection rather than replacing it.",
    ActionPriority::Rare
);

define_action!(
    ExtendLineDownDef,
    ExtendLineDown,
    "ExtendLineDown",
    ActionKind::ExtendLineDown,
    "extend down one text line",
    "Like `MoveLineDown` but extends each selection rather than replacing it.",
    ActionPriority::Rare
);

define_action!(
    PageUpDef,
    PageUp,
    "PageUp",
    ActionKind::PageUp,
    "scroll up one page",
    "Scroll the view up by the focused editor's viewport height, leaving the cursor on its buffer row. A cursor the view scrolls away from follows only as far as the scrolloff margin above the new bottom edge.",
    ActionPriority::Rare
);

define_action!(
    PageDownDef,
    PageDown,
    "PageDown",
    ActionKind::PageDown,
    "scroll down one page",
    "Scroll the view down by the focused editor's viewport height, leaving the cursor on its buffer row. A cursor the view scrolls away from follows only as far as the scrolloff margin below the new top edge.",
    ActionPriority::Rare
);

define_action!(
    HalfPageUpDef,
    HalfPageUp,
    "HalfPageUp",
    ActionKind::HalfPageUp,
    "move cursor up half a page",
    "Move the cursor up by half the focused editor's viewport height (rounded up) and scroll the view by the same amount.",
    ActionPriority::Rare
);

define_action!(
    HalfPageDownDef,
    HalfPageDown,
    "HalfPageDown",
    ActionKind::HalfPageDown,
    "move cursor down half a page",
    "Move the cursor down by half the focused editor's viewport height (rounded up) and scroll the view by the same amount.",
    ActionPriority::Rare
);

define_action!(
    MoveNextWordStartDef,
    MoveNextWordStart,
    "MoveNextWordStart",
    ActionKind::MoveNextWordStart,
    "select to next word start",
    "Select from each cursor head to the start of the next word.",
    ActionPriority::Rare
);

define_action!(
    MoveNextWordEndDef,
    MoveNextWordEnd,
    "MoveNextWordEnd",
    ActionKind::MoveNextWordEnd,
    "select to next word end",
    "Select from each cursor head to the end of the next word.",
    ActionPriority::Rare
);

define_action!(
    MovePrevWordStartDef,
    MovePrevWordStart,
    "MovePrevWordStart",
    ActionKind::MovePrevWordStart,
    "select to previous word start",
    "Select backward from each cursor head to the start of the previous word.",
    ActionPriority::Rare
);

define_action!(
    MovePrevWordEndDef,
    MovePrevWordEnd,
    "MovePrevWordEnd",
    ActionKind::MovePrevWordEnd,
    "select to previous word end",
    "Select backward from each cursor head to the end of the previous word.",
    ActionPriority::Rare
);

define_action!(
    MoveNextLongWordStartDef,
    MoveNextLongWordStart,
    "MoveNextLongWordStart",
    ActionKind::MoveNextLongWordStart,
    "select to next long-word start",
    "Select from each cursor head to the start of the next long word. Long words are runs of non-whitespace characters; punctuation does not split them.",
    ActionPriority::Rare
);

define_action!(
    MoveNextLongWordEndDef,
    MoveNextLongWordEnd,
    "MoveNextLongWordEnd",
    ActionKind::MoveNextLongWordEnd,
    "select to next long-word end",
    "Select from each cursor head to the end of the next long word. Long words are runs of non-whitespace characters; punctuation does not split them.",
    ActionPriority::Rare
);

define_action!(
    MovePrevLongWordStartDef,
    MovePrevLongWordStart,
    "MovePrevLongWordStart",
    ActionKind::MovePrevLongWordStart,
    "select to previous long-word start",
    "Select backward from each cursor head to the start of the previous long word. Long words are runs of non-whitespace characters; punctuation does not split them.",
    ActionPriority::Rare
);

define_action!(
    MovePrevLongWordEndDef,
    MovePrevLongWordEnd,
    "MovePrevLongWordEnd",
    ActionKind::MovePrevLongWordEnd,
    "select to previous long-word end",
    "Select backward from each cursor head to the end of the previous long word. Long words are runs of non-whitespace characters; punctuation does not split them.",
    ActionPriority::Rare
);

define_action!(
    ExtendLeftDef,
    ExtendLeft,
    "ExtendLeft",
    ActionKind::ExtendLeft,
    "extend selection left",
    "Move every cursor head one grapheme left, keeping the tail fixed.",
    ActionPriority::Rare
);

define_action!(
    ExtendRightDef,
    ExtendRight,
    "ExtendRight",
    ActionKind::ExtendRight,
    "extend selection right",
    "Move every cursor head one grapheme right, keeping the tail fixed.",
    ActionPriority::Rare
);

define_action!(
    ExtendUpDef,
    ExtendUp,
    "ExtendUp",
    ActionKind::ExtendUp,
    "extend selection up",
    "Move every cursor head one display line up, keeping the tail fixed and preserving the goal column.",
    ActionPriority::Rare
);

define_action!(
    ExtendDownDef,
    ExtendDown,
    "ExtendDown",
    ActionKind::ExtendDown,
    "extend selection down",
    "Move every cursor head one display line down, keeping the tail fixed and preserving the goal column.",
    ActionPriority::Rare
);

define_action!(
    ExtendNextWordStartDef,
    ExtendNextWordStart,
    "ExtendNextWordStart",
    ActionKind::ExtendNextWordStart,
    "extend selection to next word start",
    "Extend each selection's head to the start of the next word, keeping the tail fixed.",
    ActionPriority::Rare
);

define_action!(
    ExtendNextWordEndDef,
    ExtendNextWordEnd,
    "ExtendNextWordEnd",
    ActionKind::ExtendNextWordEnd,
    "extend selection to next word end",
    "Extend each selection's head to the end of the next word, keeping the tail fixed.",
    ActionPriority::Rare
);

define_action!(
    ExpandSelectionDef,
    ExpandSelection,
    "ExpandSelection",
    ActionKind::ExpandSelection,
    "expand selection to enclosing syntax node",
    "Expand the primary selection to the smallest tree-sitter node that strictly contains it. If the selection already equals that node, walk to the parent. No-op when the buffer has no syntax tree (plain text or unparseable file types). Primary cursor only; root syntax layer only.",
    ActionPriority::Rare
);

define_action!(
    ShrinkSelectionDef,
    ShrinkSelection,
    "ShrinkSelection",
    ActionKind::ShrinkSelection,
    "shrink selection along the expand chain",
    "Pop the most recent expand step and restore the selection to its prior range. No-op when no expand has run since the chain was last cleared. The chain clears when the user moves the selection off the expand path (next expand starts a fresh stack).",
    ActionPriority::Rare
);

define_action!(
    SelectNextSiblingDef,
    SelectNextSibling,
    "SelectNextSibling",
    ActionKind::SelectNextSibling,
    "select next syntax sibling",
    "Set the primary selection to the next named tree-sitter sibling of the smallest node containing the current selection. Anonymous tokens (punctuation, keywords) are skipped. No-op when the buffer has no syntax tree or the current node has no next sibling.",
    ActionPriority::Rare
);

define_action!(
    SelectPrevSiblingDef,
    SelectPrevSibling,
    "SelectPrevSibling",
    ActionKind::SelectPrevSibling,
    "select previous syntax sibling",
    "Set the primary selection to the previous named tree-sitter sibling of the smallest node containing the current selection. Anonymous tokens (punctuation, keywords) are skipped. No-op when the buffer has no syntax tree or the current node has no previous sibling.",
    ActionPriority::Rare
);

define_action!(
    SelectAllSiblingsDef,
    SelectAllSiblings,
    "SelectAllSiblings",
    ActionKind::SelectAllSiblings,
    "select every named sibling of the current node",
    "Replace each selection with one selection per named tree-sitter sibling under the deepest ancestor that has more than one child. Single-child wrapper nodes are skipped so trivial AST shells do not collapse the result. No-op when the buffer has no syntax tree.",
    ActionPriority::Rare
);

define_action!(
    SelectAllChildrenDef,
    SelectAllChildren,
    "SelectAllChildren",
    ActionKind::SelectAllChildren,
    "select every named child of the current node",
    "Replace each selection with one selection per named tree-sitter child of the smallest node containing the selection. Anonymous tokens (punctuation, keywords) are skipped. No-op when the buffer has no syntax tree, and selections over childless nodes are left untouched.",
    ActionPriority::Rare
);

define_action!(
    MoveParentNodeStartDef,
    MoveParentNodeStart,
    "MoveParentNodeStart",
    ActionKind::MoveParentNodeStart,
    "move cursor to parent node start",
    "Collapse the primary selection to a cursor at the start byte of the enclosing tree-sitter node's parent. No-op when the buffer has no syntax tree or the current node is at the root.",
    ActionPriority::Rare
);

define_action!(
    MoveParentNodeEndDef,
    MoveParentNodeEnd,
    "MoveParentNodeEnd",
    ActionKind::MoveParentNodeEnd,
    "move cursor to parent node end",
    "Collapse the primary selection to a cursor at the end byte of the enclosing tree-sitter node's parent. No-op when the buffer has no syntax tree or the current node is at the root.",
    ActionPriority::Rare
);

define_action!(
    ExtendMoveParentNodeStartDef,
    ExtendMoveParentNodeStart,
    "ExtendMoveParentNodeStart",
    ActionKind::ExtendMoveParentNodeStart,
    "extend to parent node start",
    "Like `MoveParentNodeStart` but extends the primary selection rather than collapsing it. The selection's tail stays put while the head moves to the parent node's start byte.",
    ActionPriority::Rare
);

define_action!(
    ExtendMoveParentNodeEndDef,
    ExtendMoveParentNodeEnd,
    "ExtendMoveParentNodeEnd",
    ActionKind::ExtendMoveParentNodeEnd,
    "extend to parent node end",
    "Like `MoveParentNodeEnd` but extends the primary selection rather than collapsing it. The selection's tail stays put while the head moves to the parent node's end byte.",
    ActionPriority::Rare
);

define_action!(
    SaveSelectionDef,
    SaveSelection,
    "SaveSelection",
    ActionKind::SaveSelection,
    "save current position to jumplist",
    "Record the focused editor's position (its buffer and full selection set) on the focused pane's cross-buffer jumplist. Truncates any forward history (anything reachable via JumpForward) and skips a duplicate of the last entry before recording.",
    ActionPriority::Rare
);

define_action!(
    JumpBackwardDef,
    JumpBackward,
    "JumpBackward",
    ActionKind::JumpBackward,
    "jump backward in jumplist",
    "Walk one entry backward through the focused pane's jumplist, re-showing that entry's buffer if needed and restoring its selection set. Records the current position first so JumpForward can return to it. No-op when already at the oldest entry.",
    ActionPriority::Rare
);

define_action!(
    JumpForwardDef,
    JumpForward,
    "JumpForward",
    ActionKind::JumpForward,
    "jump forward in jumplist",
    "Walk one entry forward through the focused pane's jumplist toward newer positions, re-showing that entry's buffer if needed and restoring its selection set. No-op when already at the newest entry.",
    ActionPriority::Rare
);

define_action!(
    OpenJumplistPickerDef,
    OpenJumplistPicker,
    "OpenJumplistPicker",
    ActionKind::OpenJumplistPicker,
    "open jumplist picker",
    "Open a modal listing every entry in the focused pane's jumplist with its file name, line:column, and a snippet of the line content. Enter jumps to the selected entry and resumes the walk from it. Esc cancels. No-op when the jumplist is empty.",
    ActionPriority::Common,
    command_name = "jumplist"
);

define_action!(
    OpenLastPickerDef,
    OpenLastPicker,
    "OpenLastPicker",
    ActionKind::OpenLastPicker,
    "reopen the most recently opened picker",
    "Re-fire the action that last opened a picker (file finder, command palette, jumplist, diagnostics, etc.) so the user can resume browsing without remembering the original chord. The picker rebuilds fresh from current state -- prior query and selection are not restored. No-op when no picker has been opened in this session.",
    ActionPriority::Common
);

define_action!(
    OpenCodeSearchDef,
    OpenCodeSearch,
    "OpenCodeSearch",
    ActionKind::OpenCodeSearch,
    "open workspace code search",
    "Open a live code-search modal over the workspace. As a regex is typed, matches stream into a list of path:line:column with a snippet, and a preview pane shows the selected match's file scrolled to its line. Enter opens the match's file at the offset. Esc closes.",
    ActionPriority::Common,
    command_name = "search"
);

define_action!(
    SplitSelectionDef,
    SplitSelection,
    "SplitSelection",
    ActionKind::SplitSelection,
    "split each selection on regex matches",
    "Open an input modal for a regex pattern. On submit, split every existing selection at every match of the pattern: matches are removed and the parts between them become new sub-selections. Cursor (zero-width) selections pass through unchanged. Invalid regex is a silent no-op.",
    ActionPriority::Common
);

define_action!(
    SelectRegexDef,
    SelectRegex,
    "SelectRegex",
    ActionKind::SelectRegex,
    "select regex matches in selections",
    "Open an input modal for a regex pattern. On submit, replace the selections with every match of the pattern found inside them. When nothing matches, the selections are kept and a message is shown. Invalid or empty regex is a silent no-op.",
    ActionPriority::Common
);

define_action!(
    KeepSelectionsDef,
    KeepSelections,
    "KeepSelections",
    ActionKind::KeepSelections,
    "keep selections matching regex",
    "Open an input modal for a regex pattern. On submit, keep only the selections whose contents match the pattern; drop the rest. A filter that empties the selection set is refused: the selections stay as they are and a message is shown. Invalid regex is a silent no-op.",
    ActionPriority::Common
);

define_action!(
    RemoveSelectionsDef,
    RemoveSelections,
    "RemoveSelections",
    ActionKind::RemoveSelections,
    "remove selections matching regex",
    "Open an input modal for a regex pattern. On submit, drop every selection whose contents match the pattern; keep the rest. A filter that empties the selection set is refused: the selections stay as they are and a message is shown. Invalid regex is a silent no-op.",
    ActionPriority::Common
);

define_action!(
    RecordMacroDef,
    RecordMacro,
    "RecordMacro",
    ActionKind::RecordMacro,
    "toggle macro recording",
    "First press starts recording every subsequent keypress into a macro register; second press stops and stores the captured keystrokes. The target register is the most recent SelectRegister chord, defaulting to the unnamed register.",
    ActionPriority::Common
);

define_action!(
    ReplayMacroDef,
    ReplayMacro,
    "ReplayMacro",
    ActionKind::ReplayMacro,
    "replay macro from register",
    "Arm a chord; the next char keypress names a register and replays the keystroke sequence stored there. No-op when the register has no recorded macro.",
    ActionPriority::Common
);

define_action!(
    ShellPipeDef,
    ShellPipe,
    "ShellPipe",
    ActionKind::ShellPipe,
    "pipe selections through a shell command",
    "Open an input modal for a shell command. On submit, run the command once per selection with the selection's text as stdin and replace each selection with the command's stdout. Empty selections pass through unchanged.",
    ActionPriority::Common
);

define_action!(
    ShellPipeToDef,
    ShellPipeTo,
    "ShellPipeTo",
    ActionKind::ShellPipeTo,
    "pipe selections through a shell command and discard output",
    "Open an input modal for a shell command. On submit, run the command once per selection with the selection's text as stdin; ignore the output. Selections are unchanged. Used for side-effect commands.",
    ActionPriority::Common
);

define_action!(
    ShellInsertOutputDef,
    ShellInsertOutput,
    "ShellInsertOutput",
    ActionKind::ShellInsertOutput,
    "insert shell command output at every cursor",
    "Open an input modal for a shell command. On submit, run the command once with empty stdin and insert its stdout at every selection's cursor.",
    ActionPriority::Common
);

define_action!(
    ShellAppendOutputDef,
    ShellAppendOutput,
    "ShellAppendOutput",
    ActionKind::ShellAppendOutput,
    "append shell command output after every selection",
    "Open an input modal for a shell command. On submit, run the command once with empty stdin and append its stdout after the end of every selection.",
    ActionPriority::Common
);

define_action!(
    ShellKeepPipeDef,
    ShellKeepPipe,
    "ShellKeepPipe",
    ActionKind::ShellKeepPipe,
    "keep selections whose shell command exits zero",
    "Open an input modal for a shell command. On submit, run the command once per selection with that selection's text as stdin; keep only selections whose exit code is zero. Empty result leaves selections unchanged.",
    ActionPriority::Common
);

define_action!(
    SaveBufferDef,
    SaveBuffer,
    "SaveBuffer",
    ActionKind::SaveBuffer,
    "save the focused buffer to disk",
    "Write the focused buffer's rope text to its backing file via FsHost, clear the buffer's dirty flag, and notify the LSP server via did_save. No-op for scratch buffers (no path).",
    ActionPriority::Common,
    aliases = &["w"],
    command_name = "write"
);

define_action!(
    WriteQuitDef,
    WriteQuit,
    "WriteQuit",
    ActionKind::WriteQuit,
    "save the focused buffer and quit",
    "Write the focused buffer with SaveBuffer semantics, then close the focused pane, exiting when it is the last. The quit aborts when the buffer has no path, the file changed on disk since it was opened, or the write fails. While another buffer holds unsaved edits, the last pane does not exit, as Quit refuses. With format_on_save enabled the quit waits for the deferred formatted write to land. write-quit! writes over a change on disk and exits over unsaved buffers.",
    ActionPriority::Common,
    aliases = &["wq", "x"]
);

define_action!(
    ForceWriteQuitDef,
    ForceWriteQuit,
    "ForceWriteQuit",
    ActionKind::ForceWriteQuit,
    "save the focused buffer over external changes and quit",
    "Write the focused buffer as ForceSaveBuffer does, then close the focused pane or exit as ForceQuit does. The write overwrites a change on disk, and the last pane exits over other unsaved buffers. A read-only buffer still refuses the write, and the quit with it.",
    ActionPriority::Common,
    aliases = &["wq!", "x!", "write-quit!"]
);

define_action!(
    CloseBufferDef,
    CloseBuffer,
    "CloseBuffer",
    ActionKind::CloseBuffer,
    "close the focused buffer",
    "Drop the focused buffer from the workspace's BufferRegistry and notify the LSP server via did_close. Editor panes that displayed the closed buffer are rebound to fresh scratch buffers so the pane layout stays coherent. Refuses to close when the buffer is dirty, and the status names it. buffer-close! closes it with the edits discarded.",
    ActionPriority::Common,
    aliases = &["bc", "bclose"],
    command_name = "buffer-close"
);

define_action!(
    ForceCloseBufferDef,
    ForceCloseBuffer,
    "ForceCloseBuffer",
    ActionKind::ForceCloseBuffer,
    "close the focused buffer, discarding unsaved edits",
    "Close what CloseBuffer closes, and discard the unsaved edits that CloseBuffer refuses over, as w! is to w.",
    ActionPriority::Common,
    aliases = &["bc!", "buffer-close!", "bclose!"]
);

define_action!(
    CloseAllBuffersDef,
    CloseAllBuffers,
    "CloseAllBuffers",
    ActionKind::CloseAllBuffers,
    "close every buffer that has a path",
    "Close every buffer that has a path, whether or not its file still exists, as CloseBuffer closes one. The tabs and the panes stay, and each pane shows the buffer it showed before or a scratch buffer. When any of the buffers has unsaved edits, nothing closes and the status names those buffers. buffer-close-all! closes them with the edits discarded.",
    ActionPriority::Common,
    aliases = &["bca", "bcloseall"],
    command_name = "buffer-close-all"
);

define_action!(
    ForceCloseAllBuffersDef,
    ForceCloseAllBuffers,
    "ForceCloseAllBuffers",
    ActionKind::ForceCloseAllBuffers,
    "close every buffer that has a path, discarding unsaved edits",
    "Close what CloseAllBuffers closes, and discard the unsaved edits that CloseAllBuffers refuses over, as w! is to w.",
    ActionPriority::Common,
    aliases = &["bca!", "buffer-close-all!", "bcloseall!"]
);

define_action!(
    CloseOtherBuffersDef,
    CloseOtherBuffers,
    "CloseOtherBuffers",
    ActionKind::CloseOtherBuffers,
    "close every buffer but the focused one",
    "Close every buffer that CloseAllBuffers closes, but the focused one. Each buffer with unsaved edits stays open, and the status names those buffers. When the focused buffer is clean, the pane shows the first of them. buffer-close-others! closes them with the edits discarded.",
    ActionPriority::Common,
    aliases = &["bco", "bcloseother"],
    command_name = "buffer-close-others"
);

define_action!(
    ForceCloseOtherBuffersDef,
    ForceCloseOtherBuffers,
    "ForceCloseOtherBuffers",
    ActionKind::ForceCloseOtherBuffers,
    "close every buffer but the focused one, discarding unsaved edits",
    "Close what CloseOtherBuffers closes, and discard the unsaved edits that CloseOtherBuffers keeps open, as w! is to w.",
    ActionPriority::Common,
    aliases = &["bco!", "buffer-close-others!", "bcloseother!"]
);

define_action!(
    GotoLastAccessedDef,
    GotoLastAccessed,
    "GotoLastAccessed",
    ActionKind::GotoLastAccessed,
    "switch back to the buffer shown before this one",
    "Show the buffer the focused pane displayed before the current one, so \
     repeating it alternates between the pair. The memory is per pane, so each \
     split alternates within its own history. Reports in the status line when \
     the pane has shown nothing else yet, or when that buffer has since been \
     closed.",
    ActionPriority::Common,
    aliases = &["goto-last-accessed"]
);

define_action!(
    AcceptCompletionDef,
    AcceptCompletion,
    "AcceptCompletion",
    ActionKind::AcceptCompletion,
    "accept the highlighted completion popup item",
    "Replace the highlighted item's replace_range in the focused buffer with its insert_text and place the primary cursor at the inserted end. Clears the completion popup and the in-flight request. No-op when no popup is showing or no row is selected.",
    ActionPriority::Common
);

define_action!(
    SmartTabDef,
    SmartTab,
    "SmartTab",
    ActionKind::SmartTab,
    "smart Tab in insert mode",
    "Arbitrate the Tab key in insert mode: advance the active snippet placeholder if one is in flight, otherwise insert the buffer's indent unit when the cursor follows only whitespace on the current line. No-op when none of those conditions hold.",
    ActionPriority::Common
);

define_action!(
    InsertTabDef,
    InsertTab,
    "InsertTab",
    ActionKind::InsertTab,
    "insert one indent unit",
    "Insert the buffer's indentation unit at every cursor, regardless of surrounding text. Unlike `SmartTab`, it does not consult the leading-whitespace guard, so it is the plain-insert counterpart typically bound to Shift-Tab.",
    ActionPriority::Rare
);

define_action!(
    TriggerCompletionDef,
    TriggerCompletion,
    "TriggerCompletion",
    ActionKind::TriggerCompletion,
    "manually trigger the completion popup",
    "Force a completion request even when the buffer signature has not changed since the last fetch. Bypasses the dedup guard that suppresses redundant triggers during typing. No-op outside insert mode in an editor pane.",
    ActionPriority::Common
);

define_action!(
    FindNextCharDef,
    FindNextChar,
    "FindNextChar",
    ActionKind::FindNextChar,
    "find next char",
    "Wait for the next char keypress, then jump the primary cursor forward to the next occurrence of that char, crossing into later lines to reach it. Cursor lands on the matched char. No-op when the char does not appear after the cursor.",
    ActionPriority::Rare
);

define_action!(
    FindPrevCharDef,
    FindPrevChar,
    "FindPrevChar",
    ActionKind::FindPrevChar,
    "find previous char",
    "Wait for the next char keypress, then jump the primary cursor backward to the previous occurrence of that char, crossing into earlier lines to reach it. Cursor lands on the matched char. No-op when the char does not appear before the cursor.",
    ActionPriority::Rare
);

define_action!(
    TillNextCharDef,
    TillNextChar,
    "TillNextChar",
    ActionKind::TillNextChar,
    "till next char",
    "Wait for the next char keypress, then jump the primary cursor forward to one position before the next occurrence of that char, crossing into later lines to reach it. No-op when the char does not appear after the cursor.",
    ActionPriority::Rare
);

define_action!(
    TillPrevCharDef,
    TillPrevChar,
    "TillPrevChar",
    ActionKind::TillPrevChar,
    "till previous char",
    "Wait for the next char keypress, then jump the primary cursor backward to one position after the previous occurrence of that char, crossing into earlier lines to reach it. No-op when the char does not appear before the cursor.",
    ActionPriority::Rare
);

define_action!(
    ExtendFindNextCharDef,
    ExtendFindNextChar,
    "ExtendFindNextChar",
    ActionKind::ExtendFindNextChar,
    "extend to next char",
    "Like `FindNextChar` but extends the primary selection rather than collapsing it. The selection's tail stays put while the head moves to the matched char.",
    ActionPriority::Rare
);

define_action!(
    ExtendFindPrevCharDef,
    ExtendFindPrevChar,
    "ExtendFindPrevChar",
    ActionKind::ExtendFindPrevChar,
    "extend to previous char",
    "Like `FindPrevChar` but extends the primary selection rather than collapsing it.",
    ActionPriority::Rare
);

define_action!(
    ExtendTillNextCharDef,
    ExtendTillNextChar,
    "ExtendTillNextChar",
    ActionKind::ExtendTillNextChar,
    "extend till next char",
    "Like `TillNextChar` but extends the primary selection rather than collapsing it.",
    ActionPriority::Rare
);

define_action!(
    ExtendTillPrevCharDef,
    ExtendTillPrevChar,
    "ExtendTillPrevChar",
    ActionKind::ExtendTillPrevChar,
    "extend till previous char",
    "Like `TillPrevChar` but extends the primary selection rather than collapsing it.",
    ActionPriority::Rare
);

define_action!(
    SetMarkDef,
    SetMark,
    "SetMark",
    ActionKind::SetMark,
    "set mark at cursor",
    "Wait for the next char keypress, then store the primary cursor's byte offset under that name in the focused buffer's mark table. Subsequent `GotoMark`/`GotoMarkExact` calls with the same char jump back to the stored position. Marks are buffer-local; later edits do not move the stored offset.",
    ActionPriority::Rare
);

define_action!(
    GotoMarkDef,
    GotoMark,
    "GotoMark",
    ActionKind::GotoMark,
    "goto mark line",
    "Wait for the next char keypress, then jump the primary cursor to the start of the line containing the named mark in the focused buffer. No-op when no mark with that name has been set in the focused buffer.",
    ActionPriority::Rare
);

define_action!(
    GotoMarkExactDef,
    GotoMarkExact,
    "GotoMarkExact",
    ActionKind::GotoMarkExact,
    "goto mark exact offset",
    "Wait for the next char keypress, then jump the primary cursor to the exact byte offset stored under the named mark in the focused buffer. No-op when no mark with that name has been set in the focused buffer.",
    ActionPriority::Rare
);

define_action!(
    SurroundAddDef,
    SurroundAdd,
    "SurroundAdd",
    ActionKind::SurroundAdd,
    "surround selection with pair",
    "Wait for the next char keypress, then wrap every non-empty selection with the matching pair: bracket-like opens/closes (`(`/`)`, `[`/`]`, `{`/`}`, `<`/`>`) wrap with the canonical open and close; quote-like chars (`\"`, `'`, `` ` ``) wrap with the same char on both sides; any other printable char wraps with that char on both sides. Empty (collapsed) selections are skipped.",
    ActionPriority::Rare
);

define_action!(
    SurroundReplaceDef,
    SurroundReplace,
    "SurroundReplace",
    ActionKind::SurroundReplace,
    "replace surrounding pair",
    "Wait for two char keypresses (`from` then `to`), then for every selection's cursor find the nearest enclosing `from` pair and replace its open/close with the canonical pair for `to`. Bracket-like chars use canonical opens/closes; symmetric chars (quotes, etc.) use the same char on both sides. No-op when the cursor is not enclosed by a `from` pair.",
    ActionPriority::Rare
);

define_action!(
    SurroundDeleteDef,
    SurroundDelete,
    "SurroundDelete",
    ActionKind::SurroundDelete,
    "delete surrounding pair",
    "Wait for the next char keypress, then for every selection's cursor find the nearest enclosing pair for that char and delete the open/close chars, leaving the inner content. No-op when the cursor is not enclosed by such a pair.",
    ActionPriority::Rare
);

define_action!(
    SelectTextobjectAroundDef,
    SelectTextobjectAround,
    "SelectTextobjectAround",
    ActionKind::SelectTextobjectAround,
    "select around textobject",
    "Wait for the next char keypress (`f` function, `t` class, `p` paragraph, `a` parameter, `c` comment, `T` test, `e` entry, `w` word, `W` WORD, `m` closest surrounding pair, or any non-alphanumeric char as its own pair), then expand the primary selection to enclose the textobject containing the cursor. `Around` includes surrounding context (e.g. function signature plus body, a word plus its trailing whitespace, or a pair's delimiters). Tree-sitter-driven for `f`/`t`/`a`/`c`/`T`/`e` (no-op for languages without a `textobjects.scm`); line-based walk for `p`; category scan for `w`/`W`; bracket / quote search for `m` and pair chars. No-op when no matching textobject contains the cursor.",
    ActionPriority::Rare
);

define_action!(
    SelectTextobjectInnerDef,
    SelectTextobjectInner,
    "SelectTextobjectInner",
    ActionKind::SelectTextobjectInner,
    "select inside textobject",
    "Wait for the next char keypress (`f` function, `t` class, `p` paragraph, `a` parameter, `c` comment, `T` test, `e` entry, `w` word, `W` WORD, `m` closest surrounding pair, or any non-alphanumeric char as its own pair), then collapse the primary selection onto the textobject's inner content (e.g. function body without the signature, a word without surrounding whitespace, or a pair's content without its delimiters). Tree-sitter-driven for `f`/`t`/`a`/`c`/`T`/`e` (no-op for languages without a `textobjects.scm`); line-based walk for `p`; category scan for `w`/`W`; bracket / quote search for `m` and pair chars. No-op when no matching textobject contains the cursor.",
    ActionPriority::Rare
);

define_action!(
    GotoNextFunctionDef,
    GotoNextFunction,
    "GotoNextFunction",
    ActionKind::GotoNextFunction,
    "goto next function",
    "Select the next function definition from each cursor, resolved from the language's `textobjects.scm` `function.around` captures. The whole object is selected rather than only where it opens. A count steps that many objects, select mode grows the selection out to the object instead of replacing it, and the origin goes on the jumplist. No-op for a language whose textobjects query captures no `function.around`, or when no function lies after the cursor.",
    ActionPriority::Rare
);

define_action!(
    GotoPrevFunctionDef,
    GotoPrevFunction,
    "GotoPrevFunction",
    ActionKind::GotoPrevFunction,
    "goto previous function",
    "Select the previous function definition from each cursor, resolved from the language's `textobjects.scm` `function.around` captures. The whole object is selected rather than only where it opens. A count steps that many objects, select mode grows the selection out to the object instead of replacing it, and the origin goes on the jumplist. No-op for a language whose textobjects query captures no `function.around`, or when no function lies before the cursor.",
    ActionPriority::Rare
);

define_action!(
    GotoNextClassDef,
    GotoNextClass,
    "GotoNextClass",
    ActionKind::GotoNextClass,
    "goto next class or type",
    "Select the next class, struct, enum, trait, or impl definition from each cursor, resolved from the language's `textobjects.scm` `class.around` captures. The whole object is selected rather than only where it opens. A count steps that many objects, select mode grows the selection out to the object instead of replacing it, and the origin goes on the jumplist. No-op for a language whose textobjects query captures no `class.around`, or when no class lies after the cursor.",
    ActionPriority::Rare
);

define_action!(
    GotoPrevClassDef,
    GotoPrevClass,
    "GotoPrevClass",
    ActionKind::GotoPrevClass,
    "goto previous class or type",
    "Select the previous class, struct, enum, trait, or impl definition from each cursor, resolved from the language's `textobjects.scm` `class.around` captures. The whole object is selected rather than only where it opens. A count steps that many objects, select mode grows the selection out to the object instead of replacing it, and the origin goes on the jumplist. No-op for a language whose textobjects query captures no `class.around`, or when no class lies before the cursor.",
    ActionPriority::Rare
);

define_action!(
    GotoNextParameterDef,
    GotoNextParameter,
    "GotoNextParameter",
    ActionKind::GotoNextParameter,
    "goto next parameter",
    "Select the next parameter from each cursor, resolved from the language's `textobjects.scm` `parameter.around` captures. The whole object is selected rather than only where it opens. A count steps that many objects, select mode grows the selection out to the object instead of replacing it, and the origin goes on the jumplist. No-op for a language whose textobjects query captures no `parameter.around`, or when no parameter lies after the cursor.",
    ActionPriority::Rare
);

define_action!(
    GotoPrevParameterDef,
    GotoPrevParameter,
    "GotoPrevParameter",
    ActionKind::GotoPrevParameter,
    "goto previous parameter",
    "Select the previous parameter from each cursor, resolved from the language's `textobjects.scm` `parameter.around` captures. The whole object is selected rather than only where it opens. A count steps that many objects, select mode grows the selection out to the object instead of replacing it, and the origin goes on the jumplist. No-op for a language whose textobjects query captures no `parameter.around`, or when no parameter lies before the cursor.",
    ActionPriority::Rare
);

define_action!(
    GotoNextCommentDef,
    GotoNextComment,
    "GotoNextComment",
    ActionKind::GotoNextComment,
    "goto next comment",
    "Select the next comment from each cursor, resolved from the language's `textobjects.scm` `comment.around` captures. The whole object is selected rather than only where it opens. A count steps that many objects, select mode grows the selection out to the object instead of replacing it, and the origin goes on the jumplist. No-op for a language whose textobjects query captures no `comment.around`, or when no comment lies after the cursor.",
    ActionPriority::Rare
);

define_action!(
    GotoPrevCommentDef,
    GotoPrevComment,
    "GotoPrevComment",
    ActionKind::GotoPrevComment,
    "goto previous comment",
    "Select the previous comment from each cursor, resolved from the language's `textobjects.scm` `comment.around` captures. The whole object is selected rather than only where it opens. A count steps that many objects, select mode grows the selection out to the object instead of replacing it, and the origin goes on the jumplist. No-op for a language whose textobjects query captures no `comment.around`, or when no comment lies before the cursor.",
    ActionPriority::Rare
);

define_action!(
    GotoNextTestDef,
    GotoNextTest,
    "GotoNextTest",
    ActionKind::GotoNextTest,
    "goto next test",
    "Select the next test from each cursor, resolved from the language's `textobjects.scm` `test.around` captures. The whole object is selected rather than only where it opens. A count steps that many objects, select mode grows the selection out to the object instead of replacing it, and the origin goes on the jumplist. No-op for a language whose textobjects query captures no `test.around`, or when no test lies after the cursor.",
    ActionPriority::Rare
);

define_action!(
    GotoPrevTestDef,
    GotoPrevTest,
    "GotoPrevTest",
    ActionKind::GotoPrevTest,
    "goto previous test",
    "Select the previous test from each cursor, resolved from the language's `textobjects.scm` `test.around` captures. The whole object is selected rather than only where it opens. A count steps that many objects, select mode grows the selection out to the object instead of replacing it, and the origin goes on the jumplist. No-op for a language whose textobjects query captures no `test.around`, or when no test lies before the cursor.",
    ActionPriority::Rare
);

define_action!(
    GotoNextEntryDef,
    GotoNextEntry,
    "GotoNextEntry",
    ActionKind::GotoNextEntry,
    "goto next entry",
    "Select the next entry from each cursor, resolved from the language's `textobjects.scm` `entry.around` captures. The whole object is selected rather than only where it opens. A count steps that many objects, select mode grows the selection out to the object instead of replacing it, and the origin goes on the jumplist. No-op for a language whose textobjects query captures no `entry.around`, or when no entry lies after the cursor.",
    ActionPriority::Rare
);

define_action!(
    GotoPrevEntryDef,
    GotoPrevEntry,
    "GotoPrevEntry",
    ActionKind::GotoPrevEntry,
    "goto previous entry",
    "Select the previous entry from each cursor, resolved from the language's `textobjects.scm` `entry.around` captures. The whole object is selected rather than only where it opens. A count steps that many objects, select mode grows the selection out to the object instead of replacing it, and the origin goes on the jumplist. No-op for a language whose textobjects query captures no `entry.around`, or when no entry lies before the cursor.",
    ActionPriority::Rare
);

define_action!(
    GotoNextXmlElementDef,
    GotoNextXmlElement,
    "GotoNextXmlElement",
    ActionKind::GotoNextXmlElement,
    "goto next XML element",
    "Select the next XML element from each cursor, resolved from the language's `textobjects.scm` `xml-element.around` captures. The whole object is selected rather than only where it opens. A count steps that many objects, select mode grows the selection out to the object instead of replacing it, and the origin goes on the jumplist. No-op for a language whose textobjects query captures no `xml-element.around`, or when no XML element lies after the cursor.",
    ActionPriority::Rare
);

define_action!(
    GotoPrevXmlElementDef,
    GotoPrevXmlElement,
    "GotoPrevXmlElement",
    ActionKind::GotoPrevXmlElement,
    "goto previous XML element",
    "Select the previous XML element from each cursor, resolved from the language's `textobjects.scm` `xml-element.around` captures. The whole object is selected rather than only where it opens. A count steps that many objects, select mode grows the selection out to the object instead of replacing it, and the origin goes on the jumplist. No-op for a language whose textobjects query captures no `xml-element.around`, or when no XML element lies before the cursor.",
    ActionPriority::Rare
);

define_action!(
    OpenSearchInputDef,
    OpenSearchInput,
    "OpenSearchInput",
    ActionKind::OpenSearchInput,
    "open forward search input",
    "Open a one-line input modal for forward in-buffer search. On submit jumps to the first substring match at or after the cursor, wrapping if no match exists ahead. Stores the query and direction for later `SearchNext` / `SearchPrev` to repeat.",
    ActionPriority::Common
);

define_action!(
    OpenReverseSearchInputDef,
    OpenReverseSearchInput,
    "OpenReverseSearchInput",
    ActionKind::OpenReverseSearchInput,
    "open reverse search input",
    "Open a one-line input modal for reverse in-buffer search. On submit jumps to the first substring match before the cursor, wrapping if no match exists behind. Stores the query and direction for later `SearchNext` / `SearchPrev` to repeat.",
    ActionPriority::Common
);

define_action!(
    SearchNextDef,
    SearchNext,
    "SearchNext",
    ActionKind::SearchNext,
    "jump to next match",
    "Jump every cursor to the next match of the most recently submitted search query, in the direction that search was opened with (`/` -> forward, `?` -> reverse). Wraps around buffer ends. No-op when no search has been run in this session.",
    ActionPriority::Common
);

define_action!(
    SearchPrevDef,
    SearchPrev,
    "SearchPrev",
    ActionKind::SearchPrev,
    "jump to previous match",
    "Jump every cursor to the next match in the direction opposite to the last submitted search (`/` makes `N` go backward; `?` makes `N` go forward). Wraps around buffer ends. No-op when no search has been run in this session.",
    ActionPriority::Common
);

define_action!(
    ExtendSearchNextDef,
    ExtendSearchNext,
    "ExtendSearchNext",
    ActionKind::ExtendSearchNext,
    "add the next match to the selections",
    "Find the next match of the last submitted search and add it to the selections, keeping every selection already there. The added match becomes the primary, so a further press walks on from it. Bound in select mode, where repeating the search collects every match walked through.",
    ActionPriority::Common
);

define_action!(
    ExtendSearchPrevDef,
    ExtendSearchPrev,
    "ExtendSearchPrev",
    ActionKind::ExtendSearchPrev,
    "add the previous match to the selections",
    "Find the next match in the direction opposite to the last submitted search and add it to the selections, keeping every selection already there. The added match becomes the primary, so a further press walks on from it.",
    ActionPriority::Common
);

define_action!(
    SearchSelectionDetectWordBoundariesDef,
    SearchSelectionDetectWordBoundaries,
    "SearchSelectionDetectWordBoundaries",
    ActionKind::SearchSelectionDetectWordBoundaries,
    "search for the selections, on word boundaries",
    "Set the search pattern to the current selections, so `n` walks the other places they occur. Each selection is escaped and the alternatives are joined with `|`, dropping duplicates. A selection whose edge falls on a word boundary is anchored there with `\\b`, so selecting a whole word finds that word rather than every occurrence inside a longer one.",
    ActionPriority::Common
);

define_action!(
    SearchSelectionDef,
    SearchSelection,
    "SearchSelection",
    ActionKind::SearchSelection,
    "search for the selections",
    "Set the search pattern to the current selections, so `n` walks the other places they occur. Each selection is escaped and the alternatives are joined with `|`, dropping duplicates. The pattern matches anywhere the text occurs, including inside a longer word.",
    ActionPriority::Common
);

define_action!(
    YankDef,
    Yank,
    "Yank",
    ActionKind::Yank,
    "yank primary selection",
    "Copy the focused editor's primary selection content into the unnamed register (`\"`). Selections themselves are not changed. Subsequent `PasteAfter` / `PasteBefore` paste the same content.",
    ActionPriority::Common
);

define_action!(
    PasteAfterDef,
    PasteAfter,
    "PasteAfter",
    ActionKind::PasteAfter,
    "paste register after selection",
    "Insert the unnamed register's content immediately after every selection's end offset. Each affected selection covers the text it received, facing the way it faced before. Fragments distribute across the selections in selection order, the last one repeating when the selections outnumber them. No-op when the register is empty.",
    ActionPriority::Common
);

define_action!(
    PasteBeforeDef,
    PasteBefore,
    "PasteBefore",
    ActionKind::PasteBefore,
    "paste register before selection",
    "Insert the unnamed register's content immediately before every selection's start offset. Each affected selection covers the text it received, facing the way it faced before. Fragments distribute across the selections in selection order, the last one repeating when the selections outnumber them. No-op when the register is empty.",
    ActionPriority::Common
);

define_action!(
    ReplaceWithYankedDef,
    ReplaceWithYanked,
    "ReplaceWithYanked",
    ActionKind::ReplaceWithYanked,
    "replace selections with register",
    "Replace every non-empty selection with the selected register's content (unnamed by default), distributing fragments across the selections in start-offset order, repeating the last fragment across extra selections, and repeating each fragment by the pending count. The inserted text is left selected. No-op when the register is empty.",
    ActionPriority::Common
);

define_action!(
    ReplaceWithClipboardDef,
    ReplaceWithClipboard,
    "ReplaceWithClipboard",
    ActionKind::ReplaceWithClipboard,
    "replace selections with clipboard",
    "Replace every non-empty selection with the system clipboard's content, read via the active `ClipboardHost`. The clipboard holds a single value, so every selection receives the same text, repeated by the pending count. The inserted text is left selected. No-op when the clipboard is empty or unavailable.",
    ActionPriority::Common
);

define_action!(
    YankToClipboardDef,
    YankToClipboard,
    "YankToClipboard",
    ActionKind::YankToClipboard,
    "yank selections to system clipboard",
    "Gather every non-collapsed selection's content (joined by newlines in start-offset order) and write it to the system clipboard via the active `ClipboardHost`. Falls back to a logged warning when the platform clipboard is unavailable.",
    ActionPriority::Common
);

define_action!(
    YankMainToClipboardDef,
    YankMainToClipboard,
    "YankMainToClipboard",
    ActionKind::YankMainToClipboard,
    "yank primary selection to system clipboard",
    "Write only the primary selection's content to the system clipboard via the active `ClipboardHost`. Useful when multi-selection yank would join unrelated regions.",
    ActionPriority::Common
);

define_action!(
    PasteClipboardAfterDef,
    PasteClipboardAfter,
    "PasteClipboardAfter",
    ActionKind::PasteClipboardAfter,
    "paste system clipboard after selection",
    "Read the current system clipboard contents through the active `ClipboardHost` and insert them at every selection's end offset. Line-aware: when the clipboard has exactly one line per selection, paste line K into selection K.",
    ActionPriority::Common
);

define_action!(
    PasteClipboardBeforeDef,
    PasteClipboardBefore,
    "PasteClipboardBefore",
    ActionKind::PasteClipboardBefore,
    "paste system clipboard before selection",
    "Read the current system clipboard contents through the active `ClipboardHost` and insert them at every selection's start offset. Line-aware: when the clipboard has exactly one line per selection, paste line K into selection K.",
    ActionPriority::Common
);

define_action!(
    SelectRegisterDef,
    SelectRegister,
    "SelectRegister",
    ActionKind::SelectRegister,
    "select register for next yank/paste",
    "Wait for the next char keypress; the captured char names a register for the next `Yank` / `PasteAfter` / `PasteBefore` operation. Every char names one, digits and punctuation included, except `\"` for the unnamed register and the special chars (`*`/`+`/`/`/`_`/`#`/`.`/`%`/`:`). Escape and the other non-char keys cancel the chord. The selection is consumed by the next yank or paste and reverts to the unnamed register.",
    ActionPriority::Rare
);

define_action!(
    InsertRegisterDef,
    InsertRegister,
    "InsertRegister",
    ActionKind::InsertRegister,
    "insert register at cursor",
    "Wait for the next char keypress in insert mode; the captured char names a register whose contents are inserted at the focused editor's cursor. Every char names one, digits and punctuation included, except `\"` for the unnamed register and the special chars (`*`/`+`/`/`/`_`/`#`/`.`/`%`/`:`). No-op when the register is empty or unset.",
    ActionPriority::Rare
);

define_action!(
    RepeatLastMotionDef,
    RepeatLastMotion,
    "RepeatLastMotion",
    ActionKind::RepeatLastMotion,
    "repeat last motion",
    "Replay the most recent recorded motion: an f/F/t/T find, a paragraph or change or diagnostic jump, or a tree-sitter sibling or object jump. The motion keeps the count and extend flag it was made with, so a replay repeats what the user did rather than reshaping it to the current mode. A count on this key repeats the whole motion that many times. No-op when no such motion has run in this session.",
    ActionPriority::Rare
);

define_action!(
    ExtendPrevWordStartDef,
    ExtendPrevWordStart,
    "ExtendPrevWordStart",
    ActionKind::ExtendPrevWordStart,
    "extend selection to previous word start",
    "Extend each selection's head backward to the start of the previous word, keeping the tail fixed.",
    ActionPriority::Rare
);

define_action!(
    ExtendPrevWordEndDef,
    ExtendPrevWordEnd,
    "ExtendPrevWordEnd",
    ActionKind::ExtendPrevWordEnd,
    "extend selection to previous word end",
    "Extend each selection's head backward to the end of the previous word, keeping the tail fixed.",
    ActionPriority::Rare
);

define_action!(
    ExtendNextLongWordStartDef,
    ExtendNextLongWordStart,
    "ExtendNextLongWordStart",
    ActionKind::ExtendNextLongWordStart,
    "extend selection to next long-word start",
    "Extend each selection's head forward to the start of the next long word, keeping the tail fixed. Long words are runs of non-whitespace characters; punctuation does not split them.",
    ActionPriority::Rare
);

define_action!(
    ExtendNextLongWordEndDef,
    ExtendNextLongWordEnd,
    "ExtendNextLongWordEnd",
    ActionKind::ExtendNextLongWordEnd,
    "extend selection to next long-word end",
    "Extend each selection's head forward to the end of the next long word, keeping the tail fixed. Long words are runs of non-whitespace characters; punctuation does not split them.",
    ActionPriority::Rare
);

define_action!(
    ExtendPrevLongWordStartDef,
    ExtendPrevLongWordStart,
    "ExtendPrevLongWordStart",
    ActionKind::ExtendPrevLongWordStart,
    "extend selection to previous long-word start",
    "Extend each selection's head backward to the start of the previous long word, keeping the tail fixed. Long words are runs of non-whitespace characters; punctuation does not split them.",
    ActionPriority::Rare
);

define_action!(
    ExtendPrevLongWordEndDef,
    ExtendPrevLongWordEnd,
    "ExtendPrevLongWordEnd",
    ActionKind::ExtendPrevLongWordEnd,
    "extend selection to previous long-word end",
    "Extend each selection's head backward to the end of the previous long word, keeping the tail fixed. Long words are runs of non-whitespace characters; punctuation does not split them.",
    ActionPriority::Rare
);

define_action!(
    GotoLineStartDef,
    GotoLineStart,
    "GotoLineStart",
    ActionKind::GotoLineStart,
    "goto line start",
    "Collapse every selection to column 0 of the line containing its cursor head.",
    ActionPriority::Rare
);

define_action!(
    GotoLineEndDef,
    GotoLineEnd,
    "GotoLineEnd",
    ActionKind::GotoLineEnd,
    "goto line end",
    "Collapse every selection to the end of the line containing its cursor head (just before the trailing newline).",
    ActionPriority::Rare
);

define_action!(
    GotoFirstNonwhitespaceDef,
    GotoFirstNonwhitespace,
    "GotoFirstNonwhitespace",
    ActionKind::GotoFirstNonwhitespace,
    "goto first nonwhitespace",
    "Collapse every selection to the first non-whitespace column of the line containing its cursor head; leaves the selection unchanged if the line is empty or only whitespace.",
    ActionPriority::Rare
);

define_action!(
    EnterInsertModeDef,
    EnterInsertMode,
    "EnterInsertMode",
    ActionKind::EnterInsertMode,
    "insert before selection",
    "Reorient each selection so its head sits at its start, keeping the span, so entering insert mode places the insert point before the selection instead of near its end. A bare cursor is unchanged. Typically chained with `SetMode(insert)` for the `i` key.",
    ActionPriority::Rare
);

define_action!(
    AppendModeDef,
    AppendMode,
    "AppendMode",
    ActionKind::AppendMode,
    "append after selection",
    "Position each cursor at an insert point just past its selection's last character, so text typed next lands after the selection. Under the min-width-1 model this reaches the position after the buffer's final character, which a block cursor cannot occupy. Typically chained with `SetMode(insert)` for the `a` key.",
    ActionPriority::Rare
);

define_action!(
    InsertAtLineEndDef,
    InsertAtLineEnd,
    "InsertAtLineEnd",
    ActionKind::InsertAtLineEnd,
    "append at line end",
    "Position each cursor at an insert point after the last character of its line (before the trailing newline, or at the buffer end). Typically chained with `SetMode(insert)` for the `A` key.",
    ActionPriority::Rare
);

define_action!(
    InsertAtLineStartDef,
    InsertAtLineStart,
    "InsertAtLineStart",
    ActionKind::InsertAtLineStart,
    "insert at line start",
    "Position each cursor at its line's first non-whitespace character. On an empty line the computed indentation is inserted and the cursor lands after it; on an all-whitespace line the cursor falls back to the line start. Typically chained with `SetMode(insert)` for the `I` key.",
    ActionPriority::Rare
);

define_action!(
    OpenBelowDef,
    OpenBelow,
    "OpenBelow",
    ActionKind::OpenBelow,
    "open new line below",
    "Insert a blank line directly below the line containing each primary cursor and place the cursor at column 0 of the new line. Multiple cursors on the same row produce a single newline insertion. Typically chained with `SetMode(insert)` to enter insert mode on the new line.",
    ActionPriority::Rare
);

define_action!(
    OpenAboveDef,
    OpenAbove,
    "OpenAbove",
    ActionKind::OpenAbove,
    "open new line above",
    "Insert a blank line directly above the line containing each primary cursor and place the cursor at column 0 of the new line. Multiple cursors on the same row produce a single newline insertion. Typically chained with `SetMode(insert)` to enter insert mode on the new line.",
    ActionPriority::Rare
);

define_action!(
    ReplaceCharDef,
    ReplaceChar,
    "ReplaceChar",
    ActionKind::ReplaceChar,
    "replace selected chars with next typed char",
    "Arms a one-shot prompt for the next keypress. A printable character replaces every character of every non-empty selection with itself, and the selection is preserved over the replaced text. Enter replaces with a line ending and Tab with a tab. Every other key spends the prompt and leaves the text alone. Empty selections are left untouched.",
    ActionPriority::Rare
);

define_action!(
    GotoFileStartDef,
    GotoFileStart,
    "GotoFileStart",
    ActionKind::GotoFileStart,
    "goto file start",
    "Collapse every selection to offset 0 of the focused buffer.",
    ActionPriority::Rare
);

define_action!(
    GotoLastLineDef,
    GotoLastLine,
    "GotoLastLine",
    ActionKind::GotoLastLine,
    "goto last line",
    "Collapse every selection to column 0 of the buffer's last line (falling back to the second-to-last line when the buffer ends with a trailing newline).",
    ActionPriority::Rare
);

define_action!(
    GotoLineNumberDef,
    GotoLineNumber,
    "GotoLineNumber",
    ActionKind::GotoLineNumber,
    "goto line number from count",
    "Jump to the start of the line numbered by the pending count prefix (1-indexed). With no count pending, do nothing. `GotoLastLine` reaches the last line. Counts beyond the buffer length clamp to the last visible row.",
    ActionPriority::Rare
);

define_action!(
    GotoColumnDef,
    GotoColumn,
    "GotoColumn",
    ActionKind::GotoColumn,
    "goto column from count",
    "Move the primary cursor to the n-th character of its current line, where n is the pending count prefix (1-indexed). With no pending count, lands at column 1 (line start). Counts beyond the line's character count clamp to the line end. Walks by `char`, so UTF-8 multibyte characters count as one column.",
    ActionPriority::Rare
);

define_action!(
    ExtendGotoColumnDef,
    ExtendGotoColumn,
    "ExtendGotoColumn",
    ActionKind::ExtendGotoColumn,
    "extend to column from count",
    "Like `GotoColumn` but extends the primary selection rather than collapsing it. The selection's tail stays put while the head moves to the column.",
    ActionPriority::Rare
);

define_action!(
    GotoNextChangeDef,
    GotoNextChange,
    "GotoNextChange",
    ActionKind::GotoNextChange,
    "goto next change",
    "Move the primary cursor to the start line of the next diff hunk strictly after the cursor's row. A hunk the tree pass refined offers one stop per run of changed rows, and a hunk it found nothing in offers none. Past the file's last hunk it crosses into the next changed file, and past the last changed file it wraps to the first while ChangeWalkWrap is on. Primary-cursor only.",
    ActionPriority::Rare
);

define_action!(
    GotoPrevChangeDef,
    GotoPrevChange,
    "GotoPrevChange",
    ActionKind::GotoPrevChange,
    "goto previous change",
    "Move the primary cursor to the start line of the previous diff hunk strictly before the cursor's row. A hunk the tree pass refined offers one stop per run of changed rows, and a hunk it found nothing in offers none. Past the file's first hunk it crosses into the previous changed file, and past the first changed file it wraps to the last while ChangeWalkWrap is on. Primary-cursor only.",
    ActionPriority::Rare
);

define_action!(
    GotoNextGitChangeDef,
    GotoNextGitChange,
    "GotoNextGitChange",
    ActionKind::GotoNextGitChange,
    "goto next git change",
    "Move the primary cursor to the start line of the next hunk of the line diff strictly after the cursor's row, one stop per hunk however the tree pass refined it. Crosses files and wraps as GotoNextChange does.",
    ActionPriority::Rare
);

define_action!(
    GotoPrevGitChangeDef,
    GotoPrevGitChange,
    "GotoPrevGitChange",
    ActionKind::GotoPrevGitChange,
    "goto previous git change",
    "Move the primary cursor to the start line of the previous hunk of the line diff strictly before the cursor's row, one stop per hunk however the tree pass refined it. Crosses files and wraps as GotoPrevChange does.",
    ActionPriority::Rare
);

define_action!(
    GotoNextParagraphDef,
    GotoNextParagraph,
    "GotoNextParagraph",
    ActionKind::GotoNextParagraph,
    "goto next paragraph",
    "Select from each cursor forward to the start of the next paragraph. A paragraph is a run of lines whose byte length is non-zero; lines with zero bytes (purely a line ending) are paragraph separators. Each selection walks on from its own cursor over the rest of its paragraph, then over any empty lines, and reaches the buffer's end when no further paragraph follows.",
    ActionPriority::Rare
);

define_action!(
    GotoPrevParagraphDef,
    GotoPrevParagraph,
    "GotoPrevParagraph",
    ActionKind::GotoPrevParagraph,
    "goto previous paragraph",
    "Select from each cursor backward to the start of the previous paragraph. From the row above its own cursor, each selection walks backward over any empty lines, then over the run of non-empty lines, landing at the row after the empty separator and reaching row 0 when the buffer begins with the run.",
    ActionPriority::Rare
);

define_action!(
    ExtendGotoNextParagraphDef,
    ExtendGotoNextParagraph,
    "ExtendGotoNextParagraph",
    ActionKind::ExtendGotoNextParagraph,
    "extend to next paragraph",
    "Like `GotoNextParagraph` but extends each selection rather than replacing it. The tail stays put while the head moves to the paragraph boundary, so repeated use grows one selection.",
    ActionPriority::Rare
);

define_action!(
    ExtendGotoPrevParagraphDef,
    ExtendGotoPrevParagraph,
    "ExtendGotoPrevParagraph",
    ActionKind::ExtendGotoPrevParagraph,
    "extend to previous paragraph",
    "Like `GotoPrevParagraph` but extends each selection rather than replacing it. The tail stays put while the head moves back to the paragraph boundary.",
    ActionPriority::Rare
);

define_action!(
    MatchBracketsDef,
    MatchBrackets,
    "MatchBrackets",
    ActionKind::MatchBrackets,
    "match brackets",
    "Move every cursor to the bracket that matches the one it sits on. A buffer with a syntax tree answers from the tree, which also matches from inside a construct rather than only from a delimiter. Text with no tree scans forward from an open bracket or backward from a close bracket, tracking nesting depth, over nine pairs: `()`, `{}`, `[]`, `<>`, both curly quote pairs, guillemets, corner brackets, and full-width parens. No-op for a cursor that is in no pair or whose bracket has no balanced match.",
    ActionPriority::Rare
);

define_action!(
    ExtendMatchBracketsDef,
    ExtendMatchBrackets,
    "ExtendMatchBrackets",
    ActionKind::ExtendMatchBrackets,
    "extend to matching bracket",
    "Like `MatchBrackets` but extends each selection rather than replacing it, so the span grows out to the partner delimiter instead of collapsing onto it.",
    ActionPriority::Rare
);

define_action!(
    GotoWindowTopDef,
    GotoWindowTop,
    "GotoWindowTop",
    ActionKind::GotoWindowTop,
    "goto window top",
    "Collapse every selection to column 0 of the topmost row currently visible in the focused editor's viewport. Does not scroll the view.",
    ActionPriority::Rare
);

define_action!(
    GotoWindowCenterDef,
    GotoWindowCenter,
    "GotoWindowCenter",
    ActionKind::GotoWindowCenter,
    "goto window center",
    "Collapse every selection to column 0 of the row at the vertical midpoint of the focused editor's viewport. Does not scroll the view.",
    ActionPriority::Rare
);

define_action!(
    GotoWindowBottomDef,
    GotoWindowBottom,
    "GotoWindowBottom",
    ActionKind::GotoWindowBottom,
    "goto window bottom",
    "Collapse every selection to column 0 of the bottommost row currently visible in the focused editor's viewport. Does not scroll the view.",
    ActionPriority::Rare
);

define_action!(
    GotoWordDef,
    GotoWord,
    "GotoWord",
    ActionKind::GotoWord,
    "goto labelled word in viewport",
    "Label every word start visible in the focused editor's viewport with a one- or two-character tag (single-char when there are <= 26 candidates, otherwise two-char). The next character keystrokes narrow to a unique label, and the selection lands over that whole word running forward. The origin goes on the jumplist.",
    ActionPriority::Rare
);

define_action!(
    GotoFirstChangeDef,
    GotoFirstChange,
    "GotoFirstChange",
    ActionKind::GotoFirstChange,
    "goto the first change in the buffer",
    "Put the cursor on the first row of the buffer's first change hunk, whatever the cursor is near, and record the origin on the jumplist. The whole selection set becomes that one cursor, and a deletion hunk lands on the row after its removed lines. An unchanged buffer moves nothing and records nothing.",
    ActionPriority::Rare
);

define_action!(
    GotoLastChangeDef,
    GotoLastChange,
    "GotoLastChange",
    ActionKind::GotoLastChange,
    "goto the last change in the buffer",
    "Put the cursor on the first row of the buffer's last change hunk, whatever the cursor is near, and record the origin on the jumplist. The whole selection set becomes that one cursor, and a deletion hunk lands on the row after its removed lines. An unchanged buffer moves nothing and records nothing.",
    ActionPriority::Rare
);

define_action!(
    GotoFirstDiagnosticDef,
    GotoFirstDiagnostic,
    "GotoFirstDiagnostic",
    ActionKind::GotoFirstDiagnostic,
    "goto the first diagnostic in the buffer",
    "Select the buffer's first diagnostic, whatever the cursor is near, and record the origin on the jumplist. The whole selection set becomes that one span. A buffer with no diagnostics moves nothing and records nothing.",
    ActionPriority::Rare
);

define_action!(
    GotoLastDiagnosticDef,
    GotoLastDiagnostic,
    "GotoLastDiagnostic",
    ActionKind::GotoLastDiagnostic,
    "goto the last diagnostic in the buffer",
    "Select the buffer's last diagnostic, whatever the cursor is near, and record the origin on the jumplist. The whole selection set becomes that one span. A buffer with no diagnostics moves nothing and records nothing.",
    ActionPriority::Rare
);

define_action!(
    AddNewlineBelowDef,
    AddNewlineBelow,
    "AddNewlineBelow",
    ActionKind::AddNewlineBelow,
    "add a blank line below each selection",
    "Insert a blank line after the last line every selection touches, count of them where a count is given. The selections keep the text they were on rather than growing over the new lines. Two selections on one line each add their own.",
    ActionPriority::Rare
);

define_action!(
    AddNewlineAboveDef,
    AddNewlineAbove,
    "AddNewlineAbove",
    ActionKind::AddNewlineAbove,
    "add a blank line above each selection",
    "Insert a blank line before the first line every selection touches, count of them where a count is given. The selections keep the text they were on rather than growing over the new lines. Two selections on one line each add their own.",
    ActionPriority::Rare
);

define_action!(
    GotoLastModificationDef,
    GotoLastModification,
    "GotoLastModification",
    ActionKind::GotoLastModification,
    "goto the last modification",
    "Move every cursor to where the newest edit finished, extending each selection in select mode, and record the origin on the jumplist. Undo and redo walk this back with them, so it names the edit the buffer currently ends at rather than the last one ever made. A buffer with no edits does nothing.",
    ActionPriority::Rare
);

define_action!(
    ExtendToWordDef,
    ExtendToWord,
    "ExtendToWord",
    ActionKind::ExtendToWord,
    "extend to labelled word in viewport",
    "Labels the viewport's words as GotoWord does, then grows the selection to reach the one chosen rather than replacing it. A word ahead of the cursor extends forward from the selection's start, and one behind extends back from its end, so the edge the user came from is the one kept.",
    ActionPriority::Rare
);

define_action!(
    ExtendGotoFirstNonwhitespaceDef,
    ExtendGotoFirstNonwhitespace,
    "ExtendGotoFirstNonwhitespace",
    ActionKind::ExtendGotoFirstNonwhitespace,
    "extend to first non-whitespace",
    "Like `GotoFirstNonwhitespace` but extends the primary selection rather than collapsing it.",
    ActionPriority::Rare
);

define_action!(
    ExtendGotoFileStartDef,
    ExtendGotoFileStart,
    "ExtendGotoFileStart",
    ActionKind::ExtendGotoFileStart,
    "extend to file start",
    "Like `GotoFileStart` but extends the primary selection rather than collapsing it.",
    ActionPriority::Rare
);

define_action!(
    ExtendGotoLastLineDef,
    ExtendGotoLastLine,
    "ExtendGotoLastLine",
    ActionKind::ExtendGotoLastLine,
    "extend to last line",
    "Like `GotoLastLine` but extends the primary selection rather than collapsing it.",
    ActionPriority::Rare
);

define_action!(
    ExtendGotoWindowTopDef,
    ExtendGotoWindowTop,
    "ExtendGotoWindowTop",
    ActionKind::ExtendGotoWindowTop,
    "extend to window top",
    "Like `GotoWindowTop` but extends the primary selection rather than collapsing it.",
    ActionPriority::Rare
);

define_action!(
    ExtendGotoWindowCenterDef,
    ExtendGotoWindowCenter,
    "ExtendGotoWindowCenter",
    ActionKind::ExtendGotoWindowCenter,
    "extend to window center",
    "Like `GotoWindowCenter` but extends the primary selection rather than collapsing it.",
    ActionPriority::Rare
);

define_action!(
    ExtendGotoWindowBottomDef,
    ExtendGotoWindowBottom,
    "ExtendGotoWindowBottom",
    ActionKind::ExtendGotoWindowBottom,
    "extend to window bottom",
    "Like `GotoWindowBottom` but extends the primary selection rather than collapsing it.",
    ActionPriority::Rare
);

define_action!(
    AlignViewTopDef,
    AlignViewTop,
    "AlignViewTop",
    ActionKind::AlignViewTop,
    "align view top",
    "Scroll the focused editor so the cursor's row sits at the top of the viewport. Cursor position is unchanged.",
    ActionPriority::Rare
);

define_action!(
    AlignViewCenterDef,
    AlignViewCenter,
    "AlignViewCenter",
    ActionKind::AlignViewCenter,
    "align view center",
    "Scroll the focused editor so the cursor's row sits at the vertical midpoint of the viewport. Cursor position is unchanged.",
    ActionPriority::Rare
);

define_action!(
    AlignViewBottomDef,
    AlignViewBottom,
    "AlignViewBottom",
    ActionKind::AlignViewBottom,
    "align view bottom",
    "Scroll the focused editor so the cursor's row sits at the bottom of the viewport. Cursor position is unchanged.",
    ActionPriority::Rare
);

define_action!(
    ScrollUpDef,
    ScrollUp,
    "ScrollUp",
    ActionKind::ScrollUp,
    "scroll view up",
    "Scroll the focused editor up by one line. The cursor stays at its buffer position; pressing again brings the view back over it.",
    ActionPriority::Rare
);

define_action!(
    ScrollDownDef,
    ScrollDown,
    "ScrollDown",
    ActionKind::ScrollDown,
    "scroll view down",
    "Scroll the focused editor down by one line. The cursor stays at its buffer position; pressing again brings the view back over it.",
    ActionPriority::Rare
);

define_action!(
    SwitchCaseDef,
    SwitchCase,
    "SwitchCase",
    ActionKind::SwitchCase,
    "toggle case",
    "Toggle the case of every character in each selection: uppercase becomes lowercase and vice versa. Digits, punctuation, and non-letter characters pass through unchanged.",
    ActionPriority::Rare
);

define_action!(
    SwitchToUppercaseDef,
    SwitchToUppercase,
    "SwitchToUppercase",
    ActionKind::SwitchToUppercase,
    "uppercase selection",
    "Uppercase every character in each selection. Already-uppercase and non-letter characters pass through unchanged.",
    ActionPriority::Rare
);

define_action!(
    SwitchToLowercaseDef,
    SwitchToLowercase,
    "SwitchToLowercase",
    ActionKind::SwitchToLowercase,
    "lowercase selection",
    "Lowercase every character in each selection. Already-lowercase and non-letter characters pass through unchanged.",
    ActionPriority::Rare
);

define_action!(
    ExtendToLineStartDef,
    ExtendToLineStart,
    "ExtendToLineStart",
    ActionKind::ExtendToLineStart,
    "extend selection to line start",
    "Extend each selection's head to column 0 of the line containing its cursor head, keeping the tail fixed.",
    ActionPriority::Rare
);

define_action!(
    ExtendToLineEndDef,
    ExtendToLineEnd,
    "ExtendToLineEnd",
    ActionKind::ExtendToLineEnd,
    "extend selection to line end",
    "Extend each selection's head to the end of the line containing its cursor head (just before the trailing newline), keeping the tail fixed.",
    ActionPriority::Rare
);

define_action!(
    ExtendToFileStartDef,
    ExtendToFileStart,
    "ExtendToFileStart",
    ActionKind::ExtendToFileStart,
    "extend selection to file start",
    "Extend each selection's head to offset 0 of the focused buffer, keeping the tail fixed.",
    ActionPriority::Rare
);

define_action!(
    ExtendGotoLineNumberDef,
    ExtendGotoLineNumber,
    "ExtendGotoLineNumber",
    ActionKind::ExtendGotoLineNumber,
    "extend to line number from count",
    "Like `GotoLineNumber` but extends each selection rather than collapsing it. The selection's tail stays put while the head moves to column 0 of the counted line.",
    ActionPriority::Rare
);

define_action!(
    CollapseSelectionDef,
    CollapseSelection,
    "CollapseSelection",
    ActionKind::CollapseSelection,
    "collapse selection",
    "Collapse every selection to its cursor head, leaving the cursor position unchanged.",
    ActionPriority::Rare
);

define_action!(
    FlipSelectionsDef,
    FlipSelections,
    "FlipSelections",
    ActionKind::FlipSelections,
    "flip selection anchors",
    "Swap head and anchor for every non-empty selection, keeping the range fixed while moving the cursor to the opposite end.",
    ActionPriority::Rare
);

define_action!(
    EnsureSelectionsForwardDef,
    EnsureSelectionsForward,
    "EnsureSelectionsForward",
    ActionKind::EnsureSelectionsForward,
    "make selections face forward",
    "Orient every selection forward, placing the cursor at the end of each range. A selection already facing forward is left unchanged.",
    ActionPriority::Rare
);

define_action!(
    SelectAllDef,
    SelectAll,
    "SelectAll",
    ActionKind::SelectAll,
    "select all",
    "Replace every selection with a single selection spanning the entire focused buffer.",
    ActionPriority::Rare
);

define_action!(
    ExtendLineBelowDef,
    ExtendLineBelow,
    "ExtendLineBelow",
    ActionKind::ExtendLineBelow,
    "extend line below",
    "Snap every selection to its containing lines. A selection already shaped to its lines grows one line downward instead. The result always runs forward, so a backward selection comes out anchored at its first line's start.",
    ActionPriority::Rare
);

define_action!(
    ExtendToLineBoundsDef,
    ExtendToLineBounds,
    "ExtendToLineBounds",
    ActionKind::ExtendToLineBounds,
    "extend to line bounds",
    "Extend every selection to cover the whole lines it touches, from the first line's start to past the last line's ending, preserving direction.",
    ActionPriority::Rare
);

define_action!(
    ShrinkToLineBoundsDef,
    ShrinkToLineBounds,
    "ShrinkToLineBounds",
    ActionKind::ShrinkToLineBounds,
    "shrink to line bounds",
    "Shrink every multi-line selection to the whole lines fully inside it, trimming a partial first or last line. A selection within one line is left unchanged.",
    ActionPriority::Rare
);

define_action!(
    KeepPrimarySelectionDef,
    KeepPrimarySelection,
    "KeepPrimarySelection",
    ActionKind::KeepPrimarySelection,
    "keep primary selection",
    "Discard every selection except the newest (primary) one.",
    ActionPriority::Rare
);

define_action!(
    RemovePrimarySelectionDef,
    RemovePrimarySelection,
    "RemovePrimarySelection",
    ActionKind::RemovePrimarySelection,
    "remove primary selection",
    "Drop the newest (primary) selection while retaining all others. No-op when only one selection exists.",
    ActionPriority::Rare
);

define_action!(
    MergeSelectionsDef,
    MergeSelections,
    "MergeSelections",
    ActionKind::MergeSelections,
    "merge selections",
    "Replace every selection with the single span running from the first selection's start to the last one's end, swallowing the text between them.",
    ActionPriority::Rare
);

define_action!(
    MergeConsecutiveSelectionsDef,
    MergeConsecutiveSelections,
    "MergeConsecutiveSelections",
    ActionKind::MergeConsecutiveSelections,
    "merge consecutive selections",
    "Join each run of selections that touch end to start into one selection, leaving selections with a gap between them alone.",
    ActionPriority::Rare
);

define_action!(
    RotateSelectionsForwardDef,
    RotateSelectionsForward,
    "RotateSelectionsForward",
    ActionKind::RotateSelectionsForward,
    "rotate primary selection forward",
    "Make the next selection (in offset order, wrapping at the end) the primary.",
    ActionPriority::Rare
);

define_action!(
    RotateSelectionsBackwardDef,
    RotateSelectionsBackward,
    "RotateSelectionsBackward",
    ActionKind::RotateSelectionsBackward,
    "rotate primary selection backward",
    "Make the previous selection (in offset order, wrapping at the start) the primary.",
    ActionPriority::Rare
);

define_action!(
    RotateSelectionContentsForwardDef,
    RotateSelectionContentsForward,
    "RotateSelectionContentsForward",
    ActionKind::RotateSelectionContentsForward,
    "rotate selection contents forward",
    "Cyclically move each selection's text into the next selection's range (wrapping at the end), rewriting the buffer while the selections re-cover their new text.",
    ActionPriority::Rare
);

define_action!(
    RotateSelectionContentsBackwardDef,
    RotateSelectionContentsBackward,
    "RotateSelectionContentsBackward",
    ActionKind::RotateSelectionContentsBackward,
    "rotate selection contents backward",
    "Cyclically move each selection's text into the previous selection's range (wrapping at the start), rewriting the buffer while the selections re-cover their new text.",
    ActionPriority::Rare
);

define_action!(
    JoinSelectionsDef,
    JoinSelections,
    "JoinSelections",
    ActionKind::JoinSelections,
    "join selected lines",
    "Join every line each selection touches onto one line, replacing each newline and the following indentation with a single space. A blank joining line contributes no space, and a joined line's leading comment token is dropped after the first. A single-line selection joins with the line below.",
    ActionPriority::Rare
);

define_action!(
    JoinSelectionsSpaceDef,
    JoinSelectionsSpace,
    "JoinSelectionsSpace",
    ActionKind::JoinSelectionsSpace,
    "join selected lines, select spaces",
    "Join selected lines like `JoinSelections`, leaving the inserted joining spaces selected so a following operation acts on them.",
    ActionPriority::Rare
);

define_action!(
    TrimSelectionsDef,
    TrimSelections,
    "TrimSelections",
    ActionKind::TrimSelections,
    "trim whitespace from selections",
    "Strip leading and trailing whitespace from every selection. Selections that become empty (or were entirely whitespace) are dropped; if all selections drop, collapse the primary to its head.",
    ActionPriority::Rare
);

define_action!(
    GotoCallerDef,
    GotoCaller,
    "GotoCaller",
    ActionKind::GotoCaller,
    "jump to a caller of the symbol",
    "Step one hop up the call graph from the symbol under the cursor to a \
     symbol that calls it. Jumps directly to a lone caller, opening its \
     file when it lies elsewhere, and opens the symbol picker to choose \
     among several. No-op when the cursor is on no indexed symbol or it \
     has no callers.",
    ActionPriority::Rare
);

define_action!(
    GotoCalleeDef,
    GotoCallee,
    "GotoCallee",
    ActionKind::GotoCallee,
    "jump to a callee of the symbol",
    "Step one hop down the call graph from the symbol under the cursor to a \
     symbol it calls. Jumps directly to a lone callee, opening its file \
     when it lies elsewhere, and opens the symbol picker to choose among \
     several. No-op when the cursor is on no indexed symbol or it has no \
     callees.",
    ActionPriority::Rare
);

define_action!(
    GotoReferencesDef,
    GotoReferences,
    "GotoReferences",
    ActionKind::GotoReferences,
    "jump to a reference of the symbol",
    "Step from the symbol under the cursor to a symbol that references it as \
     a type, such as a struct, enum, trait, or type-alias use in a \
     signature. Jumps directly to a lone reference, opening its file when it \
     lies elsewhere, and opens the symbol picker to choose among several. \
     No-op when the cursor is on no indexed symbol or nothing references it.",
    ActionPriority::Rare
);

define_action!(
    GotoImplementorsDef,
    GotoImplementors,
    "GotoImplementors",
    ActionKind::GotoImplementors,
    "jump to an implementor of the trait",
    "Step from the trait under the cursor to an impl block that implements \
     it. Jumps directly to a lone implementor, opening its file when it lies \
     elsewhere, and opens the symbol picker to choose among several. No-op \
     when the cursor is on no indexed symbol or nothing implements it.",
    ActionPriority::Rare
);

define_action!(
    GotoDiffCallerUpDef,
    GotoDiffCallerUp,
    "GotoDiffCallerUp",
    ActionKind::GotoDiffCallerUp,
    "jump to the nearest changed caller",
    "Walk up the call graph from the symbol under the cursor to the nearest \
     caller that carries a working-tree diff, skipping unchanged symbols on \
     the way. Jumps to that symbol, opening its file when it lies \
     elsewhere. No-op when no caller within reach has a diff.",
    ActionPriority::Rare
);

define_action!(
    GotoDiffCalleeDownDef,
    GotoDiffCalleeDown,
    "GotoDiffCalleeDown",
    ActionKind::GotoDiffCalleeDown,
    "jump to the nearest changed callee",
    "Walk down the call graph from the symbol under the cursor to the \
     nearest callee that carries a working-tree diff, skipping unchanged \
     symbols on the way. Jumps to that symbol, opening its file when it \
     lies elsewhere. No-op when no callee within reach has a diff.",
    ActionPriority::Rare
);

define_action!(
    MarkTrailStartDef,
    MarkTrailStart,
    "MarkTrailStart",
    ActionKind::MarkTrailStart,
    "mark the start of a call-graph trail",
    "Drop the start anchor of a two-point trail at the cursor. Pair with \
     MarkTrailEnd to compute the call-graph path between the two enclosing \
     symbols, then step it with TrailNext and TrailPrev.",
    ActionPriority::Rare
);

define_action!(
    MarkTrailEndDef,
    MarkTrailEnd,
    "MarkTrailEnd",
    ActionKind::MarkTrailEnd,
    "mark the end of a call-graph trail",
    "Drop the end anchor of a trail at the cursor and compute the \
     call-graph path between the symbols enclosing the start and end \
     marks. Falls back to a direct two-point path when no call path \
     connects them. No-op when no start has been marked.",
    ActionPriority::Rare
);

define_action!(
    TrailNextDef,
    TrailNext,
    "TrailNext",
    ActionKind::TrailNext,
    "step forward along the trail",
    "Jump to the next symbol along the marked trail, toward the end mark, \
     opening its file when it lies elsewhere. No-op when no trail is set.",
    ActionPriority::Rare
);

define_action!(
    TrailPrevDef,
    TrailPrev,
    "TrailPrev",
    ActionKind::TrailPrev,
    "step backward along the trail",
    "Jump to the previous symbol along the marked trail, toward the start \
     mark, opening its file when it lies elsewhere. No-op when no trail is \
     set.",
    ActionPriority::Rare
);

define_action!(
    TrailClearDef,
    TrailClear,
    "TrailClear",
    ActionKind::TrailClear,
    "drop the active call-graph trail",
    "Forget the marked trail, leaving nothing to step along. Marking a new \
     start replaces a trail too, so this is for putting one down without \
     picking another up. No-op when no trail is set.",
    ActionPriority::Rare
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Action;

    #[test]
    fn kind_and_name() {
        assert_eq!(AddSelectionBelow.kind(), ActionKind::AddSelectionBelow);
        assert_eq!(AddSelectionBelow.def().name(), "AddSelectionBelow");
    }

    #[test]
    fn move_kinds_and_names() {
        assert_eq!(MoveLeft.kind(), ActionKind::MoveLeft);
        assert_eq!(MoveLeft.def().name(), "MoveLeft");
        assert_eq!(MoveRight.kind(), ActionKind::MoveRight);
        assert_eq!(MoveRight.def().name(), "MoveRight");
        assert_eq!(MoveUp.kind(), ActionKind::MoveUp);
        assert_eq!(MoveUp.def().name(), "MoveUp");
        assert_eq!(MoveDown.kind(), ActionKind::MoveDown);
        assert_eq!(MoveDown.def().name(), "MoveDown");
        assert_eq!(MoveNextWordStart.kind(), ActionKind::MoveNextWordStart);
        assert_eq!(MoveNextWordStart.def().name(), "MoveNextWordStart");
        assert_eq!(MoveNextWordEnd.kind(), ActionKind::MoveNextWordEnd);
        assert_eq!(MoveNextWordEnd.def().name(), "MoveNextWordEnd");
        assert_eq!(MovePrevWordStart.kind(), ActionKind::MovePrevWordStart);
        assert_eq!(MovePrevWordStart.def().name(), "MovePrevWordStart");
        assert_eq!(MovePrevWordEnd.kind(), ActionKind::MovePrevWordEnd);
        assert_eq!(MovePrevWordEnd.def().name(), "MovePrevWordEnd");
    }

    #[test]
    fn extend_kinds_and_names() {
        assert_eq!(ExtendLeft.kind(), ActionKind::ExtendLeft);
        assert_eq!(ExtendLeft.def().name(), "ExtendLeft");
        assert_eq!(ExtendRight.kind(), ActionKind::ExtendRight);
        assert_eq!(ExtendRight.def().name(), "ExtendRight");
        assert_eq!(ExtendUp.kind(), ActionKind::ExtendUp);
        assert_eq!(ExtendUp.def().name(), "ExtendUp");
        assert_eq!(ExtendDown.kind(), ActionKind::ExtendDown);
        assert_eq!(ExtendDown.def().name(), "ExtendDown");
        assert_eq!(ExtendNextWordStart.kind(), ActionKind::ExtendNextWordStart);
        assert_eq!(ExtendNextWordStart.def().name(), "ExtendNextWordStart");
        assert_eq!(ExtendNextWordEnd.kind(), ActionKind::ExtendNextWordEnd);
        assert_eq!(ExtendNextWordEnd.def().name(), "ExtendNextWordEnd");
        assert_eq!(ExtendPrevWordStart.kind(), ActionKind::ExtendPrevWordStart);
        assert_eq!(ExtendPrevWordStart.def().name(), "ExtendPrevWordStart");
        assert_eq!(ExtendPrevWordEnd.kind(), ActionKind::ExtendPrevWordEnd);
        assert_eq!(ExtendPrevWordEnd.def().name(), "ExtendPrevWordEnd");
    }

    #[test]
    fn goto_kinds_and_names() {
        assert_eq!(GotoLineStart.kind(), ActionKind::GotoLineStart);
        assert_eq!(GotoLineStart.def().name(), "GotoLineStart");
        assert_eq!(GotoLineEnd.kind(), ActionKind::GotoLineEnd);
        assert_eq!(GotoLineEnd.def().name(), "GotoLineEnd");
    }

    #[test]
    fn selection_primitive_kinds_and_names() {
        assert_eq!(CollapseSelection.kind(), ActionKind::CollapseSelection);
        assert_eq!(CollapseSelection.def().name(), "CollapseSelection");
        assert_eq!(FlipSelections.kind(), ActionKind::FlipSelections);
        assert_eq!(FlipSelections.def().name(), "FlipSelections");
        assert_eq!(SelectAll.kind(), ActionKind::SelectAll);
        assert_eq!(SelectAll.def().name(), "SelectAll");
        assert_eq!(ExtendLineBelow.kind(), ActionKind::ExtendLineBelow);
        assert_eq!(ExtendLineBelow.def().name(), "ExtendLineBelow");
        assert_eq!(
            KeepPrimarySelection.kind(),
            ActionKind::KeepPrimarySelection
        );
        assert_eq!(KeepPrimarySelection.def().name(), "KeepPrimarySelection");
        assert_eq!(
            RemovePrimarySelection.kind(),
            ActionKind::RemovePrimarySelection
        );
        assert_eq!(
            RemovePrimarySelection.def().name(),
            "RemovePrimarySelection"
        );
        assert_eq!(
            RotateSelectionsForward.kind(),
            ActionKind::RotateSelectionsForward
        );
        assert_eq!(
            RotateSelectionsForward.def().name(),
            "RotateSelectionsForward"
        );
        assert_eq!(
            RotateSelectionsBackward.kind(),
            ActionKind::RotateSelectionsBackward
        );
        assert_eq!(
            RotateSelectionsBackward.def().name(),
            "RotateSelectionsBackward"
        );
        assert_eq!(TrimSelections.kind(), ActionKind::TrimSelections);
        assert_eq!(TrimSelections.def().name(), "TrimSelections");
    }

    #[test]
    fn downcast() {
        let action: Box<dyn Action> = Box::new(AddSelectionBelow);
        assert!(
            action
                .as_any()
                .downcast_ref::<AddSelectionBelow>()
                .is_some()
        );
        let action: Box<dyn Action> = Box::new(MoveLeft);
        assert!(action.as_any().downcast_ref::<MoveLeft>().is_some());
        let action: Box<dyn Action> = Box::new(ExtendLeft);
        assert!(action.as_any().downcast_ref::<ExtendLeft>().is_some());
    }
}
