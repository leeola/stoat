//! The cells of a data diff, the form every terminal below pixel rows draws.
//!
//! A Table Diff lays a table file's two versions side by side on the diff
//! view's divider, the base on the left and the working text on the right,
//! one row per row pair. Over the pairs stand a strip that counts the changes
//! and shows the file's path, and the header of the columns.

use crate::render::{FrameCtx, review, table_view, text};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
};
use std::{ops::Range, path::Path};
use stoat_state::{
    buffer_registry::BufferRegistry,
    data_diff::{DataDiffBody, DataDiffState, KEY_TAG, Side, TOUCHED_MARK, TableSides},
    file_tag,
    kit::diff::table::{RowPair, TableDiff},
    paths,
    theme::{Theme, scope},
};
use stoat_widgets::ApcScene;

/// The mark a pair's lead draws on a half that differs from the other.
const LANE_MARK: char = '\u{258c}';

const DIVIDER: char = '\u{2502}';

/// The fewest cells a record's ordinal takes in a pair's lead.
const ORDINAL_MIN: u16 = 3;

/// The rows over the pairs, the strip and the header.
const HEAD_ROWS: u16 = 2;

/// Where a Table Diff draws its halves across its area.
enum Halves {
    /// The base half left of the divider and the working half right of it.
    Wide {
        base: Range<u16>,
        divider: u16,
        working: Range<u16>,
    },
    /// One column, for an area too narrow for two halves.
    Narrow(Range<u16>),
}

/// What each half of a Table Diff paints from.
struct Grid<'a> {
    sides: &'a TableSides,
    /// The cells before the first column, which hold the lane mark, the
    /// record's ordinal, and a space.
    lead: u16,
    /// The row pair and the column of the cursor's cell, in a focused pane.
    cursor: Option<(usize, usize)>,
    theme: &'a Theme,
}

/// How the two records of a row pair relate.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PairKind {
    Same,
    Changed,
    Removed,
    Added,
}

