//! The changes view, which shows every change against the diff base as a
//! stack of per-file diff excerpts.
//!
//! Each changed file gets one editor in the per-file diff view, over the
//! workspace's own buffer of the file. The editor folds every unchanged run
//! that lies more than three rows from a hunk, so the excerpt shows the file's
//! hunks with their context. A refined hunk shows only the rows the tree pass
//! marked and its last row, so the unmarked rows of a block the formatter
//! re-indented fold too. The stack paints the excerpts in path order, each
//! under a header row that names its file. The focused excerpt's editor is the
//! focused editor, so every editor key acts on the real file at the real line
//! and column.
//!
//! See also:
//! - [`pump_diff_changes_stack`] for the list of files, the folds, and the landings.
//! - [`layout_stack`] for the rows the paint lays the excerpts on.

use crate::{
    app::Stoat,
    buffer::{BufferId, SharedBuffer},
    buffer_lifecycle,
    buffer_registry::{BufferRegistry, OpenOrigin},
    diff_map::{DiffHunk, DiffHunkStatus, DiffMap},
    display_map::{
        BlockRowKind, DisplayPoint, DisplaySnapshot, FoldEnd, FoldPlaceholder, FoldScope,
        FoldSnapshot, InlayPoint, InlaySnapshot, ScopeMark,
    },
    editor_state::{EditorId, EditorState},
    editor_view,
    host::git::{FileKind, HunkTallies},
    multi_buffer::MultiBufferSnapshot,
    pane::{PaneId, View},
    theme::scope,
    view_lifecycle,
    workspace::{Workspace, diff::DiffBase},
};
use ratatui::layout::Rect;
use slotmap::{SlotMap, new_key_type};
use std::{
    cell::OnceCell,
    collections::BTreeMap,
    mem,
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};
use stoat_language::{
    Language, Query, ScopeSegment, SyntaxState, Tree, scope_chain,
    structural_diff::{TreeCache, parse_memoized},
};
use stoat_scheduler::Executor;
use stoat_text::{Anchor, Bias, Point, Rope};

/// Rows of context an excerpt shows on each side of a hunk, and on each side
/// of a marked run of a refined hunk.
const CONTEXT_ROWS: u32 = 3;

/// Lines one expand opens of a fold. A fold of this many lines or fewer opens
/// whole.
const EXPAND_STEP: u32 = 10;

/// The space left of a fold row's first Fold Button, in sixteenths of a cell.
///
/// The ExpandOptions board draws each button as an 18 px square, 3 px in from
/// the row's left and 1 px from the next. One board px is two sixteenths
/// across.
pub const FOLD_BUTTON_MARGIN: u16 = 6;
/// The width of a Fold Button's square box, in sixteenths of a cell.
pub const FOLD_BUTTON_WIDTH: u16 = 36;
/// The space between two Fold Buttons, in sixteenths of a cell.
pub const FOLD_BUTTON_GAP: u16 = 2;

/// The seconds a revealed row's mark holds at full strength, as the
/// ExpandFlow board times it.
pub(crate) const REVEAL_HOLD: f32 = 0.6;
/// The seconds a revealed row's mark takes to fade out after its hold.
pub(crate) const REVEAL_FADE: f32 = 0.4;

/// The fewest rows a changes view shows for its first row to pin a File
/// Header.
///
/// A pinned row hides the stack row under it. In a short view that row is too
/// large a share of the view, so a shorter view shows the stack alone.
const PINNED_MIN_VIEWPORT: usize = 8;

/// A fold's buffer range and the Scope its fold row names.
type HeldFold = (Range<Point>, Option<Arc<FoldScope>>);

new_key_type! {
    /// Key for one changes view pane's [`DiffChangesState`].
    pub struct DiffChangesId;
}

/// One changes view pane's stack of excerpts, its scroll, and the view the
/// changes view replaced in that pane.
pub struct DiffChangesState {
    /// One excerpt per changed file, in path order. The focused excerpt stays
    /// though its file left the list while its editor is in insert mode,
    /// because a drop then sends the keys typed after it to another file. An
    /// excerpt that the reader's own edit took off waits in [`Self::dropped`].
    pub excerpts: Vec<Excerpt>,
    /// The index in [`Self::excerpts`] of the excerpt whose editor has focus.
    pub focused: usize,
    /// The root of the working tree that the excerpts show files of, `None`
    /// before the first list and outside a repository.
    ///
    /// Two trees can hold a file at the same relative path, so an excerpt goes
    /// when the workspace moves to another tree.
    pub tree: Option<PathBuf>,
    /// The first stack row on screen.
    ///
    /// A stack row is a pad row, a header row, or a display row of an
    /// excerpt, in the order [`layout_stack`] lays them out.
    pub scroll: usize,
    /// Blank stack rows above the first excerpt, which a hold adds so a row
    /// near the stack's top can sit on its held screen row.
    ///
    /// They leave once the view shows none of them, per [`trim_pads`].
    pub lead_rows: usize,
    /// Blank stack rows under the last excerpt, which a hold adds so a row
    /// near the stack's end can sit on its held screen row.
    ///
    /// They leave once the view shows none of them, per [`trim_pads`].
    pub tail_rows: usize,
    /// The stack's row count as of the last [`layout_stack`].
    pub rows: usize,
    /// The workspace stamp the excerpts were listed at, or `None` before the
    /// first list.
    pub synced: Option<StackStamp>,
    /// The focused excerpt's path as of the last list, or `None` before the
    /// first list and on an empty stack.
    ///
    /// A focus move to another excerpt makes the list stale, so the next
    /// relist drops an excerpt that only insert mode kept.
    pub listed_focus: Option<String>,
    /// Whether the focused excerpt's file is off the list, and the excerpt
    /// stays because its editor is in insert mode.
    ///
    /// The list is stale once that mode ends, so the next relist drops the
    /// excerpt.
    pub insert_kept: bool,
    /// The excerpt that the reader's own edit dropped last, while it stays the
    /// target of the history keys.
    ///
    /// It goes once a buffer of the stack takes an edit, and with the view.
    /// A relist that lists its file again puts it back on the stack.
    pub dropped: Option<DroppedExcerpt>,
    /// Rows visible on the most recent paint. The height of the pane until the
    /// first paint, so a landing ahead of that paint has rows to center in.
    pub viewport_rows: usize,
    /// The minimap strip the most recent paint reserved at the pane's right
    /// edge, or `None` where no per-pane strip shows.
    pub minimap_rect: Option<Rect>,
    /// The rect the most recent paint laid the stack's rows into, or `None`
    /// before the first paint.
    ///
    /// Every excerpt paints from its left edge, so a press finds a fold row's
    /// Fold Buttons by the cells it lands past that edge.
    pub content_rect: Option<Rect>,
    /// The view the changes view replaced in its pane, which closing the
    /// changes view puts back.
    pub covered: Option<View>,
    /// True when the covered editor showed the diff view, so closing the
    /// changes view returns to the per-file diff it came from.
    pub covered_diff: bool,
    /// The place the cursor moves to once its file's excerpt is folded.
    ///
    /// A changes view opens before its excerpts exist, so the editor position
    /// it opened from waits here.
    pub pending_landing: Option<Landing>,
    /// The row of the view that the cursor's row keeps from the next paint
    /// until the reader acts, in place of the least scroll that shows it.
    ///
    /// A landing sets it from the screen row the cursor held in the layout the
    /// changes view opened from. The next paint turns it into a [`StackHold`]
    /// on the cursor, which every paint applies after it fits each excerpt to
    /// the width, so the rows it counts are the rows it paints.
    pub held_screen_row: Option<u16>,
    /// The text that a reload, a landing, a prompt that is left, or a paint in
    /// another size keeps on a row of the view until the reader next acts.
    pub view_hold: Option<StackHold>,
    /// The row of the view that the cursor's line stood on as of the last
    /// paint, or `None` when that paint did not show the line and once the
    /// reader opened or folded rows since.
    ///
    /// The paint after a diff moved the stack's rows reads it, per
    /// [`keep_cursor_line`].
    pub diff_seat: Option<StackHold>,
    /// A reload's seat placed the stack with the text under it, so the
    /// terminal takes the next scroll target with no ease. The emit drops the
    /// stack's pool when that target moved and declares it again on the
    /// target.
    pub pool_swap: bool,
    /// The focused excerpt's editor and its cursor as of the last paint.
    ///
    /// The paint scrolls to the cursor only when the cursor moved since, so a
    /// wheel scroll leaves the cursor off screen as an editor's wheel does,
    /// while a cursor move that no key made still comes into view.
    pub followed_cursor: Option<(EditorId, Point)>,
    /// The stack row of the focused excerpt's cursor as of the last emit to
    /// stoatty, or `None` before one.
    ///
    /// A selection step patches the page that the cursor left, so that page
    /// sheds the old selection even when no composite reads it.
    pub last_cursor_row: Option<usize>,
    /// The Scope that [`Self::cursor_scope`] last read, which it answers again
    /// while the cursor's row and the parse hold.
    pub scope_cache: Option<CursorScope>,
}

/// The Scope of the cursor's row in one excerpt, with the row and the parse
/// it was read from.
pub struct CursorScope {
    editor: EditorId,
    row: u32,
    /// The syntax version of the parse the chain was read from.
    syntax: u64,
    scope: Arc<FoldScope>,
}

/// The text pinned to a row of a changes view, so it keeps its screen row while
/// the stack changes around it.
///
/// A reload holds the stack rows that the old and the new files share. A
/// landing's held screen row becomes a hold on the cursor at the next paint,
/// so the line keeps the row it held in the editor while the stack fills in.
/// A landing with no such row holds the cursor on the row that it scrolled to.
/// A paint that fits the stack to another size holds what the view showed. A
/// prompt that is left holds what the view showed as the prompt opened.
///
/// Each paint finds the seat's stack row and scrolls so that row sits on
/// [`Self::screen_row`]. A reload edit, a relist, a parse, a rewrap, and the
/// refold that follows a landed diff map each move that row, and the paint
/// after each one scrolls to match. The hold ends at the reader's next input,
/// and when another writer moved the scroll from where the last paint left it.
#[derive(Clone, Copy)]
pub struct StackHold {
    pub(crate) seat: StackSeat,
    pub(crate) screen_row: usize,
    /// The rows that the view had when [`Self::screen_row`] was read.
    ///
    /// The screen row can lie past the end of a lower view, which then shows
    /// the text above its bottom margin.
    pub(crate) rows: usize,
    /// Whether the hold pads the stack's ends so its seat sits on
    /// [`Self::screen_row`] exactly, rather than stopping at the stack's first
    /// and last pages.
    ///
    /// A landing with a held screen row pads, so the line keeps the row it held
    /// in the editor. So does a prompt that opened over a view with blank rows,
    /// per [`view_place`]. Any other hold does not, since its seat already sits
    /// on a row that the stack shows.
    pub(crate) pads: bool,
    /// Whether a seat on the first line of a file sits lower than
    /// [`Self::screen_row`] where the rows from the file's header to that line
    /// need it.
    ///
    /// The lines that a diff shows as removed at the top of a file stand
    /// between the two, and no cursor goes to them, so a view that keeps the
    /// line on its row hides them. A landing on the line shows them. A reload
    /// shows them in a view that has the header in it.
    pub(crate) keeps_header: bool,
    /// The stack as the last paint left it, `None` before the first one.
    pub rested: Option<StackRest>,
}

impl StackHold {
    /// A hold that keeps the focused excerpt's cursor on row `screen_row` of a
    /// view of `rows` rows, padding the stack's ends as that row needs.
    pub fn on_cursor(screen_row: usize, rows: usize) -> Self {
        Self {
            seat: StackSeat::Cursor,
            screen_row,
            rows,
            pads: true,
            keeps_header: true,
            rested: None,
        }
    }

    /// The lowest row of a view of `viewport` rows that the held text may stand
    /// on.
    ///
    /// A view with fewer rows than [`Self::rows`] keeps the `scrolloff` margin
    /// under it, as [`follow_cursor`] does. Text that stood inside the margin
    /// only has to stay in the view.
    fn lowest_row(&self, viewport: usize, scrolloff: usize) -> usize {
        let margin = scrolloff.min(viewport / 2);
        let lower = viewport < self.rows && self.screen_row + margin < self.rows;
        viewport - 1 - if lower { margin } else { 0 }
    }

    /// Whether the scroll of `state` is where the hold was last read, which it
    /// always is ahead of the hold's first paint.
    fn rests(&self, state: &DiffChangesState) -> bool {
        self.rested.is_none_or(|rest| rest.scroll == state.scroll)
    }
}

/// What a changes view stood on when its hold was last read, which tells whether
/// another writer moved it since.
#[derive(Clone, Copy)]
pub struct StackRest {
    scroll: usize,
    /// How many rewraps had landed over all excerpts. [`Self::scroll`] counts
    /// other rows after the next one.
    landed_rewraps: u64,
}

impl StackRest {
    fn read(state: &DiffChangesState, editors: &SlotMap<EditorId, EditorState>) -> Self {
        Self {
            scroll: state.scroll,
            landed_rewraps: state
                .excerpts
                .iter()
                .filter_map(|excerpt| editors.get(excerpt.editor_id))
                .map(|editor| editor.display_map.landed_rewraps())
                .sum(),
        }
    }
}

/// What a [`StackHold`] keeps on its screen row.
#[derive(Clone, Copy)]
pub(crate) enum StackSeat {
    /// The focused excerpt's cursor, wherever the reload's landings put it.
    Cursor,
    /// The File Header of the excerpt that the editor shows.
    Header(EditorId),
    /// A text position in the excerpt that the editor shows.
    Text(EditorId, Anchor),
}

/// The rows at the top of a changes view that repeat the context of the stack
/// row under them, and hold while the stack scrolls.
///
/// The first row repeats the File Header of the excerpt under the stack's top
/// edge, so a long excerpt always says which file it shows. The second row
/// repeats the Scope of the hunk under it, so a long hunk always says which
/// item it is in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PinnedHeader {
    /// The index in [`DiffChangesState::excerpts`] of the excerpt whose header
    /// the first row repeats, or `None` when the first row shows the stack.
    pub file: Option<usize>,
    /// The Scope row that the second row repeats, or `None` when the second
    /// row shows the stack.
    pub scope: Option<PinnedScope>,
}

/// The Scope that a changes view's second row repeats, with the stack row of
/// the Scope row it repeats, which a press on the pinned row acts on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinnedScope {
    pub scope: Arc<FoldScope>,
    pub row: usize,
}

impl PinnedHeader {
    /// The rows at the top of the view that pinned rows cover.
    pub fn rows(&self) -> usize {
        usize::from(self.file.is_some()) + usize::from(self.scope.is_some())
    }
}

/// One changed file in a changes view's stack.
pub struct Excerpt {
    pub buffer_id: BufferId,
    /// The editor that shows the file in the diff view, which no pane shows.
    pub editor_id: EditorId,
    /// The file's path relative to the repository's working directory, which
    /// the header row shows and the stack sorts by.
    pub rel_path: String,
    /// The version of the buffer's diff map the folds were cut from, or `None`
    /// until the map lands.
    pub folded_version: Option<usize>,
    /// The buffer's syntax version when the folds were cut, or `None` before a
    /// parse. A parse that lands after the cut cuts again, so the fold rows
    /// take the Scopes that parse reads.
    pub folded_syntax: Option<u64>,
    /// The stack row of the excerpt's header, which [`layout_stack`] writes.
    pub top: usize,
    /// Whether the stack opened the buffer, so the buffer closes with the
    /// excerpt. A buffer that was open before the excerpt stays open.
    pub owns_buffer: bool,
    /// The buffer's text version at the last cut from a new diff map.
    ///
    /// A cut compares it with the text now, to tell a diff that an edit moved
    /// from a diff that moved under unchanged text. A cut that only a parse
    /// moved leaves it, because the parse of an edit lands before the diff map
    /// of that edit.
    pub cut_text: u64,
    /// Whether the cursor held a row open at the last cut or the last
    /// [`reveal_cursor`].
    ///
    /// A cursor that the reader put inside a fold keeps its row open through
    /// the cuts after it.
    pub cursor_held: bool,
    /// Whether a reload replaced the buffer's text since the last cut from a
    /// new diff map, so the text change is no edit of the reader's.
    pub reloaded: bool,
    /// The row spans a reader opened out of the folds, which every refold keeps
    /// open until a collapse drops them.
    ///
    /// Each span is an anchor at the start of its first row and an anchor at
    /// the end of its last row, so an edit above a span carries the span with
    /// its lines.
    pub revealed: Vec<(Anchor, Anchor)>,
    /// The Scope of the first change when no fold lies above it, which a row
    /// under the header shows.
    ///
    /// `None` when a fold row names the first change. It is `None` too when
    /// the first change lies at the top level, or the language has no outline
    /// query, since the row then has no Scope to show.
    pub scope_row: Option<Arc<FoldScope>>,
    /// Whether the file holds no line and has no base, so the stack shows one
    /// note row for it in place of rows. [`refold`] writes it at each cut.
    pub empty: bool,
    /// The conflict blocks the file's text holds, as [`conflict_starts`]
    /// counts them at each cut.
    ///
    /// The count reads the markers in any file's text, so it names real
    /// conflicts only for a file that the tally lists as unmerged.
    pub conflicts: u32,
    /// Whether the stack shows the file as its header alone, because the
    /// reader folded it or because the stack opened a deleted file.
    ///
    /// A press on the header flips it, and a landing on the file clears it.
    pub collapsed: bool,
}

impl Excerpt {
    /// Whether the stack shows rows of the excerpt's editor, the rows a cursor
    /// stands on.
    ///
    /// An excerpt that waits on its diff map shows none yet, the excerpt of an
    /// empty file shows its note row alone, and a folded file shows its header
    /// alone, so `j`, `k`, a search, and the staging keys pass it.
    pub fn shows_rows(&self) -> bool {
        self.folded_version.is_some() && !self.empty && !self.collapsed
    }

    /// The Scope that the row under the header shows, which a folded file
    /// hides with its rows.
    pub fn shown_scope(&self) -> Option<&Arc<FoldScope>> {
        self.scope_row.as_ref().filter(|_| !self.collapsed)
    }

    /// The kind `tallies` names for the excerpt's file, or `None` when the
    /// tally holds no entry for it.
    ///
    /// A file listed for an unsaved edit alone shows with no entry, and its
    /// File Header reads it as modified.
    pub fn file_kind<'a>(&self, tallies: Option<&'a HunkTallies>) -> Option<&'a FileKind> {
        let change = tallies?.change(Path::new(&self.rel_path))?;
        Some(&change.kind)
    }
}

/// The excerpt that the reader's own edit took off the stack, kept with its
/// editor and buffer as the target of the history keys.
///
/// An undo there acts on the file the edit changed, though the focus moved to
/// another excerpt, and the undo that brings the change back brings the
/// excerpt back.
pub struct DroppedExcerpt {
    pub excerpt: Excerpt,
    /// The text version of each buffer of the stack at the drop. An edit to one
    /// of them ends the target, since the history keys then act on the focused
    /// excerpt as in any editor.
    pub versions: Vec<(BufferId, u64)>,
}

/// The size of one excerpt's diff, which its header row counts out.
///
/// The line counts take every row a hunk marks. A modified line counts once on
/// each side. A moved line counts as added where it went and as removed where
/// it left. A reindented line counts on each side too, though the tree pass
/// finds no change in it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExcerptStats {
    /// Live rows the hunks mark.
    pub added: u32,
    /// Base lines the hunks remove.
    pub removed: u32,
    /// Every hunk the line pass found, which the git walk stops on.
    pub hunks: usize,
    /// Hunks the tree pass narrowed to the rows whose tokens changed.
    pub structural: usize,
}

impl ExcerptStats {
    /// Counts the hunks of `map`.
    pub fn of(map: &DiffMap) -> Self {
        map.hunks().fold(Self::default(), |stats, hunk| {
            // A moved-to hunk's base range names the lines it came from. The
            // moved-away hunk, which holds no live rows, removes those lines,
            // so only that hunk counts them.
            let removed = match hunk.status {
                DiffHunkStatus::Deleted | DiffHunkStatus::Modified => map.base_line_count(hunk),
                DiffHunkStatus::Moved if hunk.buffer_line_range.is_empty() => {
                    map.base_line_count(hunk)
                },
                DiffHunkStatus::Moved | DiffHunkStatus::Added => 0,
            };
            Self {
                added: stats.added + hunk.buffer_line_range.len() as u32,
                removed: stats.removed + removed,
                hunks: stats.hunks + 1,
                structural: stats.structural + usize::from(hunk.refined()),
            }
        })
    }
}

/// The editor position a changes view lands its cursor on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Landing {
    /// The buffer the position is in, whose diff map decides whether the file
    /// is still to join the list.
    pub buffer_id: BufferId,
    pub rel_path: String,
    pub row: u32,
    pub column: u32,
    /// The row of the view the cursor sat on in the layout the landing came
    /// from, so a flip keeps the line where the eyes are. `None` when the
    /// cursor sat above the view.
    pub screen_row: Option<u16>,
}

/// The state of a workspace that a changes view's excerpts were listed from.
///
/// A list is current while its stamp equals the workspace's stamp now.
/// `epoch` moves when the diff base, the git state, or the repository tally
/// changes. `maps` moves with the diff map of every open buffer, which
/// decides whether an unsaved edit puts its file in the list, and `paths`
/// moves when a buffer opens, closes, or changes its path.
///
/// Each part is a counter its owner moves, so a read walks no buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StackStamp {
    epoch: u64,
    pub maps: u64,
    pub paths: u64,
}

/// The way an expand opens the unchanged lines of a fold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExpandDir {
    /// The nearest fold above the cursor, from its bottom edge.
    Up,
    /// The nearest fold below the cursor, from its top edge.
    Down,
    /// The whole fold under the cursor, or the nearest fold each way whole.
    All,
}

/// The edge of a fold that an expand opens lines from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FoldEdge {
    /// The fold's first lines, so the hunk above the fold grows down.
    Top,
    /// The fold's last lines, so the hunk below the fold grows up.
    Bottom,
    /// The whole fold.
    Whole,
}

/// The Fold Buttons a fold row carries, by the hunks on either side of its
/// fold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FoldButtons {
    /// The fold above a file's first hunk, which only grows up.
    Up,
    /// The fold below a file's last hunk, which only grows down.
    Down,
    /// A fold between two hunks, which grows from either edge.
    Both,
    /// A fold of [`EXPAND_STEP`] lines or fewer, which opens whole.
    Whole,
}

