//! Whether a child process, or one thread of this process, still has work in
//! hand.
//!
//! A child stopped by a signal, or waiting for the CPU, draws nothing, so a
//! watcher that only counts the child's redraws reads it as at rest before it
//! has answered the input sent to it. The thread that reads the child's output
//! can stall the same way with the answer in hand. The kernel's run state of a
//! thread tells one that waits on an event from one with work left.

#[cfg(target_os = "macos")]
use libc::{c_int, proc_taskallinfo};
#[cfg(target_os = "macos")]
use std::mem::MaybeUninit;
#[cfg(target_os = "linux")]
use std::{fs, path::Path};

/// Whether a thread of process `pid` is running or waiting for the CPU, is
/// stopped, or is in an uninterruptible wait.
///
/// Answers `false` when the state cannot be read, as for a process that has
/// exited, so a caller falls back on what else it knows of the process.
#[cfg(target_os = "linux")]
pub(super) fn busy(pid: u32) -> bool {
    let Ok(threads) = fs::read_dir(format!("/proc/{pid}/task")) else {
        return false;
    };
    threads
        .flatten()
        .any(|thread| stat_busy(&thread.path().join("stat")))
}

/// Whether a thread of process `pid` is running or waiting for the CPU, is
/// stopped, or is in an uninterruptible wait.
///
/// Answers `false` when the state cannot be read, as for a process that has
/// exited, so a caller falls back on what else it knows of the process.
#[cfg(target_os = "macos")]
pub(super) fn busy(pid: u32) -> bool {
    let Ok(pid) = c_int::try_from(pid) else {
        return false;
    };
    let size = size_of::<proc_taskallinfo>() as c_int;
    let mut info = MaybeUninit::<proc_taskallinfo>::zeroed();

    // SAFETY: `proc_pidinfo` writes at most `size` bytes into `info`, which is
    // that large, and answers how many it wrote. `info` starts zeroed, a valid
    // value of the all-integer struct, so it is read whatever the call wrote.
    let wrote = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKALLINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if wrote != size {
        return false;
    }
    let info = unsafe { info.assume_init() };
    info.pbsd.pbi_status == libc::SSTOP || info.ptinfo.pti_numrunning > 0
}

/// Whether a thread of process `pid` is running or waiting for the CPU, is
/// stopped, or is in an uninterruptible wait.
///
/// This system offers no run state to read, so it answers `false`, and a
/// caller falls back on what else it knows of the process.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn busy(_pid: u32) -> bool {
    false
}

/// The calling thread's id, which [`thread_busy`] takes.
#[cfg(target_os = "linux")]
pub(super) fn thread_id() -> Option<u32> {
    // SAFETY: `gettid` takes no argument and cannot fail.
    u32::try_from(unsafe { libc::gettid() }).ok()
}

/// The calling thread's id, which [`thread_busy`] takes.
///
/// It is `None` here, where [`thread_busy`] has no run state to read.
#[cfg(not(target_os = "linux"))]
pub(super) fn thread_id() -> Option<u32> {
    None
}

/// Whether thread `tid` of this process is running or waiting for the CPU, is
/// stopped, or is in an uninterruptible wait.
///
/// Answers `false` when the state cannot be read, as for a thread that has
/// ended, so a caller falls back on what else it knows of the thread.
#[cfg(target_os = "linux")]
pub(super) fn thread_busy(tid: u32) -> bool {
    stat_busy(Path::new(&format!("/proc/self/task/{tid}/stat")))
}

/// Whether thread `tid` of this process is running or waiting for the CPU, is
/// stopped, or is in an uninterruptible wait.
///
/// Only Linux's run state of a single thread is read, so it answers `false`,
/// and a caller falls back on what else it knows of the thread.
#[cfg(not(target_os = "linux"))]
pub(super) fn thread_busy(_tid: u32) -> bool {
    false
}

/// Whether the thread whose `/proc` stat file is `path` has work in hand.
#[cfg(target_os = "linux")]
fn stat_busy(path: &Path) -> bool {
    read_stat(path)
        .as_deref()
        .and_then(run_state)
        .is_some_and(state_busy)
}

