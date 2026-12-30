//! Where the view of a pane stands after its text fits another width or fewer
//! rows.

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use lsp_types::{
    CompletionItem as ServerItem, CompletionOptions, OneOf, Position, Range, ServerCapabilities,
    TextEdit,
};
use std::{mem, path::PathBuf};
use stoat::{
    EventLoop,
    action_handlers::dispatch,
    agent_ipc::AgentControl,
    app::{Stoat, focused_editor_mut},
    auto_reload::reload_clean_buffers,
    completion::{CompletionItem, CompletionPopup, CompletionSource, anchor_range_in_focused},
    display_map::{DisplayPoint, InlayKind},
    editor_state::{EditorId, EditorState},
    editor_view::cursor_display_row,
    pane::View,
    register::Register,
    test_harness::TestHarness,
    walkthrough,
};
use stoat_action::{
    Action, AddNewlineAbove, DeleteSelection, FocusLeft, FocusRight, Format, GotoFileStart,
    GotoLineStart, HalfPageDown, NewTab, PrevTab, SplitDown, SplitRight, ToggleWrap,
};
use stoat_config::WrapMode;
use stoat_text::{Bias, Point};
use tokio::sync::oneshot;

/// Open `text` in a pane of 40 rows and 150 columns, with the cursor on line
/// 203 and row 22 of the view.
fn shown(text: &str) -> TestHarness {
    let mut h = TestHarness::with_size(150, 41);
    let path = h.write_file("long.txt", text);
    h.open_file(&path);
    fit(&mut h);

    h.type_keys("2 0 0 g g z z 3 j");
    fit(&mut h);
    h
}

/// 300 lines that take two rows each in 150 columns.
fn long_lines() -> String {
    (1..=300)
        .map(|n| format!("line {n}{}\n", " word".repeat(40)))
        .collect()
}

fn short_lines() -> String {
    (1..=300).map(|n| format!("line {n}\n")).collect()
}

/// Paint [`long_lines`] at `scroll_row` for the first time. The pool holds the
/// first wrap, so the lines show unwrapped.
fn shown_unwrapped(scroll_row: u32) -> TestHarness {
    let mut h = TestHarness::with_size(150, 41);
    let path = h.write_file("long.txt", &long_lines());
    h.hold_blocking();
    h.stoat.open_file(&path);
    focused(&mut h).scroll_row = scroll_row;
    h.snapshot();
    h
}

/// Open [`long_lines`] with a jump from outside to `range`, up to its first
/// paint. The pool holds the first wrap, so the lines show unwrapped.
fn shown_by_a_jump(range: &str) -> TestHarness {
    let mut h = TestHarness::with_size(150, 41);
    h.write_file("long.txt", &long_lines());
    h.hold_blocking();
    goto(&mut h, range);
    h.snapshot();
    h
}

/// Go to `range` of the long text as `stoat api goto` does, which is no input.
fn goto(h: &mut TestHarness, range: &str) {
    let uid = h.stoat.active_workspace().uid;
    h.stoat.handle_agent_control(AgentControl::Goto {
        uid,
        path: PathBuf::from("/test/long.txt"),
        spec: walkthrough::parse_range(range).expect("a range"),
        reply: oneshot::channel().0,
    });
}

/// Save the session, and bring it back in a window of `columns` and `rows`, up
/// to the first paint.
fn restart(h: &mut TestHarness, columns: u16, rows: u16) {
    let session = PathBuf::from("/state/session.ron");
    h.stoat.workspaces[h.stoat.active_workspace]
        .save_state(&session, &*h.stoat.fs_host)
        .expect("the session saves");
    h.run_held_blocking();

    h.resize(columns, rows);
    let target = h.create_workspace();
    h.set_active_workspace(target);
    h.stoat.spawn_workspace_restore(target, session);
    h.settle();
    h.stoat.drive_background();
}

/// Paint until no rewrap is on its way.
fn fit(h: &mut TestHarness) {
    h.snapshot();
    h.settle();
    h.snapshot();
}

fn focused(h: &mut TestHarness) -> &mut EditorState {
    focused_editor_mut(&mut h.stoat).expect("the shown editor")
}

/// `read` over the editor of each pane on the screen.
fn each_view<T>(h: &mut TestHarness, read: impl Fn(&mut EditorState) -> T) -> Vec<T> {
    let ws = h.stoat.active_workspace_mut();
    let shown: Vec<EditorId> = ws
        .panes
        .shown_panes()
        .filter_map(|(_, pane)| match pane.view {
            View::Editor(id) => Some(id),
            _ => None,
        })
        .collect();
    shown
        .into_iter()
        .map(|id| read(&mut ws.editors[id]))
        .collect()
}

/// The row of its view on which each pane shows its cursor, or `None` for a
/// view that does not show it.
fn cursor_rows(h: &mut TestHarness) -> Vec<Option<u32>> {
    each_view(h, |editor| {
        let row = cursor_display_row(editor).checked_sub(editor.scroll_row)?;
        (row < editor.viewport_rows?).then_some(row)
    })
}

/// The line at the top of each view.
fn top_lines(h: &mut TestHarness) -> Vec<Option<u32>> {
    each_view(h, |editor| {
        let top = DisplayPoint::new(editor.scroll_row, 0);
        let point = editor.display_map.snapshot().display_to_buffer(top)?;
        Some(point.row)
    })
}

/// [`cursor_rows`] over `text` after `change` and the paints that fit the text
/// to it.
fn cursor_rows_after(text: &str, change: impl Fn(&mut TestHarness)) -> Vec<Option<u32>> {
    let mut h = shown(text);
    change(&mut h);
    fit(&mut h);
    cursor_rows(&mut h)
}

/// The rows under the last line in each view, after `keys` and then `change`
/// over `text`.
fn blank_rows_after(text: &str, keys: &str, change: fn(&mut TestHarness)) -> Vec<u32> {
    let mut h = shown(text);
    h.type_keys(keys);
    fit(&mut h);
    change(&mut h);
    fit(&mut h);

    each_view(&mut h, |editor| {
        let rows = editor.viewport_rows.expect("a painted view");
        let lines = editor.display_map.snapshot().line_count();
        (editor.scroll_row + rows).saturating_sub(lines)
    })
}

fn toggle_wrap(h: &mut TestHarness) {
    dispatch(&mut h.stoat, &ToggleWrap);
    fit(h);
}

fn key(c: char, modifiers: KeyModifiers) -> Event {
    Event::Key(KeyEvent::new(KeyCode::Char(c), modifiers))
}

fn escape() -> Event {
    Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
}

/// Add five lines ahead of the long text from outside.
fn reload_with_lines_above(h: &mut TestHarness) {
    h.write_file("long.txt", &("new\n".repeat(5) + &long_lines()));
    reload_clean_buffers(&mut h.stoat);
}

fn mouse(kind: MouseEventKind) -> Event {
    Event::Mouse(MouseEvent {
        kind,
        column: 40,
        row: 10,
        modifiers: KeyModifiers::NONE,
    })
}

#[test]
fn a_new_width_keeps_the_cursor_on_its_screen_row() {
    let text = long_lines();
    assert_eq!(
        [
            cursor_rows_after(&text, |_| ()),
            cursor_rows_after(&text, |h| h.resize(90, 41)),
            cursor_rows_after(&text, |h| h.resize(230, 41)),
            cursor_rows_after(&text, toggle_wrap),
            cursor_rows_after(&text, |h| {
                toggle_wrap(h);
                toggle_wrap(h);
            }),
            cursor_rows_after(&text, |h| {
                dispatch(&mut h.stoat, &SplitRight);
            }),
        ],
        [
            vec![Some(22)],
            vec![Some(22)],
            vec![Some(22)],
            vec![Some(22)],
            vec![Some(22)],
            vec![Some(22); 2],
        ],
    );
}

/// The two columns of a diff view show a changed line beside the line it
/// replaces. A pane under 100 columns has one column and shows the two below
/// each other, so its rows move with the wrap off too.
#[test]
fn a_diff_view_keeps_the_cursor_on_its_screen_row() {
    let rows = |wrap, cols| {
        let text = long_lines();
        let mut h = shown(&text);
        h.stoat.settings.editor_wrap = Some(wrap);
        h.seed_current_diff_map(&text.replace("0 word", "0 term"));
        focused(&mut h).set_diff_view(true);
        fit(&mut h);

        h.type_keys("g g 2 0 0 g g z z 3 j");
        let before = cursor_rows(&mut h);
        h.resize(cols, 41);
        fit(&mut h);
        (before, cursor_rows(&mut h))
    };

    assert_eq!(
        [
            rows(WrapMode::EditorWidth, 90),
            rows(WrapMode::EditorWidth, 230),
            rows(WrapMode::None, 90),
        ],
        [(); 3].map(|()| (vec![Some(22)], vec![Some(22)])),
    );
}

/// The paint that opens a diff view settles whether the changed lines stand
/// below the lines they replace, which takes rows above the cursor, or beside
/// them.
#[test]
fn a_diff_view_that_opens_leaves_the_view_where_it_is() {
    let views = |scroll_row| {
        let text = short_lines();
        let mut h = shown(&text);
        h.seed_current_diff_map(&text.replace("line 10", "base 10"));
        focused(&mut h).scroll_row = scroll_row;

        [90, 150].map(|cols| {
            h.resize(cols, 41);
            focused(&mut h).set_diff_view(true);
            fit(&mut h);
            let view = (h.editor_scroll_rows()[0], cursor_rows(&mut h)[0]);

            focused(&mut h).set_diff_view(false);
            fit(&mut h);
            view
        })
    };
    assert_eq!(
        [views(180), views(120)],
        [
            [(180, Some(33)), (180, Some(22))],
            [(131, None), (120, None)],
        ],
        "a view with its cursor and one without, in one column and in two. One \
         column shows 11 removed lines above both.",
    );
}

