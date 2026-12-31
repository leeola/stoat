//! Forwarding a bare `stoat <files>` to the instance hosting this shell.
//!
//! A terminal pane's shell inherits `STOAT_AGENT_SOCK` and `STOAT_TERM_ID`,
//! which together name a running instance and the pane the shell sits in.
//! Typing `stoat foo` there opens the file in that instance, in the pane the
//! shell sits in, and this process stays alive until its buffers close, so it
//! serves as `$EDITOR`. A parent that does not hold the files takes them, and
//! this process exits at once.
//!
//! Every failure falls through instead of reporting. A dead parent or an env
//! pair copied into a surviving multiplexer both end in the ordinary nested
//! startup, where the worst outcome is the file opening twice.

use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
};

/// The result of a request to open files in the instance that hosts this shell.
#[derive(Debug, PartialEq)]
pub enum Forward {
    /// The files are on screen in the parent, and this process has nothing
    /// left to do.
    Opened,
    /// The parent held this command until the buffers closed, and the value is
    /// the exit status it reported.
    Closed(i32),
    /// This shell is not a stoat terminal pane, so there was no parent to try.
    NoParent,
    /// A parent was named but did not take the files, for the reason held
    /// here.
    ///
    /// The caller starts its own editor. It logs the reason once its log is
    /// open, because the forward runs before logging starts.
    Failed(String),
}

/// How the instance answered an `open` request.
#[derive(Debug, PartialEq)]
pub(crate) enum Sent {
    /// The connection ended with no reply.
    Unanswered,
    /// The instance took the files and holds nothing.
    Opened,
    /// The instance held the command until its buffers closed, with this exit
    /// status.
    Closed(i32),
}

/// One reply line from the instance.
#[derive(Debug, PartialEq)]
enum Reply {
    Opened { held: bool },
    Closed(i32),
}

/// Open `files` in the instance hosting this shell.
///
/// A parent that holds the files blocks this call until their buffers close.
/// Logs nothing, so a caller that tries this before its log exists leaves no
/// log file behind when the parent takes the files.
// The env reads are the blessed boundary. They hand their values straight to
// parent_target, which is pure and unit-tested.
#[allow(clippy::disallowed_methods)]
pub fn try_forward(files: &[PathBuf]) -> Forward {
    let Some((socket, token)) = parent_target(
        std::env::var("STOAT_AGENT_SOCK").ok(),
        std::env::var("STOAT_TERM_ID").ok(),
    ) else {
        return Forward::NoParent;
    };
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(err) => return Forward::Failed(format!("could not read the working directory: {err}")),
    };

    let paths: Vec<PathBuf> = files.iter().map(|file| absolutize(&cwd, file)).collect();
    forward_to(&socket, token, &paths)
}

/// Ask the instance at `socket` to open `paths` in the terminal `token` names.
fn forward_to(socket: &Path, token: u64, paths: &[PathBuf]) -> Forward {
    match send(socket, &request_line(Some(token), paths, true, false)) {
        Ok(Sent::Opened) => Forward::Opened,
        Ok(Sent::Closed(status)) => Forward::Closed(status),
        Ok(Sent::Unanswered) => Forward::Failed(format!(
            "the parent instance at {} closed without opening the files",
            socket.display()
        )),
        Err(err) => Forward::Failed(format!(
            "could not reach the parent instance at {}: {err}",
            socket.display()
        )),
    }
}

/// The parent instance's socket and this shell's terminal token, or `None` when
/// this shell is not a stoat terminal pane.
///
/// A token that does not parse is treated the same as an absent one. Nothing
/// else issues these variables, so a malformed pair means a stale environment
/// rather than a parent worth trying.
fn parent_target(sock: Option<String>, term_id: Option<String>) -> Option<(PathBuf, u64)> {
    let token = term_id?.parse::<u64>().ok()?;
    Some((PathBuf::from(sock?), token))
}

/// Resolve `path` against `base`, which an absolute `path` replaces outright.
///
/// The parent joins a relative path onto its own git root, which is the wrong
/// base whenever this shell has cd'd elsewhere, so the shell resolves its own
/// arguments first. A `..` stays in the path, because the parent takes it out of
/// every path that it opens.
fn absolutize(base: &Path, path: &Path) -> PathBuf {
    base.join(path)
}

