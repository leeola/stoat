//! Writes the file a table view's `into` previews, through the workspace's file
//! host, off the run loop.

use std::path::{Path, PathBuf};

/// The file that an `into` at the path `written` writes.
///
/// A relative path resolves against `root`, the workspace's root, as the path of
/// a source does.
pub(super) fn target(root: &Path, written: &str) -> PathBuf {
    root.join(written)
}

#[cfg(test)]
mod tests {
    use super::target;
    use std::path::{Path, PathBuf};

    #[test]
    fn a_target_resolves_against_the_root() {
        let root = Path::new("/w");

        assert_eq!(
            [target(root, "out/big.csv"), target(root, "/tmp/big.csv")],
            [
                PathBuf::from("/w/out/big.csv"),
                PathBuf::from("/tmp/big.csv"),
            ],
        );
    }
}
