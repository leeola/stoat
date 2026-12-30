use crate::render::{
    TypeScale,
    chrome::{ISLAND_BOTTOM, ISLAND_SIDE, ISLAND_TOP},
    paint::{paint_matches, style_rgb},
    picker::{FILTER_PROMPT, FOOTER_ROWS, FilterHeader, Footer, ListWindow, PathStyles},
    text::{char_width, text_width, write_str, write_str_clipped},
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    widgets::{Block, Borders, StatefulWidget},
};
use std::path::Path;
use stoat_state::{
    theme::TypeRole,
    workspace::Workspace,
    workspace_picker::{PickerEntry, WorkspacePicker, WorkspaceStatus},
};
use stoat_widgets::text_run::{self, TextRun};

/// Rows the chrome takes inside the border above the list, which are the
/// filter input, its separator, and the column header.
const HEADER_ROWS: u16 = 3;

/// Columns the box takes, the boards' S width.
///
/// The key line keeps its legend at this width, and a hint that does not fit
/// beside it drops.
const RECOMMENDED_COLUMNS: u16 = 80;

/// The footer's hints, each a bound key and the word for what it does.
const SESSION_HINTS: [(&str, &str); 6] = [
    ("Enter", "switch"),
    ("A-Enter", "sub-session"),
    ("C-r", "rename"),
    ("C-x", "close"),
    ("Del", "delete"),
    ("S-Tab", "scope"),
];

/// The filled dot that marks the active session and one open in the
/// background, in its row and in the footer legend.
const FILLED_MARK: &str = "\u{25cf}";

/// The ring that marks a saved session, in its row and in the footer legend.
const SAVED_MARK: &str = "\u{25cb}";

/// Cells of a row's name, two past its status mark.
const NAME_W: u16 = 24;

/// Cells of a row's open buffer count, right-aligned under its header.
const BUF_W: u16 = 5;

/// Cells of a row's run count.
const RUN_W: u16 = 5;

/// Cells of a row's editor count, which ends a cell short of the row's end.
const EDIT_W: u16 = 6;

/// Lay the workspace picker's modal out within `area`, returning its outer box
/// and the inner rect holding the header and the rows, or [`None`] when `area`
/// is too small to host it or there is nothing to list. The key line takes the
/// inner rect's last row and the box's bottom row, as
/// [`footer_rect`](crate::render::picker::footer_rect) gives it.
///
/// The box is the boards' S size. It takes [`RECOMMENDED_COLUMNS`], and its
/// list takes `entry_rows` rows, such as the rows [`session_rows`] counts for
/// every session, up to half `area`'s height less the box's other rows, past
/// which the list scrolls. The box's top sits a third of the way down the room
/// `area` leaves around it.
pub fn workspace_picker_layout(area: Rect, entry_rows: usize) -> Option<(Rect, Rect)> {
    if entry_rows == 0 {
        return None;
    }
    let entry_rows = u16::try_from(entry_rows)
        .unwrap_or(u16::MAX)
        .min(max_list_rows(area));
    picker_box(area, 1 + HEADER_ROWS + entry_rows + FOOTER_ROWS)
}

/// The rows the session finder's list over `area` takes to show every entry
/// whole, each entry as many rows as its root wraps onto.
///
/// It counts every entry, not the ones a query keeps, so the box keeps its size
/// while a query narrows the list. An `area` too small for the box counts
/// none.
pub fn session_rows(picker: &WorkspacePicker, area: Rect) -> usize {
    let Some((_, inner)) = picker_box(area, 1) else {
        return 0;
    };
    let (_, path_w) = path_column(inner);
    picker
        .entries()
        .iter()
        .map(|entry| entry_lines(entry, path_w) as usize)
        .sum()
}

/// The window of the entries a query keeps that the session finder's `list`
/// shows, in a path column `path_w` cells wide, each entry as many rows as its
/// root wraps onto.
///
/// The paint and the pointer both read it, so a press lands on the entry drawn
/// under it.
pub(crate) fn session_window(picker: &WorkspacePicker, list: Rect, path_w: u16) -> ListWindow {
    let (entries, filtered) = (picker.entries(), picker.filtered());
    crate::render::picker::window_from(
        filtered.len(),
        picker.selected(),
        u32::from(list.height),
        |i| entry_lines(&entries[filtered[i]], path_w),
    )
}

/// The column where a row's path starts and the cells it takes, in a list
/// whose rows span the columns of `rows`.
///
/// The path stands past the status mark and the name, and short of the counts
/// at the row's right end.
pub(crate) fn path_column(rows: Rect) -> (u16, u16) {
    let edit_col_x = rows.x + rows.width.saturating_sub(1 + EDIT_W);
    let buf_col_x = edit_col_x.saturating_sub(RUN_W + BUF_W);
    let path_x = rows.x + 3 + NAME_W + 2;
    (path_x, buf_col_x.saturating_sub(2).saturating_sub(path_x))
}

/// Write `entry`'s root into `label` as its row shows it, a `host:` prefix and
/// then the path, and return the chars of the prefix.
///
/// A row whose window was last handed to another host reads `host:path`, since
/// picking it goes to that host.
fn root_label(entry: &PickerEntry, label: &mut String) -> usize {
    label.clear();
    if let Some(host) = &entry.remote_host {
        label.push_str(host);
        label.push(':');
    }
    let prefix = label.chars().count();
    label.push_str(&stoat_state::paths::display_relative(
        &entry.git_root,
        Path::new(""),
    ));
    prefix
}

/// The lines `entry`'s row takes in a path column `path_w` cells wide.
fn entry_lines(entry: &PickerEntry, path_w: u16) -> u32 {
    let (mut label, mut starts) = (String::new(), Vec::new());
    root_label(entry, &mut label);
    crate::render::picker::label_lines(&label, true, usize::from(path_w), char_width, &mut starts);
    u32::try_from(starts.len()).unwrap_or(u32::MAX)
}

/// The most list rows that the box over `area` shows, half `area`'s height
/// less the box's other rows, past which the list scrolls.
pub(crate) fn max_list_rows(area: Rect) -> u16 {
    (area.height / 2)
        .saturating_sub(HEADER_ROWS + FOOTER_ROWS + 1)
        .max(1)
}

/// The boards' S box of `content_height` rows over `area`, and the inner rect
/// inside its border, or `None` when `area` is too small to host it.
///
/// The box takes [`RECOMMENDED_COLUMNS`], and its top sits a third of the way
/// down the room `area` leaves around it.
pub(crate) fn picker_box(area: Rect, content_height: u16) -> Option<(Rect, Rect)> {
    let mut modal = crate::render::chrome::modal_box(
        area,
        (0, content_height),
        (RECOMMENDED_COLUMNS, 6),
        (60, 6),
        0,
    )?;
    modal.y = area.y + (area.height - modal.height) / 3;
    Some((modal, Block::default().borders(Borders::ALL).inner(modal)))
}

/// The rows the list paints in, inside the modal's `inner` rect, below the
/// filter input, its rule, and the column header, and above the key line on the
/// inner rect's last row.
///
/// The paint and the pointer's hit test both read it, so a press lands on the
/// row drawn under it.
pub(crate) fn workspace_picker_list(inner: Rect) -> Rect {
    Rect::new(
        inner.x,
        inner.y + HEADER_ROWS,
        inner.width,
        inner.height.saturating_sub(HEADER_ROWS + FOOTER_ROWS - 1),
    )
}

