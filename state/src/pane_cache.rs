//! The cached content paint of a pane, which `Stoat` keeps per pane.
//!
//! [`PaneCacheEntry`] holds the cells, the content lane bytes, and the
//! undercurls a pane's last paint produced, under the [`PaneCacheKey`] of what
//! that paint read. A frame whose key still matches puts the entry back instead
//! of painting the pane again, and a [`Hold`] carries a capture's cells with a
//! frame buffer to the UI thread and back. Render builds the keys and decides
//! when to replay.

use crate::{
    buffer::BufferId,
    buffer_registry::ReadOnly,
    display_map::PaintVersion,
    pane::PaneId,
    undercurl::{UndercurlBatch, UnderlineKind},
    workspace::WorkspaceId,
};
use ratatui::{
    buffer::{Buffer, Cell},
    layout::Rect,
};
use std::sync::Arc;
use stoat_config::{LineNumbers, WrapMode};
use stoat_widgets::ApcScene;

/// Everything an editor pane's content paint reads that changes from one frame
/// to the next.
///
/// Two frames whose keys are equal paint identical content cells, content lane
/// bytes, and undercurl spans, which is the direction a replay needs. The
/// converse is weaker, since several parts move on work that changed no
/// visible cell.
///
/// Nothing here is ordered. A key is only ever compared for equality, and
/// "later" would have no meaning across parts that count different things.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaneCacheKey {
    /// Which buffer, and how far its text has moved. The paint version does not
    /// carry this, because a display map answers only for the mapping it
    /// applies to whatever text it was handed.
    pub buffer: BufferId,
    pub buffer_version: u64,
    /// The five display layers and the display map's own settings, composed.
    pub paint_version: PaintVersion,
    /// What the pane resolves its wrap width from, before installing it on the
    /// display map.
    ///
    /// The install does move the paint version, so this looks redundant. It is
    /// not, because the key is built before the paint that would install it, so
    /// without these a width change would be answered one frame late.
    pub wrap: (Option<WrapMode>, WrapMode, u32),
    /// Which row the viewport starts at. Not visible to any layer version: the
    /// same text scrolled by one row is the same snapshot.
    pub scroll_row: u32,
    /// Where the pane is and how big it is, which decides every geometry the
    /// paint derives.
    pub area: Rect,
    /// The pane's position in the layout, which is the id its minimap strip is
    /// published under.
    pub pane_index: usize,
    /// The theme and the settings the paint reads off the app, neither of which
    /// passes through a display layer.
    pub paint_generation: u64,
    /// The dim the pane's cells and minimap palette are blended by, per
    /// render's `FrameCtx::pane_dim`, and the dim of its text, per render's
    /// `text_fade`, as bits so the key stays comparable.
    ///
    /// A hosted query that does not parse dims the text under its head alone, so
    /// a fade of the pane can come and go under a text that stays as dim.
    ///
    /// Read straight off the settings rather than through the config install,
    /// so a value written into the field directly moves no generation. The same
    /// goes for the line numbering below. Anything the frame reads off settings
    /// without a version of its own belongs here rather than trusting the
    /// generation to have seen it.
    pub dim_bits: [u32; 2],
    pub line_numbers: LineNumbers,
    /// The diagnostics the gutter and the underlines are drawn from.
    pub diagnostics_version: u64,
    /// The diff the gutter indicators are drawn from, and in the diff view both
    /// of its columns.
    pub diff_version: usize,
    /// Whether the editor shows the diff view, which paints the base beside the
    /// buffer.
    pub diff_view: bool,
    /// The diff view's dials, as the soften scale in bits, then the bold, the
    /// underline, and the syntax flags.
    ///
    /// A dial turn moves no generation, so the key holds the dials themselves.
    /// Outside the diff view nothing reads them, and they hold zeros there so a
    /// turn repaints no plain pane.
    pub diff_dials: (u32, bool, bool, bool),
    /// The minimap content published for this pane's buffer, which the strip
    /// paints from and which no display version covers.
    pub minimap_content_id: u32,
    /// The Coverage Rail published beside the strip, which the paint declares
    /// in the strip's last cell. The minimap emit after the paint that sized
    /// the strip makes the rail, so no display version covers it either.
    /// `None` while the strip shows no rail.
    pub minimap_rail_id: Option<u32>,
    /// Whether a minimap strip is drawn at all.
    pub minimap_enabled: bool,
    /// Whether the pane holds the focus. A focused editor numbers its lines
    /// from the cursor and paints its selections, which an unfocused one skips.
    pub focused: bool,
    /// The selection set the pane paints, by its identity. The cursor and
    /// every selection move with it.
    ///
    /// `None` for a changes view whose focused excerpt holds one bare cursor
    /// that the terminal draws. That cursor paints no cell, so a move of it
    /// inside the window replays the pane.
    pub selections: Option<u64>,
    /// Whether a focused pane is in insert mode, where relative numbering
    /// gives way to absolute numbers. `false` for an unfocused pane, which
    /// numbers its lines absolutely in any mode.
    pub insert_mode: bool,
    /// The cell under the mouse, which a focused pane highlights. `None` for an
    /// unfocused pane, which paints no hover.
    pub hover_cell: Option<(u16, u16)>,
    /// Whether a live scene takes the rich gutter and the cursor, which a dead
    /// one leaves to the cells.
    pub scene_live: bool,
    /// Whether the terminal draws the pane's primary cursor, which the pane
    /// otherwise paints as a block. A modal input takes the terminal cursor
    /// whether or not it moves anything else in the pane, so this field
    /// repaints the cell when nothing else does.
    pub terminal_cursor: bool,
    /// Why the buffer must not write back, which a plain editor names on the
    /// ring it draws around its text. A save that finds write access lifts it,
    /// and no version moves with that. `None` for a changes view and a
    /// terminal pane.
    pub read_only: Option<ReadOnly>,
    /// Whether the buffer is a commit message, whose pane draws rulers over its
    /// text. A language set after a paint moves no version, so the key holds
    /// the fact. `false` for a changes view and a terminal pane.
    pub commit_message: bool,
    /// A hash of the Commit Context tray the pane draws at its foot, and 0
    /// for a pane with none. The tray reads the repository, so its draft moves
    /// no version of the buffer, and the key holds the tray itself.
    pub commit_tray: u64,
    /// A hash of the header strip the pane draws at its head, with the cell
    /// and the scale its px lay out by, and 0 for a pane with none. A flip
    /// between Data View and Text moves the strip and no version of the
    /// buffer, so the key holds the strip itself.
    pub head: u64,
    /// A hash of the head that a query hosted over the pane's Structured Text
    /// draws in place of the strip, and 0 for a pane with none. A caret move in
    /// the query, a key typed into it, and a run that lands move no version of
    /// the pane's buffer, so the key holds the head itself.
    pub query: u64,
    /// The landed blames, as [`BlameState::epoch`] counts them, for a pane
    /// that shows the Blame Column, and `None` for any other pane.
    ///
    /// The toggle moves it between the two, and so does each landed blame,
    /// which changes the column while no version of the buffer moves.
    ///
    /// [`BlameState::epoch`]: crate::blame::BlameState::epoch
    pub blame: Option<u64>,
    /// The excerpts a changes view's window shows, hashed with the focused
    /// index, the window's rows, and whether the terminal composites the
    /// stack. Each one counts its buffer, placement, rows, path, fold,
    /// versions, and diagnostics. Zero for an editor pane.
    pub stack: u64,
    /// The terminal a terminal pane shows and its painted selection, hashed.
    /// Zero for any other pane.
    pub terminal: u64,
    /// The stamp of the line notes an editor pane draws, as
    /// [`crate::line_marks::stamp`] makes it. Zero for any other pane.
    ///
    /// A landing hands the editor a new set while the text holds still, the
    /// fold key pages a folded list's tail with no edit, and a save takes the
    /// notes of the buffer's unsaved edits away, so no version of the buffer
    /// moves with any of them. The path a focused pane notes on its
    /// cursor's line lands when the structured store reads it, which trails
    /// the cursor's move for as long as a parse is out. The object the open
    /// data menu would sort notes its line while the menu stays open, and
    /// opening the menu moves no version either.
    pub marks: u64,
}

