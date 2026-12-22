//! The database's upkeep (`persistence/DatabaseStorage.ts`): history compaction every six hours,
//! free pages back to the filesystem every minute, and `server.getDatabaseStorage` /
//! `server.reclaimDatabaseSpace`.
//!
//! This server has no restart hook for an offline repair, so reclaiming always answers with the
//! `doctor` command to run by hand (Node does the same when run outside the desktop app or a
//! service).

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::watch;

use crate::SharedState;
use crate::config::ServerConfig;
use crate::orchestration::maintenance;
use crate::persistence::Db;
use crate::rpc::Reply;

const MINUTE: Duration = Duration::from_secs(60);
const COMPACTION_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
/// Bounds each pass to a minute of churn.
const RECLAIM_PAGES_PER_PASS: u32 = 1_024;
/// How many pages one write transaction frees, so a pass never holds the writer for long.
const RECLAIM_PAGES_PER_WRITE: u32 = 32;
/// Work between two rests of a compaction, which then sleeps nine times as long: a tenth of one
/// core at most.
const COMPACTION_SLICE: Duration = Duration::from_millis(25);

fn shell_word(value: &str) -> String {
    if !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c))
    {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }
}

/// `resolveHostCliCommand("doctor", ["--base-dir", baseDir])`.
pub fn compact_command(config: &ServerConfig) -> String {
    let args = format!(
        "--base-dir {}",
        shell_word(&config.base_dir.display().to_string())
    );
    let own = std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::canonicalize(p).ok());
    let prefix = match crate::workspace::editor::which("t3") {
        Some(on_path) if std::fs::canonicalize(&on_path).ok() == own => "t3".to_owned(),
        Some(on_path) => shell_word(&on_path),
        None => std::env::var("T3CODE_CLI_PATH")
            .ok()
            .map(|shim| shim.trim().to_owned())
            .filter(|shim| !shim.is_empty() && std::path::Path::new(shim).exists())
            .or_else(|| {
                std::env::current_exe()
                    .ok()
                    .map(|p| p.display().to_string())
            })
            .map_or_else(|| "t3".to_owned(), |p| shell_word(&p)),
    };
    format!("{prefix} doctor {args}")
}

/// `doctor --base-dir` targets `userdata`; any other database reports no status.
fn doctor_targets_this_database(config: &ServerConfig) -> bool {
    let db = config.db_path();
    db.file_name()
        .is_some_and(|name| db == config.base_dir.join("userdata").join(name))
}

async fn database_status(state: &SharedState) -> Value {
    if !doctor_targets_this_database(&state.config) {
        return Value::Null;
    }
    let pages = state
        .read(|connection| {
            let pragma = |name: &str| -> rusqlite::Result<i64> {
                connection.query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
            };
            Ok((
                pragma("page_size")?,
                pragma("auto_vacuum")?,
                pragma("page_count")?,
                pragma("freelist_count")?,
            ))
        })
        .await;
    let Ok((page_size, auto_vacuum, page_count, free)) = pages else {
        return Value::Null;
    };
    json!({
        "databaseBytes": page_count * page_size,
        "reclaimableBytes": free * page_size,
        "incrementalVacuumEnabled": auto_vacuum == 2,
        "compactCommand": compact_command(&state.config),
        "canReclaim": false,
    })
}

/// The current accounting, published after each pass; null until the first read.
pub struct DatabaseStorage(watch::Sender<Value>);

impl Default for DatabaseStorage {
    fn default() -> Self {
        Self(watch::Sender::new(Value::Null))
    }
}

async fn publish_status(state: &SharedState) {
    let status = database_status(state).await;
    state.host.database_storage.0.send_if_modified(|last| {
        let changed = *last != status;
        *last = status;
        changed
    });
}

/// `DatabaseStorage.status`.
pub fn subscribe_database_storage(state: &SharedState) -> Reply {
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let mut status = state.host.database_storage.0.subscribe();
    tokio::spawn(async move {
        loop {
            let current = status.borrow_and_update().clone();
            if tx.send(vec![current]).await.is_err() {
                return;
            }
            tokio::select! {
                changed = status.changed() => if changed.is_err() { return },
                () = tx.closed() => return,
            }
        }
    });
    Reply::Feed(rx)
}