pub(crate) fn render_workspace_picker(
    picker: &mut WorkspacePicker,
    ws: &mut Workspace,
    theme: &stoat_state::theme::Theme,
    chrome: &crate::render::editor::ResolvedChrome,
    area: Rect,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) {
    let Some((picker_area, inner)) = workspace_picker_layout(area, session_rows(picker, area))
    else {
        return;
    };

    let modal_style = theme.get(stoat_state::theme::scope::UI_MODAL_PICKER);
    crate::render::chrome::list_plate(buf, picker_area, modal_style, theme, &mut *scene);

    let label = match (picker.renaming(), picker.family_title()) {
        (true, _) => "Rename".to_owned(),
        (false, None) => "Sessions".to_owned(),
        (false, Some(family)) => format!("Sessions \u{00B7} {family}"),
    };
    let family = picker.family_title().is_some();
    crate::render::picker::filter_header(
        buf,
        inner,
        &FilterHeader {
            label: &label,
            prompt: FILTER_PROMPT,
            count: Some((picker.filtered().len(), picker.entries().len())),
            chips: &[("all", !family), ("family", family)],
        },
        &picker.input,
        ws,
        theme,
        chrome,
        scene,
    );
    let plate = crate::render::chrome::plate_colors(theme, scene);
    let footer = crate::render::picker::footer_rect(picker_area);
    if let Some(plate) = plate {
        let body_top = inner.y + 2;
        let body = Rect::new(
            inner.x,
            body_top,
            inner.width,
            footer.y.saturating_sub(body_top),
        );
        let edges = [ISLAND_TOP, ISLAND_SIDE, ISLAND_BOTTOM, ISLAND_SIDE];
        crate::render::chrome::modal_island(body, edges, plate, theme, buf, scene);
    }

    let edit_col_x = inner.x + inner.width.saturating_sub(1 + EDIT_W);
    let run_col_x = edit_col_x.saturating_sub(RUN_W);
    let buf_col_x = run_col_x.saturating_sub(BUF_W);
    let marker_x = inner.x + 1;
    let name_x = marker_x + 2;
    let (path_x, path_w) = path_column(inner);

    let right_pad = |label: &str, width: u16| format!("{:>w$}", label, w = width as usize);

    let row_style = theme.get(stoat_state::theme::scope::UI_TEXT);
    let current_style = theme.get(stoat_state::theme::scope::UI_PROMPT);
    let header_style = theme.get(stoat_state::theme::scope::UI_TEXT_MUTED);
    let match_style = theme.list_match();
    let parent_style = theme.get(stoat_state::theme::scope::UI_TEXT_MUTED);
    let disabled_style = theme.get(stoat_state::theme::scope::UI_TEXT_DISABLED);
    let run_style = theme.get(stoat_state::theme::scope::UI_STATUSLINE_RUN);
    let edit_style = theme.get(stoat_state::theme::scope::UI_TEXT_DIM);

    let query = picker.input.text(ws);
    let query = query.trim();
    let creating = picker.filtered().is_empty() && !query.is_empty() && !picker.renaming();

    let header_row = inner.y + 2;
    if !creating {
        if plate.is_some() {
            let rule = theme
                .try_get(stoat_state::theme::scope::UI_DIVIDER)
                .filter(|style| style.fg.is_some())
                .unwrap_or_else(|| theme.get(stoat_state::theme::scope::UI_BORDER_INACTIVE));
            crate::render::chrome::hline_edge(buf, inner.x, header_row, inner.width, rule, scene);
        }
        write_str(buf, name_x, header_row, "name", header_style);
        write_str(buf, path_x, header_row, "path", header_style);
        write_str(
            buf,
            buf_col_x,
            header_row,
            &right_pad("buf", BUF_W),
            header_style,
        );
        write_str(
            buf,
            run_col_x,
            header_row,
            &right_pad("run", RUN_W),
            header_style,
        );
        write_str(
            buf,
            edit_col_x,
            header_row,
            &right_pad("edit", EDIT_W),
            header_style,
        );
    }

    let list = workspace_picker_list(inner);
    let window = session_window(picker, list, path_w);
    picker.viewport_rows = Some(window.whole(u32::from(list.height)).max(1));
    let selected = picker.selected();
    let entries = picker.entries();
    let wrap_mark = Style {
        fg: crate::render::editor::wrap_mark_style(theme).fg,
        ..Style::default()
    };

    // Reused across the painted rows rather than allocated per row, since a row
    // past the indexed block derives its offsets here.
    let mut derived = Vec::new();
    let mut matching = stoat_state::fuzzy::Scratch::default();
    let (mut root, mut starts) = (String::new(), Vec::new());

    let mut row = list.y;
    for (i, &idx) in picker.filtered().iter().enumerate().skip(window.first) {
        if row >= list.bottom() {
            break;
        }
        let entry = &entries[idx];
        let indices = picker.row_indices(i, &mut derived, &mut matching);
        let host_chars = root_label(entry, &mut root);
        crate::render::picker::label_lines(
            &root,
            true,
            usize::from(path_w),
            char_width,
            &mut starts,
        );
        let lines = u16::try_from(starts.len())
            .unwrap_or(u16::MAX)
            .min(list.bottom() - row);
        let rect = Rect::new(inner.x, row, inner.width, lines);
        let status_style = match entry.status {
            WorkspaceStatus::Active => current_style,
            WorkspaceStatus::Background => row_style,
            WorkspaceStatus::Inactive => header_style,
        };
        let base_style = match i == selected {
            true => {
                crate::render::chrome::selected_row(rect, status_style, true, theme, buf, scene)
            },
            false => {
                for y in rect.top()..rect.bottom() {
                    for col in rect.left()..rect.right() {
                        buf[(col, y)].set_char(' ').set_style(status_style);
                    }
                }
                status_style
            },
        };

        paint_marker(entry.status, marker_x, row, base_style, theme, buf, scene);

        let label = picker.display_label(idx);
        // The label ends with the row's own name, where the haystack's match
        // offsets start. Before it stand any parents and the separator.
        let (prefix, name) = label.split_at(label.len() - entry.basename.len());
        let separator = prefix.char_indices().next_back().map_or(0, |(at, _)| at);
        let name_end = name_x + NAME_W;
        let mut x = name_x;
        for (part, style) in [
            (&prefix[..separator], base_style.patch(parent_style)),
            (&prefix[separator..], base_style.patch(disabled_style)),
        ] {
            write_str_clipped(buf, x, row, part, style, name_end);
            x = x.saturating_add(text_width(part) as u16);
        }
        write_str_clipped(buf, x, row, name, base_style, name_end);
        paint_matches(buf, (x, row, name_end), name, 0, indices, match_style);

        let styles = PathStyles {
            head: base_style.patch(run_style),
            tail: base_style,
            mark: base_style.patch(wrap_mark),
        };
        crate::render::picker::write_path_lines(
            buf,
            (path_x, row),
            list.bottom(),
            &root,
            host_chars,
            &starts,
            styles,
        );

        // An inactive row has no live runs or editors, so those counts blank
        // rather than reading a misleading zero.
        let inactive = entry.status == WorkspaceStatus::Inactive;
        let count = |n: usize, blank: bool| if blank { String::new() } else { n.to_string() };
        let runs_style = match entry.run_count {
            0 => disabled_style,
            _ => run_style,
        };
        write_str(
            buf,
            buf_col_x,
            row,
            &right_pad(&count(entry.buffer_count, false), BUF_W),
            base_style,
        );
        write_str(
            buf,
            run_col_x,
            row,
            &right_pad(&count(entry.run_count, inactive), RUN_W),
            base_style.patch(runs_style),
        );
        write_str(
            buf,
            edit_col_x,
            row,
            &right_pad(&count(entry.editor_count, inactive), EDIT_W),
            base_style.patch(edit_style),
        );
        row += lines;
    }

    if creating {
        let root = stoat_state::paths::display_relative(&ws.git_root, Path::new(""));
        crate::render::picker::label_lines(
            &root,
            true,
            usize::from(path_w),
            char_width,
            &mut starts,
        );
        let lines = u16::try_from(starts.len())
            .unwrap_or(u16::MAX)
            .min(list.height);
        let selected_style = crate::render::chrome::selected_row(
            Rect::new(inner.x, list.y, inner.width, lines),
            row_style,
            true,
            theme,
            buf,
            scene,
        );
        let plus_style = match theme.get(stoat_state::theme::scope::DIFF_ADDED).fg {
            Some(fg) => selected_style.fg(fg),
            None => selected_style,
        };
        write_str(
            buf,
            marker_x,
            list.y,
            "+",
            plus_style.add_modifier(Modifier::BOLD),
        );
        write_str_clipped(buf, name_x, list.y, query, selected_style, name_x + NAME_W);

        let styles = PathStyles {
            head: selected_style,
            tail: selected_style,
            mark: selected_style.patch(wrap_mark),
        };
        crate::render::picker::write_path_lines(
            buf,
            (path_x, list.y),
            list.bottom(),
            &root,
            0,
            &starts,
            styles,
        );
    }

    let legend = [
        (FILLED_MARK, status_style(WorkspaceStatus::Active, theme)),
        (" active  ", header_style),
        (
            FILLED_MARK,
            status_style(WorkspaceStatus::Background, theme),
        ),
        (" open  ", header_style),
        (SAVED_MARK, status_style(WorkspaceStatus::Inactive, theme)),
        (" saved", header_style),
    ];
    // Alt-Enter makes a root session too when the create leaves the fresh
    // launch workspace, as `workspace_picker_create_sub` decides.
    let sub_session = picker.omitted_workspace != Some(ws.id) || !ws.is_fresh();
    let family = format!("new sub-session of {}", picker.family_name());
    let create_hints = [("Enter", "new session"), ("Alt-Enter", family.as_str())];
    let parts = match creating {
        true => Footer {
            hints: &create_hints[..1 + usize::from(sub_session)],
            ..Footer::default()
        },
        false => Footer {
            hints: &SESSION_HINTS,
            legend: &legend,
            ..Footer::default()
        },
    };
    crate::render::picker::modal_footer(buf, footer, &parts, plate, theme, scene);
}