impl FoldButtons {
    /// The arrow of each button from left to right, with the edge a press on
    /// it opens the fold from.
    pub fn glyphs(self) -> &'static [(char, FoldEdge)] {
        match self {
            Self::Up => &[('\u{2191}', FoldEdge::Bottom)],
            Self::Down => &[('\u{2193}', FoldEdge::Top)],
            Self::Both => &[('\u{2193}', FoldEdge::Top), ('\u{2191}', FoldEdge::Bottom)],
            Self::Whole => &[('\u{2195}', FoldEdge::Whole)],
        }
    }
}

/// The mark on the rows an expand just opened, which fades out so the opened
/// lines then read as plain context.
///
/// An excerpt's editor holds one per expand. The frame timer ages it and drops
/// it once its fade ends, at [`REVEAL_HOLD`] plus [`REVEAL_FADE`].
#[derive(Debug, PartialEq)]
pub struct RevealFlash {
    /// The buffer rows the expand opened.
    pub rows: Range<u32>,
    /// Seconds since the expand.
    pub age: f32,
}

impl RevealFlash {
    /// The share of the mark's full color the rows take at the flash's age.
    ///
    /// The full mark holds through [`REVEAL_HOLD`], so the eye finds the
    /// opened rows. It then eases out over [`REVEAL_FADE`] on the curve a
    /// reload flash fades on, so the mark leaves no hard edge as it ends.
    pub fn strength(&self) -> f32 {
        // The end reads the whole age, the sum the frame timer drops a flash
        // at. At that age `age - REVEAL_HOLD` rounds below `REVEAL_FADE` in
        // f32, which leaves a sliver of strength.
        if self.age >= REVEAL_HOLD + REVEAL_FADE {
            return 0.0;
        }
        let fading = self.age - REVEAL_HOLD;
        if fading <= 0.0 {
            return 1.0;
        }
        (1.0 - fading / REVEAL_FADE).powi(2)
    }
}

/// One run of the Scope a fold row names, with the role that colors it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopePart {
    pub text: String,
    pub role: ScopeRole,
}

/// The theme scope a [`ScopePart`] takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScopeRole {
    /// An item's keyword, in `diff.scope.keyword`.
    Keyword,
    /// An item's name, in `diff.scope.name`.
    Name,
    /// A mark between items or a label, in `diff.scope.separator`.
    Separator,
    /// The mark of an added item, in `diff.added`.
    Added,
    /// The mark of a removed item, in `diff.deleted`.
    Removed,
}

impl ScopePart {
    fn new(text: impl Into<String>, role: ScopeRole) -> Self {
        Self {
            text: text.into(),
            role,
        }
    }
}

impl ScopeRole {
    /// The theme scope whose foreground colors a part of this role.
    pub fn theme_scope(self) -> &'static str {
        match self {
            Self::Keyword => scope::DIFF_SCOPE_KEYWORD,
            Self::Name => scope::DIFF_SCOPE_NAME,
            Self::Separator => scope::DIFF_SCOPE_SEPARATOR,
            Self::Added => scope::DIFF_ADDED,
            Self::Removed => scope::DIFF_DELETED,
        }
    }
}

/// A buffer's parse and its language, which a fold row reads its Scope from,
/// with the memo of trees that a parse of the diff's base text reads through.
pub struct ScopeParse {
    syntax: SyntaxState,
    language: Arc<Language>,
    cache: TreeCache,
}

impl ScopeParse {
    /// The parse of buffer `id`, or `None` while the buffer has no parse and
    /// for a language with no outline query. A base parse reads through
    /// `cache`, the memo the workspace's diffs share.
    ///
    /// The parse is a clone, which bumps a refcount and copies no tree.
    pub fn of(buffers: &BufferRegistry, id: BufferId, cache: &TreeCache) -> Option<Self> {
        let language = buffers.language_for(id)?;
        language.outline_query()?;
        Some(Self {
            syntax: buffers.syntax(id)?.clone(),
            language,
            cache: cache.clone(),
        })
    }
}

/// The reader of one cut's Scopes, from the buffer's parse and, on the first
/// change that needs it, a parse of the diff's base text.
struct ScopeReader<'a> {
    parse: &'a ScopeParse,
    query: &'a Query,
    map: &'a DiffMap,
    rope: &'a Rope,
    /// The rows of each change with its hunk, in buffer order.
    changes: Vec<(Range<u32>, &'a DiffHunk)>,
    /// The base text's tree and rope once a change reads them, holding `None`
    /// when the diff has no base text or the base does not parse.
    base: OnceCell<Option<(Tree, Rope)>>,
}

impl<'a> ScopeReader<'a> {
    /// The reader of `map`'s changes over `rope`, which `parse` parsed, or
    /// `None` for a language with no outline query.
    fn new(parse: &'a ScopeParse, map: &'a DiffMap, rope: &'a Rope) -> Option<Self> {
        Some(Self {
            parse,
            query: parse.language.outline_query()?,
            map,
            rope,
            changes: changed_rows(map),
            base: OnceCell::new(),
        })
    }

    /// The Scope of the fold over `gap` in a buffer of `line_count` rows, the
    /// items that hold the first change below the gap, or the end of the file
    /// for a gap that reaches it.
    ///
    /// `None` for a gap with no change below it that still ends before the file
    /// does, such as a gap above a row that the cursor holds open.
    fn gap_scope(&self, gap: &Range<u32>, line_count: u32) -> Option<FoldScope> {
        if gap.end >= line_count {
            return Some(FoldScope {
                segments: Vec::new(),
                split: None,
                end: FoldEnd::EndOfFile,
                mark: ScopeMark::None,
            });
        }
        let (rows, hunk) = self
            .changes
            .iter()
            .find(|(rows, _)| rows.start >= gap.end)?;
        Some(self.change_scope(rows, hunk))
    }

    /// The Scope of a change over buffer `rows` of `hunk`.
    ///
    /// The chain is the one at the first character of the first row. A last row
    /// in another innermost item keeps its own chain as the split. When one
    /// chain holds the other, the change lies inside the shorter chain's
    /// innermost item, so the Scope is the shorter chain.
    ///
    /// A deletion reads its chain from the base text, and takes the removed
    /// mark when it removes the innermost item whole. An added hunk that adds
    /// an item of its chain whole takes the added mark, and its chain ends at
    /// the outermost such item. A modified hunk whose first row holds the
    /// innermost item's name takes the renamed mark when the base names that
    /// item otherwise.
    fn change_scope(&self, rows: &Range<u32>, hunk: &DiffHunk) -> FoldScope {
        let scope = |segments, split, mark| FoldScope {
            segments,
            split,
            end: FoldEnd::None,
            mark,
        };
        if hunk.buffer_line_range.is_empty()
            && let Some(segments) = self.base_chain(hunk.base_byte_range.start)
        {
            let whole = segments
                .last()
                .is_some_and(|item| covers(&hunk.base_byte_range, &item.item_range));
            let mark = match whole {
                true => ScopeMark::Removed,
                false => ScopeMark::None,
            };
            return scope(segments, None, mark);
        }

        let (first, last) = (rows.start, rows.end - 1);
        let mut segments = self.live_chain(first);
        if hunk.status == DiffHunkStatus::Added {
            let bytes = row_bytes(self.rope, first..last + 1);
            if let Some(whole) = segments
                .iter()
                .position(|item| covers(&bytes, &item.item_range))
            {
                segments.truncate(whole + 1);
                return scope(segments, None, ScopeMark::Added);
            }
        }

        let split = match last == first {
            true => None,
            false => {
                let tail = self.live_chain(last);
                let common = segments
                    .iter()
                    .zip(&tail)
                    .take_while(|(head, tail)| head.item_range == tail.item_range)
                    .count();
                match common == segments.len().min(tail.len()) {
                    true => {
                        segments.truncate(common);
                        None
                    },
                    false => Some(tail),
                }
            },
        };
        let mark = match hunk.status == DiffHunkStatus::Modified
            && first == hunk.buffer_line_range.start
        {
            true => self.renamed(&segments, first, hunk),
            false => ScopeMark::None,
        };
        scope(segments, split, mark)
    }

    /// The renamed mark of `hunk`, a modified hunk from buffer row `first`,
    /// when that row holds the name of the innermost item of `segments` and
    /// the base chain at the hunk's base start ends on an item of the same
    /// keyword with another name.
    fn renamed(&self, segments: &[ScopeSegment], first: u32, hunk: &DiffHunk) -> ScopeMark {
        let Some(item) = segments
            .last()
            .filter(|item| self.rope.offset_to_point(item.name_range.start).row == first)
        else {
            return ScopeMark::None;
        };
        let base = self.base_chain(hunk.base_byte_range.start);
        match base.as_ref().and_then(|base| base.last()) {
            Some(old) if old.keyword == item.keyword && old.name != item.name => {
                ScopeMark::Renamed(old.name.clone())
            },
            _ => ScopeMark::None,
        }
    }

    /// The chain at the first character of buffer row `row`.
    fn live_chain(&self, row: u32) -> Vec<ScopeSegment> {
        scope_chain(
            self.query,
            self.parse.syntax.tree.root_node(),
            self.rope,
            first_text_byte(self.rope, row),
        )
    }

    /// The chain at the first character of the base line that holds base byte
    /// `byte`, or `None` when the diff has no base text or the base does not
    /// parse.
    ///
    /// The first call parses the base text through the memo the workspace's
    /// diffs share, and later calls read that parse.
    fn base_chain(&self, byte: usize) -> Option<Vec<ScopeSegment>> {
        let (tree, rope) = self
            .base
            .get_or_init(|| {
                let text = self.map.base_text()?;
                let tree = parse_memoized(&self.parse.language, text, Some(&self.parse.cache))?;
                Some((tree, Rope::from(text.as_str())))
            })
            .as_ref()?;
        let row = rope.offset_to_point(byte.min(rope.len())).row;
        Some(scope_chain(
            self.query,
            tree.root_node(),
            rope,
            first_text_byte(rope, row),
        ))
    }
}

impl DiffChangesState {
    /// Scrolls the least distance that keeps stack row `row` on screen in a
    /// viewport of `rows` rows, clear of the rows that pin at its top.
    ///
    /// A zero-row viewport, as in a pane with no layout, leaves the scroll as
    /// it is.
    pub fn ensure_row_visible(
        &mut self,
        editors: &mut SlotMap<EditorId, EditorState>,
        row: usize,
        rows: usize,
    ) {
        if rows == 0 {
            return;
        }
        if row >= self.scroll + rows {
            self.scroll = row + 1 - rows;
        }
        self.uncover_row(editors, row);
    }

    /// Scrolls up the least distance that shows stack row `row` clear of the
    /// rows that pin at the top of the view, as [`pinned_header`] names them.
    ///
    /// A row above the view comes into view this way too. A row clear of the
    /// pinned rows leaves the scroll as it is.
    pub fn uncover_row(&mut self, editors: &mut SlotMap<EditorId, EditorState>, row: usize) {
        if row < self.scroll + pinned_header(self, editors, self.scroll).rows() {
            self.scroll = clear_scroll(self, editors, row, 0);
        }
    }

    /// Take every excerpt the view holds, the dropped one included, for a
    /// release when the view or its working tree goes.
    pub fn drain_excerpts(&mut self) -> Vec<Excerpt> {
        let mut excerpts = mem::take(&mut self.excerpts);
        excerpts.extend(self.dropped.take().map(|dropped| dropped.excerpt));
        excerpts
    }

    /// Ready the stack to wait while no pane shows it, and answer the view it
    /// covered.
    ///
    /// A parked stack covers no view and keeps no landing, held row, or pad
    /// rows, since the changes view that takes it next brings its own. Its
    /// excerpts keep their editors, folds, and cursors.
    pub fn park(&mut self) -> Option<View> {
        self.covered_diff = false;
        self.pending_landing = None;
        self.held_screen_row = None;
        self.lead_rows = 0;
        self.tail_rows = 0;
        self.covered.take()
    }

    /// The excerpt whose editor has focus, or `None` on an empty stack.
    pub fn focused_excerpt(&self) -> Option<&Excerpt> {
        self.excerpts.get(self.focused)
    }

    /// The index of the excerpt a jump into `buffer_id` lands on.
    ///
    /// `None` when no excerpt holds the buffer, when its excerpt waits on its
    /// first fold, and when it holds an empty file, since none of those shows
    /// a row a cursor stands on. A file folded to its header counts, since a
    /// landing opens it.
    pub fn landing_excerpt(&self, buffer_id: BufferId) -> Option<usize> {
        self.excerpts.iter().position(|excerpt| {
            excerpt.buffer_id == buffer_id && excerpt.folded_version.is_some() && !excerpt.empty
        })
    }

    /// The stack rows that hold the excerpts, between the lead and the tail
    /// pad rows, as of the last [`layout_stack`].
    ///
    /// The minimap strip holds these rows alone, so a strip row counts from
    /// the first excerpt's header.
    pub fn content_rows(&self) -> Range<usize> {
        self.lead_rows..self.rows.saturating_sub(self.tail_rows)
    }

    /// The lines the stack's hunks add and remove, as `(added, removed)`.
    ///
    /// Each count is the sum of [`ExcerptStats`] over the excerpts, so the
    /// stack counts what its file headers count.
    pub fn line_counts(&self, buffers: &BufferRegistry) -> (u32, u32) {
        self.excerpts
            .iter()
            .map(|excerpt| excerpt_stats(excerpt, buffers))
            .fold((0, 0), |(added, removed), stats| {
                (added + stats.added, removed + stats.removed)
            })
    }

    /// The Scope of the row under the focused excerpt's cursor, which the
    /// status row names.
    ///
    /// The chain is the one at the row's first character, so every column of
    /// a row names the same items. While the parse lags an edit, the Scope read
    /// before the edit holds. The status row thus keeps the name between a
    /// keystroke and the parse after it.
    ///
    /// `None` for a language with no outline query, and while the buffer has
    /// no parse.
    pub fn cursor_scope(
        &mut self,
        editors: &mut SlotMap<EditorId, EditorState>,
        buffers: &BufferRegistry,
    ) -> Option<Arc<FoldScope>> {
        let excerpt = self.focused_excerpt()?;
        let (editor_id, buffer_id) = (excerpt.editor_id, excerpt.buffer_id);
        let editor = editors.get_mut(editor_id)?;
        let row = cursor_point(editor).row;
        let language = buffers.language_for(buffer_id)?;
        let query = language.outline_query()?;
        let syntax = buffers.syntax(buffer_id)?;

        let held = self
            .scope_cache
            .as_ref()
            .filter(|held| held.editor == editor_id);
        let snapshot = editor.display_map.snapshot();
        let buffer = snapshot.buffer_snapshot();
        // A parse of older text puts its items at the wrong bytes.
        if syntax.version != buffer.version() {
            return held.map(|held| held.scope.clone());
        }
        if let Some(held) = held.filter(|held| held.row == row && held.syntax == syntax.version) {
            return Some(held.scope.clone());
        }

        let rope = buffer.rope();
        let scope = Arc::new(FoldScope {
            segments: scope_chain(
                query,
                syntax.tree.root_node(),
                rope,
                first_text_byte(rope, row),
            ),
            split: None,
            end: FoldEnd::None,
            mark: ScopeMark::None,
        });
        self.scope_cache = Some(CursorScope {
            editor: editor_id,
            row,
            syntax: syntax.version,
            scope: scope.clone(),
        });
        Some(scope)
    }
}

impl Default for DiffChangesState {
    /// An empty stack at its top, that covers no view and waits on no landing.
    fn default() -> Self {
        Self {
            excerpts: Vec::new(),
            focused: 0,
            tree: None,
            scroll: 0,
            lead_rows: 0,
            tail_rows: 0,
            rows: 0,
            synced: None,
            listed_focus: None,
            insert_kept: false,
            dropped: None,
            viewport_rows: 0,
            minimap_rect: None,
            content_rect: None,
            covered: None,
            covered_diff: false,
            pending_landing: None,
            held_screen_row: None,
            view_hold: None,
            diff_seat: None,
            pool_swap: false,
            followed_cursor: None,
            last_cursor_row: None,
            scope_cache: None,
        }
    }
}

impl StackStamp {
    /// Read the stamp of `ws` as it stands.
    pub fn read(ws: &Workspace) -> Self {
        Self {
            epoch: ws.diff_changes_epoch,
            maps: ws.diff_maps_epoch(),
            paths: ws.buffers.paths_epoch(),
        }
    }
}

/// Bring every changes view of the active workspace in step with the
/// workspace, and report whether anything moved.
///
/// A moved stamp, a moved focus, or an ended insert mode lists each stale
/// stack's files anew. An excerpt whose file left the list goes, and a focus on
/// it moves to the first change of the next excerpt. Only insert mode keeps
/// the focused excerpt, until the mode ends. A file with no excerpt gets one.
/// An excerpt that the reader's own edit dropped stays the target of the
/// history keys, and goes once a buffer of its stack takes an edit.
/// An excerpt whose buffer's diff map moved refolds, and each waiting landing
/// lands once its excerpt is folded. A focus on an excerpt that shows no rows
/// moves to one that does, as [`settle_focus`] moves it. The list reads the
/// repository tally, which the pump drives too, and the buffers a disposed
/// changes view released close here.
/// Answers on the contract every pump in [`Stoat::drive_pumps`] answers.
pub fn pump_diff_changes_stack(stoat: &mut Stoat) -> bool {
    let released = mem::take(&mut stoat.active_workspace_mut().diff_changes_released);
    for &buffer_id in &released {
        buffer_lifecycle::close_released_buffer(stoat, buffer_id);
    }
    if stoat.active_workspace().diff_changes_views.is_empty() {
        return !released.is_empty();
    }

    // Ahead of the tally, since a move to another working tree owes one.
    stoat.sync_repo_root();
    let tallied = {
        let executor = stoat.executor.clone();
        let git_host = stoat.git_host.clone();
        let redraw = stoat.redraw_notify.clone();
        stoat
            .active_workspace_mut()
            .pump_tally(&executor, &git_host, &redraw)
    };
    let relisted = relist(stoat);
    let expired: Vec<Excerpt> = {
        let Workspace {
            diff_changes_views,
            buffers,
            ..
        } = stoat.active_workspace_mut();
        diff_changes_views
            .values_mut()
            .filter(|state| stack_edited_since(state, buffers))
            .filter_map(|state| state.dropped.take())
            .map(|dropped| dropped.excerpt)
            .collect()
    };
    let expired_any = !expired.is_empty();
    release_excerpts(stoat, expired);

    let ws = stoat.active_workspace_mut();
    let refolded = refold(ws);
    let landed = land_pending(ws);
    let mut settled = false;
    for state in ws.diff_changes_views.values_mut() {
        settled |= settle_focus(state);
    }
    !released.is_empty() || tallied || relisted || expired_any || refolded || landed || settled
}

/// Move the focus of `state` off a cut excerpt that shows no rows, and report
/// whether it moved.
///
/// The excerpt of an empty file shows its note row alone, and a folded file
/// its header alone, so no cursor stands in either. The focus moves to the
/// nearest excerpt that shows rows, the ones below it first. An excerpt that
/// waits on its diff map keeps the focus, since it shows rows once its map
/// lands.
fn settle_focus(state: &mut DiffChangesState) -> bool {
    let Some(focused) = state.focused_excerpt() else {
        return false;
    };
    if focused.folded_version.is_none() || focused.shows_rows() {
        return false;
    }
    let below = state.focused + 1..state.excerpts.len();
    let above = (0..state.focused).rev();
    let Some(index) = below
        .chain(above)
        .find(|&index| state.excerpts[index].shows_rows())
    else {
        return false;
    };
    state.focused = index;
    state.held_screen_row = None;
    true
}

/// Fold excerpt `index` of `state` to its header, or open it when it shows its
/// header alone, as a press on its File Header does.
///
/// A fold of the focused excerpt moves the focus as [`settle_focus`] does. A
/// header above the view's top, as under a pinned header, scrolls back into
/// the view's first row, and the scroll stays within the stack's last page.
pub fn toggle_file(
    state: &mut DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
    index: usize,
) {
    let Some(excerpt) = state.excerpts.get_mut(index) else {
        return;
    };
    excerpt.collapsed = !excerpt.collapsed;
    state.diff_seat = None;
    let rows = layout_stack(state, editors);
    settle_focus(state);

    let top = state.excerpts[index].top;
    state.scroll = state
        .scroll
        .min(top)
        .min(rows.saturating_sub(state.viewport_rows));
}

/// Lay the excerpts of `state` out in stack rows, and answer the total.
///
/// Each excerpt takes a header row and then its display rows, and
/// [`Excerpt::top`] records its header's row. An excerpt that waits on its
/// diff map takes its header row alone, so it shows no row before its folds
/// are cut.
///
/// The stack opens with [`DiffChangesState::lead_rows`] blank rows and closes
/// with [`DiffChangesState::tail_rows`], which belong to no excerpt.
pub fn layout_stack(
    state: &mut DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
) -> usize {
    let mut row = state.lead_rows;
    for excerpt in &mut state.excerpts {
        excerpt.top = row;
        row += header_rows(excerpt) + excerpt_rows(excerpt, editors);
    }
    row += state.tail_rows;
    state.rows = row;
    row
}

/// The stack rows above `excerpt`'s first display row, its header row and the
/// row that [`Excerpt::scope_row`] holds a Scope for.
///
/// The excerpt of an [`Excerpt::empty`] file takes its note row here too, the
/// one row it shows under its header. A [`Excerpt::collapsed`] file takes its
/// header row alone.
pub fn header_rows(excerpt: &Excerpt) -> usize {
    if excerpt.collapsed {
        return 1;
    }
    1 + usize::from(excerpt.scope_row.is_some()) + usize::from(excerpt.empty)
}

/// The display rows of `excerpt`'s editor that the stack's window shows, as of
/// the last [`layout_stack`], or `None` when the window shows none of them.
///
/// `rows` is the excerpt's display row count, from [`excerpt_rows`]. The
/// header row above them is no row of the excerpt's editor.
pub(crate) fn shown_excerpt_rows(
    state: &DiffChangesState,
    excerpt: &Excerpt,
    rows: usize,
) -> Option<Range<u32>> {
    let first = excerpt.top + header_rows(excerpt);
    let start = state.scroll.max(first);
    let end = (state.scroll + state.viewport_rows).min(first + rows);
    (start < end).then(|| (start - first) as u32..(end - first) as u32)
}

