//! The winit application: owns the window, the PTY shell, and the event loop.
//!
//! The reader thread parses shell output into a [`WindowStreams`], a
//! [`Terminal`] for each window, which it shares with the main thread behind a
//! [`FairMutex`], then wakes the loop with a [`PtyEvent`].
//! The main thread projects the parsed screen onto a [`Grid`] and drives
//! [`stoatty_render`] to draw it, so a flood of output never blocks input
//! handling on the main thread. This is the windowing boundary: the window lives
//! here and [`stoatty_render`] receives only its handle, keeping the renderer
//! toolkit-agnostic.

#[cfg(unix)]
use crate::signals;
use crate::{
    anim::{
        ActivePool, AnchorRide, AnchoredCursor, EASE_BASELINE_FRAME, FrameProjection, MAX_EASE_DT,
        PoolAnim, PoolStep, PopoverScroll, SketchClocks, advance_pool_glide, advance_sketches,
        anchored_shift, cell_in_region, cursor_in_region, forced_damage, intersect_scissor,
        project_frame, refresh_popover_overflows, region_scissor, seed_settle_flight,
        shift_scissor, step_anchored_cursor, step_grid_scroll, step_popover_scroll,
        step_region_scroll, step_scrollback_scroll, step_vt_cursor,
    },
    config::{self, Config, CursorAnimation},
    input::{
        KeyEventKind, KeyPress, alternate_scroll_bytes, cell_at, chord_char, chord_csi_u,
        encode_key, font_step, font_step_target, ipc_button, ipc_button_for_code, is_modifier_key,
        modifier_bits, paste_bytes, risen_cell_at, sgr_button_bytes, sgr_modifier_bits,
        sgr_motion_bytes, sgr_wheel_bytes, stepped_font_size, swallow_super_combo, wheel_lines,
        wheel_travel, zoom_csi_u,
    },
    pty::{self, Pty, PtyOutput, PtyWriter},
    screen::{PRIMARY_WINDOW, Screen},
    stoat_bin,
};
use alacritty_terminal::sync::FairMutex;
use rustc_hash::FxHasher;
#[cfg(unix)]
use std::process::Command;
use std::{
    collections::BTreeMap,
    hash::{Hash, Hasher},
    mem,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::Sender,
    },
    time::{Duration, Instant},
};
#[cfg(unix)]
use std::{
    io::{self, Write},
    os::unix::net::UnixListener,
    sync::mpsc::{self, Receiver},
};
use stoat_cli::CommonArgs;
use stoatty_protocol::{
    command::WindowOpenCommand,
    window_ipc::{MouseButton as IpcMouseButton, MouseKind, WindowIpcEvent},
};
use stoatty_render::{
    gpu::{
        FontConfig, FontLoad, Frame, FrameOutcome, GpuContext, PoolCell, PoolComposite, Scroll,
        SharedFonts, SharedGpu, fontdb::Database as FontDatabase,
    },
    render::{self, GridLayout, background::CursorFill},
};
use stoatty_term::{
    NON_PANE_POOL_BASE,
    grid::{Grid, PoolKind, PoolRegion},
    streams::WindowStreams,
    term::{Damage, PoolView, TermEvent, Terminal},
    theme::Theme,
};
#[cfg(target_os = "linux")]
use winit::platform::wayland::WindowAttributesExtWayland;
use winit::{
    application::ApplicationHandler,
    dpi::{LogicalSize, PhysicalSize},
    event::{ElementState, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    keyboard::{Key, ModifiersState, PhysicalKey},
    platform::modifier_supplement::KeyEventExtModifierSupplement,
    window::{UserAttentionType, Window, WindowAttributes, WindowId},
};

/// Window title shown before a program sets one, and restored when a program
/// resets it via OSC.
pub(crate) const DEFAULT_TITLE: &str = "stoatty";

/// Lines of terminal-owned scrollback the wheel moves per line of wheel travel,
/// the idiomatic multi-line wheel step common terminals use (e.g. alacritty's
/// default scroll multiplier of 3). Applies only to local scrollback, never to
/// the wheel reports forwarded to a mouse-reporting app.
const SCROLLBACK_SCROLL_MULTIPLIER: i32 = 3;

/// Name every window after the application, so a desktop environment can match
/// it to `stoatty.desktop` and paint the icon it names.
///
/// The name is set here rather than left to winit's default, which is argv[0]
/// and so reports whatever path launched the binary. Plasma on Wayland matches
/// by exact app id, and no path matches.
#[cfg(target_os = "linux")]
fn with_app_name(attributes: WindowAttributes) -> WindowAttributes {
    // The trait is named for Wayland, but the general name it writes reaches
    // both display servers: Wayland sends it as the app id, and X11 as the
    // WM_CLASS class the desktop entry's StartupWMClass matches.
    attributes.with_name(DEFAULT_TITLE, DEFAULT_TITLE)
}

#[cfg(not(target_os = "linux"))]
fn with_app_name(attributes: WindowAttributes) -> WindowAttributes {
    attributes
}

/// Bytes of the child's most recent output retained for the exit diagnostic
/// logged when the pty closes, enough to carry a startup error line without
/// holding the whole session's scrollback.
const CHILD_OUTPUT_TAIL_CAP: usize = 2048;

/// The most Extended Windows one program may hold open at once.
///
/// Each one costs a real window and a GPU-context build thread, and the count
/// is driven entirely by wire frames a writer chooses to send. One 64KB APC
/// chunk carries roughly two thousand `window_open` frames, so without a
/// ceiling a single crafted file catted to the terminal buries the desktop.
/// Detached panes are a handful in practice, so the limit costs a real session
/// nothing.
pub(crate) const MAX_EXTENDED_WINDOWS: usize = 8;

/// Open the stoatty window running the launch command, or the resolved stoat
/// editor when none is given, at the winit default window size.
///
/// `maximized` opens the window maximized instead, at whatever size the
/// compositor gives it.
///
/// The launch program and arguments follow a precedence. `command` (the
/// `-e`/`--command` CLI override) wins first, then `--terminal` runs the login
/// shell, then the `[shell]` config, then the stoat editor resolved by
/// [`stoat_bin::resolve`], forwarding the shared `common` arguments (files,
/// `--continue`, `--resume`) to it. When the editor is the chosen default, its
/// directory is prepended to the child's `PATH` so nested bare-`stoat` calls
/// resolve to the same binary. The `common` arguments are ignored under `-e`,
/// `--terminal`, and a `[shell]` child, which take their own arguments.
///
/// The command runs in `working_directory` when it names an existing directory.
/// A non-directory is warned about and ignored, falling back to stoatty's own
/// working directory.
///
/// Blocks the calling thread for the lifetime of the window. See
/// [`run_with_shell`] to force a specific command instead.
pub fn run(
    command: Option<(String, Vec<String>)>,
    working_directory: Option<PathBuf>,
    common: CommonArgs,
    terminal: bool,
    maximized: bool,
) {
    let start = Instant::now();
    // Ahead of the config read, so the system-font scan overlaps that too.
    let font_load = FontLoad::spawn();
    let mut config = load_config();
    apply_log_level(&config);
    let (program, args, stoat_dir) = if let Some((program, args)) = command {
        (program, args, None)
    } else if terminal {
        (pty::default_shell(), Vec::new(), None)
    } else if let Some(shell) = config.shell.take() {
        (shell.program, shell.args, None)
    } else {
        let stoat = stoat_bin::resolve(&config);
        let dir = stoat
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf);
        (stoat.to_string_lossy().into_owned(), common.to_argv(), dir)
    };
    let working_directory = working_directory.and_then(|dir| {
        if dir.is_dir() {
            Some(dir)
        } else {
            eprintln!(
                "stoatty: ignoring --working-directory {}: not a directory",
                dir.display()
            );
            None
        }
    });
    run_with_config(
        start,
        font_load,
        config,
        program,
        args,
        None,
        working_directory,
        stoat_dir,
        maximized,
    );
}

/// Open the stoatty window running `program` with `args` as the PTY command,
/// and run the event loop until the window closes or that command exits.
///
/// The command is the one passed in, not the `[shell]` config override; the
/// config supplies only theme and font here. See [`run`] to launch the
/// configured command.
///
/// `size` is the window's content extent in cells (`[cols, rows]`); the window
/// opens sized to it, and `None` keeps the winit default window. Blocks the
/// calling thread for the lifetime of the window. The loop is idle-driven
/// (`ControlFlow::Wait`): frames are drawn on demand when PTY output arrives or
/// the window is resized, not on a continuous timer.
pub fn run_with_shell(program: String, args: Vec<String>, size: Option<[u16; 2]>) {
    let start = Instant::now();
    let font_load = FontLoad::spawn();
    let config = load_config();
    apply_log_level(&config);
    run_with_config(
        start, font_load, config, program, args, size, None, None, false,
    );
}

/// Open the window running `program` with `args`, drawing with `config`'s theme
/// and font, and run the event loop until the window closes.
///
/// The shared core of [`run`] and [`run_with_shell`]. It takes an
/// already-loaded `config` so each entry point loads it exactly once, and an
/// already-running `font_load` so the system-font scan overlaps that read as
/// well as the event loop, the window, and the GPU setup after it.
#[allow(clippy::too_many_arguments)]
fn run_with_config(
    start: Instant,
    font_load: FontLoad,
    config: Config,
    program: String,
    args: Vec<String>,
    size: Option<[u16; 2]>,
    working_directory: Option<PathBuf>,
    stoat_dir: Option<PathBuf>,
    maximized: bool,
) {
    let theme = config.resolve_theme();

    let event_loop = EventLoop::<PtyEvent>::with_user_event()
        .build()
        .expect("create event loop");
    event_loop.set_control_flow(ControlFlow::Wait);

    // portable_pty defaults an unset cwd to $HOME, so resolve stoatty's own
    // working directory here (the choke point for run() and run_with_shell())
    // to honor run()'s documented fallback and keep env IO out of the PTY layer.
    let working_directory = working_directory.or_else(|| std::env::current_dir().ok());

    let mut app = App::new(
        start,
        font_load,
        event_loop.create_proxy(),
        program,
        args,
        theme,
        config.theme,
        FontSettings {
            size: config.font_size,
            terminal_size: config.terminal_font_size,
            family: config.font_family,
            ligatures: config.ligatures,
        },
        config.cursor_animation,
        config.display_transfer,
        size,
        maximized,
        working_directory,
        stoat_dir,
    );

    #[cfg(unix)]
    std::thread::Builder::new()
        .name("signals".to_string())
        .spawn({
            let proxy = event_loop.create_proxy();
            move || {
                if let Ok(signal) = signals::wait_termination() {
                    let _ = proxy.send_event(PtyEvent::TerminationSignal(signal));
                }
            }
        })
        .expect("spawn the signal thread");

    event_loop.run_app(&mut app).expect("run event loop");
}

/// Load the settled config, falling back to the built-in default (with a
/// warning on stderr) when it cannot be read.
fn load_config() -> Config {
    config::load().unwrap_or_else(|error| {
        eprintln!("stoatty: could not load config, using built-in defaults: {error}");
        config::embedded_default()
    })
}

/// Point the stoatty log at the level the config names.
///
/// A level that does not parse keeps the running level and logs a warning, so
/// a typo in a reloaded config never turns the log off. `STOAT_LOG` or
/// `RUST_LOG` at launch keeps its own filter, as [`stoat_log::set_level`]
/// documents.
fn apply_log_level(config: &Config) {
    if let Err(error) = stoat_log::set_level(&config.log_level) {
        tracing::warn!(%error, "log_level did not parse, so the running level stays");
    }
}

/// Shell activity delivered from the reader thread to the event loop.
///
/// The reader thread parses output into the shared [`Terminal`] itself, then
/// sends these through the [`EventLoopProxy`] to wake the idle main thread for
/// the follow-up it cannot do off-thread: redrawing the window, and the host
/// actions that touch it such as the title and the clipboard. A query reply
/// needs none of that, so the reader writes it back itself.
pub(crate) enum PtyEvent {
    /// The reader parsed output that changed the screen and asks for a redraw.
    /// Coalesced: the reader sends this on the clean-to-dirty edge of
    /// [`State::dirty`], so a burst of chunks collapses into one wakeup per
    /// render cycle rather than one per read chunk.
    Redraw,
    /// Host-facing notifications a parse produced, for the main thread to apply
    /// off the grid (window title, clipboard). Sent only when a parse yields
    /// events.
    Term(Vec<TermEvent>),
    /// The child closed the pty and the reader thread ended, or the child
    /// exited.
    ///
    /// The reader sends `last_output`, the escape-stripped tail of what the
    /// child wrote, empty when it produced nothing, for the main thread to log
    /// with the exit status. The exit waiter sees no output and sends it empty.
    /// The waiter holds its event for a short grace after the exit, so the
    /// event closes the window only when no end of file came first, as when a
    /// background job still holds the pty open.
    Exited { last_output: String },
    /// An aux window's [`GpuContext`] finished building on a background thread.
    /// The main thread installs it into the matching [`ExtendedWindow`], which then
    /// requests its first redraw. Boxed so the enum stays small.
    AuxGpuReady { window: u32, gpu: Box<GpuContext> },
    /// The system-font scan a launch drew its first frames without has finished.
    /// Every window merges it, and the next frame repaints whole, so a glyph the
    /// bundled faces lack stops drawing as tofu. Boxed because a scanned database
    /// holds every installed face.
    FontsScanned(Box<FontDatabase>),
    /// The process took SIGHUP, SIGINT, or SIGTERM, whose number this carries.
    /// The main thread closes as it does for a window close, so every drop runs.
    TerminationSignal(i32),
}

/// The text-rendering configuration read from the config once, which [`App`]
/// seeds the renderer's [`FontConfig`] with when the window opens.
struct FontSettings {
    size: u32,
    terminal_size: u32,
    family: Vec<String>,
    ligatures: bool,
}

struct App {
    /// Process-start instant captured at the entry point, used to log the total
    /// cold-start time when the first frame is presented.
    start: Instant,
    /// The system-font scan started before the config read, taken in `resumed`
    /// to hand to the renderer. `None` after the window is built.
    font_load: Option<FontLoad>,
    proxy: EventLoopProxy<PtyEvent>,
    program: String,
    args: Vec<String>,
    /// Working directory for the spawned command, or `None` to inherit
    /// stoatty's own. Already validated to an existing directory.
    working_directory: Option<PathBuf>,
    /// Directory prepended to the spawned child's `PATH` when stoatty launches
    /// the resolved stoat editor, so a nested bare-`stoat` call resolves to the
    /// same binary. `None` for a `-e`/shell child or a bare-name stoat.
    stoat_dir: Option<PathBuf>,
    theme: Theme,
    /// The configured name `theme` was resolved from, exported to the spawned
    /// child as `STOAT_THEME` so a child editor adopts the terminal's theme.
    /// Empty when the config names no theme.
    theme_name: String,
    font_size: u32,
    terminal_font_size: u32,
    /// Ordered font-family cascade from the config, resolved against the font db
    /// at renderer creation to pick the shaping primary. Read once in `resumed`.
    font_family: Vec<String>,
    /// Whether the renderer shapes cell runs together so ligatures form. Read
    /// once in `resumed` into the renderer's [`FontConfig`].
    ligatures: bool,
    /// Selected cursor motion style, read once into [`State`] at window creation.
    cursor_animation: CursorAnimation,
    /// How every window's context encodes its frames for the display, set on
    /// each context as it is built and on every one at a config reload.
    display_transfer: config::DisplayTransfer,
    /// The window's content size in cells (`[cols, rows]`) to open sized to, or
    /// `None` for the winit default window. Read once at window creation.
    size: Option<[u16; 2]>,
    /// Whether the window opens maximized, from `--maximized`. Read once at
    /// window creation.
    maximized: bool,
    state: Option<State>,
    /// Child output events that arrived before the window existed.
    ///
    /// The child is spawned ahead of GPU setup so its own startup overlaps
    /// adapter, device, and pipeline creation. That leaves a window of tens to
    /// hundreds of milliseconds where it is already writing and [`Self::state`]
    /// is still `None`. Dropping what arrives there would lose a reply the child
    /// blocks on, so it is held and replayed once the window is up.
    ///
    /// Bounded by what a child emits in that window, and the reader parses
    /// inline with the child's writes, so a chatty child throttles itself.
    pending_events: Vec<PtyEvent>,
    /// What the system-font scan found, once it has landed.
    ///
    /// Held past the merge for the windows that miss it: an aux window whose
    /// context is still building on its own thread when the scan lands installs
    /// afterward, and would otherwise keep the bundled faces for the session.
    /// `None` while the scan runs, and for a launch that waited for it.
    scanned_fonts: Option<Box<FontDatabase>>,
}

impl App {
    #[allow(clippy::too_many_arguments)]
    fn new(
        start: Instant,
        font_load: FontLoad,
        proxy: EventLoopProxy<PtyEvent>,
        program: String,
        args: Vec<String>,
        theme: Theme,
        theme_name: String,
        font: FontSettings,
        cursor_animation: CursorAnimation,
        display_transfer: config::DisplayTransfer,
        size: Option<[u16; 2]>,
        maximized: bool,
        working_directory: Option<PathBuf>,
        stoat_dir: Option<PathBuf>,
    ) -> App {
        App {
            start,
            font_load: Some(font_load),
            proxy,
            program,
            args,
            working_directory,
            stoat_dir,
            theme,
            theme_name,
            font_size: font.size,
            terminal_font_size: font.terminal_size,
            font_family: font.family,
            ligatures: font.ligatures,
            cursor_animation,
            display_transfer,
            size,
            maximized,
            state: None,
            pending_events: Vec::new(),
            scanned_fonts: None,
        }
    }
}

/// Whether a window is on screen, and whether it owes a redraw it could not
/// draw while it was not.
///
/// An occluded window puts nothing in front of anyone, so projecting the grid
/// and submitting a frame for it is work with no result. Skipping the frame also
/// ends the animation self-request chain, since a redraw that never runs never
/// asks for the next one, so a hidden window with a blinking cursor goes quiet
/// rather than easing against nothing.
///
/// Defaults to visible, since some compositors never report occlusion at all.
/// One that stays silent leaves a window drawing exactly as it would without
/// this, which is the right way to be wrong.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Visibility {
    occluded: bool,
    /// A redraw arrived while occluded and still has to happen. Held rather than
    /// dropped so the window is current the moment it comes back.
    owed: bool,
}

impl Visibility {
    /// Whether a redraw may draw now, recording it as owed when it may not.
    fn admit(&mut self) -> bool {
        if self.occluded {
            self.owed = true;
            return false;
        }
        true
    }

    /// Record an occlusion change, reporting whether a redraw is now owed.
    ///
    /// True only on becoming visible with one held, so the caller requests a
    /// frame exactly when there is something to catch up on.
    fn set_occluded(&mut self, occluded: bool) -> bool {
        self.occluded = occluded;
        !occluded && mem::take(&mut self.owed)
    }
}

/// The size a batch of window events settled on, for a caller that fits the
/// surface once rather than per event.
///
/// A drag delivers several `Resized` per frame, and some window managers repeat
/// the current size on a focus change or a move. The chain each one would run
/// reallocates the swapchain, re-derives the cell grid, and tells the child its
/// new size, so it runs on the last size of the batch instead of every size in
/// it.
#[derive(Default)]
pub(crate) struct PendingResize(Option<(u32, u32)>);

impl PendingResize {
    /// Note a size the window reported, displacing any earlier one.
    pub(crate) fn record(&mut self, width: u32, height: u32) {
        self.0 = Some((width, height));
    }

    /// The size to fit to, leaving nothing behind for the next batch.
    fn take(&mut self) -> Option<(u32, u32)> {
        self.0.take()
    }
}

/// One Extended Window, a second OS window of the same program.
///
/// Until a span reaches it, it draws the window-bound pools the primary
/// composite omits. From the first span on, it draws its own screen.
///
/// The winit window is created on the main thread when a
/// [`TermEvent::WindowOpen`] arrives, while its [`GpuContext`] builds on a
/// background thread and installs via [`PtyEvent::AuxGpuReady`], so the primary
/// never stalls on aux GPU setup.
///
/// The window has no [`Screen`] until its context arrives, and an event before
/// then is dropped. A focus change still reaches the window socket. The install
/// reads the window's size and focus from its host, so a resize or a focus
/// change that came first is not lost.
pub(crate) struct ExtendedWindow {
    pub(crate) id: u32,
    pub(crate) window: Arc<dyn Host>,
    pub(crate) screen: Option<Screen>,
    pub(crate) pools: PoolCompose,
    /// The title the window's `window_open` gave, which a title reset inside
    /// its stream returns it to.
    pub(crate) title: String,
    /// The title last pushed to [`Self::window`], so a repeated one costs no
    /// platform write.
    ///
    /// Starts as [`Self::title`], which the OS window is created with.
    pub(crate) last_title: Option<String>,
}

/// The state for composing a window from the pools the primary binds to it.
///
/// That is how an Extended Window draws until a span reaches its own screen.
pub(crate) struct PoolCompose {
    /// Scratch that [`Terminal::project_pool`] composes one pool into before its
    /// rows are blitted into the screen's grid at the pool's window-relative
    /// region.
    scratch: Grid,
    /// Per-pool ease state for this window's pools, in ascending-id (z) order,
    /// so a scroll glides toward its target rather than jumping like the primary.
    pool_anims: BTreeMap<u32, PoolAnim>,
    /// Hash of where the last base compose put things: the pool set, their
    /// regions, and the window size. A move here changes which cells any pool
    /// covers at all, so the grid goes back to the window background and every
    /// row is suspect. `None` forces the first frame to compose.
    last_geometry: Option<u64>,
    /// Hash of what the last base compose held: each pool's content version and,
    /// for the ones no overlay covered, its scroll target. A move here leaves
    /// every rectangle where it was, so the compose overwrites in place and
    /// damages only the rows that came back different.
    ///
    /// A redraw where neither hash moved skips the recompose and reuses last
    /// frame's instances. The sub-cell glide overlay still animates.
    last_content: Option<u64>,
    /// Reused buffer for the window's pool snapshots, so a redraw allocates no
    /// fresh Vec to gather them.
    pool_scratch: Vec<PoolView>,
    /// Whether the window has drawn its own screen, which it does from the
    /// first span that reaches it.
    ///
    /// The frame that first does so repaints the whole grid, takes the clear
    /// and cursor colors from the window's terminal, and fits that terminal to
    /// the surface, so it is the one that sets this.
    streamed: bool,
}

impl PoolCompose {
    pub(crate) fn new() -> PoolCompose {
        PoolCompose {
            scratch: Grid::new(0, 0),
            pool_anims: BTreeMap::new(),
            last_geometry: None,
            last_content: None,
            pool_scratch: Vec::new(),
            streamed: false,
        }
    }
}

/// The renderer-construction inputs an aux window needs, read from [`App`]
/// alongside the live [`State`] so opening one mirrors the primary's setup in
/// [`App::resumed`].
struct AuxWindowConfig<'a> {
    proxy: &'a EventLoopProxy<PtyEvent>,
    theme: Theme,
    font_family: &'a [String],
    ligatures: bool,
    display_transfer: config::DisplayTransfer,
}

pub(crate) struct State {
    /// The primary window's screen, the one that shows the PTY's own terminal.
    pub(crate) primary: Screen,
    /// The GPU handles and font database the primary window's context was built
    /// on, for the aux windows to build on rather than each asking the driver
    /// and the font directories the same questions again.
    ///
    /// `None` until the primary context lands, which is before any aux window
    /// can be opened, since opening one is driven by the child over the window
    /// socket the primary serves.
    shared_gpu: Option<(SharedGpu, SharedFonts)>,
    /// The title last pushed to the primary's [`Screen::window`], so a repeated one
    /// costs no platform write. `None` until the first title lands, which leaves the
    /// window showing the title it was created with.
    pub(crate) last_title: Option<String>,
    /// Process-start instant, taken once when the first frame is presented to
    /// log the total cold-start time. `None` after that first frame.
    first_frame_start: Option<Instant>,
    /// The parsed screens of the primary and of each Extended Window, shared
    /// with the reader thread that advances them.
    ///
    /// The frame path reads each screen's terminal from here. The [`FairMutex`]
    /// lets the main thread lock it to project while the reader locks it to
    /// parse, neither starving the other under heavy output.
    pub(crate) streams: Arc<FairMutex<WindowStreams>>,
    /// Set by the reader when it parses output not yet redrawn, cleared when the
    /// main thread services a [`PtyEvent::Redraw`]. The reader sends a redraw
    /// wakeup only on the clean-to-dirty edge, so a flood of chunks coalesces
    /// into one wakeup per render cycle instead of one per chunk.
    pub(crate) dirty: Arc<AtomicBool>,
    /// The windows [`request_dirty_redraws`] last drained from
    /// [`Self::streams`], kept between drains so a drain allocates nothing.
    dirty_scratch: Vec<u32>,
    /// When the reader last set [`Self::dirty`] from clean, as nanoseconds
    /// since [`Self::ingest_epoch`]. Zero means no wakeup is outstanding.
    ///
    /// The frame that services the wakeup takes this and hands it to the
    /// profiler, which is what turns a per-frame cost into an answer to the
    /// question a terminal is judged on: how long a byte took to reach the
    /// screen. An [`Instant`] cannot cross the thread boundary in an atomic,
    /// hence the offset from a fixed base.
    ingest_at: Arc<AtomicU64>,
    /// The base [`Self::ingest_at`] counts from, taken before the reader
    /// starts so every stamp it writes is positive.
    ingest_epoch: Instant,
    /// Set by the reader while a DEC 2026 synchronized update is buffering in the
    /// parser, so [`App::about_to_wait`] arms a wait until the update's timeout
    /// and flushes it if no ESU arrives. Cleared once the update flushes.
    pub(crate) sync_pending: Arc<AtomicBool>,
    pub(crate) pty: Pty,
    /// The live font size in logical points, seeded from the config and stepped
    /// by the platform zoom combo. Drives the renderer's cell metrics on each
    /// change, scaled by the primary's [`Screen::scale_factor`].
    pub(crate) font_size: u32,
    /// The live font size in logical points for the terminal and agent panes a
    /// stoat child draws, seeded from the config and stepped with
    /// [`Self::font_size`], so the two sizes keep their spacing.
    pub(crate) terminal_font_size: u32,
    /// The most recent modifier state, tracked from `ModifiersChanged` so a key
    /// press can tell whether the platform zoom modifier is held.
    modifiers: ModifiersState,
    /// The physical keys whose press reached the child and whose release has
    /// not arrived.
    ///
    /// The kitty keyboard protocol reports a release only for a key whose press
    /// the child read. The zoom, chord, and clipboard arms and the macOS Cmd
    /// swallow keep some presses from the child, and the modifiers at the
    /// release do not show which. On macOS a Cmd release arrives with Cmd still
    /// held, though its press arrived without it.
    forwarded_presses: Vec<PhysicalKey>,
    /// Whether the child has claimed the platform zoom combo for its session, so
    /// each press is forwarded upstream instead of stepping the font size.
    ///
    /// False until a child asks for it, which is what leaves a plain shell child
    /// with instant native font zoom. A child that claims it and then wedges
    /// keeps the claim, since releasing on silence would make the combo flicker
    /// between meanings whenever the child was merely busy.
    pub(crate) zoom_capture: bool,
    /// Whether the claiming program asked for the press down the PTY rather
    /// than over the window socket.
    ///
    /// Meaningless while [`Self::zoom_capture`] is clear, since the two arrive
    /// together and a release names no delivery.
    pub(crate) zoom_inband: bool,
    /// The last app-wide focus state reported to the child (true when the
    /// primary or any aux window is focused). A DECSET 1004 report fires only
    /// when this flips, so a switch between stoatty windows sends nothing while
    /// a click to a foreign app reports the app lost focus.
    app_focused: bool,
    /// Instant of the last bell that rang, so a burst of BELs from a catted
    /// binary makes one beep and attention request rather than a storm. `None`
    /// until the first bell.
    last_bell: Option<Instant>,
    /// Instant and content digest of the last desktop notification shown, so a
    /// program writing one per tick forks a helper process at a human rate
    /// rather than at its own. `None` until the first notification.
    last_notification: Option<(Instant, u64)>,
    /// Cursor motion style, copied from [`App`] at construction. Selects which
    /// animation [`Self::step_cursor`] advances each frame.
    cursor_animation: CursorAnimation,
    /// Live Extended Windows, each hosting a detached pane's window-bound pools.
    /// Empty until a [`TermEvent::WindowOpen`] opens the first one.
    pub(crate) extended: Vec<ExtendedWindow>,
    /// Whether a refused `window_open` has already been reported.
    ///
    /// One line per session rather than per frame, since the writer that sends
    /// a refused open is the one liable to send thousands, and a log entry each
    /// would be its own way to bring the session down.
    warned_window_open_refused: bool,
    /// The bound window-event socket file. Held for the life of the window
    /// state, because its drop removes the file. `None` when the bind failed.
    _window_socket: Option<WindowSocket>,
    /// Channel to the thread serving the window-event socket, carrying encoded
    /// [`WindowIpcEvent`] lines to forward to the connected child. `None` when
    /// the socket could not be bound, in which case aux windows still render but
    /// report nothing upstream.
    window_event_tx: Option<Sender<String>>,
    /// Whether a child is connected to the window-event socket and reading it.
    ///
    /// A zoom press is only forwarded when one is. The socket being bound says
    /// nothing about that. Over ssh the child never sees the path at all, and a
    /// child that exits leaves the socket bound behind it. Either way the press
    /// would queue for a reader that is not there, so the combo goes back to
    /// stepping the font.
    window_client_connected: Arc<AtomicBool>,
    /// The OS clipboard handle, opened lazily on the first copy and kept alive
    /// so selection ownership persists between copies. `None` until the first
    /// copy, and reset to `None` after a failed copy so the next one reopens
    /// it.
    ///
    /// On Linux it serves the Wayland data-control protocol when
    /// `WAYLAND_DISPLAY` is set, and X11 otherwise or when the compositor does
    /// not offer the protocol. The choice decides which clipboard a copy lands
    /// on, since Xwayland keeps one of its own that a compositor need not sync
    /// with the Wayland one.
    clipboard: Option<arboard::Clipboard>,
    /// Whether the perf HUD overlay is shown, toggled by the platform modifier
    /// plus Shift+P. Drives both the HUD composite and the redraw keep-alive.
    #[cfg(feature = "perf")]
    show_perf_hud: bool,
}

impl State {
    /// The window state a launch starts from, over the primary screen,
    /// terminal, and child it built.
    ///
    /// Every field the arguments do not name starts at rest, with no input
    /// held, no animation in flight, no aux window, and focus on the window.
    /// A window launch and a driver with no event loop both start here, so a
    /// fresh session holds the same state on both paths. `start` is the
    /// process-start instant the first frame logs its cold-start time from.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        primary: Screen,
        streams: Arc<FairMutex<WindowStreams>>,
        pty: Pty,
        dirty: Arc<AtomicBool>,
        sync_pending: Arc<AtomicBool>,
        ingest_at: Arc<AtomicU64>,
        ingest_epoch: Instant,
        window_socket: Option<WindowSocket>,
        window_event_tx: Option<Sender<String>>,
        window_client_connected: Arc<AtomicBool>,
        font_size: u32,
        terminal_font_size: u32,
        cursor_animation: CursorAnimation,
        start: Instant,
    ) -> State {
        State {
            shared_gpu: Some((primary.gpu.shared(), primary.gpu.fonts())),
            primary,
            last_title: None,
            first_frame_start: Some(start),
            streams,
            dirty,
            dirty_scratch: Vec::new(),
            ingest_at,
            ingest_epoch,
            sync_pending,
            pty,
            font_size,
            terminal_font_size,
            modifiers: ModifiersState::empty(),
            forwarded_presses: Vec::new(),
            zoom_capture: false,
            zoom_inband: false,
            app_focused: true,
            last_bell: None,
            last_notification: None,
            cursor_animation,
            extended: Vec::new(),
            warned_window_open_refused: false,
            _window_socket: window_socket,
            window_event_tx,
            window_client_connected,
            clipboard: None,
            #[cfg(feature = "perf")]
            show_perf_hud: false,
        }
    }
}

/// A window, reduced to what the frame loop asks of it.
///
/// A launch hands a winit [`Window`] in. A driver with no display server
/// implements this over no window at all, so a frame requests redraws and sets
/// titles the same way on both paths. That host counts focus requests in place
/// of raising anything.
pub(crate) trait Host {
    fn request_redraw(&self);

    fn set_title(&self, title: &str);

    /// Ask for the user's attention with `request`, or clear a pending request
    /// with `None`.
    fn request_user_attention(&self, request: Option<UserAttentionType>);

    /// Ask the OS to raise this window and give it input focus.
    ///
    /// A compositor may refuse, as Wayland does without an activation token.
    fn focus(&self);

    /// Whether this window holds the OS's input focus.
    ///
    /// A host with no window holds none.
    fn has_focus(&self) -> bool;

    /// The drawable's (width, height) in physical pixels.
    fn inner_size(&self) -> (u32, u32);

    /// The OS window behind this host, or `None` for a host with no window,
    /// which no window event names.
    fn window_id(&self) -> Option<WindowId>;
}

impl Host for Window {
    fn request_redraw(&self) {
        Window::request_redraw(self);
    }

    fn set_title(&self, title: &str) {
        Window::set_title(self, title);
    }

    fn request_user_attention(&self, request: Option<UserAttentionType>) {
        Window::request_user_attention(self, request);
    }

    fn focus(&self) {
        Window::focus_window(self);
    }

    fn has_focus(&self) -> bool {
        Window::has_focus(self)
    }

    fn inner_size(&self) -> (u32, u32) {
        let size = Window::inner_size(self);
        (size.width, size.height)
    }

    fn window_id(&self) -> Option<WindowId> {
        Some(self.id())
    }
}

