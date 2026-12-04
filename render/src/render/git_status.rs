//! The git status modal, its rows painted as the VcsStatus board draws them.
//!
//! A clean tree shows the session finder's box on the Modal Plate, a third of
//! the way down the window. A tree with a changed file shows the largest box,
//! with every listed file's diff in one stack beside the list, since a modal
//! that shows a diff takes the room a diff needs. The stack opens on the
//! selected row's File Header, and a scroll of the stack moves the selection
//! to the file at its top. A strip row over it counts the files and says what
//! each section compares. With the minimap on, the stack's minimap strip
//! stands on an Island of its own right of the stack.
//!
//! The header reads the branch, how far it has moved, and how many files
//! changed, and a key line ends the box. Between them a banner tells of a
//! merge or a rebase in progress, and each section lists its files under its
//! Section Header, a band that holds its label, its file count, what it
//! compares, and its keys.
//!
//! Under a live scene the bars, the bands, the rules, the tag chip, and the
//! small text are scene components placed in sixteenths of a cell, as the
//! board places them in pixels. Without a scene each one falls back to cells.
//! A bar becomes a `▎`, a band becomes its row's background, the chip becomes
//! plain text, and the small text draws at full size.

use self::{stack::StackPaint, strip::Part};
use crate::render::{
    self,
    chrome::{self, ISLAND_BOTTOM, ISLAND_GAP, ISLAND_SIDE, ISLAND_TOP},
    commit_tray,
    commits::PreviewDials,
    editor, file_finder,
    paint::{dim_rgb, style_rgb},
    pane::{MINIMAP_LINES_PER_CELL, MINIMAP_MAX_COLUMNS, MINIMAP_THUMB_RADIUS},
    picker::{self, Footer, PathStyles, PlateHeader, FOOTER_ROWS},
    text::{write_str, write_str_clipped},
    workspace_picker, MinimapChrome, TypeScale,
};
use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
    style::{Color, Modifier, Style},
    widgets::StatefulWidget,
};
use std::{path::Path, sync::Arc};
use stoat_state::{
    file_tag,
    git_status::{
        self, BodyLine, Divergence, FileRow, GitStatusModel, GitStatusPanel, LineCount, Note,
        OpBanner, RowKind, Section, SectionKind, StatusView,
    },
    minimap::git_status::GIT_STATUS_STRIP_ID,
    picker::DEFAULT_LIST_SHARE,
    theme::{scope, Theme, TypeRole},
};
use stoat_widgets::{
    bar::Bar,
    minimap::Minimap,
    panel::Panel,
    text_run::{self, TextRun},
    ApcScene,
};
use stoatty_protocol::command::{BorderStyle, Edge, PanelShadow};

pub mod stack;
mod strip;

/// Rows the header takes inside the border above the list, the title row and
/// the row under it, as [`picker::plate_header`] claims them.
const HEADER_ROWS: u16 = 2;

/// The modal's name, which leads the header.
const LABEL: &str = "git status";

/// The list's columns beside a stack at the grid's cell, and the fewest that a
/// list beside a stack at Preview Scale narrows to.
///
/// The boards give the list 540 px because their diff draws at Preview Scale.
/// A stack at the grid's cell takes the room of a full-size diff, so the list
/// beside it keeps 42 cells of 9 px, 380 px.
const LIST_COLUMNS_GRID: u16 = 42;

/// The list's columns beside a stack at Preview Scale.
///
/// The Sections board draws the list 540 px wide beside its smaller diff,
/// which is 60 cells of 9 px, so paths rarely need Path Wrap.
const LIST_COLUMNS_SCALED: u16 = 60;

/// The key line's hints, each a bound key and the word for what it does.
const GIT_STATUS_HINTS: [(&str, &str); 8] = [
    ("j k", "file"),
    ("Tab", "changes / files"),
    ("s", "stage"),
    ("u", "unstage"),
    ("Enter", "open"),
    ("C", "commit"),
    ("C-d C-u", "scroll"),
    ("Esc", "close"),
];

/// Rows the operation banner takes, which hold the tag and the head, then the
/// detail, then the keys.
const BANNER_ROWS: u16 = 3;

/// The board's 8 px padding and gaps, in sixteenths.
const PAD: u16 = 8;

/// The 8 px between a row's minus column and its right edge, in sixteenths
/// of the 9 px cell.
const COUNT_PAD: u16 = 14;

/// The 8 px between a row's plus and minus columns, in sixteenths of the 9 px
/// cell.
const COUNT_GAP: u16 = 14;

/// The chars each count column holds, the board's `width: 4ch`.
const COUNT_CHARS: u16 = 4;

/// The cells a row's two count columns and the gap before each keep clear of
/// its path.
const COUNT_CELLS: u16 = 2 + 2 * COUNT_CHARS;

/// A section head's 8 px padding and gaps, in sixteenths of the 9 px cell.
const HEAD_PAD: u16 = 14;

/// A section head's 3 px edge, in sixteenths of the 9 px cell.
const HEAD_EDGE: u16 = 5;

/// The 4 px gap above a section head's band, in sixteenths of the 18 px row.
const HEAD_TOP: u16 = 4;

/// How far below the row's middle a section head's text sits, half the gap,
/// so the text centers in the band, in sixteenths.
const HEAD_TEXT_DOWN: i16 = 2;

/// The cell a section head's label starts in without a scene, after its edge
/// glyph and a space.
const HEAD_TEXT_CELL: u16 = 2;

/// The 12 px gap between two of the banner's keys, in sixteenths.
const KEY_GAP: u16 = 12;

/// The tag chip's `padding: 0 6px`, in sixteenths.
const CHIP_PAD: u16 = 6;

/// The banner bar's width, the board's `inset 2px 0 0`, in sixteenths.
const BANNER_BAR: u16 = 2;

/// A file row's bar, the board's `margin-left: 4px; width: 3px`, in
/// sixteenths of the 9 px cell, so the bar covers pixels 4 to 6 of its cell.
const ROW_BAR_X: i16 = 7;
const ROW_BAR_WIDTH: u16 = 5;

/// Where a row's File Kind Tag chip starts, the board's 15 px, in sixteenths.
const TAG_X: u16 = 27;

/// The chip's `padding: 0 5px` on each side of its tag, in sixteenths.
const TAG_PAD: u16 = 9;

/// The chip's top and height, its 16 px line in the 18 px row, in sixteenths.
const TAG_TOP: i16 = 1;
const TAG_HEIGHT: u16 = 14;

/// The chip's corner radius, in pixels.
const TAG_RADIUS: u8 = 4;

/// The cell a row's tag starts in without a scene, after the bar glyph and a
/// space.
const TAG_CELL: u16 = 2;

/// How far an untracked row's bar blends toward the row's ground, the board's
/// `opacity: 0.55`.
const UNTRACKED_BAR_FADE: f32 = 0.45;

/// The cell a row's text starts in, the first cell past its tag.
const TEXT_CELL: u16 = 6;

/// The glyph a cell paint draws in place of a scene bar.
const BAR_GLYPH: &str = "\u{258e}";

