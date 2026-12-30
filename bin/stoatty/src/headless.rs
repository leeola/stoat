//! A stoatty session with no window and no event loop.
//!
//! A child runs on the PTY as it does under a window, and its frames render
//! into an offscreen texture. The caller drives the session. It types keys,
//! pumps the events the reader thread sends, waits for the screen to settle,
//! and reads a frame back as RGBA. This is what lets a scene render on a
//! machine with no display server, for a shot that a person or a test reads.
//!
//! The session holds the window path's [`State`], built by the same
//! [`State::new`], fed by the same [`pty_sink`], and drawn by the same
//! [`redraw`]. Only the host differs: it records what a frame asks of the
//! window instead of asking one.
//!
//! An Extended Window the child opens with a `window_open` frame draws the
//! same way into a texture of its own, and reads back through
//! [`HeadlessSession::snapshot_window`]. The events its OS window would raise
//! reach it through [`HeadlessSession::deliver_window_event`].

pub mod script;

use crate::{
    app::{
        DEFAULT_TITLE, ExtendedWindow, Host, MAX_EXTENDED_WINDOWS, PtyEvent, State,
        admit_window_open, apply_font_step, earliest, earliest_screen_wake, extended_button,
        extended_close_requested, extended_focused, extended_pointer_moved, extended_resized,
        extended_scale_changed, extended_wheel, flush_due_sync_update, focus_window, grid_pixels,
        install_window_screen, net_font_step, pty_sink, redraw, request_dirty_redraws,
        request_due_screen_frames, set_window_title, sync_row_anchor, title_extended_window,
        type_press, update_cell_pixels,
    },
    cli::VERSION_INFO,
    config::CursorAnimation,
    pty::Pty,
    screen::{PRIMARY_WINDOW, Screen},
};
use alacritty_terminal::sync::FairMutex;
use portable_pty::ExitStatus;
use script::Step;
use snafu::{Location, OptionExt, ResultExt, Snafu};
use std::{
    io,
    path::PathBuf,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError},
    },
    time::{Duration, Instant},
};
use stoat_log::ident;
use stoatty_protocol::{
    PROTOCOL_VERSION,
    command::{IdentReply, WindowOpenCommand},
};
use stoatty_render::gpu::{FontConfig, GpuContext, headless_gpu};
use stoatty_term::{
    grid::{Grid, Rgb},
    streams::WindowStreams,
    term::{TermEvent, Terminal},
    theme::Theme,
};
use winit::{
    event::{MouseButton, MouseScrollDelta},
    window::{UserAttentionType, WindowId},
};
#[cfg(unix)]
use {
    crate::{app::bind_window_socket_in, signals},
    std::{sync::mpsc::Sender, thread},
};

/// The pace frames draw at while one is wanted, the rate a 60 Hz display holds
/// the window path to.
const FRAME_TICK: Duration = Duration::from_millis(16);

/// The pause after each typed key, the gap the stoat fixture harness leaves
/// between keys.
const KEY_GAP: Duration = Duration::from_millis(20);

/// How long one settle step of a script waits for the screen to come to rest.
const STEP_TIMEOUT: Duration = Duration::from_secs(30);

/// How long reading the exit status waits for the waiter thread's reap.
const EXIT_STATUS_WAIT: Duration = Duration::from_millis(500);

/// What a headless session runs, and how it draws.
pub struct Scene {
    pub program: String,
    pub args: Vec<String>,
    /// The child's working directory, or the home directory when `None`.
    pub working_directory: Option<PathBuf>,
    /// The directory put first on the child's `PATH`, so a nested bare `stoat`
    /// resolves to the binary stoatty launched.
    pub stoat_dir: Option<PathBuf>,
    /// The directory to bind the window socket in, whose path the child gets
    /// as `STOATTY_WINDOW_SOCKET`, or `None` for a session whose windows report
    /// nothing.
    ///
    /// The socket is named for the process, so sessions that run at once need
    /// a directory each. A non-unix build binds no socket and ignores the
    /// directory.
    pub window_socket_dir: Option<PathBuf>,
    pub cols: u16,
    pub rows: u16,
    /// The editor font size, in logical points.
    pub font_size: u32,
    /// The font size of the terminal and agent panes a stoat child draws.
    pub terminal_font_size: u32,
    /// Physical pixels per logical point.
    pub scale_factor: f64,
    pub theme: Theme,
    /// The theme name the child gets as `STOAT_THEME`, empty for none.
    pub theme_name: String,
    pub font_family: Vec<String>,
    pub ligatures: bool,
    pub cursor_animation: CursorAnimation,
    /// Whether only a CPU adapter draws, so that a frame does not depend on
    /// the machine's GPU.
    pub software: bool,
    /// Environment entries the child gets after stoatty's own, such as XDG
    /// directories pointed at a scratch home.
    pub extra_env: Vec<(String, String)>,
}

/// A child on a PTY whose frames render offscreen, driven by its caller.
///
/// The reader thread parses the child's output as it arrives, but events apply
/// and frames draw only inside [`Self::pump`] and the calls built on it.
/// Dropping the session kills the child.
pub struct HeadlessSession {
    state: State,
    events: Receiver<PtyEvent>,
    host: Arc<HeadlessHost>,
    /// The host of each open Extended Window by its wire id, which the tick
    /// reads for a wanted frame.
    windows: Vec<(u32, Arc<HeadlessHost>)>,
    /// What a window's context draws with, kept from the [`Scene`] because a
    /// window opens after [`Self::spawn`].
    window_font: WindowFont,
    /// When the last frame of any window drew, which paces the next at
    /// [`FRAME_TICK`].
    last_tick: Option<Instant>,
    /// How many redraw wakeups the reader has sent, which tells
    /// [`Self::wait_settled`] whether the screen moved in a slice.
    redraws_seen: u64,
    exit: Option<ExitStatus>,
    /// A sender onto [`Self::events`], for the thread that
    /// [`Self::forward_termination_signals`] starts.
    #[cfg(unix)]
    wake: Sender<PtyEvent>,
}

/// One frame read back from a session's texture.
pub struct Snapshot {
    pub width: u32,
    pub height: u32,
    /// The frame's pixels, four bytes each in RGBA order, row-major with no
    /// padding.
    pub rgba: Vec<u8>,
}

/// An event an OS window raises, for an Extended Window of a session, which
/// has no OS window to raise it.
///
/// See also:
/// - [`HeadlessSession::deliver_window_event`] to give one to a window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WindowInput {
    /// The window gained the input focus, or lost it.
    Focused(bool),
    /// The window was resized to hold `cols` by `rows` cells at the session's
    /// font size and scale.
    Resized { cols: u16, rows: u16 },
    /// The window's close control was used.
    CloseRequested,
    /// The pointer moved to (`x`, `y`), in physical pixels from the window's
    /// top-left corner.
    PointerMoved { x: f64, y: f64 },
    /// A pointer button was pressed or released where the pointer is.
    Button { button: MouseButton, pressed: bool },
    /// The wheel turned `lines` lines, positive up into history, as a
    /// [`MouseScrollDelta::LineDelta`] counts them.
    Wheel { lines: f32 },
    /// The window moved to a display of this many physical pixels per logical
    /// one. Its surface keeps its pixel size.
    ScaleChanged(f64),
}

/// Failure starting or driving a [`HeadlessSession`].
#[derive(Debug, Snafu)]
pub enum HeadlessError {
    #[snafu(display("no wgpu adapter answered for a headless render"))]
    NoAdapter {
        #[snafu(implicit)]
        location: Location,
    },

    #[snafu(display("failed to spawn the child over a pty"))]
    Spawn {
        source: io::Error,
        #[snafu(implicit)]
        location: Location,
    },

    #[snafu(display("timed out waiting for {step}"))]
    Timeout {
        step: String,
        #[snafu(implicit)]
        location: Location,
    },

    #[snafu(display("the child exited before the script ended"))]
    ChildExited {
        status: Option<ExitStatus>,
        #[snafu(implicit)]
        location: Location,
    },

    #[snafu(display("interrupted by signal {signal}"))]
    Interrupted {
        signal: i32,
        #[snafu(implicit)]
        location: Location,
    },

    #[snafu(display("no extended window {window} is open"))]
    NoWindow {
        window: u32,
        #[snafu(implicit)]
        location: Location,
    },
}

/// The [`Host`] a headless session's state draws for, which records what a
/// frame asks of the window instead of asking one.
pub(crate) struct HeadlessHost {
    redraw_wanted: AtomicBool,
    title: Mutex<String>,
    /// How many times the session asked for focus, counted in place of raising
    /// a window so a test can read it.
    focus_requests: AtomicUsize,
    /// The texture's size in physical pixels, which [`HeadlessSession::resize`]
    /// moves for the primary and a delivered [`WindowInput::Resized`] moves for
    /// an Extended Window.
    size: Mutex<(u32, u32)>,
}

/// The [`Scene`]'s colors and font, which an Extended Window's context is
/// built with.
struct WindowFont {
    theme: Theme,
    family: Vec<String>,
    ligatures: bool,
}