/// Hunks can land while the rewrap to a new width runs.
#[test]
fn a_diff_that_lands_ahead_of_the_rewrap_keeps_the_cursor_on_its_screen_row() {
    let text = long_lines();
    let mut h = shown(&text);
    focused(&mut h).set_diff_view(true);
    fit(&mut h);
    h.type_keys("j");
    let before = cursor_rows(&mut h);

    h.hold_blocking();
    h.resize(130, 41);
    h.seed_current_diff_map(&("gone\n".repeat(60) + &text));
    let _ = h.stoat.render();
    h.run_held_blocking();
    h.run_until_parked();
    fit(&mut h);
    assert_eq!(
        (before, cursor_rows(&mut h)),
        (vec![Some(23)], vec![Some(23)])
    );
}

/// A diff view shows the removed lines above the cursor, and each of its two
/// columns wraps the text at half the width.
#[test]
fn a_diff_view_that_closes_keeps_the_cursor_on_its_screen_row() {
    let removed = (" gone".repeat(40) + "\n").repeat(10);
    let rows = |lines, ahead: &dyn Fn(&mut TestHarness, &str), splits: bool| {
        let text: String = long_lines().split_inclusive('\n').take(lines).collect();
        let mut h = shown(&text);
        h.seed_current_diff_map(&(removed.clone() + &text));
        focused(&mut h).set_diff_view(true);
        fit(&mut h);

        h.type_keys("g g 5 0 g g z z 3 j");
        fit(&mut h);
        let before = cursor_rows(&mut h);
        ahead(&mut h, &text);
        focused(&mut h).set_diff_view(false);
        if splits {
            dispatch(&mut h.stoat, &SplitRight);
        }
        fit(&mut h);
        (before, cursor_rows(&mut h))
    };
    let more_land = |h: &mut TestHarness, text: &str| {
        h.seed_current_diff_map(&(removed.repeat(4) + text));
    };

    assert_eq!(
        [
            rows(60, &|_, _| (), false),
            rows(300, &|_, _| (), false),
            rows(300, &|_, _| (), true),
            rows(60, &more_land, false),
        ],
        [1, 1, 2, 1].map(|panes| (vec![Some(22)], vec![Some(22); panes])),
        "a text that wraps at once, one that wraps on the pool, one in a pane \
         that splits before the next paint, and more removed lines that land \
         ahead of it",
    );
}

/// A diff view has no blank rows past the margin under its last line, so in a
/// taller window that line stands further down.
#[test]
fn a_diff_view_that_closes_in_a_taller_window_keeps_the_last_line_in_view() {
    let text = long_lines();
    let mut h = shown(&text);
    h.seed_current_diff_map(&("gone\n".repeat(100) + &text));
    focused(&mut h).set_diff_view(true);
    h.type_keys("g e");
    fit(&mut h);

    h.hold_blocking();
    h.stoat.update(Event::Resize(230, 61));
    let _ = h.stoat.render();
    focused(&mut h).set_diff_view(false);
    h.run_held_blocking();
    fit(&mut h);
    assert_eq!(cursor_rows(&mut h), [Some(55)]);
}

#[test]
fn a_scroll_behind_a_closed_diff_view_keeps_its_first_line() {
    let text = long_lines();
    let mut h = shown(&text);
    h.seed_current_diff_map(&text.replace("line 10", "base 10"));
    focused(&mut h).set_diff_view(true);
    fit(&mut h);

    focused(&mut h).set_diff_view(false);
    for _ in 0..12 {
        h.stoat.update(mouse(MouseEventKind::ScrollDown));
    }
    let before = (cursor_rows(&mut h), top_lines(&mut h));
    fit(&mut h);
    assert_eq!(
        (cursor_rows(&mut h), top_lines(&mut h)),
        (vec![None], before.1.clone()),
        "scrolled to {before:?}",
    );
}

/// Two columns wrap at another width, so over a long text the paint that opens
/// a diff view starts a rewrap.
#[test]
fn an_input_ahead_of_the_first_rewrap_of_a_diff_view_keeps_its_place() {
    let text = long_lines();
    let rows = |kind: MouseEventKind| {
        [false, true].map(|landed| {
            let mut h = shown(&text);
            h.seed_current_diff_map(&text.replace("line 10 ", "base 10 "));
            h.hold_blocking();
            focused(&mut h).set_diff_view(true);
            let _ = h.stoat.render();

            if landed {
                h.run_held_blocking();
                h.run_until_parked();
            }
            h.stoat.update(mouse(kind));
            h.run_held_blocking();
            fit(&mut h);
            cursor_rows(&mut h)[0]
        })
    };
    assert_eq!(
        [
            rows(MouseEventKind::Moved),
            rows(MouseEventKind::ScrollDown)
        ],
        [[Some(22); 2], [Some(19); 2]],
        "a mouse move and a wheel notch, ahead of the landing and behind it",
    );
}

/// A replayed macro can open a diff view in the new pane of a split before it
/// paints.
#[test]
fn a_diff_view_ahead_of_the_first_paint_of_a_split_keeps_the_cursor_on_its_screen_row() {
    let rows = [short_lines(), long_lines()].map(|text| {
        let mut h = shown(&text);
        h.seed_current_diff_map(&("gone\n".repeat(60) + &text));
        dispatch(&mut h.stoat, &SplitRight);
        focused(&mut h).set_diff_view(true);
        fit(&mut h);
        cursor_rows(&mut h)
    });
    assert_eq!(rows, [(); 2].map(|()| vec![Some(22); 2]));
}

/// One column shows the replaced lines above the first line of the file, where
/// no cursor goes, so a view at the top lets that line down.
#[test]
fn a_view_at_the_top_shows_the_lines_that_the_first_ones_replace() {
    let text = short_lines();
    let base: String = (1..=10).map(|n| format!("base {n}\n")).collect();
    let views = [41, 13].map(|rows| {
        let mut h = shown(&text);
        h.seed_current_diff_map(&(base.clone() + &text[text.find("line 11").unwrap()..]));
        focused(&mut h).set_diff_view(true);
        h.type_keys("g g");
        fit(&mut h);

        h.resize(90, rows);
        fit(&mut h);
        (h.editor_scroll_rows(), cursor_rows(&mut h))
    });
    assert_eq!(
        views,
        [(); 2].map(|()| (vec![0], vec![Some(10)])),
        "views of 40 and 12 rows"
    );
}

#[test]
fn fewer_rows_leave_the_margin_under_the_cursor() {
    let text = short_lines();
    assert_eq!(
        [
            cursor_rows_after(&text, |h| h.resize(150, 27)),
            cursor_rows_after(&text, |h| h.resize(150, 13)),
            cursor_rows_after(&text, |h| {
                dispatch(&mut h.stoat, &SplitDown);
            }),
            cursor_rows_after(&text, |h| {
                dispatch(&mut h.stoat, &SplitDown);
                dispatch(&mut h.stoat, &SplitDown);
            }),
        ],
        [
            vec![Some(22)],
            vec![Some(8)],
            vec![Some(15), Some(16)],
            vec![Some(8), Some(8), Some(10)],
        ],
        "panes of 26 and 12 rows, two of 19 and 20, and three of 12, 12 and 14",
    );
}

/// A click can put the cursor inside the margin, where the view leaves it.
#[test]
fn fewer_rows_leave_a_cursor_inside_the_margin_there() {
    let mut h = shown(&short_lines());
    focused(&mut h).scroll_row -= 16;
    h.snapshot();

    let rows = [41, 40, 39, 38].map(|rows| {
        h.resize(150, rows);
        cursor_rows(&mut h)
    });
    assert_eq!(rows, [[Some(38)], [Some(38)], [Some(37)], [Some(36)]]);
}

#[test]
fn more_rows_leave_the_view_where_it_is() {
    let mut h = shown(&short_lines());
    let tops = [41, 13, 41, 61].map(|rows| {
        h.resize(150, rows);
        fit(&mut h);
        h.editor_scroll_rows()
    });
    assert_eq!(tops, [[180], [194], [194], [194]]);
}

/// The last line goes no further up than a jump to it puts it, and in fewer
/// rows it stands at the bottom.
#[test]
fn a_new_size_leaves_no_more_than_the_margin_under_the_last_line() {
    let text = long_lines();
    assert_eq!(
        [
            blank_rows_after(&text, "g e 2 0 k", |h| h.resize(230, 41)),
            blank_rows_after(&text, "g e 2 0 k", |h| {
                h.hold_blocking();
                h.resize(230, 41);
                h.stoat.update(mouse(MouseEventKind::Moved));
                h.run_held_blocking();
            }),
            blank_rows_after(&text, "g e", |h| h.resize(150, 13)),
            blank_rows_after(&text, "g e 2 0 k", |h| {
                h.resize(230, 41);
                fit(h);
                h.type_keys("1 0 j");
                h.resize(230, 13);
            }),
        ],
        [[3], [3], [0], [0]],
        "a wider window, one with a mouse move ahead of the rewrap, a lower one, \
         and a lower one after a wider one",
    );
}

#[test]
fn a_cut_of_the_last_lines_leaves_blank_rows() {
    let rows = blank_rows_after(&short_lines(), "g e 9 k", |h| {
        h.type_keys("1 0 x d");
    });
    assert_eq!(rows, [10]);
}

