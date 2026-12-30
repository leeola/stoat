use crate::render::{
    FrameCtx,
    paint::{render_empty_num, render_side_num, render_side_text},
    picker::{PathStyles, WRAP_INDENT},
    text::{char_width, truncate_to_cols, write_str, write_str_clipped},
};
use ratatui::{buffer::Buffer, layout::Rect, style::Style};
use std::path::Path;
use stoat_state::{
    host::ConflictedFile,
    pane::Pane,
    rebase::{ActiveRebase, ConflictResolution, RebasePause},
    review::ReviewSide,
    theme::Theme,
};

/// Rows the header takes above the file list. It carries the commit being
/// picked, the key legend, and a blank line under them.
const HEADER_ROWS: u16 = 3;

/// Columns the right pane keeps, which caps how wide the file list grows.
const MIN_DETAIL_COLUMNS: u16 = 20;

/// Rows the conflicted-file list occupies within an overlay pane, or `None`
/// when the pane is too small to paint one.
///
/// Shared by the renderer and the pointer, so a clicked row is the row drawn
/// under the pointer.
pub fn conflict_list_rect(pane_area: Rect) -> Option<Rect> {
    let inner = pane_area;
    if inner.width < 20 || inner.height < 4 {
        return None;
    }
    let width = conflict_list_width(inner.width);
    Some(Rect::new(
        inner.x,
        inner.y + HEADER_ROWS,
        width,
        inner.height.saturating_sub(HEADER_ROWS),
    ))
}

/// Columns the file list takes out of `total`, a third of the pane held
/// between its own floor and what the right pane needs.
fn conflict_list_width(total: u16) -> u16 {
    (total / 3)
        .max(MIN_DETAIL_COLUMNS)
        .min(total.saturating_sub(MIN_DETAIL_COLUMNS))
}

/// The index of the file in `files` whose row holds screen row `row` of the
/// conflict list over `pane_area`, or [`None`] off the list and past its last
/// line.
///
/// A file's row takes a line for each line its path wraps onto, as the list
/// paints it, so a press on any of those lines lands on the file.
pub fn conflict_row_at(
    pane_area: Rect,
    files: &[ConflictedFile],
    workspace_root: &Path,
    row: u16,
) -> Option<usize> {
    let list = conflict_list_rect(pane_area)?;
    if !(list.y..list.bottom()).contains(&row) {
        return None;
    }

    let (mut label, mut starts) = (String::new(), Vec::new());
    let mut top = list.y;
    for (index, file) in files.iter().enumerate() {
        file_starts(
            &file.path,
            workspace_root,
            list.width,
            &mut label,
            &mut starts,
        );
        top = top.saturating_add(u16::try_from(starts.len()).unwrap_or(u16::MAX));
        if row < top {
            return Some(index);
        }
    }
    None
}