/// The rows that pin at the top of `state`'s view when the stack scrolls to
/// stack row `scroll`, as of the last [`layout_stack`].
///
/// The first row pins the header of the excerpt that holds row `scroll` when
/// that row lies past the header and before the excerpt's last row. A header
/// row at the top shows in place. The excerpt's last row shows in place too,
/// so the next header shows under it and two headers never stack. A view under
/// [`PINNED_MIN_VIEWPORT`] rows pins nothing.
///
/// Under a pinned header, the second row pins the nearest Scope row above the
/// stack row it covers. A Scope row on the second row itself shows in place.
/// The stack row there shows in place too when the row under it is the next
/// Scope row or the excerpt's end, since no row of the pinned Scope's section
/// then shows under it. A fold row over a top-level hunk names no Scope, so
/// the second row pins nothing while that fold row is the nearest above.
pub fn pinned_header(
    state: &DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
    scroll: usize,
) -> PinnedHeader {
    if state.viewport_rows < PINNED_MIN_VIEWPORT {
        return PinnedHeader::default();
    }
    let Some(index) = state
        .excerpts
        .iter()
        .rposition(|excerpt| excerpt.top <= scroll)
    else {
        return PinnedHeader::default();
    };
    let top = state.excerpts[index].top;
    let end = state
        .excerpts
        .get(index + 1)
        .map_or(state.content_rows().end, |next| next.top);
    if top >= scroll || scroll + 1 >= end {
        return PinnedHeader::default();
    }

    let slot = scroll + 1;
    let scope = scope_row_at_or_above(state, editors, index, slot)
        .filter(|(_, scope)| !scope.is_top_level())
        .filter(|&(at, _)| at < slot && slot + 1 < end)
        .filter(|_| {
            !matches!(
                scope_row_at_or_above(state, editors, index, slot + 1),
                Some((at, _)) if at == slot + 1
            )
        })
        .map(|(row, scope)| PinnedScope { scope, row });
    PinnedHeader {
        file: Some(index),
        scope,
    }
}

/// The stack row and the Scope of the nearest Scope row at or above stack row
/// `row` in excerpt `index`, as of the last [`layout_stack`].
///
/// A Scope row is a fold row whose placeholder carries a Scope, or the
/// excerpt's bare Scope row under its header. `None` on the header row and
/// where no Scope row lies at or above `row`.
fn scope_row_at_or_above(
    state: &DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
    index: usize,
    row: usize,
) -> Option<(usize, Arc<FoldScope>)> {
    let excerpt = state.excerpts.get(index)?;
    let bare = excerpt
        .shown_scope()
        .cloned()
        .map(|scope| (excerpt.top + 1, scope));
    let rows_top = excerpt.top + header_rows(excerpt);
    if row < rows_top {
        return bare.filter(|&(at, _)| at == row);
    }

    let display_row = (row - rows_top) as u32;
    let editor = editors.get_mut(excerpt.editor_id)?;
    let snapshot = editor.display_map.snapshot();
    let folds = snapshot.fold_snapshot();
    let inlays = folds.inlay_snapshot();
    let point = snapshot
        .row_start_at_or_after(display_row)
        .unwrap_or_else(|| snapshot.buffer_snapshot().rope().max_point());
    let inlay_row = inlays.to_inlay_point(point).row();
    folds
        .folds_in_range(InlayPoint::default()..InlayPoint::new(inlay_row + 1, 0))
        .into_iter()
        .rev()
        .find_map(|fold| {
            let scope = fold.placeholder.scope.clone()?;
            let start = inlays.to_buffer_point(fold.range.start);
            let fold_row = snapshot.buffer_to_display(start).row;
            (fold_row <= display_row).then(|| (rows_top + fold_row as usize, scope))
        })
        .or(bare)
}

/// The greatest scroll that shows stack row `row` at least `margin` rows under
/// the rows that pin at that scroll, or 0 where no scroll does.
///
/// A scroll one row up sometimes pins a row less, so the walk steps up one row
/// at a time.
fn clear_scroll(
    state: &DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
    row: usize,
    margin: usize,
) -> usize {
    let mut scroll = row.saturating_sub(margin);
    while scroll > 0 && row < scroll + pinned_header(state, editors, scroll).rows() + margin {
        scroll -= 1;
    }
    scroll
}

/// The stack row that a press on stack row `row` acts on, and whether the
/// press lands on a pinned row.
///
/// A press on a pinned row acts on the row it repeats. The pinned header
/// repeats its excerpt's header, and the pinned Scope repeats its Scope row.
/// Every other row acts on itself.
pub fn pinned_row(
    state: &DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
    row: usize,
) -> (usize, bool) {
    let pinned = pinned_header(state, editors, state.scroll);
    match (row.checked_sub(state.scroll), pinned.file, pinned.scope) {
        (Some(0), Some(index), _) => (state.excerpts[index].top, true),
        (Some(1), _, Some(scope)) => (scope.row, true),
        _ => (row, false),
    }
}

/// The display rows `excerpt` shows, zero while it waits on its diff map and
/// for an empty file, whose note row counts among its header rows.
///
/// The count is current with every edit, fold, and wrap, and reads with no
/// snapshot clone while none moved, so a layout per frame pays the version
/// checks alone.
pub fn excerpt_rows(excerpt: &Excerpt, editors: &mut SlotMap<EditorId, EditorState>) -> usize {
    if !excerpt.shows_rows() {
        return 0;
    }
    editors
        .get_mut(excerpt.editor_id)
        .map_or(0, |editor| editor.display_map.line_count() as usize)
}

/// The size of `excerpt`'s diff, all zero while its buffer has no diff map.
pub fn excerpt_stats(excerpt: &Excerpt, buffers: &BufferRegistry) -> ExcerptStats {
    let Some(buffer) = buffers.get(excerpt.buffer_id) else {
        return ExcerptStats::default();
    };
    let buffer = buffer.read().expect("buffer poisoned");
    buffer
        .diff_map
        .as_ref()
        .map_or_else(ExcerptStats::default, ExcerptStats::of)
}

/// The lines that a folded `excerpt` of a file of `kind` hides, which its File
/// Header counts.
///
/// A deleted file hides the old text that its diff removes. Any other file
/// hides its buffer's lines.
pub fn hidden_lines(excerpt: &Excerpt, kind: &FileKind, buffers: &BufferRegistry) -> u32 {
    if matches!(kind, FileKind::Deleted) {
        return excerpt_stats(excerpt, buffers).removed;
    }
    let Some(buffer) = buffers.get(excerpt.buffer_id) else {
        return 0;
    };
    let buffer = buffer.read().expect("buffer poisoned");
    rope_lines(buffer.rope())
}

/// The lines `rope` holds, as [`fold_lines`] counts them, so the empty row
/// after a final newline holds no line.
pub fn rope_lines(rope: &Rope) -> u32 {
    fold_lines(rope, &(0..rope.max_point().row + 1))
}

/// Whether the file of `excerpt` has no base, so its first row reads `no base`
/// on the base half.
///
/// `false` while the buffer waits on its diff map.
pub fn excerpt_no_base(excerpt: &Excerpt, buffers: &BufferRegistry) -> bool {
    buffers.get(excerpt.buffer_id).is_some_and(|buffer| {
        buffer
            .read()
            .expect("buffer poisoned")
            .diff_map
            .as_ref()
            .is_some_and(no_base)
    })
}

/// Whether `map` diffs against an empty base text, as a file that the base does
/// not hold does, so every line of the file is new.
///
/// A map with no base text at all, as a test builds one from bare hunks, says
/// nothing about the base, so it does not count. The diff pipeline gives every
/// map it builds its base text.
fn no_base(map: &DiffMap) -> bool {
    map.base_text().is_some_and(|text| text.is_empty())
}

/// The stack row of the focused excerpt's cursor, as of the last
/// [`layout_stack`].
///
/// `None` on an empty stack, and while the focused excerpt shows no rows.
pub fn cursor_stack_row(
    state: &DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
) -> Option<usize> {
    let excerpt = state.focused_excerpt()?;
    if !excerpt.shows_rows() {
        return None;
    }
    let editor = editors.get_mut(excerpt.editor_id)?;
    Some(excerpt.top + header_rows(excerpt) + editor_view::cursor_display_row(editor) as usize)
}

/// The row of the view that the focused changes view's cursor sits on.
///
/// `None` with no changes view focused, and when the cursor lies off the rows
/// the stack's last paint showed. Lays the stack out first, so the row reads
/// the excerpts as they stand.
pub fn stack_screen_row(stoat: &mut Stoat) -> Option<u32> {
    let ws = stoat.active_workspace_mut();
    let id = ws.focused_diff_changes_id()?;
    let Workspace {
        diff_changes_views,
        editors,
        ..
    } = ws;
    let state = diff_changes_views.get_mut(id)?;
    layout_stack(state, editors);
    let row = cursor_stack_row(state, editors)?;
    let screen_row = row
        .checked_sub(state.scroll)
        .filter(|&row| row < state.viewport_rows)?;
    u32::try_from(screen_row).ok()
}

/// The signed `j` or `k` steps from the focused excerpt's cursor to the row
/// before each excerpt's display row 0, one per excerpt in stack order.
///
/// A step lands on each display row that maps to a buffer position, as the
/// changes view's `j` and `k` walk the stack. So a removed base row and an
/// excerpt header take no step, and a fold placeholder takes one. An origin is
/// negative for the focused excerpt and the excerpts above it.
///
/// `None` on an empty stack, and while the focused excerpt shows no rows.
pub fn step_origins(
    state: &DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
) -> Option<Vec<i64>> {
    let focused = state.focused_excerpt()?;
    if !focused.shows_rows() {
        return None;
    }
    let through_cursor = {
        let editor = editors.get_mut(focused.editor_id)?;
        let cursor_row = editor_view::cursor_display_row(editor);
        editor
            .display_map
            .snapshot()
            .buffer_rows_above(cursor_row + 1)
    };

    // An excerpt that waits on its diff map and the excerpt of an empty file
    // paint no row, so the walk passes over them.
    let totals: Vec<i64> = state
        .excerpts
        .iter()
        .map(|excerpt| match excerpt.shows_rows() {
            false => 0,
            true => editors.get_mut(excerpt.editor_id).map_or(0, |editor| {
                let snapshot = editor.display_map.snapshot();
                i64::from(snapshot.buffer_rows_above(snapshot.line_count()))
            }),
        })
        .collect();

    let mut origins = vec![0; totals.len()];
    origins[state.focused] = -i64::from(through_cursor);
    for index in state.focused + 1..totals.len() {
        origins[index] = origins[index - 1] + totals[index - 1];
    }
    for index in (0..state.focused).rev() {
        origins[index] = origins[index + 1] - totals[index];
    }
    Some(origins)
}

/// Focus the excerpt that stack row `row` falls in and put its cursor at the
/// start of the row, as of the last [`layout_stack`], and report whether the
/// row held one.
///
/// A header row puts the cursor on its excerpt's first row, and a row past the
/// stack on the last row.
pub fn select_row(
    state: &mut DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
    row: usize,
) -> bool {
    let Some((index, display_row)) = excerpt_at(state, editors, row) else {
        return false;
    };
    let Some(editor) = editors.get_mut(state.excerpts[index].editor_id) else {
        return false;
    };
    let Some(point) = editor
        .display_map
        .snapshot()
        .row_start_at_or_after(display_row)
    else {
        return false;
    };
    place_cursor(editor, point);
    state.focused = index;
    true
}

/// Focus the excerpt that stack row `row` falls in and put its cursor on the
/// cell at screen column `column` of the row, as a press in an editor does,
/// and report whether the row held one.
///
/// The column maps against the excerpt's text column as of its last paint, so
/// a press left of the text lands at the start of the row. A header row or a
/// Scope row puts the cursor at the start of its excerpt's first row, and a
/// row that shows no buffer line, as a base row spliced in for a removal, at
/// the start of the first row below it that does.
pub fn press_cell(
    state: &mut DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
    row: usize,
    column: u16,
) -> bool {
    let Some((index, display_row)) = excerpt_at(state, editors, row) else {
        return false;
    };
    let excerpt = &state.excerpts[index];
    let header = row < excerpt.top + header_rows(excerpt);
    let Some(editor) = editors.get_mut(state.excerpts[index].editor_id) else {
        return false;
    };

    let snapshot = editor.display_map.snapshot();
    let cell = editor
        .text_rect
        .filter(|_| !header)
        .and_then(|text| {
            let column = column.saturating_sub(text.x);
            crate::editor_state::display_cell_to_offset(&snapshot, display_row, 0, column, 0)
        })
        .map(|offset| snapshot.buffer_snapshot().rope().offset_to_point(offset));
    let Some(point) = cell.or_else(|| snapshot.row_start_at_or_after(display_row)) else {
        return false;
    };
    place_cursor(editor, point);
    state.focused = index;
    true
}

/// The buffer offset in excerpt `index` under screen column `column` of stack
/// row `row`, as of the last [`layout_stack`].
///
/// A drag that began on the excerpt moves its selection's head here. A
/// selection lives in one buffer, so the offset stays inside the excerpt. A row
/// above the excerpt's rows reads the start of its first row, and a row below
/// them reads the end of its last row.
///
/// The column maps against the excerpt's text column as of its last paint, as
/// [`press_cell`] maps it. A row that shows no buffer line, as a base row
/// spliced in for a removal, reads the start of the first row below it that
/// does.
///
/// `None` when the excerpt shows no rows.
pub fn drag_offset(
    state: &DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
    index: usize,
    row: usize,
    column: u16,
) -> Option<usize> {
    let excerpt = state.excerpts.get(index)?;
    let rows = excerpt_rows(excerpt, editors);
    if rows == 0 {
        return None;
    }
    let first = excerpt.top + header_rows(excerpt);
    let display_row = row.saturating_sub(first).min(rows - 1) as u32;

    let editor = editors.get_mut(excerpt.editor_id)?;
    // The cell lookup clips a column past the row's text to the row's end.
    let column = match row {
        row if row < first => 0,
        row if row >= first + rows => u16::MAX,
        _ => column.saturating_sub(editor.text_rect?.x),
    };

    let snapshot = editor.display_map.snapshot();
    crate::editor_state::display_cell_to_offset(&snapshot, display_row, 0, column, 0).or_else(
        || {
            let point = snapshot.row_start_at_or_after(display_row)?;
            Some(snapshot.buffer_snapshot().rope().point_to_offset(point))
        },
    )
}

/// The fold that a press on screen column `column` of stack row `row` opens
/// through a Fold Button.
///
/// The answer holds the excerpt's index, the buffer rows the fold hides, and
/// the edge the button opens the fold from.
///
/// The buttons' cells count from the stack's left edge as of the last paint,
/// as [`fold_button_cells`] lays them. A header row, a row past the stack, a
/// row that is no fold row, and a cell past the buttons answer `None`.
pub fn fold_button_at(
    state: &DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
    row: usize,
    column: u16,
) -> Option<(usize, Range<u32>, FoldEdge)> {
    let cell = column.checked_sub(state.content_rect?.x)?;
    let (index, display_row) = excerpt_at(state, editors, row)?;
    let excerpt = &state.excerpts[index];
    if excerpt.top + header_rows(excerpt) + display_row as usize != row {
        return None;
    }

    // The press reads the row as the paint does, so a spliced base row above
    // a fold row opens nothing.
    let snapshot = editors.get_mut(excerpt.editor_id)?.display_map.snapshot();
    let BlockRowKind::BufferRow { buffer_row } = snapshot.classify_row(display_row) else {
        return None;
    };
    if snapshot.is_wrap_continuation(display_row) {
        return None;
    }
    let gap = fold_gap(&snapshot, buffer_row)?;

    let rope = snapshot.buffer_snapshot().rope();
    let buttons = fold_buttons(&gap, fold_lines(rope, &gap), rope.max_point().row + 1);
    let (_, &(_, edge)) = buttons
        .glyphs()
        .iter()
        .enumerate()
        .find(|(slot, _)| fold_button_cells(*slot).contains(&cell))?;
    Some((index, gap, edge))
}

/// The focused excerpt's editor and its cursor's buffer position.
///
/// `None` on an empty stack.
pub fn focused_cursor(
    state: &DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
) -> Option<(EditorId, Point)> {
    let editor_id = state.focused_excerpt()?.editor_id;
    let editor = editors.get_mut(editor_id)?;
    Some((editor_id, cursor_point(editor)))
}

/// The excerpt that stack row `row` falls in, as an index, and the display row
/// of that excerpt the row shows, as of the last [`layout_stack`].
///
/// A header row answers its excerpt's first display row, and a row past the
/// stack answers the last row. `None` on a stack with no row to show.
fn excerpt_at(
    state: &DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
    row: usize,
) -> Option<(usize, u32)> {
    let index = state
        .excerpts
        .iter()
        .rposition(|excerpt| excerpt.top <= row)?;
    let excerpt = &state.excerpts[index];
    let rows = excerpt_rows(excerpt, editors);
    if rows == 0 {
        return None;
    }
    let display_row = row
        .saturating_sub(excerpt.top + header_rows(excerpt))
        .min(rows - 1);
    Some((index, display_row as u32))
}

/// Seat each changes view of `ws` that has a height and that no reload holds
/// yet on the text it shows, before a reload edits a buffer under it.
///
/// A stack with its cursor on screen holds the cursor, which then keeps its
/// screen row through the reload's landings. Any other stack holds the first
/// row under its pinned rows that shows buffer text. A stack that a reload
/// already holds keeps its seat, since a reload of every open buffer edits one
/// buffer after another with no paint to correct the rows between them.
pub(crate) fn seat_stacks(ws: &mut Workspace) {
    let Workspace {
        diff_changes_views,
        editors,
        ..
    } = ws;
    for (_, state) in diff_changes_views.iter_mut() {
        if state.view_hold.is_none() && state.viewport_rows > 0 {
            state.view_hold = stack_seat(state, editors);
        }
    }
}

/// The seat a reload holds `state` on, or `None` when no row of its view
/// shows buffer text.
fn stack_seat(
    state: &mut DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
) -> Option<StackHold> {
    layout_stack(state, editors);
    let view = state.scroll..state.scroll + state.viewport_rows;
    let hold = match cursor_stack_row(state, editors).filter(|row| view.contains(row)) {
        Some(row) => cursor_seat(state, editors, row - state.scroll)?,
        None => text_seat(state, editors)?,
    };
    Some(StackHold {
        rested: None,
        ..hold
    })
}

/// Where the view of `state` stands, as the hold that keeps it there over a
/// paint in another size.
///
/// A new width moves each row under a line that wraps in another way, and each
/// row under a changed line where the view changes between one column and two.
/// Fewer rows cut the last ones off the view. The held text keeps its row over
/// the first two, and stays in the view over the last.
///
/// A view that shows its cursor holds the cursor, and any other view holds its
/// first File Header or row of text. The rows of a diff can have pushed the
/// cursor's line out since the last paint, and [`DiffChangesState::diff_seat`]
/// has its row from before that. The hold that the stack has goes ahead of all
/// these, so its text comes back to a row that a lower view had no room for.
///
/// `None` before the first paint, and for a cursor that left the view since the
/// last one, because the next paint scrolls to it.
pub fn view_seat(
    state: &mut DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
) -> Option<StackHold> {
    if let Some(hold) = state.view_hold.filter(|hold| hold.rests(state)) {
        return Some(hold);
    }
    let followed = state.followed_cursor?;
    layout_stack(state, editors);

    if let Some(screen_row) = shown_cursor_row(state, editors) {
        return cursor_seat(state, editors, screen_row);
    }
    if focused_cursor(state, editors) != Some(followed) {
        return None;
    }
    state
        .diff_seat
        .filter(|seat| seat.rests(state))
        .or_else(|| top_seat(state, editors))
}

/// The hold that keeps `seat` on row `screen_row` of the view, for a seat that
/// stands there as the stack is scrolled.
fn hold_at(
    state: &DiffChangesState,
    editors: &SlotMap<EditorId, EditorState>,
    seat: StackSeat,
    screen_row: usize,
    keeps_header: bool,
) -> StackHold {
    StackHold {
        seat,
        screen_row,
        rows: state.viewport_rows,
        pads: false,
        keeps_header,
        rested: Some(StackRest::read(state, editors)),
    }
}

/// The hold on the cursor, which stands on row `screen_row` of the view.
fn cursor_seat(
    state: &DiffChangesState,
    editors: &SlotMap<EditorId, EditorState>,
    screen_row: usize,
) -> Option<StackHold> {
    let shows_header = state.focused_excerpt()?.top >= state.scroll;
    Some(hold_at(
        state,
        editors,
        StackSeat::Cursor,
        screen_row,
        shows_header,
    ))
}

/// The hold on the first row under the pinned rows that shows a File Header or
/// buffer text, as of the last [`layout_stack`].
///
/// Replaced lines can stand between a File Header and the first text under it,
/// and their count goes with the width. A hold on the text moves the header.
fn top_seat(
    state: &DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
) -> Option<StackHold> {
    let text = text_seat(state, editors);
    let rows_over = text.map_or(state.viewport_rows, |hold| hold.screen_row);
    let header = state.excerpts.iter().find_map(|excerpt| {
        let screen_row = excerpt.top.checked_sub(state.scroll)?;
        (screen_row < rows_over).then_some((StackSeat::Header(excerpt.editor_id), screen_row))
    });
    match header {
        Some((seat, screen_row)) => Some(hold_at(state, editors, seat, screen_row, false)),
        None => text,
    }
}

/// The hold on the first row under the pinned rows that shows buffer text, as
/// of the last [`layout_stack`].
///
/// A header row and a Scope row show no buffer text, so the walk passes them.
fn text_seat(
    state: &DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
) -> Option<StackHold> {
    let start = state.scroll + pinned_header(state, editors, state.scroll).rows();
    (start..state.scroll + state.viewport_rows).find_map(|row| {
        let excerpt = state
            .excerpts
            .iter()
            .rev()
            .find(|excerpt| excerpt.top <= row)?;
        let display_row = row.checked_sub(excerpt.top + header_rows(excerpt))?;
        if display_row >= excerpt_rows(excerpt, editors) {
            return None;
        }
        let editor = editors.get_mut(excerpt.editor_id)?;
        let snapshot = editor.display_map.snapshot();
        let point = snapshot.display_to_buffer(DisplayPoint::new(display_row as u32, 0))?;
        let buffer_snapshot = snapshot.buffer_snapshot();
        let offset = buffer_snapshot.rope().point_to_offset(point);
        let anchor = buffer_snapshot.anchor_at(offset, Bias::Right);
        Some(hold_at(
            state,
            editors,
            StackSeat::Text(excerpt.editor_id, anchor),
            row - state.scroll,
            excerpt.top >= state.scroll,
        ))
    })
}