/// The color a row's status mark takes, as a style whose foreground is the
/// mark.
///
/// The active session reads in `ui.toggle.active`, a session open in the
/// background in `ui.text.dim`, and a saved one in `ui.text.disabled`.
fn status_style(status: WorkspaceStatus, theme: &stoat_state::theme::Theme) -> Style {
    match status {
        WorkspaceStatus::Active => theme.get(stoat_state::theme::scope::UI_TOGGLE_ACTIVE),
        WorkspaceStatus::Background => theme.get(stoat_state::theme::scope::UI_TEXT_DIM),
        WorkspaceStatus::Inactive => theme.get(stoat_state::theme::scope::UI_TEXT_DISABLED),
    }
}

/// Paint the mark of `status` into the marker cell at `(x, row)`.
///
/// Under a live scene the mark is a round dot in [`status_style`]'s color, at
/// the small type scale and centered in the cell. A saved session takes a ring,
/// the others a filled dot. Otherwise, or when the theme gives the status no
/// RGB color, it is a glyph in `glyph_style`, `*` for the active session and
/// U+00B7 for a saved one.
fn paint_marker(
    status: WorkspaceStatus,
    x: u16,
    row: u16,
    glyph_style: Style,
    theme: &stoat_state::theme::Theme,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) {
    let dot = style_rgb(status_style(status, theme).fg).filter(|_| scene.live());
    if let Some(color) = dot {
        let scale = theme.type_scale(TypeRole::Small);
        let text = match status {
            WorkspaceStatus::Inactive => SAVED_MARK,
            WorkspaceStatus::Active | WorkspaceStatus::Background => FILLED_MARK,
        };
        TextRun {
            col: ((16 - text_run::advance_sixteenths(1, scale).min(16)) / 2) as i16,
            row: 0,
            scale,
            color,
            bg: None,
            text,
            bold: false,
            italic: false,
            follow: 0,
            anchor: None,
        }
        .render(Rect::new(x, row, 1, 1), buf, scene);
        return;
    }
    let glyph = match status {
        WorkspaceStatus::Active => "*",
        WorkspaceStatus::Background => " ",
        WorkspaceStatus::Inactive => "\u{00b7}",
    };
    write_str(buf, x, row, glyph, glyph_style);
}

#[cfg(test)]
mod tests {
    use super::{
        HEADER_ROWS, path_column, render_workspace_picker, session_rows, workspace_picker_layout,
        workspace_picker_list,
    };
    use crate::render::{
        TypeScale,
        paint::style_rgb,
        picker::test_support::{MATCH_FG, SELECTION_BG, match_theme, row_text, selection_theme},
    };
    use ratatui::{
        buffer::Buffer,
        layout::Rect,
        style::{Color, Modifier},
    };
    use slotmap::SlotMap;
    use std::{ops::Range, path::PathBuf, sync::Arc, time::UNIX_EPOCH};
    use stoat_scheduler::{Executor, TestScheduler};
    use stoat_state::{
        buffer::BufferId,
        display_map::WRAP_MARK,
        editor_state::EditorId,
        input_view::{InputView, SubmitTarget},
        run::RunState,
        ssh::{RemoteTarget, Transport},
        theme::{Theme, TypeRole},
        workspace::{
            Workspace, WorkspaceId, WorkspaceUid,
            registry::{RegistryEntry, WorkspaceMeta},
        },
        workspace_picker::WorkspacePicker,
    };
    use stoat_widgets::ApcScene;
    use stoatty_protocol::command::{self, Command, TextRunCommand};

    /// A picker over `count` workspaces named `ws00`..., the first of them
    /// active, alongside the slotmap the renderer paints its input through.
    fn picker_over(
        count: usize,
    ) -> (
        WorkspacePicker,
        SlotMap<WorkspaceId, Workspace>,
        WorkspaceId,
    ) {
        let (workspaces, active) =
            workspaces_over(count, |i| PathBuf::from(format!("/tmp/ws{i:02}")));
        let picker = picker_for(&workspaces, active);
        (picker, workspaces, active)
    }

    /// `count` workspaces named `ws00`..., the first of them active, each rooted
    /// at `root(i)` so a caller decides whether the roots differ.
    fn workspaces_over(
        count: usize,
        root: impl Fn(usize) -> PathBuf,
    ) -> (SlotMap<WorkspaceId, Workspace>, WorkspaceId) {
        let executor: Executor = Arc::new(TestScheduler::new()).executor();
        let mut workspaces: SlotMap<WorkspaceId, Workspace> = SlotMap::with_key();
        let mut active = WorkspaceId::default();
        for i in 0..count {
            let id = workspaces.insert(Workspace::new(
                root(i),
                &executor,
                stoat_state::test_notify(),
            ));
            workspaces[id].id = id;
            workspaces[id].name = format!("ws{i:02}");
            if i == 0 {
                active = id;
            }
        }
        (workspaces, active)
    }

    fn picker_for(
        workspaces: &SlotMap<WorkspaceId, Workspace>,
        active: WorkspaceId,
    ) -> WorkspacePicker {
        WorkspacePicker::new(workspaces, active, Vec::new(), null_input())
    }

    /// An input over the null editor key.
    ///
    /// The picker renders through the active workspace's editors, and a null
    /// editor key resolves to nothing, so the input row paints blank.
    fn null_input() -> InputView {
        InputView {
            editor_id: EditorId::default(),
            buffer_id: BufferId::new(0),
            target: SubmitTarget::WorkspacePicker,
        }
    }

