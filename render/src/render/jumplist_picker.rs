use crate::render::{
    picker::{FilterHeader, Footer, FILTER_PROMPT, PICKER_HINTS},
    table::{self, Column, Width},
};
use ratatui::{buffer::Buffer, layout::Rect};
use stoat_state::jumplist_picker::JumplistPicker;

/// A one-column marker for the walk cursor, then the file, the position, and
/// the line's text. Headerless, since the marker column has nothing to label
/// and the rest are obvious.
///
/// The sized columns stay narrow because the list shares its body with a
/// preview. A file and a position wide enough to read whole would leave the
/// snippet, which is what a query names, nothing at all.
const COLUMNS: [Column; 4] = [
    Column {
        label: "",
        width: Width::Fixed(1),
    },
    Column {
        label: "file",
        width: Width::Fixed(14),
    },
    Column {
        label: "position",
        width: Width::Fixed(8),
    },
    Column {
        label: "snippet",
        width: Width::Fill,
    },
];

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_jumplist_picker(
    picker: &mut JumplistPicker,
    ws: &mut stoat_state::workspace::Workspace,
    theme: &stoat_state::theme::Theme,
    chrome: &crate::render::editor::ResolvedChrome,
    area: Rect,
    zoom: i8,
    list_share: u16,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) {
    let Some(layout) = crate::render::picker::target_picker_layout(area, zoom, list_share) else {
        return;
    };

    let modal_style = theme.get(stoat_state::theme::scope::UI_MODAL_PICKER);
    crate::render::chrome::list_plate(buf, layout.modal, modal_style, theme, &mut *scene);

    crate::render::picker::filter_header(
        buf,
        layout.inner,
        &FilterHeader {
            label: "Jumps",
            prompt: FILTER_PROMPT,
            count: Some((
                picker.picker.filtered().len(),
                picker.picker.entries().len(),
            )),
            chips: &[],
        },
        &picker.picker.input,
        ws,
        theme,
        chrome,
        &mut *scene,
    );

    let plate = crate::render::chrome::plate_colors(theme, scene);
    if let Some(plate) = plate {
        crate::render::chrome::list_islands(layout.list, layout.preview, plate, theme, buf, scene);
    }
    if let Some(preview_rect) = layout.preview {
        if plate.is_none() {
            crate::render::chrome::vline(
                buf,
                layout.list.x + layout.list.width,
                layout.list.y,
                layout.list.height,
                theme.get(stoat_state::theme::scope::UI_BORDER_INACTIVE),
                scene,
            );
        }
        let rows = crate::render::picker::render_picker_preview(
            &mut picker.picker.preview,
            preview_rect,
            theme,
            chrome,
            ws,
            buf,
            scene,
        );
        picker.picker.preview_rows = Some(rows as usize);
    }

    paint_jump_rows(picker, layout.list, theme, buf, scene);

    let parts = Footer {
        hints: &PICKER_HINTS,
        ..Footer::default()
    };
    crate::render::picker::modal_footer(buf, layout.footer, &parts, plate, theme, scene);
}

/// Paint the surviving jumps into `area`, following the selection.
///
/// The row the walk cursor sits on carries its own style, so a filtered list
/// still says where a plain backward jump would land. Matched characters of
/// the snippet carry the search-match style.
fn paint_jump_rows(
    picker: &mut JumplistPicker,
    area: Rect,
    theme: &stoat_state::theme::Theme,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) {
    let rows = area.height as usize;
    if rows == 0 {
        return;
    }
    picker.picker.viewport_rows = Some(rows);

    let row_style = theme.get(stoat_state::theme::scope::UI_TEXT);
    let prompt_style = theme.get(stoat_state::theme::scope::UI_PROMPT);
    let match_style = theme.list_match();

    let cursor_idx = picker.cursor_idx();
    let selected = picker.selected();

    // The marker column is flush against the border, so its own gap supplies
    // the pad the other pickers put in front of their table.
    let widths = table::resolve_widths(&COLUMNS, &[], area.width);
    let start = crate::render::picker::window_start(selected, rows);

    let mut derived = Vec::new();
    let mut matching = stoat_state::fuzzy::Scratch::default();

    for offset in 0..rows.min(picker.filtered().len().saturating_sub(start)) {
        let row_idx = start + offset;
        let Some(&entry_idx) = picker.filtered().get(row_idx) else {
            continue;
        };
        let Some(entry) = picker.entries().get(entry_idx) else {
            continue;
        };
        let row = area.y + offset as u16;
        let is_current = entry_idx == cursor_idx;
        let unselected = match is_current {
            true => prompt_style,
            false => row_style,
        };
        let base_style = match row_idx == selected {
            true => crate::render::chrome::selected_row(
                Rect::new(area.x, row, area.width, 1),
                unselected,
                true,
                theme,
                buf,
                scene,
            ),
            false => {
                for col in area.x..area.x + area.width {
                    buf[(col, row)].set_char(' ').set_style(unselected);
                }
                unselected
            },
        };

        let marker = match is_current {
            true => ">",
            false => " ",
        };
        let position = format!("{:>4}:{:<3}", entry.line, entry.column);
        let cells = [
            marker,
            entry.filename.as_str(),
            position.as_str(),
            entry.snippet.as_str(),
        ];

        // The whole row already carries the style that says which entry the
        // walk cursor is on, so no cell needs one of its own.
        table::paint_row(
            buf,
            Rect::new(area.x, row, area.width, 1),
            &cells,
            &widths,
            |_| base_style,
        );

        // The haystack joins the location to the snippet, so its offsets index
        // that joined string rather than any one column. Only offsets landing
        // in the snippet are painted, which is the part a query usually names.
        let indices = picker
            .picker
            .row_indices(row_idx, &mut derived, &mut matching);
        if indices.is_empty() {
            continue;
        }
        let snippet_x = area.x + table::column_starts(&widths)[3];
        let prefix_len = stoat_state::jumplist_picker::haystack_prefix_len(entry);
        let end_x = area.x + area.width;
        for &index in indices {
            let Some(col) = index.checked_sub(prefix_len) else {
                continue;
            };
            let x = snippet_x + col as u16;
            if x < end_x {
                buf[(x, row)].set_style(match_style);
            }
        }
    }
}