pub(crate) fn render_conflict(
    pane: &Pane,
    active: &ActiveRebase,
    frame: FrameCtx<'_>,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) {
    let theme = frame.theme;
    let workspace_root = frame.workspace_root;
    let inner = pane.area;
    let Some(list_area) = conflict_list_rect(pane.area) else {
        return;
    };

    let Some(pause) = active.pause.as_ref() else {
        return;
    };
    let RebasePause::Conflict {
        source_sha,
        files,
        selected,
        resolutions,
        merge_rows,
    } = pause
    else {
        return;
    };
    let selected = *selected;

    let left_w = list_area.width;
    let sep_x = inner.x + left_w;
    let right_x = sep_x + 1;
    let right_w = inner.width.saturating_sub(left_w + 1);

    use stoat_state::theme::scope as s;
    let dim = theme.get(s::UI_TEXT_MUTED);
    let header_style = theme.get(s::VCS_CONFLICT_HEADER);
    let ours_style = theme.get(s::VCS_CONFLICT_OURS);
    let theirs_style = theme.get(s::VCS_CONFLICT_THEIRS);
    let file_style = theme.get(s::UI_TEXT);

    crate::render::chrome::vline(buf, sep_x, inner.y, inner.height, dim, scene);

    let short = source_sha.chars().take(7).collect::<String>();
    write_str(
        buf,
        inner.x,
        inner.y,
        &truncate_to_cols(&format!("conflict picking {short}"), inner.width as usize),
        header_style,
    );
    write_str(
        buf,
        inner.x,
        inner.y + 1,
        &truncate_to_cols(
            "o take ours  t take theirs  s skip entry  Enter commit  a abort",
            inner.width as usize,
        ),
        dim,
    );

    render_conflict_files(pause, workspace_root, theme, list_area, buf, scene);

    if let Some(file) = files.get(selected) {
        let mut y = inner.y + 3;
        let max_y = inner.y + inner.height;
        let max_w = right_w as usize;
        // One buffer for every number this loop paints, rather than one per row.
        let mut num_text = String::new();

        let draw_line = |y: &mut u16, text: &str, style: Style, buf: &mut Buffer| {
            if *y >= max_y {
                return;
            }
            write_str(buf, right_x, *y, &truncate_to_cols(text, max_w), style);
            *y += 1;
        };

        let header = match resolutions.get(&file.path).copied() {
            Some(ConflictResolution::TakeOurs) => ("will take OURS", ours_style),
            Some(ConflictResolution::TakeTheirs) => ("will take THEIRS", theirs_style),
            Some(ConflictResolution::SkipEntry) => ("entry skipped", dim),
            None => ("unresolved (defaults to theirs)", dim),
        };
        draw_line(&mut y, header.0, header.1, buf);
        y += 1;

        let col_w = right_w / 3;
        let ours_x = right_x;
        let base_x = right_x + col_w;
        let theirs_x = right_x + 2 * col_w;
        let text_cols = (col_w as usize).saturating_sub(6);

        if y < max_y {
            write_str(buf, ours_x, y, "ours", ours_style);
            write_str_clipped(buf, base_x, y, "ancestor", dim, theirs_x - 1);
            write_str(buf, theirs_x, y, "theirs", theirs_style);
            y += 1;
        }

        // Aligned where the selection moved, so the paint only reads. Every
        // path that sets a selection fills its slot, so an empty one means the
        // file index no longer names a file.
        let Some(rows) = merge_rows.get(selected).and_then(Option::as_ref) else {
            return;
        };
        for row in rows {
            if y >= max_y {
                break;
            }
            // A conflict row (both sides changed the ancestor line) tints with
            // the conflict header so the divergence stands out across columns.
            let base_style = if row.conflict {
                header_style
            } else {
                file_style
            };
            paint_merge_side(
                buf,
                &mut num_text,
                ours_x,
                y,
                row.ours.as_ref(),
                text_cols,
                base_style,
                ours_style,
                dim,
            );
            paint_merge_side(
                buf,
                &mut num_text,
                base_x,
                y,
                row.base.as_ref(),
                text_cols,
                base_style,
                base_style,
                dim,
            );
            paint_merge_side(
                buf,
                &mut num_text,
                theirs_x,
                y,
                row.theirs.as_ref(),
                text_cols,
                base_style,
                theirs_style,
                dim,
            );
            y += 1;
        }
    }
}

