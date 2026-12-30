use crate::{
    app::{self, Stoat},
    buffer::{BufferId, SharedBuffer},
    conflict_session::{ConflictFrame, ConflictLayout, ConflictViewState},
    diff_changes::RevealFlash,
    diff_map::GutterMark,
    display_map::{
        CachedHighlightEndpoints, CreaseId, DisplayMap, DisplayPoint, DisplaySnapshot, PreviewText,
    },
    editor_view,
    line_marks::{LineMarks, MarkLayer},
    minimap::density::Density,
    multi_buffer::{MultiBuffer, ShownRange},
    selection::SelectionsCollection,
    structured::{self, ListTailFold, ParseFacts, ViewFormat},
    table::{HeadRows, TableLayout},
};
use ratatui::{layout::Rect, style::Color};
use serde::{Deserialize, Serialize};
use slotmap::new_key_type;
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};
use stoat_config::WrapMode;
use stoat_scheduler::Executor;
use stoat_text::{Anchor, Bias, Rope, Selection};
use stoat_widgets::gutter::{GutterLine, GutterRow};
use tokio::sync::Notify;

new_key_type! { pub struct EditorId; }

/// Which scroll glide, if any, is easing an editor's `scroll_offset` toward its
/// `scroll_row` target.
///
/// The two glides ease at different rates. A keyboard page motion jumps to a
/// distant target and closes it quickly. A wheel report nudges the target a few
/// rows and eases slower, so a stream of reports at wheel rates overlaps into
/// continuous motion instead of pulsing.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum ScrollGlide {
    None,
    Page,
    Wheel,
}

/// The text position pinned to a row of an editor's text area while the
/// display rows change under it.
///
/// A reload pins one, so the rows that the old and the new file share keep
/// their screen rows. A followed reload moves the cursor to the changed line.
/// In a diff view the hold keeps that line on its row instead. A diff whose rows
/// push the cursor's line out of the view pins that line. These holds end at the
/// reader's next input.
///
/// A paint that fits the text to another wrap width or to fewer rows pins one
/// too, so the line that the reader is on stays on the screen. So does the paint
/// after an edit from elsewhere. Such a hold ends with the first paint after
/// which no rewrap runs.
///
/// So does a paint that lands a jump while a rewrap runs. That hold makes the
/// landing again over the rows that the rewrap brings.
///
/// A session saves the place of each view as such a hold, because it can come
/// back in a window of another size. A prompt notes the place of the view that
/// it opens over as one, because the rows can move until the prompt is left.
///
/// Each paint resolves [`Self::anchor`] to a display row and scrolls so that
/// row sits on [`Self::screen_row`]. The reload edit, a rewrap, and a diff map
/// that lands later each move the anchor's display row, and the paint after
/// each one scrolls to match. The hold ends when another writer moved the
/// scroll from where the last paint left it.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ViewHold {
    /// The text to keep, or `None` for the primary cursor.
    pub(crate) anchor: Option<Anchor>,
    pub(crate) screen_row: u32,
    /// Whether the view shows the top of the file, so that a hold on the first
    /// line lets it down as far as the rows above it need.
    ///
    /// The lines that a diff shows as removed above that line come in when the
    /// diff lands. No cursor goes to them, so a view that keeps the line on its
    /// row hides them.
    pub(crate) keeps_top: bool,
    /// The width that the rows were wrapped at when [`Self::screen_row`] was
    /// read.
    pub(crate) wrap_width: Option<u32>,
    /// The rows that the view had when [`Self::screen_row`] was read.
    ///
    /// The screen row can lie past the end of a lower view, which then shows
    /// the text above its bottom margin.
    pub(crate) rows: u32,
    /// Whether the text keeps its row in a view of any size, even with blank
    /// rows under the last line.
    ///
    /// A preview has it, because the first paint is what gives the preview its
    /// size. No session saves a preview.
    #[serde(skip)]
    pub(crate) floats: bool,
    /// The view as the last paint left it, `None` before the first one.
    ///
    /// A session leaves it out, because it counts the rewraps of one run.
    #[serde(skip)]
    pub rested: Option<ViewRest>,
    /// The landing that brought the view here, to make again over the rows that
    /// a rewrap brings.
    ///
    /// A jump to a range frames all of its lines, which take other rows by
    /// then. One line on its row would not keep the rest of them in the view.
    ///
    /// The landing counts for as long as the view stands on [`Self::rested`]. A
    /// session saves its jump in [`EditorStateSnapshot::pending_landing`].
    #[serde(skip)]
    pub(crate) landing: Option<ViewLanding>,
}

/// What a view stood on when its hold was last read, which tells whether the
/// reader moved it since.
#[derive(Debug, Clone, Copy)]
pub struct ViewRest {
    pub(crate) scroll_row: u32,
    /// The tail and the head of the primary selection.
    ///
    /// The selection keeps both anchors over an edit from elsewhere, even one
    /// that deletes their text. An input that deletes the selection lands a
    /// cursor with others.
    pub(crate) selection: (Anchor, Anchor),
    /// The caret of the primary cursor.
    pub(crate) cursor: Anchor,
    /// How many rewraps had landed. [`Self::scroll_row`] counts other rows after
    /// the next one.
    pub(crate) landed_rewraps: u64,
}

/// All that a paint lands in one editor, the held row ahead of the jump.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ViewLanding {
    /// See [`EditorState::held_screen_row`].
    pub(crate) held_screen_row: Option<u32>,
    pub(crate) jump: Option<PendingLanding>,
}

/// The text that a view showed after its last paint or input, and where it
/// stood.
///
/// No edit moves [`EditorState::scroll_row`], so lines that come or go above a
/// view move the text under it. The paint after an edit from elsewhere looks the
/// noted lines up in the edited text and puts them back on their rows.
///
/// See also:
/// - [`editor_view::note_text`], which takes the note.
/// - [`editor_view::hold_over_fit`], which goes by it.
#[derive(Clone)]
pub(crate) struct TextSeat {
    pub(crate) text: Rope,
    /// The buffer version of [`Self::text`].
    pub(crate) version: u64,
    /// The undo step that [`Self::text`] stands at, per
    /// [`revision`](crate::multi_buffer::MultiBufferSnapshot::revision).
    pub(crate) revision: usize,
    /// What holds the view in place over that text.
    ///
    /// A move that [`editor_view::keep_note`] runs brings [`ViewHold::rested`]
    /// up, so any other move is the reader's.
    pub(crate) hold: ViewHold,
    /// The line that the view keeps on its row and its first line, each as an
    /// offset in [`Self::text`] and a row of the view.
    pub(crate) lines: [(usize, u32); 2],
    pub(crate) scrolloff: u32,
}

