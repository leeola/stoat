use crate::render::{
    TypeScale, chrome,
    cmd_line::{self, CmdLine, CmdStatus},
    paint::{palette_index, style_rgb},
    pixel_rows::{self, ROW_PAD, RowMetrics},
    text::{text_width, write_str_clipped},
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::StatefulWidget,
};
use std::{ops::Range, path::Path};
use stoat_state::{
    jobs,
    run::{
        BlockShape, Cmd, CmdId, GridSelection, RunBox, RunState, StyledCell, VtermGrid,
        cargo::CmdReport,
        vterm::{self, BodyRow},
    },
    term_session::{TermId, TermSession},
    theme::TypeRole,
};
use stoat_widgets::{
    bar::Bar,
    text_run::{self, TextRun},
};
use unicode_width::UnicodeWidthChar;

/// The note at the right of a Run pane prompt that shows a line a walk of the
/// command history recalled, which names the keys and the rule of the walk.
pub const RECALL_NOTE: &str = "\u{2191} history \u{b7} keyword match";

/// The sixteenths of a cell from the top of a row of output down to the line
/// under its underlined text, which clears the baseline at any cell height as
/// the terminal's own underline does.
const UNDERLINE_TOP: i16 = 13;

/// One part of the status that ends a Run Block's header, such as its mark or
/// its runtime.
pub struct StatusPart {
    pub text: String,
    pub style: Style,
    /// Whether the part draws as a tag, its text in a box, rather than as
    /// words.
    pub(crate) chip: bool,
}

/// What a pixel stack reads besides the run itself, for [`paint_pixel_stack`].
#[derive(Clone, Copy)]
struct StackSources<'a> {
    cmds: &'a slotmap::SlotMap<CmdId, Cmd>,
    terms: &'a slotmap::SlotMap<TermId, TermSession>,
    editors: &'a slotmap::SlotMap<
        stoat_state::editor_state::EditorId,
        stoat_state::editor_state::EditorState,
    >,
    theme: &'a stoat_state::theme::Theme,
    /// The workspace root, which the prompt names as its cwd.
    root: &'a Path,
    home: Option<&'a Path>,
}

/// The owned text of a Cmd Line that a Run pane draws, a block's header or the
/// prompt, which [`Self::line`] lends as a [`CmdLine`].
struct LineParts {
    cwd: String,
    input: Vec<(String, Style)>,
    caret: Option<usize>,
    parts: Vec<StatusPart>,
}

impl LineParts {
    /// The header of `block`, whose line ran `command` in `cwd`.
    fn header(
        block: &Cmd,
        (cwd, command): (&Path, &str),
        home: Option<&Path>,
        terms: &slotmap::SlotMap<TermId, TermSession>,
        theme: &stoat_state::theme::Theme,
    ) -> LineParts {
        let token = command.chars().take_while(|ch| !ch.is_whitespace()).count();
        LineParts {
            cwd: stoat_state::run::abbreviate_path(cwd, home),
            input: cmd_line::token_spans(command, token, theme),
            caret: None,
            parts: status_parts(block, terms, theme),
        }
    }

    /// The prompt of `run_state`, with the workspace `root` as its cwd and its
    /// caret while the pane holds the focus.
    ///
    /// The command token and the tag at the right are the ones that
    /// [`RunState::prompt`] holds. A line that a walk of the command history
    /// recalled ends in [`RECALL_NOTE`] in `ui.text.muted`.
    fn prompt(
        run_state: &RunState,
        (root, home): (&Path, Option<&Path>),
        editors: &slotmap::SlotMap<
            stoat_state::editor_state::EditorId,
            stoat_state::editor_state::EditorState,
        >,
        theme: &stoat_state::theme::Theme,
        is_focused: bool,
    ) -> LineParts {
        let (text, caret) = run_state.input.caret_in(editors);
        let mut parts: Vec<StatusPart> =
            lead_part(run_state.prompt.chip, run_state.prompt.source, theme)
                .into_iter()
                .collect();
        if run_state.prompt.recalled {
            parts.push(StatusPart {
                text: RECALL_NOTE.to_owned(),
                style: theme.get(stoat_state::theme::scope::UI_TEXT_MUTED),
                chip: false,
            });
        }
        LineParts {
            cwd: stoat_state::run::abbreviate_path(root, home),
            input: cmd_line::token_spans(&text, run_state.prompt.token_len, theme),
            caret: is_focused.then_some(caret),
            parts,
        }
    }

    /// The line these parts read as, with no status where they hold no part.
    fn line(&self) -> CmdLine<'_> {
        CmdLine {
            cwd: &self.cwd,
            input: &self.input,
            caret: self.caret,
            status: match self.parts.is_empty() {
                true => CmdStatus::None,
                false => CmdStatus::Parts(&self.parts),
            },
        }
    }
}

/// The nudge and the ink that a pixel stack last sent, so a line sends each
/// only where it differs from the one in force.
pub(super) struct Pen {
    /// The content's left in logical px, which every line is nudged right by.
    dx: i16,
    nudge: Option<[i16; 2]>,
    ink: Option<u8>,
}

impl Pen {
    fn new(b: &RunBox) -> Pen {
        Pen::at((b.left as f32 / b.metrics.scale).round() as i16)
    }

    /// A pen whose every line is nudged `dx` logical px right, with no nudge
    /// and no ink sent yet.
    pub(super) fn at(dx: i16) -> Pen {
        Pen {
            dx,
            nudge: None,
            ink: None,
        }
    }

    /// Put in force the nudge that sets a line `dy` logical px down of its row.
    pub(super) fn nudge(&mut self, dy: i16, scene: &mut stoat_widgets::ApcScene) {
        let nudge = [self.dx, dy];
        if self.nudge != Some(nudge) {
            scene.nudge(nudge);
            self.nudge = Some(nudge);
        }
    }

    /// The cell row of `b`'s area that holds the physical px row `y`, after the
    /// nudge that sets a line's top on `y` and its left on the content's.
    fn line(&mut self, b: &RunBox, y: u32, scene: &mut stoat_widgets::ApcScene) -> Rect {
        let (row, dy) = b.metrics.place(y);
        self.nudge(dy, scene);
        Rect::new(b.area.x, b.area.y.saturating_add(row), b.area.width, 1)
    }

    /// Put `ink` in force for the runs and the bars after it.
    pub(super) fn ink(&mut self, ink: Option<u8>, scene: &mut stoat_widgets::ApcScene) {
        if self.ink != ink {
            scene.ink(ink);
            self.ink = ink;
        }
    }

    /// Draw a bar in `color` from the content's left, its top on the pixel row
    /// `y`, `size` sixteenths wide and high.
    fn bar(
        &mut self,
        b: &RunBox,
        y: u32,
        [width, height]: [u16; 2],
        color: [u8; 3],
        buf: &mut Buffer,
        scene: &mut stoat_widgets::ApcScene,
    ) {
        self.ink(None, scene);
        let row = self.line(b, y, scene);
        Bar {
            x: 0,
            y: 0,
            width,
            height,
            color,
            radius: 0,
            corners: 0,
        }
        .render(row, buf, scene);
    }
}

