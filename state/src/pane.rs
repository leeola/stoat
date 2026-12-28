use crate::{
    commit_list::CommitListId,
    data_diff::DataDiffId,
    diff_changes::DiffChangesId,
    editor_state::{EditorId, EditorState},
    jumplist::{ChangeLanding, JumpList},
    run::RunId,
    table::{TableId, relation::RelationRef},
    term_session::TermId,
    window::MAIN_WINDOW_NAME,
};
use ratatui::layout::Rect;
use serde::{Deserialize, Serialize, de::IgnoredAny};
use slotmap::{SlotMap, new_key_type};
use std::{collections::HashMap, path::PathBuf};
use stoat_text::BufferId;

new_key_type! {
    pub struct PaneId;
    pub struct DockId;
    pub struct NodeId;
}

/// Minimum cells a pane keeps on either side of a divider being dragged, so a
/// resize can never collapse a neighbor to nothing.
const MIN_PANE_EXTENT: u16 = 2;

/// Denominator of one focused-pane resize step. Each step moves the pane by
/// this fraction of its parent split's extent, so a step feels the same on a
/// small screen and a large one.
const RESIZE_STEP_DIVISOR: u16 = 10;

/// Cells a floating pane's box leaves bare around it across each dimension,
/// one on each side, the thinnest surround a modal box keeps.
const FLOAT_MARGIN: u16 = 2;

/// The least box a Largest float asks for, the boards' 1040 by 780 px over the
/// 9 by 18 px cell, each rounded up.
const LARGEST_FLOOR: (u16, u16) = (116, 44);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Axis {
    /// Children stacked top-to-bottom (horizontal divider line).
    Horizontal,
    /// Children side-by-side left-to-right (vertical divider line).
    Vertical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Up,
    Down,
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DividerOrientation {
    Vertical,
    Horizontal,
}

/// A single-line segment painted in the 1-cell gap between two adjacent
/// children of a [`Split`]. `(x, y)` is the top-left; for a
/// [`DividerOrientation::Vertical`] segment the line extends downward for
/// `len` rows, for [`DividerOrientation::Horizontal`] it extends rightward
/// for `len` columns. `touches_focus` is true when the focused pane lives
/// on either side of this gap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Divider {
    pub orientation: DividerOrientation,
    pub x: u16,
    pub y: u16,
    pub len: u16,
    pub touches_focus: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum View {
    Label(String),
    Editor(EditorId),
    /// An image file, shown as its name and size until something can draw it.
    ///
    /// Carries no buffer and no editor. There is nothing to edit, nothing to
    /// save, and no language to serve, so an editor behind it would only need
    /// explaining away at every turn.
    Image {
        path: PathBuf,
        px: (u32, u32),
    },
    Run(RunId),
    Agent(TermId),
    Terminal(TermId),
    /// A commits list, whose state lives in the workspace's list collection
    /// rather than in the pane, so a parked tab's id stays valid while the tab
    /// is out of sight.
    Commits(CommitListId),
    /// The changes view, every change against the diff base as one hunk list.
    ///
    /// Its state lives in the workspace's changes view collection rather than
    /// in the pane, as a commits list's does, so a parked tab's id stays valid
    /// while the tab is out of sight.
    DiffChanges(DiffChangesId),
    /// A table view, a data file's buffer shown as a grid of its records.
    ///
    /// Its state lives in the workspace's `tables`, as a changes view's does,
    /// and holds the view it covers, which closing the table shows again.
    Table(TableId),
    /// A data file's diff drawn in the file's own shape, two grids for a table
    /// file, over the view it covers.
    ///
    /// Its state lives in the workspace's `data_diffs`, as a table's does, and
    /// holds the view it covers, which closing the diff shows again.
    DataDiff(DataDiffId),
    /// A DuckDB relation's table view as a saved session holds it, by its
    /// database's path and its relation, `None` for a database that held none.
    ///
    /// A table's state ends with its session, so a save writes this in a
    /// relation's table's place. It exists only between a save and the first
    /// pump after a restore, which shows the relation again, or the closed
    /// label when the database lacks it, as
    /// [`sync_data_views`](crate::table::sync_data_views) says.
    Database {
        path: PathBuf,
        relation: Option<RelationRef>,
        /// Whether the table held its database's catalog, which the restored
        /// table holds again.
        ///
        /// The catalog's selection, its held join pick, and its marks of new
        /// relations end with the session, so the restored catalog selects
        /// the shown relation. A view saved without the field reads as one
        /// with no catalog.
        #[serde(default)]
        catalog: bool,
    },
}

/// How a pane is presented on screen.
///
/// [`Placement::Split`] and [`Placement::Float`] are in use. The other variants
/// hold places for modal and docked panes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "PlacementRepr")]
pub enum Placement {
    /// Managed by the split tree layout.
    Split,
    /// Centered overlay that blocks input to panes underneath.
    Modal,
    /// Drawn on a Float Plate over the split layout, outside the split tree.
    /// The pane stays in the slotmap, takes focus as any pane does, and its
    /// `area` is the body of its plate.
    Float,
    /// Pinned to a window edge.
    Dock,
    /// Exists but not rendered.
    Hidden,
}

/// The placements a state file may hold.
///
/// `Window` is one a version that bound a pane to an OS window wrote.
#[derive(Deserialize)]
enum PlacementRepr {
    Split,
    Modal,
    Float,
    Dock,
    Hidden,
    Window(IgnoredAny),
}

impl From<PlacementRepr> for Placement {
    fn from(repr: PlacementRepr) -> Self {
        match repr {
            PlacementRepr::Split => Placement::Split,
            PlacementRepr::Modal => Placement::Modal,
            PlacementRepr::Float => Placement::Float,
            PlacementRepr::Dock => Placement::Dock,
            PlacementRepr::Hidden => Placement::Hidden,
            // A pane saved in a window has no leaf, as a saved float has none,
            // and the restore docks every float.
            PlacementRepr::Window(_) => Placement::Float,
        }
    }
}

/// The box a floating pane asks for, which a window too small for it
/// shrinks to fit inside its margin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FloatSize {
    /// The boards' 720 by 640 px Floating Pane.
    Medium,
    /// The boards' Commit Float, four fifths of the window each way and never
    /// under 116 by 44 cells, so a wide window gives paths and subjects room.
    Largest,
}

impl FloatSize {
    /// The box's columns and rows in a window of `window` columns and rows.
    ///
    /// `Medium` is the boards' px over the 9 by 18 px cell, each rounded up, in
    /// any window.
    pub fn cells(self, window: (u16, u16)) -> (u16, u16) {
        let four_fifths = |cells: u16| u16::try_from(u32::from(cells) * 4 / 5).unwrap_or(u16::MAX);
        match self {
            Self::Medium => (80, 36),
            Self::Largest => (
                four_fifths(window.0).max(LARGEST_FLOOR.0),
                four_fifths(window.1).max(LARGEST_FLOOR.1),
            ),
        }
    }
}