/// A text of 100 lines or more rewraps on the pool, so an input, or the next
/// step of a wheel coast, can come before a paint takes the rows of the new
/// width.
///
/// Each triple holds the cursor's row with a rewrap that finishes ahead of the
/// input, right behind it, and behind the next paint. A coast loses the step it
/// took over the rows that are gone.
#[test]
fn an_input_ahead_of_the_rewrap_keeps_its_place() {
    let rows = |input: &dyn Fn(&mut TestHarness)| {
        [0, 1, 2].map(|finishes| {
            let mut h = shown(&long_lines());
            h.hold_blocking();
            h.resize(90, 41);

            let paint = |h: &mut TestHarness| {
                let _ = h.stoat.render();
            };
            let steps: [&dyn Fn(&mut TestHarness); 3] = [input, &paint, &fit];
            for (at, step) in steps.into_iter().enumerate() {
                if at == finishes {
                    h.run_held_blocking();
                    h.run_until_parked();
                }
                step(&mut h);
            }
            cursor_rows(&mut h)
        })
    };
    let sent = |event: Event| {
        rows(&move |h| {
            h.stoat.update(event.clone());
        })
    };

    assert_eq!(
        [
            rows(&|_| ()),
            sent(mouse(MouseEventKind::Moved)),
            sent(mouse(MouseEventKind::ScrollDown)),
            sent(key('j', KeyModifiers::NONE)),
            sent(key('d', KeyModifiers::CONTROL)),
            rows(&|h| {
                dispatch(&mut h.stoat, &GotoFileStart);
            }),
            rows(&|h| focused(h).scroll_row += 3),
            rows(&|h| {
                for c in "5xd".chars() {
                    h.stoat.update(key(c, KeyModifiers::NONE));
                }
            }),
        ],
        [
            [22, 22, 22],
            [22, 22, 22],
            [19, 19, 19],
            [23, 23, 23],
            [22, 22, 22],
            [0, 0, 0],
            [22, 22, 19],
            [21, 21, 21],
        ]
        .map(|rows| rows.map(|row| vec![Some(row)])),
        "none, a mouse move, a wheel notch, a line, half a page, a jump that no \
         input makes, a coast, a deletion of five lines",
    );
}

/// A drag sends the next width while the rewrap to the one before runs. That
/// rewrap then lands the rows of a width that the pane has left, and starts the
/// next one.
#[test]
fn a_width_ahead_of_the_rewrap_keeps_the_cursor_on_its_screen_row() {
    let views = |input: Option<MouseEventKind>, painted: bool| {
        let mut h = shown(&long_lines());
        h.hold_blocking();
        h.resize(90, 41);
        h.resize(120, 41);
        h.run_held_blocking();
        h.run_until_parked();

        if painted {
            let _ = h.stoat.render();
        }
        if let Some(kind) = input {
            h.stoat.update(mouse(kind));
        }
        let _ = h.stoat.render();

        let view = |h: &mut TestHarness| {
            let rewraps = focused(h).display_map.rewrap_pending();
            (cursor_rows(h)[0], rewraps)
        };
        let first = view(&mut h);
        fit(&mut h);
        [first, view(&mut h)]
    };

    let notch = Some(MouseEventKind::ScrollDown);
    assert_eq!(
        [views(None, true), views(notch, false), views(notch, true)],
        [22, 19, 19].map(|row| [(Some(row), true), (Some(row), false)]),
        "no input, and a wheel notch ahead of the paint that takes the first rows \
         and behind it",
    );
}

/// Near the top of the file a wide window has too few rows above the cursor to
/// show it on its row. A drag that goes on lands such rows between two paints.
#[test]
fn a_width_right_behind_the_landing_keeps_the_cursor_on_its_screen_row() {
    let mut h = shown(&long_lines());
    h.type_keys("g g 1 5 j");
    fit(&mut h);
    let before = cursor_rows(&mut h);

    h.hold_blocking();
    h.resize(230, 41);
    h.run_held_blocking();
    h.run_until_parked();
    h.resize(150, 41);
    fit(&mut h);
    assert_eq!(
        (before, cursor_rows(&mut h)),
        (vec![Some(15)], vec![Some(15)]),
    );
}

/// The new pane of a split shows a long text with no wrapping until its first
/// wrap lands. Near the top of the file those rows are too few to show the
/// cursor on its row.
#[test]
fn an_input_ahead_of_the_first_wrap_of_a_split_keeps_its_place() {
    let rows = |keys: &str, split: &dyn Action, input: Event| {
        let mut h = shown(&long_lines());
        h.type_keys(keys);
        fit(&mut h);

        h.hold_blocking();
        dispatch(&mut h.stoat, split);
        h.snapshot();
        h.stoat.update(input);
        let ahead = cursor_rows(&mut h);
        h.run_held_blocking();
        fit(&mut h);
        [ahead, cursor_rows(&mut h)]
    };
    assert_eq!(
        [
            rows("g g 1 5 j", &SplitRight, mouse(MouseEventKind::Moved)),
            rows("", &SplitDown, key('j', KeyModifiers::NONE)),
        ],
        [
            [[Some(15), Some(7)], [Some(15), Some(15)]],
            [[Some(15), Some(16)], [Some(15), Some(16)]],
        ],
        "a mouse move, and a line down that scrolls the lower view",
    );
}

/// A text of 100 lines or more shows with no wrapping until its first wrap
/// lands, and an input can move the view over those rows.
///
/// Each pair holds the cursor's row ahead of the landing and behind it, for a
/// landing ahead of the next paint and for one behind that paint.
#[test]
fn an_input_ahead_of_the_first_wrap_keeps_its_place() {
    let rows = |keys: Vec<Event>| {
        [false, true].map(|painted| {
            let mut h = shown_unwrapped(0);
            for key in &keys {
                h.stoat.update(key.clone());
            }
            if painted {
                h.snapshot();
            }

            let ahead = cursor_rows(&mut h)[0];
            h.run_held_blocking();
            h.run_until_parked();
            fit(&mut h);
            [ahead, cursor_rows(&mut h)[0]]
        })
    };
    let typed = |keys: &str| rows(keys.chars().map(|c| key(c, KeyModifiers::NONE)).collect());

    assert_eq!(
        [
            typed("ge"),
            typed("200gg"),
            typed("200j"),
            rows(vec![key('d', KeyModifiers::CONTROL); 3]),
            typed("15j"),
            typed("j"),
            typed("20j5xd"),
        ],
        [38, 36, 36, 3, 15, 1, 20].map(|row| [[Some(row); 2]; 2]),
    );
}

/// A deletion in one pane can take away the text under the cursor of another,
/// which moves nothing in the other view.
///
/// A view that waits for its first wrap keeps its scroll row. One that loses all
/// of its text shows what is left.
#[test]
fn a_view_keeps_its_place_over_a_deletion_in_another_pane() {
    let scrolls = |mut h: TestHarness, keys: &str| {
        dispatch(&mut h.stoat, &SplitDown);
        h.type_keys(keys);
        h.run_held_blocking();
        fit(&mut h);
        each_view(&mut h, |editor| editor.scroll_row)
    };
    let narrowed = {
        let mut h = shown(&long_lines());
        h.hold_blocking();
        h.resize(90, 41);
        h
    };

    assert_eq!(scrolls(shown_unwrapped(150), "x d"), [150, 0]);
    assert_eq!(scrolls(narrowed, "g g 2 1 0 x d"), [0, 0]);
}

/// A jump from outside is no input, so the next paint holds the place it goes
/// to.
#[test]
fn a_jump_from_outside_ahead_of_the_first_wrap_keeps_its_line_on_the_row() {
    let mut h = shown_unwrapped(0);
    goto(&mut h, "200");
    h.snapshot();

    let ahead = cursor_rows(&mut h);
    h.run_held_blocking();
    fit(&mut h);
    assert_eq!(
        (ahead, cursor_rows(&mut h)),
        (vec![Some(19)], vec![Some(19)]),
    );
}

/// A jump that opens a long text lands over its unwrapped rows, and again once
/// the first wrap has moved them. The second landing would undo what moved the
/// view in between.
///
/// Each pair holds the cursor's row ahead of the first wrap and behind it, for
/// a wrap that lands ahead of the next paint and for one that lands behind it.
#[test]
fn what_moves_the_view_behind_a_jump_ahead_of_the_first_wrap_stays() {
    let rows = |follow: &dyn Fn(&mut TestHarness)| {
        [false, true].map(|painted| {
            let mut h = shown_by_a_jump("200");
            follow(&mut h);
            if painted {
                h.snapshot();
            }

            let ahead = cursor_rows(&mut h)[0];
            h.run_held_blocking();
            h.run_until_parked();
            fit(&mut h);
            [ahead, cursor_rows(&mut h)[0]]
        })
    };
    let sent = |events: &[Event]| {
        rows(&|h| {
            for event in events {
                h.stoat.update(event.clone());
            }
        })
    };
    let typed = |keys: &str| {
        let keys: Vec<Event> = keys.chars().map(|c| key(c, KeyModifiers::NONE)).collect();
        sent(&keys)
    };

    assert_eq!(
        [
            rows(&|_| ()),
            sent(&[mouse(MouseEventKind::Moved)]),
            rows(&|h| {
                dispatch(&mut h.stoat, &AddNewlineAbove);
                h.snapshot();
            }),
        ],
        [[[Some(19), Some(20)]; 2]; 3],
        "nothing, a mouse move and a line that no input opens above should let \
         the jump land again",
    );
    assert_eq!(
        [
            typed("10j"),
            typed("50j"),
            typed("zt"),
            sent(&[key('d', KeyModifiers::CONTROL)]),
            sent(&vec![mouse(MouseEventKind::ScrollDown); 20]),
            rows(&|h| {
                goto(h, "100-110");
                h.snapshot();
            }),
            rows(&|h| {
                for c in "/line 100".chars() {
                    h.stoat.update(key(c, KeyModifiers::NONE));
                }
                h.stoat.drive_background();
            }),
            rows(&|h| {
                h.write_file("long.txt", &("new\n".repeat(5) + &long_lines()));
                reload_clean_buffers(&mut h.stoat);
                h.snapshot();
            }),
            rows(&|h| {
                focused(h).held_screen_row = Some(5);
                h.snapshot();
                h.stoat.update(key('j', KeyModifiers::NONE));
            }),
        ],
        [
            Some(29),
            Some(36),
            Some(0),
            Some(19),
            None,
            Some(24),
            Some(19),
            Some(19),
            Some(6),
        ]
        .map(|row| [[row; 2]; 2]),
        "keys, the wheel, another jump from outside, the preview of a search, a \
         reload, and a line down from a held row",
    );
}