/// The landing that the next paint gives a jump into an editor with no painted
/// view.
///
/// One field carries every landing, so a later center can never inherit the
/// row or the block of an earlier landing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PendingLanding {
    /// Land as [`land_jump`](crate::editor_view::land_jump) does, centering a
    /// cursor outside the `scrolloff` band.
    Center { scrolloff: u32 },
    /// Put the cursor's row on `screen_row` of the text area, as
    /// [`land_jump_on_row`](crate::editor_view::land_jump_on_row) does.
    Row { screen_row: u32, scrolloff: u32 },
    /// Put the cursor's row on the middle row of the text area, also when the
    /// view shows it on another row.
    Middle,
    /// Frame the text from `start` to `end`, as
    /// [`frame_jump_on_block`](crate::editor_view::frame_jump_on_block) does.
    ///
    /// The ends are anchors, because the editor can wait behind another view
    /// while its buffer changes.
    Block {
        start: Anchor,
        end: Anchor,
        scrolloff: u32,
    },
}

/// A status-bar filename and the inputs it was rendered from.
///
/// All three form the key. The buffer can be renamed under the editor, and the
/// workspace root or home can move without the buffer changing at all.
pub struct StatusFilename {
    pub path: Option<PathBuf>,
    pub workspace_root: PathBuf,
    pub home: Option<PathBuf>,
    pub rendered: String,
}

/// Cached gutter geometry for one set of drawn-gutter inputs, in three layers.
///
/// The geometry layer holds the folded gutter lines, digit width, per-row
/// diff marks, and fold arrows. Rebuilding it is the expensive half, costing a
/// block-tree query per visible row and an anchor resolve over every diff hunk
/// in the file. [`Self::geometry_key`] guards it and hashes only what those
/// collections read, namely the viewport window and the buffer, fold, diff,
/// and severity versions.
///
/// The lines layer is the rich component lines, guarded by [`Self::lines_key`]
/// over the geometry key plus the two inputs only the lines read, the
/// relative-numbering cursor line and the resolved colors baked into them.
/// Keeping it separate matters because relative numbering is the default, so
/// every vertical cursor move changes the line inputs while leaving the
/// geometry identical, and the cheap layer rebuilds alone.
///
/// The scene layer is the APC frame those lines encode to, guarded by
/// [`Self::scene_key`] over the lines key plus the rect and colors the encoding
/// reads. It exists because the frame is rebuilt every repaint and then thrown
/// away unchanged by the scene's own flush comparison, so a pane that repaints
/// for a reason the gutter does not share re-encodes four commands a row for
/// nothing.
///
/// `lines_key` is `None` while the lines are unbuilt, which is both a fresh
/// geometry and the whole of fallback mode, where nothing paints from them.
/// `scene_key` is `None` under the same conditions, and on a dead scene, which
/// drops every append and so records an empty frame.
pub struct GutterGeometryCache {
    pub geometry_key: u64,
    pub folded: Vec<GutterRow>,
    pub width_digits: u16,
    pub marks: BTreeMap<u32, GutterMark>,
    /// The fold arrow of each shown 0-based row a fold range starts on,
    /// `true` while the range is open. Empty for a gutter with no fold lane.
    pub fold_arrows: BTreeMap<u32, bool>,
    pub lines_key: Option<u64>,
    pub lines: Vec<GutterLine>,
    pub scene_key: Option<u64>,
    pub scene_bytes: Vec<u8>,
}

/// The APC frame a status bar last emitted, held so an unchanged repaint
/// splices it instead of encoding it again.
///
/// The bar is re-encoded every frame and then discarded unchanged by the
/// scene's own flush comparison, so a pane that repaints for a reason the bar
/// does not share pays a text run per segment for nothing.
///
/// `key` is `None` while nothing is recorded, which covers a bar that has only
/// ever taken the cell fallback. A frame is recorded only under a live scene,
/// since a dead one drops the appends and records nothing.
///
/// Only the editor pane's bar has somewhere to keep one. The overlay bar and
/// the tab bar are drawn from state no editor owns, so they encode every frame.
#[derive(Default)]
pub struct StatusSceneCache {
    pub key: Option<u64>,
    pub bytes: Vec<u8>,
}

