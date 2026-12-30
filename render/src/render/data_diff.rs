//! The paint of a data diff, at the board's pixel sizes on a terminal that
//! draws pixel rows and in cells on every other.
//!
//! A Table Diff lays a table file's two versions side by side on the diff
//! view's divider, the base on the left and the working text on the right,
//! one row per row pair. Over the pairs stand a strip that counts the changes
//! and shows the file's path, and the header of the columns. Where the columns
//! pass the halves' ends, both halves scroll sideways to the cursor's column.
//!
//! A Structured Diff lays a JSON, RON, or YAML file's two texts side by side
//! the same way, one row per row of their aligned lines, under the same strip
//! and no header. Each run of unchanged rows folds into one hatched row that
//! counts what it hides. A line's tokens draw in the colors the Structured
//! Text editor gives them.

use crate::render::{
    FrameCtx, TypeScale, editor,
    paint::{self, dim_rgb, style_rgb},
    pane,
    pixel_rows::{self, Placer, RowMetrics},
    review, table_view, text,
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::StatefulWidget,
};
use std::{
    borrow::Cow,
    iter,
    ops::{Range, Sub},
    path::Path,
};
use stoat_state::{
    buffer_registry::BufferRegistry,
    data_diff::{
        DataDiffBody, DataDiffState, Fold, KEY_TAG, RowKind, Shown, Side, TOUCHED_MARK, TableSides,
        TreeRow, TreeSides,
    },
    display_map::DEFAULT_TAB_SIZE,
    file_tag,
    kit::{
        diff::{
            table::{RowPair, TableDiff},
            tree::TreeDiff,
        },
        doc::{Doc, token::TokenKind},
    },
    paths, structured,
    theme::{PanelRole, Theme, TypeRole, scope},
};
use stoat_widgets::{
    ApcScene,
    bar::Bar,
    text_run::{self, TextRun},
};
use stoatty_protocol::command::panel::{CORNER_TOP_LEFT, CORNER_TOP_RIGHT};

/// The mark a pair's lead draws on a half that differs from the other.
const LANE_MARK: char = '\u{258c}';

const DIVIDER: char = '\u{2502}';

/// The fewest cells a record's ordinal takes in a pair's lead.
const ORDINAL_MIN: u16 = 3;

/// The fewest cells a line number takes in a Structured Diff's half.
const LINE_NUMBER_MIN: u16 = 4;

/// The rows over the pairs, the strip and the header.
const HEAD_ROWS: u16 = 2;

/// The board px of a pixel Table Diff's strip, over the 1 px rule that parts
/// it from the header.
const STRIP_PX: u32 = 24;

/// The board px from the strip's top to its text line's, which centers the line
/// in the strip.
const STRIP_TEXT_PX: u32 = (STRIP_PX - ROW_PX) / 2;

/// The board px from the Island's top to the header's, past the strip and its
/// rule.
const HEADER_TOP_PX: u32 = STRIP_PX + 1;

/// The board px of the header, over the 1 px rule that parts it from the row
/// pairs.
const HEADER_PX: u32 = 20;

/// The board px from the Island's top to the first row pair's, past the
/// header's rule and the 2 px the body pads its top with.
const BODY_TOP_PX: u32 = HEADER_TOP_PX + HEADER_PX + 1 + 2;

/// The board px from the Island's top to a Structured Diff's first row, past
/// the strip's rule and the 4 px the body pads its top with.
const TREE_BODY_TOP_PX: u32 = STRIP_PX + 1 + 4;

/// The board px of a row pair, which is also the line every text of the
/// surface sets in.
const ROW_PX: u32 = 18;

/// The board px from a half's left to a Table Diff's first column or a
/// Structured Diff's rule, past the lane bar, the record's ordinal or the
/// line's number, and the pad after it.
const LEAD_PX: u32 = 45;

/// The board px from a half's left to a Structured Diff line's text, past the
/// 1 px rule and the 8 px after it.
const TEXT_LEFT_PX: u32 = LEAD_PX + 1 + 8;

/// The board px from a half's left to the words of a Structured Diff's closed
/// fold.
const FOLD_TEXT_PX: u32 = 60;

/// The board px from a half's left to its lane bar.
const LANE_LEFT_PX: u32 = 4;

const LANE_WIDTH_PX: u32 = 3;

/// The board px from a half's left to the end of a record's ordinal or a
/// line's number, which stands flush right in the 30 px after the lane bar.
const ORDINAL_END_PX: u32 = 37;

/// The board px a column pads its text with on each side, which a changed
/// cell's fill covers too.
const CELL_PAD_PX: u32 = 4;

/// The board px between the strip's runs and the divider or the Island's
/// side.
const STRIP_PAD_PX: u32 = 10;

/// The board px between two of the strip's runs.
const STRIP_GAP_PX: u32 = 8;

/// The board px the key chip's box pads its name with on each side.
const CHIP_PAD_PX: u32 = 6;

/// The board px of the key chip's box, which centers in the strip.
const CHIP_PX: u32 = 16;

/// The corner radius of the key chip's box, in logical px.
const CHIP_RADIUS: u8 = 4;

/// The board px between a header name and the key tag or the touched mark
/// after it.
const MARK_GAP_PX: u32 = 3;

/// The corner radius of a changed cell's fill, in logical px.
const CHANGED_RADIUS: u8 = 2;

/// Every kind of token a document marks, each of which [`TokenStyles`]
/// resolves a style for.
const TOKEN_KINDS: [TokenKind; 12] = [
    TokenKind::Key,
    TokenKind::KeyQuote,
    TokenKind::String,
    TokenKind::StringQuote,
    TokenKind::Escape,
    TokenKind::Number,
    TokenKind::Literal,
    TokenKind::Punct,
    TokenKind::TypeName,
    TokenKind::FieldName,
    TokenKind::Comment,
    TokenKind::Error,
];

/// Where a Table Diff draws its halves across its area, in cells or in the
/// pixel form's board px.
enum Halves<T> {
    /// The base half left of the divider and the working half right of it.
    Wide {
        base: Range<T>,
        divider: T,
        working: Range<T>,
    },
    /// One column, for an area too narrow for two halves.
    Narrow(Range<T>),
}

impl<T: Copy + Sub<Output = T>> Halves<T> {
    /// The width of the narrower half, or of the one column.
    ///
    /// The divider leaves the working half as wide as the base half or one
    /// wider, so this is the base half's. What fits it fits both.
    fn width(&self) -> T {
        let (Halves::Wide { base: xs, .. } | Halves::Narrow(xs)) = self;
        xs.end - xs.start
    }
}

/// What each half of a Table Diff paints from.
struct Grid<'a> {
    sides: &'a TableSides,
    /// The cells before the first column, which hold the lane mark, the
    /// record's ordinal, and a space.
    lead: u16,
    /// The first column each half shows, right after the lead.
    first: usize,
    /// The row pair and the column of the cursor's cell, in a focused pane.
    cursor: Option<(usize, usize)>,
    theme: &'a Theme,
}

/// What each half of a Structured Diff paints from.
struct TreeGrid<'a> {
    sides: &'a TreeSides,
    /// The entries the body shows, as [`DataDiffState::shown`] answers them.
    shown: &'a [Shown],
    /// The cells a line number takes, flush right between the lane mark and
    /// the rule.
    number: u16,
    /// The shown entry of the cursor, in a focused pane.
    cursor: Option<usize>,
    styles: TokenStyles,
    theme: &'a Theme,
}

/// What each half of a pixel Structured Diff paints from.
struct PxTreeGrid<'a> {
    sides: &'a TreeSides,
    /// The shown entry of the cursor, in a focused pane.
    cursor: Option<usize>,
    styles: TokenStyles,
}

/// The styles a Structured Diff draws its texts' tokens in, the ones the
/// Structured Text editor colors a file's tokens in.
///
/// A paint resolves them once, since resolving a kind's scope walks the
/// theme's table. Each style keeps no background, so a row's fill and a tint
/// stay under the text. A kind the theme gives no color draws in `ui.text`.
struct TokenStyles {
    /// The style of the blanks between tokens.
    plain: Style,
    kinds: [(TokenKind, Style); TOKEN_KINDS.len()],
}

impl TokenStyles {
    fn new(theme: &Theme) -> Self {
        let plain = fg_only(theme.get(scope::UI_TEXT));
        let kinds = TOKEN_KINDS.map(|kind| {
            let style = fg_only(theme.get(&structured::token_scope(kind)));
            (kind, plain.patch(style))
        });
        TokenStyles { plain, kinds }
    }

    /// The style of a token of `kind`, or of the blanks between tokens for
    /// `None`.
    fn get(&self, kind: Option<TokenKind>) -> Style {
        kind.and_then(|kind| self.kinds.iter().find(|(held, _)| *held == kind))
            .map_or(self.plain, |&(_, style)| style)
    }
}

/// A run of one line of a Structured Diff's side that draws in one style.
///
/// A run stands wholly inside one token or between two, and wholly inside a
/// tint or out of every one.
struct LineRun<'a> {
    /// The run's text, with each tab run out to its stop in blanks.
    text: Cow<'a, str>,
    /// The columns the run takes, counted from the line's start in cells for
    /// a cell row and in advances for a pixel row.
    columns: Range<usize>,
    /// The bytes of the side's text that the run shows.
    bytes: Range<usize>,
    style: Style,
}

/// What each half of a pixel Table Diff paints from.
struct PxGrid<'a> {
    sides: &'a TableSides,
    /// The columns the halves show, in the diff's order.
    columns: Vec<PxColumn>,
    /// The row pair and the column of the cursor's cell, in a focused pane.
    cursor: Option<(usize, usize)>,
}