/// Where the modal's parts go in a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GitStatusLayout {
    /// The cells of the box, with its border rows and columns.
    pub(crate) modal: Rect,
    /// The rows inside the border.
    pub(crate) inner: Rect,
    /// The rows under the header and above the key line, which the banner, the
    /// clean mark, and the body paint in.
    pub list: Rect,
    /// The one row over the stack that the strip's caption paints in, or
    /// `None` in the compact box.
    pub strip: Option<Rect>,
    /// The stack's pane, right of the list in the largest box under the strip
    /// row, or `None` in the compact box.
    pub preview: Option<Rect>,
    /// The stack's minimap strip, right of the stack's pane past a one column
    /// gap, or `None` with no strip to show and in a pane too narrow to give
    /// the strip its columns.
    pub minimap: Option<Rect>,
    /// The key line's rows, the inner rect's last row and the border row under
    /// it.
    pub(crate) footer: Rect,
}

/// Lay the modal out within `area`, the window, or [`None`] when `area` is too
/// small to host its box.
///
/// A model that lists a file takes the largest box, the window less its margin,
/// as code search and the commit picker take it. The stack takes the columns
/// right of the list past a one column gap, under the strip row. Beside a
/// stack at the grid's cell the list keeps 42 columns. With `scaled`, beside a
/// stack at Preview Scale, it takes 60, or as many down to 42 as leave the
/// stack [`picker::MIN_PANE_COLUMNS`]. A window too narrow to give the stack
/// those columns beside a list of 42 keeps the compact box. With `minimap`,
/// the stack's pane gives its right columns to the stack's minimap strip as
/// `large_layout` says.
///
/// The compact box is the session finder's: 80 columns, or the window less four
/// under 84, with its top a third of the way down the rows it leaves. The list
/// holds every row up to half `area`'s height less the box's other rows, past
/// which the body scrolls. Until the first read lands, the list is one blank
/// row. The compact box holds no stack.
pub fn git_status_layout(
    area: Rect,
    model: Option<&GitStatusModel>,
    minimap: bool,
    scaled: bool,
) -> Option<GitStatusLayout> {
    if model.is_some_and(|model| !model.sections.is_empty())
        && let Some(layout) = large_layout(area, minimap, scaled)
    {
        return Some(layout);
    }

    let width = workspace_picker::picker_box(area, 1)?.1.width;
    let rows = list_rows(model, width).min(max_list_rows(area));
    let (modal, inner) = workspace_picker::picker_box(area, 1 + HEADER_ROWS + rows + FOOTER_ROWS)?;
    let footer = picker::footer_rect(modal);
    let top = inner.y + HEADER_ROWS;
    let list = Rect::new(inner.x, top, inner.width, footer.y.saturating_sub(top));
    Some(GitStatusLayout {
        modal,
        inner,
        list,
        strip: None,
        preview: None,
        minimap: None,
        footer,
    })
}

/// Paint the modal over `area`, the window.
///
/// The panel's top moves first, so the selected row shows in the list at the
/// height the window leaves it. Until the first read lands, the header names
/// the modal alone and the list holds one blank row.
///
/// The largest box paints the rows on show under the strip row with the
/// session's `dials`, the panel's own bold and syntax pair in place of theirs,
/// in the window [`GitStatusPanel::shown_rows`] gives, or `loading diff...`
/// until they build. On a terminal that draws scaled pools the stack's pool
/// draws the rows at Preview Scale, and the box blanks the cells under it.
/// The window's first row becomes the scroll of the view on show, so a free
/// scroll past the last page steps back from where the pane stopped.
///
/// With `minimap`, the stack's minimap strip stands right of the stack on an
/// Island of its own, where the pane has room for it.
pub(crate) fn render_git_status(
    panel: &mut GitStatusPanel,
    theme: &Theme,
    area: Rect,
    dials: PreviewDials,
    minimap: Option<Minimap<'_>>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let dials = dials.with_status(panel.dials);
    let scaled = scene.scaled_cell().is_some() && scene.live();
    let Some(layout) = git_status_layout(area, panel.model.as_ref(), minimap.is_some(), scaled)
    else {
        return;
    };
    let list = layout.list;
    let body_top = body_top(list, panel.model.as_ref());
    let root = panel
        .model
        .as_ref()
        .map(|model| model.root.clone())
        .unwrap_or_default();
    panel.scroll_into_view(
        usize::from(list.bottom().saturating_sub(body_top)),
        |file| row_lines(file, &root, list.width),
    );

    let style = theme.get(scope::UI_MODAL_PICKER);
    chrome::list_plate(buf, layout.modal, style, theme, scene);
    let plate = chrome::plate_colors(theme, scene);
    if let Some(plate) = plate {
        match (layout.preview, layout.minimap) {
            (Some(pane), Some(strip)) => {
                let islands = [
                    (list, [ISLAND_TOP, ISLAND_GAP, ISLAND_BOTTOM, ISLAND_SIDE]),
                    (pane, [ISLAND_TOP, ISLAND_GAP, ISLAND_BOTTOM, ISLAND_GAP]),
                    (strip, [ISLAND_TOP, ISLAND_SIDE, ISLAND_BOTTOM, ISLAND_GAP]),
                ];
                for (cells, edges) in islands {
                    chrome::modal_island(cells, edges, plate, theme, buf, scene);
                }
            },
            (preview, _) => chrome::list_islands(list, preview, plate, theme, buf, scene),
        }
    }
    if let Some(preview) = layout.preview {
        if plate.is_none() {
            // The stack paints only the rows it holds, so the pane takes the
            // editor surface first, as the pages that pool it blank to.
            if scene.live() {
                render::clear_surface(preview, buf, theme);
            }
            chrome::vline(
                buf,
                list.x + list.width,
                list.y,
                list.height,
                theme.get(scope::UI_BORDER_INACTIVE),
                scene,
            );
        }
        paint_stack(panel, preview, theme, dials, buf, scene);
    }
    if let (Some(strip), Some(minimap)) = (layout.minimap, minimap) {
        minimap.render(strip, buf, scene);
    }

    let panel = &*panel;
    let model = panel.model.as_ref();
    let title = model.map_or_else(Vec::new, |model| header_title(model, theme));
    let meta = model.map_or_else(Vec::new, |model| header_total(model, theme));
    let header = PlateHeader {
        label: LABEL,
        title: &title,
        meta: &meta,
        chip: None,
    };
    picker::plate_header(buf, layout.inner, &header, theme, scene);
    let footer = Footer {
        hints: &GIT_STATUS_HINTS,
        ..Footer::default()
    };
    picker::modal_footer(buf, layout.footer, &footer, plate, theme, scene);
    let Some(model) = model else {
        return;
    };

    let live = scene.live() && style_rgb(style.fg).is_some();
    let mut painter = Painter {
        theme,
        buf,
        scene,
        live,
        caption: theme.type_scale(TypeRole::Caption),
        small: theme.type_scale(TypeRole::Small),
    };
    if let Some(row) = layout.strip {
        let mut parts = strip::tab_parts(panel.view, theme);
        parts.extend(strip::dial_parts(panel.dials, theme));
        parts.extend(caption_parts(panel, model, theme));
        strip::paint(&mut painter, row, &parts);
    }
    let row = |y: u16| Rect::new(list.x, y, list.width, 1);

    let mut y = list.y;
    if let Some(op) = &model.op {
        if y < list.bottom() {
            painter.banner(
                Rect::new(list.x, y, list.width, BANNER_ROWS.min(list.bottom() - y)),
                op,
            );
        }
        y += BANNER_ROWS;
    }
    if model.sections.is_empty() {
        if y < list.bottom() {
            painter.clean(row(y));
        }
        return;
    }

    let (mut label, mut starts) = (String::new(), Vec::new());
    for line in panel.body_lines() {
        if y >= list.bottom() {
            return;
        }
        match line {
            BodyLine::Head(section) => {
                painter.section_head(row(y), section);
                y += 1;
            },
            BodyLine::Row(section, index, file) => {
                let split = row_path(file, &model.root, list.width, &mut label, &mut starts);
                let lines = starts.len() + usize::from(also_text(file).is_some());
                let lines = u16::try_from(lines).unwrap_or(u16::MAX);
                let rect = Rect::new(list.x, y, list.width, lines.min(list.bottom() - y));
                let selected = index == panel.selected;
                painter.file_row(rect, section, file, selected, (&label, split, &starts));
                y = y.saturating_add(lines);
            },
        }
    }
}