/// `reclaim`: returns free pages to the filesystem on databases with incremental auto_vacuum.
fn reclaim(db: &Db) -> rusqlite::Result<()> {
    let mut left = RECLAIM_PAGES_PER_PASS;
    while left > 0 {
        let more = db.write(|connection| {
            let pragma = |name: &str| -> rusqlite::Result<i64> {
                connection.query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
            };
            if pragma("auto_vacuum")? != 2 || pragma("freelist_count")? == 0 {
                return Ok(false);
            }
            // Each step of the statement frees one page.
            let mut statement = connection.prepare(&format!(
                "PRAGMA incremental_vacuum({RECLAIM_PAGES_PER_WRITE})"
            ))?;
            let mut rows = statement.query([])?;
            while rows.next()?.is_some() {}
            Ok(true)
        })?;
        if !more {
            break;
        }
        left -= RECLAIM_PAGES_PER_WRITE;
    }
    Ok(())
}

/// `compact`. Even a pass that deletes nothing scans the event store, so the stamp keeps a
/// restart from starting another before the interval is over.
fn compact(db: &Db, stamp: &std::path::Path) {
    let mut slice = Instant::now();
    let mut rest = || {
        let worked = slice.elapsed();
        if worked >= COMPACTION_SLICE {
            std::thread::sleep(worked * 9);
            slice = Instant::now();
        }
    };
    match maintenance::prune_event_store(db, &mut rest) {
        Ok(pruned) => {
            let _ = std::fs::write(stamp, crate::time::now_ms().to_string());
            if pruned != maintenance::Pruned::default() {
                eprintln!(
                    "Compacted orchestration history: {} events, {} receipts, {} purged rows",
                    pruned.events, pruned.receipts, pruned.purged
                );
            }
        }
        Err(error) => eprintln!("Orchestration history compaction failed: {error}"),
    }
}

/// How long until the first compaction: when the last one is due, but never in the first minute.
fn first_compaction_delay(stamp: Option<String>, now: i64) -> Duration {
    let interval = COMPACTION_INTERVAL.as_millis() as i64;
    let due = stamp
        .and_then(|stamp| stamp.trim().parse::<f64>().ok())
        .filter(|at| at.is_finite())
        .map_or(0, |at| at as i64 + interval - now);
    Duration::from_millis(due.clamp(MINUTE.as_millis() as i64, interval) as u64)
}

/// Starts both passes; they run until the server exits.
pub fn start(state: &SharedState) {
    // Versioned: a stamp from before passes purged deleted threads must not delay the first purge.
    let stamp: PathBuf = state.config.state_dir.join("compacted-at-v2");
    let compacting = state.clone();
    tokio::spawn(async move {
        let last = std::fs::read_to_string(&stamp).ok();
        tokio::time::sleep(first_compaction_delay(last, crate::time::now_ms())).await;
        loop {
            let (db, stamp) = (compacting.db.clone(), stamp.clone());
            let _ = tokio::task::spawn_blocking(move || compact(&db, &stamp)).await;
            publish_status(&compacting).await;
            tokio::time::sleep(COMPACTION_INTERVAL).await;
        }
    });
    let reclaiming = state.clone();
    tokio::spawn(async move {
        loop {
            publish_status(&reclaiming).await;
            tokio::time::sleep(MINUTE).await;
            let db = reclaiming.db.clone();
            match tokio::task::spawn_blocking(move || reclaim(&db)).await {
                Ok(Err(error)) => eprintln!("Database space reclamation failed: {error}"),
                Ok(Ok(())) | Err(_) => {}
            }
        }
    });
}

/// `DatabaseStorage.requestReclaim` without a restart hook.
pub fn reclaim_error(config: &ServerConfig) -> Value {
    json!({
        "_tag": "DatabaseReclaimError",
        "reason": format!("Stop T3 Code on this machine, then run: {}", compact_command(config)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_compaction_waits_for_the_last_ones_interval() {
        let hour = 60 * 60 * 1_000;
        let delay = |stamp: Option<&str>, now| {
            first_compaction_delay(stamp.map(str::to_owned), now).as_secs()
        };
        assert_eq!(delay(None, 5), 60);
        assert_eq!(delay(Some("not a time"), 5), 60);
        assert_eq!(delay(Some("0"), 2 * hour), 4 * 60 * 60);
        assert_eq!(delay(Some("0"), 9 * hour), 60);
        // A clock set back never delays it past one interval.
        assert_eq!(delay(Some("999999999999"), 0), 6 * 60 * 60);
    }

    #[test]
    fn shell_words_quote_like_the_cli_hint() {
        assert_eq!(shell_word("/home/u/.t3"), "/home/u/.t3");
        assert_eq!(shell_word("/tmp/a b"), "'/tmp/a b'");
        assert_eq!(shell_word("it's"), "'it'\"'\"'s'");
    }
}