/// A column a pixel Table Diff shows, in board px from the left of either
/// half, so a pair's two halves keep their columns aligned.
struct PxColumn {
    /// The column's index into [`TableDiff::columns`].
    index: usize,
    /// The px from the half's left to the column's box, whose pads hold its
    /// text in.
    left: u32,
    width: u32,
    /// The chars its box holds, fewer than the column's width in
    /// [`TableSides::widths`] where the half cuts it.
    chars: u16,
    /// Whether the column's text stands flush right, as a numeric column's
    /// does.
    right_aligned: bool,
}

/// The Island over a Table Diff's pane, which the pixel form draws on.
///
/// Each method places a box or a text in logical board px from the Island's
/// top-left corner, so the board's sizes read as written at any cell. The
/// Island can reach past the pane's cells, so a box can start left of the
/// area or above it. A pane that keeps a minimap strip ends the surface at
/// the strip's left edge, short of the Island's right side.
///
/// No cell stands under the surface for [`pane::dim_pane`] to fade, so each
/// color fades toward the theme background by the pane's fade as it goes out.
struct Surface<'a> {
    metrics: RowMetrics,
    area: Rect,
    /// The physical px from the area's top-left corner to the Island's,
    /// across then down.
    origin: [i64; 2],
    /// The Island's width and height in logical px.
    size: [u32; 2],
    theme: &'a Theme,
    placer: Placer,
    /// The fraction each color blends toward `bg`.
    fade: f32,
    /// The theme background the colors fade toward, where it has an RGB value.
    bg: Option<[u8; 3]>,
    buf: &'a mut Buffer,
    scene: &'a mut ApcScene,
}

impl<'a> Surface<'a> {
    /// The surface over `area` whose sides stand `reach` physical px outside
    /// it, top, right, bottom, then left, faded as a pane that is `focused` or
    /// not fades this frame.
    fn new(
        metrics: RowMetrics,
        area: Rect,
        reach: [i32; 4],
        focused: bool,
        frame: FrameCtx<'a>,
        buf: &'a mut Buffer,
        scene: &'a mut ApcScene,
    ) -> Self {
        let theme = frame.theme;
        let [top, right, bottom, left] = reach.map(i64::from);
        let [cell_width, cell_height] = metrics.cell.map(i64::from);
        let logical = |physical: i64| (physical.max(0) as f32 / metrics.scale).round() as u32;
        Surface {
            metrics,
            area,
            origin: [-left, -top],
            size: [
                logical(i64::from(area.width) * cell_width + left + right),
                logical(i64::from(area.height) * cell_height + top + bottom),
            ],
            theme,
            placer: Placer::default(),
            fade: frame.pane_dim(focused),
            bg: style_rgb(theme.get(scope::UI_BACKGROUND).bg),
            buf,
            scene,
        }
    }

    /// The count of rows that fit whole in the Island under a body whose
    /// first row stands `top` px into it.
    fn body_rows(&self, top: u32) -> u16 {
        let rows = self.size[1].saturating_sub(top) / ROW_PX;
        u16::try_from(rows).unwrap_or(u16::MAX)
    }

    /// Fill the box `size` px wide and tall from `at` in `color`, with the
    /// `corners` of [`Bar::corners`] rounded at `radius` logical px.
    fn fill(&mut self, at: [u32; 2], size: [u32; 2], color: [u8; 3], radius: u8, corners: u8) {
        if let Some((line, bar)) = self.bar(at, size, color, radius, corners) {
            bar.render(line, self.buf, self.scene);
        }
    }

    /// Stripe the box `size` px wide and tall from `at` as an absent half in
    /// `style`, lines of its foreground over its background.
    ///
    /// A style short of either color fills the box solid in the one it has, as
    /// a plain terminal fills an absent half's cells.
    fn hatch(&mut self, at: [u32; 2], size: [u32; 2], style: Style) {
        let (fill, lines) = (style_rgb(style.bg), style_rgb(style.fg));
        let Some((fill, lines)) = fill.zip(lines) else {
            if let Some(color) = lines.or(fill) {
                self.fill(at, size, color, 0, 0);
            }
            return;
        };

        let lines = self.faded(lines);
        if let Some((line, bar)) = self.bar(at, size, fill, 0, 0) {
            bar.render_hatched(lines, line, self.scene);
        }
    }

    /// Draw `spans` from `at` at the size of `role`, on a line whose top stands
    /// at `at`'s, and answer the px they advance.
    fn text<S: AsRef<str>>(&mut self, at: [u32; 2], spans: &[(S, Style)], role: TypeRole) -> u32 {
        let col = self.cols(self.x(at[0]));
        self.emit(col, at[1], spans, role);
        self.advance(span_chars(spans), role)
    }

    /// Draw `spans` as [`Self::text`] does, ending at `end` rather than
    /// starting there.
    fn text_right<S: AsRef<str>>(&mut self, end: [u32; 2], spans: &[(S, Style)], role: TypeRole) {
        let scale = self.theme.type_scale(role);
        let advance = text_run::advance_sixteenths(span_chars(spans), scale);
        let col = self.cols(self.x(end[0])) - i64::from(advance);
        self.emit(col, end[1], spans, role);
    }

    /// Draw `number` in `style` at the Small size, ending at `end`.
    ///
    /// One that would pass the pane's cells is left out, since a number cut
    /// short reads as another one. One longer than the room before `end` starts
    /// at the area's left and passes `end`.
    fn number(&mut self, end: [u32; 2], number: &str, style: Style) {
        let scale = self.theme.type_scale(TypeRole::Small);
        let advance = i64::from(text_run::advance_sixteenths(number.len(), scale));
        let col = (self.cols(self.x(end[0])) - advance).max(0);
        if self.holds(col + advance) {
            self.emit(col, end[1], &[(number, style)], TypeRole::Small);
        }
    }

    /// The px that `chars` chars advance at the size of `role`.
    fn advance(&self, chars: usize, role: TypeRole) -> u32 {
        let per_char = u64::from(self.theme.type_scale(role)) * u64::from(self.metrics.cell[0]);
        let physical = (chars as u64 * per_char + 128) / 256;
        (physical as f32 / self.metrics.scale).round() as u32
    }

    /// The px of a Table Diff's column whose box holds `chars` chars, a Ui
    /// advance for each and a pad each side.
    fn column_px(&self, chars: u16) -> u32 {
        self.advance(usize::from(chars), TypeRole::Ui) + 2 * CELL_PAD_PX
    }

    /// The most chars whose advance at the size of `role` fits in `room` px.
    fn chars_in(&self, room: u32, role: TypeRole) -> usize {
        let per_char = u64::from(self.theme.type_scale(role)) * u64::from(self.metrics.cell[0]);
        let room = u64::try_from(self.px(room)).unwrap_or(0);
        usize::try_from(room * 256 / per_char.max(1)).unwrap_or(usize::MAX)
    }

    /// Return the scene to the nudge the surface started under, for the
    /// decorations drawn after it.
    fn end(mut self) {
        self.placer.end(self.scene);
    }

    /// The bar that fills the box `size` px wide and tall from `at`, with the
    /// line it anchors on, or `None` for a box with no sixteenth to fill.
    fn bar(
        &mut self,
        at: [u32; 2],
        size: [u32; 2],
        color: [u8; 3],
        radius: u8,
        corners: u8,
    ) -> Option<(Rect, Bar)> {
        let left = self.cols(self.x(at[0]));
        let width = u16::try_from(self.cols(self.x(at[0] + size[0])) - left).unwrap_or(0);
        let height = u32::try_from(self.px(size[1])).unwrap_or(0);
        let height = self.metrics.px_rows16(height);
        if width == 0 || height == 0 {
            return None;
        }

        let bar = Bar {
            x: i16::try_from(left).unwrap_or(i16::MAX),
            y: 0,
            width,
            height,
            color: self.faded(color),
            radius,
            corners,
        };
        Some((self.line(at[1]), bar))
    }

    /// Draw `spans` from `col` sixteenths of a cell past the area's left, on
    /// the line whose top stands at `y`.
    ///
    /// Each span goes out at the advance of the chars before it, in its color
    /// faded, so the whole line keeps one advance.
    fn emit<S: AsRef<str>>(&mut self, col: i64, y: u32, spans: &[(S, Style)], role: TypeRole) {
        let scale = self.theme.type_scale(role);
        let anchor = self.line(y);
        let text_fg = style_rgb(self.theme.get(scope::UI_TEXT).fg).unwrap_or([0xff; 3]);
        let fallback = self.faded(text_fg);
        let col = u16::try_from(col.max(0)).unwrap_or(u16::MAX);

        let mut chars = 0;
        for (text, style) in spans {
            let text = text.as_ref();
            let fg = style_rgb(style.fg).map(|rgb| {
                let [r, g, b] = self.faded(rgb);
                Color::Rgb(r, g, b)
            });
            let start = col.saturating_add(text_run::advance_sixteenths(chars, scale));
            let span = [(text, Style { fg, ..*style })];
            pixel_rows::emit_spans(&span, start, scale, anchor, fallback, self.buf, self.scene);
            chars += text.chars().count();
        }
    }

    /// The one-row rect that a line whose top stands `y` px into the Island
    /// anchors on, under the nudge that sets its top there.
    fn line(&mut self, y: u32) -> Rect {
        let y = self.origin[1] + self.px(y);
        self.placer
            .line_signed(&self.metrics, self.area, y, self.scene)
    }

    /// The physical px from the area's left to the px `x` into the Island.
    fn x(&self, x: u32) -> i64 {
        self.origin[0] + self.px(x)
    }

    /// Whether what ends `col` sixteenths of a cell past the area's left ends
    /// inside the pane's cells, which the Island's right side can stand past.
    fn holds(&self, col: i64) -> bool {
        col <= i64::from(self.area.width) * 16
    }

    /// The physical px of `logical` board px.
    fn px(&self, logical: u32) -> i64 {
        i64::from(self.metrics.px(u16::try_from(logical).unwrap_or(u16::MAX)))
    }

