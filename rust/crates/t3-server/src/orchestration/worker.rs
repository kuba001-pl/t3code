//! The effect worker (`apps/server/src/orchestration-v2/EffectWorker.ts`, `EffectOutbox.ts`):
//! claims outbox rows one thread lane at a time, runs them, and records the outcome.

use std::sync::Arc;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use super::engine::OwnedCommand;
use super::runtime::Orchestrator;
use super::sink::Event;
use super::{ids, parse_payload, str_field};
use crate::time::now_iso;
use crate::workspace::worktree_restore;

/// Effects tied to a live provider process; after a restart they are retired, not replayed.
const PROCESS_BOUND: &[&str] = &[
    "provider-session.apply-model-selection",
    "provider-session.apply-thread-title",
    "provider-turn.start",
    "provider-turn.interrupt",
    "provider-turn.steer",
    "provider-turn.restart",
    "runtime-request.respond",
];

/// `EffectWorker.layerWithOptions`: a failed effect runs at most this many times.
const DELEGATED_TASKS_STOP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ATTEMPTS: i64 = 5;

struct Claimed {
    effect_id: String,
    command_id: String,
    thread_id: String,
    effect_type: String,
    payload: Value,
    /// This run's attempt, counting it (`attempt_count` after the claim).
    attempt_count: i64,
}

/// `claimableCandidatePredicate`: a pending row whose thread runs nothing and has no older
/// pending row ahead of it. Title generation keeps its own lane; a conversation-only rewind
/// passes a running capture, and an interrupt passes a running steer.
const CLAIMABLE: &str = "candidate.status = 'pending'
    AND NOT EXISTS (
      SELECT 1 FROM orchestration_v2_effect_outbox AS active
      WHERE active.thread_id = candidate.thread_id
        AND (active.status = 'running'
          OR (active.status = 'pending' AND active.rowid < candidate.rowid))
        AND ((candidate.effect_type = 'thread-title.generate'
              AND active.effect_type = 'thread-title.generate')
          OR (candidate.effect_type != 'thread-title.generate'
              AND active.effect_type != 'thread-title.generate'))
        AND NOT (candidate.effect_type = 'provider-thread.rollback'
          AND COALESCE(json_extract(candidate.payload_json, '$.restoreFiles'), 1) = 0
          AND active.effect_type = 'checkpoint.capture')
        AND NOT (candidate.effect_type = 'provider-turn.interrupt'
          AND active.effect_type = 'provider-turn.steer'))";

/// Claims the next runnable effect. A thread's effects run one at a time, oldest first.
fn claim(connection: &Connection, owner: &str) -> rusqlite::Result<Option<Claimed>> {
    let now = now_iso();
    connection
        .query_row(
            &format!(
                "UPDATE orchestration_v2_effect_outbox
                 SET status = 'running', attempt_count = attempt_count + 1, lease_owner = ?1,
                   updated_at = ?2, last_error = NULL
                 WHERE effect_id = (
                   SELECT candidate.effect_id FROM orchestration_v2_effect_outbox AS candidate
                   WHERE candidate.available_at <= ?2 AND {CLAIMABLE}
                   ORDER BY candidate.available_at, candidate.created_at, candidate.effect_id
                   LIMIT 1)
                 RETURNING effect_id, command_id, thread_id, effect_type, payload_json,
                   attempt_count"
            ),
            params![owner, now],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            },
        )
        .optional()?
        .map(
            |(effect_id, command_id, thread_id, effect_type, payload, attempt_count)| {
                Ok(Claimed {
                    effect_id,
                    command_id,
                    thread_id,
                    effect_type,
                    payload: parse_payload(&payload)?,
                    attempt_count,
                })
            },
        )
        .transpose()
}

/// `EffectOutbox.nextClaimableAt`: when the earliest claimable row comes due.
fn next_claimable_at(connection: &Connection) -> rusqlite::Result<Option<String>> {
    connection.query_row(
        &format!(
            "SELECT MIN(candidate.available_at) FROM orchestration_v2_effect_outbox AS candidate
             WHERE {CLAIMABLE}"
        ),
        [],
        |row| row.get(0),
    )
}

/// How a finished execution settles its row.
#[derive(Debug, PartialEq, Eq)]
enum Settlement {
    Succeeded,
    Failed(String),
    /// Back to pending, claimable again after the delay (`EffectOutbox.retry`).
    Retry {
        error: String,
        delay_ms: i64,
    },
}

/// `isNonRetryableProviderTurnControlFailure`: an interrupt of a turn that already ended.
fn non_retryable(effect_type: &str, error: &str) -> bool {
    if effect_type != "provider-turn.interrupt" {
        return false;
    }
    let error = error.to_lowercase();
    [
        "is not active",
        "hard teardown is already in progress",
        "treating as already interrupted",
        "treating as already stopped",
    ]
    .iter()
    .any(|needle| error.contains(needle))
}

/// `EffectWorker.runOnce`'s outcome policy: up to [`MAX_ATTEMPTS`] runs, 100 ms doubling to at
/// most 30 s between them.
fn settlement(effect_type: &str, attempt_count: i64, result: Result<(), String>) -> Settlement {
    match result {
        Ok(()) => Settlement::Succeeded,
        Err(error) if non_retryable(effect_type, &error) => Settlement::Succeeded,
        Err(error) if attempt_count >= MAX_ATTEMPTS => Settlement::Failed(error),
        Err(error) => Settlement::Retry {
            error,
            delay_ms: (100_i64 << (attempt_count - 1).clamp(0, 20)).min(30_000),
        },
    }
}

fn settle(connection: &Connection, effect_id: &str, outcome: &Settlement) -> rusqlite::Result<()> {
    let now = now_iso();
    match outcome {
        Settlement::Retry { error, delay_ms } => {
            let available_at = crate::time::format_iso(crate::time::now_ms() + delay_ms);
            connection.execute(
                "UPDATE orchestration_v2_effect_outbox
                 SET status = 'pending', available_at = ?2, lease_owner = NULL, updated_at = ?3,
                   last_error = ?4
                 WHERE effect_id = ?1 AND status = 'running'",
                params![effect_id, available_at, now, error],
            )?;
        }
        Settlement::Succeeded | Settlement::Failed(_) => {
            let (status, error) = match outcome {
                Settlement::Failed(error) => ("failed", Some(error.as_str())),
                _ => ("succeeded", None),
            };
            connection.execute(
                "UPDATE orchestration_v2_effect_outbox
                 SET status = ?2, updated_at = ?3, completed_at = ?3, lease_owner = NULL,
                   last_error = ?4
                 WHERE effect_id = ?1 AND status = 'running'",
                params![effect_id, status, now, error],
            )?;
        }
    }
    Ok(())
}

/// `reconcileAfterProcessLoss`: effects bound to the old process are retired; replay-safe ones
/// that were mid-run go back to pending.
pub fn recover(connection: &Connection) -> rusqlite::Result<()> {
    let now = now_iso();
    let bound = PROCESS_BOUND
        .iter()
        .map(|t| format!("'{t}'"))
        .collect::<Vec<_>>()
        .join(", ");
    connection.execute(
        &format!(
            "UPDATE orchestration_v2_effect_outbox
             SET status = 'cancelled', updated_at = ?1, completed_at = ?1, lease_owner = NULL,
               lease_expires_at = NULL, last_error = 'Cancelled because the server process ended before the effect completed.'
             WHERE status IN ('pending', 'running') AND effect_type IN ({bound})"
        ),
        [&now],
    )?;
    connection.execute(
        "UPDATE orchestration_v2_effect_outbox
         SET status = 'pending', available_at = ?1, updated_at = ?1, lease_owner = NULL,
           lease_expires_at = NULL, last_error = 'Requeued after the previous server process ended.'
         WHERE status = 'running'",
        [&now],
    )?;
    Ok(())
}

