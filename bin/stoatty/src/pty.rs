//! The PTY shell: spawns a child shell over a pseudoterminal and pumps its
//! output to the app on a dedicated reader thread.
//!
//! Lives in the app crate, off the terminal-core crates, so [`stoatty_term`]
//! stays a pure bytes-to-grid model. The reader thread feeds bytes back through
//! a caller-supplied sink, which the app forwards onto the winit event loop, so
//! a blocking PTY read never stalls rendering. A dedicated writer thread absorbs
//! blocking writes the same way, so a child that stops draining its input parks
//! that thread rather than the UI thread that forwards key presses.

use libc::passwd;
use portable_pty::{self, Child, ChildKiller, CommandBuilder, ExitStatus, MasterPty, PtySize};
use std::{
    ffi::{CStr, OsString, c_char},
    io::{self, Read, Write},
    mem::MaybeUninit,
    os::fd::{AsRawFd, BorrowedFd, OwnedFd},
    path::Path,
    ptr,
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

mod process;

/// A chunk of PTY activity handed to the [`Pty::spawn`] sink.
///
/// [`PtyOutput::Data`] borrows the reader thread's read buffer, so it is valid
/// only for the duration of the sink call. The sink must not retain the slice,
/// since the next read overwrites the buffer.
pub(crate) enum PtyOutput<'a> {
    /// Bytes read from the shell, borrowed from the reader buffer, to feed into
    /// the parser.
    ///
    /// The sink reports whether it took them. Refusing is how a sink that would
    /// have to wait for something keeps the reader out of that wait, and the
    /// bytes come back on a later call. `may_refuse` is clear when the reader
    /// has nowhere left to hold them, and the call is then treated as taken
    /// whatever it answers.
    Data { bytes: &'a [u8], may_refuse: bool },
    /// The shell closed its end; no more data will follow.
    Eof,
}

/// A running shell attached to a pseudoterminal.
///
/// Owns the PTY master (for resizing), a channel to the writer thread that
/// forwards key presses to the shell's input, a killer for the child, the exit
/// status its waiter thread stores, the child's process id, and the reader
/// thread with its progress. Dropping it sends SIGHUP to a shell that has not
/// exited, which closes the slave and ends both worker threads, so closing the
/// window tears the shell down.
pub(crate) struct Pty {
    master: Box<dyn MasterPty + Send>,
    writer: PtyWriter,
    killer: Box<dyn ChildKiller + Send + Sync>,
    exit: Arc<Mutex<Option<ExitStatus>>>,
    /// The child's process id, whose run state [`Self::quiet`] reads, or `None`
    /// when the pty layer reports none.
    pid: Option<u32>,
    progress: Arc<ReaderProgress>,
    _reader: JoinHandle<()>,
}

/// A handle for queueing bytes into the shell's input, holdable from any
/// thread.
///
/// The reader thread parses the host queries and owns their replies, so it
/// writes them itself rather than posting them to the main thread and waiting
/// for it. The main thread keeps its own handle for key presses. A queued write
/// is a channel send, so the two are the same handle held twice rather than one
/// behind a lock.
///
/// The sender and the backlog counter travel together because they are only
/// correct together: the counter stands for what this sender queued, and a send
/// that skipped it would under-report the backlog the stall warning watches.
#[derive(Clone)]
pub(crate) struct PtyWriter {
    writer: Sender<Vec<u8>>,
    queue_depth: Arc<AtomicUsize>,
}

impl PtyWriter {
    /// Queue `bytes` for the shell's input, to be written and flushed by the
    /// writer thread.
    ///
    /// Returns as soon as the bytes are queued and never blocks on the write
    /// itself, so a child that has stopped draining its input cannot stall the
    /// caller. An [`io::ErrorKind::BrokenPipe`] error means the writer thread
    /// has exited.
    pub(crate) fn queue(&self, bytes: Vec<u8>) -> io::Result<()> {
        let queued = self.queue_depth.fetch_add(1, Ordering::Relaxed);
        if queued == WRITE_STALL_THRESHOLD {
            tracing::warn!(
                queued = queued + 1,
                "pty writer backlog crossed {WRITE_STALL_THRESHOLD}; the child is not draining its input"
            );
        }
        self.writer
            .send(bytes)
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))
    }

    /// Whether the writer thread has written every chunk queued to it.
    pub(crate) fn drained(&self) -> bool {
        self.queue_depth.load(Ordering::Relaxed) == 0
    }
}

/// Queued-write count that trips the writer-stall warning. When this many chunks
/// sit unwritten the child has stopped draining its input, which is the
/// mechanism behind a frozen terminal.
const WRITE_STALL_THRESHOLD: usize = 256;

/// How long the exit waiter holds a child's exit before it reports it.
///
/// A child that held the pty alone closes it as it exits, and the reader's end
/// of file follows within moments. That report carries the child's last output,
/// and the delay lets it arrive first.
const CHILD_EXIT_GRACE: Duration = Duration::from_millis(200);

