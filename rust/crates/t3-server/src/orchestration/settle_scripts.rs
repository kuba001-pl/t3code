//! The scripts a project runs when a thread settles (`PendingSettleScripts` and
//! `ThreadSettlementService.runSettleScript`). The settlement's own write queues the script in
//! `pending_settle_scripts`, and the row stays until the command reaches a shell, so a stop in
//! between runs it on the next start. Storage cleanup keeps a worktree while its script is queued
//! or running.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension as _, params};
use serde_json::Value;

use super::mutations::load_thread;
use super::setup_script;
use crate::SharedState;

/// A script that never finishes keeps running but stops holding back later settlements.
const SLOT_TIMEOUT: Duration = Duration::from_secs(5 * 60);

#[derive(Default)]
pub struct SettleScripts {
    /// Threads whose script waits for the slot or runs, counted: a thread can settle again.
    tracked: Mutex<HashMap<String, usize>>,
    /// The settlement (`settledAt`) each thread's script last ran for.
    ran_for: Mutex<HashMap<String, String>>,
    /// Scripts run one at a time: one may clean up across the repository.
    slot: tokio::sync::Mutex<()>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Tracked<'a>(&'a SettleScripts, &'a str);

impl Drop for Tracked<'_> {
    fn drop(&mut self) {
        let mut tracked = lock(&self.0.tracked);
        if let Some(count) = tracked.get_mut(self.1) {
            *count -= 1;
            if *count == 0 {
                tracked.remove(self.1);
            }
        }
    }
}

impl SettleScripts {
    fn track<'a>(&'a self, thread_id: &'a str) -> Tracked<'a> {
        *lock(&self.tracked).entry(thread_id.to_owned()).or_default() += 1;
        Tracked(self, thread_id)
    }

    fn has_run(&self, thread_id: &str, settled_at: &str) -> bool {
        lock(&self.ran_for).get(thread_id).map(String::as_str) == Some(settled_at)
    }
}

/// Queues the script with the settlement, inside its transaction and before the thread's row is
/// written. A settlement emitted again keeps its `settledAt` and is skipped.
pub fn queue_with_settlement(connection: &Connection, thread: &Value) -> rusqlite::Result<()> {
    let (Some(id), Some(settled_at)) = (thread["id"].as_str(), thread["settledAt"].as_str()) else {
        return Ok(());
    };
    if thread["settledOverride"] != "settled" || !thread["worktreePath"].is_string() {
        return Ok(());
    }
    connection.execute(
        "INSERT INTO pending_settle_scripts (thread_id, settled_at)
         SELECT ?1, ?2 WHERE NOT EXISTS (
           SELECT 1 FROM orchestration_v2_projection_threads
           WHERE thread_id = ?1 AND json_extract(payload_json, '$.settledAt') = ?2)
         ON CONFLICT (thread_id) DO UPDATE SET settled_at = excluded.settled_at",
        params![id, settled_at],
    )?;
    Ok(())
}

/// The threads whose settle script is queued or running.
pub async fn pending(state: &SharedState) -> rusqlite::Result<HashSet<String>> {
    let mut threads: HashSet<String> = state
        .read(|connection| {
            connection
                .prepare("SELECT thread_id FROM pending_settle_scripts")?
                .query_map([], |row| row.get(0))?
                .collect()
        })
        .await?;
    threads.extend(lock(&state.settle_scripts.tracked).keys().cloned());
    Ok(threads)
}

/// Clears the queued script once it started or has nothing left to run. A later settlement of the
/// thread stays queued.
async fn dequeue(state: &SharedState, thread_id: &str, settled_at: &str) {
    let (thread_id, settled_at) = (thread_id.to_owned(), settled_at.to_owned());
    let deleted = state
        .write(move |connection| {
            connection.execute(
                "DELETE FROM pending_settle_scripts WHERE thread_id = ?1 AND settled_at = ?2",
                [thread_id, settled_at],
            )
        })
        .await;
    if let Err(error) = deleted {
        eprintln!("settle script: could not clear the queue: {error}");
    }
}