/// One pane's last content paint, held so a frame whose key still matches puts
/// it back instead of producing it again.
///
/// A pane paints into three channels and all three are reset per frame, so all
/// three are captured. Cells alone would replay the grid and lose the rich
/// gutter, the minimap strip, and the undercurls that ride beside it.
///
/// The status row is not held. It has a rect and a lane of its own, which the
/// capture leaves out.
///
/// The storage is reused across captures rather than rebuilt, so a pane that
/// misses writes over what it held instead of allocating its rect again. The
/// render site therefore takes the entry out of the map before it knows
/// whether this frame captures anything, which is why `key` is `None` while no
/// capture fills it.
#[derive(Default)]
pub struct PaneCacheEntry {
    pub key: Option<PaneCacheKey>,
    /// The content rect the pane painted, with its cells row-major.
    ///
    /// The cells sit behind an `Arc`, since a [`Hold`] shares them with the
    /// job that puts them back into a frame buffer off the loop.
    region: (Rect, Arc<Vec<Cell>>),
    /// Which capture the entry holds, as the render tick of the frame that
    /// took it, so a [`Hold`] names the capture its buffer carries.
    ///
    /// A frame lists the pane by [`Self::changed_tick`] instead, since a
    /// terminal pane's cells change while its capture stays.
    capture_seq: u64,
    /// The render tick of the frame that last changed the pane's cells, by a
    /// capture or by rows painted over one.
    ///
    /// A frame paints a pane at most once, and its panes never overlap, so no
    /// two changes of any pane share both a rect and a tick. The UI thread
    /// relies on that to tell two frames that show the same cells in a rect.
    pub changed_tick: u64,
    /// The screen generation a terminal pane's cells show, which
    /// [`Self::note_repaint`] moves past the capture's [`Self::generation`].
    /// Zero for any other pane.
    shown_generation: u64,
    /// The pane's own slice of its content lane, with the lane's id. The slice
    /// is contiguous because no other pane writes that lane.
    scene: (u32, Vec<u8>),
    /// The spans as the pane pushed them. Their cell records are deliberately
    /// not kept, since those are filled from the finished buffer after every
    /// pane has painted.
    undercurls: Vec<(u16, u16, u16, [u8; 3], UnderlineKind)>,
    /// The last key a frame built for the pane, and whether it differed from
    /// the key before it.
    ///
    /// Two moves in a row mark a run of frames that moves the key on every
    /// frame, such as a held motion key, where a capture never replays. See
    /// [`Self::capture_into`].
    seen: Option<PaneCacheKey>,
    moved: bool,
    /// The screen generation a terminal pane's capture shows. Zero for any
    /// other pane.
    ///
    /// A replay paints again every row the screen damaged since, over the
    /// cells the capture put back, and leaves the capture as it was. A hold of
    /// the capture then stays current, so a held buffer puts the cells back
    /// with no copy. The damaged rows add up until the screen no longer names
    /// them, and then the pane paints whole and captures again.
    pub generation: u64,
}