/// How a color of an output cell draws at the board's pixels.
#[derive(Clone, Copy, PartialEq)]
enum CellInk {
    /// An RGB color, which the run or the bar states.
    Rgb([u8; 3]),
    /// An entry of the terminal's palette, which an ink names.
    Palette(u8),
}

impl CellInk {
    /// The ink of the cell color `color`, or `fallback` for a cell with none.
    fn of(color: Option<Color>, fallback: [u8; 3]) -> CellInk {
        match color {
            Some(Color::Rgb(r, g, b)) => CellInk::Rgb([r, g, b]),
            Some(color) => palette_index(color).map_or(CellInk::Rgb(fallback), CellInk::Palette),
            None => CellInk::Rgb(fallback),
        }
    }

    /// The ink of the cell background `color`, or `None` for a cell with none.
    fn under(color: Option<Color>) -> Option<CellInk> {
        match color? {
            Color::Rgb(r, g, b) => Some(CellInk::Rgb([r, g, b])),
            color => palette_index(color).map(CellInk::Palette),
        }
    }

    /// Put this ink in force with `pen`, and answer the RGB that a run or a bar
    /// in it states, which is `placeholder` for a palette entry, since the ink
    /// draws over it.
    fn apply(
        self,
        placeholder: [u8; 3],
        pen: &mut Pen,
        scene: &mut stoat_widgets::ApcScene,
    ) -> [u8; 3] {
        match self {
            CellInk::Rgb(rgb) => {
                pen.ink(None, scene);
                rgb
            },
            CellInk::Palette(index) => {
                pen.ink(Some(index), scene);
                placeholder
            },
        }
    }
}

/// The colors that a grid row draws in where its cells name none.
#[derive(Clone, Copy)]
pub(super) struct CellColors {
    /// The color of output that the program left uncolored, `ui.text.dim`.
    pub(super) dim: [u8; 3],
    /// The Island's surface, which the text of a selected cell draws in, and of
    /// a reversed cell with no background.
    pub(super) surface: [u8; 3],
}

/// Where the runs and the bars of a row of output draw.
pub(super) struct RowAt {
    /// The one-row rect the runs anchor on.
    pub(super) anchor: Rect,
    /// The sixteenths from the anchor's left to where the row's first char
    /// draws.
    pub(super) col: u16,
    /// The sixteenths from there that the row has room for, which no run and no
    /// bar of it passes.
    pub(super) room: u16,
    /// The text scale, which sets how far each char advances.
    pub(super) scale: u16,
    /// The height of a bar under a run, in sixteenths of a cell.
    pub(super) height: u16,
}

impl RowAt {
    /// A row of output on `anchor` from `col` sixteenths over `room` more at
    /// `scale`, whose bar under a run is one body line high, the cell height of
    /// `m` less 1 px.
    pub(super) fn body(anchor: Rect, (col, room): (u16, u16), scale: u16, m: &RowMetrics) -> RowAt {
        RowAt {
            anchor,
            col,
            room,
            scale,
            height: high16(m, u32::from(m.cell[1]).saturating_sub(m.px(1))),
        }
    }

    /// The cells that the row has room for.
    fn cells(&self) -> usize {
        pixel_rows::cells_within(self.room, self.scale)
    }
}

/// Paint a Run pane's stack and its prompt row into `area`.
///
/// The prompt row takes the pane's last row, and the stack sits on it, so a
/// short stack leaves its blank rows at the top. Both stand one column inside
/// each side of the pane, as [`stoat_state::run::stack_rect`] gives them, and a
/// block's body rows start one column inside its header. Output that the
/// program left uncolored draws in `ui.text.dim`.
///
/// A block that shows its report draws the report's rows as its body, as
/// [`Cmd::report_rows`] gives them, and the newest block's
/// [`RunState::hint`] row follows its last row.
///
/// The prompt row paints as a Cmd Line, as [`cmd_line::cmd_line_row`] paints
/// one, with the workspace root as its cwd. Its command token and the tag at
/// its right are the ones that [`RunState::prompt`] holds, and its caret shows
/// while the pane holds the focus. A line that a walk of the command history
/// recalled ends the row with [`RECALL_NOTE`] in `ui.text.muted`.
///
/// Inside stoatty a rule ends each block, a bar runs beside the body of a
/// failed block and of a Stub, and a rule tops the prompt row, as
/// [`paint_stack_rules`] draws them. A plain terminal draws none of them.
///
/// `terms` holds the sessions of the workspace, which tell whether a Stub's
/// tab still runs.
///
/// With `pixels`, the metrics of a host that draws nudged runs in the colors
/// of its palette and the reach of the pane's Island, the stack draws at the
/// board's pixels instead, as [`paint_pixel_stack`] lays it out. The measure it
/// drew with stays on [`RunState::pixel_box`], which a cell paint clears.
#[allow(clippy::too_many_arguments)]
pub fn render_run_pane(
    run_state: &mut RunState,
    cmds: &slotmap::SlotMap<CmdId, Cmd>,
    terms: &slotmap::SlotMap<TermId, TermSession>,
    editors: &slotmap::SlotMap<
        stoat_state::editor_state::EditorId,
        stoat_state::editor_state::EditorState,
    >,
    theme: &stoat_state::theme::Theme,
    root: &Path,
    home: Option<&Path>,
    area: Rect,
    is_focused: bool,
    pixels: Option<(RowMetrics, [i32; 4])>,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) {
    run_state.pixel_box = None;
    if area.height < 2 || area.width < 4 {
        return;
    }
    if let Some((metrics, reach)) = pixels {
        let b = RunBox::of(metrics, theme.type_scale(TypeRole::Ui), area, reach);
        run_state.pixel_box = Some(b);
        let sources = StackSources {
            cmds,
            terms,
            editors,
            theme,
            root,
            home,
        };
        paint_pixel_stack(run_state, &b, &sources, is_focused, buf, scene);
        return;
    }

    let inner = stoat_state::run::stack_rect(area);
    let input_row = area.y + area.height - 1;
    let visible = usize::from(area.height - 1);

    let total = run_state.output_line_total(cmds);
    let start = total.saturating_sub(visible + run_state.scroll_offset);
    let window = start..start + visible;
    let pad = visible.saturating_sub(total);
    let dim = theme.get(stoat_state::theme::scope::UI_TEXT_DIM);

    // Walked block by block rather than flattened first. A block's grid holds
    // its whole scrollback, so materializing the rows would cost the history
    // on every paint to draw a pane's worth of it.
    let mut rule_rows = Vec::new();
    let mut body_bars = Vec::new();
    let mut base = 0;
    let hint = run_state.hint(cmds, terms);
    let newest = run_state.blocks.len().saturating_sub(1);
    let blocks = run_state
        .blocks
        .iter()
        .enumerate()
        .filter_map(|(index, id)| cmds.get(*id).map(|block| (index, block)));
    for (index, block) in blocks {
        let report = block.report_rows();
        let content = match &report {
            Some(rows) => Body::Report(rows),
            None => Body::Grid(block.grid.rendered_line_count()),
        };
        let hint = hint.as_ref().filter(|_| index == newest);
        let span = block.rendered_line_span() + usize::from(hint.is_some());
        let offsets = window_offsets(base, span, &window);
        let row_of = |offset: usize| area.y + (pad + base + offset - start) as u16;

        for offset in offsets.clone() {
            let y = row_of(offset);
            let Some(line) = block_line(block, content, hint, offset) else {
                continue;
            };
            let body = Rect::new(inner.x + 1, y, inner.width.saturating_sub(1), 1);
            match &line {
                OutputLine::Prompt { cwd, command } => {
                    let header = LineParts::header(block, (cwd, command), home, terms, theme);
                    let row = Rect::new(inner.x, y, inner.width, 1);
                    cmd_line::cmd_line_row(buf, row, &header.line(), theme, scene);
                },
                OutputLine::GridRow(grid, row_idx, selection) => {
                    paint_grid_row(buf, body, y, grid, *row_idx, *selection, dim);
                },
                OutputLine::Row(row) => paint_body_row(buf, body, row, theme),
                OutputLine::Error(msg) => {
                    let style = theme.get(stoat_state::theme::scope::UI_ERROR);
                    write_str_clipped(buf, body.x, y, msg, style, body.right());
                },
            }
        }

        if !block.in_jobs
            && let Some((done, total)) = block.progress()
            && offsets.contains(&1)
        {
            let row = Rect::new(inner.x + 1, row_of(1), inner.width.saturating_sub(1), 1);
            let width = row.width.saturating_mul(16);
            paint_progress(row, 0, width, done, total, theme, buf, scene);
        }
        if offsets.contains(&(span - 1)) {
            rule_rows.push(row_of(span - 1));
        }
        let body = offsets.start.max(1)..offsets.end;
        if let Some(style) = body_bar_style(block, theme)
            && !body.is_empty()
        {
            body_bars.push((row_of(body.start), body.len() as u16, style));
        }
        base += span;
    }

    let prompt = LineParts::prompt(run_state, (root, home), editors, theme, is_focused);
    let row = Rect::new(inner.x, input_row, inner.width, 1);
    cmd_line::cmd_line_row(buf, row, &prompt.line(), theme, scene);

    // The plain terminal has no room for a rule between the rows, so the
    // stack and the prompt stay flush there.
    if scene.live() {
        paint_stack_rules(buf, inner, &rule_rows, &body_bars, input_row, theme, scene);
    }
}

