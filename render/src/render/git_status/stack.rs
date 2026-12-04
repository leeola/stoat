//! The git status modal's stack, every listed file in one read-only diff, as
//! the Changes board draws it.
//!
//! Each file opens with a File Header. Its left half reads the file's section
//! chip and its counts against the divider, and its right half reads its path
//! and its File Kind Tag. A Fold Row stands over each run of unchanged lines,
//! and a note stands where the hunks of a file the stack does not diff would.
//! Each diff row splits at every width, and each side holds its lane, its line
//! number, and its text, with the divider between the two sides.
//!
//! Under a live scene the lanes, the numbers, and the header's text are scene
//! components placed in sixteenths of a cell, as the board places them in
//! pixels. Without a scene each falls back to cells.
//!
//! On a terminal that draws scaled pools the stack lays out at Preview Scale,
//! as the boards zoom the stack's Island to 0.6, and its pool's pages draw it.
//! The row over the stack keeps the grid's cell.

use super::{files_label, lines_label, row_tag};
use crate::render::{
    chrome,
    commits::{self, LineKind, PreviewDials, SideColors},
    diff_changes::{self, HeaderLeft, TAG_HEIGHT, TAG_INSET, TAG_RADIUS},
    paint, picker,
    review::{self, DiffColumns, DiffLayout},
    text::write_str_clipped,
    TypeScale,
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    widgets::StatefulWidget,
};
use std::{fmt::Write, ops::Range, slice};
use stoat_state::{
    diff_changes::ExcerptStats,
    diff_map::{BaseHighlights, ChangeKind, ProseChange},
    git_status::{
        stack::{StackRow, StackRows, StackWindow, StatusStack},
        SectionKind,
    },
    review::{ReviewRow, ReviewSide},
    review_session::ReviewChunkId,
    theme::{scope, Theme, TypeRole},
};
use stoat_widgets::{
    bar::{Bar, BarBatch},
    text_run::{self, TextRun, TextRunBatch},
    ApcScene,
};

/// Where a side's lane starts in its first cell, 4 px in.
const LANE_X: i16 = 8;

/// A lane's width, 3 px.
const LANE_WIDTH: u16 = 6;

/// The gap between a line number's end and its side's text, 10 px.
const NUMBER_PAD: u16 = 20;

/// The focus edge's width, the board's 3 px inset shadow down the selected
/// File Header's left edge.
const FOCUS_EDGE_WIDTH: u16 = 6;

/// The sixteenths between two items of the row over the stack, the board's
/// `gap: 8px`.
const ABOVE_GAP: u16 = 16;

/// What one paint of the stack reads.
pub struct StackPaint<'a> {
    pub stack: &'a StatusStack,
    pub theme: &'a Theme,
    /// The dials the rows paint with, the session's with the git status
    /// panel's bold and syntax pair in place of theirs.
    pub dials: PreviewDials,
    /// The file whose File Header carries the focus edge, the one the panel's
    /// keys act on, or `None` for no edge.
    pub focus: Option<usize>,
}