/// The row of the view that shows the cursor, as of the last [`layout_stack`].
///
/// `None` for a cursor outside the view, and for one under the pinned rows.
fn shown_cursor_row(
    state: &DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
) -> Option<usize> {
    let screen_row = cursor_stack_row(state, editors)?.checked_sub(state.scroll)?;
    let pinned = pinned_header(state, editors, state.scroll).rows();
    (pinned..state.viewport_rows)
        .contains(&screen_row)
        .then_some(screen_row)
}

/// Note where the view shows the cursor's line, once a paint has placed the
/// stack's rows.
///
/// See also:
/// - [`keep_cursor_line`], which the next paint reads the note for.
pub fn seat_cursor(state: &mut DiffChangesState, editors: &mut SlotMap<EditorId, EditorState>) {
    state.diff_seat = shown_cursor_row(state, editors)
        .map(|screen_row| hold_at(state, editors, StackSeat::Cursor, screen_row, true));
}

/// Bring the cursor's line back into a view that the rows of a diff pushed it
/// out of, on the row that the last paint showed it on, as of the last
/// [`layout_stack`].
///
/// The scroll stays while a diff brings rows above the line or takes them away,
/// as it does in an editor's diff view per [`editor_view::keep_cursor_line`]. A
/// cursor or a scroll that moved since the last paint places the view itself.
///
/// The line then holds its row until the reader next acts.
///
/// See also:
/// - [`view_seat`] for the rows that a new size of the view moves.
pub fn keep_cursor_line(
    state: &mut DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
    scrolloff: u32,
) {
    let Some(seat) = state.diff_seat.take() else {
        return;
    };
    if state.view_hold.is_some()
        || focused_cursor(state, editors) != state.followed_cursor
        || shown_cursor_row(state, editors).is_some()
    {
        return;
    }

    state.view_hold = Some(seat);
    apply_stack_hold(state, editors, scrolloff);
}

/// Scroll `state` so the text its hold keeps sits on its screen row, as of the
/// last [`layout_stack`].
///
/// A pending landing drops the hold, since it is a deliberate move. So do a
/// scroll that another writer moved since the last paint and a seat whose text
/// left the stack. A hold that pads sizes the stack's lead and tail rows so
/// its seat sits on its screen row exactly, and any other hold stops at the
/// stack's first and last pages. A hold on the cursor keeps it clear of the
/// pinned rows, per [`DiffChangesState::uncover_row`]. A hold that keeps the
/// header scrolls up to it from the first line of a file, or puts that line in
/// the middle of a view that is too short for both. A view that got lower keeps
/// `scrolloff` rows under the text. A move marks the stack's pool for a swap.
/// The cursor counts as followed, so the paint scrolls to it no further.
pub fn apply_stack_hold(
    state: &mut DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
    scrolloff: u32,
) {
    if state.pending_landing.is_some() {
        state.view_hold = None;
        return;
    }
    let Some(mut hold) = state.view_hold.take() else {
        return;
    };
    if !hold.rests(state) {
        return;
    }
    let Some(row) = hold_stack_row(state, editors, &hold) else {
        return;
    };

    let viewport = state.viewport_rows.max(1);
    let lowest = hold.lowest_row(viewport, scrolloff as usize);
    let screen_row = hold.screen_row.min(lowest);
    let row = match hold.pads {
        true => pad_to(state, editors, row, screen_row),
        false => {
            state.scroll = row
                .saturating_sub(screen_row)
                .min(state.rows.saturating_sub(state.viewport_rows));
            row
        },
    };
    if matches!(hold.seat, StackSeat::Cursor) {
        state.uncover_row(editors, row);
    }
    if hold.keeps_header
        && let Some(header) = header_over(state, editors, row)
    {
        let first_shown = match row - header <= lowest {
            true => header,
            false => row - lowest.min(viewport / 2),
        };
        if first_shown < state.scroll {
            state.scroll = first_shown;
            hold.screen_row = row - first_shown;
            // A lower view keeps its margin in each paint, not in the first alone.
            hold.rows = hold.rows.max(viewport);
        }
    }
    state.pool_swap |= hold.rested.is_none() || !hold.rests(state);
    state.followed_cursor = focused_cursor(state, editors);
    hold.rested = Some(StackRest::read(state, editors));
    state.view_hold = Some(hold);
}

/// Where the view of `state` stands, for [`return_view`] to put it back, or
/// `None` where [`view_seat`] has none.
///
/// The blank rows at the ends of the stack go once the view leaves them, so the
/// place of a view that shows any pads the stack again.
pub fn view_place(
    state: &mut DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
) -> Option<StackHold> {
    let pads = state.lead_rows + state.tail_rows > 0;
    view_seat(state, editors).map(|seat| StackHold { pads, ..seat })
}

/// Put changes view `id` back to `place`, which [`view_place`] read, and hold it
/// there until the reader next acts.
///
/// The rows that [`reveal_cursor`] opened around another cursor fold again
/// first, because the scroll of `place` counts the rows that show without them.
///
/// The stack goes back as a glide. The next paint swaps a stack whose rows moved
/// since then back to its text.
pub fn return_view(ws: &mut Workspace, id: DiffChangesId, place: StackHold) {
    reveal_cursor_in(ws, id);

    let Some(state) = ws.diff_changes_views.get_mut(id) else {
        return;
    };
    if let Some(rest) = place.rested {
        state.scroll = rest.scroll;
    }
    // The paint turns a held row into a hold on the cursor, which would take the
    // place of this one.
    state.held_screen_row = None;
    state.view_hold = Some(place);
}

/// Release the hold of `state` ahead of an input, since the view follows the
/// reader again, and answer it while an excerpt rewraps on the pool.
///
/// Rows can have moved since the last paint, so the stack goes back to the held
/// text first, and the input acts on the rows that a paint shows. A prompt that
/// is left puts back another cursor than the last paint showed, so [`seat_cursor`]
/// notes the row of the cursor's line again.
///
/// Every row under an excerpt that rewraps is still to move, so the answer has
/// to go to [`settle_hold`] after the input.
pub(crate) fn release_hold(
    state: &mut DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
    scrolloff: u32,
) -> Option<StackHold> {
    state.view_hold?;
    layout_stack(state, editors);
    apply_stack_hold(state, editors, scrolloff);
    seat_cursor(state, editors);

    let rewraps = state
        .excerpts
        .iter()
        .filter_map(|excerpt| editors.get(excerpt.editor_id))
        .any(|editor| editor.display_map.rewrap_pending());
    state.view_hold.take().filter(|_| rewraps)
}

/// Hold the place that an input gave the view of `state`, after
/// [`release_hold`] answered `released` ahead of it.
///
/// A view whose scroll and cursor the input left alone keeps its hold, because
/// the rows ahead of a rewrap can be too few to show the text on its row.
///
/// Once a rewrap has landed, the view goes back to the text of the hold,
/// because the scroll that the input left counts rows that are gone.
///
/// A hold that the input itself took goes ahead of both.
pub(crate) fn settle_hold(
    state: &mut DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
    released: StackHold,
    scrolloff: u32,
) {
    if state.view_hold.is_some() {
        return;
    }

    // Laid out first, because reading the rows can land a rewrap.
    layout_stack(state, editors);
    let landed = StackRest::read(state, editors).landed_rewraps;
    if released.rested.map(|rest| rest.landed_rewraps) != Some(landed) {
        state.view_hold = Some(StackHold {
            rested: None,
            ..released
        });
        apply_stack_hold(state, editors, scrolloff);
        return;
    }

    let still = released.rests(state) && focused_cursor(state, editors) == state.followed_cursor;
    state.view_hold = match still {
        true => Some(released),
        false => view_seat(state, editors),
    };
}

/// Size the stack's lead and tail rows so stack row `row` sits on view row
/// `screen_row`, scroll there, and answer the row's place in the new layout.
///
/// The lead gives a row near the stack's top the rows above it that the
/// screen row needs, and the tail fills the view under the stack's last row.
fn pad_to(
    state: &mut DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
    row: usize,
    screen_row: usize,
) -> usize {
    let content = state.content_rows().len();
    let content_row = row.saturating_sub(state.lead_rows);
    let lead = screen_row.saturating_sub(content_row);
    let scroll = content_row + lead - screen_row;
    let tail = (scroll + state.viewport_rows).saturating_sub(lead + content);
    if (lead, tail) != (state.lead_rows, state.tail_rows) {
        state.lead_rows = lead;
        state.tail_rows = tail;
        layout_stack(state, editors);
    }
    state.scroll = scroll;
    content_row + lead
}

/// Drop the pad rows a hold added, once the view shows none of them.
///
/// The pads stay while a hold keeps a row, since each paint sizes them again.
/// A lead the view scrolled past leaves with the scroll moved up by as many
/// rows, so the text holds still on screen, and the stack's pool takes the
/// moved target with no glide. A tail shrinks to the rows of it the view
/// still shows.
pub fn trim_pads(state: &mut DiffChangesState, editors: &mut SlotMap<EditorId, EditorState>) {
    if state.view_hold.is_some() {
        return;
    }
    let pads = (state.lead_rows, state.tail_rows);
    // Bounded before the lead goes, since the lead's rows still stand in
    // `rows` and in the scroll until the next layout.
    let content_end = state.content_rows().end;
    state.tail_rows = state
        .tail_rows
        .min((state.scroll + state.viewport_rows).saturating_sub(content_end));
    if state.lead_rows > 0 && state.scroll >= state.lead_rows {
        state.scroll -= state.lead_rows;
        state.lead_rows = 0;
        state.pool_swap = true;
    }
    if (state.lead_rows, state.tail_rows) != pads {
        layout_stack(state, editors);
    }
}

/// The stack row of the text `hold` keeps, as of the last [`layout_stack`].
///
/// `None` when the seat's excerpt left the stack, and for a seat on text while
/// that excerpt shows no rows.
fn hold_stack_row(
    state: &DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
    hold: &StackHold,
) -> Option<usize> {
    let (editor_id, anchor) = match hold.seat {
        StackSeat::Cursor => return cursor_stack_row(state, editors),
        StackSeat::Header(editor_id) => (editor_id, None),
        StackSeat::Text(editor_id, anchor) => (editor_id, Some(anchor)),
    };
    let excerpt = state
        .excerpts
        .iter()
        .find(|excerpt| excerpt.editor_id == editor_id)?;
    let Some(anchor) = anchor else {
        return Some(excerpt.top);
    };
    if !excerpt.shows_rows() {
        return None;
    }
    let editor = editors.get_mut(editor_id)?;
    let snapshot = editor.display_map.snapshot();
    let buffer_snapshot = snapshot.buffer_snapshot();
    let point = buffer_snapshot
        .rope()
        .offset_to_point(buffer_snapshot.resolve_anchor(&anchor));
    let display_row = snapshot.buffer_to_display(point).row as usize;
    Some(excerpt.top + header_rows(excerpt) + display_row)
}

/// The stack row of the header over stack row `row`, or `None` when `row` is
/// not the first row of text of its file.
fn header_over(
    state: &DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
    row: usize,
) -> Option<usize> {
    let (index, display_row) = excerpt_at(state, editors, row)?;
    let excerpt = &state.excerpts[index];
    let snapshot = editors.get_mut(excerpt.editor_id)?.display_map.snapshot();
    (snapshot.buffer_rows_above(display_row) == 0).then_some(excerpt.top)
}

/// Scroll the focused changes view so its cursor sits inside the scrolloff
/// band, as an editor follows its cursor, and report whether the scroll moved.
///
/// The band is `scrolloff` rows at each edge, capped to half the rows that the
/// pinned rows leave. The top band starts under the pinned rows, and the
/// scroll stops at the stack's last page.
///
/// A cursor that comes to the stack's first line brings all the rows above it
/// that fit over the bottom band, since no cursor goes to those rows.
///
/// See also:
/// - [`follow_to_top`], which a motion to the first line of a file takes.
pub fn follow_cursor(stoat: &mut Stoat, scrolloff: u32) -> bool {
    follow(stoat, scrolloff, false)
}

/// Scroll the focused changes view up to the header of its cursor's file after
/// a motion to that file's first line, and report whether the scroll moved.
///
/// The scroll stops where the cursor is clear of the bottom band. This is
/// [`editor_view::follow_to_top`] for a file in the stack.
pub fn follow_to_top(stoat: &mut Stoat, scrolloff: u32) -> bool {
    follow(stoat, scrolloff, true)
}

/// Run [`follow_cursor`], or [`follow_to_top`] with `to_top` set.
fn follow(stoat: &mut Stoat, scrolloff: u32, to_top: bool) -> bool {
    let ws = stoat.active_workspace_mut();
    let Some(id) = ws.focused_diff_changes_id() else {
        return false;
    };
    let Workspace {
        diff_changes_views,
        editors,
        ..
    } = ws;
    let Some(state) = diff_changes_views.get_mut(id) else {
        return false;
    };
    let total = layout_stack(state, editors);
    let Some(row) = cursor_stack_row(state, editors) else {
        return false;
    };

    let viewport = state.viewport_rows.max(1);
    let scrolloff = scrolloff as usize;
    let band = pinned_header(state, editors, state.scroll).rows();
    let usable = viewport.saturating_sub(band).max(1);
    let top = scrolloff.min(usable.saturating_sub(1) / 2);
    let bottom = scrolloff.min(usable / 2);

    let before = state.scroll;
    let above = row < before + band + top;
    // The first of the rows to show over a cursor on the first line of a file.
    let first_shown = header_over(state, editors, row).and_then(|header| {
        let leads_stack = !state.excerpts[..state.focused]
            .iter()
            .any(Excerpt::shows_rows);
        match leads_stack {
            true => (above || to_top).then_some(state.content_rows().start),
            false => to_top.then_some(header),
        }
    });
    let lowest = (row + bottom + 1).saturating_sub(viewport);
    if lowest > before {
        state.scroll = lowest.min(total.saturating_sub(viewport));
    } else if let Some(first_shown) = first_shown {
        state.scroll = lowest.max(first_shown).min(before);
    } else if above {
        state.scroll = clear_scroll(state, editors, row, top);
    }
    state.scroll != before
}

/// Open the rows around the focused changes view's cursor where a fold hides
/// it, fold them again once the cursor leaves them, and report whether a fold
/// changed.
///
/// A fold change moves the rows above the cursor, so the next paint holds the
/// cursor's line on the screen row it held before the change.
///
/// See also:
/// - [`follow_cursor`], which the key epilogue runs after this.
pub fn reveal_cursor(stoat: &mut Stoat) -> bool {
    let ws = stoat.active_workspace_mut();
    ws.focused_diff_changes_id()
        .is_some_and(|id| reveal_cursor_in(ws, id))
}

/// [`reveal_cursor`] over changes view `id`, whether or not it has the focus.
fn reveal_cursor_in(ws: &mut Workspace, id: DiffChangesId) -> bool {
    let cache = ws.diff_tree_cache();
    let Workspace {
        diff_changes_views,
        editors,
        buffers,
        ..
    } = ws;
    let Some(state) = diff_changes_views.get_mut(id) else {
        return false;
    };
    layout_stack(state, editors);
    let Some((editor_id, buffer_id, revealed)) = state
        .focused_excerpt()
        .filter(|excerpt| excerpt.shows_rows())
        .map(|excerpt| {
            (
                excerpt.editor_id,
                excerpt.buffer_id,
                excerpt.revealed.clone(),
            )
        })
    else {
        return false;
    };
    let screen_row = cursor_stack_row(state, editors)
        .and_then(|row| row.checked_sub(state.scroll))
        .filter(|&row| row < state.viewport_rows)
        .and_then(|row| u16::try_from(row).ok());

    let Some(editor) = editors.get_mut(editor_id) else {
        return false;
    };
    let insert = editor.mode == "insert";
    let row = reveal_row(editor, insert, &revealed);
    let parse = ScopeParse::of(buffers, buffer_id, &cache);
    let Some((_, _, changed)) = fold_excerpt(
        editor,
        row,
        &revealed,
        &mut state.excerpts[state.focused].scope_row,
        parse.as_ref(),
        false,
    ) else {
        return false;
    };
    state.excerpts[state.focused].cursor_held = row.is_some();
    if changed && screen_row.is_some() {
        state.held_screen_row = screen_row;
    }
    changed
}

/// The row that `editor`'s cursor holds open, or `None` when the folds the
/// diff cuts leave the cursor in sight.
///
/// A fold hides its rows past its first position, and that first position
/// shows as the fold row. So a cursor past a fold's start holds its row open,
/// and so does a cursor on the start while `insert` is set, because an insert
/// there types into the hidden line. A fold of the empty row after a final
/// newline hides no line, so it holds nothing open.
///
/// The test reads the folds the diff's own runs and the `revealed` spans cut,
/// not the folds the display holds. A row this holds open shows no fold, so a
/// test of the display's folds releases the row on the next key and hides the
/// cursor again.
fn reveal_row(
    editor: &mut EditorState,
    insert: bool,
    revealed: &[(Anchor, Anchor)],
) -> Option<u32> {
    let cursor = cursor_point(editor);
    let snapshot = editor.display_map.snapshot();
    let map = snapshot.diff_map()?;
    let buffer = snapshot.buffer_snapshot();
    let rope = buffer.rope();
    let line_count = rope.max_point().row + 1;
    let fold = gaps(&shown_runs(map, buffer, None, revealed), line_count)
        .into_iter()
        .map(|gap| gap_fold(rope, gap))
        .filter(|(_, placeholder)| !placeholder.text.is_empty())
        .map(|(range, _)| range)
        .find(|fold| fold.start <= cursor && cursor < fold.end)?;
    (cursor > fold.start || insert).then_some(cursor.row)
}

/// Open unchanged lines of a fold of the focused changes view's focused
/// excerpt, as `dir` says.
///
/// A fold row under the cursor is the fold every `dir` opens. On any other row
/// `Up` opens the nearest fold above the cursor and `Down` the nearest below
/// it, [`EXPAND_STEP`] lines at a time, and `All` opens the nearest fold each
/// way whole. An expand stays inside the cursor's file, and the opened lines
/// stay open through every refold until [`collapse_at_cursor`] folds them.
///
/// Fails with the status row's text when no fold lies that way.
pub fn expand_from_cursor(stoat: &mut Stoat, dir: ExpandDir) -> Result<(), &'static str> {
    let ws = stoat.active_workspace_mut();
    let Some(id) = ws.focused_diff_changes_id() else {
        return Err("no fold to open");
    };
    let cache = ws.diff_tree_cache();
    let Workspace {
        diff_changes_views,
        editors,
        buffers,
        ..
    } = ws;
    let Some(state) = diff_changes_views.get_mut(id) else {
        return Err("no fold to open");
    };
    let Some(editor) = state
        .focused_excerpt()
        .filter(|excerpt| excerpt.shows_rows())
        .and_then(|excerpt| editors.get_mut(excerpt.editor_id))
    else {
        return Err("no fold to open");
    };

    let cursor = cursor_point(editor).row;
    let targets: Vec<(Range<u32>, FoldEdge)> = {
        let snapshot = editor.display_map.snapshot();
        let rope = snapshot.buffer_snapshot().rope();
        let line_count = rope.max_point().row + 1;
        let folds = fold_gaps(&snapshot);
        let edge = |gap: &Range<u32>| fold_edge(gap, fold_lines(rope, gap), line_count, dir);
        let above = folds.iter().rev().find(|gap| gap.end <= cursor);
        let below = folds.iter().find(|gap| gap.start > cursor);
        match (folds.iter().find(|gap| gap.start == cursor), dir) {
            (Some(gap), _) => vec![(gap.clone(), edge(gap))],
            (None, ExpandDir::Up) => {
                let gap = above.ok_or("no fold above")?;
                vec![(gap.clone(), edge(gap))]
            },
            (None, ExpandDir::Down) => {
                let gap = below.ok_or("no fold below")?;
                vec![(gap.clone(), edge(gap))]
            },
            (None, ExpandDir::All) => above
                .into_iter()
                .chain(below)
                .map(|gap| (gap.clone(), FoldEdge::Whole))
                .collect(),
        }
    };
    if targets.is_empty() {
        return Err("no fold to open");
    }

    let index = state.focused;
    let parse = ScopeParse::of(buffers, state.excerpts[index].buffer_id, &cache);
    for (gap, edge) in targets {
        let below = gap.start >= cursor;
        if let Some(rows) = expand(state, editors, parse.as_ref(), index, gap, edge) {
            let far = match below {
                true => rows.end - 1,
                false => rows.start,
            };
            show_opened(state, editors, index, far);
        }
    }
    Ok(())
}

/// Scroll the rows that an expand opened in excerpt `index` of `state` into
/// view, `far` being the buffer row at their far edge from the cursor.
///
/// The scroll first shows the far edge of the opened rows, the first row of a
/// fold above the cursor or the last row of a fold below it. Then it shows the
/// cursor, so a short view keeps the cursor in sight.
fn show_opened(
    state: &mut DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
    index: usize,
    far: u32,
) {
    let Some(editor) = state
        .excerpts
        .get(index)
        .and_then(|excerpt| editors.get_mut(excerpt.editor_id))
    else {
        return;
    };
    let far_row = editor
        .display_map
        .snapshot()
        .buffer_to_display(Point::new(far, 0))
        .row as usize;
    layout_stack(state, editors);
    let first = state.excerpts[index].top + header_rows(&state.excerpts[index]);
    state.ensure_row_visible(editors, first + far_row, state.viewport_rows);
    if let Some(row) = cursor_stack_row(state, editors) {
        state.ensure_row_visible(editors, row, state.viewport_rows);
    }
}

