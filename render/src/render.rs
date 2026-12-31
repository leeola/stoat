pub mod badges;
pub(crate) mod banner;
pub mod blame;
pub mod blame_card;
pub(crate) mod checkout_confirm;
pub mod chrome;
pub(crate) mod cmd_line;
pub(crate) mod code_action;
pub(crate) mod code_search;
pub mod command_palette;
pub(crate) mod commit_message;
pub mod commit_patch;
pub mod commit_picker;
pub(crate) mod commit_preview;
pub mod commit_tray;
pub mod commits;
pub mod completion;
pub mod conflict;
pub mod conflict_view;
pub mod cursor_popup;
pub(crate) mod data_diff;
pub(crate) mod data_strip;
pub(crate) mod diagnostics_picker;
pub mod diff_changes;
pub(crate) mod dock;
pub mod editor;
pub mod file_finder;
pub(crate) mod flatten_table;
pub mod float;
pub mod git_status;
pub mod help;
pub mod hints;
pub mod hover;
pub(crate) mod input_view;
pub mod job_glance;
pub mod job_list;
pub(crate) mod job_tray;
pub(crate) mod jumplist_picker;
pub(crate) mod line_marks;
pub(crate) mod location_picker;
pub mod modal_surfaces;
pub mod paint;
pub mod pane;
pub(crate) mod pane_cache;
pub(crate) mod pane_finder;
pub mod picker;
pub mod pixel_rows;
pub(crate) mod popout;
pub(crate) mod px_box;
pub(crate) mod query_finder;
pub(crate) mod query_head;
pub(crate) mod quit_all_confirm;
pub mod rebase;
pub(crate) mod rename_input;
pub mod review;
pub(crate) mod reword;
pub mod run_pane;
pub mod screen;
pub(crate) mod signature_help;
pub mod symbol_finder;
pub mod symbol_picker;
pub(crate) mod table;
pub(crate) mod table_drop;
pub(crate) mod table_name_input;
pub(crate) mod table_view;
pub mod term_pane;
#[cfg(any(test, feature = "test-support"))]
pub mod test_fixture;
pub(crate) mod text_note;
pub(crate) mod value_menu;
pub mod walkthrough;
pub(crate) mod walkthrough_picker;
pub mod workspace_picker;

use self::{commit_tray::TrayModel, review::DiffDials, undercurl::UndercurlBatch};
use crate::apc_emit;
use crossterm::{
    queue,
    style::{Attribute, Color as CrosstermColor, Colored, SetAttribute},
};
use ratatui::{
    backend::IntoCrossterm,
    buffer::{Buffer, Cell},
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::StatefulWidget,
};
use slotmap::SlotMap;
#[cfg(feature = "test-support")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    borrow::Cow,
    collections::{HashMap, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    io,
    ops::Range,
    path::{Path, PathBuf},
};
use stoat_config::{DataOpen, LineNumbers, MinimapMode, WrapMode};
use stoat_state::{
    app::{
        self, MessageKind, ModalKind, STATUS_ROW_PAD, Stoat, TAB_BAR_PAD, modal_split_share,
        modal_zoom_steps,
    },
    auto_reload::ReloadFlash,
    blame::BlameState,
    buffer::BufferId,
    buffer_registry::BufferRegistry,
    commit_list::{CommitListId, CommitListState},
    conflict_session::{self, ConflictPosition},
    data_diff::{DataDiffId, DataDiffState},
    diff_changes::{DiffChangesId, DiffChangesState},
    editor_state::{EditorId, EditorState},
    glyph_extent,
    host::git::HunkTallies,
    key_hints,
    keymap::KeymapState,
    keymap_state::{
        ActiveModal, AppFlags, Flags, FocusFlags, PANE_PICKER_MODE, PRIMARY_MODES,
        StoatKeymapState, active_modal, binding_display_desc, cursor_token, focus_flags,
        focused_pane_pinned, only_enters_primary_mode, pane_predicate,
    },
    lsp::status_servers::StatusServer,
    minimap::{
        EdgeClass, MinimapContent, SINGLE_MINIMAP_STRIP_ID, data_diff::DataDiffStrip,
        diff_view::DiffViewStrip, emit,
    },
    pane::{Divider, DockVisibility, FocusTarget, Pane, PaneId, View, float_rects},
    pane_cache::PaintMark,
    pending_chord::{
        ChordHints, FIND_HINTS, MARK_HINTS, REGISTER_HINTS, REPLACE_HINTS, SURROUND_ADD_HINTS,
        SURROUND_FROM_HINTS, TEXTOBJECT_HINTS,
    },
    rebase::{ActiveRebase, RebasePause, RebaseState},
    run::{Cmd, CmdId, RunId, RunState},
    search_state::{self, StatusPrompt},
    table::{TableId, TableState, catalog},
    term_session::{TermId, TermSession},
    toggle::{self, Toggle, ToggleStates},
    window::MAIN_WINDOW,
    workspace::{
        self, Workspace, WorkspaceId,
        diff::{self, HunkPosition, LinkedFiles, RepoStatus},
    },
};
pub(crate) use stoat_state::{
    cell_text as text, pane_cache::Hold, theme_colors::ground_surface, undercurl,
};
use stoat_widgets::{ApcScene, minimap::Minimap, popover::Popover};
use stoatty_protocol::{
    BACKDROP_PANEL_PROTOCOL, BATCHED_DECORATIONS_PROTOCOL,
    command::{Edge, PopoverChrome, ScrimCommand},
};

/// The scene lane for everything a frame draws after its split panes, such as
/// the dividers, the docks, and every overlay from a hover card to a modal.
///
/// stoatty composes lanes in ascending id order, and a panel occludes only what
/// was declared before it. An overlay therefore has to sit in a lane above
/// every pane's to cover them, and the highest id stays above any pane index.
pub const OVERLAY_LANE: u32 = u32::MAX;

/// The scene lane of every split pane's status row, which changes with every
/// cursor move while the panes stand.
///
/// Each row sits under its pane and covers none, so the lane only has to stay
/// under [`FLOAT_LANE`] and [`OVERLAY_LANE`], where a float and a card docked
/// above a row draw.
pub const STATUS_LANE: u32 = u32::MAX - 2;

/// The scene lane of every floating pane, its plate, its Island, and its
/// content.
///
/// A float covers the split panes and the status rows under its box, so its
/// lane stands above theirs, and under [`OVERLAY_LANE`], whose cards and
/// modals cover a float.
pub const FLOAT_LANE: u32 = u32::MAX - 1;

/// The opacity of the minimap's viewport thumb, eighteen percent of 255.
///
/// The thumb takes the focus accent, so a light wash marks the viewport and
/// leaves the strip's lines readable under it.
pub const MINIMAP_THUMB_ALPHA: u8 = 46;

/// The opacity of the minimap thumb's outline, ninety percent of 255.
///
/// The fill alone loses the viewport's ends against a busy strip, so a strong
/// line in the same accent states where the viewport starts and stops.
pub const MINIMAP_THUMB_OUTLINE_ALPHA: u8 = 230;

/// The chrome of a Pane Picker badge, as the Ermine board draws it.
///
/// The board sets `border-radius: 10px`, `border: 2px solid`, and `box-shadow:
/// 0 10px 24px rgba(0,0,0,0.55)`. A 24 px blur is a gaussian of sigma 12,
/// which fades over 36 px, and 0.55 of 255 is 140.
pub const BADGE_CHROME: PopoverChrome = PopoverChrome {
    corner_radius: 10,
    border_width: 2,
    shadow_offset: [0, 10],
    shadow_margin: 36,
    shadow_alpha: 140,
};

/// The text_run scale, in 256ths of a cell, of chrome text in a role.
///
/// The test build answers a full cell for every role, and so does a build with
/// the `test-support` feature once a harness calls `draw_type_at_full_cell`.
/// The test compositor draws one glyph per cell, so full-cell text keeps
/// composited geometry exact against the fallback layout the harness scans and
/// snapshots. Every other build answers the theme's scale.
///
/// The feature's switch is a flag rather than the feature itself, because a
/// workspace test run unifies the feature into the `stoat` binary it builds.
/// The flag is process-wide, since every test of a test binary draws through
/// the one-glyph-per-cell compositor, and only a harness sets it, so that
/// binary draws the theme's scales.
///
/// It is a trait here rather than a method of the theme because `cfg(test)`
/// holds only in the crate under test, and this crate's own tests draw through
/// the harness.
pub trait TypeScale {
    fn type_scale(&self, role: stoat_state::theme::TypeRole) -> u16;
}

/// Whether every role draws at a full cell, as a harness outside this crate's
/// test build asks through [`draw_type_at_full_cell`].
#[cfg(feature = "test-support")]
static FULL_CELL_TYPE: AtomicBool = AtomicBool::new(false);

/// Draw every role at a full cell for the rest of the process, as this crate's
/// test build draws it.
///
/// A harness calls this as it builds a `Stoat`, so the tests of a crate outside
/// this one see the full-cell geometry that this crate's tests see.
#[cfg(feature = "test-support")]
pub fn draw_type_at_full_cell() {
    FULL_CELL_TYPE.store(true, Ordering::Relaxed);
}

impl TypeScale for stoat_state::theme::Theme {
    fn type_scale(&self, role: stoat_state::theme::TypeRole) -> u16 {
        if cfg!(test) {
            return stoat_state::theme::FULL_CELL_SCALE;
        }
        #[cfg(feature = "test-support")]
        if FULL_CELL_TYPE.load(Ordering::Relaxed) {
            return stoat_state::theme::FULL_CELL_SCALE;
        }

        self.themed_type_scale(role)
    }
}

pub(crate) struct PaneCtx<'a> {
    pub(crate) editors: &'a mut SlotMap<EditorId, EditorState>,
    pub(crate) buffers: &'a BufferRegistry,
    pub(crate) runs: &'a mut SlotMap<RunId, RunState>,
    pub(crate) cmds: &'a SlotMap<CmdId, Cmd>,
    pub(crate) terms: &'a SlotMap<TermId, TermSession>,
    /// The terms stoatty draws as pools at the terminal font size, see
    /// [`stoat_state::workspace::Workspace::term_pool_grids`].
    pub(crate) term_pool_grids: &'a HashMap<TermId, (u16, u16)>,
    /// Every open commits list, which a [`View::Commits`] pane paints from.
    pub(crate) commit_lists: &'a mut SlotMap<CommitListId, CommitListState>,
    /// Every open changes view, which a [`View::DiffChanges`] pane paints from.
    pub(crate) diff_changes_views: &'a mut SlotMap<DiffChangesId, DiffChangesState>,
    /// Every open table view, which a [`View::Table`] pane paints from.
    pub(crate) tables: &'a mut SlotMap<TableId, TableState>,
    /// Every open data diff, which a [`View::DataDiff`] pane paints from.
    pub(crate) data_diffs: &'a mut SlotMap<DataDiffId, DataDiffState>,
}

/// The workspace state a rebase, reword, or conflict screen paints from, as
/// [`render_overlay_screen`] reads it.
///
/// The fields borrow apart from the rest of the workspace, so the frame keeps
/// its own borrows of it while a screen paints.
struct OverlayScreenState<'a> {
    rebase: Option<&'a mut RebaseState>,
    rebase_active: Option<&'a ActiveRebase>,
    editors: &'a mut SlotMap<EditorId, EditorState>,
}

/// The lookup and colors a pane needs to declare its minimap strip.
///
/// Carried on [`FrameCtx`] so a pane resolves its strip's content-store id (via
/// `(workspace, buffer)`) and the palette and thumb color stoatty paints it in,
/// without the render path reaching back into [`Stoat`].
#[derive(Clone, Copy)]
pub struct MinimapChrome<'a> {
    /// Active workspace, the first half of the
    /// [`EmitLedger::minimap_content`](stoat_state::surface::EmitLedger::minimap_content) key.
    pub(crate) workspace: WorkspaceId,
    /// Content stores this session declared, read for each strip's `content_id`.
    pub(crate) content: &'a HashMap<(WorkspaceId, BufferId), MinimapContent>,
    /// The strip of each diff view and conflict view editor, which the editor's
    /// strip shows in place of its buffer's content store.
    pub(crate) diff_view_strips: &'a HashMap<(WorkspaceId, EditorId), DiffViewStrip>,
    /// The strip of each data diff, which a data diff pane's strip and the
    /// single band over a tracked data diff show.
    pub(crate) data_diff_strips: &'a HashMap<(WorkspaceId, DataDiffId), DataDiffStrip>,
    /// Syntax-scope palette a plain editor's strip declares and its run
    /// summaries index.
    pub(crate) palette: &'a [[u8; 3]],
    /// [`Self::palette`] pre-blended toward the background at the frame's fade,
    /// for the strip of a pane that fades.
    ///
    /// Every pane that fades blends the same palette the same way, so the frame
    /// does it once rather than each pane doing it again. Aliases
    /// [`Self::palette`] when no dim applies.
    pub(crate) dimmed_palette: &'a [[u8; 3]],
    /// The content store of the active workspace's changes view strip, which
    /// every changes view pane's strip and the single band over a focused
    /// changes view show. `None` while the workspace holds no changes view.
    pub(crate) diff_changes_content: Option<u32>,
    /// The Coverage Rail the changes view strip holds beside
    /// [`Self::diff_changes_content`], `None` while the stack fits the strip.
    pub(crate) diff_changes_rail: Option<u32>,
    /// Viewport-thumb fill color, rgba.
    pub(crate) thumb: [u8; 4],
    /// Viewport-thumb outline color, rgba.
    pub(crate) thumb_border: [u8; 4],
    /// The class whose runs every strip draws as an Item Rule hairline, the
    /// class table's [`EdgeClass::Rule`].
    pub(crate) rule_class: u8,
    /// The first class whose runs every strip draws as a Change Mark, the
    /// class table's [`mark_class`](stoat_state::minimap::ClassTable::mark_class).
    /// Only the rows of a diff view's or a conflict view's strip reach it,
    /// since every other class lies under it.
    pub(crate) mark_class: u8,
    /// The ground of a Coverage Rail, rgba, the background of
    /// `ui.minimap.rail` made opaque.
    pub(crate) rail_ground: [u8; 4],
    /// The block a Coverage Rail draws over the part of the file its strip
    /// covers, rgba, the foreground of `ui.minimap.rail` made opaque.
    pub(crate) rail_cover: [u8; 4],
}

impl MinimapChrome<'_> {
    /// The content store that editor `editor_id`'s strip shows and the
    /// Coverage Rail beside it, or `None` before the store exists.
    ///
    /// A diff view's or a conflict view's strip shows the editor's display
    /// rows, with the rail its strip holds while the display does not fit. Any
    /// other editor's strip shows its buffer's lines, with the rail its
    /// buffer's store holds while the file does not fit.
    pub(crate) fn editor_strip(
        &self,
        editor_id: EditorId,
        editor: &EditorState,
    ) -> Option<(u32, Option<u32>)> {
        match editor.display_row_strip() {
            true => self
                .diff_view_strips
                .get(&(self.workspace, editor_id))
                .map(|strip| (strip.content_id(), strip.held_rail_id())),
            false => self
                .content
                .get(&(self.workspace, editor.buffer_id))
                .map(|content| (content.content_id(), content.held_rail_id())),
        }
    }

    /// The content store that data diff `id`'s strip shows, or `None` before
    /// the store exists.
    pub(crate) fn data_diff_strip(&self, id: DataDiffId) -> Option<u32> {
        self.data_diff_strips
            .get(&(self.workspace, id))
            .map(DataDiffStrip::content_id)
    }
}