/// The content lane's length and the span count to hand
/// [`PaneCacheEntry::capture_into`] once the pane has painted.
#[derive(Clone, Copy)]
pub struct PaintMark {
    /// The pane's content lane, with the lane's length before the paint.
    lane: (u32, usize),
    spans: usize,
}

impl PaintMark {
    /// Where the frame's append-only channels stood before a pane painted its
    /// content into `lane`.
    pub fn take(scene: &ApcScene, lane: u32, undercurls: &UndercurlBatch) -> Self {
        Self {
            lane: (lane, scene.lane_bytes(lane).len()),
            spans: undercurls.spans().len(),
        }
    }
}

impl PaneCacheEntry {
    /// Record what the pane just painted, given where the channels stood before
    /// it started, and return whether it did.
    ///
    /// While the user holds a motion key or types, the focused pane's key moves
    /// on every frame. So does the key of every pane that shows the edited
    /// buffer. Such a pane repaints on each frame, and no frame replays the
    /// capture of the frame before it. A paint whose key moved on this frame
    /// and on the frame before it therefore skips the capture and drops what
    /// the entry held. A run of such frames pays for one capture, on its first
    /// frame. The first frame after the run whose key holds captures again.
    ///
    /// A move of the paint version alone is not a move. A paint moves its own
    /// paint version when it installs a wrap width or a diff pairing, so the
    /// frame after a width change moves that part with no input behind it.
    /// Every motion and keystroke moves some other part of the key.
    ///
    /// A capture writes over whatever this entry held, keeping its
    /// allocations, except the cells that a [`Hold`] still shares. It takes
    /// `tick`, the render tick of the frame that painted, as its id, and
    /// `generation`, the screen generation of a terminal pane's paint.
    #[allow(clippy::too_many_arguments)]
    pub fn capture_into(
        &mut self,
        key: PaneCacheKey,
        rect: Rect,
        buf: &Buffer,
        scene: &ApcScene,
        undercurls: &UndercurlBatch,
        mark: PaintMark,
        tick: u64,
        generation: u64,
    ) -> bool {
        let moved = self.seen.is_none_or(|seen| {
            seen != PaneCacheKey {
                paint_version: seen.paint_version,
                ..key
            }
        });
        let in_run = moved && self.moved;
        self.seen = Some(key);
        self.moved = moved;
        if in_run {
            self.key = None;
            return false;
        }

        self.key = Some(key);

        let (held, cells) = &mut self.region;
        *held = rect;
        // While a hold shares the cells, a blank job reads them off the loop,
        // so the capture fills a fresh vector rather than writing under it.
        if Arc::get_mut(cells).is_none() {
            *cells = Arc::default();
        }
        cells_into(buf, rect, Arc::make_mut(cells));
        self.capture_seq = tick;
        self.changed_tick = tick;
        self.generation = generation;
        self.shown_generation = generation;

        let (id, start) = mark.lane;
        let (held_id, bytes) = &mut self.scene;
        *held_id = id;
        bytes.clear();
        bytes.extend_from_slice(&scene.lane_bytes(id)[start..]);

        self.undercurls.clear();
        self.undercurls.extend(
            undercurls.spans()[mark.spans..]
                .iter()
                .map(|span| (span.x, span.y, span.len, span.color, span.style)),
        );
        true
    }

