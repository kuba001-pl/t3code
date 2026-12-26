//! `statev2.sqlite`, shared with the Node server: same pragmas, same migration ledger, one writer
//! connection plus a small pool of read-only connections (WAL lets them read while it writes).
//!
//! This server does not run migrations. It refuses any database whose `effect_sql_migrations`
//! ledger is not exactly the baseline it was built against, and creates fresh databases from
//! `baseline_schema.sql`, a dump of a database the Node server created (see
//! `scripts/dump-baseline-schema.sh`).

pub mod offline;

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use rusqlite::{Connection, OpenFlags};

const BASELINE_SCHEMA: &str = include_str!("baseline_schema.sql");
const READER_COUNT: usize = 4;

/// The migration head this build reads and writes.
pub const MIGRATION_HEAD: i64 = 135;

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error(
        "{path} is at migration {found}, but this server needs exactly {MIGRATION_HEAD}. \
         Run the Node T3 Code server once on this home to migrate it."
    )]
    Behind { path: String, found: i64 },
    #[error(
        "{path} was migrated to {found} by a newer T3 Code server; this server supports \
         migration {MIGRATION_HEAD}. Use a matching server build."
    )]
    Ahead { path: String, found: i64 },
    #[error("{path} records migration {id} as {found:?}, expected {expected:?}")]
    LedgerMismatch {
        path: String,
        id: i64,
        found: String,
        expected: String,
    },
    #[error("{path} holds tables but no migration ledger; refusing to touch it")]
    NoLedger { path: String },
}

pub struct Db {
    path: PathBuf,
    writer: Mutex<Connection>,
    /// The writer keeps every other connection out, so it also reads.
    exclusive: bool,
    readers: Mutex<Vec<Connection>>,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self, DbError> {
        let writer = Connection::open(path)?;
        writer.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA foreign_keys = ON;")?;
        let table_count: i64 = writer.query_row(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table'",
            [],
            |row| row.get(0),
        )?;
        if table_count == 0 {
            writer.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;")?;
        }
        writer.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA checkpoint_fullfsync = ON;
             PRAGMA temp_store = MEMORY;
             PRAGMA journal_size_limit = 134217728;",
        )?;
        if table_count == 0 {
            writer.execute_batch(&format!("BEGIN IMMEDIATE;\n{BASELINE_SCHEMA}\nCOMMIT;"))?;
        }
        check_ledger(&writer, path)?;

        let mut readers = Vec::with_capacity(READER_COUNT);
        for _ in 0..READER_COUNT {
            let reader = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            reader.execute_batch("PRAGMA busy_timeout = 5000;")?;
            readers.push(reader);
        }
        Ok(Self {
            path: path.to_path_buf(),
            writer: Mutex::new(writer),
            exclusive: false,
            readers: Mutex::new(readers),
        })
    }

    /// Whether this version runs on the database, which is only read. A missing one is made.
    pub fn check(path: &Path) -> Result<(), DbError> {
        if !path.exists() {
            return Ok(());
        }
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        connection.execute_batch("PRAGMA busy_timeout = 5000;")?;
        check_ledger(&connection, path)
    }

    /// Opens an existing database for an offline repair. In WAL mode this is refused with
    /// SQLITE_BUSY while any other connection has the file open, even an idle one.
    pub fn open_exclusive(path: &Path) -> Result<Self, DbError> {
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        lock_exclusively(&connection)?;
        check_ledger(&connection, path)?;
        Ok(Self {
            path: path.to_path_buf(),
            writer: Mutex::new(connection),
            exclusive: true,
            readers: Mutex::new(Vec::new()),
        })
    }

    /// Runs `work`, which cannot be part of a transaction, on the writer connection.
    pub fn maintain<T>(
        &self,
        work: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        work(&lock(&self.writer))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Runs `read` in one read transaction, so every query sees the same snapshot.
    pub fn read<T>(
        &self,
        read: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        if self.exclusive {
            return read(&lock(&self.writer));
        }
        let pooled = lock(&self.readers).pop();
        let connection = match pooled {
            Some(connection) => connection,
            None => {
                let connection = Connection::open_with_flags(
                    &self.path,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )?;
                connection.execute_batch("PRAGMA busy_timeout = 5000;")?;
                connection
            }
        };
        let result = (|| {
            let transaction = connection.unchecked_transaction()?;
            let value = read(&transaction)?;
            transaction.finish()?;
            Ok(value)
        })();
        let mut readers = lock(&self.readers);
        if readers.len() < READER_COUNT {
            readers.push(connection);
        }
        result
    }

    /// Runs `write` in one `BEGIN IMMEDIATE` transaction on the single writer connection.
    pub fn write<T>(
        &self,
        write: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        let mut writer = lock(&self.writer);
        let transaction =
            writer.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let value = write(&transaction)?;
        transaction.commit()?;
        Ok(value)
    }
}

