//! Where the view of a pane stands after its text fits another width or fewer
//! rows.

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use std::{mem, path::PathBuf};
use stoat::{
    EventLoop,
    action_handlers::dispatch,
    agent_ipc::AgentControl,
    app::focused_editor_mut,
    auto_reload::reload_clean_buffers,
    display_map::{DisplayPoint, InlayKind},
    editor_state::{EditorId, EditorState},
    editor_view::cursor_display_row,
    pane::View,
    register::Register,
    test_harness::TestHarness,
    walkthrough,
};
use stoat_action::{
    Action, GotoFileStart, GotoLineStart, NewTab, PrevTab, SplitDown, SplitRight, ToggleWrap,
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
        [rows(&|_| ()), sent(&[mouse(MouseEventKind::Moved)])],
        [[[Some(19), Some(20)]; 2]; 2],
        "nothing and a mouse move should let the jump land again",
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