/// Every script still queued: what an earlier stop, or a missed event, left behind.
pub async fn run_queued(state: &SharedState) {
    let queued = state
        .read(|connection| {
            connection
                .prepare(
                    "SELECT thread_id, settled_at FROM pending_settle_scripts ORDER BY settled_at",
                )?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<(String, String)>>>()
        })
        .await;
    match queued {
        Ok(queued) => {
            for (thread_id, settled_at) in queued {
                spawn(state, thread_id, settled_at);
            }
        }
        Err(error) => eprintln!("reading unstarted settle scripts failed: {error}"),
    }
}

/// `cleanUpSettledThread`: closes the settled thread's terminals, then runs its script.
pub async fn clean_up(state: &SharedState, thread_id: &str) {
    let thread = match thread(state, thread_id).await {
        Ok(thread) => thread,
        Err(error) => {
            eprintln!("cleaning up a settled thread failed: {thread_id}: {error}");
            return;
        }
    };
    if !is_settled(&thread) {
        return;
    }
    let settled_at = thread["settledAt"]
        .as_str()
        .filter(|_| thread["worktreePath"].is_string())
        .filter(|at| !state.settle_scripts.has_run(thread_id, at))
        .map(str::to_owned);
    if let Some(settled_at) = settled_at.clone() {
        let id = thread_id.to_owned();
        let queued = state
            .write(move |connection| {
                connection.execute(
                    "INSERT INTO pending_settle_scripts (thread_id, settled_at) VALUES (?1, ?2)
                     ON CONFLICT (thread_id) DO UPDATE SET settled_at = excluded.settled_at",
                    [id, settled_at],
                )
            })
            .await;
        if let Err(error) = queued {
            eprintln!("settle script: could not queue it: {error}");
        }
    }
    crate::terminal::manager::get()
        .close_on_settle(thread_id)
        .await;
    if let Some(settled_at) = settled_at {
        spawn(state, thread_id.to_owned(), settled_at);
    }
}

fn spawn(state: &SharedState, thread_id: String, settled_at: String) {
    let state = state.clone();
    tokio::spawn(async move {
        let _tracked = state.settle_scripts.track(&thread_id);
        let _slot = state.settle_scripts.slot.lock().await;
        match run(&state, &thread_id).await {
            Ok(Outcome::Started) => {}
            Ok(Outcome::NothingToRun) => dequeue(&state, &thread_id, &settled_at).await,
            // It would fail again on every start.
            Err(error) => {
                eprintln!("running a settle script failed: {thread_id}: {error}");
                dequeue(&state, &thread_id, &settled_at).await;
            }
        }
    });
}

async fn thread(state: &SharedState, thread_id: &str) -> Result<Value, String> {
    let id = thread_id.to_owned();
    state
        .read(move |connection| Ok(load_thread(connection, &id).map_err(|refusal| refusal.0)))
        .await
        .map_err(|error| error.to_string())?
}

fn is_settled(thread: &Value) -> bool {
    thread["deletedAt"].is_null() && thread["settledOverride"] == "settled"
}

struct Project {
    root: String,
    script: Option<Value>,
}