    /// Paint `picker` under [`selection_theme`] in a live scene, and return the
    /// rows its selected-row boxes cover, top first.
    fn render(
        picker: &mut WorkspacePicker,
        workspaces: &mut SlotMap<WorkspaceId, Workspace>,
        active: WorkspaceId,
        buf: &mut Buffer,
        area: Rect,
    ) -> Vec<u16> {
        let theme = selection_theme();
        let mut scene = ApcScene::new();
        render_with(&theme, picker, workspaces, active, buf, area, &mut scene);
        command::decode_stream(scene.bytes())
            .into_iter()
            .filter_map(|cmd| match cmd {
                Command::Panel(panel) if panel.fill == style_rgb(Some(SELECTION_BG)) => {
                    Some(panel.top)
                },
                _ => None,
            })
            .collect()
    }

    fn render_with(
        theme: &Theme,
        picker: &mut WorkspacePicker,
        workspaces: &mut SlotMap<WorkspaceId, Workspace>,
        active: WorkspaceId,
        buf: &mut Buffer,
        area: Rect,
        scene: &mut ApcScene,
    ) {
        render_workspace_picker(
            picker,
            &mut workspaces[active],
            theme,
            &crate::render::editor::resolve_chrome(theme),
            area,
            buf,
            scene,
        );
    }

    #[test]
    fn layout_holds_the_header_above_one_row_per_workspace() {
        let (modal, inner) =
            workspace_picker_layout(Rect::new(0, 0, 120, 40), 3).expect("the area hosts the modal");
        assert_eq!(modal.width, 80, "the box holds at the S width");
        assert_eq!(
            (inner.height, workspace_picker_list(inner).height),
            (HEADER_ROWS + 3 + 1, 3),
            "the filter, separator, and column labels sit above the rows, and the key line takes \
             the inner rect's last row"
        );
    }

    /// The box opens a third of the way down the room the window leaves around
    /// it, as the boards place the S size. A 14-row box of eight sessions in a
    /// 50-row window leaves 36 rows and opens at row 12. A 20-row window caps
    /// the list at four rows, so its 10-row box opens at row 3.
    #[test]
    fn layout_opens_a_third_down() {
        let span = |height| {
            workspace_picker_layout(Rect::new(0, 0, 120, height), 8)
                .map(|(modal, _)| (modal.y, modal.bottom()))
        };
        assert_eq!([span(50), span(20)], [Some((12, 26)), Some((3, 13))]);
    }

    /// The list shows every session up to half the window's height less the
    /// box's six other rows. A 40-row window caps it at 14 rows, so the box
    /// fills half the window.
    #[test]
    fn layout_caps_the_rows_it_shows() {
        let (modal, inner) = workspace_picker_layout(Rect::new(0, 0, 120, 40), 30)
            .expect("the area hosts the modal");
        assert_eq!(
            (modal.height, workspace_picker_list(inner).height),
            (20, 14)
        );
    }

    #[test]
    fn layout_none_when_too_small_or_empty() {
        assert_eq!(workspace_picker_layout(Rect::new(0, 0, 60, 40), 3), None);
        assert_eq!(workspace_picker_layout(Rect::new(0, 0, 120, 7), 3), None);
        assert_eq!(workspace_picker_layout(Rect::new(0, 0, 120, 40), 0), None);
    }

    #[test]
    fn paging_moves_by_half_the_rendered_rows_and_stops_at_the_ends() {
        let (mut picker, mut workspaces, active) = picker_over(15);
        let area = Rect::new(0, 0, 100, 30);
        render(
            &mut picker,
            &mut workspaces,
            active,
            &mut Buffer::empty(area),
            area,
        );

        let half = picker
            .viewport_rows
            .expect("the render stamped a viewport")
            .div_ceil(2);
        assert!(
            half > 1,
            "a meaningful page needs more than one row: {half}"
        );

        let start = picker.selected();
        picker.page(1);
        assert_eq!(
            picker.selected(),
            start + half,
            "a page down covers half a screen"
        );
        picker.page(-1);
        assert_eq!(picker.selected(), start, "and a page up returns");

        for _ in 0..15 {
            picker.page(1);
        }
        assert_eq!(picker.selected(), 14, "paging past the end stops on it");
        for _ in 0..15 {
            picker.page(-1);
        }
        assert_eq!(picker.selected(), 0, "and past the start stops there");
    }

    #[test]
    fn the_last_of_more_workspaces_than_fit_paints_as_selected() {
        let (mut picker, mut workspaces, active) = picker_over(15);
        while picker.selected() + 1 < picker.entries().len() {
            picker.select_next();
        }
        assert_eq!(picker.selected(), 14, "the last entry is selected");
        let last = picker.entries()[picker.filtered()[14]].basename.clone();

        let area = Rect::new(0, 0, 100, 30);
        let mut buf = Buffer::empty(area);
        let rows = render(&mut picker, &mut workspaces, active, &mut buf, area);
        assert_eq!(rows.len(), 1, "the selection is on screen exactly once");
        let text = row_text(&buf, rows[0]);
        assert!(
            text.contains(&last),
            "and it is the selected entry ({last}) that paints there: {text:?}"
        );
    }

    /// The input starts one column past the prompt, so the seeded name paints
    /// nothing over the longer rename prompt. The input is a real one, since
    /// the null editor of `picker_for` paints no text to overlap.
    /// A query on a sub-session's own name lights that name and not the parent
    /// prefix in front of it.
    #[test]
    fn a_sub_session_lights_its_own_name_past_the_parent_prefix() {
        let (mut workspaces, active) =
            workspaces_over(2, |i| PathBuf::from(format!("/tmp/ws{i:02}")));
        for (id, ws) in workspaces.iter_mut() {
            let sub = id != active;
            ws.uid = WorkspaceUid(if sub { 2 } else { 1 });
            ws.parent = sub.then_some(WorkspaceUid(1));
        }
        let mut picker = picker_for(&workspaces, active);
        picker.refilter("ws01");

        let area = Rect::new(0, 0, 100, 30);
        let mut buf = Buffer::empty(area);
        render_with(
            &match_theme(),
            &mut picker,
            &mut workspaces,
            active,
            &mut buf,
            area,
            &mut ApcScene::new(),
        );

        let label: Vec<char> = "ws00/ws01".chars().collect();
        let (row, col) = (0..area.height)
            .find_map(|y| {
                let text: Vec<char> = row_text(&buf, y).chars().collect();
                let x = text.windows(label.len()).position(|w| w == label)?;
                Some((y, x as u16))
            })
            .expect("the sub-session row reads parent/name");
        let lit: Vec<u16> = (0..area.width)
            .filter(|&x| buf[(x, row)].fg == MATCH_FG)
            .collect();
        assert_eq!(
            lit,
            (col + 5..col + 9).collect::<Vec<_>>(),
            "the match lights `ws01` past the `ws00/` prefix"
        );
    }

    #[test]
    fn the_family_scope_names_its_root_in_the_header() {
        let (mut picker, mut workspaces, active) = picker_over(2);
        picker.toggle_scope();

        let area = Rect::new(0, 0, 100, 30);
        let mut buf = Buffer::empty(area);
        render(&mut picker, &mut workspaces, active, &mut buf, area);

        let painted: Vec<String> = (0..area.height).map(|y| row_text(&buf, y)).collect();
        assert!(
            painted
                .iter()
                .any(|row| row.contains("Sessions \u{00B7} ws00 \u{203A}")),
            "the header names the family by its root:\n{}",
            painted.join("\n")
        );
    }