    /// Put the recorded content paint back into this frame's three channels.
    ///
    /// The scene slice goes back into the lane it came from, and the replay
    /// leaves lane 0 open, as a paint at the render site does. The caller
    /// paints the status row.
    ///
    /// The scene append lands nowhere while the scene is dead, which is the
    /// same place the original paint's did, so a session without a listener
    /// replays exactly what it painted.
    ///
    /// With `copy` false, `buf` already holds the cells, from a [`Hold`] of
    /// this capture, so the replay leaves them and writes the scene and the
    /// undercurls alone.
    pub fn replay(
        &mut self,
        buf: &mut Buffer,
        scene: &mut ApcScene,
        undercurls: &mut UndercurlBatch,
        copy: bool,
    ) {
        // The held key is the last one the pane built, so a replayed frame
        // held the key still, which ends any run of moving frames.
        self.moved = false;

        if copy {
            let (rect, cells) = &self.region;
            let width = rect.width as usize;
            for (row, y) in (rect.top()..rect.bottom()).enumerate() {
                let start = buf.index_of(rect.left(), y);
                buf.content[start..start + width]
                    .clone_from_slice(&cells[row * width..(row + 1) * width]);
            }
        }

        let (id, bytes) = &self.scene;
        scene.set_lane(*id);
        scene.buffer().extend_from_slice(bytes);
        scene.end_lane();

        for &(x, y, len, color, style) in &self.undercurls {
            undercurls.push(x, y, len, color, style);
        }
    }