pub struct EditorState {
    pub buffer_id: BufferId,
    /// This editor's input mode (`normal`, `insert`, `select`, ...). Held
    /// per-editor, so a primary mode survives focus moving to another pane and
    /// back, rather than living in one global slot shared by every pane. An
    /// unpinned chord mode ends when focus leaves, because a pane without
    /// focus takes no keys.
    pub mode: String,
    /// Whether [`Self::mode`] is held until a pure mode switch releases it.
    ///
    /// A chord such as goto or git binds keys that act and then return to
    /// normal. While this is set that return is dropped, so the chord's keys
    /// repeat until Escape. The mode name itself is untouched, so the mode
    /// segment reads as the unpinned chord does, and the bottom-right `pinned`
    /// badge is what marks the hold.
    pub(crate) pinned: bool,
    /// The primary mode the chord in [`Self::mode`] opened from, or `None`
    /// outside a chord.
    ///
    /// One chord menu, such as space, serves every primary mode under one mode
    /// name, so the name does not tell an arm which mode opened it. An arm with
    /// select-mode behavior, such as the space clipboard paste, reads this
    /// instead. A direct write of a primary mode to [`Self::mode`] leaves it
    /// stale, so a reader checks that the mode is a chord first.
    pub(crate) chord_origin: Option<&'static str>,
    pub display_map: DisplayMap,
    pub scroll_row: u32,
    /// Sub-row part of the wheel scroll target, which the glide eases
    /// [`Self::scroll_offset`] toward as `scroll_row as f32 + scroll_frac`.
    ///
    /// Only wheel travel produces one. Every other writer of
    /// [`Self::scroll_row`] clears it, so a keyboard motion, a jump, a picker,
    /// and a session restore all land on the row grid. A nonzero value is what
    /// makes the rest unaligned, which the terminal holds as a composite rather
    /// than handing back to its cell grid.
    pub scroll_frac: f32,
    /// Fractional top row for inertial scroll. [`Self::scroll_row`] stays
    /// equal to `scroll_offset.floor()` and drives the integer-row render and
    /// pool paths. The fraction carries sub-row glide between animation frames.
    pub scroll_offset: f32,
    /// Which glide, if any, is easing `scroll_offset` toward the `scroll_row`
    /// target. The animation tick eases the offset up and clears this to
    /// [`ScrollGlide::None`] on settle, and the pool emit trusts the fractional
    /// offset while a glide is active so it reaches the terminal. Transient, not
    /// persisted.
    pub scroll_glide: ScrollGlide,
    /// Whether the cursor still has to follow the last wheel move into the view.
    ///
    /// A wheel glide leaves the cursor on its line until it slows, and
    /// [`editor_view::rehome_cursor`] then brings it along once. A press or a drag
    /// in the meantime puts the cursor into the view itself and clears this, so
    /// the rest of the glide leaves it under the pointer.
    ///
    /// Counts for a [`ScrollGlide::Wheel`] only. A jump or a press on the minimap
    /// takes the view over from the wheel and leaves this set. Transient, not
    /// persisted.
    pub follow_deferred: bool,
    /// The cursor's line that the pooled relative-number gutters last counted
    /// from.
    ///
    /// A diff view's pages take its 1-based buffer line. Any other page takes
    /// the count of lines that show above it, since the lines a fold or a hidden
    /// run closes take no step of `j` or `k`.
    ///
    /// Under relative numbering the pooled pages' content version folds in the
    /// cursor's line, but a wheel glide's cursor-follow drags that line every
    /// tick. Holding this value steady while [`Self::scroll_glide`] is active
    /// keeps the content version stable so the buffered window does not refill
    /// per dragged row. The settle emit refreshes it. Transient, not persisted.
    pub pool_current_line: Option<u32>,
    /// The 1-based cursor buffer line that a pooled page's Blame Column last
    /// selected its commit from, in any numbering mode, with the cursor's
    /// display row under `line:column` numbering.
    ///
    /// The pages fill that line behind their text, or that row alone where
    /// the row is set, since each row then carries a label of its own.
    ///
    /// Held through a wheel glide as [`Self::pool_current_line`] is, so the
    /// dragged cursor does not move the selection or the fill and redecorate
    /// the window per row. `None` for an editor whose pane holds no focus.
    /// Transient, not persisted.
    pub pool_cursor_line: Option<(u32, Option<u32>)>,
    /// The display row that the focused cursor had in the last pooled frame.
    ///
    /// The terminal eases every move of the view, also one that arms no
    /// [`Self::scroll_glide`]. A view that moves while the cursor keeps this
    /// row takes the cursor along with its line. A view that follows the cursor
    /// to another row does not. Transient, not persisted.
    pub pool_cursor_row: Option<u32>,
    /// A reload's seat placed the view with the text under it, so the terminal
    /// takes the next scroll target with no ease. The emit drops the pane's
    /// pool when that target moved and declares it again on the target.
    ///
    /// At a rest between two rows the terminal shows the live grid on whole
    /// rows until the declared pool's pages fill, a shift below one row for
    /// the frames of one fill, which is the price of no ease. Transient, not
    /// persisted.
    pub pool_swap: bool,
    /// Last-rendered viewport height in rows. Page-motion handlers read
    /// this to compute scroll distance without taking a dependency on
    /// the render pipeline's layout `Rect`. `None` until the editor has
    /// been rendered at least once; handlers fall back to a default.
    pub viewport_rows: Option<u32>,
    /// The row of the text area that the next paint puts the primary cursor's
    /// row on, once it fits the display to the width.
    ///
    /// A layout flip sets it, so the line under the cursor stays on the screen
    /// row it held in the layout the flip left. Transient, not persisted.
    pub held_screen_row: Option<u32>,
    /// The landing that the next paint gives a jump, once it fits the display
    /// to the width.
    ///
    /// A jump into an editor with no painted view sets it, so the landing is
    /// measured against the rows the editor paints rather than a default
    /// height.
    ///
    /// A session saves it, because the session can end while the editor still
    /// waits behind another view. The scroll row says nothing of the jump then.
    pub pending_landing: Option<PendingLanding>,
    /// The text a reload keeps on a row of the text area until the reader
    /// next acts. Transient, not persisted.
    pub view_hold: Option<ViewHold>,
    /// The text that a diff view last showed, and the row of the text area it
    /// stood on. This is the cursor, or the first line of a view that does not
    /// show its cursor.
    ///
    /// [`editor_view::note_seat`] notes it, and so does the switch to or from
    /// a diff view. The paint after a diff moved its rows reads it, per
    /// [`editor_view::hold_over_fit`] and [`editor_view::keep_cursor_line`].
    /// Transient, not persisted.
    pub diff_seat: Option<ViewHold>,
    /// The text that the view keeps on its row over the fit of a paint.
    ///
    /// [`hold_over_fit`](editor_view::hold_over_fit) takes it ahead of each
    /// paint of a pane. It outlives the paint only while a rewrap runs, because
    /// the rows move once more when that lands. An input that comes ahead of the
    /// landing takes it too, per
    /// [`settle_fit_hold`](editor_view::settle_fit_hold).
    ///
    /// A restored editor starts with the place that the session saved for it. A
    /// prompt that is left gives the place that the view had as it opened. A
    /// preview starts with the line that it is opened for, per
    /// [`hold_line`](editor_view::hold_line).
    pub(crate) fit_hold: Option<ViewHold>,
    /// The texts that the view showed since the reader last moved it, for the
    /// paint after an edit from elsewhere. The last one is what it shows.
    ///
    /// Each undo step has at most one, the last text of the step, because that is
    /// the text that an undo or a redo goes to.
    ///
    /// Empty ahead of the first paint and for a diff view. Transient, not
    /// persisted.
    pub(crate) text_seats: Vec<TextSeat>,
    /// The view as the first paint of a pane found it, `None` ahead of that
    /// paint and for an editor that no pane paints.
    ///
    /// A long text gets its wrapping only after that paint, and the scroll row
    /// of a session that saved no place counts the wrapped rows. So a view that
    /// still stands there has no place to hold. Transient, not persisted.
    pub(crate) first_rest: Option<ViewRest>,
    /// Whether the last paint showed the diff view.
    ///
    /// The first paint of a diff view settles whether its changed lines pair up,
    /// so the rows ahead of it are not the ones that the reader gets to see.
    /// Transient, not persisted.
    pub(crate) painted_diff: bool,
    /// Per-editor soft-wrap override, toggled by `ToggleWrap`. `Some` forces this
    /// editor's wrap mode regardless of the global `editor.wrap` setting; `None`
    /// follows the setting. Transient, not persisted.
    pub wrap_override: Option<WrapMode>,
    /// When set, `render_editor` paints this editor as a side-by-side diff: the
    /// right column is the normal syntax-highlighted buffer and the left column
    /// shows the base text (the index, or the installed base) via the buffer's
    /// diff map. The buffer stays the real editable buffer, so input handling
    /// is unchanged. Set through [`Self::set_diff_view`], which also flips the
    /// display map's deleted-block splicing.
    pub diff_view: bool,
    /// When set, this editor is the swapped-in center of the three-way conflict
    /// resolve view, carrying the render cache the three-column renderer paints
    /// from. The backing conflict session on the workspace holds the source of
    /// truth. The editor stays a normal editable buffer on the merged text, so
    /// `view_predicate` reports "conflict" for keymap scoping.
    ///
    /// Behind an [`Arc`] so every pooled page fill takes a handle rather than
    /// a copy of the aligned rows.
    pub conflict_view: Option<Arc<ConflictViewState>>,
    /// What the last frame handed the conflict view's painter, which the painter
    /// reads beside [`Self::conflict_view`].
    pub conflict_frame: ConflictFrame,
    pub selections: SelectionsCollection,
    /// Per-editor cursor for cycling through ambiguous move sources.
    /// `(hunk_line, source_index)` identifies which source the user is
    /// currently focused on; `None` means no active move navigation.
    /// Reset whenever the editor's cursor moves off the owning hunk.
    pub move_source_cursor: Option<(u32, usize)>,
    /// Stack of selection sets that `expand_selection` walked up from.
    /// `shrink_selection` pops the top to descend back. Cleared when an
    /// expand finds the selection drifted off [`Self::expansion_tip`],
    /// indicating the user wandered off the chain.
    ///
    /// Whole sets rather than one range, since every selection expands on its
    /// own and a shrink has to put all of them back.
    pub expansion_history: Vec<Arc<[Selection<Anchor>]>>,
    /// Byte ranges the most recent expand or shrink set the selections to.
    /// `expand` compares the current selections against these to detect chain
    /// breakage and clear the history. Transient, not persisted.
    ///
    /// Resolved offsets rather than anchors, which is what makes an edit
    /// between two expands read as the chain break it is.
    pub expansion_tip: Option<Vec<std::ops::Range<usize>>>,
    /// Cached visible syntax-highlight endpoints, keyed by buffer version,
    /// highlight identity, and visible byte range. Lets `render_editor` reuse
    /// resolved endpoints across repaints that change none of those. Transient
    /// render state, not persisted.
    pub highlight_endpoint_cache: Option<CachedHighlightEndpoints>,
    /// Cached per-row state for the diff and conflict bodies, keyed by the
    /// buffer, display-map and diff versions and the painted window. Spares
    /// those loops a block-tree descent and a hunk-tree seek per row per frame.
    /// Transient render state, not persisted.
    pub diff_row_cache: Option<crate::diff_rows::DiffRowCache>,
    /// The status bar's rendered filename, with the path, workspace root and
    /// home it was rendered from.
    ///
    /// Rendering it walks the path and allocates, and the bar re-derives its
    /// segments for every pane on every repaint, so the same string would
    /// otherwise be rebuilt per pane per frame for a name that changes only when
    /// the buffer or the workspace does. Transient render state, not persisted.
    pub status_filename: Option<StatusFilename>,
    /// The visible rows carrying a diagnostic, for the gutter painted with line
    /// numbers off.
    ///
    /// Deriving it resolves every visible display row down the layer stack to a
    /// buffer row, which the line-numbers-on gutter already caches and this one
    /// repeated per row per frame. Transient render state, not persisted.
    pub diagnostic_rows_cache: Option<crate::diagnostic_spans::DiagnosticRowsCache>,
    /// Ids of the LSP inlay-hint inlays currently spliced into this editor's
    /// display map. Kept so a refresh can remove the prior hints before adding
    /// the new set. Transient render state, not persisted.
    pub hint_inlay_ids: Vec<crate::display_map::InlayId>,
    /// Cached diagnostic gutter severity map, keyed by the diagnostic-set
    /// version. Transient render state, not persisted.
    pub gutter_severity_cache: Option<crate::diagnostic_spans::GutterSeverityCache>,
    /// Cached gutter geometry (folded lines, digit width, and diff marks) and
    /// the rich component lines built from it, each keyed by the inputs it
    /// reads. Lets an unchanged repaint reuse the collections instead of
    /// rebuilding them every frame, and a cursor move rebuild only the lines.
    /// Transient render state, not persisted.
    pub gutter_geometry_cache: Option<GutterGeometryCache>,
    /// The APC frame the status row of this editor's pane last emitted, keyed
    /// by the segments and rect it was built from, so an unchanged
    /// repaint splices the frame instead of encoding it again. Transient render
    /// state, not persisted.
    pub status_scene_cache: StatusSceneCache,
    /// Diagnostic spans resolved to byte offsets, keyed by the diagnostic-set
    /// and buffer versions, so the per-frame render paths reuse one resolution.
    /// Transient render state, not persisted.
    pub diagnostic_span_cache: Option<crate::diagnostic_spans::DiagnosticSpanCache>,
    /// Collections the diagnostic paint refills every frame, retained so it
    /// reuses their capacity instead of allocating a pair per pane per frame.
    /// Holds nothing between frames. Transient render state, not persisted.
    pub diagnostic_paint_scratch: crate::diagnostic_spans::DiagnosticPaintScratch,
    /// The cursor inputs of the last paint's end-of-line diagnostic messages,
    /// or `None` after a paint that printed none.
    ///
    /// Only the paint knows whether the pane painted as focused and whether
    /// the popover drew, so a pooled page prints from this record what the
    /// live grid printed. Transient render state, not persisted.
    pub eol_cursor: Option<crate::diagnostic_spans::EolCursor>,
    /// Cells the last render reserved on the left for the line numbers or the
    /// diagnostic gutter, so click-to-offset subtracts the inset that moved
    /// the text rect.
    ///
    /// A picker preview records its number column here, so the pool that
    /// glides the preview pages the same column. Transient render state
    /// written by `render_editor` and the preview's paint, not persisted.
    pub gutter_width: u16,
    /// The left and right edges of the fold-arrow lane the last paint drew in
    /// the gutter, or `None` after a paint that drew none.
    ///
    /// The edges are sixteenths of a cell from the left of the pane's area,
    /// and a press takes the arrow of its row when the middle of its cell
    /// falls between them. Under px the lane runs from the line number's
    /// right edge to the rule, and in cells it is the arrow's own cell.
    /// Transient render state, not persisted.
    pub fold_arrow_lane: Option<std::ops::Range<u32>>,
    /// The gutter digit count the changes view stack this editor is an excerpt
    /// of shares, so the text column lines up down the stack. `None` for an
    /// editor that sizes its diff gutter from its own buffer.
    pub stack_gutter_digits: Option<u16>,
    /// The marks on the rows the expands of a changes view opened in this
    /// excerpt editor, each until its fade ends. Empty for any other editor.
    /// Transient render state, not persisted.
    pub reveal_flashes: Vec<RevealFlash>,
    /// Screen rect of the right-edge minimap strip the last render reserved,
    /// so pointer handlers can map a click inside it back to a buffer line.
    ///
    /// `None` whenever the strip is absent, meaning the minimap is disabled or
    /// the pane is too narrow to inset. Transient render state written by
    /// `render_editor`, not persisted.
    pub minimap_rect: Option<Rect>,
    /// The fold of the strip that the last minimap sync built, `None` while each
    /// strip row is one buffer line.
    ///
    /// The thumb and a click on the strip read it, since under a fold the strip
    /// holds rows of bands and the terminal scrolls it in those rows.
    pub minimap_density: Option<Density>,
    /// Cells the last render painted buffer text into, so a question about
    /// where an offset sits on screen reads the paint's own geometry instead
    /// of repeating its insets.
    ///
    /// In a plain editor this is the pane content area minus the gutter and
    /// the minimap strip. A diff view records its right text column, and a
    /// conflict view records its center text column. `None` before the first
    /// render and after a render that painted no rows. Transient render state
    /// written by `render_editor`, not persisted.
    pub text_rect: Option<Rect>,
    /// The cell rows at the foot of the pane's content area that the last
    /// paint kept from the text for the chrome under it, such as the Commit
    /// Context tray, or the boxed note under a hosted query's text and the
    /// count of the records it skipped, and 0 for a pane with none. Transient
    /// render state, not persisted.
    pub foot_rows: u16,
    /// The rows of the list that scrolls inside [`Self::foot_rows`], the
    /// Commit Context tray's commit window, and 0 for a pane with none.
    /// Transient render state, not persisted.
    pub foot_list_rows: u16,
    /// The logical px of chrome and its pad at the head of the pane's content
    /// area that the last paint kept from the text, such as the header strip
    /// of a data file shown as Text, and 0 on the cell path or for a pane with
    /// none.
    ///
    /// The head of a hosted query counts with the box under it that says which
    /// step holds back the rows of a scan.
    ///
    /// The text starts on the first cell edge at or below this, which
    /// [`Self::head_rows`] counts. Transient render state, not persisted.
    pub head_px: u16,
    /// The cell rows that the chrome of [`Self::head_px`] takes at the head of
    /// the pane's content area, on the cell path too. Transient render state,
    /// not persisted.
    pub head_rows: u16,
    /// The words of the view switch that the last paint drew on the header
    /// strip of a structured file's Structured Text, each with the layout of
    /// the summary table it shows and the left and right edges a press takes
    /// it between, the right one past its last.
    ///
    /// The edges are sixteenths of a cell from the left of the pane's area.
    /// Under px a word takes its box, and in cells the word and a blank each
    /// side, so the blank between two words is in both and the first takes a
    /// press there. Empty for a pane that draws no switch. Transient render
    /// state, not persisted.
    pub head_hits: Vec<(TableLayout, u32, u32)>,
    /// The rows that the last paint gave the head of the query hosted over the
    /// text, which a press on the head reads, or `None` while the head rows
    /// hold a header strip or nothing.
    ///
    /// The paint keeps them on the editor, not the table, since a layout of
    /// Text or a pane too short for the head draws the text with no head while
    /// the table still hosts its query. Transient render state, not persisted.
    pub query_head: Option<HeadRows>,
    /// The logical px from the top of the last head row down to the top of
    /// the first text row that the last paint asked the terminal to draw, and
    /// 0 where the rows keep their cells.
    ///
    /// A [`Self::head_px`] that ends between two cell edges leaves the text up
    /// to a cell under the head. A terminal that draws risen rows sets them
    /// this far under the last head row instead, and the pane's pool region
    /// starts its pages there too. Transient render state, not persisted.
    pub text_inset: u8,
    /// Whether the last paint showed the buffer as a data file, as Structured
    /// Text or as Text under its header strip or the head of a hosted query.
    ///
    /// Such an editor fills its cursor line from `ui.cursorline.data` in place
    /// of `ui.cursorline`, in the live paint and on its pooled pages. False
    /// before the first paint. Transient render state, not persisted.
    pub data_chrome: bool,
    /// The buffer lines, from 0, that another paint fills after the editor's,
    /// each run of them with its fill.
    ///
    /// A query's lines take the tints of their chips this way. stoatty draws a
    /// line number over the cells in an opaque box, so the gutter, which paints
    /// first, needs the fill that comes under it. A line takes the first entry
    /// that holds it. Transient render state, not persisted.
    pub line_fills: Vec<(std::ops::Range<u32>, Color)>,
    /// The facts of the last document the structured store parsed from the
    /// editor's buffer, which the header strip of Structured Text reads.
    ///
    /// `None` before the first document lands and while no view reads the
    /// buffer. Transient state, not persisted.
    pub parse: Option<Arc<ParseFacts>>,
    /// The path of the innermost value that holds the byte under the cursor,
    /// such as `$[1].status`, which the status row of Structured Text reads
    /// before the position.
    ///
    /// It comes with the buffer version and the cursor's byte offset it was
    /// read at. The structured store reads it again when either moves, from
    /// the last document once that document is of the buffer's version, so
    /// while the parse of an edit is out the editor keeps the path it holds.
    /// `None` before a document of the buffer's text lands and while the
    /// buffer does not show in Data View. Transient state, not persisted.
    ///
    /// It stays `None` over a text that a hosted query gives in place of its
    /// file's. The pane goes by the name of that file, where the path would read
    /// as a place in the file.
    ///
    /// The fourth element says whether the value lies three or more levels
    /// inside the first value of its line, where the line's text buries the
    /// path, so the cursor line notes the path at its end.
    pub data_path: Option<(u64, usize, String, bool)>,
    /// The creases the structured store made from the fold ranges of the last
    /// document parsed from the editor's buffer, with a hash of the ranges they
    /// were made from.
    ///
    /// They stand while the buffer shows in Data View, and a document whose
    /// ranges hash the same leaves them in place. Transient state, not
    /// persisted.
    pub(crate) data_creases: (u64, Vec<CreaseId>),
    /// The layout the structured store drew over the editor's text in View
    /// Format, or `None` while the editor shows its text as written, as a diff
    /// view does.
    ///
    /// Transient state, not persisted.
    pub(crate) view_format: Option<ViewFormat>,
    /// The notes the editor draws over the notes of its document in Data View.
    ///
    /// In View Format they note the buffer's unsaved edits, over grounds on
    /// their tokens, where the gutter's git and dirty marks cannot tell the
    /// rows of one real line apart. A minified text that the reader chose to
    /// show as written notes that it opens in View Format by default.
    ///
    /// `None` while neither holds. Transient state, not persisted.
    pub view_marks: Option<Arc<MarkLayer>>,
    /// The marks of the last sort or format of the editor's buffer, with the
    /// words the status row reads for it, such as `sorted $.editor · 4 lines
    /// moved`.
    ///
    /// A sort's layer signs the text the sort wrote and notes each entry
    /// whose comma it changed. A format's layer notes the file's line counts
    /// before and after on its first line. The layer describes the text that
    /// edit left, so it stands while the buffer's version is the layer's
    /// stamp and the buffer shows in Data View. Transient state, not
    /// persisted.
    pub style_marks: Option<(Arc<MarkLayer>, String)>,
    /// The marks of the query hosted over the editor's text, which stand
    /// while the query's last run reshapes the text or previews a `set`.
    ///
    /// The layer's notes count the reshaped array's records and give its
    /// sort on the array's opening line, and give each kept record's path on
    /// its opening line, in place of the document's notes there. Its grounds
    /// mark the values the query's filters test.
    ///
    /// Over a preview the notes say what each written line was and why a record
    /// between two writes is not matched, in place of the document's warnings
    /// too.
    ///
    /// Over the text of a query's result the notes count the source records
    /// behind each of its records. Over the text that its `into` would write each
    /// line has the sign of a written one. Transient state, not persisted.
    pub query_marks: Option<Arc<MarkLayer>>,
    /// What each record of a query's result notes while the cursor is on it, such
    /// as `↵ 412 source records`, in the order of the records, `None` for a
    /// record that has no source records to count, such as one of a `join`.
    ///
    /// The record at index `n` stands on line `n + 1` of the text, and
    /// [`cursor_note`](crate::structured::cursor_note) reads the entry of the
    /// cursor's line. Empty over any other text. Transient state, not
    /// persisted.
    pub record_notes: Vec<Option<String>>,
    /// The ground of the value that the Value Menu open over the editor's
    /// text acts on, which stands while the menu is open. Transient state,
    /// not persisted.
    pub pick_marks: Option<Arc<MarkLayer>>,
    /// The opening bracket of the object that `s` of the open data menu would
    /// put in order, which the editor notes at the end of that line.
    ///
    /// The structured store aims it while this editor holds the focus in the
    /// data menu over a JSON or RON buffer it may write, shown in Data View,
    /// once a document of the buffer's text as it stands has landed. `None`
    /// at any other time. Transient state, not persisted.
    pub sort_target: Option<Anchor>,
    /// The unsaved edits of the editor's buffer that the status row of its
    /// Structured Text counts, as the buffer version they were counted at,
    /// the spans a save would change, and the bytes those spans change.
    ///
    /// A span changes the longer of its saved and its present length. `None`
    /// while the buffer does not show in Data View. Transient state, not
    /// persisted.
    pub save_delta: Option<(u64, usize, usize)>,
    /// The lists of the editor's buffer whose tails stand folded past their
    /// first items, in document order.
    ///
    /// The structured store folds the tail of each list of more than 200
    /// items when a document first lands in the editor, and drops a record
    /// once its fold is gone. A diff view holds none, since a folded tail could
    /// hide a change. Transient state, not persisted.
    pub list_tails: Vec<ListTailFold>,
    /// Whether the structured store gave the editor the folds that long lists
    /// open with, so a later document leaves their tails as the reader has
    /// them.
    ///
    /// A diff view and a turn away from Data View open those folds and clear
    /// this, so the lists fold once either is over. Transient state, not
    /// persisted.
    pub(crate) tails_settled: bool,
    /// The notes the editor draws after the ends of its lines, such as the
    /// size of each container of a structured file in Data View.
    ///
    /// `None` while no source notes the buffer. Transient state, not
    /// persisted.
    pub marks: Option<Arc<LineMarks>>,
    /// Where a conflict view's MergeGrid placed its columns in the last
    /// render, which the status row splits its runs under.
    ///
    /// `None` before the first render and after a render that drew no grid,
    /// such as a plain editor's or the cell layout a terminal with no live
    /// scene gets. Transient render state written by `render_editor`, not
    /// persisted.
    pub conflict_layout: Option<ConflictLayout>,
    /// Absolute terminal cell `(col, row)` the last render reserved for this
    /// editor's primary cursor, so the terminal can position its own cursor
    /// there instead of the render painting a styled grid cell.
    ///
    /// Recorded only when the render had a scene to delegate the cursor to.
    /// `None` when not focused, off-screen, or rendered without one, as an
    /// input view or dock is, where the cursor is painted into the buffer
    /// instead. Transient render state, not persisted.
    pub cursor_screen_cell: Option<(u16, u16)>,
    /// The base column's cell beside the primary cursor in a two-column diff
    /// view, which the pane outlines as the ghost cursor.
    ///
    /// `None` when the paint was not focused, or when the cursor's row shows
    /// no base line, as an added row does. Transient render state, not
    /// persisted.
    pub ghost_cursor_cell: Option<(u16, u16)>,
}