impl HeadlessSession {
    /// Start `scene`'s child on a PTY of `scene.cols` by `scene.rows` cells,
    /// over an offscreen texture sized to hold that grid.
    ///
    /// Blocks on the GPU adapter and device requests. The first frame draws in
    /// the first pump.
    pub fn spawn(scene: Scene) -> Result<HeadlessSession, HeadlessError> {
        let scale = scene.scale_factor as f32;
        let (width, height) = {
            let (width, height) = grid_pixels(
                scene.font_size,
                scale,
                usize::from(scene.rows),
                usize::from(scene.cols),
            );
            (u32::from(width), u32::from(height))
        };
        let shared = headless_gpu(scene.software).context(NoAdapterSnafu)?;
        let gpu = GpuContext::offscreen(
            &shared,
            [width, height],
            FontConfig {
                size: scene.font_size,
                scale_factor: scale,
                family: &scene.font_family,
                ligatures: scene.ligatures,
            },
            scene.theme.background,
            scene.theme.cursor,
        );

        let (rows, cols) = gpu.grid_size();
        let mut terminal = Terminal::new(rows, cols, scene.theme);
        update_cell_pixels(
            &mut terminal,
            scene.font_size,
            scene.terminal_font_size,
            scale,
        );
        sync_row_anchor(&mut terminal, gpu.grid_layout());
        // Answered with an empty log id when this process names none, so a
        // child that asks who its terminal is still gets an answer.
        terminal.set_ident(IdentReply {
            pid: std::process::id(),
            log_id: ident::get()
                .map(|current| current.id.to_string())
                .unwrap_or_default(),
            hostname: ident::hostname(),
            version: VERSION_INFO.to_string(),
            protocol: PROTOCOL_VERSION,
            scale: 0,
        });
        let streams = Arc::new(FairMutex::new(WindowStreams::new(
            terminal,
            scene.theme,
            MAX_EXTENDED_WINDOWS,
        )));

        let dirty = Arc::new(AtomicBool::new(false));
        let sync_pending = Arc::new(AtomicBool::new(false));
        let ingest_at = Arc::new(AtomicU64::new(0));
        let ingest_epoch = Instant::now();
        let (wake, events) = mpsc::channel();

        let (window_socket, window_event_tx, window_client_connected) =
            match scene.window_socket_dir.as_deref() {
                #[cfg(unix)]
                Some(dir) => {
                    let (socket, events, connected) =
                        bind_window_socket_in(dir).context(SpawnSnafu)?;
                    (Some(socket), Some(events), connected)
                },
                _ => (None, None, Arc::new(AtomicBool::new(false))),
            };

        let (pixel_width, pixel_height) = grid_pixels(scene.font_size, scale, rows, cols);
        let pty = Pty::spawn(
            &scene.program,
            &scene.args,
            scene.working_directory.as_deref(),
            scene.stoat_dir.as_deref(),
            ident::get().map(|current| current.id.as_str()),
            window_socket
                .as_ref()
                .and_then(|socket| socket.path.to_str()),
            &scene.theme_name,
            rows as u16,
            cols as u16,
            pixel_width,
            pixel_height,
            &scene.extra_env,
            pty_sink(
                {
                    let wake = wake.clone();
                    move |event| {
                        let _ = wake.send(event);
                    }
                },
                streams.clone(),
                dirty.clone(),
                sync_pending.clone(),
                ingest_at.clone(),
                ingest_epoch,
            ),
            {
                let wake = wake.clone();
                move || {
                    let _ = wake.send(PtyEvent::Exited {
                        last_output: String::new(),
                    });
                }
            },
        )
        .context(SpawnSnafu)?;

        let host = Arc::new(HeadlessHost::new((width, height)));
        let state = State::new(
            Screen::new(
                PRIMARY_WINDOW,
                host.clone(),
                gpu,
                Grid::new(rows, cols),
                scene.scale_factor,
            ),
            streams,
            pty,
            dirty,
            sync_pending,
            ingest_at,
            ingest_epoch,
            window_socket,
            window_event_tx,
            window_client_connected,
            scene.font_size,
            scene.terminal_font_size,
            scene.cursor_animation,
            Instant::now(),
        );
        host.request_redraw();

        Ok(HeadlessSession {
            state,
            events,
            host,
            windows: Vec::new(),
            window_font: WindowFont {
                theme: scene.theme,
                family: scene.font_family,
                ligatures: scene.ligatures,
            },
            last_tick: None,
            redraws_seen: 0,
            exit: None,
            #[cfg(unix)]
            wake,
        })
    }

