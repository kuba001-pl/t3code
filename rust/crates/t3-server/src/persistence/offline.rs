//! `persistence/DatabaseMaintenance.ts`: what `t3 doctor` reads and repairs while no server has
//! the database open.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

use super::{Db, DbError, lock_exclusively, rebuild_message_search};
use crate::orchestration::maintenance::{Pruned, prune_event_store};

/// Projects and threads the database from before 0.1.0 has and the current one lacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LegacyOnly {
    pub projects: i64,
    pub threads: i64,
}

impl LegacyOnly {
    pub fn any(self) -> bool {
        self.projects > 0 || self.threads > 0
    }
}

pub struct Status {
    pub database_bytes: i64,
    pub reclaimable_bytes: i64,
    pub shrinks_itself: bool,
    /// The database from before 0.1.0 still kept beside it.
    pub legacy_bytes: Option<u64>,
    /// `None` when they could not be compared.
    pub legacy_only: Option<LegacyOnly>,
}

fn is_busy(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    )
}

pub fn legacy_path(database: &Path) -> PathBuf {
    database.with_file_name("state.sqlite")
}

fn read_legacy_only(legacy: &Connection, database: &Path) -> rusqlite::Result<LegacyOnly> {
    let uri = url::Url::from_file_path(database)
        .map_err(|()| rusqlite::Error::InvalidPath(database.to_owned()))?;
    legacy.execute(
        "ATTACH DATABASE ?1 AS current_v2",
        [format!("{uri}?mode=ro")],
    )?;
    legacy.query_row(
        "SELECT
           (SELECT COUNT(*) FROM main.projection_projects legacy
             WHERE legacy.deleted_at IS NULL AND NOT EXISTS (
               SELECT 1 FROM current_v2.projection_projects current
               WHERE current.project_id = legacy.project_id)),
           (SELECT COUNT(*) FROM main.projection_threads legacy
             WHERE legacy.deleted_at IS NULL AND NOT EXISTS (
               SELECT 1 FROM current_v2.orchestration_v2_projection_threads current
               WHERE current.thread_id = legacy.thread_id))",
        [],
        |row| {
            Ok(LegacyOnly {
                projects: row.get(0)?,
                threads: row.get(1)?,
            })
        },
    )
}

pub fn inspect(database: &Path) -> rusqlite::Result<Status> {
    let read_only = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
    let connection = Connection::open_with_flags(database, read_only)?;
    let pragma = |name: &str| -> rusqlite::Result<i64> {
        connection.query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
    };
    let page_size = pragma("page_size")?;
    let legacy = legacy_path(database);
    let legacy_bytes = std::fs::metadata(&legacy).ok().map(|file| file.len());
    let legacy_only = legacy_bytes.and_then(|_| {
        let legacy = Connection::open_with_flags(&legacy, read_only).ok()?;
        read_legacy_only(&legacy, database).ok()
    });
    Ok(Status {
        database_bytes: pragma("page_count")? * page_size,
        reclaimable_bytes: pragma("freelist_count")? * page_size,
        shrinks_itself: pragma("auto_vacuum")? == 2,
        legacy_bytes,
        legacy_only,
    })
}

#[derive(Debug, thiserror::Error)]
pub enum RepairError {
    #[error(
        "Stop the T3 Code server and desktop app, including any version before 0.1.0, before \
         repairing the database."
    )]
    InUse,
    #[error("{0}")]
    Refused(String),
}

pub struct Compacted {
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub pruned: Pruned,
}

/// Compacts history, then rewrites the file so that it shrinks by itself from now on. `on_step`
/// hears of each step as it starts; the time VACUUM takes grows with the whole database.
pub fn compact(database: &Path, on_step: impl Fn(&str)) -> Result<Compacted, RepairError> {
    let size = || std::fs::metadata(database).map_or(0, |file| file.len());
    let before_bytes = size();
    let db = Db::open_exclusive(database).map_err(|error| match error {
        DbError::Sqlite(error) if is_busy(&error) => RepairError::InUse,
        error => RepairError::Refused(error.to_string()),
    })?;
    let steps = || -> rusqlite::Result<Pruned> {
        on_step("Removing superseded events");
        let pruned = prune_event_store(&db, &mut || {})?;
        on_step("Rewriting the database file");
        // Only VACUUM turns automatic shrinking on in an existing database.
        db.maintain(|connection| {
            connection.execute_batch("PRAGMA auto_vacuum = INCREMENTAL; VACUUM;")
        })?;
        on_step("Rebuilding the search index");
        rebuild_message_search(&db)?;
        on_step("Flushing the write-ahead log");
        db.maintain(|connection| {
            connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        })?;
        Ok(pruned)
    };
    let pruned = steps().map_err(|_| {
        RepairError::Refused(
            "Database compaction failed. Check that no other process has the database open and \
             enough disk space is available."
                .into(),
        )
    })?;
    Ok(Compacted {
        before_bytes,
        after_bytes: size(),
        pruned,
    })
}