/// Ambient workspace and frame state shared across render functions. Bundled
/// so individual render functions stay under the `clippy::too_many_arguments`
/// threshold; every field is a cheap borrow or `Copy`.
#[derive(Clone, Copy)]
pub struct FrameCtx<'a> {
    pub workspace_name: &'a str,
    /// Whether the tab bar takes the frame's top rows. The bar then leads with
    /// the workspace name, so a status row leaves the name out.
    pub tab_bar_shown: bool,
    /// Whether the frame paints a window's global column, whose panes take
    /// the Global Border and the `global` tag.
    ///
    /// The holder of Global Panes is no session, so a status row the frame
    /// paints leaves the session name out.
    pub global: bool,
    /// Whether the checkout banner takes the rows under the tab bar, from
    /// [`Stoat::banner_shown`].
    pub banner_shown: bool,
    /// Whether the chrome rows draw as bands, from [`Stoat::chrome_bands_on`].
    ///
    /// A band's island then reaches into the spare row the band takes.
    pub chrome_bands: bool,
    pub workspace_root: &'a Path,
    pub mode: &'a str,
    /// The app screen in the foreground, from [`stoat_state::keymap_state::view_predicate`].
    /// Drives the status-bar screen label. `None` or `Some("file")` for a plain
    /// editor with no screen over it.
    pub screen: Option<&'static str>,
    pub theme: &'a stoat_state::theme::Theme,
    /// The commits screen's dragged list share of the pane body, in
    /// [`stoat_state::picker::SHARE_SCALE`] units. `None` until the reader
    /// drags that screen's separator, which leaves the width to the renderer's
    /// own formula.
    pub commits_split: Option<u16>,
    /// The diff view's styling dials, resolved for the commit previews. Those
    /// previews paint through `:diff-files`'s own painter, so they answer the
    /// same session dials rather than carrying a second set.
    pub preview_dials: commits::PreviewDials,
    /// Whether the repository tally is owed or on the pool, so a changes view
    /// with no excerpt shows that its list builds rather than that nothing
    /// changed.
    pub diff_changes_building: bool,
    /// The gutter, severity, and diff-mark colors already resolved from
    /// [`Self::theme`], so each pane paints from them rather than re-walking
    /// the scope table for every one.
    pub chrome: &'a editor::ResolvedChrome,
    /// Mid-typing count prefix waiting on a motion (e.g. `4` between
    /// keypresses on the way to `4j`). The status bar shows it so the
    /// user knows a partial count is in flight; cleared after every
    /// action dispatch.
    pub pending_count: Option<u32>,
    /// Register an in-progress macro recording captures into, `None` when no
    /// recording runs.
    ///
    /// Recording is modal state that takes every keypress until it is toggled
    /// off, so the status bar shows it. Without the sign, a user who looks away
    /// has nothing to tell them their next edits go into a macro.
    pub recording_register: Option<char>,
    /// The buffers a command waits on, each with the name of what waits, which
    /// the status line of every pane that shows one names.
    ///
    /// A quit over such a buffer returns to the shell and ends the command, so
    /// the reader has to see the tie before the quit, not after it.
    pub held_buffers: &'a [(BufferId, String)],
    /// The `data_view.open.<ext>` setting, which decides how a data file
    /// shows when the reader has made no choice for its buffer, and so
    /// whether its pane draws the header strip of Text.
    pub data_view_open: &'a std::collections::BTreeMap<String, DataOpen>,
    /// The Commit Context tray of the open commit message, which the pane
    /// showing [`TrayModel::buffer`] draws at its foot, or `None` with no
    /// draft or before the draft's first context read lands.
    pub commit_tray: Option<&'a TrayModel>,
    /// The active workspace's reload flashes, which every editor of a listed
    /// buffer washes over its changed text.
    ///
    /// Empty for a pooled page, since the wash paints on the live grid alone.
    pub reload_flashes: &'a [ReloadFlash],
    /// Whether the detailed LSP status popout is open (pinned) above the focused
    /// pane's status bar. Drives whether the multi-row status card paints.
    pub lsp_status_open: bool,
    /// Every in-flight LSP work-done entry across servers, freshest first, painted
    /// as rows of the detailed status card when it is open.
    pub lsp_progress_entries: &'a [&'a stoat_state::lsp::progress::LspProgressEntry],
    /// Braille spinner glyph index for the [`lsp_progress`](Self::lsp_progress)
    /// popout, advanced by the frame tick so the spinner animates.
    pub spinner_phase: u8,
    /// The focused buffer's language servers, which the pinned status card
    /// lists as idle rows when no progress is in flight.
    pub lsp_servers: &'a [StatusServer],
    /// True while a background diff warm runs, driving the focused pane's
    /// transient ` <spinner> diff ` status-bar segment. False when idle.
    pub diff_warm_busy: bool,
    /// The repository's head, counts, and rebase state, which the focused
    /// pane's bar leads its staged segment with. `None` before the first diff
    /// lands and outside a repo, which drops the segment back to the focused
    /// file's own hunk counts.
    pub repo: Option<&'a RepoStatus>,
    /// The repository's tally, which names each changed file's kind. It is
    /// `None` before the first tally lands and outside a repo.
    pub tallies: Option<&'a HunkTallies>,
    /// The repository's working directory, which the tally's paths are
    /// relative to. It is `None` outside a repo.
    pub repo_root: Option<&'a Path>,
    /// The files behind the links that open files were reached through. The
    /// tally lists the file behind a link, not the path of its buffer.
    pub linked_files: &'a LinkedFiles,
    /// Where the focused diff view stands among the repo's changed files and
    /// hunks, which the focused pane's bar names in its staged segment. `None`
    /// when the focused pane shows no diff view, which is what keeps the
    /// position off a pane with no hunks to walk.
    ///
    /// The bar prints `-` for a cursor above the focused file's first hunk, the
    /// one place the walk has nothing behind it.
    pub hunk_position: Option<HunkPosition>,
    /// Where the focused conflict view's cursor stands among the file's chunks,
    /// which the focused pane's bar names on the conflict screen. `None` when
    /// the focused pane shows no conflict view.
    pub conflict_position: Option<ConflictPosition>,
    /// What the bar names the workspace's diff base, when that is not the
    /// working tree. It replaces [`Self::repo`], which describes
    /// a working tree the pane is then not showing.
    pub diff_base: Option<&'a str>,
    /// The names of the diff's left and right sides. A diff view's status row
    /// names the left one, the base, in its metrics.
    pub diff_sides: (&'a str, &'a str),
    /// The sides a paired file's diff view names, keyed by the measured path.
    ///
    /// A pane reads its file's entry ahead of [`Self::diff_sides`], since a
    /// pair holds for its own file alone and the workspace base names every
    /// other pane.
    pub pair_sides: &'a HashMap<PathBuf, (String, String)>,
    /// Label of the explicit LSP request still in flight, so the status bar
    /// shows a "lsp: {label}..." segment until the response lands. `None` when no
    /// such request is pending. See [`stoat_state::lsp::lsp_pending_label`].
    pub lsp_pending: Option<&'static str>,
    /// Freshest `window/showMessage` text. `MessageType::ERROR` paints as a
    /// wrapped popout card above the status bar. Other levels paint in the bar's
    /// right side.
    pub lsp_message: Option<(lsp_types::MessageType, &'a str)>,
    /// The transient status message ([`Stoat::pending_message`]), already
    /// checked against its TTL deadline. Painted in the focused pane's status
    /// bar just left of the diagnostics badge, in the color of
    /// [`Self::status_kind`].
    pub status_message: Option<&'a str>,
    /// The kind of [`Self::status_message`], from
    /// [`Stoat::pending_message_kind`].
    pub status_kind: MessageKind,
    /// Active labels for an in-progress `GotoWord` jump, keyed by label
    /// string with byte-offset values. Painted by the focused editor's
    /// render path; non-focused panes ignore this field.
    pub goto_word_labels: Option<&'a std::collections::BTreeMap<String, (usize, usize)>>,
    /// The status-line mode chip's label and color, resolved once for the
    /// frame by [`pane::mode_segment`].
    ///
    /// The chip shows [`Self::mode`], except while a modal with a
    /// [`Self::modal_label`] is open. It then shows the `prompt` chip, since
    /// keys go to the modal's query and not to the mode under it.
    ///
    /// Resolving it builds a `ui.statusline.{mode}` scope string to probe the
    /// theme with, which each pane otherwise repeats for a mode that is the
    /// same for all of them. The label is a per-mode override from
    /// `Settings` when one exists, so a user-defined mode shows something more
    /// meaningful than `---`.
    pub mode_label: (&'a str, Color),
    /// The name of the picker modal open over the frame, from
    /// [`ActiveModal::label`], which the focused status row shows in place of
    /// its screen label.
    ///
    /// `None` while no modal is open, and while the open modal has no name.
    pub modal_label: Option<&'static str>,
    /// Workspace-wide LSP diagnostic store. The status bar reads the
    /// focused buffer's path and paints a compact severity badge when
    /// any diagnostics are present.
    pub diagnostics: &'a stoat_state::diagnostics::DiagnosticSet,
    /// The open search, regex, selection filter or shell prompt, painted over
    /// the focused pane's status-bar left segments so the user reads the text as
    /// they type it. `None` whenever no such input is open.
    pub status_prompt: Option<&'a StatusPrompt>,
    /// The editor the terminal draws the primary cursor over this frame, which
    /// is the focused editor while no modal input holds focus. A pane whose
    /// editor is any other paints its own primary block.
    pub terminal_cursor_editor: Option<EditorId>,
    /// The rects where the terminal composites a resident grid pool over the
    /// live grid, by pool id, from [`apc_emit::composited_stacks`].
    ///
    /// A changes view whose stack paints into one of them leaves the stack's
    /// runs and bars out of the scene, since the pool's pages carry their own
    /// and the composite covers the live ones. Empty for every paint but the
    /// live frame's.
    pub composited_stacks: &'a [(u32, Rect)],
    /// How document editor panes number the gutter, resolved from
    /// `editor.line_numbers` (default [`LineNumbers::Relative`]).
    /// [`LineNumbers::Off`] keeps the diagnostic-only gutter column.
    pub line_numbers: LineNumbers,
    /// How document editor panes soft-wrap long lines, resolved from
    /// `editor.wrap` (default [`WrapMode::EditorWidth`]). Applied only to pane
    /// editors. Non-pane inputs and pickers never wrap.
    pub wrap_mode: WrapMode,
    /// The wrap column [`WrapMode::Bounded`] caps against, resolved from
    /// `editor.wrap_column` (default 80, at least 1). Ignored by the other wrap
    /// modes.
    pub wrap_column: u32,
    /// The `editor.scrolloff` padding (default 3), which a diff view keeps as
    /// blank rows past its last row when a jump lands at its end.
    pub scrolloff: u32,
    /// Fraction an unfocused pane's colors blend toward the theme background,
    /// resolved from `ui.inactive_dim` (default 0.25, clamped to `0.0..=1.0`)
    /// and the `:pane-fade` session override by [`Stoat::inactive_dim`].
    /// `0.0` disables dimming. Applied by [`crate::render::pane::render_pane`]
    /// to unfocused panes, and to the text that a hosted query holds, per
    /// [`text_fade`].
    pub inactive_dim: f32,
    /// Fraction every pane's colors blend toward the theme background while a
    /// modal dims the window behind its box, resolved by [`Stoat::modal_dim`].
    /// `0.0` while no such modal is open, and while the frame lays the modal's
    /// scrim over the window instead.
    ///
    /// See also:
    /// - [`Self::pane_dim`] for the fade one pane takes from this and [`Self::inactive_dim`].
    pub modal_dim: f32,
    /// The diff view's paint dials, resolved from the session per
    /// [`DiffDials::from_stoat`]. Read only by diff-view panes.
    pub diff_dials: DiffDials,
    /// Whether the terminal can draw an image, which is a stoatty new enough to
    /// have the pass for it. An image pane says what is missing when it cannot.
    pub images_capable: bool,
    /// Whether the terminal reads `text_runs` and `bars` batches, which a
    /// stoatty at [`BATCHED_DECORATIONS_PROTOCOL`] or later does.
    ///
    /// The frame's own scene takes this before the panes paint. A page paints
    /// into a scene of its own, which takes it from here through
    /// [`ApcScene::set_batch_protocol`].
    pub batch_decorations: bool,
    /// Whether editor and changes view panes reserve their own per-pane
    /// right-edge minimap strip. `true` only in [`MinimapMode::PerPane`] under
    /// stoatty. Single mode gates this off and declares one shared strip over
    /// the reserved band instead.
    pub minimap_enabled: bool,
    /// The lookup and colors a pane needs to declare its minimap strip, `Some`
    /// only when the strip is active (under stoatty with the minimap enabled).
    pub minimap_chrome: Option<MinimapChrome<'a>>,
    /// The reserved single-minimap band, `Some` only when [`MinimapMode::Single`]
    /// stamped one this frame. It stops one row above the bottom, so a pane whose
    /// status bar sits on that freed row flush against the band reclaims its
    /// width and runs edge to edge.
    pub minimap_band: Option<Rect>,
    /// Whether the panes lay out as islands this frame, as
    /// [`Stoat::islands_on`] answers. Each pane then declares its island halo,
    /// and the gaps draw no divider hairline.
    pub islands: bool,
    /// Whether the terminal reads a backdrop panel, which a stoatty at
    /// [`BACKDROP_PANEL_PROTOCOL`] or later does. An older one takes the flag
    /// as above every pool, so a backdrop it draws hides the pane's own glide.
    pub backdrop_panels: bool,
    /// The rect the pane tree lays its panes out in. An island whose side meets
    /// it reaches out into the window's chrome margin there.
    pub pane_root: Rect,
    /// The sides of the Island of the floating pane being painted, which take
    /// the place of the sides the split tree gives a pane, or `None` for a
    /// split pane.
    pub float_island: Option<[Edge; 4]>,
    /// The gaps between sibling panes, as
    /// [`PaneTree::dividers`](stoat_state::pane::PaneTree::dividers) lays them out.
    /// An island whose side meets one reaches out into that gap.
    pub dividers: &'a [Divider],
    /// The span of the window's bottom row under a bottom-right badge's chip,
    /// from [`badges::bottom_right_cover`]. A status bar on that row keeps its
    /// segments left of it, since the chip paints over the bar.
    pub badge_cover: Option<Rect>,
    /// Terminal cell the mouse last rested over, or `None` when it has not
    /// moved over a pane. The focused editor resolves the diagnostic under it
    /// to raise a hover popover.
    pub hover_cell: Option<(u16, u16)>,
    /// The user home directory, for `~`-abbreviating run-pane prompt cwds.
    /// Resolved through [`stoat_state::host::EnvHost`] so tests control it instead of
    /// the paint reading the real environment. `None` when `$HOME` is unset.
    pub home: Option<&'a Path>,
    /// The working directory of the run the focused pane shows, or `None` when
    /// no run pane holds focus.
    ///
    /// A run pane has no cursor to place, so its status row names this
    /// directory at its right end, and its mode chip reads `RUN` whatever mode
    /// its input is in. See [`pane::focused_run_cwd`].
    pub run_cwd: Option<&'a Path>,
    /// The Cmds in the stack of the Run pane that holds the focus, which its
    /// status row counts after its name, or `None` when no Run pane holds
    /// focus. See [`pane::focused_run_cmds`].
    pub run_cmds: Option<usize>,
    /// The Stubs of Jobs in the stack of the Run pane that holds the focus,
    /// which its status row counts after its Cmds, or 0 when no Run pane
    /// holds focus. See [`pane::focused_run_stubs`].
    pub run_stubs: usize,
    /// The commit of each line of every blamed buffer, which a blamed pane's
    /// status row names for the cursor line.
    pub blame: &'a BlameState,
    /// The moment the frame paints, in unix epoch seconds, which a blame date
    /// measures its age against.
    pub now_epoch: i64,
    /// Latency readout for the status bar, or `None` before any frame has
    /// been painted. Present only under the `perf` feature.
    #[cfg(feature = "perf")]
    pub perf: Option<PerfSegment>,
}

impl FrameCtx<'_> {
    /// The fade a pane paints with this frame, per [`pane_fade`].
    pub(crate) fn pane_dim(&self, is_focused: bool) -> f32 {
        pane_fade(is_focused, self.inactive_dim, self.modal_dim)
    }
}

/// The fraction a pane's colors blend toward the theme background.
///
/// The fade is the larger of `inactive_dim`, which only an unfocused pane
/// takes, and `modal_dim`, which every pane takes. A modal fade over an
/// unfocused pane so deepens a lighter unfocused fade and keeps a deeper one.
pub(crate) fn pane_fade(is_focused: bool, inactive_dim: f32, modal_dim: f32) -> f32 {
    let unfocused = if is_focused { 0.0 } else { inactive_dim };
    unfocused.max(modal_dim)
}

/// The fraction the colors of a pane's text blend toward the theme background, in a pane
/// that fades by `fade`.
///
/// A text is `held` where a hosted query that does not parse keeps the last good result in
/// it, as [`holds_result`](stoat_state::table::message::holds_result) answers. It fades by
/// no less than `inactive_dim`, so it reads as an unfocused pane does under a head that
/// keeps the pane's own fade. Any other text takes the pane's.
pub(crate) fn text_fade(held: bool, fade: f32, inactive_dim: f32) -> f32 {
    match held {
        true => fade.max(inactive_dim),
        false => fade,
    }
}

/// A screen buffer whose every cell holds `blank` or a held capture, blanked
/// off the run loop ahead of the paint that reuses it.
pub struct BlankedBuffer {
    pub buffer: Buffer,
    pub blank: Cell,
    /// The pane captures the blank put back into `buffer`, each in its rect.
    pub holds: Vec<Hold>,
}

/// A status-bar latency readout holding the most recent paint time and the
/// p95 input-to-publish latency, both in microseconds.
#[cfg(feature = "perf")]
#[derive(Clone, Copy)]
pub struct PerfSegment {
    pub(crate) last_paint_us: u64,
    pub(crate) p95_input_us: u64,
}

#[cfg(feature = "perf")]
impl PerfSegment {
    /// Read the headline metrics for the status bar, or `None` until at least
    /// one frame has been painted (so a fresh session shows no readout).
    pub(crate) fn capture(perf: &stoat_state::perf::PerfStats) -> Option<PerfSegment> {
        let paint = perf.paint_stats()?;
        Some(PerfSegment {
            last_paint_us: paint.last / 1_000,
            p95_input_us: perf.input_to_publish_stats().map_or(0, |s| s.p95 / 1_000),
        })
    }
}

/// The colors, attributes, and cursor position that the bytes of a page stream
/// leave on the terminal.
///
/// A cell writes its attribute and color changes only where they differ from
/// this state. It writes a cursor move only where it does not follow the last
/// cell. [`CrosstermBackend`](ratatui::backend::CrosstermBackend) keeps the
/// same state as it draws, so a cell goes out as the bytes that backend writes
/// for it.
///
/// The pen formats the parameters of its sequences itself. crossterm's
/// commands format each number through `core::fmt` and each attribute code
/// through a new `String`, and on a full page that costs more than the rest of
/// the encode. The bytes are the ones those commands write.
///
/// See also:
/// - [`serialize_rows`], the page stream this state follows.
struct PagePen {
    fg: Color,
    bg: Color,
    underline_color: Color,
    modifier: Modifier,
    last: Option<(u16, u16)>,
}

impl PagePen {
    fn new() -> Self {
        PagePen {
            fg: Color::Reset,
            bg: Color::Reset,
            underline_color: Color::Reset,
            modifier: Modifier::empty(),
            last: None,
        }
    }

    /// Write `cell` at column `x` of row `y`, after the state changes it needs.
    fn paint(&mut self, out: &mut Vec<u8>, x: u16, y: u16, cell: &Cell) -> io::Result<()> {
        self.move_to(out, x, y);

        if cell.modifier != self.modifier {
            self.set_modifier(out, cell.modifier)?;
        }
        self.set_colors(out, cell.fg, cell.bg);
        if cell.underline_color != self.underline_color {
            push_color_sgr(
                out,
                &[Colored::UnderlineColor(
                    cell.underline_color.into_crossterm(),
                )],
            );
            self.underline_color = cell.underline_color;
        }

        out.extend_from_slice(cell.symbol().as_bytes());
        Ok(())
    }

    /// Clear from column `x` of row `y` to the end of the line under the colors
    /// of `blank`.
    fn erase(&mut self, out: &mut Vec<u8>, x: u16, y: u16, blank: &Cell) -> io::Result<()> {
        self.move_to(out, x, y);
        // The erase leaves the cursor at `x`, not past a painted cell.
        self.last = None;

        // Terminals do not agree on which attributes an erase applies, so the
        // erase runs with none. SGR 0 also resets the colors, to the state of a
        // new pen.
        if !self.modifier.is_empty() {
            set_attribute(out, Attribute::Reset)?;
            *self = PagePen::new();
        }
        self.set_colors(out, blank.fg, blank.bg);

        out.extend_from_slice(b"\x1b[K");
        Ok(())
    }

    /// Reset the colors and attributes, so the stream ends in the state a new
    /// pen starts from.
    fn finish(self, out: &mut Vec<u8>) -> io::Result<()> {
        let reset = CrosstermColor::Reset;
        for colored in [
            Colored::ForegroundColor(reset),
            Colored::BackgroundColor(reset),
            Colored::UnderlineColor(reset),
        ] {
            push_color_sgr(out, &[colored]);
        }
        set_attribute(out, Attribute::Reset)
    }

    fn move_to(&mut self, out: &mut Vec<u8>, x: u16, y: u16) {
        if self.last.map(|(last_x, last_y)| (last_x + 1, last_y)) != Some((x, y)) {
            out.extend_from_slice(b"\x1b[");
            push_u16(out, y + 1);
            out.push(b';');
            push_u16(out, x + 1);
            out.push(b'H');
        }
        self.last = Some((x, y));
    }

    fn set_colors(&mut self, out: &mut Vec<u8>, fg: Color, bg: Color) {
        if (fg, bg) != (self.fg, self.bg) {
            push_color_sgr(
                out,
                &[
                    Colored::ForegroundColor(fg.into_crossterm()),
                    Colored::BackgroundColor(bg.into_crossterm()),
                ],
            );
            self.fg = fg;
            self.bg = bg;
        }
    }

    /// Change the attributes to `to`.
    ///
    /// The commands and their order copy the private attribute diff of
    /// [`CrosstermBackend`](ratatui::backend::CrosstermBackend), so a cell's
    /// bytes stay the ones that backend writes.
    fn set_modifier(&mut self, out: &mut Vec<u8>, to: Modifier) -> io::Result<()> {
        let removed = self.modifier - to;
        let added = to - self.modifier;
        self.modifier = to;

        if removed.contains(Modifier::REVERSED) {
            set_attribute(out, Attribute::NoReverse)?;
        }

        // SGR 22 clears bold and dim together, so the one of them that stays
        // goes back on.
        let intensity = Modifier::BOLD | Modifier::DIM;
        let reset_intensity = removed.intersects(intensity);
        if reset_intensity {
            set_attribute(out, Attribute::NormalIntensity)?;
            if to.contains(Modifier::DIM) {
                set_attribute(out, Attribute::Dim)?;
            }
            if to.contains(Modifier::BOLD) {
                set_attribute(out, Attribute::Bold)?;
            }
        }

        for (modifier, off) in [
            (Modifier::ITALIC, Attribute::NoItalic),
            (Modifier::UNDERLINED, Attribute::NoUnderline),
            (Modifier::CROSSED_OUT, Attribute::NotCrossedOut),
            (Modifier::HIDDEN, Attribute::NoHidden),
        ] {
            if removed.contains(modifier) {
                set_attribute(out, off)?;
            }
        }
        if removed.intersects(Modifier::SLOW_BLINK | Modifier::RAPID_BLINK) {
            set_attribute(out, Attribute::NoBlink)?;
        }

        for (modifier, on) in [
            (Modifier::REVERSED, Attribute::Reverse),
            (Modifier::BOLD, Attribute::Bold),
            (Modifier::ITALIC, Attribute::Italic),
            (Modifier::UNDERLINED, Attribute::Underlined),
            (Modifier::DIM, Attribute::Dim),
            (Modifier::CROSSED_OUT, Attribute::CrossedOut),
            (Modifier::HIDDEN, Attribute::Hidden),
            (Modifier::SLOW_BLINK, Attribute::SlowBlink),
            (Modifier::RAPID_BLINK, Attribute::RapidBlink),
        ] {
            let restored = reset_intensity && intensity.contains(modifier);
            if added.contains(modifier) && !restored {
                set_attribute(out, on)?;
            }
        }
        Ok(())
    }
}

/// Append one SGR sequence that sets `colors`, as crossterm's color commands
/// write it.
fn push_color_sgr(out: &mut Vec<u8>, colors: &[Colored]) {
    out.extend_from_slice(b"\x1b[");
    for (i, &colored) in colors.iter().enumerate() {
        if i > 0 {
            out.push(b';');
        }
        push_colored(out, colored);
    }
    out.push(b'm');
}

/// Append the SGR parameters that crossterm writes for `colored`.
///
/// A named color takes its parameters from crossterm's own table. Under
/// `NO_COLOR`, crossterm writes no color parameters at all, and neither does
/// this, so a page keeps matching the live grid.
fn push_colored(out: &mut Vec<u8>, colored: Colored) {
    if Colored::ansi_color_disabled_memoized() {
        return;
    }

    let (layer, color) = match colored {
        Colored::ForegroundColor(color) => (38, color),
        Colored::BackgroundColor(color) => (48, color),
        Colored::UnderlineColor(color) => (58, color),
    };
    match color {
        CrosstermColor::Reset => push_u16(out, layer + 1),
        CrosstermColor::Rgb { r, g, b } => {
            push_u16(out, layer);
            out.extend_from_slice(b";2;");
            push_u16(out, r.into());
            out.push(b';');
            push_u16(out, g.into());
            out.push(b';');
            push_u16(out, b.into());
        },
        CrosstermColor::AnsiValue(index) => {
            push_u16(out, layer);
            out.extend_from_slice(b";5;");
            push_u16(out, index.into());
        },
        _ => out.extend_from_slice(colored.to_string().as_bytes()),
    }
}

