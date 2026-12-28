//! The fixtures that paint through render, which render's tests and the tests
//! in `stoat_tests` share.
//!
//! Render sits above the state, so the state's own `test_fixture` never names
//! it, and a fixture that paints lives here instead. `stoat`'s `test_fixture`
//! re-exports these beside the state's.

use ratatui::layout::Rect;
use stoat_state::theme::Theme;
use stoat_widgets::ApcScene;
use stoatty_protocol::command;

/// The Islands of a modal plate that `scene` declares, as each one's cells and
/// edges in declaration order.
///
/// An Island is a backdrop panel in the theme's editor surface, which sets it
/// apart from the plate's own panels. Without the plate look there are none.
pub fn plate_islands(theme: &Theme, scene: &ApcScene) -> Vec<(Rect, [command::Edge; 4])> {
    let Some(plate) = crate::render::chrome::plate_colors(theme, scene) else {
        return Vec::new();
    };
    scene
        .panels()
        .filter(|panel| panel.backdrop && panel.fill == Some(plate.surface))
        .map(|panel| {
            let cells = Rect::new(panel.left, panel.top, panel.width, panel.height);
            (cells, panel.edges)
        })
        .collect()
}

/// The diff editors, cell readers, and RGB diff themes that the tests of `render::review` and of
/// `stoat_tests` share.
pub mod render_review {
    use crate::render::review::{
        BufferNumbering, DiffColumns, DiffDials, DiffLayout, render_diff_view,
    };
    use ratatui::{buffer::Buffer, layout::Rect, style::Style};
    use std::sync::Arc;
    use stoat_state::{
        diff_changes::fold_row_placeholder,
        diff_map::{DiffHunk, DiffHunkStatus, DiffMap, TokenDetail},
        editor_state::EditorState,
        test_fixture::diff_rows::diff_editor_with_map,
        theme::Theme,
    };
    use stoat_text::Point;

    pub fn buffer_text(buf: &Buffer, y: u16) -> String {
        (buf.area.x..buf.area.x + buf.area.width)
            .map(|x| buf[(x, y)].symbol().chars().next().unwrap_or(' '))
            .collect()
    }

    /// The cell columns a diff view paints over `area` for files under a
    /// hundred lines, whose gutters take two digits.
    pub fn two_digit_columns(area: Rect) -> DiffColumns {
        DiffColumns::compute(area, DiffLayout::diff_view(2, None))
    }

    /// The cell columns of a 120-wide diff view of files under a hundred
    /// lines, as the 120-wide renders with no scene lay it out.
    pub fn wide_columns() -> DiffColumns {
        two_digit_columns(Rect::new(0, 0, 120, 8))
    }

    /// The left text cells, up to the mid-divider in the two-column layout.
    pub fn left_text(cols: &DiffColumns) -> std::ops::Range<u16> {
        cols.left_text_x..cols.left_text_x + cols.left_content_w as u16
    }

    /// The right text cells.
    pub fn right_text(cols: &DiffColumns) -> std::ops::Range<u16> {
        cols.right_text_x..cols.right_text_x + cols.right_content_w as u16
    }

    /// The cells the left line number shows in.
    pub fn left_num(cols: &DiffColumns) -> std::ops::Range<u16> {
        number_cells(cols, cols.left_x, cols.left_num_x)
    }

    /// The cells a line number shows in on the side that starts at `side_x`.
    ///
    /// A cell gutter writes the number into its field at `num_x`. A rich
    /// gutter's run ends at its sixteenth offset and composites from the cell
    /// it starts in, so a number of up to two digits lands in the cells before
    /// the offset's own cell. The first of those cells also holds the lanes.
    pub fn number_cells(cols: &DiffColumns, side_x: u16, num_x: u16) -> std::ops::Range<u16> {
        match cols.rich {
            Some(rich) => side_x..side_x + rich.number_right / 16,
            None => num_x..num_x + (cols.status_left_x - cols.left_num_x),
        }
    }

