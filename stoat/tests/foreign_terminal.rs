//! Guard tests for the foreign-terminal path, driving a real stoat process on a
//! real pty with nothing answering its ident handshake.
//!
//! Gated on the `fixture` feature, so a plain `cargo test` never builds them.
//! They also need the binary built, which testing the library does not do:
//!
//! ```sh
//! cargo build -p stoat_bin
//! cargo test -p stoat --features fixture --test foreign_terminal
//! ```
//!
//! Every layer these assert over has its own unit tests. Only this tier shows
//! the layers composing in a real process. A session that never hears from a
//! stoatty must put nothing but its detection probe on the wire, however the
//! handshake, the emit gate, and the render branches each behave in isolation.
//! And input after a resize depends on the real binary, which blocks SIGWINCH
//! on every thread and takes it on one. No unit test controls that. A
//! termination signal reaches only a real process, so the quit it causes shows
//! only here. The program's own startup decides what becomes of a session and of
//! the files that one command line asks for, so a start with both runs here too.

use portable_pty::{Child, CommandBuilder, ExitStatus, MasterPty, PtySize};
use std::{
    io::{Read, Write},
    os::unix::{net::UnixStream, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child as ServerChild, Command, Stdio},
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use stoat::term_screen::TermScreen;
use tempfile::TempDir;

/// The APC introducer plus the namespace tag every stoatty frame opens with.
const APC_INTRODUCER: &[u8] = b"\x1b_Gstoatty;";
/// The primary device attributes request that stoat sends behind its keyboard
/// protocol query, which every real terminal answers at once.
const DA1_QUERY: &[u8] = b"\x1b[c";
/// The answer to [`DA1_QUERY`] that stoat's own terminal screen gives, which
/// tells the query that the terminal has no keyboard protocol.
const DA1_REPLY: &[u8] = b"\x1b[?6c";

/// Pause after each key, long enough for a frame to be painted and flushed.
const KEY_SETTLE: Duration = Duration::from_millis(600);

/// How long to wait for the process to exit after the quit.
///
/// A quit writes the session's state and waits until the disk holds it. A busy
/// disk stalls that wait for many seconds, which says nothing about the behavior
/// under test, so the bound ends only a session that hangs.
const EXIT_TIMEOUT: Duration = Duration::from_secs(60);

/// How long the screen has to show what a step expects once the session is up.
/// Far past one frame and the startup handshake's fallback window, so a loaded
/// machine still passes, and short enough that a missed step fails the run
/// quickly.
const SCREEN_TIMEOUT: Duration = Duration::from_secs(10);

/// The bound on each wait that spans the startup of a spawned process.
///
/// A loaded machine stalls a process that pages in a large debug binary for
/// longer than any step takes. That stall says nothing about the behavior under
/// test. The startup lasts until the first frame, or until the socket for a
/// process with no screen, and each step after it gets [`SCREEN_TIMEOUT`].
const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);

/// What a spawned session must not inherit.
///
/// A test that runs inside stoatty carries every marker of it, and a child that
/// inherits one makes a claim that no one honors. A test that runs in a shell of
/// stoat's own carries the socket of that instance, which takes the files that a
/// child is asked to open. The XDG overrides go too, so config, data, and state
/// resolve under the scratch home.
const ISOLATED_VARS: [&str; 9] = [
    "STOATTY",
    "STOATTY_VERSION",
    "STOATTY_LOG_ID",
    "STOATTY_WINDOW_SOCKET",
    "STOAT_AGENT_SOCK",
    "STOAT_TERM_ID",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
];

/// The detachable session [`AttachServer`] serves and a client attaches to.
const ATTACH_NAME: &str = "guard";

/// A stoat process on a real pty, with everything it writes collected.
///
/// The two directories are held for the run, so the fixture repository and the
/// scratch home outlive the process that reads them.
struct Session {
    child: Box<dyn Child + Send + Sync>,
    master: Box<dyn MasterPty + Send>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    output: Arc<Mutex<Vec<u8>>>,
    collector: JoinHandle<()>,
    dirs: (TempDir, TempDir),
    /// Each grid the pty took, as the output length when it took effect, then
    /// its columns and rows. The first entry is the grid the session started
    /// on.
    grids: Vec<(usize, u16, u16)>,
}

impl Session {
    /// [`Self::start_in`] with a fresh [`fixture_workspace`].
    fn start(cols: u16, rows: u16) -> Self {
        Session::start_in(cols, rows, fixture_workspace())
    }

