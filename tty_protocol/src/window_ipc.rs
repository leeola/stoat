//! Upstream window-lifecycle events flowing from stoatty to the stoat program.
//!
//! A program's stdin belongs to crossterm mid-session and cannot carry
//! terminal-to-program frames, so window focus, resize, and close events ride a
//! separate local unix socket whose path stoatty exports as
//! `STOATTY_WINDOW_SOCKET`. Each event is one text line.
//!
//! A parser ignores any line whose leading keyword it does not recognize, so the
//! format can grow new event kinds without breaking an older peer. Window `0` is
//! the primary window.

/// A window-lifecycle event stoatty reports upstream for one OS window.
///
/// `window` is the id an Extended Window's `window_open` frame gave it, and `0`
/// is the primary window.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum WindowIpcEvent {
    /// The window gained OS focus.
    Focused { window: u32 },
    /// The window's cell grid was resized to `cols` by `rows`.
    ///
    /// The cell size and the display scale come with the grid, so a program
    /// can size a pixel surface for the window from the report alone.
    Resized {
        window: u32,
        cols: u16,
        rows: u16,
        /// The width and height of one cell in physical px.
        cell: (u16, u16),
        /// The window's display scale in thousandths, 1000 for one physical px
        /// a logical px.
        scale: u32,
    },
    /// The window was closed via its OS close control.
    Closed { window: u32 },
    /// A pointer event at cell `col`, `row` (window-relative) with keyboard
    /// modifiers `mods` as a bitmask. Extended Windows report pointer input
    /// here rather than as PTY mouse escapes, whose coordinates are
    /// primary-grid.
    Mouse {
        window: u32,
        kind: MouseKind,
        col: u16,
        row: u16,
        mods: u8,
    },
    /// The platform zoom combo was pressed while the program held the zoom
    /// claim, `delta` steps in the direction pressed.
    ///
    /// Forwarded rather than acted on, so the program decides what a zoom step
    /// means in its current context. A program that never claims the combo
    /// never sees this and the terminal steps its own font size instead.
    Zoom { window: u32, delta: i32 },
    /// A platform-modifier chord over the character `ch` was pressed while the
    /// program held the zoom claim.
    ///
    /// Cmd or Ctrl with a digit has no terminal byte encoding, so it cannot
    /// reach the program as input at all. Forwarding it here is the only way a
    /// program hears it, and it travels the same claim the zoom combo does. A
    /// program that never claims the combo never sees this.
    Chord { window: u32, ch: char },
    /// Wheel travel at cell `col`, `row` with modifiers `mods`, as `lines` of
    /// fractional travel, positive scrolling the content down.
    ///
    /// The SGR wheel protocol carries whole notches, so a trackpad's sub-line
    /// travel cannot reach a child through it at all. This is what a program
    /// holding the zoom claim hears instead, and it is sent only to such a
    /// program: without the claim the notch path stays exactly as it was.
    Wheel {
        window: u32,
        col: u16,
        row: u16,
        mods: u8,
        lines: f32,
    },
    /// The cell grid a terminal-kind `pool` of window `window` holds, `cols` by
    /// `rows` at the terminal font size.
    ///
    /// The pool's region is declared in the grid's cells, which are a different
    /// size, so only the terminal knows how many terminal cells fit in it. A
    /// program sizes the pane's emulator and PTY to this answer.
    ///
    /// Each window numbers its pools on its own, so `pool` means nothing
    /// without `window`.
    PoolSized {
        window: u32,
        pool: u32,
        cols: u16,
        rows: u16,
    },
    /// A pointer gesture pressed in `pool` of window `window`, a terminal-kind
    /// pool or one a `pool_pointer` frame asked for pixels, with modifiers
    /// `mods` as a bitmask.
    ///
    /// `col` and `row` are the cell of the window's grid under the pointer. In a
    /// terminal pool, `cell_col` and `cell_row` are the pool's cell at the
    /// terminal font size, which only the terminal knows. In a pool that asked
    /// for pixels, they are the pointer's offset from the region's top-left in
    /// physical px, and a drag reports only when the pointer enters another
    /// grid cell. A gesture pressed in either pool rides this event in place of
    /// an SGR report.
    PoolMouse {
        window: u32,
        pool: u32,
        kind: MouseKind,
        col: u16,
        row: u16,
        cell_col: u16,
        cell_row: u16,
        mods: u8,
    },
}