/// Fold again the rows that expands opened around the focused changes view's
/// cursor, and report whether a span went.
///
/// On a shown row it drops every opened span that meets the run of shown rows
/// that holds the cursor. On a fold row it drops the spans that end where the
/// fold starts or start where the fold ends. A cursor that the new folds hide
/// moves to the fold row that hides it.
pub fn collapse_at_cursor(stoat: &mut Stoat) -> bool {
    let ws = stoat.active_workspace_mut();
    let Some(id) = ws.focused_diff_changes_id() else {
        return false;
    };
    let cache = ws.diff_tree_cache();
    let Workspace {
        diff_changes_views,
        editors,
        buffers,
        ..
    } = ws;
    let Some(state) = diff_changes_views.get_mut(id) else {
        return false;
    };
    let Some(excerpt) = state
        .excerpts
        .get_mut(state.focused)
        .filter(|excerpt| excerpt.shows_rows())
    else {
        return false;
    };
    let Some(editor) = editors.get_mut(excerpt.editor_id) else {
        return false;
    };

    let cursor = cursor_point(editor).row;
    let dropped: Vec<bool> = {
        let snapshot = editor.display_map.snapshot();
        let Some(map) = snapshot.diff_map() else {
            return false;
        };
        let buffer = snapshot.buffer_snapshot();
        let spans = revealed_rows(buffer, &excerpt.revealed);
        match fold_gaps(&snapshot)
            .into_iter()
            .find(|gap| gap.start == cursor)
        {
            Some(gap) => spans
                .iter()
                .map(|rows| rows.end == gap.start || rows.start == gap.end)
                .collect(),
            None => {
                let shown = shown_runs(map, buffer, None, &excerpt.revealed);
                let run = shown.into_iter().find(|run| run.contains(&cursor));
                spans
                    .iter()
                    .map(|rows| {
                        run.as_ref()
                            .is_some_and(|run| rows.start < run.end && run.start < rows.end)
                    })
                    .collect()
            },
        }
    };
    if !dropped.contains(&true) {
        return false;
    }

    let mut dropped = dropped.into_iter();
    excerpt
        .revealed
        .retain(|_| !dropped.next().unwrap_or(false));
    let parse = ScopeParse::of(buffers, excerpt.buffer_id, &cache);
    fold_excerpt(
        editor,
        None,
        &excerpt.revealed,
        &mut excerpt.scope_row,
        parse.as_ref(),
        false,
    );
    let hidden_by = fold_gap(&editor.display_map.snapshot(), cursor);
    if let Some(gap) = hidden_by {
        place_cursor(editor, Point::new(gap.start, 0));
    }
    true
}

/// Center the focused changes view on a change walk's landed `span`, as an
/// editor centers a jump, and report whether the scroll moved.
///
/// `span` is the landed chunk's display rows in the focused excerpt, with an
/// exclusive end. The stack takes the band and the bias of
/// [`editor_view::centered_scroll`], so the key epilogue's [`follow_cursor`] and the
/// paint's follow find the landing inside the band and leave it. A span taller
/// than the view centers the cursor's row alone, as
/// [`editor_view::center_jump_on_span`] does.
///
/// In a pane with no layout the stack has no height to center in, and a focused
/// excerpt that shows no rows has none to center. Either answers `false`, and
/// the paint shows the row.
pub fn center_jump(stoat: &mut Stoat, span: Range<u32>, down: bool, center_off: u32) -> bool {
    let ws = stoat.active_workspace_mut();
    let Some(id) = ws.focused_diff_changes_id() else {
        return false;
    };
    let Workspace {
        diff_changes_views,
        editors,
        ..
    } = ws;
    let Some(state) = diff_changes_views.get_mut(id) else {
        return false;
    };
    let total = layout_stack(state, editors);
    let viewport = state.viewport_rows;
    let top = match state.focused_excerpt() {
        Some(excerpt) if viewport > 0 && excerpt.shows_rows() => excerpt.top + header_rows(excerpt),
        _ => return false,
    };
    let rows = if span.len() > viewport {
        let Some(row) = cursor_stack_row(state, editors) else {
            return false;
        };
        row..row + 1
    } else {
        top + span.start as usize..top + span.end as usize
    };

    let Some(scroll) = editor_view::centered_scroll(
        rows.start as u32..rows.end as u32,
        viewport as u32,
        state.scroll as u32,
        total.saturating_sub(viewport) as u32,
        down,
        center_off,
    ) else {
        return false;
    };
    let before = state.scroll;
    state.scroll = scroll as usize;
    state.scroll != before
}

/// Remove `excerpts`' editors, and close each buffer the stack opened when
/// nothing else needs it.
pub fn release_excerpts(stoat: &mut Stoat, excerpts: Vec<Excerpt>) {
    for excerpt in excerpts {
        drop_excerpt(stoat, excerpt);
    }
}

/// Remove `excerpts`' editors from `ws`, and queue each buffer the stack
/// opened for [`pump_diff_changes_stack`] to close.
///
/// For a caller that holds the workspace alone, since a buffer's close reaches
/// the language servers.
pub(crate) fn dispose_excerpts(ws: &mut Workspace, excerpts: Vec<Excerpt>) {
    for excerpt in excerpts {
        ws.editors.remove(excerpt.editor_id);
        if excerpt.owns_buffer {
            ws.diff_changes_released.push(excerpt.buffer_id);
        }
    }
}

/// Put `editor`'s one cursor on `point`, held inside the buffer.
pub fn place_cursor(editor: &mut EditorState, point: Point) {
    let snapshot = editor.display_map.snapshot();
    let buffer = snapshot.buffer_snapshot();
    let rope = buffer.rope();
    let row = point.row.min(rope.max_point().row);
    let column = point.column.min(rope.line_len(row));
    let offset = rope.point_to_offset(Point::new(row, column));
    editor.selections.set_block_cursor(offset, buffer);
}

/// The buffer position of `editor`'s cursor.
pub fn cursor_point(editor: &mut EditorState) -> Point {
    let snapshot = editor.display_map.snapshot();
    let buffer = snapshot.buffer_snapshot();
    let selection = editor.selections.newest_anchor();
    let offset = stoat_text::cursor_offset(
        buffer.rope(),
        buffer.resolve_anchor(&selection.tail()),
        buffer.resolve_anchor(&selection.head()),
    );
    buffer.rope().offset_to_point(offset)
}

/// The buffer row each hunk of `editor`'s diff map starts on, in buffer order.
pub fn hunk_starts(editor: &mut EditorState) -> Vec<u32> {
    let snapshot = editor.display_map.snapshot();
    snapshot.diff_map().map_or_else(Vec::new, |map| {
        map.hunks().map(|hunk| hunk.buffer_start_line).collect()
    })
}

/// The rows `editor`'s folds leave showing, from its buffer's diff map and the
/// spans its excerpt's `revealed` opens.
pub fn kept_rows(editor: &mut EditorState, revealed: &[(Anchor, Anchor)]) -> Vec<Range<u32>> {
    let snapshot = editor.display_map.snapshot();
    snapshot.diff_map().map_or_else(Vec::new, |map| {
        shown_runs(map, snapshot.buffer_snapshot(), None, revealed)
    })
}

/// The row a landing on `row` takes in an excerpt that shows `kept`.
///
/// A row the excerpt shows stays. A row a fold hides moves to the first row of
/// the next shown run below it, and below the last run to the first row of
/// the first run.
pub(crate) fn landing_row(kept: &[Range<u32>], row: u32) -> u32 {
    if kept.iter().any(|run| run.contains(&row)) {
        return row;
    }
    kept.iter()
        .find(|run| run.start > row)
        .or(kept.first())
        .map_or(row, |run| run.start)
}

/// List the changed files anew for every changes view whose list is stale, and
/// report whether any was.
///
/// A list is stale when the workspace stamp moved since it, when the focus
/// moved to another excerpt since it, or when the insert mode that kept the
/// focused excerpt ended. The last two drop an excerpt that only insert mode
/// kept.
fn relist(stoat: &mut Stoat) -> bool {
    let stale: Vec<DiffChangesId> = {
        let ws = stoat.active_workspace();
        let stamp = StackStamp::read(ws);
        ws.diff_changes_views
            .iter()
            .filter(|(_, state)| {
                let focus = state.focused_excerpt().map(|excerpt| &excerpt.rel_path);
                let insert_ended = state.insert_kept
                    && !state
                        .focused_excerpt()
                        .and_then(|excerpt| ws.editors.get(excerpt.editor_id))
                        .is_some_and(|editor| editor.mode == "insert");
                state.synced != Some(stamp) || focus != state.listed_focus.as_ref() || insert_ended
            })
            .map(|(id, _)| id)
            .collect()
    };
    if stale.is_empty() {
        return false;
    }

    let listed = listed_files(stoat);
    for &id in &stale {
        sync_excerpts(stoat, id, &listed);
    }

    // Read after the sync, since an excerpt that opens a buffer moves the
    // stamp.
    let ws = stoat.active_workspace_mut();
    let stamp = StackStamp::read(ws);
    for id in stale {
        if let Some(state) = ws.diff_changes_views.get_mut(id) {
            state.synced = Some(stamp);
        }
    }
    true
}

/// The files a diff over the working tree shows, keyed by their path relative
/// to the working directory, so the keys run in path order.
///
/// The repository's tally names the files changed against the base: the files
/// with an unstaged hunk under the index base, and the files that differ from
/// HEAD under any other base. Under a revision base the files changed since
/// the revision take the tally's place.
///
/// An untracked file that holds content joins, since the tally counts it as
/// one unstaged hunk. Under a revision base it joins too, since the files
/// changed since the revision include it. Its excerpt shows the whole file as
/// one added hunk, which the staging keys add to the index.
///
/// A file that moved with no edit, an empty untracked file, and an empty file
/// new in the index hold no hunk. Each joins because the tally names it among
/// its changes, so a move never leaves the list and an empty file shows. Under
/// the index base such a file joins only while the working tree changes it
/// over the index, so a staged move stays off.
///
/// An open buffer under the working directory whose diff map holds a hunk
/// joins the list, so an unsaved edit shows. A buffer with no unsaved edit
/// joins only while its map is current for its content and the git state. A
/// file that a commit cleaned then leaves the list when the tally lands. Under
/// the index base only an unstaged hunk counts, as the tally counts. The file
/// joins by its [`listing_path`].
///
/// The stack shows the buffer's text, so an open buffer with an unsaved edit
/// that leaves its current diff map with no counted hunk takes its file off the
/// list, though the disk still differs. A file that the tally names for a move
/// or as new stays, since its place on the list needs no hunk.
///
/// Outside a repository the list is empty. The working directory is the
/// workspace's resolved [`Workspace::repo_root`], so a list opens no
/// repository.
pub fn listed_files(stoat: &Stoat) -> BTreeMap<String, PathBuf> {
    let ws = stoat.active_workspace();
    let Some(workdir) = ws.repo_root.clone() else {
        return BTreeMap::new();
    };
    let index_base = ws.diff_base().is_none();
    let reverted = |path: &PathBuf| {
        let Some(id) = ws.buffers.id_for_path(path) else {
            return false;
        };
        let current = ws.diff_map_current(id) || ws.hunks_installed(id);
        current
            && ws.buffers.get(id).is_some_and(|buffer| {
                let buffer = buffer.read().expect("buffer poisoned");
                buffer.dirty
                    && buffer
                        .diff_map
                        .as_ref()
                        .is_some_and(|map| !map.hunks().any(|hunk| !index_base || !hunk.staged()))
            })
    };
    let listed: Vec<PathBuf> = match ws.diff_base() {
        Some(DiffBase::Rev { sha: Some(_), .. }) => ws
            .rev_changed_files()
            .map(<[PathBuf]>::to_vec)
            .unwrap_or_default()
            .into_iter()
            .filter(|path| !reverted(path))
            .collect(),
        _ => {
            let totals = match index_base {
                true => ws.repo_unstaged_hunk_totals(),
                false => ws.repo_hunk_totals(),
            };
            let hunked = totals
                .unwrap_or_default()
                .iter()
                .filter(|(_, count)| *count > 0)
                .map(|(path, _)| workdir.join(path))
                .filter(|path| !reverted(path));
            let tallies = ws.repo_tallies();
            let unhunked = tallies
                .iter()
                .flat_map(|tallies| &tallies.changes)
                .filter(|change| {
                    matches!(
                        change.kind,
                        FileKind::Moved { .. } | FileKind::Untracked | FileKind::New
                    ) && (!index_base || change.unstaged)
                })
                .map(|change| workdir.join(&change.path));
            hunked.chain(unhunked).collect()
        },
    };
    let open = ws.buffers.open_paths().into_iter().filter_map(|path| {
        let id = ws.buffers.id_for_path(&path)?;
        let file = listing_path(ws, id)?;
        if !file.starts_with(&workdir) {
            return None;
        }
        // The open and the watcher drain keep a clean buffer at the disk's
        // text while a changes view shows, and the tally reads the disk. Its
        // map adds a file only while the map is current. An unsaved edit shows
        // in the map alone.
        let current = ws.diff_map_current(id) || ws.hunks_installed(id);
        let buffer = ws.buffers.get(id)?;
        let buffer = buffer.read().expect("buffer poisoned");
        let hunked = (buffer.dirty || current)
            && buffer
                .diff_map
                .as_ref()
                .is_some_and(|map| map.hunks().any(|hunk| !index_base || !hunk.staged()));
        hunked.then(|| file.to_path_buf())
    });

    listed
        .into_iter()
        .chain(open)
        .filter_map(|path| {
            let rel_path = path.strip_prefix(&workdir).ok()?.display().to_string();
            Some((rel_path, path))
        })
        .collect()
}

/// The path by which a changes view lists the file that buffer `id` shows.
///
/// The repository's tally lists a file by its own path, so a file opened
/// through a link lists by that path too. An unsaved edit is in its buffer
/// alone. The file then lists by the buffer's path, whose excerpt shows that
/// buffer.
///
/// `None` for a buffer of no file, and for one whose link leads nowhere.
pub fn listing_path(ws: &Workspace, id: BufferId) -> Option<&Path> {
    let path = ws.buffers.path_for(id)?;
    let buffer = ws.buffers.get(id)?;
    let edited = buffer.read().expect("buffer poisoned").dirty;
    match edited {
        true => Some(path),
        false => ws.diff.linked_files.file_behind(path),
    }
}

/// Bring the excerpts of changes view `id` in step with `listed`.
///
/// An excerpt whose file left the list goes, as [`drop_excerpt`] drops it,
/// unless it holds the focus and its editor is in insert mode. A listed file
/// with no excerpt gets one. The excerpts sort by path, and the focus stays on
/// its file. A focus whose excerpt went moves as [`focus_after_drop`] moves it.
///
/// A focused excerpt that the reader's own edit took off the list waits in
/// [`DiffChangesState::dropped`] as the target of the history keys, and comes
/// back with the focus on it once its file is listed again.
///
/// [`DiffChangesState::listed_focus`] records the focused file, and
/// [`DiffChangesState::insert_kept`] whether only insert mode keeps it.
fn sync_excerpts(stoat: &mut Stoat, id: DiffChangesId, listed: &BTreeMap<String, PathBuf>) {
    leave_tree(stoat, id);
    let Workspace {
        diff_changes_views,
        editors,
        buffers,
        ..
    } = stoat.active_workspace_mut();
    let Some(state) = diff_changes_views.get_mut(id) else {
        return;
    };
    let mut focused_path = state
        .focused_excerpt()
        .map(|excerpt| excerpt.rel_path.clone());
    let (kept, mut gone): (Vec<Excerpt>, Vec<Excerpt>) = mem::take(&mut state.excerpts)
        .into_iter()
        .partition(|excerpt| {
            listed.contains_key(&excerpt.rel_path)
                || (focused_path.as_ref() == Some(&excerpt.rel_path)
                    && editors
                        .get(excerpt.editor_id)
                        .is_some_and(|editor| editor.mode == "insert"))
        });
    let held_before = kept.len() + gone.len();
    let kept_count = kept.len();
    let gone_paths: Vec<String> = gone
        .iter()
        .map(|excerpt| excerpt.rel_path.clone())
        .collect();
    state.excerpts = kept;
    if let Some(index) = gone.iter().position(|excerpt| {
        focused_path.as_ref() == Some(&excerpt.rel_path) && edited_by_reader(excerpt, buffers)
    }) {
        let excerpt = gone.swap_remove(index);
        let versions = text_versions(&state.excerpts, buffers);
        let earlier = state.dropped.replace(DroppedExcerpt { excerpt, versions });
        gone.extend(earlier.map(|dropped| dropped.excerpt));
    }
    release_excerpts(stoat, gone);

    if let Some(state) = stoat.active_workspace_mut().diff_changes_views.get_mut(id)
        && state
            .dropped
            .as_ref()
            .is_some_and(|dropped| listed.contains_key(&dropped.excerpt.rel_path))
        && let Some(dropped) = state.dropped.take()
    {
        focused_path = Some(dropped.excerpt.rel_path.clone());
        state.excerpts.push(dropped.excerpt);
    }

    let missing: Vec<(&String, &PathBuf)> = {
        let held = stoat
            .active_workspace()
            .diff_changes_views
            .get(id)
            .map(|state| &state.excerpts[..])
            .unwrap_or_default();
        listed
            .iter()
            .filter(|(rel_path, _)| !held.iter().any(|excerpt| &excerpt.rel_path == *rel_path))
            .collect()
    };
    let mut added_paths = Vec::new();
    for (rel_path, path) in missing {
        let Some(excerpt) = open_excerpt(stoat, id, rel_path.clone(), path) else {
            continue;
        };
        match stoat.active_workspace_mut().diff_changes_views.get_mut(id) {
            Some(state) => {
                state.excerpts.push(excerpt);
                added_paths.push(rel_path);
            },
            None => drop_excerpt(stoat, excerpt),
        }
    }

    let Workspace {
        diff_changes_views,
        editors,
        ..
    } = stoat.active_workspace_mut();
    let Some(state) = diff_changes_views.get_mut(id) else {
        return;
    };
    state.excerpts.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    let gone_focus = focused_path.as_deref().filter(|path| {
        !state
            .excerpts
            .iter()
            .any(|excerpt| excerpt.rel_path == *path)
    });
    match gone_focus {
        Some(path) => focus_after_drop(state, editors, path),
        None => {
            state.focused = focused_path
                .as_deref()
                .and_then(|path| {
                    state
                        .excerpts
                        .iter()
                        .position(|excerpt| excerpt.rel_path == path)
                })
                .unwrap_or(state.focused)
                .min(state.excerpts.len().saturating_sub(1));
        },
    }
    state.listed_focus = state
        .focused_excerpt()
        .map(|excerpt| excerpt.rel_path.clone());
    state.insert_kept = state
        .focused_excerpt()
        .is_some_and(|excerpt| !listed.contains_key(&excerpt.rel_path));

    tracing::debug!(
        target: "stoat::diff_changes",
        kept = kept_count,
        gone = ?gone_paths,
        added = ?added_paths,
        focused_before = ?focused_path,
        focused_after = ?state.focused_excerpt().map(|excerpt| &excerpt.rel_path),
        excerpts = state.excerpts.len(),
        "changes view resynced"
    );
    if held_before > 0 && state.excerpts.is_empty() {
        tracing::info!(target: "stoat::diff_changes", "changes view stack is empty");
    }
}

/// Release every excerpt of changes view `id` when the active workspace moved
/// to another working tree since the view listed its files.
fn leave_tree(stoat: &mut Stoat, id: DiffChangesId) {
    let ws = stoat.active_workspace_mut();
    let Some(state) = ws.diff_changes_views.get_mut(id) else {
        return;
    };
    if state.tree == ws.repo_root {
        return;
    }

    state.tree.clone_from(&ws.repo_root);
    let excerpts = state.drain_excerpts();
    release_excerpts(stoat, excerpts);
}

/// Move the focus of `state` from the dropped excerpt of `path` to the first
/// change of the next excerpt.
///
/// The next excerpt is the first below `path` in path order that shows rows
/// and holds a hunk, else the nearest above. Its cursor lands on the first row
/// of its first hunk, the row a change hop lands on. With no such excerpt the
/// focus takes the dropped excerpt's place, held inside the stack, and
/// [`settle_focus`] and the empty stack take over.
fn focus_after_drop(
    state: &mut DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
    path: &str,
) {
    let len = state.excerpts.len();
    let from = state
        .excerpts
        .iter()
        .position(|excerpt| excerpt.rel_path.as_str() > path)
        .unwrap_or(len);
    let landing = (from..len).chain((0..from).rev()).find_map(|index| {
        let excerpt = &state.excerpts[index];
        if !excerpt.shows_rows() {
            return None;
        }
        let editor = editors.get_mut(excerpt.editor_id)?;
        let first = *hunk_starts(editor).first()?;
        Some((index, first))
    });
    let Some((index, first)) = landing else {
        state.focused = from.min(len.saturating_sub(1));
        return;
    };

    if let Some(editor) = editors.get_mut(state.excerpts[index].editor_id) {
        place_cursor(editor, Point::new(first, 0));
    }
    state.focused = index;
    state.held_screen_row = None;
}

/// Whether the reader's own edit moved `excerpt`'s buffer since its last cut.
///
/// A commit, a base change, or a reload moves the diff under unchanged text,
/// or marks the excerpt reloaded, so none of them counts.
fn edited_by_reader(excerpt: &Excerpt, buffers: &BufferRegistry) -> bool {
    !excerpt.reloaded
        && buffers.get(excerpt.buffer_id).is_some_and(|buffer| {
            buffer.read().expect("buffer poisoned").version() != excerpt.cut_text
        })
}

/// The text version of each of `excerpts`' buffers, as a drop records the stack.
fn text_versions(excerpts: &[Excerpt], buffers: &BufferRegistry) -> Vec<(BufferId, u64)> {
    excerpts
        .iter()
        .filter_map(|excerpt| {
            let buffer = buffers.get(excerpt.buffer_id)?;
            let version = buffer.read().expect("buffer poisoned").version();
            Some((excerpt.buffer_id, version))
        })
        .collect()
}

/// The editor and the buffer that the history keys act on in `ws`'s focused
/// changes view, while an excerpt that the reader's own edit dropped there
/// stays their target.
///
/// `None` sends the history keys to the focused excerpt, as in any editor.
/// That holds once a buffer of the stack takes an edit, since the drop.
pub fn history_target(ws: &Workspace) -> Option<(EditorId, BufferId)> {
    let state = ws.focused_diff_changes()?;
    let excerpt = &state.dropped.as_ref()?.excerpt;
    if stack_edited_since(state, &ws.buffers) {
        return None;
    }
    // A buffer close gives an editor no pane shows a scratch buffer, and the
    // excerpt's buffer id then names a closed buffer.
    ws.editors
        .get(excerpt.editor_id)
        .filter(|editor| editor.buffer_id == excerpt.buffer_id)?;
    Some((excerpt.editor_id, excerpt.buffer_id))
}

/// Whether a buffer of `state`'s stack took an edit since its dropped excerpt
/// went, which ends that excerpt's turn as the target of the history keys.
///
/// A buffer that the drop holds no version for counts as unchanged.
fn stack_edited_since(state: &DiffChangesState, buffers: &BufferRegistry) -> bool {
    let Some(dropped) = &state.dropped else {
        return false;
    };
    state.excerpts.iter().any(|excerpt| {
        let Some(&(_, version)) = dropped
            .versions
            .iter()
            .find(|(buffer_id, _)| *buffer_id == excerpt.buffer_id)
        else {
            return false;
        };
        buffers
            .get(excerpt.buffer_id)
            .is_some_and(|buffer| buffer.read().expect("buffer poisoned").version() != version)
    })
}