/// Paint `run_state`'s stack and its prompt as runs and bars at the board's
/// pixels, as `b` measures them, for [`render_run_pane`].
///
/// Each line on show, as [`RunState::window_px`] places it, draws under the
/// nudge that sets its text top on its pixel row and its left on the content's
/// left, and no cell is written. A header and the prompt draw as
/// [`cmd_line::cmd_line_runs`] draws a Cmd Line, and a grid row as
/// [`paint_pixel_grid_row`] draws one, 10 px in. A report row, a Stub's row,
/// and the error line draw as spans 10 px in, and the hint does too at the
/// [`TypeRole::Caption`] size. Each of these is cut at the content's right,
/// because a grid keeps the width that its Cmd started with and a report row is
/// as long as its text.
///
/// After the lines come the bar beside each body that carries one, 2 px wide at
/// the content's left from the top of its first line on show to the bottom of
/// its last, the rule of each block whose last line is on show, 4 px under that
/// line, and the rule of the prompt. The progress bar of a running Cmd comes
/// last, on the top of its first body line from 10 px in to the content's
/// right. The paint ends with no ink and no nudge in force.
fn paint_pixel_stack(
    run_state: &RunState,
    b: &RunBox,
    sources: &StackSources<'_>,
    is_focused: bool,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) {
    let StackSources {
        cmds,
        terms,
        editors,
        theme,
        root,
        home,
    } = *sources;
    let m = b.metrics;
    let cell_width = u32::from(m.cell[0].max(1));
    let width16 = u16::try_from((b.width * 16 + cell_width / 2) / cell_width).unwrap_or(u16::MAX);
    let (gap16, body16) = (m.cols(6), m.cols(10));
    let body_at = |row: Rect, scale: u16| RowAt::body(row, (body16, body_room(b)), scale, &m);
    let caption = theme.type_scale(TypeRole::Caption);
    let dim = style_rgb(theme.get(stoat_state::theme::scope::UI_TEXT_DIM).fg).unwrap_or_default();
    let colors = CellColors {
        dim,
        surface: chrome::plate_colors(theme, scene).map_or(dim, |plate| plate.surface),
    };
    let mut pen = Pen::new(b);

    let hint = run_state.hint(cmds, terms);
    let (mut bodies, mut rules, mut progress) = (Vec::new(), Vec::new(), Vec::new());
    let lines = run_state.window_px(cmds, b);
    for group in lines.chunk_by(|one, next| one.cmd == next.cmd) {
        let (first, last) = (group[0], group[group.len() - 1]);
        let Some(block) = cmds.get(first.cmd) else {
            continue;
        };
        let hint = hint
            .as_ref()
            .filter(|_| run_state.blocks.last() == Some(&first.cmd));
        let shape = BlockShape::of(block, hint.is_some());
        let report = block.report_rows();
        let content = match &report {
            Some(rows) => Body::Report(rows),
            None => Body::Grid(block.grid.rendered_line_count()),
        };
        let top = i64::from(first.top)
            - i64::from(shape.slot_top(b, first.line) + shape.text_inset(b, first.line));
        let slot = |line: usize| {
            let start = top + i64::from(shape.slot_top(b, line));
            (start, start + i64::from(shape.slot_height(b, line)))
        };

        for line in group {
            let Some(out) = block_line(block, content, hint, line.line) else {
                continue;
            };
            let row = pen.line(b, line.top, scene);
            match out {
                OutputLine::Prompt { cwd, command } => {
                    pen.ink(None, scene);
                    let header = LineParts::header(block, (cwd, command), home, terms, theme);
                    cmd_line::cmd_line_runs(buf, row, width16, gap16, &header.line(), theme, scene);
                },
                OutputLine::GridRow(grid, row_idx, selection) => {
                    let at = body_at(row, b.scale);
                    paint_pixel_grid_row(
                        grid, row_idx, selection, &at, colors, &mut pen, buf, scene,
                    );
                },
                OutputLine::Row(body_row) => {
                    let scale = match shape.is_hint(line.line) {
                        true => caption,
                        false => b.scale,
                    };
                    let at = body_at(row, scale);
                    paint_pixel_body_row(body_row, &at, theme, dim, &mut pen, buf, scene);
                },
                OutputLine::Error(msg) => {
                    let error = theme.get(stoat_state::theme::scope::UI_ERROR);
                    let at = body_at(row, b.scale);
                    paint_pixel_spans(&[(msg, error)], &at, dim, &mut pen, buf, scene);
                },
            }
        }

        if last.last {
            rules.push(slot(last.line).1 + i64::from(m.px(4)));
        }
        let bar = body_bar_style(block, theme).and_then(|style| style_rgb(style.fg));
        if let (Some(body), Some(color)) = (group.iter().find(|line| line.line > 0), bar) {
            bodies.push((slot(body.line).0, slot(last.line).1, color));
        }
        if !block.in_jobs
            && let Some((done, total)) = block.progress()
            && let Some(body) = group.iter().find(|line| line.line == 1)
        {
            progress.push((body.top, done, total));
        }
    }

    let prompt = LineParts::prompt(run_state, (root, home), editors, theme, is_focused);
    let row = pen.line(b, b.rule_y() + m.px(1) + m.px(6) + m.px(ROW_PAD), scene);
    pen.ink(None, scene);
    cmd_line::cmd_line_runs(buf, row, width16, gap16, &prompt.line(), theme, scene);

    let px = |y: i64| u32::try_from(y.max(0)).unwrap_or(u32::MAX);
    for (top, bottom, color) in bodies {
        let height = high16(&m, px(bottom).saturating_sub(px(top)));
        pen.bar(b, px(top), [m.cols(2), height], color, buf, scene);
    }
    let rule = theme
        .try_get(stoat_state::theme::scope::UI_RUN_RULE)
        .and_then(|style| style_rgb(style.fg));
    for y in rules.into_iter().filter(|_| rule.is_some()) {
        let color = rule.unwrap_or_default();
        pen.bar(b, px(y), [width16, 1], color, buf, scene);
    }
    let prompt_rule = theme
        .try_get(stoat_state::theme::scope::UI_RUN_PROMPT_RULE)
        .unwrap_or_else(|| theme.get(stoat_state::theme::scope::UI_DIVIDER));
    if let Some(color) = style_rgb(prompt_rule.fg) {
        pen.bar(b, b.rule_y(), [width16, 1], color, buf, scene);
    }
    pen.ink(None, scene);
    for (top, done, total) in progress {
        let row = pen.line(b, top, scene);
        let width = width16.saturating_sub(body16);
        paint_progress(row, body16, width, done, total, theme, buf, scene);
    }

    scene.ink(None);
    scene.nudge([0, 0]);
}

