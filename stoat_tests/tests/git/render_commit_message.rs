use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier},
};
use std::{
    ops::Range,
    path::{Path, PathBuf},
};
use stoat::{
    EventLoop,
    action_handlers::dispatch,
    pane::View,
    test_harness::TestHarness,
    theme::{FULL_CELL_SCALE, scope},
    theme_colors::{dim_rgb, style_rgb},
};
use stoat_action::{SetTheme, SplitNewRight};
use stoat_config::{TabBarMode, WrapMode};
use stoat_language::LanguageRegistry;
use stoat_widgets::text_run;
use stoatty_protocol::command::{self, Command, TextRunCommand};

/// A commit message draws a ruler after text columns 50 and 72, from its text
/// area's top to its foot, in ermine's divider color and its limit color.
#[test]
fn a_commit_message_draws_a_ruler_after_columns_50_and_72() {
    let mut h = message_harness("COMMIT_EDITMSG", "feat: x\n\nbody\n", 120);
    let found = rulers(&mut h);
    let text = text_rect(&h);

    assert_eq!(
        found,
        vec![
            ruler_at(text, 50, [0x22, 0x25, 0x2b]),
            ruler_at(text, 72, [0x2b, 0x22, 0x30])
        ],
    );
}

/// A text area that ends before column 73 reaches the subject's ruler alone,
/// so the limit's ruler is left out.
#[test]
fn a_text_area_that_ends_before_a_ruler_s_column_leaves_it_out() {
    let mut h = message_harness("COMMIT_EDITMSG", "feat: x\n\nbody\n", 70);
    let found = rulers(&mut h);
    let text = text_rect(&h);

    assert_eq!(
        ((51..=72).contains(&text.width), found),
        (true, vec![ruler_at(text, 50, [0x22, 0x25, 0x2b])]),
    );
}

/// A buffer of another language draws no ruler.
#[test]
fn a_buffer_of_another_language_draws_no_ruler() {
    let mut h = message_harness("notes.txt", "feat: x\n\nbody\n", 120);
    assert_eq!(rulers(&mut h), vec![]);
}

/// A theme that sets no ruler color draws no ruler, as default_dark does.
#[test]
fn a_theme_without_ruler_colors_draws_no_ruler() {
    let mut h = message_harness("COMMIT_EDITMSG", "feat: x\n\nbody\n", 120);
    dispatch(
        &mut h.stoat,
        &SetTheme {
            name: "default_dark".into(),
        },
    );
    assert_eq!(rulers(&mut h), vec![]);
}

/// An unfocused commit message pane fades its rulers toward the editor
/// surface by the pane fade, as it fades its cells.
#[test]
fn an_unfocused_message_pane_fades_its_rulers() {
    let mut h = message_harness("COMMIT_EDITMSG", "feat: x\n\nbody\n", 160);
    dispatch(&mut h.stoat, &SplitNewRight);
    let surface = style_rgb(h.stoat.theme.get(scope::UI_BACKGROUND).bg).expect("an RGB surface");
    let faded = dim_rgb([0x22, 0x25, 0x2b], surface, h.stoat.inactive_dim());

    assert_eq!(
        (
            h.stoat.inactive_dim() > 0.0,
            rulers(&mut h).first().map(|ruler| ruler.4)
        ),
        (true, Some(faded)),
    );
}

/// A language set on the buffer after a paint draws the rulers on the next
/// frame, though no version of the buffer moved.
#[test]
fn a_language_set_after_a_paint_draws_the_rulers() {
    let mut h = message_harness("msg", "feat: x\n\nbody\n", 120);
    let before = rulers(&mut h);
    let language = LanguageRegistry::standard()
        .for_path(Path::new("COMMIT_EDITMSG"))
        .expect("the message files' language");
    let ws = h.stoat.active_workspace_mut();
    let View::Editor(id) = ws.panes.pane(ws.panes.focus()).view else {
        panic!("the focused pane shows an editor");
    };
    let buffer = ws.editors[id].buffer_id;
    ws.buffers.set_language(buffer, language);
    let after = rulers(&mut h).len();

    assert_eq!((before, after), (vec![], 2));
}

/// A dead scene draws no ruler, since a cell cannot hold a hairline, and the
/// cell after column 50 stays blank.
#[test]
fn a_dead_scene_draws_no_ruler() {
    let mut h = message_harness("COMMIT_EDITMSG", "feat: x\n\nbody\n", 120);
    h.stoat.stoatty = false;
    let found = rulers(&mut h);
    let text = text_rect(&h);
    let buf = h.stoat.render();

    assert_eq!(
        (found, buf[(text.x + 50, text.y + 1)].symbol().to_string()),
        (vec![], " ".to_string()),
    );
}