/// Paint the conflicted files of `pause` into `list`, a row a file from its top
/// down to its bottom, with the selected file's row filled.
///
/// A row reads the file's resolution marker and its path. A path too long for
/// the list breaks after a `/` onto later lines under the Wrap Mark, and the
/// marker stays on its first line. The fill and the selection bar cover every
/// line of the selected row.
fn render_conflict_files(
    pause: &RebasePause,
    workspace_root: &Path,
    theme: &Theme,
    list: Rect,
    buf: &mut Buffer,
    scene: &mut stoat_widgets::ApcScene,
) {
    use stoat_state::theme::scope as s;
    let RebasePause::Conflict {
        files,
        selected,
        resolutions,
        ..
    } = pause
    else {
        return;
    };
    let dim = theme.get(s::UI_TEXT_MUTED);
    let sel_style = theme.list_selected(s::UI_SELECTION_REVERSED);
    let ours_style = theme.get(s::VCS_CONFLICT_OURS);
    let theirs_style = theme.get(s::VCS_CONFLICT_THEIRS);
    let file_style = theme.get(s::UI_TEXT);
    let wrap_mark = Style {
        fg: crate::render::editor::wrap_mark_style(theme).fg,
        ..Style::default()
    };

    let (mut label, mut starts) = (String::new(), Vec::new());
    let mut y = list.y;
    for (i, file) in files.iter().enumerate() {
        if y >= list.bottom() {
            break;
        }
        file_starts(
            &file.path,
            workspace_root,
            list.width,
            &mut label,
            &mut starts,
        );
        let lines = u16::try_from(starts.len()).unwrap_or(u16::MAX);
        let is_selected = i == *selected;
        let row_style = if is_selected { sel_style } else { file_style };
        if is_selected {
            for row in y..y.saturating_add(lines).min(list.bottom()) {
                for x in list.x..list.right() {
                    buf[(x, row)].set_style(sel_style);
                }
                crate::render::chrome::selection_bar(list.x, row, theme, buf, scene);
            }
        }

        let resolution = resolutions.get(&file.path).copied();
        let marker = match resolution {
            Some(ConflictResolution::TakeOurs) => 'O',
            Some(ConflictResolution::TakeTheirs) => 'T',
            Some(ConflictResolution::SkipEntry) => 'S',
            None => '?',
        };
        let marker_style = match resolution {
            Some(ConflictResolution::TakeOurs) => ours_style,
            Some(ConflictResolution::TakeTheirs) => theirs_style,
            _ => dim,
        };
        let marker_style = if is_selected { sel_style } else { marker_style };
        write_str(buf, list.x, y, &format!("{marker} "), marker_style);

        let styles = PathStyles {
            head: row_style,
            tail: row_style,
            mark: row_style.patch(wrap_mark),
        };
        let at = (list.x + 2, y);
        crate::render::picker::write_path_lines(buf, at, list.bottom(), &label, 0, &starts, styles);
        y = y.saturating_add(lines);
    }
}

/// Write `path`, as the conflict list shows it under `workspace_root`, into
/// `label`, and into `starts` the char each of its lines starts at in a list
/// `list_width` cells wide.
///
/// The first line holds the list's width less the marker's two cells, and a
/// later line [`WRAP_INDENT`] cells fewer, as
/// [`label_lines`](crate::render::picker::label_lines) breaks a path. A list too
/// narrow to hold a later line shows no path, so its row keeps one line and
/// nothing paints past the list onto the separator.
fn file_starts(
    path: &Path,
    workspace_root: &Path,
    list_width: u16,
    label: &mut String,
    starts: &mut Vec<usize>,
) {
    let room = list_width.saturating_sub(2);
    label.clear();
    if room > WRAP_INDENT {
        label.push_str(&stoat_state::paths::display_relative(path, workspace_root));
    }
    crate::render::picker::label_lines(label, true, usize::from(room), char_width, starts);
}

/// Paint one column of a merge row. A present side renders a muted line number
/// and its text with change spans highlighted. An absent side renders a
/// placeholder gutter, which happens for a deletion or a one-sided insertion the
/// other column carries.
#[allow(clippy::too_many_arguments)]
fn paint_merge_side(
    buf: &mut Buffer,
    num_text: &mut String,
    x: u16,
    y: u16,
    side: Option<&ReviewSide>,
    text_cols: usize,
    base_style: Style,
    highlight_style: Style,
    dim: Style,
) {
    match side {
        Some(side) => {
            render_side_num(buf, num_text, x, y, side.line_num, dim, 4);
            render_side_text(
                buf,
                x + 5,
                y,
                &side.text,
                text_cols,
                base_style,
                &side.change_spans,
                highlight_style,
                &side.moved_spans,
                base_style,
            );
        },
        None => render_empty_num(buf, x, y, dim),
    }
}

#[cfg(test)]
mod tests {
    use super::{conflict_list_rect, conflict_row_at, file_starts, render_conflict_files};
    use ratatui::{buffer::Buffer, layout::Rect, style::Color};
    use std::{
        collections::HashMap,
        path::{Path, PathBuf},
    };
    use stoat_state::{
        display_map::WRAP_MARK, host::ConflictedFile, rebase::RebasePause, theme::Theme,
    };
    use stoat_widgets::ApcScene;
    use stoatty_protocol::command::{Command, decode_stream};

    /// A pane whose conflict list is 20 columns wide, so a path's first line
    /// holds 18 chars.
    const PANE: Rect = Rect::new(0, 0, 60, 10);

