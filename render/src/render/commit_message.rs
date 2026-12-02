//! What a commit message buffer's pane draws over an editor's paint.
//!
//! A buffer of git's message language takes two rulers over its text, after
//! the subject's column and after the column no line should pass. They mark
//! where a one-line log cuts the subject and where a log of the body wraps.

use crate::render::paint::{dim_rgb, style_rgb};
use ratatui::layout::Rect;
use stoat_state::{
    buffer::BufferId,
    buffer_registry::BufferRegistry,
    commit_message::{BODY_LIMIT, LANGUAGE, SUBJECT_LIMIT},
    theme::{scope, Theme},
};
use stoat_widgets::{bar::Bar, ApcScene};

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