/// The count ends one pad cell inside the text area's right edge, on the
/// subject's row, in its band's color over the cursor line's fill, with a
/// blank cell on each side. A tab bar starts the text area below the frame's
/// top, so the row is measured from the text area's top.
#[test]
fn the_subject_count_ends_one_cell_inside_the_text_area() {
    let mut h = message_harness("COMMIT_EDITMSG", "feat: x\n\nbody\n", 120);
    h.stoat.settings.ui_tab_bar = Some(TabBarMode::Always);
    let found = counts(&mut h);
    let buf = h.render_composited();
    let text = text_rect(&h);
    let fill = style_rgb(h.stoat.theme.get(scope::UI_CURSORLINE).bg);

    assert_eq!(
        (
            found
                .iter()
                .map(|run| {
                    (
                        run.text.as_str(),
                        run.col + text_run::advance_sixteenths(6, run.scale) as i16,
                        run.row,
                        run.scale,
                        run.color,
                        run.bg,
                        run.bold,
                        run.italic,
                    )
                })
                .collect::<Vec<_>>(),
            row_text(&buf, text.y, text.right() - 8..text.right()),
        ),
        (
            vec![(
                "7 / 50",
                ((text.right() - 1) * 16) as i16,
                (text.y * 16) as i16,
                FULL_CELL_SCALE,
                [0x8f, 0xd1, 0x8a],
                fill,
                false,
                false,
            )],
            " 7 / 50 ".to_string(),
        ),
    );
}

/// The count reads green to 50 cells, amber to 72, and red past it.
#[test]
fn the_count_takes_its_band_s_color() {
    let found = [50, 51, 73].map(|len| {
        let mut h = message_harness("COMMIT_EDITMSG", &format!("{}\n", "a".repeat(len)), 120);
        counts(&mut h)
            .into_iter()
            .map(|run| (run.text, run.color))
            .collect::<Vec<_>>()
    });

    assert_eq!(
        found,
        [
            vec![("50 / 50".to_string(), [0x8f, 0xd1, 0x8a])],
            vec![("51 / 50".to_string(), [0xe8, 0xbd, 0x6a])],
            vec![("73 / 50".to_string(), [0xf2, 0x77, 0x7f])],
        ],
    );
}

/// A subject scrolled out of view draws no count.
#[test]
fn a_subject_scrolled_out_of_view_draws_no_count() {
    let body: String = (0..60).map(|n| format!("line {n}\n")).collect();
    let mut h = message_harness("COMMIT_EDITMSG", &format!("subject\n{body}"), 120);
    let before = counts(&mut h).len();
    h.type_keys("g e");

    assert_eq!((before, counts(&mut h)), (1, vec![]));
}

/// A buffer of another language draws no count.
#[test]
fn a_buffer_of_another_language_draws_no_count() {
    let mut h = message_harness("notes.txt", "feat: x\n", 120);
    assert_eq!(counts(&mut h), vec![]);
}

/// A dead scene writes the count into the cells in its band's color, with a
/// blank cell on each side.
#[test]
fn a_dead_scene_writes_the_count_into_cells() {
    let mut h = message_harness("COMMIT_EDITMSG", "feat: x\n\nbody\n", 120);
    h.stoat.stoatty = false;
    let found = counts(&mut h);
    let buf = h.stoat.render();
    let text = text_rect(&h);
    let inks: Vec<Color> = (text.right() - 7..text.right() - 1)
        .map(|x| buf[(x, text.y)].fg)
        .collect();

    assert_eq!(
        (
            found,
            row_text(&buf, text.y, text.right() - 8..text.right()),
            inks
        ),
        (
            vec![],
            " 7 / 50 ".to_string(),
            vec![Color::Rgb(0x8f, 0xd1, 0x8a); 6]
        ),
    );
}

/// A subject long enough to reach the count's cells is cut where the count
/// starts.
#[test]
fn a_long_subject_is_cut_where_the_count_starts() {
    let mut h = message_harness("COMMIT_EDITMSG", &format!("{}\n", "a".repeat(60)), 70);
    let buf = h.render_composited();
    let text = text_rect(&h);

    assert_eq!(
        (
            text.width < 69,
            row_text(&buf, text.y, text.right() - 10..text.right())
        ),
        (true, "a 60 / 50 ".to_string()),
    );
}

