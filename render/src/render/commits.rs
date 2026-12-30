use crate::render::{
    FrameCtx, TypeScale,
    commit_picker::{GraphPaint, graph_width, paint_commit_graph, tip_colors},
    paint::{blend, fitted_cells, render_empty_num, render_side_num, render_side_text, style_rgb},
    pane::ScreenSubject,
    picker::{PathStyles, line_strong},
    review::{
        DiffColumns, DiffDials, DiffLayout, paint_base_row, paint_marked_row, resolve_blend_bg,
    },
    text::{
        char_width, clip_to_cols, text_width, truncate_to_cols, wrap_text, write_cell, write_str,
        write_str_clipped,
    },
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::StatefulWidget,
};
use std::{collections::BTreeMap, fmt::Write, path::Path, sync::Arc};
pub(crate) use stoat_state::commit_preview::LineKind;
use stoat_state::{
    app::{SeparatorAxis, SplitSeparator},
    commit_list::{CommitListState, CommitRefs, Preview},
    commit_picker::{age_label, age_words},
    diff_map::{BaseHighlights, ChangeKind, ProseChange},
    display_map::DEFAULT_TAB_SIZE,
    git_status::StatusDials,
    host::{CommitFileChange, CommitFileChangeKind, CommitInfo},
    pane::Pane,
    review::{ReviewRow, ReviewSide},
    review_session::{DiffDocument, ReviewChunk, ReviewFile},
    theme::TypeRole,
};
use stoat_widgets::{
    bar::Bar,
    text_run::{self, TextRun, TextRunBatch},
};
use stoatty_protocol::command::panel::{
    CORNER_BOTTOM_LEFT, CORNER_BOTTOM_RIGHT, CORNER_TOP_LEFT, CORNER_TOP_RIGHT,
};

pub(crate) fn render_commits(
    pane: &Pane,
    state: &mut CommitListState,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) {
    let theme = frame.theme;
    let workspace_root = frame.workspace_root;
    let inner = pane.area;

    let Some(left_area) = commits_list_rect(pane.area, frame.commits_split) else {
        return;
    };
    let sep_x = left_area.x + left_area.width;

    let sep_style = theme.get(stoat_state::theme::scope::UI_TEXT_MUTED);
    crate::render::chrome::vline(buf, sep_x, inner.y, inner.height, sep_style, &mut *scene);

    state.viewport_rows = left_area.height as usize;
    state.ensure_selected_visible(state.viewport_rows);
    if let Some(header) = commits_header_rect(pane.area, frame.commits_split) {
        render_graph_header(state, theme, header, buf, &mut *scene);
    }
    render_commit_list_pane(state, theme, left_area, buf, &mut *scene);

    if let Some(right_area) = commits_detail_rect(pane.area, frame.commits_split) {
        render_commit_detail_pane(
            state,
            workspace_root,
            theme,
            right_area,
            frame.preview_dials,
            buf,
            scene,
        );
    }
}

/// The selected commit, as a commits pane's status row names it after the
/// commits screen, with a merge's count of parents as a remark.
pub(crate) fn status_subject(state: &CommitListState) -> Option<ScreenSubject<'_>> {
    state
        .commits
        .get(state.selected)
        .map(|commit| ScreenSubject {
            name: &commit.short_sha,
            note: (commit.parents.len() >= 2)
                .then(|| format!("merge \u{b7} {} parents", commit.parents.len())),
        })
}

/// Narrowest the commit list gets, however far the separator is dragged toward
/// it. A sha, a relative date, and a few words of summary is the least that
/// still identifies a row.
pub const MIN_LIST_COLUMNS: u16 = 22;

/// Narrowest the detail pane gets, the counterpart floor on the other side of
/// the one-column separator.
pub(crate) const MIN_DETAIL_COLUMNS: u16 = 11;

/// Cells a row's summary keeps beside its badges and its author and age
/// columns, enough for a few words of it.
const MIN_SUMMARY_COLUMNS: u16 = 8;

/// Cells a file's path keeps beside its counts and its stat bar.
///
/// A path that wraps in fewer cells would break after every few chars, so there
/// a file shows by its name alone.
const MIN_PATH_COLUMNS: u16 = 8;

/// Fewest rows under a commit's header that its files table shares with the
/// preview. Of fewer it takes as many as its files need.
const MIN_SPLIT_ROWS: u16 = 8;

/// Cells the author column takes, for two initials.
const INITIALS_COLUMNS: u16 = 2;

/// Cells the age column takes, the longest label [`age_label`] gives.
const AGE_COLUMNS: u16 = 4;

/// Cells the author and age columns take at a row's right end: a gap before
/// each and one cell after the age.
const META_COLUMNS: u16 = 1 + INITIALS_COLUMNS + 1 + AGE_COLUMNS + 1;

/// Cells between two badges, and between the last badge and the summary.
const BADGE_GAP: u16 = 1;

/// Share of a local branch's lane color mixed into its badge's fill, in
/// percent.
const BADGE_TINT_PERCENT: u16 = 12;

/// Share of a remote or tag badge's color mixed into its ring, in percent.
///
/// Light enough to frame the name without competing with it.
pub const RING_PERCENT: u16 = 40;

/// Thickness of a badge's ring, in sixteenths of a cell.
const RING_STROKE: u16 = 1;

/// Cells the commits view's text rows stand in from each side of their pane,
/// such as the graph header and the detail header.
pub const TEXT_INSET: u16 = 1;

/// Rows the graph island's header takes above the commit rows.
const GRAPH_HEADER_ROWS: u16 = 1;

/// Branch tips the graph header's legend names at most.
const LEGEND_TIPS: usize = 4;

/// Width of a legend swatch in sixteenths, set in from both sides of its cell.
pub const SWATCH_WIDTH: u16 = 14;

/// Height of a legend swatch in sixteenths, centered in its row.
pub const SWATCH_HEIGHT: u16 = 2;

/// Thickness of the graph header's rule, in sixteenths of a cell.
pub const RULE_STROKE: u16 = 1;

/// Cells between the pieces of the detail header's meta row.
const META_GAP: u16 = 1;

/// Rows the detail header gives a commit's message body at most.
///
/// Enough for a short paragraph, while a long body leaves the files table and
/// the diff their room.
const BODY_ROWS: usize = 4;

/// Cells a file row's stat bar takes inside stoatty.
pub const STAT_BAR_CELLS: u16 = 7;

/// Height of a stat bar in sixteenths of a cell, centered in its row.
pub const STAT_BAR_HEIGHT: u16 = 4;

/// The radius a stat bar's track rounds its ends at, in logical pixels.
///
/// At a 9 by 18 pixel cell it is half the track's height, so each end of the
/// track draws as a half circle.
const STAT_BAR_RADIUS: u8 = 2;

/// The keys the commits view's preview answers, each a bound key and the word
/// for what it does.
///
/// Written out rather than read from the keymap, as a modal's footer hints
/// are, so the label names the default bindings.
const PREVIEW_HINTS: [(&str, &str); 2] = [("C-d/C-u", "scroll"), ("Enter", "review")];

/// The text between two of the preview's hints.
const HINT_SEPARATOR: &str = " \u{b7} ";

/// Width of a preview row's lane bar in sixteenths of a cell, the Commits
/// board's 3 px.
const LANE_BAR_WIDTH: u16 = 6;

/// The commit list's rows within an overlay pane, or `None` when the pane is
/// too small. Shared by the renderer, the smooth-scroll emit, and the pointer,
/// so the pooled region and a pressed row match the painted rows.
///
/// The rows start under the graph island's header row, which
/// [`commits_header_rect`] places. So a glide leaves the header out of the
/// pooled region, and a press maps to the row under the pointer.
///
/// `split` is the dragged share of the body, in
/// [`SHARE_SCALE`](stoat_state::picker::SHARE_SCALE) units, `None` until the
/// reader drags the separator.
pub fn commits_list_rect(pane_area: Rect, split: Option<u16>) -> Option<Rect> {
    let inner = pane_area;
    if inner.width < 10 || inner.height <= GRAPH_HEADER_ROWS {
        return None;
    }
    let left_w = commit_list_width(inner.width, split);
    Some(Rect::new(
        inner.x,
        inner.y + GRAPH_HEADER_ROWS,
        left_w,
        inner.height - GRAPH_HEADER_ROWS,
    ))
}

/// The graph island's header row above the commit rows, or `None` when the
/// pane has no room for the list.
pub fn commits_header_rect(pane_area: Rect, split: Option<u16>) -> Option<Rect> {
    let list = commits_list_rect(pane_area, split)?;
    Some(Rect::new(
        list.x,
        list.y - GRAPH_HEADER_ROWS,
        list.width,
        GRAPH_HEADER_ROWS,
    ))
}

/// The detail pane's rectangle within an overlay pane, right of the
/// separator, or `None` when the pane is too small to carry one.
///
/// The counterpart to [`commits_list_rect`], so the paint and the hit test
/// read one geometry and a wheel lands on the pane the reader sees.
pub fn commits_detail_rect(pane_area: Rect, split: Option<u16>) -> Option<Rect> {
    let inner = pane_area;
    let list = commits_list_rect(pane_area, split)?;
    let width = inner.width.saturating_sub(list.width + 1);
    (width > 0).then(|| Rect::new(list.x + list.width + 1, inner.y, width, inner.height))
}

/// The commits list/detail separator, or `None` when the pane is too small to
/// carry two panes.
///
/// Built from the same inputs the renderer reads, so a hit-test lands on the
/// line the reader sees.
pub fn commits_separator(pane_area: Rect, split: Option<u16>) -> Option<SplitSeparator> {
    let inner = pane_area;
    let list = commits_list_rect(pane_area, split)?;
    Some(SplitSeparator {
        axis: SeparatorAxis::Columns,
        line: list.x + list.width,
        span: inner.y..inner.y + inner.height,
        body: inner.x..inner.x + inner.width,
        min_list: MIN_LIST_COLUMNS,
        min_preview: MIN_DETAIL_COLUMNS,
    })
}

/// Columns the list takes out of `total`, floored and capped so both panes
/// keep their minimum whatever `split` asks for.
///
/// With no dragged share the list takes four sevenths, the share the Commits
/// board gives its graph island, so a summary reads whole beside its graph.
///
/// The share divides truncating, which is what [`SplitSeparator::share_at`]
/// rounds up against, so a dragged separator lands on the cell the pointer left
/// it on rather than a column short.
fn commit_list_width(total: u16, split: Option<u16>) -> u16 {
    let widest = total.saturating_sub(MIN_DETAIL_COLUMNS + 1);
    let target = match split {
        Some(share) => crate::render::picker::share_of(total, share),
        None => (total as u32 * 4 / 7) as u16,
    };
    target.max(MIN_LIST_COLUMNS).min(widest)
}

fn render_commit_list_pane(
    state: &CommitListState,
    theme: &stoat_state::theme::Theme,
    area: Rect,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) {
    let top = state.scroll_top.min(state.commits.len().saturating_sub(1));
    paint_commit_rows(state, area, top, theme, true, buf, scene);
}

/// Paint the graph island's header into `row`.
///
/// The row reads `graph` in bold, then a legend that pairs lanes with the
/// branch tips in them, each a swatch in the lane's tip color and the tip's
/// name in `ui.text.muted`. [`legend_tips`] picks the entries. An entry that
/// does not fit stays off the row with every entry after it.
///
/// Inside stoatty each swatch is a sub-cell bar, and a hairline in
/// `ui.surface.raised` underlines the row. A plain terminal draws the swatch
/// as a line glyph and no rule.
fn render_graph_header(
    state: &CommitListState,
    theme: &stoat_state::theme::Theme,
    row: Rect,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) {
    use stoat_state::theme::scope as s;
    let end_x = row.x + row.width;
    let bold = theme.get(s::UI_TEXT).add_modifier(Modifier::BOLD);
    let x0 = row.x + TEXT_INSET;
    write_str_clipped(buf, x0, row.y, "graph", bold, end_x);

    let muted = theme.get(s::UI_TEXT_MUTED);
    let tip_color = tip_colors(theme, state.graph.1);
    let live = scene.live();
    let mut x = x0 + "graph".len() as u16 + 1;
    for (lane, name) in legend_tips(state) {
        let width = 1 + text_width(name) as u16;
        if x.saturating_add(width) > end_x {
            break;
        }

        let color = tip_color(lane);
        match live {
            true => Bar {
                x: ((16 - SWATCH_WIDTH) / 2) as i16,
                y: ((16 - SWATCH_HEIGHT) / 2) as i16,
                width: SWATCH_WIDTH,
                height: SWATCH_HEIGHT,
                color,
                radius: 0,
                corners: 0,
            }
            .render(Rect::new(x, row.y, 1, 1), buf, &mut *scene),
            false => {
                let [r, g, b] = color;
                let swatch = Style::new().fg(Color::Rgb(r, g, b));
                write_cell(buf, x, row.y, '\u{2501}', swatch);
            },
        }
        write_str(buf, x + 1, row.y, name, muted);
        x += width + 1;
    }

    if let Some(color) = style_rgb(theme.get(s::UI_SURFACE_RAISED).bg) {
        Bar {
            x: 0,
            y: (16 - RULE_STROKE) as i16,
            width: row.width * 16,
            height: RULE_STROKE,
            color,
            radius: 0,
            corners: 0,
        }
        .render(row, buf, scene);
    }
}

/// The legend entries of the graph header, as `(lane, name)` pairs.
///
/// One entry stands for each lane that holds a local branch tip among the
/// loaded rows, lanes in order, at most [`LEGEND_TIPS`] of them. Each names
/// the first branch at the topmost tip in its lane.
pub fn legend_tips(state: &CommitListState) -> Vec<(u16, &str)> {
    let mut by_lane: BTreeMap<u16, &str> = BTreeMap::new();
    for (commit, row) in state.commits.iter().zip(&state.graph.0) {
        if let Some(name) = state
            .refs
            .local
            .get(&commit.sha)
            .and_then(|names| names.first())
        {
            by_lane.entry(row.node_lane).or_insert(name);
        }
    }
    by_lane.into_iter().take(LEGEND_TIPS).collect()
}

/// Paint the commit list into `area` starting at row `start_row`, with the
/// selected row highlighted and a trailing load/end marker.
///
/// The lane graph takes a column at the left and the rows take the rest, as the
/// commit picker's table sits right of its graph. HEAD, the commit the list's
/// walk starts from, is the first row.
///
/// A row reads its sha, the badges of the refs that point at it, and its
/// summary, which a merge's row paints in the metadata color. The author's
/// initials and the commit's age close the row where the list has room for
/// them beside a few words of summary.
///
/// Shared by the live list, which derives `start_row` from `scroll_top`, and the
/// smooth-scroll pool, which paints absolute pages, so both render identical
/// rows. The selected row's accent bar and the graph's strokes go into `scene`.
///
/// With `panels`, a filled badge's box goes through
/// [`chip_cells`](crate::render::chrome::chip_cells). A pool page captures no
/// panel, so a page passes `false` and paints the box into the badge's cells.
pub(crate) fn paint_commit_rows(
    state: &CommitListState,
    area: Rect,
    start_row: usize,
    theme: &stoat_state::theme::Theme,
    panels: bool,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) {
    use stoat_state::theme::scope as s;
    let dim = theme.get(s::VCS_COMMIT_METADATA);
    if state.commits.is_empty() {
        let msg = if state.pending_load.is_some() {
            "loading commits..."
        } else {
            "no commits"
        };
        write_message(buf, area, area.y, msg, dim);
        return;
    }

    let (rows, lanes) = (&state.graph.0, state.graph.1);
    let graph_cells = match lanes {
        0 => 0,
        lanes => graph_width(lanes).min(area.width),
    };
    if graph_cells > 0 {
        let graph = GraphPaint {
            rows,
            lanes,
            commits: &state.commits,
            tips: &state.refs.local,
            background: style_rgb(theme.get(s::UI_BACKGROUND).bg),
            head: state.commits.first().map(|commit| commit.sha.as_str()),
        };
        let column = Rect::new(area.x, area.y, graph_cells, area.height);
        paint_commit_graph(&graph, start_row, column, theme, buf, &mut *scene);
    }
    let area = Rect::new(
        area.x + graph_cells,
        area.y,
        area.width - graph_cells,
        area.height,
    );

    let sel_style = theme.list_selected(stoat_state::theme::scope::UI_SELECTION_REVERSED);
    let sha_style = theme.get(s::VCS_COMMIT_SHA);
    let summary_style = theme.get(s::VCS_COMMIT_SUMMARY);
    let badge_styles = BadgeStyles::new(theme);
    let tip_color = tip_colors(theme, lanes);

    let top = start_row.min(state.commits.len());
    let rows_visible = area.height as usize;
    let end = (top + rows_visible).min(state.commits.len());
    let area_end = area.x + area.width;

    for (i, commit) in state.commits[top..end].iter().enumerate() {
        let index = top + i;
        let y = area.y + i as u16;
        let is_selected = index == state.selected;
        // The selected row's own fill carries it, so its text drops the column
        // colors, as the commit picker's does. The badges keep theirs.
        let pick = |style: Style| if is_selected { sel_style } else { style };

        if is_selected && area.width > 0 {
            for x in area.x..area_end {
                buf[(x, y)].set_style(sel_style);
            }
            crate::render::chrome::selection_bar(area.x, y, theme, buf, scene);
        }

        let sha = &commit.short_sha;
        let sha_len = sha.len().min(area.width as usize);
        write_str(buf, area.x, y, &sha[..sha_len], pick(sha_style));

        let text_x = area.x + sha_len as u16 + 1;
        let summary_end =
            match area_end.saturating_sub(text_x) >= MIN_SUMMARY_COLUMNS + META_COLUMNS {
                true => {
                    let age_end = area_end - 1;
                    let age = age_label(state.now_epoch, commit.time);
                    write_right(buf, age_end, y, AGE_COLUMNS, &age, pick(dim));
                    let author = initials(&commit.author_name);
                    let author_end = age_end - AGE_COLUMNS - 1;
                    write_right(buf, author_end, y, INITIALS_COLUMNS, &author, pick(dim));
                    area_end - META_COLUMNS
                },
                false => area_end,
            };

        let badges = BadgeRow {
            x: text_x,
            end: summary_end,
            y,
            lane_color: tip_color(rows.get(index).map_or(0, |row| row.node_lane)),
            panels,
        };
        let summary_x = paint_badges(
            row_badges(&state.refs, &commit.sha),
            badges,
            &badge_styles,
            buf,
            &mut *scene,
        );

        let room = summary_end.saturating_sub(summary_x);
        if room > 0 {
            let summary = truncate_to_cols(&commit.summary, room as usize);
            let style = match commit.parents.len() >= 2 {
                true => dim,
                false => summary_style,
            };
            write_str(buf, summary_x, y, &summary, pick(style));
        }
    }

    if state.pending_load.is_some() && end == state.commits.len() && end - top < rows_visible {
        let y = area.y + (end - top) as u16;
        write_message(buf, area, y, "loading more...", dim);
    } else if state.reached_end && end == state.commits.len() && end - top < rows_visible {
        let y = area.y + (end - top) as u16;
        write_message(buf, area, y, "(end of history)", dim);
    }
}