/// An excerpt of changes view `id` over the file at `path`, in the diff view,
/// with its diff map wanted.
///
/// `None` when the file reads as no buffer, as an image or an unreadable file
/// does. `None` too for a large file not yet open, which reads on the pool,
/// and [`adopt_excerpt`] adds its excerpt once the read lands.
fn open_excerpt(
    stoat: &mut Stoat,
    id: DiffChangesId,
    rel_path: String,
    path: &Path,
) -> Option<Excerpt> {
    let workspace = stoat.active_workspace;
    let owns_buffer = stoat.active_workspace().buffers.id_for_path(path).is_none();
    if owns_buffer && buffer_lifecycle::defer_excerpt_open(stoat, path, id, &rel_path) {
        return None;
    }
    let (buffer_id, buffer) =
        buffer_lifecycle::open_buffer_unshown(stoat, workspace, path, OpenOrigin::Visited)?;
    let text_version = buffer.read().expect("buffer poisoned").version();
    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let collapsed = opens_collapsed(ws, &rel_path);
    let mut editor = ws.seeded_editor(buffer_id, buffer, executor);
    editor.set_diff_view(true);
    let editor_id = ws.editors.insert(editor);
    crate::workspace::diff::request_diff_map(stoat, buffer_id, None);
    Some(Excerpt {
        buffer_id,
        editor_id,
        rel_path,
        folded_version: None,
        folded_syntax: None,
        scope_row: None,
        top: 0,
        owns_buffer,
        cut_text: text_version,
        cursor_held: false,
        reloaded: false,
        revealed: Vec::new(),
        empty: false,
        conflicts: 0,
        collapsed,
    })
}

/// Whether a new excerpt of the file at `rel_path` starts folded to its
/// header, as the excerpt of a file that `ws`'s tally names deleted does.
fn opens_collapsed(ws: &Workspace, rel_path: &str) -> bool {
    ws.file_change(Path::new(rel_path))
        .is_some_and(|change| matches!(change.kind, FileKind::Deleted))
}

/// Add the excerpt of the file at `rel_path` to changes view `id` of the
/// active workspace, in path order.
///
/// `buffer_id` is the buffer a read on the pool registered for the file. The
/// stack owns it, since the read opened it for the excerpt, and the focus
/// stays on its file. A view that is gone, that already holds an excerpt of
/// the file, or that moved to another working tree during the read, takes
/// nothing, and the buffer closes when nothing else needs it.
pub fn adopt_excerpt(
    stoat: &mut Stoat,
    id: DiffChangesId,
    rel_path: String,
    buffer_id: BufferId,
    buffer: SharedBuffer,
) {
    let wanted = {
        let ws = stoat.active_workspace();
        ws.diff_changes_views.get(id).is_some_and(|state| {
            let file = state.tree.as_ref().map(|tree| tree.join(&rel_path));
            file.and_then(|file| ws.buffers.id_for_path(&file)) == Some(buffer_id)
                && !state.excerpts.iter().any(|e| e.rel_path == rel_path)
        })
    };
    if !wanted {
        buffer_lifecycle::close_released_buffer(stoat, buffer_id);
        return;
    }

    let text_version = buffer.read().expect("buffer poisoned").version();
    let executor = stoat.executor.clone();
    let ws = stoat.active_workspace_mut();
    let collapsed = opens_collapsed(ws, &rel_path);
    let mut editor = ws.seeded_editor(buffer_id, buffer, executor);
    editor.set_diff_view(true);
    let editor_id = ws.editors.insert(editor);
    crate::workspace::diff::request_diff_map(stoat, buffer_id, None);

    let Some(state) = stoat.active_workspace_mut().diff_changes_views.get_mut(id) else {
        return;
    };
    let focused_path = state
        .focused_excerpt()
        .map(|excerpt| excerpt.rel_path.clone());
    let at = state
        .excerpts
        .partition_point(|excerpt| excerpt.rel_path < rel_path);
    state.excerpts.insert(
        at,
        Excerpt {
            buffer_id,
            editor_id,
            rel_path,
            folded_version: None,
            folded_syntax: None,
            scope_row: None,
            top: 0,
            owns_buffer: true,
            cut_text: text_version,
            cursor_held: false,
            reloaded: false,
            revealed: Vec::new(),
            empty: false,
            conflicts: 0,
            collapsed,
        },
    );
    tracing::debug!(
        target: "stoat::diff_changes",
        rel_path = %state.excerpts[at].rel_path,
        "excerpt adopted"
    );
    state.focused = focused_path
        .and_then(|path| {
            state
                .excerpts
                .iter()
                .position(|excerpt| excerpt.rel_path == path)
        })
        .unwrap_or(state.focused);
}

/// Mark every excerpt of `buffer_id` in the changes views of `ws` as
/// reloaded, a dropped one included.
///
/// A reload replaces the buffer's text from the disk, so the next cut from a
/// new diff map does not take the text change for the reader's edit.
pub(crate) fn note_reload(ws: &mut Workspace, buffer_id: BufferId) {
    let excerpts = ws.diff_changes_views.values_mut().flat_map(|state| {
        let dropped = state.dropped.as_mut().map(|dropped| &mut dropped.excerpt);
        state.excerpts.iter_mut().chain(dropped)
    });
    for excerpt in excerpts.filter(|excerpt| excerpt.buffer_id == buffer_id) {
        excerpt.reloaded = true;
    }
}

/// Remove `excerpt`'s editor, and close its buffer when the stack opened it
/// and nothing else needs it.
fn drop_excerpt(stoat: &mut Stoat, excerpt: Excerpt) {
    stoat
        .active_workspace_mut()
        .editors
        .remove(excerpt.editor_id);
    if excerpt.owns_buffer {
        buffer_lifecycle::close_released_buffer(stoat, excerpt.buffer_id);
    }
}

/// Cut the folds of every excerpt whose buffer's diff map or parse moved since
/// its folds were cut, and report whether any did.
///
/// An excerpt cut for the first time puts its cursor on a row it shows, by
/// [`landing_row`], unless a landing waits on its file.
///
/// A later cut keeps the cursor's row open where [`reveal_row`] holds it, if
/// the cursor held a row before the cut or the reader's insert-mode edit in
/// the focused excerpt hid the row. An edit outside insert mode that hid the
/// row moves the cursor to the next change of the file, which is the first
/// hunk start below its row, else the last one above. With no hunk left the
/// cursor stays, and the stack drops the excerpt. Any other hold moves the
/// cursor to a shown row by [`landing_row`], because a diff that a base change
/// or a reload moved under the cursor leaves a hold that the reader did not
/// ask for.
fn refold(ws: &mut Workspace) -> bool {
    let cache = ws.diff_tree_cache();
    let Workspace {
        diff_changes_views,
        editors,
        buffers,
        ..
    } = ws;
    let mut any = false;
    for state in diff_changes_views.values_mut() {
        let focused = state.focused;
        for (index, excerpt) in state.excerpts.iter_mut().enumerate() {
            let Some(version) = map_version(buffers, excerpt.buffer_id) else {
                continue;
            };
            let syntax = buffers.syntax_version(excerpt.buffer_id);
            if excerpt.folded_version == Some(version) && excerpt.folded_syntax == syntax {
                continue;
            }
            let Some(editor) = editors.get_mut(excerpt.editor_id) else {
                continue;
            };
            let text = buffers
                .get(excerpt.buffer_id)
                .map(|buffer| buffer.read().expect("buffer poisoned").version());
            // A first cut comes before the cursor is placed, so no cursor holds
            // a row open yet.
            let first = excerpt.folded_version.is_none();
            let insert = editor.mode == "insert";
            let hold = match first {
                true => None,
                false => reveal_row(editor, insert, &excerpt.revealed),
            };
            let edited = index == focused && text != Some(excerpt.cut_text) && !excerpt.reloaded;
            let typed = edited && insert;
            let cursor = hold.filter(|_| excerpt.cursor_held || typed);
            let parse = ScopeParse::of(buffers, excerpt.buffer_id, &cache);
            let Some((folded, kept, _)) = fold_excerpt(
                editor,
                cursor,
                &excerpt.revealed,
                &mut excerpt.scope_row,
                parse.as_ref(),
                true,
            ) else {
                continue;
            };
            let new_map = excerpt.folded_version != Some(folded);
            excerpt.folded_version = Some(folded);
            excerpt.empty = excerpt_no_base(excerpt, buffers)
                && buffers.get(excerpt.buffer_id).is_some_and(|buffer| {
                    buffer.read().expect("buffer poisoned").rope().is_empty()
                });
            excerpt.conflicts = buffers.get(excerpt.buffer_id).map_or(0, |buffer| {
                conflict_starts(buffer.read().expect("buffer poisoned").rope())
            });
            excerpt.folded_syntax = syntax;
            excerpt.cursor_held = cursor.is_some();
            if new_map {
                excerpt.reloaded = false;
                if let Some(text) = text {
                    excerpt.cut_text = text;
                }
            }
            any = true;

            let landing_waits = state
                .pending_landing
                .as_ref()
                .is_some_and(|landing| landing.rel_path == excerpt.rel_path);
            if first && !landing_waits {
                let row = cursor_point(editor).row;
                place_cursor(editor, Point::new(landing_row(&kept, row), 0));
            }
            if hold.is_some() && cursor.is_none() {
                let row = cursor_point(editor).row;
                let target = match edited {
                    true => {
                        let starts = hunk_starts(editor);
                        let below = starts.iter().copied().find(|&start| start > row);
                        below.or(starts.last().copied())
                    },
                    false => Some(landing_row(&kept, row)),
                };
                if let Some(target) = target {
                    place_cursor(editor, Point::new(target, 0));
                }
            }
        }
    }
    any
}

/// The conflict blocks in `rope`, counted by the rows that open one.
///
/// A row opens a block when it starts with seven `<` and the next character
/// is a space or the row's end, as git writes the marker. An indented marker
/// and a longer run of `<` open none.
fn conflict_starts(rope: &Rope) -> u32 {
    let mut count = 0;
    // The `<` that open the current row, or `None` once the row holds another
    // byte first.
    let mut run: Option<u8> = Some(0);
    for byte in rope.chunks().flat_map(str::bytes) {
        run = match (byte, run) {
            (b'<', Some(n)) if n < 7 => Some(n + 1),
            (b' ' | b'\n', Some(7)) => {
                count += 1;
                (byte == b'\n').then_some(0)
            },
            (b'\n', _) => Some(0),
            _ => None,
        };
    }
    count + u32::from(run == Some(7))
}

/// Land the cursor of each changes view of `ws` that waits on a landing, and
/// report whether any landed.
///
/// A landing waits until the excerpt of its file is folded. One on a row that
/// the folds hide waits until the file's buffer has a current diff map, since
/// folds cut from an older text also hide a line that was just written.
///
/// A landing whose file has no excerpt waits until the list is settled for the
/// file. The list is settled when it is current, the tally is in, and the
/// file's buffer has a current diff map. The landing then lands on the first
/// excerpt's first row.
fn land_pending(ws: &mut Workspace) -> bool {
    let stamp = StackStamp::read(ws);
    let tally_pending = ws.tally_pending();
    let waiting: Vec<(DiffChangesId, bool, bool)> = ws
        .diff_changes_views
        .iter()
        .filter_map(|(id, state)| {
            let buffer_id = state.pending_landing.as_ref()?.buffer_id;
            let map_settled = ws.buffers.get(buffer_id).is_none()
                || ws.diff_map_current(buffer_id)
                || ws.hunks_installed(buffer_id);
            let list_settled = state.synced == Some(stamp) && !tally_pending && map_settled;
            Some((id, map_settled, list_settled))
        })
        .collect();

    let Workspace {
        diff_changes_views,
        editors,
        ..
    } = ws;
    let mut landed = false;
    for (id, map_settled, list_settled) in waiting {
        if let Some(state) = diff_changes_views.get_mut(id) {
            landed |= land(state, editors, map_settled, list_settled);
        }
    }
    landed
}

/// Land `state`'s waiting landing if its excerpt is ready, and report whether
/// it landed.
///
/// The landing focuses the excerpt of its file and puts the cursor on its row
/// and column. When a fold hides that row it lands, once `map_settled`, on the
/// row that [`landing_row`] picks. A file with no excerpt lands, once
/// `list_settled`, on the first excerpt's first row, and a stack with no
/// excerpt drops the landing.
///
/// A link that changed has an excerpt of its own. A landing from its buffer
/// takes that excerpt, once `list_settled`, where the file behind the link has
/// none.
///
/// A landing on its own row holds its screen row for the next paint. One that
/// brings no screen row, or that a fold or a missing excerpt moved to another
/// line, takes the row that [`hold_landed_cursor`] gives it.
///
/// The excerpt of an [`Excerpt::empty`] file has no line for the cursor, so a
/// landing there focuses it, scrolls its header's row into the view, and
/// places no cursor. A landing on a [`Excerpt::collapsed`] file opens it
/// first. A landing whose file the stack lacks falls on the first excerpt and
/// opens nothing, so a deleted file that sorts first stays folded.
fn land(
    state: &mut DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
    map_settled: bool,
    list_settled: bool,
) -> bool {
    let Some(landing) = state.pending_landing.clone() else {
        return false;
    };
    let position = |wanted: &dyn Fn(&Excerpt) -> bool| state.excerpts.iter().position(wanted);
    let target = match position(&|excerpt| excerpt.rel_path == landing.rel_path) {
        None if list_settled => position(&|excerpt| excerpt.buffer_id == landing.buffer_id),
        target => target,
    };
    let (index, row, column, screen_row) = match target {
        Some(index) => (index, landing.row, landing.column, landing.screen_row),
        None if !list_settled => return false,
        None => (0, 0, 0, None),
    };
    let Some(excerpt) = state.excerpts.get_mut(index) else {
        state.pending_landing = None;
        return true;
    };
    if excerpt.folded_version.is_none() {
        return false;
    }
    let Some(editor) = editors.get_mut(excerpt.editor_id) else {
        return false;
    };
    let shown = landing_row(&kept_rows(editor, &excerpt.revealed), row);
    if (excerpt.empty || shown != row) && !map_settled {
        return false;
    }
    if excerpt.collapsed && target.is_some() {
        excerpt.collapsed = false;
        layout_stack(state, editors);
    }

    let excerpt = &state.excerpts[index];
    if excerpt.empty {
        state.focused = index;
        state.pending_landing = None;
        state.held_screen_row = None;
        layout_stack(state, editors);
        let (header, viewport) = (state.excerpts[index].top, state.viewport_rows);
        state.ensure_row_visible(editors, header, viewport);
        return true;
    }

    let column = if shown == row { column } else { 0 };
    if let Some(editor) = editors.get_mut(excerpt.editor_id) {
        place_cursor(editor, Point::new(shown, column));
    }
    state.focused = index;
    state.pending_landing = None;
    state.held_screen_row = screen_row.filter(|_| shown == row);
    if state.held_screen_row.is_none() {
        hold_landed_cursor(state, editors);
    }
    true
}

/// Center `state` on its cursor unless the upper half of the view shows it, and
/// hold the cursor's line on its row until the reader next acts.
///
/// The key hints box covers the last rows of a changes view, so a line that
/// the least scroll brings into view sits under the box.
///
/// A landing on a row that shows already comes ahead of the diff of a written
/// file. The removed lines that the diff then shows above the cursor push the
/// line down, out of a view with no hold.
fn hold_landed_cursor(state: &mut DiffChangesState, editors: &mut SlotMap<EditorId, EditorState>) {
    let total = layout_stack(state, editors);
    let Some(row) = cursor_stack_row(state, editors) else {
        return;
    };
    let centered = editor_view::centered_scroll(
        row as u32..row as u32 + 1,
        state.viewport_rows as u32,
        state.scroll as u32,
        total.saturating_sub(state.viewport_rows) as u32,
        true,
        0,
    );
    if let Some(scroll) = centered {
        state.scroll = scroll as usize;
    }
    let screen_row = row.saturating_sub(state.scroll);
    state.view_hold = Some(hold_at(state, editors, StackSeat::Cursor, screen_row, true));
}

/// Fold every run of `editor`'s buffer that [`kept_runs`] and the `revealed`
/// spans leave out, and answer the diff map version the folds were cut from,
/// the rows left showing, and whether a fold changed.
///
/// A fold that already hides a wanted gap stays. Only the gaps that opened or
/// closed since the last cut change the display map, so a landing that moves no
/// gap changes nothing. A `cursor` row stays open with its context, as
/// [`kept_runs`] keeps it, and each revealed span stays open as it is.
///
/// Each fold row takes the Scope of the change below it, read from `parse`
/// while `parse` is a parse of the buffer's text. A held fold keeps its Scope
/// unless `rescope` asks for every Scope again, which a cut after the text,
/// the diff, or the parse moved does. A held fold whose Scope differs from the
/// Scope read again is cut again. With no such parse the held folds keep their
/// Scopes, and a new fold takes none.
///
/// `scope_row` takes the Scope of the first change when the first kept run
/// starts at row 0 and holds that change, so no fold lies above it, and
/// `None` otherwise. It is `None` too for a first change at the top level,
/// which shows no Scope. It keeps and rereads its Scope by the same rules. A
/// `scope_row` that comes or goes counts as a fold change, since it moves every
/// row of the excerpt.
///
/// `None`, with nothing folded, while the buffer has no diff map.
fn fold_excerpt(
    editor: &mut EditorState,
    cursor: Option<u32>,
    revealed: &[(Anchor, Anchor)],
    scope_row: &mut Option<Arc<FoldScope>>,
    parse: Option<&ScopeParse>,
    rescope: bool,
) -> Option<(usize, Vec<Range<u32>>, bool)> {
    let (version, kept, stale, fresh, next_row) = {
        let snapshot = editor.display_map.snapshot();
        let map = snapshot.diff_map()?;
        let buffer = snapshot.buffer_snapshot();
        let rope = buffer.rope();
        let line_count = rope.max_point().row + 1;
        let kept = shown_runs(map, buffer, cursor, revealed);

        // The folds sit where their anchors carried them across every edit
        // since their cut, so a gap whose rows moved still finds its fold.
        let held = held_folds(snapshot.fold_snapshot());
        // A parse of older text puts its items at the wrong bytes.
        let reader = parse
            .filter(|parse| parse.syntax.version == buffer.version())
            .and_then(|parse| ScopeReader::new(parse, map, rope));
        let reread = rescope && reader.is_some();
        let wanted: Vec<(Range<Point>, FoldPlaceholder)> = gaps(&kept, line_count)
            .into_iter()
            .map(|gap| {
                let (range, mut placeholder) = gap_fold(rope, gap.clone());
                if placeholder.is_fold_row() {
                    let kept_scope = held_scope(&held, &range)
                        .filter(|scope| !reread && (scope.is_some() || reader.is_none()));
                    placeholder.scope = match kept_scope {
                        Some(scope) => scope.clone(),
                        None => reader
                            .as_ref()
                            .and_then(|reader| reader.gap_scope(&gap, line_count))
                            .map(Arc::new),
                    };
                    // No chain names a file with no change, so its label needs
                    // no parse, and a language with no outline query reads it.
                    let label = map.is_empty().then_some(FoldEnd::Unchanged);
                    if let Some(end) = label.filter(|_| gap.end >= line_count) {
                        placeholder.scope = Some(Arc::new(FoldScope {
                            segments: Vec::new(),
                            split: None,
                            end,
                            mark: ScopeMark::None,
                        }));
                    }
                }
                (range, placeholder)
            })
            .collect();
        let wanted_keys: Vec<HeldFold> = wanted
            .iter()
            .map(|(range, placeholder)| (range.clone(), placeholder.scope.clone()))
            .collect();

        let stale: Vec<Range<Point>> = held
            .iter()
            .filter(|fold| !holds(&wanted_keys, fold))
            .map(|(range, _)| range.clone())
            .collect();
        let fresh: Vec<(Range<Point>, FoldPlaceholder)> = wanted
            .into_iter()
            .zip(&wanted_keys)
            .filter(|(_, key)| !holds(&held, key))
            .map(|(fold, _)| fold)
            .collect();

        let top_open = first_change_row(map).is_some_and(|row| {
            kept.first()
                .is_some_and(|run| run.start == 0 && row < run.end)
        });
        let next_row = match top_open {
            false => None,
            true => match (&*scope_row, &reader) {
                (Some(scope), _) if !reread => Some(scope.clone()),
                (_, Some(reader)) => reader.gap_scope(&(0..0), line_count).map(Arc::new),
                (held, None) => held.clone(),
            }
            .filter(|scope| !scope.is_top_level()),
        };
        (map.version(), kept, stale, fresh, next_row)
    };
    let row_changed = *scope_row != next_row;
    *scope_row = next_row;
    let changed = !stale.is_empty() || !fresh.is_empty() || row_changed;
    if !stale.is_empty() {
        editor.display_map.unfold(stale);
    }
    if !fresh.is_empty() {
        editor.display_map.fold_with(fresh);
    }
    Some((version, kept, changed))
}

/// The buffer range and the Scope of each fold of `folds`, sorted by start and
/// then end.
fn held_folds(folds: &FoldSnapshot) -> Vec<HeldFold> {
    let inlays = folds.inlay_snapshot();
    let mut held: Vec<HeldFold> = folds
        .folds_in_range(InlayPoint::default()..folds.to_inlay_point(folds.max_point()))
        .into_iter()
        .map(|fold| {
            (
                inlays.to_buffer_point(fold.range.start)..inlays.to_buffer_point(fold.range.end),
                fold.placeholder.scope.clone(),
            )
        })
        .collect();
    held.sort_unstable_by_key(|(range, _)| (range.start, range.end));
    held
}

/// Whether `folds`, sorted by start and then end, holds `fold`'s range with the
/// same Scope.
fn holds(folds: &[HeldFold], fold: &HeldFold) -> bool {
    held_scope(folds, &fold.0).is_some_and(|scope| *scope == fold.1)
}

/// The Scope of the fold of `folds`, sorted by start and then end, that hides
/// `range`, or `None` when no fold hides it.
fn held_scope<'a>(
    folds: &'a [HeldFold],
    range: &Range<Point>,
) -> Option<&'a Option<Arc<FoldScope>>> {
    let index = folds
        .binary_search_by_key(&(range.start, range.end), |(probe, _)| {
            (probe.start, probe.end)
        })
        .ok()?;
    Some(&folds[index].1)
}

