//! The Commit Preview's patch, as the BlamePreview board draws it.
//!
//! The patch reads as one unified diff over every file of a commit. Each file
//! opens with a File Header. A fold row before a hunk counts the unchanged
//! lines above the hunk and names its Scope. Each line takes one row with its
//! old and new numbers, a lane in its change color, and its code on the row
//! tint. The rows build from a [`DiffDocument`] alone, so the overlay needs no
//! editor, no buffer, and no pool.

use crate::render::{
    chrome,
    commits::{self, LineKind, PreviewDials},
    diff_changes, paint,
    review::{self, DiffTints},
    text, TypeScale,
};
use ratatui::{buffer::Buffer, layout::Rect, style::Style, widgets::StatefulWidget};
use std::fmt::Write;
pub(crate) use stoat_state::commit_preview::PatchRow;
use stoat_state::{
    commit_preview::{self, PatchLine},
    display_map::{FoldEnd, FoldScope, ScopeMark, DEFAULT_TAB_SIZE},
    review::{ReviewRow, ReviewSide},
    review_session::DiffDocument,
    theme::{scope, Theme, TypeRole},
};
use stoat_widgets::{
    text_run::{self, TextRun, TextRunBatch},
    ApcScene,
};

/// The cells each line number takes, which hold three digits and a gap.
const NUMBER_CELLS: u16 = 4;

/// The column the old line number starts in, past the lane's cell.
const OLD_X: u16 = 1;

/// The column the new line number starts in.
const NEW_X: u16 = OLD_X + NUMBER_CELLS;

/// The column the rule between the numbers and the code takes.
const RULE_X: u16 = NEW_X + NUMBER_CELLS;

/// The column the code starts in.
const TEXT_X: u16 = RULE_X + 1;

/// The Scope of a fold row over a hunk that no item holds, which draws the
/// row's band and its count with no Scope.
static NO_SCOPE: FoldScope = FoldScope {
    segments: Vec::new(),
    split: None,
    end: FoldEnd::None,
    mark: ScopeMark::None,
};

/// Paint `rows`, the rows of `doc`'s patch from the scroll on, into `area`,
/// one row per screen row from its top.
///
/// A File Header names its file and the lines the file adds and removes on the
/// raised surface, between two hairlines under a live scene. A fold row takes
/// `diff.fold`'s surface with its count at the left in `diff.fold.range` and
/// the hunk's Scope after the count. A line row takes a lane in its
/// change color, its old and new numbers, a rule, and its code, on
/// `vcs.commit.row.added` or `vcs.commit.row.removed` for a changed line. The
/// code takes the token colors of the commit's text, and a removed line takes
/// `ui.text.dim` with none, as the commits view's preview paints them.
pub(crate) fn render_commit_patch(
    doc: &DiffDocument,
    rows: &[PatchRow],
    theme: &Theme,
    area: Rect,
    dials: PreviewDials,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let shown = &rows[..rows.len().min(usize::from(area.height))];
    let row_rect = |index: usize| Rect::new(area.x, area.y + index as u16, area.width, 1);

    let headers = shown
        .iter()
        .enumerate()
        .filter(|(_, row)| matches!(row, PatchRow::Header { .. }))
        .map(|(index, _)| row_rect(index));
    diff_changes::emit_header_hairlines(headers, false, theme, scene);

    let mut lines = LinePainter::new(doc, theme, dials, scene.live());
    for (index, row) in shown.iter().enumerate() {
        let rect = row_rect(index);
        match row {
            PatchRow::Header { file } => {
                let counts =
                    diff_changes::header_counts(commit_preview::file_stats(doc, *file), theme)
                        .into_iter()
                        .map(|(text, style)| (format!(" {text}"), style));
                let runs: Vec<_> = diff_changes::header_path(&doc.files[*file].rel_path, theme)
                    .into_iter()
                    .chain(counts)
                    .collect();
                paint_centered_header(buf, rect, &runs, theme);
            },
            PatchRow::Fold { hidden, scope } => {
                paint_fold_row(*hidden, scope.as_deref(), theme, rect, buf, scene);
            },
            PatchRow::Line(line) => lines.paint(line, rect, buf, scene),
        }
    }
    lines.numbers.flush(scene);

    let divider = theme.get(scope::UI_DIVIDER);
    let mut y = area.y;
    for run in shown.chunk_by(|a, b| is_line(a) == is_line(b)) {
        if is_line(&run[0]) {
            chrome::vline(buf, area.x + RULE_X, y, run.len() as u16, divider, scene);
        }
        y += run.len() as u16;
    }
}