/// Paint `panel`'s rows on show into `pane` with `dials`, in the window the
/// pane shows, and hold the window's first row as the scroll of the view on
/// show.
///
/// In the changes view a window off the stack's top gives the pane's first row
/// to the row that counts the files above it. The selected row's File Header
/// carries the focus edge, since the panel's keys act on it. A free scroll
/// leaves that header above the window until the scroll stops on a header. A
/// stack that a newer read left stale paints no edge, since its files follow
/// the last read's rows. The files view paints the selected file alone over
/// the whole pane, with no edge.
///
/// A live scene with a scaled cell lays the stack out at Preview Scale, and
/// the window's rows are the scaled rows of the body. The body then blanks to
/// the editor surface, since the stack's resident pool draws its rows, and
/// the row over the stack still paints here at the grid's cell.
///
/// Until the view's stack lands, the pane reads `loading diff...`.
fn paint_stack(
    panel: &mut GitStatusPanel,
    pane: Rect,
    theme: &Theme,
    dials: PreviewDials,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let cell = scene.scaled_cell().filter(|_| scene.live());
    let shown = panel
        .shown_rows(stack::stack_rows(pane, cell))
        .map(|rows| (Arc::clone(rows.stack), rows.window, rows.focus));
    let Some((stack, window, focus)) = shown else {
        let muted = theme.get(scope::UI_TEXT_MUTED);
        write_str_clipped(buf, pane.x, pane.y, "loading diff...", muted, pane.right());
        return;
    };

    panel.hold_scroll(window.scroll);
    let (above, body) = stack::stack_body(pane, &window);
    if let Some(row) = above {
        stack::render_stack_above(&stack, window.above, theme, row, buf, scene);
    }
    if cell.is_some() {
        render::clear_surface(body, buf, theme);
        return;
    }
    let paint = StackPaint {
        stack: &stack,
        theme,
        dials,
        focus,
    };
    stack::render_stack(&paint, body, window.scroll, buf, scene);
}

/// The colors the modal's minimap strip takes off the frame's minimap chrome,
/// its thumb, its thumb's outline, and its first Change Mark class.
///
/// The frame reads them before its overlays take the whole app, and the chrome
/// borrows the app until its last use.
pub(crate) fn strip_look(chrome: MinimapChrome<'_>) -> ([u8; 4], [u8; 4], u8) {
    (chrome.thumb, chrome.thumb_border, chrome.mark_class)
}

/// The minimap strip the modal declares over the stack's content store
/// `content_id` in `palette`, with the colors [`strip_look`] reads.
///
/// The modal stands over its own scrim, so the strip takes the undimmed
/// palette. It draws no Item Rule, since a stack holds no items.
pub(crate) fn status_minimap(
    (thumb, thumb_border, mark_class): ([u8; 4], [u8; 4], u8),
    palette: &[[u8; 3]],
    content_id: u32,
) -> Minimap<'_> {
    Minimap {
        strip_id: GIT_STATUS_STRIP_ID,
        content_id,
        lines_per_cell: MINIMAP_LINES_PER_CELL,
        max_columns: MINIMAP_MAX_COLUMNS,
        bg: [0, 0, 0, 0],
        thumb,
        thumb_border: Some(thumb_border),
        rule_class: 0,
        thumb_radius: MINIMAP_THUMB_RADIUS,
        mark_class,
        palette,
    }
}

/// The index among [`GitStatusPanel::rows`] of the file row that the cell at
/// `column` and `row` shows, or `None` off every file row.
///
/// The answer reads the layout and the panel's [`GitStatusPanel::top`] that
/// the last paint drew with, so a press names the row drawn under it. With
/// `scaled` the paint laid the stack out at Preview Scale, which widens the
/// list. Every line of a file's row answers its file: each line its path wraps
/// to, and a split file's line under them. A section head, the header, the
/// banner, and the key line name no row.
pub fn git_status_row_at(
    panel: &GitStatusPanel,
    area: Rect,
    column: u16,
    row: u16,
    scaled: bool,
) -> Option<usize> {
    let model = panel.model.as_ref()?;
    let list = git_status_layout(area, Some(model), false, scaled)?.list;
    if !list.contains(Position::new(column, row)) {
        return None;
    }
    let mut y = body_top(list, Some(model));
    for line in panel.body_lines() {
        if row < y {
            return None;
        }
        let lines = match line {
            BodyLine::Head(_) => 1,
            BodyLine::Row(_, _, file) => row_lines(file, &model.root, list.width),
        };
        y = y.saturating_add(u16::try_from(lines).unwrap_or(u16::MAX));
        if row < y {
            return match line {
                BodyLine::Row(_, index, _) => Some(index),
                BodyLine::Head(_) => None,
            };
        }
    }
    None
}