/// Append the SGR sequence that crossterm writes for `attribute`.
///
/// An attribute the pen never writes goes through crossterm.
fn set_attribute(out: &mut Vec<u8>, attribute: Attribute) -> io::Result<()> {
    let code = match attribute {
        Attribute::Reset => 0,
        Attribute::Bold => 1,
        Attribute::Dim => 2,
        Attribute::Italic => 3,
        Attribute::Underlined => 4,
        Attribute::SlowBlink => 5,
        Attribute::RapidBlink => 6,
        Attribute::Reverse => 7,
        Attribute::Hidden => 8,
        Attribute::CrossedOut => 9,
        Attribute::NormalIntensity => 22,
        Attribute::NoItalic => 23,
        Attribute::NoUnderline => 24,
        Attribute::NoBlink => 25,
        Attribute::NoReverse => 27,
        Attribute::NoHidden => 28,
        Attribute::NotCrossedOut => 29,
        other => return queue!(out, SetAttribute(other)),
    };
    out.extend_from_slice(b"\x1b[");
    push_u16(out, code);
    out.push(b'm');
    Ok(())
}

/// Append the decimal digits of `n`.
fn push_u16(out: &mut Vec<u8>, mut n: u16) {
    let mut digits = [0; 5];
    let mut start = digits.len();
    loop {
        start -= 1;
        digits[start] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.extend_from_slice(&digits[start..]);
}

/// Format a [`PerfSegment`] for the status bar, padded like the other
/// segments so neighbors stay separated.
#[cfg(feature = "perf")]
pub(crate) fn perf_label(seg: PerfSegment) -> String {
    format!(
        " paint {}us in-p95 {}us ",
        seg.last_paint_us, seg.p95_input_us
    )
}

/// Reserve the `status_rows` bottom rows for the status rows of the bottom
/// panes, so the which-key hint box, bottom-anchored over the full-window right
/// edge, never paints over them.
///
/// A band's spare row counts, since the band's ground starts inside it.
pub(crate) fn hints_overlay_area(size: Rect, status_rows: u16) -> Rect {
    Rect {
        x: size.x,
        y: size.y,
        width: size.width,
        height: size.height.saturating_sub(status_rows),
    }
}

/// True while a centered modal could paint where the single-minimap strip
/// draws.
///
/// The strip and every modal share the same GPU passes with the strip on top,
/// so a modal cannot paint over it. The strip is undeclared instead on frames
/// where one is open, and the modal lays out on the full window rather than
/// yielding the band.
///
/// Which modals cover the band is [`ActiveModal::hides_minimap`].
fn modal_overlay_open(stoat: &Stoat) -> bool {
    active_modal(stoat).is_some_and(ActiveModal::hides_minimap)
}

/// The blank cell of the window ground, which every frame starts from.
///
/// A cell left at `Color::Reset` is resolved by whatever terminal stoat runs
/// inside, against *that* terminal's theme rather than stoat's, so a surface
/// blanked with [`ratatui::buffer::Cell::EMPTY`] ignores `:theme` entirely and
/// disagrees with the widgets that paint `ui.background` for themselves.
///
/// A channel the theme does not define stays at Reset, since there is nothing
/// truer to put there than the terminal's own default.
pub fn themed_blank(theme: &stoat_state::theme::Theme) -> Cell {
    let mut cell = Cell::EMPTY;
    cell.fg = themed_fg(theme);
    cell.bg = themed_bg(theme);
    cell
}

/// Blanks every cell of `buffer` to `blank`, then copies each hold's capture
/// into its rect.
///
/// The run loop gives a published frame's buffer to a blocking-pool task that
/// calls this. The fill of a whole screen then runs while the newest frame is
/// on screen, not between a key and the frame it causes. The returned blank
/// lets the paint that takes the buffer back tell whether the theme still
/// matches, and the returned holds let it replay each held pane with no copy.
///
/// A hold whose rect leaves `buffer`, or whose cells do not fill the rect,
/// drops out, so a returned hold always names cells the buffer holds.
pub fn blank_buffer(mut buffer: Buffer, blank: Cell, mut holds: Vec<Hold>) -> BlankedBuffer {
    buffer.content.fill(blank.clone());
    holds.retain(|hold| {
        let (rect, width) = (hold.rect, hold.rect.width as usize);
        if buffer.area.intersection(rect) != rect
            || hold.cells.len() != width * rect.height as usize
        {
            return false;
        }
        for (row, y) in (rect.top()..rect.bottom()).enumerate() {
            let start = buffer.index_of(rect.left(), y);
            buffer.content[start..start + width]
                .clone_from_slice(&hold.cells[row * width..(row + 1) * width]);
        }
        true
    });
    BlankedBuffer {
        buffer,
        blank,
        holds,
    }
}

/// The foreground the theme gives ordinary text, for a caller that has nothing
/// more specific to fall back to.
pub(crate) fn themed_fg(theme: &stoat_state::theme::Theme) -> Color {
    theme
        .try_get(stoat_state::theme::scope::UI_TEXT)
        .and_then(|s| s.fg)
        .unwrap_or(Color::Reset)
}

/// The background of the window ground, for a caller that has nothing more
/// specific to fall back to.
///
/// The ground is [`ground_surface`], and it shows in the gaps between panes,
/// since each pane clears its content to [`surface_blank`]. A theme with no
/// ground surface grounds the window on the editor surface, `ui.background`.
pub(crate) fn themed_bg(theme: &stoat_state::theme::Theme) -> Color {
    ground_surface(theme)
        .or_else(|| {
            theme
                .try_get(stoat_state::theme::scope::UI_BACKGROUND)
                .and_then(|s| s.bg)
        })
        .unwrap_or(Color::Reset)
}

/// The blank cell a pane's content starts from, which is the themed text color
/// over the editor surface, `ui.background`.
///
/// A channel the theme does not define stays at Reset, as in [`themed_blank`].
///
/// See also:
/// - [`clear_surface`] to blank a pane's content to it.
/// - [`themed_blank`] for the window ground around the panes.
pub fn surface_blank(theme: &stoat_state::theme::Theme) -> Cell {
    let mut cell = Cell::EMPTY;
    cell.fg = themed_fg(theme);
    cell.bg = theme
        .try_get(stoat_state::theme::scope::UI_BACKGROUND)
        .and_then(|s| s.bg)
        .unwrap_or(Color::Reset);
    cell
}

/// Blank `area` to the window ground, wiping whatever was painted under it.
///
/// This is what a surface lays down before it paints, in place of ratatui's
/// [`Clear`](ratatui::widgets::Clear). A cell left at Reset shows the
/// terminal's own background through a themed screen, so the blank carries the
/// theme's colors.
///
/// See also:
/// - [`clear_surface`] for a pane's content, which blanks to the editor surface.
/// - [`clear_modal`] for a modal box, which blanks to its own background.
pub(crate) fn clear_themed(area: Rect, buf: &mut Buffer, theme: &stoat_state::theme::Theme) {
    fill_cells(area, buf, &themed_blank(theme));
}

/// Blank `area` to the editor surface, wiping whatever was painted under it.
///
/// A pane clears its content to this before its view paints. A view paints only
/// the cells it has content for, and the frame blanks to the window ground.
///
/// See also:
/// - [`clear_themed`] to blank to the window ground.
pub(crate) fn clear_surface(area: Rect, buf: &mut Buffer, theme: &stoat_state::theme::Theme) {
    fill_cells(area, buf, &surface_blank(theme));
}

/// Blank a modal box's `area` to the modal's own blank, wiping whatever was
/// painted under it.
///
/// A modal's empty rows show whatever this leaves, so `style`, the modal's
/// `ui.modal.*` style, decides the surface a theme gives its modal boxes.
pub(crate) fn clear_modal(
    area: Rect,
    buf: &mut Buffer,
    theme: &stoat_state::theme::Theme,
    style: Style,
) {
    fill_cells(area, buf, &modal_blank(theme, style));
}

/// The blank cell of a modal box, which is the themed blank on `style`'s
/// background.
///
/// A style that sets no background keeps the themed blank, so a theme that
/// gives its modals no surface of their own draws them on the window ground.
pub(crate) fn modal_blank(theme: &stoat_state::theme::Theme, style: Style) -> Cell {
    let mut cell = themed_blank(theme);
    if let Some(bg) = style.bg {
        cell.bg = bg;
    }
    cell
}

/// The RGB color of a modal box's surface, which is `style`'s background, or the
/// window ground where it sets none, as [`modal_blank`] blanks to.
///
/// A text run over the box backs itself in this color, because a run backed in
/// any other color shows as a band behind its line.
pub(crate) fn modal_fill(theme: &stoat_state::theme::Theme, style: Style) -> Option<[u8; 3]> {
    paint::style_rgb(Some(style.bg.unwrap_or_else(|| themed_bg(theme))))
}

fn fill_cells(area: Rect, buf: &mut Buffer, blank: &Cell) {
    clear_overhang(area, buf);
    let area = area.intersection(buf.area);
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            buf[(x, y)] = blank.clone();
        }
    }
}

/// Blank the wide glyph that reaches into `area` from the left, on each row
/// that has one.
///
/// A box over text can start on the second cell of a glyph. The row diff steps
/// over the cells that a glyph covers, so the box would lose its left edge
/// there, and stoatty would draw the glyph above the box's panel. No terminal
/// shows half a glyph, so the whole of it goes. Its cells left of `area` keep
/// their style.
///
/// A glyph that reaches out of `area` on the right needs nothing, because the
/// box takes its first cell.
///
/// [`clear_themed`], [`clear_surface`] and [`clear_modal`] do this for the
/// area they clear. A painter that takes the cells of a box in another way
/// calls this first.
pub(crate) fn clear_overhang(area: Rect, buf: &mut Buffer) {
    let area = area.intersection(buf.area);
    if area.is_empty() {
        return;
    }

    // The widest glyph takes three cells.
    let nearest = area.left().saturating_sub(2).max(buf.area.left());
    for y in area.top()..area.bottom() {
        let cut = (nearest..area.left())
            .find(|&x| x + glyph_extent::cells_taken(&buf[(x, y)]) > area.left());
        if let Some(x) = cut {
            buf[(x, y)].set_symbol(" ");
        }
    }
}

/// Serialize every row of `buf` to a self-contained VT byte stream, as
/// [`serialize_rows`] serializes them.
pub fn serialize_buffer(buf: &Buffer) -> Vec<u8> {
    serialize_rows(buf, buf.area.top()..buf.area.bottom())
}

/// Serialize the cells of `buf` whose row is in `rows` to a self-contained VT
/// byte stream.
///
/// Unlike the live render path, which diffs against the previous frame, this
/// paints all those cells unconditionally, so the bytes fully paint those rows
/// of a pool slot regardless of what the slot held before. Cursor moves are
/// absolute, so the stream is positioned for the page's top-left independent
/// of the live grid cursor.
///
/// The trailing run of identical blanks in each row goes out as one erase to
/// the end of the line under their background. On a code page that run is
/// most of the row, and a cell-by-cell paint costs the wire and the receiving
/// parser one cell for each blank. An erased cell takes the receiver's default
/// foreground, which a blank never shows.
///
/// The erase stops at the right edge of the receiving grid, so `buf` must end
/// at that edge, as a page buffer at the size of its pool region does.
pub(crate) fn serialize_rows(buf: &Buffer, rows: Range<u16>) -> Vec<u8> {
    let mut out = Vec::new();
    // Writes into a Vec<u8> never fail. The Results exist only because the
    // crossterm commands write through io::Write.
    let _ = queue_rows(&mut out, buf, rows);
    out
}

fn queue_rows(out: &mut Vec<u8>, buf: &Buffer, rows: Range<u16>) -> io::Result<()> {
    let mut pen = PagePen::new();
    let mut shown = Vec::new();

    for y in rows.start.max(buf.area.top())..rows.end.min(buf.area.bottom()) {
        shown_cells(buf, y, &mut shown);
        let painted = shown.len() - trailing_blank_run(&shown);

        for &(x, cell) in &shown[..painted] {
            pen.paint(out, x, y, cell)?;
        }
        if let Some(&(x, blank)) = shown.get(painted) {
            pen.erase(out, x, y, blank)?;
        }
    }

    pen.finish(out)
}

/// Replace `shown` with the cells of row `y` that print, each with its column.
///
/// The cells a wide glyph covers are left out, as the live diff leaves them
/// out. The terminal advances its cursor across them when it prints the
/// glyph, so a blank printed for one lands a column too far right and shifts
/// the rest of the row. Because of the gap, the next cell writes a cursor move
/// first.
fn shown_cells<'a>(buf: &'a Buffer, y: u16, shown: &mut Vec<(u16, &'a Cell)>) {
    shown.clear();

    let width = usize::from(buf.area.width);
    let start = usize::from(y - buf.area.y) * width;
    let row = &buf.content[start..start + width];
    let mut hidden = 0;
    for (x, cell) in (buf.area.left()..buf.area.right()).zip(row) {
        if hidden > 0 {
            hidden -= 1;
            continue;
        }
        hidden = glyph_extent::cells_taken(cell) - 1;
        shown.push((x, cell));
    }
}

/// The number of cells at the end of `shown` that go out as one erase.
///
/// The run is the cells equal to the last cell, when that cell is a space with
/// no modifier. Such a cell shows only its background, so an erase under that
/// background paints what the cells paint.
fn trailing_blank_run(shown: &[(u16, &Cell)]) -> usize {
    let Some(&(_, last)) = shown.last() else {
        return 0;
    };
    if last.symbol() != " " || !last.modifier.is_empty() {
        return 0;
    }
    shown
        .iter()
        .rev()
        .take_while(|(_, cell)| *cell == last)
        .count()
}

