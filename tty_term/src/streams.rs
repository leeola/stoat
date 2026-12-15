//! A terminal for each window one program draws through its PTY.
//!
//! A program draws every window it opens through the one PTY it writes to, so
//! the stream has to be cut up before any terminal parses it. [`WindowStreams`]
//! cuts it with a [`StreamSplitter`] and keeps a [`Terminal`] per window.

use crate::{
    term::{TermEvent, Terminal},
    theme::Theme,
};
use std::{collections::BTreeMap, mem, time::Instant};
use stoatty_protocol::{command::WindowOpenCommand, stream::StreamSplitter};

/// The window of every byte outside a span.
const PRIMARY: u32 = 0;

/// The terminals of the primary window and of each Extended Window, fed from
/// the one stream the program writes.
///
/// One PTY carries every window's output, and a `window_stream` span hands the
/// bytes after it to one window. This splits the stream and keeps a screen per
/// window. A host keeps it behind the one lock the PTY reader and the frame
/// path share, so a span and the `window_open` ahead of it apply in stream
/// order with no thread hop between them.
///
/// A window's screen is built as the primary parses the window's
/// `window_open`, since the span after the frame can arrive in the same read.
/// It starts at the grid the frame asks for, bounded against the primary's
/// viewport the way a pool region is, and never smaller than the smallest grid
/// a terminal can hold. The primary's `window_close` drops it, and so does
/// [`Self::close_window`]. A `window_open` for window 0, for an open window, or
/// past the cap builds nothing, and still reaches the host as an event.
///
/// A window's terminal is a full terminal, but what it raises is filtered. Its
/// replies are dropped, because a reply on the one PTY carries no window id and
/// the program could not tell whose query it answers. Its events reach the
/// host only when they act on the whole process or retitle the window.
pub struct WindowStreams {
    /// The primary window's terminal, which takes every byte outside a span.
    pub primary: Terminal,
    windows: BTreeMap<u32, WindowScreen>,
    splitter: StreamSplitter,
    /// The theme each window's terminal is built with.
    theme: Theme,
    /// The most Extended Windows with a screen at once.
    max_windows: usize,
    /// What the terminals raised for the host, in stream order.
    events: Vec<TermEvent>,
    /// The windows whose screens changed since [`Self::dirty_windows`] last
    /// drained them, each once.
    dirty: Vec<u32>,
}

/// The screen of one Extended Window.
struct WindowScreen {
    terminal: Terminal,
    /// Whether a span has reached the window, which
    /// [`WindowStreams::has_stream`] reports.
    streamed: bool,
}

impl WindowStreams {
    /// Start with `primary` taking the whole stream and no Extended Window.
    ///
    /// `theme` builds each window's terminal, so it should be the one `primary`
    /// resolves against. At most `max_windows` Extended Windows have a screen
    /// at once.
    pub fn new(primary: Terminal, theme: Theme, max_windows: usize) -> WindowStreams {
        WindowStreams {
            primary,
            windows: BTreeMap::new(),
            splitter: StreamSplitter::default(),
            theme,
            max_windows,
            events: Vec::new(),
            dirty: Vec::new(),
        }
    }

    /// Feed the next chunk of the stream to the terminals it belongs to.
    ///
    /// Returns whether any terminal asked for a redraw. A chunk held whole in a
    /// synchronized update asks for none. A span for a window with no screen is
    /// dropped.
    ///
    /// See also:
    /// - [`Self::dirty_windows`] for the windows the chunk changed.
    /// - [`Self::take_events`] and [`Self::take_responses`] for what it raised.
    pub fn advance(&mut self, bytes: &[u8]) -> bool {
        // The splitter calls back into the terminals it splits for, so it
        // leaves `self` for the length of the call.
        let mut splitter = mem::take(&mut self.splitter);
        let mut redraw = false;
        splitter.split(bytes, &mut |window, segment| {
            redraw |= self.route(window, segment);
        });
        self.splitter = splitter;
        redraw
    }

    /// The terminal of `window`, where window 0 is the primary, or `None` for a
    /// window with no screen.
    pub fn terminal(&self, window: u32) -> Option<&Terminal> {
        match window {
            PRIMARY => Some(&self.primary),
            _ => self.windows.get(&window).map(|screen| &screen.terminal),
        }
    }

    /// The terminal of `window` to change, found as [`Self::terminal`] finds it.
    pub fn terminal_mut(&mut self, window: u32) -> Option<&mut Terminal> {
        match window {
            PRIMARY => Some(&mut self.primary),
            _ => self
                .windows
                .get_mut(&window)
                .map(|screen| &mut screen.terminal),
        }
    }

