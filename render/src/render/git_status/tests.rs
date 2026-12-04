use super::{
    divergence_text, file_caption, git_status_layout, git_status_row_at, header_measure,
    header_title, header_total, render_git_status, row_lines, row_tag, row_tail, stack_caption,
    status_minimap, GitStatusLayout, Painter, RowTail,
};
use crate::render::{
    chrome::{ISLAND_BOTTOM, ISLAND_GAP, ISLAND_SIDE, ISLAND_TOP},
    commits::PreviewDials,
    review::DiffDials,
    test_fixture, TypeScale,
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use stoat_language::LanguageRegistry;
use stoat_state::{
    app::DEFAULT_KEYMAP,
    display_map::highlights::HighlightStyle,
    git_status::{
        stack::{SideText, StackEntry, StatusStack, FILE_CONTEXT, STACK_CONTEXT},
        Divergence, FileRow, GitStatusModel, GitStatusPanel, LineCount, Note, OpBanner, OpKind,
        RowKind, Section, SectionKind, StatusDials, StatusView,
    },
    keymap,
    theme::{scope, Theme, TypeRole, FULL_CELL_SCALE},
    theme_colors::dim_rgb,
};
use stoat_widgets::{text_run, ApcScene};
use stoatty_protocol::command::{decode_stream, Command, Edge};

/// A model with one section of `rows` files and no banner.
fn model(rows: usize) -> GitStatusModel {
    GitStatusModel {
        root: PathBuf::from("/repo"),
        branch: Some("main".to_string()),
        divergence: Divergence::Unknown,
        upstream: String::new(),
        op: None,
        sections: vec![Section {
            kind: SectionKind::Staged,
            rows: (0..rows)
                .map(|i| FileRow {
                    path: PathBuf::from(format!("/repo/{i}.rs")),
                    kind: RowKind::Modified,
                    note: Note::None,
                    lines: LineCount::default(),
                    also_in: None,
                    from_pause: false,
                })
                .collect(),
        }],
    }
}

/// The theme of `theme t { }`, which styles nothing.
fn bare_theme() -> Theme {
    let (config, _) = stoat_config::parse("theme t { }");
    Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads")
}

/// The shipped `ermine_night` theme, which gives the plate its ground.
fn ermine_night() -> Theme {
    let (config, _) = stoat_config::parse(DEFAULT_KEYMAP);
    Theme::from_config(&config.expect("the shipped config parses"), "ermine_night")
        .expect("ermine_night loads")
}

/// The modal opens a third of the way down the window at the S width, and its
/// height fits the header, the list, and the key line. Before the first read
/// the list is one blank row, and under 84 columns the box is the window less
/// four.
#[test]
fn the_modal_opens_a_third_down_at_the_s_width_and_fits_its_rows() {
    let parts = |area: Rect, model: Option<&GitStatusModel>| {
        let layout = git_status_layout(area, model, false, false).expect("the box fits");
        (layout.modal, layout.inner, layout.list, layout.footer)
    };
    assert_eq!(
        [
            parts(Rect::new(0, 0, 160, 50), None),
            parts(Rect::new(0, 0, 70, 50), Some(&model(2))),
        ],
        [
            (
                Rect::new(40, 14, 80, 6),
                Rect::new(41, 15, 78, 4),
                Rect::new(41, 17, 78, 1),
                Rect::new(41, 18, 78, 2),
            ),
            (
                Rect::new(2, 14, 66, 8),
                Rect::new(3, 15, 64, 6),
                Rect::new(3, 17, 64, 3),
                Rect::new(3, 20, 64, 2),
            ),
        ],
    );
}

/// A list longer than the window stops at half the window's height less the
/// box's other rows, past which the body scrolls.
#[test]
fn a_long_list_stops_at_half_the_window() {
    let parts = |height: u16| {
        let layout = git_status_layout(Rect::new(0, 0, 70, height), Some(&model(40)), false, false)
            .expect("the box fits");
        (layout.modal, layout.list)
    };
    assert_eq!(
        [parts(20), parts(40)],
        [
            (Rect::new(2, 3, 66, 10), Rect::new(3, 6, 64, 5)),
            (Rect::new(2, 6, 66, 20), Rect::new(3, 9, 64, 15)),
        ],
    );
}

/// A listed file opens the largest box, the window less two cells on each
/// side. The list keeps its 42 columns, and the stack takes the rest past a
/// one column gap under the strip row, down to the 31 columns an 80 column
/// window leaves it.
#[test]
fn a_listed_file_opens_the_largest_box_with_a_stack_beside_the_list() {
    let parts = |width: u16| {
        let layout = git_status_layout(Rect::new(0, 0, width, 50), Some(&model(2)), false, false)
            .expect("the box fits");
        (
            layout.modal,
            layout.inner,
            layout.list,
            layout.strip,
            layout.preview,
            layout.footer,
        )
    };
    assert_eq!(
        [parts(160), parts(80)],
        [
            (
                Rect::new(2, 2, 156, 46),
                Rect::new(3, 3, 154, 44),
                Rect::new(3, 5, 42, 41),
                Some(Rect::new(46, 5, 111, 1)),
                Some(Rect::new(46, 6, 111, 40)),
                Rect::new(3, 46, 154, 2),
            ),
            (
                Rect::new(2, 2, 76, 46),
                Rect::new(3, 3, 74, 44),
                Rect::new(3, 5, 42, 41),
                Some(Rect::new(46, 5, 31, 1)),
                Some(Rect::new(46, 6, 31, 40)),
                Rect::new(3, 46, 74, 2),
            ),
        ],
    );
}

/// Beside a stack at Preview Scale the list takes the Sections board's 60
/// columns, so in a 160 column window the strip row and the stack start at
/// column 64, past the list and a one column gap.
#[test]
fn a_scaled_stack_gives_the_list_sixty_columns() {
    let layout = git_status_layout(Rect::new(0, 0, 160, 50), Some(&model(2)), false, true);

    assert_eq!(
        layout,
        Some(GitStatusLayout {
            modal: Rect::new(2, 2, 156, 46),
            inner: Rect::new(3, 3, 154, 44),
            list: Rect::new(3, 5, 60, 41),
            strip: Some(Rect::new(64, 5, 93, 1)),
            preview: Some(Rect::new(64, 6, 93, 40)),
            minimap: None,
            footer: Rect::new(3, 46, 154, 2),
        }),
    );
}

/// A scaling window too narrow for 60 list columns beside the stack's least
/// 24 narrows the list, down to 42 columns in a 73 column window. A narrower
/// window keeps the compact box, whose list spans its 66 inner columns.
///
/// The box's inner rect is the window less six columns, and the stack's 24
/// columns and their gap leave the list that less 25. So a 92 column window
/// gives the stack 25 columns beside a list of 60, a 91 column window 24, and
/// an 80 column window a list of 49.
#[test]
fn a_narrow_scaling_window_narrows_the_list_before_it_drops_the_stack() {
    let widths = |width: u16| {
        let layout = git_status_layout(Rect::new(0, 0, width, 50), Some(&model(2)), false, true)
            .expect("the box fits");
        (layout.list.width, layout.preview.map(|pane| pane.width))
    };

    assert_eq!(
        [92, 91, 80, 73, 72].map(widths),
        [
            (60, Some(25)),
            (60, Some(24)),
            (49, Some(24)),
            (42, Some(24)),
            (66, None),
        ],
    );
}

/// The strip row's caption counts the distinct files the sections list, and
/// then says what the stack compares for each section, in list order.
#[test]
fn the_strip_row_names_what_each_section_compares() {
    let staged_and_untracked = with_untracked(model(2));
    let one_conflict = GitStatusModel {
        sections: vec![Section {
            kind: SectionKind::Conflicted,
            rows: vec![conflicted("/repo/b.rs", 1)],
        }],
        ..model(0)
    };
    let conflict_and_untracked = with_untracked(one_conflict.clone());

    assert_eq!(
        [
            &staged_and_untracked,
            &one_conflict,
            &conflict_and_untracked
        ]
        .map(stack_caption),
        [
            "3 files \u{b7} staged vs HEAD \u{b7} untracked whole",
            "1 file \u{b7} conflicted vs HEAD",
            "2 files \u{b7} conflicted vs HEAD \u{b7} untracked whole",
        ],
    );
}

/// The strip row leads with the view tabs, `Tab switch`, the divider, the
/// dial chip, and the dial keys, and ends with the caption. A row too short
/// for them all gives up `Tab switch`, then the keys, then the divider with
/// the chip, then the caption, and keeps the tabs. A 160 column window's 111
/// cell strip holds them all and a 146 column window's 97 cell strip all but
/// `Tab switch`. A 130 column window's 81 cell strip also gives up the keys, a
/// 100 column window's 51 cell strip the dial, and an 80 column window's 31
/// cell strip the caption.
#[test]
fn the_strip_gives_up_its_parts_in_rank_order() {
    let modifier = keymap::platform_modifier_label(cfg!(target_os = "macos"));
    let (nine, zero) = (format!("{modifier}-9"), format!("{modifier}-0"));
    let strip_words = |width: u16| {
        let mut panel = GitStatusPanel::default();
        panel.land(model(2));
        let (buf, layout) = dead_paint(&mut panel, Rect::new(0, 0, width, 50));
        row_words(
            &buf,
            layout.strip.expect("the largest box holds the strip row"),
        )
    };
    let tabs = ["changes", "files"];
    let switch = ["Tab", "switch"];
    let dial = ["\u{2502}", "changed", "nodes"];
    let keys = [
        &nine, "\u{b7}", &zero, "syntax", "\u{b7}", "C-_", "C-+", "size",
    ];
    let caption = ["2", "files", "\u{b7}", "staged", "vs", "HEAD"];

    assert_eq!(
        [160, 146, 130, 100, 80].map(strip_words),
        [
            [&tabs[..], &switch, &dial, &keys, &caption].concat(),
            [&tabs[..], &dial, &keys, &caption].concat(),
            [&tabs[..], &dial, &caption].concat(),
            [&tabs[..], &caption].concat(),
            tabs.to_vec(),
        ],
    );
}

/// Under a live scene the lit tab stands on a rounded `ui.chip` bar in the
/// chip's text color and the other tab reads muted, and in the changes view
/// `Tab` reads in the key color before a muted ` switch`. Each view's caption
/// run ends a pad short of the row's right edge in `ui.text.dim`. The files
/// view's longer caption leaves no room for ` switch` at 160 columns.
///
/// This crate's test build draws every role at a full cell, a char 16
/// sixteenths wide. The lit `changes` box spans its 112 and an 11 sixteenth
/// pad at each side, `files` stands 4 past it, and `Tab` 18 past `files`.
#[test]
fn the_active_tab_is_the_chip_and_the_other_is_muted() {
    let strip = |view: StatusView, runs: usize| {
        let mut panel = GitStatusPanel::opened(view);
        panel.land(model(2));
        let scene = strip_scene(&mut panel);
        let lead: Vec<_> = scene.runs[..runs]
            .iter()
            .map(|(col, text, color, _)| (*col, text.clone(), *color))
            .collect();
        let (_, _, color, end) = scene.runs.last().expect("the caption's run");
        (scene.bars[0], lead, (scene.room - end, *color))
    };
    let (text, muted) = ([0xdf, 0xe2, 0xe8], [0x83, 0x8a, 0x98]);
    let wash = [0x24, 0x35, 0x52];
    let tabs = |changes: [u8; 3], files: [u8; 3]| {
        vec![
            (11, "changes".to_string(), changes),
            (149, "files".to_string(), files),
        ]
    };
    let switch = [
        (258, "Tab".to_string(), [0x6c, 0xc7, 0xd6]),
        (306, " switch".to_string(), muted),
    ];
    let dim_end = (8, [0xa3, 0xa9, 0xb5]);

    assert_eq!(
        [strip(StatusView::Changes, 4), strip(StatusView::Files, 2)],
        [
            (
                (0, 134, wash, 4),
                [tabs(text, muted), switch.to_vec()].concat(),
                dim_end,
            ),
            ((138, 102, wash, 4), tabs(muted, text), dim_end),
        ],
    );
}

/// Under a live scene the divider after ` switch` takes the modal's border
/// color, and the chip after it shows the look of the panel's dials on a
/// rounded `ui.chip` bar as wide as its text and its pads. The keys after the
/// chip read in the key color between muted words.
///
/// This crate's test build draws every role at a full cell, so the divider
/// stands 18 sixteenths past ` switch`, at 436, the chip 18 past the divider,
/// at 470, and the keys 18 past the chip of `changed nodes`, at 718.
#[test]
fn the_chip_names_the_panel_s_look() {
    let chip = |bold: bool, syntax: bool| {
        let mut panel = GitStatusPanel::default();
        panel.dials = StatusDials { bold, syntax };
        panel.land(model(2));
        let scene = strip_scene(&mut panel);
        let run = |at: usize| {
            let (col, text, color, _) = &scene.runs[at];
            (*col, text.clone(), *color)
        };
        (run(4), scene.bars[1], run(5).1)
    };
    let bar = |label: &str| {
        let text = text_run::advance_sixteenths(label.chars().count(), FULL_CELL_SCALE);
        (470, text + 22, [0x24, 0x35, 0x52], 4)
    };
    let divider = (436, "\u{2502}".to_string(), [0x3e, 0x43, 0x4e]);
    let looks = [
        "changed nodes",
        "syntax colors",
        "syntax colors, bold",
        "plain",
    ];
    let keys = {
        let mut panel = GitStatusPanel::default();
        panel.land(model(2));
        let scene = strip_scene(&mut panel);
        let texts: Vec<_> = scene.runs[6..12]
            .iter()
            .map(|(_, text, color, _)| (text.clone(), *color))
            .collect();
        (scene.runs[6].0, texts)
    };
    let modifier = keymap::platform_modifier_label(cfg!(target_os = "macos"));
    let (key, muted) = ([0x6c, 0xc7, 0xd6], [0x83, 0x8a, 0x98]);

    assert_eq!(
        (
            [(true, false), (false, true), (true, true), (false, false)]
                .map(|(bold, syntax)| chip(bold, syntax)),
            keys,
        ),
        (
            looks.map(|look| (divider.clone(), bar(look), look.to_string())),
            (
                718,
                vec![
                    (format!("{modifier}-9"), key),
                    (" \u{b7} ".to_string(), muted),
                    (format!("{modifier}-0"), key),
                    (" syntax \u{b7} ".to_string(), muted),
                    ("C-_ C-+".to_string(), key),
                    (" size".to_string(), muted),
                ],
            ),
        ),
    );
}

/// The bars and the text runs a live paint of a panel draws on its strip row.
struct StripScene {
    /// Each bar's column, width, color, and radius.
    bars: Vec<(i16, u16, [u8; 3], u8)>,
    /// Each run's column, text, color, and the column it ends at.
    runs: Vec<(i16, String, [u8; 3], i16)>,
    /// The row's width.
    room: i16,
}

/// A live paint of `panel` at 160 by 50 in `ermine_night`, read off its strip
/// row in sixteenths from the row's left edge.
fn strip_scene(panel: &mut GitStatusPanel) -> StripScene {
    let area = Rect::new(0, 0, 160, 50);
    let mut scene = ApcScene::new();
    render_git_status(
        panel,
        &ermine_night(),
        area,
        PreviewDials::shipped(),
        None,
        &mut Buffer::empty(area),
        &mut scene,
    );
    let row = git_status_layout(area, panel.model.as_ref(), false, false)
        .and_then(|layout| layout.strip)
        .expect("the largest box holds the strip row");
    let (top, left) = (row.y as i16 * 16, row.x as i16 * 16);

    let (mut bars, mut runs) = (Vec::new(), Vec::new());
    for command in decode_stream(scene.buffer()) {
        match command {
            Command::Bar(bar) if bar.y == top && bar.x >= left => {
                bars.push((bar.x - left, bar.width, bar.color, bar.radius));
            },
            Command::TextRun(run) if run.row == top && run.col >= left => {
                let advance = text_run::advance_sixteenths(run.text.chars().count(), run.scale);
                let col = run.col - left;
                runs.push((col, run.text.to_string(), run.color, col + advance as i16));
            },
            _ => {},
        }
    }
    StripScene {
        bars,
        runs,
        room: row.width as i16 * 16,
    }
}

/// A cell paint boxes the lit tab in `ui.chip`'s colors on every cell it
/// covers, its padding cells too, and writes the other tab muted off the box.
#[test]
fn a_cell_paint_boxes_the_lit_tab_in_the_chip_colors() {
    let theme = ermine_night();
    let mut panel = GitStatusPanel::default();
    panel.land(model(2));
    let area = Rect::new(0, 0, 160, 50);
    let mut buf = Buffer::empty(area);
    let mut scene = ApcScene::new();
    scene.set_live(false);
    render_git_status(
        &mut panel,
        &theme,
        area,
        PreviewDials::shipped(),
        None,
        &mut buf,
        &mut scene,
    );
    let row = git_status_layout(area, panel.model.as_ref(), false, false)
        .and_then(|layout| layout.strip)
        .expect("the largest box holds the strip row");
    let chip = theme.get(scope::UI_CHIP);
    let (ground, text) = (chip.bg, chip.fg.expect("a chip text color"));
    let muted = theme.get(scope::UI_TEXT_MUTED).fg.expect("a muted color");
    let cell = |dx: u16| &buf[(row.x + dx, row.y)];

    assert_eq!(
        (
            (0..16)
                .map(|dx| Some(cell(dx).bg) == ground)
                .collect::<Vec<_>>(),
            [cell(0).fg, cell(1).fg, cell(10).fg],
        ),
        (
            [[true; 9].as_slice(), &[false; 7]].concat(),
            [text, text, muted],
        ),
    );
}

/// `model` with an untracked section of one file, `n.rs`, after its others.
fn with_untracked(mut model: GitStatusModel) -> GitStatusModel {
    model.sections.push(Section {
        kind: SectionKind::Untracked,
        rows: vec![FileRow {
            path: PathBuf::from("/repo/n.rs"),
            kind: RowKind::Untracked,
            note: Note::None,
            lines: LineCount::default(),
            also_in: None,
            from_pause: false,
        }],
    });
    model
}

/// With the minimap on, the stack's minimap strip takes the seven columns at
/// the right of the stack's pane past a one column gap, down the pane's whole
/// height, and the strip row over them keeps the pane's width.
#[test]
fn the_strip_takes_seven_columns_right_of_the_stack_past_a_gap() {
    let layout = git_status_layout(Rect::new(0, 0, 160, 50), Some(&model(2)), true, false);

    assert_eq!(
        layout,
        Some(GitStatusLayout {
            modal: Rect::new(2, 2, 156, 46),
            inner: Rect::new(3, 3, 154, 44),
            list: Rect::new(3, 5, 42, 41),
            strip: Some(Rect::new(46, 5, 111, 1)),
            preview: Some(Rect::new(46, 6, 103, 40)),
            minimap: Some(Rect::new(150, 6, 7, 40)),
            footer: Rect::new(3, 46, 154, 2),
        }),
    );
}

/// A pane that would keep under 24 columns past the strip and its gap keeps
/// the stack whole and shows no strip. The 31 column pane of an 80 column
/// window does, and the 32 column pane of an 81 column window gives the
/// strip its columns.
#[test]
fn a_pane_too_narrow_for_the_strip_keeps_the_stack_whole() {
    let parts = |width: u16| {
        let layout = git_status_layout(Rect::new(0, 0, width, 50), Some(&model(2)), true, false)
            .expect("the box fits");
        (
            layout.preview.map(|pane| pane.width),
            layout.minimap.map(|strip| strip.x),
        )
    };

    assert_eq!(
        [parts(80), parts(81)],
        [(Some(31), None), (Some(24), Some(71))]
    );
}

/// A window under 73 columns cannot give the stack 24 columns beside the
/// list, so a listed file keeps the compact box, which holds no stack. A 73
/// column window gives the stack its 24 columns.
#[test]
fn a_window_under_seventy_three_columns_keeps_the_compact_box() {
    let layout = |width| {
        git_status_layout(Rect::new(0, 0, width, 50), Some(&model(2)), false, false)
            .expect("the box fits")
    };
    let narrow = layout(72);
    assert_eq!(
        (
            (narrow.modal, narrow.list, narrow.preview),
            layout(73).preview.map(|preview| preview.width),
        ),
        (
            (Rect::new(2, 14, 68, 8), Rect::new(3, 17, 66, 3), None),
            Some(24),
        ),
    );
}

/// The stack pane reads `loading diff...` until a stack for the panel's read
/// lands. With the first row selected the window stands at the stack's top,
/// so the pane's first row is that row's File Header, with the focus edge and
/// no row over it.
#[test]
fn the_stack_pane_reads_loading_then_its_first_file_s_header() {
    let mut panel = GitStatusPanel::default();
    panel.land(model(2));
    let loading = stack_rows(&mut panel, 1);
    let stack = rows_stack(panel.model.as_ref().expect("a read landed"));
    panel.show_stack(stack);

    assert_eq!(
        [loading, stack_rows(&mut panel, 1)],
        [
            ["loading diff..."],
            ["\u{258e} \u{271a} staged +1 \u{2212}1 0.rs mod"]
        ],
    );
}

/// Once the selection leaves the first file, the pane's first row counts the
/// files above the stack's window and shows the nearest one's section chip,
/// and the selected file's File Header follows under it with the focus edge.
#[test]
fn the_stack_starts_under_the_row_above_once_a_file_is_above() {
    let mut panel = GitStatusPanel::default();
    panel.land(model(2));
    let stack = rows_stack(panel.model.as_ref().expect("a read landed"));
    panel.show_stack(stack);
    panel.step(1);

    assert_eq!(
        stack_rows(&mut panel, 2),
        [
            "\u{25b2} 1 file above \u{b7} \u{271a} staged \u{b7} C-u scroll",
            "\u{258e} \u{271a} staged +1 \u{2212}1 1.rs mod",
        ],
    );
}

/// A stack that a newer read left stale stays on show and paints no focus
/// edge, since its files follow the last read's rows.
#[test]
fn a_stale_stack_paints_no_focus_edge() {
    let mut panel = GitStatusPanel::default();
    panel.land(model(2));
    let stack = rows_stack(panel.model.as_ref().expect("a read landed"));
    panel.show_stack(stack);
    let current = stack_rows(&mut panel, 1);
    let model = panel.model.clone().expect("a read landed");
    panel.land(model);

    assert_eq!(
        [current, stack_rows(&mut panel, 1)],
        [
            ["\u{258e} \u{271a} staged +1 \u{2212}1 0.rs mod"],
            ["\u{271a} staged +1 \u{2212}1 0.rs mod"]
        ],
    );
}

/// The files view paints the selected file alone from its File Header, where
/// the changes view paints every file under the row that counts the files
/// above the selected one. The second file's own stack ends on the fold after
/// its second change.
#[test]
fn the_files_view_paints_one_file_from_its_header() {
    let mut panel = GitStatusPanel::default();
    panel.land(model(3));
    let stack = rows_stack(panel.model.as_ref().expect("a read landed"));
    panel.show_stack(stack);
    panel.step(1);
    panel.show_file(file_stack("1.rs"));
    let changes = stack_rows(&mut panel, 2);
    panel.view = StatusView::Files;
    let files = stack_rows(&mut panel, 27);

    assert_eq!(
        (changes, [&files[0], &files[25], &files[26]]),
        (
            vec![
                "\u{25b2} 1 file above \u{b7} \u{271a} staged \u{b7} C-u scroll".to_string(),
                "\u{258e} \u{271a} staged +1 \u{2212}1 1.rs mod".to_string(),
            ],
            [
                "\u{271a} staged +2 \u{2212}2 1.rs mod",
                "\u{22ef} 5 lines \u{b7} 36\u{2013}40",
                "",
            ]
            .map(String::from)
            .each_ref(),
        ),
    );
}

/// The changes view puts the focus edge on the selected file's File Header,
/// and the files view, which shows that file alone, draws none.
#[test]
fn the_files_view_draws_no_focus_edge() {
    let edges = |view: StatusView| {
        let mut panel = GitStatusPanel::opened(view);
        panel.land(model(2));
        let stack = rows_stack(panel.model.as_ref().expect("a read landed"));
        panel.show_stack(stack);
        panel.show_file(file_stack("0.rs"));
        let area = Rect::new(0, 0, 160, 50);
        let mut scene = ApcScene::new();
        render_git_status(
            &mut panel,
            &ermine_night(),
            area,
            PreviewDials::shipped(),
            None,
            &mut Buffer::empty(area),
            &mut scene,
        );
        let left = git_status_layout(area, panel.model.as_ref(), false, false)
            .and_then(|layout| layout.preview)
            .expect("the largest box holds the stack")
            .x as i16
            * 16;
        decode_stream(scene.buffer())
            .into_iter()
            .filter(|command| {
                matches!(command, Command::Bar(bar)
                    if bar.x == left && bar.width == 6 && bar.color == [0x7f, 0xb0, 0xff])
            })
            .count()
    };

    assert_eq!(
        [edges(StatusView::Changes), edges(StatusView::Files)],
        [1, 0]
    );
}

/// A scrolled file keeps the whole pane, since its window holds no row for a
/// count of the files above. A scroll of three rows puts the file's fourth row
/// on the pane's first row, and a scroll past the file's last page holds at
/// it, the 26 row file's row 12 in the 14 row pane of a 160 by 24 window.
#[test]
fn a_scrolled_file_keeps_the_whole_pane() {
    let mut panel = GitStatusPanel::opened(StatusView::Files);
    panel.land(model(1));
    panel.show_file(file_stack("0.rs"));
    let pane_rows = |panel: &mut GitStatusPanel, count: u16| {
        let (buf, layout) = dead_paint(panel, Rect::new(0, 0, 160, 24));
        let pane = layout.preview.expect("the largest box holds the stack");
        (pane.y..pane.y + count)
            .map(|y| row_words(&buf, Rect { y, ..pane }).join(" "))
            .collect::<Vec<_>>()
    };
    let top = pane_rows(&mut panel, 4);
    panel.file.scroll = 3;
    let scrolled = pane_rows(&mut panel, 1);
    let held = panel.file.scroll;
    panel.file.scroll = 99;
    pane_rows(&mut panel, 1);

    assert_eq!((&scrolled[0], held, panel.file.scroll), (&top[3], 3, 12));
}

/// The files view reads `loading diff...` until the selected file's stack
/// shows, though the stack of every row has landed.
#[test]
fn the_files_view_reads_loading_until_its_file_shows() {
    let mut panel = GitStatusPanel::opened(StatusView::Files);
    panel.land(model(2));
    let stack = rows_stack(panel.model.as_ref().expect("a read landed"));
    panel.show_stack(stack);
    let loading = stack_rows(&mut panel, 1);
    panel.show_file(file_stack("0.rs"));

    assert_eq!(
        [loading, stack_rows(&mut panel, 1)],
        [
            ["loading diff..."],
            ["\u{271a} staged +2 \u{2212}2 0.rs mod"]
        ],
    );
}

/// The files view's stack of a staged file at `rel`, 40 numbered lines with
/// lines 10 and 30 changed, as a build of the selected row holds it.
fn file_stack(rel: &str) -> StatusStack {
    let base: String = (1..=40).map(|line| format!("{line}\n")).collect();
    let new = base
        .replace("\n10\n", "\n10 changed\n")
        .replace("\n30\n", "\n30 changed\n");
    let entry = StackEntry {
        rel: rel.into(),
        section: SectionKind::Staged,
        kind: RowKind::Modified,
        sides: SectionKind::Staged.patch_sides(),
        base: SideText::Text(base),
        new: SideText::Text(new),
    };
    let langs = LanguageRegistry::standard();
    StatusStack::build(&langs, Path::new("/repo"), vec![entry], FILE_CONTEXT, None)
}

/// The files view's caption reads the selected row's path, its two sides as
/// their labels give them, and its place among every section's rows. An
/// unstaged row compares the index with the tree, an untracked row nothing
/// with the tree, and a row of a rebase's conflict pause ours with theirs. A
/// clean model has no caption.
#[test]
fn the_files_caption_names_the_path_its_sides_and_its_place() {
    let caption = |model: GitStatusModel, selected: isize| {
        let mut panel = GitStatusPanel::default();
        panel.land(model);
        panel.step(selected);
        file_caption(&panel)
    };
    let mut unstaged = model(3);
    unstaged.sections[0].kind = SectionKind::Unstaged;
    let paused = GitStatusModel {
        sections: vec![Section {
            kind: SectionKind::Conflicted,
            rows: vec![
                FileRow {
                    from_pause: true,
                    ..conflicted("/repo/p.rs", 1)
                },
                conflicted("/repo/q.rs", 1),
            ],
        }],
        ..model(0)
    };
    let clean = GitStatusModel {
        sections: Vec::new(),
        ..model(0)
    };
    let pair = |path: &str, rest: &str| Some((path.to_string(), rest.to_string()));

    assert_eq!(
        [
            caption(unstaged, 1),
            caption(with_untracked(model(1)), 1),
            caption(paused, 0),
            caption(model(1), 0),
            caption(clean, 0),
        ],
        [
            pair("1.rs", "index \u{2192} tree \u{b7} file 2 of 3 rows"),
            pair("n.rs", "empty \u{2192} tree \u{b7} file 2 of 2 rows"),
            pair("p.rs", "ours \u{2192} theirs \u{b7} file 1 of 2 rows"),
            pair("0.rs", "HEAD \u{2192} index \u{b7} file 1 of 1 row"),
            None,
        ],
    );
}

/// A path too long for the strip leaves whole, never cut, and the rest of the
/// caption stays. A 180 column window's 131 cell strip gives up `Tab switch`
/// and the dial keys and holds the 60 char path, and a 160 column window's 111
/// cell strip gives up the path too.
#[test]
fn a_path_too_long_for_the_strip_leaves_whole() {
    let strip_words = |width: u16| {
        let mut panel = GitStatusPanel::opened(StatusView::Files);
        panel.land(GitStatusModel {
            sections: vec![Section {
                kind: SectionKind::Conflicted,
                rows: vec![conflicted(LONG_PATH, 1)],
            }],
            ..model(0)
        });
        let (buf, layout) = dead_paint(&mut panel, Rect::new(0, 0, width, 50));
        row_words(
            &buf,
            layout.strip.expect("the largest box holds the strip row"),
        )
    };
    let path = "stoat_tests/tests/editing/action_handlers_split_selection.rs";
    let lead = ["changes", "files", "\u{2502}", "changed", "nodes"];
    let rest = [
        "HEAD", "\u{2192}", "tree", "\u{b7}", "file", "1", "of", "1", "row",
    ];

    assert_eq!(
        [strip_words(180), strip_words(160)],
        [
            [&lead[..], &[path, "\u{b7}"], &rest].concat(),
            [&lead[..], &rest].concat(),
        ],
    );
}

/// The strip's caption follows the view on show. The changes view's counts
/// the files and says what they compare, and the files view's places the
/// selected file among the rows.
#[test]
fn the_caption_follows_the_view() {
    let mut panel = GitStatusPanel::default();
    panel.land(model(2));
    let tail = |panel: &mut GitStatusPanel| {
        let (buf, layout) = dead_paint(panel, Rect::new(0, 0, 160, 50));
        let words = row_words(
            &buf,
            layout.strip.expect("the largest box holds the strip row"),
        );
        words[words.len() - 3..].to_vec()
    };
    let changes = tail(&mut panel);
    panel.view = StatusView::Files;

    assert_eq!(
        [changes, tail(&mut panel)],
        [["staged", "vs", "HEAD"], ["of", "2", "rows"]],
    );
}

/// The first `count` rows of the stack pane that `panel` paints over a 160
/// by 50 window in a dead scene, each as its words a space apart.
fn stack_rows(panel: &mut GitStatusPanel, count: u16) -> Vec<String> {
    let (buf, layout) = dead_paint(panel, Rect::new(0, 0, 160, 50));
    let pane = layout.preview.expect("the largest box holds the stack");
    (pane.y..pane.y + count)
        .map(|y| row_words(&buf, Rect { y, ..pane }).join(" "))
        .collect()
}

/// A paint of `panel` over `area` in the bare theme and a dead scene, and the
/// layout it drew in.
fn dead_paint(panel: &mut GitStatusPanel, area: Rect) -> (Buffer, GitStatusLayout) {
    let mut buf = Buffer::empty(area);
    let mut scene = ApcScene::new();
    scene.set_live(false);
    render_git_status(
        panel,
        &bare_theme(),
        area,
        PreviewDials::shipped(),
        None,
        &mut buf,
        &mut scene,
    );
    let layout = git_status_layout(area, panel.model.as_ref(), false, false).expect("the box fits");
    (buf, layout)
}

/// The stack of `model`'s rows, each file's base `a` against its new `b`, as
/// a build for the model's read holds it.
fn rows_stack(model: &GitStatusModel) -> StatusStack {
    let entries = model
        .sections
        .iter()
        .flat_map(|section| section.rows.iter().map(|row| (section.kind, row)))
        .map(|(section, row)| StackEntry {
            rel: row
                .path
                .strip_prefix(&model.root)
                .unwrap_or(&row.path)
                .into(),
            section,
            kind: row.kind,
            sides: section.patch_sides(),
            base: SideText::Text("a\n".to_string()),
            new: SideText::Text("b\n".to_string()),
        })
        .collect();
    let langs = LanguageRegistry::standard();
    StatusStack::build(&langs, &model.root, entries, STACK_CONTEXT, None)
}

/// The stack paints with the panel's bold and syntax pair whatever the
/// session's dials read. On open the changed nodes read bold in the added
/// color under a shipped session and under one of bold on and syntax off
/// alike, and a pair of bold off and syntax on bolds no cell and paints the
/// `fn` keyword in the theme's keyword color.
#[test]
fn the_stack_paints_the_panel_s_pair_whatever_the_session_holds() {
    let theme = ermine_night();
    let keyword = theme.get("syntax.keyword").fg.expect("a keyword color");
    let added = theme.get(scope::DIFF_ADDED).fg.expect("an added color");
    let mut panel = GitStatusPanel::default();
    panel.land(model(1));
    panel.show_stack(keyword_stack(keyword));
    let session = PreviewDials {
        paint: DiffDials {
            bold: true,
            syntax: false,
            ..DiffDials::shipped()
        },
        syntax: false,
    };
    let shipped = new_half(&mut panel, &theme, PreviewDials::shipped());
    let pressed = new_half(&mut panel, &theme, session);
    panel.dials = StatusDials {
        bold: false,
        syntax: true,
    };
    let turned = new_half(&mut panel, &theme, PreviewDials::shipped());
    let bold = |cells: &[(String, Color, bool)]| -> Vec<(String, Color)> {
        cells
            .iter()
            .filter(|(_, _, bold)| *bold)
            .map(|(symbol, fg, _)| (symbol.clone(), *fg))
            .collect()
    };

    assert_eq!(
        (
            shipped == pressed,
            bold(&shipped),
            bold(&turned),
            turned[5..7].to_vec()
        ),
        (
            true,
            ["f", "n", "(", ")", "{", "}"]
                .map(|symbol| (symbol.to_string(), added))
                .to_vec(),
            Vec::new(),
            ["f", "n"]
                .map(|symbol| (symbol.to_string(), keyword, false))
                .to_vec(),
        ),
    );
}

/// The stack of `0.rs`, its one line `mod b {}` made `fn b() {}`, with the
/// new side's `fn` in `keyword`.
fn keyword_stack(keyword: Color) -> StatusStack {
    let entry = StackEntry {
        rel: "0.rs".into(),
        section: SectionKind::Staged,
        kind: RowKind::Modified,
        sides: SectionKind::Staged.patch_sides(),
        base: SideText::Text("mod b {}\n".to_string()),
        new: SideText::Text("fn b() {}\n".to_string()),
    };
    let langs = LanguageRegistry::standard();
    let mut stack =
        StatusStack::build(&langs, Path::new("/repo"), vec![entry], STACK_CONTEXT, None);
    let style = HighlightStyle {
        foreground: Some(keyword),
        ..HighlightStyle::default()
    };
    stack.document.files[0].buffer_highlights = Some(Arc::new(vec![vec![(0..2, style)]]));
    stack
}

/// The `(symbol, fg, bold)` of every cell of the stack's first changed row
/// past its divider, as `panel` paints over a 160 by 50 window in `theme` and
/// a dead scene under the session's `dials`.
fn new_half(
    panel: &mut GitStatusPanel,
    theme: &Theme,
    dials: PreviewDials,
) -> Vec<(String, Color, bool)> {
    let area = Rect::new(0, 0, 160, 50);
    let mut buf = Buffer::empty(area);
    let mut scene = ApcScene::new();
    scene.set_live(false);
    render_git_status(panel, theme, area, dials, None, &mut buf, &mut scene);
    let pane = git_status_layout(area, panel.model.as_ref(), false, false)
        .and_then(|layout| layout.preview)
        .expect("the largest box holds the stack");
    let y = pane.y + 1;
    let divider = (pane.x..pane.right())
        .find(|&x| buf[(x, y)].symbol() == "\u{2502}")
        .expect("the row's divider");
    (divider + 1..pane.right())
        .map(|x| {
            let cell = &buf[(x, y)];
            let bold = cell.modifier.contains(Modifier::BOLD);
            (cell.symbol().to_string(), cell.fg, bold)
        })
        .collect()
}

/// The modal opens with one blank list row before the first read lands, and a
/// window with no room for the box's least 60 columns holds none.
#[test]
fn the_modal_opens_before_the_read_and_not_in_a_narrow_window() {
    assert_eq!(
        (
            git_status_layout(Rect::new(0, 0, 80, 20), None, false, false)
                .map(|layout| layout.modal),
            git_status_layout(Rect::new(0, 0, 61, 20), Some(&model(1)), false, false),
        ),
        (Some(Rect::new(2, 4, 76, 6)), None),
    );
}

#[test]
fn the_header_names_each_divergence_as_the_board_does() {
    let texts: Vec<String> = [
        Divergence::Equal("origin/main".to_string()),
        Divergence::AheadBehind(7, 2),
        Divergence::AheadBehind(1, 0),
        Divergence::AheadBehind(0, 3),
        Divergence::Detached("3e9f0aa".to_string()),
        Divergence::Rebase {
            done: 3,
            total: 7,
            onto: "main".to_string(),
        },
        Divergence::Unknown,
    ]
    .iter()
    .map(divergence_text)
    .collect();
    assert_eq!(
        texts,
        [
            "= origin/main",
            "\u{2191}7 \u{2193}2",
            "\u{2191}1",
            "\u{2193}3",
            "detached at 3e9f0aa",
            "3 / 7 onto main",
            "",
        ],
    );
}

/// The header's measure follows a branch's arrows with the branch they
/// measure against, once, and the arrows alone with nothing named. Any other
/// divergence reads as it stands.
#[test]
fn the_header_measures_against_the_named_branch() {
    let measure = |divergence, upstream: &str| {
        header_measure(&GitStatusModel {
            divergence,
            upstream: upstream.to_string(),
            ..model(0)
        })
    };
    let rebase = Divergence::Rebase {
        done: 3,
        total: 7,
        onto: "main".to_string(),
    };

    assert_eq!(
        [
            measure(Divergence::Equal("origin/main".to_string()), "origin/main"),
            measure(Divergence::AheadBehind(7, 2), "origin/ermine-tokens"),
            measure(Divergence::AheadBehind(1, 0), "vs main"),
            measure(Divergence::AheadBehind(0, 3), ""),
            measure(Divergence::Detached("3e9f0aa".to_string()), ""),
            measure(rebase, ""),
            measure(Divergence::Unknown, ""),
        ],
        [
            "= origin/main",
            "\u{2191}7 \u{2193}2 vs origin/ermine-tokens",
            "\u{2191}1 vs main",
            "\u{2193}3",
            "detached at 3e9f0aa",
            "3 / 7 onto main",
            "",
        ],
    );
}

/// The header's title reads `HEAD` after the branch glyph when HEAD is
/// detached, and ends at the branch when there is nothing to measure against.
#[test]
fn the_header_title_reads_head_when_detached() {
    let theme = bare_theme();
    let texts = |branch: Option<&str>, divergence| {
        let model = GitStatusModel {
            branch: branch.map(String::from),
            divergence,
            ..model(0)
        };
        header_title(&model, &theme)
            .into_iter()
            .map(|(text, _)| text)
            .collect::<Vec<_>>()
    };

    assert_eq!(
        [
            texts(None, Divergence::Detached("3e9f0aa".to_string())),
            texts(Some("main"), Divergence::Unknown),
        ],
        [
            vec!["\u{2387}", "HEAD", "detached at 3e9f0aa"],
            vec!["\u{2387}", "main"],
        ],
    );
}

/// The header totals the board's seven rows as the board does, each part in
/// its color: the distinct files, the tracked lines, and the untracked lines
/// behind a divider. With no untracked section the total ends after the
/// deleted lines, and a clean tree takes no total.
#[test]
fn the_header_totals_the_repo_in_the_git_status_colors() {
    let (config, _) = stoat_config::parse(
        r##"theme t {
            ui.text.fg = "#010101";
            ui.text.muted.fg = "#020202";
            diff.added.fg = "#030303";
            diff.deleted.fg = "#040404";
            ui.modal.picker.fg = "#050505";
        }"##,
    );
    let theme = Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads");
    let mut tracked = board_model();
    tracked.sections.truncate(2);
    let clean = GitStatusModel {
        sections: Vec::new(),
        ..model(0)
    };
    let fg = |n: u8| Style::default().fg(Color::Rgb(n, n, n));
    let bold = |n: u8| fg(n).add_modifier(Modifier::BOLD);
    let spans = |spans: &[(&str, Style)]| {
        spans
            .iter()
            .map(|&(text, style)| (text.to_string(), style))
            .collect::<Vec<_>>()
    };

    assert_eq!(
        [&board_model(), &tracked, &clean].map(|model| header_total(model, &theme)),
        [
            spans(&[
                ("total ", fg(2)),
                ("6 files", bold(1)),
                (" +46", bold(3)),
                (" \u{2212}9", bold(4)),
                (" \u{2502} ", fg(5)),
                ("68", bold(1)),
                (" untracked lines", fg(2)),
            ]),
            spans(&[
                ("total ", fg(2)),
                ("4 files", bold(1)),
                (" +46", bold(3)),
                (" \u{2212}9", bold(4)),
            ]),
            Vec::new(),
        ],
    );
}