/// The sixteenths from the first char of a body line of `b` to the content's
/// right.
///
/// They come from one rounding of the px between the two, so a line has room
/// for as many cells as [`RunBox::columns`] counts. The difference of the
/// content's width and the line's start, each in rounded sixteenths, holds one
/// cell less at some widths, and a full row would lose its last char.
fn body_room(b: &RunBox) -> u16 {
    let m = b.metrics;
    m.px_cols(b.width.saturating_sub(m.px(10)))
}

/// Draw row `row_idx` of `grid` as runs and bars where `at` places them.
///
/// Each longest stretch of cells with one color, weight, and slant draws as one
/// run with no background, and each stretch of cells with one background, or
/// in the selection, as a bar under its runs. A color draws as the RGB it names
/// or under an ink of the palette entry it names, and a cell with no color
/// draws in `colors.dim`. A selected cell draws its bar in its text color and
/// its run in `colors.surface`.
///
/// A reversed cell draws its bar in its text color and its run in its
/// background, or in `colors.surface` where it has none. A selection leaves it
/// as it is, because the cells of a selection are reversed too. Each stretch of
/// underlined cells whose text has one color draws a line 1 px high in it,
/// between the bars and the runs.
///
/// A row holds only the cells written to it, and a selection also covers the
/// columns past them. A cell takes its advance at `at.scale`, so a row's runs
/// stand on its grid columns. A wide char ends its run, so the blank cell after
/// it, its covered half, starts no run of its own. The bars and the lines take
/// that half as a part of the char, because the grid writes it as a plain blank
/// and drops it where it ends a finished row.
///
/// The runs, the bars, and the lines end after the columns that fit the room of
/// `at`. A wide char with room for its first column alone draws no glyph, as it
/// would draw past the room.
#[allow(clippy::too_many_arguments)]
pub(super) fn paint_pixel_grid_row(
    grid: &VtermGrid,
    row_idx: usize,
    selection: Option<&GridSelection>,
    at: &RowAt,
    colors: CellColors,
    pen: &mut Pen,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) {
    let row = grid.row(row_idx);
    let fits = at.cells();
    let width = usize::from(grid.width()).min(fits);
    let unwritten = StyledCell::default();
    let cell = |col: usize| row.get(col).unwrap_or(&unwritten);
    let is_wide = |col: usize| UnicodeWidthChar::width(cell(col).ch) == Some(2);
    let cols = match selection {
        Some(_) => width,
        None => {
            let covered = row.len().checked_sub(1).is_some_and(is_wide);
            (row.len() + usize::from(covered)).min(width)
        },
    };

    let row_u16 = u16::try_from(row_idx).unwrap_or(u16::MAX);
    let selected = |col: usize| {
        let col = u16::try_from(col).unwrap_or(u16::MAX);
        selection.is_some_and(|sel| sel.contains(col, row_u16))
    };
    let reversed = |col: usize| cell(col).modifiers.contains(Modifier::REVERSED);
    let text_ink = |col: usize| match (reversed(col), selected(col)) {
        (true, _) => CellInk::under(cell(col).bg).unwrap_or(CellInk::Rgb(colors.surface)),
        (false, true) => CellInk::Rgb(colors.surface),
        (false, false) => CellInk::of(cell(col).fg, colors.dim),
    };
    let x16 = |col: usize| {
        let x = at
            .col
            .saturating_add(text_run::advance_sixteenths(col, at.scale));
        i16::try_from(x).unwrap_or(i16::MAX)
    };

    let char_start = |col: usize| match col.checked_sub(1) {
        Some(before) if cell(col).ch == ' ' && is_wide(before) => before,
        _ => col,
    };
    let bar_ink = |col: usize| {
        let col = char_start(col);
        match selected(col) || reversed(col) {
            true => Some(CellInk::of(cell(col).fg, colors.dim)),
            false => CellInk::under(cell(col).bg),
        }
    };
    let line_ink = |col: usize| {
        let col = char_start(col);
        let underlined = cell(col).modifiers.contains(Modifier::UNDERLINED);
        underlined.then(|| text_ink(col))
    };

    let mut draw_stretches = |ink_of: &dyn Fn(usize) -> Option<CellInk>, y: i16, height: u16| {
        let mut col = 0;
        while col < cols {
            let Some(ink) = ink_of(col) else {
                col += 1;
                continue;
            };
            let start = col;
            while col < cols && ink_of(col) == Some(ink) {
                col += 1;
            }
            let color = ink.apply(colors.dim, pen, scene);
            Bar {
                x: x16(start),
                y,
                width: x16(col).abs_diff(x16(start)),
                height,
                color,
                radius: 0,
                corners: 0,
            }
            .render(at.anchor, buf, scene);
        }
    };
    draw_stretches(&bar_ink, 0, at.height);
    draw_stretches(&line_ink, UNDERLINE_TOP, 1);

    let face = |col: usize| {
        let modifiers = cell(col).modifiers;
        let bold = modifiers.contains(Modifier::BOLD);
        (text_ink(col), bold, modifiers.contains(Modifier::ITALIC))
    };
    let mut text = String::new();
    let mut col = 0;
    while col < cols {
        let style = face(col);
        let mut first = None;
        let mut kept = 0;
        text.clear();
        while col < cols && face(col) == style {
            let ch = cell(col).ch;
            let wide = is_wide(col);
            col += 1;
            if (ch == ' ' && first.is_none()) || (wide && col == fits) {
                continue;
            }
            first.get_or_insert(col - 1);
            text.push(ch);
            if ch != ' ' {
                kept = text.len();
            }
            if wide {
                break;
            }
        }
        text.truncate(kept);
        let Some(first) = first.filter(|_| !text.is_empty()) else {
            continue;
        };

        let (ink, bold, italic) = style;
        let color = ink.apply(colors.dim, pen, scene);
        TextRun {
            col: x16(first),
            row: 0,
            scale: at.scale,
            color,
            bg: None,
            bold,
            italic,
            follow: 0,
            anchor: None,
            text: &text,
        }
        .render(at.anchor, buf, scene);
    }
}