/// The largest box over `area`, with the list on the left and the stack right
/// of it under the strip row, or `None` when `area` cannot give the stack
/// [`picker::MIN_PANE_COLUMNS`] beside [`LIST_COLUMNS_GRID`] list columns and a
/// row under the strip row.
///
/// A window under 73 columns cannot hold both. The list takes
/// [`LIST_COLUMNS_GRID`] columns, and with `scaled` up to
/// [`LIST_COLUMNS_SCALED`]. A scaled list narrows toward 42 columns in a window
/// under 91 columns, so the stack keeps its least columns.
///
/// With `minimap`, the stack's pane gives its right
/// [`editor::MINIMAP_STRIP_COLS`] columns and a gap column before them to the
/// stack's minimap strip, down its whole height, when the stack keeps
/// [`picker::MIN_PANE_COLUMNS`]. The strip row over them keeps the pane's
/// width.
fn large_layout(area: Rect, minimap: bool, scaled: bool) -> Option<GitStatusLayout> {
    let frame = file_finder::file_finder_layout(area, (u16::MAX, u16::MAX), 0, DEFAULT_LIST_SHARE)?;
    let footer = frame.footer?;
    let inner = frame.inner;
    let top = inner.y + HEADER_ROWS;
    let height = footer.y.saturating_sub(top);
    if height < 2 {
        return None;
    }
    let room = inner
        .width
        .checked_sub(1 + picker::MIN_PANE_COLUMNS)
        .filter(|&room| room >= LIST_COLUMNS_GRID)?;
    let list = match scaled {
        true => room.min(LIST_COLUMNS_SCALED),
        false => LIST_COLUMNS_GRID,
    };
    let pane = inner.width - (list + 1);
    let pane_x = inner.x + list + 1;
    let stack = pane
        .checked_sub(editor::MINIMAP_STRIP_COLS + 1)
        .filter(|&stack| minimap && stack >= picker::MIN_PANE_COLUMNS);
    let strip_x = |stack: u16| pane_x + stack + 1;

    Some(GitStatusLayout {
        modal: frame.modal,
        inner,
        list: Rect::new(inner.x, top, list, height),
        strip: Some(Rect::new(pane_x, top, pane, 1)),
        preview: Some(Rect::new(
            pane_x,
            top + 1,
            stack.unwrap_or(pane),
            height - 1,
        )),
        minimap: stack.map(|stack| {
            Rect::new(
                strip_x(stack),
                top + 1,
                editor::MINIMAP_STRIP_COLS,
                height - 1,
            )
        }),
        footer,
    })
}

/// The most list rows the box over `area` shows, half `area`'s height less the
/// box's other rows, past which the body scrolls.
fn max_list_rows(area: Rect) -> u16 {
    (area.height / 2)
        .saturating_sub(1 + HEADER_ROWS + FOOTER_ROWS)
        .max(1)
}

/// The first row of the body inside `list`, under any banner.
fn body_top(list: Rect, model: Option<&GitStatusModel>) -> u16 {
    let banner = if model.is_some_and(|model| model.op.is_some()) {
        BANNER_ROWS
    } else {
        0
    };
    list.y + banner
}

/// Rows the list's content takes in a list `width` cells wide, before the box
/// clips it.
///
/// A file takes the rows its path wraps to, and a split file one more. Before
/// the first read lands the list is one blank row, so the box opens at once
/// rather than when the read lands.
fn list_rows(model: Option<&GitStatusModel>, width: u16) -> u16 {
    let Some(model) = model else {
        return 1;
    };
    let banner = if model.op.is_some() { BANNER_ROWS } else { 0 };
    let body = model
        .sections
        .iter()
        .map(|section| {
            let rows = section.rows.iter();
            1 + rows
                .map(|file| row_lines(file, &model.root, width))
                .sum::<usize>()
        })
        .sum::<usize>()
        .max(1);
    u16::try_from(body)
        .unwrap_or(u16::MAX)
        .saturating_add(banner)
}

/// Write `file`'s path, relative to `root`, into `label`, and into `starts`
/// the char each line starts at in a list `width` cells wide, answering the
/// chars of its directory through its last `/`.
///
/// The first line holds the room the row's tail leaves, and a later line
/// [`picker::WRAP_INDENT`] chars fewer, as [`picker::label_lines`] breaks a
/// path.
fn row_path(
    file: &FileRow,
    root: &Path,
    width: u16,
    label: &mut String,
    starts: &mut Vec<usize>,
) -> usize {
    let tail = tail_cells(&row_tail(file));
    let room = usize::from(width.saturating_sub(TEXT_CELL + tail));
    let rel = file.path.strip_prefix(root).unwrap_or(&file.path);
    label.clear();
    label.push_str(&rel.to_string_lossy());
    picker::label_lines(label, true, room, starts);
    label
        .rfind('/')
        .map_or(0, |at| label[..=at].chars().count())
}

/// The rows `file`'s row takes in a list `width` cells wide.
///
/// A row takes the lines its path wraps to, and a split file's row one more
/// under them for its other section.
fn row_lines(file: &FileRow, root: &Path, width: u16) -> usize {
    let (mut label, mut starts) = (String::new(), Vec::new());
    row_path(file, root, width, &mut label, &mut starts);
    starts.len() + usize::from(also_text(file).is_some())
}

/// The text of the line under a split file's path, which tells which other
/// section lists the file, or `None` for a file that one section alone lists.
fn also_text(file: &FileRow) -> Option<&'static str> {
    match file.also_in {
        Some(SectionKind::Staged) => Some("also staged"),
        Some(SectionKind::Unstaged) => Some("also unstaged"),
        _ => None,
    }
}

/// The char of `label` that its name's extension starts at, and the scope of
/// the extension's type color, or `None` for a name whose extension takes no
/// color of its own.
fn suffix_from(label: &str) -> Option<(usize, &'static str)> {
    let tagged = file_tag::tagged_name(Path::new(label))?;
    let from = label.chars().count() - tagged.suffix.chars().count();
    Some((from, tagged.tag.scope))
}

/// Restyle the chars of `label` from char `from` on, its name's extension, in
/// `style`'s foreground and without bold, on the lines that
/// [`picker::write_path_lines`] wrote from row `y`.
///
/// Each char sits where [`picker::write_path_line`] puts it: line 0 from `x`,
/// and a later line from [`picker::WRAP_INDENT`] cells in.
fn restyle_suffix(
    buf: &mut Buffer,
    (x, y): (u16, u16),
    bottom: u16,
    label: &str,
    starts: &[usize],
    (from, style): (usize, Style),
) {
    let chars = label.chars().count();
    for (line, &start) in starts.iter().enumerate() {
        let row = y.saturating_add(u16::try_from(line).unwrap_or(u16::MAX));
        if row >= bottom {
            return;
        }
        let end = starts.get(line + 1).copied().unwrap_or(chars);
        let text_x = match line {
            0 => x,
            _ => x + picker::WRAP_INDENT,
        };
        for at in from.max(start)..end {
            let col = text_x.saturating_add(u16::try_from(at - start).unwrap_or(u16::MAX));
            if let Some(cell) = buf.cell_mut(Position::new(col, row)) {
                cell.fg = style.fg.unwrap_or(cell.fg);
                cell.modifier.remove(Modifier::BOLD);
            }
        }
    }
}

/// The painting context of one frame of the panel.
struct Painter<'a> {
    theme: &'a Theme,
    buf: &'a mut Buffer,
    scene: &'a mut ApcScene,
    /// Whether the scene components draw, rather than their cell fallbacks.
    live: bool,
    caption: u16,
    small: u16,
}

