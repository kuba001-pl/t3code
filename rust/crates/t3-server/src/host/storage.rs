//! The database's upkeep (`persistence/DatabaseStorage.ts`): history compaction every six hours,
//! free pages back to the filesystem every minute, and `server.getDatabaseStorage` /
//! `server.reclaimDatabaseSpace`.
//!
//! Only a database that is closed can shrink. The desktop app and the background service start the
//! server again after it exits, so there it stops itself, and does the repair when it starts, before
//! it opens the database. The Node server does it as it ends; here a task that still holds the
//! database then could refuse the repair. A server run by hand names the `doctor` command instead.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::{Notify, watch};

use crate::SharedState;
use crate::cli::invocation::host_cli_command;
use crate::config::ServerConfig;
use crate::orchestration::maintenance;
use crate::persistence::Db;
use crate::persistence::offline::{self, RepairError};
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
/// `reclaimFiles`: that the next start repairs the database, and why the last repair failed.
const REQUEST: &str = "reclaim-requested";
const FAILURE: &str = "reclaim-failed";
/// The answer goes out before the restart closes the connection.
const REPLY_TIME: Duration = Duration::from_millis(500);
const IN_USE_RETRIES: usize = 10;

/// The command that repairs this database while no server runs.
pub fn compact_command(config: &ServerConfig) -> String {
    let base_dir = config.base_dir.to_string_lossy();
    host_cli_command("doctor", &["--base-dir", &base_dir])
}

/// `doctor --base-dir` targets `userdata`; any other database reports no status.
fn doctor_targets_this_database(config: &ServerConfig) -> bool {
    let db = config.db_path();
    db.file_name()
        .is_some_and(|name| db == config.base_dir.join("userdata").join(name))
}

/// Whether whoever started this server starts it again after it exits (`ServerRestart`).
fn starts_again(config: &ServerConfig) -> bool {
    config.desktop.is_some() || super::self_update::launcher().is_some()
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
    let mut status = json!({
        "databaseBytes": page_count * page_size,
        "reclaimableBytes": free * page_size,
        "incrementalVacuumEnabled": auto_vacuum == 2,
        "compactCommand": compact_command(&state.config),
        "canReclaim": starts_again(&state.config),
    });
    if let Ok(failure) = std::fs::read_to_string(state.config.state_dir.join(FAILURE)) {
        status["reclaimFailure"] = failure.into();
    }
    status
}

/// The current accounting, published after each pass; null until the first read.
pub struct DatabaseStorage {
    status: watch::Sender<Value>,
    restart: Notify,
}

impl Default for DatabaseStorage {
    fn default() -> Self {
        Self {
            status: watch::Sender::new(Value::Null),
            restart: Notify::new(),
        }
    }
}

impl DatabaseStorage {
    /// Ends when the server has to exit for a repair.
    pub async fn wants_restart(&self) {
        self.restart.notified().await;
    }
}

async fn publish_status(state: &SharedState) {
    let status = database_status(state).await;
    (state.host.database_storage.status).send_if_modified(|last| {
        let changed = *last != status;
        *last = status;
        changed
    });
}

/// `DatabaseStorage.status`.
pub fn subscribe_database_storage(state: &SharedState) -> Reply {
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let mut status = state.host.database_storage.status.subscribe();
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
fn compact(db: &Db, stamp: &Path) {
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
            if let Ok(Err(error)) = tokio::task::spawn_blocking(move || reclaim(&db)).await {
                eprintln!("Database space reclamation failed: {error}");
            }
        }
    });
}

/// `DatabaseStorage.requestReclaim`; the error is the reason.
pub async fn request_reclaim(state: &SharedState) -> Result<Value, Value> {
    let refused = |reason: String| json!({ "_tag": "DatabaseReclaimError", "reason": reason });
    let config = &state.config;
    if !starts_again(config) || !doctor_targets_this_database(config) {
        let command = compact_command(config);
        return Err(refused(format!(
            "Stop T3 Code on this machine, then run: {command}"
        )));
    }
    let unprepared = |_| refused("Could not prepare the repair. Try again.".into());
    let pragma = |name: &'static str| {
        state.read(move |connection| {
            connection.query_row(&format!("PRAGMA {name}"), [], |row| row.get::<_, i64>(0))
        })
    };
    if pragma("auto_vacuum").await.map_err(unprepared)? != 0 {
        return Err(refused(
            "This database already shrinks on its own. Nothing to reclaim.".into(),
        ));
    }
    let used = pragma("page_count").await.map_err(unprepared)?
        - pragma("freelist_count").await.map_err(unprepared)?;
    let live = used * pragma("page_size").await.map_err(unprepared)?;
    if let Some(short) = offline::space_shortfall(&config.db_path(), live) {
        let gib = |bytes: f64| format!("{:.1} GiB", bytes / 1_073_741_824.);
        return Err(refused(format!(
            "Reclaiming needs {} of free disk space on this machine. {} is free.",
            gib(short.needed_bytes),
            gib(short.free_bytes)
        )));
    }
    let _ = std::fs::remove_file(config.state_dir.join(FAILURE));
    publish_status(state).await;
    let now = crate::time::now_ms().to_string();
    std::fs::write(config.state_dir.join(REQUEST), now)
        .map_err(|_| refused("Could not prepare the repair. Try again.".into()))?;
    let restarting = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(REPLY_TIME).await;
        println!("Restarting to reclaim database space");
        restarting.host.database_storage.restart.notify_one();
    });
    Ok(Value::Null)
}

/// `runRequestedReclaim`. For the owner of the home, before the database is opened. One attempt a
/// request, so that a repair killed midway, which rolls back, does not delay every later start.
pub fn run_requested_reclaim(database: &Path) {
    let file = |name| database.with_file_name(name);
    if std::fs::remove_file(file(REQUEST)).is_err() {
        return;
    }
    println!("Reclaiming database space before the restart. This can take minutes.");
    let mut tries = 0;
    let result = loop {
        match offline::compact(database, |_| {}) {
            Err(RepairError::InUse) if tries < IN_USE_RETRIES => {
                tries += 1;
                std::thread::sleep(Duration::from_secs(1));
            }
            result => break result,
        }
    };
    match result {
        Ok(done) => {
            let _ = std::fs::remove_file(file(FAILURE));
            let (before, after) = (done.before_bytes, done.after_bytes);
            println!("Reclaimed database space beforeBytes={before} afterBytes={after}");
        }
        Err(error) => {
            println!("Database space reclamation failed: {error}");
            let reason = match error {
                RepairError::InUse => "Another program kept the database open. Close other T3 Code apps and t3 commands on this machine, then try again.".into(),
                error => error.to_string(),
            };
            let _ = std::fs::write(file(FAILURE), reason);
        }
    }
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
}
