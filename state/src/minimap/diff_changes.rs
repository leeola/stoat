//! Minimap lines for the changes view, one per stack row.
//!
//! The changes view strip holds a line for each row the changes view's stack
//! lays out, so the thumb maps the stack's scroll straight onto strip lines.
//! An excerpt's header row takes a header bar. Each display row of an excerpt
//! summarizes its text in the diff text's gray, the file's line or the base
//! line that the diff view splices in for a removal, under Change Marks over
//! the parts that changed. The strip follows no diff dial.
//!
//! A workspace holds one strip for its changes views. It follows the stack of
//! the focused changes view, else the first one in pane order. An edit, a
//! parse, or a diff landing that keeps an excerpt's layout resends the lines
//! of the rows it touched, and a layout change resends the excerpt's lines. A
//! long stack fills over frames under a time budget, as a freshly opened file
//! fills its own strip.
//!
//! A stack with more rows than the strip folds its rows into bands, in the
//! tiers an editor's strip folds its lines in. A band that holds a file's
//! header draws the header bar, so each file still reads as one mark. A stack
//! that the Thumb Minimum's cap stops from fitting scrolls on the strip, with
//! a Coverage Rail beside it that marks each band of stack rows holding a
//! hunk.

use super::{
    CONTENT_COL, ClassTable, EdgeClass, LINES_PER_CELL, LineRuns, MAX_COLUMNS, RowMark, Run,
    SYNC_BUDGET, SYNC_SLICE, SweepRows,
    band::{self, BandSource, LineStat},
    density::{self, Density, Tier},
    diff_view::hold_rows,
    emit::{WEIGHTED_RUN_PROTOCOL, convert_minimap_runs, encode_rail_update, strip_density},
    grey_row,
    rows::PassRail,
    summarize_line,
};
use crate::{
    app::Stoat,
    buffer::BufferId,
    buffer_registry::BufferRegistry,
    diff_changes::{self, DiffChangesId, DiffChangesState},
    diff_map::{DiffHunkStatus, DiffMap, DiffStatus},
    diff_rows::{self, DiffRowKind},
    display_map::{DisplayPoint, DisplaySnapshot},
    editor_state::{EditorId, EditorState},
    minimap::rail_strip_id,
    pane::View,
    pool_state::non_pane_pool,
    workspace::{Workspace, WorkspaceId},
};
use slotmap::SlotMap;
use std::{
    collections::{HashMap, HashSet, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    ops::Range,
    sync::Arc,
    time::Duration,
};
use stoat_config::MinimapMode;
use stoat_text::Point;
use stoat_widgets::pool::MinimapWindowInputs;
use stoatty_protocol::command::{self, MinimapLinesCommand};

/// The minimap strip of a workspace's changes views, kept in step with the
/// stack it follows.
///
/// The terminal holds the lines already sent, which `held` mirrors excerpt by
/// excerpt. A sync splices the lines that changed since the last one and
/// leaves the rest, since the lines above an excerpt place it.
///
/// The strip holds the stack's [`DiffChangesState::content_rows`] alone. The
/// pad rows that a hold adds around the excerpts take no line, so a pad that
/// comes or goes moves no line of the strip.
pub struct DiffChangesStrip {
    content_id: u32,
    /// Time one sync spends sending slices before it leaves the rest for the
    /// next frame.
    pub budget: Duration,
    /// The lines the terminal holds, in stack order.
    held: Vec<HeldExcerpt>,
    /// The [`ClassTable::class_version`] the held lines were summarized
    /// under.
    classes: u64,
    /// Whether the last sync left lines of the followed stack unsent.
    pending: bool,
    /// Each stacked buffer's [`hunk_marks`] and the version of the diff map
    /// they come from, so a frame reads the hunks of a map that moved alone.
    marks: HashMap<BufferId, (usize, Arc<[HunkMark]>)>,
    /// How many stack rows each strip row stands for, as of the last sync,
    /// which the thumb and a press on the strip read.
    pub density: Density,
    /// The band rows the terminal holds while the density folds stack rows
    /// into bands, or `None` while it holds a line per stack row in `held`.
    bands: Option<HeldBands>,
    /// The Coverage Rail the strip shows while the stack does not fit it.
    rail: PassRail,
}

/// The lines the terminal holds for one excerpt of the stack.
struct HeldExcerpt {
    /// What the lines show, or `None` for lines that no excerpt matches, as
    /// after a protocol or class table switch recolors every line.
    key: Option<ExcerptKey>,
    /// Lines held from the excerpt's header row on, fewer than its rows while
    /// its fill is in flight.
    lines: usize,
    /// The hunks whose marks and removed base lines the lines show.
    hunks: Arc<[HunkMark]>,
}

/// What one excerpt's strip lines show, as of the layout and the versions
/// they were summarized at.
///
/// An excerpt whose layout moves gets its lines again. One whose layout holds
/// while its text or its hunks moved gets the lines of the rows those touched,
/// since every other row shows what it showed. Where the excerpt sits is no
/// part of it, so a change above that only moves it sends nothing for it.
///
/// No parse and no LSP token is part of it, since every row draws its text in
/// one gray and reads no syntax token.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ExcerptKey {
    buffer_id: BufferId,
    layout: ExcerptLayout,
    /// The buffer version whose text the rows summarize.
    buffer_version: u64,
    /// The diff map whose hunks mark the rows.
    map_version: Option<usize>,
}

/// What decides the buffer row each display row of an excerpt shows.
///
/// Under one layout, an edit or a diff landing changes only the lines of the
/// rows it touched. A removed base line sits beside the hunk that removed it,
/// so a landing that keeps the stack rows moves none of them.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct ExcerptLayout {
    /// The excerpt's stack rows, its header row included.
    rows: usize,
    /// The buffer's row count, which an edit that adds or joins rows moves.
    buffer_rows: u32,
    /// The fold snapshot's version, which moves with each fold toggle.
    folds: usize,
    wrap_width: Option<u32>,
    /// The version of the inlay set, since a hint rewraps its row with no
    /// edit to the row.
    inlay_set_version: usize,
    pairs_modified_hunks: bool,
    /// Whether a Scope row or an empty file's note row sits under the header,
    /// which moves every display row's line by one.
    scope_row: bool,
}

