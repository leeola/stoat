use crate::{
    Action, ActionDef, ParamError, ParamKind, ParamValue,
    defs::{
        agent::SpawnClaude,
        app::{
            ForceQuit, ForceQuitAll, Notify, OpenLogs, PinMode, Quit, QuitAll, QuitAllCancel,
            QuitAllConfirm, ShowVersion,
        },
        blame::{
            BlameCard, BlameCardClose, BlameCheckout, BlameCopySha, BlameParent, BlamePreview,
            CheckoutConfirmAccept, CheckoutConfirmCancel, CommitPreviewClose,
            CommitPreviewLineDown, CommitPreviewLineUp, CommitPreviewNextFile, CommitPreviewParent,
            CommitPreviewPrevFile, ToggleBlame,
        },
        commits::{
            CloseCommits, CommitTrayNext, CommitTrayOpen, CommitTrayPrev, CommitTrayScrollDown,
            CommitTrayScrollUp, CommitTrayStage, CommitTrayToggle, CommitsDetailDown,
            CommitsDetailUp, CommitsFirst, CommitsLast, CommitsNext, CommitsOpenReview,
            CommitsPageDown, CommitsPageUp, CommitsPrev, CommitsRefresh, GitAdd, GitAmend,
            GitBranch, GitCheckout, GitCommit, GitLs, GitMerge, GitMergeAbort, GitMergeContinue,
            GitReset, GitStash, GitStashList, GitStashPop, GitStashPush, OpenCommits,
        },
        conflict::{
            CloseConflict, Conflict, ConflictApply, ConflictNextChunk, ConflictNextFile,
            ConflictPickBoth, ConflictPickOurs, ConflictPickOursLine, ConflictPickTheirs,
            ConflictPickTheirsLine, ConflictPrevChunk, ConflictPrevFile, ConflictResetChunk,
        },
        data::{
            ApplyDataFix, ApplyDataFixes, CopyDataPath, CycleDataView, ShowDataView, ShowText,
            SortData, SortKeys, ToggleDataView, ToggleViewFormat,
        },
        diff_changes::{
            CloseDiffChanges, DiffChanges, DiffChangesCollapse, DiffChangesExpandAll,
            DiffChangesExpandDown, DiffChangesExpandUp, DiffChangesFirst, DiffChangesHalfPageDown,
            DiffChangesHalfPageUp, DiffChangesLast, DiffChangesNext, DiffChangesOpen,
            DiffChangesPageDown, DiffChangesPageUp, DiffChangesPrev,
        },
        dump::Dump,
        editor::{
            AcceptCompletion, AddNewlineAbove, AddNewlineBelow, AddSelectionAbove,
            AddSelectionBelow, AlignSelections, AlignViewBottom, AlignViewCenter, AlignViewTop,
            AppendMode, ChangeSelection, ChangeSelectionNoYank, CloseAllBuffers, CloseBuffer,
            CloseOtherBuffers, CollapseSelection, CommitUndoCheckpoint, Decrement, DeleteSelection,
            DeleteSelectionNoYank, Earlier, EnsureSelectionsForward, EnterInsertMode,
            ExpandSelection, ExtendDown, ExtendFindNextChar, ExtendFindPrevChar, ExtendGotoColumn,
            ExtendGotoFileStart, ExtendGotoFirstNonwhitespace, ExtendGotoLastLine,
            ExtendGotoLineNumber, ExtendGotoNextParagraph, ExtendGotoPrevParagraph,
            ExtendGotoWindowBottom, ExtendGotoWindowCenter, ExtendGotoWindowTop, ExtendLeft,
            ExtendLineBelow, ExtendLineDown, ExtendLineUp, ExtendMatchBrackets,
            ExtendMoveParentNodeEnd, ExtendMoveParentNodeStart, ExtendNextLongWordEnd,
            ExtendNextLongWordStart, ExtendNextWordEnd, ExtendNextWordStart, ExtendPrevLongWordEnd,
            ExtendPrevLongWordStart, ExtendPrevWordEnd, ExtendPrevWordStart, ExtendRight,
            ExtendSearchNext, ExtendSearchPrev, ExtendTillNextChar, ExtendTillPrevChar,
            ExtendToFileStart, ExtendToLineBounds, ExtendToLineEnd, ExtendToLineStart,
            ExtendToWord, ExtendUp, FindNextChar, FindPrevChar, FlipSelections,
            ForceCloseAllBuffers, ForceCloseBuffer, ForceCloseOtherBuffers, ForceWriteQuit,
            GotoCallee, GotoCaller, GotoColumn, GotoDiffCalleeDown, GotoDiffCallerUp,
            GotoFileStart, GotoFirstChange, GotoFirstDiagnostic, GotoFirstNonwhitespace,
            GotoImplementors, GotoLastAccessed, GotoLastChange, GotoLastDiagnostic, GotoLastLine,
            GotoLastModification, GotoLineEnd, GotoLineNumber, GotoLineStart, GotoMark,
            GotoMarkExact, GotoNextChange, GotoNextClass, GotoNextComment, GotoNextEntry,
            GotoNextFunction, GotoNextGitChange, GotoNextParagraph, GotoNextParameter,
            GotoNextTest, GotoNextXmlElement, GotoPrevChange, GotoPrevClass, GotoPrevComment,
            GotoPrevEntry, GotoPrevFunction, GotoPrevGitChange, GotoPrevParagraph,
            GotoPrevParameter, GotoPrevTest, GotoPrevXmlElement, GotoReferences, GotoWindowBottom,
            GotoWindowCenter, GotoWindowTop, GotoWord, HalfPageDown, HalfPageUp, Increment,
            IndentSelection, InsertAtLineEnd, InsertAtLineStart, InsertRegister, InsertTab,
            JoinSelections, JoinSelectionsSpace, JumpBackward, JumpForward, KeepPrimarySelection,
            KeepSelections, Later, MarkTrailEnd, MarkTrailStart, MatchBrackets,
            MergeConsecutiveSelections, MergeSelections, MoveDown, MoveLeft, MoveLineDown,
            MoveLineUp, MoveNextLongWordEnd, MoveNextLongWordStart, MoveNextWordEnd,
            MoveNextWordStart, MoveParentNodeEnd, MoveParentNodeStart, MovePrevLongWordEnd,
            MovePrevLongWordStart, MovePrevWordEnd, MovePrevWordStart, MoveRight, MoveUp,
            OpenAbove, OpenBelow, OpenCodeSearch, OpenJumplistPicker, OpenLastPicker,
            OpenReverseSearchInput, OpenSearchInput, PageDown, PageUp, PasteAfter, PasteBefore,
            PasteClipboardAfter, PasteClipboardBefore, RecordMacro, Redo, RemovePrimarySelection,
            RemoveSelections, RepeatLastMotion, ReplaceChar, ReplaceWithClipboard,
            ReplaceWithYanked, ReplayMacro, RotateSelectionContentsBackward,
            RotateSelectionContentsForward, RotateSelectionsBackward, RotateSelectionsForward,
            SaveBuffer, SaveSelection, ScrollDown, ScrollUp, SearchNext, SearchPrev,
            SearchSelection, SearchSelectionDetectWordBoundaries, SelectAll, SelectAllChildren,
            SelectAllSiblings, SelectNextSibling, SelectPrevSibling, SelectRegex, SelectRegister,
            SelectTextobjectAround, SelectTextobjectInner, SetMark, ShellAppendOutput,
            ShellInsertOutput, ShellKeepPipe, ShellPipe, ShellPipeTo, ShrinkSelection,
            ShrinkToLineBounds, SmartTab, SplitSelection, SplitSelectionOnNewline, SurroundAdd,
            SurroundDelete, SurroundReplace, SwitchCase, SwitchToLowercase, SwitchToUppercase,
            TillNextChar, TillPrevChar, ToggleBlockComments, ToggleComments, ToggleInlayHints,
            ToggleLineComments, ToggleLspStatus, ToggleSyntaxHighlight, TrailClear, TrailNext,
            TrailPrev, TriggerCompletion, TrimSelections, Undo, UnindentSelection, WriteQuit, Yank,
            YankMainToClipboard, YankToClipboard,
        },
        file::{
            AutoReload, AutoReloadConfig, FollowChanges, FollowReload, FontSizeDec, FontSizeInc,
            ForceReloadAll, ForceReloadBuffer, ForceSaveBuffer, LiveReload, NewBuffer, OpenBuffer,
            OpenConfig, OpenFile, ReloadAll, ReloadBuffer, ToggleMinimap, ToggleWrap,
        },
        file_finder::{
            FileFinderScopeToggle, OpenBufferPicker, OpenChangedFilePicker, OpenFileFinder,
            OpenFileFinderHSplit, OpenFileFinderVSplit, OpenWorkspaceFileFinder,
        },
        fold::ToggleFold,
        git_status::{
            CloseGitStatus, GitStatus, GitStatusAbort, GitStatusBold, GitStatusCommit,
            GitStatusNext, GitStatusOpen, GitStatusPrev, GitStatusSkip, GitStatusStage,
            GitStatusSyntax, GitStatusTakeOurs, GitStatusTakeTheirs, GitStatusUnstage,
            GitStatusView,
        },
        help::{CloseHelp, DismissKeyHints, HelpScopeToggle, OpenHelp, ToggleKeyHints},
        jobs::{
            JobDismiss, JobGlance, JobGlanceClose, JobGlanceNext, JobGlancePrev, JobInterrupt,
            JobListScopeToggle, JobOpen, JobRerun, JobRerunLast, Jobs,
        },
        lsp::{
            CodeAction, Format, FormatSelections, GotoDeclaration, GotoDefinition,
            GotoImplementation, GotoNextDiagnostic, GotoPrevDiagnostic, GotoTypeDefinition, Hover,
            OpenDiagnosticsPicker, OpenSymbolPicker, OpenWorkspaceDiagnosticsPicker,
            OpenWorkspaceSymbolPicker, ReflowComment, RenameSymbol,
        },
        palette::{OpenCommandPalette, PaletteRefresh},
        pane::{
            CloseOtherPanes, ClosePane, DetachPane, FloatToggle, FocusDown, FocusLeft, FocusNext,
            FocusPane, FocusPrev, FocusRight, FocusUp, MovePaneDown, MovePaneLeft, MovePaneNext,
            MovePanePrev, MovePaneRight, MovePaneUp, OpenPaneFinder, ReattachPane, SplitDown,
            SplitNewDown, SplitNewRight, SplitRight, ToggleDockLeft, ToggleDockRight,
            TogglePaneWiden,
        },
        picker::{
            CodeSearchClose, CodeSearchModeToggle, CodeSearchSelect, CommitPickerBack,
            CommitPickerColumnCycle, CommitPickerDrillIn, CommitPickerNextBranch,
            CommitPickerPrevBranch, PickerComplete, PickerDelete, PickerDetailDown, PickerDetailUp,
            PickerFirst, PickerLast, PickerNext, PickerPageDown, PickerPageUp, PickerPrev,
            PickerRename,
        },
        prompt::{
            CancelPromptInput, PaletteCmdToJobs, PaletteScopeToggle, PaletteSubmitJob, PaletteUp,
            PromptHistoryNext, PromptHistoryPrev, PromptInsertNewline, SubmitPromptInput,
        },
        rebase::{
            AbortRebase, EnterRebase, ExecuteRebase, GitRebase, GitRebaseAbort, GitRebaseContinue,
            RebaseConflictAbort, RebaseConflictApply, RebaseConflictNextFile,
            RebaseConflictPrevFile, RebaseConflictSkipEntry, RebaseConflictTakeOurs,
            RebaseConflictTakeTheirs, RebaseContinue, RebaseMoveDown, RebaseMoveUp, RebaseNext,
            RebasePrev, RewordAbort, RewordConfirm, SetRebaseOpDrop, SetRebaseOpEdit,
            SetRebaseOpFixup, SetRebaseOpPick, SetRebaseOpReword, SetRebaseOpSquash,
        },
        review::{
            ChangeWalkWrap, DiffAgainstHead, DiffAgainstIndex, DiffBack, DiffBaseEdit,
            DiffBaseToggle, DiffBold, DiffFiles, DiffForward, DiffPair, DiffSyntax, DiffUnderline,
            GitDiff, GitDiffCached, GitReview, JumpToMoveSource, JumpToMoveTarget,
            JumpToNextMoveSource, JumpToPrevMoveSource, QueryMoveRelationships, Review, ReviewDone,
            ReviewNextCommit, ReviewPrevCommit, ToggleStageAll, ToggleStageFile, ToggleStageHunk,
            ToggleStageLine,
        },
        run::{
            OpenRun, Run, RunAgain, RunBlockToPane, RunHistoryNext, RunHistoryPrev, RunInterrupt,
            RunJobToggle, RunLocationList, RunSubmit, RunSubmitJob, RunToggleView,
        },
        set_theme::SetTheme,
        tab::{
            CloseTab, GotoTab, MoveTabLeft, MoveTabRight, NewTab, NextTab, PrevTab, RenameTab,
            TogglePaneFade, ToggleRelativeNumbers, ToggleTab, ToggleTabBar,
        },
        table::{
            ApplyQueryWrites, CancelQueryRun, DataDiffOpen, DiscardQueryWrites, DrillBack,
            DrillIntoRecords, OpenQueryFinder, QueryHistoryNext, QueryHistoryPrev, QuerySave,
            RunQueryAgain, TableAddColumn, TableApply, TableCatalogDrop, TableCatalogImport,
            TableCatalogNew, TableCatalogNext, TableCatalogOpen, TableCatalogPrev, TableCellCancel,
            TableCellCommit, TableCellEdit, TableCollapse, TableColumnMenu, TableDown,
            TableDropAccept, TableDropCancel, TableEditQuery, TableExpand, TableFilterOut,
            TableFilterValue, TableFirstColumn, TableFirstRow, TableFocusCatalog, TableFocusGrid,
            TableFocusQuery, TableFormatQuery, TableImport, TableJoinDrop, TableJoinPick,
            TableLastColumn, TableLastRow, TableLeft, TableMenuAccept, TableMenuClose,
            TableMenuNext, TableMenuPrev, TableNoticeClose, TablePageDown, TablePageUp,
            TableRedoQuery, TableRemoveChip, TableRight, TableRowClose, TableRowOpen, TableRun,
            TableSort, TableToggleLayout, TableUndoQuery, TableUp, TableView, ToggleSkippedRecords,
            ValueMenuCopyPath, ValueMenuFilter, ValueMenuFilterNot, ValueMenuOpen, ValueMenuSelect,
            ValueMenuSort,
        },
        terminal::Terminal,
        walkthrough::{
            OpenWalkthroughPicker, WalkthroughBackward, WalkthroughDone, WalkthroughForward,
            WalkthroughNext, WalkthroughNextAnnotation, WalkthroughOpen, WalkthroughPrev,
            WalkthroughPrevAnnotation, WalkthroughShowDescription, WalkthroughShowNarration,
        },
        window::{
            CloseWindow, NewWindow, RenameWindow, SendPaneNextWindow, SendPanePrevWindow,
            SetWindowOrder, TogglePaneGlobal,
        },
        workspace::{
            CloseWorkspace, CopyWorkspace, Mosh, NewWorkspace, ReloadEnv, RenameWorkspace, SetCwd,
            ShowCwd, Ssh, SwitchWorkspace, WorkspacePickerCloseSession, WorkspacePickerCreateSub,
            WorkspacePickerScopeToggle,
        },
    },
    param::{MissingSnafu, ParseFailureSnafu, WrongKindSnafu},
};
use snafu::OptionExt;
use std::{collections::HashMap, path::PathBuf, sync::OnceLock};

pub type CreateFn = fn(&[ParamValue]) -> Result<Box<dyn Action>, ParamError>;

pub struct RegistryEntry {
    pub def: &'static dyn ActionDef,
    pub create: CreateFn,
    /// How the palette spells this action for the user, from the def's
    /// [`ActionDef::command_name`] override or [`kebab`] of its name.
    pub command_name: String,
}

impl RegistryEntry {
    /// Whether the command palette's root lists this action as a command, which
    /// an alias or an explicit [`ActionDef::command_name`] makes it.
    ///
    /// The palette lists every other visible action under its `action` row,
    /// the lower-level API. So a user names a command by a word chosen for it,
    /// and reaches any other action by its own name under that row.
    pub fn is_command(&self) -> bool {
        self.def.command_name().is_some() || !self.def.aliases().is_empty()
    }
}

static REGISTRY: OnceLock<HashMap<&'static str, RegistryEntry>> = OnceLock::new();

/// Rewrite a PascalCase action name as the kebab-case token a user types, so
/// `SetCwd` reads as `set-cwd`.
///
/// A dash goes before every uppercase letter except a leading one, and the
/// result is lowercased throughout. A name that is already lowercase passes
/// through unchanged.
fn kebab(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    for (i, ch) in name.chars().enumerate() {
        if ch.is_uppercase() && i > 0 {
            out.push('-');
        }
        out.extend(ch.to_lowercase());
    }
    out
}