/// A pointer gesture carried by [`WindowIpcEvent::Mouse`] and
/// [`WindowIpcEvent::PoolMouse`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MouseKind {
    Press(MouseButton),
    Release(MouseButton),
    Drag(MouseButton),
    WheelUp,
    WheelDown,
}

/// A pointer button named by a [`MouseKind`].
///
/// [`Self::Back`] and [`Self::Forward`] are the side buttons (m4/m5). They have
/// no in-band terminal encoding a child can parse, so this socket is the only
/// way they reach one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    Back,
    Forward,
}

impl MouseKind {
    /// The verb and argument words this kind encodes to, e.g. `("press",
    /// "left")` or `("wheel", "up")`.
    fn words(self) -> (&'static str, &'static str) {
        match self {
            MouseKind::Press(button) => ("press", button.word()),
            MouseKind::Release(button) => ("release", button.word()),
            MouseKind::Drag(button) => ("drag", button.word()),
            MouseKind::WheelUp => ("wheel", "up"),
            MouseKind::WheelDown => ("wheel", "down"),
        }
    }

    fn from_words(verb: &str, arg: &str) -> Option<MouseKind> {
        Some(match verb {
            "press" => MouseKind::Press(MouseButton::from_word(arg)?),
            "release" => MouseKind::Release(MouseButton::from_word(arg)?),
            "drag" => MouseKind::Drag(MouseButton::from_word(arg)?),
            "wheel" => match arg {
                "up" => MouseKind::WheelUp,
                "down" => MouseKind::WheelDown,
                _ => return None,
            },
            _ => return None,
        })
    }
}

impl MouseButton {
    fn word(self) -> &'static str {
        match self {
            MouseButton::Left => "left",
            MouseButton::Middle => "middle",
            MouseButton::Right => "right",
            MouseButton::Back => "back",
            MouseButton::Forward => "forward",
        }
    }

    fn from_word(word: &str) -> Option<MouseButton> {
        match word {
            "left" => Some(MouseButton::Left),
            "middle" => Some(MouseButton::Middle),
            "right" => Some(MouseButton::Right),
            "back" => Some(MouseButton::Back),
            "forward" => Some(MouseButton::Forward),
            _ => None,
        }
    }
}

impl WindowIpcEvent {
    /// Render the event as a single socket line, without a trailing newline.
    pub fn encode_line(&self) -> String {
        match self {
            WindowIpcEvent::Focused { window } => format!("focused {window}"),
            WindowIpcEvent::Resized {
                window,
                cols,
                rows,
                cell: (cell_w, cell_h),
                scale,
            } => format!("resized {window} {cols} {rows} {cell_w} {cell_h} {scale}"),
            WindowIpcEvent::Closed { window } => format!("closed {window}"),
            WindowIpcEvent::Mouse {
                window,
                kind,
                col,
                row,
                mods,
            } => {
                let (verb, arg) = kind.words();
                format!("mouse {window} {col} {row} {mods} {verb} {arg}")
            },
            WindowIpcEvent::PoolMouse {
                window,
                pool,
                kind,
                col,
                row,
                cell_col,
                cell_row,
                mods,
            } => {
                let (verb, arg) = kind.words();
                format!(
                    "pool_mouse {window} {pool} {col} {row} {cell_col} {cell_row} {mods} {verb} {arg}"
                )
            },
            WindowIpcEvent::Zoom { window, delta } => format!("zoom {window} {delta}"),
            WindowIpcEvent::Chord { window, ch } => format!("chord {window} {ch}"),
            WindowIpcEvent::Wheel {
                window,
                col,
                row,
                mods,
                lines,
            } => format!("wheel {window} {col} {row} {mods} {lines}"),
            WindowIpcEvent::PoolSized {
                window,
                pool,
                cols,
                rows,
            } => format!("pool_sized {window} {pool} {cols} {rows}"),
        }
    }
}