/// The rows an excerpt shows, as runs in buffer order.
///
/// Each hunk's rows widen by [`CONTEXT_ROWS`] on each side, stay inside the
/// buffer's `line_count` rows, and merge with a run they touch. A deletion's
/// rows are empty, so it keeps the row it sits on.
///
/// A refined modified hunk keeps only each run the tree pass marked and its
/// last live row, each widened the same way. Its unmarked rows, such as the
/// body of a block the formatter re-indented, fold away. The last live row
/// stays because, where the layout pairs base rows with live rows, the base
/// lines left over hang below it.
///
/// A `cursor` row keeps its context as a hunk's rows do, so a cursor outside
/// every hunk's run shows with the rows around it.
///
/// A file with no base is one added hunk, so it keeps every row, with a cursor
/// or without, since all of it is the change.
fn kept_runs(map: &DiffMap, line_count: u32, cursor: Option<u32>) -> Vec<Range<u32>> {
    if no_base(map) {
        return std::iter::once(0..line_count).collect();
    }

    let mut wanted: Vec<Range<u32>> = Vec::new();
    for hunk in map.hunks() {
        let rows = &hunk.buffer_line_range;
        if rows.is_empty() {
            wanted.push(hunk.buffer_start_line..hunk.buffer_start_line + 1);
        } else if hunk.status == DiffHunkStatus::Modified && hunk.refined() {
            wanted.extend(hunk.marked_rows.iter().cloned());
            wanted.push(rows.end - 1..rows.end);
        } else {
            wanted.push(rows.clone());
        }
    }
    wanted.extend(cursor.map(|row| row..row + 1));
    // The merge below joins a run only to the one before it, so the rows go in
    // in buffer order. A cursor row falls anywhere, even between a refined
    // hunk's marked runs.
    wanted.sort_by_key(|rows| rows.start);

    let mut runs: Vec<Range<u32>> = Vec::new();
    for rows in wanted {
        let run =
            rows.start.saturating_sub(CONTEXT_ROWS)..(rows.end + CONTEXT_ROWS).min(line_count);
        if run.is_empty() {
            continue;
        }
        match runs.last_mut() {
            Some(last) if run.start <= last.end => last.end = last.end.max(run.end),
            _ => runs.push(run),
        }
    }
    runs
}

/// The rows an excerpt shows, as runs in buffer order.
///
/// The runs are the ones [`kept_runs`] keeps for `map` and `cursor` and the
/// rows of the `revealed` spans, merged where they touch.
fn shown_runs(
    map: &DiffMap,
    buffer: &MultiBufferSnapshot,
    cursor: Option<u32>,
    revealed: &[(Anchor, Anchor)],
) -> Vec<Range<u32>> {
    let line_count = buffer.rope().max_point().row + 1;
    let mut runs = kept_runs(map, line_count, cursor);
    runs.extend(
        revealed_rows(buffer, revealed)
            .into_iter()
            .filter(|rows| !rows.is_empty()),
    );
    merge_runs(runs)
}

/// The buffer rows each span of `revealed` covers, in span order.
///
/// A span whose end resolves above its start lost its lines to an edit, so its
/// rows are empty.
fn revealed_rows(buffer: &MultiBufferSnapshot, revealed: &[(Anchor, Anchor)]) -> Vec<Range<u32>> {
    let anchors: Vec<Anchor> = revealed
        .iter()
        .flat_map(|&(start, end)| [start, end])
        .collect();
    buffer
        .points_for_anchors_batch(&anchors)
        .as_chunks::<2>()
        .0
        .iter()
        .map(|[start, end]| match end.row >= start.row {
            true => start.row..end.row + 1,
            false => start.row..start.row,
        })
        .collect()
}

/// `runs` sorted by start, with each run merged into the one before it where
/// the two touch or overlap.
fn merge_runs(mut runs: Vec<Range<u32>>) -> Vec<Range<u32>> {
    runs.sort_by_key(|run| run.start);
    let mut merged: Vec<Range<u32>> = Vec::with_capacity(runs.len());
    for run in runs {
        match merged.last_mut() {
            Some(last) if run.start <= last.end => last.end = last.end.max(run.end),
            _ => merged.push(run),
        }
    }
    merged
}

/// The rows of `0..line_count` that no run of `kept` holds, as runs.
fn gaps(kept: &[Range<u32>], line_count: u32) -> Vec<Range<u32>> {
    let mut gaps = Vec::new();
    let mut start = 0;
    for run in kept {
        if run.start > start {
            gaps.push(start..run.start);
        }
        start = run.end;
    }
    if start < line_count {
        gaps.push(start..line_count);
    }
    gaps
}

/// The fold that hides the rows of `gap`, with the placeholder it shows.
///
/// A gap folds from the start of its first row, so the fold takes a display
/// row of its own that names how many lines it hides. The diff view paints that
/// row as a fold row. The empty row after a final newline holds no line, so the
/// count leaves it out.
///
/// A gap of that empty row alone folds from the end of the row above under an
/// empty placeholder instead, so it takes no row, and the excerpt's last line
/// ends as it reads.
fn gap_fold(rope: &Rope, gap: Range<u32>) -> (Range<Point>, FoldPlaceholder) {
    let end = Point::new(gap.end - 1, rope.line_len(gap.end - 1));
    match fold_lines(rope, &gap) {
        0 => {
            // An empty file's one row is the gap, so the fold starts on it.
            let above = gap.start.saturating_sub(1);
            (
                Point::new(above, rope.line_len(above))..end,
                FoldPlaceholder {
                    text: Arc::from(""),
                    ..FoldPlaceholder::default()
                },
            )
        },
        lines => (Point::new(gap.start, 0)..end, fold_row_placeholder(lines)),
    }
}

/// The first row of `map`'s first change, as [`changed_rows`] reads it, or
/// `None` for a map with no hunk.
fn first_change_row(map: &DiffMap) -> Option<u32> {
    let hunk = map.hunks().next()?;
    let range = &hunk.buffer_line_range;
    Some(if range.is_empty() {
        hunk.buffer_start_line
    } else if hunk.status == DiffHunkStatus::Modified && hunk.refined() {
        hunk.marked_rows
            .first()
            .map_or(range.start, |run| run.start)
    } else {
        range.start
    })
}

/// The rows each change of `map` marks, with the change's hunk, in buffer
/// order.
///
/// A deletion marks the row it sits on, and a refined modified hunk marks the
/// runs the tree pass found, as [`kept_runs`] reads them.
fn changed_rows(map: &DiffMap) -> Vec<(Range<u32>, &DiffHunk)> {
    let mut rows: Vec<(Range<u32>, &DiffHunk)> = Vec::new();
    for hunk in map.hunks() {
        let range = &hunk.buffer_line_range;
        if range.is_empty() {
            rows.push((hunk.buffer_start_line..hunk.buffer_start_line + 1, hunk));
        } else if hunk.status == DiffHunkStatus::Modified && hunk.refined() {
            rows.extend(hunk.marked_rows.iter().map(|run| (run.clone(), hunk)));
        } else {
            rows.push((range.clone(), hunk));
        }
    }
    rows.sort_by_key(|(rows, _)| rows.start);
    rows
}

/// The bytes of buffer `rows` of `rope`, from the first row's start to the
/// start of the row after the last, or to the end of the text.
fn row_bytes(rope: &Rope, rows: Range<u32>) -> Range<usize> {
    let end = match rows.end > rope.max_point().row {
        true => rope.len(),
        false => rope.point_to_offset(Point::new(rows.end, 0)),
    };
    rope.point_to_offset(Point::new(rows.start, 0))..end
}

/// Whether `outer` holds every byte of `inner`.
fn covers(outer: &Range<usize>, inner: &Range<usize>) -> bool {
    outer.start <= inner.start && inner.end <= outer.end
}

/// The byte of the first character on `row` of `rope` that is not whitespace,
/// or the end of the row for a blank row.
pub(crate) fn first_text_byte(rope: &Rope, row: u32) -> usize {
    let row = row.min(rope.max_point().row);
    let start = rope.point_to_offset(Point::new(row, 0));
    let end = rope.point_to_offset(Point::new(row, rope.line_len(row)));
    let indent: usize = rope
        .chunks_in_range(start..end)
        .flat_map(str::chars)
        .take_while(|ch| ch.is_whitespace())
        .map(char::len_utf8)
        .sum();
    start + indent
}

/// The runs of `scope` that fit `room`, or none when not even the innermost
/// item fits.
///
/// `advance` measures the text of a run in the unit of `room`, such as cells or
/// the sixteenths of a scaled run.
///
/// Items join with `U+203A`. A chain too wide for the room drops items from its
/// middle for one `U+2026`, the item after the outermost first, and drops the
/// outermost last, so the innermost item always shows. A split names the two
/// innermost items after their common containers, joined with `+`. An empty
/// chain gives no parts, since a hunk at the top level shows no Scope. A fold
/// that runs to the end of its file reads the label its [`FoldEnd`] names, such
/// as `end of file`.
///
/// A whole added item takes `+` before the chain, and a whole removed item
/// takes `U+2212`. A renamed item reads its old name, `U+2192`, and its new
/// name.
pub fn scope_parts(
    scope: &FoldScope,
    room: usize,
    advance: impl Fn(&str) -> usize,
) -> Vec<ScopePart> {
    if scope.is_top_level() {
        return Vec::new();
    }
    let items = scope_items(scope);
    let mark = mark_part(&scope.mark);
    let last = items.len() - 1;
    let mut shapes: Vec<Vec<Option<usize>>> = vec![(0..=last).map(Some).collect()];
    for cut in 2..=last {
        shapes.push(
            [Some(0), None]
                .into_iter()
                .chain((cut..=last).map(Some))
                .collect(),
        );
    }
    if last > 0 {
        shapes.push(vec![None, Some(last)]);
    }
    shapes
        .iter()
        .map(|shape| {
            mark.iter()
                .cloned()
                .chain(join_items(&items, shape))
                .collect::<Vec<_>>()
        })
        .find(|parts| parts.iter().map(|part| advance(&part.text)).sum::<usize>() <= room)
        .unwrap_or_default()
}

/// The run before the chain that marks a whole added or removed item, with the
/// space after it.
fn mark_part(mark: &ScopeMark) -> Option<ScopePart> {
    match mark {
        ScopeMark::Added => Some(ScopePart::new("+ ", ScopeRole::Added)),
        ScopeMark::Removed => Some(ScopePart::new("\u{2212} ", ScopeRole::Removed)),
        ScopeMark::None | ScopeMark::Renamed(_) => None,
    }
}

/// The items a Scope names, outermost first, each as its runs.
///
/// A fold that runs to the end of its file reads as one label item. The lines
/// after the last change read `end of file` and a file with no change reads
/// `content unchanged`, both in the separator's color.
fn scope_items(scope: &FoldScope) -> Vec<Vec<ScopePart>> {
    let label = match scope.end {
        FoldEnd::None => None,
        FoldEnd::EndOfFile => Some(("end of file", ScopeRole::Separator)),
        FoldEnd::Unchanged => Some(("content unchanged", ScopeRole::Separator)),
    };
    if let Some((text, role)) = label {
        return vec![vec![ScopePart::new(text, role)]];
    }
    let old_name = match &scope.mark {
        ScopeMark::Renamed(old) => Some(old.as_str()),
        _ => None,
    };
    let innermost = scope.segments.len().checked_sub(1);
    let item = |index: usize| {
        segment_parts(
            &scope.segments[index],
            old_name.filter(|_| Some(index) == innermost),
        )
    };
    match &scope.split {
        Some(tail) => {
            let common = scope
                .segments
                .iter()
                .zip(tail)
                .take_while(|(head, tail)| head.item_range == tail.item_range)
                .count();
            let mut items: Vec<Vec<ScopePart>> = (0..common).map(item).collect();
            let mut pair = innermost.map(item).unwrap_or_default();
            pair.push(ScopePart::new(" + ", ScopeRole::Separator));
            pair.extend(
                tail.last()
                    .map(|segment| segment_parts(segment, None))
                    .unwrap_or_default(),
            );
            items.push(pair);
            items
        },
        None => (0..scope.segments.len()).map(item).collect(),
    }
}

/// The runs of one item, its keyword with a space and then its name. An
/// `old_name` comes before the name with `U+2192`, for an item a hunk renamed.
fn segment_parts(segment: &ScopeSegment, old_name: Option<&str>) -> Vec<ScopePart> {
    let mut parts: Vec<ScopePart> = segment
        .keyword
        .iter()
        .map(|keyword| ScopePart::new(format!("{keyword} "), ScopeRole::Keyword))
        .collect();
    if let Some(old_name) = old_name {
        parts.push(ScopePart::new(old_name, ScopeRole::Name));
        parts.push(ScopePart::new(" \u{2192} ", ScopeRole::Separator));
    }
    parts.push(ScopePart::new(segment.name.clone(), ScopeRole::Name));
    parts
}

/// The runs of the items `shape` names, joined with `U+203A`. Each entry of
/// `shape` is an index into `items`, or `None` for the `U+2026` that stands
/// for the items the shape drops.
fn join_items(items: &[Vec<ScopePart>], shape: &[Option<usize>]) -> Vec<ScopePart> {
    let mut parts = Vec::new();
    for (position, slot) in shape.iter().enumerate() {
        if position > 0 {
            parts.push(ScopePart::new(" \u{203a} ", ScopeRole::Separator));
        }
        match slot {
            Some(index) => parts.extend(items[*index].iter().cloned()),
            None => parts.push(ScopePart::new("\u{2026}", ScopeRole::Separator)),
        }
    }
    parts
}

/// The lines `gap` hides. The empty row after a final newline holds no line,
/// so the count leaves it out.
pub fn fold_lines(rope: &Rope, gap: &Range<u32>) -> u32 {
    let line_count = rope.max_point().row + 1;
    let after_final_newline = gap.end == line_count && rope.line_len(line_count - 1) == 0;
    gap.end - gap.start - u32::from(after_final_newline)
}

/// Open the rows of `gap` that an expand from `edge` reveals in excerpt `index`
/// of `state`, and answer the buffer rows it opened.
///
/// The answer is `None` when the excerpt or its editor is gone. The scroll is
/// the caller's. A press on a Fold Button leaves the stack where it was, also
/// where the opened rows push the cursor's line out of view, and
/// [`expand_from_cursor`] scrolls the opened rows into view.
///
/// The opened rows carry a [`RevealFlash`] on the excerpt's editor until its
/// fade ends.
pub fn expand(
    state: &mut DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
    parse: Option<&ScopeParse>,
    index: usize,
    gap: Range<u32>,
    edge: FoldEdge,
) -> Option<Range<u32>> {
    let excerpt = state.excerpts.get_mut(index)?;
    let editor = editors.get_mut(excerpt.editor_id)?;
    state.diff_seat = None;
    let rows = {
        let snapshot = editor.display_map.snapshot();
        let buffer = snapshot.buffer_snapshot();
        let rope = buffer.rope();
        let rows = reveal_rows(&gap, fold_lines(rope, &gap), edge);
        let last = rows.end - 1;
        let start = rope.point_to_offset(Point::new(rows.start, 0));
        let end = rope.point_to_offset(Point::new(last, rope.line_len(last)));
        excerpt.revealed.push((
            buffer.anchor_at(start, Bias::Left),
            buffer.anchor_at(end, Bias::Right),
        ));
        rows
    };
    let insert = editor.mode == "insert";
    let held = reveal_row(editor, insert, &excerpt.revealed);
    fold_excerpt(
        editor,
        held,
        &excerpt.revealed,
        &mut excerpt.scope_row,
        parse,
        false,
    );
    editor.reveal_flashes.push(RevealFlash {
        rows: rows.clone(),
        age: 0.0,
    });
    Some(rows)
}

/// The edge an expand toward `dir` opens `gap` from, a fold of `lines` lines in
/// a buffer of `line_count` rows.
///
/// A fold of [`EXPAND_STEP`] lines or fewer opens whole, as Expand All opens
/// any fold. The fold above a file's first hunk only grows up and the fold
/// below its last hunk only grows down, since each has a hunk on one side
/// alone.
fn fold_edge(gap: &Range<u32>, lines: u32, line_count: u32, dir: ExpandDir) -> FoldEdge {
    if lines <= EXPAND_STEP || dir == ExpandDir::All {
        return FoldEdge::Whole;
    }
    if gap.start == 0 {
        return FoldEdge::Bottom;
    }
    if gap.end == line_count {
        return FoldEdge::Top;
    }
    match dir {
        ExpandDir::Up => FoldEdge::Bottom,
        ExpandDir::Down | ExpandDir::All => FoldEdge::Top,
    }
}

/// The rows an expand from `edge` opens of `gap`, a fold of `lines` lines.
///
/// A bottom reveal runs to the gap's end, so it takes the empty row after a
/// final newline with it and leaves no gap of that row alone.
fn reveal_rows(gap: &Range<u32>, lines: u32, edge: FoldEdge) -> Range<u32> {
    match edge {
        FoldEdge::Whole => gap.clone(),
        FoldEdge::Top => gap.start..gap.start + EXPAND_STEP,
        FoldEdge::Bottom => gap.start + lines - EXPAND_STEP..gap.end,
    }
}

/// The Fold Buttons of `gap`, a fold of `lines` lines in a buffer of
/// `line_count` rows.
///
/// A fold of [`EXPAND_STEP`] lines or fewer opens whole, and so does a fold
/// with no hunk on either side.
pub fn fold_buttons(gap: &Range<u32>, lines: u32, line_count: u32) -> FoldButtons {
    let (top, bottom) = (gap.start == 0, gap.end == line_count);
    if lines <= EXPAND_STEP || (top && bottom) {
        return FoldButtons::Whole;
    }
    match (top, bottom) {
        (true, _) => FoldButtons::Up,
        (_, true) => FoldButtons::Down,
        _ => FoldButtons::Both,
    }
}

/// The cells a press on the Fold Button at `slot` lands in, counted from the
/// fold row's first cell.
///
/// A box that ends partway into a cell takes that cell, and the next box's
/// cells start after it. The first button takes cells 0 to 2, and the second
/// takes cells 3 and 4.
pub fn fold_button_cells(slot: usize) -> Range<u16> {
    let end = |slot: u16| {
        (FOLD_BUTTON_MARGIN + slot * (FOLD_BUTTON_WIDTH + FOLD_BUTTON_GAP) + FOLD_BUTTON_WIDTH)
            .div_ceil(16)
    };
    let slot = slot as u16;
    let start = match slot {
        0 => 0,
        slot => end(slot - 1),
    };
    start..end(slot)
}

/// The buffer rows of every fold row of `snapshot`, in buffer order.
fn fold_gaps(snapshot: &DisplaySnapshot) -> Vec<Range<u32>> {
    let folds = snapshot.fold_snapshot();
    folds
        .folds_in_range(InlayPoint::default()..folds.to_inlay_point(folds.max_point()))
        .into_iter()
        .filter(|fold| fold.placeholder.is_fold_row())
        .map(|fold| buffer_rows(folds.inlay_snapshot(), &fold.range))
        .collect()
}

/// The buffer rows of the fold row whose fold holds buffer row `row`, or `None`
/// when no fold row holds it.
pub fn fold_gap(snapshot: &DisplaySnapshot, row: u32) -> Option<Range<u32>> {
    let folds = snapshot.fold_snapshot();
    let inlays = folds.inlay_snapshot();
    let start = inlays.to_inlay_point(Point::new(row, 0));
    folds
        .folds_in_range(start..InlayPoint::new(start.row() + 1, 0))
        .into_iter()
        .find(|fold| fold.placeholder.is_fold_row())
        .map(|fold| buffer_rows(inlays, &fold.range))
}

/// The buffer rows from the first row of `range` to its last.
fn buffer_rows(inlays: &InlaySnapshot, range: &Range<InlayPoint>) -> Range<u32> {
    inlays.to_buffer_point(range.start).row..inlays.to_buffer_point(range.end).row + 1
}

/// The version of buffer `id`'s diff map, or `None` while it has none.
fn map_version(buffers: &BufferRegistry, id: BufferId) -> Option<usize> {
    let buffer = buffers.get(id)?;
    let buffer = buffer.read().expect("buffer poisoned");
    buffer.diff_map.as_ref().map(DiffMap::version)
}

/// Take down the changes view that pane `pane_id` of `ws` shows, park its
/// stack, and put back the view it covered, before a file opens in the pane.
///
/// The file then opens over the covered view, which comes back in normal mode.
/// A covered view that cannot come back, as [`view_lifecycle::can_come_back`]
/// decides, leaves a scratch editor for the file to replace, so the pane never
/// closes under the open.
///
/// The parked stack keeps its excerpts with their editors, folds, and
/// cursors, and each buffer only the stack opened stays open, so the next
/// changes view takes the stack as it stood. One stack parks at a time. A
/// stack parked before gives way, its editors gone at once and each buffer
/// only it opened waiting for [`pump_diff_changes_stack`] to close it.
pub(crate) fn close_diff_changes_for_open(
    ws: &mut Workspace,
    executor: &Executor,
    pane_id: PaneId,
) {
    let Some(mut state) = take_down(ws, pane_id) else {
        return;
    };
    let covered = state.park();
    if let Some(mut displaced) = ws.parked_diff_changes.replace(state) {
        dispose_excerpts(ws, displaced.drain_excerpts());
    }
    let view = covered
        .filter(|view| view_lifecycle::can_come_back(ws, view))
        .unwrap_or_else(|| view_lifecycle::scratch_editor_view(ws, executor.clone()));
    if let View::Editor(editor_id) = view
        && let Some(editor) = ws.editors.get_mut(editor_id)
    {
        editor.mode = "normal".to_string();
        editor.pinned = false;
    }
    ws.panes.pane_mut(pane_id).view = view;
    tracing::info!(target: "stoat::review", "changes view parked for a file open");
}

/// Move the focus of the focused changes view to the excerpt that shows
/// `buffer_id`, and answer whether the view shows that buffer in a folded
/// excerpt.
///
/// The move places no cursor and pushes no jump. The caller places the cursor
/// through [`crate::app::focused_editor_mut`], which then answers that excerpt's
/// editor. A file folded to its header opens, since the move lands on it.
pub fn focus_stack_buffer(stoat: &mut Stoat, buffer_id: BufferId) -> bool {
    let ws = stoat.active_workspace_mut();
    ws.focused_diff_changes_id()
        .is_some_and(|id| focus_buffer_in(ws, id, buffer_id))
}

