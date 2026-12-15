//! Storage maintenance RPCs: `server.getDatabaseStorage` / `server.reclaimDatabaseSpace`
//! (`persistence/DatabaseStorage.ts`) and `server.getStorageCleanupReport` /
//! `server.runStorageCleanup` (`storageCleanup.ts`).
//!
//! This server has no restart hook for an offline repair, so reclaiming always answers with the
//! `doctor` command to run by hand (Node does the same when run outside the desktop app or a
//! service). A cleanup sweep removes deleted threads' checkpoint refs; its worktree, browser
//! artifact and log rules are not ported, so its report stays empty.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::SharedState;
use crate::config::ServerConfig;
use crate::rpc::Reply;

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

/// `DatabaseStorage.status`: the current accounting, re-read each minute and sent on change.
pub fn subscribe_database_storage(state: &SharedState) -> Reply {
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let state = state.clone();
    tokio::spawn(async move {
        let mut last = Value::Bool(false);
        loop {
            let status = database_status(&state).await;
            if status != last {
                if tx.send(vec![status.clone()]).await.is_err() {
                    return;
                }
                last = status;
            }
            tokio::select! {
                () = tokio::time::sleep(Duration::from_secs(60)) => {}
                () = tx.closed() => return,
            }
        }
    });
    Reply::Feed(rx)
}

/// `DatabaseStorage.requestReclaim` without a restart hook.
pub fn reclaim_error(config: &ServerConfig) -> Value {
    json!({
        "_tag": "DatabaseReclaimError",
        "reason": format!("Stop T3 Code on this machine, then run: {}", compact_command(config)),
    })
}

/// A sweep's report: no cleanup rule is applied by this server yet.
pub fn empty_report(trigger: &str, started_at: &str) -> Value {
    json!({
        "trigger": trigger,
        "startedAt": started_at,
        "finishedAt": crate::time::now_iso(),
        "entries": [],
        "counts": {"removed": 0, "kept": 0, "failed": 0},
        "omittedCount": 0,
        "bytesFreed": 0,
    })
}

/// `StorageCleanup.reports`: the latest report, then each new one.
pub fn subscribe_cleanup_reports(state: &SharedState) -> Reply {
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let mut reports = state.host.cleanup_reports.subscribe();
    tokio::spawn(async move {
        loop {
            let report = reports.borrow_and_update().clone();
            if tx.send(vec![report]).await.is_err() {
                return;
            }
            tokio::select! {
                changed = reports.changed() => if changed.is_err() { return },
                () = tx.closed() => return,
            }
        }
    });
    Reply::Feed(rx)
}

/// `StorageCleanup.sweep`: deleted threads' checkpoint refs go; the report stays empty, as no
/// worktree or file rule is applied by this server yet.
async fn sweep(state: &SharedState, trigger: &str) -> Value {
    let _sweeping = state.host.cleanup_sweep.lock().await;
    let started_at = crate::time::now_iso();
    crate::orchestration::checkpoints::clean_checkpoint_refs(&state.orchestrator.engine).await;
    let report = empty_report(trigger, &started_at);
    state.host.cleanup_reports.send_replace(report.clone());
    report
}

/// `StorageCleanup.runNow`.
pub async fn run_cleanup(state: &SharedState) -> Value {
    sweep(state, "manual").await
}

/// `StorageCleanup.start`: a sweep now and hourly, and after each thread deletion.
pub fn start_cleanup(state: &SharedState) {
    let requested = Arc::new(tokio::sync::Notify::new());
    let hourly = requested.clone();
    tokio::spawn(async move {
        loop {
            hourly.notify_one();
            tokio::time::sleep(Duration::from_secs(60 * 60)).await;
        }
    });
    let mut published = state.orchestrator.engine.subscribe();
    let deletions = requested.clone();
    tokio::spawn(async move {
        loop {
            match published.recv().await {
                Ok(batch) => {
                    if let crate::orchestration::engine::Published::Thread { events, .. } = &*batch
                        && events
                            .iter()
                            .any(|stored| stored.event.kind == "thread.deleted")
                    {
                        deletions.notify_one();
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => deletions.notify_one(),
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
        }
    });
    let state = state.clone();
    tokio::spawn(async move {
        loop {
            requested.notified().await;
            sweep(&state, "automatic").await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_words_quote_like_the_cli_hint() {
        assert_eq!(shell_word("/home/u/.t3"), "/home/u/.t3");
        assert_eq!(shell_word("/tmp/a b"), "'/tmp/a b'");
        assert_eq!(shell_word("it's"), "'it'\"'\"'s'");
    }
}