/// Parse one socket line into a [`WindowIpcEvent`].
///
/// Returns `None` for an unrecognized leading keyword (so an older peer skips a
/// newer event kind) and for a known keyword whose arguments are missing, extra,
/// or non-numeric.
pub fn parse_line(line: &str) -> Option<WindowIpcEvent> {
    let mut parts = line.split_whitespace();
    let event = match parts.next()? {
        "focused" => WindowIpcEvent::Focused {
            window: parts.next()?.parse().ok()?,
        },
        "resized" => WindowIpcEvent::Resized {
            window: parts.next()?.parse().ok()?,
            cols: parts.next()?.parse().ok()?,
            rows: parts.next()?.parse().ok()?,
            cell: (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?),
            scale: parts.next()?.parse().ok()?,
        },
        "closed" => WindowIpcEvent::Closed {
            window: parts.next()?.parse().ok()?,
        },
        "mouse" => {
            let window = parts.next()?.parse().ok()?;
            let col = parts.next()?.parse().ok()?;
            let row = parts.next()?.parse().ok()?;
            let mods = parts.next()?.parse().ok()?;
            let kind = MouseKind::from_words(parts.next()?, parts.next()?)?;
            WindowIpcEvent::Mouse {
                window,
                kind,
                col,
                row,
                mods,
            }
        },
        "zoom" => WindowIpcEvent::Zoom {
            window: parts.next()?.parse().ok()?,
            delta: parts.next()?.parse().ok()?,
        },
        "chord" => {
            let window = parts.next()?.parse().ok()?;
            let text = parts.next()?;
            let mut chars = text.chars();
            let ch = chars.next()?;
            // The line splits on whitespace, so a multi-char token is a peer
            // sending something this arm cannot represent rather than a chord.
            if chars.next().is_some() {
                return None;
            }
            WindowIpcEvent::Chord { window, ch }
        },
        "wheel" => WindowIpcEvent::Wheel {
            window: parts.next()?.parse().ok()?,
            col: parts.next()?.parse().ok()?,
            row: parts.next()?.parse().ok()?,
            mods: parts.next()?.parse().ok()?,
            lines: parts.next()?.parse().ok()?,
        },
        "pool_sized" => WindowIpcEvent::PoolSized {
            window: parts.next()?.parse().ok()?,
            pool: parts.next()?.parse().ok()?,
            cols: parts.next()?.parse().ok()?,
            rows: parts.next()?.parse().ok()?,
        },
        "pool_mouse" => {
            let window = parts.next()?.parse().ok()?;
            let pool = parts.next()?.parse().ok()?;
            let col = parts.next()?.parse().ok()?;
            let row = parts.next()?.parse().ok()?;
            let cell_col = parts.next()?.parse().ok()?;
            let cell_row = parts.next()?.parse().ok()?;
            let mods = parts.next()?.parse().ok()?;
            let kind = MouseKind::from_words(parts.next()?, parts.next()?)?;
            WindowIpcEvent::PoolMouse {
                window,
                pool,
                kind,
                col,
                row,
                cell_col,
                cell_row,
                mods,
            }
        },
        _ => return None,
    };

    // A known keyword with trailing tokens is malformed, not a growable line.
    if parts.next().is_some() {
        return None;
    }
    Some(event)
}

#[cfg(test)]
mod tests {
    use super::{MouseButton, MouseKind, WindowIpcEvent, parse_line};

    #[test]
    fn encode_line_renders_each_event() {
        assert_eq!(
            WindowIpcEvent::Focused { window: 2 }.encode_line(),
            "focused 2"
        );
        assert_eq!(
            WindowIpcEvent::Resized {
                window: 2,
                cols: 80,
                rows: 24,
                cell: (9, 18),
                scale: 1250,
            }
            .encode_line(),
            "resized 2 80 24 9 18 1250"
        );
        assert_eq!(
            WindowIpcEvent::Closed { window: 2 }.encode_line(),
            "closed 2"
        );
    }

    #[test]
    fn each_event_round_trips() {
        for event in [
            WindowIpcEvent::Focused { window: 0 },
            WindowIpcEvent::Resized {
                window: 3,
                cols: 120,
                rows: 40,
                cell: (17, 34),
                scale: 2000,
            },
            WindowIpcEvent::Closed { window: 7 },
        ] {
            assert_eq!(parse_line(&event.encode_line()), Some(event));
        }
    }

