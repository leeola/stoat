//! The git status modal, its rows painted as the VcsStatus board draws them.
//!
//! A clean tree shows the session finder's box on the Modal Plate, a third of
//! the way down the window. A tree with a changed file shows the largest box,
//! with the selected row's patch beside the list, since a modal that shows a
//! diff takes the room a diff needs. A caption over the patch shows its file and
//! the two sides it compares. Its header names the branch, how far it has
//! moved, and how many files changed, and a key line ends it. Between them a
//! banner names a merge or a rebase in progress, and each section lists its
//! files under its Section Header, a band that holds its label, its file
//! count, what it compares, and its keys.
//!
//! Under a live scene the bars, the bands, the rules, the tag chip, and the
//! small text are scene components placed in sixteenths of a cell, as the
//! board places them in pixels. Without a scene each one falls back to cells.
//! A bar becomes a `▎`, a band becomes its row's background, the chip becomes
//! plain text, and the small text draws at full size.

use crate::render::{
    self, chrome, commit_picker, commit_tray,
    commits::PreviewDials,
    editor, file_finder,
    paint::{dim_rgb, style_rgb},
    picker::{self, Footer, PathStyles, PlateHeader, FOOTER_ROWS},
    text::write_str,
    workspace_picker, TypeScale,
};
use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
    style::{Color, Modifier, Style},
    widgets::StatefulWidget,
};
use std::path::Path;
use stoat_state::{
    file_tag,
    git_status::{
        BodyLine, Divergence, FileRow, GitStatusModel, GitStatusPanel, LineCount, Note, OpBanner,
        RowKind, Section, SectionKind,
    },
    picker::DEFAULT_LIST_SHARE,
    theme::{scope, Theme, TypeRole},
};
use stoat_widgets::{
    bar::Bar,
    panel::Panel,
    text_run::{self, TextRun},
    ApcScene,
};
use stoatty_protocol::command::{BorderStyle, Edge, PanelShadow};

pub mod stack;

/// Rows the header takes inside the border above the list, the title row and
/// the row under it, as [`picker::plate_header`] claims them.
const HEADER_ROWS: u16 = 2;

/// The modal's name, which leads the header.
const LABEL: &str = "git status";

/// The list's columns in the largest box.
///
/// The Sections board draws the list 380 px wide, which is 42 cells of 9 px.
/// The list keeps them when the patch takes the rest of the box.
const LIST_COLUMNS: u16 = 42;

/// The key line's hints, each a bound key and the word for what it does.
const GIT_STATUS_HINTS: [(&str, &str); 7] = [
    ("j k", "file"),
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
    /// The row over the patch that shows its file and the two sides it
    /// compares, or `None` in the compact box.
    pub(crate) caption: Option<Rect>,
    /// The selected row's patch, right of the list in the largest box under
    /// the caption, or `None` in the compact box.
    pub preview: Option<Rect>,
    /// The key line's rows, the inner rect's last row and the border row under
    /// it.
    pub(crate) footer: Rect,
}

impl GitStatusLayout {
    /// This layout with its caption grown to `rows` rows from the top of the
    /// patch under it.
    ///
    /// The caption and the patch each keep at least one row.
    fn with_caption_rows(self, rows: u16) -> Self {
        let (Some(caption), Some(preview)) = (self.caption, self.preview) else {
            return self;
        };
        let rows = rows.clamp(1, caption.height + preview.height - 1);
        let grow = rows.saturating_sub(caption.height);
        Self {
            caption: Some(Rect {
                height: rows,
                ..caption
            }),
            preview: Some(Rect {
                y: preview.y + grow,
                height: preview.height - grow,
                ..preview
            }),
            ..self
        }
    }
}

/// Lay the modal out within `area`, the window, or [`None`] when `area` is too
/// small to host its box.
///
/// A model that lists a file takes the largest box, the window less its margin,
/// as code search and the commit picker take it. The list keeps the 42 columns
/// its rows were drawn for, and the patch takes the columns right of it past a
/// one column gap, under a caption row. A window too narrow to give the patch
/// [`picker::MIN_PANE_COLUMNS`] keeps the compact box.
///
/// The compact box is the session finder's: 80 columns, or the window less four
/// under 84, with its top a third of the way down the rows it leaves. The list
/// holds every row up to half `area`'s height less the box's other rows, past
/// which the body scrolls. Until the first read lands, the list is one blank
/// row. The compact box holds no patch.
pub fn git_status_layout(area: Rect, model: Option<&GitStatusModel>) -> Option<GitStatusLayout> {
    if model.is_some_and(|model| !model.sections.is_empty())
        && let Some(layout) = large_layout(area)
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
        caption: None,
        preview: None,
        footer,
    })
}

/// Lay `panel` out within `area`, the window, as [`git_status_layout`] lays its
/// model out, with the caption over the patch as tall as the selected row's
/// path wraps.
///
/// The caption takes its rows from the top of the patch, which keeps at least
/// one.
pub fn git_status_panel_layout(area: Rect, panel: &GitStatusPanel) -> Option<GitStatusLayout> {
    let layout = git_status_layout(area, panel.model.as_ref())?;
    let (Some(caption), Some(model), Some((_, file)), Some((base, new))) = (
        layout.caption,
        panel.model.as_ref(),
        panel.selected_row(),
        panel.preview_sides(),
    ) else {
        return Some(layout);
    };
    let rel = file.path.strip_prefix(&model.root).unwrap_or(&file.path);
    let sides = caption_sides(base.label(), new.label());
    let (mut label, mut starts) = (String::new(), Vec::new());
    caption_path(rel, &sides, caption.width, &mut label, &mut starts);
    Some(layout.with_caption_rows(u16::try_from(starts.len()).unwrap_or(u16::MAX)))
}