/// `ProviderSessionManager.shutdown`: each live session's release records it stopped for every
/// thread attached to it (`writeReleasedSessionEvents`, reason `server_shutdown`), from the
/// session as the process held it (its last recorded state), then cancels the approvals it was
/// waiting on (`writeReleasedRuntimeRequestEvents`; questions stay for the reconcile).
/// `live` are the sessions still registered: one whose last failure left its process up is stopped
/// like the others.
pub fn shutdown_session_events(
    connection: &Connection,
    live: &[String],
) -> rusqlite::Result<Vec<Event>> {
    release_session_events(connection, None, live, Release::ServerShutdown)
}

/// The release records of the given live sessions (`releaseEntry`, reason `manual_shutdown`):
/// stopped on every attached thread, and every request they were waiting on cancelled.
pub fn manual_release_events(
    connection: &Connection,
    session_ids: &[String],
) -> rusqlite::Result<Vec<Event>> {
    release_session_events(connection, Some(session_ids), &[], Release::Closed)
}

fn released_work_events(
    connection: &Connection,
    thread_id: String,
    session_id: &str,
    now: &str,
) -> rusqlite::Result<Vec<Event>> {
    use super::lost_runtime::{released, released_events};
    let failed =
        |refusal: super::engine::Refusal| rusqlite::Error::ToSqlConversionFailure(refusal.0.into());
    let mut events = Vec::new();
    for thread in released(connection, &[thread_id], session_id, false).map_err(failed)? {
        events.extend(released_events(connection, &thread, now).map_err(failed)?.0);
    }
    Ok(events)
}

fn release_session_events(
    connection: &Connection,
    only: Option<&[String]>,
    live: &[String],
    release: Release,
) -> rusqlite::Result<Vec<Event>> {
    let now = now_iso();
    let mut statement = connection.prepare(
        "SELECT s.provider_session_id, s.payload_json, COALESCE(b.thread_id, s.thread_id), s.status,
           b.thread_id IS NULL
         FROM orchestration_v2_projection_provider_sessions s
         LEFT JOIN orchestration_v2_projection_provider_session_bindings b
           ON b.provider_session_id = s.provider_session_id
         WHERE s.status IN ('starting', 'ready', 'running', 'error')
         ORDER BY s.provider_session_id, b.rowid",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, String>(3)? == "error",
            row.get::<_, bool>(4)?,
        ))
    })?;
    let mut events = Vec::new();
    for row in rows {
        let (session_id, projected, thread, failed, detached) = row?;
        let Some(thread) = thread else { continue };
        // The reconcile that follows a shutdown stops a session no thread is attached to.
        if detached && release == Release::ServerShutdown {
            continue;
        }
        if (only.is_some() || failed) && !only.unwrap_or(live).contains(&session_id) {
            continue;
        }
        let recorded: Option<String> = connection
            .query_row(
                "SELECT payload_json FROM orchestration_events
                 WHERE aggregate_kind = 'thread' AND stream_id = ?1
                   AND event_type IN ('provider-session.attached', 'provider-session.updated')
                   AND json_extract(payload_json, '$.id') = ?2
                 ORDER BY sequence DESC LIMIT 1",
                params![thread, session_id],
                |row| row.get(0),
            )
            .optional()?;
        let mut session = parse_payload(recorded.as_deref().unwrap_or(&projected))?;
        session["status"] = json!("stopped");
        if session.get("extensionStatuses").is_some() {
            session["extensionStatuses"] = json!([]);
        }
        session["updatedAt"] = json!(now);
        session["lastError"] = Value::Null;
        if let Some(fields) = session.as_object_mut() {
            fields.remove("startupPhase");
            fields.remove("startupPhaseThreadId");
        }
        let driver = str_field(&session, "driver").map(str::to_owned);
        let instance = str_field(&session, "providerInstanceId").map(str::to_owned);
        events.push(
            Event::new(&thread, "provider-session.updated", &now, session)
                .driver(driver.as_deref())
                .instance(instance.as_deref()),
        );
        events.extend(released_request_events(
            connection,
            &thread,
            &session_id,
            driver.as_deref(),
            &now,
            release,
        )?);
        if only.is_some() {
            events.extend(released_work_events(connection, thread, &session_id, &now)?);
        }
    }
    Ok(events)
}

/// Why a session went away, as `writeReleasedRuntimeRequestEvents` tells them apart.
#[derive(Clone, Copy, PartialEq)]
pub enum Release {
    ServerShutdown,
    Closed,
    Failed,
}