    /// The sixteenths of a cell's width nearest `physical` px, a half rounded
    /// up on either side of the area's left.
    fn cols(&self, physical: i64) -> i64 {
        let width = i64::from(self.metrics.cell[0].max(1));
        (physical * 16 + width / 2).div_euclid(width)
    }

    /// `rgb` faded toward the theme background by the pane's fade.
    fn faded(&self, rgb: [u8; 3]) -> [u8; 3] {
        self.bg.map_or(rgb, |bg| dim_rgb(rgb, bg, self.fade))
    }
}

/// How the two records of a row pair relate.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PairKind {
    Same,
    Changed,
    Removed,
    Added,
}

/// Paint data diff `state` over `area`.
///
/// An area at least [`review::DIFF_TWO_COLUMN_MIN`] wide draws each row's
/// base half left of the divider and its working half right of it. A narrower
/// one draws one column of working halves, with a removed row's base half in
/// its place, so a resize keeps the same view under the cursor. The cursor's
/// cell, or a Structured Diff's cursor row's line numbers, show while the
/// pane is `focused`.
///
/// With the per-pane minimap on, an area wide enough for a strip keeps the
/// strip's columns at its right edge blank for the terminal to draw, and the
/// diff takes the rest. The strip's rect goes in
/// [`DataDiffState::minimap_rect`].
///
/// A terminal that draws a table's pixel surface, as
/// [`table_view::pixel_metrics`] reads it, takes a Table Diff at the TableDiff
/// board's pixel sizes and a Structured Diff at the StructDiff board's, on the
/// pane's Island and no cell. Every other terminal takes either in cells.
///
/// Records the count of rows the body has room for in
/// [`DataDiffState::viewport`], and moves [`DataDiffState::first_column`] to
/// where a Table Diff shows the cursor's column.
pub(crate) fn render(
    area: Rect,
    focused: bool,
    buffers: &BufferRegistry,
    state: &mut DataDiffState,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let (inner, strip) = editor::split_minimap_strip(area, frame.minimap_enabled);
    state.minimap_rect = strip;
    let Some(metrics) = table_view::pixel_metrics(frame, scene) else {
        paint_cells(inner, focused, buffers, state, frame, buf, scene);
        return;
    };

    // The strip stands inside the Island, so the surface ends where it starts.
    let mut reach = pane::island_reach(area, frame, metrics);
    if strip.is_some() {
        reach[1] = 0;
    }
    let mut surface = Surface::new(metrics, inner, reach, focused, frame, buf, scene);
    let body_top = match state.format.structured() {
        true => TREE_BODY_TOP_PX,
        false => BODY_TOP_PX,
    };
    state.viewport = surface.body_rows(body_top);
    if inner.width > 0 && inner.height > 0 {
        let wide = review::diff_divider_x(inner).is_some();
        match &state.body {
            DataDiffBody::Table(sides) => {
                let path = path_runs(buffers.path_for(state.buffer), &state.name, frame);
                let halves = px_halves(&surface, wide);
                let room = halves.width().saturating_sub(LEAD_PX);
                state.first_column =
                    sides.first_shown(state.first_column, state.cursor.1, room, |chars| {
                        surface.column_px(chars)
                    });
                let grid = PxGrid {
                    sides,
                    columns: px_columns(&surface, sides, state.first_column, room),
                    cursor: focused.then_some(state.cursor),
                };
                paint_table_px(&mut surface, &grid, &halves, &path, state.scroll);
            },
            DataDiffBody::Tree(sides) => {
                let path = path_runs(buffers.path_for(state.buffer), &state.name, frame);
                let cursor = focused.then_some(state.cursor.0);
                let shown = state.shown();
                paint_tree_px(
                    &mut surface,
                    sides,
                    shown,
                    &path,
                    wide,
                    cursor,
                    state.scroll,
                );
            },
            DataDiffBody::Pending => paint_message_px(&mut surface, "reading the diff"),
            DataDiffBody::Failed(reason) => paint_message_px(&mut surface, reason),
        }
    }
    surface.end();
}

/// Paint data diff `state` over `area` in cells, as [`render`] lays it out.
///
/// The first row is the strip. A Table Diff's second row is its header, and
/// each row below it one row pair from the state's scroll on. Each row under a
/// Structured Diff's strip shows one row of its lines from the scroll on.
fn paint_cells(
    area: Rect,
    focused: bool,
    buffers: &BufferRegistry,
    state: &mut DataDiffState,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let head_rows = match state.body {
        DataDiffBody::Tree(_) => 1,
        _ => HEAD_ROWS,
    };
    state.viewport = area.height.saturating_sub(head_rows);
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = frame.theme;
    let strip = Rect { height: 1, ..area };
    table_view::fill(
        buf,
        strip.left()..strip.right(),
        strip.y,
        theme.get(scope::UI_TABLE_HEADER).bg,
    );

    let halves = halves(area);
    let path = path_runs(buffers.path_for(state.buffer), &state.name, frame);
    let rows = Rect {
        y: area.y + 1,
        height: area.height - 1,
        ..area
    };
    match &state.body {
        DataDiffBody::Table(sides) => {
            let counts = count_runs(&sides.diff, theme);
            let keyed = sides.diff.key.is_some();
            paint_strip(strip, &halves, &counts, keyed, &path, buf);
            let lead = ordinal_width(sides) + 2;
            // Each column takes the blank cell after it, and the last one may
            // have that cell past the half's end.
            let room = u32::from(halves.width().saturating_sub(lead)) + 1;
            state.first_column =
                sides.first_shown(state.first_column, state.cursor.1, room, |cells| {
                    u32::from(cells) + 1
                });
            let grid = Grid {
                sides,
                lead,
                first: state.first_column,
                cursor: focused.then_some(state.cursor),
                theme,
            };
            paint_table_rows(&grid, &halves, rows, state.scroll, buf, scene);
        },
        DataDiffBody::Tree(sides) => {
            let counts = tree_count_runs(&sides.diff, theme);
            let keyed = !sides.diff.array_keys.is_empty();
            paint_strip(strip, &halves, &counts, keyed, &path, buf);
            let grid = TreeGrid {
                sides,
                shown: state.shown(),
                number: line_number_width(sides),
                cursor: focused.then_some(state.cursor.0),
                styles: TokenStyles::new(theme),
                theme,
            };
            paint_tree_rows(&grid, &halves, rows, state.scroll, buf, scene);
        },
        DataDiffBody::Pending => {
            paint_message(strip, "reading the diff", theme, buf);
            return;
        },
        DataDiffBody::Failed(reason) => {
            paint_message(strip, reason, theme, buf);
            return;
        },
    }

    if let Halves::Wide { divider, .. } = halves {
        let style = fg_only(theme.get(scope::UI_BORDER_INACTIVE));
        for y in area.top()..area.bottom() {
            text::write_cell(buf, divider, y, DIVIDER, style);
        }
    }
}

/// Paint a Table Diff's header on the first row of `rows`, and in each row
/// below it one row pair from `scroll` on, each across `halves`.
fn paint_table_rows(
    grid: &Grid<'_>,
    halves: &Halves<u16>,
    rows: Rect,
    scroll: usize,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    if rows.height > 0 {
        let y = rows.y;
        match halves {
            Halves::Wide { base, working, .. } => {
                paint_header(grid, half_row(base, y), buf);
                paint_header(grid, half_row(working, y), buf);
            },
            Halves::Narrow(xs) => paint_header(grid, half_row(xs, y), buf),
        }
    }

    let pairs = grid.sides.diff.rows.iter().enumerate().skip(scroll);
    for (y, (index, pair)) in (rows.y + 1..rows.bottom()).zip(pairs) {
        match halves {
            Halves::Wide { base, working, .. } => {
                paint_half(grid, Side::Base, half_row(base, y), index, pair, buf, scene);
                paint_half(
                    grid,
                    Side::Working,
                    half_row(working, y),
                    index,
                    pair,
                    buf,
                    scene,
                );
            },
            Halves::Narrow(xs) => {
                let side = match pair.working {
                    Some(_) => Side::Working,
                    None => Side::Base,
                };
                paint_half(grid, side, half_row(xs, y), index, pair, buf, scene);
            },
        }
    }
}

/// Paint one of a Structured Diff's shown entries in each row of `rows`, from
/// entry `scroll` on, across `halves`.
///
/// One column draws a row's working line, or its base line where the row has
/// no working line, and a closed fold's working half.
fn paint_tree_rows(
    grid: &TreeGrid<'_>,
    halves: &Halves<u16>,
    rows: Rect,
    scroll: usize,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let entries = grid.shown.iter().enumerate().skip(scroll);
    for (y, (index, &entry)) in (rows.top()..rows.bottom()).zip(entries) {
        let mut paint = |side: Side, xs: &Range<u16>| {
            let cells = half_row(xs, y);
            match entry {
                Shown::Row(row) => {
                    if let Some(row) = grid.sides.rows.get(row) {
                        paint_tree_half(grid, side, cells, index, row, buf, scene);
                    }
                },
                Shown::Fold(fold) => {
                    if let Some(fold) = grid.sides.folds.get(fold) {
                        paint_fold_half(grid, side, cells, index, fold, buf, scene);
                    }
                },
            }
        };

        match halves {
            Halves::Wide { base, working, .. } => {
                paint(Side::Base, base);
                paint(Side::Working, working);
            },
            Halves::Narrow(xs) => paint(narrow_side(grid.sides, entry), xs),
        }
    }
}

/// The side one column of a Structured Diff draws for the shown `entry`, a
/// row's working line or its base line where the row has no working line,
/// and a closed fold's working half.
fn narrow_side(sides: &TreeSides, entry: Shown) -> Side {
    let base_only = match entry {
        Shown::Row(row) => sides
            .rows
            .get(row)
            .is_some_and(|row| row.lines[Side::Working.index()].is_none()),
        Shown::Fold(_) => false,
    };
    match base_only {
        true => Side::Base,
        false => Side::Working,
    }
}