    #[test]
    fn zoom_events_round_trip_in_both_directions() {
        for event in [
            WindowIpcEvent::Zoom {
                window: 0,
                delta: 1,
            },
            WindowIpcEvent::Zoom {
                window: 3,
                delta: -2,
            },
        ] {
            assert_eq!(parse_line(&event.encode_line()), Some(event));
        }
        assert_eq!(
            WindowIpcEvent::Zoom {
                window: 0,
                delta: -1,
            }
            .encode_line(),
            "zoom 0 -1",
            "a shrink step carries its sign on the wire"
        );
    }

    #[test]
    fn pool_sized_events_round_trip() {
        let event = WindowIpcEvent::PoolSized {
            window: 0,
            pool: 3,
            cols: 96,
            rows: 30,
        };

        assert_eq!(
            (event.encode_line(), parse_line(&event.encode_line())),
            ("pool_sized 0 3 96 30".to_string(), Some(event)),
        );
        assert_eq!(parse_line("pool_sized 0 3 96"), None, "missing rows");
    }

    #[test]
    fn malformed_zoom_lines_yield_none() {
        assert_eq!(parse_line("zoom 0"), None, "missing delta");
        assert_eq!(parse_line("zoom 0 up"), None, "non-numeric delta");
        assert_eq!(parse_line("zoom 0 1 2"), None, "trailing token");
    }

    #[test]
    fn chord_events_round_trip() {
        for event in [
            WindowIpcEvent::Chord { window: 0, ch: '9' },
            WindowIpcEvent::Chord { window: 4, ch: '0' },
        ] {
            assert_eq!(parse_line(&event.encode_line()), Some(event));
        }
        assert_eq!(
            WindowIpcEvent::Chord { window: 0, ch: '9' }.encode_line(),
            "chord 0 9",
            "the character rides the wire bare"
        );
    }

    #[test]
    fn wheel_events_round_trip_with_their_fraction() {
        for event in [
            WindowIpcEvent::Wheel {
                window: 0,
                col: 4,
                row: 9,
                mods: 0,
                lines: 0.25,
            },
            WindowIpcEvent::Wheel {
                window: 2,
                col: 0,
                row: 0,
                mods: 5,
                lines: -1.5,
            },
        ] {
            assert_eq!(parse_line(&event.encode_line()), Some(event));
        }
        assert_eq!(
            WindowIpcEvent::Wheel {
                window: 0,
                col: 4,
                row: 9,
                mods: 0,
                lines: -0.5,
            }
            .encode_line(),
            "wheel 0 4 9 0 -0.5",
            "the travel rides the wire with its sign and its fraction",
        );
    }

    #[test]
    fn malformed_wheel_lines_yield_none() {
        assert_eq!(parse_line("wheel 0 4 9 0"), None, "missing travel");
        assert_eq!(parse_line("wheel 0 4 9 0 up"), None, "non-numeric travel");
        assert_eq!(parse_line("wheel 0 4 9 0 1 2"), None, "trailing token");
    }

    #[test]
    fn malformed_chord_lines_yield_none() {
        assert_eq!(parse_line("chord 0"), None, "missing character");
        assert_eq!(parse_line("chord x 9"), None, "non-numeric window");
        assert_eq!(parse_line("chord 0 99"), None, "multi-character token");
        assert_eq!(parse_line("chord 0 9 8"), None, "trailing token");
    }

    #[test]
    fn unknown_keyword_yields_none() {
        assert_eq!(parse_line("hover 2 10 20"), None);
        assert_eq!(parse_line(""), None);
    }

    #[test]
    fn malformed_known_lines_yield_none() {
        assert_eq!(parse_line("focused"), None, "missing window");
        assert_eq!(parse_line("focused x"), None, "non-numeric window");
        assert_eq!(parse_line("resized 2 80"), None, "missing rows");
        assert_eq!(parse_line("closed 2 3"), None, "trailing token");
        assert_eq!(
            parse_line("resized 2 80 24"),
            None,
            "a resize with no cell or scale"
        );
        assert_eq!(
            parse_line("pool_sized 3 96 30"),
            None,
            "a pool grid with no window"
        );
    }

