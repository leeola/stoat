//! Hands the whole window to a plain `stoat` on a remote host, over ssh or
//! over mosh.
//!
//! One session is on screen at a time. While the remote runs, the local stoat
//! is a byte pipe. The input thread reads fd 0 raw and writes it to the remote
//! PTY, and the PTY's output reaches stdout untouched. Under ssh the remote
//! stoat therefore handshakes with the local stoatty directly, since its
//! `hello` reaches stoatty and the ident reply rides fd 0 back through the
//! pipe. Under mosh it does not: mosh-server's emulator drops APC, so the
//! remote runs plain and its handshake resolves on the DSR probe.
//!
//! Nothing tells the remote what this terminal already holds, so the local
//! emitters forget their terminal-side tracking before the handoff and rebuild
//! it from scratch on return.
//!
//! The remote runs as an attachable session named after the local workspace's
//! uid, so it outlives the link and a later handoff lands back in the same
//! running editor. The uid is stable across local restarts, which is what makes
//! that hold with no state kept on either side.

use crate::host::terminal::TerminalSession;
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    io::{PipeReader, PipeWriter, Write},
    sync::{Arc, Mutex},
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// Remote output kept for the exit report.
///
/// The remote prints its errors inside the alternate screen, which its own exit
/// tears down, so the text is gone by the time anyone reads the status bar.
/// This much of the tail always covers the last line.
const TAIL_BYTES: usize = 4096;

/// Which program carries the remote session.
///
/// The two differ in how the remote command is spelled and in how the escape
/// key is disabled, not in how the window is handed over. One passthrough
/// therefore serves both, and this is the only thing it branches on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Transport {
    Ssh,
    Mosh,
}

/// The remote host a workspace's window was last handed to and did not close
/// cleanly.
///
/// A reopen of that workspace reconnects to this, so it holds everything
/// the ssh session's `connect` needs to run again: which program carries
/// the session, where it goes, and what the remote editor was told to open.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteTarget {
    pub transport: Transport,
    pub host: String,
    pub args: Vec<String>,
}

/// What the app tells the UI thread to do while a remote session owns the
/// screen.
pub enum UiControl {
    /// A remote session takes the terminal. Pop the keyboard flags, so ssh or
    /// mosh reads keys as the terminal sends them with nothing pushed, and a
    /// Ctrl-C at a password prompt interrupts it.
    HandOver,
    /// Remote bytes to write to stdout as they are, framing included.
    Raw(Vec<u8>),
    /// The screen is this session's again, after a remote session or for a
    /// terminal that attached. Re-enter the alternate screen and repaint.
    ///
    /// After a [`Self::HandOver`], push the keyboard flags again when the
    /// terminal speaks the protocol.
    Resume,
}

/// The passthrough state the input thread reads to decide what fd 0 feeds.
///
/// Shared between the app and that thread, which is why it is behind a lock
/// rather than owned by either. The app moves it through the states and the
/// input thread only observes.
pub struct PassthroughSlot {
    state: Mutex<SlotState>,
    ack_tx: UnboundedSender<()>,
    /// Read end of the wake pipe, which the input thread parks on beside fd 0
    /// while the slot is idle.
    ///
    /// A pipe rather than a poll interval, so an idle session costs no wakes at
    /// all and a state change is seen the moment it happens rather than up to
    /// one interval later.
    wake_rx: PipeReader,
    /// Write end, poked by whichever state change the idle thread has to
    /// notice.
    wake_tx: Mutex<PipeWriter>,
}

#[derive(Clone)]
pub enum SlotState {
    Idle,
    Pending,
    Active(Arc<dyn TerminalSession>),
    /// A newly attached terminal needs identifying, and only the thread that
    /// owns fd 0 runs the probe. It reverts to [`Self::Idle`] once the answer
    /// is on its way to the app.
    Handshake,
    /// The terminal on fd 0 reports another cell size, and the input thread asks
    /// for its ident again. It reverts to [`Self::Idle`] once the answer, if one
    /// came, is on its way to the app.
    Reidentify,
}