/// Draw `row`, a row of a report, a Stub's row, or a hint, as
/// [`paint_pixel_spans`] draws spans.
///
/// Each span draws in the foreground of its tone's scope, as
/// [`paint_body_row`] draws it in cells, and a scope with no RGB foreground
/// draws in `fallback`.
pub(super) fn paint_pixel_body_row(
    row: &BodyRow,
    at: &RowAt,
    theme: &stoat_state::theme::Theme,
    fallback: [u8; 3],
    pen: &mut Pen,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) {
    let spans: Vec<(&str, Style)> = row
        .spans
        .iter()
        .map(|(text, tone)| {
            let fg = theme.get(tone.scope()).fg;
            (text.as_str(), Style::default().fg(fg.unwrap_or_default()))
        })
        .collect();
    paint_pixel_spans(&spans, at, fallback, pen, buf, scene);
}

/// Draw the chars of `spans` that fit the room of `at` where it places them,
/// with no ink in force, as [`pixel_rows::emit_spans`] draws spans.
fn paint_pixel_spans(
    spans: &[(&str, Style)],
    at: &RowAt,
    fallback: [u8; 3],
    pen: &mut Pen,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) {
    pen.ink(None, scene);
    let shown = pixel_rows::clip_spans(spans, at.cells());
    pixel_rows::emit_spans(&shown, at.col, at.scale, at.anchor, fallback, buf, scene);
}

/// The style of the bar beside `block`'s body, or `None` for a block that
/// carries none.
///
/// The Stub of a Job takes the color of the Job's state, as
/// [`jobs::state_style`] gives it, a Stub takes `ui.statusline.run`, and a
/// failed block takes `ui.error`.
fn body_bar_style(block: &Cmd, theme: &stoat_state::theme::Theme) -> Option<Style> {
    if block.in_jobs {
        return Some(jobs::state_style(theme, jobs::state_of(block)));
    }
    if block.handoff.is_some() {
        return Some(theme.get(stoat_state::theme::scope::UI_STATUSLINE_RUN));
    }
    (block.finished && block.exit_status != Some(0))
        .then(|| theme.get(stoat_state::theme::scope::UI_ERROR))
}

/// The sixteenths of `m`'s cell height nearest `px` physical px.
fn high16(m: &RowMetrics, px: u32) -> u16 {
    let height = u32::from(m.cell[1].max(1));
    u16::try_from((px * 16 + height / 2) / height).unwrap_or(u16::MAX)
}

/// Draw the bar beside each body that carries one, the rule under each block,
/// and the rule over the prompt, across `inner`.
///
/// `rule_rows` holds the last row of each block on show, `body_bars` the
/// first row, the row count, and the style of each body bar on show, and
/// `prompt_row` the prompt's row.
///
/// A block's rule runs along its last row's bottom edge in `ui.run.rule`, and
/// a theme that leaves that unset draws none. A body bar is 4 sixteenths wide
/// at `inner`'s left edge in the foreground of its style: `ui.error` beside a
/// failed block's body, `ui.statusline.run` beside a Stub's, and the state
/// color of a Job beside the Stub of a Job. The prompt's rule runs along the
/// prompt row's top edge in `ui.run.prompt.rule`, or in `ui.divider` for a
/// theme that leaves that unset.
fn paint_stack_rules(
    buf: &mut Buffer,
    inner: Rect,
    rule_rows: &[u16],
    body_bars: &[(u16, u16, Style)],
    prompt_row: u16,
    theme: &stoat_state::theme::Theme,
    scene: &mut stoat_widgets::ApcScene,
) {
    let width = inner.width.saturating_mul(16);
    let bar = |y: i16, width: u16, height: u16, color: [u8; 3]| Bar {
        x: 0,
        y,
        width,
        height,
        color,
        radius: 0,
        corners: 0,
    };

    for &(row, count, style) in body_bars {
        let Some(color) = style_rgb(style.fg) else {
            continue;
        };
        let body = Rect::new(inner.x, row, inner.width, count);
        bar(0, 4, count.saturating_mul(16), color).render(body, buf, scene);
    }

    // The rules go after the bars, so a block's rule runs unbroken under the
    // bar beside its body, as the board's border does.
    let rule = theme
        .try_get(stoat_state::theme::scope::UI_RUN_RULE)
        .and_then(|style| style_rgb(style.fg));
    if let Some(color) = rule {
        for &row in rule_rows {
            bar(15, width, 1, color).render(Rect::new(inner.x, row, inner.width, 1), buf, scene);
        }
    }

    let prompt = theme
        .try_get(stoat_state::theme::scope::UI_RUN_PROMPT_RULE)
        .unwrap_or_else(|| theme.get(stoat_state::theme::scope::UI_DIVIDER));
    if let Some(color) = style_rgb(prompt.fg) {
        let row = Rect::new(inner.x, prompt_row, inner.width, 1);
        bar(0, width, 1, color).render(row, buf, scene);
    }
}

/// Draw a running Cmd's progress bar on the top two pixel rows of
/// `first_body_row`, the first row of its body, where no glyph reaches.
///
/// The track starts `x` sixteenths into the row and is `width` sixteenths wide,
/// in the `ui.divider` foreground, the color of a meter's track. The fill covers
/// `done` of `total` of it in the `ui.statusline.run` foreground. A plain
/// terminal draws neither.
#[allow(clippy::too_many_arguments)]
pub(super) fn paint_progress(
    first_body_row: Rect,
    x: u16,
    width: u16,
    done: u32,
    total: u32,
    theme: &stoat_state::theme::Theme,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) {
    if !scene.live() || total == 0 {
        return;
    }
    let fill = u16::try_from(u32::from(width) * done.min(total) / total).unwrap_or(width);
    let bars = [
        (width, stoat_state::theme::scope::UI_DIVIDER),
        (fill, stoat_state::theme::scope::UI_STATUSLINE_RUN),
    ];
    for (width, scope) in bars {
        let Some(color) = style_rgb(theme.get(scope).fg).filter(|_| width > 0) else {
            continue;
        };
        Bar {
            x: i16::try_from(x).unwrap_or(i16::MAX),
            y: 0,
            width,
            height: 2,
            color,
            radius: 0,
            corners: 0,
        }
        .render(first_body_row, buf, scene);
    }
}

