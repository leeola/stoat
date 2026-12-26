//! Where the open boxed modal's list and preview sit on the screen.
//!
//! The pointer's hit tests and the apc emit's pooled pages both read the open
//! modal's rects from here. Each comes from the same layout function the paint
//! uses, so a press, a wheel notch, and a pooled page all land on what the
//! user sees.

use crossterm::event::MouseEvent;
use ratatui::layout::{Position, Rect};
use stoat_state::{
    app::{ModalKind, Stoat, modal_split_share, modal_zoom_steps},
    editor_state::EditorId,
    keymap_state::{ActiveModal, active_modal},
    picker::{Preview, RowMetrics},
    query_finder::QueryRows,
};

/// Where an open boxed modal's list and preview sit, and how far the list runs.
///
/// Hit tests read this rather than each modal's own layout call, so one
/// pointer contract covers every one of them. The rects come from the same
/// layout functions the paint uses, so a clicked row always names the row
/// drawn there.
pub struct ModalSurfaces {
    /// Rows the list occupies. A press here resolves to a row index.
    pub list: Rect,
    /// The preview or detail pane, when the modal shows one. A wheel here
    /// scrolls that pane instead of stepping the list, and the pooled page
    /// covers exactly this rect.
    pub preview: Option<Rect>,
    /// Rows the list currently holds, which bounds a resolved index.
    len: usize,
    /// The selected row, which fixes the list's scroll window.
    pub selected: usize,
    /// How the list lays its results out in rows.
    rows: ListRows,
    /// The pool that pages the list, whose `pool_mouse` report names the pixel
    /// under the pointer in a pixel list, or `None` for a list that no such
    /// pool pages.
    pool: Option<u32>,
}

/// How a modal's list lays its results out in rows, which is what a press
/// reads to name the result under the pointer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ListRows {
    /// One row per result, in the window that `window_start` derives.
    OnePerResult,
    /// The palette's command list, one row per command, which a pixel list
    /// lays out in the window that `command_window` derives.
    Commands,
    /// The file finder's results, whose long labels wrap onto more rows.
    Finder,
    /// The palette argument picker's results, which wrap as the finder's do.
    PaletteArg,
    /// A config command's pick list or `cli` list, one row per result, which
    /// a pixel list lays out one row pitch apart in the window that
    /// `window_start` derives from the rows that fit.
    ArgRows,
    /// The Job List's rows, one per result, which a pixel list lays out one
    /// row pitch apart under the rule of its column header, in the window
    /// that `window_start` derives from the rows on show.
    JobRows,
    /// The Query Finder's rows in its popout at the board's pixels, one per
    /// result, in the window that `window_start` derives from the rows on show.
    QueryRows,
    /// The session finder's entries, whose roots wrap onto more rows in the
    /// window that `session_window` derives.
    Sessions,
}