#[test]
fn each_row_tail_reads_as_the_board_draws_it() {
    let row = |kind, note, added, deleted| FileRow {
        path: PathBuf::from("/repo/a.rs"),
        kind,
        note,
        lines: LineCount { added, deleted },
        also_in: None,
        from_pause: false,
    };
    let tails = [
        row(RowKind::Unmerged, Note::Open { open: 2, total: 4 }, 0, 0),
        row(RowKind::Modified, Note::Resolved, 3, 1),
        row(RowKind::Modified, Note::TookOurs, 0, 0),
        row(RowKind::Modified, Note::TookTheirs, 0, 0),
        row(RowKind::Modified, Note::None, 5, 6),
        row(RowKind::Added, Note::None, 6, 0),
        row(RowKind::Deleted, Note::None, 0, 3),
        row(RowKind::Renamed, Note::None, 0, 0),
        row(RowKind::Untracked, Note::None, 42, 0),
        row(RowKind::Untracked, Note::None, 1, 0),
        row(RowKind::Untracked, Note::None, 0, 0),
    ]
    .map(|file| row_tail(&file));
    let note = |text: &str, scope| RowTail::Note(text.to_string(), scope);
    let counts = |plus: &str, minus: &str| RowTail::Counts(plus.to_string(), minus.to_string());
    let lines = |text: &str| RowTail::Lines(text.to_string());

    assert_eq!(
        tails,
        [
            note("2 / 4 open", scope::VCS_STATUS_CONFLICTED),
            note("resolved", scope::VCS_STATUS_STAGED),
            note("took ours", scope::VCS_STATUS_STAGED),
            note("took theirs", scope::VCS_STATUS_STAGED),
            counts("+5", "\u{2212}6"),
            counts("+6", ""),
            counts("", "\u{2212}3"),
            counts("", ""),
            lines("42 lines"),
            lines("1 line"),
            lines("0 lines"),
        ],
    );
}