async fn project(state: &SharedState, project_id: &str) -> Result<Option<Project>, String> {
    let id = project_id.to_owned();
    let row: Option<(String, String)> = state
        .read(move |connection| {
            connection
                .query_row(
                    "SELECT workspace_root, scripts_json FROM projection_projects
                     WHERE project_id = ?1 AND deleted_at IS NULL",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
        })
        .await
        .map_err(|error| error.to_string())?;
    let Some((root, scripts)) = row else {
        return Ok(None);
    };
    let scripts = serde_json::from_str(&scripts).map_err(|error| error.to_string())?;
    let scripts = setup_script::resolve_scripts(&state.host.settings.get(), project_id, &scripts);
    Ok(Some(Project {
        root,
        script: setup_script::settle_script(&scripts),
    }))
}

enum Outcome {
    /// A run has started for this settlement; it takes its own row off the queue.
    Started,
    NothingToRun,
}

/// `runSettleScript`, with the slot held: the thread may have re-engaged, moved or gone while its
/// script was queued.
async fn run(state: &SharedState, thread_id: &str) -> Result<Outcome, String> {
    let queued = thread(state, thread_id).await?;
    let Some(worktree) = queued["worktreePath"]
        .as_str()
        .filter(|_| is_settled(&queued))
    else {
        return Ok(Outcome::NothingToRun);
    };
    let project_id = queued["projectId"].as_str().unwrap_or_default();
    if !tokio::fs::try_exists(worktree)
        .await
        .map_err(|error| error.to_string())?
    {
        // A script that tears something down would otherwise be skipped with no trace.
        if project(state, project_id)
            .await?
            .is_some_and(|project| project.script.is_some())
        {
            eprintln!(
                "settle script skipped: the thread's worktree no longer exists: {thread_id} {worktree}"
            );
        }
        return Ok(Outcome::NothingToRun);
    }
    let thread = thread(state, thread_id).await?;
    if !is_settled(&thread) || thread["worktreePath"] != queued["worktreePath"] {
        return Ok(Outcome::NothingToRun);
    }
    let Some(settled_at) = thread["settledAt"].as_str() else {
        return Ok(Outcome::NothingToRun);
    };
    if state.settle_scripts.has_run(thread_id, settled_at) {
        return Ok(Outcome::Started);
    }
    // The parent's worktree belongs to the parent, so threads that share it run nothing there.
    if let Some(parent) = thread["lineage"]["parentThreadId"].as_str() {
        let parent = parent.to_owned();
        let shared: Option<Option<String>> = state
            .read(move |connection| {
                connection
                    .query_row(
                        "SELECT json_extract(payload_json, '$.worktreePath')
                         FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
                        [parent],
                        |row| row.get(0),
                    )
                    .optional()
            })
            .await
            .map_err(|error| error.to_string())?;
        if shared.flatten().as_deref() == Some(worktree) {
            return Ok(Outcome::NothingToRun);
        }
    }
    let mut started = start(state, &thread, thread_id, worktree).await?;
    lock(&state.settle_scripts.ran_for).insert(thread_id.to_owned(), settled_at.to_owned());
    let Some(started) = &mut started else {
        dequeue(state, thread_id, settled_at).await;
        return Ok(Outcome::Started);
    };
    let written = started.command_written();
    let (watched, id, settled_at) = (state.clone(), thread_id.to_owned(), settled_at.to_owned());
    tokio::spawn(async move {
        if written.await {
            dequeue(&watched, &id, &settled_at).await;
        } else if watched.settle_scripts.has_run(&id, &settled_at) {
            // Still queued: the settlement emitted again, or a restart, tries once more.
            lock(&watched.settle_scripts.ran_for).remove(&id);
        }
    });
    if tokio::time::timeout(SLOT_TIMEOUT, started.exit_code())
        .await
        .is_err()
    {
        eprintln!(
            "settle script still running; starting the next one: {thread_id} {}",
            started.terminal_id
        );
    }
    Ok(Outcome::Started)
}

/// Starts the project's script, unless it has none or a link below full access made the thread.
async fn start(
    state: &SharedState,
    thread: &Value,
    thread_id: &str,
    worktree: &str,
) -> Result<Option<setup_script::Started>, String> {
    let id = thread_id.to_owned();
    let fenced = state
        .read(move |connection| setup_script::started_by_fenced_link(connection, &id))
        .await
        .map_err(|error| error.to_string())?;
    if fenced {
        return Ok(None);
    }
    let project_id = thread["projectId"].as_str().unwrap_or_default();
    let project = project(state, project_id)
        .await?
        .ok_or_else(|| format!("project {project_id} was not found"))?;
    let Some(script) = project.script else {
        return Ok(None);
    };
    setup_script::start_settle(thread_id, &project.root, worktree, &script)
        .await
        .map(Some)
}