impl ModalSurfaces {
    /// The result that `mouse` lands on, or [`None`] off the list and past its
    /// last result.
    ///
    /// The window comes from the same function the paint uses, so the resolved
    /// result is the one drawn under the pointer. A press on any row of a
    /// wrapped result names that result.
    ///
    /// A pixel list's rows stand off the cell grid, so a press there names the
    /// result under the pointer's pixel row, which its pool's `pool_mouse`
    /// report carries. A press with no such report, as from a terminal that
    /// reports grid cells, names the result under the middle pixel row of the
    /// cell it lands on.
    pub fn row_at(&self, stoat: &Stoat, mouse: MouseEvent) -> Option<usize> {
        if !self.list.contains(Position::new(mouse.column, mouse.row)) {
            return None;
        }
        let row = mouse.row - self.list.y;
        let home = stoat.home.as_deref();
        let (rows, pixels) = match self.rows {
            ListRows::OnePerResult => return self.one_per_result(row),
            ListRows::Sessions => {
                let picker = stoat.workspace_picker.as_ref()?;
                let (_, path_w) = crate::render::workspace_picker::path_column(self.list);
                let window =
                    crate::render::workspace_picker::session_window(picker, self.list, path_w);
                return window.result_at(u32::from(row));
            },
            ListRows::Commands => {
                let palette = stoat.command_palette.as_ref()?;
                let Some(metrics) = palette.row_metrics else {
                    return self.one_per_result(row);
                };
                let window = crate::render::command_palette::command_window(
                    &palette.filtered,
                    palette.selected,
                    self.list.height,
                    metrics,
                );
                return window.result_at(pointer_pixel_row(stoat, self.pool, row, metrics));
            },
            ListRows::ArgRows => {
                let palette = stoat.command_palette.as_ref()?;
                let Some(metrics) = palette.row_metrics else {
                    return self.one_per_result(row);
                };
                let fit = metrics.fit(self.list.height);
                let start = crate::render::picker::window_start(self.selected, fit);
                let pixel = pointer_pixel_row(stoat, self.pool, row, metrics);
                let shown = (pixel / metrics.pitch(1)) as usize;
                let index = start + shown;
                return (shown < fit && index < self.len).then_some(index);
            },
            ListRows::JobRows => {
                let list = stoat.job_list.as_ref()?;
                let Some(metrics) = list.row_metrics else {
                    return self.one_per_result(row);
                };
                let fit = list.viewport_rows.unwrap_or(1);
                let start = crate::render::picker::window_start(self.selected, fit);
                let pixel = pointer_pixel_row(stoat, self.pool, row, metrics);
                let shown = crate::render::job_list::pixel_row_at(metrics, pixel)?;
                let index = start + shown;
                return (shown < fit && index < self.len).then_some(index);
            },
            ListRows::QueryRows => {
                let finder = stoat.query_finder.as_ref()?;
                let layout = finder.row_layout?;
                let fit = finder.picker.viewport_rows.unwrap_or(1);
                let start = crate::render::picker::window_start(self.selected, fit);
                let pixel = pointer_pixel_row(stoat, self.pool, row, layout.metrics);
                let shown = crate::render::query_finder::pixel_row_at(layout, pixel)?;
                let index = start + shown;
                return (shown < fit && index < self.len).then_some(index);
            },
            ListRows::Finder => {
                let finder = stoat.file_finder.as_ref()?;
                let rows = crate::render::file_finder::finder_rows(
                    finder,
                    home,
                    &stoat.settings.data_view_open,
                );
                (rows, finder.row_metrics)
            },
            ListRows::PaletteArg => {
                let palette = stoat.command_palette.as_ref()?;
                let picker = palette.arg_picker.as_ref()?;
                let rows = crate::render::command_palette::arg_rows(
                    picker,
                    home,
                    &stoat.settings.data_view_open,
                );
                (rows, palette.row_metrics)
            },
        };
        let window =
            crate::render::picker::list_window(&rows, self.list.width, self.list.height, pixels);
        let offset = match pixels {
            Some(metrics) => pointer_pixel_row(stoat, self.pool, row, metrics),
            None => u32::from(row),
        };
        window.result_at(offset)
    }

    /// The result in list row `row` of a list of one row per result, in the
    /// window that `window_start` derives.
    fn one_per_result(&self, row: u16) -> Option<usize> {
        let start = crate::render::picker::window_start(self.selected, self.list.height as usize);
        let index = start + row as usize;
        (index < self.len).then_some(index)
    }
}

/// Rows the open modal's preview pane lays its source out in, or [`None`]
/// without one.
///
/// The keyboard's preview scrolling sizes its step from this, so a half-pane
/// key step and a wheel over the same pane read one geometry. A pane at
/// Preview Scale lays out the scaled rows its last render recorded. The commit
/// picker's diff and the git status modal's stack record no layout, and each
/// lays out the scaled grid of its rect whenever the terminal draws scaled
/// pools.
pub fn modal_preview_rows(stoat: &Stoat) -> Option<usize> {
    let rect = boxed_modal_surfaces(stoat).and_then(|surfaces| surfaces.preview)?;
    let scaled_rows = match active_modal(stoat) {
        Some(ActiveModal::CommitPicker) => {
            crate::render::picker::preview_grid(rect, stoat.scaled_cell(), [0; 4])
                .map(|(rows, _)| rows)
        },
        Some(ActiveModal::GitStatus) => stoat
            .scaled_cell()
            .map(|cell| crate::render::git_status::stack::stack_rows(rect, Some(cell)).whole),
        _ => modal_preview_pane(stoat)
            .and_then(|preview| preview.scaled)
            .map(|scaled| scaled.rows),
    };
    Some(scaled_rows.unwrap_or(rect.height) as usize)
}