impl Pty {
    /// Spawn `program` with `args` over a fresh PTY sized `rows` by `cols` and
    /// start reading. Runs the command in `cwd` when given. A `None` cwd lets
    /// portable_pty default the working directory to the home directory, so
    /// callers that want a specific cwd resolve it before calling here.
    ///
    /// When `stoat_dir` is set, that directory is prepended to the child's
    /// `PATH`, so a nested bare-`stoat` call from inside the child resolves to
    /// the same binary stoatty launched.
    ///
    /// Each `extra_env` entry reaches the child after every variable stoatty
    /// sets, so an entry replaces a stoatty marker of the same name. A run that
    /// keeps the child out of the user's directories points the XDG variables
    /// at a scratch home through it.
    ///
    /// `sink` runs on the reader thread: it is called with [`PtyOutput::Data`]
    /// for each chunk the shell writes and once with [`PtyOutput::Eof`] when the
    /// shell exits. It must be `Send` since it runs off the main thread.
    ///
    /// A sink that would have to wait to take a chunk should say so rather than
    /// wait, since the reader cannot drain the pty while it is inside the sink
    /// and a full pty stops the child. Refused bytes are offered again.
    ///
    /// `sink` arrives as a builder, called once with this child's
    /// [`PtyWriter`], because a sink that answers host queries writes them back
    /// itself. The writer is made here, so a caller could not have captured one,
    /// and the reader thread starts here too, so a slot filled afterwards would
    /// race the child's first bytes.
    ///
    /// `on_exit` runs on a waiter thread once the child exits, whether or not
    /// the pty closed. A shell that exits while its background job still holds
    /// the pty never ends the reader, so this is the only sign of that exit. It
    /// runs [`CHILD_EXIT_GRACE`] after the exit, so the reader's
    /// [`PtyOutput::Eof`], which carries the last output, comes first whenever
    /// the child held the pty alone.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn<S>(
        program: &str,
        args: &[String],
        cwd: Option<&Path>,
        stoat_dir: Option<&Path>,
        log_id: Option<&str>,
        window_socket: Option<&str>,
        theme: &str,
        rows: u16,
        cols: u16,
        pixel_width: u16,
        pixel_height: u16,
        extra_env: &[(String, String)],
        sink: impl FnOnce(PtyWriter) -> S,
        on_exit: impl FnOnce() + Send + 'static,
    ) -> io::Result<Pty>
    where
        S: FnMut(PtyOutput<'_>) -> bool + Send + 'static,
    {
        let pair = portable_pty::native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width,
                pixel_height,
            })
            .map_err(io::Error::other)?;

        let child = pair
            .slave
            .spawn_command(shell_command(
                program,
                args,
                cwd,
                stoat_dir,
                log_id,
                window_socket,
                theme,
                extra_env,
            ))
            .map_err(io::Error::other)?;
        tracing::info!(program, pid = ?child.process_id(), "spawned child over pty");
        let master_writer = pair.master.take_writer().map_err(io::Error::other)?;
        let reader = pair.master.try_clone_reader().map_err(io::Error::other)?;
        let progress = Arc::new(ReaderProgress::new(dup_for_polling(pair.master.as_ref())));

        // Before the reader, so the sink it builds can answer a query in the
        // child's very first chunk.
        let queue_depth = Arc::new(AtomicUsize::new(0));
        let writer = PtyWriter {
            writer: spawn_writer(master_writer, queue_depth.clone()),
            queue_depth,
        };

        let sink = sink(writer.clone());
        let reader_thread = thread::spawn({
            let progress = progress.clone();
            move || read_loop(reader, &progress, sink)
        });

        let killer = child.clone_killer();
        let pid = child.process_id();
        let exit = Arc::new(Mutex::new(None));
        spawn_waiter(child, exit.clone(), CHILD_EXIT_GRACE, on_exit);

        Ok(Pty {
            master: pair.master,
            writer,
            killer,
            exit,
            pid,
            progress,
            _reader: reader_thread,
        })
    }

    /// Resize the PTY to `rows` by `cols` so the shell learns the new geometry.
    ///
    /// `pixel_width` and `pixel_height` are the text area's extent, which an
    /// image client reads to size what it draws. A terminal that cannot draw
    /// images reports zero here, so reporting the real extent is also how a
    /// client learns this one can.
    pub(crate) fn resize(
        &self,
        rows: u16,
        cols: u16,
        pixel_width: u16,
        pixel_height: u16,
    ) -> io::Result<()> {
        self.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width,
                pixel_height,
            })
            .map_err(io::Error::other)
    }

    /// Queue `bytes` for the shell's input, to be written and flushed by the
    /// writer thread.
    ///
    /// Encoded key presses flow through here, so typing in the window reaches
    /// the shell. Copies what it is given, since a press is built into a
    /// temporary; a caller that already owns its bytes reaches
    /// [`PtyWriter::queue`] instead. See it for what queueing promises.
    pub(crate) fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.writer.queue(bytes.to_vec())
    }

    /// Wait up to `timeout` for the child's exit status, or `None` if it has
    /// not exited by then.
    ///
    /// A child can close the pty yet linger before exiting, so this polls
    /// rather than reading the status once. The bound matters because this runs
    /// on the main thread at shutdown, where a child that never exits must not
    /// stall the window close.
    pub(crate) fn exit_status(&self, timeout: Duration) -> Option<ExitStatus> {
        wait_exit_status(&self.exit, timeout, Duration::from_millis(10))
    }

    /// Whether the child has taken everything queued to it, has no work in
    /// hand, and wrote nothing that the sink has yet to take.
    ///
    /// The writer thread holds no queued input, and no thread of the child is
    /// running or waiting for the CPU, stopped, or in an uninterruptible wait. A
    /// child stopped or starved of the CPU draws nothing, as an idle one does,
    /// so only its run state tells the two apart. A child whose run state
    /// cannot be read counts as idle once its input is written.
    ///
    /// The reader thread can be starved as the child can. The child then idles
    /// with its answer still in the pty or in the thread's hands, so an idle
    /// child alone does not mean that its answer has arrived.
    pub(crate) fn quiet(&self) -> bool {
        // The child ahead of its output, since a child at work can still write
        // after a look at the output.
        self.writer.drained()
            && self.pid.is_none_or(|pid| !process::busy(pid))
            && self.progress.all_taken()
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        // A stored status means the waiter reaped the child, so its pid is free
        // for another process. The lock holds the waiter back until the signal
        // is out. A drop between the reap and the store still signals the pid.
        // That gap is far too short for the pid range to cycle.
        let exit = self.exit.lock().unwrap_or_else(PoisonError::into_inner);
        if exit.is_none() {
            let _ = self.killer.kill();
        }
    }
}

/// How far the reader thread has come with the child's output, for the main
/// thread to ask.
///
/// Output on its way to the sink is in the pty, inside the thread's read, or in
/// the thread's buffer. It can stay in each for as long as the thread goes
/// without the CPU.
struct ReaderProgress {
    /// The pty master's descriptor, to poll for output that no read has taken.
    /// `None` when the master has none to poll.
    poll_fd: Option<OwnedFd>,
    /// The thread's id, set as the thread starts, or left unset where its run
    /// state cannot be read.
    thread: OnceLock<u32>,
    /// Whether the thread's buffer holds output that the sink has not taken.
    holds: AtomicBool,
}

impl ReaderProgress {
    fn new(poll_fd: Option<OwnedFd>) -> ReaderProgress {
        ReaderProgress {
            poll_fd,
            thread: OnceLock::new(),
            holds: AtomicBool::new(false),
        }
    }

    /// Whether the pty has output waiting, answered without blocking.
    fn output_waits(&self) -> bool {
        self.poll_fd.as_ref().is_some_and(fd_readable_now)
    }

    /// Whether the sink has taken all the output that the child wrote before
    /// the call.
    fn all_taken(&self) -> bool {
        // In the order the output moves in, so none passes unseen from one
        // place to the next. Nothing marks output that a read has taken and not
        // yet returned, but the thread is then at work and not asleep.
        !self.output_waits()
            && !self
                .thread
                .get()
                .is_some_and(|tid| process::thread_busy(*tid))
            && !self.holds.load(Ordering::Acquire)
    }
}

/// Spawn a thread that writes each received chunk to `writer`, flushing after
/// each so the shell sees input promptly. Returns the sender that feeds it.
///
/// Decrements `depth` after writing each chunk, mirroring [`Pty::write`]'s
/// increment on send, so `depth` tracks the queued-but-unwritten backlog.
///
/// Decouples [`Pty::write`] from the blocking write on the PTY master. A child
/// that stops draining its input parks the `write_all` on this thread rather
/// than on the caller. The thread exits when the channel closes or a write
/// fails, so dropping the [`Pty`] ends it: the sender drops to unblock an idle
/// writer, and killing the child closes the slave to unblock a parked one.
fn spawn_writer(mut writer: Box<dyn Write + Send>, depth: Arc<AtomicUsize>) -> Sender<Vec<u8>> {
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    thread::spawn(move || {
        while let Ok(bytes) = rx.recv() {
            let wrote = writer.write_all(&bytes).and_then(|()| writer.flush());
            depth.fetch_sub(1, Ordering::Relaxed);
            if wrote.is_err() {
                break;
            }
        }
    });
    tx
}

/// Spawn a thread that waits for `child` to exit, stores its status in `slot`,
/// and calls `on_exit` `grace` later.
///
/// The wait is on the child, not the pty, so a background job that holds the
/// pty open does not delay it. A failed wait stores no status and still calls
/// `on_exit`, because a wait fails only once the child is gone.
fn spawn_waiter(
    mut child: Box<dyn Child + Send + Sync>,
    slot: Arc<Mutex<Option<ExitStatus>>>,
    grace: Duration,
    on_exit: impl FnOnce() + Send + 'static,
) -> JoinHandle<()> {
    thread::spawn(move || {
        if let Ok(status) = child.wait() {
            *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(status);
        }
        thread::sleep(grace);
        on_exit();
    })
}

/// Build the shell command to launch under stoatty, running in `cwd` when
/// given. [`configure_child_env`] sets the environment the child inherits.
#[allow(clippy::too_many_arguments)]
fn shell_command(
    program: &str,
    args: &[String],
    cwd: Option<&Path>,
    stoat_dir: Option<&Path>,
    log_id: Option<&str>,
    window_socket: Option<&str>,
    theme: &str,
    extra_env: &[(String, String)],
) -> CommandBuilder {
    let mut command = CommandBuilder::new(program);
    command.args(args);
    if let Some(dir) = cwd {
        command.cwd(dir);
    }
    configure_child_env(
        &mut command,
        stoat_dir,
        log_id,
        window_socket,
        theme,
        extra_env,
    );
    command
}

