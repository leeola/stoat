//! What the app sends stoatty each frame, over the APC wire.
//!
//! Running under stoatty, the app draws twice. The cell grid goes out as
//! ordinary terminal writes, and everything the cells cannot express -- the
//! smooth-scroll pools, the aux windows and their content, the theme's default
//! colors -- goes out as APC command frames from here.
//!
//! Almost everything here is versioned rather than resent. A pool page, a window's
//! content, and an input view each hash to a version, and a frame that hashes the
//! same as the last one emits nothing. That is what keeps a per-frame protocol
//! affordable: a still screen costs a few comparisons, and a scroll costs only
//! the pages that moved.

use crate::render::{
    diff_changes::{PagePaint, merge_note},
    editor::CursorLine,
    pixel_rows::RowMetrics,
    review::DiffDials,
    undercurl::UndercurlBatch,
    walkthrough::{self, Spotlight},
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style},
};
use slotmap::SlotMap;
use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    ops::{Range, RangeInclusive},
    sync::Arc,
};
use stoat_config::{LineNumbers, WrapMode};
use stoat_state::{
    app::{MessageKind, ModalKind, Stoat, modal_split_share, modal_zoom_steps},
    buffer_registry::BufferRegistry,
    commit_list::Preview,
    diagnostic_spans::{self, EolCursor, ResolvedDiag},
    diff_changes::{self, DiffChangesId, DiffChangesState},
    display_map::{DisplayPoint, DisplaySnapshot, PaintVersion, highlights::HighlightEndpoints},
    editor_state::{EditorId, EditorState, ScrollGlide},
    editor_view,
    git_status::{ShownRows, StatusDials},
    input_view::InputView,
    line_marks,
    lsp::hover::HoverFrame,
    minimap::{
        LINES_PER_CELL, density, diff_view::diff_view_window, emit::minimap_view_window,
        rail_strip_id,
    },
    pane::{FocusTarget, PaneId, Placement, View},
    pool_state::{HeldStackPage, PaintedSelection, PoolOwner, TerminalPage, WindowPage},
    review_session::DiffDocument,
    term_session::{TermId, TermSession},
    window::MAIN_WINDOW,
    workspace::{Workspace, diff},
};
use stoat_widgets::{
    ApcScene,
    pool::{self, MinimapWindowInputs, PageVersions, Refill, SmoothScrollState},
};
use stoatty_protocol::{
    BATCHED_DECORATIONS_PROTOCOL, PAGE_ICONS_PROTOCOL, POOL_POINTER_PROTOCOL,
    command::{FillRowsCommand, PoolAnchorCommand, PoolKind, PoolRegionCommand},
};

/// The protocol version that reads a decorations-only page fill. An older
/// terminal ignores the marker and lays the runs after it on the live grid, so
/// a cursor line change refills its pages whole.
pub const FILL_DECORATIONS_PROTOCOL: u32 = 5;

/// The protocol version that composites a terminal-kind pool at the terminal
/// font size and reports its grid. Under an older terminal a terminal pane
/// draws on the live grid at the editor's font size.
const TERMINAL_POOL_PROTOCOL: u32 = 9;

/// The protocol version that paints a `fill_rows` patch onto a buffered page
/// and keeps a terminal pool's pages across a viewport resize. Under an older
/// terminal a terminal pane's pages go out whole.
const TERMINAL_ROWS_PROTOCOL: u32 = 10;

/// The protocol version that fades a terminal pool toward its clear color by
/// the dim its region carries. Under an older terminal an unfocused terminal
/// pane's page carries the fade in its cells.
const POOL_DIM_PROTOCOL: u32 = 11;

/// The protocol version that reads lane markers, so a frame sends only the
/// scene lanes that changed. Under an older terminal any change sends the
/// whole scene behind a reset.
pub const LANE_PROTOCOL: u32 = 12;

/// The protocol version that keeps a resident pool composited at rest. Under
/// an older terminal a changes view paints its stack on the live grid.
pub const RESIDENT_POOL_PROTOCOL: u32 = 14;

/// A split pane showing a terminal or an agent, as the terminal-kind pool that
/// draws it at the terminal font size.
///
/// The focus travels with the region because the page paints the cursor cell,
/// as the live grid does. The fade an unfocused pane takes rides the region's
/// dim under a terminal that fades a pool, so a focus move changes the cursor
/// rows alone. Under an older terminal the page paints the fade too.
pub struct TerminalPoolPane {
    pub term_id: TermId,
    pub region: PoolRegionCommand,
    pub is_focused: bool,
    /// How far the page itself blends toward the background. Zero for the
    /// focused pane, and for every pane whose region carries the fade.
    dim: f32,
}

/// How the pool of a path list, the File Finder's or the argument list's,
/// scrolls and stamps its pages, as the palette's command list does too when
/// its rows lay out by pixels.
///
/// A list on whole cell rows counts all three in document rows. A pixel list
/// counts the selected result's span and a page's height in physical px, and
/// its target in cell rows that rest between two rows, where the resident pool
/// keeps compositing.
struct PathListScroll {
    /// The scroll target, the row of the window's first result.
    offset: f32,
    /// The rows that the selected result takes, as [`rows_page_stamp`] reads
    /// them.
    selected: Range<u32>,
    /// The rows of one page in the units of `selected`.
    page_height: u16,
}

/// The rect, scroll, and content key of one patch preview's pool, as
/// [`emit_patch_pool`] declares and fills it.
struct PatchPool {
    /// The pool's id, one per preview that pools.
    pool: u32,
    /// The rect the preview takes on the grid.
    rect: Rect,
    /// The preview's stored scroll, which the emit clamps as the paint does.
    scroll: usize,
    /// The version that refills the pages when it moves, per [`patch_version`].
    content_version: u64,
}

impl PathListScroll {
    /// The scroll of a list whose window starts at result `first`, with result
    /// `selected` selected, from the document rows `tops` of each measured
    /// result, in a pool whose regions are `region_height` rows tall.
    fn of(
        tops: &[u32],
        first: usize,
        selected: usize,
        pixels: Option<RowMetrics>,
        region_height: u16,
    ) -> Self {
        let Some(metrics) = pixels else {
            return Self {
                offset: tops.get(first).copied().unwrap_or(0) as f32,
                selected: selected_result_rows(tops, selected),
                page_height: region_height,
            };
        };
        let top = match first < tops.len() {
            true => metrics.top(tops, first),
            false => 0,
        };
        Self {
            offset: top as f32 / f32::from(metrics.cell[1]),
            selected: selected_result_span(tops, selected, metrics),
            page_height: region_height.saturating_mul(metrics.cell[1]),
        }
    }
}

/// Flush the frame's APC decoration scene to the channel, when it changed.
///
/// A no-op until [`Stoat::stoatty`] confirms a listener. [`ApcScene::flush_to`]
/// writes nothing when the scene matches the previous flush, so steady-state
/// or widget-free frames push no batch at all. Under a terminal at
/// [`LANE_PROTOCOL`] or later, a change sends only the scene lanes it touched.
/// Runs at the frame seam after the live frame is published, beside
/// [`emit_smooth_scroll`].
pub fn emit_apc_scene(stoat: &mut Stoat) {
    let Some(apc_tx) = stoat.apc_tx.clone().filter(|_| stoat.stoatty) else {
        return;
    };

    let mut batch = Vec::new();
    stoat
        .surface
        .apc_scene
        .set_lane_protocol(stoat.stoatty_protocol >= LANE_PROTOCOL);
    let _ = stoat.surface.apc_scene.flush_to(&mut batch);
    if !batch.is_empty() {
        let _ = apc_tx.send(batch);
    }
}

/// Push the active theme's colors to every window's terminal as its defaults.
///
/// Normalized cells cover the grid, but the terminal resolves its own
/// defaults wherever no cell reaches, so without this the window gutter past
/// the grid keeps showing the host's theme. Each window's terminal resolves
/// its own, so every window in [`Stoat::windows`] gets a copy. Sent once a
/// listener is confirmed and on every theme switch after that. A no-op until
/// [`Stoat::stoatty`] confirms one, and when the theme defines neither color
/// as RGB.
///
/// Paired with [`emit_reset_default_colors`], which gates the same way
/// so a session that never colored the host never uncolors it either.
pub fn emit_theme_default_colors(stoat: &Stoat) {
    let Some(apc_tx) = stoat.apc_tx.as_ref().filter(|_| stoat.stoatty) else {
        return;
    };

    let out = osc_default_colors(&stoat.theme);
    if out.is_empty() {
        return;
    }
    for window in stoat.windows.iter() {
        let _ = apc_tx.to(window.id).send(out.clone());
    }
}

/// Hand the hosting terminal its own default colors back as the session
/// ends, so quitting does not leave the enclosing terminal recolored.
///
/// Sent once the run loop breaks. `apc_tx` is unbounded and the UI thread
/// only observes the channel closing after draining what is queued, so this
/// reaches stdout even though the process is on its way out.
///
/// A no-op until [`Stoat::stoatty`] confirms a listener, which is what keeps
/// it paired with [`emit_theme_default_colors`].
pub fn emit_reset_default_colors(stoat: &Stoat) {
    let Some(apc_tx) = stoat
        .apc_tx
        .as_ref()
        .filter(|_| stoat.stoatty)
        .map(|tx| tx.to(MAIN_WINDOW))
    else {
        return;
    };
    let _ = apc_tx.send(OSC_RESET_DEFAULT_COLORS.to_vec());
}

/// Tell the hosting terminal its config file changed on disk, so it re-reads
/// and re-applies it.
///
/// A no-op until [`Stoat::stoatty`] confirms a listener. Unlike the
/// frame-seam emitters this carries no state to reconcile. Each call reports
/// one save, and the terminal reads the file itself.
pub fn emit_config_reload(stoat: &Stoat) {
    let Some(apc_tx) = stoat
        .apc_tx
        .as_ref()
        .filter(|_| stoat.stoatty)
        .map(|tx| tx.to(MAIN_WINDOW))
    else {
        return;
    };

    let mut out = Vec::new();
    stoatty_protocol::command::encode_config_reload_into(&mut out);
    let _ = apc_tx.send(out);
}

/// Claim the platform zoom combo from the hosting terminal, or release it.
///
/// While claimed the terminal delivers each press here instead of stepping its
/// own font size, which is what lets the combo mean whatever the current
/// context calls for.
///
/// The claim asks for the press in band, as CSI-u down the pty. That is the one
/// route to a stoat running on the far end of a link, where the window socket
/// the terminal would otherwise use names a path on the wrong machine. A
/// terminal predating the mode ignores the request and forwards over the socket
/// as it always did, which is the same claim honored the older way.
///
/// [`sync_zoom_claim`] decides when to call this and holds the reason.
///
/// A no-op until [`Stoat::stoatty`] confirms a listener, since under any
/// other terminal the combo never reaches stoat at all and that terminal
/// keeps its own font zoom.
pub fn emit_zoom_capture(stoat: &Stoat, on: bool) {
    let Some(apc_tx) = stoat
        .apc_tx
        .as_ref()
        .filter(|_| stoat.stoatty)
        .map(|tx| tx.to(MAIN_WINDOW))
    else {
        return;
    };

    let mut out = Vec::new();
    stoatty_protocol::command::encode_zoom_capture_into(&mut out, on, true);
    let _ = apc_tx.send(out);
}

/// Claim the zoom combo as soon as the terminal answers the handshake.
///
/// The claim asks for the presses in band, so the round trip is the pty
/// both ways: the frame goes out over it and each press comes back over it
/// as CSI-u. A link carries the pty, so the claim holds over ssh, which is
/// exactly where it never used to. The window socket is not part of it --
/// `STOATTY_WINDOW_SOCKET` names a path on the far machine and never
/// connects there.
///
/// Nothing here releases it. A terminal drops the claim when this process
/// leaves the alternate screen, which covers a clean exit and a crash
/// alike, and does so without needing to hear from a process that may no
/// longer exist.
pub fn sync_zoom_claim(stoat: &mut Stoat) {
    let claim = stoat.stoatty;
    if claim == stoat.zoom_claimed {
        return;
    }
    stoat.zoom_claimed = claim;
    emit_zoom_capture(stoat, claim);
}

/// Ask the hosting terminal to step its font size by `delta`, positive to
/// grow.
///
/// The way font zoom is reached now that the platform combo belongs to
/// stoat. Sending is unconditional here, so the caller decides whether a
/// terminal is listening and reports it otherwise.
pub fn emit_font_step(stoat: &Stoat, delta: i32) {
    let Some(apc_tx) = stoat.apc_tx.as_ref().map(|tx| tx.to(MAIN_WINDOW)) else {
        return;
    };

    let mut out = Vec::new();
    stoatty_protocol::command::encode_font_step_into(&mut out, delta);
    let _ = apc_tx.send(out);
}

/// Open and close the aux windows detached panes render into.
///
/// Diffs the [`Stoat::aux_windows`] ledger against the active workspace's
/// detached panes. A newly detached pane emits a WindowOpen sized to its
/// window-relative area and titled by its buffer, and a ledger window whose
/// pane has reattached or closed emits a WindowClose. Runs at the frame seam
/// before [`emit_smooth_scroll`], so a window exists before its pool
/// content ships. An unchanged set sends nothing.
pub fn emit_windows(stoat: &mut Stoat) {
    let Some(apc_tx) = stoat.apc_tx.as_ref().map(|tx| tx.to(MAIN_WINDOW)) else {
        return;
    };

    // No pane is detached and none was last frame either, so there is
    // nothing to open and nothing to close. That is the overwhelmingly
    // common shape, and the reason this checks before it builds anything.
    if !stoat.active_workspace().panes.has_windowed_panes() && stoat.aux_windows.is_empty() {
        return;
    }

    let (out, current) = {
        let ws = stoat.active_workspace();
        let mut out = Vec::new();
        let mut current: std::collections::BTreeMap<u32, (u16, u16)> =
            std::collections::BTreeMap::new();
        for (pane_id, window) in ws.panes.windowed_panes() {
            let pane = ws.panes.pane(pane_id);
            let size = (pane.area.width, pane.area.height);
            current.insert(window, size);
            if !stoat.aux_windows.contains_key(&window) {
                let title = match &pane.view {
                    View::Editor(editor_id) => ws
                        .editors
                        .get(*editor_id)
                        .and_then(|editor| ws.buffers.path_for(editor.buffer_id))
                        .and_then(|path| path.file_name())
                        .and_then(|name| name.to_str())
                        .map(String::from)
                        .unwrap_or_else(|| "stoat".to_string()),
                    _ => "stoat".to_string(),
                };
                stoatty_protocol::command::encode_window_open_into(
                    &mut out,
                    &stoatty_protocol::command::WindowOpenCommand {
                        window,
                        cols: size.0,
                        rows: size.1,
                        title,
                    },
                );
            }
        }
        for &window in stoat.aux_windows.keys() {
            if !current.contains_key(&window) {
                stoatty_protocol::command::encode_window_close_into(
                    &mut out,
                    &stoatty_protocol::command::WindowCloseCommand { window },
                );
            }
        }
        (out, current)
    };

    stoat.aux_windows = current;
    if !out.is_empty() {
        let _ = apc_tx.send(out);
    }
}