/// The lines of a range take more rows once they wrap. A view that kept the
/// cursor's line on its row would lose the first ones.
///
/// A split and a diff view are narrower, and the range takes more rows there
/// than the view has. A cursor that moved ahead of the switch keeps its row.
#[test]
fn a_jump_to_a_range_lands_again_over_the_wrapped_rows() {
    let rows = |follow: &dyn Fn(&mut TestHarness)| {
        let mut h = shown_by_a_jump("200-215");
        follow(&mut h);
        h.snapshot();
        let ahead = cursor_rows(&mut h);
        h.run_held_blocking();
        fit(&mut h);
        (ahead, cursor_rows(&mut h))
    };
    assert_eq!(
        [
            rows(&|_| ()),
            rows(&|h| {
                h.stoat.update(mouse(MouseEventKind::Moved));
            }),
            rows(&|h| {
                h.stoat.update(key(';', KeyModifiers::NONE));
            }),
            rows(&|h| {
                h.stoat.update(key(';', KeyModifiers::ALT));
            }),
            rows(&|h| {
                dispatch(&mut h.stoat, &SplitRight);
            }),
            rows(&|h| focused(h).set_diff_view(true)),
            rows(&|h| {
                dispatch(&mut h.stoat, &GotoLineStart);
                focused(h).set_diff_view(true);
            }),
        ],
        [
            (vec![Some(27)], vec![Some(35)]),
            (vec![Some(27)], vec![Some(35)]),
            (vec![Some(27)], vec![Some(35)]),
            (vec![Some(12)], vec![Some(12)]),
            (vec![Some(27); 2], vec![Some(19); 2]),
            (vec![Some(27)], vec![Some(19)]),
            (vec![Some(27)], vec![Some(27)]),
        ],
        "nothing, a mouse move, a collapsed selection, a flipped one, a split, a \
         diff view, and one behind a move",
    );
}

/// The rows that the first wrap brings are other ones, so the terminal has
/// nothing to glide over.
#[test]
fn a_jump_that_lands_again_over_the_wrapped_rows_draws_no_glide() {
    let mut h = shown_by_a_jump("200");
    let ahead = mem::take(&mut focused(&mut h).pool_swap);
    h.run_held_blocking();
    fit(&mut h);
    assert_eq!((ahead, focused(&mut h).pool_swap), (false, true));
}

/// The rows of an edit in 100 rows or more come from the pool too.
#[test]
fn a_paste_of_many_lines_keeps_the_cursor_on_its_screen_row() {
    let mut h = shown(&long_lines());
    h.stoat
        .registers
        .write(Register::Unnamed, vec![long_lines()]);
    h.hold_blocking();
    h.type_keys("P");
    h.snapshot();

    let ahead = cursor_rows(&mut h);
    h.run_held_blocking();
    fit(&mut h);
    assert_eq!(
        (ahead, cursor_rows(&mut h)),
        (vec![Some(36)], vec![Some(36)]),
    );
}

#[test]
fn a_click_ahead_of_the_rewrap_keeps_its_line_on_the_row() {
    let mut h = shown(&long_lines());
    focused(&mut h).scroll_row = 100;
    h.snapshot();

    h.hold_blocking();
    h.resize(90, 41);
    h.stoat
        .update(mouse(MouseEventKind::Down(MouseButton::Left)));
    let clicked = cursor_rows(&mut h);
    h.run_held_blocking();
    fit(&mut h);
    assert_eq!(
        (clicked, cursor_rows(&mut h)),
        (vec![Some(10)], vec![Some(10)]),
    );
}

/// A long text shows with no wrapping until its first wrap lands. The scroll
/// row of a restored view counts the wrapped rows, so the line at the top until
/// then is not the one to keep. An input that moves nothing leaves it at that.
#[test]
fn a_restored_view_keeps_its_scroll_row_over_the_first_wrap() {
    let scroll_rows = |input: Option<Event>| {
        let mut h = shown_unwrapped(189);
        if let Some(input) = input {
            h.stoat.update(input);
        }
        h.snapshot();
        h.run_held_blocking();
        fit(&mut h);
        h.editor_scroll_rows()
    };
    assert_eq!(
        [
            scroll_rows(None),
            scroll_rows(Some(mouse(MouseEventKind::Moved))),
        ],
        [[189], [189]],
    );
}

/// The first wrap can land for a width that the pane has left. It shows the
/// restored line at the top, and the rewrap to the width of the pane moves the
/// rows once more.
#[test]
fn a_width_ahead_of_the_first_wrap_keeps_the_first_line_of_a_restored_view() {
    let mut h = shown_unwrapped(189);
    h.resize(90, 41);
    h.run_held_blocking();
    h.run_until_parked();
    let _ = h.stoat.render();

    let first = top_lines(&mut h);
    fit(&mut h);
    assert_eq!((first, top_lines(&mut h)), (vec![Some(94)], vec![Some(94)]));
}

/// The scroll row of a saved view counts the rows of the window that the
/// session closed in.
#[test]
fn a_session_in_another_window_size_keeps_the_cursor_on_its_screen_row() {
    let rows = |columns, rows| {
        let mut h = shown(&long_lines());
        restart(&mut h, columns, rows);

        h.hold_blocking();
        h.snapshot();
        let ahead = cursor_rows(&mut h);
        h.run_held_blocking();
        fit(&mut h);
        [ahead, cursor_rows(&mut h)]
    };
    assert_eq!(
        [(150, 41), (220, 41), (90, 41), (150, 14)].map(|(columns, lines)| rows(columns, lines)),
        [22, 22, 22, 9].map(|row| [vec![Some(row)], vec![Some(row)]]),
        "ahead of the first wrap and behind it, in the same window, in a wider, a \
         narrower and a lower one",
    );
}

#[test]
fn a_session_keeps_the_place_that_each_view_closed_at() {
    let views = |close: &dyn Fn(&mut TestHarness)| {
        let mut h = shown(&long_lines());
        close(&mut h);
        restart(&mut h, 90, 41);
        fit(&mut h);
        (top_lines(&mut h), cursor_rows(&mut h))
    };
    assert_eq!(
        [
            views(&|h| {
                focused(h).scroll_row = 100;
                h.snapshot();
            }),
            views(&|h| {
                h.seed_current_diff_map(&("gone\n".repeat(60) + &long_lines()));
                focused(h).set_diff_view(true);
                fit(h);
            }),
            views(&|h| {
                h.hold_blocking();
                h.resize(220, 41);
            }),
        ],
        [
            (vec![Some(50)], vec![None]),
            (vec![Some(193)], vec![Some(22)]),
            (vec![Some(193)], vec![Some(22)]),
        ],
        "a view without its cursor, a diff view and a view that rewraps",
    );
}

/// The session can end between the two landings of a jump into a long text. A
/// reload ahead of that takes the place of the second one.
#[test]
fn a_session_lands_a_jump_again_that_waits_for_the_first_wrap() {
    let row = |follow: &dyn Fn(&mut TestHarness)| {
        let mut h = shown_by_a_jump("200-215");
        follow(&mut h);
        restart(&mut h, 150, 41);
        fit(&mut h);
        cursor_rows(&mut h)[0]
    };
    let reload = |h: &mut TestHarness| {
        h.write_file("long.txt", &("new\n".repeat(5) + &long_lines()));
        reload_clean_buffers(&mut h.stoat);
        h.run_until_parked();
        h.stoat.drive_background();
    };
    assert_eq!([row(&|_| ()), row(&reload)], [Some(35), Some(27)]);
}

/// A reload behind a tab moves the text, and the view follows it at its next
/// paint. The session can end before that.
#[test]
fn a_session_keeps_the_place_of_a_view_that_waits_behind_a_tab() {
    let mut h = shown(&short_lines());
    dispatch(&mut h.stoat, &NewTab);
    fit(&mut h);
    h.write_file("long.txt", &("new\n".repeat(40) + &short_lines()));
    reload_clean_buffers(&mut h.stoat);
    h.settle();
    h.stoat.drive_background();

    restart(&mut h, 150, 41);
    dispatch(&mut h.stoat, &PrevTab);
    fit(&mut h);
    assert_eq!(
        (top_lines(&mut h), cursor_rows(&mut h)),
        (vec![Some(220)], vec![Some(22)]),
    );
}

/// A replayed macro can scroll the new pane of a split before it paints.
#[test]
fn a_scroll_ahead_of_the_first_paint_of_a_split_stays() {
    let rows = cursor_rows_after(&short_lines(), |h| {
        let keys = "space a s z j".to_owned();
        h.stoat.registers.write(Register::Named('m'), vec![keys]);
        h.type_keys("q m");
    });
    assert_eq!(rows, [Some(22), Some(21)]);
}