/// Paint one full frame of the TUI into `buf`. Called once per paint of the run
/// loop, after the parse pipeline and commits pump have run.
///
/// Retires an expired [`Stoat::pending_message`] up front, then hands the live
/// one to the panes as a status-bar segment. The panes always keep full height.
///
/// `holds` are the pane captures that `buf` carries, each in its rect, with
/// every other cell blank. A pane whose capture still replays leaves its held
/// cells in place, and every other held rect is blanked before a pane paints
/// over it. Answers a hold for each pane the frame replayed or captured.
///
/// Also answers each hold's rect with the tick that last changed the pane's
/// cells, for [`RenderFrame::captures`](stoat_state::ui::RenderFrame::captures),
/// or none of them when anything painted over the panes after they painted.
pub fn frame(
    stoat: &mut Stoat,
    buf: &mut Buffer,
    scene: &mut ApcScene,
    undercurls: &mut UndercurlBatch,
    holds: Vec<Hold>,
) -> (Vec<Hold>, Vec<(Rect, u64)>) {
    let full = stoat.size();
    // Inside the global scope the frame paints the window's global column. The
    // session pass paints after it and owns the window's chrome and every
    // overlay, so the column paints neither.
    let column = stoat.global_scope.is_some();
    // A window without the focus paints its panes and chrome and none of the
    // state that follows the focus.
    let overlays = stoat.seat_has_focus() && !column;
    let pane_focus = stoat.pane_focus_here();

    // Settled before the frame borrows the rest of the state it paints from,
    // since every pane reads these and only a theme change moves them.
    editor::refresh_chrome(stoat);
    stoat.refresh_frame_mode();

    // The Pane Picker numbers every window, so its badges paint in each one.
    // The focused window reads the mode settled above, and any other window
    // asks the window that holds the focus. So does the focused window while a
    // Global Pane holds the focus, since the mode settled above is the session
    // pane's. A Global Pane takes no badge, and the column never asks, since
    // the ask seats the focused window and the scope's holder would seat a
    // layout of its own.
    let picker = !column
        && match overlays && !stoat.global_focus {
            true => stoat.frame_mode == PANE_PICKER_MODE,
            false => stoat.pane_picker_up(),
        };
    // A float's chip continues the Pane Numbers of the windows ahead of this
    // one. The count reads the whole app, so it is taken before the
    // workspace borrow below.
    let number_base = stoat.pane_number_base();

    if let Some(deadline) = stoat.pending_message_deadline
        && stoat.executor.now() >= deadline
    {
        stoat.pending_message = None;
        stoat.pending_message_deadline = None;
        stoat.pending_message_expiry = None;
    }

    let now = stoat.executor.now();
    stoat.active_workspace_mut().badges.retire_expired(now);

    let minimap_mode = stoat.minimap_mode();
    let minimap_enabled = minimap_mode != MinimapMode::Off;
    emit::ensure_minimap_content_ids(stoat);

    let tab_bar_rows = stoat.tab_bar_rows();
    let banner_rows = stoat.banner_rows();
    let status_rows = stoat.status_rows();
    let chrome_bands = stoat.chrome_bands_on();
    let islands = stoat.islands_on();
    let margin = stoat.island_margin();
    let column_reserve = stoat.global_column_reserve();
    stoat.active_workspace_mut().refresh_blame_rows();

    // Single mode reserves a strip band at the window's right edge and shrinks
    // the pane layout by the strip width, so the panes never overlap the strip.
    // The band stops above the status rows so a status bar on the last row runs
    // the full window width, and starts under the rows of the tab bar and the
    // checkout banner where they hold the top, since the band derives its own
    // rect instead of going through `layout_size`. The band is stamped on
    // Stoat for the mouse handler, then read back for this paint. It sits
    // inside the island margin, and `layout_size` leaves a gap column of the
    // margin's width left of it, so under islands the window reads margin,
    // panes, gap, band, margin. The band is the session's, so a window that
    // shows a global column keeps it left of the column and the free column
    // beside it. While no split pane shows an editor or a changes view, the
    // band tracks no pane and is not reserved, so `layout_size` gives its
    // columns to the panes.
    //
    // The global pass neither stamps the band nor paints it, since the stamp
    // belongs to the session pass that paints after it.
    if !column {
        stoat.active_workspace_mut().refresh_band_pane();
        let tracked = stoat.active_workspace().band_pane.is_some();
        stoat.surface.single_minimap_rect = (minimap_mode == MinimapMode::Single
            && full.width >= editor::MINIMAP_MIN_PANE_COLS
            && tracked)
            .then(|| Rect {
                x: full.x + full.width - editor::MINIMAP_STRIP_COLS - margin - column_reserve,
                y: full.y + tab_bar_rows + banner_rows,
                width: editor::MINIMAP_STRIP_COLS,
                height: full
                    .height
                    .saturating_sub(status_rows + tab_bar_rows + banner_rows),
            });
    }
    let single_minimap_rect = stoat.surface.single_minimap_rect.filter(|_| !column);
    let modal_overlay = overlays && modal_overlay_open(stoat);
    let size = stoat.layout_size();
    let inactive_dim = stoat.painted_inactive_dim();
    // A modal dims every pane of the window behind its box, so the global
    // column fades with the session's panes.
    let modal_dim = match stoat.seat_has_focus() {
        true => stoat.modal_dim(),
        false => 0.0,
    };
    let modal_scrim = stoat.modal_scrim().filter(|_| overlays);

    // A per-pane strip takes its dimmed palette whenever its pane dims, so the
    // palette builds at the deeper of the two fades.
    stoat.refresh_minimap_palettes(minimap_enabled, inactive_dim.max(modal_dim));

    // Resolved before the field borrows below, because snapshotting the prompt
    // editor's display map takes the whole app mutably. Nothing between here
    // and the status bars opens or closes the prompt.
    let status_prompt = search_state::prompt_display(stoat).filter(|_| overlays);

    // The last whole-app borrows are behind us, so what the frame reads from
    // here on is field by field and can live alongside the workspace below.
    let mode = stoat.frame_mode.as_str();

    // The palettes exist exactly while the minimap is on, per the refresh above.
    let minimap_chrome = stoat.minimap_palettes.as_ref().map(|palettes| {
        let [r, g, b] = {
            let focused = stoat
                .theme
                .get(stoat_state::theme::scope::UI_BORDER_FOCUSED);
            paint::style_rgb(focused.fg).unwrap_or([90, 90, 110])
        };
        let rail = stoat.theme.get(stoat_state::theme::scope::UI_MINIMAP_RAIL);
        let [gr, gg, gb] = paint::style_rgb(rail.bg).unwrap_or([0, 0, 0]);
        let [cr, cg, cb] = paint::style_rgb(rail.fg).unwrap_or([90, 90, 110]);
        let palette = stoat.minimap_class_table.palette();
        MinimapChrome {
            workspace: stoat.active_workspace,
            content: &stoat.surface.ledger.minimap_content,
            diff_view_strips: &stoat.surface.ledger.diff_view_strips,
            data_diff_strips: &stoat.surface.ledger.data_diff_strips,
            palette,
            dimmed_palette: palettes.dimmed.as_deref().unwrap_or(palette),
            diff_changes_content: stoat
                .surface
                .ledger
                .diff_changes_strips
                .get(&stoat.active_workspace)
                .map(|strip| strip.content_id()),
            diff_changes_rail: stoat
                .surface
                .ledger
                .diff_changes_strips
                .get(&stoat.active_workspace)
                .and_then(|strip| strip.held_rail_id()),
            thumb: [r, g, b, MINIMAP_THUMB_ALPHA],
            thumb_border: [r, g, b, MINIMAP_THUMB_OUTLINE_ALPHA],
            rule_class: stoat.minimap_class_table.edge_class(EdgeClass::Rule),
            mark_class: stoat.minimap_class_table.mark_class(),
            rail_ground: [gr, gg, gb, u8::MAX],
            rail_cover: [cr, cg, cb, u8::MAX],
        }
    });

    let status_strip_look = minimap_chrome.map(git_status::strip_look);

    let lsp_pending = stoat_state::lsp::lsp_pending_label(stoat);
    let diff_warm_busy = stoat.diff_warm_busy();

    // Resolved here because the modal chain below cannot resolve it. active_modal
    // takes the whole &Stoat, and ws holds a &mut into it from the next line to
    // the end of the function. Nothing between here and the chain opens or closes
    // a modal, so the value still holds there.
    let painted_modal = active_modal(stoat).filter(|_| overlays);
    let modal_label = painted_modal.and_then(ActiveModal::label);
    // Resolved here for the same reason. Both constructors read the whole
    // &Stoat, and the dials are separate fields on it.
    let diff_dials = DiffDials::from_stoat(stoat);
    let preview_dials = commits::PreviewDials::from_stoat(stoat);
    // Resolved here for the same reason. It reads the whole &Stoat to find the
    // input that holds focus.
    let terminal_cursor_editor = stoat
        .focused_editor_ids()
        .map(|(id, _)| id)
        .filter(|_| overlays);
    // Resolved here for the same reason. It reads the terminal's pools and the
    // protocol off the whole &Stoat.
    let composited_stacks = apc_emit::composited_stacks(stoat);
    // Resolved here for the same reason. It reads the window focus beside the
    // numbering settings off the whole &Stoat.
    let line_numbers = stoat.painted_line_numbers();
    // The Commit Preview's L box covers every status row, the preview behind
    // the checkout confirm too. A status row draws scene components, which the
    // margin under the plate's bottom edge would show cut, so none paints under
    // the box.
    let status_covered = match painted_modal {
        Some(ActiveModal::CommitPreview) => true,
        Some(ActiveModal::CheckoutConfirm) => stoat
            .checkout_confirm
            .as_ref()
            .is_some_and(|confirm| confirm.behind.is_some()),
        _ => false,
    };
    // Resolved here for the same reason. The sweep below keeps the holder's
    // entries of the Global Panes in this window's column, and `ws` borrows
    // every workspace from the next line on. The global pass runs no sweep.
    //
    // Only the column tells which Global Panes live. Each pane tree counts its
    // ids from one, so the holder's scratch layout and another window's column
    // can hold the id of a pane this column closed.
    let global_live = (!column)
        .then(|| {
            stoat
                .global_holder
                .zip(stoat.global_column(stoat.windows.seated))
        })
        .flatten()
        .map(|(holder, tree)| (holder, tree.split_pane_ids()));

    let ws = &mut stoat.workspaces[stoat.active_workspace];

    ws.panes.window_cells = (full.width, full.height);
    ws.panes.row_gap = status_rows;
    ws.layout(size);

    // A pane with no cells paints nothing, and the place its editor holds from
    // the last paint can lie outside a smaller window. A replay records no
    // place, so the capture goes too, and the pane paints once it has cells.
    let focused = ws.panes.focus();
    if ws.panes.pane(focused).area.is_empty() {
        forget_focused_place(ws);
        stoat
            .surface
            .pane_cache
            .remove(&(stoat.active_workspace, focused));
    }

    // Synced ahead of the panes, because the bottom status rows lay their
    // segments out around the badges' chips before the badges paint.
    badges::sync_agent_badge(&mut ws.badges, ws.agent.as_ref());
    badges::sync_trail_badge(&mut ws.badges, ws.trail.as_ref());
    badges::sync_walkthrough_badge(&mut ws.badges, ws.walkthrough.as_ref());
    let pinned = focused_pane_pinned(ws) || app::is_pinned_mode(mode);
    badges::sync_pinned_badge(&mut ws.badges, pinned);
    // A top-right chip sits in the tab bar row and a bottom-right one on the
    // status row, both of which the pane layout leaves out, so the badges lay
    // out over the layout area stretched to the frame's top and bottom.
    let badge_area = Rect {
        y: full.y,
        height: full.height,
        ..size
    };
    let badge_cover =
        badges::bottom_right_cover(&ws.badges, &stoat.badges, badge_area).filter(|_| overlays);
    let tray_cover =
        badges::top_right_cover(&ws.badges, &stoat.badges, badge_area).filter(|_| overlays);

    let screen = stoat_state::keymap_state::view_predicate(ws);

    let overlay_pane = overlay_pane(ws).filter(|_| overlays);

    let workspace_name = workspace::display_name_of(ws.restoring.as_ref(), &ws.name, &ws.git_root);

    // Reading which buffer is focused costs nothing, so the server list settles
    // from that rather than re-deriving its names every frame.
    let focused_buffer = {
        let focused = ws.panes.pane(ws.panes.focus());
        match &focused.view {
            View::Editor(editor_id) => ws.editors.get(*editor_id).map(|editor| editor.buffer_id),
            _ => None,
        }
    };
    let lsp_servers =
        stoat
            .lsp_server_list
            .refresh(focused_buffer, &ws.buffers, &stoat.lsp_registry);

    // The status card is the only reader, so a closed one collects nothing.
    // Otherwise every frame sorts the in-flight entries for a card that is not
    // painting. Both read one value so the gate cannot drift off the card's own
    // condition.
    let lsp_status_open = stoat.lsp_status_pinned;
    let lsp_progress_entries = match lsp_status_open {
        true => stoat.lsp_progress.entries_by_freshness(),
        false => Vec::new(),
    };

    // Resolved before the frame so the bars carry the text rather than a
    // borrow of the workspace, which the pane loop mutates as it paints.
    let diff_base_lead = ws.diff_base().and_then(pane::diff_base_lead);
    let diff_sides = diff::diff_sides(ws.diff_base());
    let pair_sides: HashMap<PathBuf, (String, String)> = ws
        .pairs()
        .map(|(path, pair)| (path.to_path_buf(), diff::pair_names(&pair.base_path, path)))
        .collect();
    let held_buffers = ws.held_buffer_labels();
    let now_epoch = stoat_state::commit_picker::now_epoch(&stoat.executor);
    let tray = commit_tray::tray_model(
        ws,
        now_epoch,
        pixel_rows::row_metrics_of(&stoat.theme, scene),
    );
    let repo_status = ws.repo_status();
    let tallies = ws.repo_tallies();
    // The hints box over the diff view reads the position too, after the pane
    // loop, where no FrameCtx is left to carry it. So does the box over the
    // conflict view.
    let hunk_position = diff::repo_hunk_position(ws);
    let conflict_position = conflict_session::conflict_position(ws);
    let shown_conflict = ws.conflict.as_ref().map(|session| session.file.editor_id);
    if let Some(editor) = shown_conflict.and_then(|id| ws.editors.get_mut(id)) {
        editor.conflict_frame.position = conflict_position;
        editor.conflict_frame.hover = stoat.conflict_hover;
    }
    let run_cwd = pane::focused_run_cwd(ws.focus, &ws.panes, &ws.git_root);
    let run_cmds = pane::focused_run_cmds(ws.focus, &ws.panes, &ws.runs);
    let run_stubs = pane::focused_run_stubs(ws.focus, &ws.panes, &ws.runs, &ws.cmds);
    // The islands read where the gaps run, and the hairlines paint in them when
    // islands are off, so the frame lays them out once for both.
    let dividers = ws.panes.dividers();

    let frame = FrameCtx {
        workspace_name,
        tab_bar_shown: tab_bar_rows > 0,
        global: column,
        banner_shown: banner_rows > 0,
        chrome_bands,
        workspace_root: &ws.git_root,
        mode,
        screen,
        theme: &stoat.theme,
        commits_split: stoat.commits_split,
        preview_dials,
        diff_changes_building: ws.tally_pending(),
        chrome: &stoat
            .chrome
            .as_ref()
            .expect("refresh_chrome ran at the top of the frame")
            .1,
        pending_count: stoat.pending_count,
        recording_register: stoat
            .macro_recording
            .as_ref()
            .map(|rec| rec.register.name()),
        held_buffers: &held_buffers,
        data_view_open: &stoat.settings.data_view_open,
        commit_tray: tray.as_ref(),
        reload_flashes: &ws.reload_flashes,
        lsp_status_open,
        lsp_progress_entries: &lsp_progress_entries,
        spinner_phase: app::spinner_phase(stoat.spinner_clock),
        lsp_servers,
        diff_warm_busy,
        repo: repo_status.as_ref(),
        tallies: tallies.as_deref(),
        repo_root: ws.repo_root.as_deref(),
        linked_files: &ws.diff.linked_files,
        hunk_position,
        conflict_position,
        diff_base: diff_base_lead.as_deref(),
        diff_sides: (&diff_sides.0, &diff_sides.1),
        pair_sides: &pair_sides,
        lsp_pending,
        lsp_message: stoat
            .lsp_message
            .as_ref()
            .map(|(typ, message)| (*typ, message.as_str())),
        status_message: stoat.pending_message.as_deref().filter(|_| overlays),
        status_kind: stoat.pending_message_kind,
        goto_word_labels: stoat.pending_goto_word.as_ref(),
        mode_label: pane::mode_segment(
            match (modal_label, run_cwd) {
                (Some(_), _) => "prompt",
                (None, Some(_)) => "run",
                (None, None) => mode,
            },
            &stoat.theme,
            &stoat.settings.mode_badges,
        ),
        modal_label,
        diagnostics: &stoat.diagnostics,
        status_prompt: status_prompt.as_ref(),
        terminal_cursor_editor,
        composited_stacks: &composited_stacks,
        line_numbers,
        wrap_mode: stoat.settings.editor_wrap.unwrap_or(WrapMode::EditorWidth),
        wrap_column: stoat.settings.editor_wrap_column.unwrap_or(80).max(1),
        scrolloff: stoat.settings.scrolloff.unwrap_or(3),
        inactive_dim,
        modal_dim,
        diff_dials,
        images_capable: stoat.stoatty && stoat.stoatty_protocol >= 2,
        batch_decorations: stoat.stoatty_protocol >= BATCHED_DECORATIONS_PROTOCOL,
        minimap_enabled: minimap_enabled && minimap_mode == MinimapMode::PerPane,
        minimap_chrome,
        minimap_band: single_minimap_rect,
        islands,
        backdrop_panels: stoat.stoatty && stoat.stoatty_protocol >= BACKDROP_PANEL_PROTOCOL,
        pane_root: ws.panes.area(),
        float_island: None,
        dividers: &dividers,
        badge_cover,
        hover_cell: stoat.hover_cell,
        home: stoat.home.as_deref(),
        run_cwd,
        run_cmds,
        run_stubs,
        blame: &ws.blame,
        now_epoch,
        #[cfg(feature = "perf")]
        perf: PerfSegment::capture(&stoat.perf),
    };

    let paint_generation = stoat.paint_generation;
    let tick = stoat.render_tick;
    let workspace = stoat.active_workspace;
    let split_focused = ws.panes.focus();
    let split_focus = pane_focus && matches!(ws.focus, FocusTarget::SplitPane);

    // A painter writes over a blank buffer and leaves the cells it skips. So
    // before any pane paints, the frame blanks each held rect whose pane is
    // gone, moved, under the overlay screen, or captured again since.
    let mut held = Vec::new();
    for hold in holds {
        let placed = (hold.pane.0 == workspace)
            .then(|| ws.panes.split_panes().find(|(id, _)| *id == hold.pane.1))
            .flatten()
            .is_some_and(|(id, pane)| Some(id) != overlay_pane && pane.area == hold.rect);
        let current = stoat
            .surface
            .pane_cache
            .get(&hold.pane)
            .is_some_and(|entry| entry.is_held_by(&hold));
        match placed && current {
            true => held.push(hold),
            false => clear_themed(hold.rect, buf, &stoat.theme),
        }
    }
    let mut frame_holds = Vec::new();

    // The bar paints after the stale holds clear. On the frame a second tab
    // opens, the pane it pushes down still holds a rect over the bar's row. A
    // band keeps the bar's cells on its first row and nudges the bar down to
    // center it in 32 px. The bar draws in lane 0, so the nudge ends before
    // the panes paint there.
    //
    // The bar shows the session's tabs across the whole window, so the global
    // pass paints none and leaves the spans a press resolves against to the
    // session pass.
    if !column {
        if tab_bar_rows > 0 {
            let bar = Rect {
                x: full.x,
                y: full.y,
                width: full.width,
                height: 1,
            };
            if chrome_bands {
                scene.nudge([0, i16::from(TAB_BAR_PAD)]);
            }
            let main_window = stoat.windows.seated == MAIN_WINDOW;
            let window_chip = (stoat.windows.len() > 1)
                .then(|| stoat.windows.get(stoat.windows.seated))
                .flatten()
                .map(|window| pane::WindowChip {
                    order: stoat.windows.order_of(window.id).unwrap_or(1),
                    name: &window.name,
                    focused: window.id == stoat.windows.focused,
                });
            stoat.surface.tray_spans = pane::render_tab_bar(
                ws,
                bar,
                frame,
                tray_cover,
                main_window,
                window_chip,
                buf,
                scene,
                &mut stoat.surface.tab_bar_spans,
            );
            if chrome_bands {
                scene.nudge([0, 0]);
            }
        } else {
            stoat.surface.tab_bar_spans.clear();
            stoat.surface.tray_spans.clear();
        }
    }

    // The boards lay the overlay from the bottom of the tab bar down, which
    // a band draws 32 px under the window's top, 14 px into its second row.
    // The scrim rides lane 0, so the first frame after the modal closes
    // flushes it away.
    if let Some((color, alpha)) = modal_scrim {
        let (top_row, top_px) = match (tab_bar_rows > 0, chrome_bands) {
            (false, _) => (full.y, 0),
            (true, false) => (full.y + 1, 0),
            (true, true) => (full.y + 1, 2 * i16::from(TAB_BAR_PAD)),
        };
        scene.scrim(ScrimCommand {
            color,
            alpha,
            top_row,
            top_px,
        });
    }

    // The banner paints after the stale holds clear too, since a pane it pushes
    // down still holds a rect over its rows on the frame it first shows.
    if banner_rows > 0
        && let Some(walk) = &ws.review_walk
    {
        let row = Rect {
            x: full.x + margin,
            y: full.y + tab_bar_rows,
            width: full.width.saturating_sub(2 * margin),
            height: 1,
        };
        banner::render_checkout_banner(
            walk,
            row,
            chrome_bands,
            tab_bar_rows > 0,
            frame.theme,
            buf,
            scene,
        );
    }

    let strip_metrics = data_strip::metrics(frame.theme, scene);
    for (id, pane) in ws.panes.split_panes() {
        let is_focused = split_focus && id == split_focused;
        if Some(id) == overlay_pane {
            continue;
        }
        if pane.area.width == 0 || pane.area.height == 0 {
            continue;
        }

        // An editor pane, a changes view pane, and a live terminal pane are
        // replayable. A run or label pane reads state this never audited.
        let key = pane_cache::pane_cache_key(
            pane,
            is_focused,
            &mut ws.editors,
            &ws.buffers,
            &ws.tables,
            &mut ws.diff_changes_views,
            &ws.terms,
            &ws.term_pool_grids,
            frame,
            paint_generation,
            scene.live(),
            strip_metrics,
        );
        let hold = held
            .iter()
            .position(|hold| hold.pane.1 == id)
            .map(|at| held.swap_remove(at));
        // A terminal pane's replay paints again the rows its screen damaged
        // since the capture, and the capture keeps its cells, so a held
        // buffer still puts them back with no copy. When the screen does not
        // name its damage, the pane takes the whole paint and a new capture.
        let terminal = match pane.view {
            View::Agent(term_id) | View::Terminal(term_id) => ws.terms.get(term_id),
            _ => None,
        };
        let damaged = terminal
            .zip(stoat.surface.pane_cache.get(&(workspace, id)))
            .map(|(agent, entry)| agent.term.damaged_rows_since(entry.generation));
        if let Some(key) = key
            && !matches!(damaged, Some(None))
            && let Some(entry) = stoat.surface.pane_cache.get_mut(&(workspace, id))
            && entry.key == Some(key)
        {
            entry.replay(buf, scene, undercurls, hold.is_none());
            if hold.is_some() {
                stoat.pane_replays_held += 1;
            }
            if let (Some(agent), Some(Some(mut rows))) = (terminal, damaged)
                && rows.contains(&true)
            {
                let content = pane.area;
                term_pane::repaint_term_rows(agent, frame, content, is_focused, buf, &mut rows);
                entry.note_repaint(tick, agent.term.generation());
            }
            frame_holds.push(entry.hold((workspace, id)));
            if let View::DiffChanges(view) = pane.view
                && let Some(state) = ws.diff_changes_views.get_mut(view)
            {
                diff_changes::replay_cursor(pane, state, &mut ws.editors, frame, scene.live());
            }
            scene.end_lane();
            continue;
        }

        let lane = content_lane(pane.index);
        let mark = PaintMark::take(scene, lane, undercurls);
        scene.set_lane(lane);
        pane::render_pane(
            pane,
            is_focused,
            PaneCtx {
                editors: &mut ws.editors,
                buffers: &ws.buffers,
                runs: &mut ws.runs,
                cmds: &ws.cmds,
                terms: &ws.terms,
                term_pool_grids: &ws.term_pool_grids,
                commit_lists: &mut ws.commit_lists,
                diff_changes_views: &mut ws.diff_changes_views,
                tables: &mut ws.tables,
                data_diffs: &mut ws.data_diffs,
            },
            frame,
            buf,
            scene,
            undercurls,
        );
        scene.end_lane();
        stoat.pane_paints += 1;

        // The key is read ahead of the paint. A paint in another size can move
        // the scroll, and then its cells are not the ones the key stands for.
        let key = key.filter(|key| match pane.view {
            View::Editor(id) => ws.editors[id].scroll_row == key.scroll_row,
            View::DiffChanges(id) => ws.diff_changes_views[id].scroll as u32 == key.scroll_row,
            _ => true,
        });
        if let Some(key) = key {
            let content = pane.area;
            let generation = terminal.map_or(0, |agent| agent.term.generation());
            let entry = stoat.surface.pane_cache.entry((workspace, id)).or_default();
            if entry.capture_into(key, content, buf, scene, undercurls, mark, tick, generation) {
                stoat.pane_captures += 1;
                frame_holds.push(entry.hold((workspace, id)));
            }
        }
    }
    scene.set_lane(OVERLAY_LANE);

    // A pane id never returns, so an entry a close left behind would hold one
    // pane's cells for the process. Every close path meets this sweep, which is
    // why none of them removes an entry itself. The live set is a handful of
    // ids, so the walk costs less than a cell blend.
    //
    // The global pass runs with the holder active and captures its panes under
    // the holder, so the session pass sweeps for both. It keeps the active
    // workspace's entries of its live panes and the holder's entries of the
    // live panes of this window's column.
    if !column {
        let live: Vec<PaneId> = ws
            .pane_trees()
            .flat_map(|tree| tree.split_pane_ids())
            .collect();
        stoat
            .surface
            .pane_cache
            .retain(|(ws_id, pane_id), _| match &global_live {
                Some((holder, global)) if ws_id == holder => global.contains(pane_id),
                _ => *ws_id == workspace && live.contains(pane_id),
            });
    }

    // The band shows a buffer's minimap, which sits on the editor surface as a
    // pane's content does, so the band clears to that surface and not to the
    // window ground. Under islands it stands apart from the panes as an island
    // of its own.
    if let Some(band) = single_minimap_rect {
        clear_surface(band, buf, &stoat.theme);
        if frame.islands && scene.live() {
            pane::render_band_island(band, frame, scene);
        }
    }

    // Single mode declares one strip over the reserved right-edge band for the
    // tracked split pane's buffer or changes view. The scene re-stamps every
    // paint, so a switch of the tracked pane to another buffer redeclares it.
    // With no tracked pane the band stays empty.
    if !modal_overlay
        && let (Some(band), Some(chrome)) = (single_minimap_rect, frame.minimap_chrome)
        && let Some((content_id, palette)) = single_band_content(ws, chrome)
    {
        let strip = Minimap {
            strip_id: SINGLE_MINIMAP_STRIP_ID,
            content_id,
            lines_per_cell: pane::MINIMAP_LINES_PER_CELL,
            max_columns: pane::MINIMAP_MAX_COLUMNS,
            bg: [0, 0, 0, 0],
            thumb: chrome.thumb,
            thumb_border: Some(chrome.thumb_border),
            rule_class: chrome.rule_class,
            thumb_radius: pane::MINIMAP_THUMB_RADIUS,
            mark_class: chrome.mark_class,
            palette,
        };
        let rail = single_band_rail(ws, chrome);
        let (band, rail_rect) = pane::split_rail(band, rail.is_some());
        strip.render(band, buf, scene);
        if let (Some(rail_id), Some(rail_rect)) = (rail, rail_rect) {
            pane::rail_minimap(SINGLE_MINIMAP_STRIP_ID, rail_id, chrome)
                .render(rail_rect, buf, scene);
        }
    }

    // Record each undercurl span's cells now, after the editor panes painted but
    // before the overlay stack, so the re-stamp can drop cells a later layer
    // repaints and never draw over an overlay covering a diagnostic.
    undercurl::snapshot_cells(buf, undercurls.spans_mut());

    // An island's halo marks where one pane ends and the next starts, so the gap
    // between islands draws no hairline. A drag in the gap still resizes. The
    // global column stands apart from the session area the same way.
    if !frame.islands {
        pane::render_pane_dividers(&dividers, &stoat.theme, buf, &mut *scene);
        if column {
            pane::render_column_rule(size, &stoat.theme, buf, &mut *scene);
        }
    }

    // A paint from here on writes over the panes wherever its box falls, so
    // each one reports whether it wrote, and a frame where one did lists no
    // capture for the UI thread. The band and the dividers above sit outside
    // every pane.
    let mut overlaid = overlay_pane.is_some();
    if let Some(pane_id) = overlay_pane.filter(|&id| !ws.panes.is_floating(id)) {
        let is_focused = split_focus && ws.panes.focus() == pane_id;
        render_overlay_screen(
            ws.panes.pane(pane_id),
            screen,
            is_focused,
            OverlayScreenState {
                rebase: ws.rebase.as_mut(),
                rebase_active: ws.rebase_active.as_ref(),
                editors: &mut ws.editors,
            },
            frame,
            buf,
            scene,
        );
    }

    // Every split pane paints its status in the row under it. The rows share
    // one lane, so a cursor move resends them and no pane's content. A band
    // nudges the lane up to center the row in its 24 px, and ends the nudge
    // before the lane does, for a terminal that reads the lanes as one stream.
    scene.set_lane(STATUS_LANE);
    if chrome_bands {
        scene.nudge([0, -i16::from(STATUS_ROW_PAD)]);
    }
    for (id, pane) in ws.panes.split_panes() {
        let Some(row) = pane_status_row(pane.area, single_minimap_rect, full, status_rows)
            .filter(|_| !status_covered)
        else {
            continue;
        };
        render_pane_status_row(
            pane,
            split_focus && split_focused == id,
            overlay_pane == Some(id),
            row,
            PaneCtx {
                editors: &mut ws.editors,
                buffers: &ws.buffers,
                runs: &mut ws.runs,
                cmds: &ws.cmds,
                terms: &ws.terms,
                term_pool_grids: &ws.term_pool_grids,
                commit_lists: &mut ws.commit_lists,
                diff_changes_views: &mut ws.diff_changes_views,
                tables: &mut ws.tables,
                data_diffs: &mut ws.data_diffs,
            },
            frame,
            buf,
            scene,
        );
    }
    if chrome_bands {
        scene.nudge([0, 0]);
    }

    // Each float paints over the split panes and the status rows under its
    // box, from the bottom of the stack up. A float takes no pane cache entry
    // and no hold, so it paints on every frame. It covers pane rects, so a
    // frame with a float lists no capture for the UI thread.
    scene.set_lane(FLOAT_LANE);
    let under_modal = painted_modal.is_some_and(ActiveModal::dims_window);
    for (id, size) in ws.panes.float_stack() {
        let Some(outer) = ws.panes.float_outer(id).filter(|outer| !outer.is_empty()) else {
            continue;
        };
        let pane = ws.panes.pane(id);
        let is_focused = split_focus && id == split_focused;
        let screened = overlay_pane == Some(id);
        // The chip reads the digit the Pane Picker's badge gives the pane, so
        // the float shows its number whether or not the picker is up.
        let number = ws
            .panes
            .selectable_pane_ids()
            .iter()
            .position(|&selectable| selectable == id)
            .and_then(|position| pane_digit(number_base + position));
        let title = ws.view_title(&pane.view);
        float::render_float(
            pane,
            outer,
            size,
            &float::FloatHeader {
                number,
                title: &title,
            },
            is_focused,
            screened,
            under_modal,
            PaneCtx {
                editors: &mut ws.editors,
                buffers: &ws.buffers,
                runs: &mut ws.runs,
                cmds: &ws.cmds,
                terms: &ws.terms,
                term_pool_grids: &ws.term_pool_grids,
                commit_lists: &mut ws.commit_lists,
                diff_changes_views: &mut ws.diff_changes_views,
                tables: &mut ws.tables,
                data_diffs: &mut ws.data_diffs,
            },
            frame,
            buf,
            scene,
            undercurls,
        );
        let status = float_rects(outer).status;
        if !status.is_empty() && !status_covered {
            let plate = chrome::plate_colors(frame.theme, scene).is_some();
            if plate {
                scene.nudge(float::float_fit(size).status_nudge());
            }
            render_pane_status_row(
                pane,
                is_focused,
                screened,
                status,
                PaneCtx {
                    editors: &mut ws.editors,
                    buffers: &ws.buffers,
                    runs: &mut ws.runs,
                    cmds: &ws.cmds,
                    terms: &ws.terms,
                    term_pool_grids: &ws.term_pool_grids,
                    commit_lists: &mut ws.commit_lists,
                    diff_changes_views: &mut ws.diff_changes_views,
                    tables: &mut ws.tables,
                    data_diffs: &mut ws.data_diffs,
                },
                frame,
                buf,
                scene,
            );
            if plate {
                scene.nudge([0, 0]);
            }
        }
        // The screen paints after the plate, whose clear would wipe it.
        if screened {
            let plate = chrome::plate_colors(frame.theme, scene).is_some();
            let content = float::content_frame(frame, float::float_fit(size), plate);
            render_overlay_screen(
                pane,
                screen,
                is_focused,
                OverlayScreenState {
                    rebase: ws.rebase.as_mut(),
                    rebase_active: ws.rebase_active.as_ref(),
                    editors: &mut ws.editors,
                },
                content,
                buf,
                scene,
            );
        }
        overlaid = true;
    }
    scene.set_lane(OVERLAY_LANE);

    for (dock_id, dock) in &ws.docks {
        if matches!(dock.visibility, DockVisibility::Hidden) || dock.window != ws.seat.window_name()
        {
            continue;
        }
        let is_focused = pane_focus && matches!(ws.focus, FocusTarget::Dock(id) if id == dock_id);
        if matches!(dock.visibility, DockVisibility::Minimized) {
            overlaid |=
                dock::render_dock_minimized(dock, is_focused, &stoat.theme, buf, &mut *scene);
        } else {
            overlaid |= dock::render_dock_open(
                dock,
                is_focused,
                PaneCtx {
                    editors: &mut ws.editors,
                    buffers: &ws.buffers,
                    runs: &mut ws.runs,
                    cmds: &ws.cmds,
                    terms: &ws.terms,
                    term_pool_grids: &ws.term_pool_grids,
                    commit_lists: &mut ws.commit_lists,
                    diff_changes_views: &mut ws.diff_changes_views,
                    tables: &mut ws.tables,
                    data_diffs: &mut ws.data_diffs,
                },
                frame,
                buf,
                &mut *scene,
            );
        }
    }
    if overlays {
        // Before the hover, so the card the slide points at is already placed when
        // the connector to it is emitted.
        overlaid |= walkthrough::render_slide(stoat, buf, &mut *scene);
        overlaid |= hover::render_hover(stoat, buf, &mut *scene);
        overlaid |= blame_card::render_blame_card(stoat, buf, &mut *scene);
        overlaid |= signature_help::render_signature_help(stoat, buf, &mut *scene);
        overlaid |= completion::render_completion(stoat, buf, &mut *scene);
        overlaid |= code_action::render_code_action(stoat, buf, &mut *scene);
        overlaid |= rename_input::render_rename_input(stoat, buf, &mut *scene);
        overlaid |= table_name_input::render_table_name_input(stoat, buf, &mut *scene);
        overlaid |= symbol_picker::render_symbol_picker(stoat, buf, &mut *scene);
    }
    // A Global Pane that holds the focus takes the next press inside the holder
    // scope, unless a session modal takes it first. The hints box lists the keys
    // that press reaches, so it reads the pane there, ahead of the borrows below.
    let (global_mode, global_hints) =
        match overlays && stoat.global_focus && painted_modal.is_none() {
            true => stoat
                .in_global(|stoat| (stoat.focused_mode().to_owned(), GlobalHints::read(stoat)))
                .unzip(),
            false => (None, None),
        };
    // The modals below paint editors of their own, and this is the same set the
    // pane path already rides down FrameCtx. Bound here because the workspace
    // borrow on the next line rules out rebuilding a FrameCtx.
    let chrome = &stoat
        .chrome
        .as_ref()
        .expect("refresh_chrome ran at the top of the frame")
        .1;
    let mode = stoat.frame_mode.as_str();
    let toggles = ToggleStates::read(stoat);
    let app = AppFlags::from_stoat(stoat);
    let preview_scale = stoat.preview_scale();
    let pool_insets = stoat.pool_insets();
    // An armed one-char chord waits on its char in a primary mode. The hints
    // box below lists the chars it takes, and a pinned pane shows that box too,
    // since the capture is one press. The read comes before the workspace
    // borrow on the next line.
    let chord = pending_chord_hints(stoat);
    let ws = &mut stoat.workspaces[stoat.active_workspace];
    if overlays {
        overlaid |= badges::render_badges(
            &ws.badges,
            &stoat.badges,
            badge_area,
            chrome_bands,
            tab_bar_rows > 0,
            &stoat.theme,
            buf,
            &mut *scene,
        );
    }
    // Each arm that paints a box paints one whenever its modal is open.
    overlaid |= painted_modal.is_some_and(ActiveModal::paints_own_box);
    let on_request = painted_modal.is_some_and(ActiveModal::hints_on_request);
    let modal_hints = stoat.key_hints_visible || !on_request;
    match painted_modal {
        Some(ActiveModal::QuitConfirm) => {
            if let Some(modal) = &stoat.quit_all_confirm {
                quit_all_confirm::render_quit_all_confirm(
                    modal,
                    &stoat.theme,
                    full,
                    buf,
                    &mut *scene,
                );
                cached_modal_hints(
                    &mut stoat.hints_cache,
                    &stoat.keymap,
                    mode,
                    "quit_confirm",
                    None,
                    Some("quit"),
                    on_request,
                    toggles,
                    &stoat.theme,
                    full,
                    status_rows,
                    chrome_bands,
                    buf,
                    &mut *scene,
                );
            }
        },
        Some(ActiveModal::CheckoutConfirm) => {
            if let Some(confirm) = &mut stoat.checkout_confirm {
                if let Some(preview) = confirm.behind.as_mut() {
                    commit_preview::render_commit_preview_modal(
                        preview,
                        stoat_state::commit_picker::now_epoch(&stoat.executor),
                        &stoat.theme,
                        preview_dials,
                        full,
                        tab_bar_rows,
                        buf,
                        &mut *scene,
                    );
                }
                checkout_confirm::render_checkout_confirm(
                    confirm,
                    &stoat.theme,
                    full,
                    buf,
                    &mut *scene,
                );
                if modal_hints {
                    cached_modal_hints(
                        &mut stoat.hints_cache,
                        &stoat.keymap,
                        mode,
                        "checkout_confirm",
                        None,
                        Some("check out"),
                        on_request,
                        toggles,
                        &stoat.theme,
                        full,
                        status_rows,
                        chrome_bands,
                        buf,
                        &mut *scene,
                    );
                }
            }
        },
        Some(ActiveModal::TableDrop) => {
            if let Some(confirm) = &stoat.table_drop {
                table_drop::render_table_drop(confirm, &stoat.theme, full, buf, &mut *scene);
                if modal_hints {
                    cached_modal_hints(
                        &mut stoat.hints_cache,
                        &stoat.keymap,
                        mode,
                        catalog::DROP_MODAL,
                        None,
                        Some("drop"),
                        on_request,
                        toggles,
                        &stoat.theme,
                        full,
                        status_rows,
                        chrome_bands,
                        buf,
                        &mut *scene,
                    );
                }
            }
        },
        Some(ActiveModal::CommitPreview) => {
            if let Some(preview) = &mut stoat.commit_preview {
                commit_preview::render_commit_preview_modal(
                    preview,
                    stoat_state::commit_picker::now_epoch(&stoat.executor),
                    &stoat.theme,
                    preview_dials,
                    full,
                    tab_bar_rows,
                    buf,
                    &mut *scene,
                );
                if modal_hints {
                    cached_modal_hints(
                        &mut stoat.hints_cache,
                        &stoat.keymap,
                        mode,
                        "commit_preview",
                        None,
                        Some("preview"),
                        on_request,
                        toggles,
                        &stoat.theme,
                        full,
                        status_rows,
                        chrome_bands,
                        buf,
                        &mut *scene,
                    );
                }
            }
        },
        Some(ActiveModal::WorkspacePicker) => {
            if let Some(picker) = &mut stoat.workspace_picker {
                workspace_picker::render_workspace_picker(
                    picker,
                    ws,
                    &stoat.theme,
                    chrome,
                    full,
                    buf,
                    &mut *scene,
                );
                if modal_hints {
                    cached_modal_hints(
                        &mut stoat.hints_cache,
                        &stoat.keymap,
                        mode,
                        "workspace_picker",
                        None,
                        Some("picker"),
                        on_request,
                        toggles,
                        &stoat.theme,
                        full,
                        status_rows,
                        chrome_bands,
                        buf,
                        &mut *scene,
                    );
                }
            }
        },
        Some(ActiveModal::GitStatus) => {
            let strip = stoat
                .surface
                .ledger
                .git_status_strip
                .as_ref()
                .map(|strip| strip.content_id());
            let palette = stoat.minimap_class_table.palette();
            let minimap = status_strip_look
                .zip(strip)
                .map(|(look, content_id)| git_status::status_minimap(look, palette, content_id));
            if let Some(panel) = &mut stoat.git_status {
                git_status::render_git_status(
                    panel,
                    &stoat.theme,
                    full,
                    preview_dials,
                    minimap,
                    buf,
                    &mut *scene,
                );
                if modal_hints {
                    cached_modal_hints(
                        &mut stoat.hints_cache,
                        &stoat.keymap,
                        mode,
                        "git_status",
                        None,
                        Some("status"),
                        on_request,
                        toggles,
                        &stoat.theme,
                        full,
                        status_rows,
                        chrome_bands,
                        buf,
                        &mut *scene,
                    );
                }
            }
        },
        Some(ActiveModal::JobGlance) => {
            if let Some(glance) = &stoat.job_glance
                && let Some(cmd) = ws.cmds.get(glance.cmd)
            {
                let cell_width = scene.pixel_rows().map(|(cell, _)| cell[0]);
                let chip = stoat
                    .surface
                    .tray_spans
                    .iter()
                    .find(|span| span.cmd == glance.cmd);
                let right = chip.map_or(full.right() - 1, |span| span.right_edge(cell_width));
                if let Some(rect) = job_glance::glance_rect(full, tab_bar_rows, right) {
                    job_glance::render_job_glance(
                        cmd,
                        rect,
                        chip,
                        chrome_bands,
                        &stoat.theme,
                        buf,
                        &mut *scene,
                    );
                }
                if modal_hints {
                    cached_modal_hints(
                        &mut stoat.hints_cache,
                        &stoat.keymap,
                        mode,
                        "job_glance",
                        None,
                        Some("glance"),
                        on_request,
                        toggles,
                        &stoat.theme,
                        full,
                        status_rows,
                        chrome_bands,
                        buf,
                        &mut *scene,
                    );
                }
            }
        },
        Some(ActiveModal::JobList) => {
            if let Some(list) = &mut stoat.job_list {
                job_list::render_job_list(list, ws, &stoat.theme, chrome, full, buf, &mut *scene);
                if modal_hints {
                    cached_modal_hints(
                        &mut stoat.hints_cache,
                        &stoat.keymap,
                        mode,
                        "job_list",
                        None,
                        Some("jobs"),
                        on_request,
                        toggles,
                        &stoat.theme,
                        full,
                        status_rows,
                        chrome_bands,
                        buf,
                        &mut *scene,
                    );
                }
            }
        },
        Some(ActiveModal::Jumplist) => {
            if let Some(picker) = &mut stoat.jumplist_picker {
                let zoom = modal_zoom_steps(&stoat.modal_zoom, ModalKind::JumplistPicker);
                let split = modal_split_share(&stoat.modal_split, ModalKind::JumplistPicker);
                jumplist_picker::render_jumplist_picker(
                    picker,
                    ws,
                    &stoat.theme,
                    chrome,
                    full,
                    zoom,
                    split,
                    buf,
                    &mut *scene,
                );
                if modal_hints {
                    cached_modal_hints(
                        &mut stoat.hints_cache,
                        &stoat.keymap,
                        mode,
                        "jumplist",
                        None,
                        None,
                        on_request,
                        toggles,
                        &stoat.theme,
                        full,
                        status_rows,
                        chrome_bands,
                        buf,
                        &mut *scene,
                    );
                }
            }
        },
        Some(ActiveModal::WalkthroughPicker) => {
            if let Some(picker) = &mut stoat.walkthrough_picker {
                let zoom = modal_zoom_steps(&stoat.modal_zoom, ModalKind::WalkthroughPicker);
                let split = modal_split_share(&stoat.modal_split, ModalKind::WalkthroughPicker);
                walkthrough_picker::render_walkthrough_picker(
                    picker,
                    ws,
                    &stoat.theme,
                    chrome,
                    full,
                    zoom,
                    split,
                    buf,
                    &mut *scene,
                );
                if modal_hints {
                    cached_modal_hints(
                        &mut stoat.hints_cache,
                        &stoat.keymap,
                        mode,
                        "walkthrough_picker",
                        None,
                        None,
                        on_request,
                        toggles,
                        &stoat.theme,
                        full,
                        status_rows,
                        chrome_bands,
                        buf,
                        &mut *scene,
                    );
                }
            }
        },
        Some(ActiveModal::QueryFinder) => {
            if let Some(finder) = &mut stoat.query_finder {
                query_finder::render(finder, ws, &stoat.theme, chrome, buf, &mut *scene);
                if modal_hints {
                    cached_modal_hints(
                        &mut stoat.hints_cache,
                        &stoat.keymap,
                        mode,
                        "query_finder",
                        None,
                        None,
                        on_request,
                        toggles,
                        &stoat.theme,
                        full,
                        status_rows,
                        chrome_bands,
                        buf,
                        &mut *scene,
                    );
                }
            }
        },
        Some(ActiveModal::PaneFinder) => {
            if let Some(finder) = &mut stoat.pane_finder {
                let zoom = modal_zoom_steps(&stoat.modal_zoom, ModalKind::PaneFinder);
                let split = modal_split_share(&stoat.modal_split, ModalKind::PaneFinder);
                pane_finder::render_pane_finder(
                    finder,
                    ws,
                    &stoat.theme,
                    chrome,
                    full,
                    zoom,
                    split,
                    buf,
                    &mut *scene,
                );
                if modal_hints {
                    cached_modal_hints(
                        &mut stoat.hints_cache,
                        &stoat.keymap,
                        mode,
                        "pane_finder",
                        None,
                        None,
                        on_request,
                        toggles,
                        &stoat.theme,
                        full,
                        status_rows,
                        chrome_bands,
                        buf,
                        &mut *scene,
                    );
                }
            }
        },
        Some(ActiveModal::Diagnostics) => {
            if let Some(picker) = &mut stoat.diagnostics_picker {
                let zoom = modal_zoom_steps(&stoat.modal_zoom, ModalKind::DiagnosticsPicker);
                let split = modal_split_share(&stoat.modal_split, ModalKind::DiagnosticsPicker);
                let git_root = ws.git_root.clone();
                diagnostics_picker::render_diagnostics_picker(
                    picker,
                    ws,
                    &git_root,
                    &stoat.theme,
                    chrome,
                    full,
                    zoom,
                    split,
                    buf,
                    &mut *scene,
                );
                if modal_hints {
                    cached_modal_hints(
                        &mut stoat.hints_cache,
                        &stoat.keymap,
                        mode,
                        "diagnostics",
                        None,
                        None,
                        on_request,
                        toggles,
                        &stoat.theme,
                        full,
                        status_rows,
                        chrome_bands,
                        buf,
                        &mut *scene,
                    );
                }
            }
        },
        Some(ActiveModal::CommitPicker) => {
            if let Some(picker) = &mut stoat.commit_picker {
                let zoom = modal_zoom_steps(&stoat.modal_zoom, ModalKind::CommitPicker);
                let split = modal_split_share(&stoat.modal_split, ModalKind::CommitPicker);
                commit_picker::render_commit_picker(
                    picker,
                    ws,
                    &stoat.theme,
                    chrome,
                    full,
                    zoom,
                    split,
                    preview_dials,
                    buf,
                    &mut *scene,
                );
                if modal_hints {
                    cached_modal_hints(
                        &mut stoat.hints_cache,
                        &stoat.keymap,
                        mode,
                        "commit_picker",
                        None,
                        None,
                        on_request,
                        toggles,
                        &stoat.theme,
                        full,
                        status_rows,
                        chrome_bands,
                        buf,
                        &mut *scene,
                    );
                }
            }
        },
        Some(ActiveModal::Location) => {
            if let Some(picker) = &mut stoat.location_picker {
                let zoom = modal_zoom_steps(&stoat.modal_zoom, ModalKind::LocationPicker);
                let split = modal_split_share(&stoat.modal_split, ModalKind::LocationPicker);
                let git_root = ws.git_root.clone();
                location_picker::render_location_picker(
                    picker,
                    ws,
                    &git_root,
                    &stoat.theme,
                    chrome,
                    full,
                    zoom,
                    split,
                    buf,
                    &mut *scene,
                );
                if modal_hints {
                    cached_modal_hints(
                        &mut stoat.hints_cache,
                        &stoat.keymap,
                        mode,
                        "location",
                        None,
                        Some("locations"),
                        on_request,
                        toggles,
                        &stoat.theme,
                        full,
                        status_rows,
                        chrome_bands,
                        buf,
                        &mut *scene,
                    );
                }
            }
        },
        Some(ActiveModal::FileFinder) => {
            if let Some(finder) = &mut stoat.file_finder {
                let zoom = modal_zoom_steps(&stoat.modal_zoom, ModalKind::FileFinder);
                let split = stoat.modal_split.get(&ModalKind::FileFinder).copied();
                file_finder::render_file_finder(
                    finder,
                    ws,
                    stoat.home.as_deref(),
                    &stoat.settings.data_view_open,
                    &stoat.theme,
                    chrome,
                    full,
                    zoom,
                    split,
                    preview_scale,
                    pool_insets,
                    buf,
                    &mut *scene,
                );
                if modal_hints {
                    cached_modal_hints(
                        &mut stoat.hints_cache,
                        &stoat.keymap,
                        mode,
                        "finder",
                        Some(finder.scope().context_name()),
                        None,
                        on_request,
                        toggles,
                        &stoat.theme,
                        full,
                        status_rows,
                        chrome_bands,
                        buf,
                        &mut *scene,
                    );
                }
            }
        },
        Some(ActiveModal::SymbolFinder) => {
            if let Some(finder) = &mut stoat.symbol_finder {
                symbol_finder::render_symbol_finder(
                    finder,
                    ws,
                    &stoat.theme,
                    stoat.theme_epoch,
                    chrome,
                    &stoat.language_registry,
                    full,
                    modal_zoom_steps(&stoat.modal_zoom, ModalKind::SymbolFinder),
                    modal_split_share(&stoat.modal_split, ModalKind::SymbolFinder),
                    buf,
                    &mut *scene,
                );
                if modal_hints {
                    cached_modal_hints(
                        &mut stoat.hints_cache,
                        &stoat.keymap,
                        mode,
                        "symbols",
                        None,
                        None,
                        on_request,
                        toggles,
                        &stoat.theme,
                        full,
                        status_rows,
                        chrome_bands,
                        buf,
                        &mut *scene,
                    );
                }
            }
        },
        Some(ActiveModal::CodeSearch) => {
            if let Some(finder) = &mut stoat.code_search {
                let zoom = modal_zoom_steps(&stoat.modal_zoom, ModalKind::CodeSearch);
                let split = modal_split_share(&stoat.modal_split, ModalKind::CodeSearch);
                code_search::render_code_search(
                    finder,
                    ws,
                    &stoat.theme,
                    chrome,
                    full,
                    zoom,
                    split,
                    buf,
                    &mut *scene,
                );
                if modal_hints {
                    cached_modal_hints(
                        &mut stoat.hints_cache,
                        &stoat.keymap,
                        mode,
                        "code_search",
                        None,
                        None,
                        on_request,
                        toggles,
                        &stoat.theme,
                        full,
                        status_rows,
                        chrome_bands,
                        buf,
                        &mut *scene,
                    );
                }
            }
        },
        Some(modal @ (ActiveModal::Palette | ActiveModal::RunBlock)) => {
            if let Some(palette) = &mut stoat.command_palette {
                let hints_name = modal.context_str();
                let zoom = modal_zoom_steps(&stoat.modal_zoom, ModalKind::Palette);
                let now = stoat_state::commit_picker::now_epoch(&stoat.executor);
                command_palette::render_command_palette(
                    palette,
                    ws,
                    stoat.home.as_deref(),
                    &stoat.settings.data_view_open,
                    &stoat.theme,
                    chrome,
                    full,
                    zoom,
                    preview_scale,
                    now,
                    &stoat.cli_specs,
                    pool_insets,
                    buf,
                    &mut *scene,
                );
                if modal_hints {
                    cached_modal_hints(
                        &mut stoat.hints_cache,
                        &stoat.keymap,
                        mode,
                        hints_name,
                        None,
                        None,
                        on_request,
                        toggles,
                        &stoat.theme,
                        full,
                        status_rows,
                        chrome_bands,
                        buf,
                        &mut *scene,
                    );
                }
            }
        },
        Some(ActiveModal::Help) => {
            if let Some(help) = &stoat.help {
                help::render_help(
                    help,
                    mode,
                    ws,
                    &stoat.theme,
                    chrome,
                    full,
                    modal_zoom_steps(&stoat.modal_zoom, ModalKind::Help),
                    buf,
                    &mut *scene,
                );
                if modal_hints {
                    cached_modal_hints(
                        &mut stoat.hints_cache,
                        &stoat.keymap,
                        mode,
                        "help",
                        None,
                        None,
                        on_request,
                        toggles,
                        &stoat.theme,
                        full,
                        status_rows,
                        chrome_bands,
                        buf,
                        &mut *scene,
                    );
                }
            }
        },
        // The transient text inputs paint no centered box. Rename and TableName
        // paint in the popup section further down, and the others in the focused
        // pane's status bar. All of them leave the box to the key-hints branch
        // below, which lists the input's own keys.
        Some(
            ActiveModal::Rename
            | ActiveModal::TableName
            | ActiveModal::Search
            | ActiveModal::SplitSelection
            | ActiveModal::FilterSelections
            | ActiveModal::ShellInput,
        )
        | None => {},
    }

    let mode = global_mode.as_deref().unwrap_or(mode);
    let (screen, pinned, touring) = match &global_hints {
        Some(global) => (global.screen, global.pinned, global.touring),
        None => (screen, focused_pane_pinned(ws), ws.walkthrough.is_some()),
    };
    // A pinned chord repeats until Escape, so the box it auto-shows would sit
    // over the text for the whole run rather than for the one press an unpinned
    // chord takes. The toggle read below still forces it on.
    let pin_hidden =
        stoat.settings.ui_pin_hides_hints.unwrap_or(true) && (pinned || app::is_pinned_mode(mode));
    // A screen that keeps its box up shows it until the toggle hides it, and the
    // toggle forces a box on anywhere else.
    let toggled = match keeps_hints_up(screen, touring) {
        true => !stoat.screen_hints_hidden,
        false => stoat.key_hints_visible,
    };
    // A chord mode that no pin hides, and an armed chord, show the box whatever
    // the toggle holds, so the toggle does not hide that box.
    let auto_shown = (!PRIMARY_MODES.contains(&mode) && !pin_hidden)
        || screen == Some("review")
        || chord.is_some();

    if overlays
        && !painted_modal.is_some_and(ActiveModal::paints_own_box)
        && mode != PANE_PICKER_MODE
        && (auto_shown || toggled)
    {
        // The space_pane_display chord paints its own digit badges below, and
        // the auto-shown hint box would only stack an eleven-row overlay over
        // them. The guard above keeps it suppressed even when the `?` key-hints
        // toggle is on.
        let (flags, pane, token, focus) = match global_hints {
            Some(global) => (global.flags, global.pane, global.token, global.focus),
            None => (
                Flags::from_workspace(ws).with_app(app),
                pane_predicate(ws),
                cursor_token(ws),
                focus_flags(ws, &stoat.diagnostics, &stoat.lsp_registry),
            ),
        };
        let own_box = screen_own_box(screen, mode, touring);
        // Only a transient text input gets here with a modal. The keys beneath
        // it rest until it closes, so the box lists none of them.
        let modal = painted_modal.map(ActiveModal::context_str);
        let key = hints_cache_key(
            mode,
            screen,
            pane,
            &flags,
            token,
            &focus,
            modal,
            None,
            chord.as_ref().map(|chord| chord.title),
            pin_hidden,
        );

        let missed = stoat.hints_cache.as_ref().map(|c| c.key) != Some(key);
        if missed {
            let state = StoatKeymapState::with_flags(mode, flags)
                .with_view(screen)
                .with_pane(pane)
                .with_token(token)
                .with_focus_flags(focus);
            let state = match modal {
                Some(modal) => state.with_modal(modal),
                None => state,
            };
            // An armed chord takes either footer key as its char, and the toggle
            // hides no box that shows on its own.
            let footer_keys = match (chord.is_some(), auto_shown) {
                (true, _) => key_hints::FooterKeys::default(),
                (false, true) => key_hints::FooterKeys {
                    hide: None,
                    ..hints_footer_keys(&stoat.keymap, &state, mode)
                },
                (false, false) => hints_footer_keys(&stoat.keymap, &state, mode),
            };
            let rows = match &chord {
                Some(chord) => hints::chord_rows(chord),
                None => hint_rows(&stoat.keymap, &state, mode, screen, own_box, pane),
            };
            stoat.hints_cache = Some(key_hints::HintsCache::new(key, rows, footer_keys));
        }

        let conflict_footer = conflict_position
            .filter(|_| own_box == Some("conflict"))
            .map(|position| hints::HintsFooter {
                text: format!(
                    "chunk {} / {}",
                    position
                        .chunk_at
                        .map_or_else(|| "-".to_string(), |at| at.to_string()),
                    position.chunk_total,
                ),
                style: stoat.theme.get(stoat_state::theme::scope::UI_TEXT),
            });
        let diff_footer = hunk_position
            .filter(|_| own_box == Some("diff"))
            .map(|position| hints::HintsFooter {
                text: format!(
                    "hunk {}/{}",
                    position
                        .hunk_at
                        .map_or_else(|| "-".to_string(), |at| at.to_string()),
                    position.hunk_total,
                ),
                style: stoat.theme.get(stoat_state::theme::scope::UI_TEXT),
            });
        let footer = conflict_footer.as_ref().or(diff_footer.as_ref());

        let hint_label = match chord {
            Some(chord) => chord.title,
            None => own_box.unwrap_or(mode),
        };
        let cache = stoat.hints_cache.as_mut().expect("cache populated above");
        let subtitle = hints_subtitle(chord.is_some(), own_box.is_some(), cache.rows.len());
        hints::render_hints_grouped(
            hint_label,
            &subtitle,
            cache,
            footer,
            toggles,
            &stoat.theme,
            full,
            status_rows,
            chrome_bands,
            buf,
            &mut *scene,
        );
        overlaid = true;
    }

    if picker {
        render_pane_id_badges(stoat, buf, scene);
        overlaid = true;
    }
    scene.end_lane();

    let captures = match overlaid {
        true => Vec::new(),
        false => frame_holds
            .iter()
            .filter_map(|hold| {
                let entry = stoat.surface.pane_cache.get(&hold.pane)?;
                Some((hold.rect, entry.changed_tick))
            })
            .collect(),
    };
    (frame_holds, captures)
}