    /// The header names both scopes, `all` and `family`, and the one the list
    /// shows takes the chip's background: `all` until S-Tab narrows the list
    /// to the active session's family.
    ///
    /// The scene is dead, so the chip's cells carry its background rather than
    /// a panel.
    #[test]
    fn the_header_chip_names_the_scope() {
        let theme = {
            let (config, _) = stoat_config::parse(r##"theme t { ui.chip.bg = "#040506"; }"##);
            Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads")
        };
        let header = |family: bool| {
            let (mut picker, mut workspaces, active) = picker_over(2);
            if family {
                picker.toggle_scope();
            }
            let area = Rect::new(0, 0, 120, 30);
            let mut buf = Buffer::empty(area);
            let mut scene = ApcScene::new();
            scene.set_live(false);
            render_with(
                &theme,
                &mut picker,
                &mut workspaces,
                active,
                &mut buf,
                area,
                &mut scene,
            );

            let (_, inner) = workspace_picker_layout(area, 2).expect("the area hosts the modal");
            let columns = inner.x..inner.x + inner.width;
            let header: String = row_text(&buf, inner.y)
                .chars()
                .skip(inner.x as usize)
                .take(inner.width as usize)
                .collect();
            let words: Vec<&str> = header.split_whitespace().collect();
            let chip: String = columns
                .filter(|&x| buf[(x, inner.y)].bg == Color::Rgb(4, 5, 6))
                .map(|x| buf[(x, inner.y)].symbol())
                .collect();
            (words[words.len() - 2..].join(" "), chip.trim().to_owned())
        };
        assert_eq!(
            [header(false), header(true)],
            [
                ("all family".to_owned(), "all".to_owned()),
                ("all family".to_owned(), "family".to_owned()),
            ],
        );
    }

    #[test]
    fn a_rename_names_itself_in_the_header() {
        let (mut workspaces, active) =
            workspaces_over(3, |i| PathBuf::from(format!("/tmp/ws{i:02}")));
        let executor: Executor = Arc::new(TestScheduler::new()).executor();
        let input = InputView::create(
            &mut workspaces[active],
            executor,
            SubmitTarget::WorkspacePicker,
            "ws01",
            "insert",
        );
        let mut picker = WorkspacePicker::new(&workspaces, active, Vec::new(), input);
        picker.rename_start();

        let area = Rect::new(0, 0, 100, 30);
        let mut buf = Buffer::empty(area);
        render(&mut picker, &mut workspaces, active, &mut buf, area);

        let painted: Vec<String> = (0..area.height).map(|y| row_text(&buf, y)).collect();
        assert!(
            painted
                .iter()
                .any(|row| row.contains("Rename \u{203A} ws01")),
            "the header reads rename, and the name starts past its prompt:\n{}",
            painted.join("\n")
        );
    }

    /// The create row takes the first list row and names the session that
    /// Enter makes. Its counts stay blank, because that session does not exist
    /// yet.
    #[test]
    fn a_query_with_no_row_paints_a_create_row_in_its_place() {
        let (buf, inner, rows) = painted_with_query("notes");
        assert_eq!(
            selected_words(&buf, inner, &rows),
            [["+", "notes", "/tmp/ws00"]],
            "one selected row names the query and the active root"
        );
    }

    #[test]
    fn a_query_with_a_row_paints_no_create_row() {
        let (buf, inner, rows) = painted_with_query("ws01");

        let selected: Vec<Vec<String>> = selected_words(&buf, inner, &rows)
            .into_iter()
            .map(|words| words.into_iter().take(2).collect())
            .collect();
        assert_eq!(
            selected,
            [["ws01", "/tmp/ws01"]],
            "the selection rides the matching row"
        );
        assert!(
            (inner.y..inner.y + inner.height).all(|y| buf[(inner.x + 1, y)].symbol() != "+"),
            "no row paints the create marker"
        );
        assert_eq!(
            header_text(&buf, inner)
                .split_whitespace()
                .collect::<Vec<_>>(),
            ["name", "path", "buf", "run", "edit"],
            "the header labels every column"
        );
    }

    /// Enter on an empty query with no row closes the picker and creates
    /// nothing, so an empty list offers no create row.
    #[test]
    fn an_empty_query_over_no_row_paints_no_create_row() {
        let (mut workspaces, active) =
            workspaces_over(2, |i| PathBuf::from(format!("/tmp/ws{i:02}")));
        for (uid, ws) in (1..).zip(workspaces.values_mut()) {
            ws.uid = WorkspaceUid(uid);
        }
        let mut picker = picker_for(&workspaces, active);
        picker.omit_active();
        picker.toggle_scope();
        assert!(
            picker.filtered().is_empty(),
            "the active family has no row left"
        );

        let area = Rect::new(0, 0, 100, 30);
        let mut buf = Buffer::empty(area);
        assert_eq!(
            render(&mut picker, &mut workspaces, active, &mut buf, area),
            Vec::<u16>::new(),
            "no row paints as selected"
        );
    }

    /// The picker over three workspaces with `query` typed into a real input
    /// and ranked, painted, alongside the modal's inner rect and the rows its
    /// selected-row boxes cover.
    fn painted_with_query(query: &str) -> (Buffer, Rect, Vec<u16>) {
        painted_with(query, |_| {})
    }

    /// [`painted_with_query`] with `adjust` run on the picker as it opens,
    /// before the query ranks.
    fn painted_with(
        query: &str,
        adjust: impl FnOnce(&mut WorkspacePicker),
    ) -> (Buffer, Rect, Vec<u16>) {
        let (mut picker, mut workspaces, active) = picker_with(query, adjust);
        let area = Rect::new(0, 0, 100, 30);
        let mut buf = Buffer::empty(area);
        let rows = render(&mut picker, &mut workspaces, active, &mut buf, area);
        let (_, inner) = workspace_picker_layout(area, picker.entries().len())
            .expect("the area hosts the modal");
        (buf, inner, rows)
    }

    /// The picker over three workspaces with `query` typed into a real input
    /// and ranked, after `adjust` runs on the picker as it opens.
    fn picker_with(
        query: &str,
        adjust: impl FnOnce(&mut WorkspacePicker),
    ) -> (
        WorkspacePicker,
        SlotMap<WorkspaceId, Workspace>,
        WorkspaceId,
    ) {
        let (mut workspaces, active) =
            workspaces_over(3, |i| PathBuf::from(format!("/tmp/ws{i:02}")));
        let executor: Executor = Arc::new(TestScheduler::new()).executor();
        let input = InputView::create(
            &mut workspaces[active],
            executor,
            SubmitTarget::WorkspacePicker,
            query,
            "insert",
        );
        let mut picker = WorkspacePicker::new(&workspaces, active, Vec::new(), input);
        adjust(&mut picker);
        picker.refilter(query);
        (picker, workspaces, active)
    }

    /// The column header row's text inside the modal's border.
    fn header_text(buf: &Buffer, inner: Rect) -> String {
        row_text(buf, inner.y + HEADER_ROWS - 1)
            .chars()
            .skip(inner.x as usize)
            .take(inner.width as usize)
            .collect()
    }

    /// The key line's text inside the modal's border, on the inner rect's last
    /// row.
    fn key_line_text(buf: &Buffer, inner: Rect) -> String {
        row_text(buf, inner.y + inner.height - 1)
            .chars()
            .skip(inner.x as usize)
            .take(inner.width as usize)
            .collect()
    }

    /// The create row's key line names both keys and the family a sub-session
    /// joins, with no legend, and the column header row stays blank.
    #[test]
    fn a_create_row_hints_both_keys_in_the_key_line() {
        let (buf, inner, _) = painted_with_query("notes");
        assert_eq!(
            [header_text(&buf, inner), key_line_text(&buf, inner)]
                .map(|text| text.trim().to_owned()),
            [
                String::new(),
                "Enter new session  Alt-Enter new sub-session of ws00".to_owned(),
            ],
        );
    }

    /// A create that leaves the fresh launch workspace makes a root session on
    /// either key, so the key line names Enter alone.
    #[test]
    fn a_create_row_from_a_fresh_launch_hints_enter_alone() {
        let (buf, inner, _) = painted_with("notes", WorkspacePicker::omit_active);
        assert_eq!(key_line_text(&buf, inner).trim(), "Enter new session");
    }

    /// The create row's `+` reads in the added color, bold.
    #[test]
    fn a_create_row_marks_its_plus_in_the_added_color() {
        let (mut picker, mut workspaces, active) = picker_with("notes", |_| {});
        let (buf, _, inner) = painted(&mut picker, &mut workspaces, active, false);
        let plus = &buf[(inner.x + 1, workspace_picker_list(inner).y)];
        assert_eq!(
            (plus.symbol(), plus.fg, plus.modifier),
            ("+", ADDED, Modifier::BOLD),
        );
    }

    /// Under the plate the column header row ends in a hairline in
    /// `ui.divider` along its bottom edge, across the inner rect. The cell look
    /// draws none.
    #[test]
    fn under_the_plate_the_column_header_rules_its_bottom_edge() {
        let theme = {
            let src = r##"theme t {
                ui.surface.ground.bg = "#010101";
                ui.background.bg = "#020202";
                ui.divider.fg = "#030303";
            }"##;
            let (config, _) = stoat_config::parse(src);
            Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads")
        };
        let edge_rules = |nudges: bool| {
            let (mut picker, mut workspaces, active) = picker_over(3);
            let area = Rect::new(0, 0, 120, 30);
            let mut buf = Buffer::empty(area);
            let mut scene = ApcScene::new();
            scene.set_nudge_protocol(nudges);
            render_with(
                &theme,
                &mut picker,
                &mut workspaces,
                active,
                &mut buf,
                area,
                &mut scene,
            );
            let (_, inner) = workspace_picker_layout(area, picker.entries().len())
                .expect("the area hosts the modal");
            let edge = i16::try_from(inner.y + HEADER_ROWS - 1).expect("a row on screen") * 16 + 15;
            let rules: Vec<(i16, u16, [u8; 3])> = command::decode_stream(scene.bytes())
                .into_iter()
                .filter_map(|cmd| match cmd {
                    Command::Bar(bar) if bar.y == edge => Some((bar.x, bar.width, bar.color)),
                    _ => None,
                })
                .collect();
            (inner, rules)
        };
        let ((inner, plate), (_, cells)) = (edge_rules(true), edge_rules(false));
        assert_eq!(
            (plate, cells),
            (
                vec![(inner.x as i16 * 16, inner.width * 16, [3, 3, 3])],
                Vec::new()
            ),
        );
    }

