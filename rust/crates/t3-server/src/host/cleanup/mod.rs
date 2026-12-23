//! `StorageCleanup` (`storageCleanup.ts`): the sweep that deletes worktrees and files the cleanup
//! rules allow, and reports what it kept and why. It runs at startup, hourly, when its settings
//! change, after a thread is deleted, and on request.

// As in `vcs`: `GitCommandError` mirrors Node's fields and only travels on failures.
#![allow(clippy::result_large_err)]

mod files;
mod inspect;
mod leftovers;
mod measure;
mod orphans;
mod rules;
mod worktrees;

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};

use crate::SharedState;
use crate::orchestration::engine::Published;
use crate::rpc::Reply;
use crate::vcs::driver::GitCommandError;
use crate::workspace::wire::platform_defect;

const REPORT_ENTRY_LIMIT: usize = 200;

/// Why part of a sweep failed, worded for the report (`cleanupFailureReason`).
#[derive(Debug, Clone)]
struct Fault(String);

fn first_line(text: &str) -> &str {
    let line = text.split('\n').next().unwrap_or_default();
    line.strip_suffix('\r').unwrap_or(line)
}

impl From<GitCommandError> for Fault {
    fn from(error: GitCommandError) -> Self {
        let reason = error
            .reason
            .map(|reason| format!(" ({reason})"))
            .unwrap_or_default();
        Fault(format!(
            "{}: {}{reason}",
            error.command,
            first_line(&error.detail)
        ))
    }
}

impl From<rusqlite::Error> for Fault {
    fn from(error: rusqlite::Error) -> Self {
        Fault(first_line(&error.to_string()).to_owned())
    }
}

impl Fault {
    fn io(error: &std::io::Error, method: &str, path: &str) -> Self {
        let defect = platform_defect(error, method, method, path);
        Fault(first_line(defect["message"].as_str().unwrap_or_default()).to_owned())
    }
}

/// `FileSystem.exists`: only a path that is certainly missing is `false`.
fn exists(path: &str) -> Result<bool, Fault> {
    std::path::Path::new(path)
        .try_exists()
        .map_err(|error| Fault::io(&error, "access", path))
}

fn entry(kind: &str, outcome: &str, reason: &str) -> Value {
    json!({
        "kind": kind,
        "outcome": outcome,
        "reason": reason,
        "path": null,
        "projectPath": null,
        "threadId": null,
        "threadTitle": null,
        "bytes": null,
        "files": null,
    })
}

/// Which session stops can free a deleted thread's worktree. A deletion stays pending until a
/// sweep that started after it finishes.
struct Waits {
    /// A deleted worktree waits for any stop.
    any: bool,
    /// Deleted threads' worktrees kept for another reason; a stop inside one may free it.
    kept: Vec<String>,
    deletions: u64,
    swept_deletions: u64,
}

pub struct Cleanup {
    /// The latest report (`StorageCleanup.reports`), null before the first.
    reports: tokio::sync::watch::Sender<Value>,
    /// One sweep at a time (`makeDrainableWorker`), with the sizes earlier ones measured.
    sweeping: tokio::sync::Mutex<orphans::Sizes>,
    waits: Mutex<Waits>,
}

impl Default for Cleanup {
    fn default() -> Self {
        Self {
            reports: tokio::sync::watch::Sender::new(Value::Null),
            sweeping: tokio::sync::Mutex::default(),
            waits: Mutex::new(Waits {
                any: true,
                kept: Vec::new(),
                deletions: 0,
                swept_deletions: 0,
            }),
        }
    }
}