/// Deletes only the database from before 0.1.0, and only while it holds nothing the current one
/// lacks and nobody has it open.
pub fn remove_legacy(database: &Path) -> Result<(), RepairError> {
    let legacy = legacy_path(database);
    if !legacy.exists() {
        return Ok(());
    }
    let failed = || {
        RepairError::Refused(
            "Could not delete the database from before 0.1.0. Check that both databases are \
             readable and the data directory is writable."
                .into(),
        )
    };
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_URI;
    let connection = Connection::open_with_flags(&legacy, flags).map_err(|_| failed())?;
    lock_exclusively(&connection).map_err(|error| {
        if is_busy(&error) {
            RepairError::InUse
        } else {
            failed()
        }
    })?;
    let missing = read_legacy_only(&connection, database).map_err(|_| failed())?;
    if missing.any() {
        return Err(RepairError::Refused(format!(
            "The current database is missing legacy records. Projects missing: {}. Threads missing: {}. Keep the old database for recovery.",
            missing.projects, missing.threads
        )));
    }
    // Windows blocks deleting a file that is open; elsewhere the lock stays until it is gone.
    let _held = (!cfg!(windows)).then_some(connection);
    // The database goes before its log, which keeps commits if deleting it fails.
    for suffix in ["", "-wal", "-shm"] {
        let mut file = legacy.clone().into_os_string();
        file.push(suffix);
        match std::fs::remove_file(&file) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(failed()),
            _ => {}
        }
    }
    Ok(())
}

pub struct Shortfall {
    pub needed_bytes: f64,
    pub free_bytes: f64,
    pub directory: String,
}

/// SQLite's search order for its temporary files (`unixTempFileDir` in os_unix.c).
#[cfg(unix)]
fn sqlite_temp_directory() -> PathBuf {
    use rustix::fs::{Access, access};
    let named = ["SQLITE_TMPDIR", "TMPDIR"].map(|name| std::env::var(name).unwrap_or_default());
    named
        .iter()
        .map(String::as_str)
        .chain(["/var/tmp", "/usr/tmp", "/tmp"])
        .filter(|directory| !directory.is_empty())
        .map(PathBuf::from)
        .find(|directory| {
            directory.is_dir() && access(directory, Access::WRITE_OK | Access::EXEC_OK).is_ok()
        })
        .unwrap_or_else(|| ".".into())
}

/// VACUUM copies the live pages to a temporary file, then writes them again to the log. Answers
/// what the repair needs when a file system has less; `None` also when nobody can tell.
#[cfg(unix)]
pub fn space_shortfall(database: &Path, live_bytes: i64) -> Option<Shortfall> {
    use std::os::unix::fs::MetadataExt as _;
    // The copies lie beside the real file, not beside a link to it.
    let real = std::fs::canonicalize(database).unwrap_or_else(|_| database.to_owned());
    let directory = real.parent()?;
    let temporary = sqlite_temp_directory();
    let free = |directory: &Path| {
        let stats = rustix::fs::statvfs(directory).ok()?;
        Some(stats.f_bavail as f64 * stats.f_bsize as f64)
    };
    let device = |directory: &Path| Some(std::fs::metadata(directory).ok()?.dev());
    let copy = (live_bytes as f64 * 1.1).ceil();
    let (here, there) = (free(directory)?, free(&temporary)?);
    let short = |needed: f64, free: f64, directory: &Path| {
        (free < needed).then(|| Shortfall {
            needed_bytes: needed,
            free_bytes: free,
            directory: directory.display().to_string(),
        })
    };
    if device(directory)? == device(&temporary)? {
        return short(2.0 * copy, here, directory);
    }
    short(copy, here, directory).or_else(|| short(copy, there, &temporary))
}

#[cfg(not(unix))]
pub fn space_shortfall(_database: &Path, _live_bytes: i64) -> Option<Shortfall> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compacting_refuses_an_open_database_and_keeps_its_messages_searchable() {
        let dir = std::env::temp_dir().join(format!("t3-doctor-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("statev2.sqlite");
        let db = Db::open(&path).unwrap();
        db.write(|connection| {
            connection.execute_batch(
                "INSERT INTO orchestration_v2_projection_messages
                   (message_id, thread_id, role, streaming, created_at, updated_at, payload_json)
                 VALUES ('m', 't', 'user', 0, '2026', '2026', '{\"text\": \"a marmalade cat\"}')",
            )
        })
        .unwrap();
        assert!(matches!(compact(&path, |_| {}), Err(RepairError::InUse)));
        drop(db);
        compact(&path, |_| {}).unwrap();
        let found: i64 = Db::open(&path)
            .unwrap()
            .read(|connection| {
                connection.query_row(
                    "SELECT COUNT(*) FROM orchestration_v2_message_search
                     WHERE orchestration_v2_message_search MATCH 'marmalade'",
                    [],
                    |row| row.get(0),
                )
            })
            .unwrap();
        assert_eq!(found, 1);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