/// The state the hints box reads from a Global Pane that holds the focus.
///
/// A press on that pane resolves inside [`Stoat::in_global`], against the
/// holder with the window's column seated. The box reads the same state there,
/// so it lists the keys that press reaches rather than the session's. Each
/// field is one the box reads from the session's workspace for a session pane.
struct GlobalHints {
    screen: Option<&'static str>,
    pinned: bool,
    touring: bool,
    pane: Option<&'static str>,
    flags: Flags,
    token: Option<Option<stoat_state::lsp::LspSymbolKind>>,
    focus: FocusFlags,
}

impl GlobalHints {
    /// Read the box's state from the active workspace, which is the holder
    /// inside [`Stoat::in_global`].
    fn read(stoat: &Stoat) -> Self {
        let ws = stoat.active_workspace();
        Self {
            screen: stoat_state::keymap_state::view_predicate(ws),
            pinned: focused_pane_pinned(ws),
            touring: ws.walkthrough.is_some(),
            pane: pane_predicate(ws),
            flags: Flags::from_workspace(ws).with_app(AppFlags::from_stoat(stoat)),
            token: cursor_token(ws),
            focus: focus_flags(ws, &stoat.diagnostics, &stoat.lsp_registry),
        }
    }
}

/// The rows the hints box lists from `state`, its bindings grouped by action.
///
/// A screen with its own box, which `own_box` names only in a primary mode,
/// scopes to the bindings that name its view, such as `view == conflict`. The
/// screen rides on the editor's modes, so its mode alone names the editor's
/// keys rather than the screen's. A terminal or agent pane at rest sends every
/// other key to its child, so it scopes to the bindings that name its pane
/// kind. A primary mode narrows to the chord entries and the context-bound
/// keys, because the whole editor keymap is what the help screen is for. A
/// chord sub-mode, the walkthrough's among them, lists the keys its own mode
/// binds, so the root keys every mode answers stay off its box.
///
/// A chord's binding that only returns to a primary mode is its exit, the
/// Escape every chord binds, so it makes no row. In a primary mode such a
/// binding is an entry, as `v` enters select mode, and keeps its row.
fn hint_rows(
    keymap: &stoat_state::keymap::Keymap,
    state: &dyn KeymapState,
    mode: &str,
    screen: Option<&str>,
    own_box: Option<&str>,
    pane: Option<&str>,
) -> Vec<key_hints::HintRow> {
    let (raw, chord) = if let Some(view) = screen.filter(|_| own_box.is_some()) {
        (keymap.scoped_bindings(state, "view", view), false)
    } else if let Some(kind @ ("terminal" | "agent")) = pane.filter(|_| mode == "normal") {
        (keymap.scoped_bindings(state, "pane", kind), false)
    } else if PRIMARY_MODES.contains(&mode) {
        // Wheel gestures are left out. This overlay affords pressing one of the
        // keys it lists, which a notch is not. Width is also the scarce
        // resource here, because a large chord already fills two columns and a
        // third overflows any ordinary terminal. The help screen reads the
        // unfiltered set, so nothing is hidden from a reader looking for it.
        let keys = keymap
            .context_bindings(state, PRIMARY_MODES)
            .into_iter()
            .filter(|(key, ..)| key.wheel.is_none())
            .map(|(key, actions, label)| (key.display_label(), actions, label))
            .collect();
        (keys, false)
    } else {
        (keymap.scoped_bindings(state, "mode", mode), true)
    };
    let bindings: Vec<(&str, String, Option<Toggle>)> = raw
        .iter()
        .filter(|(_, actions, _)| !(chord && only_enters_primary_mode(actions)))
        .map(|(key, actions, label)| {
            (
                key.as_str(),
                binding_display_desc(actions, *label),
                toggle::binding_toggle(actions),
            )
        })
        .collect();
    hints::group_by_action(&bindings)
}