    /// The words of each of `rows` inside the modal's border, top first.
    fn selected_words(buf: &Buffer, inner: Rect, rows: &[u16]) -> Vec<Vec<String>> {
        rows.iter()
            .map(|&row| {
                row_text(buf, row)
                    .chars()
                    .skip(inner.x as usize)
                    .take(inner.width as usize)
                    .collect::<String>()
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect()
            })
            .collect()
    }

    /// Picking a remote row leaves this machine, so the host it goes to leads
    /// the row's root in the path column.
    #[test]
    fn a_remote_row_carries_its_host_into_the_path_column() {
        let (mut workspaces, active) =
            workspaces_over(2, |i| PathBuf::from(format!("/tmp/ws{i:02}")));
        let remote = workspaces.keys().find(|id| *id != active).unwrap();
        workspaces[remote].remote = Some(RemoteTarget {
            transport: Transport::Ssh,
            host: "box".to_owned(),
            args: Vec::new(),
        });
        let mut picker = picker_for(&workspaces, active);

        let area = Rect::new(0, 0, 100, 30);
        let mut buf = Buffer::empty(area);
        render(&mut picker, &mut workspaces, active, &mut buf, area);

        let painted: Vec<String> = (0..area.height).map(|r| row_text(&buf, r)).collect();
        assert!(
            painted.iter().any(|line| line.contains("box:/tmp/ws01")),
            "the remote row reads host:root: {painted:?}",
        );
    }

    /// Sessions of one repository share a root, and their generated names do
    /// not say where they live, so each row still paints the root.
    #[test]
    fn rows_that_share_a_root_each_paint_it() {
        let (mut workspaces, active) = workspaces_over(2, |_| PathBuf::from("/tmp/same"));
        let mut picker = picker_for(&workspaces, active);

        let area = Rect::new(0, 0, 100, 30);
        let mut buf = Buffer::empty(area);
        render(&mut picker, &mut workspaces, active, &mut buf, area);

        let (_, inner) = workspace_picker_layout(area, 2).expect("the area hosts the modal");
        assert_eq!(
            header_text(&buf, inner)
                .split_whitespace()
                .collect::<Vec<_>>(),
            ["name", "path", "buf", "run", "edit"],
            "the header labels every column",
        );

        let painted: Vec<String> = (0..area.height).map(|r| row_text(&buf, r)).collect();
        assert_eq!(
            painted
                .iter()
                .filter(|line| line.contains("/tmp/same"))
                .count(),
            2,
            "each row paints the shared root: {painted:?}",
        );
    }

    /// A root wider than its column breaks after a `/` onto rows under the
    /// Wrap Mark in its color in the path column, so no ellipsis stands in for
    /// any of it. The selected session's box covers every line, and the half
    /// page counts the one session the list shows whole rather than its rows.
    #[test]
    fn a_root_wider_than_its_column_wraps_under_the_wrap_mark() {
        let (mut workspaces, active) = workspaces_over(1, |_| long_root());
        let mut picker = picker_for(&workspaces, active);
        let (buf, panels) = wrapped_paint(&mut picker, &mut workspaces, active);

        let area = buf.area;
        let rows = session_rows(&picker, area);
        let (_, inner) = workspace_picker_layout(area, rows).expect("the area hosts the modal");
        let (path_x, path_w) = path_column(inner);
        let first = (0..area.height)
            .find(|&y| row_text(&buf, y).contains("ws00"))
            .expect("the name column paints ws00");
        let column = |y: u16| {
            let text: String = (path_x..path_x + path_w)
                .map(|x| buf[(x, y)].symbol())
                .collect();
            text.trim_end().to_string()
        };
        let ellipses = buf
            .content()
            .iter()
            .filter(|cell| cell.symbol() == "\u{2026}")
            .count();

        assert_eq!(
            (
                (first..first + 4).map(column).collect::<Vec<_>>(),
                ellipses,
                buf[(path_x + 2, first + 1)].fg,
                panels,
                picker.viewport_rows,
            ),
            (
                vec![
                    "/tmp/segment-0/segment-1/".to_string(),
                    format!("  {WRAP_MARK} segment-2/segment-3/"),
                    format!("  {WRAP_MARK} segment-4/segment-5/"),
                    format!("  {WRAP_MARK} segment-6/segment-7/leaf"),
                ],
                0,
                WRAP_FG,
                vec![(first, 4)],
                Some(1),
            ),
        );
    }