impl ApplicationHandler<PtyEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.state.is_some() {
            return;
        }

        // Take the font enumeration started before the config read, which has
        // been running on a background thread through the config, the event
        // loop, and the window build. A second resume finds it already taken
        // and starts a fresh scan rather than panicking.
        let font_load = self.font_load.take().unwrap_or_else(FontLoad::spawn);

        // A window has no scale until it exists, so the build takes the primary
        // monitor's. Wayland names no primary monitor.
        let guessed_scale = event_loop
            .primary_monitor()
            .map_or(1.0, |monitor| monitor.scale_factor());
        let mut attributes = with_app_name(Window::default_attributes().with_title(DEFAULT_TITLE));
        if let Some([cols, rows]) = self.size {
            attributes = attributes.with_inner_size(grid_window_size(
                cols,
                rows,
                self.font_size,
                guessed_scale,
            ));
        }
        if self.maximized {
            attributes = attributes.with_maximized(true);
        }
        let t_window = Instant::now();
        let window = Arc::new(event_loop.create_window(attributes).expect("create window"));
        let window_time = t_window.elapsed();

        // A window that opened at another scale than the guess asks again for
        // the size that holds the grid. A platform that applies the size at once
        // answers it, and the others report it later as a resize. A maximized
        // window asks for nothing, because on some platforms the request
        // un-maximizes it. A compositor that sends the scale only after the
        // window maps keeps the guessed size.
        let scale_factor = window.scale_factor();
        let size = match self.size {
            Some([cols, rows]) if !self.maximized && scale_factor != guessed_scale => window
                .request_inner_size(grid_window_size(cols, rows, self.font_size, scale_factor))
                .unwrap_or_else(|| window.inner_size()),
            _ => window.inner_size(),
        };

        let monitor = window.current_monitor();
        tracing::info!(
            monitor = ?monitor.as_ref().and_then(|m| m.name()),
            monitor_size = ?monitor.as_ref().map(|m| m.size()),
            refresh_mhz = ?monitor.as_ref().and_then(|m| m.refresh_rate_millihertz()),
            scale_factor,
            window_size = ?size,
            "display",
        );

        // The grid the surface will hold, resolved before the GPU exists so the
        // child can start while adapter, device, and pipelines are still coming
        // up. The cell rectangle depends on the font size and the scale factor
        // alone, so this is the answer `gpu.grid_size()` gives later rather than
        // a guess at it, and both go through one function to keep it that way.
        let (spawn_rows, spawn_cols) = render::grid_size(
            size.width.max(1),
            size.height.max(1),
            self.font_size,
            scale_factor as f32,
        );
        let mut terminal = Terminal::new(spawn_rows, spawn_cols, self.theme);
        update_cell_pixels(
            &mut terminal,
            self.font_size,
            self.terminal_font_size,
            scale_factor as f32,
        );
        sync_row_anchor(
            &mut terminal,
            render::grid_layout(
                size.width.max(1),
                size.height.max(1),
                self.font_size,
                scale_factor as f32,
            ),
        );
        if let Some(ident) = stoat_log::ident::get() {
            terminal.set_ident(stoatty_protocol::command::IdentReply {
                pid: std::process::id(),
                log_id: ident.id.to_string(),
                hostname: stoat_log::ident::hostname(),
                version: crate::cli::VERSION_INFO.to_string(),
                protocol: stoatty_protocol::PROTOCOL_VERSION,
                scale: 0,
            });
        }
        let streams = Arc::new(FairMutex::new(WindowStreams::new(
            terminal,
            self.theme,
            MAX_EXTENDED_WINDOWS,
        )));
        let dirty = Arc::new(AtomicBool::new(false));
        let sync_pending = Arc::new(AtomicBool::new(false));
        let ingest_at = Arc::new(AtomicU64::new(0));
        let ingest_epoch = Instant::now();

        // Bind the socket aux windows report focus, resize, and close over, and
        // export its path so the child editor can connect. A bind failure is
        // non-fatal. Aux windows still render, they just report nothing upstream.
        let (window_socket, window_event_tx, window_client_connected) = open_window_event_socket();

        let (pixel_width, pixel_height) =
            grid_pixels(self.font_size, scale_factor as f32, spawn_rows, spawn_cols);
        let t_pty = Instant::now();
        let pty = Pty::spawn(
            &self.program,
            &self.args,
            self.working_directory.as_deref(),
            self.stoat_dir.as_deref(),
            stoat_log::ident::get().map(|i| i.id.as_str()),
            window_socket
                .as_ref()
                .and_then(|socket| socket.path.to_str()),
            &self.theme_name,
            spawn_rows as u16,
            spawn_cols as u16,
            pixel_width,
            pixel_height,
            &[],
            pty_sink(
                {
                    let proxy = self.proxy.clone();
                    move |event| {
                        let _ = proxy.send_event(event);
                    }
                },
                streams.clone(),
                dirty.clone(),
                sync_pending.clone(),
                ingest_at.clone(),
                ingest_epoch,
            ),
            {
                let proxy = self.proxy.clone();
                move || {
                    let _ = proxy.send_event(PtyEvent::Exited {
                        last_output: String::new(),
                    });
                }
            },
        )
        .expect("spawn shell over pty");
        let pty_time = t_pty.elapsed();

        let t_gpu = Instant::now();
        let mut gpu = GpuContext::new(
            window.clone(),
            size.width.max(1),
            size.height.max(1),
            font_load,
            FontConfig {
                size: self.font_size,
                scale_factor: scale_factor as f32,
                family: &self.font_family,
                ligatures: self.ligatures,
            },
            self.theme.background,
            self.theme.cursor,
        );
        gpu.set_display_transfer(self.display_transfer.into());
        let gpu_time = t_gpu.elapsed();

        // The surface a platform grants can differ from the size asked for, and
        // the child is already running against the size that was. A startup
        // SIGWINCH is routine for a child, so correcting here costs less than
        // waiting for the GPU to answer first.
        let (rows, cols) = gpu.grid_size();
        let grid = Grid::new(rows, cols);
        if (rows, cols) != (spawn_rows, spawn_cols) {
            let (pixel_width, pixel_height) =
                grid_pixels(self.font_size, scale_factor as f32, rows, cols);
            streams.lock().primary.resize(rows, cols);
            let _ = pty.resize(rows as u16, cols as u16, pixel_width, pixel_height);
            tracing::info!(
                spawned = ?(spawn_rows, spawn_cols),
                surface = ?(rows, cols),
                "the surface differed from the pre-GPU grid",
            );
        }

        tracing::info!(
            window = ?window_time,
            pty = ?pty_time,
            gpu = ?gpu_time,
            "window, pty, and gpu ready",
        );

        // The scan the context did not wait for, joined off the startup path so
        // the first frames are already on screen when it lands.
        if let Some(pending) = gpu.pending_fonts() {
            let proxy = self.proxy.clone();
            std::thread::spawn(move || {
                let _ = proxy.send_event(PtyEvent::FontsScanned(Box::new(pending.join())));
            });
        }

        window.request_redraw();
        let state = State::new(
            Screen::new(PRIMARY_WINDOW, window, gpu, grid, scale_factor),
            streams,
            pty,
            dirty,
            sync_pending,
            ingest_at,
            ingest_epoch,
            window_socket,
            window_event_tx,
            window_client_connected,
            self.font_size,
            self.terminal_font_size,
            self.cursor_animation,
            self.start,
        );
        self.state = Some(state);

        // Whatever the child said while the GPU was coming up. Replaying it
        // through the same arm that would have taken it live keeps one handling
        // of each event kind.
        for event in mem::take(&mut self.pending_events) {
            self.user_event(event_loop, event);
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: PtyEvent) {
        // Ahead of the state guard, so a signal that arrives before the window
        // exists still closes.
        if let PtyEvent::TerminationSignal(signal) = event {
            tracing::info!(signal, "closing on a termination signal");
            event_loop.exit();
            return;
        }
        let Some(state) = self.state.as_mut() else {
            self.pending_events.push(event);
            return;
        };

        match event {
            PtyEvent::Redraw => {
                // Clear before requesting so a chunk parsed during this cycle
                // re-arms the next wakeup; the redraw projects the latest state.
                state.dirty.store(false, Ordering::Relaxed);
                request_dirty_redraws(state);
            },
            PtyEvent::Term(mut events) => {
                // The reload runs before the rest, so an aux window opened in
                // the same batch is built against the new config rather than
                // the one being replaced.
                if events.contains(&TermEvent::ConfigReload) {
                    events.retain(|event| *event != TermEvent::ConfigReload);
                    apply_config_reload(
                        state,
                        &mut self.theme,
                        &mut self.theme_name,
                        &mut self.font_family,
                        &mut self.ligatures,
                        &mut self.cursor_animation,
                        &mut self.display_transfer,
                    );
                }
                handle_term_events(
                    state,
                    event_loop,
                    &AuxWindowConfig {
                        proxy: &self.proxy,
                        theme: self.theme,
                        font_family: &self.font_family,
                        ligatures: self.ligatures,
                        display_transfer: self.display_transfer,
                    },
                    events,
                );
            },
            PtyEvent::AuxGpuReady { window, gpu } => {
                if let Some(aux) = state.extended.iter_mut().find(|aux| aux.id == window) {
                    let mut gpu = *gpu;
                    if let Some(scanned) = self.scanned_fonts.as_deref() {
                        gpu.merge_fonts(scanned.clone());
                    }
                    install_window_screen(
                        aux,
                        gpu,
                        &state.streams,
                        state.font_size,
                        state.terminal_font_size,
                        state.primary.scale_factor,
                    );
                }
            },
            PtyEvent::FontsScanned(scanned) => {
                state.primary.gpu.merge_fonts((*scanned).clone());

                // A cell that shaped to tofu is not damaged, so only a whole
                // repaint reaches it.
                state.primary.force_full.force();
                state.primary.window.request_redraw();

                for aux in state.extended.iter_mut() {
                    if let Some(screen) = aux.screen.as_mut() {
                        screen.gpu.merge_fonts((*scanned).clone());
                        screen.force_full.force();
                    }
                    aux.window.request_redraw();
                }

                // A window opened from here builds its own font system, and the
                // shared copy is what it builds from.
                if let Some((_, fonts)) = state.shared_gpu.as_mut() {
                    *fonts = state.primary.gpu.fonts();
                }
                self.scanned_fonts = Some(scanned);
            },
            PtyEvent::Exited { last_output } => {
                let status = state.pty.exit_status(Duration::from_millis(500));
                if status.as_ref().is_none_or(|status| !status.success()) {
                    let exit_code = status.as_ref().map(|status| status.exit_code());
                    let signal = status.as_ref().and_then(|status| status.signal());
                    if last_output.is_empty() {
                        tracing::warn!(?exit_code, ?signal, "child exited with error");
                    } else {
                        tracing::warn!(?exit_code, ?signal, %last_output, "child exited with error");
                    }
                } else {
                    tracing::info!("child exited cleanly");
                }
                event_loop.exit();
            },
            PtyEvent::TerminationSignal(_) => unreachable!("taken ahead of the state guard"),
        }
    }

    /// Drive the DEC 2026 synchronized-update timeout.
    ///
    /// While an update buffers in the parser, wait until its deadline and then
    /// flush it, so a missing or slow ESU cannot freeze the screen; the redraw
    /// the flush warrants is requested here. With no update pending the loop waits
    /// idle for the next event. The chunk that opens an update always warrants a
    /// redraw (its BSU bytes reach the screen ahead of the buffer), so the reader
    /// always wakes the main thread once to arm this.
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let Some(state) = self.state.as_mut() else {
            return;
        };

        // Reconcile app-wide focus after the current event batch, so a switch
        // between stoatty windows (one focus-out plus one focus-in) settles to
        // no net report while a click to a foreign app reports the app unfocused.
        reconcile_app_focus(state);
        apply_pending_resizes(state);

        request_due_screen_frames(state, Instant::now());

        if !state.sync_pending.load(Ordering::Relaxed) {
            wait_until(event_loop, earliest_screen_wake(state));
            return;
        }

        let (deadline, events) = flush_due_sync_update(state);
        if !events.is_empty() {
            handle_term_events(
                state,
                event_loop,
                &AuxWindowConfig {
                    proxy: &self.proxy,
                    theme: self.theme,
                    font_family: &self.font_family,
                    ligatures: self.ligatures,
                    display_transfer: self.display_transfer,
                },
                events,
            );
        }

        if deadline.is_none() {
            state.sync_pending.store(false, Ordering::Relaxed);
        }
        wait_until(event_loop, earliest(deadline, earliest_screen_wake(state)));
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(state) = self.state.as_mut() else {
            return;
        };

        // Aux windows are second render targets for detached panes. Their
        // lifecycle and pointer events are handled here and consumed, the
        // pointer ones translated to window-relative cells and reported over the
        // socket so they never reach the primary arms with aux coordinates.
        // Keyboard and modifier events fall through to the primary handling
        // below so an aux keypress drives the one PTY like a primary keypress.
        let primary = state.primary.window.window_id() == Some(id);
        let keyboard = matches!(
            event,
            WindowEvent::KeyboardInput { .. } | WindowEvent::ModifiersChanged(_)
        );
        if !primary && !keyboard {
            let Some(window) = state
                .extended
                .iter()
                .find(|aux| aux.window.window_id() == Some(id))
                .map(|aux| aux.id)
            else {
                return;
            };
            match &event {
                WindowEvent::RedrawRequested => extended_redraw(state, window),
                WindowEvent::Resized(size) => {
                    extended_resized(state, window, size.width, size.height)
                },
                WindowEvent::Focused(gained) => extended_focused(state, window, *gained),
                WindowEvent::Occluded(hidden) => extended_occluded(state, window, *hidden),
                WindowEvent::CloseRequested => extended_close_requested(state, window),
                WindowEvent::CursorMoved { position, .. } => {
                    extended_pointer_moved(state, window, position.x, position.y)
                },
                WindowEvent::MouseInput {
                    state: element_state,
                    button,
                    ..
                } => extended_button(
                    state,
                    window,
                    *button,
                    *element_state == ElementState::Pressed,
                ),
                WindowEvent::MouseWheel { delta, .. } => extended_wheel(state, window, *delta),
                WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                    extended_scale_changed(state, window, *scale_factor)
                },
                _ => {},
            }
            return;
        }

        match event {
            WindowEvent::CloseRequested => {
                tracing::info!("window close requested");
                event_loop.exit();
            },
            WindowEvent::Focused(gained) => {
                state.primary.focused = gained;
                tracing::debug!(gained, "window focus");
                state.primary.gpu.set_cursor_fill(if gained {
                    CursorFill::Solid
                } else {
                    CursorFill::Hollow
                });
                // An idle window draws no frame until something asks for one, so
                // the new fill paints only on request.
                state.primary.window.request_redraw();
                // The app-wide DECSET 1004 report is reconciled in about_to_wait
                // so a switch between stoatty windows nets no report.
                if gained {
                    let window = state.primary.id;
                    send_window_event(state, WindowIpcEvent::Focused { window });
                    // Regaining focus clears any pending attention request, e.g.
                    // a dock bounce a bell raised while the window was in back.
                    state.primary.window.request_user_attention(None);
                } else if let Some(button) = state.primary.held_side_button.take()
                    && let Some(event) = side_button_event(
                        state.primary.id,
                        button,
                        false,
                        state.primary.pointer_cell,
                        modifier_bits(state.modifiers),
                    )
                {
                    send_window_event(state, event);
                }
            },
            WindowEvent::Occluded(hidden) => {
                if state.primary.visibility.set_occluded(hidden) {
                    // The ease step is the gap since the last frame, and the gap
                    // across a hiding is not one anyone watched, so the resumed
                    // frame starts its clock fresh. A mark restarts for the same
                    // reason: half a stroke drawn behind another window is not
                    // half a stroke anyone saw.
                    state.primary.last_redraw = None;
                    state.primary.sketch_clocks = SketchClocks::default();
                    state.primary.sketch_wake = None;
                    state.primary.window.request_redraw();
                }
            },
            WindowEvent::Resized(size) => {
                state.primary.pending_resize.record(size.width, size.height);
                state.primary.window.request_redraw();
            },
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                tracing::info!(scale_factor, "scale factor changed");
                apply_scale_change(
                    &mut state.primary,
                    &state.streams,
                    scale_factor,
                    state.font_size,
                    state.terminal_font_size,
                );
            },
            WindowEvent::RedrawRequested => redraw(state, PRIMARY_WINDOW),
            WindowEvent::ModifiersChanged(modifiers) => {
                state.modifiers = modifiers.state();
            },
            WindowEvent::KeyboardInput { event, .. } => {
                // The arms below act on presses, so a release of a zoom, chord,
                // or clipboard key steps or pastes nothing.
                if event.state == ElementState::Released {
                    send_key(state, &event, KeyEventKind::Release);
                    return;
                }

                let platform_mod_held = if cfg!(target_os = "macos") {
                    state.modifiers.super_key()
                } else {
                    state.modifiers.control_key()
                };

                // Read where both the zoom and the chord below reach for it, so
                // one press cannot be routed two ways within a frame.
                let route = || {
                    zoom_route(
                        state.zoom_capture,
                        state.zoom_inband,
                        state.window_client_connected.load(Ordering::Relaxed),
                    )
                };

                // Font zoom resizes the primary surface, so it stays a primary
                // control. Per-window font zoom is out of scope, so an aux zoom
                // combo falls through and reaches the PTY as a plain keystroke.
                if primary && let Some(delta) = font_step(platform_mod_held, &event.logical_key) {
                    match route() {
                        // Written straight rather than through the keystroke
                        // path, which clears the selection and jumps to the live
                        // bottom. The other two routes do neither, and one press
                        // should not move the viewport depending on which
                        // delivery the child asked for.
                        ZoomRoute::Inband => {
                            let _ = state.pty.write(zoom_csi_u(delta));
                        },
                        ZoomRoute::Socket => {
                            send_window_event(state, WindowIpcEvent::Zoom { window: 0, delta })
                        },
                        ZoomRoute::FontStep => apply_font_step(state, delta),
                    }
                    return;
                }

                // A digit chord means something to the program rather than to
                // the terminal, so it follows whichever delivery the child
                // claimed, exactly as the zoom press above does. Without a
                // claim it falls through to encode_key, which sends the digit's
                // own CSI-u bytes.
                if primary && let Some(ch) = chord_char(platform_mod_held, &event.logical_key) {
                    match route() {
                        ZoomRoute::Inband => {
                            let _ = state.pty.write(&chord_csi_u(ch));
                            return;
                        },
                        ZoomRoute::Socket => {
                            send_window_event(state, WindowIpcEvent::Chord { window: 0, ch });
                            return;
                        },
                        ZoomRoute::FontStep => {},
                    }
                }

                #[cfg(feature = "perf")]
                if primary
                    && platform_mod_held
                    && state.modifiers.shift_key()
                    && matches!(&event.logical_key, Key::Character(c) if c.eq_ignore_ascii_case("p"))
                {
                    state.show_perf_hud = !state.show_perf_hud;
                    state.primary.gpu.set_perf_hud(state.show_perf_hud);
                    state.primary.window.request_redraw();
                    return;
                }

                // The clipboard combo is super on macOS, ctrl+shift elsewhere,
                // shared by copy (c) and paste (v).
                let clip_combo = if cfg!(target_os = "macos") {
                    state.modifiers.super_key()
                } else {
                    state.modifiers.control_key() && state.modifiers.shift_key()
                };
                let is_paste_key = matches!(
                    &event.logical_key,
                    Key::Character(c) if c.eq_ignore_ascii_case("v")
                );
                if clip_combo && is_paste_key {
                    // A failed read leaves the handle cached, unlike a failed
                    // write. X11 reports an error for a clipboard that is empty
                    // or holds something other than text, which says nothing
                    // about the handle, and reopening per paste from an empty
                    // clipboard is the cost this avoids.
                    let pasted = clipboard_handle(state).and_then(|cb| cb.get_text().ok());

                    // Consume the combo whether or not the clipboard read
                    // succeeds, so encode_key never sends a stray "v".
                    if let Some(text) = pasted {
                        Input {
                            streams: &state.streams,
                            pty: &mut state.pty,
                        }
                        .paste(&text);
                    }
                    return;
                }

                let is_copy_key = matches!(
                    &event.logical_key,
                    Key::Character(c) if c.eq_ignore_ascii_case("c")
                );
                if clip_combo && is_copy_key {
                    // Re-copy the live selection, keeping it highlighted. An empty
                    // selection falls through so a bare Ctrl-C still SIGINTs.
                    if let Some(text) = selection_copy_text(&state.streams) {
                        copy_to_clipboard(state, text);
                        return;
                    }
                }

                // A Cmd-combo stoatty did not handle above (copy on an empty
                // selection, or any other Cmd-key) must not reach encode_key as a
                // bare character on macOS, matching Terminal.app and iTerm2.
                if swallow_super_combo(state.modifiers) {
                    return;
                }

                let kind = if event.repeat {
                    KeyEventKind::Repeat
                } else {
                    KeyEventKind::Press
                };
                send_key(state, &event, kind);
            },
            WindowEvent::MouseWheel { delta, .. } => {
                let cell_height =
                    render::cell_size(state.font_size, state.primary.scale_factor as f32)[1] as f64;

                // A program that holds the zoom claim and reads the socket
                // takes travel rather than notches, so a trackpad's fraction
                // reaches it whole instead of being rounded away by the wheel
                // protocol. The pixel accumulator is left untouched, since the
                // fallback below still needs its remainder.
                if wheel_upstream(
                    state.zoom_capture,
                    state.window_client_connected.load(Ordering::Relaxed),
                    mouse_reporting(state),
                ) {
                    let (col, row) = state.primary.pointer_cell;
                    send_window_event(
                        state,
                        WindowIpcEvent::Wheel {
                            window: state.primary.id,
                            col: col as u16,
                            row: row as u16,
                            mods: modifier_bits(state.modifiers),
                            // Positive travel is up into history here and down
                            // the document on the wire.
                            lines: -wheel_travel(delta, cell_height) as f32,
                        },
                    );
                    return;
                }

                let lines = wheel_lines(delta, &mut state.primary.wheel_pixels, cell_height);
                if lines != 0 {
                    let moved = Input {
                        streams: &state.streams,
                        pty: &mut state.pty,
                    }
                    .wheel(
                        lines,
                        state.primary.pointer_cell,
                        state.modifiers.shift_key(),
                        sgr_modifier_bits(state.modifiers),
                    );

                    // A notch the scrollback took is one this window has to
                    // repaint for. One the shell took redraws on its answer.
                    if let Some(moved) = moved {
                        state.primary.scrollback_target += moved as f32;
                        state.primary.window.request_redraw();
                    }
                }
            },
            WindowEvent::CursorMoved { position, .. } => {
                let cell_size =
                    render::cell_size(state.font_size, state.primary.scale_factor as f32);
                let layout = state.primary.gpu.grid_layout();
                let previous = state.primary.pointer_cell;
                let previous_side = state.primary.pointer_side_right;
                state.primary.pointer_cell = risen_cell_at(
                    position.x,
                    position.y,
                    cell_size,
                    layout,
                    &state.primary.grid,
                    state.primary.scale_factor as f32,
                );
                state.primary.pointer_pixels = (position.x, position.y);
                state.primary.pointer_side_right = position.x
                    - state.primary.pointer_cell.0 as f64 * cell_size[0] as f64
                    > cell_size[0] as f64 / 2.0;

                // A native grid selection extends as the pointer crosses a cell
                // or cell-half boundary, and owns the pointer until release.
                if state.primary.native_drag {
                    if state.primary.pointer_cell != previous
                        || state.primary.pointer_side_right != previous_side
                    {
                        let (col, row) = state.primary.pointer_cell;
                        state.streams.lock().primary.update_selection(
                            row,
                            col,
                            state.primary.pointer_side_right,
                        );
                        state.primary.window.request_redraw();
                    }
                    return;
                }

                // A gesture pressed in a terminal pool reports the pool's cell,
                // which moves inside one grid cell, so it goes ahead of the
                // crossing gate below. A pool that reports pixels keeps to the
                // crossings, as pool_drag_reports rules.
                if state.primary.pool_gesture.is_some() {
                    let crossed = state.primary.pointer_cell != previous;
                    if let Some(event) = pool_drag(
                        &mut state.primary,
                        PRIMARY_WINDOW,
                        state.font_size,
                        state.terminal_font_size,
                        crossed,
                        modifier_bits(state.modifiers),
                    ) {
                        send_window_event(state, event);
                    }
                    return;
                }

                if state.primary.pointer_cell == previous {
                    return;
                }

                Input {
                    streams: &state.streams,
                    pty: &mut state.pty,
                }
                .motion(
                    state.primary.pointer_cell,
                    state.primary.pressed_button,
                    sgr_modifier_bits(state.modifiers),
                );
            },
            WindowEvent::MouseInput {
                state: element_state,
                button,
                ..
            } => {
                // The side buttons ride the window socket rather than the pty.
                // Their xterm encoding sets the 128 bit, which the child's
                // parser rejects outright, so no in-band report could reach it.
                if matches!(button, MouseButton::Back | MouseButton::Forward) {
                    let pressed = element_state == ElementState::Pressed;
                    if let Some(event) = side_button_event(
                        state.primary.id,
                        button,
                        pressed,
                        state.primary.pointer_cell,
                        modifier_bits(state.modifiers),
                    ) {
                        send_window_event(state, event);
                    }
                    state.primary.held_side_button = pressed.then_some(button);
                    return;
                }

                let code = match button {
                    MouseButton::Left => 0,
                    MouseButton::Middle => 1,
                    MouseButton::Right => 2,
                    _ => return,
                };
                let pressed = element_state == ElementState::Pressed;
                state.primary.pressed_button = pressed.then_some(code);
                let sgr = {
                    let terminal = &state.streams.lock().primary;
                    terminal.mouse_mode() && terminal.sgr_mouse()
                };

                // A release ends a gesture pressed in a terminal pool or a
                // pixel pool on the window socket, whatever the modifiers. It
                // goes ahead of the native selection, which takes a release with
                // shift held.
                if !pressed
                    && let Some(event) = pool_release(
                        &mut state.primary,
                        PRIMARY_WINDOW,
                        state.font_size,
                        state.terminal_font_size,
                        button,
                        modifier_bits(state.modifiers),
                    )
                {
                    send_window_event(state, event);
                    return;
                }

                // The left button drives a native grid selection when the child
                // is not SGR-reporting, or always on shift (the escape from a
                // mouse-capturing app). Otherwise the press is reported below.
                if code == 0 && (!sgr || state.modifiers.shift_key()) {
                    let (col, row) = state.primary.pointer_cell;
                    if pressed {
                        state.streams.lock().primary.start_selection(
                            row,
                            col,
                            state.primary.pointer_side_right,
                        );
                        state.primary.native_drag = true;
                    } else if state.primary.native_drag {
                        state.primary.native_drag = false;
                        // Copy on release but keep the selection highlighted, so
                        // Cmd-C can re-copy and the highlight does not flash away.
                        // It is cleared on supersession by a new drag, typing, or
                        // a paste.
                        if let Some(text) = selection_copy_text(&state.streams) {
                            copy_to_clipboard(state, text);
                        }
                    }
                    state.primary.window.request_redraw();
                    return;
                }

                // A press in a terminal pool names the pool's own cell, and one
                // in a pool that asked for pixels names the pointer's pixel,
                // which only this side knows, so the gesture rides the window
                // socket in place of an SGR report until its release.
                if sgr
                    && pressed
                    && let Some(event) = pool_press(
                        &mut state.primary,
                        PRIMARY_WINDOW,
                        state.font_size,
                        state.terminal_font_size,
                        button,
                        modifier_bits(state.modifiers),
                    )
                {
                    send_window_event(state, event);
                    return;
                }

                if sgr {
                    let (col, row) = state.primary.pointer_cell;
                    let mods = sgr_modifier_bits(state.modifiers);
                    let _ = state
                        .pty
                        .write(&sgr_button_bytes(code, pressed, col, row, mods));
                }
            },
            _ => {},
        }
    }
}

/// Ask for one frame of each screen in `state` whose popover dwell or stroke
/// delay has run out by `at`.
///
/// See also:
/// - [`earliest_screen_wake`] for the instant the loop sleeps until.
pub(crate) fn request_due_screen_frames(state: &mut State, at: Instant) {
    request_due_frames(&mut state.primary, at);
    for screen in state
        .extended
        .iter_mut()
        .filter_map(|aux| aux.screen.as_mut())
    {
        request_due_frames(screen, at);
    }
}

/// The earliest instant a screen in `state` needs a frame that no ease asks
/// for, or `None` when every screen waits on nothing.
pub(crate) fn earliest_screen_wake(state: &State) -> Option<Instant> {
    state
        .extended
        .iter()
        .filter_map(|aux| aux.screen.as_ref())
        .map(next_screen_wake)
        .fold(next_screen_wake(&state.primary), earliest)
}

/// Ask for one frame of `screen` when a popover's dwell or a stroke's delay has
/// run out by `at`, and clear each wake that ran out.
///
/// The loop sleeps until [`next_screen_wake`] for these, and nothing else asks
/// for the frame they need.
fn request_due_frames(screen: &mut Screen, at: Instant) {
    // The loop woke for this and nothing else will ask: the keep-alive
    // requests a frame while something is easing, and a popover resting at
    // an end is not.
    let popover_due = screen.popover_wake.is_some_and(|wake| wake <= at);
    if popover_due {
        screen.popover_wake = None;
    }

    // Same story for a stroke waiting out its delay. It is not animating
    // yet, so nothing else brings the loop back to start it.
    let sketch_due = screen.sketch_wake.is_some_and(|wake| wake <= at);
    if sketch_due {
        screen.sketch_wake = None;
    }

    if popover_due || sketch_due {
        screen.window.request_redraw();
    }
}

/// The earliest instant `screen` needs a frame that no ease asks for, or `None`
/// when it waits on nothing.
///
/// See also:
/// - [`request_due_frames`] to ask for that frame once the instant passes.
fn next_screen_wake(screen: &Screen) -> Option<Instant> {
    earliest(screen.popover_wake, screen.sketch_wake)
}

/// The OS asked the Extended Window that carries `window` for a frame.
pub(crate) fn extended_redraw(state: &mut State, window: u32) {
    // A window draws its own screen from its first span on. Until then it
    // shows the pools the primary binds to it.
    if state.streams.lock().has_stream(window) {
        if let Some(aux) = state.extended.iter_mut().find(|aux| aux.id == window)
            && !aux.pools.streamed
            && let Some(screen) = aux.screen.as_mut()
        {
            // The grid still holds the pool compose, the clear and cursor
            // colors are the primary terminal's, and the window's terminal
            // still has the grid its open frame gave rather than the surface's.
            aux.pools.streamed = true;
            screen.force_full.force();
            screen.last_clear_bg = None;
            let (width, height) = aux.window.inner_size();
            screen.pending_resize.record(width, height);
        }
        redraw(state, window);
        return;
    }

    let mut report = None;
    if let Some(aux) = state.extended.iter_mut().find(|aux| aux.id == window)
        && let Some(screen) = aux.screen.as_mut()
    {
        if !screen.visibility.admit() {
            return;
        }

        // Same ordering as the primary window's frame: the redraw a resize
        // asked for arrives before the batch ends, so it fits itself first.
        report = fit_aux(screen)
            .map(|(cols, rows)| (cols, rows, state.font_size, screen.scale_factor as f32));

        let now = Instant::now();
        let dt = screen
            .last_redraw
            .map(|prev| now.duration_since(prev).min(MAX_EASE_DT))
            .unwrap_or(EASE_BASELINE_FRAME);
        screen.last_redraw = Some(now);

        if redraw_aux(
            aux.id,
            screen,
            &mut aux.pools,
            &state.streams,
            state.font_size,
            dt,
        ) {
            aux.window.request_redraw();
        }
    }

    // Sent out here, since the socket lives on the whole state and the fit
    // above borrows one window out of it.
    if let Some((cols, rows, font_size, scale)) = report {
        send_window_event(state, resized_event(window, cols, rows, font_size, scale));
    }
}

/// The OS resized the Extended Window that carries `window` to `width` by
/// `height` physical pixels.
pub(crate) fn extended_resized(state: &mut State, window: u32, width: u32, height: u32) {
    if let Some(aux) = state.extended.iter_mut().find(|aux| aux.id == window)
        && let Some(screen) = aux.screen.as_mut()
    {
        screen.pending_resize.record(width, height);
        aux.window.request_redraw();
    }
}

/// The Extended Window that carries `window` moved to a display of
/// `scale_factor` physical pixels per logical one.
///
/// Its cells take the process font sizes at that scale, and its next frame fits
/// the grid its unchanged surface then holds and reports it with the new cell
/// and scale.
pub(crate) fn extended_scale_changed(state: &mut State, window: u32, scale_factor: f64) {
    if let Some(screen) = state
        .extended
        .iter_mut()
        .find(|aux| aux.id == window)
        .and_then(|aux| aux.screen.as_mut())
    {
        apply_scale_change(
            screen,
            &state.streams,
            scale_factor,
            state.font_size,
            state.terminal_font_size,
        );
    }
}

/// The Extended Window that carries `window` gained or lost the OS's input
/// focus.
///
/// A loss hollows the cursor block of the window's screen, and a gain fills it
/// again, as the primary's focus does.
///
/// A gain reaches the window socket even before the window's screen arrives,
/// because a window can take the focus as soon as it is created. The screen's
/// install reads the focus from the host, so it needs no record of this event.
pub(crate) fn extended_focused(state: &mut State, window: u32, gained: bool) {
    let Some(aux) = state.extended.iter_mut().find(|aux| aux.id == window) else {
        return;
    };

    if let Some(screen) = aux.screen.as_mut() {
        screen.focused = gained;
        screen.gpu.set_cursor_fill(if gained {
            CursorFill::Solid
        } else {
            CursorFill::Hollow
        });
        // An idle window draws no frame until something asks for one, so the
        // new fill paints only on request.
        aux.window.request_redraw();
    }
    if gained {
        send_window_event(state, WindowIpcEvent::Focused { window });
    }
}

