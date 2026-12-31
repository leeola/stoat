//! Path formatting for TUI display.
//!
//! Centralises the rule used wherever Stoat renders a path: show the tail
//! relative to a context directory, fall back to `~/<tail>` when the path is
//! under the user's home, and only print the absolute form when neither
//! prefix applies.

use crate::{
    cell_text::{clip_to_last_cols, text_width},
    host::FsHost,
};
use etcetera::{BaseStrategy, base_strategy::Xdg};
use std::path::{Component, Path, PathBuf};

/// Render `path` for display, shortened against `context` when possible.
///
/// Precedence:
/// 1. If `path` is under `context`, return the relative tail. Equal paths return `"."`.
/// 2. Else if `path` is under the user's home directory, return `~/<tail>` (or `"~"` for the home
///    directory itself).
/// 3. Else return the path lossily decoded.
///
/// Relative `path` inputs pass through unchanged. An empty `context` contains
/// no path, so rules 2 and 3 decide.
pub fn display_relative(path: &Path, context: &Path) -> String {
    display_relative_with_home(path, context, home_dir().as_deref())
}

/// Absolute path to the user's editable config file,
/// `config.stcfg` under the XDG config home (typically
/// `~/.config/stoat/config.stcfg`).
///
/// The file layers over the embedded default rather than replacing it, so it
/// needs to state only what the user changes. Every key, setting, and theme it
/// leaves alone keeps the shipped value.
///
/// Returns [`None`] when the base-directory strategy cannot resolve a
/// config home, in which case startup falls back to the embedded
/// default config. The path is not guaranteed to exist. Callers read
/// it opportunistically.
pub fn user_config_path() -> Option<PathBuf> {
    Xdg::new()
        .ok()
        .map(|x| x.config_dir().join("stoat/config.stcfg"))
}

/// Absolute path to stoatty's config file, `config.toml` under the XDG config
/// home (typically `~/.config/stoatty/config.toml`).
///
/// stoat resolves the terminal's config through the same base-directory
/// strategy stoatty itself uses, which holds because stoat runs as stoatty's
/// local child and inherits its environment. Over ssh this names the remote
/// host's file rather than the terminal's, so a caller acting on it is
/// addressing the wrong machine.
///
/// Returns [`None`] when no config home resolves. The path is not guaranteed to
/// exist.
pub fn stoatty_config_path() -> Option<PathBuf> {
    Xdg::new()
        .ok()
        .map(|x| x.config_dir().join("stoatty/config.toml"))
}

/// The directory VSCode theme JSON files are read from, shared with stoatty so
/// one drop point serves both apps.
pub fn user_themes_dir() -> Option<PathBuf> {
    Xdg::new().ok().map(|x| x.config_dir().join("stoat/themes"))
}

pub fn display_relative_with_home(path: &Path, context: &Path, home: Option<&Path>) -> String {
    let mut out = String::new();
    write_display_relative_with_home(&mut out, path, context, home);
    out
}

/// Append [`display_relative_with_home`]'s text for `path` to `out`.
///
/// For a caller resolving one path per row of a paint, where a returned `String`
/// would allocate per row.
pub(crate) fn write_display_relative_with_home(
    out: &mut String,
    path: &Path,
    context: &Path,
    home: Option<&Path>,
) {
    if !path.is_absolute() {
        out.push_str(&path.to_string_lossy());
        return;
    }
    // `strip_prefix` accepts an empty base for every path and returns the path
    // whole, which is no relative tail. The home rule decides in that case.
    if !context.as_os_str().is_empty()
        && let Ok(rel) = path.strip_prefix(context)
    {
        match rel.as_os_str().is_empty() {
            true => out.push('.'),
            false => out.push_str(&rel.to_string_lossy()),
        }
        return;
    }
    if let Some(home) = home
        && let Ok(rel) = path.strip_prefix(home)
    {
        out.push('~');
        if !rel.as_os_str().is_empty() {
            out.push('/');
            out.push_str(&rel.to_string_lossy());
        }
        return;
    }
    out.push_str(&path.to_string_lossy());
}

pub(crate) fn home_dir() -> Option<PathBuf> {
    Xdg::new().ok().map(|x| x.home_dir().to_path_buf())
}