/// Write `message`, a line that stands in for content, on row `y` of `area`, cut
/// at the area's right edge.
fn write_message(buf: &mut Buffer, area: Rect, y: u16, message: &str, style: Style) {
    write_str_clipped(buf, area.x, y, message, style, area.right());
}

/// One ref badge beside a commit row.
#[derive(Clone, Copy)]
struct RefBadge<'a> {
    kind: RefKind,
    /// The text before the name, such as a tag's mark.
    prefix: &'static str,
    name: &'a str,
}

impl RefBadge<'_> {
    fn cols(&self) -> usize {
        self.prefix.chars().count() + text_width(self.name)
    }
}

#[derive(Clone, Copy)]
enum RefKind {
    Head,
    Local,
    Remote,
    Tag,
}

/// The badge colors one paint of the list shares, read from the theme once.
struct BadgeStyles {
    head: Style,
    remote: Style,
    tag: Style,
    /// The list's background, which a local badge's fill and a ring mix their
    /// color into.
    ground: Option<[u8; 3]>,
}

impl BadgeStyles {
    fn new(theme: &stoat_state::theme::Theme) -> Self {
        use stoat_state::theme::scope as s;
        Self {
            head: theme.get(s::VCS_REF_HEAD),
            remote: theme.get(s::VCS_REF_REMOTE),
            tag: theme.get(s::VCS_REF_TAG),
            ground: style_rgb(theme.get(s::UI_BACKGROUND).bg),
        }
    }

    /// The style a `kind` badge paints with, a local branch's in `lane_color`.
    fn style(&self, kind: RefKind, lane_color: [u8; 3]) -> Style {
        match kind {
            RefKind::Head => self.head,
            RefKind::Remote => self.remote,
            RefKind::Tag => self.tag,
            RefKind::Local => {
                let [r, g, b] = lane_color;
                let style = Style::new()
                    .fg(Color::Rgb(r, g, b))
                    .add_modifier(Modifier::BOLD);
                match self.ground {
                    Some(ground) => {
                        let [r, g, b] = blend(ground, lane_color, BADGE_TINT_PERCENT);
                        style.bg(Color::Rgb(r, g, b))
                    },
                    None => style,
                }
            },
        }
    }

    /// The color of the hairline ring around a `kind` badge.
    ///
    /// Only a remote or a tag badge, which has no fill of its own, takes a
    /// ring. `None` for the rest, and where the theme gives no RGB to mix.
    fn ring(&self, kind: RefKind) -> Option<[u8; 3]> {
        let fg = match kind {
            RefKind::Remote => self.remote.fg,
            RefKind::Tag => self.tag.fg,
            RefKind::Head | RefKind::Local => return None,
        };
        Some(blend(self.ground?, style_rgb(fg)?, RING_PERCENT))
    }
}

/// Where one row's badges go.
#[derive(Clone, Copy)]
struct BadgeRow {
    x: u16,
    /// The column where the summary's room ends.
    end: u16,
    y: u16,
    /// The color of the lane the row's node sits in.
    lane_color: [u8; 3],
    /// Whether a filled badge's box draws as a chip panel.
    panels: bool,
}

/// The badges of the row that shows `sha`, in the order the row paints them:
/// HEAD, then local branches, remote-tracking branches, and tags.
///
/// The head badge names the branch HEAD is on, so that branch takes no local
/// badge of its own.
fn row_badges<'a>(refs: &'a CommitRefs, sha: &str) -> impl Iterator<Item = RefBadge<'a>> {
    let at_head = refs.head.as_deref() == Some(sha);
    let checked_out = refs.head_branch.as_deref().filter(|_| at_head);
    let head = at_head.then_some(match checked_out {
        Some(branch) => RefBadge {
            kind: RefKind::Head,
            prefix: "HEAD \u{2192} ",
            name: branch,
        },
        None => RefBadge {
            kind: RefKind::Head,
            prefix: "HEAD",
            name: "",
        },
    });

    let named = |names: Option<&'a Vec<String>>, kind: RefKind, prefix: &'static str| {
        names.into_iter().flatten().map(move |name| RefBadge {
            kind,
            prefix,
            name: name.as_str(),
        })
    };
    let local = named(refs.local.get(sha), RefKind::Local, "")
        .filter(move |badge| Some(badge.name) != checked_out);
    let remote = named(refs.remote.get(sha), RefKind::Remote, "");
    let tags = named(refs.tags.get(sha), RefKind::Tag, "\u{25c6} ");
    head.into_iter().chain(local).chain(remote).chain(tags)
}

/// Paint one row's badges from `row.x`, and return the column the summary
/// starts at.
///
/// A badge is its text with one cell of padding at each end. A badge that
/// leaves the summary fewer than [`MIN_SUMMARY_COLUMNS`] cells before
/// `row.end` stays off the row, with every badge after it, so the badges that
/// show keep their order.
///
/// With [`BadgeRow::panels`], a filled badge's box goes through
/// [`chip_cells`](crate::render::chrome::chip_cells).
fn paint_badges<'a>(
    badges: impl Iterator<Item = RefBadge<'a>>,
    row: BadgeRow,
    styles: &BadgeStyles,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) -> u16 {
    let mut x = row.x;
    for badge in badges {
        let width = badge.cols() + 2;
        let summary_x = x as usize + width + BADGE_GAP as usize;
        if summary_x + MIN_SUMMARY_COLUMNS as usize > row.end as usize {
            break;
        }

        let cells = Rect::new(x, row.y, width as u16, 1);
        let style = match row.panels {
            true => crate::render::chrome::chip_cells(
                cells,
                styles.style(badge.kind, row.lane_color),
                scene,
            ),
            false => styles.style(badge.kind, row.lane_color),
        };
        for col in cells.x..cells.right() {
            buf[(col, row.y)].set_char(' ').set_style(style);
        }
        write_str(buf, x + 1, row.y, badge.prefix, style);
        let name_x = x + 1 + badge.prefix.chars().count() as u16;
        write_str(buf, name_x, row.y, badge.name, style);

        if let Some(color) = styles.ring(badge.kind) {
            ring(cells, color, buf, scene);
        }
        x = summary_x as u16;
    }
    x
}

/// Frame `cells` with a hairline in `color`.
///
/// The ring stands one stroke in from the row's top and bottom, so the rings
/// of badges on neighbouring rows stay apart.
fn ring(cells: Rect, color: [u8; 3], buf: &mut Buffer, scene: &mut stoat_widgets::ApcScene) {
    let span = cells.width * 16;
    let tall = 16 - 2 * RING_STROKE;
    let (top, bottom) = (RING_STROKE as i16, tall as i16);
    let sides = [
        (0, top, span, RING_STROKE),
        (0, bottom, span, RING_STROKE),
        (0, top, RING_STROKE, tall),
        ((span - RING_STROKE) as i16, top, RING_STROKE, tall),
    ];
    for (x, y, width, height) in sides {
        Bar {
            x,
            y,
            width,
            height,
            color,
            radius: 0,
            corners: 0,
        }
        .render(cells, buf, scene);
    }
}

/// The initials the author column shows for `name`, at most two letters.
///
/// A name of two or more words gives the first letters of its first and last
/// words, and a one-word name its first two letters, so "Ada Lovelace" reads
/// `AL` and "Lee" reads `LE`.
fn initials(name: &str) -> String {
    let mut words = name.split_whitespace();
    let first = words.next().unwrap_or_default();
    let letters = match words.next_back() {
        Some(last) => [first.chars().next(), last.chars().next()],
        None => {
            let mut chars = first.chars();
            [chars.next(), chars.next()]
        },
    };
    letters
        .into_iter()
        .flatten()
        .flat_map(char::to_uppercase)
        .take(INITIALS_COLUMNS as usize)
        .collect()
}

/// Write `text` so its last cell is the one before `end`, cut to its first
/// `width` cells.
fn write_right(buf: &mut Buffer, end: u16, y: u16, width: u16, text: &str, style: Style) {
    let text = clip_to_cols(text, width as usize);
    let cols = text_width(text) as u16;
    write_str(buf, end.saturating_sub(cols), y, text, style);
}

/// Paint the selected commit's header, files table, and diff preview into
/// `area`.
///
/// A label row names the file the preview stands on. The preview takes the
/// pane's full width, and the rows above it stand one cell in from each side.
/// Of many files the table shows the ones around the previewed one, so that the
/// preview keeps its rows.
fn render_commit_detail_pane(
    state: &mut CommitListState,
    workspace_root: &Path,
    theme: &stoat_state::theme::Theme,
    area: Rect,
    dials: PreviewDials,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) {
    let dim = theme.get(stoat_state::theme::scope::VCS_COMMIT_METADATA);
    let half = (area.height / 2).max(1);
    state.half_page = [half; 2];
    let Some(commit) = state.commits.get(state.selected) else {
        write_message(buf, area, area.y, "no selection", dim);
        return;
    };
    let sha = commit.sha.clone();
    let text_area = Rect::new(
        area.x + TEXT_INSET,
        area.y,
        area.width.saturating_sub(2 * TEXT_INSET),
        area.height,
    );
    let header_rows = render_commit_header(state, commit, theme, text_area, buf, scene);

    let end_y = area.y + area.height;
    let files_y = area.y + header_rows + 1;
    if files_y >= end_y {
        return;
    }
    let changes = state.summaries.get(&sha);
    let listed = changes.map_or(&[][..], Vec::as_slice);
    let (built, document) = match state.preview_sessions.get(&sha) {
        Preview::Built(document) => (true, Some(Arc::clone(document))),
        Preview::Empty => (true, None),
        Preview::Unbuilt => (false, None),
    };
    let files = built.then(|| preview_files(listed, document.as_deref()));

    let table_rows = most_table_rows(end_y - files_y, files.as_deref());
    let table = Rect::new(area.x, files_y, area.width, table_rows);
    let files_rows = changes.map_or(1, |changes| {
        files_table_rows(changes, workspace_root, table, scene.live())
    });
    let label_y = files_y + files_rows + 1;
    let preview_area = Rect::new(
        area.x,
        label_y + 1,
        area.width,
        end_y.saturating_sub(label_y + 1),
    );
    if let Some(files) = &files {
        // Clamped here, where the diff's line count and the pane's height
        // are both known. Written back so the wheel and the keys step from
        // the offset actually painted rather than past the last page.
        state.preview_scroll =
            clamped_line_scroll(files, state.preview_scroll, preview_area.height);
    }
    let shown = files
        .as_deref()
        .and_then(|files| file_at_line(files, state.preview_scroll));
    let current = shown.map(|(file, _)| file);

    let files_area = Rect::new(area.x, files_y, area.width, files_rows);
    match changes {
        Some(changes) => {
            let listed = render_commit_files(
                changes,
                current,
                workspace_root,
                theme,
                files_area,
                buf,
                &mut *scene,
            );
            if let Some(files) = &files {
                let (scroll, rows) = (state.preview_scroll, preview_area.height);
                state.half_page = half_page_steps(files, listed, scroll, half, rows);
            }
        },
        None => write_message(buf, text_area, files_y, "loading summary...", dim),
    }

    if label_y >= end_y {
        return;
    }
    let label = Rect::new(text_area.x, label_y, text_area.width, 1);
    let path = current.map(|file| listed[file].rel_path.to_string_lossy());
    render_preview_label(path.as_deref(), theme, label, buf);
    if preview_area.height == 0 {
        return;
    }
    let message = match (files, shown) {
        (None, _) => "loading preview...",
        (Some(_), None) => "no changes",
        (Some(files), Some((file, skip))) => match (document, files[file].diff) {
            (Some(document), Some(file)) => {
                render_file_preview(
                    &document,
                    file,
                    skip,
                    theme,
                    preview_area,
                    dials,
                    buf,
                    scene,
                );
                return;
            },
            _ => "no lines to show",
        },
    };
    write_message(buf, text_area, preview_area.y, message, dim);
}

/// Paint the header of `commit`, a commit of `state`'s list, into `area`, and
/// return the rows it took.
///
/// The first row is the summary in bold, and the second its meta row, which
/// [`paint_commit_meta`] lays out. The message body that `state` holds for the
/// commit follows in `ui.text.dim`, word-wrapped into at most [`BODY_ROWS`]
/// rows.
fn render_commit_header(
    state: &CommitListState,
    commit: &CommitInfo,
    theme: &stoat_state::theme::Theme,
    area: Rect,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) -> u16 {
    use stoat_state::theme::scope as s;
    if area.width == 0 || area.height == 0 {
        return 0;
    }
    let end_x = area.x + area.width;
    let bold = theme.get(s::UI_TEXT).add_modifier(Modifier::BOLD);
    write_str_clipped(buf, area.x, area.y, &commit.summary, bold, end_x);
    if area.height == 1 {
        return 1;
    }

    let meta = Rect::new(area.x, area.y + 1, area.width, 1);
    paint_commit_meta(
        commit,
        &state.refs,
        state.now_epoch,
        theme,
        meta,
        buf,
        scene,
    );

    let room = usize::from(area.height - 2);
    let lines = state
        .bodies
        .get(&commit.sha)
        .map_or_else(Vec::new, |body| body_rows(body, usize::from(area.width)));
    let dim = theme.get(s::UI_TEXT_DIM);
    for (row, line) in lines.iter().take(room).enumerate() {
        write_str_clipped(buf, area.x, area.y + 2 + row as u16, line, dim, end_x);
    }
    2 + lines.len().min(room) as u16
}

/// Paint the meta row of `commit` into `row`.
///
/// The row reads the short sha, the author, and the age in words, then a
/// divider and a chip per parent. A chip reads the parent's number, its short
/// sha, and the first local branch that points at it. The first parent's chip
/// takes `vcs.commit.parent` and the rest `vcs.commit.parent.merged`, and its
/// box goes through [`chip_cells`](crate::render::chrome::chip_cells).
///
/// A chip that does not fit stays off the row with every chip after it. A root
/// commit has no parent, so its row ends at the age.
fn paint_commit_meta(
    commit: &CommitInfo,
    refs: &CommitRefs,
    now_epoch: i64,
    theme: &stoat_state::theme::Theme,
    row: Rect,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) {
    use stoat_state::theme::scope as s;
    let end_x = row.x + row.width;
    let meta = theme.get(s::VCS_COMMIT_METADATA);
    let age = age_words(now_epoch, commit.time);

    let mut x = row.x;
    for (text, style) in [
        (commit.short_sha.as_str(), theme.get(s::VCS_COMMIT_SHA)),
        (commit.author_name.as_str(), meta),
        (age.as_str(), meta),
    ] {
        write_str_clipped(buf, x, row.y, text, style, end_x);
        x = x.saturating_add(text_width(text) as u16 + META_GAP);
    }
    if commit.parents.is_empty() {
        return;
    }

    let divider = line_strong(theme).map_or(meta, |[r, g, b]| Style::new().fg(Color::Rgb(r, g, b)));
    write_str_clipped(buf, x, row.y, "\u{2502}", divider, end_x);
    x = x.saturating_add(1 + META_GAP);
    let label = match commit.parents.len() {
        1 => "parent",
        _ => "parents",
    };
    write_str_clipped(buf, x, row.y, label, meta, end_x);
    x = x.saturating_add(label.len() as u16 + META_GAP);

    let short_len = commit.short_sha.len();
    for (index, parent) in commit.parents.iter().enumerate() {
        let short = &parent[..short_len.min(parent.len())];
        let chip = match refs.local.get(parent).and_then(|names| names.first()) {
            Some(branch) => format!("{} \u{b7} {short} {branch}", index + 1),
            None => format!("{} \u{b7} {short}", index + 1),
        };
        let width = text_width(&chip) as u16 + 2;
        if x.saturating_add(width) > end_x {
            break;
        }

        let style = match index {
            0 => theme.get(s::VCS_COMMIT_PARENT),
            _ => theme.get(s::VCS_COMMIT_PARENT_MERGED),
        };
        let style = crate::render::chrome::chip_cells(Rect::new(x, row.y, width, 1), style, scene);
        for col in x..x + width {
            buf[(col, row.y)].set_char(' ').set_style(style);
        }
        write_str(buf, x + 1, row.y, &chip, style);
        x += width + META_GAP;
    }
}

/// The message `body` word-wrapped to `width` cells, in at most [`BODY_ROWS`]
/// rows.
///
/// Its line breaks reflow, since its author wrapped it for some other width. A
/// body that needs more rows ends its last row in an ellipsis.
fn body_rows(body: &str, width: usize) -> Vec<String> {
    let mut rows = wrap_text(body, width);
    if rows.len() <= BODY_ROWS {
        return rows;
    }

    rows.truncate(BODY_ROWS);
    if let Some(last) = rows.last_mut() {
        let kept = clip_to_cols(last, width.saturating_sub(1)).trim_end();
        *last = format!("{kept}\u{2026}");
    }
    rows
}