/// A row sets its added and deleted lines in two right-aligned columns, a side
/// with no line leaving its column blank, and an untracked row ends in its line
/// count.
#[test]
fn a_row_sets_its_counts_in_two_right_columns() {
    let mut status = model(3);
    status.sections[0].kind = SectionKind::Unstaged;
    for (row, (added, deleted)) in status.sections[0]
        .rows
        .iter_mut()
        .zip([(5, 6), (14, 2), (2, 0)])
    {
        row.lines = LineCount { added, deleted };
    }
    let untracked = FileRow {
        kind: RowKind::Untracked,
        lines: LineCount {
            added: 42,
            deleted: 0,
        },
        ..status.sections[0].rows[0].clone()
    };
    status.sections.push(Section {
        kind: SectionKind::Untracked,
        rows: vec![untracked],
    });
    let mut panel = GitStatusPanel::default();
    panel.land(status);
    let (buf, list) = paint(&mut panel, &bare_theme(), Rect::new(0, 0, 160, 50));
    let tail = |y| {
        (list.right() - 10..list.right())
            .map(|x| buf[(x, y)].symbol())
            .collect::<String>()
    };

    assert_eq!(
        [
            tail(list.y + 1),
            tail(list.y + 2),
            tail(list.y + 3),
            tail(list.y + 5),
        ],
        [
            "   +5   \u{2212}6",
            "  +14   \u{2212}2",
            "   +2     ",
            "  42 lines",
        ],
    );
}