/// The OS hid the Extended Window that carries `window`, or showed it again.
pub(crate) fn extended_occluded(state: &mut State, window: u32, hidden: bool) {
    if let Some(aux) = state.extended.iter_mut().find(|aux| aux.id == window)
        && let Some(screen) = aux.screen.as_mut()
        && screen.visibility.set_occluded(hidden)
    {
        // The ease step is the gap since the last frame, and the gap across a
        // hiding is not one anyone watched, so the resumed frame starts its
        // clock fresh. A mark restarts for the same reason: half a stroke drawn
        // behind another window is not half a stroke anyone saw.
        screen.last_redraw = None;
        screen.sketch_clocks = SketchClocks::default();
        screen.sketch_wake = None;
        aux.window.request_redraw();
    }
}

/// The OS asked to close the Extended Window that carries `window`.
///
/// The window's screen closes with it, so a span that arrives after the close
/// is dropped rather than painted on a terminal no window draws.
pub(crate) fn extended_close_requested(state: &mut State, window: u32) {
    if !state.extended.iter().any(|aux| aux.id == window) {
        return;
    }

    send_window_event(state, WindowIpcEvent::Closed { window });
    state.extended.retain(|aux| aux.id != window);
    state.streams.lock().close_window(window);
}

/// The pointer moved to (`x`, `y`) physical pixels over the Extended Window that
/// carries `window`.
///
/// A gesture pressed in a pool reports its drag as `pool_mouse`, as the
/// primary's does. Any other drag reports as `Mouse` at the grid cell.
pub(crate) fn extended_pointer_moved(state: &mut State, window: u32, x: f64, y: f64) {
    let mods = modifier_bits(state.modifiers);
    let event = state
        .extended
        .iter_mut()
        .find(|aux| aux.id == window)
        .and_then(|aux| {
            let screen = aux.screen.as_mut()?;
            let layout = screen.gpu.grid_layout();
            let cell_size = render::cell_size(state.font_size, screen.scale_factor as f32);
            let (col, row) = cell_at(x, y, cell_size, layout);
            let (last_col, last_row) = screen.pointer_cell;

            // Recorded wherever the pointer is, not only where a drag was
            // reported, since the wheel and button handlers read it for the
            // cell under the pointer.
            screen.pointer_cell = (col, row);
            screen.pointer_pixels = (x, y);

            if screen.pool_gesture.is_some() {
                let crossed = (col, row) != (last_col, last_row);
                return pool_drag(
                    screen,
                    aux.id,
                    state.font_size,
                    state.terminal_font_size,
                    crossed,
                    mods,
                );
            }

            let held = screen
                .pressed_button
                .and_then(ipc_button_for_code)
                .or(screen.held_side_button.and_then(ipc_button));
            aux_drag_event(
                aux.id,
                (last_col as u16, last_row as u16),
                (col as u16, row as u16),
                held,
                mods,
            )
        });

    if let Some(event) = event {
        send_window_event(state, event);
    }
}

/// A pointer button was pressed or released over the Extended Window that
/// carries `window`.
///
/// A press in a pool whose gestures ride the window socket starts a gesture
/// that reports as `pool_mouse` until its release, as the primary's does. Any
/// other press or release reports as `Mouse` at the grid cell. Nothing goes to
/// the PTY, whose mouse modes belong to the primary screen.
pub(crate) fn extended_button(state: &mut State, window: u32, button: MouseButton, pressed: bool) {
    let mods = modifier_bits(state.modifiers);
    let event = state
        .extended
        .iter_mut()
        .find(|aux| aux.id == window)
        .and_then(|aux| {
            let screen = aux.screen.as_mut()?;
            let ipc = ipc_button(button)?;
            match button {
                MouseButton::Left => screen.pressed_button = pressed.then_some(0),
                MouseButton::Middle => screen.pressed_button = pressed.then_some(1),
                MouseButton::Right => screen.pressed_button = pressed.then_some(2),
                MouseButton::Back | MouseButton::Forward => {
                    screen.held_side_button = pressed.then_some(button)
                },
                MouseButton::Other(_) => {},
            }

            // A side button keeps to the grid cell, as the primary's does, so
            // it neither starts nor ends a pool gesture.
            if !matches!(button, MouseButton::Back | MouseButton::Forward) {
                let (font_size, terminal_font_size) = (state.font_size, state.terminal_font_size);
                let pool_event = match pressed {
                    true => pool_press(screen, aux.id, font_size, terminal_font_size, button, mods),
                    false => {
                        pool_release(screen, aux.id, font_size, terminal_font_size, button, mods)
                    },
                };
                if pool_event.is_some() {
                    return pool_event;
                }
            }

            let (col, row) = screen.pointer_cell;
            let kind = if pressed {
                MouseKind::Press(ipc)
            } else {
                MouseKind::Release(ipc)
            };
            Some(WindowIpcEvent::Mouse {
                window: aux.id,
                kind,
                col: col as u16,
                row: row as u16,
                mods,
            })
        });

    if let Some(event) = event {
        send_window_event(state, event);
    }
}

/// The wheel or touchpad scrolled by `delta` over the Extended Window that
/// carries `window`.
pub(crate) fn extended_wheel(state: &mut State, window: u32, delta: MouseScrollDelta) {
    let mods = modifier_bits(state.modifiers);

    // An aux window always has the upstream channel, so its travel goes as one
    // fractional event rather than a burst of whole-notch reports.
    let at = state
        .extended
        .iter()
        .find(|aux| aux.id == window)
        .and_then(|aux| {
            let screen = aux.screen.as_ref()?;
            let cell_size = render::cell_size(state.font_size, screen.scale_factor as f32);
            Some((screen.pointer_cell, cell_size[1] as f64))
        });

    if let Some(((col, row), cell_height)) = at {
        send_window_event(
            state,
            WindowIpcEvent::Wheel {
                window,
                col: col as u16,
                row: row as u16,
                mods,
                // Positive travel is up into history here and down the
                // document on the wire.
                lines: -wheel_travel(delta, cell_height) as f32,
            },
        );
    }
}

/// Build the sink that parses a child's output into `streams` on the reader
/// thread, for [`Pty::spawn`].
///
/// `wake` carries each thing the main thread acts on. These are a redraw on
/// the clean-to-dirty edge of `dirty`, the host events a parse raised, and the
/// child's exit with the tail of its output. A window launch wakes through its
/// event loop proxy, and a driver with no event loop passes a channel sender,
/// so both paths share one parse and one wakeup rule.
///
/// Query replies go back to the child from the reader thread itself.
/// `sync_pending` holds while the parser holds back a synchronized update,
/// which tells the main thread to drive its timeout flush.
pub(crate) fn pty_sink(
    wake: impl Fn(PtyEvent) + Send + 'static,
    streams: Arc<FairMutex<WindowStreams>>,
    dirty: Arc<AtomicBool>,
    sync_pending: Arc<AtomicBool>,
    ingest_at: Arc<AtomicU64>,
    ingest_epoch: Instant,
) -> impl FnOnce(PtyWriter) -> Box<dyn FnMut(PtyOutput<'_>) -> bool + Send> {
    let mut tail: Vec<u8> = Vec::new();
    move |replies| {
        // Boxed, since rustc refuses `impl Trait` in the return type of an
        // `Fn` bound (E0562).
        Box::new(move |output| match output {
            PtyOutput::Data { bytes, may_refuse } => {
                // Parse on the reader thread under the shared lock. The
                // main thread holds it to render, and waiting here would
                // stop the reader draining the pty, which stops the
                // child. Better to leave the bytes with the reader and
                // take them once the frame is out.
                let (redraw, responses, events) = {
                    let Some(mut streams) = (if may_refuse {
                        streams.try_lock_unfair()
                    } else {
                        Some(streams.lock())
                    }) else {
                        return false;
                    };

                    // Recorded once the bytes are ours, since refused
                    // ones come back and would otherwise land twice.
                    pty::push_tail(&mut tail, bytes, CHILD_OUTPUT_TAIL_CAP);

                    let redraw = streams.advance(bytes);
                    // A buffering synchronized update needs the main
                    // thread to arm and drive its timeout flush.
                    sync_pending.store(streams.sync_deadline().is_some(), Ordering::Relaxed);
                    (redraw, streams.take_responses(), streams.take_events())
                };
                // Written from here rather than posted to the main
                // thread, which the parse would then wait on for every
                // query. A prompt probing at startup issues several,
                // and startup is when that thread is least available.
                if !responses.is_empty() {
                    let _ = replies.queue(responses);
                }
                if !events.is_empty() {
                    wake(PtyEvent::Term(events));
                }
                // Wake the main thread to redraw, but only on the
                // clean-to-dirty edge so a burst of chunks collapses into
                // one wakeup per render cycle. A chunk wholly held in the
                // synchronized-update buffer changes nothing on screen, so
                // it skips the wakeup.
                if redraw && !dirty.swap(true, Ordering::Relaxed) {
                    // Stamped on the same edge as the wakeup, so the
                    // frame that services it measures from the first
                    // byte of the burst rather than the last.
                    ingest_at.store(ingest_epoch.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    wake(PtyEvent::Redraw);
                }
                true
            },
            PtyOutput::Eof => {
                tracing::info!("child closed the pty");
                let last_output = pty::strip_escapes(&String::from_utf8_lossy(&tail));
                wake(PtyEvent::Exited { last_output });
                true
            },
        })
    }
}

/// Flush every buffered DEC 2026 synchronized update whose timeout has passed.
///
/// Returns the earliest deadline still pending, `None` once no terminal holds
/// an update back, and the terminal events the flushed bytes raised, for the
/// caller to handle. The host replies those bytes owe go to the child here, and
/// each window a flush changed is asked for a frame.
pub(crate) fn flush_due_sync_update(state: &mut State) -> (Option<Instant>, Vec<TermEvent>) {
    // Flushing a synchronized update dispatches its buffered bytes, which
    // can carry host queries and notifications the parse held back, so
    // drain both alongside the flush rather than losing them.
    let (deadline, drained) = {
        let mut streams = state.streams.lock();
        let flushed = streams.flush_due(Instant::now());
        (
            streams.sync_deadline(),
            flushed.then(|| (streams.take_responses(), streams.take_events())),
        )
    };

    let Some((responses, events)) = drained else {
        return (deadline, Vec::new());
    };
    if !responses.is_empty() {
        let _ = state.pty.write(&responses);
    }
    request_dirty_redraws(state);
    (deadline, events)
}

/// Ask for a frame from each window whose screen changed since the last call.
///
/// A window is dirty when bytes routed to it changed what it shows. The primary
/// is window 0, and an id no open window carries asks for nothing.
pub(crate) fn request_dirty_redraws(state: &mut State) {
    state.streams.lock().dirty_windows(&mut state.dirty_scratch);
    for &window in &state.dirty_scratch {
        if window == PRIMARY_WINDOW {
            state.primary.window.request_redraw();
        } else if let Some(aux) = state.extended.iter().find(|aux| aux.id == window) {
            aux.window.request_redraw();
        }
    }
}

/// Record both physical cell pixel sizes in the terminal.
///
/// The editor font's cell is what a CSI 14 t query reports the text area by.
/// The terminal font's cell sizes the pages of every terminal pool, which is
/// how many cells of that font a terminal pane's region holds.
///
/// Re-run whenever either font size or the display scale factor changes, since
/// the cell metrics move with all three.
///
/// The display scale goes in too, in thousandths, so each ident reply states
/// the ratio of a logical px to a physical one that these cells are drawn at.
pub(crate) fn update_cell_pixels(
    terminal: &mut Terminal,
    font_size: u32,
    terminal_font_size: u32,
    scale_factor: f32,
) {
    let pixels = |size| render::cell_size(size, scale_factor).map(|side| side.round() as u16);
    let ([width, height], [terminal_width, terminal_height]) =
        (pixels(font_size), pixels(terminal_font_size));

    terminal.set_cell_pixels(width, height);
    terminal.set_terminal_cell_pixels(terminal_width, terminal_height);
    terminal.set_display_scale((scale_factor * 1000.0).round() as u32);
}

/// Record where `layout` hangs the primary window's last row in the terminal.
///
/// A surface whose height is not a whole number of cells hangs its last row
/// from the bottom edge, over the row above it. A terminal pane's region ends
/// where that row starts, so its pool grid measures this layout, not the
/// uniform pitch. Otherwise the last row covers the pane's last terminal row.
///
/// Re-run whenever the surface size or the editor cell size changes, since
/// both move the last row.
pub(crate) fn sync_row_anchor(terminal: &mut Terminal, layout: GridLayout) {
    // The surface height and the cell height are whole pixels, so
    // `bottom_row_y` is too and the cast drops nothing.
    terminal.set_row_anchor(layout.bottom_row_y as u32, layout.rows.saturating_sub(1));
}

/// The text area's pixel extent, which the pty reports so an image client can
/// size what it draws.
///
/// The grid rather than the window. A winsize's pixel fields describe the text
/// area, and the window carries padding and chrome that no cell occupies.
///
/// A grid too wide for the field saturates rather than wrapping, since the cast
/// does that on its own. No display reaches such a grid, but reporting a tiny
/// area for an enormous one would be the worst answer available.
pub(crate) fn grid_pixels(
    font_size: u32,
    scale_factor: f32,
    rows: usize,
    cols: usize,
) -> (u16, u16) {
    let [width, height] = render::cell_size(font_size, scale_factor);
    let extent = |cell: f32, count: usize| (cell * count as f32).round() as u16;
    (extent(width, cols), extent(height, rows))
}

/// Where a zoom-combo press goes.
#[derive(Clone, Copy, PartialEq, Debug)]
enum ZoomRoute {
    /// Down the PTY as terminal bytes, which is the one channel that reaches a
    /// program wherever it is running.
    Inband,
    /// Over the window socket, as a structured event.
    Socket,
    /// Nowhere: the terminal steps its own font size.
    FontStep,
}

/// Where a zoom-combo press goes, given what the claiming program asked for and
/// whether anything is reading the socket.
///
/// A socket claim needs a reader as much as it needs the claim. A press queued
/// for a client that never arrives simply vanishes, so a claimed combo with
/// nothing upstream falls back to font zoom rather than doing nothing.
/// `client_connected` rather than the socket being bound, because those differ
/// exactly where this goes wrong: a child reached over a link never sees the
/// socket path, and one that exits leaves the socket behind it.
///
/// An inband claim needs no such test. The PTY is the child's own channel and
/// lives as long as the child does, so a press written there either reaches
/// whatever is on the other end or dies with the thing that asked for it.
fn zoom_route(capture: bool, inband: bool, client_connected: bool) -> ZoomRoute {
    match (capture, inband, client_connected) {
        (true, true, _) => ZoomRoute::Inband,
        (true, false, true) => ZoomRoute::Socket,
        _ => ZoomRoute::FontStep,
    }
}

/// Whether a wheel notch goes upstream over the window socket as travel, in
/// place of down the PTY.
///
/// Every child gets a bound socket, but only a program that holds the zoom
/// claim reads wheel travel from it. Any other child hears a notch only as SGR
/// reports. Travel sent to the socket for such a child queues without
/// bound, because nothing reads it.
///
/// The claim gates this whatever delivery it named, because stoat claims the
/// combo in band and still reads the socket. A claim still needs a connected
/// reader, for the reason that [`zoom_route`] gives. `reporting` is whether the
/// child asked for SGR mouse reports. Without them, a notch scrolls the local
/// view.
fn wheel_upstream(claimed: bool, client_connected: bool, reporting: bool) -> bool {
    claimed && client_connected && reporting
}

/// Step both font sizes by `delta` and re-fit everything measured in cells.
///
/// Shared by the zoom combo and a child's `font_step` request, so both paths
/// land the same metrics. The surface itself does not change, only the cell
/// size, so the grid is re-read and the terminal and pty resized without a
/// `gpu.resize`.
///
/// Every Extended Window refits too, and reports the grid it then holds.
///
/// The terminal pane size steps with the editor size and holds when the editor
/// size holds at its clamp, so the two stay in step.
///
/// A step that lands on the size it started from returns before any of it. The
/// chain below resets the metrics of twelve passes, clears both shape caches so
/// the next frame reshapes the screen, reflows the terminal, and signals the
/// child, and a zoom key held at the range's clamp asks for that on every
/// autorepeat.
pub(crate) fn apply_font_step(state: &mut State, delta: i32) {
    let Some(font_size) = font_step_target(state.font_size, delta) else {
        return;
    };
    state.font_size = font_size;
    state.terminal_font_size = stepped_font_size(state.terminal_font_size, delta);
    let (rows, cols) = refit_screen_cells(
        &mut state.primary,
        &state.streams,
        font_size,
        state.terminal_font_size,
    );

    let (pixel_width, pixel_height) =
        grid_pixels(font_size, state.primary.scale_factor as f32, rows, cols);
    let _ = state
        .pty
        .resize(rows as u16, cols as u16, pixel_width, pixel_height);
    refit_extended_screens(state);

    state.primary.window.request_redraw();
}

/// Re-derive one screen's cells at `font_size` and the screen's own scale.
///
/// The surface keeps its size, so the terminal in `streams` that carries the
/// screen's id is fitted to the grid the surface then holds, answered as
/// `(rows, cols)`. A screen whose window has no terminal, because the stream
/// closed it first, refits its surface alone. Whatever else sizes itself by
/// that grid, such as the primary's PTY, is the caller's to tell.
fn refit_screen_cells(
    screen: &mut Screen,
    streams: &FairMutex<WindowStreams>,
    font_size: u32,
    terminal_font_size: u32,
) -> (usize, usize) {
    let scale = screen.scale_factor as f32;
    screen.gpu.set_font_size(font_size, scale);

    let (rows, cols) = screen.gpu.grid_size();
    if let Some(terminal) = streams.lock().terminal_mut(screen.id) {
        update_cell_pixels(terminal, font_size, terminal_font_size, scale);
        sync_row_anchor(terminal, screen.gpu.grid_layout());
        terminal.resize(rows, cols);
    }
    (rows, cols)
}

/// Re-derive every Extended Window's cells at the process font sizes, and
/// report the grid each window then holds.
///
/// Each window keeps its own scale. Its next frame repaints whole, since a
/// grid composed at the other size has nothing worth keeping. A window whose
/// screen has not arrived takes the sizes when it is installed.
fn refit_extended_screens(state: &mut State) {
    for aux in &mut state.extended {
        let Some(screen) = aux.screen.as_mut() else {
            continue;
        };
        let (rows, cols) = refit_screen_cells(
            screen,
            &state.streams,
            state.font_size,
            state.terminal_font_size,
        );
        queue_window_event(
            state.window_event_tx.as_ref(),
            resized_event(
                aux.id,
                cols as u16,
                rows as u16,
                state.font_size,
                screen.scale_factor as f32,
            ),
        );
        screen.force_full.force();
        aux.window.request_redraw();
    }
}

/// Re-derive one screen's cells for the display density its window moved to.
///
/// The cells take the process font sizes at `scale_factor`, and so does the
/// terminal in `streams` that carries the screen's id, when one does. The grid
/// is fitted by the next frame, which re-fits it to the surface the window
/// already has.
fn apply_scale_change(
    screen: &mut Screen,
    streams: &FairMutex<WindowStreams>,
    scale_factor: f64,
    font_size: u32,
    terminal_font_size: u32,
) {
    screen.scale_factor = scale_factor;
    screen.gpu.set_font_size(font_size, scale_factor as f32);
    if let Some(terminal) = streams.lock().terminal_mut(screen.id) {
        update_cell_pixels(terminal, font_size, terminal_font_size, scale_factor as f32);
    }

    // The cell metrics moved with the new density, so the grid has
    // to be re-derived even though the surface has not changed
    // size. Recording the size it already has does that, and costs
    // nothing at the surface, which refuses a size it is at.
    let (width, height) = screen.window.inner_size();
    screen.pending_resize.record(width, height);
    screen.window.request_redraw();
}

/// Send one key event to the child in the encoding its keyboard modes ask for.
///
/// A release reaches the child only for a key whose press or repeat did. A
/// release or a bare modifier leaves the selection and the view as they are,
/// and any other key supersedes them as typing does.
fn send_key(state: &mut State, event: &KeyEvent, kind: KeyEventKind) {
    if kind == KeyEventKind::Release {
        let forwarded = state
            .forwarded_presses
            .iter()
            .position(|key| *key == event.physical_key);
        let Some(i) = forwarded else {
            return;
        };
        state.forwarded_presses.swap_remove(i);
    }

    // A guard taken in the `if let` scrutinee stays alive through
    // the body, where `Input::key` locks again and deadlocks.
    let (app_cursor, keyboard) = {
        let terminal = &state.streams.lock().primary;
        (terminal.app_cursor(), terminal.keyboard_modes())
    };
    let unmodified = event.key_without_modifiers();
    let press = KeyPress {
        logical: &event.logical_key,
        unmodified: &unmodified,
        text: event.text_with_all_modifiers(),
        location: event.location,
        kind,
    };
    if let Some(bytes) = encode_key(&press, state.modifiers, app_cursor, keyboard) {
        if kind != KeyEventKind::Release && !state.forwarded_presses.contains(&event.physical_key) {
            state.forwarded_presses.push(event.physical_key);
        }
        if kind == KeyEventKind::Release || is_modifier_key(&event.logical_key) {
            let _ = state.pty.write(&bytes);
        } else {
            Input {
                streams: &state.streams,
                pty: &mut state.pty,
            }
            .key(&bytes);
        }
    }
}

/// Type `press`, with `mods` held, into the shell as typing.
///
/// For a press a driver builds by hand, with no winit event behind it. Unlike
/// [`send_key`] it records no forwarded press, because a hand-built press has
/// no release for that list to wait for.
pub(crate) fn type_press(state: &mut State, press: &KeyPress<'_>, mods: ModifiersState) {
    // A guard taken in the `if let` scrutinee stays alive through
    // the body, where `Input::key` locks again and deadlocks.
    let (app_cursor, keyboard) = {
        let terminal = &state.streams.lock().primary;
        (terminal.app_cursor(), terminal.keyboard_modes())
    };
    if let Some(bytes) = encode_key(press, mods, app_cursor, keyboard) {
        Input {
            streams: &state.streams,
            pty: &mut state.pty,
        }
        .key(&bytes);
    }
}

/// Somewhere the shell's input goes.
///
/// [`Pty`] is the one, and a test cannot have one. The trait is what lets the
/// input arms below be called with a buffer standing in for the shell.
pub(crate) trait PtyWrite {
    fn write(&mut self, bytes: &[u8]) -> io::Result<()>;
}

impl PtyWrite for Pty {
    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        Pty::write(self, bytes)
    }
}

/// The terminal and the shell, borrowed for the length of one input event.
///
/// The arms of the winit event loop cannot be reached without a real window, so
/// what they do lives here instead, where a test can call it with a terminal it
/// built and a writer it can read back.
pub(crate) struct Input<'a, W: PtyWrite> {
    streams: &'a FairMutex<WindowStreams>,
    pty: &'a mut W,
}

impl<W: PtyWrite> Input<'_, W> {
    /// Send `bytes` to the shell as typing, which supersedes a live selection
    /// and returns the view to the live prompt.
    ///
    /// The write happens outside the terminal lock, so the lock the reader
    /// thread wants is not held across a syscall.
    pub(crate) fn key(&mut self, bytes: &[u8]) {
        {
            let terminal = &mut self.streams.lock().primary;
            terminal.clear_selection();
            terminal.scroll_to_bottom();
        }
        let _ = self.pty.write(bytes);
    }

    /// Route a wheel notch of `lines` at pointer cell `at`, reporting the rows
    /// the viewport moved through history.
    ///
    /// `None` when the notch went to the shell rather than the scrollback,
    /// which is what a mouse-reporting app gets and what an alt-screen pager
    /// with alternate scroll on gets unless `shift` overrides it. Those redraw
    /// on the shell's answer, so there is nothing for the caller to do.
    ///
    /// `Some(0)` still means the scrollback handled it, the viewport having
    /// been at the edge of the history it could reach.
    fn wheel(&mut self, lines: i32, at: (usize, usize), shift: bool, mods: u8) -> Option<i32> {
        // Snapshot the routing modes under one lock so the branch below reads a
        // consistent terminal state.
        let (mouse_report, alternate_scroll) = {
            let terminal = &self.streams.lock().primary;
            (
                terminal.mouse_mode() && terminal.sgr_mouse(),
                terminal.is_alt_screen() && terminal.alternate_scroll(),
            )
        };

        if mouse_report {
            let _ = self.pty.write(&sgr_wheel_bytes(lines, at.0, at.1, mods));
            return None;
        }
        if !shift && alternate_scroll {
            // An alt-screen pager with alternate-scroll on expects arrow keys.
            let _ = self.pty.write(&alternate_scroll_bytes(lines));
            return None;
        }

        // The whole-cell scrollback target advances by the rows the move
        // actually shifted the viewport, which is an idiomatic multiple of the
        // wheel's delta until the history edge clamps it. The render loop eases
        // the visual position toward it, so the motion lands cell-aligned.
        let terminal = &mut self.streams.lock().primary;
        let before = terminal.display_offset() as i32;
        terminal.scroll_display(lines * SCROLLBACK_SCROLL_MULTIPLIER);
        Some(terminal.display_offset() as i32 - before)
    }

    /// Report the pointer at `at` to a mouse-reporting app, when it asked for
    /// motion of the kind being made. Tells whether anything was sent.
    ///
    /// A held `button` makes the move a drag, which an app subscribes to
    /// separately from bare motion, so one wanting only drags hears nothing
    /// while the pointer is loose and the other way about. `mods` are the
    /// held-modifier bits from [`sgr_modifier_bits`] that the report carries.
    fn motion(&mut self, at: (usize, usize), button: Option<u8>, mods: u8) -> bool {
        // Snapshot the routing modes under one lock, matching the wheel path,
        // so the decision reads a consistent terminal state.
        let (sgr, drag, motion) = {
            let terminal = &self.streams.lock().primary;
            (
                terminal.mouse_mode() && terminal.sgr_mouse(),
                terminal.mouse_drag(),
                terminal.mouse_motion(),
            )
        };

        let asked_for = if button.is_some() { drag } else { motion };
        if !sgr || !asked_for {
            return false;
        }

        let _ = self.pty.write(&sgr_motion_bytes(button, at.0, at.1, mods));
        true
    }

    /// Send `text` to the shell as a paste, bracketed when the shell asked for
    /// it, resetting the view the way typing does.
    fn paste(&mut self, text: &str) {
        let bracketed = {
            let terminal = &mut self.streams.lock().primary;
            terminal.clear_selection();
            terminal.scroll_to_bottom();
            terminal.bracketed_paste()
        };
        let _ = self.pty.write(&paste_bytes(text, bracketed));
    }
}

/// The drag an aux window reports when the pointer goes from cell `previous` to
/// `cell` with `button` held, or `None` when there is nothing to say.
///
/// A drag names a cell, so a pointer travelling inside one carries nothing the
/// last report did not. Winit delivers a move per pointer poll, and each report
/// is a formatted socket line and a write, so the ones that would repeat
/// themselves are worth not making. The primary window's pointer path gates on
/// the same crossing.
fn aux_drag_event(
    window: u32,
    previous: (u16, u16),
    cell: (u16, u16),
    button: Option<IpcMouseButton>,
    mods: u8,
) -> Option<WindowIpcEvent> {
    if cell == previous {
        return None;
    }

    Some(WindowIpcEvent::Mouse {
        window,
        kind: MouseKind::Drag(button?),
        col: cell.0,
        row: cell.1,
        mods,
    })
}

/// The pool on a screen's grid whose region holds grid cell `cell` and whose
/// gestures ride the window socket, or `None` when the cell is in none.
///
/// `pools` is one screen's pool list, which holds only the pools on that
/// screen's grid. A gesture pressed there rides the window socket as
/// `pool_mouse`. A terminal pool draws at the terminal font size, and a pool
/// that asked for pixels draws rows at no multiple of the cell, so only this
/// side knows which of their cells is under the pointer. Pools compose in
/// ascending id, so the topmost such pool under the pointer answers.
fn pointer_pool_at(pools: &[PoolView], cell: (usize, usize)) -> Option<&PoolView> {
    pools.iter().rev().find(|pool| {
        (pool.region.kind == PoolKind::Terminal || pool.pointer_pixels)
            && cell_in_region(cell.0, cell.1, pool.region)
    })
}

/// The `(col, row)` cell of terminal pool `pool` under physical pixel (`x`,
/// `y`).
///
/// The pool's region starts on a grid cell of `ui_cell` pixels, and its pages
/// hold cells of the terminal font, of `term_cell` pixels. The cell is clamped
/// to the pool's grid, so a drag that leaves the region names the edge cell.
fn pool_cell(
    pool: &PoolView,
    x: f64,
    y: f64,
    ui_cell: [f32; 2],
    term_cell: [f32; 2],
) -> (usize, usize) {
    let (rows, cols) = pool.grid;
    let axis = |pixel: f64, start: u16, ui: f32, term: f32, cells: usize| {
        let offset = (pixel - f64::from(start) * f64::from(ui)) / f64::from(term);
        (offset.max(0.0) as usize).min(cells.saturating_sub(1))
    };
    (
        axis(x, pool.region.left, ui_cell[0], term_cell[0], cols),
        axis(y, pool.region.top, ui_cell[1], term_cell[1], rows),
    )
}

/// The offset of physical pixel (`x`, `y`) from the top-left of `pool`'s
/// region, as `(x, y)` in whole px.
///
/// The region starts on a grid cell of `ui_cell` pixels. The offset is held
/// inside the region, so a drag that leaves it names the edge pixel.
fn pool_pixels(pool: &PoolView, x: f64, y: f64, ui_cell: [f32; 2]) -> (usize, usize) {
    let axis = |pixel: f64, start: u16, cells: u16, side: f32| {
        let offset = pixel - f64::from(start) * f64::from(side);
        let extent = (f64::from(cells) * f64::from(side)) as usize;
        (offset.max(0.0) as usize).min(extent.saturating_sub(1))
    };
    (
        axis(x, pool.region.left, pool.region.width, ui_cell[0]),
        axis(y, pool.region.top, pool.region.height, ui_cell[1]),
    )
}

/// The cell of pool `view` under `screen`'s pointer, found by [`gesture_cell`].
///
/// The grid and terminal cells take `font_size` and `terminal_font_size` at the
/// screen's own scale, since each window can sit on a display of its own
/// density.
fn pointer_pool_cell(
    screen: &Screen,
    font_size: u32,
    terminal_font_size: u32,
    view: &PoolView,
) -> (usize, usize) {
    let scale = screen.scale_factor as f32;
    let (x, y) = screen.pointer_pixels;
    gesture_cell(
        view,
        x,
        y,
        render::cell_size(font_size, scale),
        render::cell_size(terminal_font_size, scale),
    )
}

/// The cell that a gesture at physical pixel (`x`, `y`) names in pool `view`,
/// for grid cells of `ui_cell` and terminal cells of `term_cell` pixels.
///
/// A pool that asked for pixels names the pixel offset from its region's
/// top-left, and a terminal pool names its own cell.
fn gesture_cell(
    view: &PoolView,
    x: f64,
    y: f64,
    ui_cell: [f32; 2],
    term_cell: [f32; 2],
) -> (usize, usize) {
    match view.pointer_pixels {
        true => pool_pixels(view, x, y, ui_cell),
        false => pool_cell(view, x, y, ui_cell, term_cell),
    }
}

/// Whether a drag of the gesture held at `held` in pool `view` reports the
/// pointer's cell `cell` in it, where `crossed` says the pointer entered
/// another grid cell.
///
/// A drag reports a cell other than the one last reported. A pool that reports
/// pixels reports only on a crossing too, since a report for each pixel floods
/// the socket.
fn pool_drag_reports(
    view: &PoolView,
    held: (usize, usize),
    cell: (usize, usize),
    crossed: bool,
) -> bool {
    cell != held && (crossed || !view.pointer_pixels)
}

/// The `pool_mouse` report of `kind` in `pool` of window `window`, at grid cell
/// `grid` and pool cell `cell`, both as `(col, row)`.
fn pool_mouse_event(
    window: u32,
    pool: u32,
    kind: MouseKind,
    grid: (usize, usize),
    cell: (usize, usize),
    mods: u8,
) -> WindowIpcEvent {
    WindowIpcEvent::PoolMouse {
        window,
        pool,
        kind,
        col: grid.0 as u16,
        row: grid.1 as u16,
        cell_col: cell.0 as u16,
        cell_row: cell.1 as u16,
        mods,
    }
}

/// The drag report of the pool gesture `screen` holds, for window `window`
/// after its pointer moved, or `None` when the move reports nothing.
///
/// `crossed` says the pointer entered another grid cell, which
/// [`pool_drag_reports`] weighs. A reported cell becomes the gesture's last
/// cell. A `None` while a gesture is held still ends the move, since a
/// gesture's drag reports only as `pool_mouse`.
fn pool_drag(
    screen: &mut Screen,
    window: u32,
    font_size: u32,
    terminal_font_size: u32,
    crossed: bool,
    mods: u8,
) -> Option<WindowIpcEvent> {
    let (pool, held) = screen.pool_gesture?;
    let button = screen.pressed_button.and_then(ipc_button_for_code)?;
    let view = screen
        .pool_frame
        .pools
        .iter()
        .find(|view| view.id == pool)?;
    let cell = pointer_pool_cell(screen, font_size, terminal_font_size, view);
    if !pool_drag_reports(view, held, cell, crossed) {
        return None;
    }

    screen.pool_gesture = Some((pool, cell));
    Some(pool_mouse_event(
        window,
        pool,
        MouseKind::Drag(button),
        screen.pointer_cell,
        cell,
        mods,
    ))
}

/// The release report that ends the pool gesture `screen` holds, for window
/// `window`, or `None` when no gesture is held.
///
/// The release names the pool cell under the pointer, or the gesture's last
/// cell when the pool is gone from the screen.
fn pool_release(
    screen: &mut Screen,
    window: u32,
    font_size: u32,
    terminal_font_size: u32,
    button: MouseButton,
    mods: u8,
) -> Option<WindowIpcEvent> {
    let button = ipc_button(button)?;
    let (pool, held) = screen.pool_gesture.take()?;
    let cell = screen
        .pool_frame
        .pools
        .iter()
        .find(|view| view.id == pool)
        .map_or(held, |view| {
            pointer_pool_cell(screen, font_size, terminal_font_size, view)
        });
    Some(pool_mouse_event(
        window,
        pool,
        MouseKind::Release(button),
        screen.pointer_cell,
        cell,
        mods,
    ))
}