/// The one-row rect of the cells `xs` on row `y`.
fn half_row(xs: &Range<u16>, y: u16) -> Rect {
    Rect::new(xs.start, y, xs.end - xs.start, 1)
}

/// The halves of `area`, two on the diff view's divider when the area is wide
/// enough for them.
fn halves(area: Rect) -> Halves<u16> {
    match review::diff_divider_x(area) {
        Some(divider) => Halves::Wide {
            base: area.left()..divider,
            divider,
            working: divider + 1..area.right(),
        },
        None => Halves::Narrow(area.left()..area.right()),
    }
}

/// Write `message` muted on the strip, for a body with no diff to draw.
fn paint_message(strip: Rect, message: &str, theme: &Theme, buf: &mut Buffer) {
    let muted = fg_only(theme.get(scope::UI_TEXT_MUTED));
    text::write_str_clipped(buf, strip.x + 1, strip.y, message, muted, strip.right());
}

/// The strip's count runs for `diff`, which say how the rows pair, then count
/// the added, removed, and changed rows, each count left out at zero.
///
/// A diff whose rows pair by position has no key, so its runs start at the
/// counts.
fn count_runs(diff: &TableDiff, theme: &Theme) -> Vec<(String, Style)> {
    let fg = |scope| fg_only(theme.get(scope));
    let mut runs = Vec::new();
    if let Some(key) = diff.key.and_then(|key| diff.columns.get(key)) {
        runs.push(("rows matched on".to_string(), fg(scope::UI_TEXT_MUTED)));
        runs.push((format!(" {} ", key.name), theme.get(scope::DIFF_DATA_KEY)));
    }
    if diff.added > 0 {
        runs.push((format!("+{}", diff.added), fg(scope::DIFF_ADDED)));
    }
    if diff.removed > 0 {
        runs.push((format!("\u{2212}{}", diff.removed), fg(scope::DIFF_DELETED)));
    }
    if diff.changed_rows > 0 {
        let changed = format!(
            "~{} \u{b7} {}",
            counted(diff.changed_rows, "row"),
            counted(diff.changed_cells, "cell")
        );
        runs.push((changed, fg(scope::DIFF_DATA_TOUCHED)));
    }
    runs
}

/// The strip's count runs for a Structured Diff's `diff`, which say what the
/// arrays' items pair on, then count the added and removed entries and the
/// changed values, each count left out at zero.
///
/// A diff that pairs no array's items on a key has no chip, so its runs start
/// at the counts.
fn tree_count_runs(diff: &TreeDiff, theme: &Theme) -> Vec<(String, Style)> {
    let fg = |scope| fg_only(theme.get(scope));
    let mut runs = Vec::new();
    if !diff.array_keys.is_empty() {
        runs.push(("arrays matched on".to_string(), fg(scope::UI_TEXT_MUTED)));
        let keys = diff.array_keys.join(", ");
        runs.push((format!(" {keys} "), theme.get(scope::DIFF_DATA_KEY)));
    }
    if diff.added > 0 {
        let added = format!("+{}", counted(diff.added, "key"));
        runs.push((added, fg(scope::DIFF_ADDED)));
    }
    if diff.removed > 0 {
        let removed = format!("\u{2212}{}", counted(diff.removed, "key"));
        runs.push((removed, fg(scope::DIFF_DELETED)));
    }
    if diff.changed > 0 {
        let changed = format!("~{}", counted(diff.changed, "value"));
        runs.push((changed, fg(scope::DIFF_DATA_TOUCHED)));
    }
    runs
}

/// `count` and `noun`, the noun plural unless the count is one.
pub(crate) fn counted(count: usize, noun: &str) -> String {
    match count {
        1 => format!("1 {noun}"),
        _ => format!("{count} {noun}s"),
    }
}

/// The strip's path runs for the file at `path`, its directory as the status
/// row shows it in muted text, then its stem in bold and its extension in its
/// type tag's color.
///
/// A diff whose buffer has no path reads `name` alone, and a file with no type
/// tag reads its name in bold after the directory.
fn path_runs(path: Option<&Path>, name: &str, frame: FrameCtx<'_>) -> Vec<(String, Style)> {
    let theme = frame.theme;
    let bold = fg_only(theme.get(scope::UI_TEXT)).add_modifier(Modifier::BOLD);
    let Some(path) = path else {
        return vec![(name.to_string(), bold)];
    };

    let shown = paths::display_relative_with_home(path, frame.workspace_root, frame.home);
    let mut runs = Vec::with_capacity(3);
    if let Some(at) = shown.rfind('/') {
        let muted = fg_only(theme.get(scope::UI_TEXT_MUTED));
        runs.push((shown[..=at].to_string(), muted));
    }
    match file_tag::tagged_name(path) {
        Some(tagged) => {
            runs.push((tagged.stem, bold));
            runs.push((tagged.suffix, fg_only(theme.get(tagged.tag.scope))));
        },
        None => runs.push((name.to_string(), bold)),
    }
    runs
}

/// Paint the strip's runs on `strip`.
///
/// A wide area puts the counts flush right on the base half and the path on
/// the working half. A narrow one puts the path on the left and the counts
/// flush right after it. `keyed` says the counts open with the words of how
/// the rows pair, which drop when the counts do not fit.
fn paint_strip(
    strip: Rect,
    halves: &Halves<u16>,
    counts: &[(String, Style)],
    keyed: bool,
    path: &[(String, Style)],
    buf: &mut Buffer,
) {
    let y = strip.y;
    match halves {
        Halves::Wide { base, working, .. } => {
            paint_counts(
                counts,
                keyed,
                base.start..base.end.saturating_sub(1),
                y,
                buf,
            );
            write_runs(path, 0, working.start + 1, y, working.end, buf);
        },
        Halves::Narrow(xs) => {
            let end = xs.end.saturating_sub(1);
            let after_path = xs.start + 1 + runs_width(path, 0) + 1;
            let counts_at = paint_counts(counts, keyed, after_path.min(end)..end, y, buf);
            write_runs(path, 0, xs.start + 1, y, counts_at.saturating_sub(1), buf);
        },
    }
}

/// Write the strip's count runs flush right in the cells `xs`, one cell
/// apart, and answer the cell they start at.
///
/// Counts too wide for the cells drop their leading words when `keyed` says
/// they hold them, since the key's chip still shows, and then clip at the end.
fn paint_counts(
    runs: &[(String, Style)],
    keyed: bool,
    xs: Range<u16>,
    y: u16,
    buf: &mut Buffer,
) -> u16 {
    let room = xs.end.saturating_sub(xs.start);
    let runs = match runs.split_first() {
        Some((_, rest)) if keyed && runs_width(runs, 1) > room => rest,
        _ => runs,
    };
    let at = xs.end.saturating_sub(runs_width(runs, 1)).max(xs.start);
    write_runs(runs, 1, at, y, xs.end, buf);
    at
}

/// Write `runs` from cell `x`, `gap` blank cells between one run and the next,
/// clipped at `end`.
fn write_runs(runs: &[(String, Style)], gap: u16, mut x: u16, y: u16, end: u16, buf: &mut Buffer) {
    for (index, (run, style)) in runs.iter().enumerate() {
        if index > 0 {
            x = x.saturating_add(gap);
        }
        text::write_str_clipped(buf, x, y, run, *style, end);
        x = x.saturating_add(chars(run));
    }
}

/// The cells `runs` take written `gap` cells apart.
fn runs_width(runs: &[(String, Style)], gap: u16) -> u16 {
    let text: u16 = runs.iter().map(|(run, _)| chars(run)).sum();
    let gaps = u16::try_from(runs.len().saturating_sub(1)).unwrap_or(u16::MAX);
    text.saturating_add(gaps.saturating_mul(gap))
}

/// The cells a record's ordinal takes in a pair's lead, enough for the last
/// record of the longer version and never fewer than [`ORDINAL_MIN`].
fn ordinal_width(sides: &TableSides) -> u16 {
    let last = sides.base.record_count().max(sides.working.record_count());
    digits(last).max(ORDINAL_MIN)
}

/// The cells a line number takes in a Structured Diff's half, enough for the
/// last line of the longer text and never fewer than [`LINE_NUMBER_MIN`].
fn line_number_width(sides: &TreeSides) -> u16 {
    let last = sides.base.line_count().max(sides.working.line_count());
    digits(last as usize).max(LINE_NUMBER_MIN)
}

/// The cells `number` takes written in decimal.
fn digits(number: usize) -> u16 {
    let digits = number.checked_ilog10().map_or(1, |log| log + 1);
    u16::try_from(digits).unwrap_or(u16::MAX)
}

/// Paint the header over the half `cells`, the name of each column from the
/// grid's first on in bold after the lead.
///
/// [`KEY_TAG`] follows the key column's name and [`TOUCHED_MARK`] a touched
/// column's, while they fit the column. A numeric column's label sits flush
/// right, as its cells do.
fn paint_header(grid: &Grid<'_>, cells: Rect, buf: &mut Buffer) {
    let theme = grid.theme;
    let name_style = fg_only(theme.get(scope::UI_TEXT)).add_modifier(Modifier::BOLD);
    let key_style = Style {
        fg: theme.get(scope::DIFF_DATA_KEY).fg,
        ..Style::default()
    };
    let touched_style = fg_only(theme.get(scope::DIFF_DATA_TOUCHED));

    let diff = &grid.sides.diff;
    let (y, end) = (cells.y, cells.right());
    let mut x = cells.x.saturating_add(grid.lead);
    let columns = diff.columns.iter().zip(&grid.sides.widths).enumerate();
    for (index, (column, &width)) in columns.skip(grid.first) {
        if x >= end {
            break;
        }
        let slot = x..x.saturating_add(width).min(end);
        let numeric = grid.sides.numeric(column);
        x = x.saturating_add(width).saturating_add(1);

        let marks = [
            (diff.key == Some(index), KEY_TAG, key_style),
            (column.touched, TOUCHED_MARK, touched_style),
        ];
        let label = text_cells(&column.name).saturating_add(
            marks
                .iter()
                .filter(|(shown, ..)| *shown)
                .map(|(_, mark, _)| text_cells(mark) + 1)
                .sum(),
        );
        if label > slot.end - slot.start {
            paint_text(&column.name, slot, numeric, name_style, y, buf);
            continue;
        }

        let mut at = match numeric {
            true => slot.end - label,
            false => slot.start,
        };
        paint::write_cells(&column.name, at..slot.end, y, name_style, buf);
        at += text_cells(&column.name);
        for (_, mark, style) in marks.iter().filter(|(shown, ..)| *shown) {
            paint::write_cells(mark, at + 1..slot.end, y, *style, buf);
            at += text_cells(mark) + 1;
        }
    }
}