/// How a path is named in a status message.
///
/// The bare file name, since the status row is one line shared with everything
/// else and the directory is rarely what distinguishes the file the user just
/// acted on. A path with no file name component falls back to all of it.
pub fn display_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// Render `path` relative to `git_root` when possible, falling back to the
/// absolute path, cut to `max_cols` cells.
///
/// Truncates from the left, marking the cut with a leading ellipsis, because
/// the basename is what identifies a row and the leading directories are what
/// a narrow column can afford to lose.
pub fn display_path(path: &Path, git_root: &Path, max_cols: usize) -> String {
    let relative = path
        .strip_prefix(git_root)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned();
    if text_width(&relative) <= max_cols {
        return relative;
    }
    let ellipsis = "...";
    let tail = clip_to_last_cols(&relative, max_cols.saturating_sub(ellipsis.len()));
    format!("{ellipsis}{tail}")
}

/// `path` as a person typed it, with a leading `~` written as the directory
/// `home`.
///
/// Only a `~` that is the whole first component stands for `home`. A path such
/// as `~user/x` stays as typed, and with no `home` every path does.
pub fn expand_home(path: &Path, home: Option<&Path>) -> PathBuf {
    match home.zip(path.strip_prefix("~").ok()) {
        Some((home, rest)) => home.join(rest),
        None => path.to_path_buf(),
    }
}

/// `path` as an absolute path with no `.` and no `..` in it, where a relative
/// one starts at `base`.
///
/// A link in the path keeps its name. A `..` behind a link leads out of the
/// folder that the link points at, as it does for the system, and not out of
/// the folder that holds the link. Only a path with a `..` in it asks the disk.
pub(crate) fn resolve(fs: &dyn FsHost, base: &Path, path: &Path) -> PathBuf {
    let mut resolved = PathBuf::new();
    for component in base.join(path).components() {
        match component {
            Component::CurDir => {},
            Component::ParentDir => {
                let is_link = matches!(fs.metadata(&resolved), Ok(Some(meta)) if meta.is_symlink);
                if is_link && let Ok(folder) = fs.canonicalize(&resolved) {
                    resolved = folder;
                }
                resolved.pop();
            },
            _ => resolved.push(component),
        }
    }
    resolved
}