impl Cleanup {
    fn waits(&self) -> std::sync::MutexGuard<'_, Waits> {
        self.waits.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// `StorageCleanup.reports`: the latest report, then each new one.
pub fn subscribe_reports(state: &SharedState) -> Reply {
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let mut reports = state.host.cleanup.reports.subscribe();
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

/// `StorageCleanup.sweep`.
async fn sweep(state: &SharedState, manual: bool) -> Value {
    let cleanup = &state.host.cleanup;
    let mut sizes = cleanup.sweeping.lock().await;
    let deletions_at_start = cleanup.waits().deletions;
    let started_at = crate::time::now_iso();
    let now = crate::time::parse_iso(&started_at).unwrap_or_default();
    let settings = state.host.settings.get();
    let mut entries: Vec<Value> = Vec::new();
    crate::orchestration::checkpoints::clean_checkpoint_refs(&state.orchestrator.engine).await;
    if let Err(error) = leftovers::retry(&state.config, &mut entries).await {
        eprintln!(
            "storage cleanup could not read leftover git metadata: {}",
            error.0
        );
        let mut failed = entry(
            "worktree",
            "failed",
            &format!(
                "Could not read the record of leftover git metadata: {}",
                error.0
            ),
        );
        failed["path"] = json!(leftovers::record_path(&state.config).to_string_lossy());
        entries.push(failed);
    }
    let input = worktrees::Input {
        state,
        settings: &settings,
        now,
        manual,
    };
    let (any, kept) = match Box::pin(worktrees::clean(input, &mut sizes, &mut entries)).await {
        Ok(waiting) => waiting,
        Err(error) => {
            eprintln!("worktree cleanup failed: {}", error.0);
            entries.push(entry("worktree", "failed", &error.0));
            (true, Vec::new())
        }
    };
    {
        let mut waits = cleanup.waits();
        waits.any = any;
        waits.kept = kept;
        waits.swept_deletions = deletions_at_start;
    }
    files::clean(state, &settings, now, &mut entries).await;

    let count = |outcome: &str| entries.iter().filter(|e| e["outcome"] == outcome).count();
    let counts =
        json!({"removed": count("removed"), "kept": count("kept"), "failed": count("failed")});
    let bytes_freed: u64 = entries
        .iter()
        .filter(|entry| entry["outcome"] != "kept")
        .filter_map(|entry| entry["bytes"].as_u64())
        .sum();
    entries.sort_by_key(|entry| match entry["outcome"].as_str() {
        Some("failed") => 0,
        Some("removed") => 1,
        _ if entry["kind"] == "worktree" && entry["threadId"].is_null() => 2,
        _ => 3,
    });
    let omitted = entries.len().saturating_sub(REPORT_ENTRY_LIMIT);
    entries.truncate(REPORT_ENTRY_LIMIT);
    let report = json!({
        "trigger": if manual { "manual" } else { "automatic" },
        "startedAt": started_at,
        "finishedAt": crate::time::now_iso(),
        "entries": entries,
        "counts": counts,
        "bytesFreed": bytes_freed,
        "omittedCount": omitted,
    });
    cleanup.reports.send_replace(report.clone());
    report
}

/// `StorageCleanup.runNow`. The sweep finishes even when the client that asked goes away.
pub async fn run_now(state: &SharedState) -> Value {
    let state = state.clone();
    tokio::spawn(async move { sweep(&state, true).await })
        .await
        .expect("storage cleanup panicked")
}

/// Whether a session's stop can free a deleted thread's worktree.
async fn stop_matters(state: &SharedState, session: &Value) -> bool {
    let status = session["status"].as_str();
    if !matches!(status, Some("stopped" | "error")) {
        return false;
    }
    let concerns = {
        let waits = state.host.cleanup.waits();
        waits.any
            || waits.deletions != waits.swept_deletions
            || session["cwd"].as_str().is_some_and(|cwd| {
                let cwd = crate::workspace::paths::resolve(&[cwd]);
                waits
                    .kept
                    .iter()
                    .any(|kept| *kept == cwd || inspect::inside(kept, &cwd))
            })
    };
    concerns
        && rules::any_policy(&state.host.settings.get(), |rules| rules.on_delete)
        && !(status == Some("error")
            && state
                .orchestrator
                .providers
                .is_live(session["id"].as_str().unwrap_or_default())
                .await)
}

/// Waits a moment for the work a deletion queues. A sweep ahead of it keeps the worktree and,
/// with no session left to stop, looks again only an hour later.
async fn deletions_finished(state: &SharedState) {
    for _ in 0..40 {
        let pending = state
            .read(|connection| {
                connection.query_row(
                    "SELECT EXISTS (
                       SELECT 1 FROM orchestration_v2_effect_outbox AS effect
                       JOIN orchestration_v2_projection_threads AS thread USING (thread_id)
                       WHERE effect.status NOT IN ('succeeded', 'cancelled', 'failed')
                         AND thread.deleted_at IS NOT NULL)",
                    [],
                    |row| row.get::<_, bool>(0),
                )
            })
            .await;
        if !matches!(pending, Ok(true)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// `StorageCleanup.start`. Requests made while a sweep runs coalesce into one more.
pub fn start(state: &SharedState) {
    use tokio::sync::broadcast::error::RecvError;

    let requested = Arc::new(tokio::sync::Notify::new());
    let hourly = requested.clone();
    tokio::spawn(async move {
        loop {
            hourly.notify_one();
            tokio::time::sleep(Duration::from_secs(60 * 60)).await;
        }
    });

    let mut changes = state.host.settings.subscribe();
    let mut last = rules::cleanup_settings(&state.host.settings.get());
    let changed = requested.clone();
    let watching = state.clone();
    tokio::spawn(async move {
        loop {
            let settings = match changes.recv().await {
                Ok(settings) => settings,
                Err(RecvError::Lagged(_)) => watching.host.settings.get(),
                Err(RecvError::Closed) => return,
            };
            let next = rules::cleanup_settings(&settings);
            if next != last {
                last = next;
                changed.notify_one();
            }
        }
    });

    let mut published = state.orchestrator.engine.subscribe();
    let events = requested.clone();
    let watching = state.clone();
    tokio::spawn(async move {
        loop {
            match published.recv().await {
                Ok(batch) => {
                    let Published::Thread { events: stored, .. } = &*batch else {
                        continue;
                    };
                    for event in stored.iter().map(|stored| &stored.event) {
                        let matters = match event.kind {
                            "thread.deleted" => {
                                watching.host.cleanup.waits().deletions += 1;
                                true
                            }
                            "provider-session.updated" => {
                                stop_matters(&watching, &event.payload).await
                            }
                            _ => false,
                        };
                        if matters {
                            events.notify_one();
                        }
                    }
                }
                Err(RecvError::Lagged(_)) => {
                    watching.host.cleanup.waits().deletions += 1;
                    events.notify_one();
                }
                Err(RecvError::Closed) => return,
            }
        }
    });

    let state = state.clone();
    tokio::spawn(async move {
        loop {
            requested.notified().await;
            deletions_finished(&state).await;
            sweep(&state, false).await;
        }
    });
}