/// Paint the half of row pair `pair`, at `index` among the pairs, that shows
/// `side`, over `cells`.
///
/// A half whose side lacks the pair's record hatches in the `diff.absent`
/// surface. Any other draws the lead and then the cell of each column from the
/// grid's first on, a changed cell tinted and the cursor's cell filled.
fn paint_half(
    grid: &Grid<'_>,
    side: Side,
    cells: Rect,
    index: usize,
    pair: &RowPair,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let theme = grid.theme;
    let Some(record) = side_record(pair, side).filter(|_| cells.width > 0) else {
        review::paint_hatch(cells, theme.get(scope::DIFF_ABSENT), buf, scene);
        return;
    };

    let kind = pair_kind(pair);
    let (y, end) = (cells.y, cells.right());
    let (text_style, row_fill) = half_style(kind, theme);
    table_view::fill(buf, cells.left()..end, y, row_fill);
    paint_lead(grid, side, kind, record, cells, buf);

    let changed_scope = changed_scope(side);
    let cursor_bg = theme.get(scope::UI_TABLE_COLUMN_CURSOR).bg;
    let columns = grid.sides.diff.columns.iter().zip(&grid.sides.widths);
    let mut x = cells.x.saturating_add(grid.lead);
    for (column_index, (column, &width)) in columns.enumerate().skip(grid.first) {
        if x >= end {
            break;
        }
        let slot = x..x.saturating_add(width).min(end);
        x = x.saturating_add(width).saturating_add(1);

        let style = match pair.changed.contains(&column_index) {
            true => text_style.patch(theme.get(changed_scope)),
            false => text_style,
        };
        let bg = match grid.cursor == Some((index, column_index)) {
            true => cursor_bg,
            false => style.bg,
        };
        table_view::fill(buf, slot.clone(), y, bg);
        let cell = grid.sides.cell(side, pair, column);
        paint_text(
            cell,
            slot,
            grid.sides.numeric(column),
            fg_only(style),
            y,
            buf,
        );
    }
}

/// Paint the lead of the half `cells` of a pair, the lane mark when the half
/// differs from the other and then the ordinal of the half's `record`.
fn paint_lead(
    grid: &Grid<'_>,
    side: Side,
    kind: PairKind,
    record: usize,
    cells: Rect,
    buf: &mut Buffer,
) {
    let theme = grid.theme;
    if let Some(lane) = lane_scope(side, kind) {
        text::write_cell(buf, cells.x, cells.y, LANE_MARK, fg_only(theme.get(lane)));
    }

    let ordinal = format!("{:>width$}", record + 1, width = usize::from(grid.lead - 2));
    let muted = fg_only(theme.get(scope::UI_TEXT_MUTED));
    text::write_str_clipped(buf, cells.x + 1, cells.y, &ordinal, muted, cells.right());
}

/// Write `text` into the cells `slot` of row `y`, fitted to them and flush
/// right when `right` holds.
fn paint_text(text: &str, slot: Range<u16>, right: bool, style: Style, y: u16, buf: &mut Buffer) {
    let shown = paint::fitted_cells(text, usize::from(slot.end - slot.start));
    let at = match right {
        true => slot.end.saturating_sub(text_cells(&shown)).max(slot.start),
        false => slot.start,
    };
    paint::write_cells(&shown, at..slot.end, y, style, buf);
}

/// Paint the half of `row`, at `index` among a Structured Diff's shown
/// entries, that shows `side`, over `cells`.
///
/// The half draws the lane mark where it differs from the other, the line's
/// number, a rule, and the line's text in its tokens' colors with its tints. A
/// half with no line hatches in the `diff.absent` surface across from an added
/// or removed line, and stays blank across from a line that the other text
/// spreads over more lines.
fn paint_tree_half(
    grid: &TreeGrid<'_>,
    side: Side,
    cells: Rect,
    index: usize,
    row: &TreeRow,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let theme = grid.theme;
    if cells.width == 0 {
        return;
    }
    let Some(line) = row.lines[side.index()] else {
        if faces_hatch(row) {
            review::paint_hatch(cells, theme.get(scope::DIFF_ABSENT), buf, scene);
        }
        return;
    };

    let kind = row_pair_kind(row.kind);
    let (y, end) = (cells.y, cells.right());
    let (_, row_fill) = half_style(kind, theme);
    table_view::fill(buf, cells.left()..end, y, row_fill);
    if let Some(lane) = lane_scope(side, kind) {
        text::write_cell(buf, cells.x, y, LANE_MARK, fg_only(theme.get(lane)));
    }

    let number = format!("{line:>width$}", width = usize::from(grid.number));
    let number_style = fg_only(theme.get(entry_scope(grid.cursor == Some(index))));
    text::write_str_clipped(buf, cells.x + 1, y, &number, number_style, end);
    let rule = cells.x.saturating_add(1).saturating_add(grid.number);
    let rule_style = fg_only(theme.get(scope::UI_DIVIDER));
    text::write_str_clipped(buf, rule, y, "\u{2502}", rule_style, end);

    let doc = [&grid.sides.base, &grid.sides.working][side.index()];
    let Some(bytes) = doc.line_span(line) else {
        return;
    };
    let tints = &row.tints[side.index()];
    let runs = line_runs(doc, bytes, tints, &grid.styles, text::char_width);
    let tint = theme.get(changed_scope(side));
    paint_runs(&runs, tints, tint, rule.saturating_add(2)..end, y, buf);
}

/// Paint the half of a closed `fold`, at `index` among a Structured Diff's
/// shown entries, that shows `side`, over `cells`.
///
/// The half hatches in the `diff.absent` surface, and from the column where a
/// row's text starts it reads the fold's count and its first and last line of
/// `side`. The words draw muted, and in the text color under the cursor, as a
/// row's number does.
///
/// Under a live scene the words draw as a run at the caption size, since the
/// hatch is a bar there and a bar draws over cell glyphs. They clip at the
/// half's end.
fn paint_fold_half(
    grid: &TreeGrid<'_>,
    side: Side,
    cells: Rect,
    index: usize,
    fold: &Fold,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let theme = grid.theme;
    review::paint_hatch(cells, theme.get(scope::DIFF_ABSENT), buf, scene);
    let x = cells.x.saturating_add(grid.number).saturating_add(3);
    let end = cells.right();
    if x >= end {
        return;
    }

    let label = fold_label(grid.sides, fold, side);
    let style = fg_only(theme.get(entry_scope(grid.cursor == Some(index))));
    let Some(color) = style_rgb(style.fg).filter(|_| scene.live()) else {
        text::write_str_clipped(buf, x, cells.y, &label, style, end);
        return;
    };

    let scale = theme.type_scale(TypeRole::Caption);
    let room = (end - x).saturating_mul(16);
    let fits = (1..=label.chars().count())
        .take_while(|&chars| text_run::advance_sixteenths(chars, scale) <= room)
        .count();
    let cut = label
        .char_indices()
        .nth(fits)
        .map_or(label.len(), |(at, _)| at);
    TextRun {
        col: 0,
        row: 0,
        scale,
        color,
        bg: None,
        text: &label[..cut],
        bold: false,
        italic: false,
        follow: 0,
        anchor: None,
    }
    .render(Rect::new(x, cells.y, 1, 1), buf, scene);
}

/// The words a closed `fold`'s half reads on `side`, the count of what it
/// hides and the first and last of its lines there.
///
/// A fold where no node starts counts its lines.
fn fold_label(sides: &TreeSides, fold: &Fold, side: Side) -> String {
    let hidden = match (fold.count, fold.keyed) {
        (0, _) => counted(fold.rows.len(), "unchanged line"),
        (count, true) => counted(count, "unchanged key"),
        (count, false) => counted(count, "unchanged item"),
    };
    let line = |row: usize| {
        let row = sides.rows.get(row);
        row.and_then(|row| row.lines[side.index()])
            .unwrap_or_default()
    };
    let (first, last) = (line(fold.rows.start), line(fold.rows.end.saturating_sub(1)));
    format!("\u{22ef} {hidden} \u{b7} {first}\u{2013}{last}")
}

/// The runs of `bytes` of `doc`'s text, one line of it, in order, each in the
/// style `styles` gives its token.
///
/// The line splits wherever a token or one of `tints` starts or ends. Each
/// char takes the columns `columns_of` gives it, its cells in a cell row and
/// one advance in a pixel row. A tab runs out to its next stop every
/// [`DEFAULT_TAB_SIZE`] columns in blanks.
fn line_runs<'a>(
    doc: &'a Doc,
    bytes: Range<usize>,
    tints: &[Range<usize>],
    styles: &TokenStyles,
    columns_of: fn(char) -> usize,
) -> Vec<LineRun<'a>> {
    let tokens = doc.tokens_in(bytes.clone());
    let token_bounds = tokens
        .iter()
        .flat_map(|token| [token.span().start, token.span().end]);
    let tint_bounds = tints.iter().flat_map(|tint| [tint.start, tint.end]);
    let mut cuts: Vec<usize> = token_bounds
        .chain(tint_bounds)
        .filter(|at| bytes.contains(at))
        .chain([bytes.start, bytes.end])
        .collect();
    cuts.sort_unstable();
    cuts.dedup();

    let mut runs = Vec::with_capacity(cuts.len());
    let mut column = 0;
    let mut tokens = tokens.iter().peekable();
    for cut in cuts.windows(2) {
        let &[start, end] = cut else {
            continue;
        };
        let Some(text) = doc.text().get(start..end) else {
            continue;
        };
        while tokens.next_if(|token| token.span().end <= start).is_some() {}
        let kind = tokens
            .peek()
            .filter(|token| token.span().start <= start)
            .map(|token| token.kind);

        let (text, width) = tabs_run_out(text, column, columns_of);
        runs.push(LineRun {
            text,
            columns: column..column + width,
            bytes: start..end,
            style: styles.get(kind),
        });
        column += width;
    }
    runs
}