/// Snapshot of an [`EditorState`] suitable for workspace save/load.
///
/// Its anchors survive restore because [`crate::buffer::TextBuffer`] replays
/// its op log on load, reassigning the same sequential timestamps.
/// `display_map` is omitted, because it rebuilds from the restored buffer.
#[derive(Debug, Serialize, Deserialize)]
pub struct EditorStateSnapshot {
    pub(crate) buffer_id: BufferId,
    pub(crate) scroll_row: u32,
    pub(crate) selections: SelectionsCollection,
    pub(crate) move_source_cursor: Option<(u32, usize)>,
    /// The landing of a jump that was still to be made when the session was
    /// saved, because no paint had shown it or a rewrap was to move its rows.
    /// `None` on files that predate the field.
    #[serde(default)]
    pub(crate) pending_landing: Option<PendingLanding>,
    /// The place of the view, for a window of another size, in which
    /// [`Self::scroll_row`] counts other rows. `None` for a view that no paint
    /// has shown, and on files that predate the field.
    #[serde(default)]
    pub(crate) seat: Option<ViewHold>,
}

impl EditorStateSnapshot {
    /// Every anchor into the buffer's text, in the order [`Self::reanchor`]
    /// visits them.
    pub(crate) fn anchors(&self) -> impl Iterator<Item = &Anchor> {
        let block = match &self.pending_landing {
            Some(PendingLanding::Block { start, end, .. }) => Some([start, end]),
            _ => None,
        };
        let seat = self.seat.as_ref().and_then(|seat| seat.anchor.as_ref());
        self.selections
            .anchors()
            .chain(block.into_iter().flatten())
            .chain(seat)
    }