    /// The create row's root wraps under the Wrap Mark as a session's does,
    /// and its box covers the lines the list has for it, a list as tall as the
    /// three sessions' rows.
    #[test]
    fn a_create_row_wraps_its_root_on_the_rows_the_list_has() {
        let (mut picker, mut workspaces, active) = picker_with("notes", |_| {});
        workspaces[active].git_root = long_root();
        let (buf, panels) = wrapped_paint(&mut picker, &mut workspaces, active);

        let area = buf.area;
        let rows = session_rows(&picker, area);
        let (_, inner) = workspace_picker_layout(area, rows).expect("the area hosts the modal");
        let list = workspace_picker_list(inner);
        let (path_x, path_w) = path_column(inner);
        let column = |y: u16| {
            let text: String = (path_x..path_x + path_w)
                .map(|x| buf[(x, y)].symbol())
                .collect();
            text.trim_end().to_string()
        };

        assert_eq!(
            (
                (list.y..list.bottom()).map(column).collect::<Vec<_>>(),
                buf[(path_x + 2, list.y + 1)].fg,
                panels,
            ),
            (
                vec![
                    "/tmp/segment-0/segment-1/".to_string(),
                    format!("  {WRAP_MARK} segment-2/segment-3/"),
                    format!("  {WRAP_MARK} segment-4/segment-5/"),
                ],
                WRAP_FG,
                vec![(list.y, 3)],
            ),
        );
    }