    /// Whether a span has reached Extended Window `window`.
    ///
    /// A host reads this to choose what the window shows. It shows its own
    /// screen once a span has reached it, and until then the pools the primary
    /// binds to it. False for the primary and for a window with no screen.
    pub fn has_stream(&self, window: u32) -> bool {
        self.windows
            .get(&window)
            .is_some_and(|screen| screen.streamed)
    }

    /// Drop the screen of Extended Window `window`, for a host whose user closed
    /// the OS window.
    ///
    /// Spans for the window are dropped from then on, until a `window_open`
    /// builds it a screen again.
    pub fn close_window(&mut self, window: u32) {
        self.windows.remove(&window);
    }

    /// Move the windows whose screens changed since the last call into `out`,
    /// in ascending order.
    ///
    /// `out` is cleared first. Each window appears once however many chunks
    /// changed it, and window 0 is the primary.
    pub fn dirty_windows(&mut self, out: &mut Vec<u32>) {
        out.clear();
        out.append(&mut self.dirty);
        out.sort_unstable();
    }

    /// Take the bytes the primary wants written back to the PTY, leaving none
    /// buffered.
    ///
    /// Only the primary's replies are kept, since a reply on the one PTY carries
    /// no window id.
    pub fn take_responses(&mut self) -> Vec<u8> {
        self.primary.take_responses()
    }

    /// Take what the terminals raised since the last call, in stream order.
    ///
    /// Every event of the primary is here. A window's events are here only when
    /// they act on the whole process, which the bell, a clipboard store, a
    /// desktop notification and a font step do, or when they retitle the
    /// window, which arrives as [`TermEvent::WindowTitle`]. Window lifecycle and
    /// the zoom claim belong to the primary's stream.
    pub fn take_events(&mut self) -> Vec<TermEvent> {
        mem::take(&mut self.events)
    }

    /// The earliest instant a terminal's synchronized update must be flushed
    /// by, or `None` when no terminal buffers one.
    ///
    /// See also:
    /// - [`Self::flush_due`] to flush the updates due by then.
    pub fn sync_deadline(&self) -> Option<Instant> {
        [&self.primary]
            .into_iter()
            .chain(self.windows.values().map(|screen| &screen.terminal))
            .filter_map(Terminal::sync_deadline)
            .min()
    }

    /// Flush every synchronized update due at or before `at`, answering whether
    /// any was.
    ///
    /// A flushed terminal counts as changed for [`Self::dirty_windows`], and
    /// what its flushed bytes raised is handled as an advance's would be.
    pub fn flush_due(&mut self, at: Instant) -> bool {
        let due = |terminal: &Terminal| {
            terminal
                .sync_deadline()
                .is_some_and(|deadline| deadline <= at)
        };
        let mut flushed = false;

        if due(&self.primary) {
            self.primary.flush_synchronized_update();
            self.settle_primary(true);
            flushed = true;
        }
        for (&window, screen) in &mut self.windows {
            if due(&screen.terminal) {
                screen.terminal.flush_synchronized_update();
                settle_window(
                    window,
                    &mut screen.terminal,
                    true,
                    &mut self.events,
                    &mut self.dirty,
                );
                flushed = true;
            }
        }
        flushed
    }

    /// Resolve every terminal's colors against `theme`, and build later
    /// windows' terminals with it.
    pub fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
        self.primary.set_theme(theme);
        for screen in self.windows.values_mut() {
            screen.terminal.set_theme(theme);
        }
    }

    /// Advance the terminal of `window` with `segment`, answering whether it
    /// asked for a redraw.
    fn route(&mut self, window: u32, segment: &[u8]) -> bool {
        if window == PRIMARY {
            let redraw = self.primary.advance(segment);
            self.settle_primary(redraw);
            return redraw;
        }

        let Some(screen) = self.windows.get_mut(&window) else {
            return false;
        };
        screen.streamed = true;
        let redraw = screen.terminal.advance(segment);
        settle_window(
            window,
            &mut screen.terminal,
            redraw,
            &mut self.events,
            &mut self.dirty,
        );
        redraw
    }

    /// Pass on what the primary raised, building and dropping window screens as
    /// its frames ask.
    fn settle_primary(&mut self, redraw: bool) {
        if redraw {
            mark_dirty(&mut self.dirty, PRIMARY);
        }
        for event in self.primary.take_events() {
            match &event {
                TermEvent::WindowOpen(open) => self.open_window(open),
                TermEvent::WindowClose(window) => {
                    self.windows.remove(window);
                },
                _ => {},
            }
            self.events.push(event);
        }
    }

    /// Build the screen `open` asks for, unless it is for the primary, for an
    /// open window, or past the cap.
    fn open_window(&mut self, open: &WindowOpenCommand) {
        if open.window == PRIMARY
            || self.windows.contains_key(&open.window)
            || self.windows.len() >= self.max_windows
        {
            return;
        }

        let (rows, cols) = self.primary.window_grid(open);
        let terminal = Terminal::for_window(rows, cols, self.theme);
        self.windows.insert(
            open.window,
            WindowScreen {
                terminal,
                streamed: false,
            },
        );
    }
}