fn init() -> HashMap<&'static str, RegistryEntry> {
    let mut map = HashMap::with_capacity(16);
    let mut add = |def: &'static dyn ActionDef, create: CreateFn| {
        let command_name = def
            .command_name()
            .map(str::to_string)
            .unwrap_or_else(|| kebab(def.name()));
        map.insert(
            def.name(),
            RegistryEntry {
                def,
                create,
                command_name,
            },
        );
    };

    add(Quit::DEF, |_| Ok(Box::new(Quit)));
    add(ForceQuit::DEF, |_| Ok(Box::new(ForceQuit)));
    add(QuitAll::DEF, |_| Ok(Box::new(QuitAll)));
    add(ForceQuitAll::DEF, |_| Ok(Box::new(ForceQuitAll)));
    add(QuitAllConfirm::DEF, |_| Ok(Box::new(QuitAllConfirm)));
    add(QuitAllCancel::DEF, |_| Ok(Box::new(QuitAllCancel)));
    add(ShowVersion::DEF, |_| Ok(Box::new(ShowVersion)));
    add(OpenLogs::DEF, |params| {
        // The palette autospaces a submitted command, so a bare `logs` arrives
        // with an empty argument. That means the default target, not a target
        // literally named "".
        let target = params
            .first()
            .map(|param| {
                param.as_string().context(WrongKindSnafu {
                    name: "target",
                    expected: ParamKind::String,
                })
            })
            .transpose()?
            .filter(|target| !target.is_empty())
            .map(str::to_owned);
        Ok(Box::new(OpenLogs { target }))
    });
    add(Notify::DEF, |params| {
        let text = params
            .first()
            .context(MissingSnafu { name: "text" })?
            .as_string()
            .context(WrongKindSnafu {
                name: "text",
                expected: ParamKind::String,
            })?;
        Ok(Box::new(Notify {
            text: text.to_owned(),
        }))
    });
    add(SplitRight::DEF, |_| Ok(Box::new(SplitRight)));
    add(SplitDown::DEF, |_| Ok(Box::new(SplitDown)));
    add(SplitNewRight::DEF, |_| Ok(Box::new(SplitNewRight)));
    add(SplitNewDown::DEF, |_| Ok(Box::new(SplitNewDown)));
    add(FocusLeft::DEF, |_| Ok(Box::new(FocusLeft)));
    add(FocusRight::DEF, |_| Ok(Box::new(FocusRight)));
    add(FocusUp::DEF, |_| Ok(Box::new(FocusUp)));
    add(FocusDown::DEF, |_| Ok(Box::new(FocusDown)));
    add(FocusNext::DEF, |_| Ok(Box::new(FocusNext)));
    add(FocusPrev::DEF, |_| Ok(Box::new(FocusPrev)));
    add(MovePaneLeft::DEF, |_| Ok(Box::new(MovePaneLeft)));
    add(MovePaneDown::DEF, |_| Ok(Box::new(MovePaneDown)));
    add(MovePaneUp::DEF, |_| Ok(Box::new(MovePaneUp)));
    add(MovePaneRight::DEF, |_| Ok(Box::new(MovePaneRight)));
    add(MovePaneNext::DEF, |_| Ok(Box::new(MovePaneNext)));
    add(MovePanePrev::DEF, |_| Ok(Box::new(MovePanePrev)));
    add(FocusPane::DEF, |params| {
        let raw = params
            .first()
            .context(MissingSnafu { name: "index" })?
            .as_number()
            .context(WrongKindSnafu {
                name: "index",
                expected: ParamKind::Number,
            })?;
        if raw < 1.0 || raw.fract() != 0.0 {
            return ParseFailureSnafu {
                expected: ParamKind::Number,
                input: raw.to_string(),
            }
            .fail();
        }
        Ok(Box::new(FocusPane {
            index: raw as usize,
        }))
    });
    add(GotoTab::DEF, |params| {
        let raw = params
            .first()
            .context(MissingSnafu { name: "index" })?
            .as_number()
            .context(WrongKindSnafu {
                name: "index",
                expected: ParamKind::Number,
            })?;
        if raw < 1.0 || raw.fract() != 0.0 {
            return ParseFailureSnafu {
                expected: ParamKind::Number,
                input: raw.to_string(),
            }
            .fail();
        }
        Ok(Box::new(GotoTab {
            index: raw as usize,
        }))
    });
    add(RenameTab::DEF, |params| {
        // A present-but-empty argument (the palette's `tab-rename ` submit)
        // clears the override, so unlike OpenConfig an empty string is kept as
        // `Some("")` rather than folded to `None`. Only a fully absent argument
        // (the bare keybinding) is `None`, which opens the palette.
        let name = params
            .first()
            .map(|param| {
                param.as_string().context(WrongKindSnafu {
                    name: "name",
                    expected: ParamKind::String,
                })
            })
            .transpose()?
            .map(str::to_owned);
        Ok(Box::new(RenameTab { name }))
    });
    add(NewTab::DEF, |_| Ok(Box::new(NewTab)));
    add(NextTab::DEF, |_| Ok(Box::new(NextTab)));
    add(PrevTab::DEF, |_| Ok(Box::new(PrevTab)));
    add(MoveTabLeft::DEF, |_| Ok(Box::new(MoveTabLeft)));
    add(MoveTabRight::DEF, |_| Ok(Box::new(MoveTabRight)));
    add(CloseTab::DEF, |_| Ok(Box::new(CloseTab)));
    add(ToggleTab::DEF, |_| Ok(Box::new(ToggleTab)));
    add(ToggleTabBar::DEF, |_| Ok(Box::new(ToggleTabBar)));
    add(TogglePaneFade::DEF, |_| Ok(Box::new(TogglePaneFade)));
    add(ToggleRelativeNumbers::DEF, |_| {
        Ok(Box::new(ToggleRelativeNumbers))
    });
    add(ClosePane::DEF, |_| Ok(Box::new(ClosePane)));
    add(CloseOtherPanes::DEF, |_| Ok(Box::new(CloseOtherPanes)));
    add(TogglePaneWiden::DEF, |_| Ok(Box::new(TogglePaneWiden)));
    add(DetachPane::DEF, |_| Ok(Box::new(DetachPane)));
    add(ReattachPane::DEF, |_| Ok(Box::new(ReattachPane)));
    add(FloatToggle::DEF, |_| Ok(Box::new(FloatToggle)));
    add(NewWindow::DEF, |params| {
        let name = params
            .first()
            .map(|param| {
                param.as_string().context(WrongKindSnafu {
                    name: "name",
                    expected: ParamKind::String,
                })
            })
            .transpose()?
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        Ok(Box::new(NewWindow { name }))
    });
    add(CloseWindow::DEF, |_| Ok(Box::new(CloseWindow)));
    add(RenameWindow::DEF, |params| {
        let raw = params
            .first()
            .context(MissingSnafu { name: "name" })?
            .as_string()
            .context(WrongKindSnafu {
                name: "name",
                expected: ParamKind::String,
            })?;
        Ok(Box::new(RenameWindow {
            name: raw.to_owned(),
        }))
    });
    add(SetWindowOrder::DEF, |params| {
        let raw = params
            .first()
            .context(MissingSnafu { name: "order" })?
            .as_number()
            .context(WrongKindSnafu {
                name: "order",
                expected: ParamKind::Number,
            })?;
        if raw < 1.0 || raw.fract() != 0.0 {
            return ParseFailureSnafu {
                expected: ParamKind::Number,
                input: raw.to_string(),
            }
            .fail();
        }
        Ok(Box::new(SetWindowOrder {
            order: raw as usize,
        }))
    });
    add(SendPaneNextWindow::DEF, |_| {
        Ok(Box::new(SendPaneNextWindow))
    });
    add(SendPanePrevWindow::DEF, |_| {
        Ok(Box::new(SendPanePrevWindow))
    });
    add(TogglePaneGlobal::DEF, |_| Ok(Box::new(TogglePaneGlobal)));
    add(OpenCommandPalette::DEF, |_| {
        Ok(Box::new(OpenCommandPalette))
    });
    add(PaletteRefresh::DEF, |_| Ok(Box::new(PaletteRefresh)));
    add(OpenFileFinder::DEF, |_| Ok(Box::new(OpenFileFinder)));
    add(OpenFileFinderHSplit::DEF, |_| {
        Ok(Box::new(OpenFileFinderHSplit))
    });
    add(OpenFileFinderVSplit::DEF, |_| {
        Ok(Box::new(OpenFileFinderVSplit))
    });
    add(OpenChangedFilePicker::DEF, |_| {
        Ok(Box::new(OpenChangedFilePicker))
    });
    add(OpenBufferPicker::DEF, |_| Ok(Box::new(OpenBufferPicker)));
    add(OpenWorkspaceFileFinder::DEF, |_| {
        Ok(Box::new(OpenWorkspaceFileFinder))
    });
    add(FileFinderScopeToggle::DEF, |_| {
        Ok(Box::new(FileFinderScopeToggle))
    });
    add(OpenHelp::DEF, |_| Ok(Box::new(OpenHelp)));
    add(DiffFiles::DEF, |params| {
        // The palette autospaces a submitted command, so a bare `diff-files`
        // arrives with an empty argument. That means HEAD, not a revision
        // literally named "".
        let rev = params
            .first()
            .map(|param| {
                param.as_string().context(WrongKindSnafu {
                    name: "rev",
                    expected: ParamKind::String,
                })
            })
            .transpose()?
            .filter(|rev| !rev.is_empty())
            .map(str::to_owned);
        Ok(Box::new(DiffFiles { rev }))
    });
    add(ChangeWalkWrap::DEF, |_| Ok(Box::new(ChangeWalkWrap)));
    add(ToggleBlame::DEF, |_| Ok(Box::new(ToggleBlame)));
    add(BlameCard::DEF, |_| Ok(Box::new(BlameCard)));
    add(BlameCardClose::DEF, |_| Ok(Box::new(BlameCardClose)));
    add(BlameCopySha::DEF, |_| Ok(Box::new(BlameCopySha)));
    add(BlamePreview::DEF, |_| Ok(Box::new(BlamePreview)));
    add(BlameCheckout::DEF, |_| Ok(Box::new(BlameCheckout)));
    add(BlameParent::DEF, |_| Ok(Box::new(BlameParent)));
    add(CheckoutConfirmAccept::DEF, |_| {
        Ok(Box::new(CheckoutConfirmAccept))
    });
    add(CheckoutConfirmCancel::DEF, |_| {
        Ok(Box::new(CheckoutConfirmCancel))
    });
    add(CommitPreviewClose::DEF, |_| {
        Ok(Box::new(CommitPreviewClose))
    });
    add(CommitPreviewLineDown::DEF, |_| {
        Ok(Box::new(CommitPreviewLineDown))
    });
    add(CommitPreviewLineUp::DEF, |_| {
        Ok(Box::new(CommitPreviewLineUp))
    });
    add(CommitPreviewNextFile::DEF, |_| {
        Ok(Box::new(CommitPreviewNextFile))
    });
    add(CommitPreviewPrevFile::DEF, |_| {
        Ok(Box::new(CommitPreviewPrevFile))
    });
    add(CommitPreviewParent::DEF, |_| {
        Ok(Box::new(CommitPreviewParent))
    });
    add(DiffUnderline::DEF, |_| Ok(Box::new(DiffUnderline)));
    add(DiffBold::DEF, |_| Ok(Box::new(DiffBold)));
    add(DiffSyntax::DEF, |_| Ok(Box::new(DiffSyntax)));
    add(DiffAgainstIndex::DEF, |_| Ok(Box::new(DiffAgainstIndex)));
    add(DiffAgainstHead::DEF, |_| Ok(Box::new(DiffAgainstHead)));
    add(GitDiff::DEF, |_| Ok(Box::new(GitDiff)));
    add(GitDiffCached::DEF, |_| Ok(Box::new(GitDiffCached)));
    add(DiffBaseToggle::DEF, |_| Ok(Box::new(DiffBaseToggle)));
    add(DiffBaseEdit::DEF, |_| Ok(Box::new(DiffBaseEdit)));
    add(DiffPair::DEF, |_| Ok(Box::new(DiffPair)));
    add(DiffBack::DEF, |_| Ok(Box::new(DiffBack)));
    add(DiffForward::DEF, |_| Ok(Box::new(DiffForward)));
    add(Conflict::DEF, |_| Ok(Box::new(Conflict)));
    add(CloseConflict::DEF, |_| Ok(Box::new(CloseConflict)));
    add(ConflictPickOurs::DEF, |_| Ok(Box::new(ConflictPickOurs)));
    add(ConflictPickTheirs::DEF, |_| {
        Ok(Box::new(ConflictPickTheirs))
    });
    add(ConflictPickBoth::DEF, |_| Ok(Box::new(ConflictPickBoth)));
    add(ConflictPickOursLine::DEF, |_| {
        Ok(Box::new(ConflictPickOursLine))
    });
    add(ConflictPickTheirsLine::DEF, |_| {
        Ok(Box::new(ConflictPickTheirsLine))
    });
    add(ConflictResetChunk::DEF, |_| {
        Ok(Box::new(ConflictResetChunk))
    });
    add(ConflictNextChunk::DEF, |_| Ok(Box::new(ConflictNextChunk)));
    add(ConflictPrevChunk::DEF, |_| Ok(Box::new(ConflictPrevChunk)));
    add(ConflictNextFile::DEF, |_| Ok(Box::new(ConflictNextFile)));
    add(ConflictPrevFile::DEF, |_| Ok(Box::new(ConflictPrevFile)));
    add(ConflictApply::DEF, |_| Ok(Box::new(ConflictApply)));
    add(ToggleStageHunk::DEF, |_| Ok(Box::new(ToggleStageHunk)));
    add(ToggleStageLine::DEF, |_| Ok(Box::new(ToggleStageLine)));
    add(ToggleStageFile::DEF, |_| Ok(Box::new(ToggleStageFile)));
    add(ToggleStageAll::DEF, |_| Ok(Box::new(ToggleStageAll)));
    add(JumpToMoveSource::DEF, |_| Ok(Box::new(JumpToMoveSource)));
    add(JumpToMoveTarget::DEF, |_| Ok(Box::new(JumpToMoveTarget)));
    add(JumpToNextMoveSource::DEF, |_| {
        Ok(Box::new(JumpToNextMoveSource))
    });
    add(JumpToPrevMoveSource::DEF, |_| {
        Ok(Box::new(JumpToPrevMoveSource))
    });
    add(QueryMoveRelationships::DEF, |_| {
        Ok(Box::new(QueryMoveRelationships))
    });
    add(GotoNextDiagnostic::DEF, |_| {
        Ok(Box::new(GotoNextDiagnostic))
    });
    add(GotoPrevDiagnostic::DEF, |_| {
        Ok(Box::new(GotoPrevDiagnostic))
    });
    add(GotoDefinition::DEF, |_| Ok(Box::new(GotoDefinition)));
    add(GotoDeclaration::DEF, |_| Ok(Box::new(GotoDeclaration)));
    add(GotoTypeDefinition::DEF, |_| {
        Ok(Box::new(GotoTypeDefinition))
    });
    add(GotoImplementation::DEF, |_| {
        Ok(Box::new(GotoImplementation))
    });
    add(Hover::DEF, |_| Ok(Box::new(Hover)));
    add(CodeAction::DEF, |_| Ok(Box::new(CodeAction)));
    add(RenameSymbol::DEF, |_| Ok(Box::new(RenameSymbol)));
    add(OpenSymbolPicker::DEF, |_| Ok(Box::new(OpenSymbolPicker)));
    add(OpenWorkspaceSymbolPicker::DEF, |_| {
        Ok(Box::new(OpenWorkspaceSymbolPicker))
    });
    add(FormatSelections::DEF, |_| Ok(Box::new(FormatSelections)));
    add(Format::DEF, |_| Ok(Box::new(Format)));
    add(ReflowComment::DEF, |_| Ok(Box::new(ReflowComment)));
    add(ReviewNextCommit::DEF, |_| Ok(Box::new(ReviewNextCommit)));
    add(ReviewPrevCommit::DEF, |_| Ok(Box::new(ReviewPrevCommit)));
    add(ReviewDone::DEF, |_| Ok(Box::new(ReviewDone)));
    add(GitReview::DEF, |params| {
        let reference = params
            .first()
            .context(MissingSnafu { name: "reference" })?
            .as_string()
            .context(WrongKindSnafu {
                name: "reference",
                expected: ParamKind::String,
            })?;
        Ok(Box::new(GitReview {
            reference: reference.to_owned(),
        }))
    });
    add(Review::DEF, |params| {
        let optional = |index: usize, name: &'static str| {
            params
                .get(index)
                .map(|param| {
                    param
                        .as_string()
                        .map(str::to_owned)
                        .context(WrongKindSnafu {
                            name,
                            expected: ParamKind::String,
                        })
                })
                .transpose()
        };
        Ok(Box::new(Review {
            from: optional(0, "from")?,
            against: optional(1, "against")?,
        }))
    });
    add(AddSelectionBelow::DEF, |_| Ok(Box::new(AddSelectionBelow)));
    add(AddSelectionAbove::DEF, |_| Ok(Box::new(AddSelectionAbove)));
    add(MoveLeft::DEF, |_| Ok(Box::new(MoveLeft)));
    add(MoveRight::DEF, |_| Ok(Box::new(MoveRight)));
    add(MoveUp::DEF, |_| Ok(Box::new(MoveUp)));
    add(MoveDown::DEF, |_| Ok(Box::new(MoveDown)));
    add(MoveLineUp::DEF, |_| Ok(Box::new(MoveLineUp)));
    add(MoveLineDown::DEF, |_| Ok(Box::new(MoveLineDown)));
    add(PageUp::DEF, |_| Ok(Box::new(PageUp)));
    add(PageDown::DEF, |_| Ok(Box::new(PageDown)));
    add(HalfPageUp::DEF, |_| Ok(Box::new(HalfPageUp)));
    add(HalfPageDown::DEF, |_| Ok(Box::new(HalfPageDown)));
    add(MoveNextWordStart::DEF, |_| Ok(Box::new(MoveNextWordStart)));
    add(MoveNextWordEnd::DEF, |_| Ok(Box::new(MoveNextWordEnd)));
    add(MovePrevWordStart::DEF, |_| Ok(Box::new(MovePrevWordStart)));
    add(MovePrevWordEnd::DEF, |_| Ok(Box::new(MovePrevWordEnd)));
    add(MoveNextLongWordStart::DEF, |_| {
        Ok(Box::new(MoveNextLongWordStart))
    });
    add(MoveNextLongWordEnd::DEF, |_| {
        Ok(Box::new(MoveNextLongWordEnd))
    });
    add(MovePrevLongWordStart::DEF, |_| {
        Ok(Box::new(MovePrevLongWordStart))
    });
    add(MovePrevLongWordEnd::DEF, |_| {
        Ok(Box::new(MovePrevLongWordEnd))
    });
    add(ExtendLeft::DEF, |_| Ok(Box::new(ExtendLeft)));
    add(ExtendRight::DEF, |_| Ok(Box::new(ExtendRight)));
    add(ExtendUp::DEF, |_| Ok(Box::new(ExtendUp)));
    add(ExtendDown::DEF, |_| Ok(Box::new(ExtendDown)));
    add(ExtendLineUp::DEF, |_| Ok(Box::new(ExtendLineUp)));
    add(ExtendLineDown::DEF, |_| Ok(Box::new(ExtendLineDown)));
    add(ExtendNextWordStart::DEF, |_| {
        Ok(Box::new(ExtendNextWordStart))
    });
    add(ExtendNextWordEnd::DEF, |_| Ok(Box::new(ExtendNextWordEnd)));
    add(ExpandSelection::DEF, |_| Ok(Box::new(ExpandSelection)));
    add(ShrinkSelection::DEF, |_| Ok(Box::new(ShrinkSelection)));
    add(SelectNextSibling::DEF, |_| Ok(Box::new(SelectNextSibling)));
    add(SelectPrevSibling::DEF, |_| Ok(Box::new(SelectPrevSibling)));
    add(SelectAllSiblings::DEF, |_| Ok(Box::new(SelectAllSiblings)));
    add(SelectAllChildren::DEF, |_| Ok(Box::new(SelectAllChildren)));
    add(MoveParentNodeStart::DEF, |_| {
        Ok(Box::new(MoveParentNodeStart))
    });
    add(MoveParentNodeEnd::DEF, |_| Ok(Box::new(MoveParentNodeEnd)));
    add(ExtendMoveParentNodeStart::DEF, |_| {
        Ok(Box::new(ExtendMoveParentNodeStart))
    });
    add(ExtendMoveParentNodeEnd::DEF, |_| {
        Ok(Box::new(ExtendMoveParentNodeEnd))
    });
    add(SaveSelection::DEF, |_| Ok(Box::new(SaveSelection)));
    add(JumpBackward::DEF, |_| Ok(Box::new(JumpBackward)));
    add(JumpForward::DEF, |_| Ok(Box::new(JumpForward)));
    add(OpenJumplistPicker::DEF, |_| {
        Ok(Box::new(OpenJumplistPicker))
    });
    add(OpenWalkthroughPicker::DEF, |_| {
        Ok(Box::new(OpenWalkthroughPicker))
    });
    add(OpenPaneFinder::DEF, |_| Ok(Box::new(OpenPaneFinder)));
    add(OpenLastPicker::DEF, |_| Ok(Box::new(OpenLastPicker)));
    add(OpenDiagnosticsPicker::DEF, |_| {
        Ok(Box::new(OpenDiagnosticsPicker))
    });
    add(OpenWorkspaceDiagnosticsPicker::DEF, |_| {
        Ok(Box::new(OpenWorkspaceDiagnosticsPicker))
    });
    add(OpenCodeSearch::DEF, |_| Ok(Box::new(OpenCodeSearch)));
    add(CodeSearchSelect::DEF, |_| Ok(Box::new(CodeSearchSelect)));
    add(CodeSearchClose::DEF, |_| Ok(Box::new(CodeSearchClose)));
    add(CodeSearchModeToggle::DEF, |_| {
        Ok(Box::new(CodeSearchModeToggle))
    });
    add(PickerNext::DEF, |_| Ok(Box::new(PickerNext)));
    add(PickerPrev::DEF, |_| Ok(Box::new(PickerPrev)));
    add(PickerPageDown::DEF, |_| Ok(Box::new(PickerPageDown)));
    add(PickerPageUp::DEF, |_| Ok(Box::new(PickerPageUp)));
    add(PickerComplete::DEF, |_| Ok(Box::new(PickerComplete)));
    add(PickerFirst::DEF, |_| Ok(Box::new(PickerFirst)));
    add(PickerLast::DEF, |_| Ok(Box::new(PickerLast)));
    add(PickerDetailDown::DEF, |_| Ok(Box::new(PickerDetailDown)));
    add(PickerDetailUp::DEF, |_| Ok(Box::new(PickerDetailUp)));
    add(PickerDelete::DEF, |_| Ok(Box::new(PickerDelete)));
    add(PickerRename::DEF, |_| Ok(Box::new(PickerRename)));
    add(CommitPickerNextBranch::DEF, |_| {
        Ok(Box::new(CommitPickerNextBranch))
    });
    add(CommitPickerPrevBranch::DEF, |_| {
        Ok(Box::new(CommitPickerPrevBranch))
    });
    add(CommitPickerColumnCycle::DEF, |_| {
        Ok(Box::new(CommitPickerColumnCycle))
    });
    add(CommitPickerDrillIn::DEF, |_| {
        Ok(Box::new(CommitPickerDrillIn))
    });
    add(CommitPickerBack::DEF, |_| Ok(Box::new(CommitPickerBack)));
    add(SplitSelection::DEF, |_| Ok(Box::new(SplitSelection)));
    add(SelectRegex::DEF, |_| Ok(Box::new(SelectRegex)));
    add(KeepSelections::DEF, |_| Ok(Box::new(KeepSelections)));
    add(RemoveSelections::DEF, |_| Ok(Box::new(RemoveSelections)));
    add(RecordMacro::DEF, |_| Ok(Box::new(RecordMacro)));
    add(ReplayMacro::DEF, |_| Ok(Box::new(ReplayMacro)));
    add(ShellPipe::DEF, |_| Ok(Box::new(ShellPipe)));
    add(ShellPipeTo::DEF, |_| Ok(Box::new(ShellPipeTo)));
    add(ShellInsertOutput::DEF, |_| Ok(Box::new(ShellInsertOutput)));
    add(ShellAppendOutput::DEF, |_| Ok(Box::new(ShellAppendOutput)));
    add(ShellKeepPipe::DEF, |_| Ok(Box::new(ShellKeepPipe)));
    add(SaveBuffer::DEF, |_| Ok(Box::new(SaveBuffer)));
    add(ForceSaveBuffer::DEF, |_| Ok(Box::new(ForceSaveBuffer)));
    add(ReloadBuffer::DEF, |_| Ok(Box::new(ReloadBuffer)));
    add(ForceReloadBuffer::DEF, |_| Ok(Box::new(ForceReloadBuffer)));
    add(ReloadAll::DEF, |_| Ok(Box::new(ReloadAll)));
    add(ForceReloadAll::DEF, |_| Ok(Box::new(ForceReloadAll)));
    add(FollowChanges::DEF, |_| Ok(Box::new(FollowChanges)));
    add(LiveReload::DEF, |_| Ok(Box::new(LiveReload)));
    add(FollowReload::DEF, |_| Ok(Box::new(FollowReload)));
    add(FontSizeInc::DEF, |_| Ok(Box::new(FontSizeInc)));
    add(FontSizeDec::DEF, |_| Ok(Box::new(FontSizeDec)));
    add(OpenConfig::DEF, |params| {
        // The palette autospaces a submitted command, so a bare `open-config`
        // arrives with an empty argument. That means the default target, not a
        // target literally named "".
        let target = params
            .first()
            .map(|param| {
                param.as_string().context(WrongKindSnafu {
                    name: "target",
                    expected: ParamKind::String,
                })
            })
            .transpose()?
            .filter(|target| !target.is_empty())
            .map(str::to_owned);
        Ok(Box::new(OpenConfig { target }))
    });
    add(ToggleMinimap::DEF, |_| Ok(Box::new(ToggleMinimap)));
    add(ToggleWrap::DEF, |_| Ok(Box::new(ToggleWrap)));
    add(ToggleKeyHints::DEF, |_| Ok(Box::new(ToggleKeyHints)));
    add(DismissKeyHints::DEF, |_| Ok(Box::new(DismissKeyHints)));
    add(PinMode::DEF, |_| Ok(Box::new(PinMode)));
    add(WriteQuit::DEF, |_| Ok(Box::new(WriteQuit)));
    add(ForceWriteQuit::DEF, |_| Ok(Box::new(ForceWriteQuit)));
    add(CloseBuffer::DEF, |_| Ok(Box::new(CloseBuffer)));
    add(ForceCloseBuffer::DEF, |_| Ok(Box::new(ForceCloseBuffer)));
    add(CloseAllBuffers::DEF, |_| Ok(Box::new(CloseAllBuffers)));
    add(ForceCloseAllBuffers::DEF, |_| {
        Ok(Box::new(ForceCloseAllBuffers))
    });
    add(CloseOtherBuffers::DEF, |_| Ok(Box::new(CloseOtherBuffers)));
    add(ForceCloseOtherBuffers::DEF, |_| {
        Ok(Box::new(ForceCloseOtherBuffers))
    });
    add(GotoLastAccessed::DEF, |_| Ok(Box::new(GotoLastAccessed)));
    add(AcceptCompletion::DEF, |_| Ok(Box::new(AcceptCompletion)));
    add(SmartTab::DEF, |_| Ok(Box::new(SmartTab)));
    add(InsertTab::DEF, |_| Ok(Box::new(InsertTab)));
    add(TriggerCompletion::DEF, |_| Ok(Box::new(TriggerCompletion)));
    add(FindNextChar::DEF, |_| Ok(Box::new(FindNextChar)));
    add(FindPrevChar::DEF, |_| Ok(Box::new(FindPrevChar)));
    add(TillNextChar::DEF, |_| Ok(Box::new(TillNextChar)));
    add(TillPrevChar::DEF, |_| Ok(Box::new(TillPrevChar)));
    add(ExtendFindNextChar::DEF, |_| {
        Ok(Box::new(ExtendFindNextChar))
    });
    add(ExtendFindPrevChar::DEF, |_| {
        Ok(Box::new(ExtendFindPrevChar))
    });
    add(ExtendTillNextChar::DEF, |_| {
        Ok(Box::new(ExtendTillNextChar))
    });
    add(ExtendTillPrevChar::DEF, |_| {
        Ok(Box::new(ExtendTillPrevChar))
    });
    add(SetMark::DEF, |_| Ok(Box::new(SetMark)));
    add(GotoMark::DEF, |_| Ok(Box::new(GotoMark)));
    add(GotoMarkExact::DEF, |_| Ok(Box::new(GotoMarkExact)));
    add(SurroundAdd::DEF, |_| Ok(Box::new(SurroundAdd)));
    add(SurroundReplace::DEF, |_| Ok(Box::new(SurroundReplace)));
    add(SurroundDelete::DEF, |_| Ok(Box::new(SurroundDelete)));
    add(SelectTextobjectAround::DEF, |_| {
        Ok(Box::new(SelectTextobjectAround))
    });
    add(SelectTextobjectInner::DEF, |_| {
        Ok(Box::new(SelectTextobjectInner))
    });
    add(OpenSearchInput::DEF, |_| Ok(Box::new(OpenSearchInput)));
    add(OpenReverseSearchInput::DEF, |_| {
        Ok(Box::new(OpenReverseSearchInput))
    });
    add(SearchNext::DEF, |_| Ok(Box::new(SearchNext)));
    add(SearchPrev::DEF, |_| Ok(Box::new(SearchPrev)));
    add(ExtendSearchNext::DEF, |_| Ok(Box::new(ExtendSearchNext)));
    add(ExtendSearchPrev::DEF, |_| Ok(Box::new(ExtendSearchPrev)));
    add(SearchSelection::DEF, |_| Ok(Box::new(SearchSelection)));
    add(SearchSelectionDetectWordBoundaries::DEF, |_| {
        Ok(Box::new(SearchSelectionDetectWordBoundaries))
    });
    add(Yank::DEF, |_| Ok(Box::new(Yank)));
    add(PasteAfter::DEF, |_| Ok(Box::new(PasteAfter)));
    add(PasteBefore::DEF, |_| Ok(Box::new(PasteBefore)));
    add(ReplaceWithYanked::DEF, |_| Ok(Box::new(ReplaceWithYanked)));
    add(ReplaceWithClipboard::DEF, |_| {
        Ok(Box::new(ReplaceWithClipboard))
    });
    add(YankToClipboard::DEF, |_| Ok(Box::new(YankToClipboard)));
    add(YankMainToClipboard::DEF, |_| {
        Ok(Box::new(YankMainToClipboard))
    });
    add(PasteClipboardAfter::DEF, |_| {
        Ok(Box::new(PasteClipboardAfter))
    });
    add(PasteClipboardBefore::DEF, |_| {
        Ok(Box::new(PasteClipboardBefore))
    });
    add(SelectRegister::DEF, |_| Ok(Box::new(SelectRegister)));
    add(InsertRegister::DEF, |_| Ok(Box::new(InsertRegister)));
    add(RepeatLastMotion::DEF, |_| Ok(Box::new(RepeatLastMotion)));
    add(ExtendPrevWordStart::DEF, |_| {
        Ok(Box::new(ExtendPrevWordStart))
    });
    add(ExtendPrevWordEnd::DEF, |_| Ok(Box::new(ExtendPrevWordEnd)));
    add(ExtendNextLongWordStart::DEF, |_| {
        Ok(Box::new(ExtendNextLongWordStart))
    });
    add(ExtendNextLongWordEnd::DEF, |_| {
        Ok(Box::new(ExtendNextLongWordEnd))
    });
    add(ExtendPrevLongWordStart::DEF, |_| {
        Ok(Box::new(ExtendPrevLongWordStart))
    });
    add(ExtendPrevLongWordEnd::DEF, |_| {
        Ok(Box::new(ExtendPrevLongWordEnd))
    });
    add(GotoLineStart::DEF, |_| Ok(Box::new(GotoLineStart)));
    add(GotoLineEnd::DEF, |_| Ok(Box::new(GotoLineEnd)));
    add(GotoFirstNonwhitespace::DEF, |_| {
        Ok(Box::new(GotoFirstNonwhitespace))
    });
    add(EnterInsertMode::DEF, |_| Ok(Box::new(EnterInsertMode)));
    add(AppendMode::DEF, |_| Ok(Box::new(AppendMode)));
    add(InsertAtLineEnd::DEF, |_| Ok(Box::new(InsertAtLineEnd)));
    add(InsertAtLineStart::DEF, |_| Ok(Box::new(InsertAtLineStart)));
    add(OpenBelow::DEF, |_| Ok(Box::new(OpenBelow)));
    add(OpenAbove::DEF, |_| Ok(Box::new(OpenAbove)));
    add(ReplaceChar::DEF, |_| Ok(Box::new(ReplaceChar)));
    add(GotoFileStart::DEF, |_| Ok(Box::new(GotoFileStart)));
    add(GotoLastLine::DEF, |_| Ok(Box::new(GotoLastLine)));
    add(GotoLineNumber::DEF, |_| Ok(Box::new(GotoLineNumber)));
    add(GotoColumn::DEF, |_| Ok(Box::new(GotoColumn)));
    add(GotoCaller::DEF, |_| Ok(Box::new(GotoCaller)));
    add(GotoCallee::DEF, |_| Ok(Box::new(GotoCallee)));
    add(GotoReferences::DEF, |_| Ok(Box::new(GotoReferences)));
    add(GotoImplementors::DEF, |_| Ok(Box::new(GotoImplementors)));
    add(GotoDiffCallerUp::DEF, |_| Ok(Box::new(GotoDiffCallerUp)));
    add(GotoDiffCalleeDown::DEF, |_| {
        Ok(Box::new(GotoDiffCalleeDown))
    });
    add(MarkTrailStart::DEF, |_| Ok(Box::new(MarkTrailStart)));
    add(MarkTrailEnd::DEF, |_| Ok(Box::new(MarkTrailEnd)));
    add(TrailNext::DEF, |_| Ok(Box::new(TrailNext)));
    add(TrailPrev::DEF, |_| Ok(Box::new(TrailPrev)));
    add(TrailClear::DEF, |_| Ok(Box::new(TrailClear)));
    add(WalkthroughOpen::DEF, |params| {
        let slug = params
            .first()
            .context(MissingSnafu { name: "slug" })?
            .as_string()
            .context(WrongKindSnafu {
                name: "slug",
                expected: ParamKind::String,
            })?;
        Ok(Box::new(WalkthroughOpen {
            slug: slug.to_owned(),
        }))
    });
    add(WalkthroughNext::DEF, |_| Ok(Box::new(WalkthroughNext)));
    add(WalkthroughPrev::DEF, |_| Ok(Box::new(WalkthroughPrev)));
    add(WalkthroughNextAnnotation::DEF, |_| {
        Ok(Box::new(WalkthroughNextAnnotation))
    });
    add(WalkthroughPrevAnnotation::DEF, |_| {
        Ok(Box::new(WalkthroughPrevAnnotation))
    });
    add(WalkthroughForward::DEF, |_| {
        Ok(Box::new(WalkthroughForward))
    });
    add(WalkthroughBackward::DEF, |_| {
        Ok(Box::new(WalkthroughBackward))
    });
    add(WalkthroughShowNarration::DEF, |_| {
        Ok(Box::new(WalkthroughShowNarration))
    });
    add(WalkthroughShowDescription::DEF, |_| {
        Ok(Box::new(WalkthroughShowDescription))
    });
    add(WalkthroughDone::DEF, |_| Ok(Box::new(WalkthroughDone)));
    add(ExtendGotoColumn::DEF, |_| Ok(Box::new(ExtendGotoColumn)));
    add(GotoNextChange::DEF, |_| Ok(Box::new(GotoNextChange)));
    add(GotoPrevChange::DEF, |_| Ok(Box::new(GotoPrevChange)));
    add(GotoNextGitChange::DEF, |_| Ok(Box::new(GotoNextGitChange)));
    add(GotoPrevGitChange::DEF, |_| Ok(Box::new(GotoPrevGitChange)));
    add(GotoNextParagraph::DEF, |_| Ok(Box::new(GotoNextParagraph)));
    add(GotoPrevParagraph::DEF, |_| Ok(Box::new(GotoPrevParagraph)));
    add(ExtendGotoNextParagraph::DEF, |_| {
        Ok(Box::new(ExtendGotoNextParagraph))
    });
    add(ExtendGotoPrevParagraph::DEF, |_| {
        Ok(Box::new(ExtendGotoPrevParagraph))
    });
    add(GotoNextFunction::DEF, |_| Ok(Box::new(GotoNextFunction)));
    add(GotoPrevFunction::DEF, |_| Ok(Box::new(GotoPrevFunction)));
    add(GotoNextClass::DEF, |_| Ok(Box::new(GotoNextClass)));
    add(GotoPrevClass::DEF, |_| Ok(Box::new(GotoPrevClass)));
    add(GotoNextParameter::DEF, |_| Ok(Box::new(GotoNextParameter)));
    add(GotoPrevParameter::DEF, |_| Ok(Box::new(GotoPrevParameter)));
    add(GotoNextComment::DEF, |_| Ok(Box::new(GotoNextComment)));
    add(GotoPrevComment::DEF, |_| Ok(Box::new(GotoPrevComment)));
    add(GotoNextTest::DEF, |_| Ok(Box::new(GotoNextTest)));
    add(GotoPrevTest::DEF, |_| Ok(Box::new(GotoPrevTest)));
    add(GotoNextEntry::DEF, |_| Ok(Box::new(GotoNextEntry)));
    add(GotoPrevEntry::DEF, |_| Ok(Box::new(GotoPrevEntry)));
    add(GotoNextXmlElement::DEF, |_| {
        Ok(Box::new(GotoNextXmlElement))
    });
    add(GotoPrevXmlElement::DEF, |_| {
        Ok(Box::new(GotoPrevXmlElement))
    });
    add(MatchBrackets::DEF, |_| Ok(Box::new(MatchBrackets)));
    add(ExtendMatchBrackets::DEF, |_| {
        Ok(Box::new(ExtendMatchBrackets))
    });
    add(GotoWindowTop::DEF, |_| Ok(Box::new(GotoWindowTop)));
    add(GotoWindowCenter::DEF, |_| Ok(Box::new(GotoWindowCenter)));
    add(GotoWindowBottom::DEF, |_| Ok(Box::new(GotoWindowBottom)));
    add(GotoWord::DEF, |_| Ok(Box::new(GotoWord)));
    add(ExtendToWord::DEF, |_| Ok(Box::new(ExtendToWord)));
    add(GotoLastModification::DEF, |_| {
        Ok(Box::new(GotoLastModification))
    });
    add(AddNewlineBelow::DEF, |_| Ok(Box::new(AddNewlineBelow)));
    add(AddNewlineAbove::DEF, |_| Ok(Box::new(AddNewlineAbove)));
    add(GotoFirstDiagnostic::DEF, |_| {
        Ok(Box::new(GotoFirstDiagnostic))
    });
    add(GotoLastDiagnostic::DEF, |_| {
        Ok(Box::new(GotoLastDiagnostic))
    });
    add(GotoFirstChange::DEF, |_| Ok(Box::new(GotoFirstChange)));
    add(GotoLastChange::DEF, |_| Ok(Box::new(GotoLastChange)));
    add(Earlier::DEF, |_| Ok(Box::new(Earlier)));
    add(Later::DEF, |_| Ok(Box::new(Later)));
    add(ExtendGotoFirstNonwhitespace::DEF, |_| {
        Ok(Box::new(ExtendGotoFirstNonwhitespace))
    });
    add(ExtendGotoFileStart::DEF, |_| {
        Ok(Box::new(ExtendGotoFileStart))
    });
    add(ExtendGotoLastLine::DEF, |_| {
        Ok(Box::new(ExtendGotoLastLine))
    });
    add(ExtendGotoWindowTop::DEF, |_| {
        Ok(Box::new(ExtendGotoWindowTop))
    });
    add(ExtendGotoWindowCenter::DEF, |_| {
        Ok(Box::new(ExtendGotoWindowCenter))
    });
    add(ExtendGotoWindowBottom::DEF, |_| {
        Ok(Box::new(ExtendGotoWindowBottom))
    });
    add(AlignViewTop::DEF, |_| Ok(Box::new(AlignViewTop)));
    add(AlignViewCenter::DEF, |_| Ok(Box::new(AlignViewCenter)));
    add(AlignViewBottom::DEF, |_| Ok(Box::new(AlignViewBottom)));
    add(ScrollUp::DEF, |_| Ok(Box::new(ScrollUp)));
    add(ScrollDown::DEF, |_| Ok(Box::new(ScrollDown)));
    add(SwitchCase::DEF, |_| Ok(Box::new(SwitchCase)));
    add(SwitchToUppercase::DEF, |_| Ok(Box::new(SwitchToUppercase)));
    add(SwitchToLowercase::DEF, |_| Ok(Box::new(SwitchToLowercase)));
    add(Increment::DEF, |_| Ok(Box::new(Increment)));
    add(Decrement::DEF, |_| Ok(Box::new(Decrement)));
    add(DeleteSelection::DEF, |_| Ok(Box::new(DeleteSelection)));
    add(DeleteSelectionNoYank::DEF, |_| {
        Ok(Box::new(DeleteSelectionNoYank))
    });
    add(ChangeSelection::DEF, |_| Ok(Box::new(ChangeSelection)));
    add(ChangeSelectionNoYank::DEF, |_| {
        Ok(Box::new(ChangeSelectionNoYank))
    });
    add(Undo::DEF, |_| Ok(Box::new(Undo)));
    add(Redo::DEF, |_| Ok(Box::new(Redo)));
    add(CommitUndoCheckpoint::DEF, |_| {
        Ok(Box::new(CommitUndoCheckpoint))
    });
    add(IndentSelection::DEF, |_| Ok(Box::new(IndentSelection)));
    add(UnindentSelection::DEF, |_| Ok(Box::new(UnindentSelection)));
    add(ToggleComments::DEF, |_| Ok(Box::new(ToggleComments)));
    add(ToggleLineComments::DEF, |_| {
        Ok(Box::new(ToggleLineComments))
    });
    add(ToggleBlockComments::DEF, |_| {
        Ok(Box::new(ToggleBlockComments))
    });
    add(ToggleSyntaxHighlight::DEF, |_| {
        Ok(Box::new(ToggleSyntaxHighlight))
    });
    add(ToggleLspStatus::DEF, |_| Ok(Box::new(ToggleLspStatus)));
    add(ToggleInlayHints::DEF, |_| Ok(Box::new(ToggleInlayHints)));
    add(ExtendToLineStart::DEF, |_| Ok(Box::new(ExtendToLineStart)));
    add(ExtendToLineEnd::DEF, |_| Ok(Box::new(ExtendToLineEnd)));
    add(ExtendToFileStart::DEF, |_| Ok(Box::new(ExtendToFileStart)));
    add(ExtendGotoLineNumber::DEF, |_| {
        Ok(Box::new(ExtendGotoLineNumber))
    });
    add(CollapseSelection::DEF, |_| Ok(Box::new(CollapseSelection)));
    add(FlipSelections::DEF, |_| Ok(Box::new(FlipSelections)));
    add(EnsureSelectionsForward::DEF, |_| {
        Ok(Box::new(EnsureSelectionsForward))
    });
    add(SelectAll::DEF, |_| Ok(Box::new(SelectAll)));
    add(ExtendLineBelow::DEF, |_| Ok(Box::new(ExtendLineBelow)));
    add(ExtendToLineBounds::DEF, |_| {
        Ok(Box::new(ExtendToLineBounds))
    });
    add(ShrinkToLineBounds::DEF, |_| {
        Ok(Box::new(ShrinkToLineBounds))
    });
    add(KeepPrimarySelection::DEF, |_| {
        Ok(Box::new(KeepPrimarySelection))
    });
    add(RemovePrimarySelection::DEF, |_| {
        Ok(Box::new(RemovePrimarySelection))
    });
    add(MergeSelections::DEF, |_| Ok(Box::new(MergeSelections)));
    add(MergeConsecutiveSelections::DEF, |_| {
        Ok(Box::new(MergeConsecutiveSelections))
    });
    add(RotateSelectionsForward::DEF, |_| {
        Ok(Box::new(RotateSelectionsForward))
    });
    add(RotateSelectionsBackward::DEF, |_| {
        Ok(Box::new(RotateSelectionsBackward))
    });
    add(RotateSelectionContentsForward::DEF, |_| {
        Ok(Box::new(RotateSelectionContentsForward))
    });
    add(RotateSelectionContentsBackward::DEF, |_| {
        Ok(Box::new(RotateSelectionContentsBackward))
    });
    add(JoinSelections::DEF, |_| Ok(Box::new(JoinSelections)));
    add(JoinSelectionsSpace::DEF, |_| {
        Ok(Box::new(JoinSelectionsSpace))
    });
    add(TrimSelections::DEF, |_| Ok(Box::new(TrimSelections)));
    add(SplitSelectionOnNewline::DEF, |_| {
        Ok(Box::new(SplitSelectionOnNewline))
    });
    add(AlignSelections::DEF, |_| Ok(Box::new(AlignSelections)));
    add(OpenFile::DEF, |params| {
        let raw = params
            .first()
            .context(MissingSnafu { name: "path" })?
            .as_string()
            .context(WrongKindSnafu {
                name: "path",
                expected: ParamKind::String,
            })?;
        Ok(Box::new(OpenFile {
            path: PathBuf::from(raw),
        }))
    });
    add(AutoReload::DEF, |params| {
        let raw = params
            .first()
            .context(MissingSnafu { name: "state" })?
            .as_string()
            .context(WrongKindSnafu {
                name: "state",
                expected: ParamKind::String,
            })?;
        Ok(Box::new(AutoReload {
            state: raw.to_string(),
        }))
    });
    add(AutoReloadConfig::DEF, |params| {
        let raw = params
            .first()
            .context(MissingSnafu { name: "state" })?
            .as_string()
            .context(WrongKindSnafu {
                name: "state",
                expected: ParamKind::String,
            })?;
        Ok(Box::new(AutoReloadConfig {
            state: raw.to_string(),
        }))
    });
    add(OpenBuffer::DEF, |params| {
        let raw = params
            .first()
            .context(MissingSnafu { name: "path" })?
            .as_string()
            .context(WrongKindSnafu {
                name: "path",
                expected: ParamKind::String,
            })?;
        Ok(Box::new(OpenBuffer {
            path: PathBuf::from(raw),
        }))
    });
    add(NewBuffer::DEF, |_| Ok(Box::new(NewBuffer)));
    add(OpenRun::DEF, |_| Ok(Box::new(OpenRun)));
    add(SpawnClaude::DEF, |_| Ok(Box::new(SpawnClaude)));
    add(Terminal::DEF, |_| Ok(Box::new(Terminal)));
    add(RunSubmit::DEF, |_| Ok(Box::new(RunSubmit)));
    add(RunSubmitJob::DEF, |_| Ok(Box::new(RunSubmitJob)));
    add(RunInterrupt::DEF, |_| Ok(Box::new(RunInterrupt)));
    add(RunJobToggle::DEF, |_| Ok(Box::new(RunJobToggle)));
    add(JobGlance::DEF, |_| Ok(Box::new(JobGlance)));
    add(JobGlanceNext::DEF, |_| Ok(Box::new(JobGlanceNext)));
    add(JobGlancePrev::DEF, |_| Ok(Box::new(JobGlancePrev)));
    add(JobGlanceClose::DEF, |_| Ok(Box::new(JobGlanceClose)));
    add(JobOpen::DEF, |_| Ok(Box::new(JobOpen)));
    add(JobRerun::DEF, |_| Ok(Box::new(JobRerun)));
    add(JobInterrupt::DEF, |_| Ok(Box::new(JobInterrupt)));
    add(JobDismiss::DEF, |_| Ok(Box::new(JobDismiss)));
    add(Jobs::DEF, |_| Ok(Box::new(Jobs)));
    add(JobListScopeToggle::DEF, |_| {
        Ok(Box::new(JobListScopeToggle))
    });
    add(JobRerunLast::DEF, |_| Ok(Box::new(JobRerunLast)));
    add(RunToggleView::DEF, |_| Ok(Box::new(RunToggleView)));
    add(RunAgain::DEF, |_| Ok(Box::new(RunAgain)));
    add(RunBlockToPane::DEF, |_| Ok(Box::new(RunBlockToPane)));
    add(RunLocationList::DEF, |_| Ok(Box::new(RunLocationList)));
    add(RunHistoryPrev::DEF, |_| Ok(Box::new(RunHistoryPrev)));
    add(RunHistoryNext::DEF, |_| Ok(Box::new(RunHistoryNext)));
    add(HelpScopeToggle::DEF, |_| Ok(Box::new(HelpScopeToggle)));
    add(WorkspacePickerScopeToggle::DEF, |_| {
        Ok(Box::new(WorkspacePickerScopeToggle))
    });
    add(WorkspacePickerCreateSub::DEF, |_| {
        Ok(Box::new(WorkspacePickerCreateSub))
    });
    add(WorkspacePickerCloseSession::DEF, |_| {
        Ok(Box::new(WorkspacePickerCloseSession))
    });
    add(CloseHelp::DEF, |_| Ok(Box::new(CloseHelp)));
    add(TableView::DEF, |_| Ok(Box::new(TableView)));
    add(TableDown::DEF, |_| Ok(Box::new(TableDown)));
    add(TableUp::DEF, |_| Ok(Box::new(TableUp)));
    add(TableLeft::DEF, |_| Ok(Box::new(TableLeft)));
    add(TableRight::DEF, |_| Ok(Box::new(TableRight)));
    add(TableFirstRow::DEF, |_| Ok(Box::new(TableFirstRow)));
    add(TableLastRow::DEF, |_| Ok(Box::new(TableLastRow)));
    add(TablePageDown::DEF, |_| Ok(Box::new(TablePageDown)));
    add(TablePageUp::DEF, |_| Ok(Box::new(TablePageUp)));
    add(TableFirstColumn::DEF, |_| Ok(Box::new(TableFirstColumn)));
    add(TableLastColumn::DEF, |_| Ok(Box::new(TableLastColumn)));
    add(TableEditQuery::DEF, |_| Ok(Box::new(TableEditQuery)));
    add(TableFocusQuery::DEF, |_| Ok(Box::new(TableFocusQuery)));
    add(TableFocusGrid::DEF, |_| Ok(Box::new(TableFocusGrid)));
    add(TableRun::DEF, |_| Ok(Box::new(TableRun)));
    add(RunQueryAgain::DEF, |_| Ok(Box::new(RunQueryAgain)));
    add(ToggleSkippedRecords::DEF, |_| {
        Ok(Box::new(ToggleSkippedRecords))
    });
    add(TableToggleLayout::DEF, |_| Ok(Box::new(TableToggleLayout)));
    add(TableExpand::DEF, |_| Ok(Box::new(TableExpand)));
    add(TableCollapse::DEF, |_| Ok(Box::new(TableCollapse)));
    add(TableRowOpen::DEF, |_| Ok(Box::new(TableRowOpen)));
    add(TableRowClose::DEF, |_| Ok(Box::new(TableRowClose)));
    add(TableAddColumn::DEF, |_| Ok(Box::new(TableAddColumn)));
    add(TableSort::DEF, |_| Ok(Box::new(TableSort)));
    add(TableFilterValue::DEF, |_| Ok(Box::new(TableFilterValue)));
    add(TableFilterOut::DEF, |_| Ok(Box::new(TableFilterOut)));
    add(TableRemoveChip::DEF, |_| Ok(Box::new(TableRemoveChip)));
    add(TableUndoQuery::DEF, |_| Ok(Box::new(TableUndoQuery)));
    add(TableRedoQuery::DEF, |_| Ok(Box::new(TableRedoQuery)));
    add(TableColumnMenu::DEF, |_| Ok(Box::new(TableColumnMenu)));
    add(TableMenuNext::DEF, |_| Ok(Box::new(TableMenuNext)));
    add(TableMenuPrev::DEF, |_| Ok(Box::new(TableMenuPrev)));
    add(TableMenuClose::DEF, |_| Ok(Box::new(TableMenuClose)));
    add(TableMenuAccept::DEF, |_| Ok(Box::new(TableMenuAccept)));
    add(TableFormatQuery::DEF, |_| Ok(Box::new(TableFormatQuery)));
    add(TableFocusCatalog::DEF, |_| Ok(Box::new(TableFocusCatalog)));
    add(TableCatalogNext::DEF, |_| Ok(Box::new(TableCatalogNext)));
    add(TableCatalogPrev::DEF, |_| Ok(Box::new(TableCatalogPrev)));
    add(TableCatalogOpen::DEF, |_| Ok(Box::new(TableCatalogOpen)));
    add(TableCatalogImport::DEF, |_| {
        Ok(Box::new(TableCatalogImport))
    });
    add(TableCatalogNew::DEF, |_| Ok(Box::new(TableCatalogNew)));
    add(TableCatalogDrop::DEF, |_| Ok(Box::new(TableCatalogDrop)));
    add(TableDropAccept::DEF, |_| Ok(Box::new(TableDropAccept)));
    add(TableDropCancel::DEF, |_| Ok(Box::new(TableDropCancel)));
    add(TableJoinPick::DEF, |_| Ok(Box::new(TableJoinPick)));
    add(TableJoinDrop::DEF, |_| Ok(Box::new(TableJoinDrop)));
    add(TableApply::DEF, |_| Ok(Box::new(TableApply)));
    add(ApplyQueryWrites::DEF, |_| Ok(Box::new(ApplyQueryWrites)));
    add(DrillIntoRecords::DEF, |_| Ok(Box::new(DrillIntoRecords)));
    add(DrillBack::DEF, |_| Ok(Box::new(DrillBack)));
    add(DiscardQueryWrites::DEF, |_| {
        Ok(Box::new(DiscardQueryWrites))
    });
    add(CancelQueryRun::DEF, |_| Ok(Box::new(CancelQueryRun)));
    add(QueryHistoryPrev::DEF, |_| Ok(Box::new(QueryHistoryPrev)));
    add(QueryHistoryNext::DEF, |_| Ok(Box::new(QueryHistoryNext)));
    add(QuerySave::DEF, |params| {
        let name = params
            .first()
            .context(MissingSnafu { name: "name" })?
            .as_string()
            .context(WrongKindSnafu {
                name: "name",
                expected: ParamKind::String,
            })?;
        Ok(Box::new(QuerySave {
            name: name.to_owned(),
        }))
    });
    add(OpenQueryFinder::DEF, |_| Ok(Box::new(OpenQueryFinder)));
    add(ValueMenuOpen::DEF, |_| Ok(Box::new(ValueMenuOpen)));
    add(ValueMenuFilter::DEF, |_| Ok(Box::new(ValueMenuFilter)));
    add(ValueMenuFilterNot::DEF, |_| {
        Ok(Box::new(ValueMenuFilterNot))
    });
    add(ValueMenuSort::DEF, |_| Ok(Box::new(ValueMenuSort)));
    add(ValueMenuSelect::DEF, |_| Ok(Box::new(ValueMenuSelect)));
    add(ValueMenuCopyPath::DEF, |_| Ok(Box::new(ValueMenuCopyPath)));
    add(TableImport::DEF, |_| Ok(Box::new(TableImport)));
    add(TableNoticeClose::DEF, |_| Ok(Box::new(TableNoticeClose)));
    add(DataDiffOpen::DEF, |_| Ok(Box::new(DataDiffOpen)));
    add(ToggleDataView::DEF, |_| Ok(Box::new(ToggleDataView)));
    add(ShowDataView::DEF, |_| Ok(Box::new(ShowDataView)));
    add(ShowText::DEF, |_| Ok(Box::new(ShowText)));
    add(CycleDataView::DEF, |_| Ok(Box::new(CycleDataView)));
    add(ApplyDataFix::DEF, |_| Ok(Box::new(ApplyDataFix)));
    add(ApplyDataFixes::DEF, |_| Ok(Box::new(ApplyDataFixes)));
    add(CopyDataPath::DEF, |_| Ok(Box::new(CopyDataPath)));
    add(ToggleViewFormat::DEF, |_| Ok(Box::new(ToggleViewFormat)));
    add(SortKeys::DEF, |_| Ok(Box::new(SortKeys)));
    add(SortData::DEF, |params| {
        let raw = params
            .first()
            .context(MissingSnafu { name: "what" })?
            .as_string()
            .context(WrongKindSnafu {
                name: "what",
                expected: ParamKind::String,
            })?;
        Ok(Box::new(SortData {
            what: raw.to_string(),
        }))
    });
    add(TableCellEdit::DEF, |_| Ok(Box::new(TableCellEdit)));
    add(TableCellCancel::DEF, |_| Ok(Box::new(TableCellCancel)));
    add(TableCellCommit::DEF, |_| Ok(Box::new(TableCellCommit)));
    add(ToggleFold::DEF, |_| Ok(Box::new(ToggleFold)));
    add(ToggleDockRight::DEF, |_| Ok(Box::new(ToggleDockRight)));
    add(ToggleDockLeft::DEF, |_| Ok(Box::new(ToggleDockLeft)));
    add(OpenCommits::DEF, |_| Ok(Box::new(OpenCommits)));
    add(CloseCommits::DEF, |_| Ok(Box::new(CloseCommits)));
    add(CommitsNext::DEF, |_| Ok(Box::new(CommitsNext)));
    add(CommitsPrev::DEF, |_| Ok(Box::new(CommitsPrev)));
    add(CommitsPageDown::DEF, |_| Ok(Box::new(CommitsPageDown)));
    add(CommitsPageUp::DEF, |_| Ok(Box::new(CommitsPageUp)));
    add(CommitsDetailDown::DEF, |_| Ok(Box::new(CommitsDetailDown)));
    add(CommitsDetailUp::DEF, |_| Ok(Box::new(CommitsDetailUp)));
    add(CommitsFirst::DEF, |_| Ok(Box::new(CommitsFirst)));
    add(CommitsLast::DEF, |_| Ok(Box::new(CommitsLast)));
    add(CommitsRefresh::DEF, |_| Ok(Box::new(CommitsRefresh)));
    add(CommitsOpenReview::DEF, |_| Ok(Box::new(CommitsOpenReview)));
    add(DiffChanges::DEF, |_| Ok(Box::new(DiffChanges)));
    add(GitStatus::DEF, |_| Ok(Box::new(GitStatus)));
    add(CloseGitStatus::DEF, |_| Ok(Box::new(CloseGitStatus)));
    add(GitStatusNext::DEF, |_| Ok(Box::new(GitStatusNext)));
    add(GitStatusPrev::DEF, |_| Ok(Box::new(GitStatusPrev)));
    add(GitStatusOpen::DEF, |_| Ok(Box::new(GitStatusOpen)));
    add(GitStatusStage::DEF, |_| Ok(Box::new(GitStatusStage)));
    add(GitStatusUnstage::DEF, |_| Ok(Box::new(GitStatusUnstage)));
    add(GitStatusTakeOurs::DEF, |_| Ok(Box::new(GitStatusTakeOurs)));
    add(GitStatusTakeTheirs::DEF, |_| {
        Ok(Box::new(GitStatusTakeTheirs))
    });
    add(GitStatusCommit::DEF, |_| Ok(Box::new(GitStatusCommit)));
    add(GitStatusAbort::DEF, |_| Ok(Box::new(GitStatusAbort)));
    add(GitStatusSkip::DEF, |_| Ok(Box::new(GitStatusSkip)));
    add(GitStatusBold::DEF, |_| Ok(Box::new(GitStatusBold)));
    add(GitStatusSyntax::DEF, |_| Ok(Box::new(GitStatusSyntax)));
    add(GitStatusView::DEF, |_| Ok(Box::new(GitStatusView)));
    add(CloseDiffChanges::DEF, |_| Ok(Box::new(CloseDiffChanges)));
    add(DiffChangesNext::DEF, |_| Ok(Box::new(DiffChangesNext)));
    add(DiffChangesPrev::DEF, |_| Ok(Box::new(DiffChangesPrev)));
    add(DiffChangesPageDown::DEF, |_| {
        Ok(Box::new(DiffChangesPageDown))
    });
    add(DiffChangesPageUp::DEF, |_| Ok(Box::new(DiffChangesPageUp)));
    add(DiffChangesHalfPageDown::DEF, |_| {
        Ok(Box::new(DiffChangesHalfPageDown))
    });
    add(DiffChangesHalfPageUp::DEF, |_| {
        Ok(Box::new(DiffChangesHalfPageUp))
    });
    add(DiffChangesFirst::DEF, |_| Ok(Box::new(DiffChangesFirst)));
    add(DiffChangesLast::DEF, |_| Ok(Box::new(DiffChangesLast)));
    add(DiffChangesOpen::DEF, |_| Ok(Box::new(DiffChangesOpen)));
    add(DiffChangesExpandUp::DEF, |_| {
        Ok(Box::new(DiffChangesExpandUp))
    });
    add(DiffChangesExpandDown::DEF, |_| {
        Ok(Box::new(DiffChangesExpandDown))
    });
    add(DiffChangesExpandAll::DEF, |_| {
        Ok(Box::new(DiffChangesExpandAll))
    });
    add(DiffChangesCollapse::DEF, |_| {
        Ok(Box::new(DiffChangesCollapse))
    });
    add(GitLs::DEF, |params| {
        // The palette autospaces a submitted command, so a bare `git log`
        // arrives with an empty argument. That means HEAD, not a revision
        // literally named "".
        let rev = params
            .first()
            .map(|param| {
                param.as_string().context(WrongKindSnafu {
                    name: "rev",
                    expected: ParamKind::String,
                })
            })
            .transpose()?
            .filter(|rev| !rev.is_empty())
            .map(str::to_owned);
        Ok(Box::new(GitLs { rev }))
    });
    add(GitCheckout::DEF, |params| {
        let reference = params
            .first()
            .context(MissingSnafu { name: "reference" })?
            .as_string()
            .context(WrongKindSnafu {
                name: "reference",
                expected: ParamKind::String,
            })?;
        Ok(Box::new(GitCheckout {
            reference: reference.to_owned(),
        }))
    });
    add(GitMerge::DEF, |params| {
        let branch = params
            .first()
            .context(MissingSnafu { name: "branch" })?
            .as_string()
            .context(WrongKindSnafu {
                name: "branch",
                expected: ParamKind::String,
            })?;
        Ok(Box::new(GitMerge {
            branch: branch.to_owned(),
        }))
    });
    add(GitMergeAbort::DEF, |_| Ok(Box::new(GitMergeAbort)));
    add(GitMergeContinue::DEF, |_| Ok(Box::new(GitMergeContinue)));
    add(GitBranch::DEF, |_| Ok(Box::new(GitBranch)));
    add(GitCommit::DEF, |_| Ok(Box::new(GitCommit)));
    add(GitAmend::DEF, |_| Ok(Box::new(GitAmend)));
    add(GitAdd::DEF, |params| {
        // The palette autospaces a submitted command, so a bare `git add`
        // arrives with an empty argument. That stages every tracked change,
        // not a file literally named "".
        let path = params
            .first()
            .map(|param| {
                param.as_string().context(WrongKindSnafu {
                    name: "path",
                    expected: ParamKind::String,
                })
            })
            .transpose()?
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        Ok(Box::new(GitAdd { path }))
    });
    add(CommitTrayToggle::DEF, |_| Ok(Box::new(CommitTrayToggle)));
    add(CommitTrayNext::DEF, |_| Ok(Box::new(CommitTrayNext)));
    add(CommitTrayPrev::DEF, |_| Ok(Box::new(CommitTrayPrev)));
    add(CommitTrayScrollDown::DEF, |_| {
        Ok(Box::new(CommitTrayScrollDown))
    });
    add(CommitTrayScrollUp::DEF, |_| {
        Ok(Box::new(CommitTrayScrollUp))
    });
    add(CommitTrayStage::DEF, |_| Ok(Box::new(CommitTrayStage)));
    add(CommitTrayOpen::DEF, |_| Ok(Box::new(CommitTrayOpen)));
    add(GitReset::DEF, |params| {
        // The palette autospaces a submitted command, so a bare `git reset`
        // arrives with an empty argument. That unstages every staged change,
        // not a file literally named "".
        let path = params
            .first()
            .map(|param| {
                param.as_string().context(WrongKindSnafu {
                    name: "path",
                    expected: ParamKind::String,
                })
            })
            .transpose()?
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        Ok(Box::new(GitReset { path }))
    });
    add(GitStash::DEF, |_| Ok(Box::new(GitStash)));
    add(GitStashPush::DEF, |params| {
        let message = params
            .first()
            .map(|param| {
                param.as_string().context(WrongKindSnafu {
                    name: "message",
                    expected: ParamKind::String,
                })
            })
            .transpose()?
            .filter(|message| !message.is_empty())
            .map(str::to_owned);
        Ok(Box::new(GitStashPush { message }))
    });
    add(GitStashPop::DEF, |_| Ok(Box::new(GitStashPop)));
    add(GitStashList::DEF, |_| Ok(Box::new(GitStashList)));
    add(EnterRebase::DEF, |_| Ok(Box::new(EnterRebase)));
    add(GitRebase::DEF, |params| {
        // The palette autospaces a submitted command, so a bare `git rebase`
        // arrives with an empty argument. That means the commits list, not a
        // revision literally named "".
        let rev = params
            .first()
            .map(|param| {
                param.as_string().context(WrongKindSnafu {
                    name: "rev",
                    expected: ParamKind::String,
                })
            })
            .transpose()?
            .filter(|rev| !rev.is_empty())
            .map(str::to_owned);
        Ok(Box::new(GitRebase { rev }))
    });
    add(GitRebaseContinue::DEF, |_| Ok(Box::new(GitRebaseContinue)));
    add(GitRebaseAbort::DEF, |_| Ok(Box::new(GitRebaseAbort)));
    add(AbortRebase::DEF, |_| Ok(Box::new(AbortRebase)));
    add(ExecuteRebase::DEF, |_| Ok(Box::new(ExecuteRebase)));
    add(RebaseNext::DEF, |_| Ok(Box::new(RebaseNext)));
    add(RebasePrev::DEF, |_| Ok(Box::new(RebasePrev)));
    add(RebaseMoveUp::DEF, |_| Ok(Box::new(RebaseMoveUp)));
    add(RebaseMoveDown::DEF, |_| Ok(Box::new(RebaseMoveDown)));
    add(SetRebaseOpPick::DEF, |_| Ok(Box::new(SetRebaseOpPick)));
    add(SetRebaseOpSquash::DEF, |_| Ok(Box::new(SetRebaseOpSquash)));
    add(SetRebaseOpFixup::DEF, |_| Ok(Box::new(SetRebaseOpFixup)));
    add(SetRebaseOpDrop::DEF, |_| Ok(Box::new(SetRebaseOpDrop)));
    add(SetRebaseOpReword::DEF, |_| Ok(Box::new(SetRebaseOpReword)));
    add(SetRebaseOpEdit::DEF, |_| Ok(Box::new(SetRebaseOpEdit)));
    add(RewordConfirm::DEF, |_| Ok(Box::new(RewordConfirm)));
    add(RewordAbort::DEF, |_| Ok(Box::new(RewordAbort)));
    add(RebaseContinue::DEF, |_| Ok(Box::new(RebaseContinue)));
    add(RebaseConflictTakeOurs::DEF, |_| {
        Ok(Box::new(RebaseConflictTakeOurs))
    });
    add(RebaseConflictTakeTheirs::DEF, |_| {
        Ok(Box::new(RebaseConflictTakeTheirs))
    });
    add(RebaseConflictSkipEntry::DEF, |_| {
        Ok(Box::new(RebaseConflictSkipEntry))
    });
    add(RebaseConflictNextFile::DEF, |_| {
        Ok(Box::new(RebaseConflictNextFile))
    });
    add(RebaseConflictPrevFile::DEF, |_| {
        Ok(Box::new(RebaseConflictPrevFile))
    });
    add(RebaseConflictApply::DEF, |_| {
        Ok(Box::new(RebaseConflictApply))
    });
    add(RebaseConflictAbort::DEF, |_| {
        Ok(Box::new(RebaseConflictAbort))
    });
    add(Run::DEF, |params| {
        let raw = params
            .first()
            .context(MissingSnafu { name: "command" })?
            .as_string()
            .context(WrongKindSnafu {
                name: "command",
                expected: ParamKind::String,
            })?;
        Ok(Box::new(Run {
            command: raw.to_owned(),
        }))
    });
    add(Dump::DEF, |params| {
        let raw = params
            .first()
            .context(MissingSnafu { name: "name" })?
            .as_string()
            .context(WrongKindSnafu {
                name: "name",
                expected: ParamKind::String,
            })?;
        Ok(Box::new(Dump {
            name: raw.to_owned(),
        }))
    });
    add(SetTheme::DEF, |params| {
        let raw = params
            .first()
            .context(MissingSnafu { name: "name" })?
            .as_string()
            .context(WrongKindSnafu {
                name: "name",
                expected: ParamKind::String,
            })?;
        Ok(Box::new(SetTheme {
            name: raw.to_owned(),
        }))
    });
    add(NewWorkspace::DEF, |_| Ok(Box::new(NewWorkspace)));
    add(CopyWorkspace::DEF, |_| Ok(Box::new(CopyWorkspace)));
    add(SwitchWorkspace::DEF, |_| Ok(Box::new(SwitchWorkspace)));
    add(CloseWorkspace::DEF, |_| Ok(Box::new(CloseWorkspace)));
    add(RenameWorkspace::DEF, |params| {
        let raw = params
            .first()
            .context(MissingSnafu { name: "name" })?
            .as_string()
            .context(WrongKindSnafu {
                name: "name",
                expected: ParamKind::String,
            })?;
        Ok(Box::new(RenameWorkspace {
            name: raw.to_owned(),
        }))
    });
    add(SetCwd::DEF, |params| {
        let raw = params
            .first()
            .context(MissingSnafu { name: "path" })?
            .as_string()
            .context(WrongKindSnafu {
                name: "path",
                expected: ParamKind::String,
            })?;
        Ok(Box::new(SetCwd {
            path: raw.to_owned(),
        }))
    });
    add(Ssh::DEF, |params| {
        let (host, args) = remote_target(params)?;
        Ok(Box::new(Ssh { host, args }))
    });
    add(Mosh::DEF, |params| {
        let (host, args) = remote_target(params)?;
        Ok(Box::new(Mosh { host, args }))
    });
    add(ShowCwd::DEF, |_| Ok(Box::new(ShowCwd)));
    add(ReloadEnv::DEF, |_| Ok(Box::new(ReloadEnv)));
    add(SubmitPromptInput::DEF, |_| Ok(Box::new(SubmitPromptInput)));
    add(CancelPromptInput::DEF, |_| Ok(Box::new(CancelPromptInput)));
    add(PromptInsertNewline::DEF, |_| {
        Ok(Box::new(PromptInsertNewline))
    });
    add(PromptHistoryPrev::DEF, |_| Ok(Box::new(PromptHistoryPrev)));
    add(PromptHistoryNext::DEF, |_| Ok(Box::new(PromptHistoryNext)));
    add(PaletteScopeToggle::DEF, |_| {
        Ok(Box::new(PaletteScopeToggle))
    });
    add(PaletteCmdToJobs::DEF, |_| Ok(Box::new(PaletteCmdToJobs)));
    add(PaletteSubmitJob::DEF, |_| Ok(Box::new(PaletteSubmitJob)));
    add(PaletteUp::DEF, |_| Ok(Box::new(PaletteUp)));

    map
}