impl Painter<'_> {
    /// The operation's tag chip, head, and message, then its detail, then its
    /// keys, on the banner's tint behind its bar, over a rule.
    fn banner(&mut self, rect: Rect, op: &OpBanner) {
        let tint = self.theme.get(op.kind.scope());
        let text = self.theme.get(scope::UI_TEXT);
        let dim = self.theme.get(scope::UI_TEXT_DIM);
        let muted = self.theme.get(scope::UI_TEXT_MUTED);
        let line = |dy: u16| Rect::new(rect.x, rect.y + dy, rect.width, 1);

        if let Some(bg) = tint.bg {
            for y in rect.top()..rect.bottom() {
                for x in rect.left()..rect.right() {
                    self.buf[(x, y)].set_bg(bg);
                }
            }
        }
        self.bar(rect, 0, BANNER_BAR, tint);

        let tag = op.kind.tag();
        let chip = Rect::new(
            rect.x + 1,
            rect.y,
            (12 + 13 * char_count(tag)).div_ceil(16),
            1,
        );
        self.chip(chip, tag, tint);
        let after_chip = (chip.right() - rect.x) * 16 + PAD;
        let after_head = self.caption(line(0), after_chip, &op.head, text) + PAD;
        self.caption(line(0), after_head, &op.message, dim);

        if rect.height > 1 {
            self.caption(line(1), 16, &op.detail, muted);
        }
        if rect.height > 2 {
            let mut col = 16;
            for (key, label, key_scope) in &op.keys {
                col = self.caption(line(2), col, key, self.theme.get(key_scope));
                col = self.caption(line(2), col, &format!(" {label}"), muted) + KEY_GAP;
            }
            self.rule(line(2));
        }
    }

    /// The section's Section Header: its band under a gap, its edge in the
    /// section's color, its caps label, its file count, what it compares, its
    /// keys, and its totals at the right.
    ///
    /// The count and the compare text drop out from the first one that would
    /// run into the keys. Without a scene the band is the row's background and
    /// the edge a bar glyph, with no gap.
    fn section_head(&mut self, row: Rect, section: &Section) {
        let kind = section.kind;
        let color = self.theme.get(kind.scope(self.theme));
        let band = self.theme.get(kind.band()).bg;
        let label = color.add_modifier(Modifier::BOLD);
        let count = files_label(section.rows.len());
        let parts = [
            (count.as_str(), self.theme.get(scope::UI_TEXT_DIM)),
            (kind.compares(), self.theme.get(scope::UI_TEXT_DISABLED)),
        ];
        let key = self.theme.get(scope::UI_KEY_LABEL);
        let word = self.theme.get(scope::UI_TEXT_MUTED);

        if !self.live {
            if let Some(bg) = band {
                for x in row.left()..row.right() {
                    self.buf[(x, row.y)].set_bg(bg);
                }
            }
            write_str(self.buf, row.x, row.y, BAR_GLYPH, color);

            let mut right = self.head_totals(row, section);
            let mut keys_start = right;
            for &(name, does) in kind.keys().iter().rev() {
                let start = right.saturating_sub(char_count(name) + 1 + char_count(does));
                write_str(self.buf, start, row.y, name, key);
                write_str(self.buf, start + char_count(name) + 1, row.y, does, word);
                keys_start = start;
                right = start.saturating_sub(2);
            }

            let mut end = row.x + HEAD_TEXT_CELL;
            write_str(self.buf, end, row.y, kind.label(), label);
            end += char_count(kind.label());
            for (text, style) in parts.into_iter().filter(|(text, _)| !text.is_empty()) {
                let start = end + 1;
                if start + char_count(text) + 1 > keys_start {
                    break;
                }
                write_str(self.buf, start, row.y, text, style);
                end = start + char_count(text);
            }
            return;
        }

        let head_bar = |width, color| Bar {
            x: 0,
            y: HEAD_TOP as i16,
            width,
            height: 16 - HEAD_TOP,
            color,
            radius: 0,
            corners: 0,
        };
        if let Some(fill) = style_rgb(band) {
            head_bar(row.width * 16, fill).render(row, self.buf, self.scene);
        }
        head_bar(HEAD_EDGE, rgb(color)).render(row, self.buf, self.scene);

        let scale = self.caption;
        let advance = |text: &str| text_run::advance_sixteenths(text.chars().count(), scale);
        let mut right = self.head_totals(row, section);
        let mut keys_start = right;
        for &(name, does) in kind.keys().iter().rev() {
            let does = format!(" {does}");
            let start = right.saturating_sub(advance(name) + advance(&does));
            let after_name = self.caption_run(row, start, HEAD_TEXT_DOWN, name, key);
            self.caption_run(row, after_name, HEAD_TEXT_DOWN, &does, word);
            keys_start = start;
            right = start.saturating_sub(HEAD_PAD);
        }

        let mut end = self.caption_run(row, HEAD_PAD, HEAD_TEXT_DOWN, kind.label(), label);
        for (text, style) in parts.into_iter().filter(|(text, _)| !text.is_empty()) {
            let start = end + HEAD_PAD;
            if start + advance(text) + HEAD_PAD > keys_start {
                break;
            }
            end = self.caption_run(row, start, HEAD_TEXT_DOWN, text, style);
        }
    }

    /// Draw the section's totals bold in its rows' count columns, and answer
    /// where the head's keys end, in sixteenths into `row` on a live paint and
    /// as a cell otherwise.
    ///
    /// The staged and unstaged sections set their added and deleted lines in
    /// the plus and minus columns, and their keys end a gap before the plus
    /// column. The untracked section sets its line count ending at the minus
    /// column, and its keys end a gap before that. The conflicted section
    /// draws no totals, and its keys end at the head's edge.
    fn head_totals(&mut self, row: Rect, section: &Section) -> u16 {
        let lines = section.totals().lines;
        let [plus, minus] = self.count_columns(row);
        let scale = self.caption;
        let advance = |chars| text_run::advance_sixteenths(chars, scale);
        let bold = |name| self.theme.get(name).add_modifier(Modifier::BOLD);
        match section.kind {
            SectionKind::Conflicted => match self.live {
                true => (row.width * 16).saturating_sub(HEAD_PAD),
                false => row.right(),
            },
            SectionKind::Staged | SectionKind::Unstaged => {
                let counts = [
                    (count('+', lines.added), bold(scope::DIFF_ADDED), plus),
                    (
                        count('\u{2212}', lines.deleted),
                        bold(scope::DIFF_DELETED),
                        minus,
                    ),
                ];
                for (text, style, column) in counts {
                    if !text.is_empty() {
                        self.text_ending(row, column, &text, style, HEAD_TEXT_DOWN);
                    }
                }
                match self.live {
                    true => plus
                        .0
                        .saturating_sub(advance(usize::from(COUNT_CHARS)) + COUNT_GAP),
                    false => row.right().saturating_sub(COUNT_CELLS),
                }
            },
            SectionKind::Untracked => {
                let text = lines_label(lines.added);
                let style = bold(scope::UI_TEXT_MUTED);
                self.text_ending(row, minus, &text, style, HEAD_TEXT_DOWN);
                match self.live {
                    true => minus
                        .0
                        .saturating_sub(advance(text.chars().count()) + COUNT_GAP),
                    false => (row.x + minus.1).saturating_sub(char_count(&text) + 2),
                }
            },
        }
    }

    /// Write `text` at the Caption scale, `col` sixteenths into `row` and
    /// `down` sixteenths below its middle, and return where it ends.
    ///
    /// A section head passes [`HEAD_TEXT_DOWN`], so its text centers in the
    /// band under the head's gap.
    fn caption_run(&mut self, row: Rect, col: u16, down: i16, text: &str, style: Style) -> u16 {
        TextRun {
            col: i16::try_from(col).unwrap_or(i16::MAX),
            row: down,
            scale: self.caption,
            color: rgb(style),
            bg: None,
            text,
            bold: style.add_modifier.contains(Modifier::BOLD),
            italic: false,
            follow: 0,
            anchor: None,
        }
        .render(row, self.buf, self.scene);
        col + text_run::advance_sixteenths(text.chars().count(), self.caption)
    }

    /// A file's bar in its section's color down every row of `rect`, its File
    /// Kind Tag chip and its note on the first row, and its path as a muted
    /// directory, a bold stem, and an extension in its file type's color on the
    /// lines that `path` breaks it into.
    ///
    /// An untracked row's bar blends toward the row's ground, fainter than a
    /// tracked row's. `path` holds the path, the chars of its directory, and the
    /// char each of its lines starts at. A later line stands under the Wrap Mark,
    /// and a row selected takes the selection's fill on every line.
    ///
    /// Under a split file's path, a line in the disabled text color tells which
    /// other section lists the file.
    fn file_row(
        &mut self,
        rect: Rect,
        section: &Section,
        file: &FileRow,
        selected: bool,
        (label, split, starts): (&str, usize, &[usize]),
    ) {
        if selected && let Some(bg) = self.theme.get(scope::UI_LIST_SELECTED).bg {
            for y in rect.top()..rect.bottom() {
                for x in rect.left()..rect.right() {
                    self.buf[(x, y)].set_bg(bg);
                }
            }
        }
        let section_style = self.theme.get(section.kind.scope(self.theme));
        let ground = style_rgb(Some(self.buf[(rect.x, rect.y)].bg));
        let bar = match (section.kind, style_rgb(section_style.fg), ground) {
            (SectionKind::Untracked, Some(fg), Some(ground)) => {
                let [r, g, b] = dim_rgb(fg, ground, UNTRACKED_BAR_FADE);
                Style {
                    fg: Some(Color::Rgb(r, g, b)),
                    ..section_style
                }
            },
            (SectionKind::Untracked, _, _) => section_style.add_modifier(Modifier::DIM),
            _ => section_style,
        };
        self.bar(rect, ROW_BAR_X, ROW_BAR_WIDTH, bar);

        let first = Rect { height: 1, ..rect };
        let (tag, tag_style) = row_tag(file.kind, self.theme);
        let ink = Style {
            fg: tag_style.fg,
            ..Style::default()
        };
        if self.live {
            let fill = style_rgb(tag_style.bg);
            if let Some(color) = fill {
                Bar {
                    x: TAG_X as i16,
                    y: TAG_TOP,
                    width: 2 * TAG_PAD
                        + text_run::advance_sixteenths(tag.chars().count(), self.small),
                    height: TAG_HEIGHT,
                    color,
                    radius: TAG_RADIUS,
                    corners: 0,
                }
                .render(first, self.buf, self.scene);
            }
            self.run(first, TAG_X + TAG_PAD, self.small, tag, ink, fill);
        } else {
            write_str(self.buf, first.x + TAG_CELL, first.y, tag, ink);
        }

        let styles = PathStyles {
            head: self.theme.get(scope::UI_TEXT_MUTED),
            tail: self.theme.get(scope::UI_TEXT).add_modifier(Modifier::BOLD),
            mark: self.wrap_mark(),
        };
        let at = (rect.x + TEXT_CELL, rect.y);
        picker::write_path_lines(self.buf, at, rect.bottom(), label, split, starts, styles);
        if let Some((from, tag_scope)) = suffix_from(label) {
            let style = self.theme.get(tag_scope);
            restyle_suffix(self.buf, at, rect.bottom(), label, starts, (from, style));
        }

        let also_y = rect
            .y
            .saturating_add(u16::try_from(starts.len()).unwrap_or(u16::MAX));
        if let Some(text) = also_text(file)
            && also_y < rect.bottom()
        {
            let style = self.theme.get(scope::UI_TEXT_DISABLED);
            if self.live {
                let line = Rect {
                    y: also_y,
                    height: 1,
                    ..rect
                };
                self.run(line, TEXT_CELL * 16, self.small, text, style, None);
            } else {
                write_str(self.buf, rect.x + TEXT_CELL, also_y, text, style);
            }
        }

        match row_tail(file) {
            RowTail::Note(text, note_scope) => {
                self.caption_right(first, &text, self.theme.get(note_scope));
            },
            RowTail::Lines(text) => {
                let [_, minus] = self.count_columns(first);
                let muted = self.theme.get(scope::UI_TEXT_MUTED);
                self.text_ending(first, minus, &text, muted, 0);
            },
            RowTail::Counts(plus, minus) => {
                let counts = [(plus, scope::DIFF_ADDED), (minus, scope::DIFF_DELETED)];
                for ((text, count_scope), column) in
                    counts.into_iter().zip(self.count_columns(first))
                {
                    if !text.is_empty() {
                        let style = self.theme.get(count_scope);
                        self.text_ending(first, column, &text, style, 0);
                    }
                }
            },
        }
    }

    /// The style of the Wrap Mark that opens each later line of a path.
    fn wrap_mark(&self) -> Style {
        Style {
            fg: editor::wrap_mark_style(self.theme).fg,
            ..Style::default()
        }
    }

    /// The clean tree's mark.
    fn clean(&mut self, row: Rect) {
        let style = self.theme.get(scope::UI_STATUSBAR_CLEAN);
        self.caption(row, PAD, "\u{2713} working tree clean", style);
    }

    /// Write `text` at the Caption scale, starting `col` sixteenths into
    /// `row`, and return where it ends.
    ///
    /// Without a scene it is full-size cell text from the first cell at or
    /// past `col`.
    fn caption(&mut self, row: Rect, col: u16, text: &str, style: Style) -> u16 {
        if self.live {
            self.run(row, col, self.caption, text, style, None);
            return col + text_run::advance_sixteenths(text.chars().count(), self.caption);
        }
        let cell = col.div_ceil(16);
        write_str(self.buf, row.x + cell, row.y, text, style);
        (cell + char_count(text)) * 16
    }

    /// Write `text` at the Caption scale so it ends [`PAD`] short of `row`'s
    /// right edge, or as cell text ending in the row's last cell.
    fn caption_right(&mut self, row: Rect, text: &str, style: Style) {
        if self.live {
            let width = text_run::advance_sixteenths(text.chars().count(), self.caption);
            let col = (row.width * 16).saturating_sub(PAD + width);
            self.run(row, col, self.caption, text, style, None);
            return;
        }
        let x = row.right().saturating_sub(char_count(text)).max(row.x);
        write_str(self.buf, x, row.y, text, style);
    }

    /// Where a row's plus and its minus count column end, each as sixteenths
    /// from the row's left and as a cell.
    ///
    /// The minus column ends [`COUNT_PAD`] short of the row's right edge, and
    /// the plus column [`COUNT_GAP`] before the minus column's
    /// [`COUNT_CHARS`]. In cells the minus column ends at the row's last cell
    /// and the plus column a gap cell before it.
    fn count_columns(&self, row: Rect) -> [(u16, u16); 2] {
        let column = text_run::advance_sixteenths(usize::from(COUNT_CHARS), self.caption);
        let minus = (row.width * 16).saturating_sub(COUNT_PAD);
        let plus = minus.saturating_sub(column + COUNT_GAP);
        [
            (plus, row.width.saturating_sub(COUNT_CHARS + 1)),
            (minus, row.width),
        ]
    }

    /// Write `text` at the Caption scale so it ends `end` sixteenths into
    /// `row` and sits `down` sixteenths below its middle, or as cell text
    /// ending before cell `cell_end` of the row.
    fn text_ending(
        &mut self,
        row: Rect,
        (end, cell_end): (u16, u16),
        text: &str,
        style: Style,
        down: i16,
    ) {
        if self.live {
            let width = text_run::advance_sixteenths(text.chars().count(), self.caption);
            self.caption_run(row, end.saturating_sub(width), down, text, style);
            return;
        }
        let x = row.x + cell_end.saturating_sub(char_count(text));
        write_str(self.buf, x, row.y, text, style);
    }

    /// The tag chip over `chip`, its tag in the chrome color on `tint`'s
    /// foreground.
    fn chip(&mut self, chip: Rect, tag: &str, tint: Style) {
        if !self.live {
            write_str(
                self.buf,
                chip.x,
                chip.y,
                tag,
                tint.add_modifier(Modifier::BOLD),
            );
            return;
        }
        let fill = rgb(tint);
        Panel {
            style: BorderStyle::None_,
            border: fill,
            corner_radius: 4,
            fill: Some(fill),
            shadow: PanelShadow::None_,
            edges: Edge::symmetric(0, 0),
            corners: 0,
            fillets: 0,
            fillet_radius: 2,
            hatch: None,
            above_pools: false,
            backdrop: false,
            anchor: None,
        }
        .draw_components(chip, self.scene);
        let chrome = Style {
            fg: self.theme.get(scope::UI_SURFACE_CHROME).bg,
            ..Style::default()
        }
        .add_modifier(Modifier::BOLD);
        self.run(chip, CHIP_PAD, self.caption, tag, chrome, Some(fill));
    }

    /// A bar `width` sixteenths wide at `x`, down the whole of `rect`, in
    /// `style`'s foreground, or a bar glyph in the cell holding `x` of each
    /// row.
    fn bar(&mut self, rect: Rect, x: i16, width: u16, style: Style) {
        if self.live {
            Bar {
                x,
                y: 0,
                width,
                height: rect.height * 16,
                color: rgb(style),
                radius: 0,
                corners: 0,
            }
            .render(rect, self.buf, self.scene);
            return;
        }
        let col = rect.x + x.unsigned_abs() / 16;
        for y in rect.top()..rect.bottom() {
            write_str(self.buf, col, y, BAR_GLYPH, style);
        }
    }

    /// A rule 1/16 high along the bottom of `row` in the raised surface's
    /// color. A cell paint has no line that thin, so it draws none.
    fn rule(&mut self, row: Rect) {
        if !self.live {
            return;
        }
        Bar {
            x: 0,
            y: 15,
            width: row.width * 16,
            height: 1,
            color: rgb(Style {
                fg: self.theme.get(scope::UI_SURFACE_RAISED).bg,
                ..Style::default()
            }),
            radius: 0,
            corners: 0,
        }
        .render(row, self.buf, self.scene);
    }

    /// A text run at `scale`, `col` sixteenths into `row`, bold where `style`
    /// adds the bold modifier.
    fn run(
        &mut self,
        row: Rect,
        col: u16,
        scale: u16,
        text: &str,
        style: Style,
        bg: Option<[u8; 3]>,
    ) {
        TextRun {
            col: i16::try_from(col).unwrap_or(i16::MAX),
            row: 0,
            scale,
            color: rgb(style),
            bg,
            text,
            bold: style.add_modifier.contains(Modifier::BOLD),
            italic: false,
            follow: 0,
            anchor: None,
        }
        .render(row, self.buf, self.scene);
    }
}