/// One hunk as an excerpt's strip lines show it.
#[derive(Clone, PartialEq, Eq, Hash)]
struct HunkMark {
    /// The buffer rows the hunk marks, empty for a deletion, which keeps the
    /// row it was deleted before.
    rows: Range<u32>,
    status: DiffHunkStatus,
    /// A hash of the base text the hunk removed, which removed-line rows show.
    removed: u64,
    /// A hash of the shape of the buffer spans the hunk's token detail marks,
    /// or of no detail, which a modified row's Change Marks follow.
    ///
    /// Each span hashes its length and its offset from the first span, so an
    /// edit above the hunk that shifts every span alike resends nothing. A
    /// diff that keeps the hunk's rows but reshapes its spans resends the rows
    /// they mark.
    spans: u64,
}

/// One splice that brings a strip's held lines closer to its stack.
///
/// The lines of the target excerpts replace the held entries, from line
/// `skip` of the target run on.
struct Step {
    /// The held entries the splice replaces.
    held: Range<usize>,
    /// The target excerpts whose lines replace them.
    target: Range<usize>,
    /// Lines of the target run that the terminal holds already, nonzero when
    /// a fill continues.
    skip: usize,
    /// Held lines the splice removes.
    removed: usize,
}

/// The band rows the terminal holds for a stack folded past one row per strip
/// row, and the inputs they show.
///
/// A band crosses excerpt boundaries, so the held rows are one list rather
/// than a list per excerpt. A change of the stack, the density, or the class
/// table starts a pass over every band, and the pass sends only the bands
/// that come out different from the held ones.
struct HeldBands {
    rows: Vec<LineRuns>,
    /// The excerpts the rows show.
    keys: Vec<ExcerptKey>,
    classes: u64,
    density: Density,
    /// The first band the pass in flight has not summarized, or `None` once
    /// the rows show what the inputs ask for.
    next: Option<u32>,
}

/// The stack rows of a changes view that a slice of bands crosses, as a band's
/// row reads them.
///
/// A header row and a Scope row read blank with no mark, since a band that
/// holds a header draws the header bar and a Scope row holds no file text.
///
/// The Change Marks of the slice's rows are read once, since the band rows and
/// the Coverage Rail both take them.
struct StackRows {
    excerpts: Vec<ExcerptRows>,
    /// The slice's first stack row.
    first: usize,
    /// The Change Marks of each stack row of the slice, from `first` on.
    changes: Vec<LineRuns>,
    /// The Coverage Rail's mark of each stack row of the slice, from `first`
    /// on, as [`display_row_mark`] reads it off the row's Change Marks.
    marks: Vec<RowMark>,
}

/// The display rows of one excerpt of a [`StackRows`].
struct ExcerptRows {
    /// The stack row of the excerpt's first display row.
    first: usize,
    /// The stack row past the excerpt's last.
    end: usize,
    snapshot: DisplaySnapshot,
    kept: Vec<Range<u32>>,
    comment_prefixes: &'static [&'static str],
}

/// What a display row of a diff shows.
enum RowKind {
    /// A base line spliced in for a removal, which no buffer row holds.
    Base,
    /// A fold's placeholder over buffer rows that no kept run holds.
    Placeholder,
    /// The buffer text from this point on.
    Text(Point),
}

impl DiffChangesStrip {
    /// A strip on content store `content_id`, whose Coverage Rail takes store
    /// `rail_id` when the stack does not fit.
    pub(crate) fn new(content_id: u32, rail_id: u32) -> Self {
        Self {
            content_id,
            budget: SYNC_BUDGET,
            held: Vec::new(),
            classes: 0,
            pending: false,
            marks: HashMap::new(),
            density: Density::LINE,
            bands: None,
            rail: PassRail::new(rail_id),
        }
    }

    /// The id naming the strip's content store on the terminal.
    pub fn content_id(&self) -> u32 {
        self.content_id
    }

    /// The content id of the Coverage Rail the strip holds, `None` while the
    /// stack fits the strip and so shows no rail.
    pub fn held_rail_id(&self) -> Option<u32> {
        self.rail.held_id()
    }

    /// Whether the last sync left lines of the followed stack unsent.
    pub(crate) fn build_pending(&self) -> bool {
        self.pending
    }

    /// Turn every held line into lines that no excerpt matches, so the next
    /// sync replaces them all.
    fn forget_held(&mut self) {
        let lines = self.held.iter().map(|held| held.lines).sum();
        self.held.clear();
        if lines > 0 {
            self.held.push(HeldExcerpt {
                key: None,
                lines,
                hunks: Arc::from([]),
            });
        }
    }

    /// The splices that resend the touched rows of each excerpt whose layout
    /// held while its text or its hunks moved, with each such excerpt's held
    /// key and hunks moved to its target's.
    ///
    /// A splice is the line of the terminal's store it starts at, the lines it
    /// removes, and the stack rows whose lines replace them. It starts from the
    /// held lines, since the full splices that follow it in the same sync start
    /// from the lines it leaves. An excerpt whose touched rows are unknown, or
    /// more than one slice, keeps its held key, so a full splice resends it.
    ///
    /// A fill in flight resends only the touched rows the terminal holds. The
    /// fill summarizes the rows past them from the text as it stands when it
    /// reaches them.
    fn touched_splices(
        &mut self,
        target: &[ExcerptKey],
        target_hunks: &[Arc<[HunkMark]>],
        state: &DiffChangesState,
        editors: &mut SlotMap<EditorId, EditorState>,
    ) -> Vec<(usize, usize, Range<usize>)> {
        let Self { held, .. } = self;
        let mut splices = Vec::new();
        let mut at = 0;
        let targets = target.iter().zip(target_hunks).zip(&state.excerpts);
        for (held, ((key, hunks), excerpt)) in held.iter_mut().zip(targets) {
            // A splice runs only where the held layout equals the excerpt's, so
            // the held lines start their display rows past the same header rows.
            let header = diff_changes::header_rows(excerpt);
            let first = at + header;
            at += held.lines;
            let Some(have) = held.key.filter(|have| {
                have != key && have.buffer_id == key.buffer_id && have.layout == key.layout
            }) else {
                continue;
            };
            let Some(rows) = editors
                .get_mut(excerpt.editor_id)
                .and_then(|editor| touched_rows(&have, key, (&held.hunks, hunks), editor))
            else {
                continue;
            };

            let held_rows = held.lines.saturating_sub(header) as u32;
            let rows = rows.start.min(held_rows)..rows.end.min(held_rows);
            if !rows.is_empty() {
                let top = excerpt.top + header;
                let (start, end) = (rows.start as usize, rows.end as usize);
                splices.push((first + start, end - start, top + start..top + end));
            }
            held.key = Some(*key);
            held.hunks = hunks.clone();
        }
        splices
    }

