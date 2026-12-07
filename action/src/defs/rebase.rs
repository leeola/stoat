use crate::{
    Action, ActionDef, ActionKind, ActionPriority, ParamDef, ParamKind, ValueSource,
    action::{define_action, define_action_def},
};
use std::any::Any;

define_action!(
    EnterRebaseDef,
    EnterRebase,
    "EnterRebase",
    ActionKind::EnterRebase,
    "enter interactive rebase over the commit list",
    "Seed a rebase todo list from the currently loaded commits (oldest \
     first, all marked Pick) and switch to rebase mode for editing.",
    ActionPriority::Normal,
    command_name = "rebase"
);

const GIT_REBASE_PARAMS: &[ParamDef] = &[ParamDef {
    name: "rev",
    kind: ParamKind::String,
    value_source: ValueSource::Branches,
    required: false,
    description: "Commit to rebase onto. Every first-parent commit above it becomes a Pick. \
                  Omit it to pick the base in the commits list.",
}];

define_action_def!(
    GitRebaseDef,
    "GitRebase",
    ActionKind::GitRebase,
    "plan an interactive rebase",
    "Open the interactive rebase plan over the focused pane, with every \
     first-parent commit between the given revision and HEAD as a Pick. With \
     no revision, open the commits list to pick the base with i. Refuses \
     while a review walk, another plan, or a rebase is open.",
    ActionPriority::Common,
    aliases = &["git ri", "git r"],
    command_name = "git rebase",
    params = GIT_REBASE_PARAMS
);

#[derive(Debug)]
pub struct GitRebase {
    /// Commit to rebase onto, or `None` to pick the base in the commits list.
    pub rev: Option<String>,
}

impl GitRebase {
    pub const DEF: &GitRebaseDef = &GitRebaseDef;
}

