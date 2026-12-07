use crate::render::{
    chrome::{ISLAND_BOTTOM, ISLAND_GAP, ISLAND_SIDE, ISLAND_TOP},
    file_finder::file_finder_layout,
    paint::{blend, style_rgb},
    picker::{FILTER_PROMPT, FilterHeader, Footer},
    table::{self, Column, Width},
    text::write_str_clipped,
};
use ratatui::{buffer::Buffer, layout::Rect, widgets::StatefulWidget};
use std::{array, cmp::Ordering, collections::HashMap};
use stoat_state::{
    commit_graph::GraphRow,
    commit_list::Preview,
    commit_picker::{COMMIT_COLUMNS, CommitColumn, CommitPicker, CommitPickerRole},
    host::CommitInfo,
    review_session::DiffDocument,
    theme::{Theme, scope},
    workspace::Workspace,
};
use stoat_widgets::{ApcScene, polyline::Polyline};

/// Rows the list keeps however small the body gets, so a short modal still
/// shows enough history to choose from, and dragging the separator all the way
/// up cannot leave the table unreadable.
pub const MIN_LIST_ROWS: u16 = 5;

/// The commit picker's key line, each a bound key and the word for what it
/// does.
const COMMIT_PICKER_HINTS: [(&str, &str); 2] = [("Enter", "open"), ("C-d/C-u", "diff")];

/// The on-screen rectangles of the commit picker modal.
///
/// The diff preview sits *below* the list rather than beside it, so each side
/// of a changed line gets the modal's full width instead of half of it.
///
/// Shared by the renderer and the wheel hit-test so a scroll lands on the
/// region it appears over.
pub struct CommitPickerLayout {
    /// The bordered modal box.
    pub(crate) modal: Rect,
    /// Inside the border: input row, separator, header, list, then preview.
    pub inner: Rect,
    /// The commit table's column labels, above the rows they name. Reserved
    /// here and painted when the rows become a table, so the rects below it
    /// settle once rather than shifting a row later.
    pub(crate) header: Rect,
    /// The node graph, left of the table and spanning the same rows. `None`
    /// when the list is filtered or has no lanes to draw.
    pub graph: Option<Rect>,
    /// The commit rows.
    pub list: Rect,
    /// The selected commit's diff, at the modal's full width. `None` when the
    /// body has no rows left for it.
    pub preview: Option<Rect>,
    /// The key line under the body, as the box's
    /// [`FinderLayout`](crate::render::file_finder::FinderLayout) holds it.
    pub footer: Option<Rect>,
}

impl CommitPickerLayout {
    /// The graph column and the table as one rect, which is what scrolls
    /// together and so what a pool covers.
    pub fn body(&self) -> Rect {
        match self.graph {
            Some(graph) => Rect::new(
                graph.x,
                self.list.y,
                graph.width + self.list.width,
                self.list.height,
            ),
            None => self.list,
        }
    }
}

/// What [`paint_commit_graph`] draws: a list's lane layout over the commits it
/// lays out, from the commit picker or the commits view.
pub struct GraphPaint<'a> {
    /// One row per commit of [`Self::commits`].
    pub rows: &'a [GraphRow],
    /// Lanes the widest row needs, which the column clamps to its drawn width.
    pub lanes: u16,
    pub commits: &'a [CommitInfo],
    /// Full sha to the local branch names pointing at it, which marks a tip.
    pub tips: &'a HashMap<String, Vec<String>>,
    /// The surface under the graph, which the lanes blend toward and the node
    /// halos and merge holes fill with. `None` leaves the lanes unblended and
    /// the nodes without a halo.
    pub background: Option<[u8; 3]>,
    /// The full sha HEAD points at, whose node fills in the text color.
    pub head: Option<&'a str>,
}

/// Cells one lane occupies, the second of which separates it from its
/// neighbour so adjacent lanes read as distinct runs rather than a block.
const LANE_CELLS: u16 = 2;

/// Lanes the graph column will draw before it stops widening. A history deep
/// enough to exceed this is rare, and letting the column keep growing would
/// eat the table it exists to annotate.
const MAX_DRAWN_LANES: u16 = 8;

/// Width in cells of a graph column showing `lanes`, including the blank cell
/// separating it from the table's first column.
pub fn graph_width(lanes: u16) -> u16 {
    lanes.min(MAX_DRAWN_LANES) * LANE_CELLS + 1
}