/// Whether `screen` keeps a hints box up while it is in the foreground.
///
/// The conflict screen, the diff view, and the changes view keep one up. Their
/// box shows with the hints toggle off, and the toggle hides it there instead.
///
/// With `touring` set, a tour is open, and the diff and changes views leave
/// their box to the toggle. The box covers the lower right of the view and
/// hides a stop whose code sits there, and the tour's own slide and box guide
/// the reader.
pub fn keeps_hints_up(screen: Option<&str>, touring: bool) -> bool {
    match screen {
        Some("conflict") => true,
        Some("diff" | "diff_changes") => !touring,
        _ => false,
    }
}

/// The screen whose own hints box shows over `screen` in `mode`, named as the
/// box's title.
///
/// Only a screen that [`keeps_hints_up`] has a box of its own, so a box that
/// the toggle forces on during a tour reads as the mode's. The conflict
/// screen's box lists the screen's bindings, and the diff and changes views
/// share the `diff` box, which lists the editor's keys. Either box shows in a
/// primary mode only, because the bindings it lists do not apply in a chord.
/// A chord sub-mode over any of the three screens shows the mode's own box in
/// its place, under the mode's title.
fn screen_own_box(screen: Option<&str>, mode: &str, touring: bool) -> Option<&'static str> {
    if !keeps_hints_up(screen, touring) {
        return None;
    }
    match screen {
        Some("conflict") if PRIMARY_MODES.contains(&mode) => Some("conflict"),
        Some("diff" | "diff_changes") if PRIMARY_MODES.contains(&mode) => Some("diff"),
        _ => None,
    }
}

/// The subtitle of a hints box that lists `rows` rows.
///
/// An armed chord's box names what it waits on. A screen's own box says that
/// it stays up. Any other box counts its keys.
fn hints_subtitle(chord: bool, screen_box: bool, rows: usize) -> Cow<'static, str> {
    match (chord, screen_box) {
        (true, _) => Cow::Borrowed("waiting on a char"),
        (false, true) => Cow::Borrowed("stays up on this view"),
        (false, false) => Cow::Owned(hints::key_count(rows)),
    }
}

/// The keys the hints box's footer names, the one that hides the box from
/// `state` and the one that opens the full help.
///
/// In a primary `mode` the help key reads from a bare normal-mode state,
/// because that is where a reader goes to press it. A chord mode reads it from
/// its own `state`, because the chord takes its keys first. A chord that binds
/// `?` to an action of its own then names its way out and the help key, such
/// as `Esc ?`.
fn hints_footer_keys(
    keymap: &stoat_state::keymap::Keymap,
    state: &dyn KeymapState,
    mode: &str,
) -> key_hints::FooterKeys {
    let help = match PRIMARY_MODES.contains(&mode) {
        true => keymap.key_for_action(
            &StoatKeymapState::with_flags("normal", Flags::default()),
            "OpenHelp",
        ),
        false => keymap.key_for_action(state, "OpenHelp"),
    };
    key_hints::FooterKeys {
        hide: keymap.key_for_action(state, "ToggleKeyHints"),
        help,
    }
}

/// The content store and palette the single band declares for the tracked
/// split pane of `ws`, or `None` with no tracked pane.
///
/// An editor's strip shows what [`MinimapChrome::editor_strip`] answers. A
/// changes view's strip shows the workspace's changes view document, and a
/// data diff's strip its row pairs. All three take the syntax palette.
///
/// See also:
/// - [`Workspace::refresh_band_pane`] for which pane the band tracks.
fn single_band_content<'a>(
    ws: &Workspace,
    chrome: MinimapChrome<'a>,
) -> Option<(u32, &'a [[u8; 3]])> {
    match *ws.band_view()? {
        View::Editor(editor_id) => {
            let editor = ws.editors.get(editor_id)?;
            let (content_id, _) = chrome.editor_strip(editor_id, editor)?;
            Some((content_id, chrome.palette))
        },
        View::DiffChanges(_) => Some((chrome.diff_changes_content?, chrome.palette)),
        View::DataDiff(id) => Some((chrome.data_diff_strip(id)?, chrome.palette)),
        _ => None,
    }
}

/// The content id of the Coverage Rail the single band over `ws` shows in its
/// last cell, `None` while the tracked editor's or changes view's strip fits
/// and with no tracked pane.
///
/// A tracked data diff answers `None` too, since its strip holds no rail.
fn single_band_rail(ws: &Workspace, chrome: MinimapChrome<'_>) -> Option<u32> {
    match *ws.band_view()? {
        View::Editor(editor_id) => {
            let editor = ws.editors.get(editor_id)?;
            chrome.editor_strip(editor_id, editor)?.1
        },
        View::DiffChanges(_) => chrome.diff_changes_rail,
        _ => None,
    }
}

/// The status row of the split pane over `area`, the last of the `rows` rows
/// under the pane, over its columns.
///
/// Every pane has `rows` free rows under it, the gap between it and a stacked
/// sibling or the rows that [`Stoat::layout_size`] leaves at the window's
/// bottom, so a status row takes nothing from the panes. A band's two rows put
/// the status row under the spare row. A pane flush against the single
/// minimap `band`, over the band's rows, runs its row under the band too,
/// which only the flush layout allows. `None` for an empty area and for a
/// pane whose status row reaches past the `window`'s last row.
///
/// [`Stoat::layout_size`]: stoat_state::Stoat::layout_size
pub fn pane_status_row(area: Rect, band: Option<Rect>, window: Rect, rows: u16) -> Option<Rect> {
    let y = area.bottom() + rows.saturating_sub(1);
    if area.is_empty() || y >= window.bottom() {
        return None;
    }
    let width = match band {
        Some(band) if band.x == area.right() && band.y == area.y && band.height == area.height => {
            area.width + band.width
        },
        _ => area.width,
    };
    Some(Rect {
        y,
        height: 1,
        width,
        ..area
    })
}