/// One item of the row over the stack.
#[derive(Clone, Copy)]
enum AboveItem<'a> {
    /// Text at the Caption scale in its style's foreground.
    Text(&'a str, Style),
    /// A section chip, its text at the Small scale over a rounded box in its
    /// style's background.
    Chip(&'a str, Style),
}

/// Paint the stack's rows from row `skip_rows` into `area`, one row per screen
/// row from its top.
///
/// The rows a caller scrolls by are the stack's own rows, so a scroll of
/// `skip_rows` paints the rows a full paint shows from there.
///
/// A File Header draws between two hairlines, its section chip and its counts
/// against the divider and its path and File Kind Tag past it. An untracked
/// file counts its lines in place of the lines it adds. The header of the
/// focus file carries the focus edge down its left edge.
///
/// A Fold Row takes `diff.fold`'s surface, with the count and the line range
/// of the lines it hides against the divider and the next hunk's Scope past
/// it. A note row takes the same surface with its note.
///
/// A diff row paints each side its row holds, its lane in its change color,
/// its number in `ui.text.muted`, and its text as the commit preview paints a
/// side. With the syntax dial off a changed side reads in the removed or the
/// added color, and a whole added or removed line reads in that color
/// throughout. A row that lacks a side hatches that side's half in
/// `diff.absent`, so an untracked file hatches its whole base half. The
/// divider runs between the sides of each run of diff rows.
pub fn render_stack(
    paint: &StackPaint<'_>,
    area: Rect,
    skip_rows: usize,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let StackPaint {
        stack,
        theme,
        dials,
        focus,
    } = *paint;
    let shown = stack.rows.get(skip_rows..).unwrap_or(&[]);
    let shown = &shown[..shown.len().min(usize::from(area.height))];
    let cols = DiffColumns::compute(area, DiffLayout::stack(stack.digits));
    let live = scene.live();
    let row_rect = |index: usize| Rect::new(area.x, area.y + index as u16, area.width, 1);

    let headers = shown
        .iter()
        .enumerate()
        .filter(|(_, row)| matches!(row, StackRow::Header { .. }))
        .map(|(index, _)| (row_rect(index), cols.sep_x));
    diff_changes::emit_header_rules(headers, theme, scene);

    let mut lines = LinePainter::new(stack, theme, dials, &cols, area, live);
    for (index, row) in shown.iter().enumerate() {
        let rect = row_rect(index);
        match row {
            StackRow::Header { file } => {
                let header_scene = live.then_some(&mut *scene);
                paint_header(stack, *file, theme, rect, cols.sep_x, buf, header_scene);
                if focus == Some(*file) {
                    focus_edge(rect, theme, live, buf, scene);
                }
            },
            StackRow::Fold {
                hidden,
                first,
                scope: hunk_scope,
                ..
            } => {
                let count = stoat_state::diff_changes::fold_row_placeholder(*hidden).text;
                let range = format!("{first}\u{2013}{}", first + hidden.saturating_sub(1));
                review::paint_count_row(
                    &count,
                    Some(&range),
                    hunk_scope.as_deref(),
                    cols.sep_x,
                    rect,
                    theme,
                    theme.get(scope::UI_TEXT),
                    buf,
                    live.then_some(&mut *scene),
                );
            },
            StackRow::Note { note, .. } => review::paint_note_row(
                note.text(),
                "",
                rect,
                theme,
                theme.get(scope::UI_TEXT),
                buf,
                live.then_some(&mut *scene),
                false,
            ),
            StackRow::Line { file, chunk, row } => {
                lines.paint(*file, *chunk, *row, rect.y, buf, scene);
            },
        }
    }
    lines.lanes.flush(scene);
    lines.numbers.flush(scene);

    let Some(sep_x) = cols.sep_x else {
        return;
    };
    let divider = theme.get(scope::UI_BORDER_INACTIVE);
    let mut y = area.y;
    for run in shown.chunk_by(|a, b| is_line(a) == is_line(b)) {
        if is_line(&run[0]) {
            chrome::vline(buf, sep_x, y, run.len() as u16, divider, scene);
        }
        y += run.len() as u16;
    }
}

/// Split `pane` into the row over the stack and the body the stack's rows
/// paint in, for a window of the stack that `pane` shows.
///
/// The row stands on the pane's first grid row over a window off the stack's
/// top, in a pane over one row tall, and the body takes the rows under it. A
/// window at the top gives the body the whole pane.
pub fn stack_body(pane: Rect, window: &StackWindow) -> (Option<Rect>, Rect) {
    let over = u16::from(window.above > 0 && pane.height > 1);
    let row = (over > 0).then_some(Rect {
        height: over,
        ..pane
    });
    let body = Rect {
        y: pane.y + over,
        height: pane.height - over,
        ..pane
    };
    (row, body)
}

/// The stack rows `pane` shows, at Preview Scale with a scaled `cell` and at
/// the grid's cell without one.
///
/// The row over a window off the stack's top keeps a grid row at either
/// scale, so a scaled pane's body under it shows the scaled rows of the pane
/// less its first row. A pane one row tall keeps that row for the stack.
pub(crate) fn stack_rows(pane: Rect, cell: Option<[u16; 2]>) -> StackRows {
    let rows = |height: u16| body_grid(Rect { height, ..pane }, cell).map(|(rows, _)| rows);
    let Some(whole) = rows(pane.height) else {
        return StackRows::grid(pane.height);
    };
    let under = match pane.height > 1 {
        true => rows(pane.height - 1),
        false => None,
    };
    StackRows {
        whole,
        under: under.unwrap_or(whole),
    }
}

/// The `(rows, cols)` of Preview Scale cells that the stack's `body` lays its
/// rows out in with a scaled `cell`, or `None` without one, where the body
/// keeps the grid.
pub(crate) fn body_grid(body: Rect, cell: Option<[u16; 2]>) -> Option<(u16, u16)> {
    picker::preview_grid(body, cell, [0; 4])
}

/// Paint the row over the stack into `row`, which counts the `above` files
/// whose File Header stands over the stack's first row shown.
///
/// On the fold hatch it reads the count, the section chip of the nearest file
/// above, the one `C-u` brings back first, and the `C-u` key that scrolls to
/// it. The items center in the row a gap apart under a live scene, and a space
/// apart as cells. An item the row has no room for drops out with the items
/// after it, the key's hint first, then the chip with the dot before it.
pub fn render_stack_above(
    stack: &StatusStack,
    above: usize,
    theme: &Theme,
    row: Rect,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    review::paint_hatch(row, theme.get(scope::DIFF_FOLD), buf, scene);
    let Some(nearest) = above.checked_sub(1).and_then(|file| stack.files.get(file)) else {
        return;
    };

    let files = format!("\u{25b2} {} above", files_label(above));
    let count = format!("{files} \u{b7}");
    let muted = theme.get(scope::UI_TEXT_MUTED);
    let section = nearest.section;
    let chip = theme.tag_style(section.chip_scope(), section.scope(theme));
    let items = [
        AboveItem::Text(&count, muted),
        AboveItem::Chip(section.chip(), chip),
        AboveItem::Text("\u{b7}", muted),
        AboveItem::Text("C-u", theme.get(scope::UI_KEY_LABEL)),
        AboveItem::Text("scroll", muted),
    ];
    let alone = [AboveItem::Text(&files, muted)];
    let levels: [&[AboveItem<'_>]; 3] = [&items, &items[..2], &alone];

    let live = scene.live()
        && items.iter().all(|item| match item {
            AboveItem::Text(_, style) | AboveItem::Chip(_, style) => {
                paint::style_rgb(style.fg).is_some()
            },
        });
    if live {
        let scales = (
            theme.type_scale(TypeRole::Caption),
            theme.type_scale(TypeRole::Small),
        );
        let room = row.width * 16;
        let fits = levels
            .iter()
            .find(|level| above_advance(level, scales) <= room)
            .unwrap_or(&levels[2]);
        paint_above_runs(fits, scales, row, buf, scene);
        return;
    }

    let fits = levels
        .iter()
        .find(|level| above_cells(level) <= usize::from(row.width))
        .unwrap_or(&levels[2]);
    let slack = usize::from(row.width).saturating_sub(above_cells(fits));
    let mut x = row.x + u16::try_from(slack / 2).unwrap_or(0);
    for item in fits.iter() {
        let (AboveItem::Text(text, style) | AboveItem::Chip(text, style)) = *item;
        let fg = Style {
            fg: style.fg,
            ..Style::default()
        };
        write_str_clipped(buf, x, row.y, text, fg, row.right());
        x = x.saturating_add(text.chars().count() as u16 + 1);
    }
}

/// The sixteenths `items` take in a row over the stack, each a gap apart, at
/// the Caption and the Small scale of `scales`.
fn above_advance(items: &[AboveItem<'_>], (caption, small): (u16, u16)) -> u16 {
    let gaps = ABOVE_GAP * items.len().saturating_sub(1) as u16;
    items
        .iter()
        .map(|item| match item {
            AboveItem::Text(text, _) => text_run::advance_sixteenths(text.chars().count(), caption),
            AboveItem::Chip(text, _) => {
                text_run::advance_sixteenths(text.chars().count(), small) + 2 * TAG_INSET
            },
        })
        .sum::<u16>()
        + gaps
}

/// The cells `items` take in a row over the stack, each a space apart.
fn above_cells(items: &[AboveItem<'_>]) -> usize {
    let chars: usize = items
        .iter()
        .map(|item| match item {
            AboveItem::Text(text, _) | AboveItem::Chip(text, _) => text.chars().count(),
        })
        .sum();
    chars + items.len().saturating_sub(1)
}

/// Draw `items` as runs centered in `row` a gap apart, each chip's text over
/// its box, at the Caption and the Small scale of `scales`.
fn paint_above_runs(
    items: &[AboveItem<'_>],
    scales: (u16, u16),
    row: Rect,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let (caption, small) = scales;
    let rgb = |style: Style| paint::style_rgb(style.fg).unwrap_or_default();
    let run = |col: u16, text, scale, color| TextRun {
        col: col as i16,
        row: 0,
        scale,
        color,
        bg: None,
        text,
        bold: false,
        italic: false,
        follow: 0,
        anchor: None,
    };

    let mut col = (row.width * 16).saturating_sub(above_advance(items, scales)) / 2;
    for item in items {
        let advance = above_advance(slice::from_ref(item), scales);
        match *item {
            AboveItem::Text(text, style) => {
                run(col, text, caption, rgb(style)).render(row, buf, scene);
            },
            AboveItem::Chip(text, style) => {
                if let Some(fill) = paint::style_rgb(style.bg) {
                    let chip_box = Bar {
                        x: col as i16,
                        y: 1,
                        width: advance,
                        height: TAG_HEIGHT,
                        color: fill,
                        radius: TAG_RADIUS,
                        corners: 0,
                    };
                    chip_box.render(row, buf, scene);
                }
                run(col + TAG_INSET, text, small, rgb(style)).render(row, buf, scene);
            },
        }
        col += advance + ABOVE_GAP;
    }
}

/// Paint the File Header of file `file` of `stack` into `row`, its section chip
/// and its counts left of the divide at column `divider` and its path and File
/// Kind Tag past it.
///
/// The chip takes the section's chip style, or the section's color alone in a
/// theme that leaves the chip unset. The kind tag reads as the list's row
/// reads it.
fn paint_header(
    stack: &StatusStack,
    file: usize,
    theme: &Theme,
    row: Rect,
    divider: Option<u16>,
    buf: &mut Buffer,
    scene: Option<&mut ApcScene>,
) {
    let stack_file = &stack.files[file];
    let section = stack_file.section;
    let counts = match section {
        SectionKind::Untracked => vec![(
            lines_label(stack_file.lines),
            theme.get(scope::UI_TEXT_MUTED),
        )],
        SectionKind::Conflicted | SectionKind::Staged | SectionKind::Unstaged => {
            let stats = ExcerptStats {
                added: stack_file.added,
                removed: stack_file.removed,
                ..ExcerptStats::default()
            };
            diff_changes::line_counts(stats, theme)
        },
    };
    let chip_style = theme.tag_style(section.chip_scope(), section.scope(theme));
    let left = HeaderLeft {
        from: Vec::new(),
        tag: (section.chip().to_string(), chip_style),
        counts,
    };
    let (kind_tag, kind_style) = row_tag(stack_file.kind, theme);
    let path = diff_changes::header_path(&stack.document.files[file].rel_path, theme);
    diff_changes::paint_header_at(
        buf,
        row,
        divider,
        &path,
        Some(&(kind_tag.to_string(), kind_style)),
        &left,
        None,
        theme,
        scene,
        true,
    );
}

/// Mark the File Header in `row` with the focus edge in `ui.border.focused`,
/// a bar 3 px wide down its left edge under a live scene, or a `▎` in its
/// first cell.
fn focus_edge(row: Rect, theme: &Theme, live: bool, buf: &mut Buffer, scene: &mut ApcScene) {
    let style = theme.get(scope::UI_BORDER_FOCUSED);
    let Some(color) = paint::style_rgb(style.fg).filter(|_| live) else {
        let edge = Style {
            fg: style.fg,
            ..Style::default()
        };
        buf[(row.x, row.y)].set_symbol("\u{258e}").set_style(edge);
        return;
    };
    let edge = Bar {
        x: 0,
        y: 0,
        width: FOCUS_EDGE_WIDTH,
        height: 16,
        color,
        radius: 0,
        corners: 0,
    };
    edge.render(row, buf, scene);
}

/// Whether `row` is a diff row of a hunk.
fn is_line(row: &StackRow) -> bool {
    matches!(row, StackRow::Line { .. })
}

/// The diff rows of one paint, with what they share and the batches their
/// lanes and numbers draw in under a live scene.
struct LinePainter<'a> {
    stack: &'a StatusStack,
    theme: &'a Theme,
    dials: PreviewDials,
    blend_bg: Option<[u8; 3]>,
    /// The base side's cells and then the new side's.
    sides: [SideCells; 2],
    /// The columns the base half and then the new half span, each as its first
    /// column and the column past its last, which an absent side hatches.
    halves: Option<[(u16, u16); 2]>,
    live: bool,
    number_scale: u16,
    /// The numbers' color under a live scene, which draws them as runs, or
    /// `None` to draw them in cells.
    number_color: Option<[u8; 3]>,
    lanes: BarBatch,
    numbers: TextRunBatch,
    scratch: String,
    spans: Vec<(Range<usize>, ChangeKind, ProseChange)>,
}

/// Where one side of a diff row draws.
///
/// `x` is the side's first cell, which holds its lane, `text_x` the cell its
/// text starts in, and `width` the cells its text may take.
#[derive(Clone, Copy)]
struct SideCells {
    x: u16,
    text_x: u16,
    width: usize,
}

impl<'a> LinePainter<'a> {
    fn new(
        stack: &'a StatusStack,
        theme: &'a Theme,
        dials: PreviewDials,
        cols: &DiffColumns,
        area: Rect,
        live: bool,
    ) -> Self {
        let muted = paint::style_rgb(theme.get(scope::UI_TEXT_MUTED).fg);
        Self {
            stack,
            theme,
            dials,
            blend_bg: review::resolve_blend_bg(theme),
            sides: [
                SideCells {
                    x: cols.left_x,
                    text_x: cols.left_text_x,
                    width: cols.left_content_w,
                },
                SideCells {
                    x: cols.right_x,
                    text_x: cols.right_text_x,
                    width: cols.right_content_w,
                },
            ],
            halves: cols
                .sep_x
                .map(|sep_x| [(area.x, sep_x), (sep_x + 1, area.right())]),
            live,
            number_scale: theme.type_scale(TypeRole::Small),
            number_color: muted.filter(|_| live),
            lanes: BarBatch::default(),
            numbers: TextRunBatch::default(),
            scratch: String::new(),
            spans: Vec::new(),
        }
    }

    /// Paint row `row` of the hunk of chunk `chunk` of file `file` on screen
    /// row `y`, each side the row holds on its own half.
    fn paint(
        &mut self,
        file: usize,
        chunk: ReviewChunkId,
        row: usize,
        y: u16,
        buf: &mut Buffer,
        scene: &mut ApcScene,
    ) {
        let document = &self.stack.document;
        let Some(review_row) = document
            .chunks
            .get(&chunk)
            .and_then(|chunk| chunk.hunk.rows.get(row))
        else {
            return;
        };
        let diffed = &document.files[file];
        let (left, right, kinds) = match review_row {
            ReviewRow::Context { left, right } => (
                Some(left),
                Some(right),
                [LineKind::Context, LineKind::Context],
            ),
            ReviewRow::Changed { left, right } => (
                left.as_ref(),
                right.as_ref(),
                [LineKind::Removed, LineKind::Added],
            ),
        };
        let paired = left.is_some() && right.is_some();
        let highlights = [
            diffed.base_highlights.as_deref(),
            diffed.buffer_highlights.as_deref(),
        ];
        for (index, side) in [left, right].into_iter().enumerate() {
            match side {
                Some(side) => {
                    let line = (kinds[index], paired, highlights[index]);
                    self.side(index, side, line, y, buf, scene);
                },
                None => self.hatch(index, y, buf, scene),
            }
        }
    }

    /// Hatch the half of row `y` that holds no line in `diff.absent`, the base
    /// half for `index` 0 and the new half for 1.
    fn hatch(&self, index: usize, y: u16, buf: &mut Buffer, scene: &mut ApcScene) {
        let Some(halves) = self.halves else {
            return;
        };
        let (left, right) = halves[index];
        let cells = Rect::new(left, y, right.saturating_sub(left), 1);
        review::paint_hatch(cells, self.theme.get(scope::DIFF_ABSENT), buf, scene);
    }

    /// Paint `side` on the base half for `index` 0 and the new half for 1, as a
    /// line of the kind that `line` holds, with whether its row pairs it and
    /// the syntax spans of its text's file.
    ///
    /// A context line and a paired side that marks no change paint as context.
    /// Any other side is a change, whose text with no token color reads in its
    /// side's change color inside its spans, and throughout when no line pairs
    /// it.
    fn side(
        &mut self,
        index: usize,
        side: &ReviewSide,
        (kind, paired, highlights): (LineKind, bool, Option<&BaseHighlights>),
        y: u16,
        buf: &mut Buffer,
        scene: &mut ApcScene,
    ) {
        let cells = self.sides[index];
        self.lane(kind, side, Rect::new(cells.x, y, 1, 1), buf, scene);
        self.number(cells.x + 1, y, side.line_num, buf);

        let change_scope = match index {
            0 => scope::DIFF_DELETED,
            _ => scope::DIFF_ADDED,
        };
        let moved = self.theme.get(scope::DIFF_MOVED);
        let change = Style {
            fg: self.theme.get(change_scope).fg,
            ..Style::default()
        };
        let colors = SideColors {
            change,
            gap: match paired {
                true => Style::default(),
                false => change,
            },
            moved: Style {
                fg: moved.fg,
                ..Style::default()
            },
        };
        let plain = (
            self.theme.get(change_scope),
            moved.add_modifier(Modifier::ITALIC),
        );
        let context = kind == LineKind::Context || (paired && !commits::side_is_marked(side));
        commits::paint_row_side(
            buf,
            cells.text_x,
            y,
            side,
            cells.width,
            highlights,
            self.blend_bg,
            context,
            plain,
            colors,
            self.dials,
            &mut self.spans,
        );
    }

    /// Mark the lane cell `cell` of a side that shows a line of `kind`.
    ///
    /// Under a live scene the lane is a bar [`LANE_WIDTH`] wide, [`LANE_X`] into
    /// the cell. A plain terminal, or a lane color with no RGB value, takes the
    /// commit preview's mark.
    fn lane(
        &mut self,
        kind: LineKind,
        side: &ReviewSide,
        cell: Rect,
        buf: &mut Buffer,
        scene: &mut ApcScene,
    ) {
        let color = commits::lane_scope(kind, side)
            .and_then(|lane_scope| paint::style_rgb(self.theme.get(lane_scope).fg))
            .filter(|_| self.live);
        let Some(color) = color else {
            commits::paint_lane(kind, side, self.theme, cell, buf, scene);
            return;
        };
        self.lanes.push(
            cell,
            Bar {
                x: LANE_X,
                y: 0,
                width: LANE_WIDTH,
                height: 16,
                color,
                radius: 0,
                corners: 0,
            },
        );
    }

    /// Draw `number` right-aligned in the number cells from column `x` of row
    /// `y`, as a run that ends [`NUMBER_PAD`] before its side's text under a
    /// live scene and in cells otherwise.
    ///
    /// In cells the number ends a cell short of the text, so a blank cell
    /// parts the two as the run's pad does. A number as wide as the stack's
    /// digits fills that cell too.
    fn number(&mut self, x: u16, y: u16, number: u32, buf: &mut Buffer) {
        let digits = self.stack.digits;
        let Some(color) = self.number_color else {
            let muted = self.theme.get(scope::UI_TEXT_MUTED);
            let width = usize::from(digits.saturating_sub(1));
            paint::render_side_num(buf, &mut self.scratch, x, y, number, muted, width);
            return;
        };

        self.scratch.clear();
        write!(self.scratch, "{number}").expect("writing to a String is infallible");
        let advance = text_run::advance_sixteenths(self.scratch.len(), self.number_scale);
        let end = (digits * 16).saturating_sub(NUMBER_PAD);
        self.numbers.push(
            Rect::new(x, y, 1, 1),
            TextRun {
                col: end.saturating_sub(advance) as i16,
                row: 0,
                scale: self.number_scale,
                color,
                bg: None,
                text: &self.scratch,
                bold: false,
                italic: false,
                follow: 0,
                anchor: None,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{render_stack, render_stack_above, stack_rows, StackPaint};
    use crate::{
        render::{self, commits::PreviewDials, paint::style_rgb, review::DiffDials},
        smooth_scroll,
    };
    use ratatui::{
        buffer::{Buffer, Cell},
        layout::Rect,
        style::{Color, Modifier},
    };
    use std::{
        path::{Path, PathBuf},
        sync::Arc,
    };
    use stoat_language::LanguageRegistry;
    use stoat_state::{
        app::DEFAULT_KEYMAP,
        display_map::highlights::HighlightStyle,
        git_status::{
            stack::{SideText, StackEntry, StackRows, StatusStack, STACK_CONTEXT},
            RowKind, SectionKind,
        },
        theme::{scope, Theme},
    };
    use stoat_widgets::{text_run, ApcScene};
    use stoatty_protocol::command::{decode_stream, Command};

    /// A File Header reads its section chip and its counts against the
    /// divider and its path and its kind tag past it. An untracked file counts
    /// its lines. An 80 column row ends the left half at column 38 and starts
    /// the path at column 41.
    #[test]
    fn a_file_header_reads_chip_and_counts_left_and_path_and_tag_right() {
        let stack = stack_of(&[
            (
                "a.rs",
                SectionKind::Unstaged,
                RowKind::Modified,
                "a\n",
                "b\n",
            ),
            ("b.rs", SectionKind::Staged, RowKind::Modified, "x\n", "y\n"),
            (
                "c.rs",
                SectionKind::Untracked,
                RowKind::Untracked,
                "",
                "c\n",
            ),
        ]);
        let (buf, _) = painted(&stack, &ermine(), 80, 0, false, PreviewDials::shipped());

        assert_eq!(
            [0, 2, 4].map(|y| row_text(&buf, y)),
            [
                format!("{:>38}   a.rs mod", "\u{270e} unstaged +1 \u{2212}1"),
                format!("{:>38}   b.rs mod", "\u{271a} staged +1 \u{2212}1"),
                format!("{:>38}   c.rs unt", "? untracked 1 line"),
            ],
        );
    }

    /// A live File Header draws its section chip as a box in the chip's tint
    /// with its text in the chip's color, after the box of its path's kind
    /// tag.
    #[test]
    fn a_live_header_draws_its_chip_on_the_section_tint() {
        let theme = ermine();
        let stack = stack_of(&[("a.rs", SectionKind::Staged, RowKind::Modified, "a\n", "b\n")]);
        let (_, commands) = painted(&stack, &theme, 80, 0, true, PreviewDials::shipped());
        let boxes: Vec<[u8; 3]> = commands
            .iter()
            .filter_map(|command| match command {
                Command::Bar(bar) if bar.radius == 4 => Some(bar.color),
                _ => None,
            })
            .collect();
        let chip: Vec<[u8; 3]> = commands
            .iter()
            .filter_map(|command| match command {
                Command::TextRun(run) if run.text == "\u{271a} staged" => Some(run.color),
                _ => None,
            })
            .collect();
        let kind_box = style_rgb(theme.get(scope::DIFF_KIND_MODIFIED).bg).expect("an RGB kind tag");

        assert_eq!(
            (boxes, chip),
            (vec![kind_box, [0x18, 0x24, 0x1b]], vec![[0x8f, 0xd1, 0x8a]]),
        );
    }

    /// A changed row draws a 3 px lane 4 px into each side's first cell, in
    /// the removed color on the base side and the added color on the new side.
    #[test]
    fn a_changed_row_draws_its_lanes_four_px_in() {
        let theme = ermine();
        let stack = stack_of(&[(
            "a.rs",
            SectionKind::Unstaged,
            RowKind::Modified,
            "a\n",
            "b\n",
        )]);
        let (_, commands) = painted(&stack, &theme, 80, 0, true, PreviewDials::shipped());
        let lanes: Vec<(i16, i16, u16, u16, [u8; 3])> = commands
            .iter()
            .filter_map(|command| match command {
                Command::Bar(bar) if bar.width == 6 => {
                    Some((bar.x, bar.y, bar.width, bar.height, bar.color))
                },
                _ => None,
            })
            .collect();
        let fg = |name| style_rgb(theme.get(name).fg).expect("an RGB diff color");

        assert_eq!(
            lanes,
            [
                (8, 16, 6, 16, fg(scope::DIFF_DELETED)),
                (40 * 16 + 8, 16, 6, 16, fg(scope::DIFF_ADDED)),
            ],
        );
    }

    /// A line number ends 10 px before its side's text, which starts on the
    /// cell after the lane and four number cells: column 5 on the base side
    /// and column 45 on the new side of an 80 column stack.
    #[test]
    fn a_number_ends_ten_px_before_its_text() {
        let stack = stack_of(&[(
            "a.rs",
            SectionKind::Unstaged,
            RowKind::Modified,
            "a\n",
            "b\n",
        )]);
        let (_, commands) = painted(&stack, &ermine(), 80, 0, true, PreviewDials::shipped());
        let ends: Vec<i16> = commands
            .iter()
            .filter_map(|command| match command {
                Command::TextRun(run) if run.text == "1" => {
                    Some(run.col + text_run::advance_sixteenths(1, run.scale) as i16)
                },
                _ => None,
            })
            .collect();

        assert_eq!(ends, [5 * 16 - 20, 45 * 16 - 20]);
    }

    /// With the syntax dial off, a line the change took whole reads in its
    /// change color throughout, so an untracked file's line reads in the added
    /// color. In cells its row reads the divider, the lane's mark, and the
    /// number a cell clear of the text.
    #[test]
    fn an_added_line_reads_in_the_added_color_with_syntax_off() {
        let theme = ermine();
        let stack = stack_of(&[(
            "n.rs",
            SectionKind::Untracked,
            RowKind::Untracked,
            "",
            "new\n",
        )]);
        let dials = PreviewDials {
            paint: DiffDials {
                syntax: false,
                ..DiffDials::shipped()
            },
            syntax: false,
        };
        let (buf, _) = painted(&stack, &theme, 80, 0, false, dials);
        let cells: Vec<(String, Color, bool)> = (45..48)
            .map(|x| {
                let cell = &buf[(x, 1)];
                let bold = cell.modifier.contains(Modifier::BOLD);
                (cell.symbol().to_string(), cell.fg, bold)
            })
            .collect();
        let added = theme.get(scope::DIFF_ADDED).fg.expect("an added color");

        assert_eq!(
            (row_text(&buf, 1), cells),
            (
                format!("{:>40}\u{258e}  1 new", "\u{2502}"),
                ["n", "e", "w"]
                    .map(|text| (text.to_string(), added, false))
                    .to_vec(),
            ),
        );
    }

    /// A paint from a row deep in the stack paints the rows a full paint shows
    /// from that row on, for every row it can start at.
    #[test]
    fn a_skipped_stack_paints_the_rows_the_full_one_does() {
        let theme = ermine();
        let base: String = (1..=12).map(|line| format!("line {line}\n")).collect();
        let new = base
            .replace("line 2\n", "two\n")
            .replace("line 11\n", "eleven\n");
        let stack = stack_of(&[
            (
                "a.rs",
                SectionKind::Unstaged,
                RowKind::Modified,
                &base,
                &new,
            ),
            (
                "b.rs",
                SectionKind::Untracked,
                RowKind::Untracked,
                "",
                "b\n",
            ),
        ]);
        let rows = stack.rows.len();
        let paint = |skip| painted(&stack, &theme, 80, skip, false, PreviewDials::shipped()).0;
        let line = |buf: &Buffer, y: usize| -> Vec<Cell> {
            let y = u16::try_from(y).expect("a row of the stack");
            (0..80).map(|x| buf[(x, y)].clone()).collect()
        };
        let full = paint(0);

        for skip in 1..rows {
            let skipped = paint(skip);
            assert_eq!(
                (0..rows - skip)
                    .map(|y| line(&skipped, y))
                    .collect::<Vec<_>>(),
                (skip..rows).map(|y| line(&full, y)).collect::<Vec<_>>(),
                "the paint from row {skip}",
            );
        }
    }

    /// A file whose two sides hold the same text reads its note on the row
    /// under its header, where its hunks would stand.
    #[test]
    fn an_unchanged_file_reads_its_note_under_its_header() {
        let stack = stack_of(&[(
            "a.rs",
            SectionKind::Unstaged,
            RowKind::Modified,
            "a\n",
            "a\n",
        )]);
        let (buf, _) = painted(&stack, &ermine(), 80, 0, false, PreviewDials::shipped());

        assert_eq!(
            (stack.rows.len(), row_text(&buf, 1).trim_start().to_string()),
            (2, "no changes".to_string()),
        );
    }

    /// A live File Header lies between two hairlines along its row, with the
    /// divide's hairline through it at the divider, 8 sixteenths into column
    /// 39 of an 80 column stack.
    #[test]
    fn a_live_header_lies_between_two_hairlines_with_the_divide_through_it() {
        let stack = stack_of(&[(
            "a.rs",
            SectionKind::Unstaged,
            RowKind::Modified,
            "a\n",
            "b\n",
        )]);
        let (_, commands) = painted(&stack, &ermine(), 80, 0, true, PreviewDials::shipped());
        let rules: Vec<(i16, i16, u16, u16)> = commands
            .iter()
            .filter_map(|command| match command {
                Command::Bar(bar) if bar.y < 16 && bar.radius == 0 => {
                    Some((bar.x, bar.y, bar.width, bar.height))
                },
                _ => None,
            })
            .collect();

        assert_eq!(
            rules,
            [
                (0, 0, 80 * 16, 1),
                (0, 15, 80 * 16, 1),
                (39 * 16 + 8, 0, 1, 16)
            ]
        );
    }

    /// A Fold Row between two hunks counts the lines it hides and reads their
    /// range against the divider, and the Scope of the hunk below it past the
    /// divider. A Rust file changed at lines 10 and 30 hides lines 14 to 26
    /// between its hunks, and its second hunk sits in `fn alpha`.
    #[test]
    fn a_fold_row_reads_its_lines_its_range_and_the_next_hunk_s_scope() {
        let (buf, _) = painted(
            &two_hunk_rust(),
            &ermine(),
            80,
            0,
            false,
            PreviewDials::shipped(),
        );

        assert_eq!(
            row_text(&buf, 9),
            format!("{:>38}   fn alpha", "\u{22ef} 13 lines \u{b7} 14\u{2013}26"),
        );
    }

    /// The Fold Row after a file's last hunk counts the lines below it and
    /// reads their range, with no Scope.
    #[test]
    fn a_trailing_fold_row_reads_no_scope() {
        let (buf, _) = painted(
            &two_hunk_rust(),
            &ermine(),
            80,
            0,
            false,
            PreviewDials::shipped(),
        );

        assert_eq!(
            row_text(&buf, 17),
            format!("{:>38}", "\u{22ef} 7 lines \u{b7} 34\u{2013}40"),
        );
    }

    /// A page of the stack's pool paints the rows from the page's first on,
    /// as a live paint scrolled to that row paints them, so the pool glides
    /// over the rows the pane shows at rest.
    #[test]
    fn a_stack_page_paints_the_rows_from_its_first() {
        let (theme, stack) = (ermine(), two_hunk_rust());
        let paint = StackPaint {
            stack: &stack,
            theme: &theme,
            dials: PreviewDials::shipped(),
            focus: None,
        };
        let area = Rect::new(0, 0, 80, 6);
        let mut buf = smooth_scroll::page_buffer(area, &theme);
        let mut scene = ApcScene::new();
        render_stack(&paint, area, 6, &mut buf, &mut scene);
        let mut live = render::serialize_buffer(&buf);
        live.extend_from_slice(scene.buffer());

        assert_eq!(
            smooth_scroll::render_git_status_stack_page(&paint, 1, 80, 6),
            live,
        );
    }

    /// A 40 line Rust file changed at line 10, a comment, and at line 30,
    /// inside `fn alpha`, which runs from line 20 to line 39.
    fn two_hunk_rust() -> StatusStack {
        let text = |ten: &str, thirty: &str| -> String {
            (1..=40)
                .map(|line| match line {
                    10 => format!("// {ten}\n"),
                    20 => "fn alpha() {\n".to_string(),
                    30 => format!("    {thirty};\n"),
                    21..=38 => format!("    {line};\n"),
                    39 => "}\n".to_string(),
                    _ => format!("// {line}\n"),
                })
                .collect()
        };
        let (base, new) = (text("10", "30"), text("ten", "300"));
        stack_of(&[(
            "a.rs",
            SectionKind::Unstaged,
            RowKind::Modified,
            &base,
            &new,
        )])
    }

    /// With the syntax dial off, a change the walk pairs reads its changed
    /// chars in its side's change color, the removed one on the base side and
    /// the added one on the new side, and the rest of each line in the text
    /// color.
    #[test]
    fn a_paired_change_reads_its_spans_in_their_side_colors() {
        let theme = ermine();
        let stack = stack_of(&[(
            "a.rs",
            SectionKind::Unstaged,
            RowKind::Modified,
            "let x = 1;\n",
            "let x = 2;\n",
        )]);
        let dials = PreviewDials {
            paint: DiffDials {
                syntax: false,
                ..DiffDials::shipped()
            },
            syntax: false,
        };
        let (buf, _) = painted(&stack, &theme, 80, 0, false, dials);
        let fgs = |from: u16| -> Vec<Color> { (from..from + 10).map(|x| buf[(x, 1)].fg).collect() };
        let line = |changed| {
            let mut fgs = vec![Color::Reset; 10];
            fgs[8] = theme.get(changed).fg.expect("a diff color");
            fgs
        };

        assert_eq!(
            [fgs(5), fgs(45)],
            [line(scope::DIFF_DELETED), line(scope::DIFF_ADDED)],
        );
    }

    /// Each side reads the syntax colors of its own text, the base side the
    /// base's and the new side the new text's, and a changed char keeps its
    /// token's color.
    #[test]
    fn each_side_reads_its_own_syntax_colors() {
        let mut stack = stack_of(&[(
            "a.rs",
            SectionKind::Unstaged,
            RowKind::Modified,
            "let x = 1;\n",
            "let x = 2;\n",
        )]);
        let colored = |r, g, b| {
            let style = HighlightStyle {
                foreground: Some(Color::Rgb(r, g, b)),
                ..HighlightStyle::default()
            };
            Some(Arc::new(vec![vec![(0..10, style)]]))
        };
        let file = &mut stack.document.files[0];
        file.base_highlights = colored(0xff, 0xc0, 0x40);
        file.buffer_highlights = colored(0x40, 0xc0, 0xff);
        let (buf, _) = painted(&stack, &ermine(), 80, 0, false, PreviewDials::shipped());

        assert_eq!(
            [buf[(13, 1)].fg, buf[(53, 1)].fg],
            [Color::Rgb(0xff, 0xc0, 0x40), Color::Rgb(0x40, 0xc0, 0xff)],
        );
    }

    /// Under a live scene the base half of a row that adds a line takes one
    /// hatched bar in `diff.absent`, from the stack's left edge to the divider
    /// at column 39 of an 80 column stack. A kept line hatches neither half.
    #[test]
    fn an_added_row_hatches_its_base_half() {
        let stack = stack_of(&[(
            "a.rs",
            SectionKind::Unstaged,
            RowKind::Modified,
            "a\n",
            "a\nb\nc\n",
        )]);

        assert_eq!(
            hatches(&stack),
            [absent(0, 2, 39 * 16), absent(0, 3, 39 * 16)],
        );
    }

    /// Under a live scene the new half of a row that removes a line takes one
    /// hatched bar in `diff.absent`, from the column past the divider to the
    /// stack's right edge.
    #[test]
    fn a_removed_row_hatches_its_new_half() {
        let stack = stack_of(&[(
            "a.rs",
            SectionKind::Unstaged,
            RowKind::Modified,
            "a\nb\nc\n",
            "a\n",
        )]);

        assert_eq!(
            hatches(&stack),
            [absent(40 * 16, 2, 40 * 16), absent(40 * 16, 3, 40 * 16)],
        );
    }

    /// A plain terminal fills every cell of an absent half solid in the
    /// hatch's line color of `diff.absent`, the nearest a cell comes to the
    /// hatch, and leaves the divider's cell past it alone.
    #[test]
    fn a_plain_terminal_fills_an_absent_half_in_the_hatch_color() {
        let stack = stack_of(&[(
            "a.rs",
            SectionKind::Unstaged,
            RowKind::Modified,
            "a\n",
            "a\nb\n",
        )]);
        let theme = ermine_with_absent();
        let (buf, _) = painted(&stack, &theme, 80, 0, false, PreviewDials::shipped());
        let bgs: Vec<Color> = (0..40).map(|x| buf[(x, 2)].bg).collect();
        let mut half = vec![Color::Rgb(0x3a, 0x2b, 0x2d); 39];
        half.push(Color::Reset);

        assert_eq!(bgs, half);
    }

    /// An untracked file hatches the base half of every row under its header,
    /// since its base holds none of its lines.
    #[test]
    fn an_untracked_file_hatches_every_base_half() {
        let stack = stack_of(&[(
            "n.rs",
            SectionKind::Untracked,
            RowKind::Untracked,
            "",
            "a\nb\nc\n",
        )]);

        assert_eq!(
            hatches(&stack),
            (1..4)
                .map(|row| absent(0, row, 39 * 16))
                .collect::<Vec<_>>(),
        );
    }

    /// A hatched bar's `(x, y, width, height, color, hatch)`.
    type HatchFields = (i16, i16, u16, u16, [u8; 3], Option<[u8; 3]>);

    /// The hatched bars of a live paint of `stack` over 80 columns.
    fn hatches(stack: &StatusStack) -> Vec<HatchFields> {
        let (_, commands) = painted(stack, &ermine(), 80, 0, true, PreviewDials::shipped());
        commands
            .iter()
            .filter_map(|command| match command {
                Command::Bar(bar) if bar.hatch.is_some() => {
                    Some((bar.x, bar.y, bar.width, bar.height, bar.color, bar.hatch))
                },
                _ => None,
            })
            .collect()
    }

    /// The `diff.absent` bar of row `row`, `width` sixteenths wide from
    /// sixteenth `x`.
    ///
    /// Its fill is the board's #17191e and its stripes the board's #1b1d22.
    fn absent(x: i16, row: i16, width: u16) -> HatchFields {
        (
            x,
            row * 16,
            width,
            16,
            [0x17, 0x19, 0x1e],
            Some([0x1b, 0x1d, 0x22]),
        )
    }

    /// The focus file's File Header carries the focus edge, a 3 px bar down
    /// its left edge in `ui.border.focused`, and no other header does.
    #[test]
    fn the_focused_file_s_header_carries_the_edge() {
        let (stack, theme) = (staged_then_unstaged(), ermine());
        let paint = StackPaint {
            stack: &stack,
            theme: &theme,
            dials: PreviewDials::shipped(),
            focus: Some(1),
        };
        let (_, commands) = painted_with(&paint, 80, 0, true);
        let edges: Vec<(i16, i16, u16, u16, [u8; 3])> = commands
            .iter()
            .filter_map(|command| match command {
                Command::Bar(bar) if bar.x == 0 && bar.width == 6 => {
                    Some((bar.x, bar.y, bar.width, bar.height, bar.color))
                },
                _ => None,
            })
            .collect();
        let header = i16::try_from(stack.headers[1]).expect("a header near the top") * 16;

        assert_eq!(edges, [(0, header, 6, 16, [0x7f, 0xb0, 0xff])]);
    }

    /// The row over the stack counts the files above the stack's first row
    /// and shows the section chip of the nearest of them, which `C-u` brings
    /// back first. In cells its items center in the row a space apart.
    #[test]
    fn the_row_above_counts_the_files_and_shows_the_nearest_section() {
        let stack = staged_then_unstaged();
        let row_above = |above| {
            let row = Rect::new(0, 0, 80, 1);
            let mut buf = Buffer::empty(row);
            let mut scene = ApcScene::new();
            scene.set_live(false);
            render_stack_above(&stack, above, &ermine(), row, &mut buf, &mut scene);
            row_text(&buf, 0)
        };
        let centered = |text: &str| format!("{text:^80}").trim_end().to_string();

        assert_eq!(
            [row_above(1), row_above(2)],
            [
                centered("\u{25b2} 1 file above \u{b7} \u{271a} staged \u{b7} C-u scroll"),
                centered("\u{25b2} 2 files above \u{b7} \u{270e} unstaged \u{b7} C-u scroll"),
            ],
        );
    }

    /// Under a live scene the row over the stack draws its five items as runs
    /// centered a gap apart, the chip's text over its box. At the test build's
    /// type scale each char advances a full cell, so the items and their four
    /// 16 sixteenth gaps take 676 sixteenths and an 80 column row starts them
    /// at sixteenth 302.
    #[test]
    fn the_row_above_centers_its_items_eight_px_apart() {
        let row = Rect::new(0, 0, 80, 1);
        let mut scene = ApcScene::new();
        let stack = staged_then_unstaged();
        render_stack_above(
            &stack,
            2,
            &ermine(),
            row,
            &mut Buffer::empty(row),
            &mut scene,
        );
        let commands = decode_stream(scene.buffer());
        let runs: Vec<(i16, String)> = commands
            .iter()
            .filter_map(|command| match command {
                Command::TextRun(run) => Some((run.col, run.text.to_string())),
                _ => None,
            })
            .collect();
        let chips: Vec<(i16, i16, u16, u16)> = commands
            .iter()
            .filter_map(|command| match command {
                Command::Bar(bar) if bar.radius == 4 => Some((bar.x, bar.y, bar.width, bar.height)),
                _ => None,
            })
            .collect();
        let items = [
            (302, "\u{25b2} 2 files above \u{b7}"),
            (600, "\u{270e} unstaged"),
            (786, "\u{b7}"),
            (818, "C-u"),
            (882, "scroll"),
        ];

        assert_eq!(
            (runs, chips),
            (
                items.map(|(col, text)| (col, text.to_string())).to_vec(),
                vec![(590, 1, 180, 14)],
            ),
        );
    }

    /// A row over the stack too narrow for every item drops the key's hint,
    /// then the chip with the dot before it, and keeps its count. A theme whose
    /// colors are no RGB values writes its cells under a live scene too.
    #[test]
    fn the_row_above_drops_its_hint_then_its_chip_for_room() {
        let stack = staged_then_unstaged();
        let (config, _) = stoat_config::parse("theme t { }");
        let bare = Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads");
        let row_above = |width| {
            let row = Rect::new(0, 0, width, 1);
            let mut buf = Buffer::empty(row);
            render_stack_above(&stack, 1, &bare, row, &mut buf, &mut ApcScene::new());
            row_text(&buf, 0)
        };

        assert_eq!(
            [row_above(40), row_above(30), row_above(20)],
            [
                " \u{25b2} 1 file above \u{b7} \u{271a} staged \u{b7} C-u scroll",
                "  \u{25b2} 1 file above \u{b7} \u{271a} staged",
                "   \u{25b2} 1 file above",
            ],
        );
    }

    /// A pane with a scaled cell shows the Preview Scale rows its pixels hold,
    /// and under the row over the stack those of the pane less its first grid
    /// row. At a 9 by 18 px cell a scaled row is 11 px, so 15 rows of 270 px
    /// hold 24 and the 252 px under the first hold 22. A pane one row tall
    /// keeps its row for the stack, and a pane with no scaled cell shows its
    /// grid rows.
    #[test]
    fn a_scaled_pane_shows_the_scaled_rows_under_the_row_over_the_stack() {
        let pane = Rect::new(4, 2, 40, 15);
        let cell = Some([9, 18]);
        let rows = |whole, under| StackRows { whole, under };

        assert_eq!(
            [
                stack_rows(pane, cell),
                stack_rows(Rect { height: 1, ..pane }, cell),
                stack_rows(pane, None),
            ],
            [rows(24, 22), rows(1, 1), rows(15, 14)],
        );
    }

    /// A stack of a staged file and then an unstaged one, each of one line.
    fn staged_then_unstaged() -> StatusStack {
        stack_of(&[
            ("a.rs", SectionKind::Staged, RowKind::Modified, "a\n", "b\n"),
            (
                "b.rs",
                SectionKind::Unstaged,
                RowKind::Modified,
                "x\n",
                "y\n",
            ),
        ])
    }

    /// The shipped `ermine_night` theme.
    fn ermine() -> Theme {
        let (config, _) = stoat_config::parse(DEFAULT_KEYMAP);
        Theme::from_config(&config.expect("the shipped config parses"), "ermine_night")
            .expect("ermine_night loads")
    }

    /// [`ermine`] with `diff.absent` in colors apart from `diff.fold`, which
    /// `ermine_night` paints in the same two.
    fn ermine_with_absent() -> Theme {
        let src = format!(
            r##"{DEFAULT_KEYMAP}
            theme absent inherits ermine_night {{
                diff.absent = {{ fg: "#3a2b2d", bg: "#1e1719" }};
            }}"##
        );
        let (config, _) = stoat_config::parse(&src);
        Theme::from_config(&config.expect("the config parses"), "absent").expect("absent loads")
    }

    /// A stack of `files`, each a path, its section, its kind, its base text,
    /// and its new text, built as the panel builds it with no syntax colors.
    fn stack_of(files: &[(&str, SectionKind, RowKind, &str, &str)]) -> StatusStack {
        let entries = files
            .iter()
            .map(|&(rel, section, kind, base, new)| StackEntry {
                rel: PathBuf::from(rel),
                section,
                kind,
                sides: section.patch_sides(),
                base: SideText::Text(base.to_string()),
                new: SideText::Text(new.to_string()),
            })
            .collect();
        StatusStack::build(
            &LanguageRegistry::standard(),
            Path::new("/work"),
            entries,
            STACK_CONTEXT,
            None,
        )
    }

    /// A paint of `stack` from row `skip` over a `width` column area as tall as
    /// its rows, live or in cells, with `dials`, and the commands of its scene.
    fn painted(
        stack: &StatusStack,
        theme: &Theme,
        width: u16,
        skip: usize,
        live: bool,
        dials: PreviewDials,
    ) -> (Buffer, Vec<Command>) {
        let paint = StackPaint {
            stack,
            theme,
            dials,
            focus: None,
        };
        painted_with(&paint, width, skip, live)
    }

    /// A paint of `paint`'s stack from row `skip` over a `width` column area as
    /// tall as its rows, live or in cells, and the commands of its scene.
    fn painted_with(
        paint: &StackPaint<'_>,
        width: u16,
        skip: usize,
        live: bool,
    ) -> (Buffer, Vec<Command>) {
        let height = u16::try_from(paint.stack.rows.len()).expect("a stack of a few rows");
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        let mut scene = ApcScene::new();
        scene.set_live(live);
        render_stack(paint, area, skip, &mut buf, &mut scene);
        (buf, decode_stream(scene.buffer()))
    }

    /// The text of row `y` of `buf`, trimmed at its end.
    fn row_text(buf: &Buffer, y: u16) -> String {
        let area = buf.area;
        let text: String = (area.left()..area.right())
            .map(|x| buf[(x, y)].symbol())
            .collect();
        text.trim_end().to_string()
    }
}