/// The press report of a gesture that starts in the pool under `screen`'s
/// pointer, for window `window`, or `None` when the pointer is in no pool
/// whose gestures ride the window socket.
///
/// A press that reports holds the gesture on `screen` until its release.
fn pool_press(
    screen: &mut Screen,
    window: u32,
    font_size: u32,
    terminal_font_size: u32,
    button: MouseButton,
    mods: u8,
) -> Option<WindowIpcEvent> {
    let button = ipc_button(button)?;
    let view = pointer_pool_at(&screen.pool_frame.pools, screen.pointer_cell)?;
    let pool = view.id;
    let cell = pointer_pool_cell(screen, font_size, terminal_font_size, view);

    screen.pool_gesture = Some((pool, cell));
    Some(pool_mouse_event(
        window,
        pool,
        MouseKind::Press(button),
        screen.pointer_cell,
        cell,
        mods,
    ))
}

/// The report a window sends for a side button going down or up at `cell`, or
/// `None` for any other button.
///
/// Both edges go out, so the program sees when a hold of the button ends.
fn side_button_event(
    window: u32,
    button: MouseButton,
    pressed: bool,
    cell: (usize, usize),
    mods: u8,
) -> Option<WindowIpcEvent> {
    if !matches!(button, MouseButton::Back | MouseButton::Forward) {
        return None;
    }

    let ipc = ipc_button(button)?;
    let kind = if pressed {
        MouseKind::Press(ipc)
    } else {
        MouseKind::Release(ipc)
    };
    Some(WindowIpcEvent::Mouse {
        window,
        kind,
        col: cell.0 as u16,
        row: cell.1 as u16,
        mods,
    })
}

/// Re-read the config file and apply what a running window can change.
///
/// Theme, font size, and cursor animation take effect on the next frame. The
/// display transfer reaches every window's context and redraws each one. Font
/// family and ligatures are baked into the primary window's text pass when it is
/// built, so a change to either only reaches windows opened afterward and is
/// logged rather than silently dropped.
///
/// A config that fails to load leaves everything running as it was. Startup
/// falls back to the embedded default, which is right when there is nothing to
/// lose, but mid-session that would replace a working setup with the shipped
/// one over a typo.
fn apply_config_reload(
    state: &mut State,
    theme: &mut Theme,
    theme_name: &mut String,
    font_family: &mut Vec<String>,
    ligatures: &mut bool,
    cursor_animation: &mut CursorAnimation,
    display_transfer: &mut config::DisplayTransfer,
) {
    let config = match config::load() {
        Ok(config) => config,
        Err(error) => {
            tracing::warn!(%error, "config reload failed; keeping the running config");
            return;
        },
    };
    apply_log_level(&config);

    *theme = config.resolve_theme();
    theme_name.clone_from(&config.theme);
    state.streams.lock().set_theme(*theme);
    state
        .primary
        .gpu
        .set_theme_colors(theme.background, theme.cursor);

    let font_moved = config.font_size != state.font_size;
    let terminal_font_moved = config.terminal_font_size != state.terminal_font_size;
    state.font_size = config.font_size;
    state.terminal_font_size = config.terminal_font_size;
    if font_moved {
        // The surface is unchanged, so only the cell metrics moved. Re-read the
        // grid size and resize the rest to match, as the font-zoom path does.
        let (rows, cols) = refit_screen_cells(
            &mut state.primary,
            &state.streams,
            state.font_size,
            state.terminal_font_size,
        );
        let (pixel_width, pixel_height) = grid_pixels(
            state.font_size,
            state.primary.scale_factor as f32,
            rows,
            cols,
        );
        let _ = state
            .pty
            .resize(rows as u16, cols as u16, pixel_width, pixel_height);
        refit_extended_screens(state);
    } else if terminal_font_moved {
        // A GPU font reset would clear both shape caches for an editor size that did not move.
        let mut streams = state.streams.lock();
        update_cell_pixels(
            &mut streams.primary,
            state.font_size,
            state.terminal_font_size,
            state.primary.scale_factor as f32,
        );
        for aux in &state.extended {
            if let Some(screen) = aux.screen.as_ref()
                && let Some(terminal) = streams.terminal_mut(aux.id)
            {
                update_cell_pixels(
                    terminal,
                    state.font_size,
                    state.terminal_font_size,
                    screen.scale_factor as f32,
                );
            }
        }
    }

    state.cursor_animation = config.cursor_animation;
    *cursor_animation = config.cursor_animation;

    *display_transfer = config.display_transfer;
    state
        .primary
        .gpu
        .set_display_transfer(config.display_transfer.into());
    for aux in &mut state.extended {
        if let Some(screen) = aux.screen.as_mut() {
            screen
                .gpu
                .set_display_transfer(config.display_transfer.into());
        }
        aux.window.request_redraw();
    }

    if *font_family != config.font_family || *ligatures != config.ligatures {
        tracing::info!("font family and ligature changes apply to this window on next launch");
        font_family.clone_from(&config.font_family);
        *ligatures = config.ligatures;
    }

    state.primary.window.request_redraw();
}

/// Apply host-facing terminal notifications off the grid.
///
/// Title and reset-title set the window title. Clipboard-store copies to the
/// system clipboard. Bell rings the terminal bell. Notification raises a desktop
/// notification.
///
/// The window-lifecycle events drive the aux OS windows detached panes render
/// into. Open creates one, building its GPU off-thread per `config`. Close,
/// focus, and dirty act on the matching live window, closing it, OS-focusing
/// it, or requesting its redraw.
fn handle_term_events(
    state: &mut State,
    event_loop: &ActiveEventLoop,
    config: &AuxWindowConfig<'_>,
    mut events: Vec<TermEvent>,
) {
    let font_step = net_font_step(&mut events);

    for event in events {
        match event {
            TermEvent::Title(title) => {
                set_window_title(state.primary.window.as_ref(), &mut state.last_title, &title)
            },
            TermEvent::ResetTitle => set_window_title(
                state.primary.window.as_ref(),
                &mut state.last_title,
                DEFAULT_TITLE,
            ),
            TermEvent::ClipboardStore(text) => copy_to_clipboard(state, text),
            TermEvent::Bell => ring_bell(state, Instant::now()),
            TermEvent::Notification { title, body } => {
                let digest = {
                    let mut hasher = FxHasher::default();
                    title.hash(&mut hasher);
                    body.hash(&mut hasher);
                    hasher.finish()
                };
                let now = Instant::now();
                if notification_should_show(state.last_notification, now, digest) {
                    state.last_notification = Some((now, digest));
                    deliver_notification(title.as_deref(), &body);
                }
            },
            TermEvent::Hello(hello) => tracing::info!(
                pid = hello.pid,
                log_id = %hello.log_id,
                hostname = %hello.hostname,
                version = %hello.version,
                "program hello"
            ),
            TermEvent::WindowOpen(cmd) => open_aux_window(state, event_loop, config, cmd),
            TermEvent::WindowClose(window) => state.extended.retain(|aux| aux.id != window),
            TermEvent::WindowFocus(window) => {
                focus_window(state.primary.window.as_ref(), &state.extended, window)
            },
            TermEvent::WindowDirty(window) => {
                if let Some(aux) = state.extended.iter().find(|aux| aux.id == window) {
                    aux.window.request_redraw();
                }
            },
            TermEvent::WindowTitle { window, title } => {
                title_extended_window(&mut state.extended, window, title)
            },
            // Filtered out before this fan-out, since re-applying a config
            // touches window state this function has no handle on.
            TermEvent::ConfigReload => {},
            TermEvent::ZoomCapture { on, inband } => {
                state.zoom_capture = on;
                state.zoom_inband = inband;
            },
            // Taken out of the batch above, the way the reload is taken out
            // before the fan-out.
            TermEvent::FontStep(_) => {},
            // The claim belonged to the program that just left, and an inband
            // one has nothing else to notice that. Without this, a stoat that
            // exits or dies leaves every later zoom press typing escape bytes
            // into the shell that outlived it.
            TermEvent::AltScreenLeft => {
                state.zoom_capture = false;
                state.zoom_inband = false;
            },
        }
    }

    if font_step != 0 {
        apply_font_step(state, font_step);
    }
}

/// Ask the OS to raise the window that carries `window` and give it input focus.
///
/// Window 0 is the primary, and an id no open window carries focuses nothing.
pub(crate) fn focus_window(primary: &dyn Host, extended: &[ExtendedWindow], window: u32) {
    if window == PRIMARY_WINDOW {
        primary.focus();
    } else if let Some(aux) = extended.iter().find(|aux| aux.id == window) {
        Host::focus(aux.window.as_ref());
    }
}

/// Take every font step out of `events` and report their sum.
///
/// A batch carries a run of steps whenever a zoom key autorepeats or a program
/// asks for several at once. Each one resets the metrics of twelve passes,
/// clears both shape caches, reflows the terminal, and signals the child, and
/// every size but the last is thrown away by the step behind it. One step of
/// their sum lands where that chain would have.
///
/// The deltas arrive from the wire, so the sum saturates rather than
/// overflowing, which would panic in debug and wrap in release.
pub(crate) fn net_font_step(events: &mut Vec<TermEvent>) -> i32 {
    let mut net: i32 = 0;
    events.retain(|event| match event {
        TermEvent::FontStep(delta) => {
            net = net.saturating_add(*delta);
            false
        },
        _ => true,
    });
    net
}

/// Give `window` the title `title`, skipping the platform write when it already
/// carries it.
///
/// A shell's prompt hook emits the title on every prompt and the terminal forwards
/// each one, so most arrivals repeat what the window already shows. `last` records
/// what was pushed, and is updated here rather than by the caller so a write cannot
/// land without the record moving with it.
pub(crate) fn set_window_title(window: &dyn Host, last: &mut Option<String>, title: &str) {
    if last.as_deref() == Some(title) {
        return;
    }

    window.set_title(title);
    *last = Some(title.to_owned());
}

/// Give Extended Window `window` the title a program set inside its stream, or
/// the title its `window_open` gave when `title` is `None`.
///
/// A title for a window that is not open is dropped.
pub(crate) fn title_extended_window(
    extended: &mut [ExtendedWindow],
    window: u32,
    title: Option<String>,
) {
    let Some(aux) = extended.iter_mut().find(|aux| aux.id == window) else {
        return;
    };
    let title = title.as_deref().unwrap_or(&aux.title);
    set_window_title(aux.window.as_ref(), &mut aux.last_title, title);
}

/// What a `window_open` frame is allowed to do, decided before any OS window
/// exists.
enum WindowOpenVerdict {
    /// No open window carries the id and there is room for another.
    Open,
    /// The primary or an open window already carries the id, so the frame asks
    /// for a window that exists.
    Duplicate,
    /// [`MAX_EXTENDED_WINDOWS`] are already open.
    AtCapacity,
}

/// Rule a `window_open` for `window_id` in or out, given the ids already open.
///
/// A duplicate is reported rather than opened because every aux lookup resolves
/// by first match. A second window carrying a live id would permanently shadow
/// the first, which could then never again be focused, redrawn, or handed its
/// GPU.
fn classify_window_open(
    open_ids: impl IntoIterator<Item = u32>,
    window_id: u32,
) -> WindowOpenVerdict {
    if window_id == PRIMARY_WINDOW {
        return WindowOpenVerdict::Duplicate;
    }

    let mut open = 0;
    for id in open_ids {
        if id == window_id {
            return WindowOpenVerdict::Duplicate;
        }
        open += 1;
    }

    if open >= MAX_EXTENDED_WINDOWS {
        return WindowOpenVerdict::AtCapacity;
    }
    WindowOpenVerdict::Open
}

/// Whether a `window_open` for `window_id` may open a window.
///
/// A frame [`classify_window_open`] rules out opens nothing, and the first one
/// a session refuses is reported. A duplicate id focuses the window already
/// carrying it, which is what the frame asks for.
pub(crate) fn admit_window_open(state: &mut State, window_id: u32) -> bool {
    match classify_window_open(state.extended.iter().map(|aux| aux.id), window_id) {
        WindowOpenVerdict::Open => true,
        WindowOpenVerdict::Duplicate => {
            warn_window_open_refused(state, window_id, "id is already open");
            focus_window(state.primary.window.as_ref(), &state.extended, window_id);
            false
        },
        WindowOpenVerdict::AtCapacity => {
            warn_window_open_refused(state, window_id, "extended window limit reached");
            false
        },
    }
}

/// Report the first `window_open` this session to be refused, naming `reason`.
fn warn_window_open_refused(state: &mut State, window_id: u32, reason: &str) {
    if state.warned_window_open_refused {
        return;
    }
    state.warned_window_open_refused = true;
    tracing::warn!(window = window_id, reason, "refused a window_open");
}

/// Create the aux OS window a [`WindowOpenCommand`] asks for and start building
/// its renderer off the main thread.
///
/// The winit window is made on the main thread (winit requires it) sized to the
/// command's cell grid at the primary's current cell metrics, and pushed with no
/// screen yet. Its [`GpuContext`] is built on a named background thread -- adapter
/// and device acquisition block there, never on the run loop -- and installed via
/// [`PtyEvent::AuxGpuReady`], so opening a window never stalls the primary. Until
/// it arrives the window has no screen and draws nothing.
///
/// A frame [`admit_window_open`] refuses opens nothing.
fn open_aux_window(
    state: &mut State,
    event_loop: &ActiveEventLoop,
    config: &AuxWindowConfig<'_>,
    cmd: WindowOpenCommand,
) {
    let WindowOpenCommand {
        window: window_id,
        cols,
        rows,
        title,
    } = cmd;

    if !admit_window_open(state, window_id) {
        return;
    }

    let attributes = with_app_name(
        Window::default_attributes()
            .with_title(&title)
            .with_inner_size(grid_window_size(
                cols,
                rows,
                state.font_size,
                state.primary.scale_factor,
            )),
    );
    let window = match event_loop.create_window(attributes) {
        Ok(window) => Arc::new(window),
        Err(error) => {
            tracing::warn!(window = window_id, %error, "failed to create aux window");
            return;
        },
    };

    let font_size = state.font_size;
    let scale_factor = state.primary.scale_factor as f32;
    state.extended.push(ExtendedWindow {
        id: window_id,
        window: window.clone(),
        screen: None,
        pools: PoolCompose::new(),
        last_title: Some(title.clone()),
        title,
    });

    let size = window.inner_size();
    let proxy = config.proxy.clone();
    let theme = config.theme;
    let font_family = config.font_family.to_vec();
    let ligatures = config.ligatures;
    let display_transfer = config.display_transfer;
    let shared = state.shared_gpu.clone();
    let spawn = std::thread::Builder::new()
        .name(format!("aux-gpu-{window_id}"))
        .spawn(move || {
            let dims = [size.width.max(1), size.height.max(1)];
            let font = || FontConfig {
                size: font_size,
                scale_factor,
                family: &font_family,
                ligatures,
            };

            // The primary's adapter may not present to this window's surface,
            // and the shared path says so rather than guessing. A full init
            // picks an adapter for this surface in particular, at the cost of
            // the asking and a second font scan.
            let shared = shared.as_ref().and_then(|(gpu, fonts)| {
                GpuContext::with_shared(
                    gpu,
                    window.clone(),
                    dims,
                    fonts,
                    font(),
                    theme.background,
                    theme.cursor,
                )
            });
            let mut gpu = match shared {
                Some(gpu) => gpu,
                None => {
                    tracing::info!(
                        window = window_id,
                        "aux window building its own gpu context",
                    );
                    GpuContext::new(
                        window,
                        dims[0],
                        dims[1],
                        FontLoad::spawn(),
                        font(),
                        theme.background,
                        theme.cursor,
                    )
                },
            };
            gpu.set_display_transfer(display_transfer.into());
            let _ = proxy.send_event(PtyEvent::AuxGpuReady {
                window: window_id,
                gpu: Box::new(gpu),
            });
        });
    if let Err(error) = spawn {
        tracing::warn!(window = window_id, %error, "failed to spawn aux gpu thread");
        state.extended.retain(|aux| aux.id != window_id);
    }
}

/// Give `aux` the [`Screen`] it draws with, built on `gpu`, and ask for its
/// first frame.
///
/// The screen takes the window's size and focus from its host, so a resize or
/// a focus change that came before the context is not lost. The first frame
/// fits the screen's grid to that size.
///
/// The window's terminal in `streams` learns the cell pixels of `font_size`
/// and `terminal_font_size` at `scale_factor`, so a terminal pool its own
/// stream declares sizes its pages by them. `gpu` draws at those sizes from
/// here on, whatever size it was built at, so a font step taken while it
/// built does not leave it behind.
///
/// The screen starts at the primary's scale, since [`Host`] reports no scale.
/// A window that sits on a display of another density is corrected by the
/// `ScaleFactorChanged` winit delivers for it.
pub(crate) fn install_window_screen(
    aux: &mut ExtendedWindow,
    mut gpu: GpuContext,
    streams: &FairMutex<WindowStreams>,
    font_size: u32,
    terminal_font_size: u32,
    scale_factor: f64,
) {
    gpu.set_font_size(font_size, scale_factor as f32);
    if let Some(terminal) = streams.lock().terminal_mut(aux.id) {
        update_cell_pixels(terminal, font_size, terminal_font_size, scale_factor as f32);
        sync_row_anchor(terminal, gpu.grid_layout());
    }

    let mut screen = Screen::new(
        aux.id,
        aux.window.clone(),
        gpu,
        Grid::new(0, 0),
        scale_factor,
    );
    screen.focused = aux.window.has_focus();
    let (width, height) = aux.window.inner_size();
    screen.pending_resize.record(width, height);

    aux.screen = Some(screen);
    aux.window.request_redraw();
}

/// The logical inner size that holds a `cols` by `rows` grid at `font_size` on
/// a display at `scale`.
///
/// The size is logical because Wayland sizes a new window in logical units
/// before it knows the scale. Wayland then rounds the size to whole logical
/// pixels. A size rounded down comes back a physical pixel short at some
/// fractional scales and drops a column or a row, so the size rounds up.
fn grid_window_size(cols: u16, rows: u16, font_size: u32, scale: f64) -> LogicalSize<f64> {
    let [cell_w, cell_h] = render::cell_size(font_size, scale as f32);
    let extent = PhysicalSize::new(
        f64::from(cols) * f64::from(cell_w),
        f64::from(rows) * f64::from(cell_h),
    );
    let logical: LogicalSize<f64> = extent.to_logical(scale);
    LogicalSize::new(logical.width.ceil(), logical.height.ceil())
}

/// Assemble and present one frame of the screen that carries `window`.
///
/// Steps the frame's easing by the wall time since the last one, projects the
/// window's terminal under the lock, and draws the pools, the cursor, and the
/// decorations.
///
/// Returns without drawing when no screen carries `window`, when its window is
/// not visible, or when the stream has closed its terminal. The visibility gate
/// covers the terminal lock, the projection, the render, and the ease
/// self-request together, so a hidden window stops asking for frames.
///
/// See also:
/// - [`redraw_aux`] to draw a window that no span has reached.
pub(crate) fn redraw(state: &mut State, window: u32) {
    // The lookup borrows the two screen fields alone, which leaves the
    // terminals, the PTY, the font sizes and the socket sender free to read
    // while the screen is held.
    let Some(screen) = screen_mut(&mut state.primary, &mut state.extended, window) else {
        return;
    };

    // Every frame goes through here, so one gate covers the lock, the
    // projection, the render, and the ease self-request below that
    // would otherwise keep asking for frames nobody sees.
    if !screen.visibility.admit() {
        return;
    }

    // Before the terminal lock and the projection, so the frame's measured
    // cost covers where it actually waits under a flood. Taking the ingest
    // stamp here too means a frame nobody's output asked for reports no
    // latency rather than the previous wakeup's.
    screen.gpu.mark_redraw_start();
    // The ingest stamp and the launch clock both measure the one PTY and the
    // launch, so only the primary's frame reads them.
    let is_primary = window == PRIMARY_WINDOW;
    let ingest = match is_primary {
        true => state.ingest_at.swap(0, Ordering::Relaxed),
        false => 0,
    };
    if ingest != 0 {
        screen
            .gpu
            .mark_ingest(state.ingest_epoch + Duration::from_nanos(ingest));
    }

    // A Resized event asks for this frame, and winit delivers the request
    // before the batch ends, so fitting here is what keeps the frame from
    // going out against the surface the resize was meant to replace. Only the
    // primary's grid goes to the PTY. Another window's goes to the program
    // over the window socket.
    if is_primary {
        apply_primary_resize(screen, &state.streams, &state.pty, state.font_size);
    } else if let Some((rows, cols)) = fit_screen(screen, &state.streams) {
        queue_window_event(
            state.window_event_tx.as_ref(),
            resized_event(
                window,
                cols as u16,
                rows as u16,
                state.font_size,
                screen.scale_factor as f32,
            ),
        );
    }

    // The first redraw drives the first present, so report the total
    // cold-start time once, then never again.
    if is_primary && let Some(start) = state.first_frame_start.take() {
        tracing::info!(elapsed = ?start.elapsed(), "first frame");
    }

    // Each frame's easing advances by the wall time since the
    // previous frame, so animation speed stays refresh-rate
    // independent. The cap bounds the step after an idle gap, when
    // the elapsed time spans the whole idle period.
    let dt = {
        let now = Instant::now();
        let dt = screen
            .last_redraw
            .map(|prev| now.duration_since(prev).min(MAX_EASE_DT))
            .unwrap_or(EASE_BASELINE_FRAME);
        screen.last_redraw = Some(now);
        dt
    };

    // Taken before the lock, since the latch names no terminal state.
    let force_full = screen.force_full.take();

    let FrameProjection {
        cursor,
        scroll_delta,
        slid_rows,
        damage,
        decoration_damage,
        display_offset,
        active,
        pool_easing,
        cursor_anchor,
        rides,
        glided,
        clear_colors,
    } = {
        let mut streams = state.streams.lock();
        // A window the stream has closed has no terminal left to draw.
        let Some(terminal) = streams.terminal_mut(window) else {
            return;
        };
        // Last frame's row flags, back before anything asks for
        // this frame's.
        for spare in screen.damage_spares.drain(..) {
            terminal.recycle_damage(spare);
        }
        project_frame(
            terminal,
            &mut screen.grid,
            &mut screen.pool_frame,
            force_full,
            dt,
        )
    };

    // Read off the pool snapshot the projection just took, so the report costs
    // no lock of its own. Every change to a pool's grid marks the window dirty
    // or asks for a frame, so the frame after it carries the report.
    report_pool_grids(screen, state.window_event_tx.as_ref());

    // A program that set OSC 11 recolors the cells, but the gutter
    // past the grid keeps whatever the clear was last set to, so
    // follow the override here rather than only at config reload.
    let (clear_bg, clear_cursor) = clear_colors;
    if screen.last_clear_bg != Some(clear_bg) {
        screen.last_clear_bg = Some(clear_bg);
        screen.gpu.set_theme_colors(clear_bg, clear_cursor);
    }

    let mut overflows = mem::take(&mut screen.overflows_scratch);
    refresh_popover_overflows(
        screen.grid.overlays(),
        screen.grid.popovers_epoch(),
        &mut screen.last_popovers_epoch,
        &mut overflows,
    );
    let (popover_scrolling, popover_wake) = step_popovers(
        &mut screen.popover_scrolls,
        &mut screen.popover_offsets,
        &overflows,
        dt,
        Instant::now(),
    );
    screen.popover_wake = popover_wake;
    screen.overflows_scratch = overflows;

    let sketch_step = advance_sketches(
        &mut screen.sketch_clocks,
        screen.grid.sketches(),
        Instant::now(),
        &mut screen.sketch_reveals,
    );
    screen.sketch_wake = sketch_step.wake;

    let (grid_scroll, grid_scrolling) = step_grid_scroll(screen.grid_scroll, scroll_delta, dt);
    screen.grid_scroll = grid_scroll;

    // Fold any auto-pin the terminal applied as live output grew into
    // both the target and the eased position, so growing history drags
    // neither -- only a wheel move, which advances the target alone,
    // starts an ease. Comparing against the target's integer part
    // folds whole-row pins while leaving any sub-cell offset intact.
    let pin = display_offset as f32 - screen.scrollback_target.floor();
    screen.scrollback_target += pin;
    screen.scrollback_visual += pin;

    let (scrollback_visual, scrollback_scrolling) =
        step_scrollback_scroll(screen.scrollback_visual, screen.scrollback_target, dt);
    screen.scrollback_visual = scrollback_visual;

    let (region_scroll, region_scrolling) = match screen.grid.scroll_region() {
        Some(region) => {
            let offset = region.offset as f32;
            let delta = offset - screen.last_region_offset;
            screen.last_region_offset = offset;
            step_region_scroll(screen.region_scroll, delta, dt)
        },
        None => {
            screen.last_region_offset = 0.0;
            (0.0, false)
        },
    };
    screen.region_scroll = region_scroll;

    let cursor_easing = if active.is_empty() {
        // With no pool mid-glide, fall to the scrollback window when
        // the view is scrolled back, else the live grid.
        let in_scrollback = screen.scrollback_visual > 0.0 && screen.grid.rows() > 0;

        if in_scrollback {
            // The view is scrolled back, so render the composed history
            // window, gliding it by the sub-cell fraction. The integer
            // offset selects which rows fill the window. Re-compose on an
            // offset change or when live output redamaged the grid.
            // Otherwise reuse the cached rows and only re-shift them.
            let offset = screen.scrollback_visual.floor() as i32;
            let vt_changed = matches!(&damage, Damage::Full)
                || matches!(&damage, Damage::Partial(rows) if rows.iter().any(|d| d.is_some()));
            let rebuild = screen.last_scrollback_offset != Some(offset) || vt_changed;
            // A larger offset reaches further back, which pushes the
            // window's content down the screen, so the rows the content
            // moved is the previous offset less this one.
            //
            // Growing history raises the offset too, through the pin
            // above, but that only keeps the window on the content it
            // already showed. Adding the pin back leaves the movement a
            // wheel actually made, which is zero while the window holds
            // still under output.
            let moved_rows = match screen.last_scrollback_offset {
                Some(last) => (last - offset) as isize + pin as isize,
                None => 0,
            };
            screen.last_scrollback_offset = Some(offset);

            let mut sb_damage = Damage::Partial(Vec::new());
            if rebuild {
                let mut streams = state.streams.lock();
                let Some(terminal) = streams.terminal_mut(window) else {
                    return;
                };
                terminal.project_scrollback(
                    &mut screen.scrollback_grid,
                    screen.scrollback_visual,
                    moved_rows,
                    vt_changed,
                    &mut sb_damage,
                );
            }

            // The sub-cell shift project_scrollback returns, recomputed
            // locally so a fraction-only frame needs no lock or compose.
            let scroll_offset = (screen.scrollback_visual - screen.scrollback_visual.floor()) - 1.0;

            let sb_damage = forced_damage(force_full, sb_damage);
            let outcome = screen.gpu.render(
                &screen.scrollback_grid,
                Frame {
                    cursor: None,
                    cursor_corners: None,
                    scroll: Scroll {
                        grid: 0.0,
                        document: 0.0,
                        scrollback: scroll_offset,
                        region: 0.0,
                        popovers: &[],
                    },
                    damage: &sb_damage,
                    decoration_damage: &sb_damage,
                    scrolled_rows: moved_rows,
                    sketch_reveals: &[],
                },
            );
            latch_skipped(&mut screen.force_full, screen.window.as_ref(), outcome);
            // Read now, so the row flags go back for the next
            // projection to fill rather than being dropped and
            // allocated again a frame later.
            screen.damage_spares.push(sb_damage);
            false
        } else {
            // At the live bottom, render the projected live grid (cursor
            // and decorations), cursor easing as usual. No lock or compose
            // here, so the cached scrollback rows are left untouched.
            screen.last_scrollback_offset = None;
            seed_settle_flight(
                &mut screen.cursor_was_anchored,
                &mut screen.cursor_locked,
                &mut screen.cursor_anim,
                &mut screen.cursor_corner_anim,
                screen.grid.rows(),
            );
            let [_, ch] = render::cell_size(state.font_size, screen.scale_factor as f32);
            let (cursor, cursor_corners, easing) = step_vt_cursor(
                state.cursor_animation,
                &mut screen.cursor_anim,
                &mut screen.cursor_corner_anim,
                &mut screen.cursor_target,
                &screen.grid,
                cursor,
                ch,
                screen.scale_factor as f32,
                dt,
            );
            let outcome = screen.gpu.render(
                &screen.grid,
                Frame {
                    cursor,
                    cursor_corners,
                    scroll: Scroll {
                        grid: screen.grid_scroll,
                        document: 0.0,
                        scrollback: 0.0,
                        region: screen.region_scroll,
                        popovers: &screen.popover_offsets,
                    },
                    damage: &damage,
                    decoration_damage: &decoration_damage,
                    // The projection slid the grid by this much and
                    // reported damage naming only the rows that
                    // really changed, so the row caches have to
                    // rotate to match or the clean ones redraw from
                    // their pre-slide instances.
                    scrolled_rows: slid_rows,
                    sketch_reveals: &screen.sketch_reveals,
                },
            );
            latch_skipped(&mut screen.force_full, screen.window.as_ref(), outcome);
            easing
        }
    } else {
        // One or more pools are mid-glide and buffered: render the live
        // grid as the static chrome base (cursor and all), then
        // composite each pool's eased rows over its region in
        // ascending-id z-order, gliding by the sub-cell fraction and
        // clipping to the region. The live grid -- which the app keeps
        // painted at each pool's rested position -- shows again the
        // instant every pool settles, so an edit, a modal, or the shell
        // after the app exits appears at once instead of under a frozen
        // pool.
        let [cw, ch] = render::cell_size(state.font_size, screen.scale_factor as f32);
        let layout = screen.gpu.grid_layout();

        // Unlike the pool, active, and overflow buffers, this one holds
        // borrows into the pool animations. A reused state field needs a
        // self-referential borrow for that, so this one stays freshly allocated.
        let composites = active
            .iter()
            .map(|pool| {
                let anim = &screen.pool_frame.anims[&pool.id];
                pool_composite(
                    pool,
                    &anim.document_grid,
                    (pool.region.kind == PoolKind::Terminal)
                        .then_some(anim.changed_rows.as_slice()),
                    rides.iter().find(|ride| ride.pool == pool.id),
                    [cw, ch],
                    layout,
                    screen.scale_factor as f32,
                    state.terminal_font_size,
                )
            })
            .collect::<Vec<_>>();

        // The component half of a ride. The renderer matches these against each
        // panel's, mark's, and text run's own anchor, so a component rides its
        // host whether or not a popup pool rides the same host.
        let riding_hosts = screen.pool_frame.host_rides(&glided, layout, cw, ch);

        let (base_cursor, base_corners, cursor_easing) = match cursor_anchor {
            Some(anchor) => {
                // The cursor flies to the anchor, then rides it frame-locked
                // to the pool's eased content offset rather than easing toward
                // the VT cell. Once its line has scrolled off the pool it
                // hides. The cursor draws off its terminal cell here, so the
                // recorded target goes and the settle flight is not measured
                // as a hop.
                screen.cursor_was_anchored = true;
                screen.cursor_target = None;
                step_anchored_cursor(
                    state.cursor_animation,
                    &mut screen.cursor_anim,
                    &mut screen.cursor_corner_anim,
                    &mut screen.cursor_locked,
                    inset_anchor(anchor, [cw, ch], screen.scale_factor as f32),
                    dt,
                )
            },
            None => {
                seed_settle_flight(
                    &mut screen.cursor_was_anchored,
                    &mut screen.cursor_locked,
                    &mut screen.cursor_anim,
                    &mut screen.cursor_corner_anim,
                    screen.grid.rows(),
                );
                step_vt_cursor(
                    state.cursor_animation,
                    &mut screen.cursor_anim,
                    &mut screen.cursor_corner_anim,
                    &mut screen.cursor_target,
                    &screen.grid,
                    cursor,
                    ch,
                    screen.scale_factor as f32,
                    dt,
                )
            },
        };

        // The pool composites paint over the cursor's cell, so the
        // cursor draws on top of them, clipped to the pool it sits in
        // (topmost when they stack) so its block does not bleed past
        // that pane. An anchored cursor rides a known pool, so clip to
        // that region rather than the stale VT cell.
        let cursor_scissor = match cursor_anchor {
            Some(anchor) => Some(region_scissor(anchor.region, layout, cw, ch)),
            None => active
                .iter()
                .rev()
                .find(|pool| cursor_in_region(cursor, pool.region))
                .map(|pool| region_scissor(pool.region, layout, cw, ch)),
        };

        let outcome = screen.gpu.render_with_pools(
            &screen.grid,
            Frame {
                cursor: base_cursor,
                cursor_corners: base_corners,
                scroll: Scroll {
                    grid: screen.grid_scroll,
                    document: 0.0,
                    scrollback: 0.0,
                    region: screen.region_scroll,
                    popovers: &screen.popover_offsets,
                },
                damage: &damage,
                decoration_damage: &decoration_damage,
                scrolled_rows: slid_rows,
                sketch_reveals: &screen.sketch_reveals,
            },
            &composites,
            &riding_hosts,
            cursor_scissor,
        );
        latch_skipped(&mut screen.force_full, screen.window.as_ref(), outcome);
        if outcome.atlas_stale {
            // A pool composite grew or evicted from the atlas after
            // the live grid was drawn, so the live buffers now hold
            // stale UVs. Schedule the heal frame an idle screen would
            // otherwise skip. The next prepare rebuilds them.
            screen.window.request_redraw();
        }
        cursor_easing
    };

    screen.pool_frame.recycle(active, rides);
    // Held for the next frame, which hands them back before it asks
    // the terminal for its damage.
    screen.damage_spares.push(damage);
    screen.damage_spares.push(decoration_damage);

    // Keep the vsync-paced loop running while the cursor eases, a
    // popover scrolls, or the grid, scrollback, a region, or a pool
    // scrolls. When all settle the loop idles until the next PTY
    // output or resize.
    // The perf HUD updates every frame while shown, so it keeps the
    // loop alive like an easing animation does. It shows on the primary
    // alone.
    #[cfg(feature = "perf")]
    let hud_streaming = state.show_perf_hud && is_primary;
    #[cfg(not(feature = "perf"))]
    let hud_streaming = false;
    if cursor_easing
        || popover_scrolling
        || sketch_step.animating
        || grid_scrolling
        || scrollback_scrolling
        || region_scrolling
        || pool_easing
        || hud_streaming
    {
        screen.window.request_redraw();
    }
}