/// The status that ends `cmd`'s header, as the parts it reads in order.
///
/// A Parsed Cmd's status leads with its Kind Chip in `ui.run.kind`, or in
/// `ui.key_label` for a theme that leaves that unset, which draws the label
/// with no box. A Cmd with no Kind Chip that a config command started leads
/// with that command's Source Tag in the tag's scope, when the theme sets the
/// scope. The other parts follow the lead.
///
/// A finished Cmd reads its mark, U+2713 in `ui.badge.complete` for an exit of
/// 0, and otherwise U+2717 in `ui.error`, with `exit N` after it when the
/// process gave a code. Its runtime follows in `ui.text.muted`, with the run
/// count after it from the second run on. A Cmd with matches reads their
/// count and U+00B7 before its runtime, such as `3 matches`. A Cmd without
/// both a start and an end reads its mark alone. A `cargo test` Cmd whose
/// report counts a failed test reads U+2717, that count, and `failed` as its
/// mark, and a build whose report counts an error reads U+2717 and its count
/// of errors, such as `1 error`.
///
/// A running Cmd reads U+25CF and the whole seconds it has run, as
/// [`Cmd::elapsed_secs`] holds them, in the foreground of
/// `ui.statusline.run`. A running Cmd whose report counts its progress reads
/// the done count over the total between the two, such as `2 / 4`, as
/// [`Cmd::progress`] gives them. The status-line scope can carry a
/// background, which a header leaves to the pane.
///
/// A Stub reads one part. It is U+25CF and `Terminal tab`, or `Agent tab` for
/// an agent's, in the foreground of `ui.statusline.run` while `terms` holds
/// the session of its tab, and `tab closed` in `ui.text.muted` once the
/// workspace dropped the session. An agent's session stays until its tab
/// closes.
///
/// The Stub of a Job, a Cmd [`Cmd::in_jobs`], reads its lead and one part in
/// the color of its state, as [`jobs::state_style`] gives it. The part is the
/// state's mark and `in Jobs`, then U+00B7 and the progress counts of a
/// running Cmd, or else the time that [`jobs::time_text`] reads.
pub fn status_parts(
    cmd: &Cmd,
    terms: &slotmap::SlotMap<TermId, TermSession>,
    theme: &stoat_state::theme::Theme,
) -> Vec<StatusPart> {
    if cmd.in_jobs {
        let state = jobs::state_of(cmd);
        let rest = match cmd.progress() {
            Some((done, total)) => format!("{done} / {total}"),
            None => jobs::time_text(cmd),
        };
        let mut parts: Vec<StatusPart> = lead_part(cmd.kind.chip(), cmd.source, theme)
            .into_iter()
            .collect();
        parts.push(StatusPart {
            text: format!("{} in Jobs \u{b7} {rest}", state.mark()),
            style: jobs::state_style(theme, state),
            chip: false,
        });
        return parts;
    }
    if let Some(handoff) = &cmd.handoff {
        let (text, style) = match terms.contains_key(handoff.term) {
            true => (
                match handoff.agent {
                    true => "\u{25cf} Agent tab",
                    false => "\u{25cf} Terminal tab",
                },
                Style {
                    fg: theme.get(stoat_state::theme::scope::UI_STATUSLINE_RUN).fg,
                    ..Style::default()
                },
            ),
            false => (
                "tab closed",
                theme.get(stoat_state::theme::scope::UI_TEXT_MUTED),
            ),
        };
        return vec![StatusPart {
            text: text.to_owned(),
            style,
            chip: false,
        }];
    }

    let mut parts: Vec<StatusPart> = lead_part(cmd.kind.chip(), cmd.source, theme)
        .into_iter()
        .collect();

    if !cmd.finished {
        let fg = theme.get(stoat_state::theme::scope::UI_STATUSLINE_RUN).fg;
        let elapsed = stoat_state::run::format_elapsed(cmd.elapsed_secs);
        let text = match cmd.progress() {
            Some((done, total)) => format!("\u{25cf} {done} / {total} \u{b7} {elapsed}"),
            None => format!("\u{25cf} {elapsed}"),
        };
        parts.push(StatusPart {
            text,
            style: Style {
                fg,
                ..Style::default()
            },
            chip: false,
        });
        return parts;
    }

    let failed = match &cmd.report {
        Some(CmdReport::Test(report)) => {
            let failed = report.totals().1;
            (failed > 0).then(|| format!("{failed} failed"))
        },
        Some(CmdReport::Build(report)) => (!report.errors.is_empty())
            .then(|| vterm::counted(report.errors.len(), "error", "errors")),
        None => None,
    };
    let (mark, mark_scope) = match (failed, cmd.exit_status) {
        (Some(failed), _) => (
            format!("\u{2717} {failed}"),
            stoat_state::theme::scope::UI_ERROR,
        ),
        (None, Some(0)) => (
            "\u{2713}".to_owned(),
            stoat_state::theme::scope::UI_BADGE_COMPLETE,
        ),
        (None, Some(code)) => (
            format!("\u{2717} exit {code}"),
            stoat_state::theme::scope::UI_ERROR,
        ),
        (None, None) => ("\u{2717}".to_owned(), stoat_state::theme::scope::UI_ERROR),
    };
    parts.push(StatusPart {
        text: mark,
        style: theme.get(mark_scope),
        chip: false,
    });

    if let Some((started, ended)) = cmd.started.zip(cmd.ended) {
        let runtime = stoat_state::run::format_runtime(ended.saturating_duration_since(started));
        let runtime = match cmd.finished_locations() {
            Some(locations) => {
                let matches = vterm::counted(locations.len(), "match", "matches");
                format!("{matches} \u{b7} {runtime}")
            },
            None => runtime,
        };
        let text = match cmd.run_count {
            0 | 1 => runtime,
            count => format!("{runtime} \u{b7} run {count}"),
        };
        parts.push(StatusPart {
            text,
            style: theme.get(stoat_state::theme::scope::UI_TEXT_MUTED),
            chip: false,
        });
    }
    parts
}

/// The tag that leads a status, the Kind Chip `chip`, else the Source Tag
/// `source`, or `None` for neither.
///
/// The chip draws in `ui.run.kind`, or in `ui.key_label` for a theme that
/// leaves that unset, which draws the label with no box. The Source Tag draws
/// in its scope, and only where the theme sets the scope. A Run Block's
/// header and the Run pane prompt lead with the same tag for the same line.
fn lead_part(
    chip: Option<&'static str>,
    source: Option<(&'static str, &'static str)>,
    theme: &stoat_state::theme::Theme,
) -> Option<StatusPart> {
    let kind_chip = chip.map(|label| StatusPart {
        text: label.to_owned(),
        style: theme
            .try_get(stoat_state::theme::scope::UI_RUN_KIND)
            .unwrap_or_else(|| theme.get(stoat_state::theme::scope::UI_KEY_LABEL)),
        chip: true,
    });
    kind_chip.or_else(|| {
        let (label, scope) = source?;
        theme.try_get(scope).map(|style| StatusPart {
            text: label.to_owned(),
            style,
            chip: true,
        })
    })
}

