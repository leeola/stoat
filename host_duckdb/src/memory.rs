use crate::{
    Database, DuckError, DuckHost,
    session::{Pool, Session},
};
use duckdb::Connection;
use std::{
    collections::{HashMap, hash_map::Entry},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// A [`DuckHost`] whose databases live in memory, for tests that touch no file.
///
/// A path is only a key, as given, and nothing reads the file system. Each
/// path's database lives as long as the host, so every open of a path answers
/// the same database, which [`Self::seed`] fills.
pub struct MemoryDuckHost {
    pool: Arc<Pool>,
    /// One session per path, which keeps the path's database open.
    pinned: Mutex<HashMap<PathBuf, Session>>,
}

impl MemoryDuckHost {
    pub fn new() -> Self {
        Self {
            pool: Pool::new(),
            pinned: Mutex::new(HashMap::new()),
        }
    }

    /// Run `sql` on the database at `path`, making an empty one there first
    /// when the path has none.
    pub fn seed(&self, path: impl AsRef<Path>, sql: &str) -> Result<(), DuckError> {
        let path = path.as_ref();
        let mut pinned = self.pinned.lock().expect("memory duckdb host lock");
        let session = match pinned.entry(path.to_path_buf()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(self.pool.join(path, Connection::open_in_memory)?),
        };
        session.execute(&[sql])
    }
}

impl Default for MemoryDuckHost {
    fn default() -> Self {
        Self::new()
    }
}

impl DuckHost for MemoryDuckHost {
    fn open(&self, path: &Path, create: bool) -> Result<Arc<dyn Database>, DuckError> {
        let mut pinned = self.pinned.lock().expect("memory duckdb host lock");
        if !pinned.contains_key(path) {
            if !create {
                return Err(DuckError::Missing {
                    path: path.to_path_buf(),
                });
            }
            let session = self.pool.join(path, Connection::open_in_memory)?;
            pinned.insert(path.to_path_buf(), session);
        }
        Ok(Arc::new(self.pool.join(path, Connection::open_in_memory)?))
    }
}

#[cfg(test)]
mod tests {
    use super::MemoryDuckHost;
    use crate::{DuckError, DuckHost};
    use std::path::Path;

    #[test]
    fn seeded_path_answers_one_database() {
        let host = MemoryDuckHost::new();
        host.seed("/w/stoat.duckdb", "CREATE TABLE t (x INTEGER)")
            .expect("seed");
        let db = host
            .open(Path::new("/w/stoat.duckdb"), false)
            .expect("open");
        assert_eq!(
            db.execute(&["CREATE TABLE t (x INTEGER)"]),
            Err(DuckError::Sql {
                reason: "Catalog Error: Table with name \"t\" already exists!".into(),
            })
        );
    }

    #[test]
    fn unseeded_path_is_missing_until_created() {
        let host = MemoryDuckHost::new();
        let path = Path::new("/w/none.duckdb");
        assert_eq!(
            host.open(path, false).err(),
            Some(DuckError::Missing {
                path: path.to_path_buf(),
            })
        );
        assert_eq!(host.open(path, true).map(|_| ()), Ok(()));
        assert_eq!(host.open(path, false).map(|_| ()), Ok(()));
    }
}