/// `writeReleasedRuntimeRequestEvents`: the session's pending live requests end with their nodes
/// and cards. A server shutdown leaves questions to the reconcile.
pub fn released_request_events(
    connection: &Connection,
    thread: &str,
    session_id: &str,
    driver: Option<&str>,
    now: &str,
    release: Release,
) -> rusqlite::Result<Vec<Event>> {
    let (status, row_status, how) = match release {
        Release::Failed => ("expired", "failed", "failed"),
        Release::ServerShutdown | Release::Closed => ("cancelled", "cancelled", "was closed"),
    };
    let reason = format!("Provider session {how} before this runtime request was resolved.");
    let include_questions = release != Release::ServerShutdown;
    let mut statement = connection.prepare(
        "SELECT payload_json FROM orchestration_v2_projection_runtime_requests
         WHERE thread_id = ?1 AND status = 'pending' AND (?3 OR kind != 'user_input')
           AND json_extract(payload_json, '$.responseCapability.type') = 'live'
           AND json_extract(payload_json, '$.responseCapability.providerSessionId') = ?2
         ORDER BY created_at, rowid",
    )?;
    let requests: Vec<String> = statement
        .query_map(params![thread, session_id, include_questions], |row| {
            row.get(0)
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut events = Vec::new();
    for request in requests {
        let mut request = parse_payload(&request)?;
        let request_id = str_field(&request, "id").unwrap_or_default().to_owned();
        let node_id = str_field(&request, "nodeId").unwrap_or_default().to_owned();
        request["status"] = json!(status);
        request["responseCapability"] = json!({"type": "not_resumable", "reason": reason});
        request["resolvedAt"] = json!(now);
        events.push(
            Event::new(thread, "runtime-request.updated", now, request)
                .node(Some(&node_id))
                .driver(driver),
        );
        let node = super::sink::read_payload(
            connection,
            "orchestration_v2_projection_nodes",
            "node_id",
            &node_id,
        )?;
        if let Some(mut node) = node {
            let run = str_field(&node, "runId").map(str::to_owned);
            node["status"] = json!(row_status);
            node["completedAt"] = json!(now);
            events.push(
                Event::new(thread, "node.updated", now, node)
                    .run(run.as_deref())
                    .node(Some(&node_id))
                    .driver(driver),
            );
        }
        let item: Option<String> = connection
            .query_row(
                "SELECT payload_json FROM orchestration_v2_projection_turn_items
                 WHERE thread_id = ?1 AND type IN ('approval_request', 'user_input_request')
                   AND json_extract(payload_json, '$.requestId') = ?2
                 LIMIT 1",
                params![thread, request_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(item) = item {
            let mut item = parse_payload(&item)?;
            let run = str_field(&item, "runId").map(str::to_owned);
            let node = str_field(&item, "nodeId").map(str::to_owned);
            item["status"] = json!(row_status);
            item["completedAt"] = json!(now);
            item["updatedAt"] = json!(now);
            events.push(
                Event::new(thread, "turn-item.updated", now, item)
                    .run(run.as_deref())
                    .node(node.as_deref())
                    .driver(driver),
            );
        }
    }
    Ok(events)
}

pub async fn run(orchestrator: Arc<Orchestrator>) {
    let owner = format!("rust-worker:{}", ids::uuid());
    loop {
        loop {
            if orchestrator
                .engine
                .stopping
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return;
            }
            let owner = owner.clone();
            let claimed = orchestrator
                .engine
                .write_raw(move |connection| Ok((claim(connection, &owner)?, None)))
                .await;
            match claimed {
                Ok(Some(effect)) => {
                    let orchestrator = orchestrator.clone();
                    tokio::spawn(async move { execute(orchestrator, effect).await });
                }
                Ok(None) => break,
                Err(error) => {
                    eprintln!("effect worker: claim failed: {error}");
                    break;
                }
            }
        }
        // A retry's backoff is persisted as `available_at`: wake when the next row comes due.
        let next = orchestrator
            .engine
            .read(next_claimable_at)
            .await
            .ok()
            .flatten()
            .and_then(|at| crate::time::parse_iso(&at));
        let wait_ms = next.map_or(1_000, |at| (at - crate::time::now_ms()).clamp(25, 1_000));
        let _ = tokio::time::timeout(
            Duration::from_millis(wait_ms.unsigned_abs()),
            orchestrator.engine.work.notified(),
        )
        .await;
    }
}

const MISSING_WORKSPACE_MESSAGE_PREFIX: &str =
    "This thread's workspace folder no longer exists or is not a directory: ";

/// Why a start ended before its turn ran.
/// A run prepared before the managed policy arrived does not start on a provider it blocks.
async fn refuse_disallowed(orchestrator: &Orchestrator, run_id: &str) -> Result<(), StartError> {
    if !crate::host::managed_policy::has_driver_allow_list() {
        return Ok(());
    }
    let id = run_id.to_owned();
    let run = orchestrator
        .engine
        .read(move |connection| {
            super::sink::read_payload(
                connection,
                "orchestration_v2_projection_runs",
                "run_id",
                &id,
            )
        })
        .await
        .map_err(|error| StartError::Provider(error.into()))?
        .unwrap_or_default();
    let instance = str_field(&run, "providerInstanceId").unwrap_or_default();
    super::provider_gate::adapter(&orchestrator.settings(), instance)
        .map(drop)
        .map_err(|refusal| StartError::Provider(crate::provider::ProviderError::Failed(refusal.0)))
}

enum StartError {
    Workspace(worktree_restore::StartFailure),
    Provider(crate::provider::ProviderError),
}

impl From<worktree_restore::StartFailure> for StartError {
    fn from(failure: worktree_restore::StartFailure) -> Self {
        Self::Workspace(failure)
    }
}

/// `ProviderTurnStartService.start` with `willRetry`: a start that failed before anything
/// reached the provider is left starting for the next attempt; any other failure, and the last
/// attempt's, settles the run as failed and the effect as done.
async fn start_run(
    orchestrator: &Arc<Orchestrator>,
    thread_id: &str,
    run_id: &str,
    will_retry: bool,
) -> Result<(), String> {
    // No thread lock: Stop, rename and delete must not wait for a provider that opens slowly.
    let starts = &orchestrator.providers.starts;
    let updates = orchestrator.engine.subscribe();
    starts.begin(run_id);
    let started = tokio::select! {
        biased;
        () = abandoned(updates, starts, thread_id, run_id) => {
            Err(StartError::Provider(crate::provider::ProviderError::StartCancelled))
        }
        result = async {
            let _lease = worktree_restore::prepare_turn(&orchestrator.engine, thread_id).await?;
            worktree_restore::check_workspace(&orchestrator.engine, thread_id).await?;
            refuse_disallowed(orchestrator, run_id).await?;
            orchestrator
                .providers
                .start_turn(run_id, will_retry)
                .await
                .map_err(StartError::Provider)
        } => result,
    };
    starts.end(run_id);
    let error = match started {
        Ok(()) | Err(StartError::Provider(crate::provider::ProviderError::StartCancelled)) => {
            return Ok(());
        }
        // Stop or delete already settled what this start was for.
        Err(_) if crate::provider::run_settled(&orchestrator.engine, run_id).await => return Ok(()),
        Err(error) => error,
    };
    // Failures no other attempt gets past.
    let mut is_final = false;
    let (message, failure) = match error {
        StartError::Workspace(worktree_restore::StartFailure::Setup(message)) => {
            fail_run(
                orchestrator,
                thread_id,
                run_id,
                &message,
                StartFailure::Setup,
            )
            .await;
            return Ok(());
        }
        StartError::Workspace(worktree_restore::StartFailure::Missing(path)) => {
            let message = format!("{MISSING_WORKSPACE_MESSAGE_PREFIX}{path}");
            let failure = StartFailure::SessionWorkspaceMissing;
            fail_run(orchestrator, thread_id, run_id, &message, failure).await;
            return Ok(());
        }
        // A folder still missing gets the same recovery as one the provider finds missing.
        StartError::Workspace(worktree_restore::StartFailure::Recreate { message, missing }) => {
            match missing.filter(|_| !will_retry) {
                Some(path) => (
                    format!("{MISSING_WORKSPACE_MESSAGE_PREFIX}{path}"),
                    StartFailure::WorkspaceMissing,
                ),
                None => (message, StartFailure::Recreate),
            }
        }
        StartError::Provider(error) => (
            error.to_string(),
            match error {
                crate::provider::ProviderError::SessionOpen(_) => StartFailure::SessionOpen,
                crate::provider::ProviderError::SignInRequired(_) => {
                    is_final = true;
                    StartFailure::SessionOpen
                }
                crate::provider::ProviderError::ThreadLoad(_) => StartFailure::ThreadLoad,
                crate::provider::ProviderError::TurnRecovery(_) => StartFailure::TurnRecovery,
                crate::provider::ProviderError::ResumeUnsupported => {
                    is_final = true;
                    StartFailure::ResumeUnsupported
                }
                _ => StartFailure::Other,
            },
        ),
    };
    let owned_run = run_id.to_owned();
    let untouched = orchestrator
        .engine
        .read(move |connection| start_untouched(connection, &owned_run))
        .await
        .unwrap_or(false);
    if will_retry && untouched && !is_final {
        return Err(message);
    }
    eprintln!("provider turn start failed for run {run_id}: {message}");
    fail_run(orchestrator, thread_id, run_id, &message, failure).await;
    if failure == StartFailure::ThreadLoad {
        orchestrator.providers.release_failed_start(thread_id).await;
    }
    Ok(())
}

/// Resolves once a command settled the run or deleted its thread while the start can still be
/// undone (Node cancels the start's effect in that command's commit).
async fn abandoned(
    mut updates: tokio::sync::broadcast::Receiver<Arc<super::engine::Published>>,
    starts: &crate::provider::start_cancel::Starts,
    thread_id: &str,
    run_id: &str,
) {
    use tokio::sync::broadcast::error::RecvError;
    loop {
        let ends = match updates.recv().await {
            Ok(published) => match &*published {
                super::engine::Published::Thread { events, .. } => events.iter().any(|stored| {
                    let event = &stored.event;
                    (event.kind == "run.updated"
                        && event.payload["id"] == run_id
                        && matches!(
                            str_field(&event.payload, "status"),
                            Some("interrupted" | "cancelled")
                        ))
                        || (event.kind == "thread.deleted" && event.thread_id == thread_id)
                }),
                super::engine::Published::Project { .. } => false,
            },
            Err(RecvError::Lagged(_)) => false,
            Err(RecvError::Closed) => return std::future::pending().await,
        };
        if ends && starts.cancel(run_id) {
            return;
        }
    }
}

/// The run is still starting and no provider turn exists for its attempt: the outcome is known.
fn start_untouched(connection: &Connection, run_id: &str) -> rusqlite::Result<bool> {
    connection
        .query_row(
            "SELECT r.status = 'starting' AND NOT EXISTS (
               SELECT 1 FROM orchestration_v2_projection_provider_turns t
               WHERE t.run_attempt_id = json_extract(r.payload_json, '$.activeAttemptId'))
             FROM orchestration_v2_projection_runs r WHERE r.run_id = ?1",
            [run_id],
            |row| row.get(0),
        )
        .optional()
        .map(|found| found.unwrap_or(false))
}

/// Releases the native thread a starting run resumes with another account
/// (`handoffProviderThread`). False when there is nothing left to detach: the run already ended,
/// or it fails here because the old account did not let go.
async fn hand_over(
    orchestrator: &Orchestrator,
    thread_id: &str,
    run_id: &str,
    payload: &Value,
) -> bool {
    let run = run_id.to_owned();
    let starting = orchestrator
        .engine
        .read(move |connection| {
            super::sink::read_payload(
                connection,
                "orchestration_v2_projection_runs",
                "run_id",
                &run,
            )
        })
        .await
        .ok()
        .flatten()
        .is_some_and(|run| str_field(&run, "status") == Some("starting"));
    if !starting {
        return false;
    }
    let released = orchestrator
        .providers
        .release_for_handoff(
            str_field(payload, "providerSessionId").unwrap_or_default(),
            &payload["handoffProviderThread"],
            thread_id,
        )
        .await;
    if let Err(error) = released {
        eprintln!("provider account handoff could not release thread {thread_id}: {error}");
        fail_run(
            orchestrator,
            thread_id,
            run_id,
            "The previous provider did not release this conversation. Wait a moment and try again.",
            StartFailure::GaveUp,
        )
        .await;
        return false;
    }
    true
}

/// `ThreadResourceCleanup`: closes what an archived or deleted thread leaves open.
async fn clean_up_thread(
    orchestrator: &Orchestrator,
    effect_type: &str,
    thread_id: &str,
) -> Result<(), String> {
    let Some(state) = orchestrator.host().await else {
        return Err("The server is shutting down.".into());
    };
    match effect_type {
        // Devices stay booted for other threads.
        "terminal.cleanup" => {
            crate::terminal::manager::get()
                .close(&json!({"threadId": thread_id, "deleteHistory": true}))
                .await;
            state
                .devices
                .close(thread_id, None, false)
                .await
                .map_err(|error| error.message())
        }
        "preview.cleanup" => {
            state.host.browser.close_tabs(thread_id, None).await;
            Ok(())
        }
        _ => crate::scheduled_tasks::delete_for_thread(&state, thread_id)
            .await
            .map_err(|error| error.message),
    }
}

/// Stop: the turn ends, then what it left running is settled.
async fn execute_interrupt(orchestrator: &Orchestrator, effect: &Claimed) -> Result<(), String> {
    let provider_turn_id = str_field(&effect.payload, "providerTurnId")
        .unwrap_or_default()
        .to_owned();
    let thread_id = effect.thread_id.clone();
    let interrupted = orchestrator
        .providers
        .stop_turn(
            str_field(&effect.payload, "providerSessionId").unwrap_or_default(),
            str_field(&effect.payload, "providerThreadId").unwrap_or_default(),
            &provider_turn_id,
        )
        .await;
    // Settling here would end the run while the agent may still be running; the user
    // decides with Force stop instead.
    if let Err(crate::provider::ProviderError::Unresponsive(_)) = interrupted {
        return orchestrator
            .engine
            .command(
                OwnedCommand {
                    command_id: format!("{}:unresponsive", effect.effect_id),
                    command_type: "thread.interrupt.unresponsive".into(),
                    thread_id: effect.thread_id.clone(),
                },
                move |connection| {
                    super::force_stop::decide_interrupt_unresponsive(
                        connection,
                        &thread_id,
                        &provider_turn_id,
                    )
                },
            )
            .await
            .map(|_| ())
            .map_err(|error| error.to_string());
    }
    let interrupted = interrupted.map_err(|error| error.to_string());
    // The agent refused to stop, so what it runs is still open; the effect tries again.
    if let Err(error) = &interrupted
        && !non_retryable(&effect.effect_type, error)
    {
        return interrupted;
    }
    let live = orchestrator
        .providers
        .live_session_ids()
        .await
        .into_iter()
        .collect();
    let provider_thread_id = str_field(&effect.payload, "providerThreadId").map(str::to_owned);
    let settled = orchestrator
        .engine
        .command(
            OwnedCommand {
                command_id: format!("{}:background-work-settled", effect.effect_id),
                command_type: "thread.background-work.settle".into(),
                thread_id: effect.thread_id.clone(),
            },
            // A turn still ending settles its run and work itself.
            move |connection| {
                super::force_stop::settle_after_interrupt(
                    connection,
                    &thread_id,
                    provider_thread_id.as_deref(),
                    &provider_turn_id,
                    &live,
                )
            },
        )
        .await;
    interrupted.and(settled.map(|_| ()).map_err(|error| error.to_string()))
}

async fn execute(orchestrator: Arc<Orchestrator>, effect: Claimed) {
    let payload = &effect.payload;
    let will_retry = effect.attempt_count < MAX_ATTEMPTS;
    let result: Result<(), String> = match effect.effect_type.as_str() {
        "provider-turn.start" => {
            let run_id = str_field(payload, "runId").unwrap_or_default();
            start_run(&orchestrator, &effect.thread_id, run_id, will_retry).await
        }
        // `providerTurnControl.interruptAndAwaitTerminal`, then the run's new attempt starts.
        "provider-turn.restart" => {
            let ended = orchestrator
                .providers
                .interrupt_and_await(
                    str_field(payload, "providerSessionId").unwrap_or_default(),
                    str_field(payload, "providerThreadId").unwrap_or_default(),
                    str_field(payload, "providerTurnId").unwrap_or_default(),
                    str_field(payload, "interruptedAttemptId").unwrap_or_default(),
                )
                .await;
            match ended {
                Ok(()) => {
                    if !payload["sessionTransition"].is_null() {
                        orchestrator
                            .providers
                            .detach(
                                &effect.thread_id,
                                str_field(payload, "providerSessionId").unwrap_or_default(),
                                false,
                            )
                            .await;
                    }
                    let run_id = str_field(payload, "runId").unwrap_or_default();
                    start_run(&orchestrator, &effect.thread_id, run_id, will_retry).await
                }
                Err(error) => Err(error),
            }
        }
        "provider-turn.steer" => execute_steer(&orchestrator, &effect).await,
        "provider-runtime.continue" => {
            super::restart::continue_restarted_run(&orchestrator, &effect.thread_id, payload).await
        }
        "runtime-request.respond" => {
            let request_id = str_field(payload, "requestId").unwrap_or_default();
            let answered = orchestrator
                .providers
                .respond(
                    str_field(payload, "providerSessionId").unwrap_or_default(),
                    request_id,
                    str_field(payload, "decision"),
                    str_field(payload, "feedback"),
                    payload.get("answers").and_then(Value::as_object),
                )
                .await;
            if answered.is_err() && !will_retry {
                let (thread_id, request_id) = (effect.thread_id.clone(), request_id.to_owned());
                let noted = orchestrator
                    .engine
                    .command(
                        OwnedCommand {
                            command_id: format!("{}:delivery-failed", effect.command_id),
                            command_type: "runtime-request.delivery.fail".into(),
                            thread_id: thread_id.clone(),
                        },
                        move |connection| {
                            super::commands::decide_delivery_fail(
                                connection,
                                &thread_id,
                                &request_id,
                            )
                        },
                    )
                    .await;
                if let Err(error) = noted {
                    eprintln!("orchestration: answer delivery failure not recorded: {error}");
                }
            }
            answered.map_err(|error| error.to_string())
        }
        "provider-turn.interrupt" => execute_interrupt(&orchestrator, &effect).await,
        "checkpoint.capture" => {
            super::checkpoints::execute_capture(
                &orchestrator,
                &effect.thread_id,
                &effect.command_id,
                str_field(payload, "runId").unwrap_or_default(),
                str_field(payload, "scopeId").unwrap_or_default(),
            )
            .await
        }
        "provider-thread.rollback" => {
            let outcome = execute_rollback(
                &orchestrator,
                &effect.thread_id,
                &effect.command_id,
                payload,
            )
            .await;
            let thread_id = effect.thread_id.clone();
            let request_id = effect.command_id.clone();
            if let Err((_, client_message)) = &outcome {
                let client_message = *client_message;
                let _ = orchestrator
                    .engine
                    .command(
                        OwnedCommand {
                            command_id: format!("{}:rollback-failed", effect.command_id),
                            command_type: "checkpoint.rollback.fail".into(),
                            thread_id: thread_id.clone(),
                        },
                        move |connection| {
                            super::mutations::decide_rollback_fail(
                                connection,
                                &thread_id,
                                &request_id,
                                client_message,
                                &now_iso(),
                            )
                        },
                    )
                    .await;
            }
            outcome.map_err(|(message, _)| message)
        }
        "thread-title.generate" => {
            execute_title(
                &orchestrator,
                &effect.thread_id,
                &effect.command_id,
                payload,
            )
            .await
        }
        "attachment.cleanup" => {
            let ids: Vec<String> = payload["attachmentIds"]
                .as_array()
                .map(|ids| {
                    ids.iter()
                        .filter_map(|id| id.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            // Another message or answer may share the file, or a stale queued edit may restore it.
            let referenced = if payload["skipReferenced"].as_bool() == Some(true) {
                let thread_id = effect.thread_id.clone();
                orchestrator
                    .engine
                    .read(move |connection| super::attachments::referenced(connection, &thread_id))
                    .await
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let ids: Vec<String> = ids
                .into_iter()
                .filter(|id| !referenced.contains(id))
                .collect();
            let dir = orchestrator.engine.config.attachments_dir();
            tokio::task::spawn_blocking(move || super::attachments::cleanup(&dir, &ids))
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result.map_err(|error| error.to_string()))
        }
        "thread-content.purge" => {
            let thread_id = effect.thread_id.clone();
            let db = orchestrator.engine.db.clone();
            tokio::task::spawn_blocking(move || {
                super::maintenance::purge_deleted_thread(&db, &thread_id)
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|purged| purged.map(|_| ()).map_err(|error| error.to_string()))
        }
        "provider-session.detach" => {
            let detaches = match str_field(payload, "handoffRunId") {
                Some(run_id) => hand_over(&orchestrator, &effect.thread_id, run_id, payload).await,
                None => true,
            };
            if detaches {
                orchestrator
                    .providers
                    .detach(
                        &effect.thread_id,
                        str_field(payload, "providerSessionId").unwrap_or_default(),
                        payload["revokeMcpCredential"] == true,
                    )
                    .await;
            }
            Ok(())
        }
        "provider-session.apply-model-selection" => {
            let field = |name| str_field(payload, name).unwrap_or_default();
            orchestrator
                .providers
                .apply_model_selection(
                    &effect.thread_id,
                    field("providerThreadId"),
                    field("providerSessionId"),
                    &payload["modelSelection"],
                )
                .await;
            Ok(())
        }
        "provider-session.apply-thread-title" => {
            orchestrator
                .providers
                .apply_thread_title(
                    &effect.thread_id,
                    str_field(payload, "title").unwrap_or_default(),
                )
                .await;
            Ok(())
        }
        // A stop that hangs would block later work on its thread.
        "delegated-tasks.stop" => tokio::time::timeout(
            DELEGATED_TASKS_STOP_TIMEOUT,
            orchestrator.stop_delegated_tasks(
                &effect.thread_id,
                &effect.command_id,
                str_field(payload, "reason"),
            ),
        )
        .await
        .unwrap_or_else(|_| Err("Stopping delegated tasks timed out.".into())),
        "terminal.cleanup" | "preview.cleanup" | "scheduled-tasks.cleanup" => {
            clean_up_thread(&orchestrator, &effect.effect_type, &effect.thread_id).await
        }
        other => Err(format!("{other} effects are not supported by this server")),
    };
    let effect_id = effect.effect_id.clone();
    if let Err(error) = &result {
        eprintln!(
            "effect {} ({}) attempt {} failed: {error}",
            effect.effect_id, effect.effect_type, effect.attempt_count
        );
    }
    let succeeded = result.is_ok();
    let outcome = settlement(&effect.effect_type, effect.attempt_count, result);
    let _ = orchestrator
        .engine
        .write_raw(move |connection| Ok((settle(connection, &effect_id, &outcome)?, None)))
        .await;
    if matches!(
        effect.effect_type.as_str(),
        "provider-turn.start" | "provider-turn.restart"
    ) && succeeded
    {
        orchestrator
            .deliver_deferred_steers(&effect.thread_id)
            .await;
    }
    if effect.effect_type == "checkpoint.capture" {
        // A failed capture writes no run update to react to.
        if let Some(run_id) = str_field(&effect.payload, "runId") {
            orchestrator
                .settle_run_wakes(&effect.thread_id, run_id)
                .await;
        }
        // The run-end reaction waits for the capture to settle, then starts the next queued run.
        orchestrator.start_next_queued_run(&effect.thread_id).await;
    }
    orchestrator.engine.work.notify_one();
}

/// A run whose provider turn could not start settles as failed.
/// `ThreadTitleRegenerationService.execute`: the request ends with a completion unless another
/// one replaced it. This server has no title model, so a request with something to title fails
/// as Node's does when text generation fails.
/// `providerTurnControl.steer`: the persisted steering message into the running turn. A
/// provider that declines it, or a turn that completed first, gets the message as its own turn
/// (`command:steer-follow-up`).
async fn execute_steer(orchestrator: &Arc<Orchestrator>, effect: &Claimed) -> Result<(), String> {
    let payload = &effect.payload;
    let message_id = str_field(payload, "messageId")
        .unwrap_or_default()
        .to_owned();
    let provider_turn_id = str_field(payload, "providerTurnId")
        .unwrap_or_default()
        .to_owned();
    let lookup = message_id.clone();
    let message = orchestrator
        .engine
        .read(move |connection| {
            super::sink::read_payload(
                connection,
                "orchestration_v2_projection_messages",
                "message_id",
                &lookup,
            )
        })
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "The persisted steering message or target run is missing.".to_owned())?;
    let result = orchestrator
        .providers
        .steer(
            str_field(payload, "providerSessionId").unwrap_or_default(),
            &provider_turn_id,
            &crate::provider::SteerMessage {
                message_id: message_id.clone(),
                provider_thread_id: str_field(payload, "providerThreadId")
                    .unwrap_or_default()
                    .to_owned(),
                text: super::handoff::with_sender_note(
                    &message,
                    &super::composer_context::message_for_provider(&message),
                ),
                attachments: crate::provider::attachments::of_message(&message),
                model_selection: payload.get("modelSelection").cloned(),
            },
        )
        .await;
    let wake = message["delegatedCompletion"].is_object();
    let Err(detail) = result else {
        if !wake {
            return Ok(());
        }
        return orchestrator
            .dispatch_json(json!({
                "type": "notification.delivery.accept",
                "commandId": format!("command:mailbox-accepted:{}", effect.effect_id),
                "threadId": effect.thread_id,
                "messageId": message_id,
            }))
            .await
            .map(|_| ())
            .map_err(|error| error.to_string());
    };
    let declined = detail == crate::provider::cursor::STEER_DECLINED;
    let turn_id = provider_turn_id.clone();
    let completed = orchestrator
        .engine
        .read(move |connection| {
            super::sink::read_payload(
                connection,
                "orchestration_v2_projection_provider_turns",
                "provider_turn_id",
                &turn_id,
            )
        })
        .await
        .ok()
        .flatten()
        .is_some_and(|turn| str_field(&turn, "status") == Some("completed"));
    if !declined && !completed {
        return Err(detail);
    }
    let mut follow_up = json!({
        "type": "message.dispatch",
        "commandId": format!("command:steer-follow-up:{}", effect.effect_id),
        "threadId": effect.thread_id,
        "messageId": message_id,
    });
    if declined && let Some(run_id) = str_field(&message, "runId") {
        follow_up["steerFollowUpOfRunId"] = json!(run_id);
    }
    if let Some(ordinal) = payload.get("steerFollowUpAfterRunOrdinal") {
        follow_up["steerFollowUpAfterRunOrdinal"] = ordinal.clone();
    }
    follow_up["text"] = message["text"].clone();
    if let Some(context) = message.get("context").filter(|context| !context.is_null()) {
        follow_up["context"] = context.clone();
    }
    follow_up["attachments"] = message.get("attachments").cloned().unwrap_or(json!([]));
    if declined && let Some(selection) = payload.get("modelSelection") {
        follow_up["modelSelection"] = selection.clone();
    } else if wake {
        let run_id = str_field(&message, "runId").unwrap_or_default().to_owned();
        let run = orchestrator
            .engine
            .read(move |connection| Ok(super::delivery::run_by_id(connection, &run_id)))
            .await
            .map_err(|error| error.to_string())?
            .map_err(|refusal| refusal.0)?
            .unwrap_or_default();
        follow_up["modelSelection"] = run["modelSelection"].clone();
    }
    let present = |key: &str| message.get(key).filter(|value| !value.is_null());
    // Background results can only be queued messages.
    let queued = declined || wake || present("notification").is_some();
    follow_up["dispatchMode"] =
        json!({"type": if queued { "queue_after_active" } else { "start_immediately" }});
    follow_up["createdBy"] = message["createdBy"].clone();
    follow_up["creationSource"] = message["creationSource"].clone();
    for key in [
        "delegatedCompletion",
        "notification",
        "scheduledTaskId",
        "senderThreadId",
        "linkedSender",
    ] {
        if let Some(value) = present(key) {
            follow_up[key] = value.clone();
        }
    }
    orchestrator
        .dispatch_json(follow_up)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

async fn execute_title(
    orchestrator: &Arc<Orchestrator>,
    thread_id: &str,
    request_id: &str,
    request: &Value,
) -> Result<(), String> {
    let kind = request["kind"].clone();
    // An initial title retries twice, 2 s then 4 s apart, unless the provider refused.
    let attempts = if str_field(&kind, "type") == Some("initial") {
        3
    } else {
        1
    };
    let mut attempt = 1;
    let (settings, title, failure) = loop {
        // Read again each time: a newer request for a title ends this one.
        let (owned_thread, owned_request, owned_kind) =
            (thread_id.to_owned(), request_id.to_owned(), kind.clone());
        let gathered = orchestrator
            .engine
            .read(move |connection| {
                super::titles::gather(connection, &owned_thread, &owned_request, &owned_kind)
            })
            .await
            .map_err(|error| error.to_string())?;
        let settings =
            crate::server_config::read_settings(&orchestrator.engine.config.settings_path());
        let inputs = match gathered {
            super::titles::Gathered::Stale => return Ok(()),
            super::titles::Gathered::Failed(message) => {
                break (settings, None, Some(message.to_owned()));
            }
            super::titles::Gathered::Generate(inputs) => inputs,
        };
        let (selection, instructions) =
            super::titles::title_settings(&settings, &inputs.project_id);
        let prompt = super::title_prompt::build_prompt(&super::title_prompt::TitlePrompt {
            linked_context: None,
            message: &inputs.message,
            project_title: Some(&inputs.project_title),
            previous_title: inputs.previous_title.as_deref(),
            fork_source: inputs.fork_source.as_ref(),
            attachments: &inputs.attachments,
            instructions: Some(&instructions),
        });
        let outcome = orchestrator
            .providers
            .generate_thread_title(crate::provider::text_generation::TitleRequest {
                cwd: inputs.cwd,
                prompt,
                selection,
                project_id: inputs.project_id,
                attachments: inputs.attachments,
            })
            .await
            .and_then(|(raw, _)| super::title_prompt::generated_title(&raw));
        match outcome {
            Ok(title) => {
                let unchanged = title.trim() == "New thread"
                    || inputs
                        .previous_title
                        .is_some_and(|previous| title.trim() == previous.trim());
                break (settings, (!unchanged).then_some(title), None);
            }
            Err(detail) if attempt == attempts || !super::titles::retryable(&detail) => {
                eprintln!("thread title generation failed for {thread_id}: {detail}");
                break (
                    settings,
                    None,
                    Some(super::titles::failure_message(&detail)),
                );
            }
            Err(_) => {
                tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
                attempt += 1;
            }
        }
    };
    let command = super::titles::complete_command(
        thread_id,
        request_id,
        &kind,
        title.as_deref(),
        failure.as_deref(),
    );
    let owned_thread = thread_id.to_owned();
    orchestrator
        .engine
        .command(
            OwnedCommand {
                command_id: format!("{request_id}:title-complete"),
                command_type: "thread.title.regeneration.complete".into(),
                thread_id: thread_id.to_owned(),
            },
            move |connection| {
                super::mutations::decide_thread_mutation(
                    connection,
                    &super::mutations::Cmd::new(&command, &owned_thread),
                    &settings,
                    &now_iso(),
                )
            },
        )
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// `CheckpointRollbackService.execute`: validate, bring back removed checkouts, move the provider
/// conversation, restore the files, then record the rewind in one write under the thread's lock.
#[allow(clippy::too_many_lines)]
async fn execute_rollback(
    orchestrator: &Arc<Orchestrator>,
    thread_id: &str,
    request_id: &str,
    request: &Value,
) -> Result<(), (String, &'static str)> {
    // `rollbackFailureClientMessage`: only a held Git index lock gets its own explanation.
    let generic = |message: String| (message, super::mutations::ROLLBACK_FAILED);
    // Storage cleanup removes worktrees under the same lease, and turns start under it.
    let _lease = match worktree_restore::read_thread(&orchestrator.engine, thread_id)
        .await
        .and_then(|thread| thread.worktree_path)
    {
        Some(worktree) => Some(crate::workspace::lease::exclusive(&worktree).await),
        None => None,
    };
    let (owned_thread, owned_request) = (thread_id.to_owned(), request.clone());
    let prepared = orchestrator
        .engine
        .read(move |connection| {
            Ok(super::rollback::prepare(
                connection,
                &owned_thread,
                &owned_request,
            ))
        })
        .await
        .map_err(|error| generic(error.to_string()))?
        .map_err(|invalid| generic(format!("rollback refused: {}", invalid.0)))?;
    let Some(mut prepared) = prepared else {
        return Ok(());
    };
    let set_aside = worktree_restore::for_rollback(
        &orchestrator.engine,
        &prepared.reach.project_id,
        prepared.reach.worktree_path.as_deref(),
        prepared.branch.as_deref(),
        prepared.fenced,
        prepared.restore_files,
    )
    .await
    .map_err(generic)?;
    // Before the provider conversation changes: a rewind with nothing to restore is refused.
    let repositories = if prepared.restore_files && prepared.in_task_folder {
        super::checkpoints::repository_scopes_if_readable(
            &orchestrator.engine,
            &prepared.root_scope,
            &prepared.reach,
        )
        .await
        .ok_or_else(|| generic("The thread's repositories could not be read.".into()))?
    } else {
        Vec::new()
    };
    let repository_targets = prepared.restore_repositories(&repositories);
    let restore_targets: Vec<super::checkpoints::RestoreTarget> = prepared
        .restore
        .take()
        .into_iter()
        .chain(repository_targets)
        .collect();
    if prepared.restore_files && restore_targets.is_empty() {
        return Err(generic("rollback refused: rollback-target-invalid".into()));
    }
    let (owned_thread, session_id) = (
        thread_id.to_owned(),
        str_field(&prepared.provider_thread, "providerSessionId")
            .unwrap_or_default()
            .to_owned(),
    );
    let (session_payload, model, runtime_mode, subagent, project_id, worktree) = orchestrator
        .engine
        .read(move |connection| {
            let session = super::sink::read_payload(
                connection,
                "orchestration_v2_projection_provider_sessions",
                "provider_session_id",
                &session_id,
            )?;
            let thread = super::sink::read_payload(
                connection,
                "orchestration_v2_projection_threads",
                "thread_id",
                &owned_thread,
            )?;
            let model = thread
                .as_ref()
                .and_then(|thread| str_field(&thread["modelSelection"], "model"))
                .unwrap_or_default()
                .to_owned();
            let subagent = thread
                .as_ref()
                .is_some_and(|thread| thread["lineage"]["relationshipToParent"] == "subagent");
            let project_id = thread
                .as_ref()
                .and_then(|thread| str_field(thread, "projectId"))
                .unwrap_or_default()
                .to_owned();
            let runtime_mode = thread
                .as_ref()
                .and_then(|thread| str_field(thread, "runtimeMode"))
                .unwrap_or_default()
                .to_owned();
            let worktree = thread
                .as_ref()
                .and_then(|thread| str_field(thread, "worktreePath"))
                .map(str::to_owned);
            Ok((session, model, runtime_mode, subagent, project_id, worktree))
        })
        .await
        .map_err(|error| generic(error.to_string()))?;
    let workspace = crate::workspace::thread_folders::for_thread(
        &orchestrator.engine,
        &project_id,
        worktree.as_deref(),
    )
    .await;
    let (opened, snapshot) = orchestrator
        .providers
        .rollback_thread(crate::provider::RollbackTarget {
            thread_id,
            project_id: &project_id,
            cwd: &prepared.cwd,
            workspace,
            model: &model,
            runtime_mode: &runtime_mode,
            provider_thread: &prepared.provider_thread,
            session_payload,
            subagent,
            rewind: prepared.rewinds_provider(),
            target_turn: prepared.target_turn.as_ref(),
            target_compacted: prepared.target_compacted,
            provider_thread_turns: &prepared.provider_thread_turns,
        })
        .await
        .map_err(|error| generic(error.to_string()))?;
    orchestrator
        .engine
        .write(opened, Vec::new())
        .await
        .map_err(|error| generic(error.to_string()))?;
    if let Some(set_aside) = set_aside {
        set_aside.merge();
    }
    if prepared.restore_files {
        let scopes: Vec<Value> = std::iter::once(prepared.root_scope.clone())
            .chain(repositories)
            .collect();
        super::checkpoints::restore(&restore_targets, &scopes)
            .await
            .map_err(|error| {
                let locked = error.cause.as_ref().is_some_and(|cause| {
                    cause.tag() == "VcsProcessExitError"
                        && cause.fields["detail"] == crate::vcs::process::GIT_INDEX_LOCKED_DETAIL
                });
                let client = if locked {
                    crate::vcs::process::GIT_INDEX_LOCKED_DETAIL
                } else {
                    super::mutations::ROLLBACK_FAILED
                };
                (error.to_string(), client)
            })?;
    }
    {
        let lock = orchestrator.engine.thread_lock(thread_id);
        let _guard = lock.lock().await;
        let owned_thread = thread_id.to_owned();
        let thread = orchestrator
            .engine
            .read(move |connection| {
                super::sink::read_payload(
                    connection,
                    "orchestration_v2_projection_threads",
                    "thread_id",
                    &owned_thread,
                )
            })
            .await
            .map_err(|error| generic(error.to_string()))?;
        let events = super::rollback::events(&prepared, &snapshot, thread.as_ref(), request_id);
        orchestrator
            .engine
            .write(events, Vec::new())
            .await
            .map_err(|error| generic(error.to_string()))?;
    }
    // After the rewind commits, and before this effect ends, so the next baseline follows it.
    let stale = prepared.stale_refs();
    if !stale.is_empty()
        && let Err(cause) = super::checkpoints::delete_stale_refs(&prepared.scope.cwd, &stale).await
    {
        eprintln!("Edit from here kept stale checkpoint refs (thread {thread_id}): {cause}");
    }
    super::checkpoints::discard_repository_snapshots(
        &orchestrator.engine,
        &prepared.root_scope,
        &prepared.reach,
        &prepared.discarded_ordinals(),
    )
    .await;
    Ok(())
}

/// A run whose provider turn could not start settles failed. A session that failed to open
/// (`settleStartFailure`) also gets its error item, written ahead of the run's settle.
/// Which failure item a failed start writes before the run settles.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StartFailure {
    /// `ProviderSessionOpenError`: "Provider session failed to open".
    SessionOpen,
    /// `provider-thread-load-failure`: "Provider turn failed to start".
    ThreadLoad,
    /// `provider-turn-recovery-failure`: "Provider turn recovery failed".
    TurnRecovery,
    /// `resume-unsupported`: "Native resume is unavailable".
    ResumeUnsupported,
    /// `SessionOpen`, for a session whose folder is gone.
    SessionWorkspaceMissing,
    /// "Couldn't recreate thread workspace".
    Recreate,
    /// `Recreate`, with the folder still missing.
    WorkspaceMissing,
    /// "Couldn't set up restored workspace".
    Setup,
    /// `failStartingRun`: "Turn failed to start".
    GaveUp,
    Other,
}

async fn fail_run(
    orchestrator: &Orchestrator,
    thread_id: &str,
    run_id: &str,
    reason: &str,
    failure: StartFailure,
) {
    let run_id = run_id.to_owned();
    let thread = thread_id.to_owned();
    let loaded = orchestrator
        .engine
        .read(move |connection| {
            let run = super::sink::read_payload(
                connection,
                "orchestration_v2_projection_runs",
                "run_id",
                &run_id,
            )?;
            let Some(run) = run else { return Ok(None) };
            let attempt = super::sink::read_payload(
                connection,
                "orchestration_v2_projection_run_attempts",
                "attempt_id",
                str_field(&run, "activeAttemptId").unwrap_or_default(),
            )?;
            let root = super::sink::read_payload(
                connection,
                "orchestration_v2_projection_nodes",
                "node_id",
                str_field(&run, "rootNodeId").unwrap_or_default(),
            )?;
            let max_ordinal: i64 = connection.query_row(
                "SELECT COALESCE(MAX(ordinal), 0) FROM orchestration_v2_projection_turn_items
                 WHERE run_id = ?1",
                [&run_id],
                |row| row.get(0),
            )?;
            Ok(Some((run, attempt, root, max_ordinal)))
        })
        .await;
    let Ok(Some((run, attempt, root, max_ordinal))) = loaded else {
        return;
    };
    let now = now_iso();
    let fail = |mut value: Value| {
        value["status"] = json!("failed");
        value["completedAt"] = json!(now);
        value
    };
    let run_id = str_field(&run, "id").unwrap_or_default().to_owned();
    let node_id = str_field(&run, "rootNodeId").map(str::to_owned);
    let instance = str_field(&run, "providerInstanceId").map(str::to_owned);
    let tag = |event: Event| {
        event
            .run(Some(&run_id))
            .node(node_id.as_deref())
            .instance(instance.as_deref())
    };
    let mut events = Vec::new();
    if failure != StartFailure::Other {
        let (signal, title) = match failure {
            StartFailure::SessionOpen | StartFailure::SessionWorkspaceMissing => (
                "provider-session-open-failure",
                "Provider session failed to open",
            ),
            StartFailure::Recreate | StartFailure::WorkspaceMissing => (
                "worktree-recreate-failure",
                "Couldn't recreate thread workspace",
            ),
            StartFailure::Setup => (
                "worktree-setup-failure",
                "Couldn't set up restored workspace",
            ),
            StartFailure::GaveUp => ("provider-turn-start-failure", "Turn failed to start"),
            StartFailure::ResumeUnsupported => {
                ("resume-unsupported", "Native resume is unavailable")
            }
            StartFailure::TurnRecovery => (
                "provider-turn-recovery-failure",
                "Provider turn recovery failed",
            ),
            StartFailure::ThreadLoad | StartFailure::Other => (
                "provider-thread-load-failure",
                "Provider turn failed to start",
            ),
        };
        let code = matches!(
            failure,
            StartFailure::WorkspaceMissing | StartFailure::SessionWorkspaceMissing
        )
        .then_some("t3_workspace_missing");
        events.push(tag(Event::new(
            &thread,
            "turn-item.updated",
            &now,
            json!({
                "id": ids::run_signal_item(&run_id, signal),
                "threadId": thread,
                "runId": run_id,
                "nodeId": node_id,
                "providerThreadId": run["providerThreadId"],
                "providerTurnId": null,
                "nativeItemRef": null,
                "parentItemId": null,
                "ordinal": max_ordinal.max(0) + 1,
                "status": "failed",
                "startedAt": now,
                "completedAt": now,
                "updatedAt": now,
                "type": "error",
                "title": title,
                "failure": crate::provider::failure::Failure {
                    class: (failure != StartFailure::GaveUp).then_some("provider_error"),
                    code,
                    message: Some(reason),
                    ..Default::default()
                }
                .build(),
            }),
        )));
        events.push(tag(Event::new(
            &thread,
            "run.updated",
            &now,
            fail(run.clone()),
        )));
        if let Some(attempt) = attempt {
            events.push(tag(Event::new(
                &thread,
                "run-attempt.updated",
                &now,
                fail(attempt),
            )));
        }
    } else {
        if let Some(attempt) = attempt {
            events.push(tag(Event::new(
                &thread,
                "run-attempt.updated",
                &now,
                fail(attempt),
            )));
        }
        events.push(tag(Event::new(&thread, "run.updated", &now, fail(run))));
    }
    if let Some(root) = root {
        events.push(tag(Event::new(&thread, "node.updated", &now, fail(root))));
    }
    let _ = orchestrator.engine.write(events, Vec::new()).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_effects_retry_four_times_with_doubling_backoff() {
        let outcomes: Vec<Settlement> = (1..=5)
            .map(|attempt| settlement("checkpoint.capture", attempt, Err("boom".into())))
            .collect();
        let retry = |delay_ms| Settlement::Retry {
            error: "boom".into(),
            delay_ms,
        };
        assert_eq!(
            outcomes,
            [
                retry(100),
                retry(200),
                retry(400),
                retry(800),
                Settlement::Failed("boom".into())
            ]
        );
        assert_eq!(
            settlement("checkpoint.capture", 1, Ok(())),
            Settlement::Succeeded
        );
    }

    #[test]
    fn a_restart_keeps_a_finished_run_whose_checkpoint_is_still_captured() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../persistence/baseline_schema.sql"))
            .unwrap();
        let at = "2026-01-01T00:00:00.000Z";
        let run = json!({"id": "run:1", "threadId": "t1", "ordinal": 1, "status": "waiting",
            "startedAt": at, "rootNodeId": "node:1", "providerInstanceId": "codex"});
        connection
            .execute(
                "INSERT INTO orchestration_v2_projection_runs
                   (run_id, thread_id, ordinal, provider, status, requested_at, payload_json)
                 VALUES ('run:1', 't1', 1, 'codex', 'waiting', ?1, ?2)",
                params![at, run.to_string()],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO orchestration_v2_projection_threads (thread_id, project_id, title,
                   default_provider, runtime_mode, interaction_mode, created_at, updated_at,
                   payload_json)
                 VALUES ('t1', 'p1', 'T', 'codex', 'full-access', 'default', ?1, ?1, '{}')",
                [at],
            )
            .unwrap();
        let capture = super::super::commands::checkpoint_capture_effect("t1", "run:1", "scope:1");
        connection
            .execute(
                "INSERT INTO orchestration_v2_effect_outbox (effect_id, command_id, thread_id,
                   effect_type, payload_json, status, available_at, created_at, updated_at)
                 VALUES (?1, ?2, 't1', 'checkpoint.capture', ?3, 'running', ?4, ?4, ?4)",
                params![
                    capture.id,
                    capture.command_id,
                    capture.request.to_string(),
                    at
                ],
            )
            .unwrap();
        let ended = |status: &str| {
            connection
                .execute(
                    "UPDATE orchestration_v2_effect_outbox SET status = ?1",
                    [status],
                )
                .unwrap();
            super::super::recovery::reconcile(
                &connection,
                "t1",
                super::super::recovery::Trigger::Startup,
                &serde_json::Map::new(),
                &std::collections::HashMap::new(),
            )
            .unwrap()
            .events
            .iter()
            .any(|event| event.kind == "run.updated" && event.payload["status"] == "cancelled")
        };
        assert!(!ended("running"));
        assert!(!ended("pending"));
        assert!(ended("failed"));
    }

    #[test]
    fn an_interrupt_of_an_ended_turn_is_done() {
        assert_eq!(
            settlement(
                "provider-turn.interrupt",
                1,
                Err("Turn t1 is not active".into())
            ),
            Settlement::Succeeded
        );
        assert!(matches!(
            settlement(
                "provider-turn.steer",
                1,
                Err("Turn t1 is not active".into())
            ),
            Settlement::Retry { .. }
        ));
    }
}