    /// Drop the hunk marks of the buffers that no excerpt of `target` shows.
    fn prune(&mut self, target: &[ExcerptKey]) {
        self.marks
            .retain(|id, _| target.iter().any(|key| key.buffer_id == *id));
    }
}

impl HeldBands {
    /// No band held, with a pass due.
    fn new() -> Self {
        Self {
            rows: Vec::new(),
            keys: Vec::new(),
            classes: 0,
            density: Density::LINE,
            next: Some(0),
        }
    }
}

impl StackRows {
    /// The excerpts of `state`'s stack that stack rows `rows` cross, as of the
    /// last [`diff_changes::layout_stack`], with the Change Marks of each row.
    fn new(
        state: &DiffChangesState,
        editors: &mut SlotMap<EditorId, EditorState>,
        buffers: &BufferRegistry,
        rows: Range<usize>,
        table: &ClassTable,
    ) -> Self {
        let mut excerpts = Vec::new();
        for excerpt in &state.excerpts {
            let first = excerpt.top + diff_changes::header_rows(excerpt);
            let end = first + diff_changes::excerpt_rows(excerpt, editors);
            if end <= rows.start || first >= rows.end {
                continue;
            }
            let Some(editor) = editors.get_mut(excerpt.editor_id) else {
                continue;
            };

            let kept = diff_changes::kept_rows(editor, &excerpt.revealed);
            let snapshot = editor.display_map.snapshot();
            let comment_prefixes = buffers
                .language_for(excerpt.buffer_id)
                .map_or(&[][..], |language| language.line_comments);
            excerpts.push(ExcerptRows {
                first,
                end,
                snapshot,
                kept,
                comment_prefixes,
            });
        }

        let mut changes = vec![LineRuns::default(); rows.len()];
        for excerpt in &excerpts {
            let shown = rows.start.max(excerpt.first)..rows.end.min(excerpt.end);
            let display = (shown.start - excerpt.first) as u32..(shown.end - excerpt.first) as u32;
            let rows_changes = row_changes(&excerpt.snapshot, display, &excerpt.kept, table);
            for (row, line) in shown.zip(rows_changes) {
                changes[row - rows.start] = line;
            }
        }
        let marks = changes
            .iter()
            .map(|line| display_row_mark(line, table))
            .collect();
        Self {
            excerpts,
            first: rows.start,
            changes,
            marks,
        }
    }

    /// The excerpt whose display row stack row `row` is, and that display row,
    /// or `None` for a header or a Scope row.
    fn locate(&self, row: u32) -> Option<(&ExcerptRows, u32)> {
        let row = row as usize;
        self.excerpts
            .iter()
            .find(|excerpt| (excerpt.first..excerpt.end).contains(&row))
            .map(|excerpt| (excerpt, (row - excerpt.first) as u32))
    }
}

impl BandSource for StackRows {
    fn stat(&self, row: u32) -> LineStat {
        self.locate(row)
            .map_or_else(LineStat::default, |(excerpt, display)| {
                band::line_stat(
                    &excerpt.snapshot.display_line(display),
                    excerpt.comment_prefixes,
                )
            })
    }

    fn content(&self, row: u32) -> LineRuns {
        self.locate(row)
            .map_or_else(LineRuns::default, |(excerpt, display)| {
                display_row(&excerpt.snapshot, display, &excerpt.kept)
            })
    }

    fn changes(&self, row: u32) -> LineRuns {
        self.changes[row as usize - self.first]
    }
}

/// The minimap lines of the stack rows in `rows`, as the changes view paints
/// those rows, as of the last [`diff_changes::layout_stack`].
///
/// An excerpt's header row is a bar across the whole strip in the diff text's
/// gray, so each file of the stack reads as one mark. A display row
/// summarizes its text in the gray under the Change Marks of its change, as
/// [`display_row_line`] reads it. A Scope row under the header holds no file
/// text, so its line is empty.
///
/// A range past the stack's last row yields lines up to that row only.
pub fn summarize_rows(
    state: &DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
    rows: Range<usize>,
    table: &ClassTable,
) -> Vec<LineRuns> {
    let mut lines = Vec::with_capacity(rows.len());
    for excerpt in &state.excerpts {
        let first = excerpt.top + diff_changes::header_rows(excerpt);
        let end = (first + diff_changes::excerpt_rows(excerpt, editors)).min(rows.end);
        if rows.contains(&excerpt.top) {
            lines.push(header_bar(table));
        }
        if (excerpt.shown_scope().is_some() || (excerpt.empty && !excerpt.collapsed))
            && rows.contains(&(excerpt.top + 1))
        {
            lines.push(LineRuns::default());
        }
        let display_rows = rows.start.max(first) - first..end.saturating_sub(first);
        if display_rows.is_empty() {
            continue;
        }
        let Some(editor) = editors.get_mut(excerpt.editor_id) else {
            continue;
        };

        let kept = diff_changes::kept_rows(editor, &excerpt.revealed);
        let snapshot = editor.display_map.snapshot();
        let display_rows = display_rows.start as u32..display_rows.end as u32;
        let changes = row_changes(&snapshot, display_rows.clone(), &kept, table);
        lines.extend(
            display_rows
                .zip(&changes)
                .map(|(row, changes)| display_row_line(&snapshot, row, &kept, changes, table)),
        );
    }
    lines
}