/// Multiplexer markers stripped from the child environment so a program run
/// under stoatty detects stoatty rather than an outer `tmux`/`zellij`. `TMUX`
/// and `ZELLIJ` are the markers consumers check. The companions are stripped
/// too so the child environment is coherent rather than half-cleared.
const MULTIPLEXER_ENV_VARS: [&str; 5] = [
    "TMUX",
    "TMUX_PANE",
    "ZELLIJ",
    "ZELLIJ_SESSION_NAME",
    "ZELLIJ_PANE_ID",
];

/// Variables by which a shell in a Stoat terminal pane addresses the instance
/// that hosts it.
const HOST_ENV_VARS: [&str; 3] = ["STOAT_SESSION", "STOAT_AGENT_SOCK", "STOAT_TERM_ID"];

/// Set the environment a stoatty child shell inherits.
///
/// `TERM` selects the terminfo the shell and its children load.
///
/// `TERM_PROGRAM` and `TERM_PROGRAM_VERSION` name the terminal itself, the pair
/// the rest of the ecosystem already reads to tell one terminal from another.
/// Assigning them also replaces whatever an outer terminal exported, so a
/// stoatty launched from another program does not leave its children reading
/// that program's name. `TERM_PROGRAM_VERSION` is a bare semver, since a
/// consumer compares it.
///
/// `STOATTY` marks the shell as running under stoatty, so a child can gate
/// stoatty-only output on its presence synchronously at startup, without the
/// `XTVERSION` query round trip. It stays the marker stoat's own detection
/// reads, since `TERM_PROGRAM` says which terminal this is and not that it
/// speaks the protocol. `STOATTY_VERSION` carries the full build string rather
/// than the bare version, for a bug report that has to name the exact build.
///
/// `STOATTY_LOG_ID`, when set, carries this session's log id so a child
/// prefixes its own log filenames with it and one session's files sort together.
/// `STOATTY_WINDOW_SOCKET`, when set, is the unix-socket path a child editor
/// connects to for upstream window focus, resize, and close events. With no
/// `window_socket`, an inherited one is removed, since it belongs to the
/// terminal this stoatty started in and reports none of this one's windows.
/// `STOAT_THEME` carries stoatty's configured theme name so a child editor
/// adopts the terminal's theme by default. An empty `theme` exports nothing,
/// leaving the child on its own configured default.
///
/// Inherited multiplexer markers ([`MULTIPLEXER_ENV_VARS`]) are removed because
/// stoatty presents a fresh terminal that owns and forwards its own window's
/// mouse, so a program inside it must detect stoatty and enable mouse
/// reporting rather than stand down for an outer `tmux`/`zellij` that does not
/// control this window. A real multiplexer launched inside stoatty re-sets
/// these for its own children, so in-stoatty-mux detection still stands down as
/// intended.
///
/// Inherited host variables ([`HOST_ENV_VARS`]) are removed because a stoatty
/// started from a Stoat terminal pane is a new terminal. With them, a `stoat`
/// in it sends its files to that pane's instance and starts no editor. The
/// editor stoatty starts sets them again for its own panes.
///
/// Each `extra_env` entry applies last, after the markers, the removals, and
/// `PATH`, so a caller's entry wins over all of them.
// PATH is inherited to be extended, not consulted, and EnvHost::var yields only
// UTF-8, which a PATH is not required to be. prepend_path holds the pure part.
#[allow(clippy::disallowed_methods)]
fn configure_child_env(
    command: &mut CommandBuilder,
    stoat_dir: Option<&Path>,
    log_id: Option<&str>,
    window_socket: Option<&str>,
    theme: &str,
    extra_env: &[(String, String)],
) {
    command.env("TERM", "xterm-256color");
    command.env("TERM_PROGRAM", "stoatty");
    command.env("TERM_PROGRAM_VERSION", crate::cli::PACKAGE_VERSION);
    command.env("STOATTY", "1");
    command.env("STOATTY_VERSION", crate::cli::VERSION_INFO);
    if let Some(id) = log_id {
        command.env("STOATTY_LOG_ID", id);
    }
    match window_socket {
        Some(socket) => command.env("STOATTY_WINDOW_SOCKET", socket),
        None => command.env_remove("STOATTY_WINDOW_SOCKET"),
    }
    if !theme.is_empty() {
        command.env("STOAT_THEME", theme);
    }
    for var in MULTIPLEXER_ENV_VARS {
        command.env_remove(var);
    }
    for var in HOST_ENV_VARS {
        command.env_remove(var);
    }
    if let Some(dir) = stoat_dir {
        command.env("PATH", prepend_path(dir, std::env::var_os("PATH")));
    }
    for (key, value) in extra_env {
        command.env(key, value);
    }
}

/// Prepend `dir` to a `PATH`-style variable so a binary in `dir` is found
/// before the existing entries. Yields just `dir` when `existing` is absent or
/// empty, so no stray separator is appended.
fn prepend_path(dir: &Path, existing: Option<OsString>) -> OsString {
    let mut path = dir.as_os_str().to_os_string();
    if let Some(existing) = existing.filter(|value| !value.is_empty()) {
        path.push(if cfg!(windows) { ";" } else { ":" });
        path.push(existing);
    }
    path
}

/// How much output one burst may accumulate before the reader hands it on.
///
/// A pty's line discipline returns a few KiB per read, while the sink takes the
/// terminal lock and runs a whole parse pass, so the buffer's job is to bound
/// how much of a flood is folded into one of those. Large enough that a `cat` of
/// a big file costs a handful of parses rather than hundreds, small enough that
/// the lock is never held for an unbounded stretch. Heap-allocated because a
/// quarter-megabyte would not fit comfortably on the reader thread's stack.
const READ_BUF_SIZE: usize = 256 * 1024;

/// Most that goes to the sink in one call.
///
/// The sink parses under the terminal lock, so a call is a stretch the main
/// thread cannot render in. A buffer's worth handed over whole would put a
/// quarter-megabyte parse in front of the next frame, where four smaller calls
/// leave four points where the frame can go first. Splitting costs nothing:
/// both the VT parser and the escape scanner carry their state between calls,
/// so a sequence cut in half is resumed rather than lost.
const HANDOFF_SLICE: usize = 64 * 1024;