    /// Apply the child's output and draw the frames that come due until
    /// `until`.
    ///
    /// A frame draws at most once per [`FRAME_TICK`], and only while one is
    /// wanted. Fails with [`HeadlessError::ChildExited`] once the child exits,
    /// and with [`HeadlessError::Interrupted`] once a forwarded termination
    /// signal arrives.
    pub fn pump(&mut self, until: Instant) -> Result<(), HeadlessError> {
        loop {
            let now = Instant::now();
            if now >= until {
                return Ok(());
            }
            let deadline = self.next_wake(until);
            match self
                .events
                .recv_timeout(deadline.saturating_duration_since(now))
            {
                Ok(event) => self.apply(event)?,
                Err(RecvTimeoutError::Timeout) => {},
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
            self.service();
        }
    }

    /// Play `steps` in order. Each key is typed and followed by a pump of
    /// [`KEY_GAP`], each wait pumps for its length, and each settle waits for
    /// the screen to come to rest.
    ///
    /// A shot step is the caller's to take, so it plays as nothing here.
    pub fn type_keys(&mut self, steps: &[Step]) -> Result<(), HeadlessError> {
        for step in steps {
            match step {
                Step::Key { key, mods } => {
                    type_press(&mut self.state, &script::press(key, *mods), *mods);
                    self.pump(Instant::now() + KEY_GAP)?;
                },
                Step::Wait(duration) => self.pump(Instant::now() + *duration)?,
                Step::Settle(hold) => self.wait_settled(*hold, STEP_TIMEOUT)?,
                Step::Shot(_) => {},
            }
        }
        Ok(())
    }

    /// Pump in slices of `hold` until one slice passes with the screen at rest.
    ///
    /// At rest means the last frame drawn shows content. It also means the
    /// slice saw no redraw wakeup, left no synchronized update pending, and
    /// ended with no window wanting a frame. Without content, a blank frame
    /// reads as at rest when a child starts slower than `hold`. The same
    /// happens when a child's terminal setup only clears the screen, as stoat's
    /// does before its first frame.
    ///
    /// The child must also be idle as the slice begins and as it ends, with
    /// every typed key written to it and no thread of it running, waiting for
    /// the CPU, or stopped. A child stopped or starved of the CPU draws
    /// nothing, so a quiet slice alone would end the wait before the child
    /// answers the keys ahead of it. The check as the slice begins keeps a
    /// child that was still busy from passing on output it writes late in the
    /// slice.
    ///
    /// Everything the child wrote must also be parsed at both points, with no
    /// event of it left to apply at the end. The reader thread and this one can
    /// be starved as the child can, so the answer of an idle child can still be
    /// on its way for longer than a slice.
    ///
    /// Fails with [`HeadlessError::Timeout`] when, after `timeout`, the screen
    /// still moves or shows nothing, the child still works, or its output is
    /// still on its way.
    pub fn wait_settled(&mut self, hold: Duration, timeout: Duration) -> Result<(), HeadlessError> {
        let give_up = Instant::now() + timeout;
        loop {
            let seen = self.redraws_seen;
            let quiet_before = self.state.pty.quiet();
            self.pump(Instant::now() + hold)?;

            // The pty ahead of the channel, since a quiet pty has sent every
            // event of its output. A pump that a slow frame carried past its end
            // leaves the later ones in the channel.
            let quiet_after = self.state.pty.quiet();
            let event_waited = self.apply_waiting()?;

            let background = self.state.streams.lock().primary.default_background();
            let at_rest = quiet_before
                && quiet_after
                && !event_waited
                && shows_content(&self.state.primary.grid, background)
                && self.redraws_seen == seen
                && !self.state.sync_pending.load(Ordering::Relaxed)
                && !self.frame_wanted();
            if at_rest {
                return Ok(());
            }
            if Instant::now() >= give_up {
                return TimeoutSnafu { step: "settle" }.fail();
            }
        }
    }

    /// Draw the wanted frame, if one is wanted, and read the texture back.
    pub fn snapshot(&mut self) -> Result<Snapshot, HeadlessError> {
        if self.host.take_redraw() {
            redraw(&mut self.state, PRIMARY_WINDOW);
            self.last_tick = Some(Instant::now());
        }
        let (width, height) = self.host.inner_size();
        let rgba = self
            .state
            .primary
            .gpu
            .read_back()
            .expect("a headless session draws into an offscreen texture");
        Ok(Snapshot {
            width,
            height,
            rgba,
        })
    }

    /// Draw the wanted frame of the Extended Window that carries `window`, if
    /// one is wanted, and read its texture back.
    ///
    /// Fails with [`HeadlessError::NoWindow`] when no open window carries
    /// `window`.
    pub fn snapshot_window(&mut self, window: u32) -> Result<Snapshot, HeadlessError> {
        let host = self
            .windows
            .iter()
            .find_map(|(id, host)| (*id == window).then_some(host))
            .context(NoWindowSnafu { window })?;
        if host.take_redraw() {
            redraw(&mut self.state, window);
            self.last_tick = Some(Instant::now());
        }

        let (width, height) = host.inner_size();
        let rgba = self
            .state
            .extended
            .iter()
            .find(|aux| aux.id == window)
            .and_then(|aux| aux.screen.as_ref())
            .context(NoWindowSnafu { window })?
            .gpu
            .read_back()
            .expect("a headless session draws into an offscreen texture");
        Ok(Snapshot {
            width,
            height,
            rgba,
        })
    }

    /// The ids of the Extended Windows open after the last pump, in ascending
    /// order.
    ///
    /// See also:
    /// - [`Self::snapshot_window`] to read one back.
    pub fn open_windows(&self) -> Vec<u32> {
        let mut windows: Vec<u32> = self.windows.iter().map(|(id, _)| *id).collect();
        windows.sort_unstable();
        windows
    }

    /// The ids of the pools the primary window's terminal holds after the last
    /// pump, in ascending order.
    ///
    /// A pool is held from the `pool_region` frame that declares it until a
    /// `pool_drop` frame retires it.
    pub fn pools(&self) -> Vec<u32> {
        self.state
            .streams
            .lock()
            .primary
            .pools()
            .into_iter()
            .map(|pool| pool.id)
            .collect()
    }

    /// Resize the session to `cols` by `rows` cells.
    ///
    /// The next frame fits the texture, the terminal, and the child to the new
    /// size.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        let (width, height) = {
            let (width, height) = grid_pixels(
                self.state.font_size,
                self.state.primary.scale_factor as f32,
                usize::from(rows),
                usize::from(cols),
            );
            (u32::from(width), u32::from(height))
        };
        *self
            .host
            .size
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = (width, height);
        self.state.primary.pending_resize.record(width, height);
        self.host.request_redraw();
    }

    /// Give the Extended Window that carries `window` an event its OS window
    /// would have raised.
    ///
    /// The event runs the handling a window launch gives it, so the window
    /// reports over the socket what a window launch reports. An event for a
    /// window that is not open does nothing. A resize or a scale change takes
    /// effect on the window's next frame, as [`Self::resize`] does for the
    /// primary.
    pub fn deliver_window_event(&mut self, window: u32, event: WindowInput) {
        match event {
            WindowInput::Focused(gained) => extended_focused(&mut self.state, window, gained),
            WindowInput::Resized { cols, rows } => {
                let (width, height) = self.window_texture_size(cols, rows);
                let Some((_, host)) = self.windows.iter().find(|(id, _)| *id == window) else {
                    return;
                };
                *host.size.lock().unwrap_or_else(PoisonError::into_inner) = (width, height);
                extended_resized(&mut self.state, window, width, height);
            },
            WindowInput::CloseRequested => {
                extended_close_requested(&mut self.state, window);
                self.windows.retain(|(id, _)| *id != window);
            },
            WindowInput::PointerMoved { x, y } => {
                extended_pointer_moved(&mut self.state, window, x, y)
            },
            WindowInput::Button { button, pressed } => {
                extended_button(&mut self.state, window, button, pressed)
            },
            WindowInput::Wheel { lines } => extended_wheel(
                &mut self.state,
                window,
                MouseScrollDelta::LineDelta(0.0, lines),
            ),
            WindowInput::ScaleChanged(scale_factor) => {
                extended_scale_changed(&mut self.state, window, scale_factor)
            },
        }
    }

    /// The title the child last set, or the default before it sets one.
    pub fn title(&self) -> String {
        self.host
            .title
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The title Extended Window `window` shows, or `None` when no window with
    /// that id is open.
    ///
    /// A window shows the title its `window_open` gave until the child sets
    /// one inside the window's stream.
    pub fn window_title(&self, window: u32) -> Option<String> {
        self.windows
            .iter()
            .find(|(id, _)| *id == window)
            .map(|(_, host)| {
                host.title
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone()
            })
    }

    /// The child's exit status, once a pump has seen the child exit.
    pub fn exit_status(&self) -> Option<ExitStatus> {
        self.exit.clone()
    }

    /// Make a termination signal end the next pump with
    /// [`HeadlessError::Interrupted`].
    ///
    /// Starts a thread that takes the first SIGHUP, SIGINT, or SIGTERM. Call it
    /// only in a process that blocks those signals on every thread, as
    /// [`signals::block_termination`] does at the start of the stoatty binary.
    /// In a process that does not, a signal's default action ends the process
    /// first.
    #[cfg(unix)]
    pub fn forward_termination_signals(&self) -> io::Result<()> {
        let wake = self.wake.clone();
        thread::Builder::new()
            .name("signals".to_owned())
            .spawn(move || {
                if let Ok(signal) = signals::wait_termination() {
                    let _ = wake.send(PtyEvent::TerminationSignal(signal));
                }
            })
            .map(|_| ())
    }

    /// The earliest instant at which the session has work, no later than
    /// `until`.
    fn next_wake(&self, until: Instant) -> Instant {
        let frame = self.frame_wanted().then(|| {
            self.last_tick
                .map_or_else(Instant::now, |tick| tick + FRAME_TICK)
        });
        let sync = match self.state.sync_pending.load(Ordering::Relaxed) {
            true => self.state.streams.lock().sync_deadline(),
            false => None,
        };
        let wake = earliest(earliest(frame, sync), earliest_screen_wake(&self.state));
        wake.map_or(until, |at| at.min(until))
    }

    /// Whether the primary or an open Extended Window asked for a frame that
    /// has not drawn.
    fn frame_wanted(&self) -> bool {
        self.host.redraw_wanted.load(Ordering::Relaxed)
            || self
                .windows
                .iter()
                .any(|(_, host)| host.redraw_wanted.load(Ordering::Relaxed))
    }

    /// Act on the next event if one waits in the channel, and answer whether
    /// one did.
    fn apply_waiting(&mut self) -> Result<bool, HeadlessError> {
        match self.events.try_recv() {
            Ok(event) => self.apply(event).map(|()| true),
            Err(_) => Ok(false),
        }
    }

    /// Act on one event that the reader or the exit waiter sent.
    fn apply(&mut self, event: PtyEvent) -> Result<(), HeadlessError> {
        match event {
            PtyEvent::Redraw => {
                // Cleared before the request, so a chunk parsed during this
                // cycle arms the next wakeup.
                self.state.dirty.store(false, Ordering::Relaxed);
                request_dirty_redraws(&mut self.state);
                self.redraws_seen += 1;
            },
            PtyEvent::Term(events) => self.handle_events(events),
            PtyEvent::Exited { last_output } => {
                if !last_output.is_empty() {
                    tracing::info!(%last_output, "headless child exited");
                }
                self.exit = self.state.pty.exit_status(EXIT_STATUS_WAIT);
                return ChildExitedSnafu {
                    status: self.exit.clone(),
                }
                .fail();
            },
            PtyEvent::TerminationSignal(signal) => return InterruptedSnafu { signal }.fail(),
            // A session builds its windows' contexts itself and starts no font
            // scan, so neither of these arrives.
            PtyEvent::FontsScanned(_) | PtyEvent::AuxGpuReady { .. } => {},
        }
        Ok(())
    }

    /// Flush a due synchronized update, wake a due popover or sketch, and draw
    /// each wanted frame once its tick has passed.
    ///
    /// Every window shares the one tick, so a frame of any window paces the
    /// next of all.
    fn service(&mut self) {
        if self.state.sync_pending.load(Ordering::Relaxed) {
            let (deadline, events) = flush_due_sync_update(&mut self.state);
            if !events.is_empty() {
                self.handle_events(events);
            }
            if deadline.is_none() {
                self.state.sync_pending.store(false, Ordering::Relaxed);
            }
        }

        let now = Instant::now();
        request_due_screen_frames(&mut self.state, now);

        let tick_due = self.last_tick.is_none_or(|tick| now >= tick + FRAME_TICK);
        if !tick_due {
            return;
        }
        if self.host.take_redraw() {
            redraw(&mut self.state, PRIMARY_WINDOW);
            self.last_tick = Some(now);
        }
        for (window, host) in &self.windows {
            if host.take_redraw() {
                redraw(&mut self.state, *window);
                self.last_tick = Some(now);
            }
        }
    }

    /// Apply the host events a parse raised, for each one a session with no
    /// window acts on as the window path does.
    fn handle_events(&mut self, mut events: Vec<TermEvent>) {
        let font_step = net_font_step(&mut events);

        for event in events {
            match event {
                TermEvent::Title(title) => {
                    set_window_title(self.host.as_ref(), &mut self.state.last_title, &title)
                },
                TermEvent::ResetTitle => set_window_title(
                    self.host.as_ref(),
                    &mut self.state.last_title,
                    DEFAULT_TITLE,
                ),
                TermEvent::ZoomCapture { on, inband } => {
                    self.state.zoom_capture = on;
                    self.state.zoom_inband = inband;
                },
                // The claim belonged to the program that just left, as in the
                // window path.
                TermEvent::AltScreenLeft => {
                    self.state.zoom_capture = false;
                    self.state.zoom_inband = false;
                },
                TermEvent::WindowOpen(cmd) => self.open_window(cmd),
                TermEvent::WindowClose(window) => {
                    self.state.extended.retain(|aux| aux.id != window);
                    self.windows.retain(|(id, _)| *id != window);
                },
                TermEvent::WindowFocus(window) => focus_window(
                    self.state.primary.window.as_ref(),
                    &self.state.extended,
                    window,
                ),
                TermEvent::WindowTitle { window, title } => {
                    title_extended_window(&mut self.state.extended, window, title)
                },
                other => tracing::debug!(?other, "a headless session ignores this event"),
            }
        }

        if font_step != 0 {
            apply_font_step(&mut self.state, font_step);
        }
    }

    /// Open the Extended Window `cmd` asks for, over an offscreen texture sized
    /// to hold its grid at the session's font size.
    ///
    /// The window's context builds here on the session's adapter, where the
    /// window path builds one on a thread, so the window draws from the next
    /// tick. A frame [`admit_window_open`] refuses opens nothing.
    fn open_window(&mut self, cmd: WindowOpenCommand) {
        let WindowOpenCommand {
            window,
            cols,
            rows,
            title,
        } = cmd;
        if !admit_window_open(&mut self.state, window) {
            return;
        }

        let (width, height) = self.window_texture_size(cols, rows);
        let gpu = GpuContext::offscreen(
            &self.state.primary.gpu.shared(),
            [width, height],
            FontConfig {
                size: self.state.font_size,
                scale_factor: self.state.primary.scale_factor as f32,
                family: &self.window_font.family,
                ligatures: self.window_font.ligatures,
            },
            self.window_font.theme.background,
            self.window_font.theme.cursor,
        );

        let host = Arc::new(HeadlessHost::new((width, height)));
        host.set_title(&title);
        let mut aux = ExtendedWindow {
            id: window,
            window: host.clone(),
            screen: None,
            last_title: Some(title.clone()),
            title,
        };
        install_window_screen(
            &mut aux,
            gpu,
            &self.state.streams,
            self.state.font_size,
            self.state.terminal_font_size,
            self.state.primary.scale_factor,
        );

        self.state.extended.push(aux);
        self.windows.push((window, host));
    }

    /// The size in physical pixels of an Extended Window's texture that holds
    /// `cols` by `rows` cells at the session's font size and scale.
    ///
    /// Each side is at least one pixel, since a texture with a zero side is
    /// invalid and a window may hold no cells.
    fn window_texture_size(&self, cols: u16, rows: u16) -> (u32, u32) {
        let (width, height) = grid_pixels(
            self.state.font_size,
            self.state.primary.scale_factor as f32,
            usize::from(rows),
            usize::from(cols),
        );
        (u32::from(width).max(1), u32::from(height).max(1))
    }
}

impl HeadlessHost {
    pub(crate) fn new(size: (u32, u32)) -> HeadlessHost {
        HeadlessHost {
            redraw_wanted: AtomicBool::new(false),
            title: Mutex::new(DEFAULT_TITLE.to_owned()),
            focus_requests: AtomicUsize::new(0),
            size: Mutex::new(size),
        }
    }

    /// Whether a frame was asked for since the last take, clearing the request.
    pub(crate) fn take_redraw(&self) -> bool {
        self.redraw_wanted.swap(false, Ordering::Relaxed)
    }
}

