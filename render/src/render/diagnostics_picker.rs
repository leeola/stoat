use crate::render::{
    picker::{FilterHeader, Footer, FILTER_PROMPT, PICKER_HINTS},
    table::{self, Column, Width},
};
use lsp_types::DiagnosticSeverity;
use ratatui::{buffer::Buffer, layout::Rect};
use std::path::Path;
use stoat_state::diagnostics_picker::{DiagnosticsPicker, PickerScope};

/// Position, severity, and message, for the list of one buffer's diagnostics.
/// Both tables are headerless, since a severity glyph and a `line:column` need
/// no labels over them.
///
/// The sized columns stay narrow because the list shares its body with a
/// preview. A position and a path wide enough to read whole would leave the
/// message, which is what a query names, nothing at all.
const LOCAL_COLUMNS: [Column; 3] = [
    Column {
        label: "position",
        width: Width::Fixed(8),
    },
    Column {
        label: "severity",
        width: Width::Fixed(2),
    },
    Column {
        label: "message",
        width: Width::Fill,
    },
];

/// The same, behind a path column, for the list spanning every buffer. A
/// workspace diagnostic is meaningless without the file it came from, which is
/// why this is a different table rather than the local one with a blank column.
const WORKSPACE_COLUMNS: [Column; 4] = [
    Column {
        label: "path",
        width: Width::Fixed(18),
    },
    LOCAL_COLUMNS[0],
    LOCAL_COLUMNS[1],
    LOCAL_COLUMNS[2],
];

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_diagnostics_picker(
    picker: &mut DiagnosticsPicker,
    ws: &mut stoat_state::workspace::Workspace,
    git_root: &Path,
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
    let (modal_area, inner) = (layout.modal, layout.inner);

    let modal_style = theme.get(stoat_state::theme::scope::UI_MODAL_PICKER);
    let label = match picker.scope() {
        PickerScope::Local(_) => "Diagnostics",
        PickerScope::Changes => "Diagnostics \u{00B7} changes",
        PickerScope::Workspace => "Diagnostics \u{00B7} workspace",
    };
    crate::render::chrome::list_plate(buf, modal_area, modal_style, theme, &mut *scene);

    crate::render::picker::filter_header(
        buf,
        inner,
        &FilterHeader {
            label,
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

    paint_diagnostic_rows(picker, git_root, layout.list, theme, buf, scene);

    let parts = Footer {
        hints: &PICKER_HINTS,
        ..Footer::default()
    };
    crate::render::picker::modal_footer(buf, layout.footer, &parts, plate, theme, scene);
}

/// Paint the surviving diagnostics into `area`, following the selection.
///
/// Matched characters of the message carry the search-match style, so a
/// filtered list shows why each row survived.
fn paint_diagnostic_rows(
    picker: &mut DiagnosticsPicker,
    git_root: &Path,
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
    let muted_style = theme.get(stoat_state::theme::scope::UI_TEXT_MUTED);
    let match_style = theme.list_match();

    let path_scope = !matches!(picker.scope(), PickerScope::Local(_));
    let columns: &[Column] = match path_scope {
        true => &WORKSPACE_COLUMNS,
        false => &LOCAL_COLUMNS,
    };
    let table_x = area.x + 1;
    let table_width = area.width.saturating_sub(1);
    let widths = table::resolve_widths(columns, &[], table_width);

    let selected = picker.selected();
    let start = crate::render::picker::window_start(selected, rows);

    let mut derived = Vec::new();
    let mut matching = stoat_state::fuzzy::Scratch::default();

    for offset in 0..rows.min(picker.filtered().len().saturating_sub(start)) {
        let row_idx = start + offset;
        let Some(entry) = picker
            .filtered()
            .get(row_idx)
            .and_then(|&idx| picker.entries().get(idx))
        else {
            continue;
        };
        let row = area.y + offset as u16;
        let is_selected = row_idx == selected;
        let base_style = match is_selected {
            true => crate::render::chrome::selected_row(
                Rect::new(area.x, row, area.width, 1),
                row_style,
                true,
                theme,
                buf,
                scene,
            ),
            false => {
                for col in area.x..area.x + area.width {
                    buf[(col, row)].set_char(' ').set_style(row_style);
                }
                row_style
            },
        };

        let path_text = match path_scope {
            true => entry
                .path
                .as_deref()
                .map(|p| stoat_state::paths::display_path(p, git_root, widths[0] as usize))
                .unwrap_or_default(),
            false => String::new(),
        };
        let position = format!("{:>4}:{:<3}", entry.line, entry.column);

        let mut cells: Vec<&str> = Vec::with_capacity(columns.len());
        if path_scope {
            cells.push(&path_text);
        }
        cells.extend([
            position.as_str(),
            severity_glyph(entry.severity),
            entry.message.as_str(),
        ]);

        table::paint_row(
            buf,
            Rect::new(table_x, row, table_width, 1),
            &cells,
            &widths,
            // Only the workspace list has a path column, and it reads dimmer
            // than the diagnostic itself. A selected row keeps one style
            // throughout, since the highlight is what carries it.
            |column| match column {
                0 if path_scope && !is_selected => muted_style,
                _ => base_style,
            },
        );

        // The haystack joins the location to the message, so its offsets index
        // that joined string rather than any one column. Only offsets landing
        // in the message are painted, which is the part a query usually names.
        let indices = picker
            .picker
            .row_indices(row_idx, &mut derived, &mut matching);
        if indices.is_empty() {
            continue;
        }
        let message_x = table_x + table::column_starts(&widths)[columns.len() - 1];
        let prefix_len = stoat_state::diagnostics_picker::haystack_prefix_len(entry);
        let end_x = area.x + area.width;
        for &index in indices {
            let Some(col) = index.checked_sub(prefix_len) else {
                continue;
            };
            let x = message_x + col as u16;
            if x < end_x {
                buf[(x, row)].set_style(match_style);
            }
        }
    }
}

fn severity_glyph(severity: Option<DiagnosticSeverity>) -> &'static str {
    match severity {
        Some(DiagnosticSeverity::ERROR) => "E",
        Some(DiagnosticSeverity::WARNING) => "W",
        Some(DiagnosticSeverity::INFORMATION) => "I",
        Some(DiagnosticSeverity::HINT) => "H",
        _ => " ",
    }
}

#[cfg(test)]
mod tests {
    use super::paint_diagnostic_rows;
    use crate::render::picker::test_support::{
        rounded_row_boxes, rounded_row_theme, row_boxes, ROW_SELECT,
    };
    use ratatui::{buffer::Buffer, layout::Rect};
    use std::{
        path::{Path, PathBuf},
        sync::Arc,
    };
    use stoat_scheduler::{Executor, TestScheduler};
    use stoat_state::{
        buffer::BufferId,
        diagnostics_picker::{DiagnosticsEntry, DiagnosticsPicker, PickerScope},
        editor_state::EditorId,
        host::OffsetEncoding,
        input_view::{InputView, SubmitTarget},
        picker::Preview,
    };
    use stoat_widgets::ApcScene;

    /// In a live scene the selected diagnostic's row draws as the rounded row's
    /// box across the list.
    #[test]
    fn the_selected_diagnostic_draws_the_rounded_row() {
        let entry = |line: u32| DiagnosticsEntry {
            offset: 0,
            line,
            column: 1,
            severity: None,
            message: format!("diagnostic-{line}"),
            path: None,
            encoding: OffsetEncoding::Utf16,
        };
        let input = InputView {
            editor_id: EditorId::default(),
            buffer_id: BufferId::new(0),
            target: SubmitTarget::DiagnosticsPicker,
        };
        let mut picker = DiagnosticsPicker::from_entries(
            vec![entry(1), entry(2)],
            PickerScope::Local(PathBuf::from("/r/a.rs")),
            input,
            Preview::test_dummy(),
            Executor::new(Arc::new(TestScheduler::new())),
            stoat_state::test_notify(),
        );
        let mut scene = ApcScene::new();
        paint_diagnostic_rows(
            &mut picker,
            Path::new("/r"),
            Rect::new(2, 1, 30, 2),
            &rounded_row_theme(),
            &mut Buffer::empty(Rect::new(0, 0, 34, 4)),
            &mut scene,
        );

        assert_eq!(
            row_boxes(scene.bytes(), Rect::new(2, 1, 30, 1)),
            rounded_row_boxes(ROW_SELECT),
        );
    }
}