/// The app's ends of the passthrough plumbing, installed by the bin layer.
///
/// A headless or embedded run installs none, which is what makes `:ssh` refuse
/// there. With no UI thread to hand the terminal to there is nothing to pass
/// through.
pub struct PassthroughLink {
    pub slot: Arc<PassthroughSlot>,
    pub ui_tx: UnboundedSender<UiControl>,
    pub ack_rx: UnboundedReceiver<()>,
}

/// A remote session, before and after its process exists.
pub enum Passthrough {
    /// The terminal is torn down and the slot armed, waiting for the input
    /// thread to confirm it stopped parsing fd 0.
    Pending {
        transport: Transport,
        host: String,
        program: String,
        args: Vec<String>,
    },
    /// The remote owns the screen. The session itself lives in the slot and in
    /// the reader task, which is what keeps the PTY open, so only the output
    /// tail belongs here.
    Active {
        transport: Transport,
        tail: VecDeque<u8>,
    },
}

impl PassthroughSlot {
    /// A slot in its idle state, plus the receiver the app waits on for the
    /// input thread's ack.
    pub fn new() -> (Arc<PassthroughSlot>, UnboundedReceiver<()>) {
        let (ack_tx, ack_rx) = unbounded_channel();
        let (wake_rx, wake_tx) = std::io::pipe().expect("passthrough wake pipe");
        let slot = PassthroughSlot {
            state: Mutex::new(SlotState::Idle),
            ack_tx,
            wake_rx,
            wake_tx: Mutex::new(wake_tx),
        };
        (Arc::new(slot), ack_rx)
    }

    /// Whether fd 0 feeds the editor, a buffer, or the remote session.
    ///
    /// Handed back by value because the input thread acts on the answer outside
    /// the lock. A guard held across a blocking read parks the app the moment
    /// it tries to advance the state.
    pub fn state(&self) -> SlotState {
        self.state.lock().expect("passthrough slot lock").clone()
    }

    /// Report that fd 0 is no longer parsed as terminal input.
    ///
    /// The spawn waits for this rather than starting ssh straight away, because
    /// an ident parsed by crossterm is garbage keys. The arm wakes the input
    /// thread at once, so this follows it by the time one pass takes.
    pub fn ack(&self) {
        let _ = self.ack_tx.send(());
    }

    pub fn arm(&self) {
        *self.state.lock().expect("passthrough slot lock") = SlotState::Pending;
        self.wake();
    }

    pub fn engage(&self, session: Arc<dyn TerminalSession>) {
        *self.state.lock().expect("passthrough slot lock") = SlotState::Active(session);
    }

    pub fn release(&self) {
        *self.state.lock().expect("passthrough slot lock") = SlotState::Idle;
    }

    /// Ask the input thread to identify the terminal on fd 0 again.
    pub fn rehandshake(&self) {
        *self.state.lock().expect("passthrough slot lock") = SlotState::Handshake;
        self.wake();
    }

    /// Ask an idle input thread to read the ident of the terminal on fd 0 again,
    /// with no keyboard query.
    ///
    /// A passthrough session and the handshake of an attach own fd 0 while they
    /// run, so a slot in another state stays as it is and the ask goes away.
    pub fn reidentify(&self) {
        let mut state = self.state.lock().expect("passthrough slot lock");
        if !matches!(*state, SlotState::Idle) {
            return;
        }
        *state = SlotState::Reidentify;
        drop(state);
        self.wake();
    }

    /// Return the slot to idle once a repeat ident is on its way to the app.
    ///
    /// A state the app moved the slot to meanwhile stays, since it is the
    /// newer ask.
    pub fn finish_reidentify(&self) {
        let mut state = self.state.lock().expect("passthrough slot lock");
        if matches!(*state, SlotState::Reidentify) {
            *state = SlotState::Idle;
        }
    }

    /// The wake pipe's read end, for the input thread to park on.
    pub(crate) fn wake_reader(&self) -> &PipeReader {
        &self.wake_rx
    }

    /// Tell an idle input thread the state moved under it.
    ///
    /// Only the transitions out of idle need this. `engage` and `release` fire
    /// while that thread is already inside a polling arm.
    ///
    /// A full pipe means unread wakes are already queued, which says what this
    /// one would, so a failed write is nothing to handle.
    fn wake(&self) {
        let mut tx = self.wake_tx.lock().expect("passthrough wake lock");
        let _ = tx.write(&[1]);
    }
}