    /// Rewrite every anchor into the buffer's text through `remap`, for the
    /// reason that [`SelectionsCollection::reanchor`] rewrites a selection's.
    pub(crate) fn reanchor(&mut self, mut remap: impl FnMut(&Anchor) -> Anchor) {
        self.selections.reanchor(&mut remap);

        if let Some(PendingLanding::Block { start, end, .. }) = &mut self.pending_landing {
            *start = remap(start);
            *end = remap(end);
        }
        if let Some(anchor) = self.seat.as_mut().and_then(|seat| seat.anchor.as_mut()) {
            *anchor = remap(anchor);
        }
    }
}

impl EditorState {
    pub fn new(
        buffer_id: BufferId,
        buffer: SharedBuffer,
        executor: Executor,
        redraw: Arc<Notify>,
    ) -> Self {
        let multi_buffer = MultiBuffer::singleton(buffer);
        let mut selections = SelectionsCollection::new();
        selections.seed_cursor(&multi_buffer.snapshot());
        Self {
            buffer_id,
            mode: "normal".into(),
            pinned: false,
            chord_origin: None,
            display_map: DisplayMap::new(multi_buffer, executor, redraw),
            scroll_row: 0,
            scroll_frac: 0.0,
            scroll_offset: 0.0,
            scroll_glide: ScrollGlide::None,
            follow_deferred: false,
            pool_current_line: None,
            pool_cursor_line: None,
            pool_cursor_row: None,
            pool_swap: false,
            viewport_rows: None,
            held_screen_row: None,
            pending_landing: None,
            view_hold: None,
            diff_seat: None,
            fit_hold: None,
            text_seats: Vec::new(),
            first_rest: None,
            painted_diff: false,
            wrap_override: None,
            diff_view: false,
            conflict_view: None,
            conflict_frame: ConflictFrame::default(),
            selections,
            move_source_cursor: None,
            expansion_history: Vec::new(),
            expansion_tip: None,
            highlight_endpoint_cache: None,
            diff_row_cache: None,
            status_filename: None,
            diagnostic_rows_cache: None,
            hint_inlay_ids: Vec::new(),
            gutter_severity_cache: None,
            gutter_geometry_cache: None,
            status_scene_cache: Default::default(),
            diagnostic_span_cache: None,
            diagnostic_paint_scratch: Default::default(),
            eol_cursor: None,
            gutter_width: 0,
            fold_arrow_lane: None,
            stack_gutter_digits: None,
            reveal_flashes: Vec::new(),
            minimap_rect: None,
            minimap_density: None,
            text_rect: None,
            foot_rows: 0,
            foot_list_rows: 0,
            head_px: 0,
            head_rows: 0,
            head_hits: Vec::new(),
            query_head: None,
            text_inset: 0,
            data_chrome: false,
            line_fills: Vec::new(),
            parse: None,
            data_path: None,
            data_creases: (0, Vec::new()),
            view_format: None,
            view_marks: None,
            style_marks: None,
            query_marks: None,
            record_notes: Vec::new(),
            pick_marks: None,
            sort_target: None,
            save_delta: None,
            list_tails: Vec::new(),
            tails_settled: false,
            marks: None,
            conflict_layout: None,
            cursor_screen_cell: None,
            ghost_cursor_cell: None,
        }
    }