/// The strip rows of bands `bands` of `state`'s stack under `density`, as of
/// the last [`diff_changes::layout_stack`], and the Coverage Rail's marks of
/// the stack rows the bands hold, from the first band's first row on.
///
/// A band that holds an excerpt's header row is the header bar, so each file
/// of the stack still reads as one mark at any fold. Every other band is
/// [`band::change_band_row`] of its stack rows.
///
/// The bands fold the stack's [`DiffChangesState::content_rows`], so band 0
/// starts at the first excerpt's header past any lead pad rows.
fn band_lines(
    state: &DiffChangesState,
    editors: &mut SlotMap<EditorId, EditorState>,
    buffers: &BufferRegistry,
    bands: Range<u32>,
    density: Density,
    table: &ClassTable,
) -> (Vec<LineRuns>, Vec<RowMark>) {
    let content = state.content_rows();
    let (lead, total) = (content.start as u32, content.len() as u32);
    let per_row = density.lines_per_row;
    let rows =
        (lead + bands.start * per_row) as usize..(lead + (bands.end * per_row).min(total)) as usize;
    let source = StackRows::new(state, editors, buffers, rows, table);
    let lines = bands
        .map(|at| {
            let band = density::band(at, per_row, total);
            let band = lead + band.start..lead + band.end;
            let header = state
                .excerpts
                .iter()
                .any(|excerpt| band.contains(&(excerpt.top as u32)));
            match header {
                true => header_bar(table),
                false => band::change_band_row(&source, band, density.tier, table),
            }
        })
        .collect();
    (lines, source.marks)
}

/// Bring the changes view strip of workspace `ws_id` in step with the stack it
/// follows, and append its splices to `out`.
///
/// An excerpt whose text, parse, or hunks moved under a held layout splices
/// the lines of the rows those touched. An excerpt whose layout moved, a new
/// excerpt, and an excerpt that left the stack each splice that excerpt's
/// lines alone. A protocol that changes whether lines carry population blocks,
/// and a class table that gives other scopes a class, replace every line. Each
/// call sends slices of at most [`SYNC_SLICE`] lines until its time budget runs
/// out, so a long stack fills over idle frames. A stack with no rows empties
/// the strip.
///
/// Past one stack row per strip row the strip holds a band per row, as
/// [`band_lines`] reads it. A change of the stack, the density, or the class
/// table then starts a pass over every band, which sends the bands that
/// differ from the held ones under the same budget. A move
/// between a line per stack row and bands replaces the whole store.
///
/// While the stack does not fit the strip, the band pass also folds the marks
/// of its rows into the Coverage Rail, which goes out whole at the end of the
/// pass when it changed. A density that fits drops the rail as its pass
/// starts, and so does a line per stack row.
pub(crate) fn sync_diff_changes_strip(stoat: &mut Stoat, ws_id: WorkspaceId, out: &mut Vec<u8>) {
    let weighted = stoat.stoatty_protocol >= WEIGHTED_RUN_PROTOCOL;
    let thumb_min_rows = stoat.minimap_thumb_min_rows();
    let single_band = match stoat.minimap_mode() {
        MinimapMode::Single => Some(stoat.surface.single_minimap_rect),
        _ => None,
    };
    let Stoat {
        workspaces,
        surface,
        minimap_class_table,
        executor,
        ..
    } = stoat;
    let diff_changes_strips = &mut surface.ledger.diff_changes_strips;
    let (Some(ws), Some(strip)) = (
        workspaces.get_mut(ws_id),
        diff_changes_strips.get_mut(&ws_id),
    ) else {
        return;
    };

    let started = executor.now();
    let followed = followed_view(ws);
    let (target, target_hunks) = followed.map_or_else(Default::default, |id| {
        excerpt_keys(ws, id, &mut strip.marks)
    });
    strip.prune(&target);
    let classes = minimap_class_table.class_version;
    if strip.classes != classes {
        strip.forget_held();
        strip.classes = classes;
    }

    let Workspace {
        diff_changes_views,
        editors,
        buffers,
        ..
    } = ws;
    let state = followed.and_then(|id| diff_changes_views.get(id));
    let content_id = strip.content_id;
    let send = |out: &mut Vec<u8>, start: usize, removed: usize, lines: Vec<LineRuns>| {
        let splice = MinimapLinesCommand {
            content_id,
            start: start as u32,
            removed: removed as u32,
            lines: lines.into_iter().map(convert_minimap_runs).collect(),
        };
        match weighted {
            true => command::encode_minimap_runs_into(out, &splice),
            false => command::encode_minimap_lines_into(out, &splice),
        }
    };

    let total: usize = target.iter().map(|key| key.layout.rows).sum();
    strip.density = state.map_or(Density::LINE, |state| {
        strip_density(
            total as u32,
            single_band.unwrap_or(state.minimap_rect),
            state.viewport_rows as u32,
            thumb_min_rows,
        )
    });
    if let Some(state) = state.filter(|_| strip.density.tier != Tier::Line) {
        // The terminal holds a line per stack row, which no band matches.
        if strip.bands.is_none() {
            let lines = strip.held.iter().map(|held| held.lines).sum();
            if lines > 0 {
                send(out, 0, lines, Vec::new());
            }
            strip.held.clear();
        }
        let bands = strip.bands.get_or_insert_with(HeldBands::new);
        let density = strip.density;
        if (&bands.keys, bands.classes, bands.density) != (&target, classes, density) {
            bands.keys = target;
            (bands.classes, bands.density) = (classes, density);
            bands.next = Some(0);
        }

        let rows = density::rows(total as u32, density.lines_per_row);
        if bands.next == Some(0)
            && let Some((rail_id, update)) = strip.rail.start(density, total as u32)
        {
            encode_rail_update(out, rail_id, update, weighted);
        }
        let mut at = bands.next.unwrap_or(rows);
        while at < rows {
            let end = (at + SYNC_SLICE).min(rows);
            let (lines, marks) = band_lines(
                state,
                editors,
                buffers,
                at..end,
                density,
                minimap_class_table,
            );
            strip
                .rail
                .note(at * density.lines_per_row, &marks, minimap_class_table);
            hold_rows(&mut bands.rows, at, lines, &mut |start, removed, lines| {
                send(out, start as usize, removed as usize, lines)
            });
            at = end;
            if at < rows && executor.now().duration_since(started) >= strip.budget {
                break;
            }
        }
        if at >= rows {
            let excess = bands.rows.len().saturating_sub(rows as usize);
            if excess > 0 {
                send(out, rows as usize, excess, Vec::new());
                bands.rows.truncate(rows as usize);
            }
            if let Some((rail_id, update)) = strip.rail.finish() {
                encode_rail_update(out, rail_id, update, weighted);
            }
        }
        bands.next = (at < rows).then_some(at);
        strip.pending = bands.next.is_some();
        return;
    }
    // The terminal holds the lines of the bands, which no stack row matches.
    if let Some(bands) = strip.bands.take()
        && !bands.rows.is_empty()
    {
        send(out, 0, bands.rows.len(), Vec::new());
    }
    if let Some((rail_id, update)) = strip.rail.stop() {
        encode_rail_update(out, rail_id, update, weighted);
    }

    if let Some(state) = state {
        for (start, removed, rows) in strip.touched_splices(&target, &target_hunks, state, editors)
        {
            let lines = summarize_rows(state, editors, rows, minimap_class_table);
            send(out, start, removed, lines);
        }
    }
    loop {
        let Some(step) = next_step(&strip.held, &target) else {
            strip.pending = false;
            return;
        };

        let top: usize = target[..step.target.start]
            .iter()
            .map(|key| key.layout.rows)
            .sum();
        let run: usize = target[step.target.clone()]
            .iter()
            .map(|key| key.layout.rows)
            .sum();
        let first = top + step.skip;
        let rows = first..first + (run - step.skip).min(SYNC_SLICE as usize);
        let lines = state.map_or_else(Vec::new, |state| {
            // Strip rows count from the first excerpt's header, past the lead.
            let lead = state.lead_rows;
            summarize_rows(
                state,
                editors,
                rows.start + lead..rows.end + lead,
                minimap_class_table,
            )
        });
        send(out, first, step.removed, lines);
        hold(&mut strip.held, &target, &target_hunks, &step, rows.len());

        // The clock is read after each slice, so a sync that arrives with the
        // budget spent still sends one.
        if executor.now().duration_since(started) >= strip.budget {
            strip.pending = next_step(&strip.held, &target).is_some();
            return;
        }
    }
}

