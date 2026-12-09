//! The grid inset command draws the rows of a rect a pixel inset under the
//! rect's first row.
//!
//! A head drawn above a pane's text can end between two cell edges, as a 27 px
//! strip does over 18 px cells. The cell grid then starts the text up to a cell
//! lower than the head ends. A `grid_inset` frame has the terminal draw the rows
//! of a rect after its first row higher, so the second row's top stands `inset`
//! logical px under the top of the first row, and each row after it a whole
//! cell lower still.
//!
//! Each such row rises by a cell less the inset, rounded to physical px. A rect
//! whose rounded inset is zero, or a whole cell or more, rises by nothing.
//!
//! A cell under a panel that is no backdrop, declared after the frame, keeps its
//! place against the rect, so a box declared over the rect stays where it was
//! declared. A panel declared before the frame holds nothing, so a float can
//! declare its plate and then a rect over its own text. Where rects overlap, the
//! first that moves a cell with no such panel holding it sets the cell's rise.
//!
//! The risen row under a held cell stops at its own top, since the box covers
//! the band the row would reach into. A rect declared after the box that raises
//! the held cell as far frees that band, so a box over risen rows rises with
//! them by declaring a rect over its own cells after its panel.
//!
//! The frame is a decoration of its lane. A lane declared again without it holds
//! no inset, and a `reset` clears it with the other decorations.
//!
//! A terminal before protocol version 45 ignores the frame and draws every row
//! on its cell, so send a grid inset only to a terminal at
//! [`crate::GRID_INSET_PROTOCOL`] or later.

use crate::frame;

/// The rect and the inset of a [`super::Command::GridInset`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridInsetCommand {
    /// The rect's first row, which keeps its place while the rows under it
    /// rise toward it.
    pub top: u16,
    pub left: u16,
    pub width: u16,
    /// The rect's rows, its first row included.
    pub height: u16,
    /// Logical px from the top of the first row down to the top of the second.
    pub inset: u8,
}

/// Encode a [`super::Command::GridInset`] as a full `Gstoatty;grid_inset`
/// frame for an emitter.
pub fn encode_grid_inset(inset: &GridInsetCommand) -> Vec<u8> {
    let mut out = Vec::new();
    encode_grid_inset_into(&mut out, inset);
    out
}

/// Append a `Gstoatty;grid_inset` frame of `inset` to `out`.
///
/// The rect rides one 9-byte argument, the top, the left, the width, and the
/// height, each a big-endian u16, then the inset.
pub fn encode_grid_inset_into(out: &mut Vec<u8>, inset: &GridInsetCommand) {
    frame::begin(out, "grid_inset");
    frame::push_arg(out, |w| {
        w.write_all(&inset.top.to_be_bytes())?;
        w.write_all(&inset.left.to_be_bytes())?;
        w.write_all(&inset.width.to_be_bytes())?;
        w.write_all(&inset.height.to_be_bytes())?;
        w.write_all(&[inset.inset])
    });
    frame::end(out);
}

pub(super) fn decode_grid_inset(args: &[Vec<u8>]) -> Option<GridInsetCommand> {
    let arg: &[u8; 9] = args.first()?.get(..9)?.try_into().ok()?;

    Some(GridInsetCommand {
        top: u16::from_be_bytes([arg[0], arg[1]]),
        left: u16::from_be_bytes([arg[2], arg[3]]),
        width: u16::from_be_bytes([arg[4], arg[5]]),
        height: u16::from_be_bytes([arg[6], arg[7]]),
        inset: arg[8],
    })
}

#[cfg(test)]
mod tests {
    use super::{GridInsetCommand, encode_grid_inset};
    use crate::command::{Command, decode, decode_stream};

    #[test]
    fn a_grid_inset_round_trips() {
        let inset = GridInsetCommand {
            top: 2,
            left: 1,
            width: 80,
            height: 40,
            inset: 9,
        };
        assert_eq!(
            encode_grid_inset(&inset),
            b"\x1b_Gstoatty;grid_inset;AAIAAQBQACgJ\x1b\\",
            "the top, the left, the width, and the height, each big-endian, then the inset",
        );

        let bounds = GridInsetCommand {
            top: u16::MAX,
            left: 0,
            width: u16::MAX,
            height: 1,
            inset: u8::MAX,
        };
        assert_eq!(
            [inset, bounds].map(|inset| decode_stream(&encode_grid_inset(&inset))),
            [
                vec![Command::GridInset(inset)],
                vec![Command::GridInset(bounds)],
            ],
        );
    }

    #[test]
    fn a_grid_inset_shorter_than_its_head_is_ignored() {
        assert_eq!(
            decode(b"Gstoatty;grid_inset;AAIAAQBQACg="),
            None,
            "eight bytes, one short of a grid inset",
        );
        assert_eq!(decode(b"Gstoatty;grid_inset"), None, "the rect is required");
    }
}
