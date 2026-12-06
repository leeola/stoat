use crate::{Database, DuckError};
use duckdb::{Connection, Error};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

/// The open DuckDB instances behind a host, one for each database key.
///
/// DuckDB answers a second open of a file with a second instance over it, so
/// the table hands every [`Session`] of a key a connection to the one instance
/// it holds for that key. [`crate::LocalDuck`] keys databases by file, and the
/// in-memory host by the path as given.
///
/// The table counts the sessions of each instance rather than holding a `Weak`
/// to it. A `Weak` that fails to upgrade says nothing about whether the old
/// instance has finished closing, so a join beside it could open the file a
/// second time.
pub(crate) struct Pool {
    open: Mutex<HashMap<PathBuf, Shared>>,
}

/// One open instance and the number of sessions that use it.
struct Shared {
    /// The connection later sessions clone theirs from.
    root: Connection,
    users: usize,
}

/// A session's hold on its key's instance, given back to the pool when the
/// session drops.
struct Lease {
    pool: Arc<Pool>,
    key: PathBuf,
}

/// One connection to a pooled instance, the [`Database`] the hosts hand out.
///
/// `conn` is declared before `_lease`, so the session's own connection closes
/// before the lease runs. The last lease of an instance then drops its last
/// connection under the table lock, and a join of the same key that waits on
/// the lock opens the file only after the instance has closed.
pub(crate) struct Session {
    conn: Mutex<Connection>,
    _lease: Lease,
}

impl Pool {
    pub(crate) fn new() -> Arc<Pool> {
        Arc::new(Pool {
            open: Mutex::new(HashMap::new()),
        })
    }

    /// A session of the instance of `key`, which `open` makes when the pool
    /// holds none.
    ///
    /// A fresh instance runs in UTC, and every later session of it inherits
    /// that, so zoned values read and print the same on every machine. Any
    /// failure is [`DuckError::Open`] for `key`.
    pub(crate) fn join(
        self: &Arc<Self>,
        key: &Path,
        open: impl FnOnce() -> Result<Connection, Error>,
    ) -> Result<Session, DuckError> {
        let failed = |error: Error| DuckError::Open {
            path: key.to_path_buf(),
            reason: error.to_string(),
        };
        let conn = {
            let mut table = self.open.lock().unwrap_or_else(PoisonError::into_inner);
            match table.get_mut(key) {
                Some(shared) => {
                    let conn = shared.root.try_clone().map_err(failed)?;
                    shared.users += 1;
                    conn
                },
                None => {
                    let root = open().map_err(failed)?;
                    root.execute_batch("SET GLOBAL TimeZone = 'UTC'")
                        .map_err(failed)?;
                    let conn = root.try_clone().map_err(failed)?;
                    table.insert(key.to_path_buf(), Shared { root, users: 1 });
                    conn
                },
            }
        };

        // A lease drops by taking the table lock, so it is built only once the
        // guard above is released.
        Ok(Session {
            conn: Mutex::new(conn),
            _lease: Lease {
                pool: Arc::clone(self),
                key: key.to_path_buf(),
            },
        })
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // A drop that panics while its thread unwinds aborts the process, so
        // a poisoned table is taken as it stands.
        let mut table = self
            .pool
            .open
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(shared) = table.get_mut(&self.key) else {
            return;
        };
        shared.users -= 1;
        if shared.users == 0 {
            table.remove(&self.key);
        }
    }
}

impl Database for Session {
    fn execute(&self, statements: &[&str]) -> Result<(), DuckError> {
        let conn = self.conn.lock().expect("duckdb session lock");
        let tx = conn.unchecked_transaction().map_err(sql_error)?;
        for statement in statements {
            tx.execute_batch(statement).map_err(sql_error)?;
        }
        tx.commit().map_err(sql_error)
    }
}

fn sql_error(error: Error) -> DuckError {
    DuckError::Sql {
        reason: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::{Pool, Session};
    use crate::{Database, DuckError};
    use duckdb::Connection;
    use std::{cell::Cell, path::Path, sync::Arc};

    const CREATE_T: &str = "CREATE TABLE t (x INTEGER)";

    fn join(pool: &Arc<Pool>, opens: &Cell<usize>) -> Session {
        pool.join(Path::new("/w/t.duckdb"), || {
            opens.set(opens.get() + 1);
            Connection::open_in_memory()
        })
        .expect("a session")
    }

    fn t_exists() -> Result<(), DuckError> {
        Err(DuckError::Sql {
            reason: "Catalog Error: Table with name \"t\" already exists!".into(),
        })
    }

    #[test]
    fn sessions_of_one_key_share_a_database() {
        let (pool, opens) = (Pool::new(), Cell::new(0));
        let a = join(&pool, &opens);
        a.execute(&[CREATE_T]).expect("t");

        let b = join(&pool, &opens);
        assert_eq!((b.execute(&[CREATE_T]), opens.get()), (t_exists(), 1));
    }

    #[test]
    fn last_session_closes_the_database() {
        let (pool, opens) = (Pool::new(), Cell::new(0));
        let a = join(&pool, &opens);
        a.execute(&[CREATE_T]).expect("t");
        let b = join(&pool, &opens);
        drop(a);

        let c = join(&pool, &opens);
        assert_eq!((c.execute(&[CREATE_T]), opens.get()), (t_exists(), 1));

        drop((b, c));
        let d = join(&pool, &opens);
        assert_eq!((d.execute(&[CREATE_T]), opens.get()), (Ok(()), 2));
    }

    #[test]
    fn failed_statement_rolls_back_the_batch() {
        let session = join(&Pool::new(), &Cell::new(0));
        let made = "CREATE TABLE made (a INTEGER)";
        assert_eq!(
            session.execute(&[made, "SELEC 1"]),
            Err(DuckError::Sql {
                reason:
                    "Parser Error: syntax error at or near \"SELEC\"\n\nLINE 1: SELEC 1\n        ^"
                        .into(),
            })
        );
        assert_eq!(session.execute(&[made]), Ok(()));
    }
}