/// The open modal's preview pane, or [`None`] when no modal is open or its
/// preview is not an editor.
///
/// Every target list previews through a scratch editor, so a wheel, a keyboard
/// half-page, and a pooled page all want the same one. The commit picker, the
/// git status modal, and help keep their own row offset instead and are absent
/// here.
/// Each caller handles those where it handles this.
pub(crate) fn modal_preview_pane(stoat: &Stoat) -> Option<&Preview> {
    match active_modal(stoat)? {
        ActiveModal::FileFinder => stoat
            .file_finder
            .as_ref()
            .map(|f| &f.active_core_ref().preview),
        ActiveModal::CodeSearch => stoat.code_search.as_ref().map(|f| &f.preview),
        ActiveModal::SymbolFinder => stoat.symbol_finder.as_ref().map(|f| &f.preview),
        ActiveModal::Palette => {
            let palette = stoat.command_palette.as_ref()?;
            match palette.pick.as_ref() {
                Some(pick) => Some(&pick.preview),
                None => palette
                    .arg_picker
                    .as_ref()
                    .map(|picker| &picker.active_core_ref().preview),
            }
        },
        ActiveModal::Location => stoat.location_picker.as_ref().map(|p| &p.preview),
        ActiveModal::Diagnostics => stoat.diagnostics_picker.as_ref().map(|p| &p.picker.preview),
        ActiveModal::Jumplist => stoat.jumplist_picker.as_ref().map(|p| &p.picker.preview),
        ActiveModal::WalkthroughPicker => {
            stoat.walkthrough_picker.as_ref().map(|p| &p.picker.preview)
        },
        ActiveModal::PaneFinder => stoat.pane_finder.as_ref().map(|f| &f.picker.preview),
        _ => None,
    }
}

/// The editor backing the open modal's preview pane, as [`modal_preview_pane`]
/// names it.
pub fn modal_preview_editor(stoat: &Stoat) -> Option<EditorId> {
    modal_preview_pane(stoat).map(|preview| preview.editor)
}