/// The rows of a floating pane's box, which the plate look and the bordered
/// box share, so no layout reads the look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FloatRects {
    /// The whole box, its border or plate edge included.
    pub outer: Rect,
    /// The cells inside the border.
    pub inner: Rect,
    /// The first row inside the border, which holds the plate's header.
    pub header: Rect,
    /// The rows between the header and the status row, which the pane's view
    /// paints in.
    pub body: Rect,
    /// The pane's status row, the last row inside the border, or an empty
    /// rect at the inner bottom when the box has no room for it.
    pub status: Rect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DockSide {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DockVisibility {
    Open { width: u16 },
    Minimized,
    Hidden,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DockPanel {
    pub view: View,
    pub side: DockSide,
    pub visibility: DockVisibility,
    pub default_width: u16,
    /// The name of the window the dock stands in.
    ///
    /// Docks belong to the workspace rather than to a layout, so a dock keeps its
    /// window and the area that window gave it while another window's layout is
    /// seated. A dock saved without one belongs to the main window.
    #[serde(default = "main_window_name")]
    pub window: String,
    #[serde(skip)]
    pub area: Rect,
}

impl DockPanel {
    pub fn effective_width(&self) -> u16 {
        match self.visibility {
            DockVisibility::Open { width } => width,
            DockVisibility::Minimized => 1,
            DockVisibility::Hidden => 0,
        }
    }
}

fn main_window_name() -> String {
    MAIN_WINDOW_NAME.to_owned()
}

/// Which of a workspace's focusable panels holds focus.
///
/// `SplitPane` is a unit variant on purpose. The focused split pane is always
/// [`PaneTree::focus`], so carrying a `PaneId` here would just be a second copy
/// that no pane-close path updates, leaving a dangling key that panics on the
/// next lookup. Resolve the live pane through [`PaneTree::focus`] instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusTarget {
    SplitPane,
    Dock(DockId),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pane {
    pub view: View,
    /// View this pane showed before the one in front took its place.
    ///
    /// A shell, an agent or a commits list waits here for the command that
    /// returns to it. A shell or an agent that still runs also comes back when
    /// a terminal in front of it exits or goes global. Any other view that a
    /// terminal covers comes back only when that terminal goes global, or exits
    /// in the last split pane, which cannot close.
    ///
    /// `serde(skip)`: a restored terminal respawns as a fresh shell, so a
    /// restored session has no meaningful prior view to return to.
    #[serde(skip)]
    pub prev_view: Option<View>,
    pub placement: Placement,
    #[serde(skip)]
    pub area: Rect,
    pub index: u32,
    /// Cross-buffer jump history for this pane, surviving the `EditorState`
    /// swaps a cross-file open performs.
    ///
    /// The list persists with the layout, so a restored session walks the
    /// jumps the pane recorded before the save. An entry into a buffer whose
    /// history saves compacted is re-anchored on save, because its anchors
    /// name insertions the compacted history does not hold. A file written
    /// before the field reads as an empty list.
    #[serde(default)]
    pub jumplist: JumpList,
    /// What the last change walk in this pane landed on, read by `DiffBack`
    /// and `DiffForward`.
    ///
    /// Per pane because the jumplist it is compared against is per pane.
    ///
    /// `serde(skip)`: a landing marks where this session's change walk stands,
    /// so a restored session starts with none, and `DiffBack` and
    /// `DiffForward` start from the plain walk.
    #[serde(skip)]
    pub change_landing: Option<ChangeLanding>,
    /// Whether `:diff-files` has latched review mode on for this pane,
    /// surviving the `EditorState` swaps a cross-file navigation makes.
    ///
    /// The flag the view itself reads lives on the editor, and every navigation
    /// builds a fresh one, so review intent has to be held somewhere the
    /// navigation does not replace. While this is set, a buffer the pane shows
    /// opens as a diff when it has a hunk or a staged mark against the diff
    /// base. A buffer with neither opens plain, and the flag stays set.
    ///
    /// Leaving the diff view clears it. So does a diff that opens in another
    /// pane of the tab, because a tab holds one diff, and so does a covered
    /// shell that comes back to the pane.
    ///
    /// The view follows the buffer's hunks when they land. Until then, the
    /// buffer keeps the view the pane showed before it, so a walk through
    /// changed files does not flash the plain layout between two diffs.
    ///
    /// Per pane rather than per workspace, because the widen it engages is per
    /// pane and a second pane stays independent of this one.
    ///
    /// `serde(skip)`: session intent rather than persisted layout, so a
    /// restored session starts unlatched.
    #[serde(skip)]
    pub diff_mode: bool,
    /// Whether the pane shows the Blame Column while it shows a plain editor.
    ///
    /// Per pane rather than per editor, because each cross-file open replaces
    /// the editor, and the column stays while the pane moves between files. A
    /// diff view or a conflict view hides the column without clearing the flag,
    /// as [`Self::blames`] reads it.
    ///
    /// `serde(skip)`: session intent rather than persisted layout, so a
    /// restored session starts with the column off.
    #[serde(skip)]
    pub blame: bool,
    /// The buffers this pane has shown, oldest first and each once.
    ///
    /// A buffer enters when the pane moves off it, and
    /// [`goto_last_accessed`](crate::buffer_lifecycle::goto_last_accessed)
    /// switches back to the most recent entry. A dropped scratch leaves an entry
    /// for a buffer that no longer exists, and a buffer shown again keeps the
    /// entry from its earlier visit. The switch passes over both.
    ///
    /// Per pane rather than per workspace, so each split switches back among
    /// the buffers it has shown. A new split starts from a copy of the history
    /// of the pane it splits from. A workspace-wide most-recent list answers
    /// with buffers the pane never displayed.
    ///
    /// The history persists with the layout, so a restored session switches
    /// back among the buffers each pane showed before the save. The save keeps
    /// the buffers an editor holds and the buffers with unsaved edits, and the
    /// restore keeps only the entries for buffers it brought back. A buffer
    /// that one session dropped therefore leaves the history rather than ride
    /// into every later save. A file written before the field reads as an
    /// empty history.
    #[serde(default)]
    pub buffer_history: Vec<BufferId>,
    /// The pane this one was split from, which takes focus back when this one
    /// closes or is taken by another layout.
    ///
    /// A pane that nothing was split from, or whose opener has left the tree,
    /// hands focus to the next pane in traversal order instead. The opener
    /// stays with the slot when a swap moves the pane's content.
    ///
    /// A save skips it, since which pane a split came from is session history
    /// rather than persisted layout.
    #[serde(skip)]
    pub opener: Option<PaneId>,
    /// The file that shows in this pane once its background read lands, or
    /// `None` when the pane awaits none.
    ///
    /// The pane holds the file, because a read that held the pane could not find
    /// it again. A [`PaneId`] is a key of one layout's own map, and each tab and
    /// each window has a layout of its own, so there the same id is another pane.
    /// The wait moves with the pane's content, to another place of its layout and
    /// to another layout.
    ///
    /// What is asked for in the pane next ends the wait, so that it stays in
    /// front. A close asks for nothing, and neither does a file that the follow of
    /// changes brings, so the pane goes on waiting then.
    ///
    /// The read ends with the process, so a saved layout leaves the wait out.
    ///
    /// See also:
    /// - [`Self::show`] to show a view that was asked for.
    /// - [`keep_wait`](crate::buffer_lifecycle::keep_wait) to show a file that nobody asked for.
    #[serde(skip)]
    pub awaits: Option<PathBuf>,
}

impl Pane {
    /// Put `view`, which was asked for in this pane, in front, and return the view
    /// it takes the place of.
    ///
    /// A pane that awaits a file waits no more, so what was asked for last stays
    /// in front.
    pub fn show(&mut self, view: View) -> View {
        self.awaits = None;
        std::mem::replace(&mut self.view, view)
    }

    /// Whether the pane shows the Blame Column over `editor`, the editor of its
    /// view.
    ///
    /// The column shows only on a plain editor, so a diff view and a conflict
    /// view hide it while [`Self::blame`] stays set.
    pub fn blames(&self, editor: &EditorState) -> bool {
        self.blame
            && matches!(self.view, View::Editor(_))
            && !editor.diff_view
            && editor.conflict_view.is_none()
    }

    /// Move `id` to the tail of [`Self::buffer_history`], as the buffer the pane
    /// showed most recently.
    pub(crate) fn record_shown(&mut self, id: BufferId) {
        self.buffer_history.retain(|shown| *shown != id);
        self.buffer_history.push(id);
    }

    /// Drop `id`, a closed buffer, from the pane's buffer history and jumplist.
    pub(crate) fn forget_buffer(&mut self, id: BufferId) {
        self.buffer_history.retain(|shown| *shown != id);
        self.jumplist.remove_buffer(id);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Split {
    axis: Axis,
    children: Vec<NodeId>,
    /// Per-child fractions of the split's usable extent, one entry per child.
    /// Empty (the default) means divide evenly. A membership change clears it
    /// back to even. Rides serde so a resized layout survives restart. Old
    /// sessions without the field deserialize to empty.
    #[serde(default)]
    weights: Vec<f32>,
    #[serde(skip)]
    area: Rect,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum NodeContent {
    Leaf(PaneId),
    Split(Split),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Node {
    parent: NodeId,
    content: NodeContent,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PaneTree {
    root: NodeId,
    focus: PaneId,
    #[serde(skip)]
    area: Rect,
    panes: SlotMap<PaneId, Pane>,
    nodes: SlotMap<NodeId, Node>,
    next_index: u32,
    #[serde(skip)]
    stack: Vec<(NodeId, Rect)>,
    /// The most recent split pane to hold focus, the split pane focus returns
    /// to when a float closes. Transient, resolved through
    /// [`Self::last_split_focus`] which falls back when it goes stale.
    #[serde(skip)]
    last_split_focus: PaneId,
    /// The split pane currently expanded to full tree width, hiding the panes it
    /// covers. Transient view scratch: a restored session opens unwidened.
    #[serde(skip)]
    widened: Option<PaneId>,
    /// Each split pane's area before a widen overlays the layout.
    ///
    /// A widen zeroes the panes it covers, but the dividers, their hit test, a
    /// divider drag, and a pane resize keep the natural geometry, so they read
    /// it here.
    #[serde(skip)]
    natural: HashMap<PaneId, Rect>,
    /// The rows between two stacked panes, which hold the upper pane's status
    /// row.
    ///
    /// A plain status row takes one row and a band takes two. The frame sets it
    /// from [`crate::Stoat::status_rows`] before each layout, and a restored or
    /// copied tree holds one until then.
    #[serde(skip, default = "one_row")]
    pub row_gap: u16,
    /// The window's columns and rows, which a [`FloatSize::Largest`] float
    /// sizes itself by.
    ///
    /// The frame sets it from [`crate::Stoat::size`] before each layout, and a
    /// restored or copied tree holds zeros until then, which read as the
    /// tree's own area.
    #[serde(skip)]
    pub window_cells: (u16, u16),
    /// The floating panes with the box each asks for, from the bottom of the
    /// stack to the top.
    ///
    /// A save skips it, since the stacking order is session state rather than
    /// layout.
    #[serde(skip)]
    floats: Vec<(PaneId, FloatSize)>,
}

impl PaneTree {
    pub fn new(area: Rect) -> Self {
        let mut panes = SlotMap::with_key();
        let mut nodes = SlotMap::with_key();

        let pane_id = panes.insert(Pane {
            view: View::Label("Pane 0".into()),
            prev_view: None,
            placement: Placement::Split,
            area,
            index: 0,
            jumplist: JumpList::default(),
            change_landing: None,
            diff_mode: false,
            blame: false,
            buffer_history: Vec::new(),
            opener: None,
            awaits: None,
        });

        let root_id = nodes.insert(Node {
            parent: NodeId::default(),
            content: NodeContent::Leaf(pane_id),
        });
        nodes[root_id].parent = root_id;

        Self {
            root: root_id,
            focus: pane_id,
            area,
            panes,
            nodes,
            next_index: 1,
            stack: Vec::new(),
            last_split_focus: pane_id,
            widened: None,
            natural: HashMap::new(),
            row_gap: one_row(),
            window_cells: (0, 0),
            floats: Vec::new(),
        }
    }

    /// A copy of the tree as a save writes it and a restore reads it back.
    ///
    /// The fields a save skips come back at their defaults. The copy has no
    /// geometry or widen until the next layout, no view a terminal replaced, no
    /// change landing, and no diff latch, so a copied workspace takes none of
    /// the source's session state.
    pub(crate) fn persisted_copy(&self) -> PaneTree {
        // Each type destructures whole, so a field added to the tree, a pane, a
        // node, or a split fails to compile here until it is kept or reset.
        let PaneTree {
            root,
            focus,
            area: _,
            panes,
            nodes,
            next_index,
            stack: _,
            last_split_focus: _,
            widened: _,
            natural: _,
            row_gap: _,
            window_cells: _,
            floats: _,
        } = self;

        let mut panes = panes.clone();
        for pane in panes.values_mut() {
            let Pane {
                view: _,
                prev_view,
                placement: _,
                area,
                index: _,
                jumplist: _,
                change_landing,
                diff_mode,
                blame,
                buffer_history: _,
                opener,
                awaits,
            } = pane;
            *prev_view = None;
            *area = Rect::default();
            *change_landing = None;
            *diff_mode = false;
            *blame = false;
            *opener = None;
            *awaits = None;
        }

        let mut nodes = nodes.clone();
        for node in nodes.values_mut() {
            let Node { parent: _, content } = node;
            if let NodeContent::Split(Split {
                axis: _,
                children: _,
                weights: _,
                area,
            }) = content
            {
                *area = Rect::default();
            }
        }

        PaneTree {
            root: *root,
            focus: *focus,
            area: Rect::default(),
            panes,
            nodes,
            next_index: *next_index,
            stack: Vec::new(),
            last_split_focus: PaneId::default(),
            widened: None,
            natural: HashMap::new(),
            row_gap: one_row(),
            window_cells: (0, 0),
            floats: Vec::new(),
        }
    }

    /// A layout of one pane showing `view`, whose panes count their indices
    /// from `first_index`.
    ///
    /// This is how a window's global column starts, so its pool ids never meet
    /// a session pane's.
    pub fn column(view: View, first_index: u32) -> Self {
        let mut tree = Self::new(Rect::default());
        let root = tree.focus;
        tree.panes[root].view = view;
        tree.panes[root].index = first_index;
        tree.next_index = first_index + 1;
        tree
    }

    pub fn focus(&self) -> PaneId {
        self.focus
    }

    /// Focus `id`, which raises it to the top of the stack when it floats.
    pub fn set_focus(&mut self, id: PaneId) {
        if self.panes.contains_key(id) {
            // Focus leaving the widened pane restores the natural layout, so a
            // covered pane is revealed before focus lands on it. A float covers
            // no layout, so focus on one keeps the widen.
            if self.widened.is_some() && self.widened != Some(id) && !self.is_floating(id) {
                self.unwiden();
            }
            self.focus = id;
            if let Some(at) = self.floats.iter().position(|&(float, _)| float == id) {
                let entry = self.floats.remove(at);
                self.floats.push(entry);
            }
            // A float holds no leaf, so it is not a place the split focus returns to.
            if self.leaf_node(id).is_some() {
                self.last_split_focus = id;
            }
        }
    }

    /// The split pane focus returns to when a float closes, the last split pane
    /// focused when it is still live, otherwise the first split pane. `None`
    /// only when no split pane exists.
    pub fn last_split_focus(&self) -> Option<PaneId> {
        if self.leaf_node(self.last_split_focus).is_some() {
            Some(self.last_split_focus)
        } else {
            self.split_panes().next().map(|(id, _)| id)
        }
    }

    /// The split pane expanded to full tree width, or `None` when the layout is
    /// unwidened.
    pub fn widened(&self) -> Option<PaneId> {
        self.widened
    }

    /// Expand `id` to full tree width, hiding the panes it covers, and report
    /// whether the widen took.
    ///
    /// Succeeds only when `id` is a live split pane whose row band contains
    /// every other split pane fully-inside or fully-outside. A partial vertical
    /// overlap would leave a covered region that is not a clean rectangle, so it
    /// is refused and the layout is left unwidened. A float, or any other pane
    /// outside the tree, is refused with the layout's widen left alone.
    pub fn widen(&mut self, id: PaneId) -> bool {
        if self.widened == Some(id) {
            return true;
        }
        if self.leaf_node(id).is_none() {
            return false;
        }
        self.widened = None;
        self.recalculate();
        if !self.widen_legal(id) {
            return false;
        }
        self.widened = Some(id);
        self.recalculate();
        true
    }

    /// Restore the natural layout, if a pane is currently widened.
    pub fn unwiden(&mut self) {
        if self.widened.is_some() {
            self.widened = None;
            self.recalculate();
        }
    }

    /// Whether every other split pane lies fully inside or fully outside `id`'s
    /// row band, evaluated against the current (natural) areas.
    fn widen_legal(&self, id: PaneId) -> bool {
        let anchor = self.panes[id].area;
        let (start, end) = (anchor.y, anchor.y + anchor.height);
        self.split_panes().all(|(pid, pane)| {
            if pid == id {
                return true;
            }
            let (top, bottom) = (pane.area.y, pane.area.y + pane.area.height);
            let inside = top >= start && bottom <= end;
            let outside = bottom <= start || top >= end;
            inside || outside
        })
    }

    pub fn pane(&self, id: PaneId) -> &Pane {
        &self.panes[id]
    }

    pub fn pane_mut(&mut self, id: PaneId) -> &mut Pane {
        &mut self.panes[id]
    }

    pub fn pane_count(&self) -> usize {
        self.panes.len()
    }

    /// Whether `id` still names a live pane, for callers holding a `PaneId`
    /// across an await that a split or close could invalidate.
    pub fn contains(&self, id: PaneId) -> bool {
        self.panes.contains_key(id)
    }

    /// Splits the focused pane along `axis`, creating a new pane.
    ///
    /// If the parent split has the same axis, the new pane is inserted adjacent.
    /// Otherwise a new nested split is created. Focus moves to the new pane.
    ///
    /// The new pane starts with copies of the focused pane's jumplist, change
    /// walk landing, and buffer history. A backward jump, a close, or a switch
    /// to the last buffer in it then goes to the same place as in the original
    /// pane.
    pub fn split(&mut self, axis: Axis) -> PaneId {
        let anchor_id = self.focus_anchor();
        let anchor = &self.panes[anchor_id];
        let from = anchor.index;
        let pane = Pane {
            view: anchor.view.clone(),
            prev_view: None,
            placement: Placement::Split,
            area: Rect::default(),
            index: self.next_index,
            jumplist: anchor.jumplist.clone(),
            change_landing: anchor.change_landing.clone(),
            diff_mode: false,
            blame: false,
            buffer_history: anchor.buffer_history.clone(),
            opener: Some(anchor_id),
            awaits: None,
        };
        let new_pane_id = self.panes.insert(pane);
        self.next_index += 1;

        self.insert_pane_leaf(new_pane_id, axis);
        self.set_focus(new_pane_id);
        self.recalculate();
        tracing::debug!(
            target: "stoat::pane",
            ?axis,
            from,
            to = self.panes[new_pane_id].index,
            "split pane"
        );
        new_pane_id
    }

    /// Inserts `pane_id` as a new leaf beside the focused split pane along
    /// `axis`, reusing the focused pane's parent split when its axis matches or
    /// nesting a fresh split otherwise. Anchors through [`Self::focus_anchor`] so
    /// it holds even when focus sits on a float. Neither moves focus nor
    /// recalculates, both of which the caller does.
    fn insert_pane_leaf(&mut self, pane_id: PaneId, axis: Axis) {
        let focused_node = self.node_for_pane(self.focus_anchor());

        let new_leaf = self.nodes.insert(Node {
            parent: NodeId::default(),
            content: NodeContent::Leaf(pane_id),
        });

        let parent_id = self.nodes[focused_node].parent;

        let insert_adjacent = if parent_id != focused_node {
            if let NodeContent::Split(split) = &self.nodes[parent_id].content {
                split.axis == axis
            } else {
                false
            }
        } else {
            false
        };

        if insert_adjacent {
            let pos = if let NodeContent::Split(split) = &self.nodes[parent_id].content {
                split
                    .children
                    .iter()
                    .position(|&c| c == focused_node)
                    .expect("focused node not found in parent")
                    + 1
            } else {
                unreachable!()
            };

            if let NodeContent::Split(split) = &mut self.nodes[parent_id].content {
                split.children.insert(pos, new_leaf);
                split.weights.clear();
            }
            self.nodes[new_leaf].parent = parent_id;
        } else {
            let split_node_id = self.nodes.insert(Node {
                parent: NodeId::default(),
                content: NodeContent::Split(Split {
                    axis,
                    children: vec![focused_node, new_leaf],
                    weights: Vec::new(),
                    area: Rect::default(),
                }),
            });

            self.nodes[focused_node].parent = split_node_id;
            self.nodes[new_leaf].parent = split_node_id;

            if parent_id == focused_node {
                // focused_node was the root
                self.nodes[split_node_id].parent = split_node_id;
                self.root = split_node_id;
            } else {
                self.nodes[split_node_id].parent = parent_id;
                if let NodeContent::Split(split) = &mut self.nodes[parent_id].content {
                    let pos = split
                        .children
                        .iter()
                        .position(|&c| c == focused_node)
                        .expect("focused node not found in parent");
                    split.children[pos] = split_node_id;
                }
            }
        }
    }

    /// Removes a pane. Returns `false` if it's the last split pane.
    ///
    /// Collapses single-child splits. A focused pane hands focus to the pane
    /// it was split from while that pane stands in the tree, and to the next
    /// pane in traversal order otherwise. A float always closes, and a focused
    /// one hands focus back to the split layout's last focus.
    pub fn close(&mut self, id: PaneId) -> bool {
        if let Some(at) = self.floats.iter().position(|&(float, _)| float == id) {
            self.floats.remove(at);
            if self.focus == id
                && let Some(split) = self.last_split_focus()
            {
                self.set_focus(split);
            }
            self.panes.remove(id);
            return true;
        }

        if self.split_pane_count() <= 1 {
            return false;
        }

        let Some(node_id) = self.leaf_node(id) else {
            return false;
        };

        if self.focus == id {
            let next = self.focus_after(id);
            self.set_focus(next);
        }

        self.detach_node(node_id);
        let closed = self.panes.remove(id);
        self.recalculate();
        tracing::debug!(
            target: "stoat::pane",
            pane = closed.map(|pane| pane.index),
            "closed pane"
        );
        true
    }

    /// Removes split pane `id` from the layout and returns its record, for
    /// another layout to adopt.
    ///
    /// Returns `None`, with the layout untouched, for the last split pane, for
    /// a float, and for an id the layout holds no leaf for. Focus moves as
    /// [`Self::close`] moves it, and a widen of the pane ends.
    ///
    /// The record comes back with a [`Placement::Split`] placement, no opener
    /// and an empty area, because an opener is an id of this layout and the
    /// area is a slot in it. Its view, covered view, jumplist, change landing,
    /// diff and blame latches and buffer history are untouched.
    pub fn take(&mut self, id: PaneId) -> Option<Pane> {
        if self.split_pane_count() <= 1 {
            return None;
        }
        let node_id = self.leaf_node(id)?;

        if self.focus == id {
            let next = self.focus_after(id);
            self.set_focus(next);
        }

        self.detach_node(node_id);
        let mut pane = self.panes.remove(id)?;
        self.recalculate();

        pane.opener = None;
        pane.area = Rect::default();
        Some(pane)
    }

    /// Returns the record of split pane `id` and leaves a pane showing `view`
    /// in its place.
    ///
    /// The stand-in keeps the id, the leaf, the number and the rect, and
    /// starts with no history, so the layout and its focus do not move. This
    /// is how a layout gives up its only split pane, which [`Self::take`]
    /// refuses.
    ///
    /// Returns `None` for a float and for an id the layout holds no leaf for.
    /// The record comes back as [`Self::take`] returns one. A widen of the
    /// pane ends, since the view it widened leaves with the record.
    pub fn vacate(&mut self, id: PaneId, view: View) -> Option<Pane> {
        self.leaf_node(id)?;
        let slot = self.panes.get_mut(id)?;
        let stand_in = Pane {
            view,
            prev_view: None,
            placement: Placement::Split,
            area: slot.area,
            index: slot.index,
            jumplist: JumpList::default(),
            change_landing: None,
            diff_mode: false,
            blame: false,
            buffer_history: Vec::new(),
            opener: None,
            awaits: None,
        };
        let mut vacated = std::mem::replace(slot, stand_in);

        if self.widened == Some(id) {
            self.unwiden();
        }

        vacated.opener = None;
        vacated.area = Rect::default();
        Some(vacated)
    }

    /// Lifts split pane `id` out of the tree onto a Float Plate of `size` at
    /// the top of the stack, focused. Returns `false` when it is the last split
    /// pane or has no tree node.
    ///
    /// The pane keeps its view, its navigation state, and its number, and the
    /// split layout closes over the place it held. The split layout's last
    /// focus moves as [`Self::close`] moves the focus, so focus that leaves the
    /// float returns there.
    pub fn float(&mut self, id: PaneId, size: FloatSize) -> bool {
        if self.split_pane_count() <= 1 {
            return false;
        }

        let Some(node_id) = self.leaf_node(id) else {
            return false;
        };

        if self.focus == id {
            let next = self.focus_after(id);
            self.set_focus(next);
        }

        self.detach_node(node_id);
        self.panes[id].placement = Placement::Float;
        self.floats.push((id, size));
        self.set_focus(id);
        self.recalculate();
        true
    }

    /// Opens a new pane on a Float Plate of `size` at the top of the stack,
    /// focused, and returns its id.
    ///
    /// The pane starts as a split starts, with the focused pane's view and
    /// copies of its jumplist, change walk landing, and buffer history. No
    /// split pane gives up room for it, so it opens over a single split pane
    /// as well.
    pub fn open_float(&mut self, size: FloatSize) -> PaneId {
        let anchor = &self.panes[self.focus];
        let pane = Pane {
            view: anchor.view.clone(),
            prev_view: None,
            placement: Placement::Float,
            area: Rect::default(),
            index: self.next_index,
            jumplist: anchor.jumplist.clone(),
            change_landing: anchor.change_landing.clone(),
            diff_mode: false,
            blame: false,
            buffer_history: anchor.buffer_history.clone(),
            opener: None,
            awaits: None,
        };
        let id = self.panes.insert(pane);
        self.next_index += 1;

        self.floats.push((id, size));
        self.set_focus(id);
        self.recalculate();
        id
    }

    /// Reattaches floating pane `id` into the split tree as a leaf
    /// beside the current split focus, resetting its placement to
    /// [`Placement::Split`] and focusing it.
    ///
    /// The reattached pane has no tree node, so the insertion anchors on the
    /// focused split pane, or on any split pane when focus is the reattached
    /// pane itself (see [`Self::focus_anchor`]). Inserts along
    /// [`Axis::Vertical`].
    pub fn attach(&mut self, id: PaneId) {
        self.floats.retain(|&(float, _)| float != id);
        self.panes[id].placement = Placement::Split;
        self.insert_pane_leaf(id, Axis::Vertical);
        self.set_focus(id);
        self.recalculate();
    }

    /// Docks `pane`, which came from another layout, beside the split focus
    /// and focuses it.
    ///
    /// The pane keeps its view and its navigation state, and takes the next
    /// number of this layout. A floating pane docks as a split pane, where
    /// [`Self::attach`] docks one.
    ///
    /// Its opener becomes the pane it docked beside, because the opener it
    /// arrived with belongs to the layout it left. A close of the adopted pane
    /// then returns the focus there, as a close of a split does.
    pub fn adopt(&mut self, mut pane: Pane) -> PaneId {
        let anchor = self.focus_anchor();
        pane.placement = Placement::Split;
        pane.area = Rect::default();
        pane.index = self.next_index;
        pane.opener = Some(anchor);

        let id = self.panes.insert(pane);
        self.next_index += 1;

        self.insert_pane_leaf(id, Axis::Vertical);
        self.set_focus(id);
        self.recalculate();
        id
    }

    /// Removes leaf `node_id` from the tree and collapses a resulting
    /// single-child split into its parent, leaving the backing pane in the
    /// slotmap for the caller to remove or repurpose.
    fn detach_node(&mut self, node_id: NodeId) {
        let parent_id = self.nodes[node_id].parent;
        self.nodes.remove(node_id);

        if let NodeContent::Split(split) = &mut self.nodes[parent_id].content {
            split.children.retain(|&c| c != node_id);
            split.weights.clear();

            if split.children.len() == 1 && parent_id != self.root {
                let remaining = split.children[0];
                let grandparent = self.nodes[parent_id].parent;

                if let NodeContent::Split(gp_split) = &mut self.nodes[grandparent].content {
                    let pos = gp_split
                        .children
                        .iter()
                        .position(|&c| c == parent_id)
                        .expect("parent not found in grandparent");
                    gp_split.children[pos] = remaining;
                }
                self.nodes[remaining].parent = grandparent;
                self.nodes.remove(parent_id);
            } else if split.children.len() == 1 && parent_id == self.root {
                let remaining = split.children[0];
                self.nodes[remaining].parent = remaining;
                self.root = remaining;
                self.nodes.remove(parent_id);
            }
        }
    }

    pub fn resize(&mut self, area: Rect) {
        self.area = area;
        self.recalculate();
    }

    /// The rect the tree lays its panes out in, as the last [`Self::resize`]
    /// set it.
    pub fn area(&self) -> Rect {
        self.area
    }

    /// Moves focus to the adjacent split pane in `direction`.
    /// Returns whether focus actually changed, and `false` on a float, which
    /// sits in no direction from the split panes.
    pub fn focus_direction(&mut self, direction: Direction) -> bool {
        if self.is_floating(self.focus) {
            return false;
        }
        let current_node = self.node_for_pane(self.focus_anchor());
        if let Some(target) = self.find_split_in_direction(current_node, direction)
            && let NodeContent::Leaf(pane_id) = self.nodes[target].content
            && pane_id != self.focus
        {
            self.set_focus(pane_id);
            return true;
        }
        false
    }

    /// Focus the pane after the focus in [`Self::shown_pane_ids`], wrapping
    /// past the last.
    pub fn focus_next(&mut self) {
        let ids = self.shown_pane_ids();
        let Some(&first) = ids.first() else {
            return;
        };
        let next = match ids.iter().position(|&id| id == self.focus) {
            Some(at) => ids.get(at + 1).copied().unwrap_or(first),
            None => first,
        };
        self.set_focus(next);
    }

    /// Focus the pane before the focus in [`Self::shown_pane_ids`], wrapping
    /// past the first.
    pub fn focus_prev(&mut self) {
        let ids = self.shown_pane_ids();
        let Some(&last) = ids.last() else {
            return;
        };
        let prev = match ids.iter().position(|&id| id == self.focus) {
            Some(0) | None => last,
            Some(at) => ids[at - 1],
        };
        self.set_focus(prev);
    }

    /// Swap the focused pane's content with the split leaf in `direction`,
    /// following it there. Returns whether a neighbour was found.
    ///
    /// Only the content moves. The view, the previous view, and the pane's
    /// navigation state (the jumplist, the change walk landing, the buffer
    /// history, and the diff latch) trade places while each slot keeps its
    /// geometry, its pane number, and the pane it was split from, so the moved
    /// pane lands in the neighbour's position rather than re-parenting the
    /// split tree. Focus follows the content so repeated moves push the same
    /// pane. A focused float has no neighbour to swap with.
    pub fn swap_view_direction(&mut self, direction: Direction) -> bool {
        if self.is_floating(self.focus) {
            return false;
        }
        let anchor = self.focus_anchor();
        let anchor_node = self.node_for_pane(anchor);
        if let Some(target) = self.find_split_in_direction(anchor_node, direction)
            && let NodeContent::Leaf(target_pane) = self.nodes[target].content
            && target_pane != anchor
        {
            self.swap_pane_contents(anchor, target_pane);
            self.set_focus(target_pane);
            return true;
        }
        false
    }

    /// Swap the focused pane's content with the next split leaf in traversal
    /// order, wrapping past the last, and follow it there. Returns false when
    /// there is no other split pane or the focus floats.
    pub fn swap_view_next(&mut self) -> bool {
        if self.is_floating(self.focus) {
            return false;
        }
        let anchor = self.focus_anchor();
        let target = self.next_split_pane(anchor);
        self.swap_view_with(anchor, target)
    }

    /// Swap the focused pane's content with the previous split leaf in
    /// traversal order, wrapping past the first, and follow it there. Returns
    /// false when there is no other split pane or the focus floats.
    pub fn swap_view_prev(&mut self) -> bool {
        if self.is_floating(self.focus) {
            return false;
        }
        let anchor = self.focus_anchor();
        let target = self.prev_split_pane(anchor);
        self.swap_view_with(anchor, target)
    }

    fn swap_view_with(&mut self, anchor: PaneId, target: PaneId) -> bool {
        if target == anchor {
            return false;
        }
        self.swap_pane_contents(anchor, target);
        self.set_focus(target);
        true
    }

    /// Trade the content of two panes, leaving each slot's geometry and pane
    /// number in place. A no-op if the ids are equal or not both live.
    fn swap_pane_contents(&mut self, a: PaneId, b: PaneId) {
        let Some([pa, pb]) = self.panes.get_disjoint_mut([a, b]) else {
            return;
        };
        std::mem::swap(&mut pa.view, &mut pb.view);
        std::mem::swap(&mut pa.prev_view, &mut pb.prev_view);
        std::mem::swap(&mut pa.jumplist, &mut pb.jumplist);
        std::mem::swap(&mut pa.change_landing, &mut pb.change_landing);
        std::mem::swap(&mut pa.buffer_history, &mut pb.buffer_history);
        std::mem::swap(&mut pa.diff_mode, &mut pb.diff_mode);
        std::mem::swap(&mut pa.blame, &mut pb.blame);
        std::mem::swap(&mut pa.awaits, &mut pb.awaits);
    }

    pub fn split_panes(&self) -> Traverse<'_> {
        Traverse {
            tree: self,
            stack: vec![self.root],
        }
    }

    /// Collect the ids of every leaf pane. Convenience for iteration that needs
    /// mutable access to panes (via [`Self::pane_mut`]) without holding a
    /// borrow of `self` across the loop.
    pub fn split_pane_ids(&self) -> Vec<PaneId> {
        self.split_panes().map(|(id, _)| id).collect()
    }

    /// Every pane with its id, split or floating.
    ///
    /// For a caller that must reach the state of each pane, such as the save
    /// path re-anchoring each jumplist, where [`Self::split_panes`] misses a
    /// float.
    pub(crate) fn all_panes(&self) -> impl Iterator<Item = (PaneId, &Pane)> {
        self.panes.iter()
    }

    /// [`Self::all_panes`] with each pane open to change, for a caller such as
    /// the restore that filters each jumplist.
    pub(crate) fn all_panes_mut(&mut self) -> impl Iterator<Item = (PaneId, &mut Pane)> {
        self.panes.iter_mut()
    }

    /// Whether `id` is a floating pane.
    pub fn is_floating(&self, id: PaneId) -> bool {
        self.floats.iter().any(|&(float, _)| float == id)
    }

    /// The floating panes with the box each asks for, from the bottom of the
    /// stack to the top, the order they paint in and the reverse of the order
    /// a press tests them in.
    pub fn float_stack(&self) -> Vec<(PaneId, FloatSize)> {
        self.floats.clone()
    }

    /// The floating panes in [`Pane::index`] order, the order that numbers
    /// them, so raising a float moves no number.
    pub fn float_ids(&self) -> Vec<PaneId> {
        let mut ids: Vec<PaneId> = self.floats.iter().map(|&(id, _)| id).collect();
        ids.sort_by_key(|&id| self.panes[id].index);
        ids
    }

    /// The box floating pane `id` takes over the tree's area, its plate's edge
    /// included, or `None` when `id` does not float.
    ///
    /// [`float_rects`] splits the box into its rows. The pane's `area` is the
    /// body.
    pub fn float_outer(&self, id: PaneId) -> Option<Rect> {
        self.floats
            .iter()
            .find(|&&(float, _)| float == id)
            .map(|&(_, size)| float_box(self.area, self.window_cells, size))
    }

    /// The panes on screen in this window, the split panes in traversal order
    /// and then the floats in [`Self::float_ids`] order.
    pub fn shown_panes(&self) -> impl Iterator<Item = (PaneId, &Pane)> {
        self.split_panes()
            .chain(self.float_ids().into_iter().map(|id| (id, &self.panes[id])))
    }

    /// The ids of [`Self::shown_panes`], in its order.
    pub fn shown_pane_ids(&self) -> Vec<PaneId> {
        self.shown_panes().map(|(id, _)| id).collect()
    }

    /// The panes numeric selection and pane-ID badges address, split panes in
    /// traversal order first, then floats in [`Self::float_ids`] order. This
    /// ordering is the badge digit sequence.
    pub fn selectable_pane_ids(&self) -> Vec<PaneId> {
        let mut ids = self.split_pane_ids();
        ids.extend(self.float_ids());
        ids
    }

    /// Every pane of the layout in [`Self::selectable_pane_ids`] order, with the
    /// position of the one that held the focus.
    ///
    /// For a caller that moves the panes into another layout, which docks
    /// each one with [`Self::adopt`].
    pub(crate) fn into_panes(mut self) -> (Vec<Pane>, usize) {
        let ids = self.selectable_pane_ids();
        let focused = ids.iter().position(|&id| id == self.focus).unwrap_or(0);
        let panes = ids
            .into_iter()
            .filter_map(|id| self.panes.remove(id))
            .collect();
        (panes, focused)
    }

    /// Enumerate the 1-cell gap segments that sit between adjacent children
    /// of every [`Split`] in the tree. [`PaneTree::recalculate`] already
    /// reserves these gaps; this walk emits the line segment that should be
    /// painted in each one. `touches_focus` is set when either of the
    /// subtrees flanking the gap contains the currently focused leaf.
    ///
    /// Under a widen, a divider between covered panes is hidden with them, and
    /// a divider that crosses the widened rows shows only outside them.
    pub fn dividers(&self) -> Vec<Divider> {
        self.divider_segments()
            .into_iter()
            .map(|(_, _, divider)| divider)
            .collect()
    }

    fn subtree_contains(&self, node: NodeId, target: PaneId) -> bool {
        match &self.nodes[node].content {
            NodeContent::Leaf(pid) => *pid == target,
            NodeContent::Split(split) => split
                .children
                .iter()
                .any(|&c| self.subtree_contains(c, target)),
        }
    }

    /// The area `node` holds before a widen overlays the layout.
    fn natural_area(&self, node: NodeId) -> Rect {
        match &self.nodes[node].content {
            NodeContent::Leaf(pid) => self
                .natural
                .get(pid)
                .copied()
                .unwrap_or(self.panes[*pid].area),
            NodeContent::Split(split) => split.area,
        }
    }

    /// The split node and gap index whose divider segment covers cell
    /// `(col, row)`, or `None` when the point is not on a divider.
    ///
    /// The gap index is the position between two adjacent children, so it pairs
    /// with [`Self::set_divider`]. Mirrors the segment geometry [`Self::dividers`]
    /// paints.
    pub fn divider_at(&self, col: u16, row: u16) -> Option<(NodeId, usize)> {
        self.divider_segments()
            .into_iter()
            .find(|(_, _, divider)| match divider.orientation {
                DividerOrientation::Vertical => {
                    col == divider.x && (divider.y..divider.y + divider.len).contains(&row)
                },
                DividerOrientation::Horizontal => {
                    row == divider.y && (divider.x..divider.x + divider.len).contains(&col)
                },
            })
            .map(|(node, gap, _)| (node, gap))
    }

    /// Every divider segment, with the split node and gap index it belongs to.
    ///
    /// The segments follow the natural layout, so the panes a widen zeroes do
    /// not move them. The widened pane's rows hide them. A vertical segment
    /// keeps its parts above and below those rows, and a horizontal segment
    /// inside them goes.
    fn divider_segments(&self) -> Vec<(NodeId, usize, Divider)> {
        // An unwidened tree has an empty band, which cuts nothing.
        let (start, end) = self.widened.map_or((0, 0), |id| {
            let a = self.panes[id].area;
            (a.y, a.y + a.height)
        });
        let mut out = Vec::new();
        let mut stack = vec![self.root];
        while let Some(nid) = stack.pop() {
            let NodeContent::Split(split) = &self.nodes[nid].content else {
                continue;
            };
            stack.extend(split.children.iter().copied());
            for (gap, pair) in split.children.windows(2).enumerate() {
                let left = self.natural_area(pair[0]);
                let touches_focus = self.subtree_contains(pair[0], self.focus)
                    || self.subtree_contains(pair[1], self.focus);
                match split.axis {
                    Axis::Vertical => {
                        let (top, bottom) = (split.area.y, split.area.y + split.area.height);
                        for (y, below) in [(top, bottom.min(start)), (top.max(end), bottom)] {
                            if y < below {
                                let divider = Divider {
                                    orientation: DividerOrientation::Vertical,
                                    x: left.x + left.width,
                                    y,
                                    len: below - y,
                                    touches_focus,
                                };
                                out.push((nid, gap, divider));
                            }
                        }
                    },
                    Axis::Horizontal => {
                        let y = left.y + left.height;
                        if !(start..end).contains(&y) {
                            let divider = Divider {
                                orientation: DividerOrientation::Horizontal,
                                x: split.area.x,
                                y,
                                len: split.area.width,
                                touches_focus,
                            };
                            out.push((nid, gap, divider));
                        }
                    },
                }
            }
        }
        out
    }

    /// Move the divider at `gap` in split `node` to screen position `(col, row)`,
    /// resizing the two children it separates.
    ///
    /// A vertical split reads `col`, a horizontal one `row`. The two flanking
    /// children each keep at least [`MIN_PANE_EXTENT`] cells and the rest of the
    /// split is untouched. A no-op when `node` is not a split, `gap` names no
    /// divider, or the pair is already too small to divide.
    pub fn set_divider(&mut self, node: NodeId, gap: usize, col: u16, row: u16) {
        let (axis, children) = match &self.nodes[node].content {
            NodeContent::Split(split) => (split.axis, split.children.clone()),
            NodeContent::Leaf(_) => return,
        };
        if gap + 1 >= children.len() {
            return;
        }

        let extents: Vec<u16> = children
            .iter()
            .map(|&c| {
                let r = self.natural_area(c);
                match axis {
                    Axis::Vertical => r.width,
                    Axis::Horizontal => r.height,
                }
            })
            .collect();
        let (origin, target) = match axis {
            Axis::Vertical => (self.natural_area(children[gap]).x, col),
            Axis::Horizontal => (self.natural_area(children[gap]).y, row),
        };

        let combined = extents[gap] + extents[gap + 1];
        if combined < 2 * MIN_PANE_EXTENT {
            return;
        }

        let new_lead = target
            .saturating_sub(origin)
            .clamp(MIN_PANE_EXTENT, combined - MIN_PANE_EXTENT);

        let mut weights: Vec<f32> = extents.iter().map(|&e| f32::from(e)).collect();
        weights[gap] = f32::from(new_lead);
        weights[gap + 1] = f32::from(combined - new_lead);

        if let NodeContent::Split(split) = &mut self.nodes[node].content {
            split.weights = weights;
        }
        self.recalculate();
    }

    /// Grow or shrink the focused pane by `delta` steps within the split that
    /// holds it, taking the space from its siblings or handing it back.
    ///
    /// One step is a tenth of that split's extent, along whichever axis the
    /// split runs. Growing steals from every sibling evenly and shrinking
    /// returns to them the same way, and no sibling is ever driven below
    /// [`MIN_PANE_EXTENT`], so a resize cannot collapse a neighbor.
    ///
    /// A no-op for a pane with no split above it, which covers both a lone pane
    /// and a float. The resulting weights persist across restart.
    ///
    /// Under a widen, the resize reads the natural layout, so it moves the
    /// split the same way it does without the widen.
    ///
    /// See also:
    /// - [`Self::set_divider`] for the pointer-driven resize of one boundary.
    pub fn resize_focused_pane(&mut self, delta: i32) {
        let Some(leaf) = self.leaf_node(self.focus) else {
            return;
        };
        // The root's parent is the null key, so a lone pane resolves to no node
        // rather than needing a root check of its own.
        let parent = self.nodes[leaf].parent;
        let Some(NodeContent::Split(split)) = self.nodes.get(parent).map(|node| &node.content)
        else {
            return;
        };
        let (axis, children) = (split.axis, split.children.clone());

        let Some(focused) = children.iter().position(|&child| child == leaf) else {
            return;
        };
        let Ok(siblings) = u16::try_from(children.len() - 1) else {
            return;
        };
        if siblings == 0 {
            return;
        }

        let mut extents: Vec<u16> = children
            .iter()
            .map(|&child| {
                let area = self.natural_area(child);
                match axis {
                    Axis::Vertical => area.width,
                    Axis::Horizontal => area.height,
                }
            })
            .collect();

        // Every sibling keeps its floor, which is what bounds how far the
        // focused pane may grow.
        let total: u16 = extents.iter().sum();
        let ceiling = total.saturating_sub(siblings.saturating_mul(MIN_PANE_EXTENT));
        if ceiling < MIN_PANE_EXTENT {
            return;
        }

        let step = i32::from((total / RESIZE_STEP_DIVISOR).max(1)) * delta;
        let target = (i32::from(extents[focused]) + step)
            .clamp(i32::from(MIN_PANE_EXTENT), i32::from(ceiling)) as u16;
        let moved = i32::from(target) - i32::from(extents[focused]);
        if moved == 0 {
            return;
        }

        extents[focused] = target;
        spread_across_siblings(&mut extents, focused, -moved);

        if let Some(NodeContent::Split(split)) =
            self.nodes.get_mut(parent).map(|node| &mut node.content)
        {
            split.weights = extents.iter().map(|&e| f32::from(e)).collect();
        }
        self.recalculate();
    }

    pub(crate) fn split_pane_count(&self) -> usize {
        self.panes
            .values()
            .filter(|p| p.placement == Placement::Split)
            .count()
    }

    fn node_for_pane(&self, pane_id: PaneId) -> NodeId {
        self.leaf_node(pane_id).expect("pane not found in tree")
    }

    /// The tree node holding leaf pane `id`, or `None` when the pane has no node
    /// (a float, or an unknown id).
    fn leaf_node(&self, id: PaneId) -> Option<NodeId> {
        self.nodes
            .iter()
            .find_map(|(nid, node)| match &node.content {
                NodeContent::Leaf(pid) if *pid == id => Some(nid),
                _ => None,
            })
    }

    /// The focused pane when it is a live split leaf, otherwise any split pane.
    ///
    /// A float holds the focus with no tree node, so operations anchored on the
    /// focus resolve through this to act on a real leaf. There is always at
    /// least one split pane, since [`Self::float`] and [`Self::take`] refuse
    /// the last one.
    pub(crate) fn focus_anchor(&self) -> PaneId {
        if self.leaf_node(self.focus).is_some() {
            self.focus
        } else {
            self.split_panes()
                .next()
                .map(|(id, _)| id)
                .unwrap_or(self.focus)
        }
    }

    /// The split pane that takes focus when the focused pane `closing` leaves
    /// the tree.
    ///
    /// That is the pane `closing` was split from while it stands in the tree,
    /// and the next pane in traversal order otherwise. A split lands right
    /// after the pane it came from, so the next pane alone would send a closed
    /// last split to the first pane, away from where the reader was working.
    fn focus_after(&self, closing: PaneId) -> PaneId {
        self.panes
            .get(closing)
            .and_then(|pane| pane.opener)
            .filter(|&opener| opener != closing && self.leaf_node(opener).is_some())
            .unwrap_or_else(|| self.next_split_pane(closing))
    }

    fn next_split_pane(&self, current: PaneId) -> PaneId {
        let mut iter = self.split_panes().skip_while(|(id, _)| *id != current);
        iter.next(); // skip current
        if let Some((id, _)) = iter.next() {
            id
        } else {
            self.split_panes()
                .next()
                .map(|(id, _)| id)
                .unwrap_or(current)
        }
    }

    fn prev_split_pane(&self, current: PaneId) -> PaneId {
        let panes: Vec<_> = self.split_panes().map(|(id, _)| id).collect();
        let pos = panes.iter().position(|&id| id == current).unwrap_or(0);
        if pos == 0 {
            *panes.last().unwrap_or(&current)
        } else {
            panes[pos - 1]
        }
    }

    fn recalculate(&mut self) {
        self.stack.clear();
        self.stack.push((self.root, self.area));
        self.natural.clear();

        while let Some((node_id, area)) = self.stack.pop() {
            let node = &mut self.nodes[node_id];

            match &mut node.content {
                NodeContent::Leaf(pane_id) => {
                    self.panes[*pane_id].area = area;
                    self.natural.insert(*pane_id, area);
                },
                NodeContent::Split(split) => {
                    split.area = area;
                    let len = split.children.len();
                    if len == 0 {
                        continue;
                    }

                    match split.axis {
                        Axis::Horizontal => {
                            let gap = self.row_gap;
                            let total_gap = gap.saturating_mul(len.saturating_sub(1) as u16);
                            let usable = area.height.saturating_sub(total_gap);
                            let extents = child_extents(&split.weights, len, usable);
                            let mut y = area.y;

                            for (&child_id, h) in split.children.iter().zip(extents) {
                                self.stack
                                    .push((child_id, Rect::new(area.x, y, area.width, h)));
                                y += h + gap;
                            }
                        },
                        Axis::Vertical => {
                            let gap = 1u16;
                            let total_gap = gap.saturating_mul(len.saturating_sub(1) as u16);
                            let usable = area.width.saturating_sub(total_gap);
                            let extents = child_extents(&split.weights, len, usable);
                            let mut x = area.x;

                            for (&child_id, w) in split.children.iter().zip(extents) {
                                self.stack
                                    .push((child_id, Rect::new(x, area.y, w, area.height)));
                                x += w + gap;
                            }
                        },
                    }
                },
            }
        }

        self.apply_widen();
        for &(id, size) in &self.floats {
            self.panes[id].area = float_rects(float_box(self.area, self.window_cells, size)).body;
        }
    }

    /// Overlay the widen onto the natural areas the stack walk just computed.
    ///
    /// The widened pane expands to full tree width and the panes it covers
    /// collapse to zero area. A widen that no longer names a live,
    /// legally-widenable pane is dropped, so an illegal layout never keeps a
    /// dormant flag.
    fn apply_widen(&mut self) {
        let Some(wid) = self.widened else {
            return;
        };
        if self.leaf_node(wid).is_none() || !self.widen_legal(wid) {
            self.widened = None;
            return;
        }

        let anchor = self.panes[wid].area;
        let (start, end) = (anchor.y, anchor.y + anchor.height);
        let covered: Vec<PaneId> = self
            .split_panes()
            .filter(|(pid, pane)| {
                *pid != wid && pane.area.y >= start && pane.area.y + pane.area.height <= end
            })
            .map(|(pid, _)| pid)
            .collect();

        for pid in covered {
            self.panes[pid].area = Rect::default();
        }
        self.panes[wid].area = Rect::new(self.area.x, anchor.y, self.area.width, anchor.height);
    }

    fn find_split_in_direction(&self, id: NodeId, direction: Direction) -> Option<NodeId> {
        let parent_id = self.nodes[id].parent;
        if parent_id == id {
            return None;
        }

        let parent_split = match &self.nodes[parent_id].content {
            NodeContent::Split(s) => s,
            _ => unreachable!(),
        };

        let dominated = matches!(
            (direction, parent_split.axis),
            (Direction::Up, Axis::Vertical)
                | (Direction::Down, Axis::Vertical)
                | (Direction::Left, Axis::Horizontal)
                | (Direction::Right, Axis::Horizontal)
        );

        if dominated {
            return self.find_split_in_direction(parent_id, direction);
        }

        match self.find_child(id, &parent_split.children, direction) {
            Some(target) => Some(target),
            None => self.find_split_in_direction(parent_id, direction),
        }
    }

    fn find_child(&self, id: NodeId, children: &[NodeId], direction: Direction) -> Option<NodeId> {
        let mut child_id = match direction {
            Direction::Up | Direction::Left => children
                .iter()
                .rev()
                .skip_while(|&&c| c != id)
                .copied()
                .nth(1)?,
            Direction::Down | Direction::Right => {
                children.iter().skip_while(|&&c| c != id).copied().nth(1)?
            },
        };

        let focus_area = self.panes[self.focus].area;

        // Descend into containers to find the closest leaf
        loop {
            match &self.nodes[child_id].content {
                NodeContent::Leaf(_) => return Some(child_id),
                NodeContent::Split(split) => {
                    child_id = match split.axis {
                        Axis::Vertical => *split.children.iter().min_by_key(|&&nid| {
                            let x = self.node_left(nid);
                            (focus_area.x as i32 - x as i32).unsigned_abs()
                        })?,
                        Axis::Horizontal => *split.children.iter().min_by_key(|&&nid| {
                            let y = self.node_top(nid);
                            (focus_area.y as i32 - y as i32).unsigned_abs()
                        })?,
                    };
                },
            }
        }
    }

    fn node_left(&self, id: NodeId) -> u16 {
        match &self.nodes[id].content {
            NodeContent::Leaf(pid) => self.panes[*pid].area.x,
            NodeContent::Split(s) => s.area.x,
        }
    }

    fn node_top(&self, id: NodeId) -> u16 {
        match &self.nodes[id].content {
            NodeContent::Leaf(pid) => self.panes[*pid].area.y,
            NodeContent::Split(s) => s.area.y,
        }
    }
}

/// The rows of the floating pane's box `outer`.
///
/// A box of three inner rows or more takes a header, a body, and a status row.
/// A shorter box keeps its header and gives the status row no height.
pub fn float_rects(outer: Rect) -> FloatRects {
    let inner = Rect::new(
        outer.x + 1,
        outer.y + 1,
        outer.width.saturating_sub(2),
        outer.height.saturating_sub(2),
    );
    let header = Rect::new(inner.x, inner.y, inner.width, inner.height.min(1));
    let status = match inner.height >= 3 {
        true => Rect::new(inner.x, inner.bottom() - 1, inner.width, 1),
        false => Rect::new(inner.x, inner.bottom(), inner.width, 0),
    };
    let body = Rect::new(
        inner.x,
        header.bottom(),
        inner.width,
        status.y.saturating_sub(header.bottom()),
    );

    FloatRects {
        outer,
        inner,
        header,
        body,
        status,
    }
}

/// `docks` as a save writes them and a restore reads them back, with no area
/// until the next layout.
pub(crate) fn persisted_docks(docks: &SlotMap<DockId, DockPanel>) -> SlotMap<DockId, DockPanel> {
    let mut docks = docks.clone();
    for dock in docks.values_mut() {
        // Destructured whole, so a field added to a dock fails to compile here
        // until it is kept or reset.
        let DockPanel {
            view: _,
            side: _,
            visibility: _,
            default_width: _,
            window: _,
            area,
        } = dock;
        *area = Rect::default();
    }
    docks
}

/// The [`PaneTree::row_gap`] a tree holds before the frame sets it.
fn one_row() -> u16 {
    1
}

/// The box a float of `size` takes, centered over `area`, in a window of
/// `window` columns and rows.
///
/// Each dimension asks for its [`FloatSize::cells`] and stops [`FLOAT_MARGIN`]
/// short of the area. An area with no room for the margin gives the box all of
/// itself, so a tiny window still shows the float.
///
/// A window of zeros, which a tree holds before a frame sets it, reads as the
/// area's width and height.
fn float_box(area: Rect, window: (u16, u16), size: FloatSize) -> Rect {
    let window = match window {
        (0, 0) => (area.width, area.height),
        window => window,
    };
    let (want_width, want_height) = size.cells(window);
    let fit = |have: u16, want: u16| match have.saturating_sub(FLOAT_MARGIN) {
        0 => have,
        room => want.min(room),
    };
    let (width, height) = (fit(area.width, want_width), fit(area.height, want_height));
    Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    )
}

/// Per-child extents (summing to `usable`) for a split of `len` children.
///
/// Uses `weights` as fractions when it has one finite, positive entry per
/// child. Otherwise divides evenly. The last child absorbs any rounding
/// remainder so the extents always sum to `usable` exactly.
fn child_extents(weights: &[f32], len: usize, usable: u16) -> Vec<u16> {
    if len == 0 {
        return Vec::new();
    }

    let weighted = weights.len() == len && weights.iter().all(|w| w.is_finite() && *w > 0.0);
    if !weighted {
        let per = usable / len as u16;
        let mut extents = vec![per; len];
        extents[len - 1] = usable.saturating_sub(per.saturating_mul(len as u16 - 1));
        return extents;
    }

    let sum: f32 = weights.iter().sum();
    let mut extents = Vec::with_capacity(len);
    let mut placed = 0u16;
    let mut cumulative = 0.0f32;
    for (i, &w) in weights.iter().enumerate() {
        if i == len - 1 {
            extents.push(usable.saturating_sub(placed));
        } else {
            cumulative += w;
            let boundary = ((cumulative / sum) * f32::from(usable)).round() as u16;
            let extent = boundary.saturating_sub(placed);
            extents.push(extent);
            placed += extent;
        }
    }
    extents
}

/// Move `amount` cells across every entry of `extents` but `skip`, positive to
/// hand cells out and negative to take them back.
///
/// Cells move one at a time round-robin, so the share lands as even as the
/// sibling count allows without a separate remainder pass. An entry already at
/// [`MIN_PANE_EXTENT`] is passed over, so taking never collapses a neighbor.
///
/// The caller bounds `amount` to what the entries can absorb. The no-progress
/// break is a backstop for a bound that was ever wrong, so this stops rather
/// than spins.
fn spread_across_siblings(extents: &mut [u16], skip: usize, amount: i32) {
    let hand_out = amount > 0;
    let mut remaining = amount.unsigned_abs();

    while remaining > 0 {
        let before = remaining;
        for (i, extent) in extents.iter_mut().enumerate() {
            if remaining == 0 {
                break;
            }
            if i == skip {
                continue;
            }
            if hand_out {
                *extent += 1;
            } else if *extent > MIN_PANE_EXTENT {
                *extent -= 1;
            } else {
                continue;
            }
            remaining -= 1;
        }
        if remaining == before {
            break;
        }
    }
}

pub struct Traverse<'a> {
    tree: &'a PaneTree,
    stack: Vec<NodeId>,
}

impl<'a> Iterator for Traverse<'a> {
    type Item = (PaneId, &'a Pane);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let node_id = self.stack.pop()?;
            match &self.tree.nodes[node_id].content {
                NodeContent::Leaf(pane_id) => {
                    return Some((*pane_id, &self.tree.panes[*pane_id]));
                },
                NodeContent::Split(split) => {
                    self.stack.extend(split.children.iter().rev());
                },
            }
        }
    }
}

impl DoubleEndedIterator for Traverse<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        loop {
            let node_id = self.stack.pop()?;
            match &self.tree.nodes[node_id].content {
                NodeContent::Leaf(pane_id) => {
                    return Some((*pane_id, &self.tree.panes[*pane_id]));
                },
                NodeContent::Split(split) => {
                    self.stack.extend(split.children.iter());
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        buffer_registry::BufferRegistry,
        jumplist::{JumpEntry, JumpView},
    };
    use serde::de::DeserializeOwned;
    use stoat_text::{Anchor, Selection, SelectionGoal};

    fn area() -> Rect {
        Rect::new(0, 0, 120, 40)
    }

    /// The copy agrees with a save and a restore on every field, the skipped
    /// ones included, for the tree and the docks alike.
    #[test]
    fn a_persisted_copy_matches_a_serde_round_trip() {
        let mut tree = PaneTree::new(area());
        let floated = tree.split(Axis::Vertical);
        assert!(
            tree.float(floated, FloatSize::Medium),
            "the split pane floats"
        );
        let pane = tree.split(Axis::Vertical);
        assert!(tree.widen(pane), "the split pane widens");

        let buffer = BufferId::new(7);
        let entry = || JumpEntry {
            buffer_id: buffer,
            selections: vec![Selection {
                id: 0,
                start: Anchor::min_for_buffer(buffer),
                end: Anchor::min_for_buffer(buffer),
                reversed: false,
                goal: SelectionGoal::None,
            }],
            view: JumpView::File,
            file_screen_row: None,
        };
        let shown = tree.pane_mut(pane);
        shown.prev_view = Some(View::Label("shell".into()));
        shown.change_landing = Some(ChangeLanding {
            entry: entry(),
            generation: 1,
        });
        shown.diff_mode = true;
        shown.awaits = Some("/big.txt".into());
        shown.jumplist.push(entry(), &BufferRegistry::new());
        shown.record_shown(buffer);

        let mut docks = SlotMap::with_key();
        docks.insert(DockPanel {
            view: View::Label("dock".into()),
            side: DockSide::Right,
            visibility: DockVisibility::Open { width: 30 },
            default_width: 30,
            window: MAIN_WINDOW_NAME.to_owned(),
            area: Rect::new(90, 0, 30, 40),
        });

        assert_eq!(
            [
                format!("{:?}", tree.persisted_copy()),
                format!("{:?}", persisted_docks(&docks)),
            ],
            [
                format!("{:?}", round_trip(&tree)),
                format!("{:?}", round_trip(&docks)),
            ],
        );
    }

    /// `value` written to RON and read back, as a save and a restore do.
    fn round_trip<T: Serialize + DeserializeOwned>(value: &T) -> T {
        ron::from_str(&ron::ser::to_string(value).expect("serializes")).expect("parses")
    }

    #[test]
    fn new_tree_has_one_pane() {
        let tree = PaneTree::new(area());
        assert_eq!(tree.pane_count(), 1);
        assert_eq!(tree.pane(tree.focus()).placement, Placement::Split);
        assert_eq!(tree.pane(tree.focus()).area, area());
    }

    /// A pane saved before the navigation fields existed still parses, with
    /// nothing to switch back to.
    #[test]
    fn a_pane_written_without_navigation_fields_reads_them_empty() {
        let pane: Pane = ron::from_str("(view:Label(\"x\"),placement:Split,index:0)")
            .expect("a pane without the navigation fields parses");
        assert_eq!(
            (pane.buffer_history.len(), pane.jumplist.entries().len()),
            (0, 0),
            "both navigation histories read empty",
        );
    }

    /// A dock saved without a window stands in the main window.
    #[test]
    fn a_dock_saved_without_a_window_belongs_to_main() {
        let dock: DockPanel = ron::from_str(
            "(view: Label(\"d\"), side: Right, visibility: Open(width: 30), default_width: 30)",
        )
        .expect("a dock without a window parses");
        assert_eq!(dock.window, "main");
    }

    /// A state file from a version that bound a pane to a window holds a
    /// `Window` placement, which reads as a float.
    #[test]
    fn a_window_placement_from_an_older_file_reads_as_a_float() {
        assert_eq!(
            ["Split", "Float", "Window(3)"].map(|text| ron::from_str::<Placement>(text).ok()),
            [
                Some(Placement::Split),
                Some(Placement::Float),
                Some(Placement::Float)
            ],
            "a window placement should read as a float",
        );
    }

    #[test]
    fn split_vertical() {
        let mut tree = PaneTree::new(area());
        let first = tree.focus();
        let second = tree.split(Axis::Vertical);

        assert_eq!(tree.pane_count(), 2);
        assert_eq!(tree.focus(), second);

        let first_area = tree.pane(first).area;
        let second_area = tree.pane(second).area;

        // Side by side, 1-cell gap
        assert_eq!(first_area.x, 0);
        assert_eq!(first_area.height, 40);
        assert_eq!(second_area.height, 40);
        assert_eq!(first_area.width + 1 + second_area.width, 120);
        assert_eq!(second_area.x, first_area.width + 1);
    }

    #[test]
    fn split_horizontal() {
        let mut tree = PaneTree::new(area());
        let first = tree.focus();
        let second = tree.split(Axis::Horizontal);

        assert_eq!(tree.pane_count(), 2);

        let first_area = tree.pane(first).area;
        let second_area = tree.pane(second).area;

        // Stacked, 1-cell gap
        assert_eq!(first_area.y, 0);
        assert_eq!(first_area.width, 120);
        assert_eq!(second_area.width, 120);
        assert_eq!(first_area.height + 1 + second_area.height, 40);
        assert_eq!(second_area.y, first_area.height + 1);
    }

    #[test]
    fn split_same_axis_inserts_adjacent() {
        let mut tree = PaneTree::new(area());
        let a = tree.focus();
        tree.split(Axis::Vertical);
        let c = tree.split(Axis::Vertical);

        assert_eq!(tree.pane_count(), 3);

        // All three should be side-by-side (no nesting)
        let panes: Vec<_> = tree.split_panes().collect();
        assert_eq!(panes.len(), 3);

        let a_area = tree.pane(a).area;
        let c_area = tree.pane(c).area;
        assert_eq!(a_area.y, 0);
        assert_eq!(c_area.y, 0);
        assert_eq!(a_area.height, 40);
        assert_eq!(c_area.height, 40);
    }

    #[test]
    fn split_different_axis_nests() {
        let mut tree = PaneTree::new(area());
        let a = tree.focus();
        tree.split(Axis::Vertical);
        // Focus is on the right pane, now split it horizontally
        let c = tree.split(Axis::Horizontal);

        assert_eq!(tree.pane_count(), 3);

        let a_area = tree.pane(a).area;
        let c_area = tree.pane(c).area;

        // a takes the left half
        assert_eq!(a_area.x, 0);
        assert_eq!(a_area.height, 40);

        // c is in the bottom-right quadrant
        assert!(c_area.x > 0);
        assert!(c_area.y > 0);
    }

    #[test]
    fn close_pane() {
        let mut tree = PaneTree::new(area());
        let a = tree.focus();
        let b = tree.split(Axis::Vertical);

        assert_eq!(tree.pane_count(), 2);
        assert!(tree.close(b));
        assert_eq!(tree.pane_count(), 1);
        assert_eq!(tree.focus(), a);
        assert_eq!(tree.pane(a).area, area());
    }

    /// A closed or taken split hands focus back to the pane it was split
    /// from, and to the next pane once that pane is gone. The split of the
    /// last pane lands last, so the next pane would wrap to the first.
    #[test]
    fn a_closed_split_returns_focus_to_its_opener() {
        let three = || {
            let mut tree = PaneTree::new(area());
            let first = tree.focus();
            let opener = tree.split(Axis::Vertical);
            let last = tree.split(Axis::Vertical);
            (tree, [first, opener, last])
        };

        let (mut closed, [_, closed_opener, closed_last]) = three();
        closed.close(closed_last);
        let (mut taken, [_, taken_opener, taken_last]) = three();
        taken.take(taken_last);
        let (mut orphaned, [first, gone, orphan]) = three();
        orphaned.close(gone);
        orphaned.close(orphan);

        assert_eq!(
            [closed.focus(), taken.focus(), orphaned.focus()],
            [closed_opener, taken_opener, first],
        );
    }

    #[test]
    fn close_last_pane_refuses() {
        let mut tree = PaneTree::new(area());
        let a = tree.focus();
        assert!(!tree.close(a));
        assert_eq!(tree.pane_count(), 1);
    }

    #[test]
    fn close_collapses_single_child_split() {
        let mut tree = PaneTree::new(area());
        // Create: [a | [b / c]]
        let _a = tree.focus();
        tree.split(Axis::Vertical); // b
        let c = tree.split(Axis::Horizontal); // c (nested in right)

        assert_eq!(tree.pane_count(), 3);
        assert!(tree.close(c));
        assert_eq!(tree.pane_count(), 2);

        // Remaining two panes should tile the full area
        let panes: Vec<_> = tree.split_panes().collect();
        assert_eq!(panes.len(), 2);
        let total_width: u16 = panes.iter().map(|(_, p)| p.area.width).sum::<u16>() + 1; // +1 gap
        assert_eq!(total_width, 120);
    }

    /// A taken pane comes back as it stood, less the opener and the area that
    /// belong to the layout it left, and the layout closes over its place.
    #[test]
    fn take_returns_the_record_and_closes_the_layout_over_it() {
        let mut tree = PaneTree::new(area());
        let a = tree.focus();
        let b = tree.split(Axis::Vertical);
        let shown = tree.pane_mut(b);
        shown.view = View::Label("moved".into());
        shown.prev_view = Some(View::Label("covered".into()));
        shown.diff_mode = true;
        shown.blame = true;
        shown.record_shown(BufferId::new(3));
        let expected = Pane {
            opener: None,
            area: Rect::default(),
            ..tree.pane(b).clone()
        };

        let taken = tree.take(b);

        assert_eq!(
            (
                format!("{taken:?}"),
                tree.split_pane_ids(),
                tree.pane_count(),
                tree.focus(),
                tree.pane(a).area,
            ),
            (format!("{:?}", Some(expected)), vec![a], 1, a, area()),
        );
    }

    /// The last split pane stays with its layout, and a float or an unknown
    /// id has no place in the layout to close over, so each is refused with
    /// the layout and its focus as they were.
    #[test]
    fn take_refuses_the_last_split_pane_a_float_and_an_unknown_id() {
        let mut tree = PaneTree::new(area());
        let a = tree.focus();
        let b = tree.split(Axis::Vertical);
        let float = tree.open_float(FloatSize::Medium);
        let float_and_unknown =
            [float, PaneId::default()].map(|id| tree.take(id).map(|pane| pane.index));
        tree.close(b);
        let last = tree.take(a).map(|pane| pane.index);

        assert_eq!(
            (
                float_and_unknown,
                last,
                tree.split_pane_ids(),
                tree.pane_count(),
                tree.focus(),
            ),
            ([None, None], None, vec![a], 2, float),
        );
    }

    /// Taking the focused pane hands the focus to the pane it was split from,
    /// as a close does, and ends the pane's widen.
    #[test]
    fn take_hands_focus_to_the_opener_and_ends_a_widen() {
        let mut tree = PaneTree::new(area());
        let first = tree.focus();
        let opener = tree.split(Axis::Vertical);
        let last = tree.split(Axis::Vertical);
        assert!(tree.widen(last), "the last pane widens");

        tree.take(last);

        assert_eq!(
            (tree.focus(), tree.widened(), tree.split_pane_ids()),
            (opener, None, vec![first, opener]),
        );
    }

    /// The only split pane of a layout gives up its record whole, and a
    /// stand-in showing the given view takes the slot with no history, so the
    /// layout and the focus stay. The pane is the split of a closed first
    /// pane, so it holds an opener and a number that is neither 0 nor the
    /// next one.
    #[test]
    fn vacate_swaps_the_record_and_keeps_the_slot() {
        let mut tree = PaneTree::new(area());
        let first = tree.focus();
        let a = tree.split(Axis::Vertical);
        tree.close(first);
        let shown = tree.pane_mut(a);
        shown.view = View::Label("moved".into());
        shown.prev_view = Some(View::Label("covered".into()));
        shown.diff_mode = true;
        shown.blame = true;
        shown.record_shown(BufferId::new(3));
        let record = Pane {
            opener: None,
            area: Rect::default(),
            ..tree.pane(a).clone()
        };
        let fresh = PaneTree::new(area());
        let stand_in = Pane {
            view: View::Label("stand-in".into()),
            index: 1,
            ..fresh.pane(fresh.focus()).clone()
        };

        let vacated = tree.vacate(a, View::Label("stand-in".into()));

        assert_eq!(
            (
                format!("{vacated:?}"),
                format!("{:?}", tree.pane(a)),
                tree.focus(),
                tree.split_pane_ids(),
            ),
            (
                format!("{:?}", Some(record)),
                format!("{stand_in:?}"),
                a,
                vec![a],
            ),
        );
    }

    /// A float holds no slot in the layout and an unknown id holds none, so
    /// neither is vacated.
    #[test]
    fn vacate_refuses_a_float_and_an_unknown_id() {
        let mut tree = PaneTree::new(area());
        let float = tree.open_float(FloatSize::Medium);
        let refused = [float, PaneId::default()].map(|id| {
            tree.vacate(id, View::Label("x".into()))
                .map(|pane| pane.index)
        });

        assert_eq!((refused, tree.float_ids()), ([None, None], vec![float]));
    }

    /// A vacated pane's widen ends with the view it widened, and the pane it
    /// covered comes back.
    #[test]
    fn vacate_ends_a_widen_of_the_pane() {
        let mut tree = PaneTree::new(area());
        let a = tree.focus();
        let b = tree.split(Axis::Vertical);
        let natural = [tree.pane(a).area, tree.pane(b).area];
        assert!(tree.widen(b), "the right pane widens");

        tree.vacate(b, View::Label("stand-in".into()));

        assert_eq!(
            (tree.widened(), [tree.pane(a).area, tree.pane(b).area]),
            (None, natural),
        );
    }

    /// The selection order takes the split panes, then the floats, whatever
    /// their numbers.
    #[test]
    fn selectable_pane_ids_orders_split_then_floats() {
        let mut tree = PaneTree::new(area());
        let a = tree.focus();
        let b = tree.split(Axis::Vertical);
        let float = tree.open_float(FloatSize::Medium);
        tree.set_focus(b);
        let c = tree.split(Axis::Vertical);

        assert_eq!(tree.selectable_pane_ids(), vec![a, b, c, float]);
    }

    /// A floated pane leaves the split tree for the top of the stack, keeps the
    /// focus, and takes the body of its box. The split layout closes over the
    /// place it held and keeps the pane that focus returns to.
    #[test]
    fn a_floated_pane_leaves_the_tree_and_keeps_the_focus() {
        let mut tree = PaneTree::new(area());
        let a = tree.focus();
        let b = tree.split(Axis::Vertical);
        assert!(
            tree.float(b, FloatSize::Medium),
            "the second split pane floats"
        );

        assert_eq!(
            (
                tree.split_pane_ids(),
                tree.float_ids(),
                tree.focus(),
                tree.last_split_focus(),
                tree.pane(b).placement.clone(),
                tree.float_outer(b),
                tree.pane(b).area,
                tree.pane(a).area,
            ),
            (
                vec![a],
                vec![b],
                b,
                Some(a),
                Placement::Float,
                Some(Rect::new(20, 2, 80, 36)),
                Rect::new(21, 4, 78, 32),
                area(),
            ),
        );
    }

    #[test]
    fn the_last_split_pane_does_not_float() {
        let mut tree = PaneTree::new(area());
        let a = tree.focus();
        assert_eq!(
            (
                tree.float(a, FloatSize::Medium),
                tree.split_pane_ids(),
                tree.float_ids(),
                tree.focus(),
                tree.pane(a).placement.clone(),
                tree.float_outer(a),
                tree.pane(a).area,
            ),
            (false, vec![a], vec![], a, Placement::Split, None, area()),
        );
    }

    /// A float opens over a lone split pane without splitting it, with the
    /// next pane number and the focus.
    #[test]
    fn open_float_adds_a_pane_over_one_split_pane() {
        let mut tree = PaneTree::new(area());
        let a = tree.focus();
        let float = tree.open_float(FloatSize::Largest);
        assert_eq!(
            (
                tree.split_pane_ids(),
                tree.float_outer(float),
                tree.pane(float).area,
                tree.pane(float).index,
                tree.focus(),
                tree.pane(a).area,
            ),
            (
                vec![a],
                Some(Rect::new(2, 1, 116, 38)),
                Rect::new(3, 3, 114, 34),
                1,
                float,
                area(),
            ),
        );
    }

    /// A Largest float asks for four fifths of the window each way, raised to
    /// its floor and cut to the area less the margin, and a window of zeros
    /// reads as the area.
    #[test]
    fn a_largest_float_takes_four_fifths_of_the_window_over_its_floor_and_inside_its_margin() {
        let largest = |area: Rect, window: (u16, u16)| float_box(area, window, FloatSize::Largest);
        assert_eq!(
            [
                largest(Rect::new(1, 2, 150, 46), (160, 50)),
                largest(Rect::new(1, 2, 203, 56), (213, 60)),
                largest(Rect::new(0, 0, 130, 49), (130, 50)),
                largest(Rect::new(0, 0, 100, 29), (100, 30)),
                largest(Rect::new(0, 0, 200, 60), (0, 0)),
            ],
            [
                Rect::new(12, 3, 128, 44),
                Rect::new(17, 6, 170, 48),
                Rect::new(7, 2, 116, 44),
                Rect::new(1, 1, 98, 27),
                Rect::new(20, 6, 160, 48),
            ],
        );
    }

    /// A Largest float sizes itself by the window the tree holds, which is
    /// wider than the tree's own area.
    #[test]
    fn a_largest_float_follows_the_tree_s_window() {
        let mut tree = PaneTree::new(Rect::new(1, 2, 150, 46));
        tree.window_cells = (160, 50);
        let float = tree.open_float(FloatSize::Largest);
        assert_eq!(
            (tree.float_outer(float), tree.pane(float).area),
            (Some(Rect::new(12, 3, 128, 44)), Rect::new(13, 5, 126, 40)),
        );
    }

    /// Closing a focused float removes it and hands the focus back to the
    /// split pane that held it last, which need not be the first.
    #[test]
    fn a_closed_float_returns_the_focus_to_the_split_layout() {
        let mut tree = PaneTree::new(area());
        tree.split(Axis::Vertical);
        let b = tree.split(Axis::Vertical);
        let float = tree.open_float(FloatSize::Medium);
        assert_eq!(
            (
                tree.close(float),
                tree.contains(float),
                tree.float_ids(),
                tree.focus(),
            ),
            (true, false, vec![], b),
        );
    }

    /// Attaching a float docks it in the split tree right of the split focus,
    /// where a vertical split of that pane puts its new pane.
    #[test]
    fn attach_docks_a_float_right_of_the_split_focus() {
        let mut tree = PaneTree::new(area());
        let a = tree.focus();
        let float = tree.open_float(FloatSize::Medium);
        tree.attach(float);
        let mut control = PaneTree::new(area());
        let left = control.focus();
        let right = control.split(Axis::Vertical);

        assert_eq!(
            (
                tree.float_ids(),
                tree.pane(float).placement.clone(),
                tree.focus(),
                tree.pane(a).area,
                tree.pane(float).area,
            ),
            (
                vec![],
                Placement::Split,
                float,
                control.pane(left).area,
                control.pane(right).area,
            ),
        );
    }

    /// A pane record as another layout hands it over, floating there with that
    /// layout's number and area, its review latch, its Blame Column and a
    /// buffer history.
    fn arriving(label: &str) -> Pane {
        Pane {
            view: View::Label(label.into()),
            prev_view: None,
            placement: Placement::Float,
            area: Rect::new(3, 3, 9, 9),
            index: 7,
            jumplist: JumpList::default(),
            change_landing: None,
            diff_mode: true,
            blame: true,
            buffer_history: vec![BufferId::new(3)],
            opener: None,
            awaits: None,
        }
    }

    /// An adopted pane docks right of the split focus, where a vertical split
    /// of that pane puts its new pane, and keeps its view state.
    #[test]
    fn adopt_docks_the_pane_right_of_the_split_focus_and_focuses_it() {
        let mut tree = PaneTree::new(area());
        let a = tree.focus();
        let id = tree.adopt(arriving("x"));
        let mut control = PaneTree::new(area());
        let left = control.focus();
        let right = control.split(Axis::Vertical);
        let adopted = tree.pane(id);

        assert_eq!(
            (
                tree.split_pane_ids(),
                tree.focus(),
                adopted.placement.clone(),
                adopted.index,
                adopted.opener,
                adopted.diff_mode,
                adopted.blame,
                adopted.buffer_history.clone(),
                tree.pane(a).area,
                adopted.area,
            ),
            (
                vec![a, id],
                id,
                Placement::Split,
                1,
                Some(a),
                true,
                true,
                vec![BufferId::new(3)],
                control.pane(left).area,
                control.pane(right).area,
            ),
        );
    }

    /// Under a float's focus, an adopted pane docks right of the first split
    /// pane, where an attached float docks, and that pane is its opener.
    #[test]
    fn adopt_under_a_float_focus_docks_beside_the_first_split_pane() {
        let mut tree = PaneTree::new(area());
        let a = tree.focus();
        let b = tree.split(Axis::Vertical);
        tree.open_float(FloatSize::Medium);
        let id = tree.adopt(arriving("x"));

        assert_eq!(
            (tree.split_pane_ids(), tree.focus(), tree.pane(id).opener),
            (vec![a, id, b], id, Some(a))
        );
    }

    /// A pane split after an adoption takes the number after the adopted
    /// pane's, so no two panes of the layout share one.
    #[test]
    fn a_split_after_an_adoption_takes_the_next_number() {
        let mut tree = PaneTree::new(area());
        let id = tree.adopt(arriving("x"));
        let later = tree.split(Axis::Vertical);

        assert_eq!([tree.pane(id).index, tree.pane(later).index], [1, 2]);
    }

    /// Closing an adopted pane hands the focus to the pane it docked beside,
    /// though the next pane in traversal order is another.
    #[test]
    fn a_closed_adopted_pane_returns_the_focus_to_the_pane_it_docked_beside() {
        let mut tree = PaneTree::new(area());
        let a = tree.focus();
        let b = tree.split(Axis::Vertical);
        tree.set_focus(a);
        let id = tree.adopt(arriving("x"));
        let closed = tree.close(id);

        assert_eq!(
            (closed, tree.split_pane_ids(), tree.focus()),
            (true, vec![a, b], a)
        );
    }

    /// Focusing the lower of two floats raises it to the top of the stack,
    /// and the numbers that order the floats for selection stay put.
    #[test]
    fn a_focused_float_rises_and_keeps_its_number() {
        let mut tree = PaneTree::new(area());
        let a = tree.focus();
        let lower = tree.open_float(FloatSize::Medium);
        let upper = tree.open_float(FloatSize::Largest);
        let before = (
            tree.float_stack(),
            tree.float_ids(),
            tree.selectable_pane_ids(),
        );
        tree.set_focus(lower);

        assert_eq!(
            [
                before,
                (
                    tree.float_stack(),
                    tree.float_ids(),
                    tree.selectable_pane_ids()
                ),
            ],
            [
                (
                    vec![(lower, FloatSize::Medium), (upper, FloatSize::Largest)],
                    vec![lower, upper],
                    vec![a, lower, upper],
                ),
                (
                    vec![(upper, FloatSize::Largest), (lower, FloatSize::Medium)],
                    vec![lower, upper],
                    vec![a, lower, upper],
                ),
            ],
        );
    }

    #[test]
    fn focus_next_walks_the_split_panes_then_the_floats() {
        let mut tree = PaneTree::new(area());
        let a = tree.focus();
        let b = tree.split(Axis::Vertical);
        let float = tree.open_float(FloatSize::Medium);
        tree.set_focus(a);
        let next: Vec<PaneId> = (0..3)
            .map(|_| {
                tree.focus_next();
                tree.focus()
            })
            .collect();
        tree.focus_prev();

        assert_eq!((next, tree.focus()), (vec![b, float, a], float));
    }

    /// A focused float sits in no direction from the split panes, so a
    /// directional focus move and every swap leave the focus and the views
    /// where they stand.
    #[test]
    fn directional_focus_and_a_swap_do_nothing_on_a_float() {
        let mut tree = PaneTree::new(area());
        let a = tree.focus();
        let b = tree.split(Axis::Vertical);
        let float = tree.open_float(FloatSize::Medium);
        for (id, label) in [(a, "a"), (b, "b"), (float, "float")] {
            tree.pane_mut(id).view = View::Label(label.into());
        }
        let moved = [
            tree.focus_direction(Direction::Right),
            tree.swap_view_direction(Direction::Right),
            tree.swap_view_next(),
            tree.swap_view_prev(),
        ];

        assert_eq!(
            (
                moved,
                tree.focus(),
                [a, b, float].map(|id| tree.pane(id).view.clone()),
            ),
            (
                [false; 4],
                float,
                ["a", "b", "float"].map(|label| View::Label(label.into())),
            ),
        );
    }

    /// A float covers no layout, so focus on one keeps the split layout's
    /// widen, and a widen asked of the float leaves it alone.
    #[test]
    fn a_focused_float_keeps_the_widen() {
        let mut tree = PaneTree::new(area());
        let a = tree.focus();
        assert!(tree.widen(a), "the split pane widens");
        let float = tree.open_float(FloatSize::Medium);
        let opened = tree.widened();

        assert_eq!(
            (opened, tree.widen(float), tree.widened()),
            (Some(a), false, Some(a)),
        );
    }

    /// A float's box follows the tree's area, shrinking inside its margin
    /// when the window is smaller than the box it asks for.
    #[test]
    fn a_float_follows_a_resize() {
        let mut tree = PaneTree::new(area());
        let float = tree.open_float(FloatSize::Medium);
        tree.resize(Rect::new(0, 0, 60, 20));
        assert_eq!(
            (tree.float_outer(float), tree.pane(float).area),
            (Some(Rect::new(1, 1, 58, 18)), Rect::new(2, 3, 56, 14)),
        );
    }

    #[test]
    fn a_three_row_box_has_a_header_and_no_body() {
        let outer = Rect::new(0, 0, 10, 3);
        assert_eq!(
            float_rects(outer),
            FloatRects {
                outer,
                inner: Rect::new(1, 1, 8, 1),
                header: Rect::new(1, 1, 8, 1),
                body: Rect::new(1, 2, 8, 0),
                status: Rect::new(1, 2, 8, 0),
            },
        );
    }

    #[test]
    fn resize() {
        let mut tree = PaneTree::new(area());
        tree.split(Axis::Vertical);

        let new_area = Rect::new(0, 0, 200, 50);
        tree.resize(new_area);

        let panes: Vec<_> = tree.split_panes().collect();
        let total_width: u16 = panes.iter().map(|(_, p)| p.area.width).sum::<u16>() + 1;
        assert_eq!(total_width, 200);
        for (_, pane) in &panes {
            assert_eq!(pane.area.height, 50);
        }
    }

    #[test]
    fn focus_direction_left_right() {
        let mut tree = PaneTree::new(area());
        let a = tree.focus();
        let b = tree.split(Axis::Vertical);

        assert_eq!(tree.focus(), b);
        assert!(tree.focus_direction(Direction::Left));
        assert_eq!(tree.focus(), a);
        assert!(tree.focus_direction(Direction::Right));
        assert_eq!(tree.focus(), b);

        // No pane further right
        assert!(!tree.focus_direction(Direction::Right));
        assert_eq!(tree.focus(), b);
    }

    #[test]
    fn focus_direction_up_down() {
        let mut tree = PaneTree::new(area());
        let a = tree.focus();
        let b = tree.split(Axis::Horizontal);

        assert_eq!(tree.focus(), b);
        assert!(tree.focus_direction(Direction::Up));
        assert_eq!(tree.focus(), a);
        assert!(tree.focus_direction(Direction::Down));
        assert_eq!(tree.focus(), b);
    }

    #[test]
    fn focus_direction_nested() {
        let mut tree = PaneTree::new(area());
        let a = tree.focus();
        tree.split(Axis::Vertical);
        let c = tree.split(Axis::Horizontal);

        // c is bottom-right, navigate left to a
        assert_eq!(tree.focus(), c);
        assert!(tree.focus_direction(Direction::Left));
        assert_eq!(tree.focus(), a);
    }

    #[test]
    fn focus_next_prev_wraps() {
        let mut tree = PaneTree::new(area());
        let a = tree.focus();
        let b = tree.split(Axis::Vertical);
        let c = tree.split(Axis::Vertical);

        tree.set_focus(a);
        tree.focus_next();
        assert_eq!(tree.focus(), b);
        tree.focus_next();
        assert_eq!(tree.focus(), c);
        tree.focus_next();
        assert_eq!(tree.focus(), a); // wraps

        tree.focus_prev();
        assert_eq!(tree.focus(), c); // wraps back
    }

    #[test]
    fn swap_view_direction_exchanges_contents_and_follows_focus() {
        let mut tree = PaneTree::new(area());
        let a = tree.focus();
        let b = tree.split(Axis::Vertical);
        tree.pane_mut(a).view = View::Label("a".into());
        tree.pane_mut(b).view = View::Label("b".into());
        // A latched diff belongs to the content, so pushing it into another
        // slot has to take the latch along.
        tree.pane_mut(b).diff_mode = true;
        let (a_area, a_index) = (tree.pane(a).area, tree.pane(a).index);
        let (b_area, b_index) = (tree.pane(b).area, tree.pane(b).index);

        // Focus is on the right pane. Push its content left into a's slot.
        assert!(tree.swap_view_direction(Direction::Left));

        assert!(matches!(&tree.pane(a).view, View::Label(s) if s == "b"));
        assert!(matches!(&tree.pane(b).view, View::Label(s) if s == "a"));
        assert_eq!(tree.focus(), a, "focus follows the moved content");

        assert_eq!(tree.pane(a).area, a_area, "geometry stays with the slot");
        assert_eq!(
            tree.pane(a).index,
            a_index,
            "pane number stays with the slot"
        );
        assert_eq!(tree.pane(b).area, b_area);
        assert_eq!(tree.pane(b).index, b_index);

        assert_eq!(
            (tree.pane(a).diff_mode, tree.pane(b).diff_mode),
            (true, false),
            "the diff latch travels with the content it belongs to"
        );
    }

    #[test]
    fn swap_view_next_wraps_from_the_last_pane() {
        let mut tree = PaneTree::new(area());
        let a = tree.focus();
        let b = tree.split(Axis::Vertical);
        let c = tree.split(Axis::Vertical);
        tree.pane_mut(a).view = View::Label("a".into());
        tree.pane_mut(b).view = View::Label("b".into());
        tree.pane_mut(c).view = View::Label("c".into());

        // Focus is on the last pane, so next wraps to the first.
        assert!(tree.swap_view_next());
        assert_eq!(tree.focus(), a, "wraps to the first pane");
        assert!(matches!(&tree.pane(a).view, View::Label(s) if s == "c"));
        assert!(matches!(&tree.pane(c).view, View::Label(s) if s == "a"));
        assert!(
            matches!(&tree.pane(b).view, View::Label(s) if s == "b"),
            "untouched"
        );
    }

    #[test]
    fn swapping_a_single_pane_reports_no_move() {
        let mut tree = PaneTree::new(area());
        assert!(!tree.swap_view_direction(Direction::Left));
        assert!(!tree.swap_view_next());
        assert!(!tree.swap_view_prev());
    }

    #[test]
    fn rects_cover_full_area() {
        let mut tree = PaneTree::new(area());
        tree.split(Axis::Vertical);
        tree.set_focus(tree.split_panes().next().map(|(id, _)| id).unwrap());
        tree.split(Axis::Horizontal);

        let mut covered = vec![vec![false; 120]; 40];
        for (_, pane) in tree.split_panes() {
            let a = pane.area;
            for y in a.y..a.y + a.height {
                for x in a.x..a.x + a.width {
                    assert!(!covered[y as usize][x as usize], "overlap at ({x}, {y})");
                    covered[y as usize][x as usize] = true;
                }
            }
        }

        // Gaps (1-cell separators) are expected to not be covered.
        // Verify total covered + gaps = full area.
        let total_covered: usize = covered.iter().flatten().filter(|&&c| c).count();
        let total_pane_area: u16 = tree
            .split_panes()
            .map(|(_, p)| p.area.width * p.area.height)
            .sum();
        assert_eq!(total_covered, total_pane_area as usize);
    }

    #[test]
    fn pane_has_view_and_placement() {
        let tree = PaneTree::new(area());
        let pane = tree.pane(tree.focus());
        assert_eq!(pane.placement, Placement::Split);
        assert!(matches!(&pane.view, View::Label(s) if s == "Pane 0"));
    }

    #[test]
    fn set_divider_moves_the_boundary() {
        let mut tree = PaneTree::new(Rect::new(0, 0, 101, 40));
        let left = tree.focus();
        let right = tree.split(Axis::Vertical);
        assert_eq!(tree.pane(left).area.width, 50);
        assert_eq!(tree.pane(right).area.width, 50);

        tree.set_divider(tree.root, 0, 30, 0);
        assert_eq!(
            tree.pane(left).area.width,
            30,
            "left shrinks to the new column"
        );
        assert_eq!(tree.pane(right).area.width, 70, "right absorbs the rest");
        assert_eq!(
            tree.pane(right).area.x,
            31,
            "right starts after the divider gap"
        );
    }

    #[test]
    fn weighted_layout_scales_on_resize() {
        let mut tree = PaneTree::new(Rect::new(0, 0, 101, 40));
        let left = tree.focus();
        let right = tree.split(Axis::Vertical);
        tree.set_divider(tree.root, 0, 30, 0);

        tree.resize(Rect::new(0, 0, 201, 40));
        assert_eq!(tree.pane(left).area.width, 60, "left keeps its ~30% share");
        assert_eq!(
            tree.pane(right).area.width,
            140,
            "right keeps its ~70% share"
        );
    }

    #[test]
    fn set_divider_clamps_to_min_pane_extent() {
        let mut tree = PaneTree::new(Rect::new(0, 0, 101, 40));
        let left = tree.focus();
        let right = tree.split(Axis::Vertical);
        tree.set_divider(tree.root, 0, 0, 0);

        assert_eq!(tree.pane(left).area.width, 2, "left clamps to the minimum");
        assert_eq!(
            tree.pane(right).area.width,
            98,
            "right keeps the remaining space"
        );
    }

    #[test]
    fn resize_focused_pane_round_trips_a_grow_and_a_shrink() {
        let mut tree = PaneTree::new(Rect::new(0, 0, 101, 40));
        let left = tree.focus();
        let right = tree.split(Axis::Vertical);
        tree.set_focus(left);

        // 100 usable columns, so one step is 10.
        tree.resize_focused_pane(1);
        assert_eq!(tree.pane(left).area.width, 60, "a step grows by a tenth");
        assert_eq!(tree.pane(right).area.width, 40, "the sibling gives it up");

        tree.resize_focused_pane(-1);
        assert_eq!(tree.pane(left).area.width, 50, "the step comes back");
        assert_eq!(tree.pane(right).area.width, 50);
    }

    #[test]
    fn resize_focused_pane_takes_from_every_sibling_evenly() {
        let mut tree = PaneTree::new(Rect::new(0, 0, 40, 62));
        let top = tree.focus();
        let mid = tree.split(Axis::Horizontal);
        let bottom = tree.split(Axis::Horizontal);
        tree.set_focus(top);
        assert_eq!(
            [
                tree.pane(top).area.height,
                tree.pane(mid).area.height,
                tree.pane(bottom).area.height
            ],
            [20, 20, 20],
            "three even rows before the resize"
        );

        // 60 usable rows, so one step is 6, split evenly across two siblings.
        tree.resize_focused_pane(1);
        assert_eq!(
            [
                tree.pane(top).area.height,
                tree.pane(mid).area.height,
                tree.pane(bottom).area.height
            ],
            [26, 17, 17],
            "both siblings give up the same three rows"
        );
    }

    #[test]
    fn resize_focused_pane_refuses_to_collapse_a_sibling() {
        let mut tree = PaneTree::new(Rect::new(0, 0, 101, 40));
        let left = tree.focus();
        let right = tree.split(Axis::Vertical);
        tree.set_focus(left);

        for _ in 0..20 {
            tree.resize_focused_pane(1);
        }

        assert_eq!(
            tree.pane(right).area.width,
            MIN_PANE_EXTENT,
            "the sibling stops at the floor however far the pane grows"
        );
        assert_eq!(
            tree.pane(left).area.width,
            98,
            "and the focused pane takes everything but that floor"
        );
    }

    #[test]
    fn resize_focused_pane_is_a_no_op_without_a_split() {
        let mut tree = PaneTree::new(Rect::new(0, 0, 101, 40));
        let only = tree.focus();

        tree.resize_focused_pane(1);

        assert_eq!(
            tree.pane(only).area,
            Rect::new(0, 0, 101, 40),
            "a lone pane has no siblings to resize against"
        );
    }

    /// A nested split must resize against its own siblings, leaving the outer
    /// split's boundary where the user put it.
    #[test]
    fn resize_focused_pane_moves_only_its_immediate_parent_level() {
        let (mut tree, left, [r1, r2, r3]) = one_left_three_right();
        let outer_width = tree.pane(left).area.width;
        let rows = |tree: &PaneTree| {
            [
                tree.pane(r1).area.height,
                tree.pane(r2).area.height,
                tree.pane(r3).area.height,
            ]
        };
        tree.set_focus(r1);
        // The column's 38 usable rows divide 12/12/14, since the last child
        // absorbs the rounding remainder.
        assert_eq!(rows(&tree), [12, 12, 14]);

        tree.resize_focused_pane(1);

        assert_eq!(
            tree.pane(left).area.width,
            outer_width,
            "the outer vertical split is untouched"
        );
        assert_eq!(
            rows(&tree),
            [15, 10, 13],
            "the focused row takes three rows, split as evenly across two \
             siblings as an odd count allows"
        );
    }

    #[test]
    fn membership_change_resets_weights_to_even() {
        let mut tree = PaneTree::new(Rect::new(0, 0, 101, 40));
        let left = tree.focus();
        let right = tree.split(Axis::Vertical);
        tree.set_divider(tree.root, 0, 30, 0);
        assert_eq!(tree.pane(left).area.width, 30);

        tree.set_focus(right);
        tree.split(Axis::Vertical);
        assert_eq!(
            tree.pane(left).area.width,
            33,
            "weights reset to even when a child is added"
        );
    }

    /// One full-height left pane beside a right column split into three stacked
    /// panes. Returns the tree, the left pane, and the three right panes.
    fn one_left_three_right() -> (PaneTree, PaneId, [PaneId; 3]) {
        let mut tree = PaneTree::new(area());
        let left = tree.focus();
        let r1 = tree.split(Axis::Vertical);
        let r2 = tree.split(Axis::Horizontal);
        let r3 = tree.split(Axis::Horizontal);
        (tree, left, [r1, r2, r3])
    }

    /// A 2x2 grid of two columns, each split into a top and bottom pane.
    /// Returns the tree and the panes as (top-left, bottom-left, top-right,
    /// bottom-right).
    fn grid_2x2() -> (PaneTree, PaneId, PaneId, PaneId, PaneId) {
        let mut tree = PaneTree::new(area());
        let tl = tree.focus();
        let tr = tree.split(Axis::Vertical);
        tree.set_focus(tl);
        let bl = tree.split(Axis::Horizontal);
        tree.set_focus(tr);
        let br = tree.split(Axis::Horizontal);
        (tree, tl, bl, tr, br)
    }

    #[test]
    fn widen_refuses_partial_overlap() {
        let mut tree = PaneTree::new(area());
        let tl = tree.focus();
        let tr = tree.split(Axis::Vertical);
        tree.set_focus(tl);
        tree.split(Axis::Horizontal);
        tree.set_focus(tr);
        tree.split(Axis::Horizontal);
        tree.split(Axis::Horizontal);

        let before: Vec<Rect> = tree.split_panes().map(|(_, p)| p.area).collect();
        assert!(
            !tree.widen(tl),
            "a band that straddles a right pane is illegal"
        );
        assert_eq!(tree.widened(), None);
        let after: Vec<Rect> = tree.split_panes().map(|(_, p)| p.area).collect();
        assert_eq!(after, before, "a refused widen leaves every area unchanged");
    }

    #[test]
    fn widen_full_height_zeroes_covered_panes() {
        let (mut tree, left, right) = one_left_three_right();
        assert!(tree.widen(left));
        assert_eq!(tree.widened(), Some(left));
        assert_eq!(tree.pane(left).area, Rect::new(0, 0, 120, 40));
        for id in right {
            assert_eq!(
                tree.pane(id).area,
                Rect::default(),
                "covered pane collapses"
            );
        }
    }

    #[test]
    fn widen_band_covers_one_row_keeps_the_other() {
        let (mut tree, tl, bl, tr, br) = grid_2x2();
        let bl_area = tree.pane(bl).area;
        let br_area = tree.pane(br).area;
        let tl_height = tree.pane(tl).area.height;

        assert!(tree.widen(tl));
        assert_eq!(tree.pane(tl).area, Rect::new(0, 0, 120, tl_height));
        assert_eq!(
            tree.pane(tr).area,
            Rect::default(),
            "the top-right is covered"
        );
        assert_eq!(tree.pane(bl).area, bl_area, "the bottom row stays put");
        assert_eq!(tree.pane(br).area, br_area, "the bottom row stays put");
    }

    #[test]
    fn set_focus_away_unwidens() {
        let (mut tree, tl, bl, tr, _br) = grid_2x2();
        let tl_area = tree.pane(tl).area;
        let tr_area = tree.pane(tr).area;
        assert!(tree.widen(tl));
        assert_eq!(tree.widened(), Some(tl));

        tree.set_focus(bl);
        assert_eq!(tree.widened(), None, "focusing another pane unwidens");
        assert_eq!(tree.pane(tl).area, tl_area, "the widened pane is restored");
        assert_eq!(tree.pane(tr).area, tr_area, "the covered pane is restored");
    }

    #[test]
    fn split_while_widened_unwidens_and_shows_both_panes() {
        let mut tree = PaneTree::new(area());
        let first = tree.focus();
        assert!(tree.widen(first));

        let new_pane = tree.split(Axis::Vertical);

        assert_eq!(
            (tree.widened(), tree.focus()),
            (None, new_pane),
            "the split unwidens and focus lands on the new pane"
        );
        assert!(
            tree.pane(first).area.width > 0 && tree.pane(new_pane).area.width > 0,
            "neither pane is left with a zero-width area: {:?} and {:?}",
            tree.pane(first).area,
            tree.pane(new_pane).area
        );
    }

    #[test]
    fn focus_next_off_the_widened_pane_unwidens() {
        let (mut tree, tl, bl, tr, br) = grid_2x2();
        let natural: Vec<Rect> = [tl, bl, tr, br].map(|id| tree.pane(id).area).into();
        tree.set_focus(tl);
        assert!(tree.widen(tl));

        tree.focus_next();

        assert_eq!(tree.widened(), None, "walking focus onward unwidens");
        assert_eq!(
            [tl, bl, tr, br].map(|id| tree.pane(id).area).to_vec(),
            natural,
            "every pane's natural area is restored"
        );
    }

    #[test]
    fn resize_keeps_legal_widen() {
        let (mut tree, tl, ..) = grid_2x2();
        assert!(tree.widen(tl));
        tree.resize(Rect::new(0, 0, 120, 80));

        assert_eq!(
            tree.widened(),
            Some(tl),
            "a still-legal widen survives resize"
        );
        assert_eq!(tree.pane(tl).area.x, 0);
        assert_eq!(
            tree.pane(tl).area.width,
            120,
            "the widened pane re-expands to full width"
        );
    }

    #[test]
    fn resize_drops_illegalized_widen() {
        let mut tree = PaneTree::new(Rect::new(0, 0, 120, 12));
        let a = tree.focus();
        let b = tree.split(Axis::Vertical);
        tree.set_focus(a);
        tree.split(Axis::Horizontal);
        tree.set_focus(b);
        tree.split(Axis::Horizontal);

        let left_col = match &tree.nodes[tree.root].content {
            NodeContent::Split(split) => split.children[0],
            NodeContent::Leaf(_) => unreachable!("root is a split"),
        };
        tree.set_divider(left_col, 0, 0, 6);

        assert!(tree.widen(a), "the widen is legal at the short height");
        tree.resize(Rect::new(0, 0, 120, 40));
        assert_eq!(
            tree.widened(),
            None,
            "a resize that straddles a pane drops the widen"
        );
    }

    #[test]
    fn closing_the_widened_pane_clears_the_flag() {
        let (mut tree, tl, ..) = grid_2x2();
        assert!(tree.widen(tl));
        assert!(tree.close(tl));
        assert_eq!(
            tree.widened(),
            None,
            "closing the widened pane drops the flag"
        );
    }

    #[test]
    fn dividers_inside_the_band_are_hidden() {
        let mut tree = PaneTree::new(area());
        let tl = tree.focus();
        tree.split(Axis::Horizontal);
        tree.set_focus(tl);
        tree.split(Axis::Vertical);

        let band_edge = tree.pane(tl).area.height;
        assert_eq!(tree.dividers().len(), 2, "natural layout has both dividers");

        assert!(tree.widen(tl));
        let dividers = tree.dividers();
        assert_eq!(dividers.len(), 1, "the in-band vertical divider is hidden");
        assert_eq!(dividers[0].orientation, DividerOrientation::Horizontal);
        assert_eq!(dividers[0].y, band_edge, "the band-edge divider survives");
    }

    #[test]
    fn a_widen_over_a_whole_split_leaves_no_divider() {
        let mut tree = PaneTree::new(area());
        let right = tree.split(Axis::Vertical);
        assert!(tree.widen(right));

        assert_eq!(
            (tree.dividers(), tree.divider_at(0, 5)),
            (Vec::new(), None),
            "the covered pane's divider neither paints nor takes a press at column 0"
        );
    }

    #[test]
    fn a_widen_cuts_the_dividers_it_covers() {
        let (mut tree, tl, _bl, tr, _br) = grid_2x2();
        let natural = tree.dividers();
        let (tl_area, tr_area) = (tree.pane(tl).area, tree.pane(tr).area);
        let vertical_x = natural
            .iter()
            .find(|divider| divider.orientation == DividerOrientation::Vertical)
            .expect("the grid has a vertical divider")
            .x;
        assert!(tree.widen(tl));

        let expected: Vec<Divider> = natural
            .iter()
            .map(|&divider| match divider.orientation {
                DividerOrientation::Vertical => Divider {
                    y: tl_area.y + tl_area.height,
                    len: divider.len - tl_area.height,
                    ..divider
                },
                DividerOrientation::Horizontal => divider,
            })
            .collect();
        assert_eq!(
            (
                tree.dividers(),
                tree.divider_at(vertical_x, 0),
                tree.divider_at(tr_area.x + 1, 0)
            ),
            (expected, None, None),
            "the vertical divider starts below the widened rows, and none takes a press there"
        );
    }

    #[test]
    fn a_widen_hides_the_dividers_between_covered_panes() {
        let (mut tree, left, _) = one_left_three_right();
        assert!(tree.widen(left));
        assert_eq!(
            tree.dividers(),
            Vec::new(),
            "the covered right column takes its dividers with it"
        );
    }

    #[test]
    fn a_divider_drag_under_a_widen_moves_the_natural_split() {
        let (mut tree, tl, _bl, tr, _br) = grid_2x2();
        let tr_area = tree.pane(tr).area;
        assert!(tree.widen(tl));

        let (node, gap) = tree
            .divider_at(tr_area.x + 1, tr_area.y + tr_area.height)
            .expect("the right column's divider shows below the widened rows");
        tree.set_divider(node, gap, tr_area.x + 1, 10);
        tree.unwiden();

        assert_eq!(
            tree.pane(tr).area.height,
            10,
            "the top-right pane ends where the drag let go"
        );
    }

    #[test]
    fn a_resize_under_a_widen_moves_the_natural_split() {
        let resized = |widen: bool| {
            let mut tree = PaneTree::new(area());
            let left = tree.focus();
            let right = tree.split(Axis::Vertical);
            if widen {
                assert!(tree.widen(right));
            }
            tree.resize_focused_pane(1);
            tree.unwiden();
            (tree.pane(left).area, tree.pane(right).area)
        };

        assert_eq!(
            resized(true),
            resized(false),
            "the widen leaves the resize of the layout under it unchanged"
        );
    }

    #[test]
    fn a_column_counts_its_indices_from_the_base() {
        let mut tree = PaneTree::column(View::Label("a".into()), 100);
        let b = tree.split(Axis::Horizontal);

        assert_eq!(
            (
                tree.pane(tree.split_pane_ids()[0]).index,
                tree.pane(b).index,
                tree.split_pane_ids().len(),
            ),
            (100, 101, 2),
            "the column should count its indices from the base",
        );
    }
}