/// Pump `reader` to `sink` until end of input, accumulating what arrives
/// together into one [`PtyOutput::Data`] chunk, then one [`PtyOutput::Eof`] once
/// the shell closes its end or the read errors.
///
/// `progress` reports whether more output is already waiting, and is the only
/// thing holding a burst open. One with no descriptor to poll hands every read
/// on by itself. The loop keeps it up to date for the main thread.
fn read_loop(
    mut reader: impl Read,
    progress: &ReaderProgress,
    sink: impl FnMut(PtyOutput<'_>) -> bool,
) {
    if let Some(tid) = process::thread_id() {
        let _ = progress.thread.set(tid);
    }

    accumulate_loop(
        |buf| {
            // The loop reads again only once the sink has everything, or while
            // more waits in the pty and so shows that not all is taken.
            progress.holds.store(false, Ordering::Release);
            let taken = reader.read(buf);
            progress
                .holds
                .store(matches!(taken, Ok(1..)), Ordering::Relaxed);
            taken
        },
        || progress.output_waits(),
        sink,
    );
}

/// [`read_loop`]'s pump with the IO lifted into closures, so the accumulation
/// rule can be exercised without a pty.
///
/// Reads into the unfilled tail of one reused buffer, and keeps reading while
/// `readable_now` says more is already pending. Pending means the next read
/// returns without blocking, so folding it into this burst costs no latency.
/// Flushes when nothing more is waiting or the buffer fills, and flushes
/// whatever it holds before reporting the end of input.
///
/// A sink that refuses a chunk is not waited on while there is still output to
/// take in, so a busy consumer leaves the reader draining the kernel's buffer
/// rather than parked. The child keeps running either way, which is the point:
/// a reader that stops reading fills the pty and blocks the child in `write`.
fn accumulate_loop(
    mut read: impl FnMut(&mut [u8]) -> io::Result<usize>,
    mut readable_now: impl FnMut() -> bool,
    mut sink: impl FnMut(PtyOutput<'_>) -> bool,
) {
    let mut buf = vec![0u8; READ_BUF_SIZE].into_boxed_slice();
    let mut filled = 0;

    loop {
        // A forced hand-off empties the buffer, so this slice is never empty
        // and a read cannot return zero for want of room, which would read as
        // end of input.
        match read(&mut buf[filled..]) {
            Ok(0) | Err(_) => {
                if filled > 0 {
                    hand_off(&mut buf, filled, false, &mut sink);
                }
                break;
            },
            Ok(n) => {
                filled += n;
                if filled < buf.len() && readable_now() {
                    continue;
                }

                filled = hand_off(&mut buf, filled, true, &mut sink);

                // Refused. Deferring is only safe while output is waiting,
                // since the read below would otherwise park on a quiet child
                // and leave what is held here with nothing to release it. A
                // full buffer cannot defer at all, having nowhere to read into.
                if filled > 0 && !(filled < buf.len() && readable_now()) {
                    filled = hand_off(&mut buf, filled, false, &mut sink);
                }
            },
        }
    }

    sink(PtyOutput::Eof);
}

/// Offer `buf[..filled]` to `sink` in slices of at most [`HANDOFF_SLICE`], and
/// report what is left over, moved to the front of `buf`.
///
/// Returns zero when `may_refuse` is clear, since a call the sink may not
/// refuse is taken whatever it answers.
fn hand_off(
    buf: &mut [u8],
    filled: usize,
    may_refuse: bool,
    sink: &mut impl FnMut(PtyOutput<'_>) -> bool,
) -> usize {
    let mut start = 0;
    while start < filled {
        let end = (start + HANDOFF_SLICE).min(filled);
        let taken = sink(PtyOutput::Data {
            bytes: &buf[start..end],
            may_refuse,
        });
        if may_refuse && !taken {
            break;
        }
        start = end;
    }

    if start == 0 {
        return filled;
    }
    buf.copy_within(start..filled, 0);
    filled - start
}

/// Whether `fd` has output waiting, answered without blocking.
///
/// False on any answer other than a definite yes. A poll error or a descriptor
/// the kernel rejects leaves the caller flushing per read, which is correct and
/// merely misses the batching.
fn fd_readable_now(fd: &OwnedFd) -> bool {
    let mut poll_fd = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one initialized pollfd, borrowed for the length of the call, with
    // a zero timeout so it cannot block.
    let ready = unsafe { libc::poll(&mut poll_fd, 1, 0) };
    ready > 0 && poll_fd.revents & libc::POLLNVAL == 0 && poll_fd.revents & libc::POLLIN != 0
}

/// A private duplicate of the pty master's descriptor for the reader thread to
/// poll, or `None` if the master has no descriptor or the dup fails.
///
/// Duplicated rather than borrowed so polling it cannot race the master being
/// closed or resized from the main thread.
fn dup_for_polling(master: &(dyn MasterPty + Send)) -> Option<OwnedFd> {
    dup_fd(master.as_raw_fd()?)
}

/// Duplicate `raw`, or `None` if the kernel refuses.
///
/// The duplicate is a descriptor nobody else holds, so the returned [`OwnedFd`]
/// is solely responsible for closing it and the original is untouched.
fn dup_fd(raw: i32) -> Option<OwnedFd> {
    // Rejected before the borrow rather than through the duplication, since
    // `borrow_raw` asserts a real descriptor in debug builds.
    if raw < 0 {
        return None;
    }

    // SAFETY: the caller's owner holds `raw` open for the length of this call,
    // and the borrow does not outlive it.
    let borrowed = unsafe { BorrowedFd::borrow_raw(raw) };

    borrowed.try_clone_to_owned().ok()
}

/// Leave `tail` holding the newest `cap` bytes of itself followed by `bytes`.
///
/// Maintains a bounded rolling window of the child's most recent output, held
/// for the diagnostic logged when the pty closes.
pub(crate) fn push_tail(tail: &mut Vec<u8>, bytes: &[u8], cap: usize) {
    // A chunk at least as long as the cap supersedes the tail outright, so its own
    // trailing bytes are the whole answer and the existing contents need no copy.
    // Appending first would copy the chunk whole and discard nearly all of it, and a
    // read chunk runs many times the cap.
    if bytes.len() >= cap {
        tail.clear();
        tail.extend_from_slice(&bytes[bytes.len() - cap..]);
        return;
    }

    tail.extend_from_slice(bytes);
    if tail.len() > cap {
        tail.drain(..tail.len() - cap);
    }
}

/// Strip terminal escape sequences and control characters from `text`, leaving
/// human-readable output fit for a single log line.
///
/// Removes CSI sequences (`ESC [` through a final byte in `0x40..=0x7e`), OSC
/// sequences (`ESC ]` through `BEL` or the `ESC \` string terminator), other
/// two-character `ESC` sequences, and control characters other than newline,
/// then trims surrounding whitespace. The child's output tail is captured raw,
/// so it carries the cursor moves and color codes that would otherwise render
/// the log line unreadable.
pub(crate) fn strip_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            if ch == '\n' || !ch.is_control() {
                out.push(ch);
            }
            continue;
        }
        match chars.next() {
            Some('[') => {
                for c in chars.by_ref() {
                    if ('\x40'..='\x7e').contains(&c) {
                        break;
                    }
                }
            },
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\x07' {
                        break;
                    }
                    if c == '\x1b' {
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                }
            },
            _ => {},
        }
    }
    out.trim().to_string()
}

/// The status the exit waiter stores in `slot`, polled every `poll` interval,
/// or `None` once `timeout` elapses.
///
/// Split out from [`Pty::exit_status`] so a test drives the loop with a slot of
/// its own. Reads the slot at least once, so a status already stored comes back
/// without a wait of a full `poll` interval.
fn wait_exit_status(
    slot: &Mutex<Option<ExitStatus>>,
    timeout: Duration,
    poll: Duration,
) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        let stored = slot.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if stored.is_some() {
            return stored;
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(poll);
    }
}

/// The shell to launch, in order of preference: `$SHELL`, the passwd entry's
/// login shell, then `/bin/sh`.
///
/// Used for the `--terminal` opt-out, which runs the login shell instead of the
/// stoat editor.
// The env read is the blessed boundary. It hands the value to shell_or_default,
// which applies the precedence and is unit-tested.
#[allow(clippy::disallowed_methods)]
pub(crate) fn default_shell() -> String {
    shell_or_default(std::env::var("SHELL").ok(), passwd_shell())
}

/// The first non-empty shell among the candidates, most preferred first: the
/// `$SHELL` value, then the passwd login shell, then `/bin/sh` as the last
/// resort.
///
/// A candidate that is `None` or empty is skipped, so an unset or blank source
/// falls through to the next.
fn shell_or_default(env_shell: Option<String>, passwd_shell: Option<String>) -> String {
    env_shell
        .into_iter()
        .chain(passwd_shell)
        .find(|shell| !shell.is_empty())
        .unwrap_or_else(|| "/bin/sh".to_string())
}