/// Split a remote-session command's one parameter into a host and the remote
/// program's arguments.
///
/// The remainder after the host is the remote program's arguments, so the whole
/// tail arrives as one string and splits here.
///
/// No host means reconnect to the workspace's stored target. The palette
/// autospaces a submitted command, so a bare `ssh` arrives with an empty
/// argument rather than none, and both spellings resolve to the same request.
fn remote_target(params: &[ParamValue]) -> Result<(Option<String>, Vec<String>), ParamError> {
    let raw = params
        .first()
        .map(|param| {
            param.as_string().context(WrongKindSnafu {
                name: "host",
                expected: ParamKind::String,
            })
        })
        .transpose()?
        .unwrap_or_default();

    let mut words = raw.split_whitespace().map(str::to_owned);
    let Some(host) = words.next() else {
        return Ok((None, Vec::new()));
    };
    Ok((Some(host), words.collect()))
}

pub fn lookup(name: &str) -> Option<&'static RegistryEntry> {
    REGISTRY.get_or_init(init).get(name)
}

pub fn all() -> impl Iterator<Item = &'static RegistryEntry> {
    REGISTRY.get_or_init(init).values()
}

/// Resolve `token` to a registered action by exact name first, then by
/// case-insensitive [`RegistryEntry::command_name`], then by a case-insensitive
/// alias match.
///
/// A full name always wins, so a command stays reachable even if another action
/// spells its name as a command name or alias.
pub fn lookup_alias(token: &str) -> Option<&'static RegistryEntry> {
    if let Some(entry) = lookup(token) {
        return Some(entry);
    }
    if let Some(entry) = all().find(|entry| entry.command_name.eq_ignore_ascii_case(token)) {
        return Some(entry);
    }
    all().find(|entry| {
        entry
            .def
            .aliases()
            .iter()
            .any(|alias| alias.eq_ignore_ascii_case(token))
    })
}