/// `text`, which starts at `column` of its line, with each tab run out in
/// blanks to its next stop every [`DEFAULT_TAB_SIZE`] columns, and the columns
/// it takes, each other char taking those `columns_of` gives it.
fn tabs_run_out(text: &str, column: usize, columns_of: fn(char) -> usize) -> (Cow<'_, str>, usize) {
    if !text.contains('\t') {
        return (Cow::Borrowed(text), text.chars().map(columns_of).sum());
    }

    let stop = DEFAULT_TAB_SIZE as usize;
    let mut shown = String::with_capacity(text.len());
    let mut at = column;
    for ch in text.chars() {
        match ch {
            '\t' => {
                let width = stop - at % stop;
                shown.extend(iter::repeat_n(' ', width));
                at += width;
            },
            _ => {
                shown.push(ch);
                at += columns_of(ch);
            },
        }
    }
    (Cow::Owned(shown), at - column)
}

/// Write `runs` of one line, their columns counted in cells, into the cells
/// `xs` of row `y`, each run inside one of `tints` tinted by `tint`, clipped
/// at the end of the cells.
fn paint_runs(
    runs: &[LineRun<'_>],
    tints: &[Range<usize>],
    tint: Style,
    xs: Range<u16>,
    y: u16,
    buf: &mut Buffer,
) {
    for run in runs {
        let x = u16::try_from(run.columns.start)
            .ok()
            .and_then(|column| xs.start.checked_add(column))
            .filter(|&x| x < xs.end);
        let Some(x) = x else {
            return;
        };
        paint::write_cells(&run.text, x..xs.end, y, run_style(run, tints, tint), buf);
    }
}

/// The style `run` draws in, its own, or tinted by `tint` where the run
/// stands inside one of `tints`.
fn run_style(run: &LineRun<'_>, tints: &[Range<usize>], tint: Style) -> Style {
    match tints.iter().any(|range| range.contains(&run.bytes.start)) {
        true => tinted(run.style, tint),
        false => run.style,
    }
}

/// `style` inside a tint drawn in `tint`.
///
/// A tint with a background fills under the text, which keeps its own color,
/// as the boards draw a changed value. A tint with no background colors the
/// text instead, so the change still shows.
fn tinted(style: Style, tint: Style) -> Style {
    match tint.bg {
        Some(_) => style.patch(Style { fg: None, ..tint }),
        None => style.patch(tint),
    }
}

/// Paint `grid` on `surface` at the TableDiff board's pixel sizes, the strip,
/// the header, and each row pair from `scroll` on that fits.
///
/// Two `halves` stand around a 1 px divider, as [`paint_cells`] splits its
/// area, and one column takes the Island by that form's narrow rule.
fn paint_table_px(
    surface: &mut Surface<'_>,
    grid: &PxGrid<'_>,
    halves: &Halves<u32>,
    path: &[(String, Style)],
    scroll: usize,
) {
    let theme = surface.theme;
    let [width, height] = surface.size;
    let diff = &grid.sides.diff;

    paint_strip_ground_px(surface);
    if let Some(hairline) = style_rgb(theme.get(scope::UI_BORDER_INACTIVE).fg) {
        surface.fill([0, HEADER_TOP_PX + HEADER_PX], [width, 1], hairline, 0, 0);
        if let Halves::Wide { divider, .. } = halves {
            surface.fill([*divider, 0], [1, height], hairline, 0, 0);
        }
    }
    let counts = count_runs(diff, theme);
    paint_strip_px(surface, halves, &counts, path);
    match halves {
        Halves::Wide { base, working, .. } => {
            paint_header_px(surface, grid, base.start);
            paint_header_px(surface, grid, working.start);
        },
        Halves::Narrow(xs) => paint_header_px(surface, grid, xs.start),
    }

    let rows = usize::from(surface.body_rows(BODY_TOP_PX));
    let pairs = diff.rows.iter().enumerate().skip(scroll).take(rows);
    for (top, (index, pair)) in (BODY_TOP_PX..).step_by(ROW_PX as usize).zip(pairs) {
        match halves {
            Halves::Wide { base, working, .. } => {
                paint_half_px(surface, grid, Side::Base, base, top, index, pair);
                paint_half_px(surface, grid, Side::Working, working, top, index, pair);
            },
            Halves::Narrow(xs) => {
                let side = match pair.working {
                    Some(_) => Side::Working,
                    None => Side::Base,
                };
                paint_half_px(surface, grid, side, xs, top, index, pair);
            },
        }
    }
}

/// The halves of the Island, two around a 1 px divider at half its width in a
/// `wide` pane, as [`halves`] splits a pane's cells, or one across it.
fn px_halves(surface: &Surface<'_>, wide: bool) -> Halves<u32> {
    let width = surface.size[0];
    match wide {
        true => {
            let divider = width.saturating_sub(1) / 2;
            Halves::Wide {
                base: 0..divider,
                divider,
                working: divider + 1..width,
            }
        },
        false => Halves::Narrow(0..width),
    }
}

/// Paint `sides` on `surface` at the StructDiff board's pixel sizes, the strip
/// and each of the `shown` entries from `scroll` on that fits.
///
/// A `wide` pane splits the Island around a 1 px divider as
/// [`paint_table_px`] does, and a narrow one draws one column by the cell
/// form's narrow rule. The entry at `cursor` reads its line numbers, or its
/// fold's words, in the text color.
fn paint_tree_px(
    surface: &mut Surface<'_>,
    sides: &TreeSides,
    shown: &[Shown],
    path: &[(String, Style)],
    wide: bool,
    cursor: Option<usize>,
    scroll: usize,
) {
    let theme = surface.theme;
    let halves = px_halves(surface, wide);

    paint_strip_ground_px(surface);
    let hairline = style_rgb(theme.get(scope::UI_BORDER_INACTIVE).fg);
    if let (Halves::Wide { divider, .. }, Some(hairline)) = (&halves, hairline) {
        surface.fill([*divider, 0], [1, surface.size[1]], hairline, 0, 0);
    }
    let counts = tree_count_runs(&sides.diff, theme);
    paint_strip_px(surface, &halves, &counts, path);

    let grid = PxTreeGrid {
        sides,
        cursor,
        styles: TokenStyles::new(theme),
    };
    let rows = usize::from(surface.body_rows(TREE_BODY_TOP_PX));
    let entries = shown.iter().enumerate().skip(scroll).take(rows);
    for (top, (index, &entry)) in (TREE_BODY_TOP_PX..).step_by(ROW_PX as usize).zip(entries) {
        let paint = |surface: &mut Surface<'_>, side: Side, xs: &Range<u32>| match entry {
            Shown::Row(row) => {
                if let Some(row) = sides.rows.get(row) {
                    paint_tree_half_px(surface, &grid, side, xs, top, index, row);
                }
            },
            Shown::Fold(fold) => {
                if let Some(fold) = sides.folds.get(fold) {
                    paint_fold_px(surface, &grid, side, xs, top, index, fold);
                }
            },
        };

        match &halves {
            Halves::Wide { base, working, .. } => {
                paint(surface, Side::Base, base);
                paint(surface, Side::Working, working);
            },
            Halves::Narrow(xs) => paint(surface, narrow_side(sides, entry), xs),
        }
    }
}

/// Paint the half of `row`, at `index` among a Structured Diff's shown
/// entries, that shows `side` over the px `xs` of the row whose top stands
/// `top` px into the Island.
///
/// A half with no line hatches in the `diff.absent` surface across from an
/// added or removed line, and stays blank across from a line that the other
/// text spreads over more lines. Any other fills its row where the other side
/// lacks the line, then draws the lane bar where it differs from the other
/// half, the line's number ending at [`ORDINAL_END_PX`], the 1 px rule at
/// [`LEAD_PX`], and the line's text from [`TEXT_LEFT_PX`] in its tokens'
/// colors over its tints, clipped at the half's end.
///
/// The number and the rule are left out where they would pass the pane's cells.
fn paint_tree_half_px(
    surface: &mut Surface<'_>,
    grid: &PxTreeGrid<'_>,
    side: Side,
    xs: &Range<u32>,
    top: u32,
    index: usize,
    row: &TreeRow,
) {
    let theme = surface.theme;
    let width = xs.end - xs.start;
    let Some(line) = row.lines[side.index()] else {
        if faces_hatch(row) {
            let absent = theme.get(scope::DIFF_ABSENT);
            surface.hatch([xs.start, top], [width, ROW_PX], absent);
        }
        return;
    };

    let kind = row_pair_kind(row.kind);
    let (_, row_fill) = half_style(kind, theme);
    if let Some(fill) = style_rgb(row_fill) {
        surface.fill([xs.start, top], [width, ROW_PX], fill, 0, 0);
    }
    let lane = lane_scope(side, kind).and_then(|lane| style_rgb(theme.get(lane).fg));
    if let Some(lane) = lane {
        let at = [xs.start + LANE_LEFT_PX, top];
        surface.fill(at, [LANE_WIDTH_PX, ROW_PX], lane, 0, 0);
    }

    let number_style = fg_only(theme.get(entry_scope(grid.cursor == Some(index))));
    let number_end = [xs.start + ORDINAL_END_PX, top];
    surface.number(number_end, &line.to_string(), number_style);
    let rule_left = xs.start + LEAD_PX;
    let rule_end = surface.cols(surface.x(rule_left + 1));
    let rule = style_rgb(theme.get(scope::UI_DIVIDER).fg);
    if let Some(rule) = rule.filter(|_| surface.holds(rule_end)) {
        surface.fill([rule_left, top], [1, ROW_PX], rule, 0, 0);
    }

    let doc = [&grid.sides.base, &grid.sides.working][side.index()];
    let Some(bytes) = doc.line_span(line) else {
        return;
    };
    let tints = &row.tints[side.index()];
    let runs = line_runs(doc, bytes, tints, &grid.styles, |_| 1);
    let tint = theme.get(changed_scope(side));
    let left = xs.start + TEXT_LEFT_PX;
    let room = xs.end.saturating_sub(left);
    let shown = surface.chars_in(room, TypeRole::Body);
    if let Some(fill) = style_rgb(tint.bg) {
        paint_tints_px(surface, &runs, tints, fill, left, shown, top);
    }

    let spans: Vec<(&str, Style)> = runs
        .iter()
        .map(|run| (&*run.text, run_style(run, tints, tint)))
        .collect();
    let spans = clipped(surface, &spans, room, TypeRole::Body);
    surface.text([left, top], &spans, TypeRole::Body);
}