/// A subject that runs past the text area's edge, with wrap off, leaves its
/// text and its bold off every cell a dead scene writes the count into, the
/// pad cell at the edge too.
#[test]
fn a_long_subject_leaves_its_bold_off_the_count() {
    let mut h = message_harness("COMMIT_EDITMSG", &format!("{}\n", "a".repeat(100)), 70);
    h.stoat.settings.editor_wrap = Some(WrapMode::None);
    h.stoat.stoatty = false;
    let buf = h.stoat.render();
    let text = text_rect(&h);
    let modifiers: Vec<Modifier> = (text.right() - 11..text.right())
        .map(|x| buf[(x, text.y)].modifier)
        .collect();

    assert_eq!(
        (
            row_text(&buf, text.y, text.right() - 11..text.right()),
            modifiers
        ),
        (
            "a 100 / 50 ".to_string(),
            [vec![Modifier::BOLD], vec![Modifier::empty(); 10]].concat()
        ),
    );
}

/// A text area one cell narrower than the count's cells draws no count, and
/// one exactly as wide draws it.
#[test]
fn a_text_area_narrower_than_the_count_draws_none() {
    let found = [13, 14].map(|width| {
        let mut h = message_harness("COMMIT_EDITMSG", "feat: x\n", width);
        (text_rect(&h).width, counts(&mut h).len())
    });
    assert_eq!(found, [(7, 0), (8, 1)]);
}

/// A boxed modal fades the count and the cursor line's fill under it toward
/// the editor surface by the modal fade, as it fades the cells around them.
#[test]
fn a_modal_fades_the_count_and_its_box() {
    let mut h = message_harness("COMMIT_EDITMSG", "feat: x\n\nbody\n", 120);
    h.stoat.settings.ui_modal_dim = Some(0.65);
    h.type_action("SwitchWorkspace()");
    let surface = style_rgb(h.stoat.theme.get(scope::UI_BACKGROUND).bg).expect("an RGB surface");
    let fill = style_rgb(h.stoat.theme.get(scope::UI_CURSORLINE).bg).expect("an RGB fill");
    let fade = |rgb| dim_rgb(rgb, surface, 0.65);

    assert_eq!(
        counts(&mut h)
            .into_iter()
            .map(|run| (run.color, run.bg))
            .collect::<Vec<_>>(),
        vec![(fade([0x8f, 0xd1, 0x8a]), Some(fade(fill)))],
    );
}

/// A harness `width` columns wide and 24 rows tall over `/w/{name}`, which
/// holds `text`, opened and settled.
fn message_harness(name: &str, text: &str, width: u16) -> TestHarness {
    let mut h = TestHarness::with_size(width, 24);
    let path = PathBuf::from(format!("/w/{name}"));
    h.fake_fs().insert_file(&path, text);
    h.open_file(&path);
    h.settle();
    h
}

/// The focused editor's text rect, as its last paint recorded it.
fn text_rect(h: &TestHarness) -> Rect {
    let ws = h.stoat.active_workspace();
    let View::Editor(id) = ws.panes.pane(ws.panes.focus()).view else {
        panic!("the focused pane shows an editor");
    };
    ws.editors[id]
        .text_rect
        .expect("the paint records the text rect")
}

/// The ruler after `column` of `text`, down its whole height, in `color`.
fn ruler_at(text: Rect, column: u16, color: [u8; 3]) -> (i16, i16, u16, u16, [u8; 3]) {
    (
        ((text.x + column) * 16) as i16,
        (text.y * 16) as i16,
        1,
        text.height * 16,
        color,
    )
}

/// Each occluding bar a row or more tall in the composited frame, as its
/// place, its size, and its color.
fn rulers(h: &mut TestHarness) -> Vec<(i16, i16, u16, u16, [u8; 3])> {
    h.render_composited();
    command::decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter_map(|cmd| match cmd {
            Command::Bar(bar) if bar.occludes && bar.height >= 16 => {
                Some((bar.x, bar.y, bar.width, bar.height, bar.color))
            },
            _ => None,
        })
        .collect()
}

/// Each run in the composited frame that reads a subject count.
fn counts(h: &mut TestHarness) -> Vec<TextRunCommand> {
    h.render_composited();
    command::decode_stream(&h.stoat.surface.apc_scene.all_bytes())
        .into_iter()
        .filter_map(|cmd| match cmd {
            Command::TextRun(run) if run.text.ends_with(" / 50") => Some(run),
            _ => None,
        })
        .collect()
}

/// The symbols of row `y` across `columns`.
fn row_text(buf: &Buffer, y: u16, columns: Range<u16>) -> String {
    columns.map(|x| buf[(x, y)].symbol()).collect()
}