#[test]
fn a_view_without_its_cursor_keeps_its_first_line() {
    let text = long_lines();
    let base = text.replace("line 290 ", "base 290 ");
    let lines = |change: &dyn Fn(&mut TestHarness)| {
        let mut h = shown(&text);
        h.seed_current_diff_map(&("gone\n".repeat(60) + &base));
        focused(&mut h).scroll_row = 100;
        h.snapshot();
        let before = (cursor_rows(&mut h), top_lines(&mut h));

        change(&mut h);
        fit(&mut h);
        (before, top_lines(&mut h))
    };

    let opens = |h: &mut TestHarness| {
        focused(h).set_diff_view(true);
        fit(h);
    };
    assert_eq!(
        [
            lines(&|h| {
                dispatch(&mut h.stoat, &SplitRight);
            }),
            lines(&opens),
            lines(&|h| {
                opens(h);
                h.seed_current_diff_map(&("gone\n".repeat(90) + &base));
            }),
            lines(&|h| {
                opens(h);
                focused(h).set_diff_view(false);
            }),
        ],
        [2, 1, 1, 1].map(|panes| ((vec![None], vec![Some(50)]), vec![Some(50); panes])),
        "a split, and a diff view that opens, that gets more removed lines and \
         that closes",
    );
}

/// A landing that finds no change closes a diff view with no input ahead of it.
/// The removed lines between the first line and the cursor go with the view.
#[test]
fn a_cursor_that_a_closed_diff_view_brings_back_stays_in_a_lower_window() {
    let text = short_lines();
    let mut h = shown(&text);
    h.seed_current_diff_map(&text.replace("line 200\n", &"gone\n".repeat(30)));
    focused(&mut h).set_diff_view(true);
    fit(&mut h);

    focused(&mut h).scroll_row -= 25;
    fit(&mut h);
    let mut rows = vec![cursor_rows(&mut h)];
    focused(&mut h).set_diff_view(false);
    fit(&mut h);
    rows.push(cursor_rows(&mut h));
    h.resize(150, 11);
    rows.push(cursor_rows(&mut h));
    assert_eq!(rows, [[None], [Some(18)], [Some(6)]]);
}

/// The rows of a wrapped inlay hold no text of their own. A view that starts on
/// one keeps the text it finds further down.
#[test]
fn a_view_that_starts_inside_an_inlay_stays_there() {
    let mut h = shown(&short_lines());
    let editor = focused(&mut h);
    let snapshot = editor.display_map.snapshot();
    let buffer = snapshot.buffer_snapshot();
    let line_end = buffer.rope().point_to_offset(Point::new(100, 0)) - 1;
    let inlay = (
        buffer.anchor_at(line_end, Bias::Right),
        " hint".repeat(100),
        InlayKind::Hint,
    );
    editor.display_map.splice_inlays(Vec::new(), vec![inlay]);
    editor.scroll_row = 101;

    let tops = [42, 43, 44].map(|rows| {
        h.resize(150, rows);
        h.editor_scroll_rows()
    });
    assert_eq!(tops, [[101]; 3]);
}

/// The frame reads what it stores the cells of a pane under before the paint
/// moves the view.
#[test]
fn a_view_that_scrolls_back_in_a_lower_window_shows_its_own_rows() {
    let mut h = shown(&short_lines());
    h.stoat.update(Event::Resize(150, 13));
    let _ = h.stoat.render();

    let editor = focused(&mut h);
    editor.scroll_row = 180;
    editor.scroll_offset = 180.0;
    let content = h.snapshot().content.clone();
    assert_eq!(
        content.lines().next().map(str::trim_end),
        Some("  22  \u{2502}line 181"),
    );
}

/// Open `text` in two halves of 40 rows, each with the cursor on line 200, and
/// the focus in the right one.
fn halves(text: &str) -> TestHarness {
    let mut h = shown(text);
    h.type_keys("g g 2 0 0 g g");
    dispatch(&mut h.stoat, &SplitRight);
    fit(&mut h);
    h
}

/// The number that the line at the top of a view says, and the row of the view
/// on which its cursor stands.
type Place = (Option<u32>, Option<u32>);

fn places(h: &mut TestHarness) -> Vec<Place> {
    let numbers = each_view(h, |editor| {
        let top = DisplayPoint::new(editor.scroll_row, 0);
        let snapshot = editor.display_map.snapshot();
        let row = snapshot.display_to_buffer(top)?.row;
        let line = snapshot.buffer_snapshot().rope().line_at_row(row);
        line.split(' ').nth(1)?.parse().ok()
    });
    numbers.into_iter().zip(cursor_rows(h)).collect()
}

/// The place of the left one of [`halves`], after `keys` in the right one and
/// after their undo.
fn left_half_over(text: &str, keys: &str) -> [Place; 2] {
    let mut h = halves(text);
    [keys, "u"].map(|keys| {
        h.type_keys(keys);
        fit(&mut h);
        places(&mut h)[0]
    })
}

/// An edit moves no scroll row, so each line that comes or goes above a view
/// would move the text under it.
#[test]
fn an_edit_elsewhere_leaves_the_text_of_a_view_on_its_rows() {
    let (short, long) = (short_lines(), long_lines());
    let [short_place, long_place] = [&short, &long].map(|text| places(&mut halves(text))[0]);
    assert_eq!(
        (short_place, long_place.1),
        ((Some(164), Some(36)), Some(36))
    );

    assert_eq!(
        [
            left_half_over(&short, "g g 1 0 x d"),
            left_half_over(&short, "g g o escape"),
            left_half_over(&short, "2 1 0 g g 1 0 x d"),
        ],
        [[short_place; 2]; 3],
        "ten lines less and one more above, and ten lines less below",
    );
    assert_eq!(
        [
            left_half_over(&long, "g g 1 0 x d"),
            left_half_over(&long, "% y g g P"),
        ],
        [[long_place; 2]; 2],
        "ten lines less and 300 lines more, which wrap on the pool",
    );
    assert_eq!(
        [&short, &long].map(|text| left_half_over(text, "% ~").map(|(line, _)| line)),
        [short_place, long_place].map(|(line, _)| [line; 2]),
        "a new text in as many lines, which takes the cursor to its end",
    );
}

#[test]
fn an_edit_elsewhere_that_takes_the_text_of_a_view_shows_what_is_left() {
    let text = short_lines();
    let stays = (Some(164), Some(36));
    assert_eq!(
        [
            left_half_over(&text, "x d"),
            left_half_over(&text, "x d 1 7 0 g g 1 0 x d"),
            left_half_over(&text, "1 9 0 g g 2 0 x d"),
            left_half_over(&text, "1 6 0 g g 1 0 x d"),
            left_half_over(&text, "1 6 0 g g 5 0 x d"),
            left_half_over(&text, "1 5 0 g g 2 0 0 x d"),
        ],
        [
            [stays, stays],
            [(Some(154), Some(36)), stays],
            [(Some(164), Some(26)), stays],
            [(Some(154), Some(36)), stays],
            [(Some(210), Some(0)), stays],
            [(Some(114), Some(36)), stays],
        ],
        "the line of the cursor, that one and then ten above the next, 20 lines \
         around it, the first line, the whole view, and all up to the end of the text",
    );
}

#[test]
fn a_view_away_from_its_cursor_keeps_its_first_line_over_an_edit_elsewhere() {
    let mut h = halves(&short_lines());
    each_view(&mut h, |editor| editor.scroll_row = 60);
    fit(&mut h);
    let steps = ["", "g g 1 0 x d", "u", "6 1 g g 5 x d", "u"].map(|keys| {
        h.type_keys(keys);
        fit(&mut h);
        places(&mut h)[0]
    });
    assert_eq!(
        steps.map(|(line, row)| (line, row.is_some())),
        [61, 61, 61, 66, 61].map(|line| (Some(line), false)),
        "ten lines less above the view, and the first five of the view",
    );
}

/// The lines typed above a view at the top of a file push its text down as long
/// as the file fits the pane. Only what no longer fits goes out at the top.
#[test]
fn a_view_at_the_top_scrolls_as_far_as_the_last_line_needs() {
    let views = |lines: usize, keys: &str| {
        let text: String = short_lines().split_inclusive('\n').take(lines).collect();
        let mut h = TestHarness::with_size(150, 41);
        let path = h.write_file("short.txt", &text);
        h.open_file(&path);
        h.type_keys("5 g g");
        dispatch(&mut h.stoat, &SplitRight);
        fit(&mut h);

        [keys, "u"].map(|keys| {
            h.type_keys(keys);
            fit(&mut h);
            cursor_rows(&mut h)[0]
        })
    };
    assert_eq!(
        [
            views(20, "g g x y 3 P"),
            views(38, "g g x y 3 P"),
            views(300, "g g x y 3 P"),
            views(300, "g g 3 x d"),
        ],
        [7, 5, 4, 1].map(|row| [Some(row), Some(4)]),
        "three lines more over 20 lines, over 38 and over 300, and three less",
    );
}