/// Paint data diff `state` over `area` in cells.
///
/// The first row is the strip, the second the header, and each row below them
/// one row pair from the state's scroll on. An area at least
/// [`review::DIFF_TWO_COLUMN_MIN`] wide draws each pair's base half left of
/// the divider and its working half right of it. A narrower one draws one
/// column of working halves, with a removed row's base half in its place, so a
/// resize keeps the same view under the cursor. The cursor's cell shows while
/// the pane is `focused`.
///
/// Records the count of row pairs the area has room for in
/// [`DataDiffState::viewport`].
pub(crate) fn render(
    area: Rect,
    focused: bool,
    buffers: &BufferRegistry,
    state: &mut DataDiffState,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    state.viewport = area.height.saturating_sub(HEAD_ROWS);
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

    let sides = match &state.body {
        DataDiffBody::Table(sides) => sides,
        DataDiffBody::Pending => {
            paint_message(strip, "reading the diff", theme, buf);
            return;
        },
        DataDiffBody::Failed(reason) => {
            paint_message(strip, reason, theme, buf);
            return;
        },
    };
    let halves = halves(area);
    let counts = count_runs(&sides.diff, theme);
    let path = path_runs(buffers.path_for(state.buffer), &state.name, frame);
    paint_strip(
        strip,
        &halves,
        &counts,
        sides.diff.key.is_some(),
        &path,
        buf,
    );

    let grid = Grid {
        sides,
        lead: ordinal_width(sides) + 2,
        cursor: focused.then_some(state.cursor),
        theme,
    };
    let half = |xs: &Range<u16>, y: u16| Rect::new(xs.start, y, xs.end - xs.start, 1);
    if area.height > 1 {
        let y = area.y + 1;
        match &halves {
            Halves::Wide { base, working, .. } => {
                paint_header(&grid, half(base, y), buf);
                paint_header(&grid, half(working, y), buf);
            },
            Halves::Narrow(xs) => paint_header(&grid, half(xs, y), buf),
        }
    }

    let pairs = sides.diff.rows.iter().enumerate().skip(state.scroll);
    for (y, (index, pair)) in (area.y + HEAD_ROWS..area.bottom()).zip(pairs) {
        match &halves {
            Halves::Wide { base, working, .. } => {
                paint_half(&grid, Side::Base, half(base, y), index, pair, buf, scene);
                paint_half(
                    &grid,
                    Side::Working,
                    half(working, y),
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
                paint_half(&grid, side, half(xs, y), index, pair, buf, scene);
            },
        }
    }

    if let Halves::Wide { divider, .. } = halves {
        let style = fg_only(theme.get(scope::UI_BORDER_INACTIVE));
        for y in area.top()..area.bottom() {
            text::write_cell(buf, divider, y, DIVIDER, style);
        }
    }
}

/// The halves of `area`, two on the diff view's divider when the area is wide
/// enough for them.
fn halves(area: Rect) -> Halves {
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
    halves: &Halves,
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
    let digits = last.checked_ilog10().map_or(1, |log| log + 1);
    u16::try_from(digits).unwrap_or(u16::MAX).max(ORDINAL_MIN)
}

/// Paint the header over the half `cells`, each column's name in bold after
/// the lead.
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
    for (index, (column, &width)) in diff.columns.iter().zip(&grid.sides.widths).enumerate() {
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
        let label = chars(&column.name).saturating_add(
            marks
                .iter()
                .filter(|(shown, ..)| *shown)
                .map(|(_, mark, _)| chars(mark) + 1)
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
        text::write_str_clipped(buf, at, y, &column.name, name_style, slot.end);
        at += chars(&column.name);
        for (_, mark, style) in marks.iter().filter(|(shown, ..)| *shown) {
            text::write_str_clipped(buf, at + 1, y, mark, *style, slot.end);
            at += chars(mark) + 1;
        }
    }
}

/// Paint the half of row pair `pair`, at `index` among the pairs, that shows
/// `side`, over `cells`.
///
/// A half whose side lacks the pair's record hatches in the `diff.absent`
/// surface. Any other draws the lead and then each column's cell, a changed
/// cell tinted and the cursor's cell filled.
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
    let record = match side {
        Side::Base => pair.base,
        Side::Working => pair.working,
    };
    let Some(record) = record.filter(|_| cells.width > 0) else {
        review::paint_hatch(cells, theme.get(scope::DIFF_ABSENT), buf, scene);
        return;
    };

    let kind = pair_kind(pair);
    let (y, end) = (cells.y, cells.right());
    let text_style = match kind {
        PairKind::Same => fg_only(theme.get(scope::UI_TEXT_MUTED)),
        PairKind::Changed => fg_only(theme.get(scope::UI_TEXT)),
        PairKind::Removed | PairKind::Added => {
            let row = match kind {
                PairKind::Removed => theme.get(scope::DIFF_DATA_ROW_REMOVED),
                _ => theme.get(scope::DIFF_DATA_ROW_ADDED),
            };
            table_view::fill(buf, cells.left()..end, y, row.bg);
            Style {
                fg: row.fg.or(theme.get(scope::UI_TEXT).fg),
                ..Style::default()
            }
        },
    };
    paint_lead(grid, side, kind, record, cells, buf);

    let changed_scope = match side {
        Side::Base => scope::DIFF_DATA_CELL_REMOVED,
        Side::Working => scope::DIFF_DATA_CELL_ADDED,
    };
    let cursor_bg = theme.get(scope::UI_TABLE_COLUMN_CURSOR).bg;
    let columns = grid.sides.diff.columns.iter().zip(&grid.sides.widths);
    let mut x = cells.x.saturating_add(grid.lead);
    for (column_index, (column, &width)) in columns.enumerate() {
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
    let lane = match (side, kind) {
        (Side::Base, PairKind::Changed | PairKind::Removed) => Some(scope::DIFF_DELETED),
        (Side::Working, PairKind::Changed | PairKind::Added) => Some(scope::DIFF_ADDED),
        _ => None,
    };
    if let Some(lane) = lane {
        text::write_cell(buf, cells.x, cells.y, LANE_MARK, fg_only(theme.get(lane)));
    }

    let ordinal = format!("{:>width$}", record + 1, width = usize::from(grid.lead - 2));
    let muted = fg_only(theme.get(scope::UI_TEXT_MUTED));
    text::write_str_clipped(buf, cells.x + 1, cells.y, &ordinal, muted, cells.right());
}

/// Write `text` into the cells `slot` of row `y`, fitted to them and flush
/// right when `right` holds.
fn paint_text(text: &str, slot: Range<u16>, right: bool, style: Style, y: u16, buf: &mut Buffer) {
    let shown = table_view::fitted(text, usize::from(slot.end - slot.start));
    let at = match right {
        true => slot.end.saturating_sub(chars(&shown)).max(slot.start),
        false => slot.start,
    };
    text::write_str_clipped(buf, at, y, &shown, style, slot.end);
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

/// `style` without its background, so text written in it keeps the fill
/// under it.
fn fg_only(style: Style) -> Style {
    Style { bg: None, ..style }
}

/// The cells `text` takes, one per character, as the cell writers place it.
fn chars(text: &str) -> u16 {
    u16::try_from(text.chars().count()).unwrap_or(u16::MAX)
}