/// Place the thumb of changes view `id` in workspace `ws_id` on strip
/// `strip_id`, over the rows that the changes view's last paint showed.
///
/// Past one stack row per strip row the thumb ships in strip rows, its height
/// floored at the Thumb Minimum, as an editor's thumb does over its bands.
/// Past the Thumb Minimum's cap the strip scrolls, and the Coverage Rail's
/// thumb covers the stack rows the strip shows.
///
/// The thumb passes the change gate the editor thumbs pass, under a pool id of
/// its own. A strip that shows the changes view's thumb and then an editor's
/// therefore gets the editor's thumb back, though the editor's view never
/// moved.
pub(crate) fn emit_diff_changes_thumb(
    stoat: &mut Stoat,
    ws_id: WorkspaceId,
    id: DiffChangesId,
    strip_id: u32,
    out: &mut Vec<u8>,
) {
    let thumb_min_rows = stoat.minimap_thumb_min_rows();
    let single = stoat.minimap_mode() == MinimapMode::Single;
    let single_band = stoat.surface.single_minimap_rect;
    let density = stoat
        .surface
        .ledger
        .diff_changes_strips
        .get(&ws_id)
        .map_or(Density::LINE, |strip| strip.density);
    let Some(state) = stoat
        .workspaces
        .get(ws_id)
        .and_then(|ws| ws.diff_changes_views.get(id))
    else {
        return;
    };
    let (top, rows) = diff_changes_window(state);
    let total = state.content_rows().len() as u32;
    let strip = match single {
        true => single_band,
        false => state.minimap_rect,
    };
    let stamp = {
        let mut hasher = DefaultHasher::new();
        density.lines_per_row.hash(&mut hasher);
        thumb_min_rows.hash(&mut hasher);
        hasher.finish()
    };
    stoat.surface.ledger.smooth_scroll.emit_minimap_view(
        out,
        strip_id,
        non_pane_pool::DIFF_CHANGES_THUMB,
        MinimapWindowInputs::new(top, stamp, rows),
        || match density.tier {
            Tier::Line => (top, rows.saturating_mul(256)),
            Tier::Fit | Tier::Shape => {
                let (top_256, visible_256) = density::thumb_rows_256(
                    (top * 256.0) as u64,
                    rows,
                    density.lines_per_row,
                    thumb_min_rows,
                );
                (top_256 as f32 / 256.0, visible_256)
            },
        },
    );

    if density.tier == Tier::Line || density.fits {
        return;
    }
    let Some(strip) = strip else {
        return;
    };
    let strip_rows = u32::from(strip.height) * u32::from(LINES_PER_CELL);
    // The rail's thumb also moves with the stack's length and the strip's
    // height, which the strip's own thumb does not read.
    let rail_stamp = {
        let mut hasher = DefaultHasher::new();
        (stamp, total, density.whole_lines_per_row, strip_rows).hash(&mut hasher);
        hasher.finish()
    };
    stoat.surface.ledger.smooth_scroll.emit_minimap_view(
        out,
        rail_strip_id(strip_id),
        non_pane_pool::DIFF_CHANGES_THUMB,
        MinimapWindowInputs::new(top, rail_stamp, rows),
        || density::rail_window(top, rows, total, density, strip_rows, thumb_min_rows),
    );
}

/// The viewport's top and span in strip rows, for the thumb of a changes
/// view's strip and a press on it.
///
/// The strip holds the stack's [`DiffChangesState::content_rows`] alone, so a
/// view that shows lead pad rows starts its span at the strip's first row,
/// short by the pad rows it shows. The span is at least 1.
pub fn diff_changes_window(state: &DiffChangesState) -> (f32, u32) {
    let content = state.content_rows();
    let first = state.scroll.max(content.start);
    let span = (state.scroll + state.viewport_rows).saturating_sub(first);
    ((first - content.start) as f32, span.max(1) as u32)
}

/// The changes view whose stack `ws`'s strip follows, which is the focused
/// one, else the one the single band tracks, else the first one in pane order.
fn followed_view(ws: &Workspace) -> Option<DiffChangesId> {
    ws.focused_diff_changes_id()
        .or_else(|| ws.band_diff_changes_id())
        .or_else(|| {
            ws.panes
                .split_panes()
                .find_map(|(_, pane)| match pane.view {
                    View::DiffChanges(id) => Some(id),
                    _ => None,
                })
        })
}