    /// Spawn a session in `workspace`, and wait until it reads keys.
    ///
    /// The startup handshake holds fd 0 until it gives up on a reply, which
    /// nothing here sends, and it hands over what was typed meanwhile only as it
    /// ends. So an insert-mode round trip on screen shows the handshake is over
    /// and the input thread reads keys, however slowly the process started.
    ///
    /// The `i` goes out at the spawn, so the handshake's replay of what was
    /// typed at launch stays covered. Frames go out only after the handshake,
    /// so the first one gets [`STARTUP_TIMEOUT`], and the round trip's deadline
    /// starts at that frame.
    fn start_in(cols: u16, rows: u16, workspace: (TempDir, TempDir, PathBuf, PathBuf)) -> Self {
        let mut session = Session::spawn_in(cols, rows, workspace, &[]);
        session.send("i");
        let painted = session.settles_within(STARTUP_TIMEOUT, |screen| {
            screen.contains(" NOR ") || screen.contains(" INS ")
        });
        let inserting = session.settles(|screen| screen.contains(" INS "));
        session.send("\x1b");
        let normal = session.settles(|screen| screen.contains(" NOR "));

        assert_eq!(
            (painted, inserting, normal),
            (true, true, true),
            "the session reads keys:\n{}",
            session.screen_text(),
        );
        session
    }

    /// Spawn stoat in a `history` fixture repository on a `cols` by `rows` pty.
    fn spawn(cols: u16, rows: u16) -> Self {
        Session::spawn_in(cols, rows, fixture_workspace(), &[])
    }

    /// Spawn stoat with `args` on a `cols` by `rows` pty, in the repository and
    /// the home that `workspace` holds.
    fn spawn_in(
        cols: u16,
        rows: u16,
        workspace: (TempDir, TempDir, PathBuf, PathBuf),
        args: &[&str],
    ) -> Self {
        let binary = stoat_binary();
        let (repo_dir, home_dir, root, home) = workspace;
        let pair = portable_pty::native_pty_system()
            .openpty(pty_size(cols, rows))
            .expect("open a pty");

        let mut cmd = CommandBuilder::new(&binary);
        cmd.args(args);
        cmd.cwd(&root);
        for key in ISOLATED_VARS {
            cmd.env_remove(key);
        }
        cmd.env("HOME", &home);
        cmd.env("TERM", "xterm-256color");

        let child = pair.slave.spawn_command(cmd).expect("spawn stoat");
        // The child owns the only slave fd from here, so the reader below sees
        // EOF when it exits rather than blocking forever on this one.
        drop(pair.slave);

        let writer = Arc::new(Mutex::new(pair.master.take_writer().expect("pty writer")));
        let mut reader = pair.master.try_clone_reader().expect("pty reader");
        let output = Arc::new(Mutex::new(Vec::new()));
        let collector = thread::spawn({
            let output = Arc::clone(&output);
            // Weak, so the session's own drop of the writer still closes it.
            let answers = Arc::downgrade(&writer);
            move || {
                let mut chunk = [0u8; 8192];
                while let Ok(read) = reader.read(&mut chunk) {
                    if read == 0 {
                        break;
                    }
                    // A real terminal answers the keyboard query's DA1 request,
                    // so a session here does not wait out the query's timeout.
                    // The search reaches back into the bytes before this read,
                    // so it finds a request that a read boundary split.
                    let requests = {
                        let mut output = output.lock().expect("output lock");
                        let from = output.len().saturating_sub(DA1_QUERY.len() - 1);
                        output.extend_from_slice(&chunk[..read]);
                        output[from..]
                            .windows(DA1_QUERY.len())
                            .filter(|window| *window == DA1_QUERY)
                            .count()
                    };
                    if let Some(writer) = answers.upgrade() {
                        let mut writer = writer.lock().expect("writer lock");
                        for _ in 0..requests {
                            let _ = writer.write_all(DA1_REPLY);
                        }
                        let _ = writer.flush();
                    }
                }
            }
        });

        Session {
            child,
            master: pair.master,
            writer,
            output,
            collector,
            dirs: (repo_dir, home_dir),
            grids: vec![(0, cols, rows)],
        }
    }

    fn send(&mut self, keys: &str) {
        let mut writer = self.writer.lock().expect("writer lock");
        writer.write_all(keys.as_bytes()).expect("write keys");
        writer.flush().expect("flush keys");
    }