    /// A diff-view editor over the lines `1` to `20`, with one refined
    /// `Modified` hunk over the rows `live`.
    ///
    /// The hunk's base holds `removed` lines named `b<n>` from the hunk's first
    /// line on, and its first and last rows are the marked runs. The rows above
    /// and below the hunk match the base, which holds one more line, `old`,
    /// between the last two of them. The unified layout shows no base line
    /// below the hunk but that one, so its row tells whether a paint counts the
    /// base lines above it right.
    pub fn hunk_editor(live: std::ops::Range<u32>, removed: u32) -> EditorState {
        let text: String = (1..=20).map(|n| format!("{n}\n")).collect();
        let head: String = (1..=live.start).map(|n| format!("{n}\n")).collect();
        let lines: String = (live.start + 1..=live.start + removed)
            .map(|n| format!("b{n}\n"))
            .collect();
        let tail: String = (live.end + 1..=19).map(|n| format!("{n}\n")).collect();
        let above = format!("{head}{lines}{tail}");
        let dm = DiffMap::from_hunks(
            [
                DiffHunk {
                    status: DiffHunkStatus::Modified,
                    unstaged_lines: std::iter::once(live.clone()).collect(),
                    marked_rows: vec![live.start..live.start + 1, live.end - 1..live.end],
                    relocated_rows: Vec::new(),
                    buffer_start_line: live.start,
                    buffer_line_range: live,
                    base_byte_range: head.len()..head.len() + lines.len() - 1,
                    anchor_range: None,
                    token_detail: Some(Arc::new(TokenDetail {
                        buffer_spans: Vec::new(),
                        base_spans: Vec::new(),
                        tree: false,
                    })),
                },
                DiffHunk {
                    status: DiffHunkStatus::Deleted,
                    unstaged_lines: Vec::new(),
                    marked_rows: Vec::new(),
                    relocated_rows: Vec::new(),
                    buffer_start_line: 19,
                    buffer_line_range: 19..19,
                    base_byte_range: above.len()..above.len() + "old".len(),
                    anchor_range: None,
                    token_detail: None,
                },
            ],
            Some(Arc::new(format!("{above}old\n20\n"))),
        );
        diff_editor_with_map(&text, dm)
    }

    /// A [`hunk_editor`] whose hunk over rows 4 to 15 has ten base lines, with
    /// a fold row over its rows 6 to 13.
    pub fn hunk_fold_row_editor() -> EditorState {
        let mut editor = hunk_editor(4..16, 10);
        editor.display_map.fold_with(vec![(
            Point::new(6, 0)..Point::new(13, 2),
            fold_row_placeholder(8),
        )]);
        editor
    }

    /// `editor` painted in cells as a diff view over `area`, from its scroll row.
    pub fn paint_cells(editor: &mut EditorState, area: Rect) -> Buffer {
        paint_cells_on(editor, area, &rgb_diff_theme())
    }

    /// [`paint_cells`] on `theme`.
    pub fn paint_cells_on(editor: &mut EditorState, area: Rect, theme: &Theme) -> Buffer {
        let mut buf = Buffer::empty(area);
        render_diff_view(
            editor,
            area,
            Style::default(),
            theme,
            &mut buf,
            false,
            None,
            None,
            false,
            DiffDials::shipped(),
            BufferNumbering::Absolute,
            &[],
            false,
        );
        buf
    }

    /// A minimal theme whose diff colors resolve to RGB, so the change washes
    /// engage when rendering a hand-built diff editor off the harness.
    pub fn rgb_diff_theme() -> Theme {
        rgb_diff_theme_with("")
    }