/// The run state of a thread, the field of its `/proc/<pid>/task/<tid>/stat`
/// line after the command name.
///
/// The name sits in parentheses and may hold spaces and parentheses of its own,
/// so the state is the first field after the last `)`.
#[cfg(any(target_os = "linux", test))]
fn run_state(stat: &str) -> Option<char> {
    stat[stat.rfind(')')? + 1..].trim_start().chars().next()
}

/// Whether a thread in run `state` has work in hand.
///
/// It does while it runs or waits for the CPU (`R`), waits on a device (`D`),
/// or is stopped by a signal (`T`) or a tracer (`t`). A thread asleep on an
/// event (`S`), an idle one (`I`), and an exited one (`Z`, `X`) have none.
#[cfg(any(target_os = "linux", test))]
fn state_busy(state: char) -> bool {
    matches!(state, 'R' | 'D' | 'T' | 't')
}

// The stat read is the boundary. It hands the line to run_state, which holds
// the parse and is unit-tested.
#[cfg(target_os = "linux")]
#[allow(clippy::disallowed_methods)]
fn read_stat(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok()
}

#[cfg(test)]
mod tests {
    use super::{busy, run_state, state_busy};
    use libc::{c_int, pid_t};
    use std::{
        process::{Command, Stdio},
        thread,
        time::{Duration, Instant},
    };

    /// The state is the field after the command name, which may hold spaces and
    /// parentheses of its own.
    #[test]
    fn the_run_state_follows_the_command_name() {
        assert_eq!(
            [
                run_state("4157 (stoat) S 4156 4157"),
                run_state("4158 (tokio (worker) 2) R 4156"),
                run_state("4159 (stoat"),
                run_state("4160 (stoat)"),
            ],
            [Some('S'), Some('R'), None, None],
            "a plain name, a name holding parentheses, an unclosed name, no state",
        );
    }

    /// A thread has work while it runs or waits for the CPU, waits on a device,
    /// or is stopped, and none while it sleeps on an event, idles, or has
    /// exited.
    #[test]
    fn running_waiting_and_stopped_threads_have_work() {
        assert_eq!(
            ['R', 'D', 'T', 't', 'S', 'I', 'Z', 'X'].map(state_busy),
            [true, true, true, true, false, false, false, false],
        );
    }

    /// A sleeping process has no work, the same process once a signal has
    /// stopped it does, and it has none again once it continues.
    ///
    /// The reading of the stopped process waits for the stop to be reported,
    /// since a process the stop is still reaching runs for a moment.
    #[test]
    fn a_stopped_process_is_busy_until_it_continues() {
        let mut child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .spawn()
            .expect("a sleeping child");
        let pid = pid_t::try_from(child.id()).expect("a pid that fits pid_t");
        let asleep = reaches(child.id(), false);
        signal(pid, libc::SIGSTOP);
        wait_stopped(pid);
        let stopped = busy(child.id());
        signal(pid, libc::SIGCONT);
        let continued = reaches(child.id(), false);
        let _ = child.kill();
        let _ = child.wait();

        assert_eq!(
            (asleep, stopped, continued),
            (true, true, true),
            "idle asleep, busy once stopped, idle again continued",
        );
    }

    /// Whether `pid` comes to read `busy` as `want` within five seconds.
    fn reaches(pid: u32, want: bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while busy(pid) != want {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
        true
    }

    /// Send `signal` to `pid`, failing the test when it cannot go.
    fn signal(pid: pid_t, signal: c_int) {
        // SAFETY: `kill` takes any pid and signal number and reports a bad one
        // through its result. The pid is this test's own child.
        let sent = unsafe { libc::kill(pid, signal) };
        assert_eq!(sent, 0, "signal {signal} reaches pid {pid}");
    }

    /// Block until `pid`, a child of this test, reports that a signal stopped
    /// it.
    fn wait_stopped(pid: pid_t) {
        let mut status = 0;
        // SAFETY: `waitpid` writes the child's status into `status`, which
        // outlives the call.
        let waited = unsafe { libc::waitpid(pid, &mut status, libc::WUNTRACED) };
        assert!(
            waited == pid && libc::WIFSTOPPED(status),
            "pid {pid} reports its stop, not status {status} from {waited}",
        );
    }
}
