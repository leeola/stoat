//! The minimap strip of a per-file diff view, one row per display row.
//!
//! A diff view splices the base lines of a removal into its display, so its
//! strip summarizes the display rows the editor scrolls through rather than
//! the buffer's lines. Every row draws its text in the diff text's gray, and
//! Change Marks color the parts that changed. An added part takes green on a
//! live row, and a removed base line takes red. The rows follow no diff dial.
//!
//! Past one display row per strip row the rows fold into bands, as an editor's
//! strip folds its lines, read from the display rows themselves. A display
//! that the Thumb Minimum's cap stops from fitting scrolls on the strip, with
//! a Coverage Rail beside it that marks each band of display rows holding a
//! hunk.
//!
//! A conflict view's strip follows its merged column the same way. Its rows
//! draw the merged text in the same gray, and its one Change Mark is the
//! conflict pink across each line of a chunk that still holds its markers.

use super::{
    LineRuns, RowMark, SYNC_BUDGET, SYNC_SLICE,
    band::{self, BandSource, LineStat},
    density::{self, Density, Tier},
    diff_changes::{conflict_changes, display_row, display_row_mark, row_changes},
    emit::{WEIGHTED_RUN_PROTOCOL, convert_minimap_runs, encode_rail_update, strip_density},
    rows::PassRail,
};
use crate::{
    app::Stoat,
    conflict_session,
    display_map::DisplaySnapshot,
    editor_state::EditorId,
    workspace::{Workspace, WorkspaceId},
};
use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    ops::Range,
    slice,
    time::Duration,
};
use stoat_config::MinimapMode;
use stoatty_protocol::command::{self, MinimapLinesCommand};

/// The minimap strip of one diff view editor, kept in step with the editor's
/// display rows.
///
/// The terminal holds the rows already sent, which `held` mirrors. A change of
/// what the rows show starts a pass over every row, and the pass sends only the
/// rows that come out different from the held ones, a slice at a time under
/// the sync budget.
pub struct DiffViewStrip {
    content_id: u32,
    /// Time one sync spends summarizing before it leaves the rest of a pass
    /// for the next frame.
    pub budget: Duration,
    /// The rows the terminal holds.
    held: Vec<LineRuns>,
    /// The [`ClassTable::class_version`] the rows were summarized under.
    classes: u64,
    /// How many display rows each row stands for.
    density: Density,
    /// A hash of the display, text, and diff versions the rows show.
    versions: u64,
    /// The first row the pass in flight has not summarized yet, or `None` once
    /// the held rows show what the inputs ask for.
    next: Option<u32>,
    /// The Coverage Rail the strip shows while the display does not fit it.
    rail: PassRail,
}

impl DiffViewStrip {
    /// A strip on content store `content_id`, whose Coverage Rail takes store
    /// `rail_id` when the display does not fit.
    pub(crate) fn new(content_id: u32, rail_id: u32) -> Self {
        Self {
            content_id,
            budget: SYNC_BUDGET,
            held: Vec::new(),
            classes: 0,
            density: Density::LINE,
            versions: 0,
            next: Some(0),
            rail: PassRail::new(rail_id),
        }
    }

    /// The id naming the strip's content store on the terminal.
    pub fn content_id(&self) -> u32 {
        self.content_id
    }

    /// The content id of the Coverage Rail the strip holds, `None` while the
    /// display fits the strip and so shows no rail.
    pub fn held_rail_id(&self) -> Option<u32> {
        self.rail.held_id()
    }

    /// Whether the last sync left rows of a pass unsent.
    pub fn build_pending(&self) -> bool {
        self.next.is_some()
    }
}

/// A slice of a diff view's display rows, as a band's row reads them.
///
/// The Change Marks of the slice's rows are read once, since the band rows and
/// the Coverage Rail both take them.
struct DisplayRows<'a> {
    snapshot: &'a DisplaySnapshot,
    /// The buffer rows that show, every one in a diff view.
    kept: &'a [Range<u32>],
    comment_prefixes: &'a [&'a str],
    /// The slice's first display row.
    first: u32,
    /// The Change Marks of each display row of the slice, from `first` on.
    changes: Vec<LineRuns>,
    /// The Coverage Rail's mark of each display row of the slice, from `first`
    /// on.
    marks: Vec<RowMark>,
}