/// The header's title, which tells the branch and how far it has moved.
///
/// The branch glyph stands dim before the branch, or before `HEAD` when no
/// branch is checked out, and the measure follows muted when there is one.
fn header_title(model: &GitStatusModel, theme: &Theme) -> Vec<(String, Style)> {
    let mut title = vec![
        ("\u{2387}".to_owned(), theme.get(scope::UI_TEXT_DISABLED)),
        (
            model.branch.clone().unwrap_or_else(|| "HEAD".to_owned()),
            theme.get(scope::UI_TEXT).add_modifier(Modifier::BOLD),
        ),
    ];
    let measure = header_measure(model);
    if !measure.is_empty() {
        title.push((measure, theme.get(scope::UI_TEXT_MUTED)));
    }
    title
}

/// How far the branch has moved and what it is measured against, such as
/// `↑7 ↓2 vs origin/main`, or empty with nothing to measure against.
///
/// A branch ahead or behind adds the branch it is measured against after its
/// arrows, less the `vs ` the model stores for a branch with no upstream. Any
/// other measure reads as [`divergence_text`] says it, since a level branch's
/// text already holds the branch it equals.
fn header_measure(model: &GitStatusModel) -> String {
    let text = divergence_text(&model.divergence);
    if !matches!(model.divergence, Divergence::AheadBehind(..)) {
        return text;
    }
    let against = model
        .upstream
        .strip_prefix("vs ")
        .unwrap_or(&model.upstream);
    match against.is_empty() {
        true => text,
        false => format!("{text} vs {against}"),
    }
}

