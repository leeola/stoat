use ratatui::layout::Rect;
use std::path::{Path, PathBuf};
use stoat::{
    action_handlers::dispatch,
    pane::View,
    test_harness::TestHarness,
    theme::scope,
    theme_colors::{dim_rgb, style_rgb},
    EventLoop,
};
use stoat_action::{SetTheme, SplitNewRight};
use stoat_language::LanguageRegistry;
use stoatty_protocol::command::{self, Command};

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
    command::decode_stream(&h.stoat.apc_scene.all_bytes())
        .into_iter()
        .filter_map(|cmd| match cmd {
            Command::Bar(bar) if bar.occludes && bar.height >= 16 => {
                Some((bar.x, bar.y, bar.width, bar.height, bar.color))
            },
            _ => None,
        })
        .collect()
}