    /// Hold the pinned chord that `from` holds, or keep this editor's own mode
    /// when `from` holds none.
    ///
    /// A pane that hands its keys from `from` to this editor calls this, so a
    /// chord the user still holds survives. Every other mode of `from` stays
    /// behind, since it belongs to the text it was entered on.
    ///
    /// [`Self::pinned`] is what marks a mode as pinned. A user config that still
    /// ships `*_pin` mode blocks marks it by name instead, which
    /// [`app::is_pinned_mode`] answers for.
    pub(crate) fn carry_pinned_chord(&mut self, from: &EditorState) {
        if from.pinned || app::is_pinned_mode(&from.mode) {
            self.mode = from.mode.clone();
            self.pinned = from.pinned;
            self.chord_origin = from.chord_origin;
        }
    }

    /// Toggle the side-by-side diff view. Enabling it also turns on the display
    /// map's deleted-block splicing, so the base text of removed and modified
    /// hunks aligns as block rows in the left column. Disabling it turns the
    /// splicing back off.
    ///
    /// Enabling it shows the whole buffer again first, since the diff view
    /// lays its rows out against whole-file rows. View Format's layout goes too,
    /// since a base line has none, and the folded tails of long lists open,
    /// since each could hide a change. Both come back once the view is off.
    pub fn set_diff_view(&mut self, on: bool) {
        if on != self.diff_view {
            editor_view::note_seat(self);
        }
        if on {
            self.clear_shown_ranges();
            structured::remove_layout(self);
            structured::open_tails(self);
            self.tails_settled = false;
        }
        self.diff_view = on;
        self.display_map.set_show_deleted_blocks(on);
    }