/// Fill `row` with the raised surface and write `runs` across it, centered,
/// as the patch's File Header.
///
/// Runs wider than the row start at its left column and clip at its right
/// edge, so the start of the file's path stays in view.
fn paint_centered_header(buf: &mut Buffer, row: Rect, runs: &[(String, Style)], theme: &Theme) {
    let fill = theme.get(scope::UI_SURFACE_RAISED);
    let end_x = row.x + row.width;
    for x in row.x..end_x {
        buf[(x, row.y)].set_char(' ').set_style(fill);
    }

    let width: usize = runs.iter().map(|(text, _)| text::text_width(text)).sum();
    let mut x = row.x + (row.width - width.min(usize::from(row.width)) as u16) / 2;
    for (text, style) in runs {
        text::write_str_clipped(buf, x, row.y, text, *style, end_x);
        x = x.saturating_add(text::text_width(text) as u16);
    }
}

/// The line rows of one paint, with the styles they share and the batch their
/// numbers draw in under a live scene.
struct LinePainter<'a> {
    doc: &'a DiffDocument,
    theme: &'a Theme,
    dials: PreviewDials,
    tints: Option<DiffTints>,
    number_scale: u16,
    /// The numbers' color under a live scene, which draws them as runs, or
    /// `None` to draw them in cells.
    number_color: Option<[u8; 3]>,
    numbers: TextRunBatch,
    scratch: String,
}

impl<'a> LinePainter<'a> {
    fn new(doc: &'a DiffDocument, theme: &'a Theme, dials: PreviewDials, live: bool) -> Self {
        Self {
            doc,
            theme,
            dials,
            tints: review::resolve_diff_tints(theme),
            number_scale: theme.type_scale(TypeRole::Small),
            number_color: paint::style_rgb(theme.get(scope::UI_TEXT_MUTED).fg).filter(|_| live),
            numbers: TextRunBatch::default(),
            scratch: String::new(),
        }
    }

    /// Paint `line` into `rect`.
    fn paint(&mut self, line: &PatchLine, rect: Rect, buf: &mut Buffer, scene: &mut ApcScene) {
        let Some(side) = self.side(line) else {
            return;
        };
        let row_bg = match line.kind {
            LineKind::Context => None,
            LineKind::Added => self.theme.get(scope::VCS_COMMIT_ROW_ADDED).bg,
            LineKind::Removed => self.theme.get(scope::VCS_COMMIT_ROW_REMOVED).bg,
        };
        if let Some(bg) = row_bg {
            for x in rect.x..rect.right() {
                buf[(x, rect.y)].set_bg(bg);
            }
        }
        commits::paint_lane(
            line.kind,
            side,
            self.theme,
            Rect::new(rect.x, rect.y, 1, 1),
            buf,
            scene,
        );
        for (x, number) in [(OLD_X, line.old), (NEW_X, line.new)] {
            if let Some(number) = number {
                self.number(rect.x + x, rect.y, number, buf);
            }
        }

        // A line's number is 1-based, and the highlight index is 0-based. An
        // off syntax dial withholds the spans, as it does in the commits view.
        let tokens = self.doc.files[line.file]
            .buffer_highlights
            .as_deref()
            .filter(|_| self.dials.syntax)
            .and_then(|lines| lines.get(side.line_num.saturating_sub(1) as usize))
            .map_or(&[][..], Vec::as_slice);
        let (tokens, fallback, soften_row) = match line.kind {
            LineKind::Removed => (&[][..], self.theme.get(scope::UI_TEXT_DIM), None),
            LineKind::Added => (tokens, Style::default(), None),
            LineKind::Context => (
                tokens,
                Style::default(),
                self.tints.as_ref().map(|tints| tints.bg),
            ),
        };
        review::paint_base_row(
            buf,
            rect.x + TEXT_X,
            rect.y,
            &side.text,
            usize::from(rect.width.saturating_sub(TEXT_X)),
            DEFAULT_TAB_SIZE,
            tokens,
            fallback,
            &[],
            self.tints.as_ref(),
            soften_row,
            None,
            self.dials.paint,
            None,
        );
    }