/// The header's total of the working tree, in the git status colors.
///
/// It counts the distinct files the sections list, then the lines the staged
/// and the unstaged sections add and delete, leaving out a count of none.
/// When an untracked section is listed, its lines follow a divider in the
/// modal's border color. A clean tree takes no total, since the list's clean
/// mark says it.
fn header_total(model: &GitStatusModel, theme: &Theme) -> Vec<(String, Style)> {
    if model.sections.is_empty() {
        return Vec::new();
    }
    let totals = model.totals();
    let muted = theme.get(scope::UI_TEXT_MUTED);
    let bold = |name| theme.get(name).add_modifier(Modifier::BOLD);

    let mut total = vec![
        ("total ".to_owned(), muted),
        (files_label(totals.files), bold(scope::UI_TEXT)),
    ];
    let LineCount { added, deleted } = totals.tracked;
    if added > 0 {
        total.push((format!(" +{added}"), bold(scope::DIFF_ADDED)));
    }
    if deleted > 0 {
        total.push((format!(" \u{2212}{deleted}"), bold(scope::DIFF_DELETED)));
    }
    if model
        .sections
        .iter()
        .any(|section| section.kind == SectionKind::Untracked)
    {
        let divider = Style {
            fg: theme.get(scope::UI_MODAL_PICKER).fg,
            ..Style::default()
        };
        total.extend([
            (" \u{2502} ".to_owned(), divider),
            (totals.untracked_lines.to_string(), bold(scope::UI_TEXT)),
            (" untracked lines".to_owned(), muted),
        ]);
    }
    total
}

/// A count of `files`, as the header and each section head say it.
fn files_label(files: usize) -> String {
    match files {
        1 => "1 file".to_owned(),
        files => format!("{files} files"),
    }
}