#[test]
fn a_view_behind_a_tab_shows_its_text_again_over_an_edit_elsewhere() {
    let view_after = |keys: &str, back: &dyn Fn(&mut TestHarness)| {
        let mut h = shown(&short_lines());
        dispatch(&mut h.stoat, &NewTab);
        h.open_file(&PathBuf::from("/test/long.txt"));
        h.type_keys(keys);
        fit(&mut h);
        back(&mut h);
        fit(&mut h);
        places(&mut h)
    };
    let shows = |h: &mut TestHarness| {
        dispatch(&mut h.stoat, &PrevTab);
    };
    assert_eq!(
        [
            view_after("g g 1 0 x d", &shows),
            view_after("1 5 0 g g 2 0 0 x d", &shows),
            view_after("g g 1 0 x d", &|h| {
                restart(h, 150, 41);
                shows(h);
            }),
        ],
        [
            [(Some(181), Some(22))],
            [(Some(112), Some(38))],
            [(Some(181), Some(22))],
        ],
        "ten lines less, no line left, and a session that ends ahead of the paint",
    );
}

/// Delete line 150 and all lines below.
const CUT: &str = "1 5 0 g g 2 0 0 x d";

/// Make the window half as high and then as high as it was.
const LOW_AND_HIGH: &str = "low and high";

/// Give the place of the left half after each of `steps` in the right one, once
/// `left` is typed in the left one.
fn left_after_steps(left: &str, steps: [&str; 3]) -> [Place; 3] {
    let mut h = halves(&short_lines());
    for keys in ["space a h", left, "space a l"] {
        h.type_keys(keys);
    }
    fit(&mut h);

    steps.map(|keys| {
        if keys == LOW_AND_HIGH {
            h.resize(150, 21);
            h.resize(150, 41);
        } else {
            h.type_keys(keys);
        }
        fit(&mut h);
        places(&mut h)[0]
    })
}

/// The edits after the one that took the text of a view find the view where it
/// is, and the undo of them all brings it back to where it was.
#[test]
fn an_undo_elsewhere_brings_a_view_back_as_it_was() {
    let and_back = format!("{CUT} u");
    let and_another = format!("{CUT} u g g x d");
    assert_eq!(
        [
            left_after_steps("", [CUT, "space a h space a l", "u"]),
            left_after_steps("1 4 0 g g v 2 0 0 g g", [CUT, "", "u"]),
            left_after_steps("", [CUT, "o escape o escape o escape", "u u u u"]),
            left_after_steps("", [&and_another, CUT, "u"]),
            left_after_steps("", [CUT, "space a h 2 0 k space a l", "u"]),
            left_after_steps("2 5 g g z z", ["g g 1 0 x d", "", "u"]),
            left_after_steps("", [&and_back, LOW_AND_HIGH, "g g x d u"]),
            left_after_steps("", ["g g x d P", LOW_AND_HIGH, "g g x d u"]),
            left_after_steps(
                "g g 1 9 1 x d g e 2 0 k",
                ["g e 9 k 1 0 x d", "g g x d", "u"],
            ),
        ],
        [
            [(114, 36), (114, 36), (164, 36)],
            [(114, 35), (114, 35), (164, 36)],
            [(114, 36), (114, 36), (164, 36)],
            [(164, 36), (115, 36), (164, 36)],
            [(114, 36), (114, 16), (114, 16)],
            [(11, 14), (11, 14), (6, 19)],
            [(164, 36), (184, 16), (184, 16)],
            [(164, 36), (184, 16), (184, 16)],
            [(262, 18), (255, 25), (262, 18)],
        ]
        .map(|steps| steps.map(|(line, row)| (Some(line), Some(row)))),
        "the focus passes through, a selection reaches into the removed lines, \
         more lines come at the end, another undo and another edit come first, the \
         reader goes on from there, lines above a view near the top go, the window \
         changes its height behind the undo and behind a paste of what was cut, and \
         a line number has a digit less over blank rows under the last line",
    );
}

/// Several edits can each take the text of a view. Each undo step brings the view
/// back to where the edit found it, and so does one undo of more edits than the
/// notes hold.
#[test]
fn each_undo_elsewhere_brings_a_view_back_by_one_edit() {
    let many = format!("5 0 g g {}", "x d ".repeat(101));
    let from_the_top = format!("{CUT} {}", "g g x d ".repeat(100));
    let and_motions = format!("{CUT} {}", "k ".repeat(101));
    assert_eq!(
        [
            left_after_steps("", ["x d x d x d", "u", "u"]),
            left_after_steps("", [CUT, "% d u", "u"]),
            left_after_steps("5 0 g g z z", [&many, "", "1 0 1 u"]),
            left_after_steps("", [&from_the_top, "", "1 0 1 u"]),
            left_after_steps("", ["g g x d", &and_motions, "u"]),
        ],
        [
            [(164, 36), (164, 36), (164, 36)],
            [(114, 36), (114, 36), (164, 36)],
            [(31, 19), (31, 19), (31, 19)],
            [(114, 36), (114, 36), (164, 36)],
            [(164, 36), (115, 36), (164, 36)],
        ]
        .map(|steps| steps.map(|(line, row)| (Some(line), Some(row)))),
        "the lines of the cursor one by one, all that was left, a hundred and one \
         lines, a hundred lines from the top behind a cut of the view, and such a \
         cut with a hundred and one motions behind it",
    );
}

/// Two edits can cancel each other out by hand, as a cut and a paste do. The view
/// goes back with the text, so such pairs do not move it bit by bit.
#[test]
fn a_text_that_is_back_by_hand_brings_a_view_back() {
    let there_and_back = |left: &str, there: &str, back: &str| {
        let twice = format!("{there} {back} {there} {back}");
        left_after_steps(left, [there, back, &twice])
    };
    let copies = "x y 3 p 2 0 0 g g";
    let copy_below = "1 0 0 g g x y 2 5 0 g g p 2 0 0 g g";
    let at = |line, row| (Some(line), Some(row));
    assert_eq!(
        [
            there_and_back("", "2 0 0 g g x d", "P"),
            there_and_back("", "1 9 8 g g 5 x d", "P"),
            there_and_back("", "% d", "P"),
            there_and_back(
                copy_below,
                "g g ~ ~ 1 0 0 g g x d 2 5 0 g g p",
                "d 1 0 0 g g P",
            ),
            there_and_back("x", "2 0 0 g g o z escape", "x d"),
            there_and_back(copies, "2 0 3 g g x d", "2 0 0 g g P"),
            there_and_back(copies, "2 0 0 g g x y P", "d"),
        ],
        [
            [at(164, 36); 3],
            [at(164, 34); 3],
            [(None, Some(0)), (Some(164), None), (Some(164), None)],
            [at(197, 3); 3],
            [at(164, 37), at(164, 36), at(164, 36)],
            [at(167, 33), at(167, 34), at(167, 36)],
            [at(168, 33), at(167, 33), at(167, 33)],
        ],
        "the line of the cursor, the lines around it and the whole text cut and \
         pasted, a line above the view taken below a copy of it, a line opened \
         below a selected one, and among copies of one line the last taken to the \
         top, and another one put there and removed",
    );
}

/// A range loses its rows when an edit replaces their text. That text can come
/// back by hand while the view shows other rows, so such a view goes on from where
/// it stands. An undo brings the rows back as well.
#[test]
fn a_text_that_is_back_by_hand_leaves_a_view_of_ranges_alone() {
    let mut h = halves(&short_lines());
    h.type_keys("space a h");
    h.show_line_ranges(&[(0..60, None), (197..240, None)], None);
    h.type_keys("space a l");
    fit(&mut h);

    let steps = ["", "% ~ ~", "u u", "g g ~ ~"].map(|keys| {
        h.type_keys(keys);
        fit(&mut h);
        places(&mut h)[0]
    });
    assert_eq!(
        steps,
        [
            (Some(27), Some(36)),
            (Some(164), None),
            (Some(27), Some(36)),
            (Some(27), Some(36)),
        ],
        "at first, over the letters of the whole text in the other case and back, \
         over the undo of that, and over the first letter there and back"
    );
}

/// The empty row that ends a text belongs to the line above it. The view of a
/// text without any line stays at the top, where its cursor stands.
#[test]
fn a_view_on_the_empty_last_row_follows_the_line_above_it() {
    assert_eq!(
        [
            left_after_steps("g e j", ["g g x d", "2 0 0 g g 2 0 0 x d", "u"]),
            left_after_steps("g e j", ["2 9 0 g g 2 0 x d", "g g x d", "u u"]),
            left_after_steps("", ["% d 2 P", "", "% d i l i n e space 7 enter escape"]),
        ],
        [
            [(262, 39), (165, 36), (262, 39)],
            [(262, 28), (262, 28), (262, 39)],
            [(1, 0), (1, 0), (7, 0)],
        ]
        .map(|steps| steps.map(|(line, row)| (Some(line), Some(row)))),
        "all lines of the view go behind the first one of the text, the last lines \
         of the text go, and a paste and typed lines come into an empty text",
    );
}