/// A row's counts draw in the added and the deleted colors, the minus column
/// ending 8 px short of the row's right edge and the plus column 8 px before
/// the minus column's four chars. A side that changes no line draws no run.
#[test]
fn the_counts_draw_in_the_added_and_deleted_colors() {
    let mut status = model(2);
    status.sections[0].kind = SectionKind::Unstaged;
    status.sections[0].rows[0].lines = LineCount {
        added: 5,
        deleted: 6,
    };
    status.sections[0].rows[1].lines = LineCount {
        added: 6,
        deleted: 0,
    };
    let mut panel = GitStatusPanel::default();
    panel.land(status);
    let theme = ermine_night();
    let area = Rect::new(0, 0, 160, 50);
    let mut scene = ApcScene::new();
    render_git_status(
        &mut panel,
        &theme,
        area,
        PreviewDials::shipped(),
        None,
        &mut Buffer::empty(area),
        &mut scene,
    );

    let list = git_status_layout(area, panel.model.as_ref(), false, false)
        .expect("the box fits")
        .list;
    let scale = theme.type_scale(TypeRole::Caption);
    let advance = |chars| text_run::advance_sixteenths(chars, scale) as i16;
    let right = list.right() as i16 * 16;
    let first_row = (list.y + 1) as i16 * 16;
    let commands = decode_stream(scene.buffer());
    let empty = commands
        .iter()
        .filter(|command| matches!(command, Command::TextRun(run) if run.text.is_empty()))
        .count();
    let runs: Vec<(String, [u8; 3], i16)> = commands
        .into_iter()
        .filter_map(|command| match command {
            Command::TextRun(run)
                if run.row == first_row && (run.text == "+5" || run.text == "\u{2212}6") =>
            {
                let end = run.col + advance(run.text.chars().count());
                Some((run.text, run.color, end))
            },
            _ => None,
        })
        .collect();
    assert_eq!(
        (empty, runs),
        (
            0,
            vec![
                (
                    "+5".to_string(),
                    [0x8f, 0xd1, 0x8a],
                    right - 14 - advance(4) - 14
                ),
                ("\u{2212}6".to_string(), [0xf2, 0x77, 0x7f], right - 14),
            ],
        ),
    );
}