impl Host for HeadlessHost {
    fn request_redraw(&self) {
        self.redraw_wanted.store(true, Ordering::Relaxed);
    }

    fn set_title(&self, title: &str) {
        title.clone_into(&mut self.title.lock().unwrap_or_else(PoisonError::into_inner));
    }

    fn request_user_attention(&self, _request: Option<UserAttentionType>) {}

    fn focus(&self) {
        self.focus_requests.fetch_add(1, Ordering::Relaxed);
    }

    fn has_focus(&self) -> bool {
        false
    }

    fn inner_size(&self) -> (u32, u32) {
        *self.size.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn window_id(&self) -> Option<WindowId> {
        None
    }
}

/// Whether `grid` holds anything an erased screen does not.
///
/// That is a cell with a character other than a space, or a cell drawn on a
/// background other than `background`, the terminal's default.
fn shows_content(grid: &Grid, background: Rgb) -> bool {
    (0..grid.rows()).any(|row| {
        grid.row(row)
            .iter()
            .any(|cell| cell.ch != ' ' || cell.draw_colors().1 != background)
    })
}

#[cfg(test)]
mod tests {
    use super::{
        FRAME_TICK, HeadlessError, HeadlessHost, HeadlessSession, Scene, Snapshot, WindowInput,
        shows_content,
    };
    use crate::{
        app::{Host, apply_font_step, focus_window, grid_pixels, request_dirty_redraws},
        config::CursorAnimation,
    };
    use libc::{c_int, pid_t};
    use std::{
        fs,
        path::Path,
        sync::{atomic::Ordering, mpsc},
        thread,
        time::{Duration, Instant},
    };
    use stoatty_protocol::command::{
        FillCommand, GridInsetCommand, PoolCursorCommand, PoolKind, PoolRegionCommand,
        ScrollCommand, WindowCloseCommand, WindowFocusCommand, WindowOpenCommand,
        WindowStreamCommand, encode_fill, encode_fill_end, encode_grid_inset, encode_pool_cursor,
        encode_pool_region, encode_scroll, encode_window_close, encode_window_focus,
        encode_window_open, encode_window_stream,
    };
    use stoatty_render::render;
    use stoatty_term::{
        grid::{Cell, Flags, Grid, Rgb},
        term::TermEvent,
        theme::Theme,
    };
    #[cfg(unix)]
    use {
        crate::app::{PtyEvent, resized_event},
        std::{
            io::{BufRead, BufReader},
            os::unix::net::UnixStream,
        },
        stoatty_protocol::{
            command::encode_font_step,
            window_ipc::{MouseButton as IpcMouseButton, MouseKind, WindowIpcEvent},
        },
        winit::event::MouseButton,
    };

    /// The quiet that counts as a settled screen.
    const HOLD: Duration = Duration::from_millis(100);

    /// How long a test waits for its child before giving up.
    ///
    /// A shell takes tens of seconds to start on a machine whose disk stalls, so
    /// a shorter wait fails tests that have no fault.
    const CHILD_TIMEOUT: Duration = Duration::from_secs(60);

    /// A frame asks the host for the next frame and sets the title through it,
    /// so the host keeps both for the session to read. A focus request is
    /// counted, since there is no window to raise, and the host holds no focus.
    #[test]
    fn a_headless_host_records_a_redraw_request_and_the_title() {
        let host = HeadlessHost::new((40, 20));
        let title = |host: &HeadlessHost| host.title.lock().unwrap().clone();
        let fresh = title(&host);

        host.request_redraw();
        host.set_title("vim");
        host.focus();
        assert_eq!(
            (
                fresh,
                host.take_redraw(),
                host.take_redraw(),
                title(&host),
                host.inner_size(),
                host.window_id(),
                host.focus_requests.load(Ordering::Relaxed),
                host.has_focus(),
            ),
            (
                "stoatty".to_owned(),
                true,
                false,
                "vim".to_owned(),
                (40, 20),
                None,
                1,
                false,
            ),
            "the default title, one redraw taken once, the set title, the size, no window, \
             one focus request, and no focus held",
        );
    }

    /// A focus for window 0 reaches the primary's host, and an id no open
    /// window carries reaches nothing.
    #[test]
    fn window_0_focuses_the_primary_and_an_unknown_id_focuses_nothing() {
        let host = HeadlessHost::new((40, 20));
        let requests = |host: &HeadlessHost| host.focus_requests.load(Ordering::Relaxed);

        focus_window(&host, &[], 3);
        let unknown = requests(&host);
        focus_window(&host, &[], 0);
        assert_eq!(
            (unknown, requests(&host)),
            (0, 1),
            "focus requests after id 3, then after id 0",
        );
    }

    /// The child's output reaches the texture and the title. A cell the child
    /// paints with a truecolor background reads back in that color, and a
    /// resize reads back at the new size.
    ///
    /// The child enters and clears the alternate screen at once, which draws
    /// nothing, and paints only after a pause longer than the hold. So the wait
    /// has to see content on the screen before it takes a quiet slice for rest.
    #[test]
    fn a_session_renders_the_child_s_background_fill() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let mut session = spawn(shell_scene(
            "printf '\\033[?1049h\\033[2J'; sleep 0.3; \
             printf '\\033]0;scene\\007\\033[48;2;200;40;40m  '; sleep 60",
            dir.path(),
        ));

        settle(&mut session);
        let shot = session.snapshot().expect("a snapshot");
        let at = 4 * (shot.width as usize + 1);
        assert_eq!(
            (session.title(), &shot.rgba[at..at + 3]),
            ("scene".to_owned(), &[200, 40, 40][..]),
            "the title the child set, and the pixel one in from the corner of cell (0, 0)",
        );

        session.resize(10, 2);
        let resized = session.snapshot().expect("a snapshot");
        let (width, height) = grid_pixels(14, 1.0, 2, 10);
        assert_eq!(
            (resized.width, resized.height, resized.rgba.len()),
            (
                u32::from(width),
                u32::from(height),
                usize::from(width) * usize::from(height) * 4,
            ),
            "a resized session reads back at the new size",
        );
    }

    /// A synchronized update the child never ends is flushed once its timeout
    /// passes, and the screen comes to rest showing what the update held back.
    ///
    /// The reader holds the update's bytes back and wakes nothing, so only the
    /// session's own flush at the deadline ends the update. The `a` ahead of it
    /// is the content a settle waits for.
    #[test]
    fn a_synchronized_update_left_open_is_flushed_at_its_timeout() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let mut session = spawn(shell_scene("printf 'a\\033[?2026hx'; sleep 60", dir.path()));

