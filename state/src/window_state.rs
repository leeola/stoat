//! The file that remembers the windows of a stoat process.
//!
//! A stoat process paints several OS windows, and no session owns them, since
//! a session switch leaves every window open. A session file therefore cannot
//! carry them, and the set of windows has a file of its own beside the session
//! files. The file is `windows.ron` in the state directory, and its rows are in
//! the Window order of [`crate::window::Windows`].
//!
//! Two stoat processes share the one file, and each writes its whole set of
//! windows, so the next start reopens the set of whichever process wrote last.
//! A process has no identity that outlives it, so no key could keep each
//! process's set apart for the next start to pick from.

use crate::host::FsHost;
use ron::ser::{self, PrettyConfig};
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::{Path, PathBuf},
};

/// The windows of one stoat process, in Window order.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsStateV1 {
    pub windows: Vec<RememberedWindow>,
}

/// One window as the next start reopens it.
///
/// `main` marks the one window that no command opens, because the terminal
/// stoat started in is that window. `cols` and `rows` are the window's last
/// size in cells. They apply to Extended Windows only, since the main window's
/// size is the terminal's to decide.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RememberedWindow {
    pub name: String,
    pub main: bool,
    pub cols: u16,
    pub rows: u16,
    /// The window's Global Panes, top to bottom.
    ///
    /// A row without the field reads as none.
    #[serde(default)]
    pub global: Vec<RememberedGlobalPane>,
}

/// A Global Pane as the windows file holds it.
///
/// It keeps what the pane shows and nothing of a running process, so a
/// remembered terminal comes back as a fresh shell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RememberedGlobalPane {
    Terminal,
    Image { path: PathBuf, px: (u32, u32) },
    Label(String),
}

/// Where the start's one reopen of the remembered windows stands.
///
/// The terminal says only after the start whether it can show Extended
/// Windows, so the reopen waits on that answer, and it runs once.
///
/// See also:
/// - [`crate::app::Stoat::reopen_remembered_windows`], which settles a pending reopen.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum WindowMemory {
    /// This process neither reopens windows nor writes the file.
    #[default]
    Off,
    /// What the file at `path` held, while the terminal has not yet said
    /// whether it can show Extended Windows.
    Pending {
        path: PathBuf,
        remembered: WindowsStateV1,
    },
    /// The registry is what the file at `path` should hold.
    Live { path: PathBuf },
}

/// The path of the windows file in `state_dir`.
///
/// The caller resolves the state directory, so a test can point it at a
/// directory of its own.
pub fn windows_state_path(state_dir: &Path) -> PathBuf {
    state_dir.join("windows.ron")
}

/// Read the windows file at `path`.
///
/// A missing file is the [`io::ErrorKind::NotFound`] of [`FsHost::read`]. A
/// file that is not UTF-8, or not a [`WindowsStateV1`], is
/// [`io::ErrorKind::InvalidData`].
pub fn read_windows_state(path: &Path, fs: &dyn FsHost) -> io::Result<WindowsStateV1> {
    let mut buf = Vec::new();
    fs.read(path, &mut buf)?;
    let body = String::from_utf8(buf).map_err(invalid_data)?;
    ron::from_str(&body).map_err(invalid_data)
}

/// Write `state` to the windows file at `path`, creating its directory if
/// missing.
///
/// The file is replaced atomically, so a reader never sees a partial file, and
/// a failed write leaves the file as it was.
pub fn write_windows_state(path: &Path, state: &WindowsStateV1, fs: &dyn FsHost) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs.create_dir_all(parent)?;
    }

    let body = ser::to_string_pretty(state, PrettyConfig::default()).map_err(invalid_data)?;
    fs.write_atomic(path, body.as_bytes())
}

fn invalid_data(err: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, err.to_string())
}

#[cfg(test)]
mod tests {
    use super::{
        RememberedGlobalPane, RememberedWindow, WindowsStateV1, read_windows_state,
        windows_state_path, write_windows_state,
    };
    use crate::host::{FakeFs, FakeFsOp, FsHost};
    use std::{
        io,
        path::{Path, PathBuf},
    };

    #[test]
    fn a_written_state_reads_back_whole() {
        let fs = FakeFs::new();
        write_windows_state(path(), &board_windows(), &fs).expect("the write succeeds");

        assert_eq!(
            read_windows_state(path(), &fs).ok(),
            Some(board_windows()),
            "a written state should read back whole",
        );
    }