/// Pass on what one window's terminal raised that acts on the whole process or
/// retitles the window.
fn settle_window(
    window: u32,
    terminal: &mut Terminal,
    redraw: bool,
    events: &mut Vec<TermEvent>,
    dirty: &mut Vec<u32>,
) {
    if redraw {
        mark_dirty(dirty, window);
    }
    // A reply on the one PTY carries no window id, so the program could not
    // tell which window's query it answers.
    let _ = terminal.take_responses();
    events.extend(
        terminal
            .take_events()
            .into_iter()
            .filter_map(|event| forwarded(window, event)),
    );
}

/// What the host receives of an event that `window`'s terminal raised, or
/// `None` when it receives nothing.
///
/// An event that acts on the whole process passes as it is. A title passes as
/// the window's own. Window lifecycle and the zoom claim belong to the
/// primary's stream.
fn forwarded(window: u32, event: TermEvent) -> Option<TermEvent> {
    match event {
        TermEvent::Bell
        | TermEvent::ClipboardStore(_)
        | TermEvent::Notification { .. }
        | TermEvent::FontStep(_) => Some(event),
        // An empty title leaves the window with no name, so it returns the
        // window to its default as a reset does.
        TermEvent::Title(title) => Some(TermEvent::WindowTitle {
            window,
            title: Some(title).filter(|title| !title.is_empty()),
        }),
        TermEvent::ResetTitle => Some(TermEvent::WindowTitle {
            window,
            title: None,
        }),
        TermEvent::Hello(_)
        | TermEvent::WindowOpen(_)
        | TermEvent::WindowClose(_)
        | TermEvent::WindowFocus(_)
        | TermEvent::WindowDirty(_)
        | TermEvent::WindowTitle { .. }
        | TermEvent::ConfigReload
        | TermEvent::ZoomCapture { .. }
        | TermEvent::AltScreenLeft => None,
    }
}

/// Record that `window`'s screen changed, once however often it does.
fn mark_dirty(dirty: &mut Vec<u32>, window: u32) {
    if !dirty.contains(&window) {
        dirty.push(window);
    }
}

#[cfg(test)]
mod tests {
    use super::WindowStreams;
    use crate::{
        grid::Grid,
        term::{TermEvent, Terminal},
        theme::Theme,
    };
    use stoatty_protocol::command::{
        WindowCloseCommand, WindowOpenCommand, WindowStreamCommand, encode_font_step,
        encode_window_close, encode_window_open, encode_window_stream,
    };

    /// A 2 by 8 primary with room for two Extended Windows.
    fn streams() -> WindowStreams {
        WindowStreams::new(Terminal::new(2, 8, Theme::default()), Theme::default(), 2)
    }

    fn open_command(window: u32) -> WindowOpenCommand {
        WindowOpenCommand {
            window,
            cols: 6,
            rows: 2,
            title: "w".to_owned(),
        }
    }

    fn open(window: u32) -> Vec<u8> {
        encode_window_open(&open_command(window))
    }

    fn opened(window: u32) -> TermEvent {
        TermEvent::WindowOpen(open_command(window))
    }

    fn span(window: u32, bytes: &[u8]) -> Vec<u8> {
        let len = bytes.len() as u32;
        [
            &encode_window_stream(&WindowStreamCommand { window, len }),
            bytes,
        ]
        .concat()
    }

    /// The `(rows, cols)` of the grid `window` shows.
    fn size(streams: &mut WindowStreams, window: u32) -> Option<(usize, usize)> {
        let mut grid = Grid::new(0, 0);
        streams.terminal_mut(window)?.project(&mut grid);
        Some((grid.rows(), grid.cols()))
    }