    /// Show only `ranges` of the buffer, joined in list order, and answer
    /// whether the editor took them.
    ///
    /// A diff view or a conflict view refuses ranges and changes nothing, since
    /// both lay their rows out against whole-file rows. The ranges are
    /// transient, so a workspace save keeps none of them.
    ///
    /// The next paint keeps the primary cursor on the screen row it held. Every
    /// selection then stands inside one shown range, so a cursor on a row the
    /// ranges hide moves to the nearest shown point, which is the start of the
    /// next shown range in file order, else the end of the previous one.
    ///
    /// A label above the first range does not push a view at the top of the text
    /// down by its own row, so the label stays in view.
    ///
    /// Ranges that only go on under the last one that shows move no row the reader sees, so
    /// the view stays as it is, also with a glide on its way.
    ///
    /// See also:
    /// - [`DisplayMap::set_shown_ranges`] for how the ranges join and follow edits.
    /// - [`Self::confine_selections`] for where each selection lands.
    pub fn set_shown_ranges(
        &mut self,
        ranges: Vec<ShownRange>,
        tail_label: Option<Arc<str>>,
    ) -> bool {
        if self.diff_view || self.conflict_view.is_some() {
            return false;
        }

        let shown = self.display_map.snapshot();
        let screen_row = self.cursor_screen_row();
        let leads = self.scroll_row == 0
            && ranges
                .first()
                .is_some_and(|range| range.label_above.is_some());
        self.display_map.set_shown_ranges(ranges, tail_label);
        if goes_on_under(&shown, &self.display_map.snapshot()) {
            self.drop_shown_caches();
            return true;
        }
        self.settle_shown_change(screen_row);

        if leads && editor_view::cursor_display_row(self) == screen_row + 1 {
            self.held_screen_row = Some(screen_row + 1);
        }
        true
    }

    /// Show the whole buffer again.
    ///
    /// The next paint keeps the primary cursor on the screen row it held. An
    /// editor showing no ranges is left as it is, so a diff view turned on over
    /// a plain editor leaves its scroll to the landing of the diff.
    pub fn clear_shown_ranges(&mut self) {
        if !self.display_map.shows_ranges() {
            return;
        }

        let screen_row = self.cursor_screen_row();
        self.display_map.clear_shown_ranges();
        self.settle_shown_change(screen_row);
    }

    /// Show the text beside each range of `previews` in place of the bytes the
    /// range holds, and take back the values previewed before.
    ///
    /// Each text is a value a `set` will write, and holds no line break, as
    /// [`DisplayMap::set_value_previews`] asks. The buffer keeps its bytes, and a
    /// cursor on a previewed value draws on the text's first cell, as on any fold.
    /// An empty list shows every value as the file holds it.
    pub fn set_value_previews(&mut self, previews: Vec<(std::ops::Range<usize>, PreviewText)>) {
        self.display_map.set_value_previews(previews);
    }

