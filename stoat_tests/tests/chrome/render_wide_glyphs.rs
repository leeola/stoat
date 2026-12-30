//! Text with wide glyphs and marks beside the file, in the cells of a terminal without stoatty.
//!
//! A wide glyph takes two cells, and a terminal shows nothing of the second. So each glyph of a
//! text shows only where the second cell is blank, and what stands behind the text starts at the
//! cell after its last glyph.

use crate::render_control_chars::{CURSOR_POPUPS, in_cells, open_seeded};
use ratatui::{buffer::Cell, style::Modifier};
use stoat::{
    completion::{CompletionItem, CompletionPopup},
    lsp::signature_help::SignatureHelpPopup,
    test_fixture::render_completion::make_item,
};

/// The text is the widest line of its popup, so the right border stands behind
/// its last cell.
#[test]
fn every_cursor_popup_fits_the_cells_of_its_text() {
    let ends = CURSOR_POPUPS.map(|(popup, open)| {
        let mut h = in_cells();
        open_seeded(&mut h, "main.rs", "fn main() {}\n");
        open(&mut h, "\u{65e5}\u{672c}e\u{301}b");
        h.snapshot();
        let shown = h.rendered_text();
        (
            popup,
            shown.matches("\u{65e5} \u{672c} e\u{301}b\u{2502}").count(),
        )
    });

    assert_eq!(
        ends,
        [
            ("signature help", 2),
            ("code action picker", 1),
            ("symbol picker", 1),
            ("completion", 1),
        ]
    );
}

/// The word that ends a completion row stands behind the cells of the label,
/// and the right border behind those of the word.
#[test]
fn a_completion_box_fits_the_cells_of_its_kind_word() {
    let mut h = in_cells();
    open_seeded(&mut h, "main.rs", "fn main() {}\n");
    h.stoat.pending_completion = Some(CompletionPopup::showing(vec![CompletionItem {
        detail: Some("\u{578b}x".into()),
        ..make_item("\u{65e5}b")
    }]));
    h.snapshot();

    let shown = h.rendered_text();
    let row = shown.lines().find(|row| row.contains('\u{65e5}'));
    assert_eq!(
        row.map(str::trim),
        Some("\u{2502}  \u{65e5} b  \u{578b} x\u{2502}")
    );
}

/// A signature gives its active parameter as chars, and the parameter stands
/// behind the cells of the chars before it.
#[test]
fn an_active_parameter_behind_a_wide_name_is_bold() {
    let mut h = in_cells();
    open_seeded(&mut h, "main.rs", "fn main() {}\n");
    h.stoat.pending_signature_help = Some(SignatureHelpPopup {
        label: "\u{65e5}\u{672c}(\u{540d}: u8)".to_string(),
        active_param: Some(3..8),
        doc: None,
        anchor_offset: 0,
    });
    h.snapshot();

    let buf = h.rendered_buffer();
    let label = (buf.content.chunks(usize::from(buf.area.width)))
        .find(|row| row.iter().any(|cell| cell.symbol() == "\u{65e5}"))
        .expect("the label's row");
    let read = |bold: bool| -> String {
        (label.iter())
            .filter(|cell| !bold || cell.modifier.contains(Modifier::BOLD))
            .map(Cell::symbol)
            .collect()
    };
    assert_eq!(
        (read(false).trim(), read(true).as_str()),
        (
            "\u{2502}\u{65e5} \u{672c} (\u{540d} : u8)\u{2502}",
            "\u{540d} : u8"
        )
    );
}
