//! The plain text a text run's glyphs and a popover's content stream as.
//!
//! Both ride between their open and close markers as raw bytes, outside the
//! APC wrapper, where the terminal cannot tell them from its own control bytes.
//! It cuts a capture at the first `ESC` and keeps only what came before, so
//! each control char of the text goes out as its picture instead, the way a
//! cell draws one.

use std::borrow::Cow;

/// Rewrite the bytes of `out` from `start` on, a command's streamed text, so
/// each control char but `kept` reads as its picture and bytes that are not
/// UTF-8 as U+FFFD.
///
/// A popover keeps its line feeds, which separate the content's lines. One char
/// stands for one, so whatever counts the text's chars, a run's advance or a
/// popover span's start, counts the same. A text with nothing to rewrite stays
/// as written, with no copy.
pub(crate) fn picture_tail(out: &mut Vec<u8>, start: usize, kept: Option<char>) {
    let shown = |c| if Some(c) == kept { c } else { picture(c) };
    let pictured: String = match String::from_utf8_lossy(&out[start..]) {
        Cow::Borrowed(text) if text.chars().all(|c| shown(c) == c) => return,
        text => text.chars().map(shown).collect(),
    };
    out.truncate(start);
    out.extend_from_slice(pictured.as_bytes());
}

/// The char streamed text shows for `c`, a control char's picture and any
/// other char as it is.
///
/// A C0 control and DEL take theirs from the Control Pictures block. A C1
/// control has none, so it takes U+FFFD. The cell writers draw with the same
/// mapping, `stoat_kit::shape::picture`. Kit depends on nothing in the editor
/// and this crate on nothing else in the workspace, so each holds a copy.
pub(crate) fn picture(c: char) -> char {
    match c {
        '\0'..='\u{1f}' => char::from_u32(0x2400 + u32::from(c)).unwrap_or('\u{fffd}'),
        '\u{7f}' => '\u{2421}',
        '\u{80}'..='\u{9f}' => '\u{fffd}',
        c => c,
    }
}