/// The open boxed modal's surfaces, or [`None`] when none is open.
///
/// A boxed modal is one drawn as a bordered box over the editor. The
/// bottom-line prompts are deliberately absent. The editor stays fully visible
/// under those, so a click there still belongs to the editor.
///
/// `quit_confirm` reports no list. It owns the pointer all the same, since
/// the gate reads "some modal is open" from this returning `Some`.
pub fn boxed_modal_surfaces(stoat: &Stoat) -> Option<ModalSurfaces> {
    let size = stoat.size();
    let zoom = |kind| modal_zoom_steps(&stoat.modal_zoom, kind);
    let split = |kind| modal_split_share(&stoat.modal_split, kind);

    match active_modal(stoat)? {
        ActiveModal::FileFinder => {
            let finder = stoat.file_finder.as_ref()?;
            let layout = open_finder_layout(stoat, zoom(ModalKind::FileFinder))?;
            let core = finder.active_core_ref();
            // A query that matches no file shows no preview in the preview's
            // cells, so there is nothing to pool or scroll there.
            Some(ModalSurfaces {
                list: layout.list,
                preview: layout.preview.filter(|_| !finder.shows_no_match()),
                len: core.picklist.filtered.len(),
                selected: core.picklist.selected,
                rows: ListRows::Finder,
                pool: Some(crate::smooth_scroll::non_pane_pool::FINDER),
            })
        },
        ActiveModal::CodeSearch => {
            let finder = stoat.code_search.as_ref()?;
            // Search hits are unbounded, so code search asks for the whole area
            // through the finder's layout, exactly as its renderer does.
            let layout = crate::render::file_finder::file_finder_layout(
                size,
                (u16::MAX, u16::MAX),
                zoom(ModalKind::CodeSearch),
                split(ModalKind::CodeSearch),
            )?;
            Some(ModalSurfaces {
                list: layout.list,
                preview: layout.preview,
                len: finder.matches.len(),
                selected: finder.selected,
                rows: ListRows::OnePerResult,
                pool: None,
            })
        },
        ActiveModal::SymbolFinder => {
            let finder = stoat.symbol_finder.as_ref()?;
            let (_, _, list, preview) = crate::render::symbol_finder::symbol_finder_layout(
                size,
                finder.filtered.len() as u16,
                zoom(ModalKind::SymbolFinder),
                split(ModalKind::SymbolFinder),
            )?;
            Some(ModalSurfaces {
                list,
                preview,
                len: finder.filtered.len(),
                selected: finder.selected,
                rows: ListRows::OnePerResult,
                pool: None,
            })
        },
        ActiveModal::CommitPicker => {
            let picker = stoat.commit_picker.as_ref()?;
            let layout = crate::render::commit_picker::commit_picker_layout(
                size,
                picker.graph_lanes,
                zoom(ModalKind::CommitPicker),
                split(ModalKind::CommitPicker),
            )?;
            Some(ModalSurfaces {
                list: layout.list,
                preview: layout.preview,
                len: picker.filtered.len(),
                selected: picker.selected,
                rows: ListRows::OnePerResult,
                pool: None,
            })
        },
        ActiveModal::Palette => {
            let palette = stoat.command_palette.as_ref()?;
            // History's rows take the height of the wrap before each age, so
            // its press and its wheel read the row map of the paint instead.
            if stoat.active_workspace().palette_history.is_walking() {
                return Some(ModalSurfaces {
                    list: Rect::default(),
                    preview: None,
                    len: 0,
                    selected: 0,
                    rows: ListRows::OnePerResult,
                    pool: None,
                });
            }
            let rows = palette.list_rows_hint();
            let zoom = zoom(ModalKind::Palette);
            if let Some(pick) = palette.pick.as_ref() {
                let layout = crate::render::command_palette::palette_filter_layout(
                    size,
                    rows,
                    zoom,
                    palette.header_rows,
                    palette.doc_rows(),
                )?;
                let (list, preview) =
                    crate::render::command_palette::pick_body(&layout, pick.spec.preview.is_some());
                return Some(ModalSurfaces {
                    list,
                    preview,
                    len: pick.list.filtered.len(),
                    selected: pick.list.selected,
                    rows: ListRows::ArgRows,
                    pool: Some(crate::smooth_scroll::non_pane_pool::PALETTE),
                });
            }
            if let Some((_, _, list)) = palette.cli_list.as_ref() {
                let layout = crate::render::command_palette::palette_filter_layout(
                    size,
                    rows,
                    zoom,
                    palette.header_rows,
                    palette.doc_rows(),
                )?;
                return Some(ModalSurfaces {
                    list: layout.list,
                    preview: None,
                    len: list.filtered.len(),
                    selected: list.selected,
                    rows: ListRows::ArgRows,
                    pool: Some(crate::smooth_scroll::non_pane_pool::PALETTE),
                });
            }
            if palette.command.is_none() {
                let layout = crate::render::command_palette::palette_filter_layout(
                    size,
                    rows,
                    zoom,
                    palette.header_rows,
                    palette.doc_rows(),
                )?;
                return Some(ModalSurfaces {
                    list: layout.list,
                    preview: None,
                    len: palette.filtered.len(),
                    selected: palette.selected,
                    rows: ListRows::Commands,
                    pool: Some(crate::smooth_scroll::non_pane_pool::PALETTE),
                });
            }
            let picker = palette
                .arg_picker
                .as_ref()
                .filter(|_| palette.arg_source().is_some())?;
            let layout = open_palette_arg_layout(stoat, zoom)?;
            let core = picker.active_core_ref();
            Some(ModalSurfaces {
                list: layout.list,
                preview: layout.preview,
                len: core.picklist.filtered.len(),
                selected: core.picklist.selected,
                rows: ListRows::PaletteArg,
                pool: Some(crate::smooth_scroll::non_pane_pool::PALETTE),
            })
        },
        ActiveModal::Help => {
            let help = stoat.help.as_ref()?;
            let layout = crate::render::help::help_layout(
                size,
                crate::render::help::help_content_rows(help),
                zoom(ModalKind::Help),
            )?;
            Some(ModalSurfaces {
                list: layout.list,
                preview: Some(layout.detail),
                len: help.filtered().len(),
                selected: help.selected(),
                rows: ListRows::OnePerResult,
                pool: None,
            })
        },
        ActiveModal::Jumplist => {
            let picker = stoat.jumplist_picker.as_ref()?;
            let layout = crate::render::picker::target_picker_layout(
                size,
                zoom(ModalKind::JumplistPicker),
                split(ModalKind::JumplistPicker),
            )?;
            Some(ModalSurfaces {
                list: layout.list,
                preview: layout.preview,
                len: picker.filtered().len(),
                selected: picker.selected(),
                rows: ListRows::OnePerResult,
                pool: None,
            })
        },
        ActiveModal::WalkthroughPicker => {
            let picker = stoat.walkthrough_picker.as_ref()?;
            let layout = crate::render::picker::target_picker_layout(
                size,
                zoom(ModalKind::WalkthroughPicker),
                split(ModalKind::WalkthroughPicker),
            )?;
            Some(ModalSurfaces {
                list: layout.list,
                preview: layout.preview,
                len: picker.filtered().len(),
                selected: picker.selected(),
                rows: ListRows::OnePerResult,
                pool: None,
            })
        },
        ActiveModal::QueryFinder => {
            let finder = stoat.query_finder.as_ref()?;
            let ws = stoat.active_workspace();
            let len = finder.picker.filtered().len();
            let pane = ws.panes.pane(ws.panes.focus()).area;
            let (list, rows, pool) = match finder.row_layout {
                Some(QueryRows { metrics, .. }) => {
                    let (layout, shown) =
                        crate::render::query_finder::finder_box(pane, len, metrics)?;
                    let (list, _) =
                        crate::render::query_finder::pixel_list(&layout, shown, metrics);
                    let pool = crate::smooth_scroll::non_pane_pool::QUERY_FINDER;
                    (list, ListRows::QueryRows, Some(pool))
                },
                None => {
                    let rect = crate::render::query_finder::finder_rect(pane, len)?;
                    let list = crate::render::query_finder::list_rect(rect);
                    (list, ListRows::OnePerResult, None)
                },
            };
            Some(ModalSurfaces {
                list,
                preview: None,
                len,
                selected: finder.picker.selected(),
                rows,
                pool,
            })
        },
        ActiveModal::PaneFinder => {
            let finder = stoat.pane_finder.as_ref()?;
            let layout = crate::render::picker::target_picker_layout(
                size,
                zoom(ModalKind::PaneFinder),
                split(ModalKind::PaneFinder),
            )?;
            Some(ModalSurfaces {
                list: layout.list,
                preview: layout.preview,
                len: finder.filtered().len(),
                selected: finder.selected(),
                rows: ListRows::OnePerResult,
                pool: None,
            })
        },
        ActiveModal::Diagnostics => {
            let picker = stoat.diagnostics_picker.as_ref()?;
            let layout = crate::render::picker::target_picker_layout(
                size,
                zoom(ModalKind::DiagnosticsPicker),
                split(ModalKind::DiagnosticsPicker),
            )?;
            Some(ModalSurfaces {
                list: layout.list,
                preview: layout.preview,
                len: picker.filtered().len(),
                selected: picker.selected(),
                rows: ListRows::OnePerResult,
                pool: None,
            })
        },
        ActiveModal::Location => {
            let picker = stoat.location_picker.as_ref()?;
            let layout = crate::render::picker::target_picker_layout(
                size,
                zoom(ModalKind::LocationPicker),
                split(ModalKind::LocationPicker),
            )?;
            Some(ModalSurfaces {
                list: layout.list,
                preview: layout.preview,
                len: picker.filtered().len(),
                selected: picker.selected(),
                rows: ListRows::OnePerResult,
                pool: None,
            })
        },
        ActiveModal::WorkspacePicker => {
            let picker = stoat.workspace_picker.as_ref()?;
            let (_, inner) = crate::render::workspace_picker::workspace_picker_layout(
                size,
                crate::render::workspace_picker::session_rows(picker, size),
            )?;
            Some(ModalSurfaces {
                list: crate::render::workspace_picker::workspace_picker_list(inner),
                preview: None,
                len: picker.filtered().len(),
                selected: picker.selected(),
                rows: ListRows::Sessions,
                pool: None,
            })
        },
        ActiveModal::JobList => {
            let list = stoat.job_list.as_ref()?;
            let layout = crate::render::job_list::job_list_layout(
                size,
                list.entries().len(),
                list.row_metrics,
            )?;
            Some(ModalSurfaces {
                list: layout.rows,
                preview: None,
                len: list.filtered().len(),
                selected: list.selected(),
                rows: ListRows::JobRows,
                pool: layout
                    .pixels
                    .map(|_| crate::smooth_scroll::non_pane_pool::JOB_LIST),
            })
        },
        // The panel's rows interleave its section heads, so no list of one
        // row per line maps a press to its file, and `press_git_status_row`
        // maps it instead. The surfaces stand while the window is too small
        // for the box, so a press never reaches the panes under the modal.
        ActiveModal::GitStatus => {
            let layout = stoat.git_status.as_ref().and_then(|panel| {
                let minimap =
                    stoat.minimap_enabled() && stoat.surface.ledger.git_status_strip.is_some();
                let scaled = stoat.scaled_cell().is_some();
                crate::render::git_status::git_status_layout(
                    size,
                    panel.model.as_ref(),
                    minimap,
                    scaled,
                )
            });
            Some(ModalSurfaces {
                list: layout.map_or(Rect::default(), |layout| layout.list),
                preview: layout.and_then(|layout| layout.preview),
                len: 0,
                selected: 0,
                rows: ListRows::OnePerResult,
                pool: None,
            })
        },
        // The patch is the one surface the preview scrolls. The box has no list,
        // so a press or a wheel off the patch does nothing.
        ActiveModal::CommitPreview => Some(ModalSurfaces {
            list: Rect::new(0, 0, 0, 0),
            preview: Some(
                crate::render::commit_preview::commit_preview_layout(size, stoat.tab_bar_rows())?
                    .body,
            ),
            len: 0,
            selected: 0,
            rows: ListRows::OnePerResult,
            pool: None,
        }),
        // The Glance holds no list. It owns the pointer, so a press never
        // reaches the panes it covers, and `press_over_glance` reads a press on
        // a Tray Chip.
        ActiveModal::JobGlance => Some(ModalSurfaces {
            list: Rect::new(0, 0, 0, 0),
            preview: None,
            len: 0,
            selected: 0,
            rows: ListRows::OnePerResult,
            pool: None,
        }),
        // Nothing to point at. It owns the pointer all the same, so a press
        // never reaches the panes it covers, and keys alone answer it.
        ActiveModal::QuitConfirm
        | ActiveModal::CheckoutConfirm
        | ActiveModal::TableDrop
        | ActiveModal::RunBlock => Some(ModalSurfaces {
            list: Rect::new(0, 0, 0, 0),
            preview: None,
            len: 0,
            selected: 0,
            rows: ListRows::OnePerResult,
            pool: None,
        }),
        // The bottom-line prompts leave the editor visible, so the pointer
        // stays the editor's.
        ActiveModal::Rename
        | ActiveModal::TableName
        | ActiveModal::Search
        | ActiveModal::SplitSelection
        | ActiveModal::FilterSelections
        | ActiveModal::ShellInput => None,
    }
}