/// Paint row `row_idx` of `grid` at `y`, from `area.x` across as much of the
/// grid's width as `area` holds.
///
/// A row holds only the cells written to it. A selection also covers the
/// columns past them, so a row of a selected block paints full width. Those
/// columns show as reversed blanks.
///
/// A cell that the program left without a foreground takes the foreground of
/// `dim`, and a cell that the program colored keeps its color.
pub(super) fn paint_grid_row(
    buf: &mut Buffer,
    area: Rect,
    y: u16,
    grid: &VtermGrid,
    row_idx: usize,
    selection: Option<&GridSelection>,
    dim: Style,
) {
    let row = grid.row(row_idx);
    let w = (area.width as usize).min(grid.width() as usize);
    let cols = match selection {
        Some(_) => w,
        None => row.len().min(w),
    };
    let unwritten = StyledCell::default();
    let row_u16 = u16::try_from(row_idx).unwrap_or(u16::MAX);

    for col in 0..cols {
        let cell = row.get(col).unwrap_or(&unwritten);
        let col_u16 = u16::try_from(col).unwrap_or(u16::MAX);
        let selected = selection.is_some_and(|sel| sel.contains(col_u16, row_u16));
        let blank =
            cell.ch == ' ' && cell.fg.is_none() && cell.bg.is_none() && cell.modifiers.is_empty();
        if blank && !selected {
            continue;
        }
        let mut style = Style::default();
        if let Some(fg) = cell.fg.or(dim.fg) {
            style = style.fg(fg);
        }
        if let Some(bg) = cell.bg {
            style = style.bg(bg);
        }
        style = style.add_modifier(cell.modifiers);
        if selected {
            style = style.add_modifier(Modifier::REVERSED);
        }
        let x = area.x + col as u16;
        if x < area.x + area.width {
            buf[(x, y)].set_char(cell.ch).set_style(style);
        }
    }
}

/// Paint `row` into `area` span by span, cut at `area`'s right edge.
///
/// Each span draws in the foreground of its tone's scope alone, so a scope
/// that carries a background leaves the pane's showing.
pub(super) fn paint_body_row(
    buf: &mut Buffer,
    area: Rect,
    row: &BodyRow,
    theme: &stoat_state::theme::Theme,
) {
    let end = area.x.saturating_add(area.width);
    let mut x = area.x;
    for (text, tone) in &row.spans {
        let style = Style {
            fg: theme.get(tone.scope()).fg,
            ..Style::default()
        };
        write_str_clipped(buf, x, area.y, text, style, end);
        x = x.saturating_add(u16::try_from(text_width(text)).unwrap_or(u16::MAX));
    }
}

/// The block-local row offsets that fall inside `window`, for a block occupying
/// `base..base + span` of the pane's output rows.
///
/// Empty for a block wholly outside the window, which is what lets the caller
/// walk every block without materializing the rows between them.
fn window_offsets(base: usize, span: usize, window: &Range<usize>) -> Range<usize> {
    let first = window.start.saturating_sub(base);
    let last = window.end.saturating_sub(base).min(span);
    first..last.max(first)
}

/// The line drawn at `offset` within a block's span, where `content` is what
/// the block's body shows and `hint` the row the newest block carries.
///
/// The span is the prompt, then the body, then an error line if the block has
/// one, then the hint, so this and [`stoat_state::run::Cmd::rendered_line_span`],
/// with one row for a hint, describe the same rows and have to agree. `None`
/// for an offset past them, which the caller's window bounds already exclude.
fn block_line<'a>(
    block: &'a Cmd,
    content: Body<'a>,
    hint: Option<&'a BodyRow>,
    offset: usize,
) -> Option<OutputLine<'a>> {
    let Some(row) = offset.checked_sub(1) else {
        return Some(OutputLine::Prompt {
            cwd: &block.cwd,
            command: block.command.as_str(),
        });
    };
    if row < content.rows() {
        return Some(match content {
            Body::Grid(_) => OutputLine::GridRow(&block.grid, row, block.selection.as_ref()),
            Body::Report(rows) => OutputLine::Row(&rows[row]),
        });
    }

    block
        .error
        .as_deref()
        .map(OutputLine::Error)
        .into_iter()
        .chain(hint.map(OutputLine::Row))
        .nth(row - content.rows())
}