/// The screen that carries wire id `window`.
///
/// That is the primary for its own id, and otherwise the screen of the Extended
/// Window that carries the id. `None` when no window carries it, or while that
/// window's screen has not arrived.
fn screen_mut<'a>(
    primary: &'a mut Screen,
    extended: &'a mut [ExtendedWindow],
    window: u32,
) -> Option<&'a mut Screen> {
    if primary.id == window {
        return Some(primary);
    }
    extended
        .iter_mut()
        .find(|aux| aux.id == window)
        .and_then(|aux| aux.screen.as_mut())
}

/// `anchor` moved by its pool's inset over `cell`-sized cells, so a cursor
/// that rides a gliding pool starts where [`pool_composite`] starts the pool's
/// page and does not hop when the glide settles.
fn inset_anchor(anchor: AnchoredCursor, [cw, ch]: [f32; 2], scale_factor: f32) -> AnchoredCursor {
    let [ix, iy] = region_inset_px(anchor.region, scale_factor);
    AnchoredCursor {
        pos: [anchor.pos[0] + ix / cw, anchor.pos[1] + iy / ch],
        ..anchor
    }
}

/// The composite that draws `pool` over the live grid this frame, from `grid`,
/// the rows the pool composed, on a live grid of `cell`-sized cells whose rows
/// `layout` places.
///
/// An anchored pool carries the `ride` of its host's ease. The shift moves both
/// the drawn origin and the scissor, and the host's own scissor then clips it,
/// so the surface slides out of the pane edge rather than over the neighbour.
///
/// A terminal pool's page holds cells of the terminal font, so it draws at
/// `terminal_font_size` over the pane its region covers. The live grid under
/// it holds only blanks of the clear color, so it leaves its own cells of
/// that color to the clear.
///
/// A scaled pool's page holds cells at its scale of the live cell, so it
/// draws at that scale, and its shift counts rows of its own cell.
///
/// The composite fades toward the clear color by the region's dim, which is
/// how the program fades an unfocused terminal pane without a new page.
///
/// The region's inset moves the composite's origin and the left and the top of
/// its scissor in by that many logical px at `scale_factor`, each rounded to a
/// whole physical px, so a page starts between two cell edges. The scissor's
/// right and bottom stay on the region's cells.
///
/// `changed_rows` names the rows of `grid` that its last compose rewrote, for
/// a pool that tracks them. A terminal pool does, and a gliding pool passes
/// `None`.
#[allow(clippy::too_many_arguments)]
fn pool_composite<'a>(
    pool: &ActivePool,
    grid: &'a Grid,
    changed_rows: Option<&'a [usize]>,
    ride: Option<&AnchorRide>,
    [cw, ch]: [f32; 2],
    layout: GridLayout,
    scale_factor: f32,
    terminal_font_size: u32,
) -> PoolComposite<'a> {
    let region = pool.region;
    let [ix, iy] = region_inset_px(region, scale_factor);
    // region_scissor floors each edge to the grid-row boundary the renderer lays
    // cells on, then takes the span, so each scissor covers exactly its region's
    // rows. Flooring width and height on their own rounds the far edge to a
    // different pixel than the adjacent row, which leaks a sliver of one surface
    // into the next.
    let region_rect = {
        let [x, y, width, height] = region_scissor(region, layout, cw, ch);
        let [ix, iy] = [ix as u32, iy as u32];
        [
            x + ix,
            y + iy,
            width.saturating_sub(ix),
            height.saturating_sub(iy),
        ]
    };
    let cell_h = pool_cell_height(region.kind, ch);

    let (ride_rows, scissor) = match ride {
        Some(ride) => {
            let dy_px = anchored_shift(
                ride.top_rows,
                ride.host_scroll,
                (ride.host_region.height as f32).max(1.0),
                ch,
            );
            (
                dy_px / cell_h,
                intersect_scissor(
                    shift_scissor(region_rect, dy_px),
                    region_scissor(ride.host_region, layout, cw, ch),
                ),
            )
        },
        None => (0.0, region_rect),
    };

    PoolComposite {
        id: pool.id,
        grid,
        cell: match region.kind {
            PoolKind::Grid => PoolCell::Live,
            PoolKind::Terminal => PoolCell::Font(terminal_font_size),
            PoolKind::Scaled { scale, .. } => PoolCell::Scaled(scale),
        },
        // The ride rides the shift below rather than this origin. Every
        // composite shader snaps against the origin and adds its shift after, so
        // the two land in the same pixel, while an origin left on the whole-cell
        // grid is one the renderer's instance cache still recognizes a frame
        // later.
        origin_cells: [region.left as f32 + ix / cw, region.top as f32 + iy / ch],
        scissor,
        // Snapped once over the sum. Two roundings of two fractions land a pixel
        // from where their sum does.
        shift_rows: snap_shift_to_pixels(ride_rows - pool.frac, cell_h),
        content_changed: pool.content_changed,
        scrolled_rows: pool.scrolled_rows,
        occludable: pool.id < NON_PANE_POOL_BASE,
        skip_clear: region.kind == PoolKind::Terminal,
        changed_rows,
        dim: f32::from(region.dim) / 255.0,
    }
}

/// The physical px a page of `region` starts right of and under the region's
/// first cell, its logical inset at `scale_factor` rounded per axis.
///
/// A whole-pixel inset keeps the origin on the screen pixel grid that the
/// text pass snaps each position against, so the page lays out as it does
/// at a cell edge.
fn region_inset_px(region: PoolRegion, scale_factor: f32) -> [f32; 2] {
    region
        .inset
        .map(|inset| (f32::from(inset) * scale_factor).round())
}

/// The pixel height of the cell a pool of `kind` composites at, over live
/// cells `ch` pixels tall, which its sub-cell shift counts rows of.
///
/// A terminal pool never shifts, so only a scaled pool's height differs from
/// `ch`.
fn pool_cell_height(kind: PoolKind, ch: f32) -> f32 {
    let PoolKind::Scaled { scale, .. } = kind else {
        return ch;
    };
    let side = stoatty_protocol::command::scaled_cell_side(ch as u16, scale);
    f32::from(side)
}

/// Redraw one aux window, easing its window-bound pools toward their scroll
/// targets and presenting the result. Returns whether any pool is still gliding,
/// so the caller reschedules the next frame.
///
/// A [`compose_aux_grid`] base holds every pool at its target, so a settled pool
/// shows there while the gliding ones composite over their regions at the eased
/// offset. A pool drops its composite the instant it settles and the base's
/// target content (its rested position) shows through, with no live grid to hand
/// back to.
///
/// A target resting between two rows never settles. The base paints whole cells,
/// so that pool keeps its composite at the resting fraction, asking for no
/// further frames.
///
/// The terminal is locked only for the read-only compose and step, then released
/// before the GPU present, so the reader thread and the primary redraw path are
/// never held off by an aux frame.
fn redraw_aux(
    window: u32,
    screen: &mut Screen,
    compose: &mut PoolCompose,
    streams: &FairMutex<WindowStreams>,
    font_size: u32,
    dt: Duration,
) -> bool {
    let gpu = &mut screen.gpu;
    let (rows, cols) = gpu.grid_size();
    let layout = gpu.grid_layout();
    let [cw, ch] = render::cell_size(font_size, screen.scale_factor as f32);

    // Taken before the lock, since the latch names no terminal state.
    let force_full = screen.force_full.take();

    let sketch_step = advance_sketches(
        &mut screen.sketch_clocks,
        screen.grid.sketches(),
        Instant::now(),
        &mut screen.sketch_reveals,
    );
    screen.sketch_wake = sketch_step.wake;

    let mut easing = false;
    let mut active: Vec<ActivePool> = Vec::new();
    // What the base compose changed, when one ran at all.
    let mut composed = None;
    {
        let terminal = &mut streams.lock().primary;
        // The aux clear follows the terminal's default background for the same
        // reason the primary one does, so an OSC 11 override reaches the gutter
        // of every window rather than only the first.
        let clear_bg = terminal.default_background();
        if screen.last_clear_bg != Some(clear_bg) {
            screen.last_clear_bg = Some(clear_bg);
            gpu.set_theme_colors(clear_bg, terminal.default_cursor());
        }

        let mut pools = mem::take(&mut compose.pool_scratch);
        terminal.window_pools_into(window, &mut pools);

        // Step each window pool's ease and collect the ones still gliding, in
        // ascending-id z-order, dropping anim state for pools the app retired.
        // Ahead of the compose below, which reads which pools came out of this
        // with a composite over them.
        compose
            .pool_anims
            .retain(|id, _| pools.iter().any(|pool| pool.id == *id));
        for pool in &pools {
            let anim = compose
                .pool_anims
                .entry(pool.id)
                .or_insert_with(|| PoolAnim::new(pool.scroll_target.pages()));
            if anim.serial != pool.serial {
                anim.restart(pool);
            }
            let reposition = terminal.take_reposition(pool.id);
            match advance_pool_glide(anim, pool, terminal, reposition, dt) {
                PoolStep::Settled => {},
                PoolStep::Degraded => easing = true,
                PoolStep::Gliding(tile) => {
                    easing = true;
                    active.push(tile);
                },
                // A rest holds its composite over the base without asking for
                // the next frame, since nothing moves from here.
                PoolStep::Resting(tile) => active.push(tile),
            }
        }

        // Recomposed only when a hash of what it reads moves. A pure sub-cell
        // glide leaves the base untouched and rides the overlay below, and so
        // does a whole-row one under a pool the overlay covers.
        //
        // Which hash moved decides how much of the frame the recompose costs. A
        // geometry move changes which cells any pool covers, so the grid is
        // blanked and every row rebuilt. A content move leaves every rectangle
        // where it was, so the same rows are overwritten in place and only the
        // ones that came back different are rebuilt.
        let geometry = aux_geometry_hash(&pools, rows, cols);
        let content = aux_content_hash(&pools, &active);
        if compose.last_geometry != Some(geometry) || compose.last_content != Some(content) {
            let mut damage = match compose.last_geometry == Some(geometry) {
                true => Damage::Partial(vec![None; rows]),
                false => Damage::Full,
            };
            compose.last_geometry = Some(geometry);
            compose.last_content = Some(content);
            compose_aux_grid(
                terminal,
                &pools,
                &mut screen.grid,
                &mut compose.scratch,
                rows,
                cols,
                &mut damage,
            );
            composed = Some(damage);
        }

        compose.pool_scratch = pools;
    }

    // Composite each gliding pool from the rows its glide composed, placed at
    // the region origin, scissored to it and shifted by the sub-cell fraction.
    let composites = active
        .iter()
        .map(|pool| {
            let grid = &compose.pool_anims[&pool.id].document_grid;
            aux_pool_composite(pool, grid, [cw, ch], layout)
        })
        .collect::<Vec<_>>();

    // A skipped recompose reuses last frame's instances, so empty partial damage
    // leaves them untouched. A frame that drew nothing left the grid ahead of
    // the GPU instead, and no recompose will name those rows again, so that debt
    // widens this frame to everything.
    let damage = forced_damage(force_full, composed.unwrap_or(Damage::Partial(Vec::new())));
    let outcome = gpu.render_with_pools(
        &screen.grid,
        Frame {
            cursor: None,
            cursor_corners: None,
            scroll: Scroll {
                grid: 0.0,
                document: 0.0,
                scrollback: 0.0,
                region: 0.0,
                popovers: &[],
            },
            damage: &damage,
            decoration_damage: &damage,
            scrolled_rows: 0,
            sketch_reveals: &screen.sketch_reveals,
        },
        &composites,
        &[],
        None,
    );
    latch_skipped(&mut screen.force_full, screen.window.as_ref(), outcome);
    easing || sketch_step.animating || outcome.atlas_stale
}

/// The composite that draws aux window pool `pool` from `grid`, the rows its
/// glide composed, on a grid of `cell`-sized cells whose rows `layout` places.
///
/// Every pool but a scaled one draws at the live cell, and no pool fades,
/// insets its page, or leaves a cell to the clear. A scaled pool draws at its
/// scale, and its shift counts rows of its own cell.
fn aux_pool_composite<'a>(
    pool: &ActivePool,
    grid: &'a Grid,
    [cw, ch]: [f32; 2],
    layout: GridLayout,
) -> PoolComposite<'a> {
    let region = pool.region;
    PoolComposite {
        id: pool.id,
        grid,
        cell: match region.kind {
            PoolKind::Scaled { scale, .. } => PoolCell::Scaled(scale),
            PoolKind::Grid | PoolKind::Terminal => PoolCell::Live,
        },
        origin_cells: [region.left as f32, region.top as f32],
        scissor: region_scissor(region, layout, cw, ch),
        shift_rows: -snap_shift_to_pixels(pool.frac, pool_cell_height(region.kind, ch)),
        content_changed: pool.content_changed,
        scrolled_rows: pool.scrolled_rows,
        occludable: pool.id < NON_PANE_POOL_BASE,
        skip_clear: false,
        changed_rows: None,
        dim: 0.0,
    }
}

/// Whether the next frame must redraw the whole grid.
///
/// A frame takes the terminal's damage to build itself, and the terminal forgets
/// those rows once reported. A render that finds no drawable then draws nothing,
/// so the rows it was given never reach the GPU and stay stale until something
/// else happens to change them. One full frame is what puts them back.
#[derive(Default)]
pub(crate) struct ForceFull(bool);

impl ForceFull {
    /// Arm the latch when `outcome` says the frame drew nothing, reporting
    /// whether it armed.
    ///
    /// A caller that gets `true` asks for another frame. That request is what
    /// makes the latch matter, since an idle screen schedules no frame of its
    /// own and the stale rows would otherwise wait for the next keystroke.
    fn arm(&mut self, outcome: FrameOutcome) -> bool {
        if outcome.presented {
            return false;
        }
        self.0 = true;
        true
    }

    /// Arm the latch outright, for a change that invalidates every drawn cell
    /// rather than for a frame that failed to present.
    fn force(&mut self) {
        self.0 = true;
    }

    /// Take the latch for the frame about to draw, so the widening it causes
    /// lasts exactly that one frame.
    fn take(&mut self) -> bool {
        mem::take(&mut self.0)
    }
}

/// Arm `force_full` when `outcome` says the frame drew nothing, and ask `window`
/// for the frame that acts on it.
///
/// Takes the latch and the window rather than either whole window state, since
/// the primary and an aux window run the same repair over their own two.
///
/// An occluded window returns before any of this, so the retry cannot spin.
fn latch_skipped(force_full: &mut ForceFull, window: &dyn Host, outcome: FrameOutcome) {
    if force_full.arm(outcome) {
        window.request_redraw();
    }
}

/// The sub-cell glide shift `frac` rounded so it moves the pool a whole number
/// of physical pixels, over a cell `cell_h` pixels tall.
///
/// Glyph masks are sampled nearest with no subpixel variants, so a quad landing
/// mid-pixel reads its bitmap off-center. Font glyphs sit at a fractional
/// baseline phase and procedural cell-fill glyphs at none, so a fractional shift
/// carries the two across the half-pixel boundary on different frames and the
/// text re-snaps mid-glide while the cell backgrounds hold. A whole-pixel shift
/// makes each glide frame the rested frame merely translated, so text,
/// backgrounds, and pool widgets step together.
///
/// A cell with no height has no pixel to round to, so the shift passes through.
fn snap_shift_to_pixels(frac: f32, cell_h: f32) -> f32 {
    if cell_h <= 0.0 {
        return frac;
    }
    (frac * cell_h).round() / cell_h
}

/// Hash where [`compose_aux_grid`] puts things: the window size and, per pool in
/// z-order, its id and region rectangle.
///
/// A move here changes which cells any pool covers at all, so the grid has to go
/// back to the window background before the compose and every row of it is
/// suspect. [`aux_content_hash`] covers what the pools hold, which is the
/// cheaper half.
fn aux_geometry_hash(pools: &[PoolView], rows: usize, cols: usize) -> u64 {
    let mut hasher = FxHasher::default();
    rows.hash(&mut hasher);
    cols.hash(&mut hasher);
    for pool in pools {
        pool.id.hash(&mut hasher);
        pool.region.top.hash(&mut hasher);
        pool.region.left.hash(&mut hasher);
        pool.region.width.hash(&mut hasher);
        pool.region.height.hash(&mut hasher);
    }
    hasher.finish()
}

/// Hash what [`compose_aux_grid`] holds, which is the content version and the
/// scroll target of each pool no overlay covers, in z-order.
///
/// A move here leaves every rectangle where it was, so the compose overwrites
/// the same rows in place and damages only the ones that came back different.
/// The sub-cell glide fraction is not covered, since it rides the overlay rather
/// than the base.
///
/// `covered` are the pools drawing a composite over their own region this
/// frame, whose content version and scroll target are left out. Such a pool
/// hides the base beneath it whole, straddle row and all, so what the base
/// holds there is not an input to anything on screen. A glide moves that
/// target on every tick, and a fill that lands mid-glide moves that version.
///
/// Entering and leaving that set is what a glide costs. One recompose comes as
/// the pool takes a composite, which puts the base at the destination. The
/// other comes as the pool settles and both inputs are read again, which
/// catches the base up to where the glide landed and to the output that
/// arrived under the composite. The ticks and fills between read nothing and
/// cost nothing.
///
/// The catch-up lands in the frame that reveals the base, because the settle
/// takes the pool out of `covered` on that same frame. A pool whose composite
/// fails draws none and stays out of `covered`, so its base follows its output.
fn aux_content_hash(pools: &[PoolView], covered: &[ActivePool]) -> u64 {
    let mut hasher = FxHasher::default();
    for pool in pools {
        if !covered.iter().any(|tile| tile.id == pool.id) {
            pool.content_version.hash(&mut hasher);
            pool.scroll_target.pages().to_bits().hash(&mut hasher);
        }
    }
    hasher.finish()
}

/// Compose every pool in `pools` into `grid`, sized to `rows` x `cols`, each
/// pool's cells and decorations placed at its window-relative region.
///
/// `scratch` is reused to project each pool before its rows are blitted. Pools
/// compose in ascending-id order, their off-grid text runs and bars translated
/// from region-local to window coordinates. v1 projects at each pool's scroll
/// target directly, with no sub-cell glide, so only the region's own rows are
/// copied and the straddle row `project_pool` composes is dropped.
///
/// A scaled pool is left out. Its composite stays on screen at rest and draws
/// its region, and its cells, a scale of the live cell, have no place among
/// this grid's live cells. A copy of them at the live cell paints past the
/// region's edge.
///
/// `damage` says how much of the last compose survives, and collects what this
/// one changed. Under a [`Damage::Full`] the grid is blanked first, so a cell no
/// pool covers shows the window background. Under a partial one the cells stand
/// and the pools overwrite them in place, marking the rows that came back
/// different; only what sits beside the cells is reset, since a compose that
/// kept it would stack this pass's decorations on the last one's.
///
/// A grid that had to be resized holds nothing worth comparing, so it is damaged
/// whole whatever the caller asked for.
fn compose_aux_grid(
    terminal: &Terminal,
    pools: &[PoolView],
    grid: &mut Grid,
    scratch: &mut Grid,
    rows: usize,
    cols: usize,
    damage: &mut Damage,
) {
    if grid.rows() != rows || grid.cols() != cols {
        grid.resize(rows, cols);
        *damage = Damage::Full;
    } else if matches!(damage, Damage::Full) {
        grid.clear();
    } else {
        grid.clear_decorations();
    }

    for pool in pools {
        if matches!(pool.region.kind, PoolKind::Scaled { .. }) {
            continue;
        }
        if terminal
            .project_pool(pool.id, scratch, pool.scroll_target.pages())
            .is_none()
        {
            continue;
        }

        // The region's own rows only. v1 projects at the scroll target with no
        // sub-cell glide, so the straddle row `project_pool` composes covers a
        // sliver nothing here reveals.
        grid.append_region(
            scratch,
            pool.region.top as usize,
            pool.region.left as usize,
            pool.region.height as usize,
            damage,
        );
    }
}

/// Step every overlay's ping-pong scroll, filling `offsets` with where each one
/// landed, and report whether any is gliding and when the earliest rest runs
/// out.
///
/// `overflows` carries one entry per overlay, `Some` with the rows its content
/// runs past its box. An overlay that fits is reset to the top and asks for
/// nothing.
///
/// The two answers drive the loop between them. Gliding asks for the next frame
/// the way every other ease does. Resting asks for none, which is the whole
/// point of the rest, so it names the moment the loop has to come back instead.
fn step_popovers(
    scrolls: &mut Vec<PopoverScroll>,
    offsets: &mut Vec<f32>,
    overflows: &[Option<f32>],
    dt: Duration,
    now: Instant,
) -> (bool, Option<Instant>) {
    scrolls.resize(overflows.len(), PopoverScroll::default());
    offsets.clear();

    let mut scrolling = false;
    let mut wake = None;
    for (scroll, overflow) in scrolls.iter_mut().zip(overflows) {
        *scroll = match overflow {
            Some(max) => step_popover_scroll(*scroll, *max, dt, now),
            None => PopoverScroll::default(),
        };
        offsets.push(scroll.offset);

        match (overflow, scroll.dwell_until) {
            (Some(_), Some(until)) => wake = earliest(wake, Some(until)),
            (Some(_), None) => scrolling = true,
            (None, _) => {},
        }
    }
    (scrolling, wake)
}

/// Idle until `deadline`, or until the next event when there is none.
fn wait_until(event_loop: &ActiveEventLoop, deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => event_loop.set_control_flow(ControlFlow::WaitUntil(deadline)),
        None => event_loop.set_control_flow(ControlFlow::Wait),
    }
}

