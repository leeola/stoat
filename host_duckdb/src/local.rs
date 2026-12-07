use crate::{Database, DuckError, DuckHost, session::Pool};
use duckdb::Connection;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
};

static POOL: LazyLock<Arc<Pool>> = LazyLock::new(Pool::new);

/// The [`DuckHost`] that opens database files on disk through libduckdb.
///
/// Every `LocalDuck` value shares one table of open databases for the whole
/// process, so a second value hands out the instances the first one opened.
/// Paths that spell the file's directory differently share one database.
///
/// An open blocks while another thread opens or closes any database.
pub struct LocalDuck;

impl LocalDuck {
    pub fn new() -> Self {
        Self
    }
}

impl Default for LocalDuck {
    fn default() -> Self {
        Self::new()
    }
}

impl DuckHost for LocalDuck {
    fn open(&self, path: &Path, create: bool) -> Result<Arc<dyn Database>, DuckError> {
        let key = database_key(path)?;
        if !create && !key.try_exists().unwrap_or(false) {
            return Err(DuckError::Missing {
                path: path.to_path_buf(),
            });
        }
        Ok(Arc::new(POOL.join(&key, || Connection::open(&key))?))
    }
}

/// The key under which `path` shares a database, which is the canonical path
/// of its directory joined with its file name.
///
/// A path with no file name, or one whose directory does not resolve, is
/// [`DuckError::Missing`].
fn database_key(path: &Path) -> Result<PathBuf, DuckError> {
    let missing = || DuckError::Missing {
        path: path.to_path_buf(),
    };
    let name = path.file_name().ok_or_else(missing)?;
    let dir = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let dir = fs::canonicalize(dir).map_err(|_| missing())?;
    Ok(dir.join(name))
}