/// The command group palette token `token` names, or `None` when no command
/// name opens with it and a space.
///
/// A group is the first token of command names such as `git log` and `git
/// review`. The match ignores case, and the answer is spelled as the command
/// names spell it.
pub fn group_of(token: &str) -> Option<&'static str> {
    all().find_map(|entry| {
        let (head, _) = entry.command_name.split_once(' ')?;
        head.eq_ignore_ascii_case(token).then_some(head)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ActionKind;
    use std::collections::HashSet;

    const ZERO_ARG_NAMES: &[&str] = &[
        "Quit",
        "ForceQuit",
        "WriteQuit",
        "ForceWriteQuit",
        "QuitAll",
        "ForceQuitAll",
        "QuitAllConfirm",
        "QuitAllCancel",
        "ShowVersion",
        "SplitRight",
        "SplitDown",
        "SplitNewRight",
        "SplitNewDown",
        "FocusLeft",
        "FocusRight",
        "FocusUp",
        "FocusDown",
        "FocusNext",
        "FocusPrev",
        "ClosePane",
        "CloseOtherPanes",
        "TogglePaneWiden",
        "OpenCommandPalette",
        "PaletteRefresh",
        "OpenFileFinder",
        "OpenFileFinderHSplit",
        "OpenFileFinderVSplit",
        "OpenChangedFilePicker",
        "OpenBufferPicker",
        "OpenWorkspaceFileFinder",
        "FileFinderScopeToggle",
        "OpenHelp",
        "DiffFiles",
        "Conflict",
        "CloseConflict",
        "JumpToMoveSource",
        "JumpToMoveTarget",
        "JumpToNextMoveSource",
        "JumpToPrevMoveSource",
        "QueryMoveRelationships",
        "GotoNextDiagnostic",
        "GotoPrevDiagnostic",
        "GotoDefinition",
        "GotoDeclaration",
        "GotoTypeDefinition",
        "GotoImplementation",
        "GotoCaller",
        "GotoCallee",
        "GotoReferences",
        "GotoImplementors",
        "GotoDiffCallerUp",
        "GotoDiffCalleeDown",
        "MarkTrailStart",
        "MarkTrailEnd",
        "TrailNext",
        "TrailPrev",
        "TrailClear",
        "OpenWalkthroughPicker",
        "OpenPaneFinder",
        "WalkthroughNext",
        "WalkthroughPrev",
        "WalkthroughNextAnnotation",
        "WalkthroughPrevAnnotation",
        "WalkthroughForward",
        "WalkthroughBackward",
        "WalkthroughShowNarration",
        "WalkthroughShowDescription",
        "WalkthroughDone",
        "Hover",
        "CodeAction",
        "RenameSymbol",
        "OpenSymbolPicker",
        "OpenWorkspaceSymbolPicker",
        "FormatSelections",
        "Format",
        "ReflowComment",
        "SetMark",
        "GotoMark",
        "GotoMarkExact",
        "SurroundAdd",
        "SurroundReplace",
        "SurroundDelete",
        "OpenSearchInput",
        "OpenReverseSearchInput",
        "SearchNext",
        "SearchPrev",
        "ExtendSearchNext",
        "ExtendSearchPrev",
        "SearchSelection",
        "SearchSelectionDetectWordBoundaries",
        "Yank",
        "DeleteSelectionNoYank",
        "ChangeSelection",
        "ChangeSelectionNoYank",
        "PasteAfter",
        "PasteBefore",
        "YankToClipboard",
        "YankMainToClipboard",
        "PasteClipboardAfter",
        "PasteClipboardBefore",
        "SelectRegister",
        "InsertRegister",
        "AddSelectionBelow",
        "MoveLeft",
        "MoveRight",
        "MoveUp",
        "MoveDown",
        "PageUp",
        "PageDown",
        "HalfPageUp",
        "HalfPageDown",
        "MoveNextWordStart",
        "MoveNextWordEnd",
        "MovePrevWordStart",
        "MovePrevWordEnd",
        "GotoLineStart",
        "GotoLineEnd",
        "OpenBelow",
        "OpenAbove",
        "ReplaceChar",
        "CollapseSelection",
        "FlipSelections",
        "SelectAll",
        "ExtendLineBelow",
        "KeepPrimarySelection",
        "RemovePrimarySelection",
        "MergeSelections",
        "MergeConsecutiveSelections",
        "RotateSelectionsForward",
        "RotateSelectionsBackward",
        "TrimSelections",
        "ToggleSyntaxHighlight",
        "ToggleLspStatus",
        "ToggleInlayHints",
        "ReviewNextCommit",
        "ReviewPrevCommit",
        "ReviewDone",
        "Review",
        "OpenCommits",
        "CloseCommits",
        "CommitsNext",
        "CommitsPrev",
        "CommitsPageDown",
        "CommitsPageUp",
        "CommitsDetailDown",
        "CommitsDetailUp",
        "CommitsFirst",
        "CommitsLast",
        "CommitsRefresh",
        "CommitsOpenReview",
        "DiffChanges",
        "GitStatus",
        "CloseGitStatus",
        "GitStatusNext",
        "GitStatusPrev",
        "GitStatusOpen",
        "GitStatusStage",
        "GitStatusUnstage",
        "GitStatusTakeOurs",
        "GitStatusTakeTheirs",
        "GitStatusCommit",
        "GitStatusAbort",
        "GitStatusSkip",
        "GitStatusBold",
        "GitStatusSyntax",
        "GitStatusView",
        "CloseDiffChanges",
        "DiffChangesNext",
        "DiffChangesPrev",
        "DiffChangesPageDown",
        "DiffChangesPageUp",
        "DiffChangesHalfPageDown",
        "DiffChangesHalfPageUp",
        "DiffChangesFirst",
        "DiffChangesLast",
        "DiffChangesOpen",
        "DiffChangesExpandUp",
        "DiffChangesExpandDown",
        "DiffChangesExpandAll",
        "DiffChangesCollapse",
        "GitLs",
        "GitMergeAbort",
        "GitMergeContinue",
        "GitBranch",
        "GitCommit",
        "GitAmend",
        "GitAdd",
        "CommitTrayToggle",
        "CommitTrayNext",
        "CommitTrayPrev",
        "CommitTrayScrollDown",
        "CommitTrayScrollUp",
        "CommitTrayStage",
        "CommitTrayOpen",
        "GitReset",
        "GitStash",
        "GitStashPush",
        "GitStashPop",
        "GitStashList",
        "EnterRebase",
        "GitRebase",
        "GitRebaseContinue",
        "GitRebaseAbort",
        "AbortRebase",
        "ExecuteRebase",
        "RebaseNext",
        "RebasePrev",
        "RebaseMoveUp",
        "RebaseMoveDown",
        "SetRebaseOpPick",
        "SetRebaseOpSquash",
        "SetRebaseOpFixup",
        "SetRebaseOpDrop",
        "SetRebaseOpReword",
        "SetRebaseOpEdit",
        "RewordConfirm",
        "RewordAbort",
        "RebaseContinue",
        "RebaseConflictTakeOurs",
        "RebaseConflictTakeTheirs",
        "RebaseConflictSkipEntry",
        "RebaseConflictNextFile",
        "RebaseConflictPrevFile",
        "RebaseConflictApply",
        "RebaseConflictAbort",
        "OpenRun",
        "SpawnClaude",
        "terminal",
        "RunSubmit",
        "RunSubmitJob",
        "RunInterrupt",
        "RunJobToggle",
        "JobGlance",
        "JobGlanceNext",
        "JobGlancePrev",
        "JobGlanceClose",
        "JobOpen",
        "JobRerun",
        "JobInterrupt",
        "JobDismiss",
        "Jobs",
        "JobListScopeToggle",
        "JobRerunLast",
        "RunToggleView",
        "RunAgain",
        "RunBlockToPane",
        "RunLocationList",
        "RunHistoryPrev",
        "RunHistoryNext",
        "ToggleDockRight",
        "ToggleDockLeft",
        "NewWorkspace",
        "CopyWorkspace",
        "SwitchWorkspace",
        "PickerNext",
        "PickerPrev",
        "PickerPageDown",
        "PickerPageUp",
        "PickerComplete",
        "PickerFirst",
        "PickerLast",
        "PickerDetailDown",
        "PickerDetailUp",
        "PickerDelete",
        "PickerRename",
        "CommitPickerNextBranch",
        "CommitPickerPrevBranch",
        "CommitPickerColumnCycle",
        "CommitPickerDrillIn",
        "CommitPickerBack",
        "OpenCodeSearch",
        "CodeSearchSelect",
        "CodeSearchClose",
        "CodeSearchModeToggle",
        "CloseWorkspace",
        "ShowCwd",
        "ReloadEnv",
        "HelpScopeToggle",
        "WorkspacePickerScopeToggle",
        "WorkspacePickerCreateSub",
        "WorkspacePickerCloseSession",
        "SubmitPromptInput",
        "CancelPromptInput",
        "PromptInsertNewline",
        "PaletteScopeToggle",
        "PaletteCmdToJobs",
        "PaletteSubmitJob",
        "PaletteUp",
        "ReloadBuffer",
        "ForceReloadBuffer",
        "ReloadAll",
        "ForceReloadAll",
        "FollowChanges",
        "LiveReload",
        "FollowReload",
        "NewBuffer",
        "ChangeWalkWrap",
        "ToggleBlame",
        "BlameCard",
        "BlameCardClose",
        "BlameCopySha",
        "BlamePreview",
        "BlameCheckout",
        "BlameParent",
        "CheckoutConfirmAccept",
        "CheckoutConfirmCancel",
        "CommitPreviewClose",
        "CommitPreviewLineDown",
        "CommitPreviewLineUp",
        "CommitPreviewNextFile",
        "CommitPreviewPrevFile",
        "CommitPreviewParent",
        "DiffUnderline",
        "DiffBold",
        "DiffSyntax",
        "DiffAgainstIndex",
        "DiffAgainstHead",
        "GitDiff",
        "GitDiffCached",
        "DiffBaseToggle",
        "DiffBaseEdit",
        "DiffPair",
        "DiffBack",
        "DiffForward",
        "TableView",
        "TableDown",
        "TableUp",
        "TableLeft",
        "TableRight",
        "TableFirstRow",
        "TableLastRow",
        "TablePageDown",
        "TablePageUp",
        "TableFirstColumn",
        "TableLastColumn",
        "TableEditQuery",
        "TableFocusQuery",
        "TableFocusGrid",
        "TableRun",
        "RunQueryAgain",
        "ToggleSkippedRecords",
        "TableToggleLayout",
        "TableExpand",
        "TableCollapse",
        "TableRowOpen",
        "TableRowClose",
        "TableAddColumn",
        "TableSort",
        "TableFilterValue",
        "TableFilterOut",
        "TableRemoveChip",
        "TableUndoQuery",
        "TableRedoQuery",
        "TableColumnMenu",
        "TableMenuNext",
        "TableMenuPrev",
        "TableMenuClose",
        "TableMenuAccept",
        "TableFormatQuery",
        "TableFocusCatalog",
        "TableCatalogNext",
        "TableCatalogPrev",
        "TableCatalogOpen",
        "TableCatalogImport",
        "TableCatalogNew",
        "TableCatalogDrop",
        "TableDropAccept",
        "TableDropCancel",
        "TableJoinPick",
        "TableJoinDrop",
        "TableApply",
        "ApplyQueryWrites",
        "DrillIntoRecords",
        "DrillBack",
        "DiscardQueryWrites",
        "CancelQueryRun",
        "QueryHistoryPrev",
        "QueryHistoryNext",
        "OpenQueryFinder",
        "ValueMenuOpen",
        "ValueMenuFilter",
        "ValueMenuFilterNot",
        "ValueMenuSort",
        "ValueMenuSelect",
        "ValueMenuCopyPath",
        "TableImport",
        "TableNoticeClose",
        "DataDiffOpen",
        "ToggleDataView",
        "ShowDataView",
        "ShowText",
        "CycleDataView",
        "ApplyDataFix",
        "ApplyDataFixes",
        "CopyDataPath",
        "ToggleViewFormat",
        "SortKeys",
        "TableCellEdit",
        "TableCellCancel",
        "TableCellCommit",
        "ToggleFold",
    ];

    #[test]
    fn kebab_rewrites_pascal_case_names() {
        assert_eq!(kebab("SetCwd"), "set-cwd");
        assert_eq!(kebab("ToggleLspStatus"), "toggle-lsp-status");
        assert_eq!(kebab("QuitAll"), "quit-all");
        assert_eq!(
            kebab("terminal"),
            "terminal",
            "already lowercase passes through"
        );
        assert_eq!(kebab("Quit"), "quit", "a single word loses only its case");
    }

    #[test]
    fn lookup_alias_resolves_a_command_name() {
        let entry = lookup_alias("set-cwd").expect("set-cwd resolves");
        assert_eq!(entry.def.name(), "SetCwd");
        assert_eq!(
            lookup_alias("SET-CWD").map(|e| e.def.name()),
            Some("SetCwd"),
            "command names resolve case-insensitively"
        );
    }

    #[test]
    fn jobs_is_a_command_name() {
        assert_eq!(lookup_alias("jobs").map(|e| e.def.name()), Some("Jobs"));
    }

    #[test]
    fn data_and_text_are_command_names() {
        assert_eq!(
            ["data", "text"].map(|token| lookup_alias(token).map(|e| e.def.name())),
            [Some("ShowDataView"), Some("ShowText")],
        );
    }

    #[test]
    fn sort_is_a_command_name() {
        assert_eq!(lookup_alias("sort").map(|e| e.def.name()), Some("SortData"));
    }

    /// Curating a command name lets the identical alias be deleted, so this
    /// pins that every such token still reaches the action it used to. A
    /// deletion that outran its replacement would make the command silently
    /// unreachable by the word users already type.
    #[test]
    fn tokens_whose_aliases_were_dropped_still_resolve() {
        let cases = [
            ("theme", "SetTheme"),
            ("pwd", "ShowCwd"),
            ("reload-env", "ReloadEnv"),
            ("minimap", "ToggleMinimap"),
            ("wrap", "ToggleWrap"),
            ("hints", "ToggleKeyHints"),
            ("config", "OpenConfig"),
            ("logs", "OpenLogs"),
            ("auto-reload", "AutoReload"),
            ("auto-reload-config", "AutoReloadConfig"),
            ("open", "OpenFile"),
            ("buffer", "OpenBuffer"),
            ("new", "NewBuffer"),
            ("write", "SaveBuffer"),
            ("buffer-close", "CloseBuffer"),
        ];
        for (token, action) in cases {
            assert_eq!(
                lookup_alias(token).map(|e| e.def.name()),
                Some(action),
                "{token} must still reach {action}"
            );
        }
    }

    /// A command carries an alias or a command name of its own, and an action
    /// with neither is no command.
    #[test]
    fn a_command_carries_an_alias_or_a_command_name() {
        let is_command = |name| lookup(name).expect("a registered action").is_command();
        assert_eq!(
            [
                "OpenFile",
                "SetCwd",
                "ShowCwd",
                "Run",
                "AutoReload",
                "FocusLeft",
                "PickerNext"
            ]
            .map(is_command),
            [true, true, true, true, true, false, false],
        );
    }

    /// The short forms kept or added alongside the curated names.
    #[test]
    fn short_aliases_resolve() {
        for (token, action) in [
            ("q", "Quit"),
            ("qa", "QuitAll"),
            ("w", "SaveBuffer"),
            ("o", "OpenFile"),
            ("b", "OpenBuffer"),
            ("n", "NewBuffer"),
            ("cd", "SetCwd"),
            ("ssh", "Ssh"),
            ("mosh", "Mosh"),
            ("bc", "CloseBuffer"),
            ("bclose", "CloseBuffer"),
            ("bca", "CloseAllBuffers"),
            ("bcloseall", "CloseAllBuffers"),
            ("bco", "CloseOtherBuffers"),
            ("bcloseother", "CloseOtherBuffers"),
        ] {
            assert_eq!(
                lookup_alias(token).map(|e| e.def.name()),
                Some(action),
                "{token} must reach {action}"
            );
        }
    }

    /// Every way of addressing an action has to name exactly one of them, or
    /// typing that token in the palette silently reaches whichever entry the
    /// hash map happened to yield first.
    #[test]
    fn no_token_resolves_to_two_different_actions() {
        let mut owner: HashMap<String, &'static str> = HashMap::new();
        let mut collisions: Vec<String> = Vec::new();

        for entry in all() {
            let name = entry.def.name();
            let tokens = std::iter::once(name.to_lowercase())
                .chain(std::iter::once(entry.command_name.to_lowercase()))
                .chain(entry.def.aliases().iter().map(|a| a.to_lowercase()));

            for token in tokens {
                match owner.insert(token.clone(), name) {
                    Some(prev) if prev != name => {
                        collisions.push(format!("{token:?}: {prev} and {name}"))
                    },
                    _ => {},
                }
            }
        }

        collisions.sort();
        assert!(
            collisions.is_empty(),
            "tokens reaching two actions:\n{}",
            collisions.join("\n")
        );
    }

    #[test]
    fn lookup_all_actions() {
        for name in ZERO_ARG_NAMES {
            assert!(lookup(name).is_some(), "missing: {name}");
        }
        assert!(lookup("OpenFile").is_some());
    }

    #[test]
    fn lookup_unknown_returns_none() {
        assert!(lookup("Foo").is_none());
        assert!(lookup("SetMode").is_none());
        assert!(lookup("SetVar").is_none());
    }

    #[test]
    fn lookup_alias_resolves_alias_and_exact_name_wins() {
        // An alias resolves to its action, case-insensitively.
        assert_eq!(lookup_alias("o").expect("o").def.name(), "OpenFile");
        assert_eq!(lookup_alias("EDIT").expect("EDIT").def.name(), "OpenFile");
        assert!(lookup_alias("not-a-command").is_none());

        // Every exact action name resolves to that action, never to one that
        // merely lists the name as an alias.
        for entry in all() {
            let name = entry.def.name();
            assert_eq!(lookup_alias(name).expect(name).def.name(), name);
        }
    }

    #[test]
    fn force_save_buffer_aliases_resolve() {
        for token in ["w!", "write!", "W!"] {
            assert_eq!(
                lookup_alias(token).expect(token).def.name(),
                "ForceSaveBuffer",
            );
        }
    }

    #[test]
    fn force_quit_aliases_resolve() {
        for token in ["q!", "quit!", "Q!"] {
            assert_eq!(lookup_alias(token).expect(token).def.name(), "ForceQuit");
        }
    }

    #[test]
    fn force_quit_all_aliases_resolve() {
        for token in ["qa!", "quit-all!", "QA!"] {
            assert_eq!(lookup_alias(token).expect(token).def.name(), "ForceQuitAll");
        }
    }

    #[test]
    fn force_close_all_buffers_aliases_resolve() {
        for token in ["bca!", "buffer-close-all!", "bcloseall!", "BCA!"] {
            assert_eq!(
                lookup_alias(token).expect(token).def.name(),
                "ForceCloseAllBuffers",
            );
        }
    }

    #[test]
    fn force_close_other_buffers_aliases_resolve() {
        for token in ["bco!", "buffer-close-others!", "bcloseother!", "BCO!"] {
            assert_eq!(
                lookup_alias(token).expect(token).def.name(),
                "ForceCloseOtherBuffers",
            );
        }
    }

    #[test]
    fn force_close_buffer_aliases_resolve() {
        for token in ["bc!", "buffer-close!", "bclose!", "BC!"] {
            assert_eq!(
                lookup_alias(token).expect(token).def.name(),
                "ForceCloseBuffer",
            );
        }
    }

    #[test]
    fn save_buffer_aliases_resolve() {
        for token in ["w", "write", "W"] {
            assert_eq!(lookup_alias(token).expect(token).def.name(), "SaveBuffer");
        }
    }

    #[test]
    fn write_quit_aliases_resolve() {
        for token in ["wq", "x", "WQ"] {
            assert_eq!(lookup_alias(token).expect(token).def.name(), "WriteQuit");
        }
    }

    #[test]
    fn force_write_quit_aliases_resolve() {
        for token in ["wq!", "x!", "write-quit!", "WQ!"] {
            assert_eq!(
                lookup_alias(token).expect(token).def.name(),
                "ForceWriteQuit"
            );
        }
    }

    #[test]
    fn terminal_alias_resolves() {
        for token in ["term", "TERM"] {
            assert_eq!(lookup_alias(token).expect(token).def.name(), "terminal");
        }
    }

    #[test]
    fn factory_creates_correct_kind() {
        for name in ZERO_ARG_NAMES {
            let entry = lookup(name).expect(name);
            let action = (entry.create)(&[]).expect(name);
            assert_eq!(action.kind(), entry.def.kind(), "kind mismatch for {name}");
        }
    }

    /// `:diff-files` reaches here as a revision or as nothing, and the palette
    /// autospaces a submitted command, so a bare one arrives as an empty
    /// argument rather than as no argument at all. All three have to land on
    /// the two meanings the action has.
    #[test]
    fn diff_files_factory_reads_an_optional_rev() {
        let entry = lookup("DiffFiles").expect("DiffFiles");
        let built = |params: &[ParamValue]| {
            (entry.create)(params)
                .expect("create")
                .as_any()
                .downcast_ref::<DiffFiles>()
                .expect("downcast")
                .rev
                .clone()
        };

        assert_eq!(
            (
                built(&[]),
                built(&[ParamValue::String("".into())]),
                built(&[ParamValue::String("HEAD~2".into())]),
            ),
            (None, None, Some("HEAD~2".to_string())),
        );
    }

    /// The per-file diff answers to `diff-files`, and the bare `diff` names no
    /// command.
    #[test]
    fn diff_files_is_the_per_file_diff_command() {
        assert_eq!(
            (
                lookup_alias("diff-files").map(|entry| entry.def.name()),
                lookup_alias("diff").map(|entry| entry.def.name()),
            ),
            (Some("DiffFiles"), None),
        );
    }

    #[test]
    fn open_logs_factory_reads_an_optional_target() {
        let entry = lookup("OpenLogs").expect("OpenLogs");
        let built = |params: &[ParamValue]| {
            (entry.create)(params)
                .expect("create")
                .as_any()
                .downcast_ref::<OpenLogs>()
                .expect("downcast")
                .target
                .clone()
        };

        assert_eq!(
            (
                built(&[]),
                built(&[ParamValue::String("".into())]),
                built(&[ParamValue::String("stoatty".into())]),
            ),
            (None, None, Some("stoatty".to_string())),
        );
    }

    /// `:git add` reaches here as a path or as nothing, and an autospaced bare
    /// command arrives as an empty argument. Both of the last two stage every
    /// tracked change, never a file named "".
    #[test]
    fn git_add_factory_reads_an_optional_path() {
        let entry = lookup("GitAdd").expect("GitAdd");
        let built = |params: &[ParamValue]| {
            (entry.create)(params)
                .expect("create")
                .as_any()
                .downcast_ref::<GitAdd>()
                .expect("downcast")
                .path
                .clone()
        };

        assert_eq!(
            (
                built(&[]),
                built(&[ParamValue::String("".into())]),
                built(&[ParamValue::String("c.rs".into())]),
            ),
            (None, None, Some(PathBuf::from("c.rs"))),
        );
    }

    /// `:git reset` reaches here as a path or as nothing, and an autospaced
    /// bare command arrives as an empty argument. Both of the last two unstage
    /// every staged change, never a file named "".
    #[test]
    fn git_reset_factory_reads_an_optional_path() {
        let entry = lookup("GitReset").expect("GitReset");
        let built = |params: &[ParamValue]| {
            (entry.create)(params)
                .expect("create")
                .as_any()
                .downcast_ref::<GitReset>()
                .expect("downcast")
                .path
                .clone()
        };

        assert_eq!(
            (
                built(&[]),
                built(&[ParamValue::String("".into())]),
                built(&[ParamValue::String("a.rs".into())]),
            ),
            (None, None, Some(PathBuf::from("a.rs"))),
        );
    }

    #[test]
    fn notify_factory_keeps_the_whole_text() {
        let entry = lookup("Notify").expect("Notify");
        let text = (entry.create)(&[ParamValue::String("shipped it".into())])
            .expect("create")
            .as_any()
            .downcast_ref::<Notify>()
            .expect("downcast")
            .text
            .clone();
        let missing = matches!(
            (entry.create)(&[]).err(),
            Some(ParamError::Missing { name: "text", .. })
        );
        assert_eq!((text.as_str(), missing), ("shipped it", true));
    }

    #[test]
    fn open_file_factory_consumes_path() {
        let entry = lookup("OpenFile").expect("OpenFile");
        let params = vec![ParamValue::String("/tmp/x.rs".into())];
        let action = (entry.create)(&params).expect("create");
        let open = action
            .as_any()
            .downcast_ref::<OpenFile>()
            .expect("downcast");
        assert_eq!(open.path, PathBuf::from("/tmp/x.rs"));
    }

    #[test]
    fn open_file_factory_missing_param_errors() {
        let entry = lookup("OpenFile").expect("OpenFile");
        assert!(matches!(
            (entry.create)(&[]).err(),
            Some(ParamError::Missing { name: "path", .. })
        ));
    }

    #[test]
    fn open_file_factory_wrong_kind_errors() {
        let entry = lookup("OpenFile").expect("OpenFile");
        let err = (entry.create)(&[ParamValue::Number(1.0)]).err();
        assert!(matches!(
            err,
            Some(ParamError::WrongKind {
                name: "path",
                expected: ParamKind::String,
                ..
            })
        ));
    }

    /// The sort's factory keeps its word as typed, since the handler answers
    /// a word other than `keys` or `values` with a status.
    #[test]
    fn sort_data_factory_reads_what_it_sorts() {
        let entry = lookup("SortData").expect("SortData");
        let what = |params: &[ParamValue]| {
            (entry.create)(params).map(|action| {
                let sort = action
                    .as_any()
                    .downcast_ref::<SortData>()
                    .expect("downcast");
                sort.what.clone()
            })
        };
        assert!(matches!(
            [
                what(&[ParamValue::String("values".into())]),
                what(&[ParamValue::String("rows".into())]),
                what(&[]),
                what(&[ParamValue::Number(1.0)]),
            ],
            [
                Ok(values),
                Ok(rows),
                Err(ParamError::Missing { name: "what", .. }),
                Err(ParamError::WrongKind {
                    name: "what",
                    expected: ParamKind::String,
                    ..
                }),
            ] if values == "values" && rows == "rows"
        ));
    }

    #[test]
    fn focus_pane_factory_rejects_fractional_and_nonpositive() {
        let entry = lookup("FocusPane").expect("FocusPane");
        for bad in [1.5, 0.0, -1.0] {
            assert!(
                matches!(
                    (entry.create)(&[ParamValue::Number(bad)]),
                    Err(ParamError::ParseFailure { .. })
                ),
                "{bad} must be rejected",
            );
        }
        let action = (entry.create)(&[ParamValue::Number(2.0)]).expect("valid index");
        let focus = action
            .as_any()
            .downcast_ref::<FocusPane>()
            .expect("FocusPane");
        assert_eq!(focus.index, 2);
    }

    #[test]
    fn rename_tab_factory_keeps_an_empty_name_distinct_from_no_name() {
        let entry = lookup("RenameTab").expect("RenameTab");
        let name = |params: &[ParamValue]| {
            (entry.create)(params)
                .expect("valid")
                .as_any()
                .downcast_ref::<RenameTab>()
                .expect("RenameTab")
                .name
                .clone()
        };

        // A bare keybinding passes no argument and opens the palette. The
        // palette's empty submit passes `""` and clears. Folding empty to None
        // would collapse the two.
        assert_eq!(name(&[]), None, "no argument stays None");
        assert_eq!(
            name(&[ParamValue::String(String::new())]),
            Some(String::new()),
            "an empty argument is kept, not folded to None"
        );
        assert_eq!(
            name(&[ParamValue::String("work".into())]),
            Some("work".to_string())
        );
    }

    #[test]
    fn window_new_parses_an_optional_name() {
        let entry = lookup("NewWindow").expect("NewWindow");
        let name = |params: &[ParamValue]| {
            (entry.create)(params)
                .expect("valid")
                .as_any()
                .downcast_ref::<NewWindow>()
                .expect("NewWindow")
                .name
                .clone()
        };

        assert_eq!(
            [
                name(&[]),
                name(&[ParamValue::String("  ".into())]),
                name(&[ParamValue::String("left".into())]),
            ],
            [None, None, Some("left".to_owned())]
        );
    }

    /// The factory keeps the name as typed, since the handler trims it and
    /// answers a name that trims to nothing with a status.
    #[test]
    fn window_name_factory_keeps_the_name_as_typed() {
        let entry = lookup("RenameWindow").expect("RenameWindow");
        let name = (entry.create)(&[ParamValue::String(" left ".into())])
            .expect("create")
            .as_any()
            .downcast_ref::<RenameWindow>()
            .expect("downcast")
            .name
            .clone();
        let missing = matches!(
            (entry.create)(&[]).err(),
            Some(ParamError::Missing { name: "name", .. })
        );
        assert_eq!((name.as_str(), missing), (" left ", true));
    }

    #[test]
    fn window_order_parses_a_one_based_position() {
        let entry = lookup("SetWindowOrder").expect("SetWindowOrder");
        let order = |params: &[ParamValue]| {
            (entry.create)(params).map(|action| {
                action
                    .as_any()
                    .downcast_ref::<SetWindowOrder>()
                    .expect("SetWindowOrder")
                    .order
            })
        };

        assert_eq!(
            (
                order(&[ParamValue::Number(3.0)]).ok(),
                [
                    order(&[ParamValue::Number(0.0)]).is_err(),
                    order(&[ParamValue::Number(1.5)]).is_err(),
                    order(&[]).is_err(),
                ],
            ),
            (Some(3), [true, true, true])
        );
    }

    #[test]
    fn all_returns_complete_list() {
        // 70 previous + 13 Phase-5 rebase primitives + 1 Dump + 1 OpenHelp
        // + 4 workspace actions + 5 prompt-input plumbing actions
        // + 1 PaletteScopeToggle + 1 PaletteUp + 2 run-history actions
        // + 7 help plumbing actions + 1 CloseHelp + 1 QuitAll
        // + 7 extend-selection variants + 1 CloseOtherPanes
        // + 2 goto-line-boundary actions + 3 goto-file/line/nonwhitespace
        // actions + 4 extend-to goto variants + 3 selection primitives
        // (collapse/flip/select-all) + 2 more (select-line-below,
        // keep-primary) + 2 prev-word-end variants (move + extend).
        // Insert and Backspace in reword mode are handled by the editor
        // directly, not via the action registry.
        // + 4 file-finder actions (open, select prev/next, scope toggle).
        // + 4 viewport motions (PageUp, PageDown, HalfPageUp, HalfPageDown).
        // + 3 selection ops (RotateSelectionsForward/Backward, TrimSelections).
        // + 3 window-relative gotos (GotoWindowTop/Center/Bottom).
        // + 3 view-alignment ops (AlignViewTop/Center/Bottom).
        // + 2 view-scroll ops (ScrollUp/Down).
        // + 1 case toggle (SwitchCase).
        // + 2 case-force (SwitchToUppercase/Lowercase).
        // + 4 long-word motions (MoveNextLongWordStart/End, MovePrevLongWordStart/End).
        // + 1 AddSelectionAbove (mirror of AddSelectionBelow).
        // + 1 SplitSelectionOnNewline.
        // + 2 number ops (Increment/Decrement).
        // + 1 DeleteSelection.
        // + 1 DeleteSelectionNoYank.
        // + 1 ChangeSelection.
        // + 1 ChangeSelectionNoYank.
        // + 2 line indent ops (IndentSelection/UnindentSelection).
        // + 1 AlignSelections.
        // + 1 Undo.
        // + 1 Redo.
        // + 2 GotoNextChange/GotoPrevChange.
        // + 2 GotoNextGitChange / GotoPrevGitChange.
        // + 1 ExpandSelection.
        // + 1 ShrinkSelection.
        // + 2 SelectNextSibling/SelectPrevSibling.
        // + 2 SelectAllSiblings/SelectAllChildren.
        // + 2 MoveParentNodeStart/MoveParentNodeEnd.
        // + 3 SaveSelection/JumpBackward/JumpForward.
        // + 1 OpenJumplistPicker.
        // + 1 OpenWalkthroughPicker.
        // + 1 OpenPaneFinder.
        // + 1 OpenLastPicker.
        // + 1 OpenDiagnosticsPicker.
        // + 1 OpenWorkspaceDiagnosticsPicker.
        // + 1 SplitSelection.
        // + 2 KeepSelections / RemoveSelections.
        // + 2 RecordMacro / ReplayMacro.
        // + 5 ShellPipe / ShellPipeTo / ShellInsertOutput / ShellAppendOutput / ShellKeepPipe.
        // + 1 SaveBuffer.
        // + 1 ForceSaveBuffer.
        // + 2 ReloadBuffer/ForceReloadBuffer.
        // + 2 ReloadAll/ForceReloadAll.
        // + 1 WriteQuit.
        // + 1 CloseBuffer.
        // + 2 CloseAllBuffers / ForceCloseAllBuffers.
        // + 1 GotoLastAccessed.
        // + 1 AcceptCompletion.
        // + 2 SmartTab/TriggerCompletion.
        // + 1 GotoLineNumber.
        // + 4 FindNextChar/FindPrevChar/TillNextChar/TillPrevChar.
        // + 1 RepeatLastMotion.
        // + 1 GotoColumn.
        // + 2 GotoNextParagraph/GotoPrevParagraph.
        // + 2 ExtendGotoNextParagraph/ExtendGotoPrevParagraph.
        // + 1 MatchBrackets.
        // + 4 ExtendFindNextChar/ExtendFindPrevChar/ExtendTillNextChar/ExtendTillPrevChar.
        // + 1 ExtendGotoColumn.
        // + 6 ExtendGoto{FirstNonwhitespace,FileStart,LastLine,WindowTop,WindowCenter,
        //   WindowBottom}.
        // + 1 ToggleComments.
        // + 2 ExtendMoveParentNodeStart/ExtendMoveParentNodeEnd.
        // + 1 RemovePrimarySelection.
        // + 1 OpenChangedFilePicker.
        // + 1 OpenBufferPicker.
        // + 1 GotoWord.
        // + 1 ExtendToWord.
        // + 1 GotoLastModification.
        // + 2 AddNewlineBelow / AddNewlineAbove.
        // + 2 GotoFirstDiagnostic / GotoLastDiagnostic.
        // + 2 GotoFirstChange / GotoLastChange.
        // + 2 Earlier / Later.
        // + 2 GotoNextDiagnostic / GotoPrevDiagnostic.
        // + 2 OpenBelow / OpenAbove.
        // + 1 ReplaceChar.
        // + 1 GotoDefinition.
        // + 1 GotoTypeDefinition.
        // + 1 GotoImplementation.
        // + 1 Hover.
        // + 1 CodeAction.
        // + 1 RenameSymbol.
        // + 1 OpenSymbolPicker.
        // + 4 SymbolFinder SelectPrev/Next/PageUp/PageDown.
        // + 1 .
        // + 1 .
        // + 1 WorkspacePickerComplete.
        // + 4 NewTab, CloseTab, GotoTab, ToggleTab.
        // + 1 ToggleTabBar.
        // + 1 TogglePaneFade.
        // + 1 ToggleRelativeNumbers.
        // + 1 RenameTab.
        // + 2 NextTab, PrevTab.
        // + 2 MoveTabLeft, MoveTabRight.
        // + 2 .
        // + 1 OpenWorkspaceSymbolPicker.
        // + 1 FormatSelections.
        // + 1 Format.
        // + 1 ReflowComment.
        // + 3 marks (SetMark, GotoMark, GotoMarkExact).
        // + 1 SurroundAdd.
        // + 2 SurroundReplace, SurroundDelete.
        // + 2 SelectTextobjectAround, SelectTextobjectInner.
        // + 4 GotoNextFunction, GotoPrevFunction, GotoNextClass, GotoPrevClass.
        // + 10 the unimpaired object motions (parameter, comment, test, entry, xml element).
        // + 4 OpenSearchInput, OpenReverseSearchInput, SearchNext, SearchPrev.
        // + 3 Yank, PasteAfter, PasteBefore.
        // + 4 YankToClipboard, YankMainToClipboard, PasteClipboardAfter, PasteClipboardBefore.
        // + 1 SelectRegister.
        // + 1 InsertRegister.
        // + 1 CommitUndoCheckpoint.
        // + 1 SpawnClaude.
        // + 1 terminal.
        // + 2 GotoCaller, GotoCallee.
        // + 1 GotoReferences.
        // + 1 GotoImplementors.
        // + 2 GotoDiffCallerUp, GotoDiffCalleeDown.
        // + 5 MarkTrailStart, MarkTrailEnd, TrailNext, TrailPrev, TrailClear.
        // + 7 WalkthroughOpen/Next/Prev/NextAnnotation/PrevAnnotation/ShowNarration/Done.
        // + 1 WalkthroughShowDescription.
        // + 2 WalkthroughForward, WalkthroughBackward.
        // + 2 .
        // + 1 .
        // + 2 .
        // + 1 OpenBuffer.
        // + 1 ToggleStageHunk.
        // + 1 ToggleStageLine.
        // + 1 ToggleStageFile.
        // + 1 ToggleStageAll.
        // + 1 OpenConfig.
        // + 1 ToggleMinimap.
        // + 1 ToggleWrap.
        // + 1 ToggleKeyHints.
        // + 1 DismissKeyHints.
        // + 1 ToggleSyntaxHighlight.
        // + 1 ToggleLspStatus.
        // + 1 ToggleInlayHints.
        // + 1 ShowVersion.
        // + 1 OpenLogs.
        // + 1 GotoDeclaration.
        // + 4 JumplistPicker Next/Prev/Select/Close.
        // + 4 DiagnosticsPicker Next/Prev/Select/Close.
        // + 4 LocationPicker Next/Prev/Select/Close.
        // + 1 SetCwd.
        // + 1 ShowCwd.
        // + 1 ReloadEnv.
        // + 2 AppendMode / InsertAtLineEnd.
        // + 1 EnterInsertMode.
        // + 1 InsertAtLineStart.
        // + 1 InsertTab.
        // + 1 SelectRegex.
        // + 2 ExtendToLineBounds / ShrinkToLineBounds.
        // + 1 EnsureSelectionsForward.
        // + 2 RotateSelectionContentsForward/Backward.
        // + 1 ReplaceWithYanked.
        // + 2 JoinSelections / JoinSelectionsSpace.
        // + 1 AutoReload.
        // + 1 AutoReloadConfig.
        // + 1 .
        // + 1 FocusPane.
        // + 2 PromptHistoryPrev/Next.
        // + 1 SetTheme.
        // + 2 DetachPane, ReattachPane.
        // + 6 MovePane{Left,Down,Up,Right,Next,Prev}.
        // + 1 TogglePaneWiden.
        // + 5 OpenCodeSearch + CodeSearch Next/Prev/Select/Close.
        // + 1 CodeSearchModeToggle.
        // + 2 Conflict, CloseConflict.
        // + 6 ConflictPickOurs/Theirs/Both, ConflictPickOursLine/TheirsLine, ConflictResetChunk.
        // + 2 ConflictNextChunk, ConflictPrevChunk.
        // + 2 ConflictNextFile, ConflictPrevFile.
        // + 1 ConflictApply.
        // + 1 OpenWorkspaceFileFinder.
        // + 4 /Prev/Select/Close.
        // + 1 GitReview.
        // + 1 Review.
        // + 3 ReviewNextCommit/ReviewPrevCommit/ReviewDone.
        // + 1 GitLs.
        // + 1 GitCheckout.
        // + 3 GitMerge, GitMergeAbort, GitMergeContinue.
        // + 1 GitBranch.
        // + 1 GitCommit.
        // + 1 GitAmend.
        // + 1 GitAdd.
        // + 1 GitReset.
        // + 2 GitStash/GitStashPush.
        // + 1 GitStashPop.
        // + 1 GitStashList.
        // + 1 GitStatus.
        // + 2 GitDiff/GitDiffCached.
        // + 1 GitRebase.
        // + 1 GitRebaseContinue.
        // + 1 GitRebaseAbort.
        // + 2 FontSizeInc/FontSizeDec.
        // + 3 /PageUp/ColumnCycle.
        // + 8 Jumplist/Diagnostics/Location/WorkspacePicker PageDown/PageUp.
        // + 2 CommitPickerDrillIn/CommitPickerBack.
        // + 2 CommitPickerNextBranch/CommitPickerPrevBranch.
        // + 2 MergeSelections/MergeConsecutiveSelections.
        // + 2 SearchSelection/SearchSelectionDetectWordBoundaries.
        // + 2 ExtendSearchNext/ExtendSearchPrev.
        // + 4 MoveLineUp/MoveLineDown and their extend variants.
        // + 1 ExtendMatchBrackets.
        // + 1 ReplaceWithClipboard.
        // + 2 ToggleLineComments/ToggleBlockComments.
        // + 4 the long-word extends.
        // + 1 PickerDelete.
        // + 1 PickerRename.
        // + 1 WorkspacePickerScopeToggle.
        // + 1 WorkspacePickerCreateSub.
        // + 1 WorkspacePickerCloseSession.
        // + 1 PinMode.
        // + 1 Ssh.
        // + 1 Mosh.
        // + 2 CommitsDetailDown/CommitsDetailUp.
        // + 1 FollowChanges.
        // + 1 LiveReload.
        // + 1 FollowReload.
        // + 1 ChangeWalkWrap.
        // + 2 DiffAgainstIndex/DiffAgainstHead.
        // + 2 DiffBack/DiffForward.
        // + 1 DiffBaseToggle.
        // + 1 DiffBaseEdit.
        // + 1 DiffPair.
        // + 3 the diff styling dials.
        // + 15 the changes view actions.
        // + 3 the git status panel actions.
        // + 7 the git status panel's row and banner keys.
        // + 1 GitStatusSkip.
        // + 2 GitStatusBold/GitStatusSyntax.
        // + 1 GitStatusView.
        // + 1 ToggleBlame.
        // + 2 BlameCard/BlameCardClose.
        // + 1 BlameCopySha.
        // + 4 the Commit Preview actions.
        // + 2 CommitPreviewNextFile/CommitPreviewPrevFile.
        // + 1 CommitPreviewParent.
        // + 1 BlameCheckout.
        // + 2 CheckoutConfirmAccept/CheckoutConfirmCancel.
        // + 1 BlameParent.
        // + 1 NewBuffer.
        // + 1 ForceQuit.
        // + 1 ForceQuitAll.
        // + 1 ForceWriteQuit.
        // + 1 ForceCloseBuffer.
        // + 2 CloseOtherBuffers/ForceCloseOtherBuffers.
        // + 1 Notify.
        // + 1 PaletteRefresh.
        // + 1 RunToggleView.
        // + 2 RunAgain/RunBlockToPane.
        // + 1 FloatToggle.
        // + 1 CommitTrayToggle.
        // + 2 CommitTrayNext/CommitTrayPrev.
        // + 2 CommitTrayScrollDown/CommitTrayScrollUp.
        // + 1 CommitTrayStage.
        // + 1 CommitTrayOpen.
        // + 1 TableView.
        // + 10 table cursor movements.
        // + 3 table query focus.
        // + 1 TableRun.
        // + 3 table tree layout.
        // + 6 table query writes.
        // + 5 table column menu.
        // + 1 TableFormatQuery.
        // + 3 data view presentation.
        // + 2 table cell editor.
        // + 1 TableCellCommit.
        // + 1 TableApply.
        // + 1 TableImport.
        // + 1 TableNoticeClose.
        // + 2 table row details.
        // + 1 TableAddColumn.
        // + 7 table catalog keys.
        // + 2 TableDropAccept/TableDropCancel.
        // + 2 TableJoinPick/TableJoinDrop.
        // + 1 CycleDataView.
        // + 1 ToggleFold.
        // + 2 ApplyDataFix/ApplyDataFixes.
        // + 1 CopyDataPath.
        // + 1 ToggleViewFormat.
        // + 2 SortKeys/SortData.
        // + 2 ApplyQueryWrites/DiscardQueryWrites.
        // + 1 RunQueryAgain.
        // + 1 CancelQueryRun.
        // + 1 ToggleSkippedRecords.
        // + 2 QueryHistoryPrev/QueryHistoryNext.
        // + 2 DrillIntoRecords/DrillBack.
        // + 1 QuerySave.
        // + 1 OpenQueryFinder.
        // + 6 ValueMenuOpen/ValueMenuFilter/ValueMenuFilterNot/ValueMenuSort/
        //   ValueMenuSelect/ValueMenuCopyPath.
        // + 1 DataDiffOpen.
        // + 1 NewWindow.
        // + 1 CloseWindow.
        // + 1 RenameWindow.
        // + 1 SetWindowOrder.
        // + 2 SendPaneNextWindow, SendPanePrevWindow.
        // + 1 TogglePaneGlobal.
        assert_eq!(all().count(), 636);
    }

    #[test]
    fn all_have_descriptions() {
        for entry in all() {
            assert!(!entry.def.short_desc().is_empty(), "{}", entry.def.name());
            assert!(!entry.def.long_desc().is_empty(), "{}", entry.def.name());
        }
    }

    /// Kinds no registered action carries, and why.
    ///
    /// Both are built programmatically with payloads no string parser produces,
    /// so there is nothing for a user to type and nothing for the palette to
    /// list. Every other kind must be reachable by name.
    const UNREGISTERED: &[ActionKind] = &[ActionKind::OpenReviewAgentEdits];

    /// An action added without a registry entry is unreachable by name and
    /// absent from the palette, and nothing else fails when that happens.
    #[test]
    fn every_kind_is_registered_or_exempt() {
        let registered: HashSet<ActionKind> = all().map(|entry| entry.def.kind()).collect();

        let missing: Vec<ActionKind> = ActionKind::ALL
            .iter()
            .copied()
            .filter(|kind| !registered.contains(kind) && !UNREGISTERED.contains(kind))
            .collect();
        assert!(missing.is_empty(), "unregistered kinds: {missing:?}");

        let stale: Vec<ActionKind> = UNREGISTERED
            .iter()
            .copied()
            .filter(|kind| registered.contains(kind))
            .collect();
        assert!(
            stale.is_empty(),
            "exempt kinds that are now registered: {stale:?}"
        );
    }
}
