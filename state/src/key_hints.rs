//! The key hints box's rows and layout, which `Stoat` keeps between frames.
//!
//! A frame groups the live bindings into [`HintRow`]s and lays them out in
//! columns. [`HintsCache`] holds both while the keymap state and the box's area
//! stand still, so an unchanged frame paints from them. They hold no paint of
//! their own, so they sit with the state that holds them.

use crate::toggle::Toggle;

/// Rows the footer adds, being a separator and the text under it.
const FOOTER_ROWS: usize = 2;

/// The keys the footer names at its right, the one that hides the box and the
/// one that opens the full help.
///
/// Either is `None` when no key reaches its action, and the footer then
/// leaves that part out.
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct FooterKeys {
    pub hide: Option<String>,
    pub help: Option<String>,
}

/// One row of the hints box, holding the keys that reach an action, the
/// action's label, and the toggle the action flips.
///
/// The row records which toggle it flips and never the state, so a flip
/// repaints the row with no rebuild.
pub struct HintRow {
    pub keys: String,
    pub action: String,
    pub toggle: Option<Toggle>,
    /// Whether the row's keys open a submenu, which its label names as
    /// `+name` and the box paints in `ui.hints.submenu`.
    pub submenu: bool,
}

/// A frame's grouped hint rows kept for reuse across frames.
///
/// `key` hashes the keymap-state inputs that decide which bindings are active,
/// so an unchanged key means the same rows and the keymap walk plus regrouping
/// can be skipped. A toggle's state is not part of the key, because each frame
/// reads it into the [`ToggleStates`](crate::toggle::ToggleStates) the paint takes.
pub struct HintsCache {
    pub key: u64,
    pub rows: Vec<HintRow>,
    /// The keys the footer names, which the same keymap state decides as
    /// [`Self::rows`].
    pub footer_keys: FooterKeys,
    /// The most recent layout of [`Self::rows`], or `None` before one is built.
    pub layout: Option<HintsLayout>,
}

impl HintsCache {
    pub fn new(key: u64, rows: Vec<HintRow>, footer_keys: FooterKeys) -> Self {
        Self {
            key,
            rows,
            footer_keys,
            layout: None,
        }
    }
}

/// The hints box arranged into columns, with every cell's text already padded.
///
/// Laying out rescans each column's widths and formats two strings per row. The
/// box is always on over the conflict screen, so deriving that per frame would
/// rebuild a few hundred strings for a box that did not move.
pub struct HintsLayout {
    /// Everything the layout was derived from, so a frame that changed none of
    /// it paints from what is here.
    pub key: LayoutKey,
    pub columns: Vec<LaidColumn>,
    /// Rows in the tallest column, which the footer separator sits below.
    pub max_col_rows: usize,
    pub box_width: u16,
    pub box_height: u16,
}

/// The inputs [`HintsLayout`] is derived from.
///
/// The title, the subtitle, and the footer's two texts contribute their
/// lengths in columns rather than their text, because that is all the layout
/// reads of them. A footer counting chunks changes length as the reader
/// advances, so its presence alone does not catch a box that needs to be wider.
#[derive(PartialEq, Eq)]
pub struct LayoutKey {
    pub rows: u64,
    pub area_width: u16,
    pub area_height: u16,
    /// Whether the box's texts go into cells, where a glyph takes its width in
    /// columns. A text that draws as a run takes a column for each char.
    pub cells: bool,
    pub title_len: usize,
    pub subtitle_len: usize,
    /// The footer's own text, 0 when the caller passes none.
    pub footer_len: usize,
    /// The keys and words at the footer's right.
    pub right_len: usize,
}

impl LayoutKey {
    /// The rows the footer takes, none for a footer with no text and no keys,
    /// so that box ends at its last row rather than in a blank one.
    pub fn footer_rows(&self) -> usize {
        match (self.footer_len, self.right_len) {
            (0, 0) => 0,
            _ => FOOTER_ROWS,
        }
    }
}

/// One column of the box, holding each row's text as it will be painted.
pub struct LaidColumn {
    /// Right-aligned key and indented action, ready to hand to the painter,
    /// with the toggle that marks the cell after the key.
    pub cells: Vec<LaidCell>,
    pub key_width: usize,
    pub action_width: usize,
}

/// How a set of [`LaidColumn`]s fits the area's width, best first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Fit {
    /// Every action text shows whole.
    Whole,
    /// Some action text is cut so the columns fit.
    Cut,
    /// Even cut text leaves the columns wider than the area.
    TooWide,
}

/// One row of a [`LaidColumn`].
#[derive(Clone, Debug, PartialEq)]
pub struct LaidCell {
    pub key: String,
    pub action: String,
    pub toggle: Option<Toggle>,
    pub submenu: bool,
}