/// The current user's login shell from the passwd database, or `None` when the
/// entry cannot be read or records no shell.
///
/// Reads the entry for the real user id via `getpwuid_r`. An empty `pw_shell`
/// (some entries leave it blank) yields `None` so the caller falls back.
fn passwd_shell() -> Option<String> {
    let mut buf: [c_char; 1024] = [0; 1024];
    let mut entry: MaybeUninit<passwd> = MaybeUninit::uninit();
    let mut result: *mut passwd = ptr::null_mut();

    // SAFETY: `getuid` is always safe. `getpwuid_r` populates `entry`, using
    // `buf` as scratch storage, and sets `result` to point at `entry` on
    // success or to null when no entry exists. `entry` is read only once
    // `result` is non-null, and `buf` outlives the borrowed `pw_shell` string,
    // which is copied to an owned `String` before this returns.
    let uid = unsafe { libc::getuid() };
    let status = unsafe {
        libc::getpwuid_r(
            uid,
            entry.as_mut_ptr(),
            buf.as_mut_ptr(),
            buf.len(),
            &mut result,
        )
    };
    if status != 0 || result.is_null() {
        return None;
    }

    let entry = unsafe { entry.assume_init() };
    if entry.pw_shell.is_null() {
        return None;
    }

    let shell = unsafe { CStr::from_ptr(entry.pw_shell) };
    shell
        .to_str()
        .ok()
        .filter(|shell| !shell.is_empty())
        .map(String::from)
}

#[cfg(test)]
mod tests {
    use super::{
        AsRawFd, Child, CommandBuilder, ExitStatus, HANDOFF_SLICE, MULTIPLEXER_ENV_VARS, PtyOutput,
        PtySize, PtyWriter, READ_BUF_SIZE, ReaderProgress, accumulate_loop, configure_child_env,
        dup_fd, dup_for_polling, fd_readable_now, prepend_path, push_tail, read_loop,
        shell_command, shell_or_default, spawn_waiter, spawn_writer, strip_escapes,
        wait_exit_status,
    };
    use portable_pty::ChildKiller;
    use std::{
        ffi::{OsStr, OsString},
        hint,
        io::{self, Cursor, PipeReader, Read, Write},
        path::Path,
        sync::{
            Arc, Condvar, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
            mpsc::{self, Sender},
        },
        thread,
        time::{Duration, Instant},
    };

    fn shell(path: &str) -> Option<String> {
        Some(path.to_string())
    }

    #[test]
    fn shell_or_default_prefers_env_over_passwd() {
        assert_eq!(
            shell_or_default(shell("/bin/zsh"), shell("/bin/bash")),
            "/bin/zsh"
        );
    }

    #[test]
    fn shell_or_default_uses_passwd_when_env_unset_or_empty() {
        assert_eq!(shell_or_default(None, shell("/bin/bash")), "/bin/bash");
        assert_eq!(shell_or_default(shell(""), shell("/bin/bash")), "/bin/bash");
    }

    #[test]
    fn shell_or_default_falls_back_to_bin_sh() {
        assert_eq!(shell_or_default(None, None), "/bin/sh");
        assert_eq!(shell_or_default(shell(""), shell("")), "/bin/sh");
    }

    #[test]
    fn shell_command_sets_term_and_stoatty_env() {
        let command = shell_command(
            "/bin/sh",
            &[],
            None,
            Some(Path::new("/opt/stoat/bin")),
            Some("20260718-143022-99"),
            Some("/run/stoat/stoatty-win-42.sock"),
            "gruvbox-dark",
            &[],
        );
        assert_eq!(command.get_env("TERM"), Some(OsStr::new("xterm-256color")));
        assert_eq!(command.get_env("STOATTY"), Some(OsStr::new("1")));
        assert_eq!(
            command.get_env("STOATTY_VERSION"),
            Some(OsStr::new(crate::cli::VERSION_INFO)),
        );
        assert_eq!(
            command.get_env("STOATTY_LOG_ID"),
            Some(OsStr::new("20260718-143022-99")),
        );
        assert_eq!(
            command.get_env("STOATTY_WINDOW_SOCKET"),
            Some(OsStr::new("/run/stoat/stoatty-win-42.sock")),
        );
        assert_eq!(
            command.get_env("STOAT_THEME"),
            Some(OsStr::new("gruvbox-dark")),
        );
        let path = command.get_env("PATH").expect("PATH set from stoat dir");
        assert!(
            path.to_str()
                .expect("PATH is utf8")
                .starts_with("/opt/stoat/bin"),
            "stoat dir prepended to PATH: {path:?}"
        );

        let without_id = shell_command("/bin/sh", &[], None, None, None, None, "", &[]);
        assert_eq!(without_id.get_env("STOATTY_LOG_ID"), None);
        assert_eq!(without_id.get_env("STOATTY_WINDOW_SOCKET"), None);
        assert_eq!(
            without_id.get_env("STOAT_THEME"),
            None,
            "an unnamed theme exports nothing, leaving the child on its own default"
        );
    }

    #[test]
    fn configure_child_env_strips_multiplexer_vars() {
        let mut command = CommandBuilder::new("/bin/sh");
        command.env("TMUX", "/tmp/tmux-1000/default,1,0");
        command.env("TMUX_PANE", "%3");
        command.env("ZELLIJ", "0");
        command.env("ZELLIJ_SESSION_NAME", "main");
        command.env("ZELLIJ_PANE_ID", "71");

        configure_child_env(&mut command, None, None, None, "", &[]);

        for var in MULTIPLEXER_ENV_VARS {
            assert_eq!(command.get_env(var), None, "{var} not stripped");
        }
        assert_eq!(command.get_env("TERM"), Some(OsStr::new("xterm-256color")));
        assert_eq!(command.get_env("STOATTY"), Some(OsStr::new("1")));
        assert_eq!(
            command.get_env("STOATTY_VERSION"),
            Some(OsStr::new(crate::cli::VERSION_INFO)),
        );
    }

    /// A stoatty started from a Stoat terminal pane inherits the variables that
    /// the pane's shell addresses its instance by, and a `stoat` in the new
    /// window forwards its files there unless this removes them.
    #[test]
    fn configure_child_env_strips_the_hosting_stoats_vars() {
        let host = ["STOAT_SESSION", "STOAT_AGENT_SOCK", "STOAT_TERM_ID"];
        let mut command = CommandBuilder::new("/bin/sh");
        for var in host {
            command.env(var, "set by the hosting pane");
        }

        configure_child_env(&mut command, None, None, None, "", &[]);

        let kept: Vec<Option<&OsStr>> = host.iter().map(|var| command.get_env(var)).collect();
        assert_eq!(kept, [None; 3]);
    }

    /// A stoatty started from another stoatty's terminal inherits that
    /// terminal's window socket, and a child with no socket of this stoatty's
    /// own would connect to it unless this removes it.
    #[test]
    fn configure_child_env_strips_an_inherited_window_socket() {
        let mut command = CommandBuilder::new("/bin/sh");
        command.env("STOATTY_WINDOW_SOCKET", "/run/outer/stoatty-win-7.sock");

        configure_child_env(&mut command, None, None, None, "", &[]);

        assert_eq!(command.get_env("STOATTY_WINDOW_SOCKET"), None);
    }

    /// A stoatty launched from another terminal inherits that terminal's
    /// `TERM_PROGRAM`, so a child reads the wrong name unless this replaces it.
    #[test]
    fn configure_child_env_names_stoatty_as_the_terminal() {
        let mut command = CommandBuilder::new("/bin/sh");
        command.env("TERM_PROGRAM", "iTerm.app");
        command.env("TERM_PROGRAM_VERSION", "3.4.19");

        configure_child_env(&mut command, None, None, None, "", &[]);

        assert_eq!(command.get_env("TERM_PROGRAM"), Some(OsStr::new("stoatty")));
        assert_eq!(
            command.get_env("TERM_PROGRAM_VERSION"),
            Some(OsStr::new(crate::cli::PACKAGE_VERSION)),
        );
        assert!(
            !crate::cli::PACKAGE_VERSION.contains(' '),
            "a consumer parses this as a version, so it carries no build detail",
        );
    }