/// The strip's caption parts at its right end, for the view on show.
///
/// The changes view's caption is one part. The files view's path is a part
/// of its own, so a path the strip has no room for leaves whole and the rest
/// of the caption stays.
fn caption_parts(panel: &GitStatusPanel, model: &GitStatusModel, theme: &Theme) -> Vec<Part> {
    let dim = theme.get(scope::UI_TEXT_DIM);
    let part = |text: String, drop| Part {
        right: true,
        ..Part::plain(vec![(text, dim)], drop)
    };
    match panel.view {
        StatusView::Changes => vec![part(stack_caption(model), strip::DROP_CAPTION)],
        StatusView::Files => file_caption(panel)
            .map(|(path, rest)| {
                vec![
                    part(format!("{path} \u{b7} "), strip::DROP_PATH),
                    part(rest, strip::DROP_CAPTION),
                ]
            })
            .unwrap_or_default(),
    }
}

/// The files view's caption of the selected row: its path, and then the two
/// sides it compares and its place among the rows, such as `index → tree ·
/// file 2 of 3 rows`.
///
/// It reads the model alone, so it shows from the moment a row is selected,
/// before the row's stack lands. `None` with no row selected.
fn file_caption(panel: &GitStatusPanel) -> Option<(String, String)> {
    let (kind, row) = panel.selected_row()?;
    let model = panel.model.as_ref()?;
    let path = row.path.strip_prefix(&model.root).unwrap_or(&row.path);
    let (base, new) = git_status::row_sides(kind, row);
    let total: usize = model
        .sections
        .iter()
        .map(|section| section.rows.len())
        .sum();
    let noun = match total {
        1 => "row",
        _ => "rows",
    };
    let rest = format!(
        "{} \u{2192} {} \u{b7} file {} of {total} {noun}",
        base.label(),
        new.label(),
        panel.selected + 1,
    );
    Some((path.to_string_lossy().into_owned(), rest))
}

/// The caption of the strip row over the stack, such as `3 files · staged
/// vs HEAD · untracked whole`.
///
/// It counts the distinct files the sections list, as the header's total
/// does, and then says what the stack compares for each listed section, in
/// list order.
fn stack_caption(model: &GitStatusModel) -> String {
    let mut caption = files_label(model.totals().files);
    for section in &model.sections {
        let clause = match section.kind {
            SectionKind::Conflicted => "conflicted vs HEAD",
            SectionKind::Staged => "staged vs HEAD",
            SectionKind::Unstaged => "unstaged vs index",
            SectionKind::Untracked => "untracked whole",
        };
        caption.push_str(" \u{b7} ");
        caption.push_str(clause);
    }
    caption
}

/// The header's account of `divergence`, such as `↑7 ↓2` or `= origin/main`.
///
/// A side with no commits is left out, so a branch only ahead reads `↑1`.
fn divergence_text(divergence: &Divergence) -> String {
    match divergence {
        Divergence::Equal(name) => format!("= {name}"),
        Divergence::AheadBehind(ahead, behind) => [('\u{2191}', ahead), ('\u{2193}', behind)]
            .into_iter()
            .filter(|(_, count)| **count > 0)
            .map(|(arrow, count)| format!("{arrow}{count}"))
            .collect::<Vec<_>>()
            .join(" "),
        Divergence::Detached(sha) => format!("detached at {sha}"),
        Divergence::Rebase { done, total, onto } => format!("{done} / {total} onto {onto}"),
        Divergence::Unknown => String::new(),
    }
}

/// What ends a file row at its right.
#[derive(Debug, PartialEq, Eq)]
enum RowTail {
    /// A note's text and the scope it paints in, which take the place of the
    /// counts.
    Note(String, &'static str),
    /// An untracked file's line count, which takes the place of the counts,
    /// since every line of the file counts as added.
    Lines(String),
    /// The lines the row's side adds and deletes, each empty where the side
    /// changes none, so its column stands blank.
    Counts(String, String),
}

/// What ends `file`'s row.
///
/// A note ends the row whenever the row has one. An untracked row counts its
/// file's lines, and any other row counts the lines its side adds and
/// deletes.
fn row_tail(file: &FileRow) -> RowTail {
    let note = |text: &str, note_scope| RowTail::Note(text.to_string(), note_scope);
    match file.note {
        Note::Open { open, total } => RowTail::Note(
            format!("{open} / {total} open"),
            scope::VCS_STATUS_CONFLICTED,
        ),
        Note::Resolved => note("resolved", scope::VCS_STATUS_STAGED),
        Note::TookOurs => note("took ours", scope::VCS_STATUS_STAGED),
        Note::TookTheirs => note("took theirs", scope::VCS_STATUS_STAGED),
        Note::None if file.kind == RowKind::Untracked => {
            RowTail::Lines(lines_label(file.lines.added))
        },
        Note::None => RowTail::Counts(
            count('+', file.lines.added),
            count('\u{2212}', file.lines.deleted),
        ),
    }
}

/// `lines` after `sign`, as a count column reads it, or empty at zero, so the
/// column stands blank.
fn count(sign: char, lines: u32) -> String {
    match lines {
        0 => String::new(),
        lines => format!("{sign}{lines}"),
    }
}

/// A count of `lines`, as an untracked row and the untracked head say it.
fn lines_label(lines: u32) -> String {
    match lines {
        1 => "1 line".to_string(),
        lines => format!("{lines} lines"),
    }
}

/// The cells `tail` keeps clear at the right end of a row, with the gap
/// before it.
///
/// Counts keep two columns of [`COUNT_CHARS`] each, a longer count widening
/// its own, and a line count keeps at least as much. The paths of rows that
/// end in counts therefore break at the same column.
fn tail_cells(tail: &RowTail) -> u16 {
    match tail {
        RowTail::Note(text, _) => char_count(text) + 1,
        RowTail::Lines(text) => COUNT_CELLS.max(char_count(text) + 1),
        RowTail::Counts(plus, minus) => {
            2 + COUNT_CHARS.max(char_count(plus)) + COUNT_CHARS.max(char_count(minus))
        },
    }
}

/// The text of a row's File Kind Tag and the style of its chip.
///
/// An unmerged row has no File Kind Tag, so it takes the chip shape with `unm`
/// in the conflict chip's style, or its text alone in the conflicted
/// section's color where the theme gives the chip no style.
fn row_tag(kind: RowKind, theme: &Theme) -> (&'static str, Style) {
    match kind.tag() {
        Some(tag) => {
            let (tag_scope, mark_scope) = commit_tray::kind_scopes(tag);
            (tag.text(), theme.tag_style(tag_scope, mark_scope))
        },
        None => (
            "unm",
            theme.tag_style(scope::VCS_CONFLICT_CHIP, scope::VCS_STATUS_CONFLICTED),
        ),
    }
}

/// The foreground of `style` as a scene color. A style with no RGB foreground
/// reads as white, since a scene component needs a color to draw at all.
fn rgb(style: Style) -> [u8; 3] {
    style_rgb(style.fg).unwrap_or([0xff, 0xff, 0xff])
}

fn char_count(text: &str) -> u16 {
    u16::try_from(text.chars().count()).unwrap_or(u16::MAX)
}

#[cfg(test)]
mod tests;