/// Fill each of `tints` under the `runs` of its line in `fill`, the line's
/// text standing `left` px into the Island on the row whose top stands `top`
/// px into it.
///
/// A tint fills from the advance of the columns before it, as wide as its own
/// columns, the row's height, and with 2 px corners. It clips at the first
/// `shown` columns, the ones the text draws.
fn paint_tints_px(
    surface: &mut Surface<'_>,
    runs: &[LineRun<'_>],
    tints: &[Range<usize>],
    fill: [u8; 3],
    left: u32,
    shown: usize,
    top: u32,
) {
    for tint in tints {
        let mut columns = runs
            .iter()
            .filter(|run| tint.contains(&run.bytes.start))
            .map(|run| run.columns.clone());
        let Some(first) = columns.next() else {
            continue;
        };
        let end = columns
            .next_back()
            .map_or(first.end, |last| last.end)
            .min(shown);
        let Some(chars) = end.checked_sub(first.start).filter(|&chars| chars > 0) else {
            continue;
        };

        let at = [left + surface.advance(first.start, TypeRole::Body), top];
        let size = [surface.advance(chars, TypeRole::Body), ROW_PX];
        surface.fill(at, size, fill, CHANGED_RADIUS, 0);
    }
}

/// Paint the half of a closed `fold`, at `index` among a Structured Diff's
/// shown entries, that shows `side` over the px `xs` of the row whose top
/// stands `top` px into the Island.
///
/// The half hatches in the `diff.absent` surface, and from [`FOLD_TEXT_PX`]
/// it reads the fold's words at the caption size, clipped at the half's end.
/// The words draw muted, and in the text color under the cursor, as a row's
/// number does.
fn paint_fold_px(
    surface: &mut Surface<'_>,
    grid: &PxTreeGrid<'_>,
    side: Side,
    xs: &Range<u32>,
    top: u32,
    index: usize,
    fold: &Fold,
) {
    let theme = surface.theme;
    let absent = theme.get(scope::DIFF_ABSENT);
    surface.hatch([xs.start, top], [xs.end - xs.start, ROW_PX], absent);

    let label = fold_label(grid.sides, fold, side);
    let style = fg_only(theme.get(entry_scope(grid.cursor == Some(index))));
    let left = xs.start + FOLD_TEXT_PX;
    let spans = [(label.as_str(), style)];
    let spans = clipped(
        surface,
        &spans,
        xs.end.saturating_sub(left),
        TypeRole::Caption,
    );
    surface.text([left, top], &spans, TypeRole::Caption);
}

/// Paint the strip with `message` muted on it, for a body with no diff to
/// draw.
fn paint_message_px(surface: &mut Surface<'_>, message: &str) {
    paint_strip_ground_px(surface);
    let muted = fg_only(surface.theme.get(scope::UI_TEXT_MUTED));
    let room = surface.size[0].saturating_sub(2 * STRIP_PAD_PX);
    let spans = [(message, muted)];
    let shown = clipped(surface, &spans, room, TypeRole::Ui);
    surface.text([STRIP_PAD_PX, STRIP_TEXT_PX], &shown, TypeRole::Ui);
}

/// Fill the strip across the Island's top in `ui.table.header`'s background,
/// over its 1 px rule in `ui.divider`.
///
/// The strip rounds its top corners as the Island rounds its own, so it fills
/// the Island's top edge to its corners.
fn paint_strip_ground_px(surface: &mut Surface<'_>) {
    let theme = surface.theme;
    let width = surface.size[0];
    if let Some(fill) = style_rgb(theme.get(scope::UI_TABLE_HEADER).bg) {
        let radius = theme.panel(PanelRole::Island).corner_radius;
        let corners = CORNER_TOP_LEFT | CORNER_TOP_RIGHT;
        surface.fill([0, 0], [width, STRIP_PX], fill, radius, corners);
    }
    if let Some(rule) = style_rgb(theme.get(scope::UI_DIVIDER).fg) {
        surface.fill([0, STRIP_PX], [width, 1], rule, 0, 0);
    }
}

/// Draw the strip's `counts` and `path` runs at the board's px, where
/// [`paint_strip`] puts them in cells.
///
/// Two halves lay the counts right to left from 10 px short of the divider,
/// and the path from 10 px past it. One column draws the path 10 px in and the
/// counts flush right after it, 10 px short of the Island's side.
fn paint_strip_px(
    surface: &mut Surface<'_>,
    halves: &Halves<u32>,
    counts: &[(String, Style)],
    path: &[(String, Style)],
) {
    let (start, end) = match halves {
        Halves::Wide {
            divider, working, ..
        } => {
            let counts_end = divider.saturating_sub(STRIP_PAD_PX);
            paint_counts_px(surface, counts, STRIP_PAD_PX..counts_end);
            let path = working.start + STRIP_PAD_PX;
            (path, working.end.saturating_sub(STRIP_PAD_PX))
        },
        Halves::Narrow(xs) => {
            let start = xs.start + STRIP_PAD_PX;
            let end = xs.end.saturating_sub(STRIP_PAD_PX);
            let after_path = start + surface.advance(span_chars(path), TypeRole::Ui) + STRIP_GAP_PX;
            paint_counts_px(surface, counts, after_path.min(end)..end);
            (start, end)
        },
    };
    let shown = clipped(surface, path, end.saturating_sub(start), TypeRole::Ui);
    surface.text([start, STRIP_TEXT_PX], &shown, TypeRole::Ui);
}

/// Draw the strip's count `runs` right to left from `room.end`, 8 px apart.
///
/// A run that would start before `room.start` drops with every run before it,
/// so the words of how the rows pair drop first and the counts stay longest.
/// A run with a background draws as a chip, its trimmed text on a box 6 px
/// wider each side and 16 px tall, in that background with 4 px corners.
fn paint_counts_px(surface: &mut Surface<'_>, runs: &[(String, Style)], room: Range<u32>) {
    let mut end = room.end;
    for (run, style) in runs.iter().rev() {
        let chip = style_rgb(style.bg);
        let (text, pad) = match chip {
            Some(_) => (run.trim(), CHIP_PAD_PX),
            None => (run.as_str(), 0),
        };
        let width = surface.advance(text.chars().count(), TypeRole::Ui) + 2 * pad;
        let Some(left) = end.checked_sub(width).filter(|&left| left >= room.start) else {
            break;
        };

        if let Some(fill) = chip {
            let top = (STRIP_PX - CHIP_PX) / 2;
            surface.fill([left, top], [width, CHIP_PX], fill, CHIP_RADIUS, 0);
        }
        let span = [(text, fg_only(*style))];
        surface.text([left + pad, STRIP_TEXT_PX], &span, TypeRole::Ui);
        end = left.saturating_sub(STRIP_GAP_PX);
    }
}

/// The columns of `sides` from column `first` on that fit a half with `room` px
/// past its [`LEAD_PX`], laid from there.
///
/// Each takes a char for each cell of [`TableSides::widths`]. The first takes
/// what chars fit, by [`table_view::shown_chars`], so a cursor on a column wider
/// than the half stands on a cell. A later column that would cross the half's
/// end drops with every column after it.
fn px_columns(surface: &Surface<'_>, sides: &TableSides, first: usize, room: u32) -> Vec<PxColumn> {
    let end = LEAD_PX + room;
    let mut left = LEAD_PX;
    let mut shown = Vec::new();
    let columns = sides.diff.columns.iter().zip(&sides.widths).enumerate();
    for (index, (column, &chars)) in columns.skip(first) {
        let fits = |chars| left + surface.column_px(chars) <= end;
        let Some(chars) = table_view::shown_chars(chars, index == first, fits) else {
            break;
        };

        let width = surface.column_px(chars);
        shown.push(PxColumn {
            index,
            left,
            width,
            chars,
            right_aligned: sides.numeric(column),
        });
        left += width;
    }
    shown
}

/// Draw the header over the half that starts `left` px into the Island, each
/// shown column's name in bold.
///
/// [`KEY_TAG`] follows the key column's name and [`TOUCHED_MARK`] a touched
/// column's, small and 3 px after it, while they fit the column. A numeric
/// column's label ends at its text's end, as its cells do.
fn paint_header_px(surface: &mut Surface<'_>, grid: &PxGrid<'_>, left: u32) {
    let theme = surface.theme;
    let name_style = fg_only(theme.get(scope::UI_TEXT)).add_modifier(Modifier::BOLD);
    let key_style = Style {
        fg: theme.get(scope::DIFF_DATA_KEY).fg,
        ..Style::default()
    };
    let touched_style = fg_only(theme.get(scope::DIFF_DATA_TOUCHED));
    let top = HEADER_TOP_PX + (HEADER_PX - ROW_PX) / 2;

    let diff = &grid.sides.diff;
    for px in &grid.columns {
        let column = &diff.columns[px.index];
        let span = left + px.left + CELL_PAD_PX..left + px.left + px.width - CELL_PAD_PX;
        let marks = [
            (diff.key == Some(px.index), KEY_TAG, key_style),
            (column.touched, TOUCHED_MARK, touched_style),
        ];
        let marks = marks.iter().filter(|(shown, ..)| *shown);
        let name_px = surface.advance(column.name.chars().count(), TypeRole::Ui);
        let marks_px: u32 = marks
            .clone()
            .map(|(_, mark, _)| {
                MARK_GAP_PX + surface.advance(mark.chars().count(), TypeRole::Small)
            })
            .sum();
        if name_px + marks_px > span.end - span.start {
            let name = table_view::fitted(&column.name, usize::from(px.chars));
            paint_text_px(surface, &name, span, px.right_aligned, name_style, top);
            continue;
        }

        let mut x = match px.right_aligned {
            true => span.end - name_px - marks_px,
            false => span.start,
        };
        x += surface.text([x, top], &[(&*column.name, name_style)], TypeRole::Ui);
        for (_, mark, style) in marks {
            x += MARK_GAP_PX;
            x += surface.text([x, top], &[(*mark, *style)], TypeRole::Small);
        }
    }
}

/// Paint the half of row pair `pair`, at `index` among the pairs, that shows
/// `side` over the px `xs` of the row whose top stands `top` px into the
/// Island.
///
/// A half whose side lacks the pair's record hatches in the `diff.absent`
/// surface. Any other fills its row where the other side lacks the record,
/// then draws the lane bar where it differs from the other half, each changed
/// cell's fill, the cursor's fill, the record's ordinal ending at
/// [`ORDINAL_END_PX`], and each column's text.
///
/// The ordinal is left out where it would pass the pane's cells.
fn paint_half_px(
    surface: &mut Surface<'_>,
    grid: &PxGrid<'_>,
    side: Side,
    xs: &Range<u32>,
    top: u32,
    index: usize,
    pair: &RowPair,
) {
    let theme = surface.theme;
    let width = xs.end - xs.start;
    let Some(record) = side_record(pair, side) else {
        surface.hatch(
            [xs.start, top],
            [width, ROW_PX],
            theme.get(scope::DIFF_ABSENT),
        );
        return;
    };

    let kind = pair_kind(pair);
    let (text_style, row_fill) = half_style(kind, theme);
    if let Some(fill) = style_rgb(row_fill) {
        surface.fill([xs.start, top], [width, ROW_PX], fill, 0, 0);
    }
    let lane = lane_scope(side, kind).and_then(|lane| style_rgb(theme.get(lane).fg));
    if let Some(lane) = lane {
        let at = [xs.start + LANE_LEFT_PX, top];
        surface.fill(at, [LANE_WIDTH_PX, ROW_PX], lane, 0, 0);
    }

    let changed = theme.get(changed_scope(side));
    let cursor_fill = style_rgb(theme.get(scope::UI_TABLE_COLUMN_CURSOR).bg);
    for px in &grid.columns {
        let (at, size) = ([xs.start + px.left, top], [px.width, ROW_PX]);
        if let Some(fill) = style_rgb(changed.bg).filter(|_| pair.changed.contains(&px.index)) {
            surface.fill(at, size, fill, CHANGED_RADIUS, 0);
        }
        if let Some(fill) = cursor_fill.filter(|_| grid.cursor == Some((index, px.index))) {
            surface.fill(at, size, fill, 0, 0);
        }
    }

    let muted = fg_only(theme.get(scope::UI_TEXT_MUTED));
    let ordinal_end = [xs.start + ORDINAL_END_PX, top];
    surface.number(ordinal_end, &(record + 1).to_string(), muted);

    for px in &grid.columns {
        let style = match pair.changed.contains(&px.index) {
            true => text_style.patch(changed),
            false => text_style,
        };
        let column = &grid.sides.diff.columns[px.index];
        let text = table_view::fitted(grid.sides.cell(side, pair, column), usize::from(px.chars));
        let span = xs.start + px.left + CELL_PAD_PX..xs.start + px.left + px.width - CELL_PAD_PX;
        paint_text_px(surface, &text, span, px.right_aligned, fg_only(style), top);
    }
}

/// Draw `text` in `span` px of the line whose top stands `top` px into the
/// Island, from the span's start or ending at its end when `right` holds.
fn paint_text_px(
    surface: &mut Surface<'_>,
    text: &str,
    span: Range<u32>,
    right: bool,
    style: Style,
    top: u32,
) {
    let spans = [(text, style)];
    match right {
        true => surface.text_right([span.end, top], &spans, TypeRole::Ui),
        false => {
            surface.text([span.start, top], &spans, TypeRole::Ui);
        },
    }
}

/// `spans` cut to the chars whose advance at the size of `role` fits in
/// `room` px.
fn clipped<'s, S: AsRef<str>>(
    surface: &Surface<'_>,
    spans: &'s [(S, Style)],
    room: u32,
    role: TypeRole,
) -> Vec<(&'s str, Style)> {
    let mut left = surface.chars_in(room, role);
    spans
        .iter()
        .map_while(|(text, style)| {
            if left == 0 {
                return None;
            }
            let text = text.as_ref();
            let end = text
                .char_indices()
                .nth(left)
                .map_or(text.len(), |(at, _)| at);
            left = left.saturating_sub(text.chars().count());
            Some((&text[..end], *style))
        })
        .collect()
}