/// The physical px row of a pixel list laid out by `metrics` that a press in
/// list row `row` names.
///
/// That is the pixel row that the list's pool `pool` reports with the press,
/// or the middle pixel row of the cell row where no report names it.
pub fn pointer_pixel_row(stoat: &Stoat, pool: Option<u32>, row: u16, metrics: RowMetrics) -> u32 {
    let reported = stoat
        .pool_pointer
        .filter(|&(named, ..)| Some(named) == pool)
        .map(|(_, _, pixel_row)| u32::from(pixel_row));
    reported.unwrap_or_else(|| {
        let height = u32::from(metrics.cell[1]);
        u32::from(row) * height + height / 2
    })
}

/// The open File Finder's or Buffer Finder's layout at `zoom`, from the same
/// inputs its renderer reads, or `None` when no finder is open or the terminal
/// is too small to host it.
pub fn open_finder_layout(
    stoat: &Stoat,
    zoom: i8,
) -> Option<crate::render::file_finder::FinderLayout> {
    let finder = stoat.file_finder.as_ref()?;
    crate::render::file_finder::finder_layout(
        stoat.size(),
        finder,
        stoat.home.as_deref(),
        zoom,
        stoat.modal_split.get(&ModalKind::FileFinder).copied(),
        stoat.preview_scale(),
    )
}

