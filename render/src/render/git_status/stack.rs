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

use super::{lines_label, row_tag};
use crate::render::{
    chrome,
    commits::{self, LineKind, PreviewDials, SideColors},
    diff_changes::{self, HeaderLeft},
    paint,
    review::{self, DiffColumns, DiffLayout},
    TypeScale,
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
};
use std::{fmt::Write, ops::Range};
use stoat_state::{
    diff_changes::ExcerptStats,
    diff_map::{BaseHighlights, ChangeKind, ProseChange},
    git_status::{
        stack::{StackRow, StatusStack},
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

/// What one paint of the stack reads.
pub struct StackPaint<'a> {
    pub stack: &'a StatusStack,
    pub theme: &'a Theme,
    /// The diff view's dials, which a stack shares with every diff surface.
    pub dials: PreviewDials,
}

/// Paint the stack's rows from row `skip_rows` into `area`, one row per screen
/// row from its top.
///
/// The rows a caller scrolls by are the stack's own rows, so a scroll of
/// `skip_rows` paints the rows a full paint shows from there.
///
/// A File Header draws between two hairlines, its section chip and its counts
/// against the divider and its path and File Kind Tag past it. An untracked
/// file counts its lines in place of the lines it adds.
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
                let scene = live.then_some(&mut *scene);
                paint_header(stack, *file, theme, rect, cols.sep_x, buf, scene);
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
    use super::{render_stack, StackPaint};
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
            stack::{SideText, StackEntry, StatusStack, STACK_CONTEXT},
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
        let height = u16::try_from(stack.rows.len()).expect("a stack of a few rows");
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        let mut scene = ApcScene::new();
        scene.set_live(live);
        let paint = StackPaint {
            stack,
            theme,
            dials,
        };
        render_stack(&paint, area, skip, &mut buf, &mut scene);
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