/// How the two records of `pair` relate.
fn pair_kind(pair: &RowPair) -> PairKind {
    match (pair.base, pair.working) {
        (Some(_), None) => PairKind::Removed,
        (None, Some(_)) => PairKind::Added,
        _ if pair.changed.is_empty() => PairKind::Same,
        _ => PairKind::Changed,
    }
}

/// The kind of row pair whose lane marks and fills a Structured Diff's row of
/// `kind` takes.
fn row_pair_kind(kind: RowKind) -> PairKind {
    match kind {
        RowKind::Same => PairKind::Same,
        RowKind::Tinted => PairKind::Changed,
        RowKind::Removed => PairKind::Removed,
        RowKind::Added => PairKind::Added,
    }
}

/// Whether the half of a Structured Diff's `row` that has no line hatches.
///
/// A half hatches across from an added or removed line. Across from a line
/// that the other text spreads over more lines it stays blank, since no entry
/// is missing there.
fn faces_hatch(row: &TreeRow) -> bool {
    matches!(row.kind, RowKind::Added | RowKind::Removed)
}

/// The record that `pair` holds on `side`, `None` where that version lacks
/// the pair's row.
fn side_record(pair: &RowPair, side: Side) -> Option<usize> {
    match side {
        Side::Base => pair.base,
        Side::Working => pair.working,
    }
}

/// The style of a half's text on a pair of `kind`, and the background its row
/// fills with where one version lacks the pair's record.
///
/// A pair that matches reads muted, so the changed pairs stand out.
fn half_style(kind: PairKind, theme: &Theme) -> (Style, Option<Color>) {
    match kind {
        PairKind::Same => (fg_only(theme.get(scope::UI_TEXT_MUTED)), None),
        PairKind::Changed => (fg_only(theme.get(scope::UI_TEXT)), None),
        PairKind::Removed | PairKind::Added => {
            let row = match kind {
                PairKind::Removed => theme.get(scope::DIFF_DATA_ROW_REMOVED),
                _ => theme.get(scope::DIFF_DATA_ROW_ADDED),
            };
            let text = Style {
                fg: row.fg.or(theme.get(scope::UI_TEXT).fg),
                ..Style::default()
            };
            (text, row.bg)
        },
    }
}

/// The scope of the lane mark on the half that shows `side` of a pair of
/// `kind`, or `None` where the half matches the other.
fn lane_scope(side: Side, kind: PairKind) -> Option<&'static str> {
    match (side, kind) {
        (Side::Base, PairKind::Changed | PairKind::Removed) => Some(scope::DIFF_DELETED),
        (Side::Working, PairKind::Changed | PairKind::Added) => Some(scope::DIFF_ADDED),
        _ => None,
    }
}

/// The scope of a Structured Diff entry's line numbers or fold words, the
/// text color under the cursor and muted elsewhere.
fn entry_scope(under_cursor: bool) -> &'static str {
    match under_cursor {
        true => scope::UI_TEXT,
        false => scope::UI_TEXT_MUTED,
    }
}

/// The scope a changed cell takes on the half that shows `side`.
fn changed_scope(side: Side) -> &'static str {
    match side {
        Side::Base => scope::DIFF_DATA_CELL_REMOVED,
        Side::Working => scope::DIFF_DATA_CELL_ADDED,
    }
}

/// `style` without its background, so text written in it keeps the fill
/// under it.
fn fg_only(style: Style) -> Style {
    Style { bg: None, ..style }
}

/// The cells `text` takes, one per character, as the cell writers place it.
fn chars(text: &str) -> u16 {
    u16::try_from(text.chars().count()).unwrap_or(u16::MAX)
}

/// The cells `text` takes, a wide char counting two, as
/// [`paint::write_cells`] places it.
fn text_cells(text: &str) -> u16 {
    u16::try_from(text::text_width(text)).unwrap_or(u16::MAX)
}

/// The chars of `spans` end to end, which set how far they advance.
fn span_chars<S: AsRef<str>>(spans: &[(S, Style)]) -> usize {
    spans
        .iter()
        .map(|(text, _)| text.as_ref().chars().count())
        .sum()
}

#[cfg(test)]
mod tests;