/// The key of each excerpt of changes view `id` in `ws` and the hunks its
/// lines show, in stack order, after a fresh layout of its stack.
///
/// `marks` keeps each buffer's [`hunk_marks`] by diff map version, so only a
/// map that moved since the last sync gets read.
fn excerpt_keys(
    ws: &mut Workspace,
    id: DiffChangesId,
    marks: &mut HashMap<BufferId, (usize, Arc<[HunkMark]>)>,
) -> (Vec<ExcerptKey>, Vec<Arc<[HunkMark]>>) {
    let Workspace {
        diff_changes_views,
        editors,
        ..
    } = ws;
    let Some(state) = diff_changes_views.get_mut(id) else {
        return Default::default();
    };
    diff_changes::layout_stack(state, editors);
    let ends = state
        .excerpts
        .iter()
        .skip(1)
        .map(|excerpt| excerpt.top)
        .chain([state.content_rows().end]);

    let mut keys = Vec::with_capacity(state.excerpts.len());
    let mut hunks = Vec::with_capacity(state.excerpts.len());
    for (excerpt, end) in state.excerpts.iter().zip(ends) {
        let rows = end - excerpt.top;
        let snapshot = editors
            .get_mut(excerpt.editor_id)
            .map(|editor| editor.display_map.snapshot());
        let map = snapshot.as_ref().and_then(DisplaySnapshot::diff_map);
        let layout = match &snapshot {
            Some(snapshot) => ExcerptLayout {
                rows,
                buffer_rows: snapshot.buffer_line_count(),
                folds: snapshot.fold_snapshot().version(),
                wrap_width: snapshot.wrap_width(),
                inlay_set_version: snapshot.inlay_snapshot().inlay_set_version,
                pairs_modified_hunks: snapshot.pairs_modified_hunks(),
                scope_row: excerpt.shown_scope().is_some() || (excerpt.empty && !excerpt.collapsed),
            },
            None => ExcerptLayout {
                rows,
                scope_row: excerpt.shown_scope().is_some() || (excerpt.empty && !excerpt.collapsed),
                ..ExcerptLayout::default()
            },
        };
        keys.push(ExcerptKey {
            buffer_id: excerpt.buffer_id,
            layout,
            buffer_version: snapshot
                .as_ref()
                .map_or(0, |snapshot| snapshot.buffer_snapshot().version()),
            map_version: map.map(DiffMap::version),
        });
        hunks.push(map.map_or_else(
            || Arc::from([]),
            |map| cached_hunk_marks(marks, excerpt.buffer_id, map),
        ));
    }
    (keys, hunks)
}

/// The [`hunk_marks`] of `map`, the diff map of buffer `buffer_id`, read
/// afresh only when `marks` holds none for the map's version.
fn cached_hunk_marks(
    marks: &mut HashMap<BufferId, (usize, Arc<[HunkMark]>)>,
    buffer_id: BufferId,
    map: &DiffMap,
) -> Arc<[HunkMark]> {
    match marks.get(&buffer_id) {
        Some((version, hunks)) if *version == map.version() => hunks.clone(),
        _ => {
            let hunks = hunk_marks(map);
            marks.insert(buffer_id, (map.version(), hunks.clone()));
            hunks
        },
    }
}

/// The hunks of `map` as an excerpt's strip lines show them, in buffer order.
fn hunk_marks(map: &DiffMap) -> Arc<[HunkMark]> {
    let base = map.base_text().map(|text| text.as_str());
    map.hunks()
        .map(|hunk| {
            let mut hasher = DefaultHasher::new();
            base.and_then(|text| text.get(hunk.base_byte_range.clone()))
                .hash(&mut hasher);
            let mut spans = DefaultHasher::new();
            if let Some(detail) = &hunk.token_detail {
                detail.tree.hash(&mut spans);
                let first = detail
                    .buffer_spans
                    .first()
                    .map_or(0, |span| span.byte_range.start);
                for span in &detail.buffer_spans {
                    let offset = span.byte_range.start.wrapping_sub(first);
                    (offset, span.byte_range.len()).hash(&mut spans);
                }
            }
            HunkMark {
                rows: hunk.buffer_line_range.clone(),
                status: hunk.status,
                removed: hasher.finish(),
                spans: spans.finish(),
            }
        })
        .collect()
}

/// The display rows of an excerpt whose lines show `have` that differ under
/// `key`, which kept `have`'s layout, or `None` when they are unknown or more
/// than one slice.
///
/// The rows are those of the edits since `have`'s buffer version, and those of
/// each hunk that one of `hunks`, the held hunks and the target's, holds and
/// the other lacks. Buffer rows `a..b` take the display rows from the first
/// one of row `a` through the last one of row `b - 1`. A hunk also takes the
/// removed base lines beside it, which sit after the last display row of the
/// row above it and before the first display row of the row below it.
fn touched_rows(
    have: &ExcerptKey,
    key: &ExcerptKey,
    (held_hunks, hunks): (&[HunkMark], &[HunkMark]),
    editor: &mut EditorState,
) -> Option<Range<u32>> {
    let mut rows = SweepRows::NONE;
    let snapshot = editor.display_map.snapshot();
    let buffer = snapshot.buffer_snapshot();
    let rope = buffer.rope();
    if have.buffer_version != key.buffer_version {
        for edit in buffer.edits_since(have.buffer_version).edits() {
            let first = rope.offset_to_point(edit.new.start).row;
            let last = rope.offset_to_point(edit.new.end).row;
            rows.union(Some(first..last + 1));
        }
    }
    let SweepRows::Rows(rows) = rows else {
        return None;
    };

    let buffer_rows = rope.max_point().row + 1;
    let first_of = |row: u32| match row < buffer_rows {
        true => snapshot.buffer_to_display(Point::new(row, 0)).row,
        false => snapshot.line_count(),
    };
    let past = |row: u32| {
        snapshot
            .buffer_to_display(Point::new(row, rope.line_len(row)))
            .row
            + 1
    };
    let mut touched: Option<Range<u32>> = None;
    let mut cover = |span: Range<u32>| {
        if !span.is_empty() {
            touched = Some(match touched.take() {
                Some(have) => have.start.min(span.start)..have.end.max(span.end),
                None => span,
            });
        }
    };

    let rows = rows.start.min(buffer_rows)..rows.end.min(buffer_rows);
    if !rows.is_empty() {
        cover(first_of(rows.start)..past(rows.end - 1));
    }
    if have.map_version != key.map_version && held_hunks != hunks {
        let held: HashSet<&HunkMark> = held_hunks.iter().collect();
        let target: HashSet<&HunkMark> = hunks.iter().collect();
        let gone = held_hunks.iter().filter(|mark| !target.contains(mark));
        for mark in gone.chain(hunks.iter().filter(|mark| !held.contains(mark))) {
            let start = mark.rows.start.min(buffer_rows);
            let after_above = match start {
                0 => 0,
                row => past(row - 1),
            };
            cover(after_above..first_of(mark.rows.end.min(buffer_rows)));
        }
    }

    let touched = touched.unwrap_or(0..0);
    (touched.len() as u32 <= SYNC_SLICE).then_some(touched)
}