    /// The side of its review row that `line` shows.
    fn side(&self, line: &PatchLine) -> Option<&'a ReviewSide> {
        let row = self.doc.chunks.get(&line.chunk)?.hunk.rows.get(line.row)?;
        match (row, line.kind) {
            (ReviewRow::Changed { left, .. }, LineKind::Removed) => left.as_ref(),
            (ReviewRow::Changed { right, .. }, _) => right.as_ref(),
            (ReviewRow::Context { right, .. }, _) => Some(right),
        }
    }

    /// Draw `number` right-aligned in the number column at column `x` of row
    /// `y`, as a run under a live scene and in cells otherwise.
    fn number(&mut self, x: u16, y: u16, number: u32, buf: &mut Buffer) {
        let Some(color) = self.number_color else {
            paint::render_side_num(
                buf,
                &mut self.scratch,
                x,
                y,
                number,
                self.theme.get(scope::UI_TEXT_MUTED),
                usize::from(NUMBER_CELLS - 1),
            );
            return;
        };

        self.scratch.clear();
        write!(self.scratch, "{number}").expect("writing to a String is infallible");
        let advance = text_run::advance_sixteenths(self.scratch.len(), self.number_scale);
        self.numbers.push(
            Rect::new(x, y, 1, 1),
            TextRun {
                col: ((NUMBER_CELLS - 1) * 16).saturating_sub(advance) as i16,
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

/// Paint a fold row over `hidden` lines into `rect`, with `hunk_scope` after
/// its count.
///
/// The count draws as a run under a live scene, since the row's hatch is a bar
/// and a bar draws over cell glyphs. The Scope follows the count as a unified
/// fold row's follows its range, which is where the BlamePreview board draws
/// it.
fn paint_fold_row(
    hidden: u32,
    hunk_scope: Option<&FoldScope>,
    theme: &Theme,
    rect: Rect,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let live = scene.live();
    let count = stoat_state::diff_changes::fold_row_placeholder(hidden).text;
    let style = theme.get(scope::DIFF_FOLD_RANGE);
    let scale = theme.type_scale(TypeRole::Small);
    let run_color = paint::style_rgb(style.fg).filter(|_| live);
    let chars = count.chars().count();
    let count_end = match run_color {
        Some(_) => 16 + text_run::advance_sixteenths(chars, scale),
        None => (1 + chars as u16) * 16,
    };
    review::paint_scope_row(
        hunk_scope.unwrap_or(&NO_SCOPE),
        rect,
        Some(count_end),
        theme,
        theme.get(scope::UI_TEXT),
        buf,
        live.then_some(&mut *scene),
        false,
    );

    match run_color {
        Some(color) => TextRun {
            col: 16,
            row: 0,
            scale,
            color,
            bg: None,
            text: &count,
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
        }
        .render(Rect::new(rect.x, rect.y, 1, 1), buf, scene),
        None => text::write_str_clipped(buf, rect.x + 1, rect.y, &count, style, rect.right()),
    }
}

/// Whether `row` is a line of a hunk.
fn is_line(row: &PatchRow) -> bool {
    matches!(row, PatchRow::Line(_))
}

#[cfg(test)]
mod tests {
    use super::render_commit_patch;
    use crate::render::commits::PreviewDials;
    use ratatui::{buffer::Buffer, layout::Rect, style::Color};
    use stoat_state::{
        commit_preview::patch_rows, test_fixture::commit_preview::two_files, theme::Theme,
    };
    use stoat_widgets::ApcScene;

    /// Without a live scene the rows are cells. Each File Header centers its
    /// file's name and counts, and the fold row reads its count from its second
    /// cell with the hunk's Scope two cells after it. A changed line's removed
    /// side shows above its added sides, with the old number in the first
    /// column and the new number in the second, each on its tint.
    #[test]
    fn the_cell_rows_read_the_header_the_count_and_both_numbers() {
        let doc = two_files();
        let theme = {
            let src = r##"theme t {
                vcs.commit.row.added.bg = "#18241b";
                vcs.commit.row.removed.bg = "#2a1b1d";
            }"##;
            let (config, _) = stoat_config::parse(src);
            Theme::from_config(&config.expect("the theme parses"), "t").expect("theme t loads")
        };
        let area = Rect::new(0, 0, 100, 22);
        let mut buf = Buffer::empty(area);
        render_commit_patch(
            &doc,
            &patch_rows(&doc),
            &theme,
            area,
            PreviewDials::untinted(),
            &mut buf,
            &mut ApcScene::new(),
        );

        let rows: Vec<String> = (0..9)
            .chain(20..22)
            .map(|y| (0..100).map(|x| buf[(x, y)].symbol()).collect())
            .collect();
        let tints: Vec<Color> = (2..9).map(|y| buf[(60, y)].bg).collect();
        let (removed, added) = (Color::Rgb(0x2a, 0x1b, 0x1d), Color::Rgb(0x18, 0x24, 0x1b));
        assert_eq!(
            (rows, tints),
            (
                vec![
                    format!("{:^100}", "a.txt +3 \u{2212}2"),
                    format!("{:<11}{:<89}", " \u{22ef} 1 line", "fn alpha"),
                    format!("{:<100}", "   2   2 \u{2502}l2"),
                    format!("{:<100}", "   3   3 \u{2502}l3"),
                    format!("{:<100}", "   4   4 \u{2502}l4"),
                    format!("{:<100}", "\u{258e}  5     \u{2502}l5"),
                    format!("{:<100}", "\u{258e}      5 \u{2502}L5"),
                    format!("{:<100}", "\u{258e}      6 \u{2502}new"),
                    format!("{:<100}", "   6   7 \u{2502}l6"),
                    format!("{:^100}", "b.txt +1"),
                    format!("{:<100}", "\u{258e}      1 \u{2502}new"),
                ],
                vec![
                    Color::Reset,
                    Color::Reset,
                    Color::Reset,
                    removed,
                    added,
                    added,
                    Color::Reset
                ],
            ),
        );
    }
}