    /// The text of each row `window` shows, trimmed at the end.
    fn rows(streams: &mut WindowStreams, window: u32) -> Option<Vec<String>> {
        let mut grid = Grid::new(0, 0);
        streams.terminal_mut(window)?.project(&mut grid);
        let rows = (0..grid.rows())
            .map(|row| {
                let text: String = grid.row(row).iter().map(|cell| cell.ch).collect();
                text.trim_end().to_owned()
            })
            .collect();
        Some(rows)
    }

    fn shown(rows: &[&str]) -> Option<Vec<String>> {
        Some(rows.iter().map(|row| (*row).to_owned()).collect())
    }

    #[test]
    fn a_span_paints_its_window_and_leaves_the_primary_alone() {
        let mut streams = streams();
        streams.advance(&[open(3).as_slice(), b"p", &span(3, b"w"), b"q"].concat());

        assert_eq!(
            (
                rows(&mut streams, 0),
                rows(&mut streams, 3),
                streams.has_stream(3),
                streams.has_stream(0),
            ),
            (shown(&["pq", ""]), shown(&["w", ""]), true, false),
        );
    }

    #[test]
    fn an_opened_window_has_the_grid_its_open_frame_gave_and_no_stream_yet() {
        let mut streams = streams();
        streams.advance(&open(3));

        assert_eq!(
            (
                size(&mut streams, 3),
                rows(&mut streams, 3),
                streams.has_stream(3),
                streams.take_events(),
            ),
            (Some((2, 6)), shown(&["", ""]), false, vec![opened(3)]),
        );
    }

    #[test]
    fn a_span_for_a_window_that_is_not_open_is_dropped() {
        let mut streams = streams();
        streams.advance(&[span(9, b"x").as_slice(), b"y"].concat());

        assert_eq!(
            (rows(&mut streams, 0), rows(&mut streams, 9)),
            (shown(&["y", ""]), None),
        );
    }

    /// Window 3 is closed by the stream and window 4 by the host.
    #[test]
    fn a_window_close_drops_the_screen_and_later_spans() {
        let mut streams = streams();
        let close = encode_window_close(&WindowCloseCommand { window: 3 });
        streams.advance(&[open(3), open(4), span(3, b"w"), close].concat());
        streams.close_window(4);
        streams.advance(&[span(3, b"z"), span(4, b"z")].concat());

        assert_eq!(
            (
                streams.terminal(3).is_none(),
                streams.terminal(4).is_none(),
                rows(&mut streams, 0),
                streams.take_events(),
            ),
            (
                true,
                true,
                shown(&["", ""]),
                vec![opened(3), opened(4), TermEvent::WindowClose(3)],
            ),
        );
    }

    #[test]
    fn an_open_for_window_0_an_open_window_or_past_the_cap_builds_nothing() {
        let mut streams = streams();
        streams.advance(&[open(0), open(3), span(3, b"w"), open(3), open(4), open(5)].concat());

        assert_eq!(
            (
                rows(&mut streams, 3),
                streams.terminal(4).is_some(),
                streams.terminal(5).is_none(),
                streams.take_events(),
            ),
            (
                shown(&["w", ""]),
                true,
                true,
                Vec::from([0, 3, 3, 4, 5].map(opened)),
            ),
        );
    }

    #[test]
    fn a_span_cut_between_two_reads_still_reaches_its_window() {
        let mut streams = streams();
        let stream = [open(3), span(3, b"wx")].concat();
        let (first, second) = stream.split_at(stream.len() - 1);
        streams.advance(first);
        let redraw = streams.advance(second);

        assert_eq!(
            (redraw, rows(&mut streams, 0), rows(&mut streams, 3)),
            (true, shown(&["", ""]), shown(&["wx", ""])),
        );
    }

    #[test]
    fn a_window_open_frame_is_bounded_by_the_primary_and_the_smallest_grid() {
        let mut streams = streams();
        let large = encode_window_open(&WindowOpenCommand {
            cols: 1000,
            rows: 1000,
            ..open_command(3)
        });
        let empty = encode_window_open(&WindowOpenCommand {
            cols: 0,
            rows: 0,
            ..open_command(4)
        });
        streams.advance(&[large, empty, span(4, "\u{4e00}".as_bytes())].concat());

        assert_eq!(
            (
                size(&mut streams, 3),
                size(&mut streams, 4),
                rows(&mut streams, 4),
            ),
            (Some((4, 16)), Some((1, 2)), shown(&["\u{4e00}"])),
        );
    }