/// A row keeps its tail's columns clear of its path, so a path one char
/// longer than the room they leave breaks onto a second line, beside counts
/// and beside a line count alike.
///
/// The 42 column list leaves a path 42 - 6 - 10 = 26 cells.
#[test]
fn a_row_keeps_its_tail_clear_of_its_path() {
    let lines = |kind, chars| {
        let file = FileRow {
            path: PathBuf::from("/repo").join("a".repeat(chars)),
            kind,
            note: Note::None,
            lines: LineCount {
                added: 42,
                deleted: 0,
            },
            also_in: None,
            from_pause: false,
        };
        row_lines(&file, Path::new("/repo"), 42)
    };

    assert_eq!(
        [
            lines(RowKind::Modified, 26),
            lines(RowKind::Modified, 27),
            lines(RowKind::Untracked, 26),
            lines(RowKind::Untracked, 27),
        ],
        [1, 2, 1, 2],
    );
}

/// The banner's rows come out of the body, so with a banner the paint scrolls
/// further to keep the same row in view.
///
/// At 70 by 30 the list holds ten rows. With no banner the section's head
/// and nine files show the last of twelve from the fourth on, and the banner
/// leaves the head and six files, from the seventh on.
#[test]
fn the_banner_rows_come_out_of_the_body_the_scroll_keeps() {
    let theme = bare_theme();
    let top = |op: Option<OpBanner>| {
        let mut panel = GitStatusPanel::default();
        panel.land(GitStatusModel { op, ..model(12) });
        panel.selected = 11;
        let area = Rect::new(0, 0, 70, 30);
        let mut buf = Buffer::empty(area);
        render_git_status(
            &mut panel,
            &theme,
            area,
            PreviewDials::shipped(),
            None,
            &mut buf,
            &mut ApcScene::new(),
        );
        panel.top
    };
    let banner = OpBanner {
        kind: OpKind::Merge,
        head: String::new(),
        message: String::new(),
        detail: String::new(),
        keys: Vec::new(),
    };

    assert_eq!((top(None), top(Some(banner))), (3, 6));
}

/// The banner's tag chip and each section's label draw bold, as the boards
/// draw them, and no other run of the panel does.
#[test]
fn the_banner_chip_and_the_section_label_draw_bold() {
    let theme = ermine_night();
    let mut panel = GitStatusPanel::default();
    panel.land(GitStatusModel {
        op: Some(OpBanner {
            kind: OpKind::Merge,
            head: "feature".to_string(),
            message: "merge feature".to_string(),
            detail: String::new(),
            keys: Vec::new(),
        }),
        ..model(2)
    });
    let area = Rect::new(0, 0, 70, 40);
    let mut scene = ApcScene::new();
    render_git_status(
        &mut panel,
        &theme,
        area,
        PreviewDials::shipped(),
        None,
        &mut Buffer::empty(area),
        &mut scene,
    );

    let bold: Vec<String> = decode_stream(scene.buffer())
        .into_iter()
        .filter_map(|command| match command {
            Command::TextRun(run) if run.bold => Some(run.text),
            _ => None,
        })
        .collect();
    assert_eq!(bold, ["MERGE", "\u{271a} STAGED"]);
}

/// Each row leads with its File Kind Tag, and an unmerged row with `unm`.
#[test]
fn each_row_leads_with_its_kind_tag() {
    let kinds = [
        RowKind::Unmerged,
        RowKind::Modified,
        RowKind::Added,
        RowKind::Deleted,
        RowKind::Renamed,
        RowKind::Untracked,
    ];
    let mut status = model(kinds.len());
    status.sections[0].kind = SectionKind::Unstaged;
    for (row, kind) in status.sections[0].rows.iter_mut().zip(kinds) {
        row.kind = kind;
    }
    let mut panel = GitStatusPanel::default();
    panel.land(status);
    let (buf, list) = paint(&mut panel, &bare_theme(), Rect::new(0, 0, 160, 50));
    let tags: Vec<String> = (1..=6)
        .map(|row| {
            (2..5)
                .map(|x| buf[(list.x + x, list.y + row)].symbol())
                .collect()
        })
        .collect();

    assert_eq!(tags, ["unm", "mod", "new", "del", "mov", "unt"]);
}

/// A row's File Kind Tag stands on its box at the board's 15 px, past the bar
/// 4 px in, and reads at the Small scale on the box's color.
///
/// This crate's test build draws every scale at a full cell, so the box holds
/// 9 sixteenths of pad on each side of three cells of text.
#[test]
fn a_kind_tag_stands_on_its_box() {
    let mut panel = GitStatusPanel::default();
    panel.land(model(2));
    let area = Rect::new(0, 0, 160, 50);
    let mut scene = ApcScene::new();
    render_git_status(
        &mut panel,
        &ermine_night(),
        area,
        PreviewDials::shipped(),
        None,
        &mut Buffer::empty(area),
        &mut scene,
    );

    let commands = decode_stream(scene.buffer());
    let bars: Vec<_> = commands
        .iter()
        .filter_map(|command| match command {
            Command::Bar(bar) if bar.y == 97 || (bar.x, bar.y) == (55, 96) => {
                Some((bar.x, bar.y, bar.width, bar.height, bar.color))
            },
            _ => None,
        })
        .collect();
    let tag = commands.iter().find_map(|command| match command {
        Command::TextRun(run) if run.text == "mod" && run.row == 96 => {
            Some((run.col, run.scale, run.color, run.bg, run.bold))
        },
        _ => None,
    });
    assert_eq!(
        (bars, tag),
        (
            vec![
                (55, 96, 5, 16, [0x8f, 0xd1, 0x8a]),
                (75, 97, 66, 14, [0x1f, 0x2a, 0x3d]),
            ],
            Some((84, 256, [0x7f, 0xb0, 0xff], Some([0x1f, 0x2a, 0x3d]), false)),
        ),
    );
}