    /// The row of the text area the primary cursor sits on, 0 for a cursor
    /// above the view and past the last row for one below it.
    pub(crate) fn cursor_screen_row(&mut self) -> u32 {
        editor_view::cursor_display_row(self).saturating_sub(self.scroll_row)
    }

    /// Fit the selections and the view to rows a shown-range change laid out
    /// again, holding the primary cursor on `screen_row` for the next paint.
    ///
    /// The scroll lands as a swap, so no glide or wheel fraction carries over
    /// onto rows the change moved.
    fn settle_shown_change(&mut self, screen_row: u32) {
        self.confine_selections(None);
        self.held_screen_row = Some(screen_row);
        self.scroll_frac = 0.0;
        self.scroll_glide = ScrollGlide::None;
        self.pool_swap = true;
        self.drop_shown_caches();
    }

    /// Free the builds of the rows that a shown-range change replaced.
    ///
    /// The two caches would miss on the next paint anyway, since both keys carry the
    /// display map's settings generation.
    fn drop_shown_caches(&mut self) {
        self.highlight_endpoint_cache = None;
        self.gutter_geometry_cache = None;
    }

    /// Whether the editor's minimap strip holds one row per display row,
    /// rather than one per buffer line.
    ///
    /// A diff view's strip follows the base rows its display splices in, and a
    /// conflict view's strip follows its merged column. Both sync through
    /// [`sync_diff_view_strip`](crate::minimap::diff_view::sync_diff_view_strip),
    /// so the strip's thumb and a press on it count display rows too.
    pub fn display_row_strip(&self) -> bool {
        self.diff_view || self.conflict_view.is_some()
    }

    /// Whether the editor folds its text by the structure of a parsed data
    /// document, which its gutter shows in a fold-arrow lane.
    ///
    /// True while the editor holds creases made from the fold ranges of the
    /// last document parsed from its buffer.
    pub fn has_data_folds(&self) -> bool {
        !self.data_creases.1.is_empty()
    }

    /// Whether the editor draws its text in View Format, the layout of the
    /// last document parsed from its buffer.
    ///
    /// It follows what the editor draws rather than the reader's choice. A
    /// toggle takes effect at the structured store's next pump, once a
    /// document has landed.
    pub fn view_formatted(&self) -> bool {
        self.view_format.is_some()
    }

    /// The mark layers the editor draws over the marks of its document, such
    /// as the notes of its buffer's unsaved edits in View Format, the marks
    /// of its last sort or format, the marks of the query hosted over its
    /// text, and the ground of the value its Value Menu acts on, in the order
    /// they lay their notes and grounds.
    pub fn mark_layers(&self) -> Vec<&MarkLayer> {
        self.layer_handles().map(Arc::as_ref).collect()
    }

    /// The layers of [`Self::mark_layers`] as shared handles, for a paint
    /// that holds them past its borrow of the editor, such as a page drawn
    /// off the run loop.
    pub fn shared_mark_layers(&self) -> Vec<Arc<MarkLayer>> {
        self.layer_handles().cloned().collect()
    }

    fn layer_handles(&self) -> impl Iterator<Item = &Arc<MarkLayer>> {
        let style = self.style_marks.iter().map(|(layer, _)| layer);
        self.view_marks
            .iter()
            .chain(style)
            .chain(self.query_marks.iter())
            .chain(self.pick_marks.iter())
    }

    pub(crate) fn snapshot(&mut self) -> EditorStateSnapshot {
        let seat = editor_view::saved_seat(self);
        EditorStateSnapshot {
            seat,
            buffer_id: self.buffer_id,
            scroll_row: self.scroll_row,
            selections: self.selections.clone(),
            move_source_cursor: self.move_source_cursor,
            pending_landing: self.pending_landing.or_else(|| seat?.landing?.jump),
        }
    }

    pub(crate) fn restore(
        snap: EditorStateSnapshot,
        buffer: SharedBuffer,
        executor: Executor,
        redraw: Arc<Notify>,
    ) -> Self {
        let mut state = Self::new(snap.buffer_id, buffer, executor, redraw);
        state.scroll_row = snap.scroll_row;
        state.selections = snap.selections;
        state.move_source_cursor = snap.move_source_cursor;
        state.pending_landing = snap.pending_landing;
        if let Some(seat) = snap.seat {
            editor_view::restore_seat(&mut state, seat);
        }
        state
    }
}

/// Whether each range that `before` shows stands in `after` too, on the display rows that it
/// had, so that whatever else `after` shows is under the last of them.
fn goes_on_under(before: &DisplaySnapshot, after: &DisplaySnapshot) -> bool {
    let count = before.shown_slot_count();
    if after.shown_slot_count() < count {
        return false;
    }

    let last_row = |snapshot: &DisplaySnapshot| {
        let start = snapshot.shown_slot_range(count - 1).start;
        let point = snapshot.buffer_snapshot().rope().offset_to_point(start);
        snapshot.buffer_to_display(point).row
    };
    let stands = |slot| before.shown_slot_range(slot) == after.shown_slot_range(slot);
    (0..count).all(stands) && last_row(before) == last_row(after)
}

/// The text of the primary selection of `editor`, or `None` for a collapsed
/// selection or an editor that the workspace does not hold.
pub fn selection_text(stoat: &mut Stoat, editor: EditorId) -> Option<String> {
    let ws = stoat.active_workspace_mut();
    let editor = ws.editors.get_mut(editor)?;
    let snapshot = editor.display_map.snapshot();
    let buf_snap = snapshot.buffer_snapshot();
    let primary = editor.selections.newest_anchor();
    let start = buf_snap.resolve_anchor(&primary.start);
    let end = buf_snap.resolve_anchor(&primary.end);
    let (lo, hi) = if start <= end {
        (start, end)
    } else {
        (end, start)
    };
    if lo == hi {
        return None;
    }
    Some(buf_snap.rope().slice(lo..hi).to_string())
}

/// Byte offset of the buffer position under the pane-content cell `(col, row)`,
/// or `None` when it maps to no buffer point.
///
/// `col`/`row` are relative to the pane's content area. `gutter_width` is the
/// column inset the gutter shifted the text by, subtracted so a cell over the
/// glyph resolves to that glyph. This is the shared screen-to-offset math both
/// mouse clicks and the diagnostic popover resolve through.
pub fn display_cell_to_offset(
    snapshot: &DisplaySnapshot,
    scroll_row: u32,
    gutter_width: u16,
    col: u16,
    row: u16,
) -> Option<usize> {
    let display_row = scroll_row + row as u32;
    let display_col = (col as u32).saturating_sub(gutter_width as u32);
    let clipped = snapshot.clip_point(DisplayPoint::new(display_row, display_col), Bias::Left);
    let buffer_pt = snapshot.display_to_buffer(clipped)?;
    Some(snapshot.buffer_snapshot().rope().point_to_offset(buffer_pt))
}