    /// Resize the pty, which has the kernel send the session a SIGWINCH.
    fn resize(&mut self, cols: u16, rows: u16) {
        let at = self.output.lock().expect("output lock").len();
        self.master
            .resize(pty_size(cols, rows))
            .expect("resize the pty");
        self.grids.push((at, cols, rows));
    }

    /// Whether the session writes `bytes` within [`STARTUP_TIMEOUT`], for what
    /// never reaches the screen, such as the handshake's probe.
    fn wrote(&self, bytes: &[u8]) -> bool {
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            if find(&self.output.lock().expect("output lock"), bytes).is_some() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Whether the screen reaches a state `done` accepts within
    /// [`SCREEN_TIMEOUT`].
    ///
    /// Read off the screen rather than the byte stream, because a frame writes
    /// only the cells that changed. A report over an earlier one in the same
    /// style reaches the wire in pieces wherever the two share a character.
    ///
    /// Polled rather than slept, so a passing run waits one frame rather than
    /// the whole bound, and a stalled session still gets the whole bound.
    fn settles(&self, done: impl Fn(&str) -> bool) -> bool {
        self.settles_within(SCREEN_TIMEOUT, done)
    }

    /// [`Self::settles`] with its own bound, for a wait that spans the
    /// process's startup.
    fn settles_within(&self, timeout: Duration, done: impl Fn(&str) -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if done(&self.screen_text()) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// The screen's rows as text, one line each, for a search or a failure
    /// message.
    fn screen_text(&self) -> String {
        let screen = self.screen();
        (0..screen.rows())
            .map(|row| screen.row(row).iter().map(|cell| cell.ch).collect())
            .collect::<Vec<String>>()
            .join("\n")
    }

    /// The screen the output so far paints, replayed onto a grid that takes
    /// each resize at the point in the output where it happened.
    fn screen(&self) -> TermScreen {
        let output = self.output.lock().expect("output lock");
        let (_, cols, rows) = self.grids[0];
        let mut screen = TermScreen::new(rows, cols);

        let mut fed = 0;
        for &(at, cols, rows) in &self.grids[1..] {
            screen.feed(&output[fed..at]);
            screen.resize(rows, cols);
            fed = at;
        }
        screen.feed(&output[fed..]);
        screen
    }

    /// Quit the session, and return how it exited with everything it wrote.
    ///
    /// Through the command rather than ctrl-c, which quits nothing here. Normal
    /// mode binds that key to a comment toggle and a run pane to an interrupt,
    /// and raw mode delivers it as a key, not as SIGINT. Nothing is modified in
    /// a fresh fixture workspace, so this quits with no confirmation to answer.
    fn quit(mut self) -> (ExitStatus, Vec<u8>) {
        self.send(":quit-all\r");
        let (status, captured, _dirs) = self.wait();
        (status, captured)
    }

    /// Wait for the session to exit, and return how it exited, everything it
    /// wrote, and its directories, which stay alive for a check of what it left.
    fn wait(self) -> (ExitStatus, Vec<u8>, (TempDir, TempDir)) {
        let Session {
            mut child,
            master: _master,
            writer,
            output,
            collector,
            dirs,
            grids: _,
        } = self;
        drop(writer);

        let status = wait_for_exit(&mut child);
        collector.join().expect("join the reader");
        let captured = output.lock().expect("output lock").clone();
        (status, captured, dirs)
    }
}

/// A detachable session that serves [`ATTACH_NAME`], started as a client starts
/// one, with no terminal of its own.
///
/// The server is killed on drop, so a run that fails before the quit leaves no
/// server behind.
struct AttachServer {
    child: ServerChild,
}

impl AttachServer {
    /// Start the server in `root` with `home` as its home, and wait until it
    /// accepts a connection.
    fn spawn(root: &Path, home: &Path) -> Self {
        let mut command = Command::new(stoat_binary());
        command
            .args(["--attach-serve", ATTACH_NAME])
            .current_dir(root)
            .env("HOME", home)
            .env("TERM", "xterm-256color")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for key in ISOLATED_VARS {
            command.env_remove(key);
        }
        // SAFETY: setsid is async-signal-safe and touches only the child's
        // session, which is all that runs between fork and exec. The server
        // takes the pty it opens as its terminal, which only a session leader
        // with no terminal does.
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let server = AttachServer {
            child: command.spawn().expect("spawn the attach server"),
        };

        let file = format!("attach-{ATTACH_NAME}.sock");
        let socket = stoat_log::socket_dir(home.join(".local/state/stoat"), &file).join(file);
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        while UnixStream::connect(&socket).is_err() {
            assert!(
                Instant::now() < deadline,
                "the attach server never accepted"
            );
            thread::sleep(Duration::from_millis(20));
        }
        server
    }

    /// Whether the server exits with success within [`EXIT_TIMEOUT`].
    fn exits_cleanly(mut self) -> bool {
        let deadline = Instant::now() + EXIT_TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().expect("poll the attach server") {
                return status.success();
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for AttachServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The commit picker is where the leak was reported, so this drives the surface
/// that produced it rather than an idle screen. The picker's list and diff both
/// pool, and its graph strokes paths, so a regression in any of the three gates
/// shows up here as a frame that should not exist.
#[test]
fn a_foreign_terminal_receives_nothing_but_the_hello_probe() {
    // The oldest commit of the history fixture, which the picker lists.
    let listed = "add api endpoints";

    let mut session = Session::start(120, 40);
    session.send(":git ls\r");
    let opened = session.settles(|screen| screen.contains(listed));
    session.send("\x1b[B");
    thread::sleep(KEY_SETTLE);
    session.send("\x1b");
    // A quit sent while the Escape is still unread reaches the input thread
    // with it in one read, which parses as an Alt chord, so the quit waits for
    // the picker to close.
    let closed = session.settles(|screen| !screen.contains(listed));
    let (status, captured) = session.quit();

    assert_eq!(
        (opened, closed),
        (true, true),
        "the picker opens, and the Escape closes it"
    );
    assert_eq!(
        apc_subcommands(&captured),
        ["hello"],
        "the probe is the only frame a terminal that cannot read them should \
         ever see, but the session emitted more",
    );
    assert!(
        status.success(),
        "the session should quit cleanly when asked, got {status:?}",
    );
}

/// A resize repaints the screen on its own, and a key typed after it reaches the
/// app on its own, each with no later key to carry it.
///
/// The process blocks SIGWINCH on every thread, and one thread takes it and
/// writes the input thread's resize pipe. crossterm never sees the signal, so a
/// key that turns ready with a resize reads like any other. The cursor position
/// at the right end of the bar shows the repaint, and the follow toggle's
/// report shows the key.
#[test]
fn a_resize_and_the_key_after_it_land_without_another_key() {
    let mut session = Session::start(120, 40);
    session.resize(100, 40);
    let repainted = session.settles(bar_reaches_the_edge);
    let after_resize = session.screen_text();

    session.send(" hf");
    let reported = session.settles(|screen| screen.contains("follow changes on"));
    let after_key = session.screen_text();
    let (status, _) = session.quit();

    assert!(
        repainted,
        "the resize repaints the bar at the new width:\n{after_resize}"
    );
    assert!(
        reported,
        "the follow report reaches the screen with no later key:\n{after_key}"
    );
    assert!(
        status.success(),
        "the session quits cleanly when asked, got {status:?}",
    );
}

/// A resize that lands while the startup handshake owns fd 0 repaints the
/// screen once the session starts reading.
///
/// A tiling window manager resizes a new terminal as it opens, so the first
/// resize often lands inside the handshake. The thread that takes SIGWINCH
/// writes the input thread's pipe during the handshake too, and the byte waits
/// there until the session starts reading.
#[test]
fn a_resize_during_the_handshake_repaints_after_it() {
    let mut session = Session::spawn(120, 40);
    // The probe goes out after the resize pipe is registered, and nothing here
    // answers it, so the handshake holds fd 0 for its whole fallback window.
    let probing = session.wrote(APC_INTRODUCER);
    session.resize(100, 40);
    // The repaint is the session's first frame, which goes out only once the
    // handshake ends, so its wait spans what is left of the startup.
    let repainted = session.settles_within(STARTUP_TIMEOUT, bar_reaches_the_edge);
    let screen = session.screen_text();
    let (status, _) = session.quit();

    assert_eq!(
        (probing, repainted),
        (true, true),
        "the resize repaints the bar at the new width:\n{screen}"
    );
    assert!(
        status.success(),
        "the session quits cleanly when asked, got {status:?}",
    );
}

/// A shell's output shows in its pane with no key after the command that opened
/// it.
///
/// The shell pauses before each of its two lines, so each one comes in a frame
/// of its own. The frame of the first line captures the pane. The frame of the
/// second replays that capture with a row painted over it, and the line shows
/// only if the UI thread writes that row. A shell that goes on printing has its
/// pane paint whole in time, which would show the line without that write.
#[test]
fn a_shells_output_shows_with_no_key_after_it() {
    let workspace = fixture_workspace();
    let config_dir = workspace.3.join(".config/stoat");
    std::fs::create_dir_all(&config_dir).expect("create the config dir");
    std::fs::write(
        config_dir.join("config.stcfg"),
        r#"on init {
            terminal.shell = "/bin/sh";
            terminal.args = [
                "-c",
                "sleep 0.5; echo first line; sleep 0.5; echo second line; exec cat"
            ];
        }"#,
    )
    .expect("write the config");

    let mut session = Session::start_in(120, 40, workspace);
    session.send(":terminal\r");
    let shown =
        session.settles(|screen| screen.contains("first line") && screen.contains("second line"));
    let screen = session.screen_text();
    // The shell pane keeps every key but the tab prefix, so the quit goes to an
    // editor in a tab of its own.
    session.send("\x01c");
    let (status, _) = session.quit();

    assert!(shown, "both lines should reach the screen:\n{screen}");
    assert!(
        status.success(),
        "the session should quit cleanly when asked, got {status:?}",
    );
}

/// A termination signal quits the session through its normal exit path, which
/// the removed agent socket and the clean exit status show.
///
/// The socket has to exist before the signal, or a session that never bound
/// one passes for a session that removed it.
#[test]
fn a_termination_signal_quits_the_session_and_removes_its_socket() {
    let ended_by = |signal: libc::c_int| {
        let session = Session::start(120, 40);
        let deadline = Instant::now() + SCREEN_TIMEOUT;
        let bound = loop {
            if agent_sockets(session.dirs.1.path()).len() == 1 {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            thread::sleep(Duration::from_millis(20));
        };

        let pid = session.child.process_id().expect("the session's pid");
        // SAFETY: kill takes two values and touches no memory.
        let sent = unsafe { libc::kill(pid as libc::pid_t, signal) };
        assert_eq!(sent, 0, "signal {signal} reaches the session");

        let (status, _, dirs) = session.wait();
        (bound, status.success(), agent_sockets(dirs.1.path()))
    };

    assert_eq!(
        [libc::SIGHUP, libc::SIGINT, libc::SIGTERM].map(ended_by),
        [
            (true, true, Vec::new()),
            (true, true, Vec::new()),
            (true, true, Vec::new()),
        ],
    );
}

/// A terminal that attaches to a running session gets the whole screen and
/// reads keys, with no key needed first.
///
/// The re-entry asks the new terminal nothing. The handshake that identifies the
/// terminal reads fd 0 at the same moment, and nothing here answers a query. A
/// re-entry that asks for the cursor waits out its query and draws nothing.
#[test]
fn an_attach_paints_the_new_terminal_and_reads_its_keys() {
    let workspace = fixture_workspace();
    let server = AttachServer::spawn(&workspace.2, &workspace.3);
    let mut client = Session::spawn_in(120, 40, workspace, &["--attachable", ATTACH_NAME]);

    let painted = client.settles_within(STARTUP_TIMEOUT, |screen| screen.contains(" NOR "));
    client.send("i");
    let inserting = client.settles(|screen| screen.contains(" INS "));
    client.send("\x1b");
    let normal = client.settles(|screen| screen.contains(" NOR "));
    let screen = client.screen_text();
    let (status, _) = client.quit();

    assert_eq!(
        (
            painted,
            inserting,
            normal,
            status.success(),
            server.exits_cleanly()
        ),
        (true, true, true, true, true),
        "the attached screen and its keys:\n{screen}",
    );
}

/// A start that asks for a session and for a file shows both.
///
/// `--resume` roots the session in a folder above the one the command was typed
/// in. The file of the command line is still the one of that folder.
#[test]
fn a_resumed_session_shows_the_file_of_the_command_line() {
    let (repo_dir, home_dir, root, home) = fixture_workspace();
    let below = root.join("below");
    std::fs::create_dir(&below).expect("create the folder below the root");
    for (name, text) in [
        ("left.txt", "left text"),
        ("right.txt", "right text"),
        ("below/new.txt", "new text"),
    ] {
        std::fs::write(root.join(name), text).expect("write a file");
    }

    let mut saving = Session::spawn_in(
        120,
        40,
        (repo_dir, home_dir, root, home.clone()),
        &["left.txt", "right.txt"],
    );
    let opened = saving.settles_within(STARTUP_TIMEOUT, |screen| {
        screen.contains("left text") && screen.contains("right text")
    });
    assert!(opened, "the first screen:\n{}", saving.screen_text());
    saving.send(":quit-all\r");
    let (_, _, (repo_dir, home_dir)) = saving.wait();

    let resumed = Session::spawn_in(
        120,
        40,
        (repo_dir, home_dir, below, home),
        &["--resume", "new.txt"],
    );
    let shown = resumed.settles_within(STARTUP_TIMEOUT, |screen| {
        screen.contains("left text") && screen.contains("new text")
    });
    let screen = resumed.screen_text();
    let (status, _) = resumed.quit();

    assert_eq!(
        (shown, status.success()),
        (true, true),
        "the resumed screen:\n{screen}",
    );
}

/// Whether the status bar on `screen` reaches the right edge of the grid.
///
/// The bar ends with the cursor position, right-aligned to the width stoat laid
/// out against. A frame laid out for a wider grid has that end cut off, so the
/// position shows only once stoat lays out against the grid the pty has.
fn bar_reaches_the_edge(screen: &str) -> bool {
    screen
        .lines()
        .last()
        .is_some_and(|bar| bar.trim_end().ends_with("1:1"))
}

/// The stoat binary, resolved from this test executable's own directory.
///
/// `CARGO_BIN_EXE_*` is unavailable here, since the binary belongs to
/// `stoat_bin` rather than this package. Walking up from the test binary
/// instead follows whatever target directory and profile the run uses.
///
/// Cargo before 1.100 builds a test executable in the profile's `deps`
/// directory. From 1.100 on, it builds one in `build/<package>/<hash>/out`.
/// The binary sits in the profile directory above either one.
fn stoat_binary() -> PathBuf {
    let exe = std::env::current_exe().expect("this test's own path");
    let profile = exe
        .ancestors()
        .skip(1)
        .find(|dir| dir.ends_with("deps") || dir.ends_with("build"))
        .and_then(Path::parent)
        .expect("a test executable sits under a cargo profile directory");
    let binary = profile.join("stoat");

    assert!(
        binary.is_file(),
        "no stoat binary at {}. Testing the library does not build it, so run \
         `cargo build -p stoat_bin` first. This opt-in tier fails loudly rather \
         than skipping when a prerequisite is missing.",
        binary.display(),
    );
    binary
}

/// A `history` fixture repository plus a scratch home, so the spawned session
/// reads no config and writes no state belonging to whoever ran the test.
///
/// Both [`TempDir`] guards come back so the caller can hold them for the run.
fn fixture_workspace() -> (TempDir, TempDir, PathBuf, PathBuf) {
    let repo_dir = tempfile::tempdir().expect("create the repo tempdir");
    let home_dir = tempfile::tempdir().expect("create the home tempdir");
    let root = std::fs::canonicalize(repo_dir.path()).expect("canonicalize the repo dir");
    let home = std::fs::canonicalize(home_dir.path()).expect("canonicalize the home dir");

    stoat::fixture::materialize("history", &root).expect("materialize the history fixture");
    (repo_dir, home_dir, root, home)
}

/// The agent sockets in the stoat state directory under `home`, sorted, and
/// none when the directory does not read.
fn agent_sockets(home: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(home.join(".local/state/stoat")) else {
        return Vec::new();
    };
    let mut sockets: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("agent-") && name.ends_with(".sock"))
        })
        .collect();
    sockets.sort();
    sockets
}

/// Every stoatty sub-command in `bytes`, in emission order.
///
/// Reads the name between the introducer and whatever ends it -- an argument
/// separator, the string terminator, or the bell some intermediaries substitute
/// for it -- so a frame counts whether or not it carries arguments.
fn apc_subcommands(bytes: &[u8]) -> Vec<String> {
    let mut subs = Vec::new();
    let mut rest = bytes;

    while let Some(at) = find(rest, APC_INTRODUCER) {
        let payload = &rest[at + APC_INTRODUCER.len()..];
        let end = payload
            .iter()
            .position(|&b| b == b';' || b == 0x1b || b == 0x07)
            .unwrap_or(payload.len());
        subs.push(String::from_utf8_lossy(&payload[..end]).into_owned());
        rest = &payload[end..];
    }

    subs
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Poll until the child exits, killing it and failing if it overruns
/// [`EXIT_TIMEOUT`]. A hung session is a failure of the same run, not something
/// to leave behind for the next one.
fn wait_for_exit(child: &mut Box<dyn Child + Send + Sync>) -> ExitStatus {
    let deadline = Instant::now() + EXIT_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait().expect("poll the child") {
            return status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("stoat did not exit within {EXIT_TIMEOUT:?} of the quit");
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn pty_size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}