impl Transport {
    /// The local program, which is also the word every status message uses for
    /// the session.
    pub fn name(self) -> &'static str {
        match self {
            Transport::Ssh => "ssh",
            Transport::Mosh => "mosh",
        }
    }
}

impl Passthrough {
    pub fn transport(&self) -> Transport {
        match self {
            Passthrough::Pending { transport, .. } | Passthrough::Active { transport, .. } => {
                *transport
            },
        }
    }

    pub fn push_tail(&mut self, data: &[u8]) {
        let Passthrough::Active { tail, .. } = self else {
            return;
        };
        keep_tail(tail, data);
    }

    pub fn last_line(&self) -> Option<String> {
        let Passthrough::Active { tail, .. } = self else {
            return None;
        };
        let bytes: Vec<u8> = tail.iter().copied().collect();
        last_line_of(&bytes)
    }
}

/// The argument list for the local `ssh` process.
///
/// `-e none` because ssh arms its `~` escape on a tty session, and the remote
/// editor must see that byte. `-t` because the remote stoat needs a PTY. The
/// remote program and its arguments join into one string because sshd hands the
/// command to the remote login shell whole.
pub fn ssh_argv(host: &str, program: &str, args: &[String]) -> Vec<String> {
    let mut remote = shell_quote(program);
    for arg in args {
        remote.push(' ');
        remote.push_str(&shell_quote(arg));
    }
    vec![
        "-e".to_owned(),
        "none".to_owned(),
        "-t".to_owned(),
        host.to_owned(),
        remote,
    ]
}

/// The argument list for the local `mosh` process.
///
/// `--server` names the remote `mosh-server` binary, which mosh starts through
/// a login shell whose PATH often misses it. `--` comes before the host because
/// the `mosh` script parses its options with permute on. Without it, a remote
/// argument that starts with `-` reads as a mosh option.
///
/// The program and its arguments stay separate and unquoted. The script
/// single-quotes every server argument itself and mosh-server execs the program
/// directly, so a `~` reaches the remote literally and never resolves.
pub fn mosh_argv(host: &str, program: &str, args: &[String], server: Option<&str>) -> Vec<String> {
    let mut argv = Vec::with_capacity(args.len() + 4);
    if let Some(server) = server {
        argv.push(format!("--server={server}"));
    }
    argv.push("--".to_owned());
    argv.push(host.to_owned());
    argv.push(program.to_owned());
    argv.extend(args.iter().cloned());
    argv
}

/// Quote `arg` for the remote login shell, leaving it bare when it needs no
/// quoting.
///
/// Bare matters beyond brevity. A quoted `~/proj` reaches the remote as a
/// literal tilde and the path never resolves, so the bare set is every byte a
/// shell passes through unchanged, tilde included.
fn shell_quote(arg: &str) -> String {
    const SAFE: &str = "_./~@:=+,-";
    if arg.is_empty() {
        return "''".to_owned();
    }
    if arg
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || SAFE.contains(c))
    {
        return arg.to_owned();
    }
    format!("'{}'", arg.replace('\'', r"'\''"))
}

/// Append `data` to `tail`, keeping only the last [`TAIL_BYTES`] of the two.
///
/// One drain rather than one pop per excess byte. A chunk runs to 64 KiB, and a
/// remote `cat` or a streaming build log sends them back to back, so pop-per-
/// byte costs tens of thousands of calls per chunk on the app thread, to keep
/// bytes nothing reads until the session ends.
///
/// A chunk at least as long as the window makes everything buffered irrelevant,
/// so that case drops the lot and refills from the chunk's own tail.
fn keep_tail(tail: &mut VecDeque<u8>, data: &[u8]) {
    if data.len() >= TAIL_BYTES {
        tail.clear();
        tail.extend(&data[data.len() - TAIL_BYTES..]);
        return;
    }

    let excess = (tail.len() + data.len()).saturating_sub(TAIL_BYTES);
    tail.drain(..excess);
    tail.extend(data);
}