    /// A caller's entry applies after every variable stoatty sets, so it
    /// replaces a stoatty marker and the `PATH` stoatty extends, which is how a
    /// headless run points the child's state at a scratch home.
    #[test]
    fn configure_child_env_applies_extra_entries_last() {
        let mut command = CommandBuilder::new("/bin/sh");
        let extra = [
            ("STOATTY".to_owned(), "0".to_owned()),
            ("XDG_STATE_HOME".to_owned(), "/scratch".to_owned()),
            ("PATH".to_owned(), "/scratch/bin".to_owned()),
        ];

        configure_child_env(
            &mut command,
            Some(Path::new("/opt/stoat/bin")),
            None,
            None,
            "",
            &extra,
        );

        assert_eq!(
            ["STOATTY", "XDG_STATE_HOME", "PATH"].map(|var| command.get_env(var)),
            [
                Some(OsStr::new("0")),
                Some(OsStr::new("/scratch")),
                Some(OsStr::new("/scratch/bin")),
            ],
            "each entry replaces what stoatty set, the stoat dir PATH included",
        );
    }

    #[test]
    fn shell_command_sets_cwd_when_given() {
        let command = shell_command(
            "/bin/sh",
            &[],
            Some(Path::new("/tmp")),
            None,
            None,
            None,
            "",
            &[],
        );
        assert_eq!(
            command.get_cwd().map(|cwd| cwd.as_os_str()),
            Some(OsStr::new("/tmp"))
        );
    }

    #[test]
    fn prepend_path_puts_dir_first() {
        assert_eq!(
            prepend_path(
                Path::new("/opt/stoat"),
                Some(OsString::from("/usr/bin:/bin"))
            ),
            OsString::from("/opt/stoat:/usr/bin:/bin")
        );
    }

    #[test]
    fn prepend_path_without_existing_is_just_dir() {
        assert_eq!(
            prepend_path(Path::new("/opt/stoat"), None),
            OsString::from("/opt/stoat")
        );
        assert_eq!(
            prepend_path(Path::new("/opt/stoat"), Some(OsString::new())),
            OsString::from("/opt/stoat")
        );
    }

    /// Drive [`accumulate_loop`] over `reads`, each entry one read's bytes, with
    /// `readable_now` answered from `pending`. Returns the chunks the sink saw
    /// and whether it ended with `Eof`.
    fn accumulated(reads: &[&[u8]], pending: &[bool]) -> (Vec<Vec<u8>>, bool) {
        let (chunks, eof) = accumulated_against(reads, pending, || true);
        (chunks.into_iter().map(|(bytes, _)| bytes).collect(), eof)
    }

    /// [`accumulated`] with a sink that decides per call whether to take the
    /// chunk. Each chunk is reported with whether that call was one it could
    /// have refused.
    fn accumulated_against(
        reads: &[&[u8]],
        pending: &[bool],
        mut take: impl FnMut() -> bool,
    ) -> (Vec<(Vec<u8>, bool)>, bool) {
        let mut next_read = 0;
        let mut next_pending = 0;
        let mut chunks: Vec<(Vec<u8>, bool)> = Vec::new();
        let mut eof = false;

        accumulate_loop(
            |buf| {
                let Some(bytes) = reads.get(next_read) else {
                    return Ok(0);
                };
                next_read += 1;
                let n = bytes.len().min(buf.len());
                buf[..n].copy_from_slice(&bytes[..n]);
                Ok(n)
            },
            || {
                let answer = pending.get(next_pending).copied().unwrap_or(false);
                next_pending += 1;
                answer
            },
            |out| match out {
                PtyOutput::Data { bytes, may_refuse } => {
                    if may_refuse && !take() {
                        return false;
                    }
                    chunks.push((bytes.to_vec(), may_refuse));
                    true
                },
                PtyOutput::Eof => {
                    eof = true;
                    true
                },
            },
        );

        (chunks, eof)
    }

    #[test]
    fn reads_arriving_together_reach_the_sink_as_one_chunk() {
        // The point of the accumulation. Three reads with more already pending
        // after the first two cost one parse rather than three.
        let (chunks, eof) = accumulated(&[b"one", b"two", b"three"], &[true, true, false]);

        assert_eq!(chunks, vec![b"onetwothree".to_vec()]);
        assert!(eof, "ends with Eof");
    }

    #[test]
    fn a_lull_flushes_rather_than_waiting_for_more() {
        // Accumulating past what is already waiting would trade latency for
        // batching, so a read with nothing behind it goes on by itself.
        let (chunks, eof) = accumulated(&[b"one", b"two"], &[false, false]);

        assert_eq!(chunks, vec![b"one".to_vec(), b"two".to_vec()]);
        assert!(eof, "ends with Eof");
    }

    /// A sink that refuses does not park the reader while output is still
    /// waiting. Draining the pty is what keeps the child running, so the bytes
    /// are held and the reader goes back for more.
    #[test]
    fn a_refused_chunk_is_held_while_there_is_more_to_read() {
        // The first hand-off is refused with more already pending, so the
        // reader takes that in too rather than waiting to be listened to.
        let calls = std::cell::Cell::new(0);
        let (chunks, eof) =
            accumulated_against(&[b"one", b"two", b"three"], &[false, true, false], || {
                calls.set(calls.get() + 1);
                calls.get() > 1
            });

        assert_eq!(
            chunks,
            vec![(b"onetwo".to_vec(), true), (b"three".to_vec(), true)],
            "the refused bytes come back with what was read while they waited",
        );
        assert!(eof, "ends with Eof");
    }

    /// Holding refused bytes is only safe while more is on its way. With
    /// nothing left to read the next read would park on a quiet child, and the
    /// bytes would sit there with nothing to release them, so the reader waits
    /// on the sink instead.
    #[test]
    fn a_refused_chunk_with_nothing_behind_it_is_handed_over_anyway() {
        // The read below stands in for one that would park on a quiet child.
        // Reaching it while bytes are still held is the stall itself, so the
        // reader has to have insisted before it gets there.
        let holding = std::cell::Cell::new(false);
        let mut reads = [b"only"].into_iter();
        let mut chunks: Vec<Vec<u8>> = Vec::new();

        accumulate_loop(
            |buf| {
                let Some(bytes) = reads.next() else {
                    assert!(!holding.get(), "went back to a read still holding output");
                    return Ok(0);
                };
                buf[..bytes.len()].copy_from_slice(bytes);
                Ok(bytes.len())
            },
            || false,
            |out| match out {
                PtyOutput::Data { bytes, may_refuse } => {
                    if may_refuse {
                        holding.set(true);
                        return false;
                    }
                    holding.set(false);
                    chunks.push(bytes.to_vec());
                    true
                },
                PtyOutput::Eof => true,
            },
        );

        assert_eq!(
            chunks,
            vec![b"only".to_vec()],
            "handed over on a call it could not refuse",
        );
    }

    #[test]
    fn a_full_buffer_flushes_mid_burst() {
        // Output still pending cannot hold the flush off forever, or the burst
        // would have no bound. The buffer's worth then goes out in sink-sized
        // calls, since one call is a stretch the main thread cannot render in.
        let flood = vec![b'x'; READ_BUF_SIZE];
        let (chunks, eof) = accumulated(&[&flood, b"tail"], &[true, true]);

        assert_eq!(
            chunks.iter().map(Vec::len).collect::<Vec<_>>(),
            vec![
                HANDOFF_SLICE,
                HANDOFF_SLICE,
                HANDOFF_SLICE,
                HANDOFF_SLICE,
                4
            ],
            "the buffer's worth in slices, then what came after it",
        );
        assert_eq!(
            chunks.concat(),
            [flood, b"tail".to_vec()].concat(),
            "every byte reaches the sink once, in order",
        );
        assert!(eof, "ends with Eof");
    }