/// Takes the database's lock for as long as `connection` lives (`lockExclusively`).
pub fn lock_exclusively(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "PRAGMA busy_timeout = 0; PRAGMA main.locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE; COMMIT;",
    )
}

/// `rebuildMessageSearch`: indexes every message again, as VACUUM may renumber the rows the index
/// names. What belongs in the index is read from the trigger that adds a thread's messages.
pub fn rebuild_message_search(db: &Db) -> rusqlite::Result<()> {
    let one_thread = "WHERE messages.thread_id = new.thread_id";
    let refill = BASELINE_SCHEMA
        .split_once("CREATE TRIGGER orchestration_v2_message_search_thread_include")
        .and_then(|(_, trigger)| {
            let insert = trigger.find("INSERT INTO orchestration_v2_message_search")?;
            trigger[insert..].split_once(';')
        })
        .map(|(insert, _)| insert.replace(one_thread, "WHERE TRUE"))
        .filter(|insert| !insert.contains("new."))
        .expect("the baseline schema fills the search index");
    db.write(|connection| {
        connection.execute_batch(
            "INSERT INTO orchestration_v2_message_search (orchestration_v2_message_search)
             VALUES ('delete-all')",
        )?;
        connection.execute_batch(&refill)
    })
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `(id, name)` rows of the baseline ledger.
fn expected_ledger() -> impl Iterator<Item = (i64, &'static str)> {
    BASELINE_SCHEMA.lines().filter_map(|line| {
        let rest =
            line.strip_prefix("INSERT INTO effect_sql_migrations (migration_id, name) VALUES (")?;
        let (id, name) = rest.split_once(", '")?;
        Some((id.parse().ok()?, name.strip_suffix("');")?))
    })
}

fn check_ledger(connection: &Connection, path: &Path) -> Result<(), DbError> {
    let path_text = path.display().to_string();
    let has_ledger: bool = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'effect_sql_migrations')",
        [],
        |row| row.get(0),
    )?;
    if !has_ledger {
        return Err(DbError::NoLedger { path: path_text });
    }
    let head: i64 = connection.query_row(
        "SELECT COALESCE(MAX(migration_id), 0) FROM effect_sql_migrations",
        [],
        |row| row.get(0),
    )?;
    if head < MIGRATION_HEAD {
        return Err(DbError::Behind {
            path: path_text,
            found: head,
        });
    }
    if head > MIGRATION_HEAD {
        return Err(DbError::Ahead {
            path: path_text,
            found: head,
        });
    }
    let mut statement =
        connection.prepare("SELECT name FROM effect_sql_migrations WHERE migration_id = ?1")?;
    for (id, expected) in expected_ledger() {
        // Ids below 55 predate the V2 renumbering; the Node server only pins names from 55 on.
        if id < 55 {
            continue;
        }
        let found: Option<String> = statement
            .query_row([id], |row| row.get(0))
            .map(Some)
            .or_else(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(other),
            })?;
        if found.as_deref() != Some(expected) {
            return Err(DbError::LedgerMismatch {
                path: path_text,
                id,
                found: found.unwrap_or_default(),
                expected: expected.to_owned(),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db_path(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("t3-server-test-{}-{name}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("statev2.sqlite")
    }

    #[test]
    fn fresh_database_gets_the_baseline_and_reopens() {
        let path = temp_db_path("fresh");
        let db = Db::open(&path).unwrap();
        let (head, count): (i64, i64) = db
            .read(|c| {
                c.query_row(
                    "SELECT MAX(migration_id), COUNT(*) FROM effect_sql_migrations",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
            })
            .unwrap();
        assert_eq!((head, count), (MIGRATION_HEAD, MIGRATION_HEAD));
        let mode: String = db
            .read(|c| c.query_row("PRAGMA journal_mode", [], |r| r.get(0)))
            .unwrap();
        assert_eq!(mode, "wal");
        drop(db);
        Db::open(&path).unwrap();
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn refuses_a_ledger_that_is_behind_or_renamed() {
        let path = temp_db_path("behind");
        drop(Db::open(&path).unwrap());
        let connection = Connection::open(&path).unwrap();
        connection
            .execute(
                "DELETE FROM effect_sql_migrations WHERE migration_id = 135",
                [],
            )
            .unwrap();
        drop(connection);
        assert!(matches!(
            Db::open(&path),
            Err(DbError::Behind { found: 134, .. })
        ));
        let connection = Connection::open(&path).unwrap();
        connection
            .execute(
                "INSERT INTO effect_sql_migrations (migration_id, name) VALUES (135, 'Other')",
                [],
            )
            .unwrap();
        drop(connection);
        assert!(matches!(
            Db::open(&path),
            Err(DbError::LedgerMismatch { id: 135, .. })
        ));
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