/// Build the newline-free `open` request line.
///
/// A field at its default stays out of the line, since the session reads an
/// absent `term` as none and an absent `wait` or `split` as false.
pub(crate) fn request_line(
    term: Option<u64>,
    paths: &[PathBuf],
    wait: bool,
    split: bool,
) -> String {
    let mut request = serde_json::json!({
        "req": "open",
        "paths": paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect::<Vec<_>>(),
    });
    if let Some(term) = term {
        request["term"] = term.into();
    }
    if wait {
        request["wait"] = true.into();
    }
    if split {
        request["split"] = true.into();
    }
    request.to_string()
}

/// Send `line` to the socket and report how the instance answered.
///
/// An open that the parent does not hold answers at once, and a held open
/// answers when its buffers close. A connection that ends after a held open
/// and before its close is a parent that went away, which reads as status 0,
/// so a waiting `$EDITOR` never hangs on a parent that exits. A connection
/// that ends before any reply is what a parent exiting mid-request looks like.
pub(crate) fn send(socket: &Path, line: &str) -> std::io::Result<Sent> {
    let mut stream = UnixStream::connect(socket)?;
    stream.write_all(line.as_bytes())?;
    stream.write_all(b"\n")?;

    let mut held = false;
    for reply in BufReader::new(stream).lines() {
        match parse_reply(&reply?) {
            Some(Reply::Opened { held: false }) => return Ok(Sent::Opened),
            Some(Reply::Opened { held: true }) => held = true,
            Some(Reply::Closed(status)) => return Ok(Sent::Closed(status)),
            None => {},
        }
    }
    Ok(if held {
        Sent::Closed(0)
    } else {
        Sent::Unanswered
    })
}