/// The earlier of two wake deadlines, or whichever one there is.
///
/// Several things can want the loop back, and the loop wakes once: it has to
/// wait for the first of them, then let the later one ask again.
pub(crate) fn earliest(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Whether the child asked for mouse reports in the SGR encoding, which is what
/// says the wheel belongs to it rather than to stoatty's own scrollback.
///
/// Reads the routing mode under one lock, the same read [`Input::wheel`] takes
/// before it decides where a notch goes.
fn mouse_reporting(state: &State) -> bool {
    let terminal = &state.streams.lock().primary;
    terminal.mouse_mode() && terminal.sgr_mouse()
}

/// Send a window-lifecycle event to the child over the window-event socket.
///
/// A no-op when the socket did not bind. The line is only queued on the channel,
/// so this never blocks on socket IO. The serving thread forwards it to the
/// connected child.
fn send_window_event(state: &State, event: WindowIpcEvent) {
    queue_window_event(state.window_event_tx.as_ref(), event);
}

/// Queue a window-lifecycle event on the window-event socket's channel.
///
/// The form of [`send_window_event`] for a caller that holds one screen out of
/// the state and so cannot lend the state whole. `None` stands for a socket
/// that did not bind, which drops the event.
fn queue_window_event(events: Option<&Sender<String>>, event: WindowIpcEvent) {
    if let Some(tx) = events {
        let _ = tx.send(event.encode_line());
    }
}

/// The `resized` report of window `window`, whose grid is `cols` by `rows` at
/// `font_size` and display scale `scale`.
///
/// The cell is in physical px and the scale in thousandths, the units
/// [`update_cell_pixels`] states them in to the terminal.
pub(crate) fn resized_event(
    window: u32,
    cols: u16,
    rows: u16,
    font_size: u32,
    scale: f32,
) -> WindowIpcEvent {
    let [cell_w, cell_h] = render::cell_size(font_size, scale).map(|side| side.round() as u16);
    WindowIpcEvent::Resized {
        window,
        cols,
        rows,
        cell: (cell_w, cell_h),
        scale: (scale * 1000.0).round() as u32,
    }
}

/// Report over the window socket every terminal pool whose grid the program has
/// not heard yet.
///
/// The pools are the ones the screen's last projection listed, and each report
/// carries the screen's window. A terminal pool's grid is how many cells of the
/// terminal font its region holds. Only this side knows the font, so the
/// program sizes that pane's emulator by the report.
fn report_pool_grids(screen: &mut Screen, events: Option<&Sender<String>>) {
    for event in pool_grid_reports(
        screen.id,
        &screen.pool_frame.pools,
        &mut screen.reported_pool_grids,
    ) {
        queue_window_event(events, event);
    }
}

/// The `pool_sized` events of window `window` that `pools` owes the program,
/// given the grids it has already heard in `reported`, which is brought up to
/// date.
///
/// A terminal pool reports when it first appears and whenever its grid moves.
/// A pool `pools` no longer lists leaves `reported`, so declaring it again
/// reports it again. A grid wider or taller than the wire's 16 bits saturates.
fn pool_grid_reports(
    window: u32,
    pools: &[PoolView],
    reported: &mut BTreeMap<u32, (usize, usize)>,
) -> Vec<WindowIpcEvent> {
    let terminal_pools = || {
        pools
            .iter()
            .filter(|pool| pool.region.kind == PoolKind::Terminal)
    };
    reported.retain(|id, _| terminal_pools().any(|pool| pool.id == *id));

    let mut events = Vec::new();
    for pool in terminal_pools() {
        if reported.insert(pool.id, pool.grid) == Some(pool.grid) {
            continue;
        }
        let (rows, cols) = pool.grid;
        let wire = |count: usize| u16::try_from(count).unwrap_or(u16::MAX);
        events.push(WindowIpcEvent::PoolSized {
            window,
            pool: pool.id,
            cols: wire(cols),
            rows: wire(rows),
        });
    }
    events
}

/// Fit every window whose size moved during the event batch just handled.
///
/// Once per batch rather than per event, so a drag pays one swapchain
/// reallocation and one pty ioctl per frame instead of one per size the window
/// manager reported on the way. The terminal already refuses a resize to the
/// cell dimensions it has, so only the reaching of it moved.
///
/// This is the backstop, not the main path. winit dispatches
/// `RedrawRequested` before `AboutToWait`, so the redraw a `Resized` event asks
/// for arrives first and fits itself (at the top of [`redraw`], or through
/// [`fit_aux`] in [`extended_redraw`] for a window drawn from pools). What is
/// left for here is a batch that scheduled no frame at all. An occluded window
/// is that case. It draws nothing, and its pty or its program still has to
/// learn the new size.
fn apply_pending_resizes(state: &mut State) {
    apply_primary_resize(
        &mut state.primary,
        &state.streams,
        &state.pty,
        state.font_size,
    );

    for aux in &mut state.extended {
        if let Some(report) = fit_extended(aux, &state.streams, state.font_size) {
            queue_window_event(state.window_event_tx.as_ref(), report);
        }
    }
}

/// Fit one Extended Window to the size its last batch settled on, answering
/// the `resized` report of the grid it then holds.
///
/// A window that draws its own screen fits its terminal in `streams` with the
/// surface, as its own frame does. One drawn from pools fits the surface alone.
/// The report states the cell at `font_size`. `None` while the window has no
/// screen or no size waits.
fn fit_extended(
    aux: &mut ExtendedWindow,
    streams: &FairMutex<WindowStreams>,
    font_size: u32,
) -> Option<WindowIpcEvent> {
    let screen = aux.screen.as_mut()?;
    let (cols, rows) = match aux.pools.streamed {
        true => {
            let (rows, cols) = fit_screen(screen, streams)?;
            (cols as u16, rows as u16)
        },
        false => fit_aux(screen)?,
    };
    Some(resized_event(
        aux.id,
        cols,
        rows,
        font_size,
        screen.scale_factor as f32,
    ))
}

/// Fit the primary window's surface, terminal, and pty to the size its last
/// batch settled on.
///
/// Does nothing when no size waits, so a frame that follows no resize pays one
/// `Option` check for the guarantee that it draws against the surface the
/// window actually has.
fn apply_primary_resize(
    screen: &mut Screen,
    streams: &FairMutex<WindowStreams>,
    pty: &Pty,
    font_size: u32,
) {
    let Some((rows, cols)) = fit_screen(screen, streams) else {
        return;
    };
    let (pixel_width, pixel_height) =
        grid_pixels(font_size, screen.scale_factor as f32, rows, cols);
    let _ = pty.resize(rows as u16, cols as u16, pixel_width, pixel_height);
}

/// Fit one screen's surface, and the terminal in `streams` that carries the
/// screen's id, to the size its last batch settled on.
///
/// Answers the grid both then hold as `(rows, cols)`, or `None` when no size
/// waits. A screen whose window has no terminal, because the stream closed it
/// first, fits its surface alone. The PTY is the caller's to tell, since only
/// the primary's grid goes to it.
fn fit_screen(screen: &mut Screen, streams: &FairMutex<WindowStreams>) -> Option<(usize, usize)> {
    let (width, height) = screen.pending_resize.take()?;
    let grid_before = screen.gpu.grid_size();
    screen.gpu.resize(width, height);

    let (rows, cols) = screen.gpu.grid_size();
    if let Some(terminal) = streams.lock().terminal_mut(screen.id) {
        sync_row_anchor(terminal, screen.gpu.grid_layout());
        terminal.resize(rows, cols);
    }
    // A dragged edge resizes once per frame, and the grid moves only when a
    // whole cell fits or goes.
    if (rows, cols) != grid_before {
        tracing::debug!(cols, rows, width, height, "window resized");
    }
    Some((rows, cols))
}

/// Fit one aux window's surface to the size its last batch settled on,
/// returning the cell dimensions to report to the child.
///
/// `None` when no size waits. The caller sends the report, since the socket
/// lives on the whole [`State`] while this borrows one window out of it.
fn fit_aux(screen: &mut Screen) -> Option<(u16, u16)> {
    let (width, height) = screen.pending_resize.take()?;
    screen.gpu.resize(width, height);
    let (rows, cols) = screen.gpu.grid_size();
    Some((cols as u16, rows as u16))
}

/// Report an app-wide DECSET 1004 focus change to the child when it flips.
///
/// The app counts as focused while the primary or any aux window holds focus, so
/// a switch between stoatty windows nets no report and only a move to or from a
/// foreign app crosses the boundary. Gated on the child having requested focus
/// reporting.
///
/// An aux window whose screen has not arrived answers from its host, since a
/// window can take the focus before its screen exists.
pub(crate) fn reconcile_app_focus(state: &mut State) {
    let focused = app_has_focus(
        state.primary.focused,
        state.extended.iter().map(|aux| {
            aux.screen
                .as_ref()
                .map_or_else(|| aux.window.has_focus(), |screen| screen.focused)
        }),
    );
    if focused == state.app_focused {
        return;
    }
    state.app_focused = focused;
    if state.streams.lock().primary.report_focus_in_out() {
        let report: &[u8] = if focused { b"\x1b[I" } else { b"\x1b[O" };
        let _ = state.pty.write(report);
    }
}

/// Whether the app as a whole holds focus, true when the primary window or any
/// aux window is focused.
fn app_has_focus(primary: bool, aux: impl IntoIterator<Item = bool>) -> bool {
    primary || aux.into_iter().any(|focused| focused)
}

/// The bound window-event socket file, removed on drop.
///
/// The path is per pid, so no other process binds it while this one lives, and
/// the drop removes the file without a check of what the path names.
pub(crate) struct WindowSocket {
    pub(crate) path: PathBuf,
}

// Removing the socket file is socket lifecycle, and the terminal holds no
// FsHost to route it through.
#[allow(clippy::disallowed_methods)]
impl Drop for WindowSocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Bind the window-event socket and start its serving thread, or report that no
/// socket is available.
///
/// Returns the bound socket, whose path the child gets as
/// `STOATTY_WINDOW_SOCKET`, the channel aux windows report on, and the flag
/// saying whether a child is connected to read them. The first two are `None`
/// on a bind failure or a non-unix build, where aux windows render but report
/// nothing upstream, and the flag stays false.
fn open_window_event_socket() -> (
    Option<WindowSocket>,
    Option<Sender<String>>,
    Arc<AtomicBool>,
) {
    #[cfg(unix)]
    {
        match bind_window_socket() {
            Ok((socket, tx, connected)) => (Some(socket), Some(tx), connected),
            Err(error) => {
                tracing::warn!(%error, "window-event socket unavailable");
                (None, None, Arc::new(AtomicBool::new(false)))
            },
        }
    }
    #[cfg(not(unix))]
    {
        (None, None, Arc::new(AtomicBool::new(false)))
    }
}

/// The window-event socket path for a stoatty process, `stoatty-win-<pid>.sock`
/// in `dir`. Per-pid so concurrent stoatty processes never collide.
#[cfg(unix)]
fn window_socket_path(dir: &Path, pid: u32) -> PathBuf {
    dir.join(window_socket_name(pid))
}

/// The file name of the window-event socket for the stoatty process `pid`.
#[cfg(unix)]
fn window_socket_name(pid: u32) -> String {
    format!("stoatty-win-{pid}.sock")
}

/// Bind the per-pid window-event socket under the log directory and spawn the
/// thread forwarding queued events to the connected child.
///
/// A log directory too long for the socket path gives way to the directory
/// that [`stoat_log::socket_bind_dir`] prepares.
#[cfg(unix)]
fn bind_window_socket() -> io::Result<(WindowSocket, Sender<String>, Arc<AtomicBool>)> {
    let name = window_socket_name(std::process::id());
    bind_window_socket_in(&stoat_log::socket_bind_dir(stoat_log::log_dir()?, &name)?)
}

/// Bind this process's window-event socket in `dir`, created when missing, and
/// spawn the thread forwarding queued events to the connected child.
///
/// The socket file is named for the process, so two sockets bound in one `dir`
/// share a path. The second replaces the first's file, and the first one's drop
/// removes the second's.
// Creating the directory and clearing a stale socket are socket lifecycle, and
// the terminal holds no FsHost to route them through.
#[cfg(unix)]
#[allow(clippy::disallowed_methods)]
pub(crate) fn bind_window_socket_in(
    dir: &Path,
) -> io::Result<(WindowSocket, Sender<String>, Arc<AtomicBool>)> {
    std::fs::create_dir_all(dir)?;
    let path = window_socket_path(dir, std::process::id());
    // A prior process at this pid may have left its socket behind, and bind
    // fails on an existing path, so clear a stale one first.
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    let socket = WindowSocket { path };
    let (tx, rx) = mpsc::channel::<String>();
    let connected = Arc::new(AtomicBool::new(false));
    std::thread::Builder::new()
        .name("window-events".to_string())
        .spawn({
            let connected = connected.clone();
            move || serve_window_events(listener, rx, &connected)
        })?;
    Ok((socket, tx, connected))
}

/// Forward queued window-event lines to the connected child.
///
/// Serves one client at a time. Each accepted stream receives every subsequent
/// line terminated by '\n' until a write fails, then the thread re-accepts.
/// Events sent while no client is connected queue on the channel and flush to
/// the next one. Returns when the channel closes as the app exits.
///
/// `connected` tracks whether a client is on the other end, which is what
/// decides whether a zoom press has anywhere to go. It is raised on accept and
/// dropped when the write loop breaks, so a child that exits hands the combo
/// back to font zoom without waiting to be told.
#[cfg(unix)]
fn serve_window_events(listener: UnixListener, rx: Receiver<String>, connected: &AtomicBool) {
    for client in listener.incoming() {
        let Ok(mut client) = client else { continue };
        connected.store(true, Ordering::Relaxed);
        loop {
            let Ok(line) = rx.recv() else {
                connected.store(false, Ordering::Relaxed);
                return;
            };
            let mut bytes = line.into_bytes();
            bytes.push(b'\n');
            if client.write_all(&bytes).is_err() {
                break;
            }
        }
        connected.store(false, Ordering::Relaxed);
    }
}

/// Minimum spacing between bells, so a catted binary's burst of BELs rings once
/// rather than storming the speakers and the dock.
const BELL_MIN_INTERVAL: Duration = Duration::from_millis(200);

/// Ring the terminal bell for a BEL byte.
///
/// Requests window attention while unfocused (a dock bounce on macOS, an urgency
/// hint on X11/Wayland) and, on macOS, plays the system alert sound. Rate-limited
/// via [`bell_should_ring`], so a burst makes one beep and one attention request.
fn ring_bell(state: &mut State, now: Instant) {
    if !bell_should_ring(state.last_bell, now) {
        return;
    }
    state.last_bell = Some(now);

    if !state.primary.focused {
        state
            .primary
            .window
            .request_user_attention(Some(UserAttentionType::Informational));
    }

    play_system_bell();
}

/// Whether a bell should ring now, given the instant the previous one rang.
///
/// Rings when none has rung yet, or when at least [`BELL_MIN_INTERVAL`] has
/// passed since the last, collapsing a BEL burst to a single ring.
fn bell_should_ring(last_bell: Option<Instant>, now: Instant) -> bool {
    match last_bell {
        Some(prev) => now.duration_since(prev) >= BELL_MIN_INTERVAL,
        None => true,
    }
}

/// Minimum spacing between desktop notifications, so a program writing one per
/// tick reaches the desktop at a rate a person can read.
const NOTIFICATION_MIN_INTERVAL: Duration = Duration::from_secs(1);

/// How long a notification saying the same thing waits before it shows again,
/// so a status line that repeats its text does not re-notify every second.
const NOTIFICATION_REPEAT_INTERVAL: Duration = Duration::from_secs(5);

/// Whether a notification should show now, given the instant and content digest
/// of the last one shown.
///
/// Shows when none has shown yet, when [`NOTIFICATION_MIN_INTERVAL`] has passed
/// and the content differs, or when [`NOTIFICATION_REPEAT_INTERVAL`] has passed
/// whatever the content says.
///
/// Each delivery forks a helper process that links libnotify and round-trips
/// D-Bus, on top of about 165 us of this thread's own time. A program writing
/// one per line of output would otherwise stall the window thread for seconds
/// and leave thousands of processes in flight.
fn notification_should_show(last: Option<(Instant, u64)>, now: Instant, digest: u64) -> bool {
    let Some((shown, previous)) = last else {
        return true;
    };

    let waited = now.duration_since(shown);
    waited >= NOTIFICATION_REPEAT_INTERVAL
        || (waited >= NOTIFICATION_MIN_INTERVAL && previous != digest)
}

/// Play the system alert sound. macOS runs `osascript -e beep`, honoring the
/// user's chosen alert sound and volume. Other platforms have no portable beep
/// without an audio dependency, so this is a no-op there.
#[cfg(target_os = "macos")]
fn play_system_bell() {
    let mut command = Command::new("osascript");
    command.args(["-e", "beep"]);
    spawn_reaped(command);
}

#[cfg(not(target_os = "macos"))]
fn play_system_bell() {}

/// Spawn `command` and reap it on a detached thread, so a short-lived helper
/// process leaves no zombie once it exits.
#[cfg(unix)]
fn spawn_reaped(mut command: Command) {
    if let Ok(mut child) = command.spawn() {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

/// Show a desktop notification for an OSC 9 / OSC 777 sequence.
///
/// macOS runs `osascript`, passing the title and body as argv items the script
/// reads back, so the payload is never interpolated into the script text and
/// cannot inject AppleScript. Other unix runs `notify-send`. The notification
/// shows regardless of window focus, and a spawn failure is ignored.
#[cfg(target_os = "macos")]
fn deliver_notification(title: Option<&str>, body: &str) {
    let mut command = Command::new("osascript");
    command.args([
        "-e",
        "on run argv",
        "-e",
        "display notification (item 1 of argv) with title (item 2 of argv)",
        "-e",
        "end run",
        body,
        title.unwrap_or(DEFAULT_TITLE),
    ]);
    spawn_reaped(command);
}

#[cfg(all(unix, not(target_os = "macos")))]
fn deliver_notification(title: Option<&str>, body: &str) {
    let mut command = Command::new("notify-send");
    command.arg(title.unwrap_or(DEFAULT_TITLE));
    command.arg(body);
    spawn_reaped(command);
}

#[cfg(not(unix))]
fn deliver_notification(_title: Option<&str>, _body: &str) {}

/// The clipboard handle cached on [`State`], opening one on first use.
///
/// The handle is held across uses rather than reopened each time. Opening one
/// costs a display-server connection and a background thread, which is several
/// milliseconds inside the event loop on X11 and Wayland.
///
/// A copy needs it held for a further reason. X11 selection ownership lasts
/// only while an `arboard::Clipboard` and its server thread stay alive, so a
/// handle opened and dropped per copy releases ownership at once, losing the
/// copied text before any paste unless a clipboard manager races to grab it,
/// and arboard's debug build prints a drop warning to the launching terminal.
///
/// `None` when the clipboard cannot be opened, which is reported rather than
/// fatal and leaves nothing cached, so the next call tries again.
fn clipboard_handle(state: &mut State) -> Option<&mut arboard::Clipboard> {
    if state.clipboard.is_none() {
        match arboard::Clipboard::new() {
            Ok(clipboard) => state.clipboard = Some(clipboard),
            Err(err) => {
                eprintln!("stoatty: failed to open clipboard: {err}");
                return None;
            },
        }
    }
    state.clipboard.as_mut()
}

/// Copy `text` to the OS clipboard through the handle cached on [`State`].
///
/// Takes the string rather than borrowing it, since the clipboard handle wants
/// one owned and every caller already owns theirs. An OSC 52 write carries as
/// much text as the user copied, which a borrow would duplicate here.
///
/// A failed copy is reported rather than fatal, and drops the handle so the
/// next call opens a fresh one.
fn copy_to_clipboard(state: &mut State, text: String) {
    let Some(clipboard) = clipboard_handle(state) else {
        return;
    };
    if let Err(err) = clipboard.set_text(text) {
        eprintln!("stoatty: failed to copy selection to clipboard: {err}");
        state.clipboard = None;
    }
}

/// The current selection's text for a copy, or `None` when nothing non-empty is
/// selected. Reads the selection without clearing it, so the highlight persists
/// for a later re-copy.
fn selection_copy_text(streams: &FairMutex<WindowStreams>) -> Option<String> {
    streams
        .lock()
        .primary
        .selection_text()
        .filter(|t| !t.is_empty())
}

#[cfg(test)]
mod tests {
    use super::{
        ActivePool, AnchoredCursor, ExtendedWindow, ForceFull, FrameOutcome, Host, Input,
        IpcMouseButton, MAX_EXTENDED_WINDOWS, MouseButton, MouseKind, PendingResize, PoolCompose,
        PoolView, PtyWrite, TermEvent, Visibility, WindowIpcEvent, WindowOpenVerdict, ZoomRoute,
        app_has_focus, apply_scale_change, aux_content_hash, aux_drag_event, aux_geometry_hash,
        aux_pool_composite, bell_should_ring, classify_window_open, compose_aux_grid, earliest,
        fit_aux, fit_extended, fit_screen, forced_damage, gesture_cell, grid_pixels,
        grid_window_size, inset_anchor, install_window_screen, net_font_step, next_screen_wake,
        notification_should_show, pointer_pool_at, pointer_pool_cell, pool_cell, pool_composite,
        pool_drag, pool_drag_reports, pool_grid_reports, pool_mouse_event, pool_press,
        pool_release, refit_screen_cells, report_pool_grids, request_due_frames, resized_event,
        screen_mut, selection_copy_text, side_button_event, snap_shift_to_pixels, step_popovers,
        swallow_super_combo, sync_row_anchor, update_cell_pixels, wheel_upstream, zoom_route,
    };
    #[cfg(unix)]
    use super::{
        AtomicBool, Ordering, PathBuf, UnixListener, WindowSocket, serve_window_events,
        window_socket_path,
    };
    use crate::{
        anim::{
            EASE_BASELINE_FRAME, FrameProjection, POPOVER_DWELL, PoolAnim, PoolFrame,
            PopoverScroll, project_frame,
        },
        headless::HeadlessHost,
        input::{alternate_scroll_bytes, sgr_motion_bytes, sgr_wheel_bytes},
        screen::{PRIMARY_WINDOW, Screen},
    };
    use alacritty_terminal::sync::FairMutex;
    use std::{
        collections::BTreeMap,
        sync::{Arc, mpsc},
        time::{Duration, Instant},
    };
    use stoatty_protocol::command::{
        FillCommand, HelloCommand, IdentReply, PoolAnchorCommand, PoolDropCommand, PoolKind,
        PoolRegionCommand, ScrollCommand, WindowOpenCommand, encode_fill, encode_fill_end,
        encode_hello, encode_ident_reply, encode_pool_anchor, encode_pool_drop, encode_pool_region,
        encode_scroll, encode_window_open,
    };
    use stoatty_render::{
        gpu::{FontConfig, GpuContext, PoolCell, headless_gpu},
        render::{self, GridLayout},
    };
    use stoatty_term::{
        grid::{Damage, DocumentOffset, Grid, PoolRegion},
        streams::WindowStreams,
        term::Terminal,
        theme::Theme,
    };
    use winit::keyboard::ModifiersState;

    /// A grid of 24-pixel rows whose last row sits on the uniform pitch, so a
    /// composite's scissor covers its region's rows at that pitch.
    const FLOORED: GridLayout = GridLayout {
        rows: 10,
        cols: 10,
        bottom_row_y: 216.0,
    };

    /// A frame that never reached the screen took its rows with it: the
    /// projection reported them and the terminal forgot them, so nothing names
    /// them again. Widening the next frame to everything is what puts them
    /// back.
    #[test]
    fn a_forced_frame_covers_the_whole_grid() {
        let one_row = || Damage::Partial(vec![Some((0, 3))]);

        assert!(
            matches!(forced_damage(true, one_row()), Damage::Full),
            "a forced frame redraws every row, not the one the projection named"
        );
        assert!(
            matches!(
                forced_damage(false, one_row()),
                Damage::Partial(rows) if rows == vec![Some((0, 3))]
            ),
            "an ordinary frame draws exactly what the projection reported"
        );
    }

    /// The latch holds a skipped frame's debt until one frame pays it, and no
    /// longer. Holding it past that would redraw everything forever; dropping
    /// it early would leave the stale rows the skip left behind.
    #[test]
    fn a_skipped_frame_forces_the_next_frame_and_only_it() {
        let presented = FrameOutcome {
            presented: true,
            atlas_stale: false,
        };
        let mut latch = ForceFull::default();
        assert!(!latch.take(), "nothing forces a frame before one skips");

        assert!(
            latch.arm(FrameOutcome::SKIPPED),
            "a skipped frame arms the latch and asks for the frame that pays it"
        );
        assert!(latch.take(), "that frame redraws everything");
        assert!(!latch.take(), "and the one after it goes back to normal");

        assert!(
            !latch.arm(presented),
            "a frame that reached the screen leaves nothing owing"
        );
        assert!(!latch.take());
    }

    /// A projection that reported nothing still has to widen when forced.
    /// Passing the empty damage through would leave the stale rows alone, which
    /// is the state the latch exists to leave behind.
    /// A popover resting at an end must report no motion, or the loop keeps
    /// presenting through the rest and the rest buys nothing. It still has to
    /// name when the loop comes back, since nothing else will ask.
    #[test]
    fn a_resting_popover_asks_for_a_wake_rather_than_a_frame() {
        let now = Instant::now();
        let (mut scrolls, mut offsets) = (Vec::new(), Vec::new());

        // One row of overflow, stepped until it settles at the bottom.
        let mut answer = (true, None);
        for _ in 0..64 {
            answer = step_popovers(
                &mut scrolls,
                &mut offsets,
                &[Some(1.0)],
                EASE_BASELINE_FRAME,
                now,
            );
            if !answer.0 {
                break;
            }
        }

        assert_eq!(
            (answer, offsets.as_slice()),
            ((false, Some(now + POPOVER_DWELL)), [1.0].as_slice()),
            "settled at the bottom, it asks for a wake and no frame",
        );
    }

    /// One popover resting does not excuse the loop from a frame another one
    /// still wants, and an overlay whose content fits asks for nothing at all.
    #[test]
    fn a_gliding_popover_still_asks_for_the_next_frame() {
        let now = Instant::now();
        let (mut scrolls, mut offsets) = (Vec::new(), Vec::new());
        let resting = PopoverScroll {
            offset: 4.0,
            down: true,
            dwell_until: Some(now + POPOVER_DWELL),
        };
        // The third is left scrolled from when its content was longer, so the
        // reset an overlay that now fits gets is visible.
        let shrunk = PopoverScroll {
            offset: 3.0,
            down: false,
            dwell_until: None,
        };
        scrolls.extend([resting, PopoverScroll::default(), shrunk]);

        let answer = step_popovers(
            &mut scrolls,
            &mut offsets,
            &[Some(4.0), Some(4.0), None],
            EASE_BASELINE_FRAME,
            now,
        );

        assert_eq!(
            (answer, offsets[0], offsets[2]),
            ((true, Some(now + POPOVER_DWELL)), 4.0, 0.0),
            "the glider asks for the frame, the rester for the wake, the fitter for neither",
        );
    }

    /// Several things can want the loop back at once and it wakes once, so it
    /// has to wait for the first of them and let the later one ask again.
    #[test]
    fn the_earliest_wake_is_the_one_waited_for() {
        let now = Instant::now();
        let later = now + Duration::from_secs(1);

        assert_eq!(
            (
                earliest(Some(now), Some(later)),
                earliest(Some(later), Some(now)),
                earliest(Some(now), None),
                earliest(None, Some(now)),
                earliest(None, None),
            ),
            (Some(now), Some(now), Some(now), Some(now), None),
            "whichever deadline comes first, in either order, and none from none",
        );
    }

    /// A screen's popover turn and stroke start each ask for a frame once their
    /// instant arrives, and each clears so it asks only once.
    #[test]
    fn a_due_wake_asks_for_one_frame_and_clears() {
        let (mut screen, host) = offscreen_screen(20, 4, 1.0);
        let now = Instant::now();
        let ahead = now + Duration::from_secs(60);
        screen.popover_wake = Some(now);
        screen.sketch_wake = Some(ahead);
        let wakes = |screen: &Screen| {
            (
                screen.popover_wake,
                screen.sketch_wake,
                next_screen_wake(screen),
            )
        };

        let before = wakes(&screen);
        request_due_frames(&mut screen, now);
        let popover_due = (wakes(&screen), host.take_redraw());
        request_due_frames(&mut screen, ahead);
        let sketch_due = (wakes(&screen), host.take_redraw());
        request_due_frames(&mut screen, ahead);

        assert_eq!(
            (before, popover_due, sketch_due, host.take_redraw()),
            (
                (Some(now), Some(ahead), Some(now)),
                ((None, Some(ahead), Some(ahead)), true),
                ((None, None, None), true),
                false,
            ),
            "the next wake is the earliest left, each one clears and asks for a \
             frame at its instant, and nothing due asks for nothing",
        );
    }

    /// The loop folds three deadlines into the one wait it can make: a
    /// synchronized update's flush, a resting popover's turn, and a delayed
    /// stroke's start. A stroke waiting out its delay is not animating, so
    /// dropping it from the fold leaves it never starting on an idle screen.
    #[test]
    fn a_delayed_stroke_joins_the_deadlines_the_loop_waits_on() {
        let now = Instant::now();
        let (soon, later) = (
            now + Duration::from_millis(50),
            now + Duration::from_secs(1),
        );
        let fold = |deadline, popover, sketch| earliest(deadline, earliest(popover, sketch));

        assert_eq!(
            (
                fold(Some(later), Some(later), Some(soon)),
                fold(None, None, Some(soon)),
                fold(Some(soon), None, Some(later)),
                fold(None, None, None),
            ),
            (Some(soon), Some(soon), Some(soon), None),
            "the earliest of the three wins, whichever one it is",
        );

        // Every aux window folds into the same wait, so one window's delayed
        // stroke is not left waiting on another's.
        let across = |windows: &[Option<Instant>]| {
            windows
                .iter()
                .fold(None, |wake, window| earliest(wake, *window))
        };
        assert_eq!(
            (
                across(&[Some(later), None, Some(soon)]),
                across(&[Some(soon), Some(later)]),
                across(&[None, None]),
                across(&[]),
            ),
            (Some(soon), Some(soon), None, None),
            "in any order, and none from a window list with nothing pending",
        );
    }

    #[test]
    fn a_forced_frame_widens_even_an_empty_projection() {
        assert!(matches!(
            forced_damage(true, Damage::Partial(Vec::new())),
            Damage::Full
        ));
    }

    /// A pool drawing a composite over its own region hides the base beneath it
    /// whole, so where the base holds that pool is not an input to anything on
    /// screen. A glide moves the target every tick, and reading it would cost a
    /// full recompose and a full-damage render on each of them.
    #[test]
    fn a_covered_pool_s_target_is_not_read() {
        let (mut pool, covered) = gliding_pool();
        let before = aux_content_hash(&[pool], &covered);

        pool.scroll_target = DocumentOffset {
            page: 3,
            fraction: 0.25,
        };
        assert_eq!(
            aux_content_hash(&[pool], &covered),
            before,
            "the target of a pool an overlay covers moves nothing",
        );
        assert_ne!(
            aux_content_hash(&[pool], &[]),
            before,
            "and the same move on an uncovered pool is what the base rests on",
        );
    }

    /// A glide costs one recompose as it starts and one as it settles, and none
    /// in between. Entering and leaving the covered set is what moves the hash
    /// at each end, and the settle is the catch-up: the pool drops its composite
    /// onto a base that has to hold where the glide left it.
    #[test]
    fn a_glide_moves_the_hash_at_each_end_and_not_between() {
        let (mut pool, covered) = gliding_pool();
        let at_rest = aux_content_hash(&[pool], &[]);

        // The wheel moves the target and the pool takes a composite, both on the
        // frame the glide starts.
        pool.scroll_target = DocumentOffset {
            page: 5,
            fraction: 0.0,
        };
        let starting = aux_content_hash(&[pool], &covered);
        assert_ne!(at_rest, starting, "the base is composed at the destination");

        // Every tick after moves the target again and reads none of it.
        pool.scroll_target = DocumentOffset {
            page: 5,
            fraction: 0.5,
        };
        assert_eq!(
            aux_content_hash(&[pool], &covered),
            starting,
            "a tick under the overlay costs nothing",
        );

        assert_ne!(
            aux_content_hash(&[pool], &[]),
            starting,
            "and the settle is read, so the base catches up to the landing",
        );
    }

    /// Output arriving mid-glide lands under a composite that hides the base,
    /// so the base takes it on the settle, in the frame that reveals it.
    #[test]
    fn a_covered_pool_s_output_reaches_the_base_as_it_settles() {
        let (pool, covered) = gliding_pool();
        let before = aux_content_hash(&[pool], &covered);

        let mut printed = pool;
        printed.content_version = pool.content_version + 1;
        assert_eq!(
            aux_content_hash(&[printed], &covered),
            before,
            "content arriving under an overlay moves nothing",
        );
        assert_ne!(
            aux_content_hash(&[printed], &[]),
            aux_content_hash(&[pool], &[]),
            "and the settle reads it, so the base catches up to the output",
        );
    }

    /// The two hashes divide the compose's inputs between them, because what
    /// moved decides how much of the frame the recompose costs. Where the pools
    /// sit is the half that makes the grid go back to the window background and
    /// every row rebuild.
    #[test]
    fn the_two_hashes_split_where_the_pools_sit_from_what_they_hold() {
        let (pool, covered) = gliding_pool();
        let (geometry, content) = (
            aux_geometry_hash(&[pool], 24, 80),
            aux_content_hash(&[pool], &covered),
        );

        let mut moved = pool;
        moved.region.top += 1;
        assert_ne!(
            aux_geometry_hash(&[moved], 24, 80),
            geometry,
            "a region that moved uncovers base the pool no longer draws over",
        );
        assert_eq!(
            aux_content_hash(&[moved], &covered),
            content,
            "and says nothing about what the pool holds",
        );

        assert_ne!(
            aux_geometry_hash(&[pool], 25, 80),
            geometry,
            "so does a window that resized",
        );

        let mut printed = pool;
        printed.content_version = pool.content_version + 1;
        printed.scroll_target = DocumentOffset {
            page: 9,
            fraction: 0.0,
        };
        assert_eq!(
            aux_geometry_hash(&[printed], 24, 80),
            geometry,
            "while new content and a new target leave every rectangle where it was",
        );
        assert_ne!(
            aux_content_hash(&[printed], &[]),
            content,
            "and are read by the half that overwrites those rectangles in place",
        );
    }

    /// A geometry move changes which cells any pool covers, so the grid goes
    /// back to the window background first. A content move leaves every
    /// rectangle where it was, so the cells stand and the pools overwrite them,
    /// which is what makes the row compare below worth anything.
    #[test]
    fn a_full_compose_blanks_the_grid_and_a_partial_one_overwrites_it() {
        let (terminal, pools) = composed_pool(b"aa");
        let (mut grid, mut scratch) = (Grid::new(4, 4), Grid::new(1, 1));

        // A cell outside every region, which only a blanking compose clears.
        grid.get_mut(3, 3).ch = 'x';
        compose_aux_grid(
            &terminal,
            &pools,
            &mut grid,
            &mut scratch,
            4,
            4,
            &mut Damage::Full,
        );
        assert_eq!(
            (grid.get(0, 0).ch, grid.get(3, 3).ch),
            ('a', ' '),
            "the pool lands and the cell no pool covers goes back to background",
        );

        grid.get_mut(3, 3).ch = 'x';
        let mut damage = Damage::Partial(vec![None; 4]);
        compose_aux_grid(
            &terminal,
            &pools,
            &mut grid,
            &mut scratch,
            4,
            4,
            &mut damage,
        );
        assert_eq!(
            (grid.get(0, 0).ch, grid.get(3, 3).ch),
            ('a', 'x'),
            "an in-place compose touches only what the pools cover",
        );
        assert_eq!(
            marked_rows(&damage),
            Vec::<usize>::new(),
            "and marks nothing, since every row came back as it was",
        );
    }

    /// The rows a pool overwrites with the bytes they already held are the ones
    /// worth not rebuilding, which is the whole point of composing in place.
    #[test]
    fn an_in_place_compose_marks_only_the_rows_that_changed() {
        let (mut terminal, pools) = composed_pool(b"aa\r\nbb");
        let (mut grid, mut scratch) = (Grid::new(4, 4), Grid::new(1, 1));
        compose_aux_grid(
            &terminal,
            &pools,
            &mut grid,
            &mut scratch,
            4,
            4,
            &mut Damage::Full,
        );

        fill_page(&mut terminal, 1, 0, b"aa\r\nzz");
        let mut damage = Damage::Partial(vec![None; 4]);
        compose_aux_grid(
            &terminal,
            &pools,
            &mut grid,
            &mut scratch,
            4,
            4,
            &mut damage,
        );

        assert_eq!(grid.get(1, 0).ch, 'z', "the row that changed is written");
        assert_eq!(
            marked_rows(&damage),
            vec![1],
            "and it is the only one marked",
        );
    }

    /// A resized grid holds nothing the compare could read, so the compose says
    /// so however little the caller thought had moved.
    #[test]
    fn a_compose_that_resizes_damages_the_whole_grid() {
        let (terminal, pools) = composed_pool(b"aa");
        let (mut grid, mut scratch) = (Grid::new(2, 2), Grid::new(1, 1));

        let mut damage = Damage::Partial(vec![None; 4]);
        compose_aux_grid(
            &terminal,
            &pools,
            &mut grid,
            &mut scratch,
            4,
            4,
            &mut damage,
        );

        assert!(
            matches!(damage, Damage::Full),
            "a grid that came back a different size has no clean rows to keep",
        );
    }

    /// A scaled pool's own composite draws its region, so the base holds none
    /// of its cells. At the live cell, its four-column grid paints past its
    /// two-column region.
    #[test]
    fn the_aux_base_holds_no_cells_of_a_scaled_pool() {
        let mut terminal = Terminal::new(4, 8, Theme::default());
        terminal.advance(&encode_pool_region(&PoolRegionCommand {
            pool: 1,
            top: 0,
            left: 0,
            width: 2,
            height: 2,
            window: 1,
            kind: PoolKind::Scaled {
                scale: 128,
                rows: 4,
                cols: 4,
            },
            dim: 0,
            resident: true,
            inset: [0, 0],
        }));
        fill_page(&mut terminal, 1, 0, b"abcd");
        fill_page(&mut terminal, 1, 1, b"....");
        let pools = terminal.window_pools(1);
        let (mut grid, mut scratch) = (Grid::new(4, 8), Grid::new(1, 1));

        compose_aux_grid(
            &terminal,
            &pools,
            &mut grid,
            &mut scratch,
            4,
            8,
            &mut Damage::Full,
        );

        let rows: Vec<String> = (0..grid.rows())
            .map(|row| grid.row(row).iter().map(|cell| cell.ch).collect())
            .collect();
        assert_eq!(
            rows,
            vec![" ".repeat(8); 4],
            "no cell of the scaled pool lands"
        );
    }

    /// A terminal holding one two-row pool with `text` painted into its first
    /// page, and the view of it a compose reads.
    fn composed_pool(text: &[u8]) -> (Terminal, Vec<PoolView>) {
        let mut terminal = Terminal::new(4, 4, Theme::default());
        terminal.advance(&encode_pool_region(&PoolRegionCommand {
            pool: 1,
            top: 0,
            left: 0,
            width: 2,
            height: 2,
            window: 1,
            kind: PoolKind::Grid,
            dim: 0,
            resident: false,
            inset: [0, 0],
        }));
        // A two-row page, and the one below it, since the compose spans a row
        // more than the region is tall.
        fill_page(&mut terminal, 1, 0, text);
        fill_page(&mut terminal, 1, 1, b"..");

        let pools = vec![PoolView {
            id: 1,
            region: PoolRegion {
                pool: 1,
                window: 1,
                top: 0,
                left: 0,
                width: 2,
                height: 2,
                kind: PoolKind::Grid,
                dim: 0,
                resident: false,
                inset: [0, 0],
            },
            scroll_target: DocumentOffset::default(),
            cursor_anchor: None,
            anchor: None,
            pointer_pixels: false,
            content_version: 0,
            grid: (2, 2),
            serial: 0,
        }];
        (terminal, pools)
    }

    fn fill_page(terminal: &mut Terminal, pool: u32, index: u64, text: &[u8]) {
        let mut stream = encode_fill(&FillCommand { pool, index });
        stream.extend_from_slice(text);
        stream.extend_from_slice(&encode_fill_end());
        terminal.advance(&stream);
    }

    /// The rows a partial damage names, ascending.
    fn marked_rows(damage: &Damage) -> Vec<usize> {
        match damage {
            Damage::Full => Vec::new(),
            Damage::Partial(rows) => rows
                .iter()
                .enumerate()
                .filter(|(_, row)| row.is_some())
                .map(|(at, _)| at)
                .collect(),
        }
    }

    /// A pool at rest, and the one entry that says an overlay covers it.
    fn gliding_pool() -> (PoolView, Vec<ActivePool>) {
        let region = PoolRegion {
            pool: 1,
            window: 1,
            top: 0,
            left: 0,
            width: 40,
            height: 12,
            kind: PoolKind::Grid,
            dim: 0,
            resident: false,
            inset: [0, 0],
        };
        let pool = PoolView {
            id: 1,
            region,
            scroll_target: DocumentOffset::default(),
            cursor_anchor: None,
            anchor: None,
            pointer_pixels: false,
            content_version: 7,
            grid: (12, 40),
            serial: 0,
        };
        let covered = vec![ActivePool {
            id: 1,
            region,
            frac: 0.0,
            content_changed: false,
            scrolled_rows: Some(0),
        }];
        (pool, covered)
    }

    /// A pool whose target sits away from where it eased to glides this frame,
    /// so it composites and counts as moved.
    #[test]
    fn a_pool_away_from_its_target_glides() {
        let mut terminal = pooled_terminal(&[(1, 0, 4)]);
        scroll_pool(&mut terminal, 1, 1, 0);
        let mut frame = PoolFrame::default();
        frame.anims.insert(1, PoolAnim::new(0.0));

        let projection = project(&mut terminal, &mut frame);

        assert_eq!(
            (active_ids(&projection), projection.glided),
            (vec![1], vec![1]),
            "the pool easing toward its target composites and moved",
        );
    }

    /// A pool anchored to a host that glided rides it at the host's eased
    /// scroll, clipped to the host's region.
    ///
    /// It composites beside the host although its own scroll holds still. No
    /// live frame ships mid-glide, so the base grid alone leaves its body where
    /// the last live frame drew it.
    #[test]
    fn an_anchored_pool_rides_a_gliding_host() {
        let mut terminal = anchored_terminal();
        scroll_pool(&mut terminal, 1, 1, 0);
        let mut frame = PoolFrame::default();
        frame.anims.insert(1, PoolAnim::new(0.0));

        let projection = project(&mut terminal, &mut frame);

        let host_region = PoolRegion {
            pool: 1,
            window: 0,
            top: 0,
            left: 0,
            width: 4,
            height: 4,
            kind: PoolKind::Grid,
            dim: 0,
            resident: false,
            inset: [0, 0],
        };
        let rides: Vec<_> = projection
            .rides
            .iter()
            .map(|ride| (ride.pool, ride.top_rows, ride.host_scroll, ride.host_region))
            .collect();
        assert_eq!(
            rides,
            [(2, 1.5, frame.anims[&1].scroll, host_region)],
            "pool 2 rides its gliding host",
        );
        assert_eq!(
            active_ids(&projection),
            [1, 2],
            "the ridden pool composites beside its host",
        );
    }

    #[test]
    fn an_anchored_pool_over_a_still_host_does_not_ride() {
        let mut terminal = anchored_terminal();
        let mut frame = PoolFrame::default();

        let projection = project(&mut terminal, &mut frame);

        assert_eq!(
            (projection.rides.len(), active_ids(&projection)),
            (0, Vec::new()),
            "a host at rest carries nothing, so nothing composites",
        );
    }

    #[test]
    fn a_pool_the_terminal_dropped_loses_its_animation() {
        let mut terminal = pooled_terminal(&[(1, 0, 4)]);
        let mut frame = PoolFrame::default();
        frame.anims.insert(9, PoolAnim::new(0.0));

        project(&mut terminal, &mut frame);

        assert_eq!(
            frame.anims.keys().copied().collect::<Vec<_>>(),
            [1],
            "pool 9 is gone, and the listed pool gains its state",
        );
    }

    /// A pool dropped and declared again in one batch is a new pool, so it
    /// rests at the target it was declared with instead of gliding there from
    /// where the dropped pool stood.
    #[test]
    fn a_pool_declared_after_its_drop_starts_at_its_target() {
        let mut terminal = pooled_terminal(&[(1, 0, 4)]);
        let mut frame = PoolFrame::default();
        project(&mut terminal, &mut frame);

        let mut batch = encode_pool_drop(&PoolDropCommand { pool: 1 });
        batch.extend(encode_pool_region(&PoolRegionCommand {
            pool: 1,
            top: 0,
            left: 0,
            width: 4,
            height: 4,
            window: 0,
            kind: PoolKind::Grid,
            dim: 0,
            resident: false,
            inset: [0, 0],
        }));
        batch.extend(encode_scroll(&ScrollCommand {
            pool: 1,
            page: 2,
            fraction: 0,
        }));
        terminal.advance(&batch);
        let projection = project(&mut terminal, &mut frame);

        assert_eq!(
            (frame.anims[&1].scroll, projection.glided),
            (2.0, Vec::new()),
            "the declared pool rests at its target, and nothing glides",
        );
    }

    /// 0.375 pages in the protocol's 1/65536ths of a page. On a four-row pool
    /// that is row 1.5, so a pool at rest there sits between two rows.
    const BETWEEN_ROWS: u16 = 3 << 13;

    /// A pool riding a host that rests between two rows composites beside it,
    /// and neither asks for a frame, since nothing on screen moves.
    #[test]
    fn a_pool_riding_a_resting_host_asks_for_no_frame() {
        let mut terminal = anchored_terminal();
        scroll_pool(&mut terminal, 1, 0, BETWEEN_ROWS);
        let mut frame = PoolFrame::default();

        let projection = project(&mut terminal, &mut frame);

        assert_eq!(
            (
                projection.pool_easing,
                ride_ids(&projection),
                active_ids(&projection)
            ),
            (false, vec![2], vec![1, 2]),
            "the ride composites over the resting host with no frame request",
        );
    }

    /// The same ride over a host that glides keeps the frames coming, from the
    /// host's own motion.
    #[test]
    fn a_pool_riding_a_gliding_host_asks_for_frames() {
        let mut terminal = anchored_terminal();
        scroll_pool(&mut terminal, 1, 2, 0);
        let mut frame = PoolFrame::default();
        frame.anims.insert(1, PoolAnim::new(0.375));

        let projection = project(&mut terminal, &mut frame);

        assert_eq!(
            (projection.pool_easing, ride_ids(&projection)),
            (true, vec![2]),
            "the gliding host asks for frames, and the ride holds",
        );
    }

    /// A terminal pool composites on every frame at rest, and composes again
    /// only when its page changes, naming the rows the compose rewrote. It never
    /// glides, so it asks for no frames and moves nothing that rides it.
    #[test]
    fn a_terminal_pool_composites_without_a_glide() {
        let mut terminal = terminal_pooled(b"ab");
        let mut frame = PoolFrame::default();
        let mut step = |terminal: &mut Terminal| {
            let projection = project(terminal, &mut frame);
            (
                tiles(&projection),
                projection.pool_easing,
                projection.glided,
                row_text(&frame.anims[&1].document_grid),
                frame.anims[&1].changed_rows.clone(),
            )
        };

        let first = step(&mut terminal);
        let again = step(&mut terminal);
        fill_page(&mut terminal, 1, 0, b"cd");
        let refilled = step(&mut terminal);

        assert_eq!(
            [first, again, refilled],
            [
                (vec![(1, true)], false, vec![], "ab".to_owned(), vec![0, 1]),
                (vec![(1, false)], false, vec![], "ab".to_owned(), vec![]),
                (vec![(1, true)], false, vec![], "cd".to_owned(), vec![0]),
            ],
            "the pool composites every frame and composes a new page's changed rows",
        );
    }

    /// A re-declare that changes only the dim keeps the page the pool holds, so
    /// the next frame composites that page again with nothing new to build,
    /// faded by the new dim.
    #[test]
    fn a_redeclare_with_another_dim_composites_the_held_page_faded() {
        let mut terminal = terminal_pooled(b"ab");
        let mut frame = PoolFrame::default();
        project(&mut terminal, &mut frame);

        declare_terminal_pool(&mut terminal, 64);
        let projection = project(&mut terminal, &mut frame);
        let grid = &frame.anims[&1].document_grid;
        let dims: Vec<f32> = projection
            .active
            .iter()
            .map(|pool| pool_composite(pool, grid, None, None, [12.0, 24.0], FLOORED, 1.0, 10).dim)
            .collect();

        assert_eq!(
            (tiles(&projection), row_text(grid), dims),
            (vec![(1, false)], "ab".to_owned(), vec![64.0 / 255.0]),
            "the held page composites unchanged, faded by the new dim",
        );
    }

    /// A page whose content only scrolled changes the composite, though every
    /// row matches the page once the composite slides, and the tile reports the
    /// slide. A page filled back to what the composite holds changes nothing,
    /// though its version moved.
    #[test]
    fn a_terminal_pool_composite_changes_when_its_page_scrolls() {
        let mut terminal = terminal_pooled(b"ab\r\ncd");
        let mut frame = PoolFrame::default();
        project(&mut terminal, &mut frame);
        let mut step = |terminal: &mut Terminal| {
            let projection = project(terminal, &mut frame);
            let scrolled = projection.active.iter().map(|pool| pool.scrolled_rows);
            (
                tiles(&projection),
                scrolled.collect::<Vec<_>>(),
                frame.anims[&1].changed_rows.clone(),
            )
        };

        fill_page(&mut terminal, 1, 0, b"cd");
        let scrolled = step(&mut terminal);
        fill_page(&mut terminal, 1, 0, b"xy");
        fill_page(&mut terminal, 1, 0, b"cd");
        let restored = step(&mut terminal);

        assert_eq!(
            [scrolled, restored],
            [
                (vec![(1, true)], vec![Some(1)], vec![]),
                (vec![(1, false)], vec![None], vec![])
            ],
            "a slide alone changes the composite, and a page back where it was changes nothing",
        );
    }

    /// A cell size change empties a terminal pool's page until the program
    /// paints it again, and the pool holds its last composite meanwhile rather
    /// than leaving the live grid to show through.
    #[test]
    fn a_terminal_pool_holds_its_composite_while_its_page_refills() {
        let mut terminal = terminal_pooled(b"ab");
        let mut frame = PoolFrame::default();
        project(&mut terminal, &mut frame);

        terminal.set_cell_pixels(10, 20);
        terminal.set_terminal_cell_pixels(5, 10);
        let projection = project(&mut terminal, &mut frame);

        assert_eq!(
            (tiles(&projection), row_text(&frame.anims[&1].document_grid)),
            (vec![(1, false)], "ab".to_owned()),
            "the emptied page composites what it held before",
        );
    }

    /// A terminal pool that a full-screen program left declared composites
    /// nothing once the terminal is back on the primary screen, where the shell
    /// draws.
    #[test]
    fn a_terminal_pool_composites_only_on_the_alternate_screen() {
        let mut terminal = terminal_pooled(b"ab");
        let mut frame = PoolFrame::default();
        let held = tiles(&project(&mut terminal, &mut frame));

        terminal.advance(b"\x1b[?1049l");
        let left = tiles(&project(&mut terminal, &mut frame));

        assert_eq!(
            (held, left),
            (vec![(1, true)], vec![]),
            "the pool composites while the program holds the screen",
        );
    }

    /// The scale factor goes into each ident reply in thousandths, so a program
    /// learns the ratio of its logical px to a physical px of a cell.
    #[test]
    fn update_cell_pixels_records_the_display_scale() {
        let mut terminal = Terminal::new(4, 8, Theme::default());
        let ident = IdentReply {
            pid: 1,
            log_id: String::new(),
            hostname: String::new(),
            version: String::new(),
            protocol: stoatty_protocol::PROTOCOL_VERSION,
            scale: 0,
        };
        terminal.set_ident(ident.clone());
        update_cell_pixels(&mut terminal, 20, 20, 1.25);
        terminal.advance(&encode_hello(&HelloCommand {
            pid: 2,
            log_id: String::new(),
            hostname: String::new(),
            version: String::new(),
            protocol: stoatty_protocol::PROTOCOL_VERSION,
        }));

        assert_eq!(
            terminal.take_responses(),
            encode_ident_reply(&IdentReply {
                scale: 1250,
                ..ident
            }),
        );
    }

    /// A `resized` report states the window's cell in physical px and its
    /// display scale in thousandths.
    #[test]
    fn a_resized_report_states_the_cell_and_the_scale() {
        let cell = render::cell_size(14, 1.25).map(|side| side.round() as u16);

        assert_eq!(
            resized_event(3, 80, 24, 14, 1.25),
            WindowIpcEvent::Resized {
                window: 3,
                cols: 80,
                rows: 24,
                cell: (cell[0], cell[1]),
                scale: 1250,
            },
        );
    }

    /// A terminal pool reports its grid once when it appears, again when a font
    /// change moves it, and again when it is declared after a retire.
    #[test]
    fn a_terminal_pool_reports_its_grid() {
        let terminal = FairMutex::new(terminal_pooled(b"ab"));
        let mut reported = BTreeMap::new();
        let mut reports = |font_size, terminal_font_size| {
            update_cell_pixels(&mut terminal.lock(), font_size, terminal_font_size, 1.0);
            pool_grid_reports(0, &terminal.lock().pools(), &mut reported)
        };
        let sized = |cols, rows| {
            vec![WindowIpcEvent::PoolSized {
                window: 0,
                pool: 1,
                cols,
                rows,
            }]
        };

        // Twenty points is a 12 by 24 cell and ten points a 6 by 12 one, so the
        // four by two region holds eight by four terminal cells.
        let declared = reports(20, 10);
        let held = reports(20, 10);
        let stepped = reports(20, 20);
        terminal
            .lock()
            .advance(&encode_pool_drop(&PoolDropCommand { pool: 1 }));
        let retired = reports(20, 20);
        declare_terminal_pool(&mut terminal.lock(), 0);
        let redeclared = reports(20, 20);

        // A 40 pixel surface of 24 pixel rows hangs its second row from y 16,
        // so the region's two rows span 40 pixels, which hold one terminal row
        // of 24.
        let mut anchor_reports = || {
            let anchor = GridLayout {
                rows: 2,
                cols: 8,
                bottom_row_y: 16.0,
            };
            sync_row_anchor(&mut terminal.lock(), anchor);
            pool_grid_reports(0, &terminal.lock().pools(), &mut reported)
        };
        let anchored = anchor_reports();
        let reanchored = anchor_reports();

        assert_eq!(
            [
                declared, held, stepped, retired, redeclared, anchored, reanchored
            ],
            [
                sized(8, 4),
                vec![],
                sized(4, 2),
                vec![],
                sized(4, 2),
                sized(4, 1),
                vec![]
            ],
            "each grid the program has not heard reports once",
        );
    }

    /// A terminal pool composites at the terminal font size over its own region
    /// and leaves its cells of the clear color to the clear. A grid pool
    /// composites at the live grid's size and paints every cell. Each fades by
    /// its region's dim.
    #[test]
    fn a_terminal_pool_composites_at_the_terminal_font_size() {
        let grid = Grid::new(1, 1);
        let drawn = |kind, dim| {
            let tile = ActivePool {
                id: 1,
                region: PoolRegion {
                    pool: 1,
                    window: 0,
                    top: 1,
                    left: 2,
                    width: 4,
                    height: 2,
                    kind,
                    dim,
                    resident: kind == PoolKind::Terminal,
                    inset: [0, 0],
                },
                frac: 0.0,
                content_changed: true,
                scrolled_rows: None,
            };
            let composite =
                pool_composite(&tile, &grid, None, None, [12.0, 24.0], FLOORED, 1.0, 10);
            (
                composite.cell,
                composite.origin_cells,
                composite.scissor,
                composite.skip_clear,
                composite.dim,
            )
        };

        assert_eq!(
            (drawn(PoolKind::Terminal, 51), drawn(PoolKind::Grid, 0)),
            (
                (PoolCell::Font(10), [2.0, 1.0], [24, 24, 48, 48], true, 0.2),
                (PoolCell::Live, [2.0, 1.0], [24, 24, 48, 48], false, 0.0)
            ),
            "only the terminal pool takes its size and skips the clear, both cover the \
             region, and each fades by its region's dim",
        );
    }

    /// A scaled pool composites at its scale over its own region and paints
    /// every cell. Its glide shift counts rows of its own 12-pixel cell, so a
    /// shift of 0.3 rows snaps to 4 of those pixels where the live 24-pixel cell
    /// takes 7.
    #[test]
    fn a_scaled_pool_composites_at_its_scale() {
        let grid = Grid::new(1, 1);
        let tile = ActivePool {
            id: 1,
            region: PoolRegion {
                pool: 1,
                window: 0,
                top: 1,
                left: 2,
                width: 4,
                height: 2,
                kind: PoolKind::Scaled {
                    scale: 128,
                    rows: 4,
                    cols: 8,
                },
                dim: 0,
                resident: true,
                inset: [0, 0],
            },
            frac: 0.3,
            content_changed: true,
            scrolled_rows: None,
        };
        let composite = pool_composite(&tile, &grid, None, None, [12.0, 24.0], FLOORED, 1.0, 10);

        assert_eq!(
            (
                composite.cell,
                composite.origin_cells,
                composite.scissor,
                composite.skip_clear,
                composite.shift_rows,
            ),
            (
                PoolCell::Scaled(128),
                [2.0, 1.0],
                [24, 24, 48, 48],
                false,
                -4.0 / 12.0
            ),
        );
    }

    /// A pool's inset moves the composite's origin and the left and the top of
    /// its scissor in by whole pixels at the display scale, and the scissor's
    /// right and bottom stay on the region's cells. A region at cell 10, 4 that
    /// is 20 by 6 cells with the inset 12, 5 starts at pixel 102, 77 on a 9 by
    /// 18 px cell at scale 1, and at pixel 204, 154 on an 18 by 36 px cell at
    /// scale 2. At scale 1.25 the inset 5, 6 comes to 6.25 and 7.5 px, which
    /// round to the nearest pixels, 6 and 8. No inset leaves the composite on
    /// the region's first cell.
    #[test]
    fn a_pool_inset_moves_the_origin_and_the_scissor_by_whole_pixels() {
        let grid = Grid::new(1, 1);
        let placed = |inset, [cw, ch]: [f32; 2], scale| {
            let tile = ActivePool {
                id: 1,
                region: PoolRegion {
                    pool: 1,
                    window: 0,
                    top: 4,
                    left: 10,
                    width: 20,
                    height: 6,
                    kind: PoolKind::Grid,
                    dim: 0,
                    resident: false,
                    inset,
                },
                frac: 0.0,
                content_changed: true,
                scrolled_rows: None,
            };
            // The last row stands on the uniform pitch, so each row of the
            // region lies a whole cell under the one above it.
            let layout = GridLayout {
                rows: 12,
                cols: 40,
                bottom_row_y: 11.0 * ch,
            };
            let composite = pool_composite(&tile, &grid, None, None, [cw, ch], layout, scale, 10);
            (composite.origin_cells, composite.scissor)
        };

        assert_eq!(
            [
                placed([12, 5], [9.0, 18.0], 1.0),
                placed([12, 5], [18.0, 36.0], 2.0),
                placed([5, 6], [10.0, 20.0], 1.25),
                placed([0, 0], [9.0, 18.0], 1.0),
            ],
            [
                ([10.0 + 12.0 / 9.0, 4.0 + 5.0 / 18.0], [102, 77, 168, 103]),
                (
                    [10.0 + 24.0 / 18.0, 4.0 + 10.0 / 36.0],
                    [204, 154, 336, 206]
                ),
                ([10.0 + 6.0 / 10.0, 4.0 + 8.0 / 20.0], [106, 88, 194, 112]),
                ([10.0, 4.0], [90, 72, 180, 108]),
            ],
        );
    }

    /// A cursor anchored to a pool's first cell starts where the pool's
    /// composite starts its page, at whole and fractional scales, so the block
    /// covers the text it stands on through the glide and its settle.
    #[test]
    fn an_anchored_cursor_starts_at_the_pool_inset() {
        let grid = Grid::new(1, 1);
        let started = |inset, [cw, ch]: [f32; 2], scale| {
            let region = PoolRegion {
                pool: 1,
                window: 0,
                top: 4,
                left: 10,
                width: 20,
                height: 6,
                kind: PoolKind::Grid,
                dim: 0,
                resident: false,
                inset,
            };
            let tile = ActivePool {
                id: 1,
                region,
                frac: 0.0,
                content_changed: true,
                scrolled_rows: None,
            };
            let layout = GridLayout {
                rows: 12,
                cols: 40,
                bottom_row_y: 11.0 * ch,
            };
            let anchor = AnchoredCursor {
                pos: [10.0, 4.0],
                in_region: true,
                region,
                cell: (0, 10),
            };
            let composite = pool_composite(&tile, &grid, None, None, [cw, ch], layout, scale, 10);
            (
                inset_anchor(anchor, [cw, ch], scale).pos,
                composite.origin_cells,
            )
        };

        let starts = [
            started([12, 5], [9.0, 18.0], 1.0),
            started([12, 5], [18.0, 36.0], 2.0),
            started([5, 6], [10.0, 20.0], 1.25),
        ];
        assert_eq!(
            starts.map(|(cursor, _)| cursor),
            starts.map(|(_, page)| page)
        );
    }

    /// An aux window composites a scaled pool at its scale, with its glide shift
    /// snapped to its own 12-pixel cell, and a grid pool at the live cell, with
    /// its shift snapped to the live 24-pixel cell.
    #[test]
    fn an_aux_scaled_pool_composites_at_its_scale() {
        let grid = Grid::new(1, 1);
        let drawn = |kind| {
            let tile = ActivePool {
                id: 1,
                region: PoolRegion {
                    pool: 1,
                    window: 1,
                    top: 1,
                    left: 2,
                    width: 4,
                    height: 2,
                    kind,
                    dim: 0,
                    resident: true,
                    inset: [0, 0],
                },
                frac: 0.3,
                content_changed: true,
                scrolled_rows: None,
            };
            let composite = aux_pool_composite(&tile, &grid, [12.0, 24.0], FLOORED);
            (
                composite.cell,
                composite.origin_cells,
                composite.scissor,
                composite.shift_rows,
            )
        };
        let scaled = PoolKind::Scaled {
            scale: 128,
            rows: 4,
            cols: 8,
        };

        assert_eq!(
            (drawn(scaled), drawn(PoolKind::Grid)),
            (
                (
                    PoolCell::Scaled(128),
                    [2.0, 1.0],
                    [24, 24, 48, 48],
                    -4.0 / 12.0
                ),
                (PoolCell::Live, [2.0, 1.0], [24, 24, 48, 48], -7.0 / 24.0),
            ),
        );
    }

    /// A pool declared again under its id as a terminal pool drops what its
    /// glide held, which is a grid of another size.
    #[test]
    fn a_pool_declared_again_as_a_terminal_pool_drops_its_glide() {
        let mut terminal = pooled_terminal(&[(1, 0, 4)]);
        terminal.advance(b"\x1b[?1049h");
        terminal.set_cell_pixels(10, 20);
        terminal.set_terminal_cell_pixels(5, 10);
        scroll_pool(&mut terminal, 1, 1, 0);
        let mut frame = PoolFrame::default();
        frame.anims.insert(1, PoolAnim::new(0.0));
        let gliding = tiles(&project(&mut terminal, &mut frame));

        // Twice as many terminal cells fit the region on each axis, so its pages
        // are rebuilt empty, and the program has not painted the new one yet.
        terminal.advance(&encode_pool_region(&PoolRegionCommand {
            pool: 1,
            top: 0,
            left: 0,
            width: 4,
            height: 4,
            window: 0,
            kind: PoolKind::Terminal,
            dim: 0,
            resident: true,
            inset: [0, 0],
        }));
        let declared = tiles(&project(&mut terminal, &mut frame));

        assert_eq!(
            (gliding, declared),
            (vec![(1, true)], vec![]),
            "the terminal pool shows nothing until its own page is painted",
        );
    }

    /// A terminal on the alternate screen, as a full-screen program holds it,
    /// with terminal pool 1 over its top-left four by two cells and `text`
    /// painted into that pool's one page.
    fn terminal_pooled(text: &[u8]) -> Terminal {
        let mut terminal = Terminal::new(8, 8, Theme::default());
        terminal.advance(b"\x1b[?1049h");
        declare_terminal_pool(&mut terminal, 0);
        fill_page(&mut terminal, 1, 0, text);
        terminal
    }

    /// Declare terminal pool 1 over the top-left four by two cells, faded by
    /// `dim`.
    fn declare_terminal_pool(terminal: &mut Terminal, dim: u8) {
        terminal.advance(&encode_pool_region(&PoolRegionCommand {
            pool: 1,
            top: 0,
            left: 0,
            width: 4,
            height: 2,
            window: 0,
            kind: PoolKind::Terminal,
            dim,
            resident: true,
            inset: [0, 0],
        }));
    }

    /// Each composited pool's id and whether its content changed this frame.
    fn tiles(projection: &FrameProjection) -> Vec<(u32, bool)> {
        projection
            .active
            .iter()
            .map(|pool| (pool.id, pool.content_changed))
            .collect()
    }

    /// The first two cells of `grid`'s first row.
    fn row_text(grid: &Grid) -> String {
        (0..grid.cols().min(2))
            .map(|col| grid.get(0, col).ch)
            .collect()
    }

    /// A terminal whose primary window holds each `(id, top, height)` pool at
    /// four columns wide, with the first pages filled so that a compose near
    /// the top is buffered.
    fn pooled_terminal(pools: &[(u32, u16, u16)]) -> Terminal {
        let mut terminal = Terminal::new(8, 4, Theme::default());
        for &(pool, top, height) in pools {
            terminal.advance(&encode_pool_region(&PoolRegionCommand {
                pool,
                top,
                left: 0,
                width: 4,
                height,
                window: 0,
                kind: PoolKind::Grid,
                dim: 0,
                resident: false,
                inset: [0, 0],
            }));
            for page in 0..3 {
                fill_page(&mut terminal, pool, page, b"....");
            }
        }
        terminal
    }

    /// Host pool 1 over the top four rows, and pool 2 below it, anchored to
    /// pool 1 at document row 1.5.
    fn anchored_terminal() -> Terminal {
        let mut terminal = pooled_terminal(&[(1, 0, 4), (2, 4, 2)]);
        terminal.advance(&encode_pool_anchor(&PoolAnchorCommand {
            pool: 2,
            host: 1,
            top_rows: 1.5,
        }));
        terminal
    }

    fn scroll_pool(terminal: &mut Terminal, pool: u32, page: u64, fraction: u16) {
        terminal.advance(&encode_scroll(&ScrollCommand {
            pool,
            page,
            fraction,
        }));
    }

    /// One baseline-length frame of `terminal`, projected into a fresh grid.
    fn project(terminal: &mut Terminal, frame: &mut PoolFrame) -> FrameProjection {
        project_frame(
            terminal,
            &mut Grid::new(0, 0),
            frame,
            false,
            EASE_BASELINE_FRAME,
        )
    }

    fn active_ids(projection: &FrameProjection) -> Vec<u32> {
        projection.active.iter().map(|pool| pool.id).collect()
    }

    fn ride_ids(projection: &FrameProjection) -> Vec<u32> {
        projection.rides.iter().map(|ride| ride.pool).collect()
    }

    /// Every shift a glide ships moves the pool a whole number of pixels.
    ///
    /// Glyph masks sample nearest with no subpixel variants, so a fractional
    /// shift re-rasterizes font and procedural glyphs on different frames and
    /// the text visibly re-snaps under motion. Whole pixels make each frame the
    /// rested frame translated.
    #[test]
    fn a_glide_shift_moves_the_pool_a_whole_pixel() {
        // font_size 16 at scale factor 1 gives a 19.2px cell. The height has to
        // be fractional here. At an integer one every shift already lands on a
        // pixel and this pins nothing.
        let cell_h = 19.2;

        for step in 0..=20 {
            let frac = step as f32 / 20.0;
            let snapped = snap_shift_to_pixels(frac, cell_h);
            let pixels = snapped * cell_h;

            assert!(
                (pixels - pixels.round()).abs() < 1e-3,
                "shift {frac} moves {pixels} pixels, which is not a whole one",
            );
            assert!(
                (snapped - frac).abs() * cell_h <= 0.5 + 1e-3,
                "shift {frac} snapped to {snapped}, further than the nearest pixel",
            );
        }

        assert_eq!(
            snap_shift_to_pixels(0.0, cell_h),
            0.0,
            "a rested pool does not move",
        );
        assert_eq!(
            snap_shift_to_pixels(0.4, 0.0),
            0.4,
            "a cell with no height has no pixel to round to",
        );
    }

    /// A burst of sizes costs one fitting, on the size it ended at.
    ///
    /// A drag reports several per frame, and fitting each one reallocates the
    /// swapchain and tells the child a size it is about to be told again. Only
    /// the last of them describes the window.
    #[test]
    fn a_burst_of_sizes_settles_on_the_last_one() {
        let mut pending = PendingResize::default();
        assert_eq!(pending.take(), None, "a window nobody resized fits nothing");

        pending.record(800, 600);
        pending.record(802, 600);
        pending.record(806, 604);

        assert_eq!(pending.take(), Some((806, 604)));
        assert_eq!(
            pending.take(),
            None,
            "and the batch after it fits nothing again",
        );
    }

    /// A size waiting on a screen fits its surface and the terminal it shows
    /// together, and the fit spends it.
    ///
    /// A second fit with no size recorded since finds nothing to do, which is
    /// what lets every frame call it for the price of one check.
    #[test]
    fn a_pending_size_fits_the_surface_and_the_terminal_once() {
        let (mut screen, _host) = offscreen_screen(20, 4, 1.0);
        let streams = streams_of(Terminal::new(4, 20, Theme::default()));
        let (width, height) = {
            let (width, height) = grid_pixels(14, 1.0, 2, 10);
            (u32::from(width), u32::from(height))
        };
        screen.pending_resize.record(width, height);

        let fitted = render::grid_size(width, height, 14, 1.0);
        assert_eq!(
            (
                fit_screen(&mut screen, &streams),
                screen.gpu.grid_size(),
                terminal_size(&streams, PRIMARY_WINDOW),
                fit_screen(&mut screen, &streams),
            ),
            (Some(fitted), fitted, fitted, None),
        );
    }

    /// A screen fits the terminal that carries its id, and the primary keeps
    /// its grid.
    #[test]
    fn a_screen_fits_the_terminal_that_carries_its_id() {
        let streams = streams_with_window(3);
        fit_window_screen(&streams, 3);

        assert_eq!(
            (
                terminal_size(&streams, 3),
                terminal_size(&streams, PRIMARY_WINDOW),
            ),
            ((2, 10), (4, 20)),
        );
    }

    /// A screen whose window has no terminal, because the stream closed it
    /// first, still fits its surface, and the primary keeps its grid.
    #[test]
    fn a_fit_for_a_closed_window_still_fits_the_surface() {
        let streams = streams_of(Terminal::new(4, 20, Theme::default()));

        assert_eq!(
            (
                fit_window_screen(&streams, 3),
                terminal_size(&streams, PRIMARY_WINDOW),
            ),
            (Some((2, 10)), (4, 20)),
        );
    }

    /// An Extended Window's fit reports the grid its resized surface holds as
    /// columns then rows, and a second fit with no size waiting reports nothing.
    #[test]
    fn a_fit_reports_the_grid_of_a_resized_window_once() {
        let (mut screen, _host) = offscreen_screen(20, 4, 1.0);
        let (width, height) = grid_pixels(14, 1.0, 2, 10);
        screen
            .pending_resize
            .record(u32::from(width), u32::from(height));

        assert_eq!(
            (fit_aux(&mut screen), fit_aux(&mut screen)),
            (Some((10, 2)), None),
        );
    }

    /// A window that draws its own screen fits its terminal with its surface
    /// when the backstop fits it, and one drawn from pools keeps the grid its
    /// open frame gave.
    #[test]
    fn a_backstop_fit_resizes_the_terminal_of_a_window_that_draws_its_own_screen() {
        let fit = |streamed| {
            let streams = streams_with_window(3);
            let (mut screen, host) = offscreen_screen(20, 4, 1.0);
            screen.id = 3;
            let (width, height) = grid_pixels(14, 1.0, 2, 10);
            screen
                .pending_resize
                .record(u32::from(width), u32::from(height));
            let mut aux = ExtendedWindow {
                id: 3,
                window: host,
                screen: Some(screen),
                pools: PoolCompose::new(),
                title: String::new(),
                last_title: None,
            };
            aux.pools.streamed = streamed;
            (
                fit_extended(&mut aux, &streams, 14),
                terminal_size(&streams, 3),
            )
        };

        let report = Some(resized_event(3, 10, 2, 14, 1.0));
        assert_eq!(
            [fit(true), fit(false)],
            [(report, (2, 10)), (report, (4, 20))],
            "the report and the window's terminal grid of a fit with and without a span",
        );
    }

    /// Fit a screen carrying `window` to the surface of a two by ten grid.
    fn fit_window_screen(
        streams: &FairMutex<WindowStreams>,
        window: u32,
    ) -> Option<(usize, usize)> {
        let (mut screen, _host) = offscreen_screen(20, 4, 1.0);
        screen.id = window;
        let (width, height) = grid_pixels(14, 1.0, 2, 10);
        screen
            .pending_resize
            .record(u32::from(width), u32::from(height));
        fit_screen(&mut screen, streams)
    }

    /// A font size change re-derives a screen's cells and fits the terminal it
    /// shows to the grid its unchanged surface then holds.
    #[test]
    fn a_font_size_change_refits_the_screen_and_the_terminal() {
        let (mut screen, _host) = offscreen_screen(20, 4, 1.0);
        let streams = streams_of(Terminal::new(4, 20, Theme::default()));
        let refit = {
            let (width, height) = grid_pixels(14, 1.0, 4, 20);
            render::grid_size(u32::from(width), u32::from(height), 28, 1.0)
        };

        assert_eq!(
            (
                refit_screen_cells(&mut screen, &streams, 28, 28),
                screen.gpu.grid_size(),
                terminal_size(&streams, PRIMARY_WINDOW),
            ),
            (refit, refit, refit),
        );
    }

    /// A scale change re-derives a screen's cells at the new density, states
    /// it in each ident reply, and asks the next frame to re-fit the grid at
    /// the size the window already has.
    #[test]
    fn a_scale_change_rederives_the_cells_and_asks_for_a_fit() {
        let (mut screen, host) = offscreen_screen(20, 4, 1.0);
        let streams = streams_of(Terminal::new(4, 20, Theme::default()));
        let ident = IdentReply {
            pid: 1,
            log_id: String::new(),
            hostname: String::new(),
            version: String::new(),
            protocol: stoatty_protocol::PROTOCOL_VERSION,
            scale: 0,
        };
        streams.lock().primary.set_ident(ident.clone());

        apply_scale_change(&mut screen, &streams, 2.0, 14, 14);
        streams.lock().primary.advance(&encode_hello(&HelloCommand {
            pid: 2,
            log_id: String::new(),
            hostname: String::new(),
            version: String::new(),
            protocol: stoatty_protocol::PROTOCOL_VERSION,
        }));

        let (width, height) = host.inner_size();
        assert_eq!(
            (
                screen.scale_factor,
                screen.pending_resize.take(),
                host.take_redraw(),
                screen.gpu.grid_size(),
                streams.lock().primary.take_responses(),
            ),
            (
                2.0,
                Some((width, height)),
                true,
                render::grid_size(width, height, 14, 2.0),
                encode_ident_reply(&IdentReply {
                    scale: 2000,
                    ..ident
                }),
            ),
        );
    }

    /// A screen's scale and font size changes reach the terminal that carries
    /// its id, and the primary keeps its grid and its unset cells.
    ///
    /// A CSI 14 t query is answered once a terminal has a cell size, so the
    /// reply shows which terminal a change reached.
    #[test]
    fn a_screen_s_cell_changes_reach_the_terminal_that_carries_its_id() {
        let streams = streams_with_window(3);
        let (mut screen, _host) = offscreen_screen(20, 4, 1.0);
        screen.id = 3;

        apply_scale_change(&mut screen, &streams, 2.0, 14, 14);
        let scaled = text_area(&streams, 3);
        let refit = refit_screen_cells(&mut screen, &streams, 28, 28);

        let [width, height] = render::cell_size(14, 2.0).map(|side| side.round() as u16);
        assert_eq!(
            (
                scaled,
                terminal_size(&streams, 3),
                text_area(&streams, PRIMARY_WINDOW),
                terminal_size(&streams, PRIMARY_WINDOW),
            ),
            (
                format!("\x1b[4;{};{}t", 4 * height, 20 * width).into_bytes(),
                refit,
                Vec::new(),
                (4, 20),
            ),
        );
    }

    /// A screen reports a terminal pool's grid once, as a pool of its own
    /// window, and a frame that finds the grid where it was sends nothing more.
    #[test]
    fn a_screen_reports_a_terminal_pool_grid_once() {
        let (mut screen, _host) = offscreen_screen(20, 4, 1.0);
        screen.id = 2;
        screen.pool_frame.pools = vec![primary_pool(4, PoolKind::Terminal, false, (0, 0, 10, 2))];
        let (tx, rx) = mpsc::channel::<String>();

        report_pool_grids(&mut screen, Some(&tx));
        report_pool_grids(&mut screen, Some(&tx));

        assert_eq!(
            (
                rx.try_iter().collect::<Vec<_>>(),
                screen.reported_pool_grids
            ),
            (
                vec![
                    WindowIpcEvent::PoolSized {
                        window: 2,
                        pool: 4,
                        cols: 10,
                        rows: 2,
                    }
                    .encode_line(),
                ],
                BTreeMap::from([(4, (2, 10))]),
            ),
        );
    }

    /// A screen finds the pool cell under its own pointer at its own scale.
    ///
    /// The pointer sits inside the pool's grid, so a wrong scale or font size
    /// moves the answer rather than clamping it to the same edge cell.
    #[test]
    fn a_screen_finds_the_pool_cell_under_its_own_pointer_at_its_own_scale() {
        let (mut screen, _host) = offscreen_screen(20, 4, 2.0);
        screen.pointer_pixels = (100.0, 70.0);
        let view = primary_pool(4, PoolKind::Terminal, false, (2, 1, 10, 3));

        assert_eq!(
            pointer_pool_cell(&screen, 14, 10, &view),
            gesture_cell(
                &view,
                100.0,
                70.0,
                render::cell_size(14, 2.0),
                render::cell_size(10, 2.0),
            ),
        );
    }

    /// A pool gesture reports its press, its drag and its release as
    /// `pool_mouse` with the window it is given, at the pool cell of the
    /// terminal font under the pointer. The gesture holds the cell last
    /// reported until the release ends it. A press outside every pool reports
    /// nothing.
    ///
    /// The release comes a cell past the drag's, so it reports the pointer's
    /// cell rather than the held one.
    #[test]
    fn a_pool_gesture_reports_its_press_drag_and_release_with_the_window_id() {
        let (mut screen, _host) = offscreen_screen(40, 10, 1.0);
        screen.pool_frame.pools = vec![primary_pool(4, PoolKind::Terminal, false, (2, 1, 10, 3))];
        screen.pressed_button = Some(0);
        let [width, height] = render::cell_size(14, 1.0).map(f64::from);
        let point = |screen: &mut Screen, col: usize| {
            screen.pointer_cell = (col, 2);
            screen.pointer_pixels = ((col as f64 + 0.5) * width, 2.5 * height);
            let pool_cell = pointer_pool_cell(screen, 14, 10, &screen.pool_frame.pools[0]);
            (screen.pointer_cell, pool_cell)
        };

        let pressed_at = point(&mut screen, 3);
        let press = (
            pool_press(&mut screen, 3, 14, 10, MouseButton::Left, 0),
            screen.pool_gesture,
        );
        let dragged_at = point(&mut screen, 5);
        let drag = (
            pool_drag(&mut screen, 3, 14, 10, true, 0),
            screen.pool_gesture,
        );
        let released_at = point(&mut screen, 7);
        let release = (
            pool_release(&mut screen, 3, 14, 10, MouseButton::Left, 0),
            screen.pool_gesture,
        );
        point(&mut screen, 30);
        let outside = (
            pool_press(&mut screen, 3, 14, 10, MouseButton::Left, 0),
            screen.pool_gesture,
        );

        let report = |kind, (grid, cell)| Some(pool_mouse_event(3, 4, kind, grid, cell, 0));
        let left = IpcMouseButton::Left;
        assert_eq!(
            [press, drag, release, outside],
            [
                (
                    report(MouseKind::Press(left), pressed_at),
                    Some((4, pressed_at.1)),
                ),
                (
                    report(MouseKind::Drag(left), dragged_at),
                    Some((4, dragged_at.1)),
                ),
                (report(MouseKind::Release(left), released_at), None),
                (None, None),
            ],
        );
    }

    #[test]
    fn a_window_id_selects_the_primary_or_the_extended_screen_that_carries_it() {
        let (mut primary, _host) = offscreen_screen(20, 4, 1.0);
        let (mut second, host) = offscreen_screen(20, 4, 1.0);
        second.id = 3;
        let mut extended = [3, 5].map(|id| ExtendedWindow {
            id,
            window: host.clone(),
            screen: None,
            pools: PoolCompose::new(),
            title: String::new(),
            last_title: None,
        });
        extended[0].screen = Some(second);

        assert_eq!(
            [PRIMARY_WINDOW, 3, 5, 9]
                .map(|id| screen_mut(&mut primary, &mut extended, id).map(|screen| screen.id)),
            [Some(0), Some(3), None, None],
            "the primary's id finds the primary, an open window's id finds its screen, and a \
             window with no screen or an id no window carries finds none",
        );
    }

    /// A window's screen install gives the window's terminal its cell pixels
    /// and its GPU the font size, and the primary keeps its unset cells.
    ///
    /// A CSI 14 t query is answered once a terminal has a cell size, so the
    /// reply shows which terminal the install reached. The GPU was built at 14
    /// points, as one is when a font step lands while it builds.
    #[test]
    fn a_window_s_install_gives_its_terminal_the_cell_pixels() {
        let streams = streams_with_window(3);
        let (screen, host) = offscreen_screen(20, 4, 1.0);
        let mut aux = ExtendedWindow {
            id: 3,
            window: host,
            screen: None,
            pools: PoolCompose::new(),
            title: String::new(),
            last_title: None,
        };
        install_window_screen(&mut aux, screen.gpu, &streams, 18, 18, 1.0);

        let [width, height] = render::cell_size(18, 1.0).map(|side| side.round() as u16);
        let surface = grid_pixels(14, 1.0, 4, 20);
        let installed = aux.screen.as_ref().expect("an installed screen");
        assert_eq!(
            (
                text_area(&streams, 3),
                text_area(&streams, PRIMARY_WINDOW),
                installed.gpu.grid_size(),
            ),
            (
                format!("\x1b[4;{};{}t", 4 * height, 20 * width).into_bytes(),
                Vec::new(),
                render::grid_size(u32::from(surface.0), u32::from(surface.1), 18, 1.0),
            ),
        );
    }

    /// A primary screen drawing at 14 points into a texture the extent of
    /// `cols` by `rows` cells, and the host that records what it asks of its
    /// window.
    fn offscreen_screen(cols: usize, rows: usize, scale: f32) -> (Screen, Arc<HeadlessHost>) {
        let (width, height) = {
            let (width, height) = grid_pixels(14, scale, rows, cols);
            (u32::from(width), u32::from(height))
        };
        let shared =
            headless_gpu(false).expect("a wgpu adapter, which the devshell's lavapipe provides");
        let gpu = GpuContext::offscreen(
            &shared,
            [width, height],
            FontConfig {
                size: 14,
                scale_factor: scale,
                family: &["JetBrains Mono".to_owned()],
                ligatures: true,
            },
            Theme::default().background,
            Theme::default().cursor,
        );
        let host = Arc::new(HeadlessHost::new((width, height)));

        let (rows, cols) = gpu.grid_size();
        let screen = Screen::new(
            PRIMARY_WINDOW,
            host.clone(),
            gpu,
            Grid::new(rows, cols),
            f64::from(scale),
        );
        (screen, host)
    }

    /// The grid the terminal of `window` in `streams` holds, as `(rows, cols)`.
    fn terminal_size(streams: &FairMutex<WindowStreams>, window: u32) -> (usize, usize) {
        let mut grid = Grid::new(0, 0);
        streams
            .lock()
            .terminal_mut(window)
            .expect("a terminal for the window")
            .project(&mut grid);
        (grid.rows(), grid.cols())
    }

    /// `terminal` as the primary of a session's streams, behind the lock the
    /// reader and the frame path share.
    fn streams_of(terminal: Terminal) -> FairMutex<WindowStreams> {
        FairMutex::new(WindowStreams::new(
            terminal,
            Theme::default(),
            MAX_EXTENDED_WINDOWS,
        ))
    }

    /// Streams of a 4 by 20 primary in which `window` is open at the same grid.
    fn streams_with_window(window: u32) -> FairMutex<WindowStreams> {
        let streams = streams_of(Terminal::new(4, 20, Theme::default()));
        streams
            .lock()
            .advance(&encode_window_open(&WindowOpenCommand {
                window,
                cols: 20,
                rows: 4,
                title: "w".to_owned(),
            }));
        streams
    }

    /// The reply the terminal of `window` in `streams` gives a CSI 14 t query,
    /// which is empty while it has no cell size.
    fn text_area(streams: &FairMutex<WindowStreams>, window: u32) -> Vec<u8> {
        let mut streams = streams.lock();
        let terminal = streams
            .terminal_mut(window)
            .expect("a terminal for the window");
        terminal.advance(b"\x1b[14t");
        terminal.take_responses()
    }

    #[test]
    fn a_visible_window_draws_every_frame_it_is_asked_for() {
        // The default has to be draw-everything, since a platform that never
        // reports occlusion leaves the flag where it started, and a window that
        // silently stopped drawing there would just be blank.
        let mut visibility = Visibility::default();

        assert!(visibility.admit(), "nothing has hidden it");
        assert!(visibility.admit(), "and it stays that way");
        assert_eq!(visibility, Visibility::default(), "nothing owed either");
    }

    #[test]
    fn a_frame_asked_for_while_hidden_arrives_when_it_comes_back() {
        // Skipping is only safe because the request is kept. Dropping it would
        // leave the window showing whatever it last drew before hiding, with
        // nothing scheduled to correct it.
        let mut visibility = Visibility::default();
        assert!(!visibility.set_occluded(true), "hiding owes nothing");

        assert!(!visibility.admit(), "hidden, so no frame runs");
        assert!(!visibility.admit(), "still hidden, and still none");

        assert!(visibility.set_occluded(false), "the held frame comes due");
        assert!(visibility.admit(), "and it draws");
        assert!(
            !visibility.set_occluded(true) && !visibility.set_occluded(false),
            "the debt was settled, so hiding again owes nothing on its own",
        );
    }

    #[test]
    fn coming_back_without_a_missed_frame_asks_for_nothing() {
        // A window hidden and shown with nothing happening in between has
        // nothing to catch up on, and requesting a frame anyway would restart
        // the ease self-request chain for no reason.
        let mut visibility = Visibility::default();
        visibility.set_occluded(true);

        assert!(
            !visibility.set_occluded(false),
            "no redraw was asked for while it was away",
        );
    }

    /// X11 converts the logical size straight to physical pixels, and Wayland
    /// first rounds it to whole logical pixels, so each grid goes through both
    /// at a range of whole and fractional scales.
    #[test]
    fn grid_window_size_holds_the_requested_grid() {
        let misses: Vec<(f64, u16, u16)> = [1.0, 1.25, 1.5, 1.75, 2.0]
            .into_iter()
            .flat_map(|scale| {
                (1..=100).flat_map(move |cols| (1..=50).map(move |rows| (scale, cols, rows)))
            })
            .filter(|&(scale, cols, rows)| {
                let size = grid_window_size(cols, rows, 14, scale);
                let x11 = size.to_physical::<u32>(scale);
                let wayland = size.cast::<u32>().to_physical::<u32>(scale);
                [x11, wayland].into_iter().any(|physical| {
                    render::grid_size(physical.width, physical.height, 14, scale as f32)
                        != (usize::from(rows), usize::from(cols))
                })
            })
            .collect();

        assert_eq!(
            misses,
            [],
            "(scale, cols, rows) whose window misses its grid"
        );
    }

    #[test]
    fn window_open_is_refused_when_the_id_is_open_or_the_list_is_full() {
        let full: Vec<u32> = (1..=MAX_EXTENDED_WINDOWS as u32).collect();

        assert!(matches!(
            classify_window_open([7, 9], 4),
            WindowOpenVerdict::Open
        ));
        assert!(matches!(
            classify_window_open(std::iter::empty(), 4),
            WindowOpenVerdict::Open
        ));
        assert!(matches!(
            classify_window_open([7, 9], 9),
            WindowOpenVerdict::Duplicate
        ));
        assert!(
            matches!(
                classify_window_open(std::iter::empty(), 0),
                WindowOpenVerdict::Duplicate
            ),
            "window 0 is the primary's"
        );
        assert!(matches!(
            classify_window_open(full.iter().copied(), 99),
            WindowOpenVerdict::AtCapacity
        ));
        // A duplicate outranks the cap, so a full list still reports the id
        // rather than hiding it behind the limit.
        assert!(matches!(
            classify_window_open(full.iter().copied(), 1),
            WindowOpenVerdict::Duplicate
        ));
        assert!(
            matches!(
                classify_window_open(full[1..].iter().copied(), 99),
                WindowOpenVerdict::Open
            ),
            "one below the cap still opens"
        );
    }

    #[test]
    fn app_has_focus_tracks_any_window() {
        assert!(app_has_focus(true, [false, false]));
        assert!(app_has_focus(false, [false, true]));
        assert!(!app_has_focus(false, [false, false]));
        assert!(!app_has_focus(false, std::iter::empty()));
    }

    #[cfg(unix)]
    #[test]
    fn window_socket_path_is_per_pid() {
        assert_eq!(
            window_socket_path(std::path::Path::new("/run/stoat"), 42),
            PathBuf::from("/run/stoat/stoatty-win-42.sock"),
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_dropped_window_socket_removes_its_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("win.sock");
        let _listener = UnixListener::bind(&path).expect("bind");

        drop(WindowSocket { path: path.clone() });

        assert!(!path.exists(), "the socket file outlived its guard");
    }

    #[test]
    fn super_combo_swallowed_only_on_macos() {
        // A held Command is swallowed on macOS and forwarded everywhere else.
        assert_eq!(
            swallow_super_combo(ModifiersState::SUPER),
            cfg!(target_os = "macos"),
        );
        // Ctrl (SIGINT, the Linux clipboard chord) and no modifier never are.
        assert!(!swallow_super_combo(ModifiersState::CONTROL));
        assert!(!swallow_super_combo(ModifiersState::empty()));
    }

    /// A zoom key autorepeats into one batch, and each step there resets the
    /// metrics of twelve passes, clears both shape caches, reflows the
    /// terminal, and signals the child. Only the last size is ever drawn.
    #[test]
    fn a_batch_of_font_steps_applies_once_as_their_sum() {
        let mut events = vec![
            TermEvent::FontStep(1),
            TermEvent::Bell,
            TermEvent::FontStep(1),
            TermEvent::FontStep(-3),
        ];

        assert_eq!(net_font_step(&mut events), -1, "the steps sum");
        assert_eq!(
            events,
            vec![TermEvent::Bell],
            "and leave the batch, which keeps everything else"
        );

        assert_eq!(
            net_font_step(&mut vec![TermEvent::Bell]),
            0,
            "a batch carrying no step asks for none"
        );
        assert_eq!(
            net_font_step(&mut vec![
                TermEvent::FontStep(i32::MAX),
                TermEvent::FontStep(i32::MAX),
            ]),
            i32::MAX,
            "a sum off the wire saturates rather than overflowing"
        );
    }

    /// A socket claim with nowhere to send it must not vanish, so a connected
    /// reader is as much a precondition as the claim itself.
    ///
    /// A connected client rather than a bound socket, because those come apart
    /// exactly where the combo goes dead. A child reached over ssh never sees
    /// the socket path, and one that exits leaves the socket bound behind it.
    ///
    /// An inband claim is the answer to that same gap, so it turns on the claim
    /// alone: the PTY it writes to is there whenever the child is.
    #[test]
    fn a_zoom_press_takes_the_route_the_claim_asked_for() {
        let routes = |connected| {
            [
                zoom_route(true, true, connected),
                zoom_route(true, false, connected),
                zoom_route(false, true, connected),
                zoom_route(false, false, connected),
            ]
        };

        assert_eq!(
            routes(true),
            [
                ZoomRoute::Inband,
                ZoomRoute::Socket,
                ZoomRoute::FontStep,
                ZoomRoute::FontStep,
            ],
            "with a reader, each claim takes its own route and no claim zooms",
        );
        assert_eq!(
            routes(false),
            [
                ZoomRoute::Inband,
                ZoomRoute::FontStep,
                ZoomRoute::FontStep,
                ZoomRoute::FontStep,
            ],
            "with nobody reading, only the inband claim still has a channel",
        );
    }

    #[test]
    fn a_wheel_notch_goes_upstream_only_to_a_connected_claimant() {
        let inputs = [
            (true, true, true),
            (true, true, false),
            (true, false, true),
            (true, false, false),
            (false, true, true),
            (false, true, false),
            (false, false, true),
            (false, false, false),
        ];

        assert_eq!(
            inputs.map(|(claimed, connected, reporting)| {
                wheel_upstream(claimed, connected, reporting)
            }),
            [true, false, false, false, false, false, false, false],
            "only a claim with a reader and mouse reports on takes travel",
        );
    }

    /// The connected flag follows a client across its whole life, so the combo
    /// goes back to font zoom the moment the child stops reading.
    ///
    /// A client that goes away is the case a bound socket cannot see, and the
    /// one that leaves zoom dead in a stoatty outliving its editor.
    #[cfg(unix)]
    #[test]
    fn the_connected_flag_tracks_a_client_across_its_life() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("win.sock");
        let listener = UnixListener::bind(&path).expect("bind");
        let (tx, rx) = mpsc::channel::<String>();
        let connected = Arc::new(AtomicBool::new(false));

        let served = std::thread::spawn({
            let connected = connected.clone();
            move || serve_window_events(listener, rx, &connected)
        });
        assert!(
            !connected.load(Ordering::Relaxed),
            "nothing is connected before a client arrives",
        );

        // A round trip is what proves the thread reached its accept, since the
        // flag is raised there and nothing else reports it.
        let round_trip = |tx: &mpsc::Sender<String>,
                          client: &mut std::os::unix::net::UnixStream| {
            tx.send("hello".to_string()).expect("send");
            let mut got = [0u8; 6];
            std::io::Read::read_exact(client, &mut got).expect("read");
            assert_eq!(&got, b"hello\n");
        };
        // Bounded so a flag that never moves fails here rather than hanging.
        let settles_to = |want: bool| {
            (0..200).any(|_| {
                if connected.load(Ordering::Relaxed) == want {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(1));
                false
            })
        };

        let mut client = std::os::unix::net::UnixStream::connect(&path).expect("connect");
        round_trip(&tx, &mut client);
        assert!(
            connected.load(Ordering::Relaxed),
            "a client that is reading raises the flag",
        );

        drop(client);
        // A write is what discovers the closed peer, so the thread needs one to
        // fail on before it can notice.
        tx.send("bye".to_string()).expect("send");
        assert!(settles_to(false), "a client that went away drops the flag");

        // The thread is parked in accept again by now, so a second client is
        // what both proves it re-accepts and lets it reach the closed channel.
        let mut next = std::os::unix::net::UnixStream::connect(&path).expect("reconnect");
        round_trip(&tx, &mut next);
        assert!(settles_to(true), "and the next client raises it again");

        drop(tx);
        served.join().expect("serving thread");
        assert!(
            !connected.load(Ordering::Relaxed),
            "serving ending leaves nothing claimed",
        );
    }

    #[test]
    fn an_aux_drag_reports_only_where_the_pointer_crosses_a_cell() {
        use stoatty_protocol::window_ipc::{
            MouseButton as IpcMouseButton, MouseKind, WindowIpcEvent,
        };

        let held = Some(IpcMouseButton::Left);
        let reported = |previous, cell, pressed| {
            aux_drag_event(7, previous, cell, pressed, 0).map(|event| match event {
                WindowIpcEvent::Mouse { col, row, .. } => (col, row),
                other => panic!("expected a mouse event, got {other:?}"),
            })
        };

        assert_eq!(
            [
                reported((3, 4), (3, 4), held),
                reported((3, 4), (4, 4), held),
                reported((3, 4), (3, 5), held),
                reported((3, 4), (4, 4), None),
            ],
            [None, Some((4, 4)), Some((3, 5)), None],
            "a move inside a cell says nothing, a crossing names the new cell, \
             and nothing is dragging with no button down"
        );

        assert!(
            matches!(
                aux_drag_event(7, (0, 0), (1, 0), held, 0),
                Some(WindowIpcEvent::Mouse {
                    window: 7,
                    kind: MouseKind::Drag(IpcMouseButton::Left),
                    ..
                })
            ),
            "the report carries its window and the button being held"
        );
    }

    /// The pool's region starts on grid cell (10, 2) of 8 by 16 pixels, and its
    /// cells are 7 by 14. A grid pool over the same cells comes first in the
    /// list and takes no gesture.
    #[test]
    fn a_pool_gesture_names_the_terminal_cell_under_the_pointer() {
        let view = |id, kind| PoolView {
            id,
            region: PoolRegion {
                pool: id,
                window: 0,
                top: 2,
                left: 10,
                width: 40,
                height: 20,
                kind,
                dim: 0,
                resident: true,
                inset: [0, 0],
            },
            scroll_target: DocumentOffset::default(),
            cursor_anchor: None,
            anchor: None,
            pointer_pixels: false,
            content_version: 0,
            grid: (26, 46),
            serial: 0,
        };
        let pools = [view(1, PoolKind::Grid), view(4, PoolKind::Terminal)];
        let (ui_cell, term_cell) = ([8.0, 16.0], [7.0, 14.0]);
        let pool = pointer_pool_at(&pools, (12, 3)).expect("a cell inside the region");

        assert_eq!(
            (
                pool.id,
                pool_cell(pool, 102.0, 103.0, ui_cell, term_cell),
                pool_cell(pool, 480.0, 103.0, ui_cell, term_cell),
                pool_cell(pool, 0.0, 0.0, ui_cell, term_cell),
                pointer_pool_at(&pools, (9, 3)).map(|pool| pool.id),
            ),
            (4, (3, 5), (45, 5), (0, 0), None),
            "the primary terminal pool's cell, clamped to its grid on both \
             sides, and no pool outside the region",
        );
    }

    /// A pool on the primary grid over the `width` by `height` cells from cell
    /// (`left`, `top`), which asks for pixels or not.
    fn primary_pool(
        id: u32,
        kind: PoolKind,
        pixels: bool,
        (left, top, width, height): (u16, u16, u16, u16),
    ) -> PoolView {
        PoolView {
            id,
            region: PoolRegion {
                pool: id,
                window: 0,
                top,
                left,
                width,
                height,
                kind,
                dim: 0,
                resident: true,
                inset: [0, 0],
            },
            scroll_target: DocumentOffset::default(),
            cursor_anchor: None,
            anchor: None,
            pointer_pixels: pixels,
            content_version: 0,
            grid: (usize::from(height), usize::from(width)),
            serial: 0,
        }
    }

    /// A pool that reports pixels names the pointer's offset from its region's
    /// top-left at cell (10, 4) of a 9 by 18 px cell, held inside the region's
    /// 360 by 360 px. A terminal pool over the same cells names its 7 by 14 px
    /// cell there.
    #[test]
    fn a_pixel_pool_gesture_names_the_pixel_under_the_pointer() {
        let pixels = primary_pool(5, PoolKind::Grid, true, (10, 4, 40, 20));
        let terminal = primary_pool(2, PoolKind::Terminal, false, (10, 4, 40, 20));
        let at = |pool, x, y| gesture_cell(pool, x, y, [9.0, 18.0], [7.0, 14.0]);

        assert_eq!(
            [
                at(&pixels, 121.6, 112.2),
                at(&pixels, 50.0, 112.2),
                at(&pixels, 1000.0, 1000.0),
                at(&terminal, 121.6, 112.2),
            ],
            [(31, 40), (0, 40), (359, 359), (4, 2)]
        );
    }

    /// A press lands in the topmost pool under it that reports a cell of its
    /// own. A pixel pool over a terminal pool takes the cells they share, and
    /// a grid pool that asked for no pixels takes none.
    #[test]
    fn a_pixel_pool_takes_a_press_over_the_pools_under_it() {
        let pools = [
            primary_pool(2, PoolKind::Terminal, false, (0, 0, 20, 10)),
            primary_pool(5, PoolKind::Grid, true, (10, 4, 20, 10)),
            primary_pool(6, PoolKind::Grid, false, (40, 0, 10, 10)),
        ];
        let at = |cell| pointer_pool_at(&pools, cell).map(|pool| pool.id);

        assert_eq!(
            [at((12, 5)), at((2, 2)), at((25, 12)), at((42, 2))],
            [Some(5), Some(2), Some(5), None]
        );
    }

    /// A drag in a pixel pool reports a new pixel only when the pointer enters
    /// another grid cell, and a drag in a terminal pool reports each new cell.
    #[test]
    fn a_pixel_pool_drag_reports_on_a_grid_crossing_alone() {
        let pixels = primary_pool(5, PoolKind::Grid, true, (10, 4, 40, 20));
        let terminal = primary_pool(2, PoolKind::Terminal, false, (0, 0, 20, 10));
        let held = (31, 40);

        assert_eq!(
            [
                pool_drag_reports(&pixels, held, (35, 40), false),
                pool_drag_reports(&pixels, held, (35, 40), true),
                pool_drag_reports(&pixels, held, held, true),
                pool_drag_reports(&terminal, held, (35, 40), false),
            ],
            [false, true, false, true]
        );
    }

    #[test]
    fn a_side_button_reports_its_press_and_its_release() {
        use stoatty_protocol::window_ipc::{
            MouseButton as IpcMouseButton, MouseKind, WindowIpcEvent,
        };
        use winit::event::MouseButton;

        let at_cell = |kind, mods| WindowIpcEvent::Mouse {
            window: 3,
            kind,
            col: 3,
            row: 4,
            mods,
        };

        assert_eq!(
            [
                side_button_event(3, MouseButton::Back, true, (3, 4), 0),
                side_button_event(3, MouseButton::Forward, false, (3, 4), 2),
                side_button_event(3, MouseButton::Left, true, (3, 4), 0),
            ],
            [
                Some(at_cell(MouseKind::Press(IpcMouseButton::Back), 0)),
                Some(at_cell(MouseKind::Release(IpcMouseButton::Forward), 2)),
                None,
            ],
            "a side button reports both edges from the caller's window, and another button \
             reports nothing"
        );
    }

    /// Collects what an input arm sends instead of a shell reading it.
    #[derive(Default)]
    struct SpyPty {
        written: Vec<u8>,
    }

    impl PtyWrite for SpyPty {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
            self.written.extend_from_slice(bytes);
            Ok(())
        }
    }

    /// Streams whose primary holds four lines, scrolled back with a selection
    /// over them, which is the state an input event is supposed to reset.
    fn scrolled_back_with_a_selection() -> FairMutex<WindowStreams> {
        let mut terminal = Terminal::new(2, 8, Theme::default());
        terminal.advance(b"one\r\ntwo\r\nthree\r\nfour\r\n");
        terminal.start_selection(0, 0, false);
        terminal.update_selection(0, 3, true);
        terminal.scroll_display(2);
        assert!(
            terminal.display_offset() > 0,
            "the fixture is scrolled back"
        );
        streams_of(terminal)
    }

    #[test]
    fn typing_reaches_the_shell_and_resets_the_view() {
        let streams = scrolled_back_with_a_selection();
        let mut pty = SpyPty::default();

        Input {
            streams: &streams,
            pty: &mut pty,
        }
        .key(b"x");

        assert_eq!(pty.written, b"x", "the keystroke reaches the shell");
        let terminal = &streams.lock().primary;
        assert_eq!(
            terminal.display_offset(),
            0,
            "typing returns the view to the live prompt"
        );
        assert!(
            terminal.selection_text().is_none(),
            "typing drops the selection it would otherwise sit over"
        );
    }

    #[test]
    fn a_paste_is_bracketed_only_when_the_shell_asked_for_it() {
        let plain = {
            let streams = scrolled_back_with_a_selection();
            let mut pty = SpyPty::default();
            Input {
                streams: &streams,
                pty: &mut pty,
            }
            .paste("hi");
            pty.written
        };

        let bracketed = {
            let streams = scrolled_back_with_a_selection();
            streams.lock().primary.advance(b"\x1b[?2004h");
            let mut pty = SpyPty::default();
            Input {
                streams: &streams,
                pty: &mut pty,
            }
            .paste("hi");
            pty.written
        };

        assert_eq!(plain, b"hi", "an unasked paste goes as its own text");
        assert_eq!(
            bracketed, b"\x1b[200~hi\x1b[201~",
            "a shell that set bracketed paste gets the markers"
        );
    }

    #[test]
    fn a_wheel_notch_scrolls_the_history_when_nothing_claims_it() {
        let streams = scrolled_back_with_a_selection();
        let before = streams.lock().primary.display_offset() as i32;
        let mut pty = SpyPty::default();

        let moved = Input {
            streams: &streams,
            pty: &mut pty,
        }
        .wheel(1, (0, 0), false, 0);

        assert_eq!(
            streams.lock().primary.display_offset() as i32 - before,
            moved.expect("the scrollback took the notch"),
            "the rows reported are the rows the viewport moved"
        );
        assert!(pty.written.is_empty(), "nothing went to the shell");
    }

    #[test]
    fn a_mouse_reporting_app_gets_the_wheel_as_a_button() {
        let streams = scrolled_back_with_a_selection();
        // SGR mouse reporting on, which is what routes the wheel to the shell.
        streams.lock().primary.advance(b"\x1b[?1000h\x1b[?1006h");
        let before = streams.lock().primary.display_offset();
        let mut pty = SpyPty::default();

        let moved = Input {
            streams: &streams,
            pty: &mut pty,
        }
        .wheel(1, (2, 3), false, 0);

        assert_eq!(moved, None, "the shell took the notch, so nothing to ease");
        assert_eq!(
            pty.written,
            sgr_wheel_bytes(1, 2, 3, 0),
            "the notch goes as a button press at the pointer"
        );
        assert_eq!(
            streams.lock().primary.display_offset(),
            before,
            "the viewport stays where it was"
        );
    }

    #[test]
    fn shift_takes_the_wheel_back_from_an_alternate_scroll_pager() {
        let routed = |shift: bool| {
            let streams = scrolled_back_with_a_selection();
            // Alt screen with alternate scroll on, which a pager sets.
            streams.lock().primary.advance(b"\x1b[?1049h\x1b[?1007h");
            let mut pty = SpyPty::default();
            let moved = Input {
                streams: &streams,
                pty: &mut pty,
            }
            .wheel(1, (0, 0), shift, 0);
            (moved.is_some(), pty.written)
        };

        let (plain_local, plain_sent) = routed(false);
        let (shifted_local, shifted_sent) = routed(true);

        assert_eq!(
            (plain_local, plain_sent),
            (false, alternate_scroll_bytes(1)),
            "the pager gets arrow keys"
        );
        assert_eq!(
            (shifted_local, shifted_sent),
            (true, Vec::new()),
            "shift keeps the notch for the scrollback"
        );
    }

    /// An app subscribes to drags and to bare motion separately, so what it
    /// hears has to match which it asked for and which the pointer is doing.
    #[test]
    fn motion_reaches_only_the_app_that_asked_for_that_kind_of_move() {
        // 1002 is drag reporting, 1003 any motion, 1006 the SGR encoding the
        // routing also requires.
        let reported = |modes: &[u16], button: Option<u8>| {
            let streams = scrolled_back_with_a_selection();
            {
                let terminal = &mut streams.lock().primary;
                for mode in modes {
                    terminal.advance(format!("\x1b[?{mode}h").as_bytes());
                }
            }
            let mut pty = SpyPty::default();
            let sent = Input {
                streams: &streams,
                pty: &mut pty,
            }
            .motion((1, 2), button, 0);
            assert_eq!(
                sent,
                !pty.written.is_empty(),
                "what it reports and what it sent have to agree"
            );
            sent
        };

        let held = Some(0);
        assert_eq!(
            [
                reported(&[1002, 1006], held),
                reported(&[1002, 1006], None),
                reported(&[1003, 1006], held),
                reported(&[1003, 1006], None),
                reported(&[1002], held),
                reported(&[], held),
            ],
            [true, false, true, true, false, false],
            "drag reporting hears only drags, any-motion hears both, and neither \
             hears anything without the SGR encoding"
        );
    }

    #[test]
    fn a_reported_motion_carries_the_pointer_cell_and_the_button() {
        let streams = scrolled_back_with_a_selection();
        streams.lock().primary.advance(b"\x1b[?1003h\x1b[?1006h");
        let mut pty = SpyPty::default();

        Input {
            streams: &streams,
            pty: &mut pty,
        }
        .motion((4, 9), Some(0), 0);

        assert_eq!(
            pty.written,
            sgr_motion_bytes(Some(0), 4, 9, 0),
            "the report names where the pointer is and what is held"
        );
    }

    #[test]
    fn selection_copy_text_reads_without_clearing() {
        let streams = streams_of(Terminal::new(4, 8, Theme::default()));

        assert_eq!(
            selection_copy_text(&streams),
            None,
            "no selection yields nothing to copy"
        );

        {
            let t = &mut streams.lock().primary;
            t.advance(b"hello");
            t.start_selection(0, 0, false);
            t.update_selection(0, 4, true);
        }

        assert_eq!(selection_copy_text(&streams).as_deref(), Some("hello"));
        assert_eq!(
            selection_copy_text(&streams).as_deref(),
            Some("hello"),
            "reading the selection for a copy leaves it intact for a re-copy"
        );

        streams.lock().primary.clear_selection();
        assert_eq!(
            selection_copy_text(&streams),
            None,
            "the supersession path clears the highlight"
        );
    }

    #[test]
    fn bell_rate_limits_a_burst() {
        let t0 = Instant::now();
        assert!(bell_should_ring(None, t0), "the first bell rings");
        assert!(
            !bell_should_ring(Some(t0), t0 + Duration::from_millis(199)),
            "a bell within the interval is suppressed"
        );
        assert!(
            bell_should_ring(Some(t0), t0 + Duration::from_millis(200)),
            "a bell at the interval boundary rings again"
        );
    }

    /// Every notification forks a helper process that links libnotify and
    /// round-trips D-Bus, so a program writing one per line of output has to
    /// reach the desktop at a rate a person can read.
    #[test]
    fn notifications_rate_limit_a_burst_and_hold_back_a_repeat() {
        let t0 = Instant::now();

        assert!(
            notification_should_show(None, t0, 1),
            "the first notification shows"
        );
        assert!(
            !notification_should_show(Some((t0, 1)), t0 + Duration::from_millis(999), 2),
            "a burst inside the interval shows once, whatever the later ones say"
        );
        assert!(
            notification_should_show(Some((t0, 1)), t0 + Duration::from_secs(1), 2),
            "something else to say shows at the interval"
        );
        assert!(
            !notification_should_show(Some((t0, 1)), t0 + Duration::from_secs(4), 1),
            "the same thing said again is held back"
        );
        assert!(
            notification_should_show(Some((t0, 1)), t0 + Duration::from_secs(5), 1),
            "until the repeat interval, which shows it whatever it says"
        );
    }

    /// An image client sizes what it draws from these two numbers, so they have
    /// to be the text area rather than anything else on screen.
    #[test]
    fn the_reported_extent_is_the_cell_size_times_the_grid() {
        let [cell_w, cell_h] = render::cell_size(14, 1.0);

        assert_eq!(
            grid_pixels(14, 1.0, 24, 80),
            (
                (cell_w * 80.0).round() as u16,
                (cell_h * 24.0).round() as u16,
            ),
        );
        assert_eq!(grid_pixels(14, 1.0, 0, 0), (0, 0), "an empty grid has none");
    }

    /// The cell rectangle scales with the display, so the extent has to as well.
    /// Reporting logical pixels to a client drawing physical ones halves the
    /// image on a 2x screen.
    ///
    /// The cell rounds to whole pixels, and rounding twice the size is not
    /// twice the rounded size, so the doubled extent lands within one pixel per
    /// cell of double rather than exactly on it.
    #[test]
    fn the_extent_follows_the_display_scale() {
        let (one_x, one_y) = grid_pixels(14, 1.0, 24, 80);
        let (two_x, two_y) = grid_pixels(14, 2.0, 24, 80);

        let drift = |scaled: u16, single: u16| i32::from(scaled) - 2 * i32::from(single);
        assert!(
            drift(two_x, one_x).abs() <= 80 && drift(two_y, one_y).abs() <= 24,
            "2x extent {:?} against double the 1x extent {:?}",
            (two_x, two_y),
            (one_x * 2, one_y * 2)
        );
    }

    /// A grid wide enough to overflow the field is unreachable, but wrapping one
    /// would report a tiny area for an enormous one, which is the worst answer
    /// available to the question.
    #[test]
    fn an_unreachable_grid_saturates_rather_than_wrapping() {
        assert_eq!(grid_pixels(14, 1.0, usize::MAX, usize::MAX), (65535, 65535));
    }
}