    #[test]
    fn bytes_held_when_the_shell_closes_reach_the_sink_first() {
        // A burst interrupted by end of input still has to be handed on, or the
        // child's last output is lost with it.
        let (chunks, eof) = accumulated(&[b"parting"], &[true]);

        assert_eq!(chunks, vec![b"parting".to_vec()]);
        assert!(eof, "ends with Eof");
    }

    #[test]
    fn a_descriptor_reads_as_pending_only_once_something_is_waiting() {
        // What decides whether a burst keeps accumulating. Answering yes on an
        // empty descriptor would park the reader in a blocking read holding
        // bytes the sink has not seen.
        let (reader, mut writer) = io::pipe().expect("pipe");
        let fd = dup_fd(reader.as_raw_fd()).expect("dup a pipe end");

        assert!(!fd_readable_now(&fd), "nothing written yet");
        writer.write_all(b"x").expect("write");
        assert!(fd_readable_now(&fd), "a byte is waiting");
    }

    #[test]
    fn a_real_pty_master_hands_out_a_descriptor_to_poll() {
        // The batching hinges on this. A master that stopped exposing its
        // descriptor would drop the reader back to flushing per read silently,
        // with every other test still passing.
        let pair = portable_pty::native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");

        assert!(dup_for_polling(pair.master.as_ref()).is_some());
    }

    #[test]
    fn a_descriptor_the_kernel_rejects_leaves_nothing_to_poll() {
        // The degradation the accumulation leans on. With no descriptor to ask,
        // the reader hands every read on by itself, which is correct and merely
        // unbatched.
        assert!(dup_fd(-1).is_none(), "there is nothing to duplicate");
    }

    #[test]
    fn read_loop_chunks_at_the_buffer_boundary_then_signals_eof() {
        let data = vec![b'a'; READ_BUF_SIZE + 100];
        let mut sizes = Vec::new();
        let mut eof = false;
        read_loop(
            Cursor::new(data),
            &ReaderProgress::new(None),
            |out| match out {
                PtyOutput::Data { bytes, .. } => {
                    sizes.push(bytes.len());
                    true
                },
                PtyOutput::Eof => {
                    eof = true;
                    true
                },
            },
        );

        assert_eq!(
            sizes.iter().sum::<usize>(),
            READ_BUF_SIZE + 100,
            "every byte reaches the sink once"
        );
        assert!(
            sizes.iter().all(|size| *size <= HANDOFF_SLICE),
            "a buffer's worth goes out in sink-sized calls, not one: {sizes:?}",
        );
        assert_eq!(
            sizes.last(),
            Some(&100),
            "the remainder past the buffer is its own call"
        );
        assert!(eof, "ends with Eof");
    }

    /// A reader whose reads take from `pipe` at once and return only while `go`
    /// is set, as a read does whose thread stalls on its way out of the kernel.
    struct StallingReader {
        pipe: PipeReader,
        took: Sender<()>,
        go: Arc<AtomicBool>,
    }