    #[test]
    fn mouse_events_round_trip() {
        for event in [
            WindowIpcEvent::Mouse {
                window: 2,
                kind: MouseKind::Press(MouseButton::Left),
                col: 10,
                row: 20,
                mods: 0,
            },
            WindowIpcEvent::Mouse {
                window: 5,
                kind: MouseKind::Drag(MouseButton::Right),
                col: 3,
                row: 4,
                mods: 4,
            },
            WindowIpcEvent::Mouse {
                window: 1,
                kind: MouseKind::WheelDown,
                col: 0,
                row: 0,
                mods: 1,
            },
            WindowIpcEvent::Mouse {
                window: 0,
                kind: MouseKind::Press(MouseButton::Back),
                col: 3,
                row: 7,
                mods: 0,
            },
            WindowIpcEvent::Mouse {
                window: 0,
                kind: MouseKind::Press(MouseButton::Forward),
                col: 3,
                row: 7,
                mods: 0,
            },
        ] {
            assert_eq!(parse_line(&event.encode_line()), Some(event));
        }
    }

    #[test]
    fn pool_mouse_events_round_trip() {
        let gesture = |kind, cell_col| WindowIpcEvent::PoolMouse {
            window: 0,
            pool: 3,
            kind,
            col: 10,
            row: 4,
            cell_col,
            cell_row: 5,
            mods: 2,
        };
        let events = [
            gesture(MouseKind::Press(MouseButton::Left), 11),
            gesture(MouseKind::Drag(MouseButton::Left), 12),
            gesture(MouseKind::Release(MouseButton::Left), 12),
        ];

        assert_eq!(
            events.map(|event| (event.encode_line(), parse_line(&event.encode_line()))),
            [
                (
                    "pool_mouse 0 3 10 4 11 5 2 press left".to_string(),
                    Some(events[0])
                ),
                (
                    "pool_mouse 0 3 10 4 12 5 2 drag left".to_string(),
                    Some(events[1])
                ),
                (
                    "pool_mouse 0 3 10 4 12 5 2 release left".to_string(),
                    Some(events[2])
                ),
            ],
        );
        assert_eq!(
            parse_line("pool_mouse 0 3 10 4 11 5 2 press"),
            None,
            "missing button",
        );
    }

    #[test]
    fn side_buttons_encode_by_name() {
        let line = |kind| {
            WindowIpcEvent::Mouse {
                window: 0,
                kind,
                col: 3,
                row: 7,
                mods: 0,
            }
            .encode_line()
        };
        assert_eq!(
            line(MouseKind::Press(MouseButton::Back)),
            "mouse 0 3 7 0 press back"
        );
        assert_eq!(
            line(MouseKind::Press(MouseButton::Forward)),
            "mouse 0 3 7 0 press forward"
        );
    }

    #[test]
    fn mouse_line_encodes_verb_and_button() {
        assert_eq!(
            WindowIpcEvent::Mouse {
                window: 2,
                kind: MouseKind::Release(MouseButton::Middle),
                col: 7,
                row: 8,
                mods: 0,
            }
            .encode_line(),
            "mouse 2 7 8 0 release middle"
        );
        assert_eq!(
            WindowIpcEvent::Mouse {
                window: 2,
                kind: MouseKind::WheelUp,
                col: 7,
                row: 8,
                mods: 0,
            }
            .encode_line(),
            "mouse 2 7 8 0 wheel up"
        );
    }

    #[test]
    fn malformed_mouse_lines_yield_none() {
        assert_eq!(parse_line("mouse 2 7 8 0 press"), None, "missing button");
        assert_eq!(
            parse_line("mouse 2 7 8 0 press up"),
            None,
            "wheel arg on press"
        );
        assert_eq!(parse_line("mouse 2 7 8 0 spin left"), None, "unknown verb");
        assert_eq!(
            parse_line("mouse 2 7 8 0 press left extra"),
            None,
            "trailing token"
        );
    }
}