    #[test]
    fn dirty_windows_lists_each_painted_window_once_and_then_none() {
        let mut streams = streams();
        let (mut first, mut second) = (vec![9], vec![9]);
        streams.advance(&open(3));
        streams.dirty_windows(&mut first);

        let redraw = streams.advance(&[span(3, b"a").as_slice(), b"p", &span(3, b"b")].concat());
        streams.dirty_windows(&mut first);
        streams.dirty_windows(&mut second);

        assert_eq!((redraw, first, second), (true, vec![0, 3], Vec::new()));
    }

    #[test]
    fn a_window_reply_is_dropped_and_a_primary_reply_is_kept() {
        let mut streams = streams();
        let mut lone = Terminal::new(2, 8, Theme::default());
        lone.advance(b"\x1b[6n");

        streams.advance(&[open(3), span(3, b"\x1b[6n")].concat());
        let after_window = streams.take_responses();
        let held_by_window = streams.terminal_mut(3).map(Terminal::take_responses);
        streams.advance(b"\x1b[6n");

        assert_eq!(
            (after_window, held_by_window, streams.take_responses()),
            (Vec::new(), Some(Vec::new()), lone.take_responses()),
        );
    }

    /// Each event comes in a read of its own, since one read reports a scanned
    /// event ahead of a parsed one.
    #[test]
    fn only_a_window_title_and_events_acting_on_the_whole_process_reach_the_host() {
        let mut streams = streams();
        let (font_step, open_4) = (encode_font_step(1), open(4));
        streams.advance(&open(3));
        streams.take_events();

        for bytes in [
            b"\x07".as_slice(),
            b"\x1b]0;t\x07",
            b"\x1b]52;c;aGk=\x07",
            b"\x1b]9;n\x07",
            &font_step,
            &open_4,
        ] {
            streams.advance(&span(3, bytes));
        }

        assert_eq!(
            (streams.take_events(), streams.terminal(4).is_none()),
            (
                vec![
                    TermEvent::Bell,
                    TermEvent::WindowTitle {
                        window: 3,
                        title: Some("t".to_owned()),
                    },
                    TermEvent::ClipboardStore("hi".to_owned()),
                    TermEvent::Notification {
                        title: None,
                        body: "n".to_owned(),
                    },
                    TermEvent::FontStep(1),
                ],
                true,
            ),
        );
    }

    /// The pop restores the entry pushed before the window had a title, which
    /// is how a terminal comes to raise a reset.
    #[test]
    fn an_empty_or_popped_window_title_reports_a_reset() {
        let mut streams = streams();
        let title = |title: Option<&str>| TermEvent::WindowTitle {
            window: 3,
            title: title.map(str::to_owned),
        };
        streams.advance(&open(3));
        streams.take_events();

        streams.advance(&span(3, b"\x1b[22t\x1b]0;t\x07\x1b[23t\x1b]0;\x07"));

        assert_eq!(
            streams.take_events(),
            [title(Some("t")), title(None), title(None)],
        );
    }

    #[test]
    fn a_theme_reaches_every_terminal_and_each_later_window() {
        let mut streams = streams();
        let theme = Theme {
            background: Theme::default().foreground,
            ..Theme::default()
        };
        streams.advance(&open(3));
        streams.set_theme(theme);
        streams.advance(&open(4));

        let background = |window| streams.terminal(window).map(Terminal::default_background);
        assert_eq!(
            [background(0), background(3), background(4)],
            [Some(theme.background); 3],
        );
    }

    /// The primary's update begins first and so is due first. It ends before
    /// the flush, which then finds only the window's update.
    #[test]
    fn the_earliest_sync_deadline_wins_and_a_due_flush_marks_its_window() {
        let mut streams = streams();
        let mut dirty = Vec::new();
        streams.advance(b"\x1b[?2026h");
        let primary = streams.primary.sync_deadline();
        streams.advance(&[open(3), span(3, b"\x1b[?2026hx")].concat());
        let earliest = streams.sync_deadline();

        streams.advance(b"\x1b[?2026l");
        let window = streams.terminal(3).and_then(Terminal::sync_deadline);
        let pending = streams.sync_deadline();
        streams.dirty_windows(&mut dirty);
        let flushed = window.is_some_and(|at| streams.flush_due(at));
        streams.dirty_windows(&mut dirty);

        assert_eq!(
            (
                earliest,
                pending,
                flushed,
                dirty,
                rows(&mut streams, 3),
                streams.sync_deadline(),
            ),
            (primary, window, true, vec![3], shown(&["x", ""]), None),
        );
    }
}