        settle(&mut session);
        assert_eq!(
            (
                session.state.streams.lock().sync_deadline(),
                row_text(&session, 0)
            ),
            (None, "ax".to_owned()),
            "no update should still buffer, and its x should reach the screen",
        );
    }

    /// A resting session sleeps until its screen's next wake, and servicing a
    /// wake that has arrived clears it.
    ///
    /// The wanted frame is taken first, so the wake is the only thing the
    /// session could wait for.
    #[test]
    fn a_session_waits_for_and_clears_its_screen_wakes() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let mut session = spawn(shell_scene("printf x; sleep 60", dir.path()));
        settle(&mut session);
        session.host.take_redraw();

        let now = Instant::now();
        let (soon, until) = (now + Duration::from_secs(5), now + Duration::from_secs(60));
        session.state.primary.sketch_wake = Some(soon);
        let wake = session.next_wake(until);

        session.state.primary.popover_wake = Some(now);
        session.service();

        assert_eq!(
            (wake, session.state.primary.popover_wake),
            (soon, None),
            "the stroke's start is the wake, and a popover turn that has arrived clears",
        );
    }

    /// A grid shows content once one cell holds a character or draws a
    /// background other than the default, and an erased grid shows none.
    #[test]
    fn a_grid_shows_content_by_character_or_background() {
        let background = Rgb::new(0x28, 0x2c, 0x34);
        let shows = |paint: fn(&mut Cell)| {
            let mut grid = Grid::new(2, 3);
            for row in 0..2 {
                grid.row_mut(row).fill(Cell {
                    bg: background,
                    ..Cell::default()
                });
            }
            paint(grid.get_mut(1, 2));
            shows_content(&grid, background)
        };
        assert_eq!(
            [
                shows(|_| {}),
                shows(|cell| cell.ch = 'x'),
                shows(|cell| cell.bg = Rgb::new(200, 40, 40)),
                shows(|cell| cell.flags = Flags::INVERSE),
            ],
            [false, true, true, true],
            "an erased grid, a character, a painted background, reverse video",
        );
    }

    /// A child that exits ends the pump with its status, which the session
    /// keeps for the caller.
    #[test]
    fn a_session_reports_the_child_s_exit() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let mut session = spawn(shell_scene("exit 3", dir.path()));

        let reported = match session.pump(Instant::now() + CHILD_TIMEOUT) {
            Err(HeadlessError::ChildExited { status, .. }) => {
                status.map(|status| status.exit_code())
            },
            other => panic!("the pump ends with the child's exit, not {other:?}"),
        };
        assert_eq!(
            (
                reported,
                session.exit_status().map(|status| status.exit_code())
            ),
            (Some(3), Some(3)),
            "the error and the session both carry the child's exit code",
        );
    }

    /// A stopped child holds the screen off rest however still it stands, so a
    /// settle cannot end before the child answers what was sent to it. Once
    /// the child continues, the screen comes to rest.
    #[test]
    fn a_stopped_child_holds_the_screen_off_rest() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let mut session = spawn(shell_scene(
            "echo $$ > pid; printf ready; exec sleep 60",
            dir.path(),
        ));
        settle(&mut session);

        let pid = child_pid(dir.path());
        signal(pid, libc::SIGSTOP);
        let stopped = session.wait_settled(HOLD, Duration::from_millis(600));
        signal(pid, libc::SIGCONT);
        let continued = session.wait_settled(HOLD, CHILD_TIMEOUT);

        assert!(
            matches!(
                (&stopped, &continued),
                (Err(HeadlessError::Timeout { .. }), Ok(()))
            ),
            "the stopped child times the settle out and the continued one settles, not \
             {stopped:?} then {continued:?}",
        );
    }

    /// Output the reader thread has yet to parse holds the screen off rest,
    /// however long the child has been idle, so the frame a settle ends on
    /// shows what the child answered.
    ///
    /// The thread parses under the terminal lock, so holding that lock stalls
    /// it with the answer in hand.
    #[test]
    fn output_not_yet_parsed_holds_the_screen_off_rest() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let mut session = spawn(shell_scene(
            "printf a; read -r key; printf b; read -r key",
            dir.path(),
        ));
        settle(&mut session);

        let (locked, stalled) = mpsc::channel();
        let stall = thread::spawn({
            let streams = session.state.streams.clone();
            move || {
                let _parse = streams.lock();
                locked.send(()).expect("the test waits for the lock");
                thread::sleep(6 * HOLD);
            }
        });
        stalled.recv().expect("the lock is held");

        session.state.pty.write(b"\n").expect("the key is queued");
        // Time for the child to answer and idle again within the stall.
        thread::sleep(2 * HOLD);
        settle(&mut session);
        stall.join().expect("the lock is released");

        // The terminal echoes the key, so the answer starts a row of its own.
        assert_eq!(
            [row_text(&session, 0), row_text(&session, 1)],
            ["a", "b"],
            "the frame should show the answer",
        );
    }

    /// Events left in the channel hold the screen off rest, so a settle ends
    /// only once it has acted on everything the child sent before it.
    ///
    /// A hold of zero pumps nothing, which leaves the events where a pump that a
    /// slow frame carried past its end leaves them.
    #[cfg(unix)]
    #[test]
    fn waiting_events_hold_the_screen_off_rest() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let mut session = spawn(shell_scene("printf x; sleep 60", dir.path()));
        settle(&mut session);

        for title in ["early", "late"] {
            session
                .wake
                .send(PtyEvent::Term(vec![TermEvent::Title(title.to_owned())]))
                .expect("the session holds the channel");
        }
        session
            .wait_settled(Duration::ZERO, CHILD_TIMEOUT)
            .expect("the screen comes to rest again");
        assert_eq!(
            session.title(),
            "late",
            "the settle should act on both events",
        );
    }

    /// The cursor on a cell that a grid inset raises draws its block as high as
    /// the cell, so it covers the glyph it stands on.
    ///
    /// The scene's cells are 17 px tall, and an inset of 9 px over rows 1 to 3
    /// raises rows 2 and 3 by 8. The block of a cursor on row 2 covers pixel
    /// rows 26 to 42 rather than 34 to 50. The `x` far from the cursor is the
    /// content a settle waits for.
    #[test]
    fn a_cursor_on_a_risen_row_draws_its_block_as_high() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let frame = printed(&[encode_grid_inset(&GridInsetCommand {
            top: 1,
            left: 0,
            width: 20,
            height: 3,
            inset: 9,
        })]);
        let mut session = spawn(shell_scene(
            &format!("printf '{frame}\\033[1;11Hx\\033[3;1H'; sleep 60"),
            dir.path(),
        ));

        settle(&mut session);
        let shot = session.snapshot().expect("a snapshot");
        let cursor_rows: Vec<u32> = (0..shot.height)
            .filter(|&y| {
                let at = 4 * (y as usize * shot.width as usize + 4);
                shot.rgba[at..at + 3] == [0xd9, 0xd9, 0xd9]
            })
            .collect();
        assert_eq!(
            cursor_rows,
            (26..43).collect::<Vec<_>>(),
            "the pixel rows of column 4 in the cursor color",
        );
    }

    /// The cursor on a line that the top of its pool's page cuts shows the part
    /// of its block over the page, and the live row above the page stays whole.
    ///
    /// The pool covers rows 1 to 3 of the scene, 17 px each, with its page 9 px
    /// under the top of row 1. At a rest of 0.6 of a row the first line draws 10
    /// px higher, over pixel rows 16 to 32, so the page shows it from 26 on. The
    /// live row 1 shows above the page, with a ligature in the cells nearest to
    /// the cursor.
    #[test]
    fn a_cursor_on_a_cut_line_draws_over_its_page_alone() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let cursor_on = |row| {
            encode_pool_cursor(&PoolCursorCommand {
                pool: 1,
                row,
                col: 4,
            })
        };
        let page = |index| {
            let fill = encode_fill(&FillCommand { pool: 1, index });
            [fill, b"line".to_vec(), encode_fill_end()].concat()
        };
        let frames = printed(&[
            b"\x1b[2;5H//".to_vec(),
            encode_pool_region(&PoolRegionCommand {
                pool: 1,
                top: 1,
                left: 0,
                width: 20,
                height: 3,
                kind: PoolKind::Grid,
                dim: 0,
                resident: false,
                inset: [0, 9],
            }),
            page(0),
            page(1),
            encode_scroll(&ScrollCommand {
                pool: 1,
                page: 0,
                fraction: (0.6 / 3.0 * 65536.0) as u16,
            }),
            cursor_on(0),
        ]);
        let mut session = spawn(shell_scene(
            &format!("printf '{frames}'; sleep 60"),
            dir.path(),
        ));

        let settled = |session: &mut HeadlessSession| {
            settle(session);
            session.snapshot().expect("a snapshot")
        };
        let on_cut_line = settled(&mut session);
        session.state.streams.lock().advance(&cursor_on(2));
        request_dirty_redraws(&mut session.state);
        let below = settled(&mut session);

        let block: Vec<usize> = (0..68)
            .filter(|&y| pixel(&on_cut_line, 36, y) == [0xd9, 0xd9, 0xd9])
            .collect();
        assert_eq!(
            block,
            (26..33).collect::<Vec<_>>(),
            "the pixel rows of column 4 in the cursor color",
        );

        let above_page = |shot: &Snapshot| {
            let stride = 4 * shot.width as usize;
            shot.rgba[17 * stride..26 * stride].to_vec()
        };
        assert!(
            above_page(&on_cut_line) == above_page(&below),
            "the live row above the page should keep its ligature",
        );
    }

    /// The cursor on a line of a pool that holds no page shows the live character
    /// under its block, because the live cells show in place of the page.
    ///
    /// The second pool rests between two of its rows, which puts the frame on the
    /// path that composites pools.
    #[test]
    fn a_cursor_in_a_pool_with_no_page_shows_the_live_character() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let script = "printf 'text\\033[1;2H'; sleep 60";
        let mut session = spawn(shell_scene(script, dir.path()));
        settle(&mut session);
        let cell = |session: &mut HeadlessSession| {
            let shot = session.snapshot().expect("a snapshot");
            (0..17)
                .flat_map(|y| (8..16).map(move |x| (x, y)))
                .map(|(x, y)| pixel(&shot, x, y))
                .collect::<Vec<_>>()
        };
        let live = cell(&mut session);

        let region = |pool, top, height, resident| {
            encode_pool_region(&PoolRegionCommand {
                pool,
                top,
                left: 0,
                width: 20,
                height,
                kind: PoolKind::Grid,
                dim: 0,
                resident,
                inset: [0, 0],
            })
        };
        let page = |index| {
            [
                encode_fill(&FillCommand { pool: 2, index }),
                encode_fill_end(),
            ]
        };
        let frames = [
            region(1, 0, 3, true),
            encode_pool_cursor(&PoolCursorCommand {
                pool: 1,
                row: 0,
                col: 1,
            }),
            region(2, 3, 1, false),
            page(0).concat(),
            page(1).concat(),
            encode_scroll(&ScrollCommand {
                pool: 2,
                page: 0,
                fraction: 0x8000,
            }),
        ];
        session.state.streams.lock().advance(&frames.concat());
        request_dirty_redraws(&mut session.state);

        assert!(
            cell(&mut session) == live,
            "the block should show the character of the live cell",
        );
    }

    /// A `window_focus` frame for window 0 asks the session's host to raise the
    /// primary window. The `x` after it is the content a settle waits for.
    #[test]
    fn a_window_focus_frame_for_the_primary_asks_its_host_for_focus() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let frame = printed(&[encode_window_focus(&WindowFocusCommand { window: 0 })]);
        let mut session = spawn(shell_scene(
            &format!("printf '{frame}x'; sleep 60"),
            dir.path(),
        ));

        settle(&mut session);
        assert_eq!(
            session.host.focus_requests.load(Ordering::Relaxed),
            1,
            "focus requests after one frame",
        );
    }

    /// A `window_open` frame opens an Extended Window with the frame's title,
    /// whose texture reads back at the size of the grid the frame asked for.
    /// An id no window carries reads back nothing.
    ///
    /// The window's terminal holds nothing, so the middle of the cell one in
    /// from its corner shows the background, drawn opaque over a texture that
    /// starts transparent.
    #[test]
    fn an_opened_window_reads_back_at_the_size_its_open_frame_gave() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let open = printed(&[encode_window_open(&open_command(2, "second"))]);
        let mut session = spawn(shell_scene(
            &format!("printf '{open}x'; sleep 60"),
            dir.path(),
        ));

        settle(&mut session);
        let shot = session.snapshot_window(2).expect("window 2 reads back");
        let (x, y) = inner_cell_middle();
        let at = 4 * (y * shot.width as usize + x);
        let (width, height) = grid_pixels(14, 1.0, 3, 10);
        let background = Theme::default().background;
        assert_eq!(
            (
                (shot.width, shot.height, shot.rgba.len()),
                &shot.rgba[at..at + 4],
                window_titles(&session),
                matches!(
                    session.snapshot_window(9),
                    Err(HeadlessError::NoWindow { window: 9, .. })
                ),
            ),
            (
                (
                    u32::from(width),
                    u32::from(height),
                    usize::from(width) * usize::from(height) * 4,
                ),
                &[background.r, background.g, background.b, 0xff][..],
                vec![(2, "second".to_owned())],
                true,
            ),
            "the window's size and length, its pixel one in from the corner, the open windows' \
             titles, and window 9 not open",
        );
    }

    /// The primary is titled after window 2 opens and before the span, so a
    /// span title that also reached the primary would show there.
    #[test]
    fn a_title_inside_a_span_titles_that_window_alone() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let session = span_title_session(dir.path(), b"\x1b]0;inner\x07");

        assert_eq!(
            (
                session.title(),
                session.window_title(2),
                session.window_title(9),
            ),
            ("outer".to_owned(), Some("inner".to_owned()), None),
        );
    }

    #[test]
    fn an_empty_title_inside_a_span_returns_the_window_to_its_open_title() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let session = span_title_session(dir.path(), b"\x1b]0;inner\x07\x1b]0;\x07");

        assert_eq!(session.window_title(2), Some("second".to_owned()));
    }

    /// An empty title returns the primary to the default title, as an empty
    /// title inside a span returns its window to the title its `window_open`
    /// gave.
    #[test]
    fn an_empty_title_returns_the_primary_to_the_default() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let mut session = spawn(shell_scene(
            "printf '\\033]0;outer\\007\\033]0;\\007x'; sleep 60",
            dir.path(),
        ));

        settle(&mut session);
        assert_eq!(session.title(), "stoatty");
    }

    /// A span paints the window it is for, and the bytes after it paint the
    /// primary.
    ///
    /// The window draws its own terminal once the span reaches it, so its cell
    /// (0, 0) shows the span's red while the primary's shows the green written
    /// after the span.
    #[test]
    fn a_span_paints_the_window_it_is_for_and_not_the_primary() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let span = b"\x1b[48;2;200;40;40m  ".to_vec();
        let script = printed(&[
            encode_window_open(&open_command(2, "second")),
            encode_window_stream(&WindowStreamCommand {
                window: 2,
                len: span.len() as u32,
            }),
            span,
            b"\x1b[48;2;40;200;40m  ".to_vec(),
        ]);
        let mut session = spawn(shell_scene(
            &format!("printf '{script}'; sleep 60"),
            dir.path(),
        ));
        settle(&mut session);

        let primary = session.snapshot().expect("a snapshot");
        let window = session.snapshot_window(2).expect("window 2 reads back");
        assert_eq!(
            (pixel(&primary, 1, 1), pixel(&window, 1, 1)),
            ([40, 200, 40], [200, 40, 40]),
            "the pixel one in from the corner of the primary and of window 2",
        );
    }

    /// A window that no span has reached draws its own empty screen.
    ///
    /// The primary declares a pool over the cells the window's probe reads and
    /// fills it red, and the window shows none of it.
    #[test]
    fn a_window_with_no_span_draws_its_own_empty_screen() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        // A grid pool composes its page with the first row of the next one, so
        // page 0 shows only once page 1 is buffered too.
        let page = |index| {
            let mut page = encode_fill(&FillCommand { pool: 1, index });
            page.extend_from_slice(b"\x1b[48;2;200;40;40m    ");
            page.extend_from_slice(&encode_fill_end());
            page
        };
        let script = printed(&[
            encode_window_open(&open_command(2, "second")),
            encode_pool_region(&PoolRegionCommand {
                pool: 1,
                top: 0,
                left: 0,
                width: 4,
                height: 2,
                kind: PoolKind::Grid,
                dim: 0,
                resident: false,
                inset: [0, 0],
            }),
            page(0),
            page(1),
        ]);
        let mut session = spawn(shell_scene(
            &format!("printf '{script}x'; sleep 60"),
            dir.path(),
        ));
        settle(&mut session);

        let shot = session.snapshot_window(2).expect("window 2 reads back");
        let (x, y) = inner_cell_middle();
        let background = Theme::default().background;
        assert_eq!(
            (
                session.state.streams.lock().has_stream(2),
                pixel(&shot, x, y)
            ),
            (false, [background.r, background.g, background.b]),
            "window 2 should have no span and show its background inside the pool's region",
        );
    }

    /// An opened window reports the grid its surface holds from its first
    /// frame, before any span reaches it.
    #[cfg(unix)]
    #[test]
    fn an_opened_window_reports_its_grid_before_any_span() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let sockets = tempfile::tempdir().expect("a scratch socket directory");
        let session = socket_report_session(dir.path(), Some(sockets.path()), &[]);
        let mut reader = connect(Path::new(child_file(dir.path(), "sock").trim_end()));

        let (cols, rows) = open_surface_grid(14, 1.0);
        assert_eq!(
            (
                line(&mut reader),
                session.state.streams.lock().has_stream(2)
            ),
            (resized_event(2, cols, rows, 14, 1.0).encode_line(), false),
            "the first socket line should report window 2's grid before any span",
        );
    }

    /// A window draws its cursor in its own terminal's color, hollow without
    /// the focus and solid with it.
    ///
    /// The primary sets its cursor color before the window opens, so a window
    /// that drew with the primary's colors shows that one.
    #[test]
    fn a_window_draws_its_own_cursor_hollow_without_the_focus_and_solid_with_it() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let script = printed(&[
            b"\x1b]12;rgb:00/ff/00\x07".to_vec(),
            encode_window_open(&open_command(2, "second")),
        ]);
        let mut session = spawn(shell_scene(
            &format!("printf '{script}x'; sleep 60"),
            dir.path(),
        ));
        settle(&mut session);
        stream_span(&mut session, 2, b"\r");

        let [width, height] = render::cell_size(14, 1.0);
        let mut middle = |focused| {
            session.deliver_window_event(2, WindowInput::Focused(focused));
            let shot = session.snapshot_window(2).expect("window 2 reads back");
            pixel(&shot, (width / 2.0) as usize, (height / 2.0) as usize)
        };
        let shown = (middle(false), middle(true));

        let theme = Theme::default();
        let rgb = |color: Rgb| [color.r, color.g, color.b];
        assert_eq!(
            shown,
            (rgb(theme.background), rgb(theme.cursor)),
            "the middle of window 2's cursor cell without the focus and with it",
        );
    }

    /// A second `window_open` frame for an open id focuses the window that
    /// carries it and opens nothing, and a `window_close` frame closes only the
    /// window it is for.
    #[test]
    fn a_repeated_open_focuses_its_window_and_a_close_removes_only_its_own() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let frames = printed(&[
            encode_window_open(&open_command(2, "second")),
            encode_window_open(&open_command(3, "third")),
            encode_window_open(&open_command(2, "again")),
            encode_window_close(&WindowCloseCommand { window: 3 }),
        ]);
        let mut session = spawn(shell_scene(
            &format!("printf '{frames}x'; sleep 60"),
            dir.path(),
        ));

        settle(&mut session);
        let ids: Vec<u32> = session.state.extended.iter().map(|aux| aux.id).collect();
        assert_eq!(
            (
                window_titles(&session),
                ids,
                session.windows[0].1.focus_requests.load(Ordering::Relaxed),
                session.host.focus_requests.load(Ordering::Relaxed),
                matches!(
                    session.snapshot_window(3),
                    Err(HeadlessError::NoWindow { window: 3, .. })
                ),
            ),
            (vec![(2, "second".to_owned())], vec![2], 1, 0, true),
            "the open windows' titles and ids, the focus requests on window 2 and on the \
             primary, and window 3 closed",
        );
    }

    /// A snapshot of a window draws the frame its host wants, which paces the
    /// session's next frame.
    ///
    /// The window opens with no pump after it, so only the snapshot can draw
    /// its first frame over a texture that starts transparent.
    #[test]
    fn a_window_snapshot_draws_its_wanted_frame() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let mut session = spawn(shell_scene("printf x; sleep 60", dir.path()));
        settle(&mut session);

        let opened = {
            let mut streams = session.state.streams.lock();
            streams.advance(&encode_window_open(&open_command(2, "second")));
            streams.take_events()
        };
        session.handle_events(opened);
        let before = Instant::now();
        let shot = session.snapshot_window(2).expect("window 2 reads back");
        let (x, y) = inner_cell_middle();
        let at = 4 * (y * shot.width as usize + x);
        let paced = session.last_tick.is_some_and(|tick| tick >= before);
        let drawn = session.windows[0].1.redraw_wanted.load(Ordering::Relaxed);

        let background = Theme::default().background;
        assert_eq!(
            (&shot.rgba[at..at + 4], paced, drawn),
            (
                &[background.r, background.g, background.b, 0xff][..],
                true,
                false,
            ),
            "the snapshot should draw the window's background, pace the next frame, and leave \
             the window wanting no frame",
        );
    }

    #[test]
    fn open_windows_lists_the_open_windows_in_ascending_order() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let mut session = spawn(shell_scene("sleep 60", dir.path()));

        session.handle_events(vec![
            TermEvent::WindowOpen(open_command(5, "fifth")),
            TermEvent::WindowOpen(open_command(2, "second")),
        ]);

        assert_eq!(session.open_windows(), [2, 5]);
    }

    /// A `window_open` for no cells opens a window one pixel square, since a
    /// texture needs a pixel on each side.
    #[test]
    fn a_window_of_no_cells_reads_back_one_pixel() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let mut session = spawn(shell_scene("printf x; sleep 60", dir.path()));
        settle(&mut session);

        session.handle_events(vec![TermEvent::WindowOpen(WindowOpenCommand {
            cols: 0,
            rows: 0,
            ..open_command(2, "empty")
        })]);
        let shot = session.snapshot_window(2).expect("window 2 reads back");
        assert_eq!(
            (shot.width, shot.height, shot.rgba.len()),
            (1, 1, 4),
            "the size and length of a window of no cells",
        );
    }

    /// An open window's wanted frame and its screen's wakes decide when the
    /// session wakes, as the primary's do. Servicing a window's wake that has
    /// arrived clears it, and the window's frame paces the session's next.
    ///
    /// Every wanted frame is taken first, so each check sees only what it set.
    #[test]
    fn a_session_wakes_for_an_open_window() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let open = printed(&[encode_window_open(&open_command(2, "second"))]);
        let mut session = spawn(shell_scene(
            &format!("printf '{open}x'; sleep 60"),
            dir.path(),
        ));
        settle(&mut session);
        session.host.take_redraw();
        let host = session.windows[0].1.clone();
        host.take_redraw();

        let now = Instant::now();
        let (soon, until) = (now + Duration::from_secs(5), now + Duration::from_secs(60));
        session.state.extended[0]
            .screen
            .as_mut()
            .expect("window 2's screen")
            .sketch_wake = Some(soon);
        let wake = session.next_wake(until);

        host.request_redraw();
        let drawn = session.last_tick;
        let frame = session.next_wake(until);

        session.state.extended[0]
            .screen
            .as_mut()
            .expect("window 2's screen")
            .popover_wake = Some(now);
        session.service();

        assert_eq!(
            (
                wake,
                frame,
                session.state.extended[0]
                    .screen
                    .as_ref()
                    .expect("window 2's screen")
                    .popover_wake,
                session.last_tick > drawn,
            ),
            (soon, drawn.expect("a drawn frame") + FRAME_TICK, None, true),
            "the stroke's start, then the wanted frame's tick, a popover turn that has arrived \
             cleared, and the window's frame pacing the next",
        );
    }

    /// A scene with a socket directory binds the window socket there, creating
    /// the directory, and gives its path to the child. The socket carries the
    /// lines the session's windows report, the first being the fit report of
    /// window 2's first frame.
    ///
    /// A line sent before the test connects waits for the first client.
    #[cfg(unix)]
    #[test]
    fn a_scene_with_a_socket_dir_gives_the_child_a_socket_that_carries_window_lines() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let scratch = tempfile::tempdir().expect("a scratch directory to hold the socket's");
        let sockets = scratch.path().join("sockets");
        let _session = socket_report_session(dir.path(), Some(&sockets), &[]);

        let sock = child_file(dir.path(), "sock");
        let path = Path::new(sock.trim_end());
        assert_eq!(
            (path.parent(), line(&mut connect(path))),
            (
                Some(sockets.as_path()),
                resized_event(2, 10, 3, 14, 1.0).encode_line(),
            ),
            "the socket's directory and the first line it carries",
        );
    }

    /// A scene with no socket directory gives the child no window socket.
    #[cfg(unix)]
    #[test]
    fn a_scene_without_a_socket_dir_exports_no_socket() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let _session = socket_report_session(dir.path(), None, &[]);

        assert_eq!(
            child_file(dir.path(), "sock"),
            "\n",
            "the socket path the child got, as the line it wrote",
        );
    }

    /// The events delivered to a session's window reach the socket as a window
    /// launch reports them, each with the window's id. The first pointer move
    /// reports nothing, since no button is held as it moves.
    #[cfg(unix)]
    #[test]
    fn a_window_s_events_reach_the_socket_with_its_id() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let sockets = tempfile::tempdir().expect("a scratch socket directory");
        let (mut session, mut reader) = window_session(dir.path(), sockets.path(), &[]);

        let [cell_width, cell_height] = render::cell_size(14, 1.0).map(f64::from);
        let to_middle_of = |col: f64| WindowInput::PointerMoved {
            x: (col + 0.5) * cell_width,
            y: 1.5 * cell_height,
        };
        let left = |pressed| WindowInput::Button {
            button: MouseButton::Left,
            pressed,
        };
        for event in [
            WindowInput::Focused(true),
            to_middle_of(4.0),
            left(true),
            to_middle_of(5.0),
            left(false),
            WindowInput::Wheel { lines: 1.0 },
        ] {
            session.deliver_window_event(2, event);
        }

        let mouse = |kind, col| WindowIpcEvent::Mouse {
            window: 2,
            kind,
            col,
            row: 1,
            mods: 0,
        };
        let expected = [
            WindowIpcEvent::Focused { window: 2 },
            mouse(MouseKind::Press(IpcMouseButton::Left), 4),
            mouse(MouseKind::Drag(IpcMouseButton::Left), 5),
            mouse(MouseKind::Release(IpcMouseButton::Left), 5),
            WindowIpcEvent::Wheel {
                window: 2,
                col: 5,
                row: 1,
                mods: 0,
                lines: -1.0,
            },
        ]
        .map(|event| event.encode_line());
        let lines: Vec<String> = expected.iter().map(|_| line(&mut reader)).collect();
        assert_eq!(lines, expected);
    }

    /// A resized window fits its texture and its grid on its next frame, and
    /// reports the grid it then holds.
    #[cfg(unix)]
    #[test]
    fn a_resized_window_reports_its_grid_and_reads_back_at_the_new_size() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let sockets = tempfile::tempdir().expect("a scratch socket directory");
        let (mut session, mut reader) = window_session(dir.path(), sockets.path(), &[]);

        session.deliver_window_event(2, WindowInput::Resized { cols: 6, rows: 2 });
        session
            .pump(Instant::now() + Duration::from_millis(200))
            .expect("the child runs on");
        let shot = session.snapshot_window(2).expect("window 2 is open");

        let (width, height) = {
            let (width, height) = grid_pixels(14, 1.0, 2, 6);
            (u32::from(width), u32::from(height))
        };
        assert_eq!(
            (line(&mut reader), shot.width, shot.height, shot.rgba.len()),
            (
                resized_event(2, 6, 2, 14, 1.0).encode_line(),
                width,
                height,
                (width * height * 4) as usize,
            ),
            "the fit report, and the snapshot's size and its bytes",
        );
    }

    /// A resized window fits its terminal to the surface on its next frame and
    /// reports the grid it then holds, before any span reaches it.
    ///
    /// The frames of later spans report nothing, so the focus line follows.
    #[cfg(unix)]
    #[test]
    fn a_resize_fits_the_window_s_terminal_and_reports_it_once() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let sockets = tempfile::tempdir().expect("a scratch socket directory");
        let (mut session, mut reader) = window_session(dir.path(), sockets.path(), &[]);
        session.deliver_window_event(2, WindowInput::Resized { cols: 6, rows: 2 });
        session
            .pump(Instant::now() + Duration::from_millis(200))
            .expect("the child runs on");
        let grid = {
            let mut grid = Grid::new(0, 0);
            session
                .state
                .streams
                .lock()
                .terminal_mut(2)
                .expect("window 2's terminal")
                .project(&mut grid);
            (grid.rows(), grid.cols())
        };

        for span in [b"x", b"y"] {
            stream_span(&mut session, 2, span);
            session
                .pump(Instant::now() + Duration::from_millis(200))
                .expect("the child runs on");
        }
        session.deliver_window_event(2, WindowInput::Focused(true));
        let lines = [line(&mut reader), line(&mut reader)];

        let report = resized_event(2, 6, 2, 14, 1.0).encode_line();
        let focused = WindowIpcEvent::Focused { window: 2 }.encode_line();
        assert_eq!(
            (lines, grid),
            ([report, focused], (2, 6)),
            "the socket should report the grid once before the focus, and the resize frame \
             should fit the window's terminal",
        );
    }

    /// A font step refits each Extended Window's cells, and the window reports
    /// the grid its unchanged surface then holds at the stepped size.
    #[cfg(unix)]
    #[test]
    fn a_font_step_refits_each_window_and_reports_its_grid() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let sockets = tempfile::tempdir().expect("a scratch socket directory");
        let (session, mut reader) =
            window_session(dir.path(), sockets.path(), &encode_font_step(1));
        let stepped = line(&mut reader);

        let size = session.state.font_size;
        let (cols, rows) = open_surface_grid(size, 1.0);
        assert_eq!(
            (size != 14, stepped),
            (true, resized_event(2, cols, rows, size, 1.0).encode_line()),
            "whether the step moved the font, and window 2's report after it",
        );
    }

    /// A font step asks each Extended Window for a frame, so a window with
    /// nothing else to draw repaints at the stepped size.
    #[test]
    fn a_font_step_asks_each_window_for_a_frame() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let mut session = spawn(shell_scene("printf x; sleep 60", dir.path()));
        settle(&mut session);
        session.handle_events(vec![TermEvent::WindowOpen(open_command(2, "second"))]);
        session.snapshot_window(2).expect("window 2 reads back");

        let host = session.windows[0].1.clone();
        let idle = host.redraw_wanted.load(Ordering::Relaxed);
        apply_font_step(&mut session.state, 1);
        assert_eq!(
            (idle, host.redraw_wanted.load(Ordering::Relaxed)),
            (false, true),
            "whether window 2 wants a frame before the step and after it",
        );
    }

    /// A window moved to a display of another density reports the grid its
    /// unchanged surface holds there, with that display's cell and scale.
    #[cfg(unix)]
    #[test]
    fn a_scale_change_reports_the_cell_and_the_scale_of_the_display() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let sockets = tempfile::tempdir().expect("a scratch socket directory");
        let (mut session, mut reader) = window_session(dir.path(), sockets.path(), &[]);

        session.deliver_window_event(2, WindowInput::ScaleChanged(2.0));
        session
            .pump(Instant::now() + Duration::from_millis(200))
            .expect("the child runs on");

        let (cols, rows) = open_surface_grid(14, 2.0);
        assert_eq!(
            line(&mut reader),
            resized_event(2, cols, rows, 14, 2.0).encode_line(),
        );
    }

    /// A terminal pool that a window's own stream declares reports its grid
    /// with the window's id, and a gesture on it reports the pool's cells as
    /// `pool_mouse` with that id. A side button over it keeps to the grid
    /// cell, as the primary's does.
    ///
    /// The terminal font is the grid's, so each pool cell is the grid cell
    /// under it.
    #[cfg(unix)]
    #[test]
    fn a_terminal_pool_in_a_window_s_stream_reports_its_grid_and_gestures_with_the_window_id() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let sockets = tempfile::tempdir().expect("a scratch socket directory");
        let region = encode_pool_region(&PoolRegionCommand {
            pool: 4,
            top: 0,
            left: 0,
            width: 6,
            height: 2,
            kind: PoolKind::Terminal,
            dim: 0,
            resident: false,
            inset: [0, 0],
        });
        let mut span = encode_window_stream(&WindowStreamCommand {
            window: 2,
            len: region.len() as u32,
        });
        span.extend_from_slice(&region);
        let (mut session, mut reader) = window_session(dir.path(), sockets.path(), &span);
        let sized = loop {
            let next = line(&mut reader);
            if next.starts_with("pool_sized") {
                break next;
            }
        };

        let [cell_width, cell_height] = render::cell_size(14, 1.0).map(f64::from);
        let to_middle_of = |col: f64| WindowInput::PointerMoved {
            x: (col + 0.5) * cell_width,
            y: 1.5 * cell_height,
        };
        let press = |button, pressed| WindowInput::Button { button, pressed };
        for event in [
            to_middle_of(2.0),
            press(MouseButton::Left, true),
            to_middle_of(3.0),
            press(MouseButton::Left, false),
            press(MouseButton::Back, true),
            press(MouseButton::Back, false),
        ] {
            session.deliver_window_event(2, event);
        }

        let pool_mouse = |kind, col| WindowIpcEvent::PoolMouse {
            window: 2,
            pool: 4,
            kind,
            col,
            row: 1,
            cell_col: col,
            cell_row: 1,
            mods: 0,
        };
        let mouse = |kind| WindowIpcEvent::Mouse {
            window: 2,
            kind,
            col: 3,
            row: 1,
            mods: 0,
        };
        let expected = [
            WindowIpcEvent::PoolSized {
                window: 2,
                pool: 4,
                cols: 6,
                rows: 2,
            },
            pool_mouse(MouseKind::Press(IpcMouseButton::Left), 2),
            pool_mouse(MouseKind::Drag(IpcMouseButton::Left), 3),
            pool_mouse(MouseKind::Release(IpcMouseButton::Left), 3),
            mouse(MouseKind::Press(IpcMouseButton::Back)),
            mouse(MouseKind::Release(IpcMouseButton::Back)),
        ]
        .map(|event| event.encode_line());
        let mut lines = vec![sized];
        lines.extend(expected[1..].iter().map(|_| line(&mut reader)));
        assert_eq!(lines, expected);
    }

    /// A window whose close control is used reports its close, and its host,
    /// its texture and its terminal go with it.
    #[cfg(unix)]
    #[test]
    fn a_closed_window_reports_its_close_and_is_gone() {
        let dir = tempfile::tempdir().expect("a scratch working directory");
        let sockets = tempfile::tempdir().expect("a scratch socket directory");
        let (mut session, mut reader) = window_session(dir.path(), sockets.path(), &[]);

        session.deliver_window_event(2, WindowInput::CloseRequested);

        let gone = matches!(
            session.snapshot_window(2),
            Err(HeadlessError::NoWindow { window: 2, .. })
        );
        let terminal_gone = session.state.streams.lock().terminal(2).is_none();
        assert_eq!(
            (
                line(&mut reader),
                gone,
                window_titles(&session),
                terminal_gone
            ),
            (
                WindowIpcEvent::Closed { window: 2 }.encode_line(),
                true,
                Vec::new(),
                true,
            ),
            "the close report, the snapshot's failure, the open windows, and the terminal",
        );
    }

    /// A settled [`shell_scene`] in `dir` with the window socket in
    /// `window_socket_dir`, whose child writes the socket path it got to `sock`,
    /// opens window 2 and then prints `after`.
    ///
    /// The child writes the path before it draws, so the file holds it once the
    /// screen settles.
    #[cfg(unix)]
    fn socket_report_session(
        dir: &Path,
        window_socket_dir: Option<&Path>,
        after: &[u8],
    ) -> HeadlessSession {
        let open = printed(&[
            encode_window_open(&open_command(2, "second")),
            after.to_vec(),
        ]);
        let mut session = spawn(Scene {
            window_socket_dir: window_socket_dir.map(Path::to_owned),
            ..shell_scene(
                &format!("echo \"$STOATTY_WINDOW_SOCKET\" > sock; printf '{open}x'; sleep 60"),
                dir,
            )
        });
        settle(&mut session);
        session
    }

    /// A [`socket_report_session`] in `dir` with the window socket in `socket`
    /// and the child printing `after`, and that socket connected and read past
    /// its first line, which reports the grid of window 2.
    #[cfg(unix)]
    fn window_session(
        dir: &Path,
        socket: &Path,
        after: &[u8],
    ) -> (HeadlessSession, BufReader<UnixStream>) {
        let session = socket_report_session(dir, Some(socket), after);
        let mut reader = connect(Path::new(child_file(dir, "sock").trim_end()));
        line(&mut reader);
        (session, reader)
    }

    /// The `(cols, rows)` that window 2's open surface, 10 by 3 cells at 14
    /// points, holds at `font_size` and `scale`.
    #[cfg(unix)]
    fn open_surface_grid(font_size: u32, scale: f32) -> (u16, u16) {
        let (width, height) = grid_pixels(14, 1.0, 3, 10);
        let (rows, cols) = render::grid_size(u32::from(width), u32::from(height), font_size, scale);
        (cols as u16, rows as u16)
    }

    /// The window socket at `path`, connected, with reads that give up after
    /// five seconds.
    #[cfg(unix)]
    fn connect(path: &Path) -> BufReader<UnixStream> {
        let stream = UnixStream::connect(path).expect("the window socket accepts");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("a read timeout");
        BufReader::new(stream)
    }

    /// The next line `reader` carries, without the newline that ends it.
    #[cfg(unix)]
    fn line(reader: &mut BufReader<UnixStream>) -> String {
        let mut line = String::new();
        reader.read_line(&mut line).expect("a window line");
        line.strip_suffix('\n')
            .expect("a line ends with a newline")
            .to_owned()
    }

    /// A session in `dir` whose child opens window 2 titled `second`, titles
    /// the primary `outer`, and streams `titles` to window 2, settled.
    fn span_title_session(dir: &Path, titles: &[u8]) -> HeadlessSession {
        let frames = printed(&[
            encode_window_open(&open_command(2, "second")),
            b"\x1b]0;outer\x07".to_vec(),
            encode_window_stream(&WindowStreamCommand {
                window: 2,
                len: titles.len() as u32,
            }),
            titles.to_vec(),
        ]);
        let mut session = spawn(shell_scene(&format!("printf '{frames}x'; sleep 60"), dir));
        settle(&mut session);
        session
    }

    /// A `/bin/sh -c script` scene of 20 by 4 cells at a 14-point font, run in
    /// `dir`.
    fn shell_scene(script: &str, dir: &Path) -> Scene {
        Scene {
            program: "/bin/sh".to_owned(),
            args: vec!["-c".to_owned(), script.to_owned()],
            working_directory: Some(dir.to_owned()),
            stoat_dir: None,
            window_socket_dir: None,
            cols: 20,
            rows: 4,
            font_size: 14,
            terminal_font_size: 14,
            scale_factor: 1.0,
            theme: Theme::default(),
            theme_name: String::new(),
            font_family: vec!["JetBrains Mono".to_owned()],
            ligatures: true,
            cursor_animation: CursorAnimation::default(),
            software: false,
            extra_env: Vec::new(),
        }
    }

    /// Row `row` of the primary's last frame as text, without the blanks at its
    /// end.
    fn row_text(session: &HeadlessSession, row: usize) -> String {
        let cells = session.state.primary.grid.row(row).iter();
        let text: String = cells.map(|cell| cell.ch).collect();
        text.trim_end().to_owned()
    }

    /// `frames` as `printf` octal escapes, which carry their ESC bytes and the
    /// backslash of each terminator through `printf`.
    fn printed(frames: &[Vec<u8>]) -> String {
        frames
            .iter()
            .flatten()
            .map(|byte| format!("\\{byte:03o}"))
            .collect()
    }

    /// The `window_open` of a 10 by 3 window `window` titled `title`.
    fn open_command(window: u32, title: &str) -> WindowOpenCommand {
        WindowOpenCommand {
            window,
            cols: 10,
            rows: 3,
            title: title.to_owned(),
        }
    }

    /// Each open Extended Window's id and the title on its host, in the order
    /// the windows opened.
    /// The red, green and blue of the pixel at (`x`, `y`) in `shot`.
    fn pixel(shot: &Snapshot, x: usize, y: usize) -> [u8; 3] {
        let at = 4 * (y * shot.width as usize + x);
        [shot.rgba[at], shot.rgba[at + 1], shot.rgba[at + 2]]
    }

    /// The pixel in the middle of the cell one in from a window's corner, at a
    /// 14-point font and scale 1.
    ///
    /// The cell lies outside the corner cell, where a terminal that has drawn
    /// nothing shows its cursor.
    fn inner_cell_middle() -> (usize, usize) {
        let [width, height] = render::cell_size(14, 1.0);
        ((1.5 * width) as usize, (1.5 * height) as usize)
    }

    /// Stream `bytes` to `window` as a chunk the reader parsed, and ask for the
    /// frames it dirtied.
    fn stream_span(session: &mut HeadlessSession, window: u32, bytes: &[u8]) {
        let mut chunk = encode_window_stream(&WindowStreamCommand {
            window,
            len: bytes.len() as u32,
        });
        chunk.extend_from_slice(bytes);
        session.state.streams.lock().advance(&chunk);
        request_dirty_redraws(&mut session.state);
    }

    fn window_titles(session: &HeadlessSession) -> Vec<(u32, String)> {
        session
            .windows
            .iter()
            .map(|(id, host)| (*id, host.title.lock().expect("the title").clone()))
            .collect()
    }

    /// What a [`shell_scene`] script wrote to the file `name` in `dir`.
    // The file is this test's own disk state, written by the child it runs.
    #[allow(clippy::disallowed_methods)]
    fn child_file(dir: &Path, name: &str) -> String {
        fs::read_to_string(dir.join(name)).expect("a file the child wrote")
    }

    /// The process id that a [`shell_scene`] script wrote to `pid` in `dir`.
    fn child_pid(dir: &Path) -> pid_t {
        child_file(dir, "pid").trim().parse().expect("a pid")
    }

    /// Send `signal` to `pid`, failing the test when it cannot go.
    fn signal(pid: pid_t, signal: c_int) {
        // SAFETY: `kill` takes any pid and signal number and reports a bad one
        // through its result. The pid is this test's own child.
        let sent = unsafe { libc::kill(pid, signal) };
        assert_eq!(sent, 0, "signal {signal} reaches pid {pid}");
    }

    /// Wait until `session` shows what its child draws and comes to rest.
    #[track_caller]
    fn settle(session: &mut HeadlessSession) {
        session
            .wait_settled(HOLD, CHILD_TIMEOUT)
            .expect("the screen comes to rest");
    }

    /// Start `scene`, failing the test with a hint when no adapter answers.
    fn spawn(scene: Scene) -> HeadlessSession {
        HeadlessSession::spawn(scene).unwrap_or_else(|error| {
            panic!(
                "{error}. With no wgpu adapter, enter the devshell with `nix develop`, which \
                 registers lavapipe, or install a Vulkan driver"
            )
        })
    }
}