/// Ship each detached pane's window-bound surfaces to its aux window.
///
/// Every detached pane gets a one-row status pool. A non-editor pane also
/// gets a full-window content pool painted here, since only editors stream
/// through the async editor pool.
///
/// Both are single-page repaint surfaces, content-versioned so an unchanged
/// pane re-declares nothing. One [`crate::render::FrameCtx`] serves both
/// painters. It is built inline rather than by a `frame_ctx(stoat)` helper
/// because a whole-`Stoat` borrow would conflict with the `&mut ws.editors`
/// paint.
///
/// If the terminal paints row patches, a held content page goes out as one
/// `fill_rows` patch for each run of changed rows. stoatty holds a page when
/// it has an earlier render of the same view in the same rectangle. If no row
/// changed, nothing goes out. The patches are the answer, each a batch to send
/// on its own after `out`. Every other content page goes out whole in `out`.
fn emit_window_content(stoat: &mut Stoat, out: &mut Vec<u8>) -> Vec<Vec<u8>> {
    let paints_patches = stoat.stoatty_protocol >= TERMINAL_ROWS_PROTOCOL;
    let batch_decorations = stoat.stoatty_protocol >= BATCHED_DECORATIONS_PROTOCOL;
    let mode = stoat.focused_mode().to_string();
    let lsp_pending = stoat_state::lsp::lsp_pending_label(stoat);
    // Resolved before the workspace borrow. The constructor reads the whole
    // &Stoat, and the dials are three separate fields on it.
    let preview_dials = crate::render::commits::PreviewDials::from_stoat(stoat);
    let terminal_cursor_editor = stoat.focused_editor_ids().map(|(id, _)| id);
    crate::render::editor::refresh_chrome(stoat);
    let ws = &mut stoat.workspaces[stoat.active_workspace];
    let windowed = ws.panes.windowed_panes();
    if windowed.is_empty() {
        return Vec::new();
    }

    let workspace_name = ws.display_name().to_owned();
    let screen = stoat_state::keymap_state::view_predicate(ws);
    let focus_target = ws.focus;
    let focus_id = ws.panes.focus();

    let diff_base_lead = ws.diff_base().and_then(crate::render::pane::diff_base_lead);
    let diff_sides = diff::diff_sides(ws.diff_base());
    let pair_sides: std::collections::HashMap<_, _> = ws
        .pairs()
        .map(|(path, pair)| (path.to_path_buf(), diff::pair_names(&pair.base_path, path)))
        .collect();
    let held_buffers = ws.held_buffer_labels();
    let repo_status = ws.repo_status();
    let tallies = ws.repo_tallies();
    let run_cwd = crate::render::pane::focused_run_cwd(focus_target, &ws.panes, &ws.git_root);
    let run_cmds = crate::render::pane::focused_run_cmds(focus_target, &ws.panes, &ws.runs);
    let run_stubs =
        crate::render::pane::focused_run_stubs(focus_target, &ws.panes, &ws.runs, &ws.cmds);

    let frame = crate::render::FrameCtx {
        workspace_name: &workspace_name,
        tab_bar_shown: false,
        banner_shown: false,
        chrome_bands: false,
        workspace_root: &ws.git_root,
        mode: &mode,
        screen,
        theme: &stoat.theme,
        commits_split: stoat.commits_split,
        preview_dials,
        diff_changes_building: ws.tally_pending(),
        chrome: &stoat.chrome.as_ref().expect("refresh_chrome ran above").1,
        pending_count: stoat.pending_count,
        recording_register: stoat
            .macro_recording
            .as_ref()
            .map(|rec| rec.register.name()),
        held_buffers: &held_buffers,
        data_view_open: &stoat.settings.data_view_open,
        commit_tray: None,
        reload_flashes: &[],
        lsp_status_open: false,
        lsp_progress_entries: &[],
        spinner_phase: 0,
        lsp_servers: &[],
        diff_warm_busy: false,
        repo: repo_status.as_ref(),
        tallies: tallies.as_deref(),
        repo_root: ws.repo_root.as_deref(),
        hunk_position: diff::repo_hunk_position(ws),
        conflict_position: stoat_state::conflict_session::conflict_position(ws),
        diff_base: diff_base_lead.as_deref(),
        diff_sides: (&diff_sides.0, &diff_sides.1),
        pair_sides: &pair_sides,
        lsp_pending,
        lsp_message: stoat
            .lsp_message
            .as_ref()
            .map(|(typ, message)| (*typ, message.as_str())),
        status_message: stoat.pending_message.as_deref(),
        status_kind: stoat.pending_message_kind,
        goto_word_labels: None,
        mode_label: crate::render::pane::mode_segment(
            match run_cwd {
                Some(_) => "run",
                None => &mode,
            },
            &stoat.theme,
            &stoat.settings.mode_badges,
        ),
        modal_label: None,
        diagnostics: &stoat.diagnostics,
        status_prompt: None,
        terminal_cursor_editor,
        composited_stacks: &[],
        line_numbers: LineNumbers::Relative,
        wrap_mode: WrapMode::EditorWidth,
        wrap_column: 80,
        scrolloff: stoat.settings.scrolloff.unwrap_or(3),
        inactive_dim: 0.0,
        modal_dim: 0.0,
        diff_dials: DiffDials::shipped(),
        images_capable: false,
        batch_decorations,
        minimap_enabled: false,
        minimap_chrome: None,
        minimap_band: None,
        islands: false,
        backdrop_panels: false,
        pane_root: Rect::default(),
        float_island: None,
        dividers: &[],
        badge_cover: None,
        hover_cell: None,
        home: stoat.home.as_deref(),
        run_cwd,
        run_cmds,
        run_stubs,
        blame: &ws.blame,
        now_epoch: stoat_state::commit_picker::now_epoch(&stoat.executor),
        #[cfg(feature = "perf")]
        perf: None,
    };

    let shown_count = ws.panes.shown_pane_ids().len();
    let show_badges = mode == "space_pane_display";
    let mut patch_batches = Vec::new();

    for (windowed_index, (pane_id, window)) in windowed.into_iter().enumerate() {
        let (content, status, view, index, is_focused, area, blame) = {
            let pane = ws.panes.pane(pane_id);
            // The pane stops one row above its window's last row, which is the
            // window's status row.
            let content = pane.area;
            let status = Rect {
                y: pane.area.y + pane.area.height,
                height: 1,
                ..pane.area
            };
            let is_focused = matches!(focus_target, FocusTarget::SplitPane) && pane_id == focus_id;
            let blame = match pane.view {
                View::Editor(id) => ws.editors.get(id).is_some_and(|editor| pane.blames(editor)),
                _ => false,
            };
            (
                content,
                status,
                pane.view.clone(),
                pane.index,
                is_focused,
                pane.area,
                blame,
            )
        };

        let region = PoolRegionCommand {
            pool: index,
            top: content.y,
            left: content.x,
            width: content.width,
            height: content.height,
            window,
            kind: PoolKind::Grid,
            dim: 0,
            resident: false,
            inset: [0, 0],
        };
        // A view whose render reads from a source that counts its own
        // changes answers "nothing moved" from the counter, and skipping on
        // that answer skips the render, the copy, and the serialize -- the
        // work that otherwise runs only to produce the hash deciding it.
        let input_version =
            window_content_version(&view, region, is_focused, stoat.theme_epoch, ws);
        let unchanged = input_version.is_some_and(|version| {
            stoat
                .surface
                .ledger
                .smooth_scroll
                .already_emitted(index, version)
        });

        if !matches!(view, View::Editor(_)) && content.width > 0 && content.height > 0 && !unchanged
        {
            let mut buf = crate::smooth_scroll::page_buffer(area, &stoat.theme);
            {
                let mut scene = ApcScene::new();
                let mut undercurls = UndercurlBatch::default();
                let pane = ws.panes.pane(pane_id);
                crate::render::pane::render_pane(
                    pane,
                    is_focused,
                    crate::render::PaneCtx {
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
                    &mut buf,
                    &mut scene,
                    &mut undercurls,
                );
            }

            // The page holds the content rows alone, since the status pool below
            // owns the window's last row. A pane that sent no page yet holds an
            // empty one, which no content area equals.
            let held = stoat
                .window_pages
                .entry(index)
                .or_insert_with(|| WindowPage {
                    view: view.clone(),
                    region,
                    page: Buffer::empty(Rect::default()),
                    spare: Buffer::empty(Rect::default()),
                });
            held.spare.resize(content);
            for y in content.top()..content.bottom() {
                for x in content.left()..content.right() {
                    held.spare[(x, y)] = buf[(x, y)].clone();
                }
            }

            // A view with no tracked inputs falls back to hashing what it
            // painted, which still suppresses the fill even though it could
            // not suppress the paint.
            let content_version = input_version.unwrap_or_else(|| {
                let mut hasher = DefaultHasher::new();
                stoat.theme_epoch.hash(&mut hasher);
                held.spare.hash(&mut hasher);
                hasher.finish()
            });

            let held_by_stoatty = held.view == view
                && held.region == region
                && held.page.area == held.spare.area
                && stoat
                    .surface
                    .ledger
                    .smooth_scroll
                    .holds_region(index, &region);
            if paints_patches && held_by_stoatty {
                patch_batches.extend(row_patches(index, 0, &held.page, &held.spare));
                stoat
                    .surface
                    .ledger
                    .smooth_scroll
                    .record_content_version(index, content_version);
            } else {
                let bytes = crate::render::serialize_buffer(&held.spare);
                // A non-editor pane holds a single page, so only page 0 fills
                // and the rest of the buffered window stays empty.
                pool::emit_into(
                    out,
                    &mut stoat.surface.ledger.smooth_scroll,
                    region,
                    0.0,
                    content_version,
                    false,
                    |page| {
                        if page == 0 { bytes.clone() } else { Vec::new() }
                    },
                );
                held.view = view.clone();
                held.region = region;
            }
            std::mem::swap(&mut held.page, &mut held.spare);
        }

        if status.width == 0 || status.height == 0 {
            continue;
        }

        let badge = show_badges
            .then(|| shown_count + windowed_index)
            .filter(|&position| position < 10)
            .filter(|_| !is_focused)
            .map(|position| (position as u32 + 1) % 10);

        let row = Rect::new(0, 0, status.width, 1);
        let region = PoolRegionCommand {
            pool: crate::smooth_scroll::non_pane_pool::WINDOW_STATUS + index,
            top: status.y,
            left: status.x,
            width: status.width,
            height: 1,
            window,
            kind: PoolKind::Grid,
            dim: 0,
            resident: false,
            inset: [0, 0],
        };

        // The segments are the row's content, so hashing them answers
        // whether it moved without painting it. Assembling a handful of
        // short strings is the cheap half of what the row used to cost
        // every frame. Filling its cells and serializing them is the rest.
        //
        // The status rect shares the content's left edge, and the row paints
        // that edge at its own x.
        let cells = crate::render::pane::pane_status_cells(
            &view,
            is_focused,
            row,
            Rect {
                x: row.x,
                ..content
            },
            frame,
            &mut ws.editors,
            &ws.buffers,
            &ws.terms,
            &mut ws.diff_changes_views,
            &ws.tables,
            &ws.data_diffs,
            badge,
            blame,
        );
        let content_version = {
            let mut hasher = DefaultHasher::new();
            stoat.theme_epoch.hash(&mut hasher);
            region.hash(&mut hasher);
            cells.hash(&mut hasher);
            hasher.finish()
        };
        if stoat
            .surface
            .ledger
            .smooth_scroll
            .already_emitted(region.pool, content_version)
        {
            continue;
        }

        let mut buf = crate::smooth_scroll::page_buffer(row, &stoat.theme);
        crate::render::pane::paint_pane_status_cells(&cells, row, &mut buf);
        let bytes = crate::render::serialize_buffer(&buf);
        pool::emit_into(
            out,
            &mut stoat.surface.ledger.smooth_scroll,
            region,
            0.0,
            content_version,
            false,
            |_| bytes.clone(),
        );
    }
    patch_batches
}

/// Emit the stoatty smooth-scroll APC for every visible editor pane's current
/// scroll position, pushing one shared byte batch onto the APC channel, then a
/// batch for each terminal page it fills.
///
/// A no-op until [`Stoat::stoatty`] confirms a listener. That gate matters
/// more here than on the other emitters. A fill frame carries its page as
/// raw ANSI between APC markers, so a terminal that drops the markers prints
/// the payload over whatever the screen was showing.
///
/// Each plain-editor split pane (a [`View::Editor`] that is not a review
/// view) gets its own pool, keyed by the pane's stable index, so split panes
/// glide independently and at once. A pane
/// that is no longer pooled -- closed, switched to another view, turned into a
/// review, or an editor while the commits list or a rebase, reword, or conflict
/// screen is up -- is retired with `pool_drop`, so returning to it re-declares
/// the region and refills the page window. A terminal pane keeps its pool
/// beside those screens.
///
/// Under a terminal that keeps a resident pool composited at rest, each split
/// changes view pools its stack as one. Its pages paint here, and its cursor
/// anchor follows every move of the cursor, since the terminal draws the
/// cursor there at rest too.
///
/// A pool that took the cursor anchor is released with `pool_cursor_release` in
/// the first pass after its pane stops being the focused editor.
///
/// Runs at the frame seam after the live frame is published, so the pane
/// layout (and thus each editor rectangle) reflects the frame just drawn and
/// the APC bytes are written to stdout right after the grid frame.
pub fn emit_smooth_scroll(stoat: &mut Stoat) {
    let Some(apc_tx) = stoat.apc_tx.clone().filter(|_| stoat.stoatty) else {
        return;
    };
    let focus = stoat.seat_has_focus();
    crate::render::editor::refresh_chrome(stoat);
    // Every window is painted before any window emits, so the mode a paint
    // settled is the last painted window's.
    stoat.refresh_frame_mode();

    // Every pool's rectangle moves again on the next event of a resize burst,
    // so the pools render no page for one until the burst's settle deadline
    // passes. The timer that deadline was armed with brings the frame that
    // fills them.
    let unsettled = stoat
        .pool_settle
        .as_ref()
        .is_some_and(|(at, _)| stoat.executor.now() < *at);
    stoat
        .surface
        .ledger
        .smooth_scroll
        .set_geometry_unsettled(unsettled);

    // The commits list and the rebase, reword, and conflict screens retire
    // every editor and modal pool, and the editors beside them paint on the
    // live grid. None of these screens covers the whole window.
    // The commits list is a pane view, and the other screens paint over the
    // focused pane alone, so a terminal or a changes view beside one keeps its
    // pool. The diff screen renders in the real editor pool, and the changes
    // view pools its own stack, so neither is an overlay.
    let overlay = matches!(
        stoat_state::keymap_state::view_predicate(stoat.active_workspace()),
        Some("commits" | "rebase" | "reword" | "rebase_conflict")
    );
    let panes = if overlay {
        Vec::new()
    } else {
        // Detached editor panes ship through the same fill pipeline, their
        // regions bound to their aux windows. An overlay blanks them too.
        let mut panes = editor_pool_panes(stoat);
        panes.extend(windowed_editor_pool_panes(stoat));
        panes
    };

    // The file finder is a modal over normal mode (not a full-screen overlay
    // mode); its result list pools as a non-pane surface above the panes. A
    // finder with no match paints a message in place of its rows, so it has no
    // list to pool.
    let finder_list = (!overlay)
        .then_some(stoat.file_finder.as_ref())
        .flatten()
        .filter(|finder| !finder.shows_no_match())
        .and_then(|_| {
            crate::render::modal_surfaces::open_finder_layout(
                stoat,
                modal_zoom_steps(&stoat.modal_zoom, ModalKind::FileFinder),
            )
        })
        .map(|layout| layout.list)
        .filter(|list| list.height > 0);

    // Every boxed modal previews through a scratch editor pane, and only one
    // modal is ever open, so one pool serves whichever is up. The pairing
    // excludes the modals whose preview is not an editor. The commit picker
    // pools its diff separately, and help keeps row offsets rather than a
    // buffer.
    let modal_preview = (!overlay)
        .then(|| {
            let rect = crate::render::modal_surfaces::boxed_modal_surfaces(stoat)?.preview?;
            let preview = crate::render::modal_surfaces::modal_preview_pane(stoat)?;
            (rect.width > 0 && rect.height > 0).then_some((
                rect,
                preview.editor,
                preview.scaled,
                preview.target_line,
                preview.pad,
            ))
        })
        .flatten();

    // Code search asks for the whole area rather than measuring a match list it
    // would only ever outgrow, so its list rect comes from the finder layout at
    // an unbounded content size, exactly as its render asks for it.
    let code_search_list = (!overlay)
        .then_some(stoat.code_search.as_ref())
        .flatten()
        .and_then(|_| {
            crate::render::file_finder::file_finder_layout(
                stoat.size(),
                (u16::MAX, u16::MAX),
                modal_zoom_steps(&stoat.modal_zoom, ModalKind::CodeSearch),
                modal_split_share(&stoat.modal_split, ModalKind::CodeSearch),
            )
        })
        .map(|layout| layout.list);

    // The symbol finder's box grows with its symbol count, so the layout needs
    // that count to land on the same rect the render paints into.
    let symbol_finder_list = (!overlay)
        .then_some(stoat.symbol_finder.as_ref())
        .flatten()
        .and_then(|finder| {
            crate::render::symbol_finder::symbol_finder_layout(
                stoat.size(),
                finder.content_rows,
                modal_zoom_steps(&stoat.modal_zoom, ModalKind::SymbolFinder),
                modal_split_share(&stoat.modal_split, ModalKind::SymbolFinder),
            )
        })
        .map(|(_, _, list, _)| list);

    // The command palette is a modal over normal mode like the finder. Its
    // fixed list region pools as a non-pane surface. Command-filter mode
    // pools the command list. History draws on the live grid with no page,
    // because its rows differ in height, so a walk retires the list's pool.
    // The Run Block holds no list, so it retires the pool too.
    let walking = stoat.active_workspace().palette_history.is_walking();
    let pools_palette = !overlay && !walking;
    // Pixel rows stand off the cell grid. History's rows and a config
    // command's pick and cli rows draw on the live grid with no page, so the
    // pool passes to a region with no page over their list, where a press
    // reports the pointer's pixel. That report rides the window socket.
    let palette_pointer =
        (!overlay && stoat.window_ipc_connected && stoat.stoatty_protocol >= POOL_POINTER_PROTOCOL)
            .then_some(stoat.command_palette.as_ref())
            .flatten()
            .filter(|p| p.block.is_none())
            .and_then(|p| match walking {
                true => p.history_body,
                false => p
                    .row_metrics
                    .filter(|_| p.pick.is_some() || p.cli_list.is_some())
                    .and_then(|_| crate::render::modal_surfaces::boxed_modal_surfaces(stoat))
                    .map(|surfaces| surfaces.list),
            });
    // A Run pane or a table at the board's pixels draws on the live grid too,
    // so the pane's own pool takes a region with no page over the rect of its
    // paint, where a press reports its pixel over the same socket.
    let pane_pointers = match !overlay
        && stoat.window_ipc_connected
        && stoat.stoatty_protocol >= POOL_POINTER_PROTOCOL
    {
        true => [run_pointer_regions(stoat), table_pointer_regions(stoat)].concat(),
        false => Vec::new(),
    };
    // A Tray Chip at the board's pixels ends inside a cell, and two chips can
    // share the cell between them, so the tray's pool takes a region with no
    // page over its cells, where a press reports its pixel over the socket.
    let tray_pointer = (stoat.window_ipc_connected
        && stoat.stoatty_protocol >= POOL_POINTER_PROTOCOL)
        .then(|| tray_pointer_region(stoat))
        .flatten();
    // A Job List at the board's pixels draws its rows on the live grid off the
    // cell grid, so its pool takes a region with no page over them, as the
    // palette's pixel lists do.
    let job_list_pointer =
        (!overlay && stoat.window_ipc_connected && stoat.stoatty_protocol >= POOL_POINTER_PROTOCOL)
            .then(|| job_list_pointer_region(stoat))
            .flatten();
    let palette_list = pools_palette
        .then_some(stoat.command_palette.as_ref())
        .flatten()
        .filter(|p| p.block.is_none())
        .filter(|p| p.command.is_none())
        .and_then(|p| {
            crate::render::command_palette::palette_filter_layout(
                stoat.size(),
                p.list_rows_hint(),
                modal_zoom_steps(&stoat.modal_zoom, ModalKind::Palette),
                p.header_rows,
                p.doc_rows(),
            )
        })
        .map(|layout| layout.list);

    // Argument mode (`:o `/`:cd `/`:b `) shows the inline picker in place of
    // the command list, and its result list pools into the same PALETTE id.
    // Filter and arg modes are mutually exclusive -- arg mode needs a parsed
    // command, filter mode needs none -- so one pool id serves both.
    let palette_arg_list = pools_palette
        .then_some(stoat.command_palette.as_ref())
        .flatten()
        .filter(|p| p.block.is_none())
        .filter(|p| p.arg_picker.is_some() && p.arg_source().is_some())
        .and_then(|_| {
            crate::render::modal_surfaces::open_palette_arg_layout(
                stoat,
                modal_zoom_steps(&stoat.modal_zoom, ModalKind::Palette),
            )
        })
        .map(|layout| layout.list);

    // The commits screen renders into the focused pane. Its left list pools as
    // a non-pane surface, while the editor panes stay suppressed under it.
    let commits_screen =
        stoat_state::keymap_state::view_predicate(stoat.active_workspace()) == Some("commits");
    let commits_region = commits_screen
        .then(|| {
            let ws = stoat.active_workspace();
            ws.focused_commits()?;
            let pane = ws.panes.pane(ws.panes.focus());
            crate::render::commits::commits_list_rect(pane.area, stoat.commits_split)
        })
        .flatten();

    // The commit picker's table and graph column scroll as one, so they
    // pool as one region. The header above and the diff below stay outside
    // it, since neither moves with the rows.
    let commit_picker_body = (!overlay)
        .then_some(stoat.commit_picker.as_ref())
        .flatten()
        .and_then(|picker| {
            crate::render::commit_picker::commit_picker_layout(
                stoat.size(),
                picker.graph_lanes,
                modal_zoom_steps(&stoat.modal_zoom, ModalKind::CommitPicker),
                modal_split_share(&stoat.modal_split, ModalKind::CommitPicker),
            )
        })
        .map(|layout| layout.body());

    // The diff below the table scrolls on its own offset, so it pools
    // separately. It waits for the selected commit's session to build,
    // because a page with no diff would composite blank cells over the live
    // "loading diff..." message.
    let commit_picker_preview = (!overlay)
        .then_some(stoat.commit_picker.as_ref())
        .flatten()
        .filter(|picker| {
            picker
                .selected_commit()
                .is_some_and(|c| matches!(picker.preview_sessions.get(&c.sha), Preview::Built(_)))
        })
        .and_then(|picker| {
            crate::render::commit_picker::commit_picker_layout(
                stoat.size(),
                picker.graph_lanes,
                modal_zoom_steps(&stoat.modal_zoom, ModalKind::CommitPicker),
                modal_split_share(&stoat.modal_split, ModalKind::CommitPicker),
            )
        })
        .and_then(|layout| layout.preview);

    // The status stack pools with no overlay gate. The modal opens over the
    // rebase conflict screen, which the gate counts as an overlay, and the
    // gate there would retire the pool of a stack drawn on top of it. The
    // stack waits for its build, as the commit picker's diff does.
    let git_status_stack = stoat.git_status.as_ref().and_then(|panel| {
        let minimap = stoat.minimap_enabled() && stoat.surface.ledger.git_status_strip.is_some();
        let cell = stoat.scaled_cell();
        let layout = crate::render::git_status::git_status_layout(
            stoat.size(),
            panel.model.as_ref(),
            minimap,
            cell.is_some(),
        )?;
        let pane = layout.preview?;
        let rows = panel.shown_rows(crate::render::git_status::stack::stack_rows(pane, cell))?;
        let (_, body) = crate::render::git_status::stack::stack_body(pane, &rows.window);
        let grid = crate::render::git_status::stack::body_grid(body, cell);
        let thumb = layout.minimap.is_some();
        let dials =
            crate::render::commits::PreviewDials::from_stoat(stoat).with_status(panel.dials);
        let cols = grid.map_or(body.width, |(_, cols)| cols);
        let version = stack_pool_version(stoat, &rows, cols, panel.dials);
        Some((
            body,
            Arc::clone(rows.stack),
            rows.window,
            rows.focus,
            thumb,
            dials,
            version,
            grid,
        ))
    });

    // The completion popup is cursor-anchored: its inner list region pools
    // and moves with the cursor each frame (emit_into re-emits the region on
    // a move). The layout reads the focused editor, so it borrows stoat.
    let completion = (!overlay)
        .then(|| crate::render::completion::frame_layout(stoat))
        .and_then(|memo| memo.layout);

    // The help view is a fixed centered modal over the editor like the
    // finder; its list and detail panes pool as two non-pane surfaces.
    let help_layout = (!overlay)
        .then_some(stoat.help.as_ref())
        .flatten()
        .and_then(|help| {
            crate::render::help::help_layout(
                stoat.size(),
                crate::render::help::help_content_rows(help),
                modal_zoom_steps(&stoat.modal_zoom, ModalKind::Help),
            )
        });

    // The hover popup is cursor-anchored like the completion popup. Its
    // interior body region pools so Ctrl-u/Ctrl-d and the wheel ease. The
    // layout reads the focused editor, so it borrows stoat.
    // A live hover selection is painted by the live frame's highlight, so
    // the pooled body defers, since its glide path carries no selection.
    // Skipping the layout retires the HOVER pool via drop_absent below.
    let hover_selected = stoat
        .pending_hover
        .as_ref()
        .and_then(|p| p.selection.as_ref())
        .is_some();
    // Mid-glide the popup's own layout is frozen at the rect the last live frame
    // stamped. Re-laying it against the jumped-ahead scroll target is what parts
    // the body from the frame. The frame rides the anchor while the body jumps
    // to where the target lands.
    let hover_frozen = stoat
        .pending_hover
        .as_ref()
        .filter(|popup| popup.area.width > 0 && popup.area.height > 0)
        .filter(|popup| {
            stoat
                .active_workspace()
                .editors
                .get(popup.editor_id)
                .is_some_and(|editor| editor.scroll_glide != ScrollGlide::None)
        })
        .map(|popup| (popup.area, popup.inner));
    let hover_layout = (!overlay && !hover_selected)
        .then(|| hover_frozen.or_else(|| crate::render::hover::hover_popup_layout(stoat)))
        .flatten();

    // A window without the focus pools its panes and no surface of a modal,
    // since a modal paints only in the window that holds the focus. One this
    // window pooled before the focus left is absent here, so `drop_absent`
    // retires it.
    let finder_list = finder_list.filter(|_| focus);
    let modal_preview = modal_preview.filter(|_| focus);
    let code_search_list = code_search_list.filter(|_| focus);
    let symbol_finder_list = symbol_finder_list.filter(|_| focus);
    let palette_pointer = palette_pointer.filter(|_| focus);
    let job_list_pointer = job_list_pointer.filter(|_| focus);
    let palette_list = palette_list.filter(|_| focus);
    let palette_arg_list = palette_arg_list.filter(|_| focus);
    let commit_picker_body = commit_picker_body.filter(|_| focus);
    let commit_picker_preview = commit_picker_preview.filter(|_| focus);
    let git_status_stack = git_status_stack.filter(|_| focus);
    let completion = completion.filter(|_| focus);
    let help_layout = help_layout.filter(|_| focus);
    let hover_layout = hover_layout.filter(|_| focus);

    let inactive_dim = stoat.painted_inactive_dim();
    // A window without the focus paints no modal fade, and its pooled pages
    // carry the fade its live grid paints.
    let modal_dim = match focus {
        true => stoat.modal_dim(),
        false => 0.0,
    };

    // A terminal or agent pane draws at the terminal font size as a terminal
    // pool, which a terminal before that protocol does not know. The live grid
    // leaves a pooled terminal blank, so the pool stays beside an overlay
    // screen. Only the pane that a rebase screen paints over gives it up, and
    // only the window that holds the focus paints that screen.
    let terminal_panes = match stoat.stoatty_protocol < TERMINAL_POOL_PROTOCOL {
        true => Vec::new(),
        false => {
            let covered = crate::render::overlay_pane(stoat.active_workspace()).filter(|_| focus);
            terminal_pool_panes(stoat, inactive_dim, modal_dim, covered)
        },
    };

    // A changes view keeps its stack composited at rest as a resident pool,
    // which a terminal before that protocol does not know, and its live grid
    // shows the stack instead. Like a terminal pane, the pool stays beside an
    // overlay screen and gives way only under one, which only the window that
    // holds the focus paints.
    let stack_panes = match stoat.stoatty_protocol < RESIDENT_POOL_PROTOCOL {
        true => Vec::new(),
        false => {
            let covered = crate::render::overlay_pane(stoat.active_workspace()).filter(|_| focus);
            diff_changes_pool_panes(stoat, covered)
        },
    };

    let mut out = Vec::new();
    drop_reowned_pools(stoat, &mut out, &panes, &terminal_panes, &stack_panes);

    let mut active: Vec<u32> = panes.iter().map(|(pool, _, _)| *pool).collect();
    active.extend(terminal_panes.iter().map(|pane| pane.region.pool));
    active.extend(stack_panes.iter().map(|(pool, _, _)| *pool));
    active.extend(
        pane_pointers
            .iter()
            .chain(&tray_pointer)
            .chain(&job_list_pointer)
            .map(|region| region.pool),
    );
    // Each detached pane also keeps a one-row status pool alive.
    for (pool, _, region) in &panes {
        if region.window != 0 {
            active.push(crate::smooth_scroll::non_pane_pool::WINDOW_STATUS + pool);
        }
    }
    // Detached non-editor panes repaint through a full-window content pool
    // plus a status row. The editor pool loop above declares neither.
    let mut window_content = Vec::new();
    {
        let ws = stoat.active_workspace();
        for (pane_id, _) in ws.panes.windowed_panes() {
            let pane = ws.panes.pane(pane_id);
            if matches!(pane.view, View::Editor(_)) {
                continue;
            }
            active.push(pane.index);
            active.push(crate::smooth_scroll::non_pane_pool::WINDOW_STATUS + pane.index);
            window_content.push(pane.index);
        }
    }
    // A held page describes a pool that stoatty keeps only while its pane
    // paints a window's content. Detached panes live in the main window's
    // layout, so another window's emit leaves their pages alone.
    if stoat.windows.seated == MAIN_WINDOW {
        stoat
            .window_pages
            .retain(|index, _| window_content.contains(index));
    }
    if finder_list.is_some() {
        active.push(crate::smooth_scroll::non_pane_pool::FINDER);
    }
    if palette_list.is_some() || palette_arg_list.is_some() || palette_pointer.is_some() {
        active.push(crate::smooth_scroll::non_pane_pool::PALETTE);
    }
    if code_search_list.is_some() {
        active.push(crate::smooth_scroll::non_pane_pool::CODE_SEARCH_LIST);
    }
    if symbol_finder_list.is_some() {
        active.push(crate::smooth_scroll::non_pane_pool::SYMBOL_FINDER_LIST);
    }
    if modal_preview.is_some() {
        active.push(crate::smooth_scroll::non_pane_pool::MODAL_PREVIEW);
    }
    if commits_region.is_some() {
        active.push(crate::smooth_scroll::non_pane_pool::COMMITS);
    }
    if commit_picker_body.is_some() {
        active.push(crate::smooth_scroll::non_pane_pool::COMMIT_PICKER_LIST);
    }
    if commit_picker_preview.is_some() {
        active.push(crate::smooth_scroll::non_pane_pool::COMMIT_PICKER_PREVIEW);
    }
    if git_status_stack.is_some() {
        active.push(crate::smooth_scroll::non_pane_pool::GIT_STATUS_PREVIEW);
    }
    if completion.is_some() {
        active.push(crate::smooth_scroll::non_pane_pool::COMPLETION);
    }
    if help_layout.is_some() {
        active.push(crate::smooth_scroll::non_pane_pool::HELP_LIST);
        active.push(crate::smooth_scroll::non_pane_pool::HELP_DETAIL);
    }
    if hover_layout.is_some() {
        active.push(crate::smooth_scroll::non_pane_pool::HOVER);
    }
    stoat
        .surface
        .ledger
        .smooth_scroll
        .drop_absent(&mut out, &active);
    // A held page describes a pool that stoatty keeps only while its pane pools
    // a terminal.
    stoat
        .surface
        .ledger
        .terminal_pages
        .retain(|pool, _| terminal_panes.iter().any(|pane| pane.region.pool == *pool));
    let pointers = pane_pointers
        .into_iter()
        .chain(tray_pointer)
        .chain(job_list_pointer);
    for region in pointers {
        stoat
            .surface
            .ledger
            .smooth_scroll
            .declare_pointer_region(&mut out, region);
    }

    // Editor and review pages render off the run loop. The loop collects a
    // snapshot -- plus the cloned view state and theme for review -- and the
    // newly-entered page indices per pane, then spawns the renders after the
    // APC batch ships, so region and scroll always reach the terminal before
    // any fill.
    struct ConflictFillParts {
        state: Arc<stoat_state::conflict_session::ConflictViewState>,
        theme: Arc<stoat_state::theme::Theme>,
    }
    enum PoolFill {
        Editor {
            snapshot: DisplaySnapshot,
            pages: Vec<u64>,
            /// Buffered pages whose gutter runs changed while their cells did
            /// not, sent after the whole pages as decorations-only fills.
            redecorate: Vec<u64>,
            pool: u32,
            width: u16,
            height: u16,
            gutter: Box<crate::smooth_scroll::PageGutter>,
            diff_view: bool,
            dim: f32,
            dials: DiffDials,
            /// The walkthrough spotlight the live grid paints on this editor.
            spotlight: Option<Spotlight>,
        },
        Conflict {
            snapshot: DisplaySnapshot,
            parts: Box<ConflictFillParts>,
            pages: Vec<u64>,
            pool: u32,
            width: u16,
            height: u16,
        },
    }
    let mut async_jobs: Vec<PoolFill> = Vec::new();
    // Found before the closures below borrow `stoat` for the rest of the emit,
    // because the search measures the focused editor through a mutable borrow.
    let spotlight = walkthrough::spotlight_of(stoat);
    let preview_dials = crate::render::commits::PreviewDials::from_stoat(stoat);
    let paint_generation = stoat.paint_generation;
    let syntax_highlight = stoat.syntax_highlight;
    // What each editor actually paints with, which is what a page's hash has to
    // carry. The diff toggle only subtracts, and only from a diff view.
    let editor_syntax = |diff_view: bool| syntax_highlight && (stoat.diff_syntax || !diff_view);
    let line_numbers = stoat.painted_line_numbers();
    let diff_dials = DiffDials::from_stoat(stoat);
    // Relative numbering follows the same pane the live render calls focused:
    // the focused split editor outside insert mode. Resolved before the ws
    // borrow so the per-pane loop can gate on it.
    let focused_editor = stoat
        .focused_editor_ids()
        .map(|(id, _)| id)
        .filter(|_| focus);
    let band_editor = stoat.active_workspace().band_editor_id();
    let focused_pool = panes
        .iter()
        .find(|(_, id, region)| region.window == 0 && focused_editor == Some(*id))
        .map(|(_, _, region)| region.pool);
    let focused_insert = stoat.focused_mode() == "insert";
    let single_band = stoat.surface.single_minimap_rect;
    let single_minimap = single_band.is_some();
    let thumb_min_rows = stoat.minimap_thumb_min_rows();
    // The focused detached pane's pool cursor, collected during the pane loop
    // and emitted after it, past the workspace borrow.
    let mut detached_cursor: Option<(u32, u64, u16)> = None;
    // The pool that takes the cursor anchor in this pass, recorded after the
    // loop, past the workspace borrow.
    let mut anchored_pool: Option<u32> = None;
    let theme_epoch = stoat.theme_epoch;
    let ws = &mut stoat.workspaces[stoat.active_workspace];
    let theme = &stoat.theme;
    let fallback_style = theme.get(stoat_state::theme::scope::UI_TEXT);
    // Resolved once for the theme rather than per pane per frame.
    let base_rich = stoat
        .chrome
        .as_ref()
        .and_then(|(_, chrome)| chrome.rich_gutter.clone());
    let severity_colors = stoat
        .chrome
        .as_ref()
        .and_then(|(_, chrome)| chrome.severity.clone());
    let blame_colors = stoat
        .chrome
        .as_ref()
        .and_then(|(_, chrome)| Some((chrome.blame.clone()?, chrome.gutter_bg)));
    let cursor_line_fill = stoat
        .chrome
        .as_ref()
        .and_then(|(_, chrome)| crate::render::paint::style_rgb(chrome.cursor_line));
    let data_cursor_line_fill = stoat
        .chrome
        .as_ref()
        .and_then(|(_, chrome)| crate::render::paint::style_rgb(chrome.data_cursor_line));
    let now_epoch = stoat_state::commit_picker::now_epoch(&stoat.executor);
    // A diff page draws its gutter as runs only when the page gutter colors and
    // the diff colors both resolve. The dim only fades the colors, so one answer
    // holds for every pane.
    let diff_rich =
        crate::render::review::resolve_diff_rich_colors(theme, fallback_style, 0.0).is_some();
    let decorate_pages = stoat.stoatty_protocol >= FILL_DECORATIONS_PROTOCOL;
    let batch_decorations = stoat.stoatty_protocol >= BATCHED_DECORATIONS_PROTOCOL;
    let page_icons = stoat.stoatty_protocol >= PAGE_ICONS_PROTOCOL;
    // The frame's scene keeps the pixel rows it painted under, which a page's
    // own scene never states, so the pages draw their chips and notes as the
    // grid did.
    let pixel_rows = crate::render::pixel_rows::row_metrics_of(theme, &stoat.surface.apc_scene);
    for (_, editor_id, region) in &panes {
        let region = *region;
        let Some(editor) = ws.editors.get_mut(*editor_id) else {
            continue;
        };
        // The pane cache key's blame value, which the pages hold to the same
        // toggle and landed blames as the live grid.
        let blame = ws
            .panes
            .split_panes()
            .find(|(_, pane)| pane.index == region.pool)
            .is_some_and(|(_, pane)| pane.blames(editor))
            .then_some(ws.blame.epoch);
        // A pooled page carries the same fade as its pane's live grid, so a
        // wheel glide over it never flashes bright content.
        let dim =
            crate::render::pane_fade(focused_editor == Some(*editor_id), inactive_dim, modal_dim);
        // The walkthrough spotlight rides the pages of the editor the live grid
        // paints it on, so a glide composites the lit annotation and the dim.
        let page_spotlight = spotlight
            .as_ref()
            .filter(|(lit, _)| lit == editor_id)
            .map(|(_, spotlight)| spotlight);
        // At rest the pool target is the declared rest, scroll_row plus the
        // wheel fraction. A follow or a jump moves scroll_row and resets
        // scroll_frac, but it leaves the eased scroll_offset behind. A target
        // from that stale offset rests between rows, and the terminal then
        // holds its composite over the live grid. The eased offset is the
        // target only while a glide is in flight, so the pool eases with it
        // from the old rest to the new one.
        let scroll_offset = match editor.scroll_glide {
            ScrollGlide::None => editor.scroll_row as f32 + editor.scroll_frac,
            ScrollGlide::Page | ScrollGlide::Wheel => editor.scroll_offset,
        };
        // A reload's seat moved the view with the text under it. A pool that
        // only takes the moved target eases there, and a pool declared again
        // starts on it, so the pool is dropped before the pages emit below.
        if std::mem::take(&mut editor.pool_swap)
            && stoat
                .surface
                .ledger
                .smooth_scroll
                .last_target(region.pool)
                .is_some_and(|from| from != scroll_offset)
        {
            drop_pane_pool(
                &mut stoat.surface.ledger.smooth_scroll,
                [
                    &mut stoat.aux_cursor,
                    &mut stoat.surface.ledger.stack_cursor,
                ],
                &mut out,
                region.pool,
            );
        }
        // Review rows regenerate on accept/reject and their gutter glyphs
        // change on stage/unstage, so the session version is the pool's
        // content version. Plain editors stay stable while scrolling, save
        // for the syntax-highlight toggle (recolors every row), a diagnostics
        // change (restyles the gutter), and a gutter-width change (reflows the
        // inset), so a buffered page must refill when any of those move. The
        // emit below holds that refill while the pool's scroll target rests,
        // deferring it until the target next moves.
        //
        // Relative numbers reference the cursor's buffer line. The wheel
        // glide's cursor-follow drags that line every row, so a wheel glide
        // holds the baked line until the settle, which keeps the page versions
        // stable instead of refreshing the window per dragged row. The settle
        // emit recomputes the live line and refreshes the window once, as whole
        // pages or as gutter runs. A page glide lands the cursor before it
        // arms, so its pages carry the landed line and its settle has nothing
        // to refresh.
        let current_line = if editor.scroll_glide == ScrollGlide::Wheel {
            editor.pool_current_line
        } else {
            let line = (line_numbers == LineNumbers::Relative
                && !focused_insert
                && focused_editor == Some(*editor_id))
            .then(|| crate::render::editor::editor_cursor_position(editor).map(|(line, _)| line))
            .flatten();
            editor.pool_current_line = line;
            line
        };
        let snapshot = editor.display_map.snapshot();
        // The Blame Column selects the commit of the cursor's line in any
        // numbering mode, and a wheel glide holds that line as it holds the
        // numbered one. The cursor fill covers the line, or its display row
        // under line:column numbering, and the glide holds that row too.
        let cursor_line = if editor.scroll_glide == ScrollGlide::Wheel {
            editor
                .pool_cursor_line
                .map(|(line, row)| CursorLine { line, row })
        } else {
            let cursor = (focused_editor == Some(*editor_id))
                .then(|| CursorLine::of(editor, &snapshot))
                .flatten();
            editor.pool_cursor_line = cursor.map(|cursor| (cursor.line, cursor.row));
            cursor
        };
        let blame_selected = blame
            .and(cursor_line)
            .and_then(|cursor| ws.blame.commit_index(editor.buffer_id, cursor.line - 1));

        // The rich gutter lays its numbers over the page as runs, so a
        // terminal that reads decorations-only fills takes a cursor line change
        // as new runs over cells it keeps. The fallback gutter paints numbers
        // into cells, so it keeps the line in the cell version. A diff page's
        // buffer column takes the line as a plain gutter does, as runs when its
        // diff colors resolve too and as cells when they do not. Only a
        // conflict page's stage gutters number rows absolutely, so the line
        // reaches neither of its versions.
        //
        // A decorations-only fill repaints the Blame Column only where the
        // gutter splits. There the selected commit joins the decoration
        // version, and elsewhere the cell version.
        let split_gutter = decorate_pages
            && base_rich.is_some()
            && editor.conflict_view.is_none()
            && (!editor.diff_view || diff_rich);
        // A plain editor's page fills its cursor line with a bar among its
        // decorations, so a cursor step redecorates the window and refills no
        // page. A page whose gutter does not split takes no decorations-only
        // fill, so a fill there costs a whole refill per step, and it draws
        // none.
        let fill_line = cursor_line
            .filter(|_| split_gutter && !editor.diff_view && editor.conflict_view.is_none())
            .zip(match editor.data_chrome {
                true => data_cursor_line_fill,
                false => cursor_line_fill,
            });
        let decoration_version = match split_gutter {
            true => {
                let mut hasher = DefaultHasher::new();
                current_line.hash(&mut hasher);
                blame_selected.hash(&mut hasher);
                fill_line.hash(&mut hasher);
                hasher.finish()
            },
            false => 0,
        };

        // The pair carries every edit and every layer reflow into the content
        // hash below.
        let buffer_version = editor.display_map.buffer_snapshot().version();
        let paint_version = snapshot.paint_version();
        let spans = editor
            .gutter_severity_cache
            .as_ref()
            .map(|cache| cache.spans.clone())
            .unwrap_or_default();
        let content_version = editor_page_content_version(
            editor_syntax(editor.diff_view),
            editor.gutter_width,
            editor.display_map.wrap_width(),
            current_line.filter(|_| !split_gutter && editor.conflict_view.is_none()),
            editor
                .gutter_severity_cache
                .as_ref()
                .map_or(0, |cache| cache.version),
            editor.diff_view,
            editor.display_map.diff_version(),
            dim,
            diff_dials,
            buffer_version,
            paint_version,
            theme_epoch,
            page_spotlight,
            eol_page_stamp(editor.eol_cursor, &spans),
            blame,
            blame_selected.filter(|_| !split_gutter),
            line_marks::stamp(
                editor.marks.as_deref(),
                &editor.mark_layers(),
                &editor.list_tails,
                None,
                None,
            ),
        );
        // A conflict page draws the chip menu's pick buttons, which change no
        // buffer or paint version, so the open menu joins the page's version.
        let content_version = match editor
            .conflict_view
            .as_ref()
            .and_then(|state| state.chip_menu)
        {
            Some(chunk) => {
                let mut hasher = DefaultHasher::new();
                (content_version, chunk).hash(&mut hasher);
                hasher.finish()
            },
            None => content_version,
        };
        // The spotlight recolors only the rows it lights, so where it falls is
        // each page's own version. A diff-view page draws no spotlight.
        let lit = page_spotlight
            .filter(|_| !editor.diff_view)
            .map(|spotlight| {
                (
                    spotlight.color,
                    crate::smooth_scroll::spotlight_display_span(&snapshot, spotlight),
                )
            });
        // A move releases a change the rest held, and its scroll goes out in
        // this batch, ahead of the fills that render on the pool. The pages the
        // first composite reads, under the last target and under the new one,
        // render here, so their fills reach the terminal before the scroll. A
        // pool's first emit holds nothing to release, and a conflict page has a
        // renderer of its own, so both leave every page to the pool.
        let composited = stoat
            .surface
            .ledger
            .smooth_scroll
            .last_target(region.pool)
            .filter(|_| editor.conflict_view.is_none())
            .map(|from| {
                (
                    composited_pages(from, region.height),
                    composited_pages(scroll_offset, region.height),
                )
            });
        let gutter = crate::smooth_scroll::PageGutter::new(
            line_numbers != LineNumbers::Off,
            editor
                .gutter_severity_cache
                .as_ref()
                .map(|cache| cache.map.clone())
                .unwrap_or_default(),
            theme.clone(),
            base_rich.clone().map(|r| r.dim(dim)),
            current_line,
        )
        .batched(batch_decorations)
        .page_icons(page_icons)
        .diagnostics(crate::smooth_scroll::PageDiagnostics {
            spans,
            colors: severity_colors.clone(),
            messages: editor
                .diagnostic_span_cache
                .as_ref()
                .map(|cache| cache.messages.clone())
                .unwrap_or_default(),
            eol: editor.eol_cursor,
        })
        .blamed(
            blame_colors
                .as_ref()
                .filter(|_| blame.is_some())
                .map(|(colors, bg)| crate::smooth_scroll::PageBlame {
                    colors: match bg {
                        Some(bg) => colors.dim(*bg, dim),
                        None => colors.clone(),
                    },
                    rows: ws.blame.rows(editor.buffer_id).cloned(),
                    base: ws.blame.base(editor.buffer_id).cloned(),
                    now_epoch,
                    selected: blame_selected,
                }),
        )
        .cursor_line(fill_line)
        .pixel_rows(pixel_rows)
        .fold_lane(editor.has_data_folds())
        .marks(editor.marks.clone())
        .layers(editor.shared_mark_layers())
        .list_tails(editor.list_tails.clone());
        let diff_view = editor.diff_view;
        let mut rendered = Vec::new();
        let Refill {
            mut entered,
            redecorated,
        } = pool::emit_pages_into(
            &mut out,
            &mut stoat.surface.ledger.smooth_scroll,
            region,
            scroll_offset,
            u64::from(snapshot.line_count()),
            PageVersions {
                cells: content_version,
                decorations: decoration_version,
            },
            |index| spotlight_page_version(lit, index, region.height),
            // Editor panes refill constantly at rest for the cursor line,
            // focus dim, and diagnostics, so they hold the window until the
            // glide starts.
            true,
            |index| {
                let Some((under_from, under_target)) = &composited else {
                    return Vec::new();
                };
                if !under_from.contains(&index) && !under_target.contains(&index) {
                    return Vec::new();
                }
                rendered.push(index);
                let top_row = crate::smooth_scroll::page_top_row(index, region.height);
                let bottom = top_row.saturating_add(u32::from(region.height));
                crate::smooth_scroll::render_page_from_snapshot(
                    &snapshot,
                    top_row,
                    fallback_style,
                    region.width,
                    region.height,
                    &gutter,
                    diff_view,
                    dim,
                    diff_dials,
                    snapshot.highlighted_endpoints(top_row..bottom),
                    None,
                    page_spotlight,
                )
            },
        );
        entered.retain(|page| !rendered.contains(page));

        // Per-pane mode feeds each pane's own strip, keyed by its pool. Single
        // mode feeds one shared strip (u32::MAX) for the tracked pane only.
        // Aux windows draw no minimap, so a windowed region feeds no strip.
        let view_strip = if region.window != 0 {
            None
        } else if single_minimap {
            (band_editor == Some(*editor_id))
                .then_some(stoat_state::minimap::SINGLE_MINIMAP_STRIP_ID)
        } else {
            editor.minimap_rect.is_some().then_some(region.pool)
        };
        if let Some(strip_id) = view_strip {
            // The strip is one row per buffer line, or per band under a fold,
            // while the editor scrolls in display rows, so the window converts
            // before it ships. A diff view's or a conflict view's strip is one row
            // per display row, so its window needs no conversion. The conversion
            // is deferred into the closure because an idle frame has nothing to
            // convert that the last one did not. A fold or a Thumb Minimum that
            // moves converts again.
            let rows = region.height as u32;
            let density = editor.minimap_density;
            let display_rows = editor.display_row_strip();
            let stamp = {
                let mut hasher = DefaultHasher::new();
                display_map_stamp(buffer_version, paint_version).hash(&mut hasher);
                density
                    .map(|density| density.lines_per_row)
                    .hash(&mut hasher);
                thumb_min_rows.hash(&mut hasher);
                hasher.finish()
            };
            let inputs = MinimapWindowInputs::new(scroll_offset, stamp, rows);
            stoat.surface.ledger.smooth_scroll.emit_minimap_view(
                &mut out,
                strip_id,
                region.pool,
                inputs,
                || {
                    let (top, visible) = match display_rows {
                        true => diff_view_window(&snapshot, scroll_offset, rows),
                        false => minimap_view_window(&snapshot, scroll_offset, rows),
                    };
                    match density {
                        Some(density) => {
                            let (top_256, visible_256) = density::thumb_rows_256(
                                (top * 256.0) as u64,
                                u32::from(visible),
                                density.lines_per_row,
                                thumb_min_rows,
                            );
                            (top_256 as f32 / 256.0, visible_256)
                        },
                        None => (top, u32::from(visible) * 256),
                    }
                },
            );

            // A strip that does not fit scrolls, and its Coverage Rail shows
            // the whole file, so the rail's thumb covers the rows the strip
            // shows. A diff view's or a conflict view's rail counts display
            // rows, as its strip does.
            let strip = match single_minimap {
                true => single_band,
                false => editor.minimap_rect,
            };
            if let Some(density) = density.filter(|density| !density.fits)
                && let Some(strip) = strip
            {
                let strip_rows = u32::from(strip.height) * u32::from(LINES_PER_CELL);
                stoat.surface.ledger.smooth_scroll.emit_minimap_view(
                    &mut out,
                    rail_strip_id(strip_id),
                    region.pool,
                    inputs,
                    || {
                        let ((top, visible), file_lines) = match display_rows {
                            true => (
                                diff_view_window(&snapshot, scroll_offset, rows),
                                snapshot.line_count(),
                            ),
                            false => (
                                minimap_view_window(&snapshot, scroll_offset, rows),
                                snapshot.buffer_line_count(),
                            ),
                        };
                        density::rail_window(
                            top,
                            u32::from(visible),
                            file_lines,
                            density,
                            strip_rows,
                            thumb_min_rows,
                        )
                    },
                );
            }
        }

        // While the focused pane glides, ship the cursor's content anchor so
        // the terminal draws it riding the eased offset. A None cell (cursor
        // off-view at the last paint) skips the emit, so the terminal falls
        // back to its plain ease. A detached pane's cursor is handled just
        // below instead, so it is excluded here.
        //
        // An unaligned rest ships it too. The terminal holds its composite at
        // that fraction rather than handing the region back, so the drawn
        // cursor has to ride the shifted content after the glide ends.
        if region.window == 0
            && focused_editor == Some(*editor_id)
            && (editor.scroll_glide != ScrollGlide::None || editor.scroll_frac != 0.0)
            && let Some((col, _)) = editor.cursor_screen_cell
        {
            let row = editor_view::cursor_display_row(editor) as u64;
            stoatty_protocol::command::encode_pool_cursor_into(
                &mut out,
                &stoatty_protocol::command::PoolCursorCommand {
                    pool: region.pool,
                    row,
                    col,
                },
            );
            anchored_pool = Some(region.pool);
        }

        // A focused detached pane draws its cursor from its window pool. No
        // live paint records its screen cell, so derive the display cell
        // directly. The actual emit is change-gated after the loop.
        if region.window != 0 && focused_editor == Some(*editor_id) {
            let (row, column) = editor_view::cursor_display_cell(editor);
            let col = region.left + editor.gutter_width + column as u16;
            detached_cursor = Some((region.pool, row as u64, col));
        }

        if !entered.is_empty() || !redecorated.is_empty() {
            if let Some(state) = editor.conflict_view.as_ref() {
                // The conflict pane is a View::Editor, so without its own
                // arm it would fill through the plain-editor page and paint
                // the bare center buffer, dropping the flanking columns.
                async_jobs.push(PoolFill::Conflict {
                    snapshot,
                    parts: Box::new(ConflictFillParts {
                        state: state.clone(),
                        theme: theme.clone(),
                    }),
                    pages: entered,
                    pool: region.pool,
                    width: region.width,
                    height: region.height,
                });
            } else {
                async_jobs.push(PoolFill::Editor {
                    snapshot,
                    pages: entered,
                    redecorate: redecorated,
                    pool: region.pool,
                    width: region.width,
                    height: region.height,
                    gutter: Box::new(gutter),
                    diff_view,
                    dials: diff_dials,
                    dim,
                    spotlight: page_spotlight.cloned(),
                });
            }
        }
    }

    // A changes view's pages paint here on the run loop, since the stack paint
    // lays every excerpt's editor out. The pool is resident, so the terminal
    // shows its pages at rest too, and no live grid shows a change sooner.
    let mut stack_anchor: Option<(u32, u64, u16)> = None;
    let mut stack_patches: Vec<Vec<u8>> = Vec::new();
    if !stack_panes.is_empty() {
        let focused_index = (focus && matches!(ws.focus, FocusTarget::SplitPane))
            .then(|| ws.panes.pane(ws.panes.focus()).index);
        // A page's diff gutter lays its numbers as runs when the diff colors
        // resolve, so a terminal that reads decorations-only fills takes a
        // move of the line relative numbers count from as new runs alone.
        let split_gutter = decorate_pages && diff_rich;
        let tallies = ws.repo_tallies();
        let repo_status = ws.repo_status();
        let no_pairs = std::collections::HashMap::new();
        // The fields the stack paint reads take the live frame's values, so a
        // page shows what the live paint shows on its rows. A page holds no
        // status row or chrome, so the rest stay empty.
        let frame = crate::render::FrameCtx {
            workspace_name: "",
            tab_bar_shown: false,
            banner_shown: false,
            chrome_bands: false,
            workspace_root: &ws.git_root,
            mode: &stoat.frame_mode,
            screen: None,
            theme,
            commits_split: None,
            preview_dials,
            diff_changes_building: false,
            chrome: &stoat
                .chrome
                .as_ref()
                .expect("refresh_chrome ran at the top of the emit")
                .1,
            pending_count: None,
            recording_register: None,
            held_buffers: &[],
            data_view_open: &stoat.settings.data_view_open,
            commit_tray: None,
            reload_flashes: &[],
            lsp_status_open: false,
            lsp_progress_entries: &[],
            spinner_phase: 0,
            lsp_servers: &[],
            diff_warm_busy: false,
            repo: repo_status.as_ref(),
            tallies: tallies.as_deref(),
            repo_root: ws.repo_root.as_deref(),
            hunk_position: None,
            conflict_position: None,
            diff_base: None,
            diff_sides: ("", ""),
            pair_sides: &no_pairs,
            lsp_pending: None,
            lsp_message: None,
            status_message: None,
            status_kind: MessageKind::Alert,
            goto_word_labels: stoat.pending_goto_word.as_ref(),
            mode_label: ("", Color::Reset),
            modal_label: None,
            diagnostics: &stoat.diagnostics,
            status_prompt: None,
            terminal_cursor_editor: focused_editor,
            composited_stacks: &[],
            line_numbers,
            wrap_mode: stoat.settings.editor_wrap.unwrap_or(WrapMode::EditorWidth),
            wrap_column: stoat.settings.editor_wrap_column.unwrap_or(80).max(1),
            scrolloff: stoat.settings.scrolloff.unwrap_or(3),
            inactive_dim,
            modal_dim,
            diff_dials,
            images_capable: false,
            batch_decorations,
            minimap_enabled: false,
            minimap_chrome: None,
            minimap_band: None,
            islands: false,
            backdrop_panels: false,
            pane_root: Rect::default(),
            float_island: None,
            dividers: &[],
            badge_cover: None,
            hover_cell: None,
            home: None,
            run_cwd: None,
            run_cmds: None,
            run_stubs: 0,
            blame: &ws.blame,
            now_epoch: stoat_state::commit_picker::now_epoch(&stoat.executor),
            #[cfg(feature = "perf")]
            perf: None,
        };

        for (_, id, region) in &stack_panes {
            let region = *region;
            let Some(state) = ws.diff_changes_views.get_mut(*id) else {
                continue;
            };
            let is_focused = focused_index == Some(region.pool);
            let content_rows = diff_changes::layout_stack(state, &mut ws.editors) as u64;
            let cells = stack_page_version(
                state,
                &mut ws.editors,
                region,
                is_focused,
                frame,
                theme_epoch,
                paint_generation,
            );
            let selection =
                painted_selection(state, &mut ws.editors, is_focused, frame, split_gutter);
            // A reload's seat moved the stack with the text under it, so the
            // pool takes the moved target as a swap, as an editor's does.
            if std::mem::take(&mut state.pool_swap)
                && stoat
                    .surface
                    .ledger
                    .smooth_scroll
                    .last_target(region.pool)
                    .is_some_and(|from| from != state.scroll as f32)
            {
                drop_pane_pool(
                    &mut stoat.surface.ledger.smooth_scroll,
                    [
                        &mut stoat.aux_cursor,
                        &mut stoat.surface.ledger.stack_cursor,
                    ],
                    &mut out,
                    region.pool,
                );
            }

            let state = &*state;
            let editors = &mut ws.editors;
            let pages = &mut stoat.surface.ledger.diff_changes_pages;
            pool::emit_pages_into(
                &mut out,
                &mut stoat.surface.ledger.smooth_scroll,
                region,
                state.scroll as f32,
                content_rows,
                PageVersions {
                    cells,
                    decorations: 0,
                },
                |_| 0,
                false,
                |index| {
                    let (page, scene) = paint_pool_page(
                        state,
                        editors,
                        &ws.buffers,
                        is_focused,
                        fallback_style,
                        frame,
                        region,
                        index,
                        PagePaint::Cells,
                    );
                    let mut bytes = crate::render::serialize_buffer(&page);
                    bytes.extend_from_slice(scene.bytes());
                    pages.insert((region.pool, index), HeldStackPage { page, selection });
                    bytes
                },
            );

            // A selection that changed paints again the pages the composite
            // reads and the page its cursor left. A move of what paints cells
            // sends the rows that differ from what the terminal holds. A move
            // of the cursor row alone paints the decorations and nothing else.
            let relative = frame.line_numbers == LineNumbers::Relative && frame.mode != "insert";
            let cursor_row = diff_changes::cursor_stack_row(state, &mut ws.editors);
            let left = state
                .last_cursor_row
                .map(|row| row as u64 / u64::from(region.height.max(1)));
            for index in composited_pages(state.scroll as f32, region.height).chain(left) {
                if !stoat
                    .surface
                    .ledger
                    .smooth_scroll
                    .holds_page(region.pool, index)
                {
                    continue;
                }
                let Some(held) = stoat
                    .surface
                    .ledger
                    .diff_changes_pages
                    .get_mut(&(region.pool, index))
                else {
                    continue;
                };
                let paint = match (
                    held.selection.cells == selection.cells,
                    held.selection.cursor_row == selection.cursor_row,
                ) {
                    (true, true) => continue,
                    (true, false) => PagePaint::DecorationsOnly,
                    (false, _) => PagePaint::Cells,
                };
                let (page, scene) = paint_pool_page(
                    state,
                    &mut ws.editors,
                    &ws.buffers,
                    is_focused,
                    fallback_style,
                    frame,
                    region,
                    index,
                    paint,
                );
                if paint == PagePaint::Cells {
                    stack_patches.extend(row_patches(region.pool, index, &held.page, &page));
                }
                // The terminal replaces a page's decorations as one set and
                // keeps its cells, so the gutter runs that count from the
                // cursor row ride beside the row patches. A decorations-only
                // paint sends them on every move of the row. A step out of
                // relative numbering is such a move too.
                let redecorate = match paint {
                    PagePaint::Cells => relative && decorate_pages,
                    PagePaint::DecorationsOnly => true,
                };
                if redecorate && !scene.bytes().is_empty() {
                    let mut batch = Vec::with_capacity(scene.bytes().len() + 32);
                    stoatty_protocol::command::encode_fill_decorations_scope(
                        &mut batch,
                        region.pool,
                        index,
                        |out| out.extend_from_slice(scene.bytes()),
                    );
                    stack_patches.push(batch);
                }
                if paint == PagePaint::Cells {
                    held.page = page;
                }
                held.selection = selection;
            }

            let anchored = state
                .focused_excerpt()
                .map(|excerpt| excerpt.editor_id)
                .filter(|editor_id| is_focused && focused_editor == Some(*editor_id));
            if let Some(editor_id) = anchored
                && let Some(row) = cursor_row
                && let Some((col, _)) = ws
                    .editors
                    .get(editor_id)
                    .and_then(|editor| editor.cursor_screen_cell)
            {
                stack_anchor = Some((region.pool, row as u64, col));
            }
            if let Some(state) = ws.diff_changes_views.get_mut(*id) {
                state.last_cursor_row = cursor_row;
            }
        }
    }
    // A held page describes a slot that stoatty keeps only while the pool
    // buffers it at the content it was painted from.
    stoat
        .surface
        .ledger
        .diff_changes_pages
        .retain(|&(pool, index), _| {
            stack_panes.iter().any(|(stacked, _, _)| *stacked == pool)
                && stoat.surface.ledger.smooth_scroll.holds_page(pool, index)
        });

    // A resident pool composites at rest, and the terminal draws the cursor at
    // the anchor of every pool it composites. So the focused changes view
    // ships each move of its anchor, not only a glide's, and an idle frame
    // ships nothing. An anchor that goes away falls to the release below.
    if stack_anchor != stoat.surface.ledger.stack_cursor {
        if let Some((pool, row, col)) = stack_anchor {
            stoatty_protocol::command::encode_pool_cursor_into(
                &mut out,
                &stoatty_protocol::command::PoolCursorCommand { pool, row, col },
            );
        }
        stoat.surface.ledger.stack_cursor = stack_anchor;
    }
    let focused_pool = focused_pool.or(stack_anchor.map(|(pool, _, _)| pool));
    if let Some((pool, _, _)) = stack_anchor {
        anchored_pool = Some(pool);
    }

    // Ship the focused detached pane's cursor when it moved. An idle frame,
    // or focus leaving every detached pane, ships nothing. Detached panes live
    // in the main window's layout, so another window's emit leaves the cursor
    // alone.
    if stoat.windows.seated == MAIN_WINDOW && detached_cursor != stoat.aux_cursor {
        if let Some((pool, row, col)) = detached_cursor {
            stoatty_protocol::command::encode_pool_cursor_into(
                &mut out,
                &stoatty_protocol::command::PoolCursorCommand { pool, row, col },
            );
        }
        stoat.aux_cursor = detached_cursor;
    }

    // An anchor outlives its glide in the terminal, so the pool keeps the cursor
    // on a later glide unless it is released when its pane loses focus. A
    // focused pane keeps its anchor through its own settle, since the terminal's
    // ease continues for some frames after the editor's ends. A pass with an
    // overlay screen has no panes, so it releases a held pool that the same pass
    // drops, which the terminal ignores.
    if let Some(pool) = stoat.surface.ledger.pool_cursor_holder
        && focused_pool != Some(pool)
    {
        stoatty_protocol::command::encode_pool_cursor_release_into(&mut out, pool);
        stoat.surface.ledger.pool_cursor_holder = None;
    }
    if anchored_pool.is_some() {
        stoat.surface.ledger.pool_cursor_holder = anchored_pool;
    }

    // A terminal page is the emulator's screen, which is already at hand, so it
    // fills here rather than off the run loop as an editor page does.
    let mut page_batches = Vec::new();
    {
        let patches = stoat.stoatty_protocol >= TERMINAL_ROWS_PROTOCOL;
        let ws = &stoat.workspaces[stoat.active_workspace];
        for pane in &terminal_panes {
            page_batches.extend(emit_terminal_pool(
                &mut out,
                &mut stoat.surface.ledger.smooth_scroll,
                &mut stoat.surface.ledger.terminal_pages,
                ws,
                pane,
                theme,
                theme_epoch,
                patches,
            ));
        }
    }

    if let (Some(list), Some(finder)) = (finder_list, stoat.file_finder.as_mut()) {
        // A pixel list's rows stand off the cell grid, so its pool is resident:
        // the live cells under it stay blank, and its pages are the list even
        // at rest.
        let pixels = finder.row_metrics;
        let region = PoolRegionCommand {
            pool: crate::smooth_scroll::non_pane_pool::FINDER,
            top: list.y,
            left: list.x,
            width: list.width,
            height: list.height,
            window: 0,
            kind: PoolKind::Grid,
            dim: 0,
            resident: pixels.is_some(),
            inset: [0, 0],
        };
        // A wrapped label takes more than one row, so the pool pages by the
        // document rows that the table sums. The prefix is copied out first,
        // since the active picker borrows the whole finder.
        let prefix = finder
            .browse
            .as_ref()
            .map(|browse| browse.typed_dir.clone())
            .unwrap_or_default();
        let home = stoat.home.as_deref();
        let data_open = &stoat.settings.data_view_open;
        {
            let core = finder.active_core();
            let through = core
                .picklist
                .selected
                .saturating_add(4 * usize::from(list.height));
            crate::render::picker::ensure_row_tops(
                &mut core.picklist,
                &core.git_root,
                home,
                &prefix,
                list.width,
                through,
            );
        }
        let finder = &*finder;
        let core = finder.active_core_ref();
        let window = crate::render::picker::list_window(
            &crate::render::file_finder::finder_rows(finder, home, data_open),
            list.width,
            list.height,
            pixels,
        );
        let tops =
            crate::render::picker::row_tops(&core.picklist, list.width, &prefix).unwrap_or(&[0]);
        // The visible rows are the active picker's filtered indices, and in
        // browse mode the typed directory re-roots them, so both feed the
        // pool's content version: a re-filter or a re-root refills it. The
        // rows' marks read the scopes' lists, a pixel list's measure places
        // every row, and the rows' tags read the data_view.open setting, which
        // a config reload swaps, so all three feed the version too.
        let content_version = {
            let mut hasher = DefaultHasher::new();
            stoat.theme_epoch.hash(&mut hasher);
            finder
                .browse
                .as_ref()
                .map(|browse| browse.typed_dir.as_str())
                .unwrap_or_default()
                .hash(&mut hasher);
            core.picklist.filter_generation.hash(&mut hasher);
            finder.scopes.base_generation.hash(&mut hasher);
            hash_row_metrics(pixels, &mut hasher);
            data_open.hash(&mut hasher);
            hasher.finish()
        };
        let selected = core.picklist.selected;
        let scroll = PathListScroll::of(tops, window.first, selected, pixels, region.height);
        let held = stoat
            .surface
            .ledger
            .smooth_scroll
            .holds_region(region.pool, &region);
        pool::emit_pages_into(
            &mut out,
            &mut stoat.surface.ledger.smooth_scroll,
            region,
            scroll.offset,
            u64::MAX,
            PageVersions {
                cells: content_version,
                decorations: 0,
            },
            |page| rows_page_stamp(selected, scroll.selected.clone(), page, scroll.page_height),
            pixels.is_none(),
            |page| {
                crate::smooth_scroll::render_finder_page(
                    finder,
                    home,
                    data_open,
                    tops,
                    page,
                    theme,
                    region.width,
                    region.height,
                    pixels,
                )
            },
        );
        // A press in a pool that asked for pixels rides the window socket, so a
        // session with no socket, as over ssh, keeps the grid cell's report.
        if pixels.is_some() && stoat.window_ipc_connected {
            ask_pixel_pointer(&mut out, held, region.pool, stoat.stoatty_protocol);
        }
    }

    // The preview pane is an editor, so it pools exactly as a split pane does:
    // the same eased scroll target, the same content version, and pages filled
    // asynchronously through the editor fill path below.
    //
    // A preview at Preview Scale is a resident scaled pool over the area its
    // render laid out, which leaves out a doc pane above the source. The pool
    // is the pane at rest and the live cells under it are blank, so it holds
    // nothing, and the pages a composite reads render in this emit. The
    // region's inset is the preview's left and top pad, which the render's
    // grid left free, so the page starts where the render laid it out.
    if let Some((rect, editor_id, scaled, target_line, pad)) = modal_preview {
        let (area, kind) = match scaled {
            Some(scaled) => (
                scaled.area,
                PoolKind::Scaled {
                    scale: stoat_state::picker::PREVIEW_SCALE,
                    rows: scaled.rows,
                    cols: scaled.cols,
                },
            ),
            None => (rect, PoolKind::Grid),
        };
        let region = PoolRegionCommand {
            pool: crate::smooth_scroll::non_pane_pool::MODAL_PREVIEW,
            top: area.y,
            left: area.x,
            width: area.width,
            height: area.height,
            window: 0,
            kind,
            dim: 0,
            resident: scaled.is_some(),
            inset: [pad[0], pad[1]],
        };
        let (page_rows, page_cols) = (region.page_rows(), region.page_cols());
        let active_idx = stoat.active_workspace;
        if let Some(editor) = stoat.workspaces[active_idx].editors.get_mut(editor_id) {
            // The pane loop uses the same rule. At rest the target is
            // scroll_row plus the wheel fraction, and the eased offset is the
            // target only while a glide is in flight.
            let scroll_offset = match editor.scroll_glide {
                ScrollGlide::None => editor.scroll_row as f32 + editor.scroll_frac,
                ScrollGlide::Page | ScrollGlide::Wheel => editor.scroll_offset,
            };
            let content_version = editor_page_content_version(
                editor_syntax(editor.diff_view),
                editor.gutter_width,
                editor.display_map.wrap_width(),
                None,
                editor
                    .gutter_severity_cache
                    .as_ref()
                    .map_or(0, |cache| cache.version),
                editor.diff_view,
                editor.display_map.diff_version(),
                0.0,
                // A modal preview is not the diff view the knobs turn, so it
                // paints at the shipped dials.
                DiffDials::shipped(),
                editor.display_map.buffer_snapshot().version(),
                editor.display_map.snapshot().paint_version(),
                theme_epoch,
                None,
                0,
                None,
                None,
                line_marks::stamp(
                    editor.marks.as_deref(),
                    &editor.mark_layers(),
                    &editor.list_tails,
                    None,
                    None,
                ),
            );
            // A step between two matches in one file moves the mark and leaves
            // the text as it was, so the mark's line versions the pages too.
            let content_version = {
                let mut hasher = DefaultHasher::new();
                content_version.hash(&mut hasher);
                target_line.hash(&mut hasher);
                hasher.finish()
            };
            let snapshot = editor.display_map.snapshot();
            let severity = editor
                .gutter_severity_cache
                .as_ref()
                .map(|cache| cache.map.clone())
                .unwrap_or_default();
            let diff_view = editor.diff_view;
            // The live paint records the preview's number column as its gutter,
            // and a preview takes that column whatever the panes' setting is.
            let number_column =
                crate::render::picker::NumberColumn::new(editor.gutter_width > 0, scaled.is_some());
            let gutter = crate::smooth_scroll::PageGutter::new(
                false,
                severity,
                theme.clone(),
                base_rich.clone(),
                None,
            )
            .batched(batch_decorations)
            .page_icons(page_icons)
            .number_column(number_column)
            .target_line(target_line)
            .marks(editor.marks.clone())
            .layers(editor.shared_mark_layers())
            .list_tails(editor.list_tails.clone());

            let mut rendered = Vec::new();
            let mut entered = pool::emit_into(
                &mut out,
                &mut stoat.surface.ledger.smooth_scroll,
                region,
                scroll_offset,
                content_version,
                // A grid preview reloads on every selection step, so it holds
                // the window until the glide starts, as an editor pane does.
                scaled.is_none(),
                |index| {
                    let composited = composited_pages(scroll_offset, page_rows);
                    if scaled.is_none() || !composited.contains(&index) {
                        return Vec::new();
                    }
                    rendered.push(index);
                    let top_row = crate::smooth_scroll::page_top_row(index, page_rows);
                    let bottom = top_row.saturating_add(u32::from(page_rows));
                    crate::smooth_scroll::render_page_from_snapshot(
                        &snapshot,
                        top_row,
                        fallback_style,
                        page_cols,
                        page_rows,
                        &gutter,
                        diff_view,
                        0.0,
                        DiffDials::shipped(),
                        snapshot.highlighted_endpoints(top_row..bottom),
                        None,
                        None,
                    )
                },
            );
            entered.retain(|page| !rendered.contains(page));
            if !entered.is_empty() {
                async_jobs.push(PoolFill::Editor {
                    snapshot,
                    pages: entered,
                    redecorate: Vec::new(),
                    pool: region.pool,
                    width: page_cols,
                    height: page_rows,
                    gutter: Box::new(gutter),
                    diff_view,
                    // A modal preview is not the diff view the knobs turn, so
                    // it paints at the shipped dials.
                    dials: DiffDials::shipped(),
                    dim: 0.0,
                    spotlight: None,
                });
            }
        }
    }

    if let (Some(list), Some(finder)) = (code_search_list, stoat.code_search.as_ref()) {
        let region = PoolRegionCommand {
            pool: crate::smooth_scroll::non_pane_pool::CODE_SEARCH_LIST,
            top: list.y,
            left: list.x,
            width: list.width,
            height: list.height,
            window: 0,
            kind: PoolKind::Grid,
            dim: 0,
            resident: false,
            inset: [0, 0],
        };
        let scroll_row =
            crate::render::picker::window_start(finder.selected, list.height.max(1) as usize)
                as u32;
        // Matches stream in a batch at a time, so the count moves while a scan
        // runs and the pool refills behind it. The query covers a re-scan that
        // lands on the same count, and the invalid-pattern flag covers the
        // placeholder row, which is not a match at all.
        let content_version = {
            let mut hasher = DefaultHasher::new();
            stoat.theme_epoch.hash(&mut hasher);
            finder.last_query.hash(&mut hasher);
            finder.matches.len().hash(&mut hasher);
            finder.invalid_pattern.hash(&mut hasher);
            hasher.finish()
        };
        let git_root = stoat.active_workspace().git_root.clone();
        pool::emit_pages_into(
            &mut out,
            &mut stoat.surface.ledger.smooth_scroll,
            region,
            scroll_row as f32,
            u64::MAX,
            PageVersions {
                cells: content_version,
                decorations: 0,
            },
            |page| selection_page_stamp(finder.selected, page, region.height),
            true,
            |page| {
                crate::smooth_scroll::render_code_search_page(
                    finder,
                    &git_root,
                    page,
                    theme,
                    region.width,
                    region.height,
                )
            },
        );
    }

    if let (Some(list), Some(finder)) = (symbol_finder_list, stoat.symbol_finder.as_ref()) {
        let region = PoolRegionCommand {
            pool: crate::smooth_scroll::non_pane_pool::SYMBOL_FINDER_LIST,
            top: list.y,
            left: list.x,
            width: list.width,
            height: list.height,
            window: 0,
            kind: PoolKind::Grid,
            dim: 0,
            resident: false,
            inset: [0, 0],
        };
        let scroll_row =
            crate::render::picker::window_start(finder.selected, list.height.max(1) as usize)
                as u32;
        // The ranking is a pure function of the query and the entry list, and
        // the finder already keys its skip-rerank check on exactly that pair,
        // so the same key versions the rows the pool paints.
        let content_version = {
            let mut hasher = DefaultHasher::new();
            stoat.theme_epoch.hash(&mut hasher);
            finder.last_filter_key.hash(&mut hasher);
            hasher.finish()
        };
        let git_root = stoat.active_workspace().git_root.clone();
        pool::emit_pages_into(
            &mut out,
            &mut stoat.surface.ledger.smooth_scroll,
            region,
            scroll_row as f32,
            u64::MAX,
            PageVersions {
                cells: content_version,
                decorations: 0,
            },
            |page| selection_page_stamp(finder.selected, page, region.height),
            true,
            |page| {
                crate::smooth_scroll::render_symbol_finder_page(
                    finder,
                    &git_root,
                    page,
                    theme,
                    region.width,
                    region.height,
                )
            },
        );
    }
    if let (Some(list), Some(palette)) = (palette_list, stoat.command_palette.as_ref()) {
        let filtered = &palette.filtered;
        let match_indices = &palette.match_indices;
        let selected = &palette.selected;
        let name_offset = palette.name_offset();
        let (namespace, keys) = (palette.namespace, &palette.keys);
        let specs = &stoat.cli_specs;
        // A pixel list pools resident, as the finder's does.
        let pixels = palette.row_metrics;
        let region = PoolRegionCommand {
            pool: crate::smooth_scroll::non_pane_pool::PALETTE,
            top: list.y,
            left: list.x,
            width: list.width,
            height: list.height,
            window: 0,
            kind: PoolKind::Grid,
            dim: 0,
            resident: pixels.is_some(),
            inset: [0, 0],
        };
        let scroll_row = selected.saturating_sub(list.height.saturating_sub(1) as usize) as u32;
        let pixel_scroll = pixels.map(|metrics| {
            let window = crate::render::command_palette::command_window(
                filtered,
                *selected,
                list.height,
                metrics,
            );
            let top = crate::render::command_palette::command_top(window.first, metrics);
            PathListScroll {
                offset: top as f32 / f32::from(metrics.cell[1]),
                selected: crate::render::command_palette::command_box(filtered, *selected, metrics),
                page_height: region.height.saturating_mul(metrics.cell[1]),
            }
        });
        // The visible row set is the filtered entries, so a hash of their
        // names is the pool's content version and a re-filter refills it. The
        // leading discriminant keeps a filter-mode list from aliasing an
        // arg-mode list that shares this pool id and matches region and scroll.
        // A pixel list's measure places every row, so it feeds the version too.
        let content_version = {
            let mut hasher = DefaultHasher::new();
            stoat.theme_epoch.hash(&mut hasher);
            0u8.hash(&mut hasher);
            palette.generation.hash(&mut hasher);
            hash_row_metrics(pixels, &mut hasher);
            hasher.finish()
        };
        let held = stoat
            .surface
            .ledger
            .smooth_scroll
            .holds_region(region.pool, &region);
        pool::emit_pages_into(
            &mut out,
            &mut stoat.surface.ledger.smooth_scroll,
            region,
            pixel_scroll
                .as_ref()
                .map_or(scroll_row as f32, |scroll| scroll.offset),
            u64::MAX,
            PageVersions {
                cells: content_version,
                decorations: 0,
            },
            |page| match &pixel_scroll {
                Some(scroll) => {
                    rows_page_stamp(*selected, scroll.selected.clone(), page, scroll.page_height)
                },
                None => selection_page_stamp(*selected, page, region.height),
            },
            pixels.is_none(),
            |page| {
                crate::smooth_scroll::render_palette_page(
                    filtered,
                    match_indices,
                    *selected,
                    name_offset,
                    namespace,
                    keys,
                    specs,
                    page,
                    theme,
                    region.width,
                    region.height,
                    pixels,
                )
            },
        );
        if pixels.is_some() && stoat.window_ipc_connected {
            ask_pixel_pointer(&mut out, held, region.pool, stoat.stoatty_protocol);
        }
    }
    if let Some(rect) = palette_pointer {
        let region = PoolRegionCommand {
            pool: crate::smooth_scroll::non_pane_pool::PALETTE,
            top: rect.y,
            left: rect.x,
            width: rect.width,
            height: rect.height,
            window: 0,
            kind: PoolKind::Grid,
            dim: 0,
            resident: false,
            inset: [0, 0],
        };
        stoat
            .surface
            .ledger
            .smooth_scroll
            .declare_pointer_region(&mut out, region);
    }

    // A pixel list pools resident, as the finder's does.
    if let (Some(list), Some((picker, pixels))) = (
        palette_arg_list,
        stoat.command_palette.as_mut().and_then(|palette| {
            let pixels = palette.row_metrics;
            Some((palette.arg_picker.as_mut()?, pixels))
        }),
    ) {
        let region = PoolRegionCommand {
            pool: crate::smooth_scroll::non_pane_pool::PALETTE,
            top: list.y,
            left: list.x,
            width: list.width,
            height: list.height,
            window: 0,
            kind: PoolKind::Grid,
            dim: 0,
            resident: pixels.is_some(),
            inset: [0, 0],
        };
        // The pool pages by document rows, as the finder's does. The prefix is
        // copied out first, since the active picker borrows the whole picker.
        let prefix = picker
            .browse
            .as_ref()
            .map(|browse| browse.typed_dir.clone())
            .unwrap_or_default();
        let home = stoat.home.as_deref();
        let data_open = &stoat.settings.data_view_open;
        {
            let core = picker.active_core();
            let through = core
                .picklist
                .selected
                .saturating_add(4 * usize::from(list.height));
            crate::render::picker::ensure_row_tops(
                &mut core.picklist,
                &core.git_root,
                home,
                &prefix,
                list.width,
                through,
            );
        }
        let picker = &*picker;
        let core = picker.active_core_ref();
        let window = crate::render::picker::list_window(
            &crate::render::command_palette::arg_rows(picker, home, data_open),
            list.width,
            list.height,
            pixels,
        );
        let tops =
            crate::render::picker::row_tops(&core.picklist, list.width, &prefix).unwrap_or(&[0]);
        // The visible rows are the active picker's filtered paths, so their
        // hash is the pool's content version and a re-filter refills it. The
        // leading discriminant keeps this arg-mode list from aliasing a
        // filter-mode list that shares this pool id, and the browse typed
        // directory folds re-roots in so two same-shaped filtered sets from
        // different roots cannot alias. The marks, a pixel list's measure, and
        // the data_view.open setting feed it as they do the finder's.
        let content_version = {
            let mut hasher = DefaultHasher::new();
            stoat.theme_epoch.hash(&mut hasher);
            1u8.hash(&mut hasher);
            picker
                .browse
                .as_ref()
                .map(|browse| browse.typed_dir.as_str())
                .unwrap_or_default()
                .hash(&mut hasher);
            core.picklist.filter_generation.hash(&mut hasher);
            picker
                .scopes
                .as_ref()
                .map(|scopes| scopes.base_generation)
                .hash(&mut hasher);
            hash_row_metrics(pixels, &mut hasher);
            data_open.hash(&mut hasher);
            hasher.finish()
        };
        let selected = core.picklist.selected;
        let scroll = PathListScroll::of(tops, window.first, selected, pixels, region.height);
        let held = stoat
            .surface
            .ledger
            .smooth_scroll
            .holds_region(region.pool, &region);
        pool::emit_pages_into(
            &mut out,
            &mut stoat.surface.ledger.smooth_scroll,
            region,
            scroll.offset,
            u64::MAX,
            PageVersions {
                cells: content_version,
                decorations: 0,
            },
            |page| rows_page_stamp(selected, scroll.selected.clone(), page, scroll.page_height),
            pixels.is_none(),
            |page| {
                crate::smooth_scroll::render_arg_page(
                    picker,
                    home,
                    data_open,
                    tops,
                    page,
                    theme,
                    region.width,
                    region.height,
                    pixels,
                )
            },
        );
        if pixels.is_some() && stoat.window_ipc_connected {
            ask_pixel_pointer(&mut out, held, region.pool, stoat.stoatty_protocol);
        }
    }

    if let (Some(list), Some(state)) = (
        commits_region,
        stoat.workspaces[stoat.active_workspace].focused_commits(),
    ) {
        let region = PoolRegionCommand {
            pool: crate::smooth_scroll::non_pane_pool::COMMITS,
            top: list.y,
            left: list.x,
            width: list.width,
            height: list.height,
            window: 0,
            kind: PoolKind::Grid,
            dim: 0,
            resident: false,
            inset: [0, 0],
        };
        let scroll_row = state.scroll_top as u32;
        // Commits stream in lazily, so the length and the load and end flags
        // join the content version, and new commits refill the pages. The
        // theme recolors every row, and another list in the pane replaces
        // every row even at the same length.
        let content_version = {
            let mut hasher = DefaultHasher::new();
            stoat.theme_epoch.hash(&mut hasher);
            stoat.active_workspace.hash(&mut hasher);
            stoat
                .active_workspace()
                .focused_commits_id()
                .hash(&mut hasher);
            state.commits.len().hash(&mut hasher);
            state.pending_load.is_some().hash(&mut hasher);
            state.reached_end.hash(&mut hasher);
            hasher.finish()
        };
        pool::emit_pages_into(
            &mut out,
            &mut stoat.surface.ledger.smooth_scroll,
            region,
            scroll_row as f32,
            u64::MAX,
            PageVersions {
                cells: content_version,
                decorations: 0,
            },
            |page| selection_page_stamp(state.selected, page, region.height),
            false,
            |page| {
                crate::smooth_scroll::render_commits_page(
                    state,
                    page,
                    theme,
                    region.width,
                    region.height,
                )
            },
        );
    }

    if let (Some(body), Some(picker)) = (commit_picker_body, stoat.commit_picker.as_ref()) {
        let region = PoolRegionCommand {
            pool: crate::smooth_scroll::non_pane_pool::COMMIT_PICKER_LIST,
            top: body.y,
            left: body.x,
            width: body.width,
            height: body.height,
            window: 0,
            kind: PoolKind::Grid,
            dim: 0,
            resident: false,
            inset: [0, 0],
        };
        let lanes = picker.graph_lanes;
        let scroll_row =
            crate::render::picker::window_start(picker.selected, body.height as usize) as u32;
        // A refilter rewrites every row and the column scope recolors them, so
        // both refill the pages. The selection moves the highlight only on the
        // page it leaves and the page it enters, so it stamps those pages.
        let content_version = {
            let mut hasher = DefaultHasher::new();
            stoat.theme_epoch.hash(&mut hasher);
            picker.filter_generation.hash(&mut hasher);
            picker.filter_column.map(|c| c as usize).hash(&mut hasher);
            lanes.hash(&mut hasher);
            hasher.finish()
        };
        pool::emit_pages_into(
            &mut out,
            &mut stoat.surface.ledger.smooth_scroll,
            region,
            scroll_row as f32,
            u64::MAX,
            PageVersions {
                cells: content_version,
                decorations: 0,
            },
            |page| selection_page_stamp(picker.selected, page, region.height),
            false,
            |page| {
                crate::smooth_scroll::render_commit_picker_list_page(
                    picker,
                    lanes,
                    page,
                    theme,
                    region.width,
                    region.height,
                )
            },
        );
    }

    if let (Some(rect), Some(picker)) = (commit_picker_preview, stoat.commit_picker.as_ref())
        && let Some(session) =
            picker
                .selected_commit()
                .and_then(|c| match picker.preview_sessions.get(&c.sha) {
                    Preview::Built(document) => Some(Arc::clone(document)),
                    Preview::Empty | Preview::Unbuilt => None,
                })
    {
        let patch = PatchPool {
            pool: crate::smooth_scroll::non_pane_pool::COMMIT_PICKER_PREVIEW,
            rect,
            scroll: picker.preview_scroll,
            content_version: patch_version(
                stoat,
                picker.selected_commit().map(|c| c.sha.as_str()),
                &session,
                rect.width,
            ),
        };
        let scaled_cell = stoat.scaled_cell();
        let dials = crate::render::commits::PreviewDials::from_stoat(stoat);
        emit_patch_pool(
            &mut out,
            &mut stoat.surface.ledger.smooth_scroll,
            patch,
            &session,
            scaled_cell,
            dials,
            theme,
        );
    }

    // On a terminal that draws scaled pools the stack lays out at Preview
    // Scale, as the commit picker's diff does, in a resident scaled pool whose
    // pages draw the body at rest over the cells the live paint blanks.
    // Elsewhere its pool is a grid pool over the cells the live paint fills.
    // Either pool takes the body under the row that counts the files above,
    // which the live paint draws at the grid's cell.
    if let Some((rect, stack, window, focus, thumb, dials, version, grid)) = git_status_stack {
        let kind = match grid {
            Some((rows, cols)) => PoolKind::Scaled {
                scale: stoat_state::picker::PREVIEW_SCALE,
                rows,
                cols,
            },
            None => PoolKind::Grid,
        };
        let region = PoolRegionCommand {
            pool: crate::smooth_scroll::non_pane_pool::GIT_STATUS_PREVIEW,
            top: rect.y,
            left: rect.x,
            width: rect.width,
            height: rect.height,
            window: 0,
            kind,
            dim: 0,
            resident: grid.is_some(),
            inset: [0, 0],
        };
        let paint = crate::render::git_status::stack::StackPaint {
            stack: &stack,
            theme,
            dials,
            focus,
        };
        pool::emit_into(
            &mut out,
            &mut stoat.surface.ledger.smooth_scroll,
            region,
            window.scroll as f32,
            version,
            false,
            |page| {
                crate::smooth_scroll::render_git_status_stack_page(
                    &paint,
                    page,
                    region.page_cols(),
                    region.page_rows(),
                )
            },
        );
        if thumb {
            stoat_state::minimap::git_status::emit_git_status_thumb(
                &mut stoat.surface.ledger.smooth_scroll,
                version,
                window,
                &mut out,
            );
        }
    }

    if let Some((prefix, layout)) = completion
        && let Some(popup) = stoat.pending_completion.as_ref()
    {
        let region = PoolRegionCommand {
            pool: crate::smooth_scroll::non_pane_pool::COMPLETION,
            top: layout.inner.y,
            left: layout.inner.x,
            width: layout.inner.width,
            height: layout.inner.height,
            window: 0,
            kind: PoolKind::Grid,
            dim: 0,
            resident: false,
            inset: [0, 0],
        };
        // A popup that rises with the pane's text pools its list where the
        // list draws.
        let region = risen_region(
            region,
            crate::render::cursor_popup::popup_inset(stoat, layout.popup_area),
        );
        let scroll_row = layout.viewport_top as u32;
        // The item list is replaced wholesale on a re-query, which bumps
        // completion_generation, so that counter and the theme are the pool's
        // content version. A re-query refills without hashing every label each
        // emit.
        let content_version = {
            let mut hasher = DefaultHasher::new();
            stoat.theme_epoch.hash(&mut hasher);
            stoat.completion_generation.hash(&mut hasher);
            hasher.finish()
        };
        pool::emit_pages_into(
            &mut out,
            &mut stoat.surface.ledger.smooth_scroll,
            region,
            scroll_row as f32,
            u64::MAX,
            PageVersions {
                cells: content_version,
                decorations: 0,
            },
            |page| {
                popup
                    .selected_idx
                    .map_or(0, |row| selection_page_stamp(row, page, region.height))
            },
            true,
            |page| {
                crate::smooth_scroll::render_completion_page(
                    popup,
                    popup.selected_idx,
                    &prefix,
                    page,
                    theme,
                    region.width,
                    region.height,
                )
            },
        );
    }

    if let (Some(layout), Some(help)) = (help_layout, stoat.help.as_ref()) {
        let list = layout.list;
        let list_region = PoolRegionCommand {
            pool: crate::smooth_scroll::non_pane_pool::HELP_LIST,
            top: list.y,
            left: list.x,
            width: list.width,
            height: list.height,
            window: 0,
            kind: PoolKind::Grid,
            dim: 0,
            resident: false,
            inset: [0, 0],
        };
        let list_scroll =
            help.selected()
                .saturating_sub(list.height.saturating_sub(1) as usize) as u32;
        // The filtered entry set changes on every search refilter, so its
        // generation and the theme are the list pool's content version.
        let list_version = {
            let mut hasher = DefaultHasher::new();
            stoat.theme_epoch.hash(&mut hasher);
            help.generation.hash(&mut hasher);
            hasher.finish()
        };
        pool::emit_pages_into(
            &mut out,
            &mut stoat.surface.ledger.smooth_scroll,
            list_region,
            list_scroll as f32,
            u64::MAX,
            PageVersions {
                cells: list_version,
                decorations: 0,
            },
            |page| selection_page_stamp(help.selected(), page, list.height),
            false,
            |page| {
                crate::smooth_scroll::render_help_list_page(
                    help,
                    page,
                    theme,
                    list.width,
                    list.height,
                )
            },
        );

        let detail = layout.detail;
        let detail_region = PoolRegionCommand {
            pool: crate::smooth_scroll::non_pane_pool::HELP_DETAIL,
            top: detail.y,
            left: detail.x,
            width: detail.width,
            height: detail.height,
            window: 0,
            kind: PoolKind::Grid,
            dim: 0,
            resident: false,
            inset: [0, 0],
        };
        let detail_scroll = help.detail_scroll() as u32;
        let surface =
            crate::render::chrome::plate_colors(theme, &stoat.surface.apc_scene).is_some();
        // The detail body is the selected entry's, so a hash of its name is
        // the content version. It bumps on a selection move and on a filter
        // change that lands a different entry at the same index. The theme
        // and the fill join it, because each recolors the body.
        let detail_version = {
            let mut hasher = DefaultHasher::new();
            stoat.theme_epoch.hash(&mut hasher);
            surface.hash(&mut hasher);
            help.selected_entry()
                .map(|entry| entry.def.name())
                .hash(&mut hasher);
            hasher.finish()
        };
        pool::emit_into(
            &mut out,
            &mut stoat.surface.ledger.smooth_scroll,
            detail_region,
            detail_scroll as f32,
            detail_version,
            false,
            |page| {
                crate::smooth_scroll::render_help_detail_page(
                    help,
                    page,
                    theme,
                    surface,
                    detail.width,
                    detail.height,
                )
            },
        );
    }

    if let (Some((popup_area, inner)), Some(popup)) = (hover_layout, stoat.pending_hover.as_ref()) {
        let region = PoolRegionCommand {
            pool: crate::smooth_scroll::non_pane_pool::HOVER,
            top: inner.y,
            left: inner.x,
            width: inner.width,
            height: inner.height,
            window: 0,
            kind: PoolKind::Grid,
            dim: 0,
            resident: false,
            inset: [0, 0],
        };
        // A hover that rises with the pane's text pools its body where the
        // body draws, in pages of the region's rows.
        let region = risen_region(region, crate::render::hover::hover_inset(stoat, popup_area));
        let interior = inner.height.max(1) as usize;
        let half_page = (interior / 2).max(1);
        let scroll = popup
            .lines
            .len()
            .saturating_sub(interior)
            .min(popup.scroll_half_pages * half_page);
        // The body changes only when a new hover replaces this one, so a hash
        // of the line texts is the pool's content version.
        let content_version = {
            let mut hasher = DefaultHasher::new();
            stoat.theme_epoch.hash(&mut hasher);
            popup.generation.hash(&mut hasher);
            hasher.finish()
        };
        pool::emit_into(
            &mut out,
            &mut stoat.surface.ledger.smooth_scroll,
            region,
            scroll as f32,
            content_version,
            false,
            |page| {
                crate::render::hover::render_hover_page(
                    popup,
                    page,
                    theme,
                    region.width,
                    region.height,
                )
            },
        );

        // Ships after the region so the terminal has the pool before it is told
        // what that pool rides.
        //
        // A sketch card rides no pool. Its box and body ride the pane through
        // their own anchors, and a pool ride composites the page's unfaded text
        // over a box the pen has not closed.
        if let (Some((host, top_rows)), HoverFrame::Modal) = (popup.anchor, popup.frame) {
            stoatty_protocol::command::encode_pool_anchor_into(
                &mut out,
                &PoolAnchorCommand {
                    pool: crate::smooth_scroll::non_pane_pool::HOVER,
                    host,
                    top_rows,
                },
            );
        }
    }

    let window_patches = emit_window_content(stoat, &mut out);

    if !out.is_empty() {
        let _ = apc_tx.send(out);
    }

    // Each terminal page and each window or stack patch rides a batch of its
    // own, so a backed-up link that supersedes one drops nothing else. The
    // batch above declared their pools.
    for batch in page_batches
        .into_iter()
        .chain(window_patches)
        .chain(stack_patches)
    {
        let _ = apc_tx.send(batch);
    }

    // The batch (regions, scrolls) has shipped, so the terminal has every pool's
    // geometry before a fill lands. Render each newly-entered plain editor page on
    // a blocking worker and deliver its fill frame through the same channel, off
    // the run loop.
    for job in async_jobs {
        match job {
            PoolFill::Editor {
                snapshot,
                pages,
                redecorate,
                pool,
                width,
                height,
                gutter,
                diff_view,
                dim,
                dials,
                spotlight,
            } => {
                // One job for the whole refill rather than one per page.
                // Every page reads the same highlight endpoints and the same
                // hunk positions, and resolving those is what a page costs
                // beyond painting, so sharing them means resolving once for
                // the run instead of once per page. Fills still ship one at
                // a time, so the terminal sees each page as it finishes.
                let apc_tx = apc_tx.clone();
                let hold = stoat.frame_batches.clone();
                stoat
                    .executor
                    .spawn_blocking(move || {
                        // Bound for the whole job, so the frame's update waits
                        // for the job's last batch.
                        let _hold = hold;
                        // Endpoints wider than the rows a page paints are
                        // valid, so one resolve over the run's union serves
                        // every page in it.
                        let endpoints = match (pages.first(), pages.last()) {
                            (Some(&first), Some(&last)) => {
                                let top = crate::smooth_scroll::page_top_row(first, height);
                                let bottom = crate::smooth_scroll::page_top_row(last, height)
                                    .saturating_add(height as u32);
                                snapshot.highlighted_endpoints(top..bottom)
                            },
                            _ => HighlightEndpoints::shared(Vec::new()),
                        };
                        // Resolving these walks every hunk anchor in the file
                        // and sorts the result, for an answer that does not
                        // vary by page.
                        let live = snapshot
                            .diff_map()
                            .map(|dm| dm.live_hunks(snapshot.buffer_snapshot()));

                        for index in pages {
                            let fill = crate::smooth_scroll::render_page_fill(
                                &snapshot,
                                pool,
                                index,
                                fallback_style,
                                width,
                                height,
                                &gutter,
                                diff_view,
                                dim,
                                dials,
                                endpoints.clone(),
                                live.as_ref(),
                                spotlight.as_ref(),
                            );
                            if apc_tx.send(fill).is_err() {
                                return;
                            }
                        }

                        for index in redecorate {
                            let decorations = crate::smooth_scroll::render_page_decorations(
                                &snapshot,
                                pool,
                                index,
                                width,
                                height,
                                &gutter,
                                diff_view,
                                fallback_style,
                                dim,
                                dials,
                                live.as_ref(),
                            );
                            if decorations.is_empty() {
                                continue;
                            }
                            if apc_tx.send(decorations).is_err() {
                                return;
                            }
                        }
                    })
                    .detach();
            },
            PoolFill::Conflict {
                snapshot,
                parts,
                pages,
                pool,
                width,
                height,
            } => {
                let ConflictFillParts { state, theme } = *parts;
                for index in pages {
                    let snapshot = snapshot.clone();
                    let state = state.clone();
                    let theme = theme.clone();
                    let apc_tx = apc_tx.clone();
                    let hold = stoat.frame_batches.clone();
                    stoat
                        .executor
                        .spawn_blocking(move || {
                            let _hold = hold;
                            let fill = crate::smooth_scroll::render_conflict_page_from_parts(
                                &snapshot,
                                &state,
                                &theme,
                                pool,
                                index,
                                fallback_style,
                                width,
                                height,
                            );
                            let _ = apc_tx.send(fill);
                        })
                        .detach();
                }
            },
        }
    }
}

/// The content version of a patch preview's pool, a pool `width` cells wide.
///
/// `identity` tells one patch from another, so a different patch refills the
/// pages. A rebuilt patch whose length differs refills them too, as a theme
/// change does. A dial step repaints every row it reaches, so every dial rides
/// the version as well. A chunk label wraps by the width, so a new width
/// refills the pages.
fn patch_version(stoat: &Stoat, identity: impl Hash, session: &DiffDocument, width: u16) -> u64 {
    let mut hasher = DefaultHasher::new();
    stoat.theme_epoch.hash(&mut hasher);
    identity.hash(&mut hasher);
    width.hash(&mut hasher);
    crate::render::commits::preview_row_count(session, width).hash(&mut hasher);
    stoat.diff_soften.hash(&mut hasher);
    stoat.diff_syntax.hash(&mut hasher);
    stoat.diff_bold.hash(&mut hasher);
    stoat.diff_underline.hash(&mut hasher);
    hasher.finish()
}

/// The content version of the git status stack's pool over `rows`, a pool
/// whose pages are `width` columns wide and paint with the panel's `dials`.
///
/// The rows' source keys the pages, so a new read, a stack that goes stale or
/// current, a switch of the view, and another file in the files view each
/// refill them, and so does a stack whose row count differs, as a theme change
/// does. A dial step repaints every row it reaches. The pages paint with the
/// panel's bold and syntax pair and the session's soften level and underline
/// flag, so each of those rides the version, and the session's own bold and
/// syntax do not. The stack's two sides split the width, so a new width
/// refills the pages. The pages paint the focus edge on the rows' focus, the
/// selected row's File Header on a current stack of the changes view, so a
/// selection move refills them.
pub fn stack_pool_version(
    stoat: &Stoat,
    rows: &ShownRows<'_>,
    width: u16,
    dials: StatusDials,
) -> u64 {
    let mut hasher = DefaultHasher::new();
    stoat.theme_epoch.hash(&mut hasher);
    rows.source.hash(&mut hasher);
    rows.focus.hash(&mut hasher);
    width.hash(&mut hasher);
    rows.stack.rows.len().hash(&mut hasher);
    dials.hash(&mut hasher);
    stoat.diff_soften.hash(&mut hasher);
    stoat.diff_underline.hash(&mut hasher);
    hasher.finish()
}

/// Declare `patch`'s pool and fill the pages of `session` its scroll shows.
///
/// A patch at Preview Scale is a resident scaled pool, as a modal's source
/// preview is. The live cells under it are blank, so the pool draws the pane
/// at rest as well as in a glide. The scroll clamps through the helper the
/// paint uses, so the pool scrolls to the row the patch lands on.
fn emit_patch_pool(
    out: &mut Vec<u8>,
    state: &mut SmoothScrollState,
    patch: PatchPool,
    session: &DiffDocument,
    scaled_cell: Option<[u16; 2]>,
    dials: crate::render::commits::PreviewDials,
    theme: &stoat_state::theme::Theme,
) {
    let grid = crate::render::picker::preview_grid(patch.rect, scaled_cell, [0; 4]);
    let kind = match grid {
        Some((rows, cols)) => PoolKind::Scaled {
            scale: stoat_state::picker::PREVIEW_SCALE,
            rows,
            cols,
        },
        None => PoolKind::Grid,
    };
    let region = PoolRegionCommand {
        pool: patch.pool,
        top: patch.rect.y,
        left: patch.rect.x,
        width: patch.rect.width,
        height: patch.rect.height,
        window: 0,
        kind,
        dim: 0,
        resident: grid.is_some(),
        inset: [0, 0],
    };
    let (page_rows, page_cols) = (region.page_rows(), region.page_cols());
    let scroll_row = crate::render::commit_picker::clamped_preview_scroll(
        patch.scroll,
        session,
        page_cols,
        page_rows,
    );
    pool::emit_into(
        out,
        state,
        region,
        scroll_row as f32,
        patch.content_version,
        false,
        |page| {
            crate::smooth_scroll::render_commit_picker_preview_page(
                session, page, theme, dials, page_cols, page_rows,
            )
        },
    );
}

/// The pointer region of each split or floating pane whose Run pane last drew
/// at the board's pixels, in the pane's own pool over the rect of that paint.
///
/// The pane fills no page in the primary window, so its pool holds none and
/// gives a press the pixel from the corner of the measure the paint stored.
fn run_pointer_regions(stoat: &Stoat) -> Vec<PoolRegionCommand> {
    let ws = stoat.active_workspace();
    ws.panes
        .shown_panes()
        .filter_map(|(_, pane)| {
            let View::Run(id) = pane.view else {
                return None;
            };
            let area = ws.runs.get(id)?.pixel_box?.area;
            Some(PoolRegionCommand {
                pool: pane.index,
                top: area.y,
                left: area.x,
                width: area.width,
                height: area.height,
                window: 0,
                kind: PoolKind::Grid,
                dim: 0,
                resident: false,
                inset: [0, 0],
            })
        })
        .collect()
}

/// The pointer region of each split or floating pane whose table last drew at
/// the boards' pixels, in the pane's own pool over the pane's whole area.
///
/// The region takes in the catalog panel beside the table too, so a press on
/// the panel reports its pixel as a press on the grid does. The pane fills no
/// page, so its pool holds none and gives a press the pixel from the pane's
/// corner.
fn table_pointer_regions(stoat: &Stoat) -> Vec<PoolRegionCommand> {
    let ws = stoat.active_workspace();
    ws.panes
        .shown_panes()
        .filter_map(|(_, pane)| {
            let View::Table(id) = pane.view else {
                return None;
            };
            ws.tables.get(id)?.pixel_box?;
            let area = pane.area;
            Some(PoolRegionCommand {
                pool: pane.index,
                top: area.y,
                left: area.x,
                width: area.width,
                height: area.height,
                window: 0,
                kind: PoolKind::Grid,
                dim: 0,
                resident: false,
                inset: [0, 0],
            })
        })
        .collect()
}

/// The pointer region of the Job Tray where the tab bar last drew its chips at
/// the board's pixels, over the bar's rows from the first cell of the first
/// chip to the last cell of the last.
///
/// The tray fills no page, so its pool gives a press the pixel from the left
/// edge of the first chip's first cell.
fn tray_pointer_region(stoat: &Stoat) -> Option<PoolRegionCommand> {
    let spans = &stoat.surface.tray_spans;
    let first = spans.first().filter(|span| span.px.is_some())?;
    let last = spans.last()?;
    Some(PoolRegionCommand {
        pool: crate::smooth_scroll::non_pane_pool::JOB_TRAY,
        top: stoat.size().y,
        left: first.cells.start,
        width: last.cells.end - first.cells.start,
        height: stoat.tab_bar_rows(),
        window: 0,
        kind: PoolKind::Grid,
        dim: 0,
        resident: false,
        inset: [0, 0],
    })
}

/// The pointer region of the open Job List where its last paint laid its rows
/// out at the board's pixels, over the cell rows that the rows draw in.
///
/// The list fills no page, so its pool gives a press the pixel from the
/// corner of those rows, as
/// [`pixel_row_at`](crate::render::job_list::pixel_row_at) reads it.
fn job_list_pointer_region(stoat: &Stoat) -> Option<PoolRegionCommand> {
    let list = stoat.job_list.as_ref()?;
    let metrics = list.row_metrics?;
    let rows = crate::render::job_list::job_list_layout(
        stoat.size(),
        list.entries().len(),
        Some(metrics),
    )?
    .rows;
    (!rows.is_empty()).then_some(PoolRegionCommand {
        pool: crate::smooth_scroll::non_pane_pool::JOB_LIST,
        top: rows.y,
        left: rows.x,
        width: rows.width,
        height: rows.height,
        window: 0,
        kind: PoolKind::Grid,
        dim: 0,
        resident: false,
        inset: [0, 0],
    })
}

/// Retire every pane pool whose owner changed since the last pass, and record
/// the owners of this pass.
///
/// The id of a pane pool is its pane's index, so the id stays when the
/// surface changes. A new content version does not replace the drop. The
/// terminal still composites the slots it holds and glides on from the old
/// offset, so the pages of one file show over another until the refill lands.
/// After the drop, this pass declares and fills the pool from scratch.
///
/// A pool changes owner when it gains, loses, or swaps one. A gain or a loss
/// matters for a detached pane that changes between an editor and another
/// view, because [`emit_window_content`] keeps the same id active for the
/// content pool of the other view.
///
/// The cursor records of a focused detached pane and of a focused changes view
/// name their pools. A drop clears such a record, so the pass ships the cursor
/// to the declared pool.
fn drop_reowned_pools(
    stoat: &mut Stoat,
    out: &mut Vec<u8>,
    panes: &[(u32, EditorId, PoolRegionCommand)],
    terminal_panes: &[TerminalPoolPane],
    stack_panes: &[(u32, DiffChangesId, PoolRegionCommand)],
) {
    let workspace = stoat.active_workspace;
    let owners: std::collections::BTreeMap<u32, PoolOwner> = panes
        .iter()
        .map(|(pool, editor, _)| (*pool, PoolOwner::Editor(workspace, *editor)))
        .chain(terminal_panes.iter().map(|pane| {
            (
                pane.region.pool,
                PoolOwner::Terminal(workspace, pane.term_id),
            )
        }))
        .chain(
            stack_panes
                .iter()
                .map(|(pool, id, _)| (*pool, PoolOwner::DiffChanges(workspace, *id))),
        )
        .collect();

    let held = std::mem::take(&mut stoat.surface.ledger.pool_owners);
    let lost_or_swapped = held
        .iter()
        .filter(|(pool, owner)| owners.get(pool) != Some(owner))
        .map(|(pool, _)| *pool);
    let gained = owners
        .keys()
        .filter(|pool| !held.contains_key(pool))
        .copied();
    for pool in lost_or_swapped.chain(gained) {
        drop_pane_pool(
            &mut stoat.surface.ledger.smooth_scroll,
            [
                &mut stoat.aux_cursor,
                &mut stoat.surface.ledger.stack_cursor,
            ],
            out,
            pool,
        );
    }

    stoat.surface.ledger.pool_owners = owners;
}

/// Drop pane pool `pool` into `out`, and forget each of `cursors`, the cursor
/// records of a focused detached pane and of a focused changes view, that
/// names it, so the pass ships the cursor to the pool it declares again.
fn drop_pane_pool(
    smooth_scroll: &mut SmoothScrollState,
    cursors: [&mut Option<(u32, u64, u16)>; 2],
    out: &mut Vec<u8>,
    pool: u32,
) {
    smooth_scroll.drop_pool(out, pool);
    for cursor in cursors {
        if cursor.is_some_and(|(cursor_pool, _, _)| cursor_pool == pool) {
            *cursor = None;
        }
    }
}

/// Every visible split pane showing an editor, as `(pool id, editor id,
/// pool region)`.
///
/// One entry per [`Placement::Split`] pane whose [`View::Editor`] has a
/// non-empty content area, plain or review alike. The pool id is the pane's
/// stable [`stoat_state::pane::Pane::index`], so a pane keeps its pool across
/// frames; the region is the pane area minus its bottom status row, the same
/// content area the editor is painted into. A conflict view's region also
/// leaves out the MergeGrid's header row, and every region leaves out the rows
/// a pane keeps at its head and its foot, such as the header strip of a data
/// file's Text and the Commit Context tray, so a glide's composite never
/// covers them. A pane whose text rows rise under its head, as
/// [`EditorState::text_inset`] records, starts its region on the last head row
/// with that inset, so a glide's pages land on the rows the rest frame draws.
/// The caller pools nothing while a full-screen overlay mode is active.
pub fn editor_pool_panes(stoat: &Stoat) -> Vec<(u32, EditorId, PoolRegionCommand)> {
    let ws = stoat.active_workspace();
    ws.panes
        .split_panes()
        .filter_map(|(_, pane)| {
            if pane.placement != Placement::Split {
                return None;
            }
            let View::Editor(editor_id) = pane.view else {
                return None;
            };
            let editor = ws.editors.get(editor_id)?;

            let rows = editor_pool_rows(pane.area, editor);
            if rows.is_empty() {
                return None;
            }
            let region = PoolRegionCommand {
                pool: pane.index,
                top: rows.y,
                left: rows.x,
                width: rows.width,
                height: rows.height,
                window: 0,
                kind: PoolKind::Grid,
                dim: 0,
                resident: false,
                inset: [0, 0],
            };
            let inset = Some(editor.text_inset).filter(|&inset| inset > 0);
            Some((pane.index, editor_id, risen_region(region, inset)))
        })
        .collect()
}

/// The rows of an editor pane over `content` that its pool scrolls.
///
/// They leave out the pane's minimap strip and the rows the pane keeps at its
/// head and its foot, which do not scroll.
pub(crate) fn editor_pool_rows(content: Rect, editor: &EditorState) -> Rect {
    // The pool composite paints an opaque quad per cell across the region
    // during a glide, which would bury the right-edge minimap strip and thumb
    // drawn in the base pass. minimap_rect is Some exactly when the strip is
    // drawn, so its width is the columns to reserve.
    let strip_cols = editor.minimap_rect.map_or(0, |rect| rect.width);
    // The conflict view's MergeGrid holds its header rows above the rows that
    // scroll, so its rows start at the body its paint recorded.
    let header = editor
        .conflict_view
        .as_ref()
        .and(editor.text_rect)
        .map_or(editor.head_rows, |text| text.y.saturating_sub(content.y));
    Rect {
        y: content.y + header,
        width: content.width.saturating_sub(strip_cols),
        height: content
            .height
            .saturating_sub(header)
            .saturating_sub(editor.foot_rows),
        ..content
    }
}

/// `region` raised with text that stands `inset` logical px under the row
/// above it, or `region` as it is for `None`.
///
/// The raised region starts a row higher, on the row its first row rises
/// toward, with its pages that far under that row's top. Its pages then land
/// where the risen rows draw at rest. It keeps one row more, since the region's
/// bottom stays on its cell under rows that rise.
fn risen_region(region: PoolRegionCommand, inset: Option<u8>) -> PoolRegionCommand {
    match inset {
        Some(inset) => PoolRegionCommand {
            top: region.top - 1,
            height: region.height + 1,
            inset: [0, inset],
            ..region
        },
        None => region,
    }
}

/// Every visible split pane showing a changes view, as `(pool id, view id,
/// pool region)`.
///
/// The region is the pane's content area less its minimap strip, the rect the
/// stack paints into. It is resident, so the terminal keeps the stack's pages
/// composited at rest. A view with no excerpts pools nothing, since the line of
/// text it paints is no stack row. Neither does the pane that `covered` names,
/// which an overlay screen paints over.
pub fn diff_changes_pool_panes(
    stoat: &Stoat,
    covered: Option<PaneId>,
) -> Vec<(u32, DiffChangesId, PoolRegionCommand)> {
    let ws = stoat.active_workspace();
    ws.panes
        .split_panes()
        .filter_map(|(pane_id, pane)| {
            if pane.placement != Placement::Split || covered == Some(pane_id) {
                return None;
            }
            let View::DiffChanges(id) = pane.view else {
                return None;
            };
            let state = ws.diff_changes_views.get(id)?;
            if state.excerpts.is_empty() {
                return None;
            }

            let content = pane.area;
            let strip_cols = state.minimap_rect.map_or(0, |rect| rect.width);
            let width = content.width.saturating_sub(strip_cols);
            if width == 0 || content.height == 0 {
                return None;
            }

            Some((
                pane.index,
                id,
                PoolRegionCommand {
                    pool: pane.index,
                    top: content.y,
                    left: content.x,
                    width,
                    height: content.height,
                    window: 0,
                    kind: PoolKind::Grid,
                    dim: 0,
                    resident: true,
                    inset: [0, 0],
                },
            ))
        })
        .collect()
}

/// The rects where resident pools composite over the live grid this frame,
/// which the UI thread's row diff leaves alone.
///
/// A stack the frame declares counts once [`composited_stacks`] names its rect,
/// so the frame that first declares a pool still writes its cells. The rect of
/// every panel the frame declares is cut out, since a pane pool's composite
/// shows the live grid under a panel. Empty under a terminal that keeps no pool
/// composited at rest.
pub fn resident_pool_rects(stoat: &Stoat) -> Vec<Rect> {
    let composited = composited_stacks(stoat);
    if composited.is_empty() {
        return Vec::new();
    }
    let covered =
        crate::render::overlay_pane(stoat.active_workspace()).filter(|_| stoat.seat_has_focus());
    let pools: Vec<Rect> = diff_changes_pool_panes(stoat, covered)
        .into_iter()
        .map(|(pool, _, region)| {
            let rect = Rect::new(region.left, region.top, region.width, region.height);
            (pool, rect)
        })
        .filter(|stack| composited.contains(stack))
        .map(|(_, rect)| rect)
        .collect();
    if pools.is_empty() {
        return pools;
    }

    stoat
        .surface
        .apc_scene
        .panels()
        .fold(pools, |rects, panel| {
            let hole = Rect::new(panel.left, panel.top, panel.width, panel.height);
            rects
                .into_iter()
                .flat_map(|rect| subtract_rect(rect, hole))
                .collect()
        })
}

/// The cells of `rect` outside `hole`, as up to four rects.
///
/// The rects are the bands above and below the overlap, then the parts left
/// and right of it.
pub fn subtract_rect(rect: Rect, hole: Rect) -> impl Iterator<Item = Rect> {
    let cut = rect.intersection(hole);
    let parts = match cut.is_empty() {
        true => [rect, Rect::ZERO, Rect::ZERO, Rect::ZERO],
        false => [
            Rect::new(rect.x, rect.y, rect.width, cut.y - rect.y),
            Rect::new(
                rect.x,
                cut.bottom(),
                rect.width,
                rect.bottom() - cut.bottom(),
            ),
            Rect::new(rect.x, cut.y, cut.x - rect.x, cut.height),
            Rect::new(cut.right(), cut.y, rect.right() - cut.right(), cut.height),
        ],
    };
    parts.into_iter().filter(|part| !part.is_empty())
}

/// The rects where the terminal composites a resident grid pool over the
/// primary grid, by pool id, at the placement each pool's last emit declared
/// and filled.
///
/// The live paint of a changes view whose stack fills one of these rects
/// leaves out the stack's runs and bars, and [`resident_pool_rects`] masks the
/// same rects, so the two agree on which stacks the terminal covers. A pool
/// whose moved region waits out a resize burst holds no page, so the terminal
/// shows the live grid there and the list leaves it out. Empty under a
/// terminal that keeps no pool composited at rest.
pub fn composited_stacks(stoat: &Stoat) -> Vec<(u32, Rect)> {
    if !stoat.stoatty || stoat.stoatty_protocol < RESIDENT_POOL_PROTOCOL {
        return Vec::new();
    }
    stoat
        .surface
        .ledger
        .smooth_scroll
        .filled_regions()
        .filter(|region| region.resident && region.kind == PoolKind::Grid && region.window == 0)
        .map(|region| {
            let rect = Rect::new(region.left, region.top, region.width, region.height);
            (region.pool, rect)
        })
        .collect()
}

/// Every visible split pane showing a terminal or an agent, as the pool that
/// draws it at the terminal font size.
///
/// The pool id is the pane's stable index, as an editor pane's is, so a pane
/// that changes view keeps its id and the terminal declares it again as the
/// other kind. The region is the pane's content area, which the pool covers
/// whatever count of terminal cells it holds.
///
/// `covered` names the pane a rebase screen paints over. Its terminal pools
/// nothing, since a pool there composites its page over the screen.
pub fn terminal_pool_panes(
    stoat: &Stoat,
    inactive_dim: f32,
    modal_dim: f32,
    covered: Option<PaneId>,
) -> Vec<TerminalPoolPane> {
    let ws = stoat.active_workspace();
    let focused = (stoat.seat_has_focus() && matches!(ws.focus, FocusTarget::SplitPane))
        .then(|| ws.panes.focus());
    // The live grid fades an unfocused pane only toward an RGB theme
    // background, which is the one stoatty's clear color follows.
    let region_fades = stoat.stoatty_protocol >= POOL_DIM_PROTOCOL
        && crate::render::paint::style_rgb(
            stoat
                .theme
                .try_get(stoat_state::theme::scope::UI_BACKGROUND)
                .and_then(|style| style.bg),
        )
        .is_some();
    ws.panes
        .split_panes()
        .filter_map(|(id, pane)| {
            if pane.placement != Placement::Split || covered == Some(id) {
                return None;
            }
            let (View::Terminal(term_id) | View::Agent(term_id)) = pane.view else {
                return None;
            };
            ws.terms.get(term_id)?;

            let content = pane.area;
            if content.width == 0 || content.height == 0 {
                return None;
            }

            let is_focused = focused == Some(id);
            let fade = crate::render::pane_fade(is_focused, inactive_dim, modal_dim);
            Some(TerminalPoolPane {
                term_id,
                region: PoolRegionCommand {
                    pool: pane.index,
                    top: content.y,
                    left: content.x,
                    width: content.width,
                    height: content.height,
                    window: 0,
                    kind: PoolKind::Terminal,
                    dim: match region_fades {
                        true => (fade * 255.0).round() as u8,
                        false => 0,
                    },
                    resident: true,
                    inset: [0, 0],
                },
                is_focused,
                dim: match region_fades {
                    true => 0.0,
                    false => fade,
                },
            })
        })
        .collect()
}

/// Declare `pane`'s pool, and answer the batches that bring its one page to
/// its terminal drawn at the `(rows, cols)` stoatty reported for it.
///
/// The declaration and the scroll ride `out`, the frame's shared batch. Each
/// answered batch rides on its own, so a backed-up link that drops one for a
/// later page of the pool drops nothing else. Send them after `out`, which
/// declares the pool they land in.
///
/// A page whose cells equal the page `pages` holds for the pool sends nothing,
/// though its version moved. With `patches`, a page that changed goes out as a
/// `fill_rows` patch for each run of adjacent rows that differ from the held
/// page. Without it, or when stoatty may not hold that page, the page goes out
/// whole. stoatty holds it while the page shows the same terminal at the same
/// grid and the pool keeps its rectangle. A sent page becomes the one `pages`
/// holds. A region whose dim alone moved goes out as its own declaration, and
/// the pool keeps its page.
///
/// A pane whose grid has not been reported yet declares its region alone,
/// which is what has stoatty report it, and answers nothing. A pane whose
/// inputs all held since its last emit sends nothing.
#[allow(clippy::too_many_arguments)]
fn emit_terminal_pool(
    out: &mut Vec<u8>,
    state: &mut SmoothScrollState,
    pages: &mut std::collections::HashMap<u32, TerminalPage>,
    ws: &Workspace,
    pane: &TerminalPoolPane,
    theme: &stoat_state::theme::Theme,
    theme_epoch: u64,
    patches: bool,
) -> Vec<Vec<u8>> {
    let Some(term) = ws.terms.get(pane.term_id) else {
        return Vec::new();
    };
    let grid = ws.term_pool_grids.get(&pane.term_id).copied();
    let pool = pane.region.pool;
    let inputs = {
        let mut hasher = DefaultHasher::new();
        theme_epoch.hash(&mut hasher);
        pane.is_focused.hash(&mut hasher);
        pane.dim.to_bits().hash(&mut hasher);
        selection_key(term).hash(&mut hasher);
        hasher.finish()
    };
    let generation = term.term.generation();
    let version = {
        let mut hasher = DefaultHasher::new();
        inputs.hash(&mut hasher);
        pane.region.hash(&mut hasher);
        grid.hash(&mut hasher);
        generation.hash(&mut hasher);
        hasher.finish()
    };
    if state.already_emitted(pool, version) {
        return Vec::new();
    }
    let Some((rows, cols)) = grid else {
        pool::emit_into(out, state, pane.region, 0.0, version, false, |_| Vec::new());
        return Vec::new();
    };

    // A pool that sent no page yet holds an empty one, which no render of a
    // reported grid equals.
    let held = pages.entry(pool).or_insert_with(|| TerminalPage {
        term: pane.term_id,
        page: Buffer::empty(Rect::default()),
        spare: Buffer::empty(Rect::default()),
        generation: 0,
        inputs: 0,
    });
    // A render takes the grid's size, so an area the held page shares is the
    // grid it was rendered at.
    let area = Rect::new(0, 0, cols, rows);
    let held_by_stoatty = held.term == pane.term_id
        && state.holds_region(pool, &pane.region)
        && held.page.area == area;
    // A new dim fades the page stoatty holds, so it rides the shared batch
    // ahead of the compare, and ahead of any patch the compare answers.
    if held_by_stoatty {
        state.declare_region(out, pane.region);
    }

    // While the page's other inputs hold, a row that the screen did not damage
    // since the held page still equals it. The damaged rows alone render and
    // compare, and the held page takes the ones that changed in place.
    if patches
        && held_by_stoatty
        && held.inputs == inputs
        && let Some(mut damaged) = term.term.damaged_rows_since(held.generation)
    {
        render_terminal_rows(term, theme, pane, area, &mut held.spare, &mut damaged);
        let width = usize::from(cols);
        let changed: Vec<bool> = damaged
            .iter()
            .take(usize::from(rows))
            .enumerate()
            .map(|(row, marked)| {
                let span = row * width..(row + 1) * width;
                *marked && held.page.content[span.clone()] != held.spare.content[span]
            })
            .collect();
        for (row, _) in changed.iter().enumerate().filter(|(_, changed)| **changed) {
            let span = row * width..(row + 1) * width;
            held.page.content[span.clone()].clone_from_slice(&held.spare.content[span]);
        }
        held.generation = generation;
        state.record_content_version(pool, version);
        return patch_runs(pool, 0, &held.page, |row| {
            changed.get(usize::from(row)).copied().unwrap_or(false)
        });
    }

    render_terminal_page(term, theme, rows, cols, pane, &mut held.spare);
    if held_by_stoatty && held.spare == held.page {
        (held.generation, held.inputs) = (generation, inputs);
        state.record_content_version(pool, version);
        return Vec::new();
    }
    if patches && held_by_stoatty {
        let batches = row_patches(pool, 0, &held.page, &held.spare);
        state.record_content_version(pool, version);
        std::mem::swap(&mut held.page, &mut held.spare);
        (held.generation, held.inputs) = (generation, inputs);
        return batches;
    }

    // An empty render requests a page with no fill in `out`, which leaves the
    // page to the batch answered below.
    let entered = pool::emit_into(out, state, pane.region, 0.0, version, false, |_| Vec::new());
    if !entered.contains(&0) {
        return Vec::new();
    }

    std::mem::swap(&mut held.page, &mut held.spare);
    held.term = pane.term_id;
    (held.generation, held.inputs) = (generation, inputs);
    let page = crate::render::serialize_buffer(&held.page);
    let mut batch = Vec::new();
    stoatty_protocol::command::encode_fill_scope(&mut batch, pool, 0, |out| {
        out.extend_from_slice(&page)
    });
    vec![batch]
}

/// The endpoints of the mouse selection `term` paints, as the line and column
/// numbers a page version hashes, since a grid point derives no `Hash`.
fn selection_key(term: &TermSession) -> Option<(i32, usize, i32, usize)> {
    term.painted_selection().map(|range| {
        (
            range.start.line.0,
            range.start.column.0,
            range.end.line.0,
            range.end.column.0,
        )
    })
}

/// The `fill_rows` batches that bring `held`, page `index` that stoatty holds
/// for `pool`, to `page`, one batch for each run of adjacent rows that differ.
///
/// Both pages share one area, which is the grid each patch names.
fn row_patches(pool: u32, index: u64, held: &Buffer, page: &Buffer) -> Vec<Vec<u8>> {
    let width = usize::from(page.area.width);
    patch_runs(pool, index, page, |row| {
        let start = usize::from(row) * width;
        held.content[start..start + width] != page.content[start..start + width]
    })
}

/// The `fill_rows` batches that bring the rows `differs` marks, of page
/// `index` that stoatty holds for `pool`, to `page`, one batch for each run of
/// adjacent marked rows.
fn patch_runs(pool: u32, index: u64, page: &Buffer, differs: impl Fn(u16) -> bool) -> Vec<Vec<u8>> {
    let area = page.area;
    let mut batches = Vec::new();
    let mut row = 0;
    while row < area.height {
        if !differs(row) {
            row += 1;
            continue;
        }
        let first = row;
        while row < area.height && differs(row) {
            row += 1;
        }

        let patch = FillRowsCommand {
            pool,
            index,
            first_row: first,
            rows: row - first,
            grid_rows: area.height,
            grid_cols: area.width,
        };
        let mut batch = Vec::new();
        stoatty_protocol::command::encode_fill_rows_scope(&mut batch, &patch, |out| {
            out.extend_from_slice(&crate::render::serialize_rows(page, first..row))
        });
        batches.push(batch);
    }
    batches
}

/// Draw `term`'s screen into `buf` as a `rows` by `cols` page, as the live
/// grid draws the pane, faded by the pane's dim.
///
/// `buf` takes the page's size, so a buffer held across renders allocates only
/// when a page outgrows it.
pub fn render_terminal_page(
    term: &TermSession,
    theme: &stoat_state::theme::Theme,
    rows: u16,
    cols: u16,
    pane: &TerminalPoolPane,
    buf: &mut Buffer,
) {
    let area = Rect::new(0, 0, cols, rows);
    buf.resize(area);
    buf.content.fill(crate::render::surface_blank(theme));
    crate::render::term_pane::render_term_pane(term, theme, area, pane.is_focused, buf);
    if pane.dim > 0.0
        && let Some(bg) = crate::render::paint::style_rgb(
            theme
                .try_get(stoat_state::theme::scope::UI_BACKGROUND)
                .and_then(|style| style.bg),
        )
    {
        crate::render::pane::dim_pane_content(buf, area, bg, pane.dim);
    }
}

/// Draw the rows `rows` marks of `term`'s `area`-sized page into `buf`, as
/// [`render_terminal_page`] draws them, and leave the other rows of `buf` as
/// they were.
///
/// The cursor's row joins `rows` first, since the page draws the cursor's
/// block. Each marked row blanks before it paints, as the whole page does,
/// because a cell in the terminal's default colors keeps the style under it.
fn render_terminal_rows(
    term: &TermSession,
    theme: &stoat_state::theme::Theme,
    pane: &TerminalPoolPane,
    area: Rect,
    buf: &mut Buffer,
    rows: &mut [bool],
) {
    buf.resize(area);
    if let Some(cursor) = term.term.cursor()
        && let Some(row) = rows.get_mut(cursor.row)
    {
        *row = true;
    }
    let rows = &*rows;
    let marked = || {
        rows.iter()
            .take(usize::from(area.height))
            .enumerate()
            .filter_map(|(row, marked)| marked.then_some(row))
    };

    let width = usize::from(area.width);
    let blank = crate::render::surface_blank(theme);
    for row in marked() {
        buf.content[row * width..(row + 1) * width].fill(blank.clone());
    }
    crate::render::term_pane::render_term_rows(term, theme, area, pane.is_focused, buf, rows);
    if pane.dim > 0.0
        && let Some(bg) = crate::render::paint::style_rgb(
            theme
                .try_get(stoat_state::theme::scope::UI_BACKGROUND)
                .and_then(|style| style.bg),
        )
    {
        for row in marked() {
            let line = Rect {
                y: row as u16,
                height: 1,
                ..area
            };
            crate::render::pane::dim_pane_content(buf, line, bg, pane.dim);
        }
    }
}

/// The detached editor panes and their window-bound pool regions.
///
/// The counterpart to [`editor_pool_panes`] over the workspace's
/// windowed panes. Each region's coordinates are relative to the pane's own
/// aux window (`window` is nonzero), and no minimap-strip columns are
/// reserved since aux windows draw no minimap.
fn windowed_editor_pool_panes(stoat: &Stoat) -> Vec<(u32, EditorId, PoolRegionCommand)> {
    let ws = stoat.active_workspace();
    ws.panes
        .windowed_panes()
        .into_iter()
        .filter_map(|(pane_id, window)| {
            let pane = ws.panes.pane(pane_id);
            let View::Editor(editor_id) = pane.view else {
                return None;
            };
            ws.editors.get(editor_id)?;

            let content = pane.area;
            if content.width == 0 || content.height == 0 {
                return None;
            }

            Some((
                pane.index,
                editor_id,
                PoolRegionCommand {
                    pool: pane.index,
                    top: content.y,
                    left: content.x,
                    width: content.width,
                    height: content.height,
                    window,
                    kind: PoolKind::Grid,
                    dim: 0,
                    resident: false,
                    inset: [0, 0],
                },
            ))
        })
        .collect()
}

/// OSC 110 and OSC 111, restoring the terminal's own default foreground and
/// background after [`osc_default_colors`] overrode them.
const OSC_RESET_DEFAULT_COLORS: &[u8] = b"\x1b]110\x1b\\\x1b]111\x1b\\";

/// OSC 10 and OSC 11 setting the hosting terminal's default foreground and
/// background to `theme`'s own.
///
/// A channel the theme leaves undefined or non-RGB is skipped rather than
/// guessed at, so a partial theme overrides only what it actually specifies and
/// leaves the rest to the terminal. Both missing yields empty bytes.
pub fn osc_default_colors(theme: &stoat_state::theme::Theme) -> Vec<u8> {
    use crate::render::paint::style_rgb;
    use stoat_state::theme::scope;

    let mut out = Vec::new();
    let mut push = |code: u8, rgb: Option<[u8; 3]>| {
        if let Some([r, g, b]) = rgb {
            out.extend_from_slice(format!("\x1b]{code};#{r:02x}{g:02x}{b:02x}\x1b\\").as_bytes());
        }
    };

    push(
        10,
        style_rgb(theme.try_get(scope::UI_TEXT).and_then(|s| s.fg)),
    );
    push(
        11,
        style_rgb(theme.try_get(scope::UI_BACKGROUND).and_then(|s| s.bg)),
    );
    out
}

/// Content version of a detached pane's content rows, hashing what its render
/// reads, or [`None`] for a view whose sources are not tracked.
///
/// `None` means the caller has to paint the pane and hash the result to learn
/// whether anything moved, which is what every view did before any of them
/// carried a counter. A version answers the same question without painting, so
/// a pane sitting idle in an aux window costs a hash rather than a render, a
/// buffer copy, and a serialize per frame.
///
/// The region belongs in the hash even though nothing inside the pane draws it.
/// Acting on a match skips [`pool::emit_into`] altogether, and with it the
/// region declaration that a resize or a move to another window otherwise
/// emits.
pub fn window_content_version(
    view: &View,
    region: PoolRegionCommand,
    is_focused: bool,
    theme_epoch: u64,
    ws: &Workspace,
) -> Option<u64> {
    let mut hasher = DefaultHasher::new();
    theme_epoch.hash(&mut hasher);
    region.hash(&mut hasher);
    is_focused.hash(&mut hasher);

    match view {
        // The leading tag keeps one view kind's inputs from aliasing another's
        // after a pane changes view but keeps its index, and so its pool.
        View::Agent(term_id) | View::Terminal(term_id) => {
            let term = ws.terms.get(*term_id)?;
            0u8.hash(&mut hasher);
            term_id.hash(&mut hasher);
            term.term.generation().hash(&mut hasher);
            selection_key(term).hash(&mut hasher);
        },
        View::Run(run_id) => {
            let run = ws.runs.get(*run_id)?;
            1u8.hash(&mut hasher);
            run_id.hash(&mut hasher);
            run.scroll_offset.hash(&mut hasher);
            run.prompt.hash(&mut hasher);
            run.blocks.len().hash(&mut hasher);
            for block in run.blocks.iter().filter_map(|id| ws.cmds.get(*id)) {
                // Only the grid needs a counter. Every other field the block
                // renders is a scalar or a short string, cheap enough to hash
                // outright and safer than tracking who writes it.
                block.grid.generation().hash(&mut hasher);
                block.command.hash(&mut hasher);
                block.cwd.hash(&mut hasher);
                block.finished.hash(&mut hasher);
                block.exit_status.hash(&mut hasher);
                block.started.hash(&mut hasher);
                block.ended.hash(&mut hasher);
                block.run_count.hash(&mut hasher);
                block.step.hash(&mut hasher);
                block.elapsed_secs.hash(&mut hasher);
                block.kind.hash(&mut hasher);
                block.report.hash(&mut hasher);
                block.locations.as_ref().map(Vec::len).hash(&mut hasher);
                block.raw_view.hash(&mut hasher);
                block.in_jobs.hash(&mut hasher);
                block.stopped.hash(&mut hasher);
                block.error.hash(&mut hasher);
                block.selection.hash(&mut hasher);
                // A Stub's status and hint turn on whether its tab's session
                // lives, which no field of the Cmd records.
                let handoff = block
                    .handoff
                    .as_ref()
                    .map(|handoff| (handoff.term, ws.terms.contains_key(handoff.term)));
                handoff.hash(&mut hasher);
            }
            input_view_version(&run.input, ws, &mut hasher)?;
        },
        // An image pane paints one label, so it feeds no pool. A commits list
        // pools its rows as a surface of its own rather than as a pane, and a
        // changes view, a table, and a data diff paint on the live grid. A
        // saved relation's view paints nothing before the pump turns it into a
        // table.
        View::Editor(_)
        | View::Label(_)
        | View::Image { .. }
        | View::Commits(_)
        | View::DiffChanges(_)
        | View::Table(_)
        | View::DataDiff(_)
        | View::Database { .. } => return None,
    }

    Some(hasher.finish())
}

/// Fold an input line's rendered state into `hasher`, or return [`None`] when
/// its editor or buffer is gone and the version cannot be trusted.
///
/// The line is an editor over a one-row buffer, so what it draws moves on a
/// text edit, a cursor move, and a horizontal scroll. The buffer version, the
/// selection anchors, and the scroll row cover those in turn.
///
/// Hashing raw anchors rather than the offsets they resolve to is enough. An
/// edit can move where an anchor lands without changing the anchor itself, but
/// it bumps the buffer version in the same breath.
fn input_view_version(input: &InputView, ws: &Workspace, hasher: &mut DefaultHasher) -> Option<()> {
    let editor = ws.editors.get(input.editor_id)?;
    editor.scroll_row.hash(hasher);
    for selection in editor.selections.all_anchors() {
        selection.start.hash(hasher);
        selection.end.hash(hasher);
    }

    let buffer = ws.buffers.get(editor.buffer_id)?;
    let version = buffer.read().ok()?.version();
    version.hash(hasher);
    Some(())
}

/// One scalar standing for the text a frame paints, for the caches that compare
/// numbers rather than snapshots.
///
/// The buffer version alone misses the display layers, which reflow the same
/// text into different rows, and the paint version alone misses the edits that
/// reach no layer. Together they answer what a page cache asks: whether this
/// frame lays the rows out the way the held one did.
pub fn display_map_stamp(buffer_version: u64, paint_version: PaintVersion) -> u64 {
    let mut hasher = DefaultHasher::new();
    buffer_version.hash(&mut hasher);
    paint_version.hash(&mut hasher);
    hasher.finish()
}

/// Content version of a pooled editor page, hashing the inputs whose change
/// forces a buffered page to refill.
///
/// A page stays cached while the surface scrolls, but must repaint when the
/// syntax-highlight toggle recolors every row, a diagnostics change restyles
/// the gutter, a gutter-width or wrap-width change reflows the text, the
/// cursor's buffer line moves under relative numbers that the page paints
/// into its cells, any of the diff view's dials moves, the theme changes
/// every color on the page, or the walkthrough spotlight's dim comes on, goes
/// out, or changes.
///
/// A conflict page draws absolute line numbers, so it takes no `current_line`.
/// A diff page takes one when its buffer column paints its numbers into cells,
/// as a plain page with the fallback gutter does.
///
/// Where the spotlight lights is no part of this. It recolors only the rows it
/// lights, so [`spotlight_page_version`] carries it in each page's own
/// version, and a move between two annotations refills only the pages either
/// one lights.
///
/// `eol_stamp` is the [`eol_page_stamp`] of the record the live paint left, so
/// a change of the diagnostic messages a page prints after its lines refills
/// it.
///
/// `blame` is the blame value of the pane's cache key, so a page refills when
/// the Blame Column turns on or off and when a blame lands.
///
/// `blame_selected` is the commit the Blame Column selects, so a page refills
/// when the cursor moves onto another commit's line. A page whose gutter
/// splits carries the selection in its decoration version instead and takes
/// `None` here.
///
/// `marks` is the stamp of the line notes the pages draw, as
/// [`line_marks::stamp`] makes it, so a page refills when a new set lands,
/// when the notes go, when a mark layer lands or goes, and when a folded
/// list's tail pages.
#[allow(clippy::too_many_arguments)]
pub fn editor_page_content_version(
    syntax_highlight: bool,
    gutter_width: u16,
    wrap_width: Option<u32>,
    current_line: Option<u32>,
    severity_version: u64,
    diff_view: bool,
    diff_version: usize,
    dim: f32,
    dials: DiffDials,
    buffer_version: u64,
    paint_version: PaintVersion,
    theme_epoch: u64,
    spotlight: Option<&Spotlight>,
    eol_stamp: u64,
    blame: Option<u64>,
    blame_selected: Option<u32>,
    marks: u64,
) -> u64 {
    let mut hasher = DefaultHasher::new();
    (!syntax_highlight).hash(&mut hasher);
    gutter_width.hash(&mut hasher);
    wrap_width.hash(&mut hasher);
    current_line.hash(&mut hasher);
    severity_version.hash(&mut hasher);
    diff_view.hash(&mut hasher);
    diff_version.hash(&mut hasher);
    ((dim * 1000.0) as u32).hash(&mut hasher);
    ((dials.soften_scale * 1000.0) as u32).hash(&mut hasher);
    dials.bold.hash(&mut hasher);
    dials.underline.hash(&mut hasher);
    // A typed character and a fold both change page pixels and reach nothing
    // else here, so without the mapping stamp a file outside git (diff_version
    // stuck at 0) with no diagnostics glides pre-edit text.
    display_map_stamp(buffer_version, paint_version).hash(&mut hasher);
    theme_epoch.hash(&mut hasher);
    spotlight
        .map(|spotlight| (spotlight.dim * 1000.0) as u32)
        .hash(&mut hasher);
    eol_stamp.hash(&mut hasher);
    blame.hash(&mut hasher);
    blame_selected.hash(&mut hasher);
    marks.hash(&mut hasher);
    hasher.finish()
}

/// The cells version of every page of a changes view's pool.
///
/// It folds in the frame's inputs, and each excerpt's place in the stack and
/// the versions of its text, folds, and diff. The Scope row under each header
/// lives on the excerpt and not in the display map, so it folds in too, as
/// do the file's kind and whether the file shows its header alone. It also
/// folds in the rows and the strength of each reveal mark, so a fading
/// mark refills its pages at each step. Which excerpt holds the focus, its
/// selections, and its goto labels stay out, since a change of them reaches
/// the pages it touches as row patches.
///
/// See also:
/// - [`painted_selection`] for the stamp those patches follow.
fn stack_page_version(
    state: &DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
    region: PoolRegionCommand,
    is_focused: bool,
    frame: crate::render::FrameCtx<'_>,
    theme_epoch: u64,
    paint_generation: u64,
) -> u64 {
    let mut hasher = DefaultHasher::new();
    (theme_epoch, paint_generation, region.width, region.height).hash(&mut hasher);
    crate::render::pane_cache::dial_bits(frame.diff_dials).hash(&mut hasher);
    is_focused.hash(&mut hasher);
    frame.pane_dim(is_focused).to_bits().hash(&mut hasher);

    for excerpt in &state.excerpts {
        let Some(editor) = editors.get_mut(excerpt.editor_id) else {
            continue;
        };
        let buffer_version = editor.display_map.buffer_snapshot().version();
        let paint_version = editor.display_map.snapshot().paint_version();
        (
            excerpt.buffer_id,
            excerpt.top,
            &excerpt.rel_path,
            excerpt.folded_version,
            excerpt.conflicts,
            excerpt.collapsed,
            excerpt.empty,
            editor.display_map.wrap_width(),
            display_map_stamp(buffer_version, paint_version),
            editor.display_map.diff_version(),
            excerpt.scope_row.as_deref(),
            (excerpt.file_kind(frame.tallies), merge_note(excerpt, frame)),
        )
            .hash(&mut hasher);
        for flash in &editor.reveal_flashes {
            (&flash.rows, (flash.strength() * 255.0) as u8).hash(&mut hasher);
        }
    }
    hasher.finish()
}

/// The focused excerpt's selections and cursor row as a page of a changes
/// view's pool paints them.
///
/// An unfocused pane paints no selection into the cells. Neither does a
/// focused one whose one selection is a bare cursor that the terminal draws,
/// while no goto label shows. Otherwise the cells stamp moves with the focused
/// excerpt, its selections, whether the terminal draws its cursor, and the
/// labels.
///
/// Under relative numbering every numbered row of every excerpt counts the
/// steps from the cursor's display row, even for a cursor that paints no cell.
/// The page version holds each excerpt's layout, so the row decides the
/// numbers. The line does not, since a step onto a wrapped line's continuation
/// row keeps the line and moves every count.
///
/// With `split_gutter` the gutter lays its numbers as runs, so the row goes to
/// `cursor_row`. Otherwise the numbers are cells, and the row folds into the
/// cells stamp. The selections of a bare cursor stay out of both, so a move
/// along its display row repaints no page.
fn painted_selection(
    state: &DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
    is_focused: bool,
    frame: crate::render::FrameCtx<'_>,
    split_gutter: bool,
) -> PaintedSelection {
    let Some(excerpt) = state.focused_excerpt().filter(|_| is_focused) else {
        return PaintedSelection::default();
    };
    let Some(editor) = editors.get_mut(excerpt.editor_id) else {
        return PaintedSelection::default();
    };
    let delegated = frame.terminal_cursor_editor == Some(excerpt.editor_id);
    let paints_cells = !(delegated
        && frame.goto_word_labels.is_none()
        && crate::render::pane_cache::bare_cursor(editor));
    let relative = frame.line_numbers == LineNumbers::Relative && frame.mode != "insert";
    let row = relative.then(|| editor_view::cursor_display_row(editor));
    let numbers_in_cells = row.is_some() && !split_gutter;

    let cells = (paints_cells || numbers_in_cells).then(|| {
        let mut hasher = DefaultHasher::new();
        (state.focused, delegated, frame.goto_word_labels).hash(&mut hasher);
        if paints_cells {
            editor.selections.identity().hash(&mut hasher);
        }
        if numbers_in_cells {
            row.hash(&mut hasher);
        }
        hasher.finish()
    });
    PaintedSelection {
        cells,
        cursor_row: row.filter(|_| split_gutter).map(|row| (state.focused, row)),
    }
}

/// Paint page `index` of a changes view's pool, and answer its cells and the
/// scene of the decorations the terminal keeps on the page.
///
/// The page shows what the live paint shows on the same rows, with the fade of
/// an unfocused pane. Under [`PagePaint::DecorationsOnly`] the cells come back
/// without text, and only the scene is meant for the terminal.
#[allow(clippy::too_many_arguments)]
fn paint_pool_page(
    state: &DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
    buffers: &BufferRegistry,
    is_focused: bool,
    text_style: Style,
    frame: crate::render::FrameCtx<'_>,
    region: PoolRegionCommand,
    index: u64,
    paint: PagePaint,
) -> (Buffer, ApcScene) {
    let area = Rect::new(0, 0, region.width, region.height);
    let mut page = crate::smooth_scroll::page_buffer(area, frame.theme);
    let mut scene = ApcScene::new();
    scene.set_batch_protocol(frame.batch_decorations);
    crate::render::diff_changes::paint_stack_page(
        state,
        editors,
        buffers,
        is_focused,
        text_style,
        &mut UndercurlBatch::default(),
        frame,
        &mut page,
        &mut scene,
        crate::smooth_scroll::page_top_row(index, region.height) as usize,
        paint,
    );
    crate::render::pane::dim_pane(area, is_focused, frame, &mut page);
    (page, scene)
}

/// The cells version the walkthrough spotlight gives editor page `index` of a
/// pool whose regions are `height` rows tall.
///
/// `lit` is the spotlight's color and display span. The version hashes the
/// color with the part of the span the page holds, so a page the span misses
/// answers 0, the same as a page with no spotlight at all.
fn spotlight_page_version(
    lit: Option<([u8; 3], (DisplayPoint, DisplayPoint))>,
    index: u64,
    height: u16,
) -> u64 {
    let Some((color, (start, end))) = lit else {
        return 0;
    };

    let top_row = crate::smooth_scroll::page_top_row(index, height);
    let page_end = top_row.saturating_add(u32::from(height));
    if end.row < top_row || start.row >= page_end {
        return 0;
    }

    let from = match start.row >= top_row {
        true => (start.row, start.column),
        false => (top_row, 0),
    };
    let to = match end.row < page_end {
        true => (end.row, end.column),
        false => (page_end, 0),
    };

    let mut hasher = DefaultHasher::new();
    (color, from, to).hash(&mut hasher);
    hasher.finish()
}

/// The cells version that the end-of-line diagnostic messages give every page
/// of an editor pool, from the record `eol` that the live paint left.
///
/// A page knows no cursor, so the stamp holds only the three things that the
/// cursor changes on a page.
///
/// - Whether the messages print.
/// - The diagnostic that the popover keeps off every line.
/// - The cursor's line and the diagnostic it prints there, where that differs from the diagnostic
///   the line starts.
///
/// Each index is read after the popover's filter.
///
/// A cursor that moves over lines where the two agree leaves the stamp, so a
/// held `j` at the margin refills no page for it. A buffer with no diagnostic
/// stamps 0, so a focus move alone refills none.
fn eol_page_stamp(eol: Option<EolCursor>, spans: &[ResolvedDiag]) -> u64 {
    if spans.is_empty() {
        return 0;
    }

    let mut hasher = DefaultHasher::new();
    eol.is_some().hash(&mut hasher);
    if let Some(eol) = eol {
        let shown = |found: Option<ResolvedDiag>| {
            found
                .map(|found| found.index)
                .filter(|&index| Some(index) != eol.suppress)
        };
        let printed = shown(eol.readout);
        let started = shown(diagnostic_spans::line_start_diagnostics(spans, &[eol.line])[0]);
        eol.suppress.hash(&mut hasher);
        (printed != started)
            .then_some((eol.line, printed))
            .hash(&mut hasher);
    }
    hasher.finish()
}

/// The pages that a composite at scroll offset `offset` reads, for a pool whose
/// regions are `height` rows tall.
///
/// A composite reads one row more than the region holds, from the floored top
/// row, so past a page edge it reads into the page after the one on top.
pub fn composited_pages(offset: f32, height: u16) -> RangeInclusive<u64> {
    let top = offset.max(0.0).floor() as u64;
    let height = u64::from(height.max(1));
    top / height..=(top + height) / height
}

/// The cells stamp that a list's selected row gives list page `index` of a
/// pool whose regions are `height` rows tall.
///
/// A page answers the same stamp while it holds the selection on the same row,
/// and 0 while it holds no selection. A selection step therefore refills the
/// page the selection leaves and the page it enters, and no other.
fn selection_page_stamp(selected: usize, index: u64, height: u16) -> u64 {
    let top_row = u64::from(crate::smooth_scroll::page_top_row(index, height));
    let selected = selected as u64;
    match (top_row..top_row + u64::from(height)).contains(&selected) {
        true => selected + 1,
        false => 0,
    }
}

/// The cells stamp that a list's selected result, on the document rows
/// `rows`, gives list page `index` of a pool whose regions are `height` rows
/// tall.
///
/// The sibling of [`selection_page_stamp`] for a list whose results take more
/// than one row. A page answers `selected + 1` while its rows meet the selected
/// result's rows, and 0 while they meet none of them. A selection step
/// therefore refills each page that the selection leaves or enters.
///
/// A pixel list passes the physical px of the selected result's box and of a
/// page as `rows` and `height`, which the stamp reads alike.
fn rows_page_stamp(selected: usize, rows: Range<u32>, index: u64, height: u16) -> u64 {
    let top_row = crate::smooth_scroll::page_top_row(index, height);
    let page = top_row..top_row.saturating_add(u32::from(height));
    match rows.start < page.end && page.start < rows.end {
        true => selected as u64 + 1,
        false => 0,
    }
}

/// The document rows that result `selected` takes, from the document rows
/// `tops` of each measured result.
///
/// A result past the measured ones takes the one row after the last entry, so
/// its stamp still moves the pages as the selection moves.
fn selected_result_rows(tops: &[u32], selected: usize) -> Range<u32> {
    let last = tops.last().copied().unwrap_or(0);
    let top = tops.get(selected).copied().unwrap_or(last);
    let end = tops.get(selected + 1).copied().unwrap_or(top + 1);
    top..end
}

/// The physical px that the box of result `selected` takes in a pixel list
/// laid out by `metrics`, from the document rows `tops` of each measured
/// result.
///
/// The sibling of [`selected_result_rows`] for a pixel list. A result past the
/// measured ones takes a one-line box after the last entry, as it takes one
/// row there.
fn selected_result_span(tops: &[u32], selected: usize, metrics: RowMetrics) -> Range<u32> {
    let Some(last) = tops.len().checked_sub(1) else {
        return 0..0;
    };
    let rows = selected_result_rows(tops, selected);
    let top = metrics.top(tops, selected.min(last));
    top..top + metrics.box_height(rows.end - rows.start)
}

/// Feed the measure of a pixel list into a pool's content version, so a list
/// laid out at another cell or scale refills its pages.
fn hash_row_metrics(pixels: Option<RowMetrics>, hasher: &mut DefaultHasher) {
    pixels
        .map(|metrics| (metrics.cell, metrics.scale.to_bits()))
        .hash(hasher);
}

/// Ask the terminal to report a press in pixel list pool `pool` with the
/// pointer's pixel, which names one row where the grid cell names two.
///
/// The request lives on the terminal's pool and goes with its drop, so it goes
/// out once for each declaration of the pool, while `held` is false. A
/// terminal before [`POOL_POINTER_PROTOCOL`] takes none and reports the grid
/// cell.
fn ask_pixel_pointer(out: &mut Vec<u8>, held: bool, pool: u32, protocol: u32) {
    if held || protocol < POOL_POINTER_PROTOCOL {
        return;
    }
    stoatty_protocol::command::encode_pool_pointer_into(out, pool, true);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The messages' stamp moves only where the cursor changes what a page prints:
    /// whether the messages print, the popover's diagnostic, and a cursor line
    /// whose readout differs from the diagnostic the line starts.
    #[test]
    fn the_message_stamp_moves_only_where_the_cursor_changes_a_line() {
        let span = |start_line: u32, end_line: u32, severity, index| ResolvedDiag {
            start: start_line as usize * 10,
            end: end_line as usize * 10 + 5,
            severity,
            unnecessary: false,
            start_line,
            end_line,
            index,
        };
        let spans = [
            span(0, 2, lsp_types::DiagnosticSeverity::WARNING, 0),
            span(5, 5, lsp_types::DiagnosticSeverity::ERROR, 1),
        ];
        let at = |line, readout: Option<usize>, suppress| {
            let readout = readout.map(|index| spans[index]);
            eol_page_stamp(
                Some(EolCursor {
                    line,
                    readout,
                    suppress,
                }),
                &spans,
            )
        };

        let base = at(3, None, None);
        assert_eq!(
            [
                eol_page_stamp(None, &spans) == base,
                at(4, None, None) == base,
                at(1, Some(0), None) == base,
                at(0, Some(0), None) == base,
                at(3, None, Some(1)) == base,
            ],
            [false, true, false, true, false],
            "a record, a readout its line does not start, and the popover's pick move the stamp",
        );
        let anywhere = EolCursor {
            line: 0,
            readout: None,
            suppress: None,
        };
        assert_eq!(
            [
                eol_page_stamp(None, &[]),
                eol_page_stamp(Some(anywhere), &[])
            ],
            [0, 0],
            "a buffer with no diagnostic stamps 0",
        );
    }

    /// A selected result that wraps across a page edge stamps each page that its
    /// rows meet, and no other.
    ///
    /// With pages 4 rows tall, result 1 starts on document row 3 and takes 3 rows,
    /// so its rows meet pages 0 and 1 and miss page 2. A result past the measured
    /// ones takes the one row after the last entry.
    #[test]
    fn a_wrapped_selection_stamps_each_page_its_rows_meet() {
        let tops = [0, 3, 6, 7];
        let rows = selected_result_rows(&tops, 1);
        let stamps = [0, 1, 2].map(|page| rows_page_stamp(1, rows.clone(), page, 4));

        assert_eq!(
            (rows, stamps, selected_result_rows(&tops, 5)),
            (3..6, [2, 2, 0], 7..8),
        );
    }

    /// A pixel list's pool scrolls to its first result's pixel top in cell rows,
    /// and stamps its pages by the px of the selected result's box and of a page.
    /// A selection past the measured results takes a one-line box after them.
    #[test]
    fn a_pixel_list_scroll_counts_the_selected_box_and_a_page_in_pixels() {
        let pixels = RowMetrics {
            cell: [9, 18],
            scale: 1.0,
        };
        let tops = [0, 1, 3, 4];
        let of = |first, selected| {
            let scroll = PathListScroll::of(&tops, first, selected, Some(pixels), 5);
            (scroll.offset, scroll.selected, scroll.page_height)
        };

        assert_eq!(
            [of(1, 1), of(1, 7)],
            [(21.0 / 18.0, 21..59, 90), (21.0 / 18.0, 81..101, 90)]
        );
    }

    /// A page's spotlight version covers only the part of the span on its own
    /// rows. A move refills only the pages whose lit cells change, also when a
    /// column moves on the first or last row of a page.
    #[test]
    fn a_spotlight_page_version_covers_only_its_own_rows() {
        // Spans run [start row, start column, end row, end column] over 20-row
        // pages, so row 19 ends page 0 and row 20 starts page 1.
        let version = |span: [u32; 4], page: u64| {
            let [start_row, start_column, end_row, end_column] = span;
            let points = (
                DisplayPoint::new(start_row, start_column),
                DisplayPoint::new(end_row, end_column),
            );
            spotlight_page_version(Some(([1, 2, 3], points)), page, 20)
        };
        let refilled = |from: [u32; 4], to: [u32; 4]| -> Vec<u64> {
            (0..3)
                .filter(|&page| version(from, page) != version(to, page))
                .collect()
        };

        for (from, to, pages, label) in [
            ([5, 2, 30, 7], [5, 2, 35, 7], vec![1], "end in page 1"),
            ([5, 2, 30, 7], [8, 2, 30, 7], vec![0], "start in page 0"),
            ([20, 2, 30, 7], [20, 5, 30, 7], vec![1], "start on row 20"),
            ([5, 2, 20, 7], [5, 2, 20, 9], vec![1], "end on row 20"),
            ([5, 2, 19, 7], [5, 2, 19, 9], vec![0], "end on row 19"),
            ([1, 0, 1, 9], [50, 0, 50, 9], vec![0, 2], "span on row 1"),
        ] {
            assert_eq!(refilled(from, to), pages, "the {label} moves");
        }
        let span = (DisplayPoint::new(5, 2), DisplayPoint::new(30, 7));
        assert_ne!(
            spotlight_page_version(Some(([1, 2, 3], span)), 0, 20),
            spotlight_page_version(Some(([4, 5, 6], span)), 0, 20),
            "the same span in another color refills its page",
        );
        assert_eq!(
            (
                version([5, 2, 30, 7], 2),
                spotlight_page_version(None, 0, 20)
            ),
            (0, 0),
            "(a page the span misses, a page with no spotlight)",
        );
    }

    #[test]
    fn a_theme_defining_no_colors_pushes_nothing() {
        assert!(
            osc_default_colors(&stoat_state::theme::Theme::empty()).is_empty(),
            "with nothing to say, the terminal's own defaults stand",
        );
    }

    #[test]
    fn editor_page_content_version_tracks_the_cursor_line() {
        let paint = PaintVersion::default();
        let base = editor_page_content_version(
            true,
            3,
            None,
            Some(10),
            0,
            false,
            0,
            0.0,
            DiffDials::shipped(),
            0,
            paint,
            0,
            None,
            0,
            None,
            None,
            0,
        );
        assert_eq!(
            base,
            editor_page_content_version(
                true,
                3,
                None,
                Some(10),
                0,
                false,
                0,
                0.0,
                DiffDials::shipped(),
                0,
                paint,
                0,
                None,
                0,
                None,
                None,
                0,
            ),
            "identical inputs keep a buffered page cached"
        );
        assert_ne!(
            base,
            editor_page_content_version(
                true,
                3,
                None,
                Some(11),
                0,
                false,
                0,
                0.0,
                DiffDials::shipped(),
                0,
                paint,
                0,
                None,
                0,
                None,
                None,
                0,
            ),
            "a cursor-line move refills buffered pages"
        );
        assert_ne!(
            base,
            editor_page_content_version(
                true,
                3,
                None,
                None,
                0,
                false,
                0,
                0.0,
                DiffDials::shipped(),
                0,
                paint,
                0,
                None,
                0,
                None,
                None,
                0,
            ),
            "switching to absolute numbering refills"
        );
        assert_ne!(
            base,
            editor_page_content_version(
                true,
                3,
                Some(72),
                Some(10),
                0,
                false,
                0,
                0.0,
                DiffDials::shipped(),
                0,
                paint,
                0,
                None,
                0,
                None,
                None,
                0,
            ),
            "a wrap-width change refills buffered pages"
        );
        assert_ne!(
            base,
            editor_page_content_version(
                true,
                3,
                None,
                Some(10),
                0,
                true,
                7,
                0.0,
                DiffDials::shipped(),
                0,
                paint,
                0,
                None,
                0,
                None,
                None,
                0,
            ),
            "a diff-view hunk change refills buffered pages"
        );
        assert_ne!(
            base,
            editor_page_content_version(
                true,
                3,
                None,
                Some(10),
                0,
                false,
                0,
                0.0,
                DiffDials {
                    soften_scale: 1.5,
                    ..DiffDials::shipped()
                },
                0,
                paint,
                0,
                None,
                0,
                None,
                None,
                0,
            ),
            "a soften step refills buffered pages rather than gliding stale colors"
        );
        assert_ne!(
            base,
            editor_page_content_version(
                true,
                3,
                None,
                Some(10),
                0,
                false,
                0,
                0.25,
                DiffDials::shipped(),
                0,
                paint,
                0,
                None,
                0,
                None,
                None,
                0,
            ),
            "a focus change to a dimmed pane refills buffered pages"
        );
        assert_ne!(
            base,
            editor_page_content_version(
                true,
                3,
                None,
                Some(10),
                0,
                false,
                0,
                0.0,
                DiffDials::shipped(),
                1,
                paint,
                0,
                None,
                0,
                None,
                None,
                0,
            ),
            "a buffer edit refills buffered pages"
        );
        assert_ne!(
            base,
            editor_page_content_version(
                true,
                3,
                None,
                Some(10),
                0,
                false,
                0,
                0.0,
                DiffDials::shipped(),
                0,
                paint,
                1,
                None,
                0,
                None,
                None,
                0,
            ),
            "a theme switch refills buffered pages"
        );
        assert_ne!(
            base,
            editor_page_content_version(
                true,
                3,
                None,
                Some(10),
                0,
                false,
                0,
                0.0,
                DiffDials::shipped(),
                0,
                paint,
                0,
                None,
                1,
                None,
                None,
                0,
            ),
            "a change of the printed diagnostic messages refills buffered pages"
        );

        let blamed = |blame| {
            editor_page_content_version(
                true,
                3,
                None,
                Some(10),
                0,
                false,
                0,
                0.0,
                DiffDials::shipped(),
                0,
                paint,
                0,
                None,
                0,
                blame,
                None,
                0,
            )
        };
        assert_ne!(
            base,
            blamed(Some(0)),
            "the Blame Column turning on refills buffered pages"
        );
        assert_ne!(
            blamed(Some(0)),
            blamed(Some(1)),
            "a landed blame refills buffered pages"
        );

        let lit = |start: usize| {
            let spotlight = Spotlight {
                range: start..=start + 4,
                color: [1, 2, 3],
                dim: 0.5,
            };
            editor_page_content_version(
                true,
                3,
                None,
                Some(10),
                0,
                false,
                0,
                0.0,
                DiffDials::shipped(),
                0,
                paint,
                0,
                Some(&spotlight),
                0,
                None,
                None,
                0,
            )
        };
        assert_ne!(
            base,
            lit(6),
            "a walkthrough spotlight coming on refills buffered pages"
        );
        assert_eq!(
            lit(6),
            lit(12),
            "one moving to another annotation leaves the pool's version, since each \
                 page carries where it lights in its own"
        );
    }

    /// Line notes under another stamp refill buffered pages, and notes under
    /// the same stamp keep them.
    #[test]
    fn editor_page_content_version_tracks_the_marks() {
        let version = |marks| {
            editor_page_content_version(
                true,
                3,
                None,
                Some(10),
                0,
                false,
                0,
                0.0,
                DiffDials::shipped(),
                0,
                PaintVersion::default(),
                0,
                None,
                0,
                None,
                None,
                marks,
            )
        };

        assert_eq!(
            [version(2), version(1)].map(|other| other == version(1)),
            [false, true],
            "(another stamp, the same stamp) against a stamp",
        );
    }
}