    /// [`rgb_diff_theme`] with the settings in `extra` added to its block.
    pub fn rgb_diff_theme_with(extra: &str) -> Theme {
        let src = format!(
            r##"theme rgbtest {{
            diff.context.fg  = "#808080";
            diff.added.fg    = "#00ff00";
            diff.modified.fg = "#ffff00";
            diff.deleted.fg  = "#ff0000";
            diff.moved.fg    = "#0000ff";
            diff.staged.fg   = "#00ffff";
            diff.unstaged.fg = "#ff00ff";
            diff.approved.fg = "#ff8000";
            diff.unapproved.fg = "#8000ff";
            ui.background.bg = "#282c34";
            {extra}
        }}"##
        );
        let (config, _) = stoat_config::parse(&src);
        Theme::from_config(&config.expect("theme config parses"), "rgbtest")
            .expect("rgb theme builds")
    }

    /// The glyphs of row `y` across `cols`, for locating a rendered line.
    pub fn line_text(buf: &Buffer, y: u16, cols: std::ops::Range<u16>) -> String {
        cols.map(|x| buf[(x, y)].symbol().chars().next().unwrap_or(' '))
            .collect()
    }

    /// The first row whose glyphs across `cols` start with `needle`.
    pub fn row_holding(buf: &Buffer, cols: std::ops::Range<u16>, needle: &str) -> u16 {
        (0..buf.area.height)
            .find(|&y| line_text(buf, y, cols.clone()).starts_with(needle))
            .unwrap_or_else(|| panic!("no row across {cols:?} starts with {needle:?}"))
    }

    /// `a` a's, a space, then `b` b's: a line that wraps after the space when
    /// the a's and the space fit the width and the whole line does not.
    pub fn long_line(a: usize, b: usize) -> String {
        format!("{} {}", "a".repeat(a), "b".repeat(b))
    }

    /// The trimmed glyphs of a continuation row whose text is `text`, which
    /// open with the Wrap Mark and the space after it.
    pub fn continued(text: String) -> String {
        format!("\u{21b3} {text}")
    }
}

/// The plate palette, runs, and row readers that the tests of `render::picker` and of
/// `stoat_tests` share.
pub mod render_picker {
    use crate::render::picker::{FILTER_PROMPT, FilterHeader, PlateHeader, plate_header};
    use ratatui::{
        buffer::Buffer,
        layout::Rect,
        style::{Color, Modifier, Style},
    };
    use stoat_state::theme::{Theme, scope};
    use stoatty_protocol::command::{BarCommand, Command, TextRunCommand, decode_stream};