/// The next splice that brings `held` toward `target`, or `None` once the
/// terminal holds every line of every excerpt of `target`.
///
/// The held lines that agree with `target` stay. A fill in flight continues
/// where it stopped, through the excerpts after it that hold no line yet.
/// Otherwise the held entries and the target excerpts up to the next pair that
/// agree on a key make one splice. A changed, new, or departed excerpt thus
/// splices its own lines, and a first sync splices the whole stack.
fn next_step(held: &[HeldExcerpt], target: &[ExcerptKey]) -> Option<Step> {
    let agree = |held: &HeldExcerpt, key: &ExcerptKey| held.key == Some(*key);
    let synced = held
        .iter()
        .zip(target)
        .take_while(|(held, key)| agree(held, key) && held.lines == key.layout.rows)
        .count();
    let (held_rest, target_rest) = (&held[synced..], &target[synced..]);
    let step = |held_len: usize, target_len: usize, skip: usize, removed: usize| Step {
        held: synced..synced + held_len,
        target: synced..synced + target_len,
        skip,
        removed,
    };

    match (held_rest.first(), target_rest.first()) {
        (None, None) => None,
        (Some(first), Some(key)) if agree(first, key) => {
            let unsent = held_rest[1..]
                .iter()
                .zip(&target_rest[1..])
                .take_while(|(held, key)| agree(held, key) && held.lines == 0)
                .count();
            Some(step(1 + unsent, 1 + unsent, first.lines, 0))
        },
        _ => {
            let (held_len, target_len) = target_rest
                .iter()
                .enumerate()
                .find_map(|(target_len, key)| {
                    held_rest
                        .iter()
                        .position(|held| agree(held, key))
                        .map(|held_len| (held_len, target_len))
                })
                .unwrap_or((held_rest.len(), target_rest.len()));
            let removed = held_rest[..held_len].iter().map(|held| held.lines).sum();
            Some(step(held_len, target_len, 0, removed))
        },
    }
}

/// Record in `held` that the first `sent` lines past `step.skip` of `step`'s
/// target run went out, with the hunks `target_hunks` gives them.
fn hold(
    held: &mut Vec<HeldExcerpt>,
    target: &[ExcerptKey],
    target_hunks: &[Arc<[HunkMark]>],
    step: &Step,
    sent: usize,
) {
    let mut through = step.skip + sent;
    let entries = target[step.target.clone()]
        .iter()
        .zip(&target_hunks[step.target.clone()])
        .map(|(&key, hunks)| {
            let lines = through.min(key.layout.rows);
            through -= lines;
            HeldExcerpt {
                key: Some(key),
                lines,
                hunks: hunks.clone(),
            }
        });
    held.splice(step.held.clone(), entries);
}

/// An excerpt's header row, a bar across the whole strip in the diff text's
/// gray.
pub fn header_bar(table: &ClassTable) -> LineRuns {
    let mut line = LineRuns::default();
    line.push(Run {
        start_col: 0,
        len: MAX_COLUMNS as u8,
        class: table.edge_class(EdgeClass::DiffText),
        weight: 255,
    });
    line
}

/// The minimap line of display row `row` of a diff whose display is
/// `snapshot`, with the buffer rows `kept` showing, its text as
/// [`display_row`] reads it in the diff text's gray under `changes`, the row's
/// Change Marks from [`row_changes`].
pub(super) fn display_row_line(
    snapshot: &DisplaySnapshot,
    row: u32,
    kept: &[Range<u32>],
    changes: &LineRuns,
    table: &ClassTable,
) -> LineRuns {
    grey_row(display_row(snapshot, row, kept), changes, table)
}

/// The runs of display row `row`'s text, with no frame, for a diff whose
/// display is `snapshot` with the buffer rows `kept` showing.
///
/// A row that shows the file's text summarizes the buffer bytes the row covers
/// rather than its display text, as the editor's own strip summarizes the
/// line. A base line spliced in for a removal summarizes its display text, and
/// so does a fold's placeholder, a row whose buffer row no kept run holds.
pub(super) fn display_row(snapshot: &DisplaySnapshot, row: u32, kept: &[Range<u32>]) -> LineRuns {
    let start = match row_kind(snapshot, row, kept) {
        RowKind::Base | RowKind::Placeholder => {
            return summarize_line(&snapshot.display_line(row), &[], RowMark::NONE);
        },
        RowKind::Text(start) => start,
    };

    let mut line = String::new();
    snapshot
        .buffer_snapshot()
        .rope()
        .line_walk(start.row..start.row + 1)
        .next_into(&mut line);
    // A soft-wrapped line continues on the next display row, so this row ends
    // where that one starts.
    let end = match snapshot.display_to_buffer(DisplayPoint::new(row + 1, 0)) {
        Some(next) if next.row == start.row && next.column > start.column => next.column as usize,
        _ => line.len(),
    };
    let from = (start.column as usize).min(line.len());
    let end = end.clamp(from, line.len());
    summarize_line(&line[from..end], &[], RowMark::NONE)
}