/// An untracked row's bar blends toward the list's ground, fainter than a
/// tracked row's, as the board draws it at 0.55 opacity. The second row reads
/// the Island's ground, past the selected first row's fill.
#[test]
fn an_untracked_row_bar_is_fainter() {
    let mut status = model(2);
    status.sections[0].kind = SectionKind::Untracked;
    let mut panel = GitStatusPanel::default();
    panel.land(status);
    let area = Rect::new(0, 0, 160, 50);
    let mut scene = ApcScene::new();
    scene.set_nudge_protocol(true);
    render_git_status(
        &mut panel,
        &ermine_night(),
        area,
        PreviewDials::shipped(),
        None,
        &mut Buffer::empty(area),
        &mut scene,
    );

    let bar = decode_stream(scene.buffer())
        .into_iter()
        .find_map(|command| match command {
            Command::Bar(bar) if (bar.x, bar.y) == (55, 7 * 16) => Some(bar.color),
            _ => None,
        });
    assert_eq!(
        bar,
        Some(dim_rgb([0xf2, 0x77, 0x7f], [0x17, 0x19, 0x1e], 0.45))
    );
}

/// Without RGB colors to blend, a cell paint dims an untracked row's bar
/// glyph and leaves a tracked row's as it is.
#[test]
fn a_cell_paint_dims_an_untracked_row_bar() {
    let mut status = model(1);
    let file = status.sections[0].rows[0].clone();
    status.sections.push(Section {
        kind: SectionKind::Untracked,
        rows: vec![file],
    });
    let mut panel = GitStatusPanel::default();
    panel.land(status);
    let (buf, list) = paint(&mut panel, &bare_theme(), Rect::new(0, 0, 160, 50));

    assert_eq!(
        [list.y + 1, list.y + 3].map(|y| buf[(list.x, y)].modifier),
        [Modifier::empty(), Modifier::DIM],
    );
}