    /// Note that the frame of `tick` painted the rows that a terminal's screen
    /// damaged since the capture, with the screen at `generation`.
    ///
    /// The damaged rows add up until the next capture, so every replay after
    /// output paints rows. A replay at the generation the pane shows already
    /// paints the same cells again, so [`Self::changed_tick`] stays.
    pub fn note_repaint(&mut self, tick: u64, generation: u64) {
        if self.shown_generation != generation {
            self.changed_tick = tick;
            self.shown_generation = generation;
        }
    }

    /// The capture this entry holds, as the [`Hold`] that a frame buffer
    /// carries for `pane`.
    pub fn hold(&self, pane: (WorkspaceId, PaneId)) -> Hold {
        let (rect, cells) = &self.region;
        Hold {
            pane,
            rect: *rect,
            capture: self.capture_seq,
            cells: cells.clone(),
        }
    }

    /// Whether `hold` names the capture this entry holds.
    pub fn is_held_by(&self, hold: &Hold) -> bool {
        hold.capture == self.capture_seq && hold.rect == self.region.0
    }
}

/// A pane's capture that a frame buffer carries, so the paint that takes the
/// buffer back replays that pane with no copy of its cells.
///
/// The frame that replays or captures a pane answers a hold for it, and the
/// hold rides the [`RenderFrame`](crate::ui::RenderFrame) to the UI thread and
/// back with the buffer. The blank job that takes the buffer copies each
/// hold's cells into its rect and blanks every other cell, so a held rect
/// holds the capture whatever painted over it in the buffer's last frame.
#[derive(Clone, Debug)]
pub struct Hold {
    pub pane: (WorkspaceId, PaneId),
    pub rect: Rect,
    /// Which capture of the pane's cache entry the cells are, as the render
    /// tick of the frame that took it.
    pub capture: u64,
    /// The capture's cells over `rect`, row-major.
    pub cells: Arc<Vec<Cell>>,
}

/// Copy `rect`'s cells into `out`, row-major, reusing whatever it already
/// holds.
///
/// A rect's row is contiguous in the buffer, so each one is a single slice
/// copy rather than a cell at a time.
fn cells_into(buf: &Buffer, rect: Rect, out: &mut Vec<Cell>) {
    let width = rect.width as usize;
    // Resized rather than cleared and refilled, since every cell is written
    // below and a same-sized rect leaves the length alone.
    out.resize(width * rect.height as usize, Cell::EMPTY);
    for (row, y) in (rect.top()..rect.bottom()).enumerate() {
        let start = buf.index_of(rect.left(), y);
        out[row * width..(row + 1) * width].clone_from_slice(&buf.content[start..start + width]);
    }
}

#[cfg(test)]
mod tests {
    use super::PaneCacheKey;
    use crate::{buffer::BufferId, buffer_registry::ReadOnly, display_map::PaintVersion};
    use ratatui::layout::Rect;
    use stoat_config::{LineNumbers, WrapMode};

    fn key(paint_version: PaintVersion) -> PaneCacheKey {
        PaneCacheKey {
            buffer: BufferId::new(0),
            buffer_version: 1,
            paint_version,
            scroll_row: 0,
            wrap: (None, WrapMode::EditorWidth, 100),
            area: Rect::new(0, 0, 40, 10),
            pane_index: 0,
            paint_generation: 0,
            dim_bits: [0, 0],
            line_numbers: LineNumbers::Off,
            diagnostics_version: 0,
            diff_version: 0,
            diff_view: false,
            diff_dials: (0, false, false, false),
            minimap_content_id: 0,
            minimap_rail_id: None,
            minimap_enabled: false,
            focused: false,
            selections: Some(0),
            insert_mode: false,
            hover_cell: None,
            scene_live: false,
            terminal_cursor: false,
            read_only: None,
            commit_message: false,
            commit_tray: 0,
            head: 0,
            query: 0,
            blame: None,
            stack: 0,
            terminal: 0,
            marks: 0,
        }
    }