    /// The header a finder-like modal paints, its chip at the row's end.
    pub const FINDER_HEADER: FilterHeader<'static> = FilterHeader {
        label: "Files",
        prompt: FILTER_PROMPT,
        count: Some((14, 890)),
        chips: &[("S-Tab \u{00B7} git only", true)],
    };

    pub const PLATE_GROUND: [u8; 3] = [1, 1, 1];
    pub const PLATE_LABEL: [u8; 3] = [3, 3, 3];
    pub const PLATE_TEXT: [u8; 3] = [4, 4, 4];
    pub const PLATE_MUTED: [u8; 3] = [5, 5, 5];
    pub const PLATE_CHIP_TEXT: [u8; 3] = [6, 6, 6];
    pub const PLATE_CHIP_FILL: [u8; 3] = [7, 7, 7];

    /// A theme of the `PLATE_` colors, whose plate needs a scene that reads
    /// nudges.
    pub fn plate_header_theme() -> Theme {
        let src = r##"theme t {
            ui.surface.ground.bg = "#010101";
            ui.background.bg = "#020202";
            ui.modal.label = { fg: "#030303", modifiers: [bold] };
            ui.text.fg = "#040404";
            ui.text.muted.fg = "#050505";
            ui.chip = { fg: "#060606", bg: "#070707" };
            diff.deleted.fg = "#080808";
            ui.border.inactive.fg = "#090909";
        }"##;
        let (config, _) = stoat_config::parse(src);
        Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads")
    }

    /// A plate header run of `text` at `col` sixteenths on the header row.
    pub fn plate_run(col: i16, text: &str, color: [u8; 3], bg: [u8; 3], bold: bool) -> Command {
        Command::TextRun(TextRunCommand {
            col,
            row: 16,
            scale: 256,
            color,
            bg: Some(bg),
            bold,
            italic: false,
            follow: 0,
            anchor: None,
            text: text.to_owned(),
        })
    }

    /// The block caret's bar at `col` sixteenths on the header row, 1
    /// sixteenth under the row's top and 13 high in the text color.
    pub fn plate_caret_bar(col: i16) -> Command {
        Command::Bar(BarCommand {
            x: col,
            y: 17,
            width: 16,
            height: 13,
            color: PLATE_TEXT,
            occludes: false,
            hatch: None,
            radius: 0,
            corners: 0,
        })
    }

    /// The rounded bar of an active chip, `width` sixteenths from `x` on the
    /// header row at `y`.
    pub fn plate_chip_bar(x: i16, y: i16, width: u16) -> Command {
        Command::Bar(BarCommand {
            x,
            y,
            width,
            height: 16,
            color: PLATE_CHIP_FILL,
            occludes: false,
            hatch: None,
            radius: 4,
            corners: 0,
        })
    }

    /// The commands of a scene, less the ends that close its runs.
    pub fn plate_commands(scene: &stoat_widgets::ApcScene) -> Vec<Command> {
        decode_stream(scene.bytes())
            .into_iter()
            .filter(|command| *command != Command::TextRunEnd)
            .collect()
    }

    /// A muted span and a sha span in their own colors, the meta that every
    /// title header test paints.
    pub fn title_meta() -> [(String, Style); 2] {
        [
            (
                "fake \u{b7} ".to_owned(),
                Style::default().fg(Color::Rgb(5, 5, 5)),
            ),
            ("c1".to_owned(), Style::default().fg(Color::Rgb(10, 10, 10))),
        ]
    }

    /// The buffer and the scene of a title header of `Commit`, `two`, `meta`,
    /// and the read-only chip, which [`plate_header`] paints into the inner
    /// rect (2, 1, `width`, 4) under a theme of the `PLATE_` colors, by a
    /// scene that reads nudges where `nudges` holds.
    pub fn painted_title_header(
        meta: &[(String, Style)],
        width: u16,
        nudges: bool,
    ) -> (Buffer, stoat_widgets::ApcScene) {
        let theme = {
            let src = r##"theme t {
                ui.surface.ground.bg = "#010101";
                ui.background.bg = "#020202";
                ui.modal.label = { fg: "#030303", modifiers: [bold] };
                ui.text.fg = "#040404";
                ui.text.muted.fg = "#050505";
                ui.preview.chip = { fg: "#060606", bg: "#070707" };
                ui.border.inactive.fg = "#090909";
            }"##;
            let (config, _) = stoat_config::parse(src);
            Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads")
        };
        let title = [(
            "two".to_owned(),
            theme.get(scope::UI_TEXT).add_modifier(Modifier::BOLD),
        )];
        let header = PlateHeader {
            label: "Commit",
            title: &title,
            meta,
            chip: Some("preview \u{b7} read-only"),
        };
        let mut buf = Buffer::empty(Rect::new(0, 0, width + 4, 6));
        let mut scene = stoat_widgets::ApcScene::new();
        scene.set_nudge_protocol(nudges);
        plate_header(
            &mut buf,
            Rect::new(2, 1, width, 4),
            &header,
            &theme,
            &mut scene,
        );
        (buf, scene)
    }
}

/// The palette layouts and cell metrics that the tests of `render::command_palette` and of
/// `stoat_tests` share.
pub mod render_command_palette {
    use crate::render::command_palette::palette_filter_layout;
    use ratatui::layout::Rect;
    use stoat_state::{command_palette::DOC_ROWS, picker::RowMetrics};