/// The Change Marks of each display row in `rows` of a diff whose display is
/// `snapshot`, with the buffer rows `kept` showing, as the diff view paints
/// the rows' changes.
///
/// A base line spliced in for a removal takes one removed mark across its
/// text, and an added or a moved row one added mark. So does a modified row
/// that no token detail refines. A refined modified row takes an added mark
/// over each of its changed spans, and none when the change removed tokens
/// alone. An unchanged row and a fold's placeholder take none.
///
/// A mark across a row's text runs from its first run's start to its last
/// run's end, so it lies over the gray text column for column.
///
/// A row's marks merge as a band's do in [`band::band_marks`], so a row with
/// many changed spans holds few marks and leaves its text room.
pub fn row_changes(
    snapshot: &DisplaySnapshot,
    rows: Range<u32>,
    kept: &[Range<u32>],
    table: &ClassTable,
) -> Vec<LineRuns> {
    let mut cache = None;
    let states = diff_rows::diff_row_states(snapshot, rows.clone(), &mut cache);
    let across_text = |row: u32, class: EdgeClass| text_mark(snapshot, row, kept, class, table);

    rows.zip(states)
        .map(|(row, state)| {
            let runs: Vec<Run> = match state.kind {
                DiffRowKind::Block { .. } => across_text(row, EdgeClass::MarkRemoved)
                    .into_iter()
                    .collect(),
                DiffRowKind::BufferRow { buffer_row }
                    if !kept.iter().any(|run| run.contains(&buffer_row)) =>
                {
                    Vec::new()
                },
                DiffRowKind::BufferRow { .. } => match state.status {
                    DiffStatus::Modified if state.refined => state
                        .change_spans
                        .iter()
                        .filter_map(|(span, ..)| {
                            mark_run(
                                EdgeClass::MarkAdded,
                                CONTENT_COL + span.start as u32,
                                CONTENT_COL + span.end as u32,
                                table,
                            )
                        })
                        .collect(),
                    DiffStatus::Added | DiffStatus::Moved | DiffStatus::Modified => {
                        across_text(row, EdgeClass::MarkAdded).into_iter().collect()
                    },
                    DiffStatus::Unchanged => Vec::new(),
                },
            };
            band::band_marks(runs.into_iter(), table)
        })
        .collect()
}

/// The Change Marks of each display row in `rows` of a conflict view whose
/// merged column is `snapshot`, with the buffer rows `kept` showing.
///
/// A row that `open` holds, a row of a chunk that still holds its conflict
/// markers, takes one conflict mark across its text, as [`row_changes`] marks
/// a removed row. Every other row takes none, so a chunk that a pick or a
/// hand edit settled shows its text alone.
pub(super) fn conflict_changes(
    snapshot: &DisplaySnapshot,
    rows: Range<u32>,
    kept: &[Range<u32>],
    open: &[Range<u32>],
    table: &ClassTable,
) -> Vec<LineRuns> {
    rows.map(|row| {
        let mark = open
            .iter()
            .any(|open| open.contains(&row))
            .then(|| text_mark(snapshot, row, kept, EdgeClass::MarkConflict, table))
            .flatten();
        band::band_marks(mark.into_iter(), table)
    })
    .collect()
}

/// The Coverage Rail's mark of a display row whose Change Marks are
/// `changes`.
///
/// A row with an added mark takes the added lane, and a row with removed marks
/// alone the removed lane, so the rail speaks the strip's two colors. A
/// conflict view's marked row takes the removed lane too, since the rail has
/// no lane of its own for a conflict.
pub(super) fn display_row_mark(changes: &LineRuns, table: &ClassTable) -> RowMark {
    let holds = |kind: EdgeClass| {
        let class = table.edge_class(kind);
        changes.as_slice().iter().any(|run| run.class == class)
    };
    let lane = if holds(EdgeClass::MarkAdded) {
        Some(EdgeClass::Added)
    } else if holds(EdgeClass::MarkRemoved) || holds(EdgeClass::MarkConflict) {
        Some(EdgeClass::Removed)
    } else {
        None
    };
    RowMark {
        lane: lane.map(|kind| table.edge_class(kind)),
        tick: None,
    }
}

/// One mark of `class` across display row `row`'s text, from its first run's
/// start to its last run's end, so it lies over the gray text column for
/// column. `None` for a row with no text.
fn text_mark(
    snapshot: &DisplaySnapshot,
    row: u32,
    kept: &[Range<u32>],
    class: EdgeClass,
    table: &ClassTable,
) -> Option<Run> {
    let text = display_row(snapshot, row, kept);
    let runs = text.as_slice();
    let start = runs.first().map_or(0, |run| u32::from(run.start_col));
    let end = runs
        .last()
        .map_or(0, |run| u32::from(run.start_col) + u32::from(run.len));
    mark_run(class, start, end, table)
}

/// A full-weight mark of `class` over strip columns `start..end`, clamped to
/// the strip's columns, or `None` when no column of it is left.
pub(super) fn mark_run(class: EdgeClass, start: u32, end: u32, table: &ClassTable) -> Option<Run> {
    let (start, end) = (start.min(MAX_COLUMNS), end.min(MAX_COLUMNS));
    (start < end).then(|| Run {
        start_col: start as u8,
        len: (end - start) as u8,
        class: table.edge_class(class),
        weight: u8::MAX,
    })
}

/// What display row `row` of `snapshot` shows, with the buffer rows `kept`
/// showing.
fn row_kind(snapshot: &DisplaySnapshot, row: u32, kept: &[Range<u32>]) -> RowKind {
    let Some(start) = snapshot.display_to_buffer(DisplayPoint::new(row, 0)) else {
        return RowKind::Base;
    };
    let at = kept.partition_point(|run| run.end <= start.row);
    match kept.get(at).is_some_and(|run| run.contains(&start.row)) {
        true => RowKind::Text(start),
        false => RowKind::Placeholder,
    }
}

#[cfg(test)]
mod tests {
    use super::display_row_mark;
    use crate::{
        minimap::{ClassTable, EdgeClass, LineRuns, RowMark, Run},
        theme::Theme,
    };

    /// A row's Coverage Rail lane reads its Change Marks. An added mark takes
    /// the added lane over any removed mark, removed marks alone take the
    /// removed lane, a conflict mark takes the removed lane, and a row with no
    /// mark takes no lane. No row takes a tick.
    #[test]
    fn each_diff_status_takes_its_mark() {
        let table = ClassTable::from_theme(&Theme::empty());
        let marks = |kinds: &[EdgeClass]| {
            let mut line = LineRuns::default();
            for &kind in kinds {
                line.push(Run {
                    start_col: 8,
                    len: 1,
                    class: table.edge_class(kind),
                    weight: 255,
                });
            }
            line
        };
        let lane = |kind| RowMark {
            lane: Some(table.edge_class(kind)),
            tick: None,
        };
        assert_eq!(
            [
                marks(&[EdgeClass::MarkRemoved, EdgeClass::MarkAdded]),
                marks(&[EdgeClass::MarkRemoved]),
                marks(&[EdgeClass::MarkConflict]),
                marks(&[]),
            ]
            .map(|line| display_row_mark(&line, &table)),
            [
                lane(EdgeClass::Added),
                lane(EdgeClass::Removed),
                lane(EdgeClass::Removed),
                RowMark::NONE
            ],
        );
    }
}
