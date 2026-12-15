//! Runs the `stoatty shot` binary and checks where its child starts and which
//! files its shots write.

use std::{
    path::Path,
    process::{Command, Output},
};
use stoatty_protocol::command::{self, WindowOpenCommand};

/// With no `-d`, the child starts in stoatty's own working directory, as the
/// flag's help says.
///
/// The child writes `pwd -P` to an absolute path, so a child started anywhere
/// else still writes its report into the scratch directory. The XDG
/// directories point there too, because stoatty writes its log under the
/// state directory.
// The report is a file in this test's own scratch directory.
#[allow(clippy::disallowed_methods)]
#[test]
fn shot_starts_its_child_in_stoatty_s_directory() {
    let dir = tempfile::tempdir().expect("a scratch directory");
    let report = dir.path().join("pwd");

    let output = Command::new(env!("CARGO_BIN_EXE_stoatty"))
        .current_dir(dir.path())
        .envs(["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME"].map(|var| (var, dir.path())))
        .args(["shot", "--out", "shots", "-e", "sh", "-c"])
        .arg(format!(
            "pwd -P > '{}'; printf x; sleep 60",
            report.display()
        ))
        .output()
        .expect("run stoatty shot");

    let expected = std::fs::canonicalize(dir.path()).expect("the scratch directory's real path");
    assert_eq!(
        (
            output.status.success(),
            std::fs::read_to_string(&report).ok(),
            String::from_utf8_lossy(&output.stdout).lines().count(),
        ),
        (true, Some(format!("{}\n", expected.display())), 1),
        "the shot succeeds, its child starts in the scratch directory, and it writes one file; \
         stderr: {}",
        String::from_utf8_lossy(&output.stderr),
    );
}

/// A shot writes the primary's file, then one for each Extended Window open at
/// that step, and prints each path on a line of its own.
///
/// The window's file holds the 10 by 3 grid its `window_open` frame asks for,
/// at the cell pitch of the default 120 by 40 primary, so the test hard-codes
/// no font.
#[test]
fn shot_writes_a_file_for_each_open_extended_window() {
    let dir = tempfile::tempdir().expect("a scratch directory");
    let open: String = command::encode_window_open(&WindowOpenCommand {
        window: 2,
        cols: 10,
        rows: 3,
        title: "second".to_owned(),
    })
    .iter()
    .map(|byte| format!("\\{byte:03o}"))
    .collect();

    let output = Command::new(env!("CARGO_BIN_EXE_stoatty"))
        .current_dir(dir.path())
        .envs(["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME"].map(|var| (var, dir.path())))
        .args(["shot", "--out", "shots", "-e", "sh", "-c"])
        .arg(format!("printf '{open}x'; sleep 60"))
        .output()
        .expect("run stoatty shot");

    let file_names: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| Path::new(line).file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    let (w0, h0) = shot_size(&output, &dir.path().join("shots/final.png"));
    let (w2, h2) = shot_size(&output, &dir.path().join("shots/final-w2.png"));
    assert_eq!(
        (output.status.success(), file_names, (w2 * 120, h2 * 40)),
        (
            true,
            vec!["final.png".to_owned(), "final-w2.png".to_owned()],
            (w0 * 10, h0 * 3),
        ),
        "the shot succeeds, the files it prints, and the window's size in the primary's cells",
    );
}

/// The width and height of the PNG `run` wrote at `path`, failing the test with
/// the run's stderr when there is none.
fn shot_size(run: &Output, path: &Path) -> (u32, u32) {
    image::image_dimensions(path).unwrap_or_else(|error| {
        panic!(
            "{}: {error}; stderr: {}",
            path.display(),
            String::from_utf8_lossy(&run.stderr)
        )
    })
}