/// The open palette's argument picker layout at `zoom`, from the same inputs
/// its renderer reads, or `None` when no argument picker is open or the
/// terminal is too small to host it.
pub fn open_palette_arg_layout(
    stoat: &Stoat,
    zoom: i8,
) -> Option<crate::render::command_palette::PaletteArgLayout> {
    let palette = stoat
        .command_palette
        .as_ref()
        .filter(|palette| palette.arg_source().is_some())?;
    crate::render::command_palette::palette_arg_layout(
        stoat.size(),
        palette,
        stoat.home.as_deref(),
        zoom,
        stoat.preview_scale(),
    )
}

/// The bordered box `kind`'s modal would occupy at `zoom`, sized from the
/// same inputs its renderer reads.
///
/// Each kind resolves its own content measurement, so the box is the one the
/// user is looking at rather than a nominal size for the family.
///
/// `None` when that modal is not open, or when the terminal is too small to
/// host it.
///
/// See also:
/// - `modal_zoom_range`, which walks this across the zoom ledger to find the levels that actually
///   move the box.
pub fn open_modal_box(stoat: &Stoat, kind: ModalKind, zoom: i8) -> Option<Rect> {
    let size = stoat.size();
    let split = modal_split_share(&stoat.modal_split, kind);

    let modal = match kind {
        ModalKind::Help => {
            let help = stoat.help.as_ref()?;
            crate::render::help::help_layout(
                size,
                crate::render::help::help_content_rows(help),
                zoom,
            )?
            .modal
        },
        ModalKind::FileFinder => open_finder_layout(stoat, zoom)?.modal,
        ModalKind::SymbolFinder => {
            let finder = stoat.symbol_finder.as_ref()?;
            crate::render::symbol_finder::symbol_finder_layout(
                size,
                finder.content_rows,
                zoom,
                split,
            )?
            .0
        },
        // Search hits are unbounded, so code search declares the whole area
        // exactly as its renderer does.
        ModalKind::CodeSearch => {
            stoat.code_search.as_ref()?;
            crate::render::file_finder::file_finder_layout(size, (u16::MAX, u16::MAX), zoom, split)?
                .modal
        },
        // The argument picker fits its plate to its labels, as the finder
        // does, and the command list and the free-typed argument keep the
        // list modal's box.
        ModalKind::Palette => {
            let palette = stoat.command_palette.as_ref()?;
            match palette.arg_picker.is_some() && palette.arg_source().is_some() {
                true => open_palette_arg_layout(stoat, zoom)?.modal,
                false => {
                    crate::render::command_palette::palette_filter_layout(
                        size,
                        palette.list_rows_hint(),
                        zoom,
                        palette.header_rows,
                        palette.doc_rows(),
                    )?
                    .modal
                },
            }
        },
        ModalKind::CommitPicker => {
            let picker = stoat.commit_picker.as_ref()?;
            crate::render::commit_picker::commit_picker_layout(
                size,
                picker.graph_lanes,
                zoom,
                split,
            )?
            .modal
        },
        ModalKind::LocationPicker => {
            stoat.location_picker.as_ref()?;
            crate::render::picker::target_picker_layout(size, zoom, split)?.modal
        },
        ModalKind::DiagnosticsPicker => {
            stoat.diagnostics_picker.as_ref()?;
            crate::render::picker::target_picker_layout(size, zoom, split)?.modal
        },
        ModalKind::JumplistPicker => {
            stoat.jumplist_picker.as_ref()?;
            crate::render::picker::target_picker_layout(size, zoom, split)?.modal
        },
        ModalKind::WalkthroughPicker => {
            stoat.walkthrough_picker.as_ref()?;
            crate::render::picker::target_picker_layout(size, zoom, split)?.modal
        },
        ModalKind::PaneFinder => {
            stoat.pane_finder.as_ref()?;
            crate::render::picker::target_picker_layout(size, zoom, split)?.modal
        },
    };

    Some(modal)
}