/// Paint the modal over `area`, the window.
///
/// The panel's top moves first, so the selected row shows in the list at the
/// height the window leaves it. Until the first read lands, the header names
/// the modal alone and the list holds one blank row. The largest box paints the
/// selected row's patch with `dials` under its caption, and clamps the patch's
/// scroll to its rows.
pub(crate) fn render_git_status(
    panel: &mut GitStatusPanel,
    theme: &Theme,
    area: Rect,
    dials: PreviewDials,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let Some(layout) = git_status_panel_layout(area, panel) else {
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
    let pane = layout.preview.map(|preview| match layout.caption {
        Some(caption) => caption.union(preview),
        None => preview,
    });
    if let Some(plate) = plate {
        chrome::list_islands(list, pane, plate, theme, buf, scene);
    }
    if let (Some(preview), Some(pane)) = (layout.preview, pane) {
        if plate.is_none() {
            // The patch paints only the cells it has rows for, so the pane takes
            // the editor surface first, as the pages that pool it blank to.
            if scene.live() {
                render::clear_surface(pane, buf, theme);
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
        let (patch, scroll) = panel.preview_parts();
        commit_picker::render_patch_preview(patch, scroll, preview, theme, dials, buf, scene);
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
    if let (Some(caption), Some((_, file)), Some((base, new))) =
        (layout.caption, panel.selected_row(), panel.preview_sides())
    {
        let rel = file.path.strip_prefix(&model.root).unwrap_or(&file.path);
        painter.preview_caption(caption, rel, &caption_sides(base.label(), new.label()));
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

/// The index among [`GitStatusPanel::rows`] of the file row that the cell at
/// `column` and `row` shows, or `None` off every file row.
///
/// The answer reads the layout and the panel's [`GitStatusPanel::top`] that
/// the last paint drew with, so a press names the row drawn under it. Every
/// line of a file's row answers its file: each line its path wraps to, and a
/// split file's line under them. A section head, the header, the banner, and
/// the key line name no row.
pub fn git_status_row_at(
    panel: &GitStatusPanel,
    area: Rect,
    column: u16,
    row: u16,
) -> Option<usize> {
    let model = panel.model.as_ref()?;
    let list = git_status_layout(area, Some(model))?.list;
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

/// The largest box over `area`, with the list in [`LIST_COLUMNS`] and the
/// patch right of it under its caption, or `None` when `area` cannot give the
/// patch [`picker::MIN_PANE_COLUMNS`] and a row under the caption.
///
/// A window under 73 columns cannot hold both.
fn large_layout(area: Rect) -> Option<GitStatusLayout> {
    let frame = file_finder::file_finder_layout(area, (u16::MAX, u16::MAX), 0, DEFAULT_LIST_SHARE)?;
    let footer = frame.footer?;
    let inner = frame.inner;
    let top = inner.y + HEADER_ROWS;
    let height = footer.y.saturating_sub(top);
    if height < 2 {
        return None;
    }
    let pane = inner
        .width
        .checked_sub(LIST_COLUMNS + 1)
        .filter(|&pane| pane >= picker::MIN_PANE_COLUMNS)?;
    let pane_x = inner.x + LIST_COLUMNS + 1;

    Some(GitStatusLayout {
        modal: frame.modal,
        inner,
        list: Rect::new(inner.x, top, LIST_COLUMNS, height),
        caption: Some(Rect::new(pane_x, top, pane, 1)),
        preview: Some(Rect::new(pane_x, top + 1, pane, height - 1)),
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

/// The two sides a patch compares as the caption names them, `base → new`.
fn caption_sides(base: &str, new: &str) -> String {
    format!("{base} \u{2192} {new}")
}

/// Write `rel` into `label`, and into `starts` the char each of its lines
/// starts at in a caption `width` cells wide beside `sides`.
///
/// The first line leaves room for the sides counted in cells. In the pixel look
/// that is at most three cells more than their Caption-scale text needs, and it
/// lets the layout break the path without a theme.
fn caption_path(rel: &Path, sides: &str, width: u16, label: &mut String, starts: &mut Vec<usize>) {
    let room = usize::from(width.saturating_sub(1 + char_count(sides) + 2));
    label.clear();
    label.push_str(&rel.to_string_lossy());
    picker::label_lines(label, true, room, starts);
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

    /// The patch's file down the rows of `rect`, the two sides it compares,
    /// `sides`, at the right of the first row, and a rule under the last row.
    ///
    /// The path breaks after a `/` as [`caption_path`] breaks it, and each
    /// later line stands under the Wrap Mark. Only the lines that fit in `rect`
    /// draw.
    fn preview_caption(&mut self, rect: Rect, rel: &Path, sides: &str) {
        let first = Rect { height: 1, ..rect };
        self.caption_right(first, sides, self.theme.get(scope::UI_TEXT_MUTED));

        let (mut label, mut starts) = (String::new(), Vec::new());
        caption_path(rel, sides, rect.width, &mut label, &mut starts);
        let text = self.theme.get(scope::UI_TEXT);
        let styles = PathStyles {
            head: text,
            tail: text,
            mark: self.wrap_mark(),
        };
        let at = (rect.x + 1, rect.y);
        picker::write_path_lines(self.buf, at, rect.bottom(), &label, 0, &starts, styles);
        self.rule(Rect {
            y: rect.bottom().saturating_sub(1),
            height: 1,
            ..rect
        });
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