    #[test]
    fn a_windows_file_without_global_panes_reads_as_none() {
        let fs = FakeFs::new();
        fs.insert_file(
            path(),
            b"(windows: [(name: \"main\", main: true, cols: 80, rows: 24)])",
        );

        assert_eq!(
            read_windows_state(path(), &fs).ok(),
            Some(WindowsStateV1 {
                windows: vec![window("main", true, 80, 24)],
            }),
            "a row without the field should read as no global panes",
        );
    }

    #[test]
    fn global_panes_round_trip_through_the_file() {
        let fs = FakeFs::new();
        let mut state = board_windows();
        state.windows[2].global = vec![
            RememberedGlobalPane::Terminal,
            RememberedGlobalPane::Image {
                path: "/w/a.png".into(),
                px: (4, 2),
            },
            RememberedGlobalPane::Label("x".into()),
        ];
        write_windows_state(path(), &state, &fs).expect("the write succeeds");

        assert_eq!(
            read_windows_state(path(), &fs).ok(),
            Some(state),
            "global panes should read back as they were written",
        );
    }

    #[test]
    fn a_missing_file_reads_as_not_found() {
        assert_eq!(
            read_windows_state(path(), &FakeFs::new()).map_err(|err| err.kind()),
            Err(io::ErrorKind::NotFound),
            "a missing file should read as not found",
        );
    }

    #[test]
    fn a_malformed_file_reads_as_invalid_data() {
        let read = |content: &[u8]| {
            let fs = FakeFs::new();
            fs.insert_file(path(), content);
            read_windows_state(path(), &fs).map_err(|err| err.kind())
        };

        assert_eq!(
            [read(b"(windows: ["), read(&[0xff, 0xfe])],
            [
                Err(io::ErrorKind::InvalidData),
                Err(io::ErrorKind::InvalidData),
            ],
            "a truncated or non-UTF-8 file should read as invalid data",
        );
    }

    #[test]
    fn an_unreadable_file_reports_its_error() {
        let fs = FakeFs::new();
        write_windows_state(path(), &board_windows(), &fs).expect("the write succeeds");
        fs.fail_next_read(path(), io::ErrorKind::PermissionDenied);

        assert_eq!(
            read_windows_state(path(), &fs).map_err(|err| err.kind()),
            Err(io::ErrorKind::PermissionDenied),
            "a read error should pass through",
        );
    }

    #[test]
    fn a_failed_write_keeps_the_file_it_had() {
        let fs = FakeFs::new();
        write_windows_state(path(), &board_windows(), &fs).expect("the write succeeds");
        fs.fail_writes_to(path(), io::ErrorKind::PermissionDenied);
        let failed = write_windows_state(path(), &WindowsStateV1::default(), &fs);

        assert_eq!(
            (
                failed.map_err(|err| err.kind()),
                read_windows_state(path(), &fs).ok(),
            ),
            (Err(io::ErrorKind::PermissionDenied), Some(board_windows())),
            "a failed write should report its error and keep the file",
        );
    }

    #[test]
    fn a_write_makes_its_directory_then_replaces_the_file_atomically() {
        let fs = FakeFs::new();
        write_windows_state(path(), &board_windows(), &fs).expect("the write succeeds");
        let ops = fs.ops();
        let mut written = Vec::new();
        fs.read(path(), &mut written).expect("the file reads");

        assert_eq!(
            ops,
            [
                FakeFsOp::CreateDirAll {
                    path: PathBuf::from("/state/stoat"),
                },
                FakeFsOp::WriteAtomic {
                    path: path().to_path_buf(),
                    len: written.len(),
                },
            ],
            "a write should make its directory and then replace the file atomically",
        );
    }

    #[test]
    fn the_file_sits_directly_in_the_state_directory() {
        assert_eq!(
            windows_state_path(Path::new("/x/stoat")),
            PathBuf::from("/x/stoat/windows.ron"),
            "the windows file should sit in the state directory",
        );
    }

    /// A windows file in a state directory that does not exist yet.
    fn path() -> &'static Path {
        Path::new("/state/stoat/windows.ron")
    }

    /// A main window and two Extended Windows, each a different size.
    fn board_windows() -> WindowsStateV1 {
        WindowsStateV1 {
            windows: vec![
                window("main", true, 80, 24),
                window("left", false, 100, 50),
                window("dash", false, 60, 20),
            ],
        }
    }

    fn window(name: &str, main: bool, cols: u16, rows: u16) -> RememberedWindow {
        RememberedWindow {
            name: name.to_owned(),
            main,
            cols,
            rows,
            global: Vec::new(),
        }
    }
}