enum OutputLine<'a> {
    Prompt {
        cwd: &'a Path,
        command: &'a str,
    },
    GridRow(&'a VtermGrid, usize, Option<&'a GridSelection>),
    Error(&'a str),
    /// A row of the block's report, or the hint row after the newest block.
    Row(&'a BodyRow),
}

/// What a block's body shows, between its header and its error line.
#[derive(Clone, Copy)]
enum Body<'a> {
    /// This many rows of the block's grid.
    Grid(usize),
    /// The rows of the block's report.
    Report(&'a [BodyRow]),
}

impl Body<'_> {
    /// The rows that the body takes.
    fn rows(self) -> usize {
        match self {
            Body::Grid(rows) => rows,
            Body::Report(rows) => rows.len(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Body, Buffer, GridSelection, Modifier, OutputLine, Rect, RowMetrics, RunBox, StatusPart,
        Style, block_line, body_room, paint_grid_row, pixel_rows, status_parts, window_offsets,
    };
    use crate::render::test_fixture::render_run_pane::{
        block_with, finished, status, status_theme,
    };
    use ratatui::style::Color;
    use std::time::Duration;
    use stoat_state::{
        run::kind,
        theme::{Theme, scope},
    };

    /// The `(block, offset)` pairs the pane draws, built the obvious way: lay
    /// every block's rows out flat, then take the window out of the middle.
    fn flat_oracle(spans: &[usize], start: usize, visible: usize) -> Vec<(usize, usize)> {
        let rows: Vec<(usize, usize)> = spans
            .iter()
            .enumerate()
            .flat_map(|(block, span)| (0..*span).map(move |offset| (block, offset)))
            .collect();
        rows.into_iter().skip(start).take(visible).collect()
    }

    /// The same pairs, walked block by block the way the renderer does.
    fn walked(spans: &[usize], start: usize, visible: usize) -> Vec<(usize, usize)> {
        let window = start..start + visible;
        let mut base = 0;
        let mut rows = Vec::new();
        for (block, span) in spans.iter().enumerate() {
            rows.extend(window_offsets(base, *span, &window).map(|offset| (block, offset)));
            base += span;
        }
        rows
    }

    #[test]
    fn the_walked_window_matches_a_flat_layout_of_the_same_blocks() {
        let spans = [3, 1, 40, 2, 7, 1, 12];
        let total: usize = spans.iter().sum();

        for start in 0..=total {
            for visible in [0, 1, 5, 24, total] {
                assert_eq!(
                    walked(&spans, start, visible),
                    flat_oracle(&spans, start, visible),
                    "window {start}..{} over {spans:?}",
                    start + visible
                );
            }
        }
    }

    /// Names the line without needing the block it borrows from.
    fn tag(line: Option<OutputLine<'_>>) -> String {
        match line {
            None => "none".to_owned(),
            Some(OutputLine::Prompt { .. }) => "prompt".to_owned(),
            Some(OutputLine::GridRow(_, row, _)) => format!("grid{row}"),
            Some(OutputLine::Error(_)) => "error".to_owned(),
            Some(OutputLine::Row(row)) => row.text(),
        }
    }

    #[test]
    fn a_blocks_span_reads_prompt_then_grid_rows_then_its_error() {
        let block = block_with("a\r\nb\r\nc", Some("boom"));
        let grid_rows = block.grid.rendered_line_count();
        let span = block.rendered_line_span();

        let lines: Vec<String> = (0..span)
            .map(|offset| tag(block_line(&block, Body::Grid(grid_rows), None, offset)))
            .collect();

        assert_eq!(
            lines,
            ["prompt", "grid0", "grid1", "grid2", "error"],
            "each offset maps to its own row, the grid starting one past the prompt"
        );
    }

    #[test]
    fn a_block_without_an_error_ends_at_its_last_grid_row() {
        let block = block_with("a\r\nb", None);
        let grid_rows = block.grid.rendered_line_count();
        let span = block.rendered_line_span();

        let lines: Vec<String> = (0..span)
            .map(|offset| tag(block_line(&block, Body::Grid(grid_rows), None, offset)))
            .collect();

        assert_eq!(
            lines,
            ["prompt", "grid0", "grid1"],
            "the span stops at the grid when there is no error line to follow it"
        );
    }

    #[test]
    fn a_selection_past_a_rows_content_paints_reversed_blanks() {
        let block = block_with("ab", None);
        let selection = GridSelection {
            anchor: (0, 0),
            head: (5, 0),
        };
        let area = Rect::new(0, 0, 20, 1);
        let mut buf = Buffer::empty(area);
        paint_grid_row(
            &mut buf,
            area,
            0,
            &block.grid,
            0,
            Some(&selection),
            Style::default(),
        );

        let reversed: Vec<u16> = (0..20)
            .filter(|&x| buf[(x, 0)].modifier.contains(Modifier::REVERSED))
            .collect();
        assert_eq!(
            reversed,
            [0, 1, 2, 3, 4, 5],
            "the selection reaches past the two written cells"
        );
    }

    /// A Cmd that starts on a stack gets the columns of its body lines, so a
    /// line has to have room for them all at any size of cell, pane, and text.
    #[test]
    fn a_body_line_has_room_for_a_full_row() {
        let short: Vec<(u16, u16, u16)> = (6..=24)
            .flat_map(|cell| (20..=200).map(move |width| (cell, width)))
            .flat_map(|(cell, width)| [208, 232, 256].map(|scale| (cell, width, scale)))
            .filter(|&(cell, width, scale)| {
                let metrics = RowMetrics {
                    cell: [cell, 2 * cell],
                    scale: 1.0,
                };
                let b = RunBox::of(metrics, scale, Rect::new(0, 0, width, 24), [0; 4]);
                pixel_rows::cells_within(body_room(&b), scale) < usize::from(b.columns())
            })
            .collect();
        assert_eq!(short, Vec::new());
    }

    #[test]
    fn a_block_outside_the_window_contributes_nothing() {
        let window = 10..20;
        assert_eq!(
            [
                window_offsets(0, 5, &window).count(),
                window_offsets(30, 5, &window).count(),
                window_offsets(8, 5, &window).count(),
            ],
            [0, 0, 3],
            "a block before or after the window is skipped, one straddling it is clipped"
        );
    }

    #[test]
    fn a_failed_header_reads_its_exit_code() {
        let theme = status_theme();
        let error = theme.get(scope::UI_ERROR).fg;
        let marks = [Some(5), None]
            .map(|exit| status(&finished(exit, Duration::ZERO, 1), &theme).remove(0));

        assert_eq!(
            marks,
            [
                ("\u{2717} exit 5".to_owned(), error),
                ("\u{2717}".to_owned(), error)
            ],
        );
    }

    #[test]
    fn a_later_run_names_its_count() {
        let cmd = finished(Some(0), Duration::from_secs(151), 3);
        let texts: Vec<String> = status(&cmd, &status_theme())
            .into_iter()
            .map(|(text, _)| text)
            .collect();

        assert_eq!(texts, ["\u{2713}", "2:31 \u{b7} run 3"]);
    }

    /// A running Cmd reads U+25CF and the whole seconds that the last tick
    /// wrote, in the run color.
    #[test]
    fn a_running_header_reads_its_elapsed_time() {
        let mut cmd = finished(None, Duration::from_secs(1), 1);
        cmd.finished = false;
        cmd.ended = None;
        cmd.elapsed_secs = 21;
        let theme = status_theme();

        assert_eq!(
            status(&cmd, &theme),
            [(
                "\u{25cf} 0:21".to_owned(),
                theme.get(scope::UI_STATUSLINE_RUN).fg
            )],
        );
    }

    /// A Parsed Cmd's status leads with its Kind Chip in the `ui.run.kind`
    /// colors, before its mark and its runtime. A theme that leaves the scope
    /// unset gives the chip the `ui.key_label` foreground and no background, so
    /// the chip draws as a label with no box.
    #[test]
    fn a_parsed_header_leads_its_status_with_the_kind_chip() {
        let (config, _) = stoat_config::parse(stoat_state::app::DEFAULT_KEYMAP);
        let config = config.expect("the shipped config parses");
        let shipped =
            |name: &str| Theme::from_config(&config, name).expect("the shipped theme builds");
        let (ermine, dark) = (shipped("ermine_night"), shipped("default_dark"));
        let mut cmd = finished(Some(0), Duration::ZERO, 1);
        cmd.kind = kind::run_kind("cargo test");

        let terms = slotmap::SlotMap::with_key();
        let ermine_parts = status_parts(&cmd, &terms, &ermine);
        let dark_parts = status_parts(&cmd, &terms, &dark);
        let texts: Vec<_> = ermine_parts
            .iter()
            .map(|part| (part.text.as_str(), part.chip))
            .collect();
        let chip_colors = |parts: &[StatusPart]| (parts[0].style.fg, parts[0].style.bg);
        assert_eq!(
            (texts, chip_colors(&ermine_parts), chip_colors(&dark_parts)),
            (
                vec![("cargo test", true), ("\u{2713}", false), ("0ms", false)],
                (
                    Some(Color::Rgb(0x6c, 0xc7, 0xd6)),
                    Some(Color::Rgb(0x1b, 0x2a, 0x2d))
                ),
                (dark.get(scope::UI_KEY_LABEL).fg, None),
            ),
        );
    }
}