/// An unmerged row's `unm` tag takes the conflict chip's box and text, or its
/// text alone in the conflicted section's color where the theme gives the
/// chip no style.
#[test]
fn an_unmerged_row_tag_takes_the_conflict_chip() {
    let (config, _) = stoat_config::parse(r##"theme t { vcs.status.conflicted.fg = "#010203"; }"##);
    let unchipped = Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads");
    let tag = |theme: &Theme| {
        let (text, style) = row_tag(RowKind::Unmerged, theme);
        (text, style.fg, style.bg)
    };

    assert_eq!(
        [tag(&ermine_night()), tag(&unchipped)],
        [
            (
                "unm",
                Some(Color::Rgb(0xf2, 0x77, 0x7f)),
                Some(Color::Rgb(0x33, 0x20, 0x1f)),
            ),
            ("unm", Some(Color::Rgb(1, 2, 3)), None),
        ],
    );
}

/// Each section head reads its edge, its glyph and caps label, its file count,
/// what the section compares, its key, and its totals at the right, as the
/// Sections board draws them. In the 42 cell list the totals leave no room for
/// the compare text, which the 64 cell list of the compact box still shows.
#[test]
fn a_section_head_reads_its_label_count_compare_and_key() {
    let mut status = model(2);
    let rows = &mut status.sections[0].rows;
    rows[0].lines = LineCount {
        added: 6,
        deleted: 1,
    };
    rows[1].lines = LineCount {
        added: 19,
        deleted: 0,
    };
    let file = rows[0].clone();
    status.sections.extend([
        Section {
            kind: SectionKind::Unstaged,
            rows: vec![FileRow {
                lines: LineCount {
                    added: 21,
                    deleted: 8,
                },
                ..file.clone()
            }],
        },
        Section {
            kind: SectionKind::Untracked,
            rows: vec![FileRow {
                kind: RowKind::Untracked,
                lines: LineCount {
                    added: 68,
                    deleted: 0,
                },
                ..file
            }],
        },
    ]);
    let heads = |width| {
        let mut panel = GitStatusPanel::default();
        panel.land(status.clone());
        let (buf, list) = paint(&mut panel, &bare_theme(), Rect::new(0, 0, width, 50));
        let text = |y| {
            (list.left()..list.right())
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        };
        [text(list.y), text(list.y + 3), text(list.y + 5)]
    };
    let [compact, ..] = heads(70);

    assert_eq!(
        (heads(160), compact),
        (
            [
                "\u{258e} \u{271a} STAGED 2 files     u unstage  +25   \u{2212}1",
                "\u{258e} \u{270e} UNSTAGED 1 file      s stage  +21   \u{2212}8",
                "\u{258e} ? UNTRACKED 1 file       s add  68 lines",
            ]
            .map(String::from),
            "\u{258e} \u{271a} STAGED 2 files vs HEAD                   u unstage  +25   \u{2212}1"
                .to_string(),
        ),
    );
}

/// The Changes board's seven rows: two staged, three unstaged, and two
/// untracked, with `stoat/src/theme.rs` in both tracked sections.
fn board_model() -> GitStatusModel {
    let file = |rel: &str, kind, added, deleted| FileRow {
        path: PathBuf::from("/repo").join(rel),
        kind,
        note: Note::None,
        lines: LineCount { added, deleted },
        also_in: None,
        from_pause: false,
    };
    GitStatusModel {
        sections: vec![
            Section {
                kind: SectionKind::Staged,
                rows: vec![
                    file("stoat/src/render/diff_status.rs", RowKind::Added, 19, 0),
                    file("stoat/src/theme.rs", RowKind::Modified, 6, 1),
                ],
            },
            Section {
                kind: SectionKind::Unstaged,
                rows: vec![
                    file("config.stcfg", RowKind::Modified, 14, 2),
                    file("stoat/src/render/chrome.rs", RowKind::Modified, 5, 6),
                    file("stoat/src/theme.rs", RowKind::Modified, 2, 0),
                ],
            },
            Section {
                kind: SectionKind::Untracked,
                rows: vec![
                    file(
                        "stoat_tests/tests/paint/minimap_diff_status_row.rs",
                        RowKind::Untracked,
                        26,
                        0,
                    ),
                    file("themes/ermine-night.json", RowKind::Untracked, 42, 0),
                ],
            },
        ],
        ..model(0)
    }
}

/// A section head draws its totals bold in its rows' count columns, its plus
/// total ending where its rows' plus counts end, and the untracked head draws
/// its line count bold.
#[test]
fn a_section_head_totals_draw_bold_in_the_row_columns() {
    let mut panel = GitStatusPanel::default();
    panel.land(board_model());
    let area = Rect::new(0, 0, 160, 50);
    let mut scene = ApcScene::new();
    render_git_status(
        &mut panel,
        &ermine_night(),
        area,
        PreviewDials::shipped(),
        None,
        &mut Buffer::empty(area),
        &mut scene,
    );

    let runs: Vec<(String, i16, i16, bool, u16)> = decode_stream(scene.buffer())
        .into_iter()
        .filter_map(|command| match command {
            Command::TextRun(run) => Some((run.text, run.col, run.row, run.bold, run.scale)),
            _ => None,
        })
        .collect();
    let run = |text: &str| {
        runs.iter()
            .find(|run| run.0 == text)
            .expect("the run draws")
    };
    let bold_beside = |label: &str| {
        let row = run(label).2;
        let mut bold: Vec<(i16, &str)> = runs
            .iter()
            .filter(|run| run.3 && run.2 == row)
            .map(|run| (run.1, run.0.as_str()))
            .collect();
        bold.sort();
        bold.into_iter().map(|(_, text)| text).collect::<Vec<_>>()
    };
    let end = |text: &str| {
        let run = run(text);
        run.1 + text_run::advance_sixteenths(run.0.chars().count(), run.4) as i16
    };

    assert_eq!(
        (
            bold_beside("\u{271a} STAGED"),
            bold_beside("? UNTRACKED"),
            end("+25"),
        ),
        (
            vec!["\u{271a} STAGED", "+25", "\u{2212}1"],
            vec!["? UNTRACKED", "68 lines"],
            end("+6"),
        ),
    );
}

/// A section head draws its band under a gap that shows the list's Island,
/// with its edge in the section's color at the band's left.
#[test]
fn a_section_head_bands_its_row_under_a_gap() {
    let mut panel = GitStatusPanel::default();
    panel.land(model(2));
    let area = Rect::new(0, 0, 160, 50);
    let mut scene = ApcScene::new();
    render_git_status(
        &mut panel,
        &ermine_night(),
        area,
        PreviewDials::shipped(),
        None,
        &mut Buffer::empty(area),
        &mut scene,
    );

    let bars: Vec<_> = decode_stream(scene.buffer())
        .into_iter()
        .filter_map(|command| match command {
            Command::Bar(bar) if bar.y == 5 * 16 + 4 => {
                Some((bar.x, bar.y, bar.width, bar.height, bar.color))
            },
            _ => None,
        })
        .collect();
    assert_eq!(
        bars,
        [
            (48, 84, 672, 12, [0x18, 0x24, 0x1b]),
            (48, 84, 5, 12, [0x8f, 0xd1, 0x8a]),
        ],
    );
}

/// A section of `kind` holding one file.
fn one_file(kind: SectionKind) -> Section {
    Section {
        kind,
        rows: model(1).sections[0].rows.clone(),
    }
}

/// A head too narrow for every part keeps its count and drops its compare
/// text, the first part that would run into its key, which stands left of the
/// totals' columns. The band tints every cell of the row in a cell paint.
#[test]
fn a_cell_head_drops_the_part_that_would_meet_its_keys() {
    let (config, _) =
        stoat_config::parse(r##"theme t { vcs.status.band.unstaged.bg = "#010203"; }"##);
    let theme = Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads");
    let row = Rect::new(0, 0, 40, 1);
    let mut buf = Buffer::empty(row);
    Painter {
        theme: &theme,
        buf: &mut buf,
        scene: &mut ApcScene::new(),
        live: false,
        caption: 256,
        small: 256,
    }
    .section_head(row, &one_file(SectionKind::Unstaged));

    assert_eq!(
        (
            (0..40).map(|x| buf[(x, 0)].symbol()).collect::<String>(),
            (0..40).map(|x| buf[(x, 0)].bg).collect::<Vec<_>>(),
        ),
        (
            "\u{258e} \u{270e} UNSTAGED 1 file    s stage          ".to_string(),
            vec![Color::Rgb(1, 2, 3); 40],
        ),
    );
}

/// A live head's runs sit two sixteenths under the row's middle, centered in
/// the band. Its keys stand in from the right edge and from each other by the
/// head's pad, and a count that would run into them drops out.
///
/// At a full-cell scale each char advances 16 sixteenths, so the 36 cell row
/// ends at 576 and `t theirs` ends at 562. `o ours` ends 14 short of 434,
/// where `t` starts, and the count would end at 316, within 14 of 324.
#[test]
fn a_live_head_places_its_runs_and_drops_what_meets_its_keys() {
    let theme = bare_theme();
    let row = Rect::new(0, 0, 36, 1);
    let mut scene = ApcScene::new();
    Painter {
        theme: &theme,
        buf: &mut Buffer::empty(row),
        scene: &mut scene,
        live: true,
        caption: 256,
        small: 256,
    }
    .section_head(row, &one_file(SectionKind::Conflicted));

    let runs: Vec<(String, i16, i16)> = decode_stream(scene.buffer())
        .into_iter()
        .filter_map(|command| match command {
            Command::TextRun(run) => Some((run.text, run.col, run.row)),
            _ => None,
        })
        .collect();
    assert_eq!(
        runs,
        [
            ("t", 434, 2),
            (" theirs", 450, 2),
            ("o", 324, 2),
            (" ours", 340, 2),
            ("! CONFLICTED", 14, 2),
        ]
        .map(|(text, col, row)| (text.to_string(), col, row)),
    );
}

/// The header reads the modal's label, the branch, how far it has moved
/// against the branch it is measured from, and the repo total, and the key line
/// reads the modal's keys in the board's order.
#[test]
fn the_header_and_the_key_line_frame_the_rows() {
    let (buf, layout) = ahead_frame(Rect::new(0, 0, 160, 50));

    assert_eq!(
        (
            row_words(&buf, layout.inner),
            row_words(&buf, layout.footer)
        ),
        (
            [
                "git",
                "status",
                "\u{2387}",
                "main",
                "\u{2191}1",
                "vs",
                "main",
                "total",
                "2",
                "files",
            ]
            .map(String::from)
            .to_vec(),
            [
                "j", "k", "file", "Tab", "changes", "/", "files", "s", "stage", "u", "unstage",
                "Enter", "open", "C", "commit", "C-d", "C-u", "scroll", "Esc", "close",
            ]
            .map(String::from)
            .to_vec(),
        ),
    );
}

/// A key line too narrow for every hint keeps the hints that fit and drops
/// the rest whole. At 80 columns the 72 cell line holds the first six hints,
/// 71 cells, and not the seventh, which would end at 87.
#[test]
fn a_narrow_key_line_drops_its_last_hints_whole() {
    let (buf, layout) = ahead_frame(Rect::new(0, 0, 80, 40));

    assert_eq!(
        row_words(&buf, layout.footer),
        [
            "j", "k", "file", "Tab", "changes", "/", "files", "s", "stage", "u", "unstage",
            "Enter", "open", "C", "commit",
        ],
    );
}

/// A dead paint over `area` of two staged files on a branch one commit ahead
/// of `main`, and the layout it drew in.
fn ahead_frame(area: Rect) -> (Buffer, GitStatusLayout) {
    let mut panel = GitStatusPanel::default();
    panel.land(GitStatusModel {
        divergence: Divergence::AheadBehind(1, 0),
        upstream: "vs main".to_string(),
        ..model(2)
    });
    let mut buf = Buffer::empty(area);
    let mut scene = ApcScene::new();
    scene.set_live(false);
    render_git_status(
        &mut panel,
        &bare_theme(),
        area,
        PreviewDials::shipped(),
        None,
        &mut buf,
        &mut scene,
    );
    let layout = git_status_layout(area, panel.model.as_ref(), false, false).expect("the box fits");
    (buf, layout)
}

/// The words that `buf` holds along the first row of `row`.
fn row_words(buf: &Buffer, row: Rect) -> Vec<String> {
    let text: String = (row.left()..row.right())
        .map(|x| buf[(x, row.y)].symbol())
        .collect();
    text.split_whitespace().map(String::from).collect()
}

/// Under the plate look the compact box's rows stand on one Island, in from
/// the plate on both sides.
#[test]
fn under_the_plate_the_rows_stand_on_one_island() {
    let (layout, islands) = islands_over(Rect::new(0, 0, 70, 40), false, false);
    assert_eq!(
        islands,
        [(
            layout.list,
            [ISLAND_TOP, ISLAND_SIDE, ISLAND_BOTTOM, ISLAND_SIDE]
        )],
    );
}

/// Under the plate look the largest box's list and stack stand on two
/// Islands, with the gap between them on the list's right and the stack's
/// left. The strip row over the stack stands on the plate.
#[test]
fn under_the_plate_the_list_and_the_stack_stand_on_two_islands() {
    let (layout, islands) = islands_over(Rect::new(0, 0, 160, 50), false, false);
    let pane = layout.preview.expect("the largest box holds the stack");
    assert_eq!(
        islands,
        [
            (
                layout.list,
                [ISLAND_TOP, ISLAND_GAP, ISLAND_BOTTOM, ISLAND_SIDE]
            ),
            (pane, [ISLAND_TOP, ISLAND_SIDE, ISLAND_BOTTOM, ISLAND_GAP]),
        ],
    );
}

/// Under the plate look the stack's minimap strip stands on an Island of
/// its own right of the stack's, and the stack's Island takes the gap on
/// both of its sides.
#[test]
fn under_the_plate_the_strip_stands_on_its_own_island() {
    let (layout, islands) = islands_over(Rect::new(0, 0, 160, 50), true, false);
    let (pane, strip) = layout
        .preview
        .zip(layout.minimap)
        .expect("the largest box holds the stack and its strip");
    assert_eq!(
        islands,
        [
            (
                layout.list,
                [ISLAND_TOP, ISLAND_GAP, ISLAND_BOTTOM, ISLAND_SIDE]
            ),
            (pane, [ISLAND_TOP, ISLAND_GAP, ISLAND_BOTTOM, ISLAND_GAP]),
            (strip, [ISLAND_TOP, ISLAND_SIDE, ISLAND_BOTTOM, ISLAND_GAP]),
        ],
    );
}

/// Beside a stack at Preview Scale the list's Island takes the list's 60
/// columns, and the stack's Island starts at column 64, past the gap.
#[test]
fn under_the_plate_the_list_island_beside_a_scaled_stack_takes_sixty_columns() {
    let (_, islands) = islands_over(Rect::new(0, 0, 160, 50), false, true);
    assert_eq!(
        islands,
        [
            (
                Rect::new(3, 5, 60, 41),
                [ISLAND_TOP, ISLAND_GAP, ISLAND_BOTTOM, ISLAND_SIDE]
            ),
            (
                Rect::new(64, 6, 93, 40),
                [ISLAND_TOP, ISLAND_SIDE, ISLAND_BOTTOM, ISLAND_GAP]
            ),
        ],
    );
}

/// The Islands of the plate paint of two listed files over `area`, with the
/// stack's minimap strip when `minimap` holds and the stack at Preview Scale
/// when `scaled` holds, and the layout the paint drew them in.
fn islands_over(
    area: Rect,
    minimap: bool,
    scaled: bool,
) -> (GitStatusLayout, Vec<(Rect, [Edge; 4])>) {
    let theme = ermine_night();
    let mut panel = GitStatusPanel::default();
    panel.land(model(2));
    let mut scene = ApcScene::new();
    scene.set_nudge_protocol(true);
    scene.set_scaled_cell(scaled.then_some([9, 18]));
    render_git_status(
        &mut panel,
        &theme,
        area,
        PreviewDials::shipped(),
        minimap.then(|| status_minimap(([0; 4], [0; 4], 0), &[], 1)),
        &mut Buffer::empty(area),
        &mut scene,
    );

    let layout =
        git_status_layout(area, panel.model.as_ref(), minimap, scaled).expect("the box fits");
    (layout, test_fixture::plate_islands(&theme, &scene))
}

/// The 60 char path that is too long for the room its note leaves in the 42
/// column list.
const LONG_PATH: &str = "/repo/stoat_tests/tests/editing/action_handlers_split_selection.rs";

/// A conflicted file at `path` with `open` of its three chunks open.
fn conflicted(path: &str, open: usize) -> FileRow {
    FileRow {
        path: PathBuf::from(path),
        kind: RowKind::Unmerged,
        note: Note::Open { open, total: 3 },
        lines: LineCount::default(),
        also_in: None,
        from_pause: false,
    }
}

/// A panel of one conflicted section of [`LONG_PATH`] and `b.rs`.
fn wrapped_panel() -> GitStatusPanel {
    let mut panel = GitStatusPanel::default();
    panel.land(GitStatusModel {
        sections: vec![Section {
            kind: SectionKind::Conflicted,
            rows: vec![conflicted(LONG_PATH, 3), conflicted("/repo/b.rs", 1)],
        }],
        ..model(0)
    });
    panel
}

/// A paint of `panel` over `area` in `theme`, and the list it drew.
fn paint(panel: &mut GitStatusPanel, theme: &Theme, area: Rect) -> (Buffer, Rect) {
    let mut buf = Buffer::empty(area);
    render_git_status(
        panel,
        theme,
        area,
        PreviewDials::shipped(),
        None,
        &mut buf,
        &mut ApcScene::new(),
    );
    let list = git_status_layout(area, panel.model.as_ref(), false, false)
        .expect("the box fits")
        .list;
    (buf, list)
}

/// A path too long for the room its note leaves wraps after its slashes, and
/// each later line stands under the Wrap Mark. The bar and the selected row's
/// fill run down every line, the directory takes the muted color, the stem the
/// bold text color, and the extension its type's color. The next file's row
/// starts under the last line.
///
/// The 42 column list leaves the path 25 chars beside `3 / 3 open`, so it
/// breaks at chars 18, 26, and 47.
#[test]
fn a_path_too_long_for_its_row_wraps_under_the_wrap_mark() {
    let (config, _) = stoat_config::parse(
        r##"theme t {
            ui.list.selected.bg = "#123456";
            ui.text.muted.fg = "#111111";
            ui.text.fg = "#222222";
            ui.virtual.wrap.fg = "#333333";
            ui.tag.rust.fg = "#444444";
        }"##,
    );
    let theme = Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads");
    let (buf, list) = paint(&mut wrapped_panel(), &theme, Rect::new(0, 0, 160, 50));
    let rows: Vec<(String, Color)> = (list.y..list.y + 6)
        .map(|y| {
            let text = (list.left()..list.right())
                .map(|x| buf[(x, y)].symbol())
                .collect();
            (text, buf[(list.x + 10, y)].bg)
        })
        .collect();
    let inks =
        [(6, 1), (8, 2), (10, 3), (10, 4), (20, 4)].map(|(x, y)| buf[(list.x + x, list.y + y)].fg);
    let bold = [(6, 1), (10, 3), (20, 4)].map(|(x, y)| {
        buf[(list.x + x, list.y + y)]
            .modifier
            .contains(Modifier::BOLD)
    });
    let (fill, none) = (Color::Rgb(0x12, 0x34, 0x56), Color::Reset);

    assert_eq!(
        (rows, inks, bold),
        (
            [
                ("\u{258e} ! CONFLICTED 2 files    o ours  t theirs", none),
                ("\u{258e} unm stoat_tests/tests/        3 / 3 open", fill),
                (
                    "\u{258e}       \u{21b3} editing/                        ",
                    fill
                ),
                (
                    "\u{258e}       \u{21b3} action_handlers_split           ",
                    fill
                ),
                (
                    "\u{258e}       \u{21b3} _selection.rs                   ",
                    fill
                ),
                ("\u{258e} unm b.rs                      1 / 3 open", none),
            ]
            .map(|(text, bg)| (text.to_string(), bg))
            .to_vec(),
            [
                Color::Rgb(0x11, 0x11, 0x11),
                Color::Rgb(0x33, 0x33, 0x33),
                Color::Rgb(0x22, 0x22, 0x22),
                Color::Rgb(0x22, 0x22, 0x22),
                Color::Rgb(0x44, 0x44, 0x44),
            ],
            [false, true, false],
        ),
    );
}

/// A name whose extension takes no type color draws whole in the bold stem
/// style, its last char as its first.
#[test]
fn a_name_with_no_type_tag_draws_whole_in_the_stem_style() {
    let (config, _) = stoat_config::parse(
        r##"theme t {
            ui.text.muted.fg = "#111111";
            ui.text.fg = "#222222";
        }"##,
    );
    let theme = Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads");
    let mut status = model(1);
    status.sections[0].rows[0].path = PathBuf::from("/repo/notes/plan.json");
    let mut panel = GitStatusPanel::default();
    panel.land(status);
    let (buf, list) = paint(&mut panel, &theme, Rect::new(0, 0, 160, 50));
    let ink = |x| {
        let cell = &buf[(list.x + x, list.y + 1)];
        (
            cell.symbol().to_string(),
            cell.fg,
            cell.modifier.contains(Modifier::BOLD),
        )
    };

    assert_eq!(
        [ink(12), ink(20)],
        [
            ("p".to_string(), Color::Rgb(0x22, 0x22, 0x22), true),
            ("n".to_string(), Color::Rgb(0x22, 0x22, 0x22), true),
        ],
    );
}