/// An edit can come while a rewrap runs, and a large one starts a rewrap. The
/// rewrap keeps what it keeps with no edit, which is the row of the cursor, or
/// the place where a jump lands.
///
/// Each pair holds the place of the left view ahead of the landing and behind it.
#[test]
fn an_edit_elsewhere_beside_a_rewrap_leaves_the_text_of_a_view_on_its_rows() {
    let lands = |h: &mut TestHarness| {
        h.run_held_blocking();
        h.run_until_parked();
    };
    let resized = |columns: u16| {
        let mut h = halves(&long_lines());
        h.hold_blocking();
        h.resize(columns, 41);
        h.snapshot();
        h
    };
    let jumped = |range: &str| {
        let mut h = shown_by_a_jump(range);
        dispatch(&mut h.stoat, &SplitRight);
        h.snapshot();
        h
    };
    let left_over = |mut h: TestHarness, edit: &dyn Fn(&mut TestHarness)| {
        edit(&mut h);
        h.snapshot();
        let ahead = places(&mut h)[0];
        lands(&mut h);
        fit(&mut h);
        [ahead, places(&mut h)[0]]
    };
    let cut_behind_the_landing = |h: &mut TestHarness| {
        h.type_keys("g g 1 0 x");
        lands(h);
        h.stoat.update(key('d', KeyModifiers::NONE));
    };
    assert_eq!(
        [
            left_over(resized(150), &|h| h.type_keys("% y g g P")),
            left_over(resized(130), &|h| h.type_keys("g g 1 0 x d")),
            left_over(resized(130), &|h| h.type_keys("x d")),
            left_over(resized(230), &|h| {
                h.type_keys("x");
                dispatch(&mut h.stoat, &DeleteSelection);
            }),
            left_over(resized(130), &cut_behind_the_landing),
            left_over(jumped("200"), &cut_behind_the_landing),
        ],
        [
            [(191, 36), (191, 36)],
            [(191, 36), (192, 36)],
            [(191, 36), (192, 36)],
            [(191, 36), (188, 36)],
            [(192, 36), (192, 36)],
            [(195, 21), (195, 21)],
        ]
        .map(|steps| steps.map(|(line, row)| (Some(line), Some(row)))),
        "300 lines more in the same window, ten lines less in a narrower one, the \
         line of the cursor in that one, and in a wider one with no input, and \
         ten lines less right behind the landing, also in a view that a jump placed",
    );
    assert_eq!(
        ["escape", "g g 1 0 x d", "x d"]
            .map(|keys| left_over(jumped("200-215"), &|h| h.type_keys(keys))),
        [
            [(188, 27), (211, 19)],
            [(188, 27), (211, 19)],
            [(188, 12), (195, 19)],
        ]
        .map(|steps| steps.map(|(line, row)| (Some(line), Some(row)))),
        "a jump to a range that waits for its landing, with no edit, with ten \
         lines less above the range, and with all of its lines gone",
    );
}

/// The wheel leaves the cursor behind, and the end of its glide brings the
/// cursor along with no input and no paint.
#[test]
fn a_view_at_the_end_of_a_wheel_glide_keeps_its_text_over_an_edit_elsewhere() {
    let mut h = halves(&short_lines());
    h.type_keys("g g 1 0 x");
    for _ in 0..12 {
        h.stoat.update(mouse(MouseEventKind::ScrollDown));
    }
    while h.stoat.tick_scroll_anim(0.1) {}

    h.type_keys("d");
    fit(&mut h);
    assert_eq!(places(&mut h)[0], (Some(200), Some(3)));
}

/// The keys of a macro run with no paint between them.
#[test]
fn keys_ahead_of_the_paint_find_the_text_of_a_view_on_its_rows() {
    let left_after = |keys: &str| {
        let mut h = halves(&short_lines());
        h.type_keys("space a h");
        fit(&mut h);
        h.stoat
            .registers
            .write(Register::Named('m'), vec![keys.to_owned()]);
        h.type_keys("q m");
        fit(&mut h);
        places(&mut h)[0]
    };
    let cut = "space a l g g 1 0 x d space a h";
    assert_eq!(
        [
            left_after(cut),
            left_after(&format!("{cut} z j")),
            left_after(&format!("{cut} 5 k")),
            left_after(&format!("5 k {cut}")),
            left_after(&format!("z j {cut} 5 k {cut}")),
            left_after("space a l x d P space a h"),
        ],
        [
            (164, 36),
            (165, 35),
            (164, 31),
            (164, 31),
            (165, 30),
            (164, 36)
        ]
        .map(|(line, row)| (Some(line), Some(row))),
        "an edit elsewhere, a scroll and a motion after it, a motion ahead of it, \
         both twice, and the line of the cursor taken and put back",
    );
}

/// A click means the line that the reader saw under it, in a view without the
/// focus too.
#[test]
fn a_click_ahead_of_the_paint_lands_on_the_line_that_the_view_showed() {
    let clicked_after = |edit: &dyn Fn(&mut Stoat)| {
        let mut h = halves(&short_lines());
        h.type_keys("g g 1 0 x");
        edit(&mut h.stoat);
        h.stoat
            .update(mouse(MouseEventKind::Down(MouseButton::Left)));
        fit(&mut h);
        places(&mut h)[0]
    };
    assert_eq!(
        [
            clicked_after(&|stoat| {
                stoat.update(key('d', KeyModifiers::NONE));
            }),
            clicked_after(&|stoat| {
                dispatch(stoat, &DeleteSelection);
            }),
        ],
        [(Some(164), Some(10)); 2],
        "ten lines less by a key, and with no input",
    );
}

/// The view that takes an input follows its cursor over the text it edits.
#[test]
fn an_edit_of_the_focused_view_leaves_its_scroll_alone() {
    let right_after = |keys: &str| {
        let mut h = halves(&short_lines());
        h.type_keys("z z");
        h.type_keys(keys);
        fit(&mut h);
        places(&mut h)[1]
    };
    assert_eq!(
        [
            right_after(""),
            right_after("i enter escape"),
            right_after("[ space"),
            right_after("x y P"),
            right_after("1 0 k 5 x d"),
        ],
        [19, 20, 20, 19, 9].map(|row| (Some(181), Some(row))),
    );
}