    /// The first file's path breaks after its directory onto a line under the
    /// Wrap Mark, in the selected row's colors with the mark in its own, and
    /// its marker stays on its first line. The selected file's fill and
    /// selection bar cover both of its lines, and the next file's marker stands
    /// on the third list row. A list one row tall draws nothing under it.
    #[test]
    fn a_long_conflict_path_wraps_and_keeps_its_marker_on_the_first_line() {
        let pause = RebasePause::Conflict {
            source_sha: String::new(),
            files: files(),
            selected: 0,
            resolutions: HashMap::new(),
            merge_rows: Vec::new(),
        };
        let theme = {
            let src = r##"theme t {
                ui.border.focused.fg = "#010203";
                ui.list.selected = { fg: "#444444", bg: "#123456" };
                ui.text.fg = "#222222";
                ui.virtual.wrap.fg = "#333333";
            }"##;
            let (config, _) = stoat_config::parse(src);
            Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads")
        };
        let list = conflict_list_rect(PANE).expect("the list fits");
        let paint = |height: u16| {
            let mut buf = Buffer::empty(PANE);
            let mut scene = ApcScene::new();
            let list = Rect { height, ..list };
            render_conflict_files(
                &pause,
                Path::new("/repo"),
                &theme,
                list,
                &mut buf,
                &mut scene,
            );

            let bars: Vec<i16> = decode_stream(&scene.all_bytes())
                .into_iter()
                .filter_map(|command| match command {
                    Command::Bar(bar) => Some(bar.y / 16),
                    _ => None,
                })
                .collect();
            let rows: Vec<(String, bool)> = (list.y..list.y + 3)
                .map(|y| {
                    let text: String = (list.x..list.right())
                        .map(|x| buf[(x, y)].symbol())
                        .collect();
                    let filled = buf[(list.right() - 1, y)].bg == Color::Rgb(0x12, 0x34, 0x56);
                    (text.trim_end().to_string(), filled)
                })
                .collect();
            let inks = [(2, 3), (4, 4), (6, 4), (2, 5)].map(|(x, y)| buf[(x, y)].fg);
            (rows, bars, inks)
        };
        let row = |text: &str, filled| (text.to_string(), filled);
        let first = row("? stoat/src/render/", true);
        let gray = |level| Color::Rgb(level, level, level);

        assert_eq!(
            [paint(list.height), paint(1)],
            [
                (
                    vec![
                        first.clone(),
                        row(&format!("    {WRAP_MARK} chrome.rs"), true),
                        row("? b.rs", false),
                    ],
                    vec![3, 4],
                    [gray(0x44), gray(0x33), gray(0x44), gray(0x22)],
                ),
                (
                    vec![first, row("", false), row("", false)],
                    vec![3],
                    [gray(0x44), Color::Reset, Color::Reset, Color::Reset],
                ),
            ],
        );
    }

    /// A press on either line of the wrapped first file lands on that file,
    /// and the row under them on the second. Rows above the list and past its
    /// last line land on none.
    #[test]
    fn a_press_on_any_line_of_a_wrapped_row_lands_on_its_file() {
        let list = conflict_list_rect(PANE).expect("the list fits");
        let files = files();
        let at = |row| conflict_row_at(PANE, &files, Path::new("/repo"), row);

        assert_eq!(
            (list.y - 1..list.y + 4).map(at).collect::<Vec<_>>(),
            [None, Some(0), Some(0), Some(1), None],
        );
    }

    /// A list too narrow to hold a later line of a path, past the marker's two
    /// cells and the Wrap Mark's indent, shows no path on a single line, so
    /// nothing paints past the list onto the separator.
    #[test]
    fn a_list_too_narrow_for_a_later_line_shows_no_path() {
        let label = |list_width| {
            let (mut label, mut starts) = (String::new(), Vec::new());
            let path = Path::new("stoat/src/render/chrome.rs");
            file_starts(
                path,
                Path::new("/repo"),
                list_width,
                &mut label,
                &mut starts,
            );
            (label, starts.len() == 1)
        };

        assert_eq!(
            [label(7), label(6)],
            [
                ("stoat/src/render/chrome.rs".to_string(), false),
                (String::new(), true),
            ],
        );
    }

    /// The conflicted files the tests list, the first with a path too long for
    /// a 20 column list.
    fn files() -> Vec<ConflictedFile> {
        ["stoat/src/render/chrome.rs", "b.rs"]
            .into_iter()
            .map(|path| ConflictedFile {
                path: PathBuf::from(path),
                ancestor: None,
                ours: None,
                theirs: None,
            })
            .collect()
    }
}