/// A path cut off at the foot of the list colors no cell under the list,
/// though its extension falls on a line past the foot.
///
/// At 70 by 20 the list is five rows of 64 cells, so after the head and three
/// short rows only the long path's first line shows, and `.rs` sits on its
/// second.
#[test]
fn a_path_cut_at_the_list_foot_colors_nothing_under_it() {
    let (config, _) = stoat_config::parse(r##"theme t { ui.tag.rust.fg = "#444444"; }"##);
    let theme = Theme::from_config(&config.expect("theme parses"), "t").expect("theme loads");
    let mut status = model(3);
    for row in &mut status.sections[0].rows {
        row.path.set_extension("json");
    }
    status.sections[0].rows.push(conflicted(LONG_PATH, 3));
    let mut panel = GitStatusPanel::default();
    panel.land(status);
    let area = Rect::new(0, 0, 70, 20);
    let (buf, list) = paint(&mut panel, &theme, area);
    let tagged: Vec<(u16, u16)> = (area.top()..area.bottom())
        .flat_map(|y| (area.left()..area.right()).map(move |x| (x, y)))
        .filter(|&(x, y)| buf[(x, y)].fg == Color::Rgb(0x44, 0x44, 0x44))
        .collect();
    let last: String = (list.left()..list.right())
        .map(|x| buf[(x, list.bottom() - 1)].symbol())
        .collect();

    assert_eq!(
        (list.height, last.trim_end(), tagged),
        (
            5,
            "\u{258e} unm stoat_tests/tests/editing/                      3 / 3 open",
            vec![],
        ),
    );
}

/// A press on any line of a wrapped row names its file, and the row under it
/// names the next file.
#[test]
fn a_press_on_a_wrapped_line_names_its_file() {
    let area = Rect::new(0, 0, 160, 50);
    let mut panel = wrapped_panel();
    let (_, list) = paint(&mut panel, &bare_theme(), area);
    let pressed: Vec<Option<usize>> = (list.y..list.y + 6)
        .map(|y| git_status_row_at(&panel, area, list.x + 10, y, false))
        .collect();

    assert_eq!(pressed, [None, Some(0), Some(0), Some(0), Some(0), Some(1)]);
}

/// The scroll counts the rows a wrapped file takes, so the selected long path
/// shows whole at the foot of the five row list that a 70 by 20 window gives,
/// under its section's head and the two files before it.
#[test]
fn a_wrapped_row_scrolls_into_view_by_its_rows() {
    let mut model = model(5);
    model.sections[0].rows.push(conflicted(LONG_PATH, 3));
    let mut panel = GitStatusPanel::default();
    panel.land(model);
    panel.selected = 5;
    paint(&mut panel, &bare_theme(), Rect::new(0, 0, 70, 20));

    assert_eq!(panel.top, 3);
}

/// The compact box counts the rows each file takes. At 70 columns the list is
/// 64 wide, so the long path breaks once, and the head, its two lines, and
/// `b.rs` make four rows.
#[test]
fn the_compact_box_counts_wrapped_rows() {
    let panel = wrapped_panel();
    let layout = git_status_layout(Rect::new(0, 0, 70, 50), panel.model.as_ref(), false, false);

    assert_eq!(layout.map(|layout| layout.list.height), Some(4));
}

/// A panel whose staged `a.rs` is also unstaged, over an unstaged section of
/// `a.rs`, also staged, and `b.rs`.
fn split_panel() -> GitStatusPanel {
    let file = |name: &str, also_in| FileRow {
        path: Path::new("/repo").join(name),
        kind: RowKind::Modified,
        note: Note::None,
        lines: LineCount::default(),
        also_in,
        from_pause: false,
    };
    let mut panel = GitStatusPanel::default();
    panel.land(GitStatusModel {
        sections: vec![
            Section {
                kind: SectionKind::Staged,
                rows: vec![file("a.rs", Some(SectionKind::Unstaged))],
            },
            Section {
                kind: SectionKind::Unstaged,
                rows: vec![file("a.rs", Some(SectionKind::Staged)), file("b.rs", None)],
            },
        ],
        ..model(0)
    });
    panel
}

/// A split file's row tells, on a line of its own under its path, which other
/// section lists the file, and the next row starts under that line.
#[test]
fn a_split_file_row_names_its_other_section() {
    let mut panel = split_panel();
    let (buf, list) = paint(&mut panel, &bare_theme(), Rect::new(0, 0, 160, 50));
    let rows: Vec<String> = (list.y..list.y + 7)
        .map(|y| {
            let text: String = (list.left()..list.right())
                .map(|x| buf[(x, y)].symbol())
                .collect();
            text.trim_end().to_string()
        })
        .collect();

    assert_eq!(
        rows,
        [
            "\u{258e} \u{271a} STAGED 1 file      u unstage",
            "\u{258e} mod a.rs",
            "\u{258e}     also unstaged",
            "\u{258e} \u{270e} UNSTAGED 2 files     s stage",
            "\u{258e} mod a.rs",
            "\u{258e}     also staged",
            "\u{258e} mod b.rs",
        ],
    );
}

/// A live paint draws a split file's line as a Small run in the disabled text
/// color, where the path's text starts.
#[test]
fn a_live_also_line_runs_where_the_path_starts() {
    let theme = ermine_night();
    let area = Rect::new(0, 0, 160, 50);
    let mut panel = split_panel();
    let mut scene = ApcScene::new();
    render_git_status(
        &mut panel,
        &theme,
        area,
        PreviewDials::shipped(),
        None,
        &mut Buffer::empty(area),
        &mut scene,
    );
    let list = git_status_layout(area, panel.model.as_ref(), false, false)
        .expect("the box fits")
        .list;
    let runs: Vec<(String, i16, i16, u16, [u8; 3])> = decode_stream(scene.buffer())
        .into_iter()
        .filter_map(|command| match command {
            Command::TextRun(run) if run.text.starts_with("also") => {
                Some((run.text, run.col, run.row, run.scale, run.color))
            },
            _ => None,
        })
        .collect();
    let at = |text: &str, y: u16| {
        let col = (list.x + 6) as i16 * 16;
        let small = theme.type_scale(TypeRole::Small);
        (
            text.to_string(),
            col,
            y as i16 * 16,
            small,
            [0x5b, 0x61, 0x6d],
        )
    };

    assert_eq!(
        runs,
        [
            at("also unstaged", list.y + 2),
            at("also staged", list.y + 5)
        ],
    );
}

/// A press on a split file's line under its path answers the file, as a press
/// on its path does.
#[test]
fn a_press_on_an_also_line_names_its_file() {
    let area = Rect::new(0, 0, 160, 50);
    let mut panel = split_panel();
    let (_, list) = paint(&mut panel, &bare_theme(), area);
    let pressed: Vec<Option<usize>> = (list.y..list.y + 7)
        .map(|y| git_status_row_at(&panel, area, list.x + 10, y, false))
        .collect();

    assert_eq!(
        pressed,
        [None, Some(0), Some(0), None, Some(1), Some(1), Some(2)]
    );
}

/// The compact box counts a split file's line under its path. At 70 columns
/// the two heads, the two split rows of two lines, and `b.rs` make seven rows.
#[test]
fn the_compact_box_counts_an_also_line() {
    let panel = split_panel();
    let layout = git_status_layout(Rect::new(0, 0, 70, 50), panel.model.as_ref(), false, false);

    assert_eq!(layout.map(|layout| layout.list.height), Some(7));
}

/// The scroll counts a split file's line under its path, so the third of three
/// split rows shows whole at the foot of the five row list that a 70 by 20
/// window gives, under its section's head and the row before it.
#[test]
fn an_also_line_counts_in_the_scroll() {
    let mut model = model(3);
    for row in &mut model.sections[0].rows {
        row.also_in = Some(SectionKind::Unstaged);
    }
    let mut panel = GitStatusPanel::default();
    panel.land(model);
    panel.selected = 2;
    paint(&mut panel, &bare_theme(), Rect::new(0, 0, 70, 20));

    assert_eq!(panel.top, 1);
}

/// A split row cut at the list's foot shows its path's line, and its line
/// under the path draws nothing on the key line under the list.
///
/// At 70 by 20 the list is five rows, so after the head and three short rows
/// only the split row's path shows.
#[test]
fn an_also_line_cut_at_the_list_foot_draws_nothing_under_it() {
    let rows = |also_in| {
        let mut status = model(4);
        status.sections[0].rows[3].also_in = also_in;
        let mut panel = GitStatusPanel::default();
        panel.land(status);
        let (buf, list) = paint(&mut panel, &bare_theme(), Rect::new(0, 0, 70, 20));
        [list.bottom() - 1, list.bottom()].map(|y| {
            let text: String = (list.left()..list.right())
                .map(|x| buf[(x, y)].symbol())
                .collect();
            text.trim_end().to_string()
        })
    };
    let [_, foot] = rows(None);

    assert_eq!(
        rows(Some(SectionKind::Unstaged)),
        ["\u{258e} mod 3.rs".to_string(), foot]
    );
}
