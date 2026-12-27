//! `statev2.sqlite`, shared with the Node server: same pragmas, same migration ledger, one writer
//! connection plus a small pool of read-only connections (WAL lets them read while it writes).
//!
//! A fresh database is made from `baseline_schema.sql`, a dump of one the Node server created (see
//! `scripts/dump-baseline-schema.sh`); an older one is brought to the same by `migrations`.

pub mod import;
pub mod migrations;
pub mod offline;

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use rusqlite::{Connection, OpenFlags, Params, Row};

const BASELINE_SCHEMA: &str = include_str!("baseline_schema.sql");
const READER_COUNT: usize = 4;
/// More than the writer's statements for events.
const CACHED_STATEMENTS: usize = 128;

/// The migration head this build reads and writes.
pub const MIGRATION_HEAD: i64 = 135;

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Migration(#[from] migrations::MigrationError),
    #[error(transparent)]
    Import(#[from] import::ImportError),
    #[error(
        "The T3 Code database at {0} is damaged or is not a SQLite database, so T3 Code cannot start. To recover, quit T3 Code, then move that file and any -wal and -shm files next to it out of the folder, or replace them with a backup. T3 Code creates a new database on the next start."
    )]
    Damaged(String),
    #[error("{0} was not upgraded by this version yet. Start T3 Code once, then try again.")]
    Behind(String),
}

/// Statements that are prepared once a connection. Those that write a message or a thread compile
/// the triggers of the search index with them, which takes longer than running them.
pub trait Cached {
    fn run(&self, sql: &str, params: impl Params) -> rusqlite::Result<usize>;
    fn row<T>(
        &self,
        sql: &str,
        params: impl Params,
        read: impl FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T>;
}

impl Cached for Connection {
    fn run(&self, sql: &str, params: impl Params) -> rusqlite::Result<usize> {
        self.prepare_cached(sql)?.execute(params)
    }

    fn row<T>(
        &self,
        sql: &str,
        params: impl Params,
        read: impl FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        self.prepare_cached(sql)?.query_row(params, read)
    }
}

pub struct Db {
    path: PathBuf,
    writer: Mutex<Connection>,
    /// The writer keeps every other connection out, so it also reads.
    exclusive: bool,
    readers: Mutex<Vec<Connection>>,
}

impl DbError {
    fn is_damage(&self) -> bool {
        let (Self::Sqlite(error)
        | Self::Migration(
            migrations::MigrationError::Sqlite(error)
            | migrations::MigrationError::Failed { cause: error, .. },
        )) = self
        else {
            return false;
        };
        matches!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase)
        )
    }
}

impl Db {
    pub fn open(path: &Path) -> Result<Self, DbError> {
        Self::open_reporting(path, &|_| {})
    }

    /// Opens the database, made or brought to this version first when it is not there yet. `report`
    /// hears how far that is.
    pub fn open_reporting(
        path: &Path,
        report: &dyn Fn(Option<migrations::Progress>),
    ) -> Result<Self, DbError> {
        import::begin(path)?;
        Self::set_up(path, report).map_err(|error| {
            if error.is_damage() {
                return DbError::Damaged(path.display().to_string());
            }
            error
        })
    }

    fn set_up(path: &Path, report: &dyn Fn(Option<migrations::Progress>)) -> Result<Self, DbError> {
        let mut writer = Connection::open(path)?;
        writer.set_prepared_statement_cache_capacity(CACHED_STATEMENTS);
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
        migrations::run(&mut writer, report)?;
        // Collected statistics go stale as tables grow and then cause scans; without any, SQLite
        // uses the indexes. A connection keeps those it read until it is told.
        if migrations::has(&writer, "table", "sqlite_stat1")? {
            writer.execute_batch("DELETE FROM sqlite_stat1; ANALYZE sqlite_schema;")?;
        }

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

    /// Whether opening it changes its schema. Only reads.
    pub fn is_pending(path: &Path) -> Result<bool, DbError> {
        if !path.exists() {
            return Ok(true);
        }
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        connection.execute_batch("PRAGMA busy_timeout = 5000;")?;
        Ok(migrations::is_pending(&connection)?)
    }

    /// Opens an existing database for an offline repair. In WAL mode this is refused with
    /// SQLITE_BUSY while any other connection has the file open, even an idle one.
    pub fn open_exclusive(path: &Path) -> Result<Self, DbError> {
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        lock_exclusively(&connection)?;
        if migrations::is_pending(&connection)? {
            return Err(DbError::Behind(path.display().to_string()));
        }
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

    /// Every object of the schema with its text.
    fn schema(connection: &Connection) -> Vec<(String, String)> {
        connection
            .prepare("SELECT name, COALESCE(sql, '') FROM sqlite_schema ORDER BY name")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn the_migrations_lead_to_the_baseline() {
        let mut migrated = Connection::open_in_memory().unwrap();
        migrations::run(&mut migrated, &|_| {}).unwrap();
        let fresh = Connection::open_in_memory().unwrap();
        fresh.execute_batch(BASELINE_SCHEMA).unwrap();
        assert_eq!(schema(&migrated), schema(&fresh));
        assert!(!migrations::is_pending(&migrated).unwrap());
        assert!(!migrations::is_pending(&fresh).unwrap());
    }

    #[test]
    fn a_name_of_another_build_is_refused() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(BASELINE_SCHEMA).unwrap();
        let rename = "UPDATE effect_sql_migrations SET name = 'Other' WHERE migration_id = 90";
        connection.execute_batch(rename).unwrap();
        let error = migrations::is_pending(&connection).unwrap_err().to_string();
        assert!(error.contains("90_AuthConnectDevices (recorded: Other)"));
    }
}
