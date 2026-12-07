//! What a commit message buffer's pane draws over an editor's paint.
//!
//! A buffer of git's message language takes two rulers over its text, after
//! the subject's column and after the column no line should pass. They mark
//! where a one-line log cuts the subject and where a log of the body wraps.
//! The subject's row ends in its count, colored by how far past the first
//! ruler the subject runs.

use crate::render::{
    TypeScale,
    editor::line_display_rows,
    paint::{dim_rgb, style_rgb},
    text,
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    widgets::StatefulWidget,
};
use stoat_state::{
    buffer::BufferId,
    buffer_registry::BufferRegistry,
    commit_message::{
        BODY_LIMIT, LANGUAGE, SUBJECT_LIMIT, SubjectBand, subject_cells, subject_label,
    },
    editor_state::EditorState,
    theme::{Theme, TypeRole, scope},
};
use stoat_widgets::{
    ApcScene,
    bar::Bar,
    text_run::{self, TextRun},
};

/// Whether `buffer` is a commit message, a buffer of git's message language.
pub(crate) fn is_message(buffers: &BufferRegistry, buffer: BufferId) -> bool {
    buffers
        .language_for(buffer)
        .is_some_and(|language| language.name == LANGUAGE)
}

/// Draw the rulers of a commit message over its `text_area`, each a hairline
/// down the first pixel column of the cell after its limit.
///
/// The subject's ruler takes `ui.ruler` and the body's `ui.ruler.limit`. A
/// ruler whose scope has no color, or whose column the text area does not
/// reach, is left out. Each blends toward the editor surface by `dim`, so an
/// unfocused pane's rulers fade as its cells do.
///
/// A ruler occludes, so it holds its place while the pane's pool glides under
/// it, as a line that does not scroll must. Only a live scene draws them, since
/// a cell cannot hold a hairline.
pub(crate) fn render_rulers(text_area: Rect, dim: f32, theme: &Theme, scene: &mut ApcScene) {
    if !scene.live() {
        return;
    }
    let surface = style_rgb(
        theme
            .try_get(scope::UI_BACKGROUND)
            .and_then(|style| style.bg),
    );
    for (column, name) in [
        (SUBJECT_LIMIT, scope::UI_RULER),
        (BODY_LIMIT, scope::UI_RULER_LIMIT),
    ] {
        if column >= text_area.width {
            continue;
        }
        let Some(rgb) = style_rgb(theme.try_get(name).and_then(|style| style.fg)) else {
            continue;
        };
        Bar {
            x: (column * 16) as i16,
            y: 0,
            width: 1,
            height: text_area.height * 16,
            color: surface.map_or(rgb, |surface| dim_rgb(rgb, surface, dim)),
            radius: 0,
            corners: 0,
        }
        .render_occluding(text_area, scene);
    }
}

/// Draw a commit message's Subject Count, `49 / 50` in the color of its band,
/// at the right end of the subject's first display row.
///
/// From the text area's right edge the count takes one pad cell, the label's
/// cells, and one blank cell. Those cells are blanked to the row's ground
/// first, so a subject long enough to reach them is cut where the count
/// starts. A subject scrolled out of view, or a text area too narrow for the
/// count, draws none.
///
/// A live scene draws the label as one run at the small type role, its colors
/// blended toward the editor surface by `dim` as the pane's cells fade after
/// it. A dead scene writes the label into the cells.
pub(crate) fn render_subject_count(
    editor: &mut EditorState,
    text_area: Rect,
    dim: f32,
    theme: &Theme,
    buf: &mut Buffer,
    scene: &mut ApcScene,
) {
    let snapshot = editor.display_map.snapshot();
    let row = line_display_rows(&snapshot, 1).start;
    if row < editor.scroll_row || row >= editor.scroll_row + u32::from(text_area.height) {
        return;
    }
    let y = text_area.y + (row - editor.scroll_row) as u16;

    let cells = subject_cells(snapshot.buffer_snapshot().rope());
    let label = subject_label(cells);
    let len = label.chars().count() as u16;
    if len + 2 > text_area.width {
        return;
    }

    // The subject draws bold, and a patched style keeps a cell's modifiers, so
    // the blank clears them for the label written over it.
    let ground = buf[(text_area.right() - 1, y)].bg;
    let blank = Style::default().bg(ground).remove_modifier(Modifier::all());
    for col in text_area.right() - len - 2..text_area.right() {
        text::write_cell(buf, col, y, ' ', blank);
    }

    let ink = theme.get(SubjectBand::of(cells).scope()).fg;
    if scene.live()
        && let (Some(color), Some(ground_rgb)) = (style_rgb(ink), style_rgb(Some(ground)))
    {
        let surface = style_rgb(
            theme
                .try_get(scope::UI_BACKGROUND)
                .and_then(|style| style.bg),
        );
        let fade = |rgb| surface.map_or(rgb, |surface| dim_rgb(rgb, surface, dim));
        let scale = theme.type_scale(TypeRole::Small);
        let advance = text_run::advance_sixteenths(label.chars().count(), scale);
        TextRun {
            col: ((text_area.width - 1) * 16 - advance) as i16,
            row: ((y - text_area.y) * 16) as i16,
            scale,
            color: fade(color),
            bg: Some(fade(ground_rgb)),
            bold: false,
            italic: false,
            text: &label,
            follow: 0,
            anchor: None,
        }
        .render(text_area, buf, scene);
        return;
    }

    let style = Style::default().bg(ground);
    text::write_str(
        buf,
        text_area.right() - len - 1,
        y,
        &label,
        ink.map_or(style, |ink| style.fg(ink)),
    );
}