/// Paint `changes` into `area` as the commit's files table.
///
/// The header row reads `files` and `vs parent`, with the commit's added and
/// deleted counts at the right. A row per file follows while rows remain.
///
/// A file row reads its kind letter in the diff color of its change, its
/// directory in `ui.text.muted` and its name, then its counts, in columns as
/// wide as the widest count. Inside stoatty a stat bar closes the row. A narrow
/// table leaves the bars off, and then the counts, as [`file_columns`] decides.
///
/// A path too long for its column breaks after a `/` onto later lines under
/// the Wrap Mark, and the letter, the counts, and the stat bar stay on its
/// first line. A column too narrow to break one shows the file's name. The row
/// of `current`, the file the preview stands on, fills `ui.list.current` from
/// edge to edge down every line.
///
/// Of more files than `area` has rows for, the ones around `current` show.
/// Returns the files that show whole, with `current` also where it is cut.
fn render_commit_files(
    changes: &[CommitFileChange],
    current: Option<usize>,
    workspace_root: &Path,
    theme: &stoat_state::theme::Theme,
    area: Rect,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) -> std::ops::Range<usize> {
    use stoat_state::theme::scope as s;
    if area.height == 0 || area.width <= 2 * TEXT_INSET {
        return 0..0;
    }
    let columns = file_columns(changes, area, scene.live());
    let (x0, end_x) = (columns.x0, columns.end_x);
    let muted = theme.get(s::UI_TEXT_MUTED);
    let added = theme.get(s::DIFF_ADDED);
    let deleted = theme.get(s::DIFF_DELETED);

    let bold = theme.get(s::UI_TEXT).add_modifier(Modifier::BOLD);
    write_str_clipped(buf, x0, area.y, "files", bold, end_x);
    write_str_clipped(buf, x0 + 6, area.y, "vs parent", muted, end_x);
    let total_add = format!("+{}", changes.iter().map(|c| c.additions).sum::<u32>());
    let total_del = format!(
        "\u{2212}{}",
        changes.iter().map(|c| c.deletions).sum::<u32>()
    );
    let del_x = end_x.saturating_sub(total_del.chars().count() as u16);
    let add_x = del_x.saturating_sub(total_add.chars().count() as u16 + 1);
    if add_x > x0 + 6 + "vs parent".len() as u16 {
        write_str(buf, add_x, area.y, &total_add, added);
        write_str(buf, del_x, area.y, &total_del, deleted);
    }

    let largest = changes
        .iter()
        .map(|change| change.additions + change.deletions)
        .max()
        .unwrap_or(0);
    let current_style = theme.get(s::UI_LIST_CURRENT);
    let text = theme.get(s::UI_TEXT);
    let mark = Style {
        fg: crate::render::editor::wrap_mark_style(theme).fg,
        ..Style::default()
    };

    let room = columns.path_room();
    let (mut label, mut starts) = (String::new(), Vec::new());
    let mut y = area.y + 1;
    let first = current.map_or(0, |current| {
        first_shown_file(changes, current, workspace_root, room, area.height - 1)
    });
    let mut whole = first..first;
    for (file, change) in changes.iter().enumerate().skip(first) {
        if y >= area.bottom() {
            break;
        }
        let split = file_path_lines(change, workspace_root, room, &mut label, &mut starts);
        let lines = u16::try_from(starts.len()).unwrap_or(u16::MAX);
        if current == Some(file) {
            for row in y..y.saturating_add(lines).min(area.bottom()) {
                for col in area.x..area.x + area.width {
                    buf[(col, row)].set_style(current_style);
                }
            }
        }

        let (kind, kind_scope) = kind_mark(change.kind);
        write_cell(buf, x0, y, kind, theme.get(kind_scope));
        let styles = PathStyles {
            head: muted,
            tail: text,
            mark,
        };
        let at = (x0 + 2, y);
        crate::render::picker::write_path_lines(
            buf,
            at,
            area.bottom(),
            &label,
            split,
            &starts,
            styles,
        );

        let additions = format!("+{}", change.additions);
        write_right(buf, columns.add_end, y, columns.add_cols, &additions, added);
        let deletions = format!("\u{2212}{}", change.deletions);
        write_right(
            buf,
            columns.del_end,
            y,
            columns.del_cols,
            &deletions,
            deleted,
        );
        if columns.bar_cols > 0 {
            let cells = Rect::new(end_x - STAT_BAR_CELLS, y, STAT_BAR_CELLS, 1);
            stat_bar(cells, change, largest, theme, buf, &mut *scene);
        }
        y = y.saturating_add(lines);
        if y <= area.bottom() || current == Some(file) {
            whole.end = file + 1;
        }
    }
    whole
}

/// The letter that marks a file's kind of change, and the diff scope it paints
/// in.
fn kind_mark(kind: CommitFileChangeKind) -> (char, &'static str) {
    use stoat_state::theme::scope as s;
    match kind {
        CommitFileChangeKind::Added => ('A', s::DIFF_ADDED),
        CommitFileChangeKind::Modified => ('M', s::DIFF_MODIFIED),
        CommitFileChangeKind::Deleted => ('D', s::DIFF_DELETED),
        CommitFileChangeKind::Renamed => ('R', s::DIFF_MOVED),
        CommitFileChangeKind::TypeChange => ('T', s::DIFF_MODIFIED),
    }
}

/// Where the columns of a files table fall, as [`file_columns`] lays them out.
///
/// Each `_end` is the column after its part, so a count right-aligns against
/// its end.
struct FileColumns {
    /// The column of a row's kind letter, inside the table's left inset.
    x0: u16,
    /// The column after the room a path's first line takes.
    path_end: u16,
    add_end: u16,
    del_end: u16,
    /// The cells the widest added count takes, its sign included, none in a
    /// table that gives its counts up.
    add_cols: u16,
    del_cols: u16,
    /// The cells the stat bar and its gap take, none outside stoatty or in a
    /// table that gives its bars up.
    bar_cols: u16,
    /// The column after a row's text, inside the table's right inset.
    end_x: u16,
}

impl FileColumns {
    /// The cells a path's first line holds, from past its kind letter's gap to
    /// the added count's gap, or to the row's end with no counts.
    fn path_room(&self) -> usize {
        usize::from(self.path_end.saturating_sub(self.x0 + 2))
    }
}

/// The columns of the files table over `changes` in `area`, with room for the
/// stat bars under a `live` scene.
///
/// The counts take columns as wide as the widest count, and a path takes the
/// room left of them. A table that would leave a path fewer than
/// [`MIN_PATH_COLUMNS`] cells gives its stat bars up, and then its counts.
fn file_columns(changes: &[CommitFileChange], area: Rect, live: bool) -> FileColumns {
    let count_cols = |count: fn(&CommitFileChange) -> u32| {
        changes
            .iter()
            .map(|change| {
                count(change)
                    .checked_ilog10()
                    .map_or(1, |log| log as u16 + 1)
                    + 1
            })
            .max()
            .unwrap_or(2)
    };
    let (add_cols, del_cols) = (count_cols(|c| c.additions), count_cols(|c| c.deletions));

    let x0 = area.x + TEXT_INSET;
    let end_x = (area.x + area.width).saturating_sub(TEXT_INSET);
    let spare = end_x.saturating_sub(x0 + 2 + MIN_PATH_COLUMNS);
    let counts = add_cols + del_cols + 2;
    if spare < counts {
        return FileColumns {
            x0,
            path_end: end_x,
            add_end: end_x,
            del_end: end_x,
            add_cols: 0,
            del_cols: 0,
            bar_cols: 0,
            end_x,
        };
    }

    let bar_cols = match live && spare > counts + STAT_BAR_CELLS {
        true => STAT_BAR_CELLS + 1,
        false => 0,
    };
    let del_end = end_x - bar_cols;
    let add_end = del_end - del_cols - 1;
    let path_end = add_end - add_cols - 1;
    FileColumns {
        x0,
        path_end,
        add_end,
        del_end,
        add_cols,
        del_cols,
        bar_cols,
        end_x,
    }
}

/// Write `change`'s path, as the table shows it under `workspace_root`, into
/// `label`, and into `starts` the char each of its lines starts at with `room`
/// cells on the first, answering the chars of its directory through its last
/// `/`.
///
/// A later line holds [`WRAP_INDENT`](crate::render::picker::WRAP_INDENT)
/// cells fewer, as [`label_lines`](crate::render::picker::label_lines) breaks a
/// path. A longer path in a room under [`MIN_PATH_COLUMNS`] shows as its file's
/// name, cut to the room, so the row keeps one line rather than a line for
/// every few chars.
fn file_path_lines(
    change: &CommitFileChange,
    workspace_root: &Path,
    room: usize,
    label: &mut String,
    starts: &mut Vec<usize>,
) -> usize {
    label.clear();
    label.push_str(&stoat_state::paths::display_relative(
        &change.rel_path,
        workspace_root,
    ));
    if room < usize::from(MIN_PATH_COLUMNS) && text_width(label) > room {
        let name = label.rfind('/').map_or(0, |at| at + 1);
        *label = fitted_cells(&label[name..], room).into_owned();
    }
    crate::render::picker::label_lines(label, true, room, char_width, starts);
    label
        .rfind('/')
        .map_or(0, |at| label[..=at].chars().count())
}

/// The first file that a files table with `rows` rows under its header shows,
/// so that the file at index `current` stands in the middle of them.
///
/// The last page stops at the end of `changes`. A path of several lines takes as
/// many rows, and one with more lines than half of the table starts at its top.
fn first_shown_file(
    changes: &[CommitFileChange],
    current: usize,
    workspace_root: &Path,
    room: usize,
    rows: u16,
) -> usize {
    let (mut label, mut starts) = (String::new(), Vec::new());
    let mut page_to = |last: usize, rows: u16| {
        let mut left = usize::from(rows);
        let mut first = last;
        for index in (0..=last).rev() {
            file_path_lines(
                &changes[index],
                workspace_root,
                room,
                &mut label,
                &mut starts,
            );
            if starts.len() > left {
                break;
            }
            left -= starts.len();
            first = index;
        }
        first
    };
    page_to(changes.len() - 1, rows).min(page_to(current, rows.div_ceil(2)))
}

/// The most of the `rows` under a commit's header that its files table takes,
/// where `files` are the commit's files as the preview steps through them.
///
/// The table leaves the preview as many rows as the longest of `files` fills,
/// up to half of them. A preview that still builds gets its half.
fn most_table_rows(rows: u16, files: Option<&[PreviewFile]>) -> u16 {
    if rows < MIN_SPLIT_ROWS {
        return rows;
    }
    let longest = files.map_or(usize::MAX, longest_file);
    // A blank row and the label's stand between the table and the preview.
    let preview = u16::try_from(longest).unwrap_or(u16::MAX).saturating_add(2);
    (rows / 2).max(rows.saturating_sub(preview))
}

/// The rows the files table over `changes` takes in `area`, its header row and
/// every line of each file's row, at most `area`'s height.
///
/// It stops reading changes once the table fills `area`, so a commit of many
/// files costs a frame no more than the rows it shows.
fn files_table_rows(
    changes: &[CommitFileChange],
    workspace_root: &Path,
    area: Rect,
    live: bool,
) -> u16 {
    let room = file_columns(changes, area, live).path_room();
    let (mut label, mut starts) = (String::new(), Vec::new());
    let mut rows = 1u16;
    for change in changes {
        if rows >= area.height {
            break;
        }
        file_path_lines(change, workspace_root, room, &mut label, &mut starts);
        rows = rows.saturating_add(u16::try_from(starts.len()).unwrap_or(u16::MAX));
    }
    rows.min(area.height)
}

/// Draw a file row's stat bar over `cells`.
///
/// A track fills `ui.divider`, and the added and deleted shares fill over it
/// from the left, each the [`stat_share`] of its count against `largest`, the
/// largest change in the commit.
///
/// The track's ends draw round, and a share rounds the corners where it meets
/// an end of the track, as if the track clipped it.
fn stat_bar(
    cells: Rect,
    change: &CommitFileChange,
    largest: u32,
    theme: &stoat_state::theme::Theme,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) {
    use stoat_state::theme::scope as s;
    let span = cells.width * 16;
    let added = stat_share(change.additions, largest, span);
    let deleted = stat_share(change.deletions, largest, span).min(span - added);

    let y = ((16 - STAT_BAR_HEIGHT) / 2) as i16;
    for (x, width, scope) in [
        (0, span, s::UI_DIVIDER),
        (0, added, s::DIFF_ADDED),
        (added, deleted, s::DIFF_DELETED),
    ] {
        let Some(color) = style_rgb(theme.get(scope).fg).filter(|_| width > 0) else {
            continue;
        };
        let corners = track_end_corners(x, width, span);
        Bar {
            x: x as i16,
            y,
            width,
            height: STAT_BAR_HEIGHT,
            color,
            radius: if corners == 0 { 0 } else { STAT_BAR_RADIUS },
            corners,
        }
        .render(cells, buf, scene);
    }
}

/// The corners of the stretch from `x`, `width` wide, that meet an end of a
/// `span` wide stat bar track.
///
/// A stretch that meets neither end gets no corners. Its bar must draw at
/// radius 0, since a bar's empty corner mask rounds all four corners.
fn track_end_corners(x: u16, width: u16, span: u16) -> u8 {
    let left = match x {
        0 => CORNER_TOP_LEFT | CORNER_BOTTOM_LEFT,
        _ => 0,
    };
    let right = match x + width == span {
        true => CORNER_TOP_RIGHT | CORNER_BOTTOM_RIGHT,
        false => 0,
    };
    left | right
}

/// The sixteenths of a `span` wide stat bar that `count` changed lines fill,
/// rounded, in proportion to `largest`.
///
/// The commit's largest change fills the whole span. A nonzero count keeps at
/// least a sixteenth, so a one-line change still shows beside a large one.
fn stat_share(count: u32, largest: u32, span: u16) -> u16 {
    if count == 0 {
        return 0;
    }
    let scaled =
        (u64::from(count) * u64::from(span) + u64::from(largest) / 2) / u64::from(largest.max(1));
    (scaled.min(u64::from(span)) as u16).max(1)
}

/// Paint the preview's label row into `row`.
///
/// `preview` leads in bold, then `path`, the file the preview stands on, in
/// `ui.text.muted`. The preview's keys close the row at the right, each key in
/// `ui.key_label` and its word in `ui.text.muted`, where they clear the path.
fn render_preview_label(
    path: Option<&str>,
    theme: &stoat_state::theme::Theme,
    row: Rect,
    buf: &mut Buffer,
) {
    use stoat_state::theme::scope as s;
    let end_x = row.x + row.width;
    let muted = theme.get(s::UI_TEXT_MUTED);
    let bold = theme.get(s::UI_TEXT).add_modifier(Modifier::BOLD);
    write_str_clipped(buf, row.x, row.y, "preview", bold, end_x);
    let path = path.unwrap_or_default();
    let path_x = row.x + "preview".len() as u16 + META_GAP;
    write_str_clipped(buf, path_x, row.y, path, muted, end_x);

    let hints_cols: usize = PREVIEW_HINTS
        .iter()
        .map(|(key, word)| key.len() + 1 + word.len())
        .sum::<usize>()
        + HINT_SEPARATOR.chars().count() * (PREVIEW_HINTS.len() - 1);
    let hints_x = end_x.saturating_sub(hints_cols as u16);
    if hints_x <= path_x + text_width(path) as u16 {
        return;
    }

    let key_style = theme.get(s::UI_KEY_LABEL);
    let mut x = hints_x;
    for (index, (key, word)) in PREVIEW_HINTS.iter().enumerate() {
        if index > 0 {
            write_str(buf, x, row.y, HINT_SEPARATOR, muted);
            x += HINT_SEPARATOR.chars().count() as u16;
        }
        write_str(buf, x, row.y, key, key_style);
        write_str(buf, x + key.len() as u16 + 1, row.y, word, muted);
        x += (key.len() + 1 + word.len()) as u16;
    }
}

/// Paint file `file` of `doc` into `area` from its line `skip` on, one line per
/// row, as the Commits board draws its preview.
///
/// A row holds a lane mark at its left edge in the line's change color, the
/// line's number, and its text. An added line's row takes
/// `vcs.commit.row.added` and a removed line's row `vcs.commit.row.removed`.
///
/// A removed line's text takes `ui.text.dim` with no token colors, since the
/// commit leaves it behind. An added line keeps its token colors at full
/// strength, and the tint behind it marks the change. A context line recedes
/// as the commit picker's context does, so both answer the same dials.
#[allow(clippy::too_many_arguments)]
fn render_file_preview(
    doc: &DiffDocument,
    file: usize,
    skip: usize,
    theme: &stoat_state::theme::Theme,
    area: Rect,
    dials: PreviewDials,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) {
    use stoat_state::theme::scope as s;
    if area.height == 0 || area.width == 0 {
        return;
    }

    // The widest number in the whole file sets the field, so the text column
    // holds still while the preview scrolls.
    let digits = file_lines(doc, file)
        .map(|(_, side)| side.line_num)
        .max()
        .and_then(u32::checked_ilog10)
        .map_or(1, |log| log as u16 + 1);
    let num_x = area.x + 1;
    let text_x = num_x + digits + 1;
    let end_x = area.x + area.width;
    let text_width = usize::from(end_x.saturating_sub(text_x));

    let muted = theme.get(s::UI_TEXT_MUTED);
    let removed_text = theme.get(s::UI_TEXT_DIM);
    let added_bg = theme.get(s::VCS_COMMIT_ROW_ADDED).bg;
    let removed_bg = theme.get(s::VCS_COMMIT_ROW_REMOVED).bg;
    let blend_bg = resolve_blend_bg(theme);
    // line_num is 1-based, and the highlight index is 0-based per line. An off
    // syntax toggle withholds the spans, as it does in the picker's preview.
    let highlights = doc.files[file]
        .buffer_highlights
        .as_deref()
        .filter(|_| dials.syntax);
    let tokens = |side: &ReviewSide| {
        highlights
            .and_then(|lines| lines.get(side.line_num.saturating_sub(1) as usize))
            .map_or(&[][..], Vec::as_slice)
    };
    let number_scale = theme.type_scale(TypeRole::Small);
    let number_color = style_rgb(muted.fg).filter(|_| scene.live());

    let mut numbers = TextRunBatch::default();
    let mut num_text = String::new();

    let lines = file_lines(doc, file)
        .skip(skip)
        .take(usize::from(area.height));
    for (y, (kind, side)) in (area.y..).zip(lines) {
        let row_bg = match kind {
            LineKind::Context => None,
            LineKind::Added => added_bg,
            LineKind::Removed => removed_bg,
        };
        if let Some(bg) = row_bg {
            for x in area.x..end_x {
                buf[(x, y)].set_bg(bg);
            }
        }
        paint_lane(kind, side, theme, Rect::new(area.x, y, 1, 1), buf, scene);

        match number_color {
            Some(color) => {
                num_text.clear();
                write!(num_text, "{}", side.line_num).expect("writing to a String is infallible");
                let advance = text_run::advance_sixteenths(num_text.len(), number_scale);
                numbers.push(
                    Rect::new(num_x, y, 1, 1),
                    TextRun {
                        col: (digits * 16).saturating_sub(advance) as i16,
                        row: 0,
                        scale: number_scale,
                        color,
                        bg: None,
                        text: &num_text,
                        bold: false,
                        italic: false,
                        follow: 0,
                        anchor: None,
                    },
                );
            },
            None => render_side_num(
                buf,
                &mut num_text,
                num_x,
                y,
                side.line_num,
                muted,
                usize::from(digits),
            ),
        }

        let (token_spans, fallback, soften_row) = match kind {
            LineKind::Removed => (&[][..], removed_text, None),
            LineKind::Added => (tokens(side), Style::default(), None),
            LineKind::Context => (tokens(side), Style::default(), blend_bg),
        };
        paint_base_row(
            buf,
            text_x,
            y,
            &side.text,
            text_width,
            DEFAULT_TAB_SIZE,
            token_spans,
            fallback,
            &[],
            blend_bg,
            soften_row,
            None,
            dials.paint,
            false,
        );
    }
    numbers.flush(scene);
}