    impl Read for StallingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let taken = self.pipe.read(buf);
            let _ = self.took.send(());
            while !self.go.load(Ordering::Acquire) {
                hint::spin_loop();
            }
            taken
        }
    }

    /// Output reads as taken once the sink has it. It does not while it waits in
    /// the pipe, while the read that took it has yet to return, or while the
    /// sink is offered it.
    #[test]
    fn output_reads_as_taken_once_the_sink_has_it() {
        let (pipe, mut writer) = io::pipe().expect("pipe");
        let progress = Arc::new(ReaderProgress::new(dup_fd(pipe.as_raw_fd())));
        let go = Arc::new(AtomicBool::new(false));
        let (took, reads) = mpsc::channel();
        let (offer, offers) = mpsc::channel();
        let (accept, accepted) = mpsc::channel::<()>();

        writer.write_all(b"x").expect("write");
        let waiting = progress.all_taken();

        let reader = thread::spawn({
            let progress = progress.clone();
            let go = go.clone();
            move || {
                read_loop(StallingReader { pipe, took, go }, &progress, |out| {
                    if matches!(out, PtyOutput::Data { .. }) {
                        let _ = offer.send(());
                        let _ = accepted.recv_timeout(GATE_TIMEOUT);
                    }
                    true
                })
            }
        });
        reads
            .recv_timeout(GATE_TIMEOUT)
            .expect("a read takes the output");
        let stalled = progress.all_taken();

        go.store(true, Ordering::Release);
        offers
            .recv_timeout(GATE_TIMEOUT)
            .expect("the sink is offered the output");
        // Time for the thread to fall asleep in the sink, where its run state
        // shows no work.
        thread::sleep(Duration::from_millis(20));
        let offered = progress.all_taken();

        accept.send(()).expect("the sink waits for the word");
        let taken = comes_true(|| progress.all_taken());

        drop(writer);
        reader.join().expect("the reader ends with its input");
        let ended = comes_true(|| progress.all_taken());

        // Only Linux tells a read that has yet to return from one that waits.
        let unseen = cfg!(not(target_os = "linux"));
        assert_eq!(
            (waiting, stalled, offered, taken, ended),
            (false, unseen, false, true, true),
            "in the pipe, in a read that has not returned, offered to the sink, taken by it, \
             and after the end of input",
        );
    }

    /// Whether `check` comes to hold within [`GATE_TIMEOUT`].
    fn comes_true(check: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + GATE_TIMEOUT;
        while !check() {
            if Instant::now() >= deadline {
                return false;
            }
            thread::yield_now();
        }
        true
    }

    /// How long a test waits for another thread before giving up.
    ///
    /// Far longer than a handful of channel sends takes, so a machine under load
    /// does not trip it, and short enough that a writer sending the wrong bytes
    /// reports that rather than running out the suite's own timeout.
    const GATE_TIMEOUT: Duration = Duration::from_secs(5);

    /// The lock and condvar a [`GatedWriter`] parks on until a test opens it.
    type Gate = Arc<(Mutex<bool>, Condvar)>;

    /// The bytes a [`GatedWriter`] has written, and the condvar it announces
    /// each write on.
    type Written = Arc<(Mutex<Vec<u8>>, Condvar)>;

    /// An in-memory [`Write`] that parks every write on a gate until it opens,
    /// then records the bytes, standing in for a PTY master whose child has
    /// stopped draining its input.
    struct GatedWriter {
        gate: Gate,
        written: Written,
    }

    impl Write for GatedWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let (open_lock, open_cvar) = &*self.gate;
            let mut open = open_lock.lock().unwrap();
            while !*open {
                open = open_cvar.wait(open).unwrap();
            }
            drop(open);

            let (buf_lock, buf_cvar) = &*self.written;
            buf_lock.lock().unwrap().extend_from_slice(buf);
            buf_cvar.notify_all();
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A writer over a [`GatedWriter`], beside the gate that releases it and the
    /// bytes it has written.
    fn gated_writer() -> (PtyWriter, Gate, Written) {
        let gate: Gate = Arc::new((Mutex::new(false), Condvar::new()));
        let written: Written = Arc::new((Mutex::new(Vec::new()), Condvar::new()));
        let queue_depth = Arc::new(AtomicUsize::new(0));
        let writer = PtyWriter {
            writer: spawn_writer(
                Box::new(GatedWriter {
                    gate: gate.clone(),
                    written: written.clone(),
                }),
                queue_depth.clone(),
            ),
            queue_depth,
        };
        (writer, gate, written)
    }

    /// Release a [`gated_writer`]'s writer thread and wait for it to write
    /// `len` bytes, giving up after [`GATE_TIMEOUT`].
    ///
    /// Returns what arrived either way, so a writer that sends the wrong bytes
    /// fails the caller's assertion rather than parking the suite here.
    fn open_gate(gate: &Gate, written: &Written, len: usize) -> Vec<u8> {
        let (open_lock, open_cvar) = &**gate;
        *open_lock.lock().unwrap() = true;
        open_cvar.notify_all();

        let deadline = Instant::now() + GATE_TIMEOUT;
        let (buf_lock, buf_cvar) = &**written;
        let mut got = buf_lock.lock().unwrap();
        while got.len() < len {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            got = buf_cvar.wait_timeout(got, left).unwrap().0;
        }
        got.clone()
    }

    #[test]
    fn a_queued_write_does_not_block_on_a_parked_writer() {
        let (writer, gate, written) = gated_writer();

        for chunk in [b"foo".as_slice(), b"bar".as_slice()] {
            writer.queue(chunk.to_vec()).unwrap();
        }
        assert!(
            written.0.lock().unwrap().is_empty(),
            "queueing returns while the writer is parked, so nothing is written yet",
        );
        assert_eq!(
            writer.queue_depth.load(Ordering::Relaxed),
            2,
            "both queued chunks count toward the backlog while the writer is parked",
        );

        assert_eq!(
            open_gate(&gate, &written, 6).as_slice(),
            b"foobar",
            "the queued chunks are written in order once the gate opens",
        );
    }

    /// The reader thread answers host queries with a clone of the writer the
    /// main thread types through. Both have to reach the one writer thread and
    /// count into the one backlog, or a reply goes somewhere else and the stall
    /// warning watches only what was typed.
    #[test]
    fn a_cloned_writer_shares_the_queue_and_its_backlog() {
        let (writer, gate, written) = gated_writer();
        let replies = writer.clone();

        writer.queue(b"keys".to_vec()).unwrap();
        replies.queue(b"reply".to_vec()).unwrap();

        assert_eq!(
            (
                writer.queue_depth.load(Ordering::Relaxed),
                replies.queue_depth.load(Ordering::Relaxed),
            ),
            (2, 2),
            "the clones count into one backlog, which either can read",
        );
        assert_eq!(
            open_gate(&gate, &written, 9).as_slice(),
            b"keysreply",
            "both clones feed the one writer thread",
        );
    }

    /// A settle reads keys still on their way to the child as unanswered, so a
    /// writer reads drained only once its thread has written every queued
    /// chunk.
    #[test]
    fn a_writer_reads_drained_once_its_queued_chunks_are_written() {
        let (writer, gate, written) = gated_writer();
        let fresh = writer.drained();
        writer.queue(b"keys".to_vec()).unwrap();
        let parked = writer.drained();

        open_gate(&gate, &written, 4);
        assert_eq!(
            (fresh, parked, comes_true(|| writer.drained())),
            (true, false, true),
            "drained before any write, not while a chunk waits, drained once it is written",
        );
    }

    #[test]
    #[ignore = "throughput benchmark; run with: cargo test -p stoatty --lib -- --ignored pty_read_throughput"]
    fn pty_read_throughput() {
        let total = 64 * 1024 * 1024;
        let (reader, mut writer) = io::pipe().unwrap();

        let feeder = thread::spawn(move || {
            let block = vec![b'x'; 64 * 1024];
            let mut left = total;
            while left > 0 {
                let n = block.len().min(left);
                if writer.write_all(&block[..n]).is_err() {
                    break;
                }
                left -= n;
            }
        });

        let mut chunks = 0usize;
        let mut bytes = 0usize;
        let start = Instant::now();
        read_loop(reader, &ReaderProgress::new(None), |out| {
            if let PtyOutput::Data { bytes: chunk, .. } = out {
                chunks += 1;
                bytes += chunk.len();
            }
            true
        });
        let elapsed = start.elapsed();
        feeder.join().unwrap();

        let mb = bytes as f64 / (1024.0 * 1024.0);
        eprintln!(
            "pty read {mb:.0}MB: {chunks} chunks, {elapsed:?}, {:.0} MB/s",
            mb / elapsed.as_secs_f64()
        );
    }

    #[test]
    fn push_tail_retains_only_the_newest_cap_bytes() {
        let mut tail = Vec::new();
        push_tail(&mut tail, b"abc", 4);
        assert_eq!(tail, b"abc", "within cap, nothing is dropped");

        push_tail(&mut tail, b"defg", 4);
        assert_eq!(
            tail, b"defg",
            "overflow drops the oldest, keeping the newest cap"
        );

        push_tail(&mut tail, b"hijklmn", 4);
        assert_eq!(
            tail, b"klmn",
            "a chunk longer than the cap supersedes the tail, keeping its own newest cap"
        );

        push_tail(&mut tail, b"opqr", 4);
        assert_eq!(
            tail, b"opqr",
            "a chunk exactly at the cap replaces the tail entirely"
        );
    }

    #[test]
    fn strip_escapes_reduces_the_repro_sample_to_the_error_line() {
        let raw = "\x1b[?1049l\x1b[?1006l\x1b[?1002l\x1b[?1000l\
                   Error: requested fixture `rust-lsp` was not found\n";
        assert_eq!(
            strip_escapes(raw),
            "Error: requested fixture `rust-lsp` was not found"
        );
    }

    #[test]
    fn strip_escapes_drops_osc_and_sgr_but_keeps_text_and_newlines() {
        let raw = "\x1b]0;window title\x07\x1b[31mred line\x1b[0m\nplain line";
        assert_eq!(strip_escapes(raw), "red line\nplain line");
    }

    #[derive(Debug)]
    struct StubKiller;

    impl ChildKiller for StubKiller {
        fn kill(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
            Box::new(StubKiller)
        }
    }

    /// A [`Child`] that has already exited with `code`, so [`spawn_waiter`] runs
    /// without a real process.
    #[derive(Debug)]
    struct StubChild {
        code: u32,
    }

    impl ChildKiller for StubChild {
        fn kill(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
            Box::new(StubKiller)
        }
    }

    impl Child for StubChild {
        fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
            Ok(Some(ExitStatus::with_exit_code(self.code)))
        }

        fn wait(&mut self) -> io::Result<ExitStatus> {
            Ok(ExitStatus::with_exit_code(self.code))
        }

        fn process_id(&self) -> Option<u32> {
            None
        }
    }

    /// The main thread reads the status as soon as the exit arrives, so the
    /// waiter stores it before the report, and reports once.
    #[test]
    fn the_waiter_stores_the_status_before_it_reports_the_exit() {
        let slot = Arc::new(Mutex::new(None));
        let (seen_tx, seen_rx) = mpsc::channel();
        let on_exit = {
            let slot = slot.clone();
            move || {
                let stored = slot.lock().unwrap().as_ref().map(ExitStatus::exit_code);
                seen_tx.send(stored).unwrap();
            }
        };

        spawn_waiter(
            Box::new(StubChild { code: 3 }),
            slot,
            Duration::ZERO,
            on_exit,
        )
        .join()
        .unwrap();

        assert_eq!(
            seen_rx.try_iter().collect::<Vec<_>>(),
            [Some(3)],
            "one report, with code 3 already stored",
        );
    }

    #[test]
    fn wait_exit_status_returns_the_status_once_the_waiter_stores_it() {
        let slot = Arc::new(Mutex::new(None));
        let store = thread::spawn({
            let slot = slot.clone();
            move || {
                thread::sleep(Duration::from_millis(5));
                *slot.lock().unwrap() = Some(ExitStatus::with_exit_code(3));
            }
        });

        let status = wait_exit_status(&slot, Duration::from_secs(10), Duration::from_millis(1));
        store.join().unwrap();
        assert_eq!(status.map(|status| status.exit_code()), Some(3));
    }

    #[test]
    fn wait_exit_status_times_out_when_the_child_never_exits() {
        let status = wait_exit_status(
            &Mutex::new(None),
            Duration::from_millis(5),
            Duration::from_millis(1),
        );
        assert!(status.is_none(), "no status resolved within the timeout");
    }
}