impl Action for GitRebase {
    fn def(&self) -> &'static dyn ActionDef {
        Self::DEF
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

define_action!(
    GitRebaseContinueDef,
    GitRebaseContinue,
    "GitRebaseContinue",
    ActionKind::GitRebaseContinue,
    "resume the paused rebase",
    "Resume the paused rebase, whatever the pause. An edit stop resumes the \
     plan, a reword stop commits the edited message, and a conflict commits \
     the chosen sides. With no paused rebase, it badges and changes nothing.",
    ActionPriority::Common,
    aliases = &["git rc"],
    command_name = "git rebase continue"
);

define_action!(
    GitRebaseAbortDef,
    GitRebaseAbort,
    "GitRebaseAbort",
    ActionKind::GitRebaseAbort,
    "abort the rebase plan or the paused rebase",
    "Close a rebase plan that has not run, with no commit rewritten, or end a \
     paused rebase with HEAD left at the partial state, as an abort from the \
     reword screen leaves it. With nothing to abort, it badges and changes \
     nothing.",
    ActionPriority::Common,
    aliases = &["git ra"],
    command_name = "git rebase abort"
);

define_action!(
    AbortRebaseDef,
    AbortRebase,
    "AbortRebase",
    ActionKind::AbortRebase,
    "discard the current rebase plan",
    "Drop the in-progress todo list without executing it and return to \
     commits mode. No commits are rewritten.",
    ActionPriority::Rare
);

define_action!(
    ExecuteRebaseDef,
    ExecuteRebase,
    "ExecuteRebase",
    ActionKind::ExecuteRebase,
    "run the current rebase plan",
    "Apply the todo list to the repository: pick, squash/fixup, and \
     drop entries in order. On success the commit list is refreshed \
     and focus returns there. A conflict anywhere in the plan aborts \
     atomically with an error badge."
);

define_action!(
    RebaseNextDef,
    RebaseNext,
    "RebaseNext",
    ActionKind::RebaseNext,
    "select the next entry in the rebase plan",
    "Move the rebase-mode cursor down by one todo entry.",
    ActionPriority::Rare
);

define_action!(
    RebasePrevDef,
    RebasePrev,
    "RebasePrev",
    ActionKind::RebasePrev,
    "select the previous entry in the rebase plan",
    "Move the rebase-mode cursor up by one todo entry.",
    ActionPriority::Rare
);

define_action!(
    RebaseMoveUpDef,
    RebaseMoveUp,
    "RebaseMoveUp",
    ActionKind::RebaseMoveUp,
    "swap selected rebase entry with the one above",
    "Reorder the rebase todo list: move the selected entry one row up.",
    ActionPriority::Rare
);

define_action!(
    RebaseMoveDownDef,
    RebaseMoveDown,
    "RebaseMoveDown",
    ActionKind::RebaseMoveDown,
    "swap selected rebase entry with the one below",
    "Reorder the rebase todo list: move the selected entry one row down.",
    ActionPriority::Rare
);

define_action!(
    SetRebaseOpPickDef,
    SetRebaseOpPick,
    "SetRebaseOpPick",
    ActionKind::SetRebaseOpPick,
    "mark selected rebase entry as Pick",
    "Set the selected todo entry's operation to Pick (apply the commit \
     as-is on top of the running HEAD).",
    ActionPriority::Rare
);

define_action!(
    SetRebaseOpSquashDef,
    SetRebaseOpSquash,
    "SetRebaseOpSquash",
    ActionKind::SetRebaseOpSquash,
    "mark selected rebase entry as Squash",
    "Set the selected todo entry's operation to Squash: merge this \
     commit into the previous one in the plan, combining both messages.",
    ActionPriority::Rare
);

define_action!(
    SetRebaseOpFixupDef,
    SetRebaseOpFixup,
    "SetRebaseOpFixup",
    ActionKind::SetRebaseOpFixup,
    "mark selected rebase entry as Fixup",
    "Set the selected todo entry's operation to Fixup: like Squash but \
     discard this commit's message.",
    ActionPriority::Rare
);

define_action!(
    SetRebaseOpDropDef,
    SetRebaseOpDrop,
    "SetRebaseOpDrop",
    ActionKind::SetRebaseOpDrop,
    "mark selected rebase entry as Drop",
    "Set the selected todo entry's operation to Drop: skip this commit \
     entirely during execution.",
    ActionPriority::Rare
);

define_action!(
    SetRebaseOpRewordDef,
    SetRebaseOpReword,
    "SetRebaseOpReword",
    ActionKind::SetRebaseOpReword,
    "mark selected rebase entry as Reword",
    "Set the selected todo entry's operation to Reword: apply the \
     commit, then pause during execution so you can edit its message.",
    ActionPriority::Rare
);

define_action!(
    SetRebaseOpEditDef,
    SetRebaseOpEdit,
    "SetRebaseOpEdit",
    ActionKind::SetRebaseOpEdit,
    "mark selected rebase entry as Edit",
    "Set the selected todo entry's operation to Edit: apply the commit, \
     then pause during execution so you can modify it (via review-mode \
     hunk removal, etc.). Resume with `RebaseContinue`.",
    ActionPriority::Rare
);

define_action!(
    RewordConfirmDef,
    RewordConfirm,
    "RewordConfirm",
    ActionKind::RewordConfirm,
    "confirm the reworded commit message",
    "Replace the paused commit with a new one carrying the edited \
     message and resume the rebase.",
    ActionPriority::Rare
);

define_action!(
    RewordAbortDef,
    RewordAbort,
    "RewordAbort",
    ActionKind::RewordAbort,
    "abort the paused rebase during reword",
    "Discard the in-progress rebase, leaving HEAD where the stepper \
     had last advanced it.",
    ActionPriority::Rare
);

define_action!(
    RebaseContinueDef,
    RebaseContinue,
    "RebaseContinue",
    ActionKind::RebaseContinue,
    "resume the paused rebase",
    "Resume the rebase after an Edit pause. The commit that was \
     picked (and possibly modified via `ReviewRemoveSelected`) becomes \
     the new base for subsequent entries."
);

define_action!(
    RebaseConflictTakeOursDef,
    RebaseConflictTakeOurs,
    "RebaseConflictTakeOurs",
    ActionKind::RebaseConflictTakeOurs,
    "resolve conflicted file by taking ours",
    "Mark the currently selected conflicted file to resolve with the \
     'ours' side (the rebase-so-far's version) when the plan resumes.",
    ActionPriority::Rare
);

define_action!(
    RebaseConflictTakeTheirsDef,
    RebaseConflictTakeTheirs,
    "RebaseConflictTakeTheirs",
    ActionKind::RebaseConflictTakeTheirs,
    "resolve conflicted file by taking theirs",
    "Mark the currently selected conflicted file to resolve with the \
     'theirs' side (the commit being applied).",
    ActionPriority::Rare
);

define_action!(
    RebaseConflictSkipEntryDef,
    RebaseConflictSkipEntry,
    "RebaseConflictSkipEntry",
    ActionKind::RebaseConflictSkipEntry,
    "skip the entire conflicted entry",
    "Abandon the cherry-pick for this entry and continue with the \
     next one, as if it were marked Drop.",
    ActionPriority::Rare
);

define_action!(
    RebaseConflictNextFileDef,
    RebaseConflictNextFile,
    "RebaseConflictNextFile",
    ActionKind::RebaseConflictNextFile,
    "select the next conflicted file",
    "Move the conflict-mode cursor to the next file in the list.",
    ActionPriority::Rare
);

define_action!(
    RebaseConflictPrevFileDef,
    RebaseConflictPrevFile,
    "RebaseConflictPrevFile",
    ActionKind::RebaseConflictPrevFile,
    "select the previous conflicted file",
    "Move the conflict-mode cursor to the previous file in the list.",
    ActionPriority::Rare
);

define_action!(
    RebaseConflictApplyDef,
    RebaseConflictApply,
    "RebaseConflictApply",
    ActionKind::RebaseConflictApply,
    "apply the current conflict resolutions and resume the rebase",
    "Build the merged tree from each file's TakeOurs/TakeTheirs choice, \
     create a commit, and continue the rebase. Files without an \
     explicit choice default to TakeTheirs.",
    ActionPriority::Rare
);

define_action!(
    RebaseConflictAbortDef,
    RebaseConflictAbort,
    "RebaseConflictAbort",
    ActionKind::RebaseConflictAbort,
    "abort the rebase from the conflict resolver",
    "Drop the in-flight rebase execution state and return to commits \
     mode without making further changes.",
    ActionPriority::Rare
);