/// Serve the edits of a format and of a completion that comes without them.
fn serve_edits(h: &TestHarness) {
    h.fake_lsp().set_capabilities(ServerCapabilities {
        document_formatting_provider: Some(OneOf::Left(true)),
        completion_provider: Some(CompletionOptions {
            resolve_provider: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    });
}

fn edit_lines(from: u32, to: u32, text: &str) -> TextEdit {
    TextEdit {
        range: Range::new(Position::new(from, 0), Position::new(to, 0)),
        new_text: text.into(),
    }
}

/// Format the text with one line more at its top, five less further down, and
/// line 200 indented.
fn format_text(h: &mut TestHarness) {
    let edits = vec![
        edit_lines(0, 0, "use a;\n"),
        edit_lines(150, 155, ""),
        edit_lines(199, 200, "  line 200\n"),
    ];
    h.fake_lsp().set_formatting("/test/long.txt", edits);
    dispatch(&mut h.stoat, &Format);
}

/// Type `wo` at the start of line 200, and accept `item` for it, which inserts
/// `text`.
fn accept_word(h: &mut TestHarness, text: &str, item: ServerItem) {
    h.type_keys("i");
    h.type_text("wo");

    let typed = 1683..1685;
    h.stoat.pending_completion = Some(CompletionPopup {
        selected_idx: Some(0),
        anchor_offset: typed.start,
        prefix_range: typed.clone(),
        ..CompletionPopup::showing(vec![CompletionItem {
            label: "word".into(),
            source: CompletionSource::Lsp,
            kind: None,
            detail: None,
            documentation: None,
            replace_range: anchor_range_in_focused(&h.stoat, typed),
            lead: None,
            insert_text: text.into(),
            is_snippet: text.contains('$'),
            lsp_item: Some(Box::new(item)),
            server: None,
        }])
    });
    h.type_keys("enter");
}

/// No view makes the edits of a language server, so the pane with the focus
/// keeps its text on its rows too.
#[test]
fn an_edit_of_a_language_server_leaves_the_text_of_each_view_on_its_rows() {
    let bare = ServerItem {
        label: "word".into(),
        ..Default::default()
    };
    let importing = ServerItem {
        additional_text_edits: Some(vec![edit_lines(0, 0, "use a;\nuse b;\n")]),
        ..bare.clone()
    };

    let places_after = |edits: &dyn Fn(&mut TestHarness)| {
        let mut h = halves(&short_lines());
        serve_edits(&h);
        h.type_keys("z z");
        edits(&mut h);
        fit(&mut h);
        (places(&mut h), focused(&mut h).display_map.line_count())
    };
    let places = vec![(Some(164), Some(36)), (Some(181), Some(19))];
    assert_eq!(
        [
            places_after(&|h| accept_word(h, "word", importing.clone())),
            places_after(&|h| accept_word(h, "word(${1:arg})", importing.clone())),
            places_after(&|h| {
                h.fake_lsp()
                    .set_completion_resolve("word", importing.clone());
                accept_word(h, "word", bare.clone());
            }),
            places_after(&format_text),
        ],
        [303, 303, 303, 297].map(|lines| (places.clone(), lines)),
        "an import in the accepted item, one beside a placeholder, one that the \
         server adds, and a format that indents the line of the cursor",
    );
}

/// A server's edit puts a cursor whose text it removes behind that text, and the
/// undo leaves the cursor there. The view goes back to its text without it.
#[test]
fn the_undo_of_a_server_edit_brings_a_view_back_without_its_cursor() {
    let undone_at = |text: &str, columns: u16| {
        let mut h = halves(text);
        h.type_keys("space a h z z space a l");
        serve_edits(&h);
        let edits = vec![edit_lines(196, 201, "")];
        h.fake_lsp().set_formatting("/test/long.txt", edits);

        h.hold_blocking();
        h.resize(columns, 41);
        h.snapshot();
        dispatch(&mut h.stoat, &Format);
        h.run_until_parked();
        h.snapshot();
        h.type_keys("u");

        h.run_held_blocking();
        h.run_until_parked();
        fit(&mut h);
        places(&mut h)[0]
    };
    assert_eq!(
        [
            undone_at(&short_lines(), 150),
            undone_at(&long_lines(), 130)
        ],
        [(181, 21), (196, 29)].map(|(line, row)| (Some(line), Some(row))),
        "line 200 should be on row 19 again with the cursor two lines below it, \
         also when the lines wrap to a narrower window",
    );
}

/// An action that no input runs leaves no note of where it takes a view. The
/// edit after it keeps the scroll and does not bring the noted text back.
#[test]
fn a_view_that_an_action_moved_stays_there_over_an_edit_elsewhere() {
    let left_after = |edit: &dyn Fn(&mut TestHarness)| {
        let mut h = halves(&short_lines());
        serve_edits(&h);
        h.type_keys("g g 1 0 x");
        dispatch(&mut h.stoat, &FocusLeft);
        dispatch(&mut h.stoat, &HalfPageDown);
        dispatch(&mut h.stoat, &FocusRight);
        edit(&mut h);
        fit(&mut h);
        places(&mut h)[0]
    };
    assert_eq!(
        [
            left_after(&|_| ()),
            left_after(&|h| {
                dispatch(&mut h.stoat, &DeleteSelection);
            }),
            left_after(&|h| {
                format_text(h);
                h.run_until_parked();
                h.stoat.drive_background();
            }),
        ],
        [(184, 36), (194, 26), (188, 32)].map(|(line, row)| (Some(line), Some(row))),
        "no edit, ten lines less, and a format that takes four lines away",
    );

    let mut h = halves(&short_lines());
    h.type_keys("g g 1 0 x");
    h.stoat.update(key('d', KeyModifiers::NONE));
    dispatch(&mut h.stoat, &FocusLeft);
    dispatch(&mut h.stoat, &HalfPageDown);
    dispatch(&mut h.stoat, &SplitDown);
    fit(&mut h);
    assert_eq!(
        places(&mut h),
        [(205, 15), (204, 16), (11, 0)].map(|(line, row)| (Some(line), Some(row))),
        "a split should copy the place that the action gave the view",
    );
}

/// A preview takes the view to its match, and a new width moves every row while
/// the prompt is open.
#[test]
fn a_prompt_that_is_left_gives_the_view_back() {
    // A view that shows its cursor holds that row, and its top line depends on
    // the width.
    let held = |h: &mut TestHarness| {
        let (line, row) = places(h)[0];
        (line.filter(|_| row.is_none()), row)
    };
    let left = |keys: &str, prompt: &str, query: &str, columns: u16| {
        let mut h = shown(&long_lines());
        h.type_keys(keys);
        fit(&mut h);
        let opened_over = held(&mut h);

        h.type_keys(prompt);
        h.type_text(query);
        fit(&mut h);
        h.resize(columns, 41);
        fit(&mut h);
        h.type_keys("escape");
        fit(&mut h);
        (opened_over, held(&mut h))
    };
    let prompts_over = |keys: &str| {
        ["/", "s"].map(|prompt| {
            ["", "line 210 "]
                .map(|query| [150, 90].map(|columns| left(keys, prompt, query, columns)))
        })
    };

    assert_eq!(
        [prompts_over("2 0 x"), prompts_over("2 0 x 4 0 z j")],
        [(None, Some(36)), (Some(222), None)].map(|place| [[[(place, place); 2]; 2]; 2]),
        "a view with its cursor, and one that starts below it",
    );
}

/// The first wrap of a long text can land while a prompt is open. The scroll row
/// of a restored view counts the wrapped rows from the start.
#[test]
fn a_prompt_that_is_left_behind_the_first_wrap_gives_the_view_back() {
    let left = |scroll_row: u32, keys: &str, query: &str| {
        let mut h = shown_unwrapped(scroll_row);
        for c in keys.chars() {
            h.stoat.update(key(c, KeyModifiers::NONE));
        }
        h.snapshot();
        let opened_over = cursor_rows(&mut h);

        h.type_keys("/");
        h.type_text(query);
        h.run_held_blocking();
        fit(&mut h);
        h.type_keys("escape");
        fit(&mut h);
        (opened_over, cursor_rows(&mut h), h.editor_scroll_rows())
    };

    for query in ["", "line 250 "] {
        assert_eq!(
            [left(0, "200ggzz", query), left(189, "", query)],
            [
                (vec![Some(19)], vec![Some(19)], vec![379]),
                (vec![None], vec![None], vec![189]),
            ],
            "a cursor in the view and a restored scroll row, under {query:?}",
        );
    }
}

/// What the loop reads together goes ahead of one paint. So a key can come right
/// behind Escape, and a reload between a keystroke and its preview.
#[test]
fn a_view_that_a_prompt_gives_back_waits_for_no_paint() {
    let rows = |keys: &str, change: &dyn Fn(&mut TestHarness)| {
        let mut h = shown(&long_lines());
        h.type_keys(keys);
        h.type_keys("/");
        h.type_text("line 250 ");
        fit(&mut h);

        change(&mut h);
        fit(&mut h);
        cursor_rows(&mut h)
    };
    let left_with_a_key = |h: &mut TestHarness| {
        for event in [escape(), key('j', KeyModifiers::NONE)] {
            h.stoat.update(event);
        }
    };

    assert_eq!(
        [
            rows("", &left_with_a_key),
            rows("", &|h| {
                reload_with_lines_above(h);
                left_with_a_key(h);
            }),
            rows("4 0 z j", &left_with_a_key),
            rows("", &|h| {
                h.stoat.update(key('x', KeyModifiers::NONE));
                reload_with_lines_above(h);
                h.stoat.drive_background();
            }),
        ],
        [[Some(23)], [Some(23)], [Some(3)], [Some(22)]],
        "a line down, the same behind a reload and from a cursor above the view, \
         and a query that stops matching around a reload",
    );
}

/// A jump from outside can show another file while a prompt is open. The rows of
/// the view that the prompt opened over say nothing about that one.
#[test]
fn a_prompt_that_is_left_over_another_file_keeps_the_cursor_there_in_view() {
    let shows_cursor = |text: &str, open: &dyn Fn(&mut TestHarness)| {
        let mut h = TestHarness::with_size(150, 41);
        h.write_file("long.txt", text);
        open(&mut h);
        fit(&mut h);

        h.type_keys("/");
        goto(&mut h, "2");
        fit(&mut h);
        h.type_keys("escape");
        fit(&mut h);
        cursor_rows(&mut h)[0].is_some()
    };
    let over_a_file = |h: &mut TestHarness| {
        let other = h.write_file("other.txt", &long_lines());
        h.open_file(&other);
        fit(h);
        h.type_keys("2 0 0 g g 4 0 z j");
    };
    let over_changes = |h: &mut TestHarness| {
        h.stage_review_scenario("/repo", &[("a.txt", "one\n", &short_lines())]);
        h.cover_with_diff_changes(false);
        fit(h);
        h.type_keys("2 0 0 j");
    };

    assert_eq!(
        [
            shows_cursor("one\ntwo\n", &over_a_file),
            shows_cursor(&short_lines(), &over_a_file),
            shows_cursor(&short_lines(), &over_changes),
        ],
        [true; 3],
        "a shorter file, one with as many lines, and one in place of a changes view",
    );
}

/// The reader can press into another view while a prompt is open. What the prompt
/// previewed belongs to the view that it opened over.
#[test]
fn a_prompt_that_goes_on_over_another_view_starts_from_its_cursor() {
    let halves_after = |prompt: &str, query: &str, more: &str, end: &str| {
        let mut h = halves(&short_lines());
        h.type_keys("1 0 0 g g 1 0 x");
        fit(&mut h);
        let opened_over = places(&mut h)[1];

        h.type_keys(prompt);
        h.type_text(query);
        fit(&mut h);
        assert_ne!(
            places(&mut h)[1],
            opened_over,
            "{query} should move the view"
        );
        for kind in [MouseEventKind::Down, MouseEventKind::Up] {
            h.stoat.update(mouse(kind(MouseButton::Left)));
        }
        fit(&mut h);

        h.type_text(more);
        fit(&mut h);
        h.type_keys(end);
        fit(&mut h);
        let left = places(&mut h);
        (left[0], left[1] == opened_over)
    };

    let pressed = (Some(164), Some(10));
    assert_eq!(
        [
            halves_after("/", "line 25", "", "escape"),
            halves_after("/", "line 25", "5", "escape"),
            halves_after("/", "line 25", "", "enter"),
            halves_after("/", "line 25", "5", "enter"),
            halves_after("/", "line 25", "5", "enter ctrl-o"),
            halves_after("s", "line 10", "5", "backspace"),
            halves_after("s", "line 10", "5", "escape"),
        ],
        [
            pressed,
            pressed,
            (Some(214), Some(36)),
            (Some(236), Some(19)),
            pressed,
            pressed,
            pressed,
        ]
        .map(|half| (half, true)),
        "the half that the reader pressed into, and whether the other one is back",
    );
}

/// A press on a tab shows a view that can stand off its cursor.
#[test]
fn a_prompt_that_is_left_over_another_tab_leaves_the_view_there_alone() {
    let left = |prompt: &str| {
        let mut h = shown(&short_lines());
        h.type_keys("4 0 z j");
        fit(&mut h);
        let stands = places(&mut h);

        dispatch(&mut h.stoat, &NewTab);
        h.open_file(&PathBuf::from("/test/long.txt"));
        fit(&mut h);
        h.type_keys("x");
        h.type_keys(prompt);
        h.type_text("line");
        dispatch(&mut h.stoat, &PrevTab);
        fit(&mut h);
        h.type_keys("escape");
        fit(&mut h);
        (stands, places(&mut h))
    };
    let stands = vec![(Some(221), None)];
    assert_eq!(
        ["/", "s"].map(left),
        [(); 2].map(|()| (stands.clone(), stands.clone()))
    );
}