/// Paint the status row of `pane`, `row`.
///
/// A split pane's row is the row the layout leaves free under its area. A
/// floating pane's is the last row inside its box, under the Island.
///
/// With `screen_over` set, a rebase, reword, or conflict screen covers the
/// pane, and the row names that screen. A commits view's row names the commits
/// screen and its selected commit. Every other view shows its pane status.
#[allow(clippy::too_many_arguments)]
fn render_pane_status_row(
    pane: &Pane,
    is_focused: bool,
    screen_over: bool,
    row: Rect,
    ctx: PaneCtx<'_>,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let PaneCtx {
        editors,
        buffers,
        terms,
        commit_lists,
        diff_changes_views,
        tables,
        data_diffs,
        ..
    } = ctx;
    if screen_over {
        pane::render_overlay_status(row, is_focused, frame.screen, None, frame, buf, scene);
        return;
    }
    if let View::Commits(id) = pane.view {
        let subject = commit_lists.get(id).and_then(commits::status_subject);
        pane::render_overlay_status(
            row,
            is_focused,
            Some("commits"),
            subject.as_ref(),
            frame,
            buf,
            scene,
        );
        return;
    }

    let status = pane::status_row(
        pane,
        row,
        is_focused,
        frame,
        editors,
        buffers,
        terms,
        diff_changes_views,
        tables,
        data_diffs,
    );
    pane::render_pane_status(pane, frame, editors, &status, buf, scene);
}

/// The scene lane of a pane's content, which holds its gutter, its minimap
/// strip, and the cards it pops out.
///
/// Lane 0 stays below every pane for the tab bar, and [`STATUS_LANE`] and
/// [`OVERLAY_LANE`] above them, so a cursor move that redraws only the status
/// rows sends only those rows.
pub fn content_lane(pane_index: u32) -> u32 {
    1 + pane_index
}

/// Paint the rebase, reword, or conflict `screen` over `pane`, in place of the
/// pane's view.
///
/// The screen's content clears to the editor surface and takes the pane's
/// island, as [`pane::render_pane`] does for a view. A floating pane passes
/// its content frame, so the island takes the float's sides.
fn render_overlay_screen(
    pane: &Pane,
    screen: Option<&str>,
    is_focused: bool,
    state: OverlayScreenState<'_>,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let content = pane.area;
    clear_surface(content, buf, frame.theme);
    if frame.islands && scene.live() {
        pane::render_island(content, frame, scene);
    }
    let OverlayScreenState {
        rebase,
        rebase_active,
        editors,
    } = state;

    if screen == Some("rebase") {
        if let Some(state) = rebase {
            rebase::render_rebase(pane, state, frame, buf, &mut *scene);
        }
    } else if screen == Some("reword") {
        let reword_ctx = rebase_active
            .and_then(|a| a.pause.as_ref())
            .and_then(|p| match p {
                RebasePause::Reword {
                    cherry_picked_commit,
                    original_message,
                    input,
                } => Some((
                    cherry_picked_commit.clone(),
                    original_message.clone(),
                    input.editor_id,
                )),
                _ => None,
            });
        if let Some((sha, orig, editor_id)) = reword_ctx
            && let Some(editor) = editors.get_mut(editor_id)
        {
            reword::render_reword(pane, is_focused, editor, &sha, &orig, frame, buf);
        }
    } else if screen == Some("rebase_conflict")
        && let Some(active) = rebase_active
    {
        conflict::render_conflict(pane, active, frame, buf, &mut *scene);
    }
}

/// The pane that a rebase, reword, or conflict screen paints over.
///
/// The screen covers the focused pane alone, so every other pane keeps
/// painting beside it. `None` while no such screen is up.
pub(crate) fn overlay_pane(ws: &Workspace) -> Option<PaneId> {
    match stoat_state::keymap_state::view_predicate(ws) {
        Some("rebase" | "reword" | "rebase_conflict") => Some(ws.panes.focus()),
        _ => None,
    }
}

/// Drop where the focused pane's last paint put its text and its cursor on
/// screen.
///
/// The popups over the pane and the terminal cursor go by that place. A query
/// over a file's text holds the cursor while it takes the keys, and the popups
/// still go by the text, so both editors forget it.
fn forget_focused_place(ws: &mut Workspace) {
    let text = match ws.panes.pane(ws.panes.focus()).view {
        View::Editor(id) => Some(id),
        _ => None,
    };
    let cursor = ws.focused_editor().map(|(id, _)| id);

    for id in text.into_iter().chain(cursor) {
        if let Some(editor) = ws.editors.get_mut(id) {
            editor.text_rect = None;
            editor.cursor_screen_cell = None;
        }
    }
}

/// Hash the keymap-state inputs that decide which bindings are active into a
/// cache key. An unchanged key means the same hints list, so the binding walk
/// and regrouping can be skipped.
///
/// `chord` is the title of an armed chord whose own table takes the place of
/// the keymap's rows.
///
/// `pin_hidden` is whether a pin hides a chord mode's box. A pinned box shows
/// only for the toggle, so the toggle hides it, and its footer names the hide
/// key that an unpinned chord box leaves out.
#[allow(clippy::too_many_arguments)]
pub fn hints_cache_key(
    mode: &str,
    screen: Option<&str>,
    pane: Option<&str>,
    flags: &Flags,
    token: Option<Option<stoat_state::lsp::LspSymbolKind>>,
    focus: &FocusFlags,
    modal: Option<&str>,
    scope: Option<&str>,
    chord: Option<&str>,
    pin_hidden: bool,
) -> u64 {
    let mut hasher = DefaultHasher::new();
    mode.hash(&mut hasher);
    screen.hash(&mut hasher);
    pane.hash(&mut hasher);
    flags.hash(&mut hasher);
    token.hash(&mut hasher);
    focus.hash(&mut hasher);
    modal.hash(&mut hasher);
    scope.hash(&mut hasher);
    pin_hidden.hash(&mut hasher);
    chord.hash(&mut hasher);
    hasher.finish()
}

/// The hints box of the one-char chord that waits on the next key, or `None`
/// while no chord is armed.
///
/// The arms follow the order in which `handle_key` consumes the chords, so the
/// box names the chord that the next key reaches.
///
/// [`Stoat::update`] compares the box before and after each event, and asks
/// for a frame when it changed.
pub fn pending_chord_hints(stoat: &Stoat) -> Option<ChordHints> {
    stoat
        .pending_macro_replay
        .map(|_| ChordHints {
            title: "replay macro",
            rows: REGISTER_HINTS,
        })
        .or_else(|| {
            stoat.pending_find.map(|(kind, _, _)| ChordHints {
                title: kind.hint_title(),
                rows: FIND_HINTS,
            })
        })
        .or_else(|| {
            stoat.pending_mark.map(|request| ChordHints {
                title: request.hint_title(),
                rows: MARK_HINTS,
            })
        })
        .or_else(|| {
            stoat.pending_replace.then_some(ChordHints {
                title: "replace with char",
                rows: REPLACE_HINTS,
            })
        })
        .or_else(|| {
            stoat.pending_surround_add.then_some(ChordHints {
                title: "surround",
                rows: SURROUND_ADD_HINTS,
            })
        })
        .or_else(|| {
            (stoat.pending_register_select || stoat.pending_insert_register).then_some(ChordHints {
                title: "register",
                rows: REGISTER_HINTS,
            })
        })
        .or_else(|| stoat.pending_surround_replace.hints())
        .or_else(|| {
            stoat.pending_surround_delete.then_some(ChordHints {
                title: "delete pair",
                rows: SURROUND_FROM_HINTS,
            })
        })
        .or_else(|| {
            stoat.pending_textobject_select.map(|(mode, _)| ChordHints {
                title: mode.hint_title(),
                rows: TEXTOBJECT_HINTS,
            })
        })
}

/// Paint a modal's hint box, reusing `cache` when its mode, modal, and scope
/// are unchanged so the scoped keymap walk and regrouping run only on a key
/// miss.
///
/// `modal` names the keymap scope to walk, which is the modal's name in
/// config. It also titles the box unless `title` overrides it, for the modals
/// whose config name is not what a reader wants to see over the hints.
///
/// `scope` is the file finder's scope, so the box shows the bindings that
/// hold in it, such as Tab in the buffer picker. Every other modal passes
/// `None`.
///
/// `on_request` is whether the modal's box waits for the hints toggle. Only
/// that box names the toggle's key in its footer, because the toggle hides no
/// other. No modal box names a help key, because the modal takes `?` first,
/// as text in its query or as a binding of its own.
#[allow(clippy::too_many_arguments)]
fn cached_modal_hints(
    cache: &mut Option<key_hints::HintsCache>,
    keymap: &stoat_state::keymap::Keymap,
    mode: &str,
    modal: &'static str,
    scope: Option<&str>,
    title: Option<&str>,
    on_request: bool,
    toggles: ToggleStates,
    theme: &stoat_state::theme::Theme,
    area: Rect,
    status_rows: u16,
    bands: bool,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let key = hints_cache_key(
        mode,
        None,
        None,
        &Flags::default(),
        None,
        &FocusFlags::default(),
        Some(modal),
        scope,
        None,
        false,
    );
    if cache.as_ref().map(|c| c.key) != Some(key) {
        let state = StoatKeymapState::with_flags(mode, Flags::default())
            .with_modal(modal)
            .with_scope(scope);
        let raw = keymap.scoped_bindings(&state, "modal", modal);
        let bindings: Vec<(&str, String, Option<Toggle>)> = raw
            .iter()
            .map(|(key, actions, label)| {
                (
                    key.as_str(),
                    binding_display_desc(actions, *label),
                    toggle::binding_toggle(actions),
                )
            })
            .collect();
        let footer_keys = key_hints::FooterKeys {
            hide: match on_request {
                true => keymap.key_for_action(&state, "ToggleKeyHints"),
                false => None,
            },
            help: None,
        };
        *cache = Some(key_hints::HintsCache::new(
            key,
            hints::group_by_action(&bindings),
            footer_keys,
        ));
    }
    let cache = cache.as_mut().expect("cache populated above");
    let subtitle = hints::key_count(cache.rows.len());
    hints::render_hints_grouped(
        title.unwrap_or(modal),
        &subtitle,
        cache,
        None,
        toggles,
        theme,
        area,
        status_rows,
        bands,
        buf,
        scene,
    );
}

/// A digit badge on a split pane or a float that the `space_pane_display`
/// chord reaches.
pub struct PaneBadge {
    /// The pane the digit focuses, an id of the seated window's layout.
    pub pane: PaneId,
    pub rect: Rect,
    pub digit: char,
    /// The size stoatty floats the digit at, in cells per glyph side, 6 in a
    /// pane with room.
    pub scale: u8,
}

/// The badges the Pane Picker paints on the seated window's split panes and
/// floats.
///
/// Panes are numbered through the windows in Window order, the order
/// [`Stoat::pane_numbers`] gives and [`stoat_action::FocusPane`] counts in, so
/// a window's first badge continues the count of the windows ahead of it. The
/// tenth pane reads 0 and panes past it get no badge. The one focused pane of
/// the process gets no badge and its number goes unused, so a digit reaches
/// the same pane wherever the focus sits.
///
/// A badge sits in the center of the largest free rect of its pane. A split
/// pane's free rects are its area less every float's box. A float's are its
/// box less the boxes of the floats above it, so its badge stands on its
/// plate. No badge lands on a float that is not its own, where it would read
/// as that float's number. With no float, each free rect is the whole area.
///
/// A badge's box is as tall as its digit's scale and three cells wide for each
/// two rows, so it is 9 by 6 at full size. A cell is twice as tall as it is
/// wide, so the box keeps the board's 3:4 shape. A small free rect takes the
/// largest scale whose box fits, and a pane whose free rect has room for no
/// box gets no badge.
pub fn pane_badges(stoat: &Stoat) -> Vec<PaneBadge> {
    let ws = stoat.active_workspace();
    let base = stoat.pane_number_base();
    let focused = stoat.pane_focus_here().then(|| ws.panes.focus());
    let boxes: Vec<(PaneId, Rect)> = ws
        .panes
        .float_stack()
        .into_iter()
        .filter_map(|(id, _)| Some((id, ws.panes.float_outer(id)?)))
        .collect();
    ws.panes
        .shown_panes()
        .enumerate()
        .filter(|&(_, (pane_id, _))| Some(pane_id) != focused)
        .filter_map(|(i, (pane_id, pane))| {
            let digit = pane_digit(base + i)?;
            let (home, holes) = match boxes.iter().position(|&(id, _)| id == pane_id) {
                Some(at) => (boxes[at].1, &boxes[at + 1..]),
                None => (pane.area, &boxes[..]),
            };
            let area = largest_free_rect(home, holes.iter().map(|&(_, hole)| hole))?;
            let width = |scale: u16| (3 * scale).div_ceil(2);
            let scale = (1..=6)
                .rev()
                .find(|&scale| scale <= area.height && width(scale) <= area.width)?;

            let rect = Rect::new(
                area.x + area.width.saturating_sub(width(scale)) / 2,
                area.y + area.height.saturating_sub(scale) / 2,
                width(scale),
                scale,
            );
            Some(PaneBadge {
                pane: pane_id,
                rect,
                digit,
                scale: scale as u8,
            })
        })
        .collect()
}

/// The digit of the pane at 0-based `position` in Pane Number order, 1 to 9
/// and then 0 for the tenth, and none past it.
fn pane_digit(position: usize) -> Option<char> {
    (position < 10)
        .then(|| char::from_digit(((position + 1) % 10) as u32, 10))
        .flatten()
}

/// The largest part of `home` that no rect of `holes` covers, or `None` when
/// the holes cover all of it.
///
/// Of several parts as large, the first that [`apc_emit::subtract_rect`]
/// answers wins, so a tie resolves the same way on every frame.
fn largest_free_rect(home: Rect, holes: impl Iterator<Item = Rect>) -> Option<Rect> {
    let cells = |rect: Rect| u32::from(rect.width) * u32::from(rect.height);
    holes
        .fold(vec![home], |rects, hole| {
            rects
                .into_iter()
                .flat_map(|rect| apc_emit::subtract_rect(rect, hole))
                .collect()
        })
        .into_iter()
        .filter(|rect| !rect.is_empty())
        .reduce(|best, rect| match cells(rect) > cells(best) {
            true => rect,
            false => best,
        })
}

/// Paint a large digit badge on each pane the `space_pane_display` chord
/// reaches, a split pane or a float, so the reader focuses a pane by its
/// number.
///
/// The focused pane gets no badge, since it is where the chord started, and
/// every other badge paints in the fill [`pane_badge_colors`] picks, so the
/// reachable panes stand out. Each badge is a bold [`Popover`], so a plain
/// terminal draws the cell-fallback box and stoatty floats the scaled bold
/// glyph in a box with [`BADGE_CHROME`]. The digit sits in the center of the
/// box in both forms.
///
/// [`pane_badges`] places each badge clear of the floats over its pane, and
/// the badges paint above the floats, so a float's badge stands on its plate.
fn render_pane_id_badges(stoat: &Stoat, buf: &mut Buffer, scene: &mut ApcScene) {
    let (fill, ink) = pane_badge_colors(&stoat.theme);

    for badge in pane_badges(stoat) {
        let digit = badge.digit.to_string();
        let popover = Popover {
            fill,
            border: ink,
            content_fg: ink,
            scale: badge.scale,
            offset: [0, 0],
            bold: true,
            chrome: BADGE_CHROME,
            center: true,
            content: &digit,
            spans: &[],
        };
        // The live popover has rounded corners, and a cell fill under it shows
        // past them, as the hover card's clear does. Each host draws one form.
        if scene.live() {
            popover.draw_components(badge.rect, scene);
        } else {
            clear_overhang(badge.rect, buf);
            popover.draw_fallback(badge.rect, buf);
        }
    }
}

/// The fill of a Pane Picker badge and the ink of its digit and border.
///
/// The theme's `ui.pane_picker.badge` scope gives both, its background the
/// fill and its foreground the ink. A theme that sets no RGB pair there fills
/// the badge with the focused status bar's background and inks it with the
/// editor background.
pub fn pane_badge_colors(theme: &stoat_state::theme::Theme) -> ([u8; 3], [u8; 3]) {
    let themed = theme
        .try_get(stoat_state::theme::scope::UI_PANE_PICKER_BADGE)
        .map(|style| (paint::style_rgb(style.bg), paint::style_rgb(style.fg)));
    if let Some((Some(fill), Some(ink))) = themed {
        return (fill, ink);
    }

    let fill = paint::style_rgb(
        theme
            .get(stoat_state::theme::scope::UI_STATUSBAR_FOCUSED)
            .bg,
    )
    .unwrap_or([90, 90, 110]);
    let ink = paint::style_rgb(theme.get(stoat_state::theme::scope::UI_BACKGROUND).bg)
        .unwrap_or([40, 44, 52]);
    (fill, ink)
}

#[cfg(test)]
mod badge_color_tests {
    use super::pane_badge_colors;
    use stoat_config::parse;
    use stoat_state::{app::DEFAULT_KEYMAP, theme::Theme};

    /// The theme `name` of the shipped config.
    fn load(name: &str) -> Theme {
        let (config, errors) = parse(DEFAULT_KEYMAP);
        assert!(errors.is_empty(), "parse errors: {errors:?}");
        let config = config.expect("expected successful parse");
        Theme::from_config(&config, name).expect("theme load failed")
    }

    /// The ermine Pane Picker badge fills with the accent and inks its digit
    /// and border in the chrome ground, as the PanePicker board draws it.
    #[test]
    fn the_ermine_badge_fills_with_the_accent() {
        assert_eq!(
            pane_badge_colors(&load("ermine_night")),
            ([0x7f, 0xb0, 0xff], [0x12, 0x14, 0x18]),
        );
    }

    /// A theme that sets no badge scope fills the badge with the focused
    /// status bar's background and inks it with the editor background, which
    /// default_dark sets to #636d83 and #282c34.
    #[test]
    fn a_theme_without_the_badge_scope_keeps_the_status_bar_fill() {
        assert_eq!(
            pane_badge_colors(&load("default_dark")),
            ([0x63, 0x6d, 0x83], [0x28, 0x2c, 0x34]),
        );
    }
}

#[cfg(test)]
mod type_scale_tests {
    use super::TypeScale;
    use stoat_config::parse;
    use stoat_state::theme::{Theme, TypeRole};

    #[test]
    fn the_test_build_draws_every_role_at_a_full_cell() {
        let (config, errors) =
            parse("theme t { ui.type.title = { scale: 300 }; ui.type.small.scale = 190; }");
        assert!(errors.is_empty(), "parse errors: {errors:?}");
        let theme = Theme::from_config(&config.expect("expected successful parse"), "t")
            .expect("theme load failed");
        let roles = [
            TypeRole::Title,
            TypeRole::Body,
            TypeRole::Ui,
            TypeRole::Caption,
            TypeRole::Small,
            TypeRole::Mode,
        ];

        assert_eq!(
            roles.map(|role| theme.type_scale(role)),
            [256; 6],
            "the test build draws every role at a full cell"
        );
    }
}

#[cfg(all(test, feature = "perf"))]
mod perf_tests {
    use super::{PerfSegment, perf_label};
    use std::time::Duration;
    use stoat_state::perf::PerfStats;

    #[test]
    fn capture_is_none_until_a_frame_is_painted() {
        assert!(PerfSegment::capture(&PerfStats::default()).is_none());
    }

    #[test]
    fn capture_reads_paint_and_input_percentiles_in_micros() {
        let mut perf = PerfStats::default();
        perf.record_paint(Duration::from_micros(123));
        perf.record_input_to_publish(Duration::from_micros(456));
        let seg = PerfSegment::capture(&perf).expect("data recorded");
        assert_eq!(seg.last_paint_us, 123);
        assert_eq!(seg.p95_input_us, 456);
    }

    #[test]
    fn perf_label_formats_both_values() {
        let seg = PerfSegment {
            last_paint_us: 12,
            p95_input_us: 34,
        };
        assert_eq!(perf_label(seg), " paint 12us in-p95 34us ");
    }
}

#[cfg(test)]
mod themed_blank_tests {
    use super::{
        Hold, blank_buffer, clear_modal, clear_surface, clear_themed, modal_blank, modal_fill,
        text, themed_blank,
    };
    use ratatui::{
        buffer::{Buffer, Cell},
        layout::Rect,
        style::{Color, Style},
    };
    use std::sync::Arc;
    use stoat_state::{pane::PaneId, theme::Theme, workspace::WorkspaceId};

    /// A blank job puts each hold's capture back into its rect and blanks every
    /// other cell. It drops a hold whose rect leaves the buffer, since such a
    /// hold names cells the buffer does not hold.
    #[test]
    fn a_blank_job_restores_held_rects_and_blanks_the_rest() {
        let area = Rect::new(0, 0, 4, 3);
        let held = |rect: Rect, symbol: &'static str| Hold {
            pane: (WorkspaceId::default(), PaneId::default()),
            rect,
            capture: 1,
            cells: Arc::new(vec![
                Cell::new(symbol);
                usize::from(rect.width * rect.height)
            ]),
        };
        let (inside, outside) = (
            held(Rect::new(1, 1, 2, 1), "x"),
            held(Rect::new(3, 2, 2, 1), "y"),
        );
        let mut poison = Cell::new("#");
        poison.bg = Color::Red;

        let blanked = blank_buffer(
            Buffer::filled(area, poison),
            Cell::new(" "),
            vec![inside.clone(), outside],
        );