/// The reply `line` carries, or `None` for any other line.
///
/// A field the instance leaves out takes its default. An `opened` with no
/// `held` holds nothing, which is what an instance that never holds answers,
/// and a `closed` with no `status` reads as 0.
fn parse_reply(line: &str) -> Option<Reply> {
    let value = serde_json::from_str::<serde_json::Value>(line).ok()?;
    match value.get("reply")?.as_str()? {
        "opened" => {
            let held = value
                .get("held")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            Some(Reply::Opened { held })
        },
        "closed" => {
            let status = value
                .get("status")
                .and_then(serde_json::Value::as_i64)
                .map_or(0, |status| i32::try_from(status).unwrap_or(1));
            Some(Reply::Closed(status))
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parent_target_needs_both_a_socket_and_a_numeric_token() {
        assert_eq!(
            parent_target(Some("/run/a.sock".into()), Some("7".into())),
            Some((PathBuf::from("/run/a.sock"), 7)),
        );
        assert_eq!(parent_target(None, Some("7".into())), None);
        assert_eq!(parent_target(Some("/run/a.sock".into()), None), None);
        assert_eq!(
            parent_target(Some("/run/a.sock".into()), Some("not-a-token".into())),
            None,
            "a stale environment is no parent to try",
        );
    }

    #[test]
    fn absolutize_resolves_against_the_shells_own_cwd() {
        assert_eq!(
            absolutize(Path::new("/work/sub"), Path::new("a.rs")),
            PathBuf::from("/work/sub/a.rs"),
        );
        assert_eq!(
            absolutize(Path::new("/work/sub"), Path::new("/etc/hosts")),
            PathBuf::from("/etc/hosts"),
            "an already-absolute argument keeps its own root",
        );
        assert_eq!(
            absolutize(Path::new("/work/sub"), Path::new("../a.rs")),
            PathBuf::from("/work/sub/../a.rs"),
            "the parent resolves the join itself, so nothing is normalized here",
        );
    }

    #[test]
    fn request_line_carries_the_token_and_every_path() {
        let line = request_line(
            Some(9),
            &[PathBuf::from("/work/a.rs"), PathBuf::from("/work/b.rs")],
            true,
            false,
        );
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "req": "open",
                "paths": ["/work/a.rs", "/work/b.rs"],
                "term": 9,
                "wait": true,
            }),
        );
    }

    /// Bind `socket`, then serve one connection on a thread: read the request
    /// line, write `replies`, and hand back exactly the bytes the client sent,
    /// terminator included.
    ///
    /// Bound before the thread starts, so a client that connects right away
    /// still finds a listener.
    ///
    /// The read is bounded because both sides are line-framed. A request that
    /// arrives without its terminator parks this thread while the client parks
    /// on the reply, so an unbounded read turns that regression into a hang.
    /// Returning the raw bytes is what makes the caller's assertion fail on the
    /// missing terminator instead.
    fn serve_once(socket: &Path, replies: &[&str]) -> std::thread::JoinHandle<String> {
        let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
        let replies: Vec<String> = replies.iter().map(|reply| reply.to_string()).collect();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();

            let mut request = String::new();
            let _ = BufReader::new(stream.try_clone().unwrap()).read_line(&mut request);
            for reply in replies {
                writeln!(stream, "{reply}").unwrap();
            }
            request
        })
    }

    #[test]
    fn a_forward_holds_only_when_the_instance_answers() {
        let dir = tempfile::tempdir().unwrap();

        let live = dir.path().join("live.sock");
        let served = serve_once(&live, &[r#"{"reply":"opened"}"#]);
        assert_eq!(send(&live, "the-request").unwrap(), Sent::Opened);
        assert_eq!(
            served.join().unwrap(),
            "the-request\n",
            "the instance reads lines, so the terminator is part of the request",
        );

        let quiet = dir.path().join("quiet.sock");
        let served = serve_once(&quiet, &[]);
        assert_eq!(
            send(&quiet, "the-request").unwrap(),
            Sent::Unanswered,
            "an instance that exits mid-request opened nothing",
        );
        served.join().unwrap();

        assert!(
            send(&dir.path().join("absent.sock"), "the-request").is_err(),
            "an unbound socket is no instance to reach",
        );
    }

    /// A failure carries its reason out, because the caller has no log open
    /// yet and writes the reason into the session it starts.
    #[test]
    fn a_forward_that_does_not_open_names_its_reason() {
        let dir = tempfile::tempdir().unwrap();
        let paths = [PathBuf::from("/work/a.rs")];

        let live = dir.path().join("live.sock");
        let served = serve_once(&live, &[r#"{"reply":"opened"}"#]);
        assert_eq!(forward_to(&live, 7, &paths), Forward::Opened);
        served.join().unwrap();

        let quiet = dir.path().join("quiet.sock");
        let served = serve_once(&quiet, &[]);
        assert_eq!(
            forward_to(&quiet, 7, &paths),
            Forward::Failed(format!(
                "the parent instance at {} closed without opening the files",
                quiet.display()
            )),
        );
        served.join().unwrap();

        let absent = dir.path().join("absent.sock");
        let unreached = forward_to(&absent, 7, &paths);
        let prefix = format!(
            "could not reach the parent instance at {}: ",
            absent.display()
        );
        assert!(
            matches!(&unreached, Forward::Failed(reason) if reason.starts_with(&prefix)),
            "an unbound socket names itself and the error, got {unreached:?}",
        );
    }

    #[test]
    fn a_held_forward_waits_for_the_closed_reply() {
        let dir = tempfile::tempdir().unwrap();
        let paths = [PathBuf::from("/work/a.rs")];
        let held = r#"{"reply":"opened","held":true}"#;
        let cases: [&[&str]; 3] = [
            &[held, r#"{"reply":"closed","status":1}"#],
            &[held],
            &[r#"{"reply":"opened"}"#],
        ];

        let forwards: Vec<Forward> = cases
            .iter()
            .enumerate()
            .map(|(case, replies)| {
                let socket = dir.path().join(format!("{case}.sock"));
                let served = serve_once(&socket, replies);
                let forward = forward_to(&socket, 7, &paths);
                served.join().unwrap();
                forward
            })
            .collect();

        assert_eq!(
            forwards,
            [Forward::Closed(1), Forward::Closed(0), Forward::Opened],
            "a lost parent after a held open reads as 0, and an older parent holds nothing",
        );
    }

    #[test]
    fn only_opened_and_closed_replies_parse() {
        assert_eq!(
            [
                r#"{"reply":"opened"}"#,
                r#"{"reply":"opened","held":true}"#,
                r#"{"reply":"closed","status":1}"#,
                r#"{"reply":"closed"}"#,
                r#"{"reply":"editor-closed"}"#,
                "",
                "not json",
                r#"{"hook":"stop"}"#,
            ]
            .map(parse_reply),
            [
                Some(Reply::Opened { held: false }),
                Some(Reply::Opened { held: true }),
                Some(Reply::Closed(1)),
                Some(Reply::Closed(0)),
                None,
                None,
                None,
                None,
            ],
        );
    }
}