impl BandSource for DisplayRows<'_> {
    fn stat(&self, row: u32) -> LineStat {
        band::line_stat(&self.snapshot.display_line(row), self.comment_prefixes)
    }

    fn content(&self, row: u32) -> LineRuns {
        display_row(self.snapshot, row, self.kept)
    }

    fn changes(&self, row: u32) -> LineRuns {
        self.changes[(row - self.first) as usize]
    }
}

/// Bring the strip of diff view editor `editor_id` in workspace `ws_id` in step
/// with the editor's display rows, and append its splices to `out`.
///
/// A conflict view editor's strip syncs here too. Its rows take the conflict
/// marks of its open chunks in place of a diff's Change Marks.
///
/// A change of the class table, the density, the display, the text, or the
/// diff starts a pass over every row. A parse or arrived LSP tokens start
/// none, since every row draws its text in one gray and reads no syntax token.
///
/// Each sync summarizes the pass's rows in slices of at most [`SYNC_SLICE`]
/// until its time budget runs out, and sends the runs of rows that differ from
/// the held ones. The pass ends by cutting the held rows past the display's
/// last row.
///
/// The strip's density lands on the editor, which places the strip's thumb
/// and maps a press on the strip.
///
/// While the display does not fit the strip, the pass also folds the marks of
/// its rows into the Coverage Rail, which goes out whole at the end of the
/// pass when it changed. A density that fits drops the rail as its pass
/// starts.
pub(crate) fn sync_diff_view_strip(
    stoat: &mut Stoat,
    ws_id: WorkspaceId,
    editor_id: EditorId,
    out: &mut Vec<u8>,
) {
    let weighted = stoat.stoatty_protocol >= WEIGHTED_RUN_PROTOCOL;
    let thumb_min_rows = stoat.minimap_thumb_min_rows();
    let single_strip = match stoat.minimap_mode() {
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
    let diff_view_strips = &mut surface.ledger.diff_view_strips;
    let (Some(ws), Some(strip)) = (
        workspaces.get_mut(ws_id),
        diff_view_strips.get_mut(&(ws_id, editor_id)),
    ) else {
        return;
    };
    let Workspace {
        editors, buffers, ..
    } = ws;
    let Some(editor) = editors.get_mut(editor_id) else {
        return;
    };

    let buffer_id = editor.buffer_id;
    let snapshot = editor.display_map.snapshot();
    let display_rows = snapshot.line_count();
    let density = strip_density(
        display_rows,
        single_strip.unwrap_or(editor.minimap_rect),
        editor.viewport_rows.unwrap_or(0),
        thumb_min_rows,
    );
    editor.minimap_density = (density.tier != Tier::Line).then_some(density);
    let versions = {
        let mut hasher = DefaultHasher::new();
        snapshot.buffer_snapshot().version().hash(&mut hasher);
        snapshot.paint_version().hash(&mut hasher);
        editor.display_map.diff_version().hash(&mut hasher);
        hasher.finish()
    };
    let classes = minimap_class_table.class_version;
    let inputs = (classes, density, versions);
    if (strip.classes, strip.density, strip.versions) != inputs {
        (strip.classes, strip.density, strip.versions) = inputs;
        strip.next = Some(0);
    }
    let Some(mut row) = strip.next else {
        return;
    };
    if row == 0
        && let Some((rail_id, update)) = strip.rail.start(density, display_rows)
    {
        encode_rail_update(out, rail_id, update, weighted);
    }

    let comment_prefixes = buffers
        .language_for(buffer_id)
        .map_or(&[][..], |language| language.line_comments);
    let buffer_rows = 0..snapshot.buffer_line_count();
    let kept = slice::from_ref(&buffer_rows);
    let open = editor
        .conflict_view
        .as_deref()
        .map(|state| conflict_session::open_rows(state, &snapshot));
    let target = density::rows(display_rows, density.lines_per_row);
    let content_id = strip.content_id;
    let mut send = |start: u32, removed: u32, lines: Vec<LineRuns>| {
        let splice = MinimapLinesCommand {
            content_id,
            start,
            removed,
            lines: lines.into_iter().map(convert_minimap_runs).collect(),
        };
        match weighted {
            true => command::encode_minimap_runs_into(out, &splice),
            false => command::encode_minimap_lines_into(out, &splice),
        }
    };

    let started = executor.now();
    loop {
        let end = (row + SYNC_SLICE).min(target);
        let bands = row..end;
        let display = bands.start * density.lines_per_row
            ..(bands.end * density.lines_per_row).min(display_rows);
        let changes = match &open {
            Some(open) => {
                conflict_changes(&snapshot, display.clone(), kept, open, minimap_class_table)
            },
            None => row_changes(&snapshot, display.clone(), kept, minimap_class_table),
        };
        let marks = changes
            .iter()
            .map(|line| display_row_mark(line, minimap_class_table))
            .collect();
        let source = DisplayRows {
            snapshot: &snapshot,
            kept,
            comment_prefixes,
            first: display.start,
            changes,
            marks,
        };
        let lines: Vec<LineRuns> = bands
            .clone()
            .map(|at| {
                let band = density::band(at, density.lines_per_row, display_rows);
                band::change_band_row(&source, band, density.tier, minimap_class_table)
            })
            .collect();
        strip
            .rail
            .note(display.start, &source.marks, minimap_class_table);
        hold_rows(&mut strip.held, row, lines, &mut send);
        row = end;

        if row >= target {
            let excess = (strip.held.len() as u32).saturating_sub(target);
            if excess > 0 {
                send(target, excess, Vec::new());
                strip.held.truncate(target as usize);
            }
            strip.next = None;
            if let Some((rail_id, update)) = strip.rail.finish() {
                encode_rail_update(out, rail_id, update, weighted);
            }
            return;
        }
        // The clock is read after each slice, so a sync that arrives with the
        // budget spent still sends one.
        if executor.now().duration_since(started) >= strip.budget {
            strip.next = Some(row);
            return;
        }
    }
}

/// The viewport's top and span in display rows, for the thumb of a diff
/// view's strip and a press on it.
///
/// The strip holds one row per display row, so the view needs no conversion
/// to buffer lines. The span stops at the display's last row and is at least
/// 1.
pub fn diff_view_window(
    snapshot: &DisplaySnapshot,
    scroll_offset: f32,
    viewport_rows: u32,
) -> (f32, u16) {
    let top = scroll_offset.max(0.0);
    let left = snapshot.line_count().saturating_sub(top as u32);
    let visible = viewport_rows.min(left).max(1);
    (top, visible.min(u32::from(u16::MAX)) as u16)
}

/// Hold `lines` as the rows from `start` on, and send each run of them that
/// differs from the held rows through `send`, as a start, a count of held rows
/// it replaces, and its rows.
///
/// A row past the held rows extends them. `start` is never past the held
/// rows' end, since a pass summarizes its rows in order from the first.
pub(super) fn hold_rows(
    held: &mut Vec<LineRuns>,
    start: u32,
    lines: Vec<LineRuns>,
    send: &mut impl FnMut(u32, u32, Vec<LineRuns>),
) {
    let mut splice: Option<(u32, u32, Vec<LineRuns>)> = None;
    for (at, line) in (start..).zip(lines) {
        let index = at as usize;
        if held.get(index) == Some(&line) {
            if let Some((first, removed, lines)) = splice.take() {
                send(first, removed, lines);
            }
            continue;
        }

        let removed = u32::from(index < held.len());
        match held.get_mut(index) {
            Some(slot) => *slot = line,
            None => held.push(line),
        }
        match &mut splice {
            Some((_, count, lines)) => {
                *count += removed;
                lines.push(line);
            },
            None => splice = Some((at, removed, vec![line])),
        }
    }
    if let Some((first, removed, lines)) = splice {
        send(first, removed, lines);
    }
}