/// Mark the lane cell `cell` of a preview row that shows `side` as a line of
/// `kind`.
///
/// A live scene draws a bar at the cell's left edge, and a plain terminal a
/// left quarter block in the same color. A context line takes no mark. A moved
/// line takes the moved color on either side, as the split diff's gutter does.
pub(crate) fn paint_lane(
    kind: LineKind,
    side: &ReviewSide,
    theme: &stoat_state::theme::Theme,
    cell: Rect,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) {
    let Some(scope) = lane_scope(kind, side) else {
        return;
    };
    let fg = theme.get(scope).fg;
    match style_rgb(fg).filter(|_| scene.live()) {
        Some(color) => Bar {
            x: 0,
            y: 0,
            width: LANE_BAR_WIDTH,
            height: 16,
            color,
            radius: 0,
            corners: 0,
        }
        .render(cell, buf, scene),
        None => {
            let mark = Style {
                fg,
                ..Style::default()
            };
            buf[(cell.x, cell.y)].set_char('\u{258e}').set_style(mark);
        },
    }
}

/// The scope whose color marks the lane of a preview row that shows `side` as
/// a line of `kind`, or `None` for a context line, which takes no mark.
///
/// A moved line takes the moved color on either side, as the split diff's
/// gutter does.
pub(crate) fn lane_scope(kind: LineKind, side: &ReviewSide) -> Option<&'static str> {
    use stoat_state::theme::scope as s;
    match kind {
        LineKind::Context => None,
        _ if !side.moved_spans.is_empty() => Some(s::DIFF_MOVED),
        LineKind::Added => Some(s::DIFF_ADDED),
        LineKind::Removed => Some(s::DIFF_DELETED),
    }
}

/// The lines of file `file` of `doc`, in the order the commits view's preview
/// shows them.
///
/// Each hunk reads as a unified diff, so a run of changed rows shows all its
/// base lines and then all its live lines. A side-by-side row pairs the two,
/// and one column has room for only one line per row.
fn file_lines(doc: &DiffDocument, file: usize) -> impl Iterator<Item = (LineKind, &ReviewSide)> {
    doc.files[file]
        .chunks
        .iter()
        .filter_map(|chunk_id| doc.chunks.get(chunk_id))
        .flat_map(|chunk| {
            chunk.hunk.rows.chunk_by(|a, b| {
                matches!(a, ReviewRow::Changed { .. }) && matches!(b, ReviewRow::Changed { .. })
            })
        })
        .flat_map(|run| {
            let removed = run.iter().filter_map(|row| match row {
                ReviewRow::Changed { left, .. } => {
                    left.as_ref().map(|side| (LineKind::Removed, side))
                },
                ReviewRow::Context { .. } => None,
            });
            let shown = run.iter().filter_map(|row| match row {
                ReviewRow::Context { right, .. } => Some((LineKind::Context, right)),
                ReviewRow::Changed { right, .. } => {
                    right.as_ref().map(|side| (LineKind::Added, side))
                },
            });
            removed.chain(shown)
        })
}

/// A file of a commit as the commits view's preview steps through them.
struct PreviewFile {
    /// The file's index in the commit's diff, `None` for one that the diff
    /// holds no line of.
    diff: Option<usize>,
    /// The lines of the preview's scroll offset that stand on the file, at
    /// least one.
    lines: usize,
}

/// Every one of `changes` as the commits view's preview steps through them,
/// where `doc` is the commit's diff.
///
/// The diff holds no line of a moved file or an image. Such a file takes one
/// line here, so an offset stands on every file of the commit.
fn preview_files(changes: &[CommitFileChange], doc: Option<&DiffDocument>) -> Vec<PreviewFile> {
    // The diff lists its files in the order of `changes`, so a change is either
    // the next one of them or not in the diff.
    let mut diffs = doc
        .into_iter()
        .flat_map(|doc| (0..doc.files.len()).map(move |file| (doc, file)))
        .peekable();

    changes
        .iter()
        .map(|change| {
            let path = change.rel_path.to_string_lossy();
            let diff = diffs.next_if(|&(doc, file)| path == doc.files[file].rel_path);
            let lines = diff.map_or(0, |(doc, file)| file_lines(doc, file).count());
            PreviewFile {
                diff: diff.filter(|_| lines > 0).map(|(_, file)| file),
                lines: lines.max(1),
            }
        })
        .collect()
}

/// The index of the one of `files` that holds line `line` of the commits
/// view's preview, and the line's place within that file, or `None` past the
/// last line.
///
/// The preview counts every file's lines end to end, so its one scroll offset
/// names both the file the files table marks and the line the preview starts
/// on.
fn file_at_line(files: &[PreviewFile], line: usize) -> Option<(usize, usize)> {
    let mut start = 0;
    files.iter().enumerate().find_map(|(index, file)| {
        let found = (line < start + file.lines).then(|| (index, line - start));
        start += file.lines;
        found
    })
}

/// The lines of the longest of `files`.
fn longest_file(files: &[PreviewFile]) -> usize {
    files.iter().map(|file| file.lines).max().unwrap_or(0)
}

/// The lines that the half-page keys step the commits view's preview by, up and
/// down, from line `scroll` of `files`.
///
/// A step is `half`, half of the detail pane, or less so that it passes nothing
/// unseen. Over files longer than the `rows` of the preview it takes no more
/// lines than those. It ends at the latest on the first file beyond `listed`,
/// the files that the files table shows.
fn half_page_steps(
    files: &[PreviewFile],
    listed: std::ops::Range<usize>,
    scroll: usize,
    half: u16,
    rows: u16,
) -> [u16; 2] {
    let step = match rows > 0 && longest_file(files) > usize::from(rows) {
        true => half.min(rows),
        false => half,
    };
    let start = |file: usize| files[..file].iter().map(|file| file.lines).sum::<usize>();
    let up = match listed.start {
        0 => usize::MAX,
        first => (scroll + 1).saturating_sub(start(first)),
    };
    let down = match listed.end == files.len() {
        true => usize::MAX,
        false => start(listed.end).saturating_sub(scroll),
    };
    [up, down].map(|lines| step.min(u16::try_from(lines).unwrap_or(u16::MAX)).max(1))
}

/// The repo-relative path of the file that a review of `state`'s selected
/// commit opens on, the one that the commits view's preview shows.
///
/// A file with no line to show gives way to the next one that has a line, or
/// to the last of them when none follows. `None` while the preview builds, and
/// for a commit without a line to show.
pub fn file_to_review(state: &CommitListState) -> Option<&Path> {
    let sha = state.selected_sha()?;
    let Preview::Built(doc) = state.preview_sessions.get(sha) else {
        return None;
    };
    let changes = state.summaries.get(sha)?;

    let files = preview_files(changes, Some(doc));
    let (shown, _) = file_at_line(&files, state.preview_scroll)?;
    let has_lines = |&file: &usize| files[file].diff.is_some();
    let file = (shown..files.len())
        .find(has_lines)
        .or_else(|| (0..shown).rfind(has_lines))?;
    Some(&changes[file].rel_path)
}

/// `scroll` held to the lines of `files` that a commits view preview `height`
/// rows tall reaches.
///
/// The preview shows one file at a time, so the offset stops at the later of
/// two lines. The first line of the last file keeps a short last file
/// reachable. The line that fills the last page stops a long one on a full
/// page. A pane with no room for the preview stops on the last line.
fn clamped_line_scroll(files: &[PreviewFile], scroll: usize, height: u16) -> usize {
    let total: usize = files.iter().map(|file| file.lines).sum();
    let last = files.last().map_or(0, |file| file.lines);
    let page = usize::from(height).max(1);
    scroll.min((total - last).max(total.saturating_sub(page)))
}

/// Rows [`render_commit_preview`] would paint for `doc` in full in a patch
/// `width` cells wide, counting each chunk's label lines alongside its diff
/// rows.
///
/// A label's path wraps onto as many lines as `width` leaves it, so the count
/// holds for a patch painted at `width` alone. A caller's `skip_rows` is
/// measured in these rows, so this is what bounds it.
pub fn preview_row_count(doc: &DiffDocument, width: u16) -> usize {
    let (mut suffix, mut starts) = (String::new(), Vec::new());
    doc.files
        .iter()
        .flat_map(|file| file.chunks.iter().map(move |chunk_id| (file, chunk_id)))
        .filter_map(|(file, chunk_id)| Some((file, doc.chunks.get(chunk_id)?)))
        .map(|(file, chunk)| {
            chunk_label(file, chunk, width, &mut suffix, &mut starts);
            starts.len() + chunk.hunk.rows.len()
        })
        .sum()
}

/// Write the suffix of `chunk`'s label into `suffix`, ` --- n/m --- lang`,
/// and into `starts` the char each line of `file`'s path starts at in a label
/// `width` cells wide, and return the path text the label shows.
///
/// The suffix stands whole after the path's first line, so that line holds the
/// width the suffix leaves, and a later line
/// [`WRAP_INDENT`](crate::render::picker::WRAP_INDENT) cells fewer, as
/// [`label_lines`](crate::render::picker::label_lines) breaks a path. A label
/// whose suffix leaves no room shows no path, on one line.
fn chunk_label<'a>(
    file: &'a ReviewFile,
    chunk: &ReviewChunk,
    width: u16,
    suffix: &mut String,
    starts: &mut Vec<usize>,
) -> &'a str {
    suffix.clear();
    let (index, total) = (chunk.chunk_index_in_file + 1, file.chunks.len());
    let language = file.language.as_ref().map_or("", |language| language.name);
    write!(suffix, " --- {index}/{total} --- {language}")
        .expect("writing to a String is infallible");

    let room = usize::from(width).saturating_sub(suffix.chars().count());
    let path = match room {
        0 => "",
        _ => file.rel_path.as_str(),
    };
    crate::render::picker::label_lines(path, true, room, char_width, starts);
    path
}

/// The diff view's session dials, resolved for one preview paint.
///
/// A commit preview paints through `:diff-files`'s own painter, so it answers
/// `:diff-files`'s dials rather than carrying a second set. One dial serves
/// both screens, which is what keeps a step on either of them meaning the same
/// thing.
#[derive(Copy, Clone)]
pub struct PreviewDials {
    pub(crate) paint: DiffDials,
    pub(crate) syntax: bool,
}

impl PreviewDials {
    pub fn from_stoat(stoat: &stoat_state::app::Stoat) -> Self {
        Self {
            paint: DiffDials::from_stoat(stoat),
            syntax: stoat.diff_syntax,
        }
    }

    /// These dials with the git status panel's `pair` in place of their bold
    /// and syntax, as the panel's stack paints.
    ///
    /// The soften level and the underline flag stay the session's. How far
    /// context recedes, and whether a change stays marked on a theme whose
    /// colors do not stand out, hold for every diff the session paints.
    pub(crate) fn with_status(self, pair: StatusDials) -> Self {
        Self {
            paint: DiffDials {
                bold: pair.bold,
                syntax: pair.syntax,
                ..self.paint
            },
            syntax: pair.syntax,
        }
    }

    /// The values a fresh session paints with, for a test of a preview paint.
    #[cfg(test)]
    pub(crate) fn shipped() -> Self {
        Self {
            paint: DiffDials::shipped(),
            syntax: true,
        }
    }
}

/// The colors a preview side's text falls back to where no token span colors
/// it: inside a change span, outside every span, and inside a moved span.
///
/// The commit preview paints with the defaults, the terminal's own text color
/// throughout, and leans on syntax colors and softening to tell a change from
/// its line. A surface that paints with the syntax dial off passes the diff
/// colors here, so a change still reads in the removed or the added color.
#[derive(Clone, Copy, Default)]
pub(crate) struct SideColors {
    pub(crate) change: Style,
    pub(crate) gap: Style,
    pub(crate) moved: Style,
}

/// Whether a changed row's side marks a change or a move on its text.
///
/// The row walk pairs lines by text, so a reformatted line sometimes lands
/// beside a line it shares no change with. Such a side marks nothing, and it
/// paints as context, as `:diff-files` paints the same line as plain text.
pub(crate) fn side_is_marked(side: &ReviewSide) -> bool {
    !side.change_spans.is_empty() || !side.moved_spans.is_empty()
}

/// One side of a preview row, painted the way `:diff-files`'s base column
/// paints.
///
/// Parity with `:diff-files` comes from calling its painter, not from copying
/// its treatment, so the two surfaces cannot drift.
///
/// A `context` row recedes into `blend_bg`, and any other row is a changed one
/// the painter lifts off that context.
///
/// `colors` gives the text's fallback colors, per [`SideColors`].
///
/// `spans` is reused across rows rather than allocated per row, and is left
/// sorted for the painter's monotonic cursor.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_preview_side(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    side: &ReviewSide,
    width: usize,
    highlights: Option<&BaseHighlights>,
    blend_bg: [u8; 3],
    context: bool,
    dials: PreviewDials,
    colors: SideColors,
    spans: &mut Vec<(std::ops::Range<usize>, ChangeKind, ProseChange)>,
) {
    spans.clear();
    // A [`ReviewSide`] carries plain ranges, so no span here claims prose. The
    // session serializes its rows, and that format holds no prose state for the
    // preview to read.
    spans.extend(
        side.change_spans
            .iter()
            .map(|range| (range.clone(), ChangeKind::Replaced, ProseChange::None)),
    );
    spans.extend(
        side.moved_spans
            .iter()
            .map(|range| (range.clone(), ChangeKind::Moved, ProseChange::None)),
    );
    spans.sort_by_key(|(range, ..)| range.start);

    // line_num is 1-based, and the highlight index is 0-based per line.
    // An off syntax toggle withholds the spans rather than painting over them,
    // which is how a diff-view editor spends the same toggle.
    let token_spans = highlights
        .filter(|_| dials.syntax)
        .and_then(|lines| lines.get(side.line_num.saturating_sub(1) as usize))
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    // A context row recedes whole. A changed row stays at full strength and
    // instead softens only the chars outside its spans, so the refinement
    // leads its own line.
    let (soften_row, soften_gaps) = match context {
        true => (Some(blend_bg), None),
        false => (None, Some(blend_bg)),
    };
    paint_marked_row(
        buf,
        x,
        y,
        &side.text,
        width,
        DEFAULT_TAB_SIZE,
        token_spans,
        (colors.change, colors.gap, colors.moved),
        spans,
        Some(blend_bg),
        soften_row,
        soften_gaps,
        dials.paint,
        !context,
    );
}
/// One side of a preview row, painted as [`paint_preview_side`] paints it on a
/// theme that can blend, and in `plain`'s highlights on one that cannot.
///
/// `plain` holds the style of a changed char and then of a moved one, which
/// the plain painter marks in place of softening. A `context` side marks
/// neither.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_row_side(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    side: &ReviewSide,
    width: usize,
    highlights: Option<&BaseHighlights>,
    blend_bg: Option<[u8; 3]>,
    context: bool,
    plain: (Style, Style),
    colors: SideColors,
    dials: PreviewDials,
    spans: &mut Vec<(std::ops::Range<usize>, ChangeKind, ProseChange)>,
) {
    let Some(blend_bg) = blend_bg else {
        let (change, moved): (&[std::ops::Range<usize>], &[std::ops::Range<usize>]) = match context
        {
            true => (&[], &[]),
            false => (&side.change_spans, &side.moved_spans),
        };
        render_side_text(
            buf,
            x,
            y,
            &side.text,
            width,
            Style::default(),
            change,
            plain.0,
            moved,
            plain.1,
        );
        return;
    };
    paint_preview_side(
        buf, x, y, side, width, highlights, blend_bg, context, dials, colors, spans,
    );
}