/// The file that `path` leads to once every link in it is followed, or `None`
/// where a link leads nowhere.
///
/// git keeps a file by this path. A link is an entry of its own there, and it
/// holds the path it points at instead of the file's text.
///
/// A missing file keeps its name below the folder that would hold it.
pub fn follow_links(fs: &dyn FsHost, path: &Path) -> Option<PathBuf> {
    if let Ok(file) = fs.canonicalize(path) {
        return Some(file);
    }
    if matches!(fs.metadata(path), Ok(Some(meta)) if meta.is_symlink) {
        return None;
    }

    match (path.parent(), path.file_name()) {
        (Some(folder), Some(name)) => Some(follow_links(fs, folder)?.join(name)),
        _ => Some(path.to_path_buf()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::LocalFs;
    use std::os::unix::fs::symlink;

    fn p(s: &str) -> &Path {
        Path::new(s)
    }

    #[test]
    fn a_leading_tilde_alone_stands_for_the_home_folder() {
        let typed = ["~", "~/x", "~user/x", "a/~/x", "/x"];
        let read = |home| typed.map(|path| expand_home(p(path), home));
        let paths = |paths: [&str; 5]| paths.map(PathBuf::from);
        assert_eq!(
            read(Some(p("/home/lee"))),
            paths(["/home/lee", "/home/lee/x", "~user/x", "a/~/x", "/x"]),
        );
        assert_eq!(read(None), paths(typed));
    }

    #[test]
    fn display_relative_strips_context_prefix() {
        let out = display_relative_with_home(p("/a/b/c/f.rs"), p("/a/b"), Some(p("/home/lee")));
        assert_eq!(out, "c/f.rs");
    }

    #[test]
    fn display_relative_equal_returns_dot() {
        let out = display_relative_with_home(p("/a/b"), p("/a/b"), Some(p("/home/lee")));
        assert_eq!(out, ".");
    }

    #[test]
    fn display_relative_falls_back_to_tilde() {
        let out = display_relative_with_home(p("/home/lee/src/x"), p("/tmp"), Some(p("/home/lee")));
        assert_eq!(out, "~/src/x");
    }

    #[test]
    fn display_relative_home_itself_is_tilde() {
        let out = display_relative_with_home(p("/home/lee"), p("/tmp"), Some(p("/home/lee")));
        assert_eq!(out, "~");
    }

    #[test]
    fn display_relative_absolute_fallback() {
        let out = display_relative_with_home(p("/etc/hosts"), p("/tmp"), Some(p("/home/lee")));
        assert_eq!(out, "/etc/hosts");
    }

    #[test]
    fn display_relative_no_home_falls_back_to_absolute() {
        let out = display_relative_with_home(p("/etc/hosts"), p("/tmp"), None);
        assert_eq!(out, "/etc/hosts");
    }

    #[test]
    fn display_relative_relative_input_passthrough() {
        let out = display_relative_with_home(p("foo/bar"), p("/home/lee"), Some(p("/home/lee")));
        assert_eq!(out, "foo/bar");
    }

    #[test]
    fn display_relative_empty_context_falls_back_to_tilde() {
        let out = display_relative_with_home(p("/home/lee/src/x"), p(""), Some(p("/home/lee")));
        assert_eq!(out, "~/src/x");
    }

    /// A link keeps its name, except where a `..` leads out of the folder that
    /// it points at.
    #[test]
    fn a_parent_folder_behind_a_link_resolves_as_the_system_reads_it() {
        let dir = tempfile::tempdir().expect("a folder");
        let root = LocalFs.canonicalize(dir.path()).expect("the folder");
        for folder in ["far/dir/sub", "repo"] {
            LocalFs.create_dir_all(&root.join(folder)).expect(folder);
        }
        symlink(root.join("far/dir"), root.join("repo/link")).expect("the link");

        let resolved = ["link/sub/../a", "link/../a", "link/sub/../../a"]
            .map(|path| resolve(&LocalFs, &root.join("repo"), p(path)));

        assert_eq!(
            resolved,
            ["repo/link/a", "far/a", "far/a"].map(|path| root.join(path)),
        );
    }

    /// A link at the end and a linked folder both lead to the file, also to a
    /// missing one. A link that dangles or loops leads nowhere, and so does any
    /// path below it.
    #[test]
    fn a_path_leads_to_its_file_through_every_link() {
        let dir = tempfile::tempdir().expect("a folder");
        let root = LocalFs.canonicalize(dir.path()).expect("the folder");
        LocalFs.create_dir_all(&root.join("sub")).expect("a folder");
        LocalFs.write(&root.join("sub/a"), b"").expect("a file");
        for (target, link) in [
            ("a", "sub/link"),
            ("sub", "folder"),
            ("gone", "dangling"),
            ("loop", "loop"),
        ] {
            symlink(target, root.join(link)).expect(link);
        }

        let led = |path| follow_links(&LocalFs, &root.join(path));
        assert_eq!(
            [
                "sub/a",
                "sub/link",
                "folder/link",
                "folder/gone/b",
                "dangling",
                "dangling/b",
                "loop",
            ]
            .map(led),
            [
                Some("sub/a"),
                Some("sub/a"),
                Some("sub/a"),
                Some("sub/gone/b"),
                None,
                None,
                None,
            ]
            .map(|file| file.map(|file| root.join(file))),
        );
        assert_eq!(
            follow_links(&LocalFs, p("no/such")),
            Some(p("no/such").into())
        );
    }

    /// A path past its cells keeps the end that fits behind an ellipsis, and a
    /// wide glyph that crosses the cut leaves its cell empty.
    #[test]
    fn display_path_keeps_the_end_that_fits_its_cells() {
        let shown = |path, cells| display_path(p(path), p("/repo"), cells);
        assert_eq!(
            [
                shown("/repo/src/a.rs", 8),
                shown("/repo/src/a.rs", 7),
                shown("/repo/\u{65e5}\u{672c}.rs", 7),
                shown("/repo/x\u{65e5}\u{672c}.rs", 7),
                shown("/repo/a", 0),
            ],
            [
                "src/a.rs",
                "...a.rs",
                "\u{65e5}\u{672c}.rs",
                "....rs",
                "..."
            ],
        );
    }
}