/// Lay out the commit picker within `area`, or `None` when `area` is too small
/// to host it.
///
/// Takes its box from [`file_finder_layout`] so the picker sizes and centers
/// like the rest of the modal family, then splits the body horizontally rather
/// than using that layout's side-by-side split.
///
/// `lanes` reserves the graph column, and comes from
/// [`CommitPicker::graph_lanes`] so every caller agrees on whether it is
/// showing. `list_share` is the share of the body the table takes, from
/// [`modal_split`](stoat_state::app::Stoat::modal_split).
pub fn commit_picker_layout(
    area: Rect,
    lanes: Option<u16>,
    zoom: i8,
    list_share: u16,
) -> Option<CommitPickerLayout> {
    // A commit row plus its diff preview both want room, and the history behind
    // them is arbitrarily long, so the picker asks for the whole area rather
    // than measuring a list it would only ever outgrow. Only the box comes from
    // that layout, so the share it splits its own body by never shows.
    let box_layout = file_finder_layout(
        area,
        (u16::MAX, u16::MAX),
        zoom,
        stoat_state::picker::DEFAULT_LIST_SHARE,
    )?;
    let inner = box_layout.inner;
    let body_end = box_layout
        .footer
        .map_or(inner.y + inner.height, |footer| footer.y);

    let header = Rect::new(inner.x, inner.y + 2, inner.width, 1);
    let body_top = header.y + 1;
    let body_height = body_end.saturating_sub(body_top);

    let list_height = crate::render::picker::share_of(body_height, list_share)
        .max(MIN_LIST_ROWS)
        .min(body_height);

    // The graph takes its width off the left of the header and rows, never off
    // the preview, which keeps the diff at the modal's full width.
    let graph_cells = lanes.filter(|&l| l > 0).map(graph_width).unwrap_or(0);
    let graph_cells = graph_cells.min(inner.width);
    let graph = (graph_cells > 0).then(|| Rect::new(inner.x, body_top, graph_cells, list_height));

    let table_x = inner.x + graph_cells;
    let table_width = inner.width - graph_cells;
    let header = Rect::new(table_x, header.y, table_width, header.height);
    let list = Rect::new(table_x, body_top, table_width, list_height);

    // One row goes to the separator between the two, so a body with nothing
    // left over shows the list alone.
    let preview_height = body_height.saturating_sub(list_height + 1);
    let preview = (preview_height > 0).then(|| {
        Rect::new(
            inner.x,
            list.y + list_height + 1,
            inner.width,
            preview_height,
        )
    });

    Some(CommitPickerLayout {
        modal: box_layout.modal,
        inner,
        header,
        graph,
        list,
        preview,
        footer: box_layout.footer,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn render_commit_picker(
    picker: &mut CommitPicker,
    ws: &mut Workspace,
    theme: &Theme,
    chrome: &crate::render::editor::ResolvedChrome,
    area: Rect,
    zoom: i8,
    list_share: u16,
    dials: crate::render::commits::PreviewDials,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let Some(layout) = commit_picker_layout(area, picker.graph_lanes, zoom, list_share) else {
        return;
    };

    // The same rows serve every role, so the label is what tells the user
    // whether picking one starts a review, closes the listing, or pops a stash.
    // A drilled scope names itself instead, since which commits are listed
    // matters more there than which role listed them.
    let state = match &picker.scope_label {
        Some(label) => label.as_str(),
        None => match picker.role {
            CommitPickerRole::PickBase => "review from commit",
            CommitPickerRole::Browse => "git log",
            CommitPickerRole::PickRange => "review from",
            CommitPickerRole::Stash => "git stash list",
        },
    };
    let label = format!("Commits \u{00B7} {state}");
    let modal_style = theme.get(scope::UI_MODAL_PALETTE);
    crate::render::chrome::list_plate(buf, layout.modal, modal_style, theme, &mut *scene);

    let inner = layout.inner;
    let separator_style = theme.get(scope::UI_BORDER_INACTIVE);

    crate::render::picker::filter_header(
        buf,
        inner,
        &FilterHeader {
            label: &label,
            prompt: FILTER_PROMPT,
            count: Some((picker.filtered.len(), picker.commits.len())),
            chips: &[],
        },
        &picker.input,
        ws,
        theme,
        chrome,
        &mut *scene,
    );

    let plate = crate::render::chrome::plate_colors(theme, scene);
    if let Some(plate) = plate {
        let body = layout.body();
        let table = Rect::new(
            body.x,
            layout.header.y,
            body.width,
            body.bottom() - layout.header.y,
        );
        let table_bottom = match layout.preview {
            Some(_) => ISLAND_GAP,
            None => ISLAND_BOTTOM,
        };
        let table_edges = [ISLAND_TOP, ISLAND_SIDE, table_bottom, ISLAND_SIDE];
        crate::render::chrome::modal_island(table, table_edges, plate, theme, buf, scene);
        if let Some(preview) = layout.preview {
            let preview_edges = [ISLAND_GAP, ISLAND_SIDE, ISLAND_BOTTOM, ISLAND_SIDE];
            crate::render::chrome::modal_island(preview, preview_edges, plate, theme, buf, scene);
        }
    }
    if let Some(preview_rect) = layout.preview {
        if plate.is_none() {
            // Spans the modal rather than the table, since the preview below it
            // does too and the graph column is part of what it divides.
            crate::render::chrome::hline(
                buf,
                inner.x,
                layout.list.y + layout.list.height,
                inner.width,
                separator_style,
                &mut *scene,
            );
        }
        render_preview(picker, preview_rect, theme, dials, buf, scene);
    }

    picker.viewport_rows = Some(layout.list.height as usize);
    let start_row =
        crate::render::picker::window_start(picker.selected, layout.list.height as usize);
    paint_commit_picker_rows(
        picker,
        start_row,
        layout.header,
        layout.list,
        theme,
        true,
        buf,
        &mut *scene,
    );
    if let Some(graph_rect) = layout.graph {
        // The node halos and merge holes paint the background, which under the
        // plate is the table's Island rather than the modal's surface.
        let graph = picker_graph(picker, theme);
        let graph = GraphPaint {
            background: plate.map(|plate| plate.surface).or(graph.background),
            ..graph
        };
        paint_commit_graph(&graph, start_row, graph_rect, theme, buf, scene);
    }

    if let Some(footer) = layout.footer {
        let parts = Footer {
            hints: &COMMIT_PICKER_HINTS,
            ..Footer::default()
        };
        crate::render::picker::modal_footer(buf, footer, &parts, plate, theme, scene);
    }
}

/// The node graph of `picker`'s list, on the modal background.
///
/// Shared by the live modal and its smooth-scroll page, so both paint one
/// graph.
pub fn picker_graph<'a>(picker: &'a CommitPicker, theme: &Theme) -> GraphPaint<'a> {
    GraphPaint {
        rows: &picker.graph.0,
        lanes: picker.graph.1,
        commits: &picker.commits,
        tips: &picker.branch_tips,
        background: style_rgb(theme.get(scope::UI_MODAL_PALETTE).bg),
        head: None,
    }
}

/// The colors lanes cycle through under a theme that sets no
/// [`scope::VCS_LANES`] scope, so neighbouring lanes stay tellable apart.
///
/// Each is blended toward the graph's background at paint time, which keeps the
/// graph present without competing with the rows beside it.
const LANE_COLORS: [[u8; 3]; 6] = [
    [122, 162, 247],
    [158, 206, 106],
    [224, 175, 104],
    [187, 154, 247],
    [125, 207, 255],
    [247, 118, 142],
];

/// Share of the background mixed into a lane color, in percent.
///
/// Enough to settle the palette against the modal background without washing
/// the lanes out. A graph too faint to trace is a graph that does not do its
/// job, so this stays light.
const LANE_BLEND_PERCENT: u16 = 10;

/// Stroke thickness of a lane line, in sixteenths of a cell.
const LANE_STROKE: u16 = 5;

/// Diameter of a commit's node dot, in sixteenths of a cell.
pub const NODE_DIAMETER: u16 = 10;

/// Diameter of a branch tip's node dot, in sixteenths of a cell.
///
/// Wider than an ordinary commit's, and drawn in the unblended lane color, so
/// the rows a reader orients by stand out from the history running past them.
pub const BRANCH_NODE_DIAMETER: u16 = 14;

/// Sixteenths a node's halo adds to its diameter.
///
/// A lane runs straight through its own node in nearly the same color, so
/// without a ring of background between them the two read as one thick stroke
/// instead of a dot threaded onto a line.
pub const NODE_HALO: u16 = 4;

/// Diameter of the background disc punched out of a merge's node, in
/// sixteenths of a cell.
///
/// Leaving a ring is what tells a commit with more than one parent from an
/// ordinary one at a glance, without spending a second color on it.
pub(crate) const MERGE_HOLE: u16 = 4;

/// Sixteenths of the row a lane transition runs vertical at each end, before
/// and after the blend that carries it across.
///
/// A lane has to read as a vertical column right up to the bend, so the line
/// cannot start drifting sideways the moment it leaves a node.
pub(crate) const CURVE_STRAIGHT: i16 = 4;

/// Chords sampled along the blended middle of a lane transition.
///
/// The blend spans only the eight sixteenths [`CURVE_STRAIGHT`] leaves between
/// the stubs, so eight chords put a vertex at every sixteenth and the round
/// caps cover the joins, reading as a curve without the protocol needing a
/// curve primitive.
const CURVE_SEGMENTS: i32 = 8;

/// Paint the node graph for the rows starting at `start_row`, one graph row per
/// table row.
///
/// A node's shape says what kind of commit it marks. A branch tip takes a wider
/// disc in the unblended lane color, since those are the rows a reader navigates
/// by. A merge is hollowed out to a ring, and an ordinary commit stays a filled
/// disc. Each sits inside a halo of the graph's background, which is what keeps
/// it readable as a dot against the lane running through it. HEAD's node fills
/// in the text color, so the commit checked out stands apart from every lane.
///
/// Under a terminal whose theme resolves to RGB this strokes the lanes as
/// polylines and writes no glyphs, matching how every other sub-cell component
/// here degrades. The fallback draws one glyph per lane per row, which cannot
/// express a curve spanning a row boundary, so it approximates: a dot at the
/// node, a bar where a lane runs straight through, and a tick at the node where
/// the row spawns or absorbs a lane.
pub(crate) fn paint_commit_graph(
    graph: &GraphPaint<'_>,
    start_row: usize,
    area: Rect,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let (rows, lanes) = (graph.rows, graph.lanes);
    if area.width == 0 || area.height == 0 || lanes == 0 {
        return;
    }

    // A stroked path needs a host that can draw one and a theme that names its
    // color, the same gate every other sub-cell component here uses.
    let text = style_rgb(theme.get(scope::UI_TEXT).fg);
    let rich = scene.live() && text.is_some();
    let background = graph.background;
    let drawn = lanes.min(MAX_DRAWN_LANES);
    let raw_lane_color = tip_colors(theme, lanes);
    let lane_color = |lane: u16| match background {
        Some(bg) => blend(raw_lane_color(lane), bg, LANE_BLEND_PERCENT),
        None => raw_lane_color(lane),
    };
    // A lane past the drawn width folds onto the last one rather than falling
    // off the column, so a deep history still shows every commit's node.
    let clamp = |lane: u16| lane.min(drawn - 1);

    // The lanes are laid out over `commits`, and the column only shows while
    // that is exactly what the list displays, so the two walk together.
    for (row_idx, (row, commit)) in rows
        .iter()
        .zip(graph.commits)
        .skip(start_row)
        .take(area.height as usize)
        .enumerate()
    {
        let y = row_idx as u16;
        let node_lane = clamp(row.node_lane);
        let tip = graph.tips.contains_key(&commit.sha);
        // A tip that is also a merge draws as a tip. Which branch a row heads
        // is what a reader navigates by, so it outranks how the row was made.
        let merge = !tip && commit.parents.len() >= 2;

        for edge in &row.edges {
            let (from, to) = (clamp(edge.from_lane), clamp(edge.to_lane));
            match rich {
                true => {
                    // A merge's diagonal is the line of the branch it absorbs,
                    // so it takes that branch's lane rather than the node's or
                    // it breaks color against the run continuing below it.
                    let stroke = match edge.second_parent {
                        true => to,
                        false => from,
                    };

                    Polyline {
                        points: edge_points(from, to, y),
                        width: LANE_STROKE,
                        color: lane_color(stroke),
                    }
                    .render(area, buf, scene);
                },
                false => paint_edge_glyphs(buf, area, from, to, y, theme),
            }
        }

        match rich {
            true => {
                let diameter = match tip {
                    true => BRANCH_NODE_DIAMETER,
                    false => NODE_DIAMETER,
                };

                if let Some(bg) = background {
                    dot(area, node_lane, y, diameter + NODE_HALO, bg, buf, scene);
                }
                let color = match (graph.head == Some(commit.sha.as_str()), tip) {
                    (true, _) => text.unwrap_or_else(|| raw_lane_color(node_lane)),
                    (false, true) => raw_lane_color(node_lane),
                    (false, false) => lane_color(node_lane),
                };
                dot(area, node_lane, y, diameter, color, buf, scene);

                // Without a background to punch the ring out of, a merge keeps
                // the filled disc rather than losing its node entirely.
                if merge && let Some(bg) = background {
                    dot(area, node_lane, y, MERGE_HOLE, bg, buf, scene);
                }
            },
            false => {
                let x = area.x + node_lane * LANE_CELLS;
                if x < area.x + area.width {
                    buf[(x, area.y + y)]
                        .set_char(match (tip, merge) {
                            (true, _) => '◉',
                            (false, true) => '○',
                            (false, false) => '●',
                        })
                        .set_style(theme.get(scope::UI_TEXT));
                }
            },
        }
    }
}

/// The color a graph `lanes` wide fills a branch tip's node in, by the lane
/// the node sits in.
///
/// A lane past the drawn width takes the last drawn lane's color, as its node
/// folds onto that lane. The commits list paints a local branch's badge in the
/// same color, which ties the name to its line.
pub fn tip_colors(theme: &Theme, lanes: u16) -> impl Fn(u16) -> [u8; 3] {
    let palette = lane_palette(theme);
    let drawn = lanes.clamp(1, MAX_DRAWN_LANES);
    move |lane| palette[lane.min(drawn - 1) as usize % palette.len()]
}

/// The six lane colors of `theme`, in lane order.
///
/// Each lane takes its [`scope::VCS_LANES`] scope where the theme sets one in
/// RGB, and the matching entry of [`LANE_COLORS`] where it does not.
fn lane_palette(theme: &Theme) -> [[u8; 3]; 6] {
    array::from_fn(|lane| {
        theme
            .try_get(scope::VCS_LANES[lane])
            .and_then(|style| style_rgb(style.fg))
            .unwrap_or(LANE_COLORS[lane])
    })
}

/// Stroke a disc `width` sixteenths across, centered on `lane` in row `y`.
///
/// A path of one point has no direction, which the renderer resolves to a round
/// cap and so to a dot. That is the only circle the protocol offers, so every
/// node, halo, and merge hole is one of these.
fn dot(
    area: Rect,
    lane: u16,
    y: u16,
    width: u16,
    color: [u8; 3],
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    Polyline {
        points: vec![[lane_center(lane), row_center(y)]],
        width,
        color,
    }
    .render(area, buf, scene);
}

/// Horizontal center of `lane` in sixteenths from the column's left edge.
fn lane_center(lane: u16) -> i16 {
    (lane * LANE_CELLS) as i16 * 16 + 8
}

/// Vertical center of row `y` in sixteenths from the column's top edge.
fn row_center(y: u16) -> i16 {
    y as i16 * 16 + 8
}

/// The points of the segment running from row `y`'s center to the next row's.
///
/// A lane that keeps its column is a straight run of two points. One that
/// changes column runs straight, bends, then runs straight again: a vertical
/// stub [`CURVE_STRAIGHT`] long at each end of the row, with a smoothstep in x
/// against a linear y confined to the middle between them.
///
/// The stubs are what let a lane read as a column rather than a drift, and the
/// smoothstep's zero slope at both ends is tangent to them, so the three pieces
/// join without a corner.
fn edge_points(from: u16, to: u16, y: u16) -> Vec<[i16; 2]> {
    let (x0, x1) = (lane_center(from), lane_center(to));
    let (y0, y1) = (row_center(y), row_center(y + 1));
    if from == to {
        return vec![[x0, y0], [x1, y1]];
    }

    let (bend_top, bend_bottom) = (y0 + CURVE_STRAIGHT, y1 - CURVE_STRAIGHT);
    let mut points = Vec::with_capacity(CURVE_SEGMENTS as usize + 3);

    points.push([x0, y0]);
    points.extend((0..=CURVE_SEGMENTS).map(|step| {
        let t = step as f32 / CURVE_SEGMENTS as f32;
        let eased = t * t * (3.0 - 2.0 * t);
        [
            x0 + ((x1 - x0) as f32 * eased).round() as i16,
            bend_top + ((bend_bottom - bend_top) as f32 * t).round() as i16,
        ]
    }));
    points.push([x1, y1]);

    points
}

/// The fallback's one glyph for an edge, written at its origin lane.
fn paint_edge_glyphs(buf: &mut Buffer, area: Rect, from: u16, to: u16, y: u16, theme: &Theme) {
    let glyph = match from.cmp(&to) {
        Ordering::Equal => '│',
        Ordering::Less => '├',
        Ordering::Greater => '┤',
    };
    let x = area.x + from * LANE_CELLS;
    if x < area.x + area.width {
        buf[(x, area.y + y)]
            .set_char(glyph)
            .set_style(theme.get(scope::UI_TEXT_MUTED));
    }
}

/// The commit table's columns, in [`CommitColumn`] order.
///
/// The title fills, since it is the column worth the most room and the only one
/// whose useful length has no bound. The rest size to what they hold: a sha
/// stops at the abbreviation git prints, a branch or author gets enough to
/// recognise without crowding out the title, and a relative age never needs
/// more than a few characters.
const COLUMNS: [Column; COMMIT_COLUMNS] = [
    Column {
        label: "Commit",
        width: Width::Fit { min: 7, max: 12 },
    },
    Column {
        label: "Branch",
        width: Width::Fit { min: 6, max: 20 },
    },
    Column {
        label: "Title",
        width: Width::Fill,
    },
    Column {
        label: "Author",
        width: Width::Fit { min: 6, max: 16 },
    },
    Column {
        label: "Date",
        // A relative age never exceeds four characters ("12mo" is the longest
        // any bucket produces), and the label is four too.
        width: Width::Fixed(4),
    },
];

/// The columns in display order, so a cell index resolves to the column it
/// belongs to. Parallel to [`COLUMNS`].
const COLUMN_ORDER: [CommitColumn; COMMIT_COLUMNS] = [
    CommitColumn::Commit,
    CommitColumn::Branch,
    CommitColumn::Title,
    CommitColumn::Author,
    CommitColumn::Date,
];

/// `scroll` clamped so the last page of `doc`'s diff, painted `width` cells
/// wide, still fills `height`.
///
/// The diff's row count is only known once its session has built, so the wheel
/// and the paging keys let the scroll run past the end and it is pulled back
/// here. Split out from the renderer because a pooled preview page clamps
/// against the same session without a live picker to mutate. A chunk label's
/// path wraps by the width, so the count is taken at the width the diff is
/// painted at.
pub(crate) fn clamped_preview_scroll(
    scroll: usize,
    doc: &DiffDocument,
    width: u16,
    height: u16,
) -> usize {
    let rows = crate::render::commits::preview_row_count(doc, width);
    scroll.min(rows.saturating_sub(usize::from(height)))
}

/// Paint the commit table into `list`, with its column labels in `header`,
/// covering the `list.height` rows starting at `start_row`.
///
/// The window is the caller's choice rather than derived from the selection,
/// so a pooled page can paint a span the live picker is not looking at.
///
/// Widths come from the picker's measure over the whole filtered list, so every
/// window agrees on where the columns sit. Match highlights are translated out
/// of each row's joined haystack onto the column showing them, and one whose
/// cell truncated it away is dropped.
///
/// The selected row draws through
/// [`chrome::selected_row`](crate::render::chrome::selected_row) with
/// `panels`, which a pool page passes false.
#[allow(clippy::too_many_arguments)]
pub fn paint_commit_picker_rows(
    picker: &CommitPicker,
    start_row: usize,
    header: Rect,
    area: Rect,
    theme: &Theme,
    panels: bool,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let rows = area.height as usize;
    if rows == 0 {
        return;
    }

    let visible = picker.window(start_row, rows);

    let text_x = area.x + 1;
    let table_width = area.width.saturating_sub(1);
    let widths = table::resolve_widths(&COLUMNS, &picker.col_widest, table_width);
    let starts = table::column_starts(&widths);

    let muted = theme.get(scope::UI_TEXT_MUTED);
    let header_area = Rect::new(text_x, header.y, table_width, header.height);
    paint_column_header(
        buf,
        header_area,
        &widths,
        picker.filter_column,
        muted,
        theme.list_match(),
    );

    let row_style = theme.get(scope::UI_TEXT);
    let match_style = theme.list_match();
    let sha_style = theme.get(scope::VCS_COMMIT_SHA);
    let branch_style = theme.get(scope::VCS_COMMIT_METADATA);
    let end_x = area.x + area.width;

    // Reused across the painted rows rather than allocated per row, since a row
    // past the indexed block derives its offsets here.
    let mut derived = Vec::new();
    let mut matching = stoat_state::fuzzy::Scratch::default();

    for (row_idx, row) in visible.iter().enumerate() {
        let indices = picker.row_indices(start_row + row_idx, &mut derived, &mut matching);
        let y = area.y + row_idx as u16;
        let is_selected = start_row + row_idx == picker.selected;
        let style = match is_selected {
            true => crate::render::chrome::selected_row(
                Rect::new(area.x, y, area.width, 1),
                row_style,
                panels,
                theme,
                buf,
                scene,
            ),
            false => {
                for col in area.x..end_x {
                    buf[(col, y)].set_char(' ').set_style(row_style);
                }
                row_style
            },
        };

        let bounds = Rect::new(text_x, y, table_width, 1);
        for (column, (&width, &start)) in widths.iter().zip(starts.iter()).enumerate() {
            // The selection's own background carries the row, so leaving the
            // metadata colors off it keeps the highlight readable.
            let cell_style = if is_selected {
                style
            } else {
                match COLUMN_ORDER[column] {
                    CommitColumn::Commit => sha_style,
                    CommitColumn::Branch | CommitColumn::Author | CommitColumn::Date => {
                        branch_style
                    },
                    CommitColumn::Title => style,
                }
            };
            // A scoped query dims every column it does not search, so the one
            // being searched is obvious. The selected row keeps its background
            // and gives up only its foreground, which would otherwise lose the
            // selection entirely.
            let cell_style = match picker.filter_column {
                Some(active) if active != COLUMN_ORDER[column] => dimmed(cell_style, muted),
                _ => cell_style,
            };
            table::paint_cell(
                buf,
                text_x + start,
                y,
                &row.cells[column].text,
                width,
                cell_style,
                bounds,
            );
        }

        let cell_starts: Vec<usize> = row.cells.iter().map(|cell| cell.start).collect();
        let cell_lens: Vec<usize> = row
            .cells
            .iter()
            .map(|cell| cell.text.chars().count())
            .collect();
        for &offset in indices {
            let Some(col) =
                table::cell_column(offset as usize, &cell_starts, &cell_lens, &widths, &starts)
            else {
                continue;
            };
            let col = text_x + col;
            if col < end_x {
                buf[(col, y)].set_style(match_style);
            }
        }
    }
}

/// Paint the column labels, marking which one the query is scoped to.
///
/// The active label takes the list's match style and the rest stay muted, so
/// the header says what Shift-Tab has selected. With no column scoped every
/// label is muted, which is the unscoped table's usual look.
fn paint_column_header(
    buf: &mut Buffer,
    area: Rect,
    widths: &[u16],
    active: Option<CommitColumn>,
    muted: ratatui::style::Style,
    match_style: ratatui::style::Style,
) {
    table::paint_header(buf, area, &COLUMNS, widths, |column| match active {
        Some(active) if active == COLUMN_ORDER[column] => match_style,
        _ => muted,
    });
}

/// `style` with the muted foreground, keeping whatever background it carries.
///
/// Dimming a cell must not drop the selection's background, which is the only
/// thing marking which row the cursor is on.
fn dimmed(style: ratatui::style::Style, muted: ratatui::style::Style) -> ratatui::style::Style {
    match muted.fg {
        Some(fg) => style.fg(fg),
        None => style,
    }
}

/// Draw the selected commit's patch preview, the cached diff of the commit
/// under the selection, through [`render_patch_preview`].
fn render_preview(
    picker: &mut CommitPicker,
    area: Rect,
    theme: &Theme,
    dials: crate::render::commits::PreviewDials,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let preview = match picker.selected_commit() {
        Some(commit) => picker.preview_sessions.get(&commit.sha),
        None => Preview::Unbuilt,
    };
    render_patch_preview(
        preview,
        &mut picker.preview_scroll,
        area,
        theme,
        dials,
        buf,
        scene,
    );
}

/// Draw a built patch, or a placeholder while its background build is still
/// running.
///
/// The stored scroll is clamped here, where the diff's row count is known.
/// Stopping a page short of the end is what keeps the wheel from scrolling the
/// diff off into blank space.
///
/// A live scene with a scaled cell lays a built diff out at Preview Scale, in
/// the grid [`preview_grid`] gives. The scroll then clamps by that grid's rows,
/// and `area` blanks to the editor surface, since the preview's resident pool
/// draws the diff. The placeholders keep the grid's cells.
///
/// [`preview_grid`]: crate::render::picker::preview_grid
pub(crate) fn render_patch_preview(
    preview: Preview<'_>,
    scroll: &mut usize,
    area: Rect,
    theme: &Theme,
    dials: crate::render::commits::PreviewDials,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    match preview {
        Preview::Built(document) => {
            let grid = crate::render::picker::preview_grid(area, scene.scaled_cell(), [0; 4])
                .filter(|_| scene.live());
            if let Some((rows, cols)) = grid {
                *scroll = clamped_preview_scroll(*scroll, document, cols, rows);
                crate::render::clear_surface(area, buf, theme);
                return;
            }

            *scroll = clamped_preview_scroll(*scroll, document, area.width, area.height);
            crate::render::commits::render_commit_preview(
                document, theme, area, *scroll, dials, buf, scene,
            )
        },
        Preview::Empty => {
            write_str_clipped(
                buf,
                area.x,
                area.y,
                "no changes",
                theme.get(scope::UI_TEXT_MUTED),
                area.x + area.width,
            );
        },
        Preview::Unbuilt => {
            write_str_clipped(
                buf,
                area.x,
                area.y,
                "loading diff...",
                theme.get(scope::UI_TEXT_MUTED),
                area.x + area.width,
            );
        },
    }
}

#[cfg(test)]
mod tests {
    use crate::render::test_fixture::render_commit_picker::painted_graph;
    use stoat_state::test_fixture::commit_picker::{
        GRAPH_BG, graph_theme, merge_history, node_discs, picker,
    };
    use stoatty_protocol::command::{self, PolylineCommand};

    /// Every lane transition the graph emitted, in emission order. A transition
    /// is the only path whose ends sit in different columns, so straight runs
    /// and node discs fall out.
    fn lane_transitions(scene: &mut stoat_widgets::ApcScene) -> Vec<PolylineCommand> {
        use stoatty_protocol::command::Command;

        command::decode_stream(scene.buffer())
            .into_iter()
            .filter_map(|cmd| match cmd {
                Command::Polyline(line)
                    if line.points.first().map(|p| p[0]) != line.points.last().map(|p| p[0]) =>
                {
                    Some(line)
                },
                _ => None,
            })
            .collect()
    }

    /// A merge's diagonal is the absorbed branch's own line arriving at the
    /// merge, not something belonging to the row it lands on. Stroking it in
    /// the node's lane color would break that branch's line in two at the row
    /// boundary, where the run below it continues in its own color.
    #[test]
    fn a_merge_swoop_keeps_the_color_of_the_branch_it_absorbs() {
        let p = picker(merge_history(), &[], "mmm0000");
        let (_, mut scene) = painted_graph(&p, &graph_theme(), true);
        let colors: Vec<[u8; 3]> = lane_transitions(&mut scene)
            .iter()
            .map(|line| line.color)
            .collect();

        assert_eq!(
            colors.len(),
            2,
            "the feature lane opens under the merge and folds back two rows down"
        );
        assert_eq!(
            colors[0], colors[1],
            "both belong to the feature branch, so its line runs one color from \
             where it leaves the mainline up into the merge absorbing it"
        );
        assert_ne!(
            colors[0],
            node_discs(&mut scene)[1].1,
            "and that color is the feature lane's rather than the merge node's"
        );
    }

    /// A lane reads as a column only if it stays one right up to the bend, the
    /// way a git GUI draws it. A line that starts drifting sideways the moment
    /// it leaves a node reads as a diagonal, not as a branch leaving its lane.
    #[test]
    fn a_lane_transition_runs_straight_before_and_after_its_bend() {
        use crate::render::commit_picker::CURVE_STRAIGHT;

        let p = picker(merge_history(), &[], "mmm0000");
        let (_, mut scene) = painted_graph(&p, &graph_theme(), true);
        let transitions = lane_transitions(&mut scene);

        assert_eq!(
            transitions.len(),
            2,
            "the merge opens a second lane and the feature row folds it back"
        );

        for PolylineCommand { points, .. } in transitions {
            let (start, end) = (points[0], points[points.len() - 1]);
            let (bend_top, bend_bottom) = (start[1] + CURVE_STRAIGHT, end[1] - CURVE_STRAIGHT);

            assert_eq!(
                points[1],
                [start[0], bend_top],
                "the line leaves its node vertically"
            );
            assert_eq!(
                points[points.len() - 2],
                [end[0], bend_bottom],
                "and arrives at the next one vertically"
            );
            assert!(
                points[2..points.len() - 2]
                    .iter()
                    .all(|p| p[1] > bend_top && p[1] < bend_bottom),
                "with the whole bend confined to the middle of the row, got {points:?}"
            );
        }
    }

    /// Where a row came from is history a lane line alone cannot show, so a
    /// merge's node has to carry it.
    #[test]
    fn a_merge_strokes_a_ring_rather_than_another_filled_dot() {
        use crate::render::commit_picker::{MERGE_HOLE, NODE_DIAMETER, NODE_HALO};

        let p = picker(merge_history(), &[], "mmm0000");
        let (_, mut scene) = painted_graph(&p, &graph_theme(), true);
        let nodes = node_discs(&mut scene);

        assert_eq!(
            nodes[0],
            (NODE_DIAMETER + NODE_HALO, GRAPH_BG),
            "the merge's halo goes down first"
        );
        assert_eq!(nodes[1].0, NODE_DIAMETER, "then the node over it");
        assert_ne!(nodes[1].1, GRAPH_BG, "in its own lane color");
        assert_eq!(
            nodes[2],
            (MERGE_HOLE, GRAPH_BG),
            "and the background hole last, which is what leaves a ring"
        );
        assert_eq!(
            nodes.len(),
            9,
            "only the two-parent row draws a third disc, the other three rows \
             a halo and a filled node each"
        );
    }
}