    /// Every field distinguishes two keys, so none of them is along for the
    /// ride.
    ///
    /// A field that compared equal however it moved would be a paint input the
    /// key silently ignores, which is the failure that shows up as a pane
    /// frozen on stale content rather than as a test going red.
    #[test]
    fn each_field_tells_two_keys_apart() {
        let base = key(PaintVersion::default());
        let moved: [(&str, PaneCacheKey); 31] = [
            (
                "buffer",
                PaneCacheKey {
                    buffer: BufferId::new(1),
                    ..base
                },
            ),
            (
                "buffer_version",
                PaneCacheKey {
                    buffer_version: 2,
                    ..base
                },
            ),
            (
                "scroll_row",
                PaneCacheKey {
                    scroll_row: 1,
                    ..base
                },
            ),
            (
                "wrap",
                PaneCacheKey {
                    wrap: (Some(WrapMode::None), WrapMode::EditorWidth, 100),
                    ..base
                },
            ),
            (
                "area",
                PaneCacheKey {
                    area: Rect::new(0, 0, 41, 10),
                    ..base
                },
            ),
            (
                "pane_index",
                PaneCacheKey {
                    pane_index: 1,
                    ..base
                },
            ),
            (
                "paint_generation",
                PaneCacheKey {
                    paint_generation: 1,
                    ..base
                },
            ),
            (
                "dim_bits",
                PaneCacheKey {
                    dim_bits: [0, 1],
                    ..base
                },
            ),
            (
                "line_numbers",
                PaneCacheKey {
                    line_numbers: LineNumbers::Absolute,
                    ..base
                },
            ),
            (
                "diagnostics_version",
                PaneCacheKey {
                    diagnostics_version: 1,
                    ..base
                },
            ),
            (
                "diff_version",
                PaneCacheKey {
                    diff_version: 1,
                    ..base
                },
            ),
            (
                "diff_view",
                PaneCacheKey {
                    diff_view: true,
                    ..base
                },
            ),
            (
                "diff_dials",
                PaneCacheKey {
                    diff_dials: (0, false, true, false),
                    ..base
                },
            ),
            (
                "minimap_content_id",
                PaneCacheKey {
                    minimap_content_id: 1,
                    ..base
                },
            ),
            (
                "minimap_rail_id",
                PaneCacheKey {
                    minimap_rail_id: Some(1),
                    ..base
                },
            ),
            (
                "minimap_enabled",
                PaneCacheKey {
                    minimap_enabled: true,
                    ..base
                },
            ),
            (
                "focused",
                PaneCacheKey {
                    focused: true,
                    ..base
                },
            ),
            (
                "selections",
                PaneCacheKey {
                    selections: Some(1),
                    ..base
                },
            ),
            (
                "insert_mode",
                PaneCacheKey {
                    insert_mode: true,
                    ..base
                },
            ),
            (
                "hover_cell",
                PaneCacheKey {
                    hover_cell: Some((1, 1)),
                    ..base
                },
            ),
            (
                "scene_live",
                PaneCacheKey {
                    scene_live: true,
                    ..base
                },
            ),
            (
                "terminal_cursor",
                PaneCacheKey {
                    terminal_cursor: true,
                    ..base
                },
            ),
            (
                "read_only",
                PaneCacheKey {
                    read_only: Some(ReadOnly::Compressed),
                    ..base
                },
            ),
            (
                "commit_message",
                PaneCacheKey {
                    commit_message: true,
                    ..base
                },
            ),
            (
                "commit_tray",
                PaneCacheKey {
                    commit_tray: 1,
                    ..base
                },
            ),
            ("head", PaneCacheKey { head: 1, ..base }),
            ("query", PaneCacheKey { query: 1, ..base }),
            (
                "blame",
                PaneCacheKey {
                    blame: Some(0),
                    ..base
                },
            ),
            ("stack", PaneCacheKey { stack: 1, ..base }),
            (
                "terminal",
                PaneCacheKey {
                    terminal: 1,
                    ..base
                },
            ),
            ("marks", PaneCacheKey { marks: 1, ..base }),
        ];

        for (field, other) in moved {
            assert_ne!(base, other, "{field} has to tell two keys apart");
        }

        assert_eq!(base, key(PaintVersion::default()), "and equal parts agree");
    }
}