/// [`focus_stack_buffer`] over changes view `id`, whether or not it has the focus.
pub fn focus_buffer_in(ws: &mut Workspace, id: DiffChangesId, buffer_id: BufferId) -> bool {
    let Workspace {
        diff_changes_views,
        editors,
        ..
    } = ws;
    let Some(state) = diff_changes_views.get_mut(id) else {
        return false;
    };
    let Some(index) = state.landing_excerpt(buffer_id) else {
        return false;
    };
    if state.excerpts[index].collapsed {
        state.excerpts[index].collapsed = false;
        layout_stack(state, editors);
    }
    if index != state.focused {
        state.focused = index;
        state.held_screen_row = None;
    }
    true
}

/// Remove the changes view that pane `pane_id` of `ws` shows, with the widen
/// it took, and answer its state.
///
/// The widen stays for a commits list that waits behind the pane or that the
/// view covers. A file that opens next puts a covered list behind itself.
///
/// `None` when the pane shows no changes view.
pub fn take_down(ws: &mut Workspace, pane_id: PaneId) -> Option<DiffChangesState> {
    let View::DiffChanges(id) = ws.panes.pane(pane_id).view else {
        return None;
    };
    let state = ws.diff_changes_views.remove(id)?;
    if !matches!(state.covered, Some(View::Commits(_))) {
        view_lifecycle::release_closed_screen_width(&mut ws.panes, pane_id);
    }
    Some(state)
}

/// The placeholder of a fold row that hides `lines` unchanged lines, which
/// names how many.
///
/// A changes view folds the lines far from every hunk, each fold from its first
/// row's first column, so the fold's placeholder holds the whole row and the row
/// stands for the lines the fold hides. The diff view paints it as a band across
/// both sides, where any other fold's placeholder trails the text of the row it
/// starts on.
pub fn fold_row_placeholder(lines: u32) -> FoldPlaceholder {
    let noun = if lines == 1 { "line" } else { "lines" };
    FoldPlaceholder::fold_row(format!("\u{22ef} {lines} {noun}"))
}

#[cfg(test)]
mod tests {
    use super::{
        DiffChangesState, ExcerptStats, ExpandDir, FoldEdge, Landing, ScopeParse, ScopePart,
        ScopeRole, conflict_starts, fold_edge, fold_excerpt, gap_fold, gaps, kept_runs,
        landing_row, reveal_rows, scope_parts,
    };
    use crate::{
        buffer::{BufferId, TextBuffer},
        cell_text::text_width,
        diff_map::{DiffHunk, DiffHunkStatus, DiffMap, TokenDetail},
        display_map::{FoldEnd, FoldScope, InlayPoint, ScopeMark},
        editor_state::EditorState,
        pane::View,
        test_fixture::diff_changes::{map_of, numbered, scope_text},
    };
    use slotmap::SlotMap;
    use std::{
        ops::Range,
        path::Path,
        sync::{Arc, RwLock},
    };
    use stoat_language::{
        LanguageRegistry, ScopeSegment, SyntaxState, parse_rope, structural_diff::TreeCache,
    };
    use stoat_scheduler::{Executor, TestScheduler};
    use stoat_text::{Point, Rope};

    /// A `status` hunk over live rows `rows` and base bytes `base`, which the
    /// tree pass narrowed to `marked_rows`.
    fn hunk(
        status: DiffHunkStatus,
        rows: Range<u32>,
        base: Range<usize>,
        marked_rows: Vec<Range<u32>>,
    ) -> DiffHunk {
        DiffHunk {
            status,
            unstaged_lines: Vec::new(),
            marked_rows,
            relocated_rows: Vec::new(),
            buffer_start_line: rows.start,
            buffer_line_range: rows,
            base_byte_range: base,
            anchor_range: None,
            token_detail: None,
        }
    }

    /// The counts take the live rows and the base lines each hunk marks. A move
    /// adds at the hunk it went to and removes at the hunk it left, and only a
    /// refined hunk is structural. Each base line `bN` takes three bytes.
    #[test]
    fn excerpt_stats_count_both_sides_of_every_hunk() {
        let base: String = (0..10).map(|line| format!("b{line}\n")).collect();
        let map = DiffMap::from_hunks(
            [
                hunk(DiffHunkStatus::Added, 0..4, 0..0, Vec::new()),
                hunk(
                    DiffHunkStatus::Modified,
                    4..6,
                    3..11,
                    std::iter::once(4..5).collect(),
                ),
                hunk(DiffHunkStatus::Modified, 6..7, 15..17, Vec::new()),
                hunk(DiffHunkStatus::Deleted, 8..8, 18..20, Vec::new()),
                hunk(DiffHunkStatus::Moved, 9..10, 24..26, Vec::new()),
                hunk(DiffHunkStatus::Moved, 12..12, 21..26, Vec::new()),
            ],
            Some(Arc::new(base)),
        );

        assert_eq!(
            ExcerptStats::of(&map),
            ExcerptStats {
                added: 8,
                removed: 7,
                hunks: 6,
                structural: 1
            },
        );
    }

    /// A hunk keeps three rows each side, a run held at the buffer's ends, and
    /// two runs that touch merge into one. A deletion keeps the row it sits on.
    #[test]
    fn kept_runs_widen_each_hunk_and_merge_where_they_touch() {
        let base = numbered(30);
        let text = base
            .replace("\n2\n", "\nTWO\n")
            .replace("\n9\n", "\nNINE\n")
            .replace("\n20\n", "\n")
            .replace("\n30\n", "\nTHIRTY\n");
        // TWO sits on row 1, NINE on row 8, the deletion of 20 before row 19,
        // and THIRTY on row 28. The buffer has 30 rows, the empty last one
        // included.
        assert_eq!(
            kept_runs(&map_of(&base, &text), 30, None),
            [0..12, 16..23, 25..30],
        );
    }

    /// The cursor's row keeps three rows each side as a hunk does, alone where
    /// it sits apart from every hunk and merged where its run touches one.
    #[test]
    fn kept_runs_keep_the_cursor_row_with_its_context() {
        let base = numbered(60);
        let map = map_of(&base, &base.replace("\n41\n", "\nFORTY-ONE\n"));
        let runs = |cursor| {
            kept_runs(&map, 61, Some(cursor))
                .into_iter()
                .map(|run| (run.start, run.end))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            [runs(10), runs(36)],
            [vec![(7, 14), (37, 44)], vec![(33, 44)]],
            "the runs as start and end rows, for a cursor apart from the hunk and one touching it",
        );
    }

    /// A file with no base keeps every row, with a cursor or without, since
    /// all of it is the change.
    #[test]
    fn kept_runs_keep_every_row_of_a_file_with_no_base() {
        let runs = |map: &DiffMap, line_count, cursor| -> Vec<(u32, u32)> {
            kept_runs(map, line_count, cursor)
                .into_iter()
                .map(|run| (run.start, run.end))
                .collect()
        };
        let long = map_of("", &numbered(64));
        assert_eq!(
            [
                runs(&long, 65, None),
                runs(&long, 65, Some(40)),
                runs(&map_of("", &numbered(5)), 6, None),
            ],
            [vec![(0, 65)], vec![(0, 65)], vec![(0, 6)]],
            "the runs as start and end rows",
        );
    }

    /// A refined modified hunk keeps each marked run and its last live row,
    /// each with its context, and leaves out the unmarked rows between them.
    #[test]
    fn a_refined_modified_hunk_keeps_its_marked_runs_and_its_last_row() {
        let map = |marked_rows: Vec<Range<u32>>| {
            DiffMap::from_hunks(
                [DiffHunk {
                    status: DiffHunkStatus::Modified,
                    unstaged_lines: Vec::new(),
                    marked_rows,
                    relocated_rows: Vec::new(),
                    buffer_start_line: 10,
                    buffer_line_range: 10..60,
                    base_byte_range: 0..0,
                    anchor_range: None,
                    token_detail: Some(Arc::new(TokenDetail {
                        buffer_spans: Vec::new(),
                        base_spans: Vec::new(),
                        tree: false,
                    })),
                }],
                None,
            )
        };
        assert_eq!(
            [
                kept_runs(&map(vec![10..12, 58..60]), 80, None),
                kept_runs(&map(std::iter::once(10..12).collect()), 80, None),
            ],
            [vec![7..15, 55..63], vec![7..15, 56..63]],
        );
    }

    /// The gaps are every row no run holds, at the top, between runs, and at
    /// the bottom.
    #[test]
    fn gaps_are_the_rows_between_and_around_the_runs() {
        let every_row = |line_count: u32| 0..line_count;
        assert_eq!(
            [
                gaps(&[2..5, 8..9], 12),
                gaps(&[every_row(12)], 12),
                gaps(&[], 3)
            ],
            [vec![0..2, 5..8, 9..12], vec![], vec![every_row(3)]],
        );
    }

    /// A gap folds from the start of its first row under a fold row's
    /// placeholder, which counts the gap's lines without the empty row after
    /// the final newline. That row alone folds from the end of the row above
    /// under an empty placeholder, and so does an empty file's one row.
    #[test]
    fn a_gap_folds_from_its_first_row_under_a_count_of_its_lines() {
        let rope = Rope::from("one\ntwo\nthree\nfour\n");
        let fold = |rope: &Rope, gap: Range<u32>| {
            let (range, placeholder) = gap_fold(rope, gap);
            (
                range,
                placeholder.text.to_string(),
                placeholder.is_fold_row(),
            )
        };
        let lines = |n: &str| format!("\u{22ef} {n}");

        assert_eq!(
            [
                fold(&rope, 1..3),
                fold(&rope, 0..1),
                fold(&rope, 2..5),
                fold(&rope, 4..5),
                fold(&Rope::from(""), 0..1),
            ],
            [
                (
                    Point::new(1, 0)..Point::new(2, 5),
                    lines("2") + " lines",
                    true
                ),
                (
                    Point::new(0, 0)..Point::new(0, 3),
                    lines("1") + " line",
                    true
                ),
                (
                    Point::new(2, 0)..Point::new(4, 0),
                    lines("2") + " lines",
                    true
                ),
                (Point::new(3, 4)..Point::new(4, 0), String::new(), false),
                (Point::new(0, 0)..Point::new(0, 0), String::new(), false),
            ],
        );
    }

    /// A fold between two hunks opens from the edge an expand asks for. The
    /// fold above the first hunk only grows up, the fold below the last only
    /// grows down, and a fold of ten lines or fewer opens whole.
    #[test]
    fn a_fold_opens_from_the_edge_its_place_allows() {
        let edges = |gap: Range<u32>, lines| {
            [ExpandDir::Up, ExpandDir::Down, ExpandDir::All]
                .map(|dir| fold_edge(&gap, lines, 61, dir))
        };
        assert_eq!(
            [
                edges(24..37, 13),
                edges(0..37, 37),
                edges(44..61, 16),
                edges(30..40, 10)
            ],
            [
                [FoldEdge::Bottom, FoldEdge::Top, FoldEdge::Whole],
                [FoldEdge::Bottom, FoldEdge::Bottom, FoldEdge::Whole],
                [FoldEdge::Top, FoldEdge::Top, FoldEdge::Whole],
                [FoldEdge::Whole; 3],
            ],
        );
    }

    /// A top reveal takes a fold's first ten rows, a bottom reveal its last
    /// ten, and a whole reveal the fold.
    #[test]
    fn a_reveal_takes_ten_rows_from_its_edge() {
        assert_eq!(
            [FoldEdge::Top, FoldEdge::Bottom, FoldEdge::Whole].map(|edge| reveal_rows(
                &(6..30),
                24,
                edge
            )),
            [6..16, 20..30, 6..30],
        );
    }

    /// A gap inside a refined hunk takes a fold row that counts its lines, as a
    /// gap of unchanged rows does.
    ///
    /// Rows 10 to 49 form one hunk, marked at rows 10 and 11 and at 40 and 41,
    /// so the gaps at rows 15 to 36 and at row 45 lie inside it.
    #[test]
    fn a_gap_inside_a_refined_hunk_takes_a_fold_row() {
        let text: String = (1..=60).map(|n| format!("{n}\n")).collect();
        let map = DiffMap::from_hunks(
            [DiffHunk {
                status: DiffHunkStatus::Modified,
                unstaged_lines: Vec::new(),
                marked_rows: vec![10..12, 40..42],
                relocated_rows: Vec::new(),
                buffer_start_line: 10,
                buffer_line_range: 10..50,
                base_byte_range: 0..0,
                anchor_range: None,
                token_detail: None,
            }],
            None,
        );
        let executor = Executor::new(Arc::new(TestScheduler::new()));
        let mut buffer = TextBuffer::with_text(BufferId::new(0), &text);
        buffer.diff_map = Some(map);
        let shared = Arc::new(RwLock::new(buffer));
        let mut editor = EditorState::new(BufferId::new(0), shared, executor, crate::test_notify());
        fold_excerpt(&mut editor, None, &[], &mut None, None, false);

        let snapshot = editor.display_map.snapshot();
        let folds = snapshot.fold_snapshot();
        let inlays = folds.inlay_snapshot();
        let held: Vec<(Point, String)> = folds
            .folds_in_range(InlayPoint::default()..folds.to_inlay_point(folds.max_point()))
            .into_iter()
            .map(|fold| {
                (
                    inlays.to_buffer_point(fold.range.start),
                    fold.placeholder.text.to_string(),
                )
            })
            .collect();
        let count = |lines: &str| format!("\u{22ef} {lines}");
        assert_eq!(
            held,
            [
                (Point::new(0, 0), count("7 lines")),
                (Point::new(15, 0), count("22 lines")),
                (Point::new(45, 0), count("1 line")),
                (Point::new(53, 0), count("7 lines")),
            ],
        );
    }

    const SCOPED: &str = "\
impl Theme {
    fn panel(&self) -> u32 {
        let a = 1;
        let b = 2;
        let c = 3;
        a + b + c
    }
}

// one
// two
// three
fn palette_title() -> u32 {
    1
}
fn hint_width() -> u32 {
    2
}
// four
// five
// six
// seven
";

    /// Each fold row takes the Scope of the change below it. A method's edited
    /// row names the method and its impl, a hunk across two functions names
    /// both, and the fold after the last hunk names the end of the file.
    #[test]
    fn each_fold_row_takes_the_scope_of_the_change_below_it() {
        let modified = |rows: Range<u32>| DiffHunk {
            status: DiffHunkStatus::Modified,
            unstaged_lines: Vec::new(),
            marked_rows: Vec::new(),
            relocated_rows: Vec::new(),
            buffer_start_line: rows.start,
            buffer_line_range: rows,
            base_byte_range: 0..0,
            anchor_range: None,
            token_detail: None,
        };
        let map = DiffMap::from_hunks([modified(5..6), modified(13..17)], None);
        assert_eq!(
            rust_fold_scopes(SCOPED, map),
            [
                (0, "impl Theme \u{203a} fn panel"),
                (9, "fn palette_title + fn hint_width"),
                (20, "end of file"),
            ]
            .map(|(row, text)| (row, text.to_string())),
        );
    }

    /// A hunk that adds a whole function marks it with `+`. A hunk that removes
    /// a whole struct marks it with `U+2212` and names it from the base text,
    /// and a hunk that renames a function names it by its old and new names.
    #[test]
    fn a_whole_added_removed_or_renamed_item_takes_its_mark() {
        let around = |middle: &str| {
            format!(
                "fn first() -> u32 {{\n    1\n}}\n// a\n// b\n// c\n// d\n{middle}// e\n// f\n// g\n// h\n"
            )
        };
        let first_fold = |base: &str, text: &str| {
            rust_fold_scopes(text, map_of(base, text))
                .into_iter()
                .next()
        };
        let renamed = |name: &str| around(&format!("fn {name}() -> u32 {{\n    2\n}}\n"));
        assert_eq!(
            [
                first_fold(&around(""), &around("fn panel_role() -> u32 {\n    3\n}\n")),
                first_fold(
                    &around("struct OldPanel {\n    width: u32,\n}\n"),
                    &around("")
                ),
                first_fold(&renamed("modal_box"), &renamed("modal_frame")),
            ],
            [
                "+ fn panel_role",
                "\u{2212} struct OldPanel",
                "fn modal_box \u{2192} modal_frame",
            ]
            .map(|text| Some((0, text.to_string()))),
        );
    }

    /// Each fold row's first buffer row and Scope text after a cut of `text`
    /// under `map`, with `text` parsed as Rust.
    fn rust_fold_scopes(text: &str, map: DiffMap) -> Vec<(u32, String)> {
        let executor = Executor::new(Arc::new(TestScheduler::new()));
        let mut buffer = TextBuffer::with_text(BufferId::new(0), text);
        buffer.diff_map = Some(map);
        let shared = Arc::new(RwLock::new(buffer));
        let mut editor = EditorState::new(BufferId::new(0), shared, executor, crate::test_notify());

        let rope = Rope::from(text);
        let language = LanguageRegistry::standard()
            .for_path(Path::new("a.rs"))
            .expect("the rust language");
        let parse = ScopeParse {
            syntax: SyntaxState {
                tree: parse_rope(&language, &rope, None).expect("a parse"),
                version: editor.display_map.buffer_snapshot().version(),
                rope_snapshot: rope,
            },
            language,
            cache: TreeCache::default(),
        };
        fold_excerpt(&mut editor, None, &[], &mut None, Some(&parse), true);

        let snapshot = editor.display_map.snapshot();
        let folds = snapshot.fold_snapshot();
        let inlays = folds.inlay_snapshot();
        folds
            .folds_in_range(InlayPoint::default()..folds.to_inlay_point(folds.max_point()))
            .into_iter()
            .filter(|fold| fold.placeholder.is_fold_row())
            .map(|fold| {
                (
                    inlays.to_buffer_point(fold.range.start).row,
                    fold.placeholder
                        .scope
                        .as_deref()
                        .map(scope_text)
                        .unwrap_or_default(),
                )
            })
            .collect()
    }

    /// A chain too wide for its room drops items from its middle for one
    /// ellipsis, the outermost item last, and keeps the innermost. A wide glyph
    /// counts its cells. Nothing shows where even the innermost does not fit or
    /// where a Scope names no item. Each end of a file reads as its label.
    #[test]
    fn a_scope_drops_middle_items_until_it_fits() {
        let item = |keyword: &str, name: &str| ScopeSegment {
            keyword: Some(keyword.to_string()),
            name: name.to_string(),
            item_range: 0..0,
            name_range: 0..0,
        };
        let scope = |segments: Vec<ScopeSegment>, end| FoldScope {
            segments,
            split: None,
            end,
            mark: ScopeMark::None,
        };
        let chain = scope(
            vec![item("mod", "a"), item("impl", "B"), item("fn", "c")],
            FoldEnd::None,
        );
        let wide = scope(
            vec![item("mod", "\u{65e5}\u{672c}"), item("fn", "c")],
            FoldEnd::None,
        );
        let fit = |scope: &FoldScope, cells: usize| -> String {
            scope_parts(scope, cells, text_width)
                .iter()
                .map(|part| part.text.as_str())
                .collect()
        };
        let label = |end| scope_parts(&scope(Vec::new(), end), usize::MAX, text_width);

        assert_eq!(
            (
                [
                    fit(&chain, 21),
                    fit(&chain, 20),
                    fit(&chain, 15),
                    fit(&chain, 7),
                    fit(&wide, 15),
                    fit(&wide, 14),
                    fit(&scope(Vec::new(), FoldEnd::None), 21),
                ],
                [FoldEnd::EndOfFile, FoldEnd::Unchanged].map(label),
            ),
            (
                [
                    "mod a \u{203a} impl B \u{203a} fn c",
                    "mod a \u{203a} \u{2026} \u{203a} fn c",
                    "\u{2026} \u{203a} fn c",
                    "",
                    "mod \u{65e5}\u{672c} \u{203a} fn c",
                    "\u{2026} \u{203a} fn c",
                    "",
                ]
                .map(String::from),
                [
                    vec![ScopePart::new("end of file", ScopeRole::Separator)],
                    vec![ScopePart::new("content unchanged", ScopeRole::Separator)],
                ],
            ),
        );
    }

    /// A shown row stays, a hidden row moves to the next run below, and a
    /// row below every run moves to the first run.
    #[test]
    fn a_landing_on_a_hidden_row_moves_to_a_shown_one() {
        let kept = [2..5, 8..9];
        assert_eq!(
            [3, 0, 6, 10].map(|row| landing_row(&kept, row)),
            [3, 2, 8, 2]
        );
    }

    /// The scroll moves the least distance that shows the row, and stays for a
    /// row already in view or for a viewport of no rows.
    #[test]
    fn ensure_row_visible_scrolls_the_least_distance() {
        let scrolled = |row, rows| {
            let mut state = DiffChangesState {
                scroll: 5,
                ..DiffChangesState::default()
            };
            state.ensure_row_visible(&mut SlotMap::with_key(), row, rows);
            state.scroll
        };
        assert_eq!(
            [
                scrolled(2, 4),
                scrolled(9, 4),
                scrolled(8, 4),
                scrolled(9, 0)
            ],
            [2, 6, 5, 5],
        );
    }

    /// A row opens a conflict block when it starts with seven `<` and a space
    /// or the row's end. A longer run of `<`, an indented marker, and a marker
    /// with another character after it open none. A marker on the last row
    /// counts with no newline after it.
    #[test]
    fn conflict_starts_reads_marker_lines_alone() {
        let count = |text: &str| conflict_starts(&Rope::from(text));
        assert_eq!(
            [
                count("<<<<<<< HEAD\nx\n"),
                count("x\n<<<<<<<\n"),
                count("<<<<<<<< HEAD\n"),
                count("  <<<<<<< HEAD\n"),
                count("<<<<<<<x\n"),
                count("<<<<<<< a\n<<<<<<<"),
            ],
            [1, 1, 0, 0, 0, 2],
        );
    }

    /// A parked stack answers the view it covered and keeps no landing, held
    /// row, pad rows, or diff to return to.
    #[test]
    fn a_parked_stack_keeps_no_landing_hold_or_pad_rows() {
        let shell = View::Label("shell".into());
        let mut state = DiffChangesState {
            covered: Some(shell.clone()),
            covered_diff: true,
            pending_landing: Some(Landing {
                buffer_id: BufferId::new(1),
                rel_path: "a.txt".to_string(),
                row: 3,
                column: 0,
                screen_row: Some(2),
            }),
            held_screen_row: Some(4),
            lead_rows: 2,
            tail_rows: 3,
            ..Default::default()
        };
        let covered = state.park();

        assert_eq!(
            (
                covered,
                state.covered,
                state.covered_diff,
                state.pending_landing,
                state.held_screen_row,
                state.lead_rows,
                state.tail_rows,
            ),
            (Some(shell), None, false, None, None, 0, 0),
        );
    }
}