    /// A session the list's bottom cuts paints only the lines the list has,
    /// and no session under it paints, so nothing lands under the box. The
    /// rows of each session the list shows are its own, with nothing left of
    /// what the cells held before, and every line of an unselected session
    /// takes its row's style.
    #[test]
    fn a_session_cut_by_the_list_paints_nothing_under_the_box() {
        let (mut workspaces, active) = workspaces_over(4, |_| long_root());
        let mut picker = picker_for(&workspaces, active);
        let area = Rect::new(0, 0, 100, 30);
        let mut buf = Buffer::empty(area);
        for cell in &mut buf.content {
            cell.set_char('x');
        }
        let (config, _) = stoat_config::parse(r##"theme t { ui.prompt.bg = "#444444"; }"##);
        let theme = Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads");
        let mut scene = ApcScene::new();
        render_with(
            &theme,
            &mut picker,
            &mut workspaces,
            active,
            &mut buf,
            area,
            &mut scene,
        );

        let rows = session_rows(&picker, area);
        let (modal, inner) = workspace_picker_layout(area, rows).expect("the area hosts the modal");
        let list = workspace_picker_list(inner);
        let text = |rows: Range<u16>| rows.map(|y| row_text(&buf, y)).collect::<String>();
        let inside: String = (list.y..list.bottom())
            .map(|y| {
                (inner.x..inner.right())
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect();

        assert_eq!(
            (
                text(modal.bottom()..area.height),
                text(0..area.height).contains("ws03"),
                inside.contains('x'),
                (list.y..list.y + 4)
                    .map(|y| buf[(inner.x, y)].bg)
                    .collect::<Vec<_>>(),
            ),
            (
                "x".repeat(usize::from(area.width * (area.height - modal.bottom()))),
                false,
                false,
                vec![Color::Rgb(0x44, 0x44, 0x44); 4],
            ),
        );
    }

    /// The path column stands past the status mark, the name, and their gaps,
    /// and ends two cells short of the counts at the row's right end.
    #[test]
    fn the_path_column_lies_between_the_name_and_the_counts() {
        assert_eq!(path_column(Rect::new(1, 0, 78, 1)), (30, 30));
    }

    /// A session whose root wraps takes a row of the box for each line of it,
    /// so the list grows by its later lines and the next session starts under
    /// them.
    #[test]
    fn a_wrapped_session_takes_its_rows_from_the_box() {
        let (mut workspaces, active) = workspaces_over(2, |i| match i {
            0 => long_root(),
            _ => PathBuf::from("/tmp/ws01"),
        });
        let mut picker = picker_for(&workspaces, active);

        let area = Rect::new(0, 0, 100, 30);
        let mut buf = Buffer::empty(area);
        render(&mut picker, &mut workspaces, active, &mut buf, area);

        let rows = session_rows(&picker, area);
        let (_, inner) = workspace_picker_layout(area, rows).expect("the area hosts the modal");
        let row_of = |name: &str| (0..area.height).find(|&y| row_text(&buf, y).contains(name));
        let gap = row_of("ws00")
            .zip(row_of("ws01"))
            .map(|(first, second)| second - first);

        assert_eq!(
            (rows, workspace_picker_list(inner).height, gap),
            (5, 5, Some(4)),
        );
    }

    /// A root of eight segments and a leaf, too long for the path column of
    /// the box at 100 columns.
    fn long_root() -> PathBuf {
        (0..8)
            .fold(PathBuf::from("/tmp"), |root, n| {
                root.join(format!("segment-{n}"))
            })
            .join("leaf")
    }

    /// The foreground [`wrapped_paint`]'s theme gives the Wrap Mark.
    const WRAP_FG: Color = Color::Rgb(0x33, 0x33, 0x33);

    /// Paint `picker` at 100 by 30 in a live scene under a theme that colors
    /// the selection and the Wrap Mark, and return the buffer and the top and
    /// height of each selected box.
    fn wrapped_paint(
        picker: &mut WorkspacePicker,
        workspaces: &mut SlotMap<WorkspaceId, Workspace>,
        active: WorkspaceId,
    ) -> (Buffer, Vec<(u16, u16)>) {
        let (config, _) = stoat_config::parse(
            r##"theme t {
                ui.selection.bg = "#ff0000";
                ui.virtual.wrap.fg = "#333333";
            }"##,
        );
        let theme = Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads");
        let area = Rect::new(0, 0, 100, 30);
        let mut buf = Buffer::empty(area);
        let mut scene = ApcScene::new();
        render_with(
            &theme, picker, workspaces, active, &mut buf, area, &mut scene,
        );
        let panels = command::decode_stream(scene.bytes())
            .into_iter()
            .filter_map(|cmd| match cmd {
                Command::Panel(panel) if panel.fill == style_rgb(Some(SELECTION_BG)) => {
                    Some((panel.top, panel.height))
                },
                _ => None,
            })
            .collect();
        (buf, panels)
    }

    /// The foregrounds [`parts_theme`] gives the parts of a row.
    const ACTIVE: Color = Color::Rgb(0, 0, 1);
    const DIM: Color = Color::Rgb(0, 0, 2);
    const MUTED: Color = Color::Rgb(0, 0, 4);
    const DISABLED: Color = Color::Rgb(0, 0, 5);
    const RUN: Color = Color::Rgb(0, 0, 6);
    const PROMPT: Color = Color::Rgb(0, 0, 7);
    const SELECTED: Color = Color::Rgb(0, 0, 8);
    const KEY: Color = Color::Rgb(0, 0, 9);
    const ADDED: Color = Color::Rgb(0, 0, 10);

    fn parts_theme() -> Theme {
        let src = r##"theme t {
            ui.toggle.active.fg = "#000001";
            ui.text.dim.fg = "#000002";
            ui.surface.overlay.fg = "#000003";
            ui.text.muted.fg = "#000004";
            ui.text.disabled.fg = "#000005";
            ui.statusline.run.fg = "#000006";
            ui.prompt.fg = "#000007";
            ui.selection.fg = "#000008";
            ui.key_label.fg = "#000009";
            diff.added.fg = "#00000a";
        }"##;
        let (config, _) = stoat_config::parse(src);
        Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads")
    }

    /// `picker` painted at 120 by 30 with [`parts_theme`] under a scene that is
    /// `live` or not, alongside that scene and the modal's inner rect.
    fn painted(
        picker: &mut WorkspacePicker,
        workspaces: &mut SlotMap<WorkspaceId, Workspace>,
        active: WorkspaceId,
        live: bool,
    ) -> (Buffer, ApcScene, Rect) {
        let area = Rect::new(0, 0, 120, 30);
        let mut buf = Buffer::empty(area);
        let mut scene = ApcScene::new();
        scene.set_live(live);
        let theme = parts_theme();
        render_with(
            &theme, picker, workspaces, active, &mut buf, area, &mut scene,
        );

        let (_, inner) = workspace_picker_layout(area, picker.entries().len())
            .expect("the area hosts the modal");
        (buf, scene, inner)
    }

    /// The picker over the active session, an open one, and a saved one, top
    /// to bottom, [`painted`] under a scene that is `live` or not.
    fn painted_statuses(live: bool) -> (Buffer, ApcScene, Rect) {
        let (mut workspaces, active) =
            workspaces_over(2, |i| PathBuf::from(format!("/tmp/ws{i:02}")));
        let saved = RegistryEntry {
            meta: WorkspaceMeta {
                uid: WorkspaceUid(9),
                name: "ws02".to_owned(),
                git_root: PathBuf::from("/tmp/ws02"),
                buffer_count: 1,
                remote_host: None,
                parent: None,
            },
            state_path: PathBuf::from("/tmp/ws02.ron"),
            mtime: UNIX_EPOCH,
        };
        let mut picker = WorkspacePicker::new(&workspaces, active, vec![saved], null_input());
        painted(&mut picker, &mut workspaces, active, live)
    }

    /// Each row marks its status with a round dot at the small type scale in
    /// its marker cell. The active and open rows take a filled dot in their
    /// colors, and a saved row takes a ring in the disabled color.
    ///
    /// Under test every type role scales to a whole cell, so the dot fills its
    /// cell from the left edge.
    #[test]
    fn each_status_marks_its_row_with_a_dot_in_its_color() {
        let (_, mut scene, inner) = painted_statuses(true);
        let dots: Vec<(i16, i16, u16, String, Color)> = command::decode_stream(scene.buffer())
            .into_iter()
            .filter_map(|cmd| match cmd {
                Command::TextRun(TextRunCommand {
                    col,
                    row,
                    scale,
                    color: [r, g, b],
                    text,
                    ..
                }) if ["\u{25cf}", "\u{25cb}"].contains(&text.as_str()) => {
                    Some((col, row, scale, text, Color::Rgb(r, g, b)))
                },
                _ => None,
            })
            .collect();

        let small = parts_theme().type_scale(TypeRole::Small);
        let sixteenths = |cell: u16| cell as i16 * 16;
        let dot = |row: u16, text: &str, color: Color| {
            let y = sixteenths(inner.y + HEADER_ROWS + row);
            (sixteenths(inner.x + 1), y, small, text.to_owned(), color)
        };
        assert_eq!(
            dots,
            [
                dot(0, "\u{25cf}", ACTIVE),
                dot(1, "\u{25cf}", DIM),
                dot(2, "\u{25cb}", DISABLED)
            ],
            "the active, open, and saved rows each carry one dot"
        );
    }

    /// A scene that is not live draws no dots, so a row marks its status with
    /// a glyph, which an open session leaves blank.
    #[test]
    fn without_a_live_scene_each_status_marks_its_row_with_a_glyph() {
        let (buf, _, inner) = painted_statuses(false);
        let marks: Vec<&str> = (0..3)
            .map(|row| buf[(inner.x + 1, inner.y + HEADER_ROWS + row)].symbol())
            .collect();
        assert_eq!(marks, ["*", " ", "\u{00b7}"]);
    }

    /// The key line lists the bound keys on the inner rect's last row, then
    /// ends with a legend of the three status marks, each the shape its rows
    /// draw. At the S width the legend keeps its place, so the first three
    /// keys fit beside it and the rest drop.
    #[test]
    fn the_footer_ends_with_the_status_legend() {
        let (buf, _, inner) = painted_statuses(true);
        let row = inner.y + inner.height - 1;
        let text: String = row_text(&buf, row)
            .chars()
            .skip(inner.x as usize)
            .take(inner.width as usize)
            .collect();
        assert_eq!(
            text.trim_end(),
            format!(
                " Enter switch  A-Enter sub-session  C-r rename{}\u{25cf} active  \u{25cf} open  \
                 \u{25cb} saved",
                " ".repeat(6)
            )
        );

        let dots: Vec<Color> = (inner.x..inner.x + inner.width)
            .filter(|&x| ["\u{25cf}", "\u{25cb}"].contains(&buf[(x, row)].symbol()))
            .map(|x| buf[(x, row)].fg)
            .collect();
        assert_eq!(
            dots,
            [ACTIVE, DIM, DISABLED],
            "each legend mark takes its status color"
        );
    }

    /// A sub-session's parent prefix paints muted with a disabled slash. A
    /// host and a live run count paint in the run color, a zero run count
    /// disabled, and the edit count dim.
    #[test]
    fn a_row_paints_each_part_in_its_own_color() {
        let (mut workspaces, root) =
            workspaces_over(2, |i| PathBuf::from(format!("/tmp/ws{i:02}")));
        let sub = workspaces.keys().find(|&id| id != root).unwrap();
        workspaces[root].uid = WorkspaceUid(1);
        workspaces[sub].uid = WorkspaceUid(2);
        workspaces[sub].parent = Some(WorkspaceUid(1));
        workspaces[sub].remote = Some(RemoteTarget {
            transport: Transport::Ssh,
            host: "box".to_owned(),
            args: Vec::new(),
        });
        let executor: Executor = Arc::new(TestScheduler::new()).executor();
        let run = RunState::new(&mut workspaces[sub], executor);
        workspaces[sub].runs.insert(run);

        let mut picker = picker_for(&workspaces, sub);
        let (buf, _, inner) = painted(&mut picker, &mut workspaces, sub, true);

        let top = inner.y + HEADER_ROWS;
        assert_eq!(
            [pieces(&buf, inner, top), pieces(&buf, inner, top + 1)],
            [
                owned(&[
                    ("ws00", MUTED),
                    ("/", DISABLED),
                    ("ws01", PROMPT),
                    ("box:", RUN),
                    ("/tmp/ws01", PROMPT),
                    ("2", PROMPT),
                    ("1", RUN),
                    ("2", DIM),
                ]),
                owned(&[
                    ("ws00", SELECTED),
                    ("/tmp/ws00", SELECTED),
                    ("1", SELECTED),
                    ("0", DISABLED),
                    ("1", DIM),
                ]),
            ],
            "the active sub-session row, then the selected root row"
        );
    }

    #[test]
    fn a_create_row_hints_each_key_in_the_key_color() {
        let (mut picker, mut workspaces, active) = picker_with("notes", |_| {});
        let (buf, _, inner) = painted(&mut picker, &mut workspaces, active, true);
        assert_eq!(
            pieces(&buf, inner, inner.y + inner.height - 1),
            owned(&[
                ("Enter", KEY),
                ("new", MUTED),
                ("session", MUTED),
                ("Alt-Enter", KEY),
                ("new", MUTED),
                ("sub-session", MUTED),
                ("of", MUTED),
                ("ws00", MUTED),
            ])
        );
    }

    /// `expected` as owned text, to compare with what [`pieces`] reads.
    fn owned(expected: &[(&str, Color)]) -> Vec<(String, Color)> {
        expected
            .iter()
            .map(|&(text, fg)| (text.to_owned(), fg))
            .collect()
    }

    /// The text of `row` inside the modal's border past the selection bar, cut
    /// at every space and every change of foreground, each piece with its
    /// foreground.
    fn pieces(buf: &Buffer, inner: Rect, row: u16) -> Vec<(String, Color)> {
        let mut pieces: Vec<(String, Color)> = Vec::new();
        let mut joined = false;
        for x in inner.x + 1..inner.x + inner.width {
            let cell = &buf[(x, row)];
            if cell.symbol() == " " {
                joined = false;
                continue;
            }
            match pieces.last_mut() {
                Some((text, fg)) if joined && *fg == cell.fg => text.push_str(cell.symbol()),
                _ => pieces.push((cell.symbol().to_owned(), cell.fg)),
            }
            joined = true;
        }
        pieces
    }
}