/// The last non-empty line in `bytes`, for the exit report.
///
/// Lossy UTF-8 because the tail is cut at a fixed byte count and lands mid
/// codepoint as often as not, and a mangled character still reads better than
/// no error text at all.
fn last_line_of(bytes: &[u8]) -> Option<String> {
    String::from_utf8_lossy(bytes)
        .split('\n')
        .map(|line| line.trim_end_matches('\r').trim())
        .rfind(|line| !line.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::{
        PassthroughSlot, SlotState, TAIL_BYTES, keep_tail, last_line_of, mosh_argv, shell_quote,
        ssh_argv,
    };
    use std::collections::VecDeque;

    #[test]
    fn ssh_argv_joins_the_remote_command_and_quotes_only_what_needs_it() {
        assert_eq!(
            ssh_argv("foo", "stoat", &["~/proj".to_owned(), "a b".to_owned()]),
            vec!["-e", "none", "-t", "foo", "stoat ~/proj 'a b'"],
        );
    }

    #[test]
    fn mosh_argv_keeps_the_remote_command_in_separate_unquoted_entries() {
        assert_eq!(
            mosh_argv(
                "box",
                "/opt/stoat",
                &["~/proj".to_owned(), "a b".to_owned()],
                Some("/opt/mosh-server"),
            ),
            vec![
                "--server=/opt/mosh-server",
                "--",
                "box",
                "/opt/stoat",
                "~/proj",
                "a b",
            ],
        );
        assert_eq!(
            mosh_argv("box", "stoat", &[], None),
            vec!["--", "box", "stoat"],
            "an unset server leaves mosh its own lookup",
        );
    }

    #[test]
    fn shell_quote_keeps_a_tilde_bare_and_escapes_a_quote() {
        assert_eq!(shell_quote("~/proj"), "~/proj");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
    }

    /// The window holds the end of the stream, whatever the chunk sizes were,
    /// which is what lets the exit report quote a line printed inside the
    /// alternate screen the remote's own exit tore down.
    #[test]
    fn the_tail_keeps_the_last_window_across_chunk_sizes() {
        let mut tail = VecDeque::new();

        keep_tail(&mut tail, &vec![b'x'; 100 * 1024]);
        assert_eq!(
            tail.len(),
            TAIL_BYTES,
            "a chunk past the window leaves exactly the window",
        );

        keep_tail(&mut tail, b"\r\nssh: connect refused\r\n");
        assert_eq!(tail.len(), TAIL_BYTES, "and a short one does not grow it");

        let bytes: Vec<u8> = tail.iter().copied().collect();
        assert_eq!(
            last_line_of(&bytes),
            Some("ssh: connect refused".to_owned()),
            "the end of the stream is what survived",
        );
    }

    #[test]
    fn last_line_reports_the_remote_error() {
        assert_eq!(
            last_line_of(b"x\r\nssh: connect refused\r\n"),
            Some("ssh: connect refused".to_owned()),
        );
        assert_eq!(last_line_of(b"\r\n \r\n"), None);
    }

    /// A repeat ident takes fd 0 only from the idle state, so a passthrough
    /// session or the handshake of an attach goes first, and its finish returns
    /// only its own state to idle.
    #[test]
    fn a_reidentify_starts_only_from_idle() {
        let name = |state: SlotState| match state {
            SlotState::Idle => "idle",
            SlotState::Pending => "pending",
            SlotState::Active(_) => "active",
            SlotState::Handshake => "handshake",
            SlotState::Reidentify => "reidentify",
        };
        let run = |set: fn(&PassthroughSlot)| {
            let (slot, _ack_rx) = PassthroughSlot::new();
            set(&slot);
            slot.reidentify();
            let asked = name(slot.state());
            slot.finish_reidentify();
            (asked, name(slot.state()))
        };

        assert_eq!(
            [
                run(|_| {}),
                run(PassthroughSlot::arm),
                run(PassthroughSlot::rehandshake)
            ],
            [
                ("reidentify", "idle"),
                ("pending", "pending"),
                ("handshake", "handshake")
            ],
        );
    }
}
