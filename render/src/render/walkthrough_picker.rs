use crate::render::{
    picker::{FilterHeader, Footer, FILTER_PROMPT, PICKER_HINTS},
    table::{self, Column, Width},
};
use ratatui::{buffer::Buffer, layout::Rect};
use stoat_state::walkthrough_picker::WalkthroughPicker;

/// A one-column marker for the tour that is open, then the slug, the stop
/// count, and the title. Headerless, since the marker column has nothing to
/// label and the rest read plainly.
///
/// The slug and the count stay narrow because the list shares its body with a
/// preview, and the title is what a reader recognizes a tour by.
const COLUMNS: [Column; 4] = [
    Column {
        label: "",
        width: Width::Fixed(1),
    },
    Column {
        label: "slug",
        width: Width::Fixed(20),
    },
    Column {
        label: "stops",
        width: Width::Fixed(5),
    },
    Column {
        label: "title",
        width: Width::Fill,
    },
];

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_walkthrough_picker(
    picker: &mut WalkthroughPicker,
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
            label: "Walkthroughs",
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

    paint_tour_rows(picker, layout.list, theme, buf, scene);

    let parts = Footer {
        hints: &PICKER_HINTS,
        ..Footer::default()
    };
    crate::render::picker::modal_footer(buf, layout.footer, &parts, plate, theme, scene);
}

/// Paint the surviving tours into `area`, following the selection.
///
/// The row of the tour that is open carries its own style and a `>` marker, so
/// a filtered list still says which tour plays. Matched characters of the
/// title carry the search-match style.
fn paint_tour_rows(
    picker: &mut WalkthroughPicker,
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

    let playing = picker.playing_idx();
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
        let is_playing = playing == Some(entry_idx);
        let unselected = match is_playing {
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

        let marker = match is_playing {
            true => ">",
            false => " ",
        };
        let stops = entry.stops.to_string();
        let cells = [
            marker,
            entry.slug.as_str(),
            stops.as_str(),
            entry.title.as_str(),
        ];

        // The whole row already carries the style that says whether its tour
        // is open, so no cell needs one of its own.
        table::paint_row(
            buf,
            Rect::new(area.x, row, area.width, 1),
            &cells,
            &widths,
            |_| base_style,
        );

        // The haystack joins the slug to the title, so its offsets index that
        // joined string rather than either column. Only offsets landing in the
        // title are painted, which is what a reader names a tour by.
        let indices = picker
            .picker
            .row_indices(row_idx, &mut derived, &mut matching);
        if indices.is_empty() {
            continue;
        }
        let title_x = area.x + table::column_starts(&widths)[3];
        let prefix_len = stoat_state::walkthrough_picker::haystack_prefix_len(entry);
        let end_x = area.x + area.width;
        for &index in indices {
            let Some(col) = index.checked_sub(prefix_len) else {
                continue;
            };
            let x = title_x + col as u16;
            if x < end_x {
                buf[(x, row)].set_style(match_style);
            }
        }
    }
}