/// Render a compact preview of a [`DiffDocument`]: each chunk's rows
/// painted sequentially with a yellow file/chunk header, top-to-bottom
/// within `area`. Does not rely on editor machinery. The commit picker's
/// preview paints through it.
///
/// `skip_rows` drops that many rows off the top, counting the same rows
/// [`preview_row_count`] does, so a caller scrolls the diff by holding a row
/// offset rather than by owning any of the painting.
///
/// A chunk's header reads its file's path, then its place among the file's
/// chunks and its language. A path too long for `area` breaks after a `/` onto
/// later lines under the Wrap Mark, and the place and the language stay on its
/// first line.
#[allow(clippy::too_many_arguments)]
pub fn render_commit_preview(
    doc: &DiffDocument,
    theme: &stoat_state::theme::Theme,
    area: Rect,
    skip_rows: usize,
    dials: PreviewDials,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    use stoat_state::theme::scope as s;
    let dim = theme.get(s::UI_TEXT_MUTED);
    let header_style = theme.get(s::VCS_COMMIT_SHA);
    let del_hl = theme.get(s::DIFF_DELETED);
    let add_hl = theme.get(s::DIFF_ADDED);
    let move_hl = theme.get(s::DIFF_MOVED).add_modifier(Modifier::ITALIC);
    let fallback_style = Style::default();
    // A non-RGB theme cannot blend, so it keeps the fg-span marking below.
    let blend_bg = resolve_blend_bg(theme);

    // One buffer for every number this loop paints, rather than one per row.
    let mut num_text = String::new();
    // Reused across rows the way num_text is, since every row rebuilds it.
    let mut spans: Vec<(std::ops::Range<usize>, ChangeKind, ProseChange)> = Vec::new();

    let DiffColumns {
        left_num_x,
        left_text_x,
        left_content_w,
        right_num_x,
        right_text_x,
        right_content_w,
        sep_x,
        ..
    } = DiffColumns::compute(area, DiffLayout::REVIEW);

    let mut y = area.y;
    let end_y = area.y + area.height;
    // Counts every row the full preview would hold, painted or skipped, so the
    // caller's scroll lands on the same row it would have reached by counting
    // what it can see.
    let mut row = 0usize;
    let (mut suffix, mut starts) = (String::new(), Vec::new());
    let label_styles = PathStyles {
        head: header_style,
        tail: header_style,
        mark: Style {
            fg: crate::render::editor::wrap_mark_style(theme).fg,
            ..Style::default()
        },
    };

    for file in &doc.files {
        for chunk_id in &file.chunks {
            let Some(chunk) = doc.chunks.get(chunk_id) else {
                continue;
            };

            // A page deep in a long commit would otherwise step every row above
            // it and paint each chunk only to drop it. The span is the one
            // `preview_row_count` sums, the label's lines at this width and the
            // diff's rows, so the caller's row numbering is unchanged, and the
            // per-row checks below still carry the one chunk the offset falls
            // inside.
            let path = chunk_label(file, chunk, area.width, &mut suffix, &mut starts);
            let chunk_rows = starts.len() + chunk.hunk.rows.len();
            if row + chunk_rows <= skip_rows {
                row += chunk_rows;
                continue;
            }

            for line in 0..starts.len() {
                let label_row = row;
                row += 1;
                if label_row < skip_rows {
                    continue;
                }
                if y >= end_y {
                    return;
                }
                crate::render::picker::write_path_line(
                    buf,
                    (area.x, y),
                    path,
                    0,
                    &starts,
                    line,
                    label_styles,
                );
                if line == 0 {
                    let first = crate::render::picker::first_line_width(path, &starts);
                    let x = area
                        .x
                        .saturating_add(u16::try_from(first).unwrap_or(u16::MAX));
                    write_str_clipped(buf, x, y, &suffix, header_style, area.right());
                }
                y += 1;
            }

            for diff_row in &chunk.hunk.rows {
                let this_row = row;
                row += 1;
                if this_row < skip_rows {
                    continue;
                }
                if y >= end_y {
                    return;
                }
                if let Some(sep_x) = sep_x
                    && sep_x < area.x + area.width
                {
                    crate::render::chrome::vline(buf, sep_x, y, 1, dim, &mut *scene);
                }
                match diff_row {
                    ReviewRow::Context { left, right } => {
                        render_side_num(buf, &mut num_text, left_num_x, y, left.line_num, dim, 4);
                        render_side_num(buf, &mut num_text, right_num_x, y, right.line_num, dim, 4);
                        paint_row_side(
                            buf,
                            left_text_x,
                            y,
                            left,
                            left_content_w,
                            file.base_highlights.as_deref(),
                            blend_bg,
                            true,
                            (fallback_style, move_hl),
                            SideColors::default(),
                            dials,
                            &mut spans,
                        );
                        paint_row_side(
                            buf,
                            right_text_x,
                            y,
                            right,
                            right_content_w,
                            file.buffer_highlights.as_deref(),
                            blend_bg,
                            true,
                            (fallback_style, move_hl),
                            SideColors::default(),
                            dials,
                            &mut spans,
                        );
                    },
                    ReviewRow::Changed { left, right } => {
                        match left {
                            Some(l) => {
                                render_side_num(
                                    buf,
                                    &mut num_text,
                                    left_num_x,
                                    y,
                                    l.line_num,
                                    dim,
                                    4,
                                );
                                paint_row_side(
                                    buf,
                                    left_text_x,
                                    y,
                                    l,
                                    left_content_w,
                                    file.base_highlights.as_deref(),
                                    blend_bg,
                                    !side_is_marked(l),
                                    (del_hl, move_hl),
                                    SideColors::default(),
                                    dials,
                                    &mut spans,
                                );
                            },
                            None => render_empty_num(buf, left_num_x, y, dim),
                        }
                        match right {
                            Some(r) => {
                                render_side_num(
                                    buf,
                                    &mut num_text,
                                    right_num_x,
                                    y,
                                    r.line_num,
                                    dim,
                                    4,
                                );
                                paint_row_side(
                                    buf,
                                    right_text_x,
                                    y,
                                    r,
                                    right_content_w,
                                    file.buffer_highlights.as_deref(),
                                    blend_bg,
                                    !side_is_marked(r),
                                    (add_hl, move_hl),
                                    SideColors::default(),
                                    dials,
                                    &mut spans,
                                );
                            },
                            None => render_empty_num(buf, right_num_x, y, dim),
                        }
                    },
                }
                y += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BadgeRow, BadgeStyles, INITIALS_COLUMNS, LANE_BAR_WIDTH, MIN_DETAIL_COLUMNS,
        MIN_LIST_COLUMNS, PreviewDials, PreviewFile, RefBadge, RefKind, SideColors, TEXT_INSET,
        body_rows, clamped_line_scroll, commit_list_width, file_at_line, file_columns,
        file_path_lines, file_to_review, initials, paint_badges, paint_commit_meta,
        paint_commit_rows, paint_row_side, preview_files, preview_row_count,
        render_commit_detail_pane, render_commit_files, render_commit_preview, render_file_preview,
        render_preview_label, row_badges, stat_share, write_right,
    };
    use crate::render::{
        paint::{dim_rgb, luma, style_rgb},
        review::{
            CONTEXT_SOFTEN, DiffDials, MODIFIED_ROW_SOFTEN, paint_base_row, resolve_blend_bg,
        },
    };
    use ratatui::{
        buffer::{Buffer, Cell},
        layout::Rect,
        style::{Color, Modifier, Style},
    };
    use std::{
        collections::HashMap,
        ffi::OsStr,
        iter,
        os::unix::ffi::OsStrExt,
        path::{Path, PathBuf},
        sync::Arc,
    };
    use stoat_language::{Language, LanguageRegistry};
    use stoat_scheduler::Task;
    use stoat_state::{
        commit_list::{CommitListState, CommitRefs, PageLoad, SelectionSearch},
        diff_map::{ChangeKind, ProseChange},
        display_map::{DEFAULT_TAB_SIZE, WRAP_MARK, highlights::HighlightStyle},
        git_status::StatusDials,
        host::{CommitFileChange, CommitFileChangeKind, CommitInfo, FakeGit, GitHost},
        review::{ReviewFileInput, ReviewHunk, ReviewRow, ReviewSide},
        review_session::DiffDocument,
        theme::{Theme, scope},
    };
    use stoatty_protocol::command::{self, BorderStyle, Command, Edge, PanelCommand, PanelShadow};

    /// The same RGB theme the diff-view tests use, so the washes engage.
    fn rgb_theme() -> Theme {
        let src = r##"theme rgbtest {
            diff.context.fg  = "#808080";
            diff.added.fg    = "#00ff00";
            diff.modified.fg = "#ffff00";
            diff.deleted.fg  = "#ff0000";
            diff.moved.fg    = "#0000ff";
            diff.staged.fg   = "#00ffff";
            diff.unstaged.fg = "#ff00ff";
            diff.approved.fg = "#ff8000";
            diff.unapproved.fg = "#8000ff";
            ui.background.bg = "#282c34";
        }"##;
        let (config, _) = stoat_config::parse(src);
        Theme::from_config(&config.expect("theme config parses"), "rgbtest")
            .expect("rgb theme builds")
    }

    const TOKEN_FG: [u8; 3] = [0x11, 0x99, 0x44];
    const BG: [u8; 3] = [0x28, 0x2c, 0x34];

    /// A document over one file, with `highlights` covering the first `lines`
    /// lines of both sides at [`TOKEN_FG`] across the whole line.
    fn session(base: &str, buffer: &str, highlights: bool) -> DiffDocument {
        session_in(None, base, buffer, highlights)
    }

    /// [`session`] diffed under `language`, for a case that needs the tree
    /// differ's token pairs rather than a line diff.
    fn session_in(
        language: Option<Arc<Language>>,
        base: &str,
        buffer: &str,
        highlights: bool,
    ) -> DiffDocument {
        let mut doc = DiffDocument::default();
        doc.add_files(vec![ReviewFileInput {
            path: PathBuf::from("/w/a.rs"),
            rel_path: "a.rs".into(),
            language,
            base_text: Arc::new(base.to_string()),
            buffer_text: Arc::new(buffer.to_string()),
        }]);
        if highlights {
            let style = HighlightStyle {
                foreground: Some(Color::Rgb(TOKEN_FG[0], TOKEN_FG[1], TOKEN_FG[2])),
                ..HighlightStyle::default()
            };
            let spans_for = |text: &str| -> Arc<stoat_state::diff_map::BaseHighlights> {
                Arc::new(
                    text.lines()
                        .map(|line| vec![(0..line.len(), style.clone())])
                        .collect(),
                )
            };
            let file = &mut doc.files[0];
            file.base_highlights = Some(spans_for(base));
            file.buffer_highlights = Some(spans_for(buffer));
        }
        doc
    }

    /// Render into a wide buffer so both columns fit, and hand back the grid.
    fn rendered(doc: &DiffDocument, theme: &Theme) -> Buffer {
        rendered_with(doc, theme, PreviewDials::shipped())
    }

    /// [`rendered`] at a chosen dial setting, for the cases that step one.
    fn rendered_with(doc: &DiffDocument, theme: &Theme, dials: PreviewDials) -> Buffer {
        let area = Rect::new(0, 0, 120, 20);
        let mut buf = Buffer::empty(area);
        let mut scene = stoat_widgets::ApcScene::new();
        render_commit_preview(doc, theme, area, 0, dials, &mut buf, &mut scene);
        buf
    }

    /// [`rendered_with`] at a chosen `skip_rows`, tall enough that a skipped
    /// page and the full paint overlap for many rows.
    fn rendered_at(doc: &DiffDocument, theme: &Theme, skip_rows: usize) -> Buffer {
        let area = Rect::new(0, 0, 120, 60);
        let mut buf = Buffer::empty(area);
        let mut scene = stoat_widgets::ApcScene::new();
        render_commit_preview(
            doc,
            theme,
            area,
            skip_rows,
            PreviewDials::shipped(),
            &mut buf,
            &mut scene,
        );
        buf
    }

    /// A page deep in a commit paints what the full render holds at that row,
    /// which is what lets the painter seek past whole chunks rather than
    /// stepping every row above the offset. A page whose offset falls inside a
    /// wrapped chunk label paints the full render's rows from that row on too.
    #[test]
    fn a_skipped_preview_paints_the_rows_the_full_one_does() {
        let theme = rgb_theme();
        let base: String = (0..12).map(|i| format!("line {i}\n")).collect();
        let buffer: String = (0..12)
            .map(|i| match i {
                0 | 11 => format!("changed {i}\n"),
                _ => format!("line {i}\n"),
            })
            .collect();
        let doc = session(&base, &buffer, false);
        assert!(
            doc.chunks.len() >= 2,
            "the edits at both ends have to land in separate chunks",
        );

        let first_chunk = doc
            .chunks
            .get(&doc.files[0].chunks[0])
            .expect("the first chunk");
        let skip_rows = 1 + first_chunk.hunk.rows.len();

        let full = rendered_at(&doc, &theme, 0);
        let skipped = rendered_at(&doc, &theme, skip_rows);

        let area = *full.area();
        for x in area.x..area.x + area.width {
            assert_eq!(
                skipped[(x, 0)],
                full[(x, skip_rows as u16)],
                "column {x} of the skipped page's first row",
            );
        }

        let doc = wrapped_label_doc();
        let rows = preview_row_count(&doc, 40);
        let paint = |skip_rows| {
            let height = u16::try_from(rows).expect("a preview of a few rows");
            let area = Rect::new(0, 0, 40, height);
            let mut buf = Buffer::empty(area);
            let mut scene = stoat_widgets::ApcScene::new();
            let dials = PreviewDials::shipped();
            render_commit_preview(&doc, &theme, area, skip_rows, dials, &mut buf, &mut scene);
            buf
        };
        let line = |buf: &Buffer, y: usize| {
            let y = u16::try_from(y).expect("a row of the preview");
            (0..40).map(|x| buf[(x, y)].clone()).collect::<Vec<_>>()
        };
        let wrapped = paint(0);
        for skip_rows in 1..rows {
            let skipped = paint(skip_rows);
            assert_eq!(
                (0..rows - skip_rows)
                    .map(|y| line(&skipped, y))
                    .collect::<Vec<_>>(),
                (skip_rows..rows)
                    .map(|y| line(&wrapped, y))
                    .collect::<Vec<_>>(),
                "the page that skips {skip_rows} rows",
            );
        }
    }

    /// A chunk label too long for the preview breaks its path after a `/`,
    /// and the chunk's place and its language stay on the first line. Each
    /// later line stands under the Wrap Mark in its color, and the preview's row
    /// count takes in every line the label wraps onto. A preview two rows tall
    /// draws the label's first two lines and none under them.
    #[test]
    fn a_long_chunk_label_wraps_its_path_and_keeps_the_count_on_the_first_line() {
        let doc = wrapped_label_doc();
        let theme = chip_theme(
            r##"vcs.commit.sha = { fg: "#111111" };
                ui.virtual.wrap = { fg: "#333333" };"##,
        );
        let paint = |height: u16| {
            let mut buf = Buffer::empty(Rect::new(0, 0, 40, 12));
            let mut scene = stoat_widgets::ApcScene::new();
            let area = Rect::new(0, 0, 40, height);
            let dials = PreviewDials::shipped();
            render_commit_preview(&doc, &theme, area, 0, dials, &mut buf, &mut scene);
            buf
        };
        let (full, short) = (paint(12), paint(2));
        let rows: Vec<String> = (0..12)
            .map(|y| row_text_at(&full, y))
            .filter(|row| !row.is_empty())
            .collect();
        let short_rows: Vec<String> = (0..4).map(|y| row_text_at(&short, y)).collect();
        let inks = [(0, 0), (19, 0), (2, 1), (4, 1)].map(|(x, y)| full[(x, y)].fg);
        let gray = |level| Color::Rgb(level, level, level);
        let label = [
            "stoat_tests/tests/ --- 1/1 --- rust".to_string(),
            format!("  {WRAP_MARK} editing/"),
            format!("  {WRAP_MARK} action_handlers_spl"),
            format!("  {WRAP_MARK} it_selection.rs"),
        ];

        assert_eq!(
            (
                rows.iter().take(4).cloned().collect::<Vec<_>>(),
                rows.len(),
                short_rows,
                inks,
            ),
            (
                label.to_vec(),
                preview_row_count(&doc, 40),
                vec![
                    label[0].clone(),
                    label[1].clone(),
                    String::new(),
                    String::new()
                ],
                [gray(0x11), gray(0x11), gray(0x33), gray(0x11)],
            ),
        );
    }

    /// A chunk label breaks its path by the cells of its glyphs, and its place
    /// starts behind the last glyph of the first line.
    #[test]
    fn a_wide_chunk_label_breaks_its_path_by_its_cells() {
        let path = "\u{65e5}\u{672c}/\u{65e5}\u{672c}\u{8a9e}x.rs";
        let doc = doc_of(&[(path, "a\n", "b\n")]);
        let area = Rect::new(0, 0, 27, 6);
        let mut buf = Buffer::empty(area);
        let mut scene = stoat_widgets::ApcScene::new();
        let dials = PreviewDials::shipped();
        render_commit_preview(&doc, &Theme::empty(), area, 0, dials, &mut buf, &mut scene);
        assert_eq!(
            [0, 1].map(|y| row_text_at(&buf, y)),
            [
                "\u{65e5} \u{672c} / --- 1/1 ---".to_string(),
                format!("  {WRAP_MARK} \u{65e5} \u{672c} \u{8a9e} x.rs"),
            ],
        );
    }

    /// A chunk label whose place and language fill the preview's width shows
    /// no path, on one line cut at the preview's edge, rather than a line for
    /// each of the path's chars.
    #[test]
    fn a_label_with_no_room_for_its_path_shows_its_place_alone() {
        let doc = wrapped_label_doc();
        let mut buf = Buffer::empty(Rect::new(0, 0, 40, 6));
        let mut scene = stoat_widgets::ApcScene::new();
        let area = Rect::new(0, 0, 15, 6);
        let dials = PreviewDials::shipped();
        render_commit_preview(&doc, &Theme::empty(), area, 0, dials, &mut buf, &mut scene);
        let hunk_rows: usize = doc.chunks.values().map(|chunk| chunk.hunk.rows.len()).sum();

        assert_eq!(
            (row_text_at(&buf, 0), preview_row_count(&doc, 15)),
            (" --- 1/1 --- ru".to_string(), 1 + hunk_rows),
        );
    }

    /// A document of one Rust file whose path is too long for the chunk label
    /// of a 40 column preview.
    fn wrapped_label_doc() -> DiffDocument {
        let path = "stoat_tests/tests/editing/action_handlers_split_selection.rs";
        let mut doc = doc_of(&[(path, "a\n", "b\n")]);
        doc.files[0].language = LanguageRegistry::standard().for_path(Path::new("/w/a.rs"));
        doc
    }

    /// The first cell in `row` whose symbol is `ch`.
    fn cell_with(buf: &Buffer, row: u16, ch: &str) -> Cell {
        let area = *buf.area();
        cell_in(buf, row, ch, area.x..area.x + area.width)
    }

    /// [`cell_with`] bounded to a column range, for a symbol both sides carry.
    fn cell_in(buf: &Buffer, row: u16, ch: &str, columns: std::ops::Range<u16>) -> Cell {
        columns
            .map(|x| buf[(x, row)].clone())
            .find(|cell| cell.symbol() == ch)
            .unwrap_or_else(|| panic!("no {ch:?} cell on row {row}"))
    }

    /// Context recedes so the changed rows around it lead, which is the whole
    /// reason the preview carries syntax colors rather than flat text.
    #[test]
    fn a_context_token_softens_toward_the_background() {
        let session = session("ctx\nold\n", "ctx\nnew\n", true);
        let buf = rendered(&session, &rgb_theme());

        // Row 0 is the file header, so the first content row is 1.
        let cell = cell_with(&buf, 1, "c");
        let softened = dim_rgb(TOKEN_FG, BG, CONTEXT_SOFTEN);
        assert_eq!(
            cell.style().fg,
            Some(Color::Rgb(softened[0], softened[1], softened[2])),
            "the context token carries its syntax color, softened"
        );
    }

    /// A changed span is the one thing on the row that recedes nowhere, and it
    /// carries no color behind it, which is what makes a commit diff read
    /// like `:diff-files`.
    ///
    /// This fixture's token color sits near the background, so the span takes
    /// the contrast lift as well. What it keeps is the theme's own color,
    /// standing further off the background than the theme wrote it rather than
    /// taking any color of the diff's.
    #[test]
    fn a_changed_span_keeps_its_token_color_and_takes_no_wash() {
        let session = session("ctx\nold\n", "ctx\nnew\n", true);
        let buf = rendered(&session, &rgb_theme());

        let cell = cell_with(&buf, 2, "n");
        assert_eq!(
            (cell.style().bg, cell.modifier),
            (Some(Color::Reset), Modifier::empty()),
            "the changed token takes no wash and no underline"
        );

        let Some(Color::Rgb(r, g, b)) = cell.style().fg else {
            panic!(
                "the changed token paints an rgb color, got {:?}",
                cell.style().fg
            );
        };
        let context = dim_rgb(TOKEN_FG, BG, CONTEXT_SOFTEN);
        assert!(
            luma([r, g, b]) > luma(TOKEN_FG) && luma(TOKEN_FG) > luma(context),
            "it stands above the color the theme wrote, which already stands above \
             the receded context: {:?} over {TOKEN_FG:?} over {context:?}",
            [r, g, b],
        );
    }

    /// A call reformatted across lines puts its old line beside the new first
    /// line by position, and the tree differ marks neither. Both sides of that
    /// row recede like context, so only the new argument leads.
    #[test]
    fn a_paired_side_without_spans_paints_as_context() {
        let rust = LanguageRegistry::standard().for_path(Path::new("/w/a.rs"));
        let base = "fn f() {\n    foo(bar, baz);\n}\n";
        let buffer = "fn f() {\n    foo(\n        bar,\n        bang,\n        baz,\n    );\n}\n";
        let buf = rendered(&session_in(rust, base, buffer, true), &rgb_theme());
        let half = |row: u16, columns: std::ops::Range<u16>| -> String {
            columns.map(|x| buf[(x, row)].symbol()).collect()
        };
        let row_with = |text: &str, columns: std::ops::Range<u16>| {
            (0..buf.area().height)
                .find(|&row| half(row, columns.clone()).contains(text))
                .unwrap_or_else(|| panic!("no row paints {text:?}"))
        };
        let paired = row_with("foo(bar, baz);", 0..60);
        let added = row_with("bang,", 60..120);

        let changed = {
            let canonical = session("ctx\nold\n", "ctx\nnew\n", true);
            cell_with(&rendered(&canonical, &rgb_theme()), 2, "n").style()
        };
        let context = dim_rgb(TOKEN_FG, BG, CONTEXT_SOFTEN);
        let context = Some(Color::Rgb(context[0], context[1], context[2]));
        assert_eq!(
            (
                half(paired, 60..120).trim_end().ends_with("foo("),
                cell_in(&buf, paired, "f", 0..60).style().fg,
                cell_in(&buf, paired, "f", 60..120).style().fg,
                cell_in(&buf, added, "g", 60..120).style(),
            ),
            (true, context, context, changed),
            "the old call sits beside foo( and both recede, while bang paints as a change",
        );
    }

    /// The preview marks a change by holding it at full strength while its
    /// neighbors recede, so a file the build never attached highlights to has
    /// nothing to mark with and paints flat.
    #[test]
    fn a_file_without_highlights_paints_no_marking_at_all() {
        let session = session("ctx\nold\n", "ctx\nnew\n", false);
        let buf = rendered(&session, &rgb_theme());

        let changed = cell_with(&buf, 2, "n");
        let gap = cell_with(&buf, 1, "c");
        assert_eq!(
            (changed.style().fg, gap.style().fg),
            (Some(Color::Reset), Some(Color::Reset)),
            "no color reaches the changed span or its receding neighbor"
        );
    }

    /// A theme whose diff colors are not RGB cannot blend, so the preview keeps
    /// marking changes by foreground exactly as it did before.
    #[test]
    fn a_non_rgb_theme_keeps_the_foreground_span_marking() {
        let session = session("ctx\nold\n", "ctx\nnew\n", true);
        let theme = Theme::empty();
        let buf = rendered(&session, &theme);

        let cell = cell_with(&buf, 2, "n");
        assert!(
            !matches!(cell.style().bg, Some(Color::Rgb(..))),
            "nothing washes behind the span: {:?}",
            cell.style().bg
        );
        assert_ne!(
            cell.style().fg,
            Some(Color::Rgb(TOKEN_FG[0], TOKEN_FG[1], TOKEN_FG[2])),
            "and the token color never reaches the cell, so the marking is the theme's"
        );
    }

    /// A theme whose background cannot blend marks a changed char in its
    /// side's diff color, the removed side's in the deleted color and the
    /// shown side's in the added color.
    #[test]
    fn a_plain_theme_marks_each_side_in_its_diff_color() {
        let src = r##"theme plain {
            diff.added.fg   = "#00ff00";
            diff.deleted.fg = "#ff0000";
            diff.moved.fg   = "#0000ff";
        }"##;
        let (config, _) = stoat_config::parse(src);
        let theme = Theme::from_config(&config.expect("theme config parses"), "plain")
            .expect("plain theme builds");
        let buf = rendered(&session("ctx\nfoo_a\n", "ctx\nfoo_b\n", false), &theme);

        assert_eq!(
            [cell_with(&buf, 2, "a").fg, cell_with(&buf, 2, "b").fg],
            [Color::Rgb(0xff, 0, 0), Color::Rgb(0, 0xff, 0)],
        );
    }

    /// An unchanged char on a row the refinement split softens by the lighter
    /// amount, so the changed chars lead their own line without the row
    /// receding like context.
    #[test]
    fn an_unchanged_char_on_a_refined_row_softens_lightly() {
        let session = session("ctx\nfoo_a\n", "ctx\nfoo_b\n", true);
        let buf = rendered(&session, &rgb_theme());

        let cell = cell_with(&buf, 2, "f");
        let softened = dim_rgb(TOKEN_FG, BG, MODIFIED_ROW_SOFTEN);
        assert_eq!(
            cell.style().fg,
            Some(Color::Rgb(softened[0], softened[1], softened[2])),
            "the unchanged prefix softens lightly, not to context strength"
        );
    }

    /// The soften dial scales how far context recedes, so a step up puts the
    /// context further behind the changed rows than the shipped setting does.
    #[test]
    fn a_stepped_soften_recedes_a_context_token_further() {
        let session = session("ctx\nold\n", "ctx\nnew\n", true);
        let dials = PreviewDials {
            paint: DiffDials {
                soften_scale: 2.0,
                ..DiffDials::shipped()
            },
            ..PreviewDials::shipped()
        };
        let buf = rendered_with(&session, &rgb_theme(), dials);

        let deeper = dim_rgb(TOKEN_FG, BG, CONTEXT_SOFTEN * 2.0);
        assert_eq!(
            cell_with(&buf, 1, "c").style().fg,
            Some(Color::Rgb(deeper[0], deeper[1], deeper[2])),
            "the context token recedes by twice the shipped fraction"
        );
    }

    /// The syntax toggle withholds the token spans rather than painting over
    /// them, so a row falls back to the diff's own styling with no syntax
    /// color left to soften.
    #[test]
    fn the_syntax_toggle_off_paints_no_token_color() {
        let session = session("ctx\nold\n", "ctx\nnew\n", true);
        let theme = rgb_theme();
        let off = PreviewDials {
            syntax: false,
            ..PreviewDials::shipped()
        };

        let softened = dim_rgb(TOKEN_FG, BG, CONTEXT_SOFTEN);
        assert_eq!(
            (
                cell_with(&rendered(&session, &theme), 1, "c").style().fg,
                cell_with(&rendered_with(&session, &theme, off), 1, "c")
                    .style()
                    .fg,
            ),
            (
                Some(Color::Rgb(softened[0], softened[1], softened[2])),
                Some(Color::Reset),
            ),
            "the toggle trades the softened token color for the diff's own \
             fallback"
        );
    }

    #[test]
    fn a_body_reflows_and_a_cut_one_ends_in_an_ellipsis() {
        assert_eq!(
            [
                body_rows("one two\nthree", 9),
                body_rows("a b c d e f g h i j", 3),
                body_rows(&["\u{65e5}\u{672c}"; 5].join(" "), 4),
            ],
            [
                vec!["one two", "three"],
                vec!["a b", "c d", "e f", "g\u{2026}"],
                vec![
                    "\u{65e5}\u{672c}",
                    "\u{65e5}\u{672c}",
                    "\u{65e5}\u{672c}",
                    "\u{65e5}\u{2026}",
                ],
            ],
        );
    }

    #[test]
    fn a_stat_share_scales_to_the_largest_change_and_keeps_a_sixteenth() {
        assert_eq!(
            [(0, 4), (4, 4), (1, 4), (1, 300)]
                .map(|(count, largest)| stat_share(count, largest, 112)),
            [0, 112, 28, 1],
        );
    }

    /// A path too long for its column breaks after a `/` onto a line under the
    /// Wrap Mark, its directory muted and its name in the text color, and its
    /// kind letter, its counts, and its stat bar stay on its first line. The
    /// next file starts under its last line, and the fill of the file the
    /// preview stands on covers every line of its row. A table too short for a
    /// row's lines draws none of them past its bottom.
    #[test]
    fn a_long_file_path_wraps_and_keeps_its_counts_on_the_first_line() {
        let changes = [
            change("stoat/src/render/commits.rs", 3, 1),
            change("src/a.rs", 1, 1),
        ];
        let theme = chip_theme(
            r##"ui.list.current = { bg: "#123456" };
                ui.divider = { fg: "#010203" };
                ui.text.muted = { fg: "#111111" };
                ui.text = { fg: "#222222" };
                ui.virtual.wrap = { fg: "#333333" };"##,
        );
        let paint = |height: u16| {
            let mut buf = Buffer::empty(Rect::new(0, 0, 40, 5));
            let mut scene = stoat_widgets::ApcScene::new();
            render_commit_files(
                &changes,
                Some(0),
                Path::new("/repo"),
                &theme,
                Rect::new(0, 0, 40, height),
                &mut buf,
                &mut scene,
            );
            let mut bars: Vec<i16> = command::decode_stream(&scene.all_bytes())
                .into_iter()
                .filter_map(|command| match command {
                    Command::Bar(bar) => Some(bar.y / 16),
                    _ => None,
                })
                .collect();
            bars.dedup();
            let rows: Vec<(String, bool)> = (1..4)
                .map(|y| {
                    let text = row_text_at(&buf, y);
                    let words: Vec<_> = text.split_whitespace().collect();
                    (
                        words.join(" "),
                        buf[(39, y)].bg == Color::Rgb(0x12, 0x34, 0x56),
                    )
                })
                .collect();
            let inks = [(3, 1), (5, 2), (7, 2)].map(|(x, y)| buf[(x, y)].fg);
            (rows, bars, inks)
        };
        let row = |text: &str, filled| (text.to_string(), filled);
        let first = row("M stoat/src/render/ +3 \u{2212}1", true);
        let gray = |level| Color::Rgb(level, level, level);

        assert_eq!(
            [paint(5), paint(2)],
            [
                (
                    vec![
                        first.clone(),
                        row(&format!("{WRAP_MARK} commits.rs"), true),
                        row("M src/a.rs +1 \u{2212}1", false),
                    ],
                    vec![1, 3],
                    [gray(0x11), gray(0x33), gray(0x22)],
                ),
                (
                    vec![first, row("", false), row("", false)],
                    vec![1],
                    [gray(0x11), Color::Reset, Color::Reset],
                ),
            ],
        );
    }

    /// A path's first line runs from past its kind letter's gap to the added
    /// count's gap, and inside stoatty the stat bar takes its cells too.
    #[test]
    fn a_path_takes_the_room_left_of_its_counts() {
        let changes = [change("a.rs", 3, 1)];
        let room = |live| file_columns(&changes, Rect::new(0, 0, 40, 1), live).path_room();

        assert_eq!([room(true), room(false)], [22, 30]);
    }

    /// A files table too narrow for its parts drops the stat bars and then the
    /// counts, so a path keeps its room and no part stands past the table.
    #[test]
    fn a_narrow_files_table_gives_up_its_bars_and_then_its_counts() {
        let changes = [change("a.rs", 12345, 6789)];
        let row = |width: u16| {
            let mut buf = Buffer::filled(Rect::new(0, 0, 44, 2), Cell::new("."));
            let mut scene = stoat_widgets::ApcScene::new();
            render_commit_files(
                &changes,
                None,
                Path::new("/repo"),
                &rgb_theme(),
                Rect::new(8, 0, width, 2),
                &mut buf,
                &mut scene,
            );
            let bars = !command::decode_stream(&scene.all_bytes()).is_empty();
            (row_text_at(&buf, 1), bars)
        };
        let line = |text: &str, bars| (format!("{:.<44}", format!(".........{text}")), bars);

        assert_eq!(
            [33, 32, 25, 24, 9].map(row),
            [
                line("M.a.rs.....+12345.\u{2212}6789", true),
                line("M.a.rs............+12345.\u{2212}6789", false),
                line("M.a.rs.....+12345.\u{2212}6789", false),
                line("M.a.rs", false),
                line("M.a.rs", false),
            ],
        );
    }

    /// The narrowest detail has no room to break a path, so a file shows there by
    /// its name on one line, unless its path fits whole. One column more wraps.
    #[test]
    fn the_narrowest_detail_shows_a_file_on_one_line() {
        let mut state = one_commit();
        let files = ["src/commits.rs", "src/a.c"].map(|path| change(path, 3, 1));
        state.summaries.insert("c".into(), files.into());

        let mut rows = |width: u16| {
            let area = Rect::new(0, 0, width, 20);
            let mut buf = Buffer::empty(area);
            paint_detail(&mut state, area, &mut buf);
            let files_y = row_starting(&buf, "files").expect("the table is painted");
            let label_y = row_starting(&buf, "preview").expect("the label is painted");
            (files_y..=label_y)
                .map(|y| row_text_at(&buf, y))
                .collect::<Vec<_>>()
        };

        assert_eq!(
            [rows(MIN_DETAIL_COLUMNS), rows(MIN_DETAIL_COLUMNS + 1)],
            [
                vec![
                    " files vs".to_string(),
                    " M commit\u{2026}".to_string(),
                    " M src/a.c".to_string(),
                    String::new(),
                    " preview".to_string(),
                ],
                vec![
                    " files vs p".to_string(),
                    " M src/".to_string(),
                    format!("     {WRAP_MARK} comm"),
                    format!("     {WRAP_MARK} its."),
                    format!("     {WRAP_MARK} rs"),
                    " M src/a.c".to_string(),
                    String::new(),
                    " preview".to_string(),
                ],
            ],
        );
    }

    /// The files table takes a row for each line of a wrapped path, so the
    /// preview's label stands a row lower under a file whose path wraps.
    #[test]
    fn the_files_list_counts_wrapped_rows() {
        let label_row = |path: &str| {
            let buf = detail_pane(path, 20);
            row_starting(&buf, "preview").expect("the label is painted")
        };
        let fits = label_row("src/a.rs");

        assert_eq!(label_row("stoat/src/render/commits.rs"), fits + 1);
    }

    /// A files table with more lines than the pane has rows for stops at the
    /// pane's bottom, so a wrapped path's later line never paints under it.
    #[test]
    fn a_files_table_that_fills_the_pane_stops_at_its_bottom() {
        let path = "stoat/src/render/commits.rs";
        let files_y = row_starting(&detail_pane(path, 20), "files").expect("the table is painted");
        let bottom = files_y + 2;
        let buf = detail_pane(path, bottom);
        let words = |y: u16| {
            let text = row_text_at(&buf, y);
            text.split_whitespace().collect::<Vec<_>>().join(" ")
        };
        let mut rows = vec![
            "files vs parent +3 \u{2212}1",
            "M stoat/src/render/ +3 \u{2212}1",
        ];
        rows.resize(usize::from(20 - files_y), "");

        assert_eq!((files_y..20).map(words).collect::<Vec<_>>(), rows);
    }

    /// The detail pane of a commit of one file at `path`, painted into the top
    /// `height` rows of a 40 by 20 buffer.
    fn detail_pane(path: &str, height: u16) -> Buffer {
        let mut state = one_commit();
        state.summaries.insert("c".into(), vec![change(path, 3, 1)]);
        let mut buf = Buffer::empty(Rect::new(0, 0, 40, 20));
        paint_detail(&mut state, Rect::new(0, 0, 40, height), &mut buf);
        buf
    }

    /// The list of a repo with the one commit `c`, before its summary and its
    /// preview load.
    fn one_commit() -> CommitListState {
        let git = FakeGit::new();
        git.add_repo("/repo");
        let repo = git.discover(Path::new("/repo")).expect("the repo");
        let mut state = CommitListState::new(PathBuf::from("/repo"), repo, 0);
        state.commits = vec![CommitInfo {
            sha: "c".into(),
            short_sha: "c".into(),
            summary: String::new(),
            author_name: "A".into(),
            author_email: String::new(),
            time: 0,
            parents: Vec::new(),
        }];
        state
    }

    fn paint_detail(state: &mut CommitListState, area: Rect, buf: &mut Buffer) {
        render_commit_detail_pane(
            state,
            Path::new("/repo"),
            &Theme::empty(),
            area,
            PreviewDials::shipped(),
            buf,
            &mut stoat_widgets::ApcScene::new(),
        );
    }

    fn paint_list(state: &mut CommitListState, area: Rect, buf: &mut Buffer) {
        let scene = &mut stoat_widgets::ApcScene::new();
        paint_commit_rows(state, area, 0, &Theme::empty(), true, buf, scene);
    }

    /// Give `state` a page load that has not landed.
    fn load_a_page(state: &mut CommitListState) {
        state.pending_load = Some(Task::ready(PageLoad {
            commits: Vec::new(),
            reached_end: false,
            selection: SelectionSearch::NotAsked,
            refs: CommitRefs::default(),
        }));
    }

    /// A message in place of the list's rows or of the detail's parts reads as
    /// far as its half of the view has room, and writes no cell past that half.
    #[test]
    fn a_message_ends_at_the_edge_of_its_half() {
        type Paint = fn(&mut CommitListState, Rect, &mut Buffer);
        type Set = fn(&mut CommitListState);
        let cases: [(&str, Paint, [u16; 2], Set); 8] = [
            ("no commits", paint_list, [0, 0], |state| {
                state.commits.clear();
            }),
            ("loading commits...", paint_list, [0, 0], |state| {
                state.commits.clear();
                load_a_page(state);
            }),
            ("loading more...", paint_list, [0, 1], load_a_page),
            ("(end of history)", paint_list, [0, 1], |state| {
                state.reached_end = true;
            }),
            ("no selection", paint_detail, [0, 0], |state| {
                state.commits.clear();
            }),
            ("loading summary...", paint_detail, [TEXT_INSET, 3], |_| {}),
            ("loading preview...", paint_detail, [TEXT_INSET, 6], |_| {}),
            ("no changes", paint_detail, [TEXT_INSET, 6], |state| {
                state.preview_sessions.insert_empty("c".into());
            }),
        ];

        for (message, paint, [inset, y], set) in cases {
            for width in 0..=20 {
                let mut state = one_commit();
                set(&mut state);
                let mut buf = Buffer::filled(Rect::new(0, 0, 30, 8), Cell::new("."));
                paint(&mut state, Rect::new(4, 0, width, 8), &mut buf);

                let room = usize::from(width.saturating_sub(2 * inset));
                let shown: String = message.chars().take(room).collect();
                let row = ".".repeat(usize::from(4 + inset)) + &shown;
                assert_eq!(
                    row_text_at(&buf, y),
                    format!("{row:.<30}"),
                    "{message} in {width} cells"
                );
            }
        }
    }

    /// The first row of `buf` whose text starts with `word`.
    fn row_starting(buf: &Buffer, word: &str) -> Option<u16> {
        (0..buf.area.height).find(|&y| row_text_at(buf, y).trim_start().starts_with(word))
    }

    /// A path breaks after a `/`, with the chars of its directory answered for
    /// its muted head. A table with no room for a path shows none, on one line.
    /// A name of four chars in seven cells is cut to a room of five.
    #[test]
    fn a_file_path_breaks_after_a_slash_and_shows_none_without_room() {
        let lines = |path: &str, room: usize| {
            let file = change(path, 3, 1);
            let (mut label, mut starts) = (String::new(), Vec::new());
            let split = file_path_lines(&file, Path::new("/repo"), room, &mut label, &mut starts);
            (label, starts, split)
        };

        let path = "stoat/src/render/commits.rs";
        assert_eq!(
            [
                lines(path, 22),
                lines(path, 0),
                lines("\u{65e5}\u{672c}\u{8a9e}a", 5),
            ],
            [
                (path.to_string(), vec![0, 17], 17),
                (String::new(), vec![0], 0),
                ("\u{65e5}\u{672c}\u{2026}".to_string(), vec![0], 0),
            ],
        );
    }

    /// A modified file at `path` with `additions` and `deletions`.
    fn change(path: &str, additions: u32, deletions: u32) -> CommitFileChange {
        CommitFileChange {
            rel_path: PathBuf::from(path),
            kind: CommitFileChangeKind::Modified,
            additions,
            deletions,
        }
    }

    #[test]
    fn the_label_drops_its_keys_where_they_would_cover_the_path() {
        let label = |path: &str, width: u16| {
            let mut buf = Buffer::empty(Rect::new(0, 0, width, 1));
            let row = Rect::new(0, 0, width, 1);
            render_preview_label(Some(path), &Theme::empty(), row, &mut buf);
            row_text(&buf)
        };
        let wide = "src/\u{65e5}\u{672c}.rs";
        assert_eq!(
            [
                label("src/a.rs", 50),
                label("src/a.rs", 30),
                label(wide, 49),
                label(wide, 48),
            ],
            [
                format!(
                    "{:<21}C-d/C-u scroll \u{b7} Enter review",
                    "preview src/a.rs"
                ),
                "preview src/a.rs".to_string(),
                "preview src/\u{65e5} \u{672c} .rs C-d/C-u scroll \u{b7} Enter review".to_string(),
                "preview src/\u{65e5} \u{672c} .rs".to_string(),
            ],
        );
    }

    /// The first row of `buf` as text, its trailing blanks trimmed.
    fn row_text(buf: &Buffer) -> String {
        let row: String = (0..buf.area.width).map(|x| buf[(x, 0)].symbol()).collect();
        row.trim_end().to_string()
    }

    /// A document over one file per `(name, base, buffer)` triple, in order.
    fn doc_of(files: &[(&str, &str, &str)]) -> DiffDocument {
        let mut doc = DiffDocument::default();
        doc.add_files(
            files
                .iter()
                .map(|(name, base, buffer)| ReviewFileInput {
                    path: PathBuf::from(format!("/w/{name}")),
                    rel_path: (*name).into(),
                    language: None,
                    base_text: Arc::new(base.to_string()),
                    buffer_text: Arc::new(buffer.to_string()),
                })
                .collect(),
        );
        doc
    }

    /// The files of a commit over the document that [`doc_of`] makes of `files`.
    fn files_of(files: &[(&str, &str, &str)]) -> Vec<PreviewFile> {
        let changes: Vec<_> = files.iter().map(|(name, ..)| change(name, 1, 0)).collect();
        preview_files(&changes, Some(&doc_of(files)))
    }

    /// `n` lines a file adds whole, each its own text.
    fn added_lines(n: usize) -> String {
        (0..n).map(|i| format!("line {i}\n")).collect()
    }

    /// Each file's lines continue the count after the file before it, so one
    /// offset names a file and the line the preview starts on within it.
    #[test]
    fn each_preview_line_belongs_to_the_file_that_holds_it() {
        let files = files_of(&[("a.rs", "x\n", "y\nz\n"), ("b.rs", "x\n", "y\nz\n")]);

        assert_eq!(
            [0, 2, 3, 5, 6].map(|line| file_at_line(&files, line)),
            [Some((0, 0)), Some((0, 2)), Some((1, 0)), Some((1, 2)), None],
        );
    }

    /// A short last file stays reachable from its first line, and a long one
    /// stops on its last full page, or on its last line with no row to show it.
    #[test]
    fn the_preview_scroll_stops_on_the_last_file_s_top_or_its_last_page() {
        let (three, twenty) = (added_lines(3), added_lines(20));
        let short = files_of(&[("a.rs", "", &three), ("b.rs", "", &three)]);
        let long = files_of(&[("a.rs", "", &three), ("b.rs", "", &twenty)]);

        assert_eq!(
            [
                clamped_line_scroll(&short, 100, 10),
                clamped_line_scroll(&long, 100, 10),
                clamped_line_scroll(&long, 100, 0),
                clamped_line_scroll(&long, 5, 10),
            ],
            [3, 13, 22, 5],
        );
    }

    /// The preview stands on every file of the commit in turn. One that the
    /// commit's diff holds no line of, such as a moved file or an image, says so,
    /// and a review opens on the next file that has a line.
    #[test]
    fn a_file_with_no_line_to_show_has_its_turn_in_the_preview() {
        let mut state = one_commit();
        let files = ["a.rs", "b.png", "c.rs", "d.rs"].map(|path| change(path, 1, 0));
        state.summaries.insert("c".into(), files.into());
        let shown = |state: &mut CommitListState, scroll: usize| {
            let rows = detail_rows(state, scroll, 12);
            let marked = rows.iter().position(|row| row.starts_with('>'));
            let [table, label, line] = [marked.expect("a marked row"), 9, 10].map(|y| &rows[y]);
            let opens = file_to_review(state).map_or("-".into(), Path::to_string_lossy);
            format!("{table}, {label}, {line}, opens {opens}")
        };
        let row = |path: &str, line: &str, opens: &str| {
            format!("> M {path} +1 \u{2212}0, preview {path}, {line}, opens {opens}")
        };
        let none = "no lines to show";

        let doc = doc_of(&[
            ("a.rs", "", "one\ntwo\n"),
            ("c.rs", "", "three\n"),
            ("d.rs", "same\n", "same\n"),
        ]);
        state.preview_sessions.insert("c".into(), Arc::new(doc));
        assert_eq!(
            [0, 1, 2, 3, 4, 100].map(|scroll| shown(&mut state, scroll)),
            [
                row("a.rs", "\u{258e}1 one", "a.rs"),
                row("a.rs", "\u{258e}2 two", "a.rs"),
                row("b.png", none, "c.rs"),
                row("c.rs", "\u{258e}1 three", "c.rs"),
                row("d.rs", none, "c.rs"),
                row("d.rs", none, "c.rs"),
            ],
        );

        state.preview_sessions.insert_empty("c".into());
        assert_eq!(
            [0, 1, 100].map(|scroll| shown(&mut state, scroll)),
            ["a.rs", "b.png", "d.rs"].map(|path| row(path, none, "-")),
            "a commit without a line to show should step through its files"
        );
    }

    /// The diff spells a name that is not UTF-8 with a replacement char. Its
    /// file still pairs with its change, so the files after it keep their lines.
    #[test]
    fn a_name_that_is_not_utf_8_keeps_its_lines_in_the_preview() {
        let doc = doc_of(&[("\u{fffd}.rs", "", "1\n2\n"), ("z.rs", "", "3\n")]);
        let odd = CommitFileChange {
            rel_path: PathBuf::from(OsStr::from_bytes(b"\xff.rs")),
            ..change("", 2, 0)
        };

        let files = preview_files(&[odd, change("z.rs", 1, 0)], Some(&doc));
        let pairs: Vec<_> = files.iter().map(|file| (file.diff, file.lines)).collect();
        assert_eq!(pairs, [(Some(0), 2), (Some(1), 1)]);
    }

    /// Over more files than the detail has rows for, the files table takes half of
    /// the rows under the header, and its files follow the previewed one.
    #[test]
    fn the_files_of_a_large_commit_follow_the_previewed_one() {
        assert_eq!(
            [0, 4, 5, 20, 34, 35, 39].map(|file| split_of(40, 20, file, 26)),
            [
                (">00 01 02 03 04 05 06 07 08 09".into(), 11),
                ("00 01 02 03 >04 05 06 07 08 09".into(), 11),
                ("01 02 03 04 >05 06 07 08 09 10".into(), 11),
                ("16 17 18 19 >20 21 22 23 24 25".into(), 11),
                ("30 31 32 33 >34 35 36 37 38 39".into(), 11),
                ("30 31 32 33 34 >35 36 37 38 39".into(), 11),
                ("30 31 32 33 34 35 36 37 38 >39".into(), 11),
            ],
            "10 files should show over the preview's label and 10 of its lines"
        );
    }

    /// The preview takes no more rows than the commit's longest file has lines, so
    /// the table shows more of a commit of short files. With fewer than 8 rows
    /// under the header the table takes all that its files need.
    #[test]
    fn the_files_table_takes_the_rows_that_no_preview_fills() {
        assert_eq!(
            [
                split_of(40, 4, 20, 26),
                split_of(18, 0, 17, 26),
                split_of(40, 20, 20, 11),
                split_of(40, 20, 20, 10),
            ],
            [
                ("13 14 15 16 17 18 19 >20 21 22 23 24 25 26 27 28".into(), 5),
                (
                    "00 01 02 03 04 05 06 07 08 09 10 11 12 13 14 15 16 >17".into(),
                    2
                ),
                ("19 >20 21".into(), 3),
                ("18 19 >20 21 22 23".into(), 0),
            ],
        );
    }

    /// A half-page key steps by half of the detail pane, and by no more than the
    /// preview's rows over files with more lines. It stops on the first file that
    /// the table does not show whole, up as down.
    #[test]
    fn a_half_page_step_passes_nothing_unseen() {
        let steps = |names: &[String], lines: usize, previewed: usize, height: u16| {
            let mut state = commit_of(names, lines);
            detail_rows(&mut state, previewed * lines.max(1), height);
            state.half_page
        };
        let long: Vec<String> = (0..40).map(long_path).collect();

        assert_eq!(
            [
                steps(&short_names(3), 100, 0, 30),
                steps(&short_names(40), 4, 20, 26),
                steps(&short_names(40), 100, 20, 26),
                steps(&short_names(60), 0, 30, 26),
                steps(&short_names(40), 0, 20, 10),
                steps(&long, 0, 20, 26),
                steps(&long, 100, 20, 6),
            ],
            [
                [15, 15],
                [13, 13],
                [10, 10],
                [10, 10],
                [3, 4],
                [3, 4],
                [1, 3]
            ],
        );
    }

    /// The names in the files table and the rows from the preview's label down,
    /// over a commit of `files` files that add `lines` lines each, in a detail
    /// pane of `height` rows with the preview on file `previewed`.
    fn split_of(files: usize, lines: usize, previewed: usize, height: u16) -> (String, usize) {
        let mut state = commit_of(&short_names(files), lines);
        let rows = detail_rows(&mut state, previewed * lines.max(1), height);

        let table: Vec<String> = rows
            .iter()
            .filter(|row| row.starts_with("M ") || row.starts_with("> M "))
            .map(|row| row.replace("> M ", ">").replace("M ", ""))
            .map(|row| row.split(' ').next().unwrap_or_default().to_string())
            .collect();
        let label = rows.iter().position(|row| row.starts_with("preview"));
        let preview = label.map_or(0, |label| {
            rows[label..].iter().filter(|row| !row.is_empty()).count()
        });
        (table.join(" "), preview)
    }

    /// A path that wraps takes a row of the table for each of its lines, so the
    /// previewed file shows below files with long paths. One with more lines than
    /// half of the table shows from its top.
    #[test]
    fn long_paths_leave_the_previewed_file_in_the_table() {
        let mut names: Vec<String> = (0..20).map(long_path).collect();
        names[10] = "z.rs".into();
        let mut state = commit_of(&names, 1);

        let long = |mark: &str, n: usize| {
            let path = long_path(n);
            let [a, b, name] = [&path[..22], &path[22..40], &path[40..]];
            let lines = [
                format!("M {a} +1 \u{2212}0"),
                format!("{WRAP_MARK} {b}"),
                format!("{WRAP_MARK} {name}"),
            ];
            lines.map(|line| format!("{mark}{line}"))
        };
        let short = |mark: &str| [format!("{mark}M z.rs +1 \u{2212}0")];
        assert_eq!(
            detail_rows(&mut state, 10, 18)[4..14],
            [&long("", 9)[..], &short("> "), &long("", 11), &long("", 12)].concat(),
        );
        assert_eq!(
            detail_rows(&mut state, 9, 11)[4..8],
            [&long("> ", 9)[..], &short("")].concat(),
        );
    }

    /// The names of `files` files, their two digit numbers.
    fn short_names(files: usize) -> Vec<String> {
        (0..files).map(|n| format!("{n:02}")).collect()
    }

    /// The path of file `n`, which takes three lines of a files table 40 cells
    /// wide.
    fn long_path(n: usize) -> String {
        format!("{}/{}/{n:02}.rs", "a".repeat(21), "b".repeat(17))
    }

    /// The list of a repo with a commit of a file at each of `names`, each of
    /// `lines` added lines, with its preview built.
    fn commit_of(names: &[String], lines: usize) -> CommitListState {
        let text = added_lines(lines);
        let texts: Vec<_> = names.iter().map(|name| (&**name, "", &*text)).collect();
        let changes = names.iter().map(|name| change(name, lines as u32, 0));

        let mut state = one_commit();
        state.summaries.insert("c".into(), changes.collect());
        let doc = Arc::new(doc_of(&texts));
        state.preview_sessions.insert("c".into(), doc);
        state
    }

    /// The rows of a detail pane 40 by `height` cells over `state`, its preview
    /// at `scroll`, as words, with a `>` before the row of the previewed file.
    fn detail_rows(state: &mut CommitListState, scroll: usize, height: u16) -> Vec<String> {
        state.preview_scroll = scroll;
        let area = Rect::new(0, 0, 40, height);
        let mut buf = Buffer::empty(area);
        render_commit_detail_pane(
            state,
            Path::new("/repo"),
            &chip_theme(r##"ui.list.current = { bg: "#123456" };"##),
            area,
            PreviewDials::shipped(),
            &mut buf,
            &mut stoat_widgets::ApcScene::new(),
        );

        (0..height)
            .map(|y| {
                let text = row_text_at(&buf, y);
                let current = buf[(0, y)].bg == Color::Rgb(0x12, 0x34, 0x56);
                let words = current.then_some(">").into_iter();
                words
                    .chain(text.split_whitespace())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect()
    }

    /// A file's preview reads as a unified diff in one column. A changed run
    /// shows its removed lines before its added ones, each row tinted whole,
    /// with a lane bar and a number right-aligned in a field as wide as the
    /// file's largest.
    ///
    /// A context line's token recedes, a removed line takes the dim text color,
    /// and an added line keeps its token color.
    #[test]
    fn the_preview_paints_one_file_as_a_unified_diff() {
        let base: String = (1..=12).map(|n| format!("l{n}\n")).collect();
        let buffer = base.replace("l10\nl11\n", "m10\nm11\n");
        let doc = session(&base, &buffer, true);
        let theme = row_theme();
        let rgb = |scope: &str, bg: bool| {
            let style = theme.get(scope);
            style_rgb(if bg { style.bg } else { style.fg }).expect("an RGB color")
        };
        let (removed, added) = (
            Some(rgb(scope::VCS_COMMIT_ROW_REMOVED, true)),
            Some(rgb(scope::VCS_COMMIT_ROW_ADDED, true)),
        );
        let (red, green, muted) = (
            rgb(scope::DIFF_DELETED, false),
            rgb(scope::DIFF_ADDED, false),
            rgb(scope::UI_TEXT_MUTED, false),
        );

        let (buf, commands) = painted_file(&doc, &theme, true);
        let bars: Vec<_> = commands
            .iter()
            .filter_map(|cmd| match cmd {
                Command::Bar(bar) => Some((bar.x, bar.y, bar.width, bar.height, bar.color)),
                _ => None,
            })
            .collect();
        let numbers: Vec<_> = commands
            .iter()
            .filter_map(|cmd| match cmd {
                Command::TextRun(run) => Some((run.col, run.row, run.color, run.text.as_str())),
                _ => None,
            })
            .collect();
        let row_bg = |y: u16| [0, 19].map(|x| style_rgb(Some(buf[(x, y)].bg)));

        assert_eq!(
            (
                (0..8).map(|y| row_text_at(&buf, y)).collect::<Vec<_>>(),
                (0..8).map(row_bg).collect::<Vec<_>>(),
                [0, 3, 5].map(|y| style_rgb(Some(buf[(4, y)].fg))),
            ),
            (
                [
                    "    l7", "    l8", "    l9", "    l10", "    l11", "    m10", "    m11",
                    "    l12"
                ]
                .map(String::from)
                .to_vec(),
                [None, None, None, removed, removed, added, added, None]
                    .map(|bg| [bg; 2])
                    .to_vec(),
                [
                    Some(dim_rgb(TOKEN_FG, BG, CONTEXT_SOFTEN)),
                    Some(rgb(scope::UI_TEXT_DIM, false)),
                    Some(TOKEN_FG),
                ],
            ),
            "rows, their tints, and the text of a context, a removed, and an added line",
        );
        assert_eq!(
            bars,
            [3, 4, 5, 6].map(|row: i16| {
                let color = if row < 5 { red } else { green };
                (0, row * 16, LANE_BAR_WIDTH, 16, color)
            }),
        );
        assert_eq!(
            numbers,
            [
                (32, 0, muted, "7"),
                (32, 16, muted, "8"),
                (32, 32, muted, "9"),
                (16, 48, muted, "10"),
                (16, 64, muted, "11"),
                (16, 80, muted, "10"),
                (16, 96, muted, "11"),
                (16, 112, muted, "12"),
            ],
        );
    }

    /// A plain terminal marks the lane with a quarter block in the lane's color
    /// and writes the numbers into cells.
    #[test]
    fn a_plain_terminal_marks_the_lane_and_numbers_in_cells() {
        let base: String = (1..=12).map(|n| format!("l{n}\n")).collect();
        let buffer = base.replace("l11\n", "m11\n");
        let doc = doc_of(&[("a.rs", &base, &buffer)]);
        let theme = row_theme();

        let (buf, commands) = painted_file(&doc, &theme, false);
        let lane_fg = |y: u16| buf[(0, y)].fg;

        assert_eq!(
            (
                (0..6).map(|y| row_text_at(&buf, y)).collect::<Vec<_>>(),
                [3, 4].map(lane_fg),
                commands.len(),
            ),
            (
                [
                    "  8 l8",
                    "  9 l9",
                    " 10 l10",
                    "\u{258e}11 l11",
                    "\u{258e}11 m11",
                    " 12 l12",
                ]
                .map(String::from)
                .to_vec(),
                [
                    theme.get(scope::DIFF_DELETED).fg.expect("a deleted color"),
                    theme.get(scope::DIFF_ADDED).fg.expect("an added color"),
                ],
                0,
            ),
        );
    }

    /// A line that moved takes the moved lane where it left and where it
    /// arrived, rather than the removed or added lane.
    #[test]
    fn a_moved_line_takes_the_moved_lane_on_either_side() {
        let moved = |line_num| ReviewSide {
            text: "moved".into(),
            line_num,
            change_spans: Vec::new(),
            moved_spans: iter::once(0..5).collect(),
            move_provenance: None,
        };
        let mut doc = DiffDocument::default();
        doc.add_files_with_hunks(
            vec![ReviewFileInput {
                path: PathBuf::from("/w/a.rs"),
                rel_path: "a.rs".into(),
                language: None,
                base_text: Arc::new("moved\n".to_string()),
                buffer_text: Arc::new("moved\n".to_string()),
            }],
            vec![vec![ReviewHunk {
                rows: vec![
                    ReviewRow::Changed {
                        left: Some(moved(1)),
                        right: None,
                    },
                    ReviewRow::Changed {
                        left: None,
                        right: Some(moved(9)),
                    },
                ],
            }]],
        );
        let theme = row_theme();

        let (_, commands) = painted_file(&doc, &theme, true);
        let lanes: Vec<_> = commands
            .iter()
            .filter_map(|cmd| match cmd {
                Command::Bar(bar) => Some((bar.y, bar.color)),
                _ => None,
            })
            .collect();

        let blue = style_rgb(theme.get(scope::DIFF_MOVED).fg).expect("an RGB moved color");
        assert_eq!(lanes, [(0, blue), (16, blue)]);
    }

    /// A theme with RGB lane, number, and row colors for the one-file preview.
    fn row_theme() -> Theme {
        let src = r##"theme rows {
            diff.added.fg    = "#00ff00";
            diff.deleted.fg  = "#ff0000";
            diff.moved.fg    = "#0000ff";
            ui.text.muted.fg = "#808080";
            ui.text.dim.fg   = "#606060";
            ui.background.bg = "#282c34";
            vcs.commit.row.added.bg   = "#18241b";
            vcs.commit.row.removed.bg = "#2a1b1d";
        }"##;
        let (config, _) = stoat_config::parse(src);
        Theme::from_config(&config.expect("theme config parses"), "rows").expect("row theme builds")
    }

    /// The first file of `doc` painted from its first line into a 20 by 8
    /// area, under a live or a dead scene, with the scene's commands.
    fn painted_file(doc: &DiffDocument, theme: &Theme, live: bool) -> (Buffer, Vec<Command>) {
        let area = Rect::new(0, 0, 20, 8);
        let mut buf = Buffer::empty(area);
        let mut scene = stoat_widgets::ApcScene::new();
        scene.set_live(live);
        render_file_preview(
            doc,
            0,
            0,
            theme,
            area,
            PreviewDials::shipped(),
            &mut buf,
            &mut scene,
        );
        (buf, command::decode_stream(&scene.all_bytes()))
    }

    /// Row `y` of `buf` as text, its trailing blanks trimmed.
    fn row_text_at(buf: &Buffer, y: u16) -> String {
        let row: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
        row.trim_end().to_string()
    }

    #[test]
    fn initials_take_the_outer_words_or_a_lone_words_first_two_letters() {
        assert_eq!(
            [
                "Ada Lovelace",
                "Grace Brewster Hopper",
                "Lee",
                "x",
                "  ",
                "\u{e9}mile zola"
            ]
            .map(initials),
            ["AL", "GH", "LE", "X", "", "\u{c9}Z"],
        );
    }

    /// The author column takes the two cells before its end, so a wide initial
    /// stands in it alone.
    #[test]
    fn a_wide_initial_fills_the_author_column_alone() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 6, 2));
        for (y, name) in [
            (0, "\u{5c71}\u{7530} \u{592a}\u{90ce}"),
            (1, "Ada Lovelace"),
        ] {
            let text = initials(name);
            write_right(&mut buf, 5, y, INITIALS_COLUMNS, &text, Style::default());
        }
        assert_eq!(
            [0, 1].map(|y| row_text_at(&buf, y)),
            ["   \u{5c71}", "   AL"],
        );
    }

    /// HEAD's badge leads its row and names its branch, which then takes no
    /// badge of its own. Local branches, remote ones, and tags follow in that
    /// order, and a detached HEAD leaves every branch its badge.
    #[test]
    fn a_rows_badges_lead_with_head_and_skip_the_branch_it_names() {
        let names =
            |list: &[&str]| -> Vec<String> { list.iter().map(|name| name.to_string()).collect() };
        let refs = CommitRefs {
            head: Some("a".into()),
            head_branch: Some("main".into()),
            local: HashMap::from([
                ("a".into(), names(&["feature", "main"])),
                ("b".into(), names(&["side"])),
            ]),
            remote: HashMap::from([("a".into(), names(&["origin/main"]))]),
            tags: HashMap::from([("a".into(), names(&["v1"]))]),
        };
        let detached = CommitRefs {
            head_branch: None,
            ..refs.clone()
        };
        let labels = |refs: &CommitRefs, sha: &str| -> Vec<String> {
            row_badges(refs, sha)
                .map(|badge| format!("{}{}", badge.prefix, badge.name))
                .collect()
        };

        assert_eq!(
            [
                labels(&refs, "a"),
                labels(&refs, "b"),
                labels(&detached, "a")
            ],
            [
                vec![
                    "HEAD \u{2192} main",
                    "feature",
                    "origin/main",
                    "\u{25c6} v1"
                ],
                vec!["side"],
                vec!["HEAD", "feature", "main", "origin/main", "\u{25c6} v1"],
            ],
        );
    }

    /// A filled badge's box is a chip panel over its cells, which keep the
    /// row's own background. A pool page, which captures no panel, paints the
    /// box into the cells.
    #[test]
    fn a_filled_badge_box_is_a_chip_panel_or_its_cells() {
        let theme = chip_theme(r##"vcs.ref.head = { fg: "#010203", bg: "#040506" };"##);
        let styles = BadgeStyles::new(&theme);
        let head = RefBadge {
            kind: RefKind::Head,
            prefix: "HEAD",
            name: "",
        };
        let paint = |panels| {
            let mut buf = Buffer::empty(Rect::new(0, 0, 40, 1));
            let mut scene = stoat_widgets::ApcScene::new();
            let row = BadgeRow {
                x: 2,
                end: 40,
                y: 0,
                lane_color: [0, 0, 0],
                panels,
            };
            paint_badges([head].into_iter(), row, &styles, &mut buf, &mut scene);
            let cells: Vec<Color> = (2..8).map(|x| buf[(x, 0)].bg).collect();
            (cells, command::decode_stream(scene.bytes()))
        };

        assert_eq!(
            [paint(true), paint(false)],
            [
                (vec![Color::Reset; 6], vec![chip_panel(2, 6, [4, 5, 6])]),
                (vec![Color::Rgb(4, 5, 6); 6], Vec::new()),
            ],
        );
    }

    /// Each parent chip's box is a chip panel in its parent's color over its
    /// cells, which keep the row's own background.
    ///
    /// The row reads `m A just now │ parents`, so the chips `1 · p` and `2 · q`
    /// start at columns 23 and 31, seven cells each.
    #[test]
    fn each_parent_chip_draws_its_box_as_a_chip_panel() {
        let theme = chip_theme(
            r##"vcs.commit.parent = { fg: "#010203", bg: "#040506" };
                vcs.commit.parent.merged = { fg: "#070809", bg: "#0a0b0c" };"##,
        );
        let commit = CommitInfo {
            sha: "m".into(),
            short_sha: "m".into(),
            summary: String::new(),
            author_name: "A".into(),
            author_email: String::new(),
            time: 0,
            parents: vec!["p".into(), "q".into()],
        };
        let row = Rect::new(0, 0, 60, 1);
        let mut buf = Buffer::empty(row);
        let mut scene = stoat_widgets::ApcScene::new();
        paint_commit_meta(
            &commit,
            &CommitRefs::default(),
            0,
            &theme,
            row,
            &mut buf,
            &mut scene,
        );

        let cells: Vec<Color> = (23..30).chain(31..38).map(|x| buf[(x, 0)].bg).collect();
        assert_eq!(
            (cells, command::decode_stream(scene.bytes())),
            (
                vec![Color::Reset; 14],
                vec![
                    chip_panel(23, 7, [4, 5, 6]),
                    chip_panel(31, 7, [10, 11, 12]),
                ],
            ),
        );
    }

    /// A theme of `lets`, the scopes a chip test colors.
    fn chip_theme(lets: &str) -> Theme {
        let (config, _) = stoat_config::parse(&format!("theme t {{ {lets} }}"));
        Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads")
    }

    /// The chip panel a chip's box draws as, `width` cells from column `left`
    /// of row 0, in `fill`.
    fn chip_panel(left: u16, width: u16, fill: [u8; 3]) -> Command {
        Command::Panel(PanelCommand {
            top: 0,
            left,
            width,
            height: 1,
            style: BorderStyle::None_,
            border: fill,
            corner_radius: 4,
            fill: Some(fill),
            shadow: PanelShadow::None_,
            edges: Edge::symmetric(0, 1),
            corners: 0,
            fillets: 0,
            fillet_radius: 2,
            hatch: None,
            above_pools: false,
            backdrop: false,
            anchor: None,
        })
    }

    #[test]
    fn an_undragged_list_takes_four_sevenths_between_both_floors() {
        assert_eq!(
            [
                commit_list_width(60, None),
                commit_list_width(140, None),
                commit_list_width(40, None),
                commit_list_width(30, None),
            ],
            [34, 80, MIN_LIST_COLUMNS, 30 - (MIN_DETAIL_COLUMNS + 1)],
            "four sevenths, floored, then held off the detail floor",
        );
    }

    #[test]
    fn a_dragged_share_holds_between_both_floors() {
        assert_eq!(
            [
                commit_list_width(100, Some(5_000)),
                commit_list_width(100, Some(100)),
                commit_list_width(100, Some(9_900)),
            ],
            [50, MIN_LIST_COLUMNS, 100 - (MIN_DETAIL_COLUMNS + 1)],
            "the share is honored between the two floors, and clamped outside",
        );
    }

    /// A side painted with change colors takes them where no token colors its
    /// text. With the syntax dial off, a refined row's changed chars read in
    /// the change color and its moved chars in the moved color, both bold, and
    /// its other chars keep the default text color, which has no channel to
    /// soften. With the default colors the side paints as `paint_base_row`
    /// paints it with no color of its own.
    #[test]
    fn a_side_with_change_colors_paints_its_spans_in_them() {
        let theme = rgb_theme();
        let blend_bg = resolve_blend_bg(&theme);
        let side = ReviewSide {
            text: "let ab = 1;".into(),
            line_num: 1,
            change_spans: iter::once(4..6).collect(),
            moved_spans: iter::once(9..10).collect(),
            move_provenance: None,
        };
        let dials = PreviewDials {
            paint: DiffDials {
                syntax: false,
                bold: true,
                ..DiffDials::shipped()
            },
            syntax: false,
        };
        let row = Rect::new(0, 0, 11, 1);
        let painted = |colors| {
            let mut buf = Buffer::empty(row);
            let plain = (Style::default(), Style::default());
            paint_row_side(
                &mut buf,
                0,
                0,
                &side,
                11,
                None,
                blend_bg,
                false,
                plain,
                colors,
                dials,
                &mut Vec::new(),
            );
            buf
        };
        let mut base_row = Buffer::empty(row);
        paint_base_row(
            &mut base_row,
            0,
            0,
            &side.text,
            11,
            DEFAULT_TAB_SIZE,
            &[],
            Style::default(),
            &[
                (4..6, ChangeKind::Replaced, ProseChange::None),
                (9..10, ChangeKind::Moved, ProseChange::None),
            ],
            blend_bg,
            None,
            blend_bg,
            dials.paint,
            true,
        );
        let (red, teal) = (Color::Rgb(0xf2, 0x77, 0x7f), Color::Rgb(0x6c, 0xc7, 0xd6));
        let cells: Vec<(String, Color, bool)> = {
            let buf = painted(SideColors {
                change: Style::default().fg(red),
                moved: Style::default().fg(teal),
                ..SideColors::default()
            });
            (0..11)
                .map(|x| {
                    let cell = &buf[(x, 0)];
                    let bold = cell.modifier.contains(Modifier::BOLD);
                    (cell.symbol().to_string(), cell.fg, bold)
                })
                .collect()
        };
        let cell = |text: &str, fg, bold| (text.to_string(), fg, bold);

        assert_eq!(
            (cells, painted(SideColors::default()) == base_row),
            (
                "let "
                    .chars()
                    .map(|ch| cell(&ch.to_string(), Color::Reset, false))
                    .chain([cell("a", red, true), cell("b", red, true)])
                    .chain(
                        " = "
                            .chars()
                            .map(|ch| cell(&ch.to_string(), Color::Reset, false))
                    )
                    .chain([cell("1", teal, true), cell(";", Color::Reset, false)])
                    .collect::<Vec<_>>(),
                true,
            ),
        );
    }

    /// The status panel's pair takes the place of the session's bold and
    /// syntax, in the paint and in the token spans alike, and the soften scale
    /// and the underline stay the session's.
    #[test]
    fn the_status_pair_replaces_bold_and_syntax_and_keeps_the_rest() {
        let session = PreviewDials {
            paint: DiffDials {
                soften_scale: 0.5,
                bold: false,
                underline: true,
                syntax: true,
            },
            syntax: true,
        };
        let status = session.with_status(StatusDials::default());

        assert_eq!(
            (status.paint, status.syntax),
            (
                DiffDials {
                    soften_scale: 0.5,
                    bold: true,
                    underline: true,
                    syntax: false,
                },
                false,
            ),
        );
    }
}