    pub fn layout(
        area: Rect,
        content_rows: u16,
        zoom: i8,
    ) -> crate::render::command_palette::PaletteFilterLayout {
        palette_filter_layout(area, content_rows, zoom, 1, DOC_ROWS)
            .expect("the area hosts the palette")
    }

    /// The metrics of a 9 by 18 px cell at a display scale of 1.
    pub const M1: RowMetrics = RowMetrics {
        cell: [9, 18],
        scale: 1.0,
    };
}

/// The commit graph paint that the tests of `render::commit_picker` and of
/// `stoat_tests` share.
pub mod render_commit_picker {
    use stoat_state::commit_picker::CommitPicker;

    /// Paint `p`'s graph into a fresh buffer and scene under `theme`, returning
    /// both so a test can look at either path's output.
    ///
    /// `live` is whether the host can draw APC components, the other half of the
    /// rich-versus-glyph decision alongside the theme's colors.
    pub fn painted_graph(
        p: &CommitPicker,
        theme: &stoat_state::theme::Theme,
        live: bool,
    ) -> (ratatui::buffer::Buffer, stoat_widgets::ApcScene) {
        painted(
            &crate::render::commit_picker::picker_graph(p, theme),
            theme,
            live,
        )
    }

    /// Paint `graph` into a fresh 8 by 4 buffer and scene under `theme`.
    pub fn painted(
        graph: &crate::render::commit_picker::GraphPaint<'_>,
        theme: &stoat_state::theme::Theme,
        live: bool,
    ) -> (ratatui::buffer::Buffer, stoat_widgets::ApcScene) {
        let area = ratatui::layout::Rect::new(0, 0, 8, 4);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        let mut scene = stoat_widgets::ApcScene::new();
        scene.set_live(live);
        crate::render::commit_picker::paint_commit_graph(
            graph, 0, area, theme, &mut buf, &mut scene,
        );
        (buf, scene)
    }
}

/// The Cmds, status theme, and status reader that the tests of `render::run_pane` and of
/// `stoat_tests` share.
pub mod render_run_pane {
    use crate::render::run_pane::status_parts;
    use ratatui::style::Color;
    use std::{
        path::PathBuf,
        time::{Duration, Instant},
    };
    use stoat_state::{run::Cmd, theme::Theme};

    pub fn block_with(rows: &str, error: Option<&str>) -> Cmd {
        let mut block = Cmd::new("cmd".to_owned(), PathBuf::from("/repo"), 20);
        block.grid.feed(rows.as_bytes());
        block.error = error.map(str::to_owned);
        block
    }

    /// A theme with the colors of a Run Block's status, finished or running.
    pub fn status_theme() -> Theme {
        let (config, _) = stoat_config::parse(
            r##"theme t {
                ui.badge.complete.fg = "#8fd18a";
                ui.error.fg = "#f2777f";
                ui.text.muted.fg = "#838a98";
                ui.statusline.run.fg = "#c59af0";
            }"##,
        );
        Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads")
    }

    /// A Cmd that finished with `exit_status` after running for `ran`, on its
    /// `run_count`th run.
    pub fn finished(exit_status: Option<i32>, ran: Duration, run_count: u32) -> Cmd {
        let mut cmd = block_with("", None);
        let started = Instant::now();
        cmd.started = Some(started);
        cmd.ended = Some(started + ran);
        cmd.finished = true;
        cmd.exit_status = exit_status;
        cmd.run_count = run_count;
        cmd
    }

    /// The text and the foreground of each part of `cmd`'s status.
    pub fn status(cmd: &Cmd, theme: &Theme) -> Vec<(String, Option<Color>)> {
        status_parts(cmd, &slotmap::SlotMap::with_key(), theme)
            .into_iter()
            .map(|part| (part.text, part.style.fg))
            .collect()
    }
}