        let mut expected = Buffer::filled(area, Cell::new(" "));
        expected[(1u16, 1u16)] = Cell::new("x");
        expected[(2u16, 1u16)] = Cell::new("x");
        let kept: Vec<Rect> = blanked.holds.iter().map(|hold| hold.rect).collect();
        assert_eq!((blanked.buffer, kept), (expected, vec![inside.rect]));
    }

    /// A theme with nothing to say about a channel leaves it at Reset, since the
    /// terminal's own default is the only answer left. That is the whole reason
    /// the blank is built from the theme rather than asserted to be opaque.
    #[test]
    fn a_channel_the_theme_omits_stays_reset() {
        let blank = themed_blank(&Theme::empty());

        assert_eq!(
            (blank.fg, blank.bg),
            (Color::Reset, Color::Reset),
            "an empty theme has nothing truer than the terminal default",
        );
    }

    /// A modal blanks its area before drawing a frame that fills nothing, so
    /// what the blank carries is what shows through the modal's empty rows.
    #[test]
    fn a_themed_clear_blanks_to_the_theme() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 4, 2));
        buf[(1u16, 1u16)].set_char('x').set_fg(Color::Green);

        let theme = {
            let src = r##"theme t { ui.background.bg = "#102030"; ui.text.fg = "#405060"; }"##;
            let (config, _) = stoat_config::parse(src);
            Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads")
        };
        clear_themed(Rect::new(1, 1, 2, 1), &mut buf, &theme);

        assert_eq!(
            (buf[(1u16, 1u16)].symbol(), buf[(1u16, 1u16)].fg),
            (" ", Color::Rgb(0x40, 0x50, 0x60)),
            "the cleared cell lost its content and took the theme's text color",
        );
        assert_eq!(
            buf[(1u16, 1u16)].bg,
            Color::Rgb(0x10, 0x20, 0x30),
            "and the theme's background",
        );
        assert_eq!(
            buf[(0u16, 1u16)].bg,
            Color::Reset,
            "a cell outside the cleared rect is left alone",
        );
    }

    /// A modal box blanks to its own style's background, and to the theme's
    /// where the style sets none, as default_dark's modal scopes do.
    #[test]
    fn clear_modal_takes_the_style_background_or_the_themed_blank() {
        let theme = {
            let src = r##"theme t { ui.background.bg = "#102030"; }"##;
            let (config, _) = stoat_config::parse(src);
            Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads")
        };
        let mut buf = Buffer::empty(Rect::new(0, 0, 2, 1));

        let filled = Style::new().bg(Color::Rgb(1, 2, 3));
        clear_modal(Rect::new(0, 0, 1, 1), &mut buf, &theme, filled);
        let border_only = Style::new().fg(Color::Rgb(9, 9, 9));
        clear_modal(Rect::new(1, 0, 1, 1), &mut buf, &theme, border_only);

        assert_eq!(
            [buf[(0u16, 0u16)].bg, buf[(1u16, 0u16)].bg],
            [Color::Rgb(1, 2, 3), Color::Rgb(0x10, 0x20, 0x30)],
            "the style's background, then the theme's for a style with none",
        );
    }

    /// A clear takes the whole of a glyph that its left edge cuts, and the
    /// cells of that glyph before the edge keep their style. A glyph that ends
    /// at the edge stays, and so does one that starts behind the area.
    #[test]
    fn a_clear_blanks_the_glyph_that_its_left_edge_cuts() {
        let texts = [
            "\u{65e5}\u{65e5}\u{65e5}\u{65e5}",
            "a\u{65e5}\u{65e5}\u{65e5}b",
            "\u{17d8}\u{65e5}\u{17d8}",
        ];
        let cleared = |x: u16| -> [String; 3] {
            let mut buf = Buffer::empty(Rect::new(4, 2, 8, 3));
            for (y, line) in (2..).zip(texts) {
                text::write_str(&mut buf, 4, y, line, Style::new().bg(Color::Blue));
            }
            clear_themed(Rect::new(x, 2, 2, 3), &mut buf, &Theme::empty());

            let mark = |cell: &Cell| match (cell.symbol(), cell.bg) {
                (" ", Color::Blue) => ".".to_owned(),
                (" ", _) => "#".to_owned(),
                (glyph, _) => glyph.replace('\u{65e5}', "w").replace('\u{17d8}', "k"),
            };
            [0, 8, 16].map(|row| buf.content[row..row + 8].iter().map(mark).collect())
        };

        assert_eq!(
            [4, 5, 6, 7, 11, 20].map(cleared),
            [
                ["##w.w.w.", "##.w.w.b", "##.w.k.."],
                [".##.w.w.", "a##w.w.b", ".##w.k.."],
                ["w.##w.w.", "a.##.w.b", "..##.k.."],
                ["w..##.w.", "aw.##w.b", "k..##k.."],
                ["w.w.w..#", "aw.w.w.#", "k..w...#"],
                ["w.w.w.w.", "aw.w.w.b", "k..w.k.."],
            ],
            "the area starts at columns 0 to 3, at the last one and past it"
        );
    }

    /// The window ground is the ground surface where a theme sets one, the
    /// chrome surface where it sets only that, and the editor surface where it
    /// sets neither.
    #[test]
    fn the_themed_blank_takes_the_ground_then_the_chrome_then_the_background() {
        let ground = load_theme(
            r##"theme t {
                ui.background.bg = "#102030";
                ui.surface.chrome.bg = "#010203";
                ui.surface.ground.bg = "#040506";
            }"##,
        );
        let chrome = load_theme(
            r##"theme t { ui.background.bg = "#102030"; ui.surface.chrome.bg = "#010203"; }"##,
        );
        let plain = load_theme(r##"theme t { ui.background.bg = "#102030"; }"##);

        assert_eq!(
            [&ground, &chrome, &plain].map(|theme| themed_blank(theme).bg),
            [
                Color::Rgb(4, 5, 6),
                Color::Rgb(1, 2, 3),
                Color::Rgb(0x10, 0x20, 0x30)
            ],
            "the ground surface, then the chrome, then the background",
        );
    }

    /// A pane's content clears to the editor surface, so a cleared cell under a
    /// chrome window takes the background while its neighbor keeps the ground.
    #[test]
    fn clear_surface_takes_the_background_under_a_chrome_window() {
        let theme = load_theme(
            r##"theme t {
                ui.background.bg = "#102030";
                ui.surface.chrome.bg = "#010203";
                ui.text.fg = "#405060";
            }"##,
        );
        let mut buf = Buffer::filled(Rect::new(0, 0, 2, 1), themed_blank(&theme));
        buf[(0u16, 0u16)].set_char('x');

        clear_surface(Rect::new(0, 0, 1, 1), &mut buf, &theme);

        let text = Color::Rgb(0x40, 0x50, 0x60);
        assert_eq!(
            [&buf[(0u16, 0u16)], &buf[(1u16, 0u16)]].map(|cell| (cell.symbol(), cell.fg, cell.bg)),
            [
                (" ", text, Color::Rgb(0x10, 0x20, 0x30)),
                (" ", text, Color::Rgb(1, 2, 3)),
            ],
            "the cleared cell on the background, beside a cell of the ground",
        );
    }

    /// A modal style with no background fills its box with the window ground,
    /// the color its blank cells take, so a box reads one surface inside and
    /// outside stoatty.
    #[test]
    fn a_modal_with_no_background_fills_with_the_window_ground() {
        let theme = load_theme(
            r##"theme t { ui.background.bg = "#102030"; ui.surface.chrome.bg = "#010203"; }"##,
        );
        let border_only = Style::new().fg(Color::Rgb(9, 9, 9));

        assert_eq!(
            (
                modal_fill(&theme, border_only),
                modal_blank(&theme, border_only).bg
            ),
            (Some([1, 2, 3]), Color::Rgb(1, 2, 3)),
            "the box's fill and its blank cells agree on the chrome ground",
        );
    }

    /// The theme `t` that `src` declares.
    fn load_theme(src: &str) -> Theme {
        let (config, _) = stoat_config::parse(src);
        Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads")
    }
}

#[cfg(test)]
mod modal_dim_tests {
    use super::{pane_fade, text_fade};

    /// An unfocused pane takes the deeper of the two fades, and a focused pane
    /// takes the modal fade alone.
    #[test]
    fn a_pane_takes_the_deeper_of_its_fades() {
        assert_eq!(
            [
                pane_fade(true, 0.8, 0.65),
                pane_fade(false, 0.8, 0.65),
                pane_fade(false, 0.1, 0.65),
                pane_fade(true, 0.8, 0.0),
            ],
            [0.65, 0.8, 0.65, 0.0]
        );
    }

    #[test]
    fn a_held_text_fades_as_far_as_an_unfocused_pane() {
        assert_eq!(
            [
                text_fade(true, 0.0, 0.5),
                text_fade(true, 0.65, 0.5),
                text_fade(false, 0.0, 0.5),
            ],
            [0.5, 0.65, 0.0]
        );
    }
}

#[cfg(test)]
mod dispatch_tests {
    use super::{hints_subtitle, keeps_hints_up, screen_own_box};

    /// A chord's box names what it waits on, even over a screen that keeps a
    /// box up. A screen's own box says that it stays up, and any other box
    /// counts its keys.
    #[test]
    fn the_hints_subtitle_follows_the_chord_the_screen_and_the_key_count() {
        assert_eq!(
            [
                hints_subtitle(true, true, 5),
                hints_subtitle(false, true, 5),
                hints_subtitle(false, false, 5),
                hints_subtitle(false, false, 1),
            ],
            [
                "waiting on a char",
                "stays up on this view",
                "5 keys",
                "1 key"
            ],
        );
    }

    /// The conflict screen's own box shows in a primary mode. The diff and
    /// changes views share the `diff` box, which shows in a primary mode with
    /// no tour open. A chord sub-mode over any of the three screens shows the
    /// mode's box.
    #[test]
    fn a_screen_s_own_box_shows_in_its_modes() {
        assert_eq!(
            [
                screen_own_box(Some("conflict"), "normal", false),
                screen_own_box(Some("conflict"), "space", false),
                screen_own_box(Some("diff"), "normal", false),
                screen_own_box(Some("diff"), "select", false),
                screen_own_box(Some("diff"), "normal", true),
                screen_own_box(Some("diff"), "space", false),
                screen_own_box(Some("diff_changes"), "normal", false),
                screen_own_box(Some("diff_changes"), "normal", true),
                screen_own_box(Some("diff_changes"), "space", false),
                screen_own_box(Some("file"), "normal", false),
                screen_own_box(None, "normal", false),
            ],
            [
                Some("conflict"),
                None,
                Some("diff"),
                Some("diff"),
                None,
                None,
                Some("diff"),
                None,
                None,
                None,
                None
            ],
        );
    }

    /// The conflict screen and the diff and changes views keep a box up, and
    /// an open tour leaves the two diff views' box to the toggle.
    #[test]
    fn an_open_tour_leaves_the_diff_view_box_to_the_toggle() {
        assert_eq!(
            [
                keeps_hints_up(Some("conflict"), true),
                keeps_hints_up(Some("diff"), false),
                keeps_hints_up(Some("diff"), true),
                keeps_hints_up(Some("diff_changes"), false),
                keeps_hints_up(Some("diff_changes"), true),
                keeps_hints_up(Some("file"), false),
                keeps_hints_up(None, false),
            ],
            [true, true, false, true, false, false, false],
        );
    }
}

#[cfg(test)]
mod serialize_tests {
    use super::{serialize_buffer, serialize_rows};
    use ratatui::{
        backend::{Backend, CrosstermBackend},
        buffer::{Buffer, Cell},
        layout::Rect,
        style::{Color, Modifier, Style},
    };
    use stoat_state::term_screen::{StyledCell, TermScreen};
    use unicode_width::UnicodeWidthStr;

    const BLANK_FG: Color = Color::Rgb(200, 200, 200);
    const BLANK_BG: Color = Color::Rgb(10, 20, 30);

    /// The cell a wide glyph covers prints nothing, so the cells after the
    /// glyph keep the columns the buffer gave them.
    #[test]
    fn cells_after_a_wide_glyph_keep_their_columns() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 6, 2));
        buf.set_string(0, 0, "a", Style::default());
        buf.set_string(0, 1, "\u{4e2d}bcde", Style::default());

        let mut screen = TermScreen::new(2, 6);
        screen.feed(&serialize_buffer(&buf));

        assert_eq!(screen.text(), "a\n\u{4e2d}bcde");
    }

    /// The first char of a glyph says how many cells it covers, as it does in
    /// the grid that takes the page. The width of the whole symbol differs for
    /// an emoji with a variation selector.
    #[test]
    fn cells_after_an_emoji_with_a_variation_selector_keep_their_columns() {
        let (heart, watch) = ("\u{2764}\u{fe0f}", "\u{231a}\u{fe0e}");
        let mut buf = themed_page(1, 7);
        for (cell, symbol) in buf
            .content
            .iter_mut()
            .zip([heart, "a", heart, " ", watch, " ", "b"])
        {
            cell.set_symbol(symbol);
        }

        let mut screen = TermScreen::new(1, 7);
        screen.feed(&serialize_buffer(&buf));

        assert_eq!(screen.text(), format!("{heart}a{heart} {watch}b"));
        assert!(
            screen.row(0).iter().all(|cell| cell.bg == Some(BLANK_BG)),
            "every cell should keep the page's ground"
        );
    }

    #[test]
    fn a_page_with_trailing_blanks_projects_as_the_cell_by_cell_page_does() {
        let mut buf = themed_page(3, 12);
        buf.set_string(0, 0, "let x", Style::new().fg(Color::Rgb(220, 220, 100)));
        buf.set_string(
            5,
            0,
            "!",
            Style::new().add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        );
        buf.set_string(0, 1, "\u{4e2d}ab", Style::new().fg(Color::Indexed(5)));
        buf.set_style(
            Rect::new(4, 1, 8, 1),
            Style::new().bg(Color::Rgb(60, 60, 60)),
        );

        assert_eq!(
            composite(&serialize_buffer(&buf), &buf),
            composite(&backend_bytes(&buf), &buf),
        );
    }

    #[test]
    fn a_blank_row_is_one_move_and_one_erase() {
        let mut buf = themed_page(2, 8);
        buf.set_string(0, 0, "ab", Style::new());

        assert_eq!(
            String::from_utf8_lossy(&serialize_rows(&buf, 1..2)),
            "\x1b[2;1H\x1b[38;2;200;200;200;48;2;10;20;30m\x1b[K\x1b[39m\x1b[49m\x1b[59m\x1b[0m",
        );
    }

    #[test]
    fn an_erase_after_an_attribute_resets_it_first() {
        let mut buf = themed_page(1, 4);
        buf.set_string(0, 0, "x", Style::new().add_modifier(Modifier::BOLD));

        assert_eq!(
            String::from_utf8_lossy(&serialize_buffer(&buf)),
            "\x1b[1;1H\x1b[1m\x1b[38;2;200;200;200;48;2;10;20;30mx\x1b[0m\
             \x1b[38;2;200;200;200;48;2;10;20;30m\x1b[K\x1b[39m\x1b[49m\x1b[59m\x1b[0m",
        );
    }

    #[test]
    fn a_zero_width_page_is_only_the_closing_reset() {
        assert_eq!(
            String::from_utf8_lossy(&serialize_buffer(&themed_page(2, 0))),
            "\x1b[39m\x1b[49m\x1b[59m\x1b[0m",
        );
    }

    #[test]
    fn a_page_with_no_trailing_blank_serializes_as_the_backend_does() {
        let mut buf = themed_page(3, 6);
        let modifiers = [
            Modifier::BOLD
                | Modifier::ITALIC
                | Modifier::UNDERLINED
                | Modifier::REVERSED
                | Modifier::CROSSED_OUT
                | Modifier::HIDDEN
                | Modifier::SLOW_BLINK,
            Modifier::DIM,
            Modifier::BOLD | Modifier::RAPID_BLINK,
            Modifier::empty(),
            Modifier::BOLD,
            Modifier::BOLD | Modifier::DIM,
        ];
        for (x, modifier) in (0..).zip(modifiers) {
            buf.set_string(x, 0, "m", Style::new().add_modifier(modifier));
        }
        buf.set_string(
            0,
            1,
            "\u{4e2d}",
            Style::new()
                .fg(Color::Red)
                .bg(Color::Reset)
                .underline_color(Color::Indexed(9))
                .add_modifier(Modifier::UNDERLINED),
        );
        buf.set_string(
            2,
            1,
            "q",
            Style::new().fg(Color::Reset).bg(Color::Indexed(17)),
        );
        buf.set_string(5, 1, " ", Style::new().add_modifier(Modifier::REVERSED));
        buf.set_string(3, 2, "end", Style::new().fg(Color::Gray));

        assert_eq!(
            String::from_utf8_lossy(&serialize_buffer(&buf)),
            String::from_utf8_lossy(&backend_bytes(&buf)),
        );
    }

    /// Every escape sequence the pen writes for itself matches the backend's.
    ///
    /// The page sits far from the origin, and two wide glyphs make the cursor
    /// jump past column 10000, so the moves carry four- and five-digit
    /// coordinates. The colors cover RGB, indexed, reset, and named values on
    /// all three layers, and the first row turns every attribute on and off.
    #[test]
    fn a_page_of_every_written_sequence_serializes_as_the_backend_does() {
        let (left, top) = (9_996, 65_530);
        let mut buf = Buffer::filled(Rect::new(left, top, 14, 3), Cell::EMPTY);
        for y in top..top + 3 {
            buf.set_string(left, y, "abcdefghijklmn", Style::new());
        }

        let modifiers = [
            Modifier::all(),
            Modifier::empty(),
            Modifier::BOLD | Modifier::DIM,
            Modifier::DIM,
            Modifier::BOLD,
            Modifier::empty(),
            Modifier::SLOW_BLINK,
            Modifier::RAPID_BLINK,
            Modifier::REVERSED,
            Modifier::HIDDEN,
            Modifier::CROSSED_OUT,
            Modifier::ITALIC | Modifier::UNDERLINED,
        ];
        for (x, modifier) in (left..).zip(modifiers) {
            buf[(x, top)].modifier = modifier;
        }

        let colors = [
            (Color::Rgb(0, 7, 255), Color::Indexed(200), Color::Reset),
            (
                Color::Indexed(5),
                Color::Rgb(10, 100, 250),
                Color::Rgb(1, 22, 133),
            ),
            (Color::Reset, Color::Reset, Color::Indexed(255)),
            (Color::Rgb(1, 22, 133), Color::Reset, Color::Reset),
            (Color::LightBlue, Color::Rgb(4, 5, 6), Color::LightRed),
            (Color::Reset, Color::Indexed(0), Color::Reset),
        ];
        for (x, (fg, bg, underline)) in (left..).zip(colors) {
            let cell = &mut buf[(x, top + 1)];
            (cell.fg, cell.bg, cell.underline_color) = (fg, bg, underline);
        }

        buf.set_string(left + 2, top + 2, "\u{4e2d}", Style::new());
        buf.set_string(left + 6, top + 2, "\u{4e2d}", Style::new());

        assert_eq!(
            String::from_utf8_lossy(&serialize_buffer(&buf)),
            String::from_utf8_lossy(&backend_bytes(&buf)),
        );
    }

    /// A page of `rows` by `cols` blanks in the theme's colors.
    fn themed_page(rows: u16, cols: u16) -> Buffer {
        let mut blank = Cell::EMPTY;
        blank.fg = BLANK_FG;
        blank.bg = BLANK_BG;
        Buffer::filled(Rect::new(0, 0, cols, rows), blank)
    }

    /// The cells of the grid of `buf` after `bytes` paint it, as a page
    /// composite reads them.
    ///
    /// A space with no modifier shows no foreground, so its foreground is left
    /// out.
    fn composite(bytes: &[u8], buf: &Buffer) -> Vec<StyledCell> {
        let mut screen = TermScreen::new(buf.area.height, buf.area.width);
        screen.feed(bytes);
        (0..usize::from(buf.area.height))
            .flat_map(|row| screen.row(row))
            .map(|cell| {
                if cell.ch == ' ' && cell.modifiers.is_empty() {
                    StyledCell { fg: None, ..cell }
                } else {
                    cell
                }
            })
            .collect()
    }

    /// The page bytes [`CrosstermBackend`] draws for `buf`, one cell at a time
    /// with no erase.
    ///
    /// A shown cell must go out as these bytes do, and a whole page must paint
    /// what these bytes paint.
    fn backend_bytes(buf: &Buffer) -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut backend = CrosstermBackend::new(&mut bytes);
            let mut hidden = 0;
            let cells = buf.content.iter().enumerate().filter_map(|(i, cell)| {
                let (x, y) = buf.pos_of(i);
                if x == buf.area.x {
                    hidden = 0;
                }
                if hidden > 0 {
                    hidden -= 1;
                    return None;
                }
                hidden = cell.symbol().width().saturating_sub(1);
                Some((x, y, cell))
            });
            backend
                .draw(cells)
                .expect("a draw into a Vec<u8> never fails");
        }
        bytes
    }
}
