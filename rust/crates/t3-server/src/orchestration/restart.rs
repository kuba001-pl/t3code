//! Restart continuations (`orchestration-v2/RestartContinuation.ts` and the continuation parts of
//! `ProviderRuntimeRecoveryService`): a turn the server cut short by stopping, or by dying, is
//! resumed after the restart with a "Continue where you left off" message that names the run it
//! continues (`restartContinuationOfRunId`).
//!
//! A graceful stop prepares a `provider-runtime.continue` effect before its sessions close
//! ([`prepare_for_shutdown`]); after a crash the startup reconcile writes one with the cut run
//! ([`continuation_effect`]). The effect worker then sends the message ([`continue_restarted_run`]).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension};
use serde_json::{Map, Value, json};

use super::background_note::{
    awaiting_provider_thread_id, cancelled_roster_task_work, cancelled_turn_item_work, merge_work,
    never_started,
};
use super::delivery::ran_after;
use super::runtime::Orchestrator;
use super::sink::Effect;
use super::{date_ms, parse_payload, str_field};

pub(crate) const CONTINUE_PROMPT: &str = "Continue where you left off. Your last turn was cut short, so a command or other action it started may have finished or may still be running. Before you repeat one that changes state, confirm it did not take effect and is not still running; if you cannot tell, say so instead of repeating it.";

const MAX_CONTINUATION_CHAIN: i64 = 3;
const CONTINUATION_LOOP_WINDOW_MS: i64 = 5 * 60 * 1_000;
pub(super) const MAX_NOTE_ENTRIES: usize = 10;

/// The records of one thread the continuation rules read (`ProjectionRuntimeRecoveryState`).
pub struct Records {
    pub thread: Value,
    pub runs: Vec<Value>,
    pub attempts: Vec<Value>,
    pub provider_threads: Vec<Value>,
    pub provider_sessions: Vec<Value>,
    pub provider_turns: Vec<Value>,
    pub runtime_requests: Vec<Value>,
    /// Open work items and every secret request.
    pub turn_items: Vec<Value>,
}

fn payloads(connection: &Connection, sql: &str, key: &str) -> rusqlite::Result<Vec<Value>> {
    let mut statement = connection.prepare(sql)?;
    let rows = statement.query_map([key], |row| row.get::<_, String>(0))?;
    rows.map(|text| parse_payload(&text?)).collect()
}

impl Records {
    pub fn load(connection: &Connection, thread_id: &str) -> rusqlite::Result<Option<Self>> {
        let Some(thread) = super::sink::read_payload(
            connection,
            "orchestration_v2_projection_threads",
            "thread_id",
            thread_id,
        )?
        else {
            return Ok(None);
        };
        let provider_threads = payloads(
            connection,
            "SELECT payload_json FROM orchestration_v2_projection_provider_threads
             WHERE thread_id = ?1 ORDER BY COALESCE(first_run_ordinal, 0), provider_thread_id",
            thread_id,
        )?;
        let mut provider_sessions = Vec::new();
        let mut seen = HashSet::new();
        for session_id in provider_threads
            .iter()
            .filter_map(|thread| str_field(thread, "providerSessionId"))
        {
            if !seen.insert(session_id.to_owned()) {
                continue;
            }
            if let Some(session) = super::sink::read_payload(
                connection,
                "orchestration_v2_projection_provider_sessions",
                "provider_session_id",
                session_id,
            )? {
                provider_sessions.push(session);
            }
        }
        Ok(Some(Self {
            thread,
            runs: payloads(
                connection,
                "SELECT payload_json FROM orchestration_v2_projection_runs
                 WHERE thread_id = ?1 ORDER BY ordinal",
                thread_id,
            )?,
            attempts: payloads(
                connection,
                "SELECT payload_json FROM orchestration_v2_projection_run_attempts
                 WHERE thread_id = ?1 ORDER BY run_id, attempt_ordinal",
                thread_id,
            )?,
            provider_threads,
            provider_sessions,
            provider_turns: payloads(
                connection,
                "SELECT payload_json FROM orchestration_v2_projection_provider_turns
                 WHERE thread_id = ?1 ORDER BY ordinal",
                thread_id,
            )?,
            runtime_requests: payloads(
                connection,
                "SELECT payload_json FROM orchestration_v2_projection_runtime_requests
                 WHERE thread_id = ?1 ORDER BY created_at",
                thread_id,
            )?,
            turn_items: payloads(
                connection,
                "SELECT payload_json FROM orchestration_v2_projection_turn_items
                 WHERE thread_id = ?1
                   AND (type = 'secret_request' OR status IN ('pending', 'running', 'waiting'))
                 ORDER BY ordinal, turn_item_id",
                thread_id,
            )?,
        }))
    }

    /// `rewindUnacceptedRuns`: a run marked running before its provider accepted the prompt (no
    /// provider turn for any of its attempts) counts as never started.
    pub fn rewind_unaccepted_runs(&mut self) {
        let accepted: HashSet<&str> = self
            .provider_turns
            .iter()
            .filter_map(|turn| str_field(turn, "runAttemptId"))
            .collect();
        let accepted_runs: HashSet<String> = self
            .attempts
            .iter()
            .filter(|attempt| str_field(attempt, "id").is_some_and(|id| accepted.contains(id)))
            .filter_map(|attempt| str_field(attempt, "runId").map(str::to_owned))
            .collect();
        for run in &mut self.runs {
            let status = str_field(run, "status").unwrap_or_default();
            let started =
                status == "running" || (status == "starting" && !run["startedAt"].is_null());
            let Some(id) = str_field(run, "id") else {
                continue;
            };
            if started
                && !run["activeAttemptId"].is_null()
                && !accepted_runs.contains(id)
                && !str_field(run, "activeAttemptId").is_some_and(|a| accepted.contains(a))
            {
                run["status"] = json!("starting");
                run["startedAt"] = Value::Null;
            }
        }
    }

    /// `getRuntimeRecoveryProjection` keeps only live provider turns, pending requests and open
    /// work items; rewind first, since it reads ended turns.
    pub(super) fn restrict_to_recovery(&mut self) {
        self.provider_turns.retain(|turn| {
            matches!(
                str_field(turn, "status"),
                Some("pending" | "starting" | "running" | "waiting")
            )
        });
        self.runtime_requests
            .retain(|request| request["status"] == "pending");
        self.turn_items
            .retain(|item| is_active_work(str_field(item, "status")));
    }

    /// `sessionsLiveAtStart`: a shared session stops with the first thread recovered, and the
    /// threads after it still see it as it was.
    pub(super) fn sessions_live_at_start(&mut self, stopped_this_pass: &HashMap<String, Value>) {
        for session in &mut self.provider_sessions {
            if let Some(live) = str_field(session, "id").and_then(|id| stopped_this_pass.get(id)) {
                *session = live.clone();
            }
        }
    }
}

/// `latestProviderTurnForAttempt`.
fn latest_turn_for_attempt<'a>(turns: &'a [Value], attempt: Option<&str>) -> Option<&'a Value> {
    let attempt = attempt?;
    turns
        .iter()
        .filter(|turn| str_field(turn, "runAttemptId") == Some(attempt))
        .fold(None, |latest: Option<&Value>, turn| match latest {
            Some(latest) if latest["ordinal"].as_i64() >= turn["ordinal"].as_i64() => Some(latest),
            _ => Some(turn),
        })
}

pub(super) fn is_active_work(status: Option<&str>) -> bool {
    matches!(status, Some("pending" | "running" | "waiting"))
}

/// `isAwaitedWork`: shells and monitors are awaited only when the agent said it waits on them.
fn is_awaited_work(work: &Value) -> bool {
    work["awaited"] == json!(true) || !matches!(str_field(work, "kind"), Some("shell" | "monitor"))
}

pub(super) fn lost_work(run: &Value) -> Vec<Value> {
    run["restartCancelledBackgroundWork"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// `isNoteSource`: a run that ended (or waits) with lost background work, its attempt not cut.
fn is_note_source(source: &Value, attempt_cancelled: impl Fn(Option<&str>) -> bool) -> bool {
    matches!(
        str_field(source, "status"),
        Some("completed" | "waiting" | "cancelled")
    ) && !lost_work(source).is_empty()
        && !attempt_cancelled(str_field(source, "activeAttemptId"))
}

/// `isRestartNoteSource`.
fn is_restart_note_source(source: &Value, turns: &[Value]) -> bool {
    is_note_source(source, |attempt| {
        turns.iter().any(|turn| {
            attempt.is_some()
                && str_field(turn, "runAttemptId") == attempt
                && turn["status"] == "cancelled"
        })
    })
}

/// `isRestartContinuationSource`.
fn is_restart_continuation_source(source: &Value, turns: &[Value]) -> bool {
    if is_restart_note_source(source, turns) {
        lost_work(source).iter().any(is_awaited_work)
    } else {
        source["status"] == "cancelled"
    }
}

/// `continuationFailedBeforePrompt`: the provider never accepted this continuation's prompt.
fn continuation_failed_before_prompt(run: &Value, turns: &[Value]) -> bool {
    run["status"] == "failed"
        && run.get("restartContinuationOfRunId").is_some()
        && !turns.iter().any(|turn| {
            !run["activeAttemptId"].is_null()
                && turn["runAttemptId"] == run["activeAttemptId"]
                && turn["promptDropped"] != json!(true)
        })
}

/// `cancelledBeforeStart`.
fn cancelled_before_start(run: &Value) -> bool {
    run["status"] == "cancelled" && never_started(run)
}

/// `restartContinuationBlocked`: the thread is put away, the cut turn already ended, or it waits
/// on a person.
pub(super) fn blocked(records: &Records, source: &Value, now_ms: i64, settled: bool) -> bool {
    let thread = &records.thread;
    if !thread["archivedAt"].is_null()
        || !thread["deletedAt"].is_null()
        || thread["settledOverride"] == "settled"
        || date_ms(thread, "snoozedUntil").is_some_and(|until| until > now_ms)
    {
        return true;
    }
    let turn = latest_turn_for_attempt(
        &records.provider_turns,
        str_field(source, "activeAttemptId"),
    );
    if !settled
        && turn.is_some_and(|turn| {
            matches!(
                str_field(turn, "status"),
                Some("completed" | "failed" | "interrupted")
            )
        })
    {
        return true;
    }
    let waiting = records.runtime_requests.iter().any(|request| {
        let capability = str_field(&request["responseCapability"], "type");
        let status = str_field(request, "status");
        !matches!(
            str_field(request, "kind"),
            Some("dynamic_tool_call" | "auth_refresh")
        ) && capability != Some("message")
            && (status == Some("pending")
                || (matches!(status, Some("expired" | "cancelled"))
                    && capability == Some("not_resumable")
                    && turn.is_some_and(|turn| turn["id"] == request["providerTurnId"])))
    });
    if waiting {
        return true;
    }
    records.turn_items.iter().any(|item| {
        item["type"] == "secret_request"
            && item["runId"] == source["id"]
            && (item["secretStatus"] == "pending"
                || (item["secretStatus"] == "cancelled"
                    && date_ms(item, "completedAt").is_some()
                    && date_ms(item, "completedAt") == date_ms(source, "completedAt")))
    })
}

/// `hasOpenAwaitedWork`: work the cut turn waited on (app-owned delegations report back alone).
fn has_open_awaited_work(records: &Records, provider_thread: &Value) -> bool {
    let id = str_field(provider_thread, "id");
    let open_item = records.turn_items.iter().any(|item| {
        if !is_active_work(str_field(item, "status")) {
            return false;
        }
        if item["type"] == "subagent"
            && item["origin"] == "app_owned"
            && (!item["childThreadId"].is_null() || item.get("remoteChild").is_some())
        {
            return false;
        }
        cancelled_turn_item_work(item, None).is_some_and(|work| {
            is_awaited_work(&work)
                && awaiting_provider_thread_id(item, &records.runs).as_deref() == id
        })
    });
    open_item
        || (provider_thread["ownerNodeId"].is_null()
            && provider_thread["pendingBackgroundTasks"]
                .as_array()
                .is_some_and(|tasks| {
                    tasks
                        .iter()
                        .any(|task| is_awaited_work(&cancelled_roster_task_work(task)))
                }))
}

/// `restartContinuationRun`: the run a restart should continue, if any. Settled runs need a live
/// session so stale crash records cannot wake them.
pub fn continuation_run(records: &Records, now_ms: i64) -> Option<Value> {
    let run = records
        .runs
        .iter()
        .filter(|run| run["status"] != "queued" && !never_started(run))
        .fold(None, |latest: Option<&Value>, run| match latest {
            Some(latest) if !ran_after(run, latest) => Some(latest),
            _ => Some(run),
        })?;
    let status = str_field(run, "status").unwrap_or_default();
    let prepared = status == "starting" && run.get("restartContinuationOfRunId").is_some();
    let settled = status == "completed" || status == "waiting";
    if status != "running" && !prepared && !settled {
        return None;
    }
    if blocked(records, run, now_ms, settled) {
        return None;
    }
    let live_turn_required = !prepared && !settled;
    let instance = str_field(run, "providerInstanceId");
    if str_field(&records.thread, "providerInstanceId") != instance {
        return None;
    }
    let provider_thread = records.provider_threads.iter().find(|thread| {
        !run["providerThreadId"].is_null() && thread["id"] == run["providerThreadId"]
    })?;
    let native = &provider_thread["nativeThreadRef"];
    let pt_status = str_field(provider_thread, "status");
    if provider_thread["appThreadId"] != records.thread["id"]
        || !provider_thread["ownerNodeId"].is_null()
        || str_field(provider_thread, "providerInstanceId") != instance
        || native["nativeId"].is_null()
        || native["strength"] != "strong"
        || native["driver"] != provider_thread["driver"]
        || (live_turn_required && pt_status != Some("active"))
        || matches!(pt_status, Some("closed" | "archived"))
    {
        return None;
    }
    // Adapters remain ready during turns; only stopped or failed sessions rule out liveness.
    let session = records.provider_sessions.iter().find(|session| {
        !provider_thread["providerSessionId"].is_null()
            && session["id"] == provider_thread["providerSessionId"]
    })?;
    if str_field(session, "providerInstanceId") != instance
        || session["driver"] != provider_thread["driver"]
        || (!prepared && matches!(str_field(session, "status"), Some("stopped" | "error")))
    {
        return None;
    }
    if settled {
        return has_open_awaited_work(records, provider_thread).then(|| run.clone());
    }
    if live_turn_required
        && !records.provider_turns.iter().any(|turn| {
            turn["providerThreadId"] == provider_thread["id"]
                && !run["activeAttemptId"].is_null()
                && turn["runAttemptId"] == run["activeAttemptId"]
                && turn["status"] == "running"
        })
    {
        return None;
    }
    Some(run.clone())
}

/// `continueThreadsAfterServerUpdate` for the thread's project (`resolveProjectSettings`).
pub fn continue_enabled(settings: &Map<String, Value>, project_id: Option<&str>) -> bool {
    let project = project_id.and_then(|id| {
        settings
            .get("projectSettingsOverrides")
            .and_then(|overrides| overrides.get(id))
            .and_then(|entry| entry.get("continueThreadsAfterServerUpdate"))
            .and_then(Value::as_bool)
    });
    project.unwrap_or_else(|| {
        settings
            .get("continueThreadsAfterServerUpdate")
            .and_then(Value::as_bool)
            .unwrap_or(true)
    })
}

fn effect(command_id: &str, thread_id: &str, run_id: &str, process_loss_count: i64) -> Effect {
    Effect {
        id: format!("effect:restart-continuation:{run_id}"),
        command_id: command_id.to_owned(),
        thread_id: thread_id.to_owned(),
        request: json!({
            "type": "provider-runtime.continue",
            "sourceRunId": run_id,
            "processLossCount": process_loss_count,
        }),
    }
}

/// The startup reconcile's continuation after a crash, committed with the reconcile's command.
/// Normal upgrades must not exhaust an unfinished turn's crash allowance, so only a cut
/// continuation adds the loss count its own continuation effect recorded.
pub fn continuation_effect(
    connection: &Connection,
    records: &Records,
    command_id: &str,
) -> rusqlite::Result<Option<Effect>> {
    let Some(run) = continuation_run(records, crate::time::now_ms()) else {
        return Ok(None);
    };
    let thread_id = str_field(&records.thread, "id").unwrap_or_default();
    let mut process_loss_count = 1;
    if let Some(previous) = str_field(&run, "restartContinuationOfRunId")
        && !matches!(str_field(&run, "status"), Some("completed" | "waiting"))
    {
        let request: Option<String> = connection
            .query_row(
                "SELECT payload_json FROM orchestration_v2_effect_outbox WHERE effect_id = ?1",
                [format!("effect:restart-continuation:{previous}")],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(request) = request.and_then(|text| serde_json::from_str::<Value>(&text).ok())
            && request["type"] == "provider-runtime.continue"
        {
            process_loss_count += request["processLossCount"].as_i64().unwrap_or(0);
        }
    }
    let run_id = str_field(&run, "id").unwrap_or_default();
    Ok(Some(effect(
        command_id,
        thread_id,
        run_id,
        process_loss_count,
    )))
}

/// `ProviderRuntimeRecoveryService.prepareForShutdown`: before sessions close, each thread whose
/// turn a stop is about to cut records the continuation the next start runs.
pub fn prepare_for_shutdown(
    connection: &Connection,
    settings: &Map<String, Value>,
) -> rusqlite::Result<Vec<Effect>> {
    let mut statement = connection.prepare(
        "SELECT thread_id FROM (
           SELECT bindings.thread_id
           FROM orchestration_v2_projection_provider_sessions AS sessions
           JOIN orchestration_v2_projection_provider_session_bindings AS bindings
             ON bindings.provider_session_id = sessions.provider_session_id
           WHERE sessions.status NOT IN ('stopped', 'error')
           UNION
           SELECT thread_id FROM orchestration_v2_projection_provider_sessions AS sessions
           WHERE status NOT IN ('stopped', 'error') AND thread_id IS NOT NULL
             AND NOT EXISTS (
               SELECT 1 FROM orchestration_v2_projection_provider_session_bindings AS bindings
               WHERE bindings.provider_session_id = sessions.provider_session_id
             )
         )
         WHERE thread_id IN (
           SELECT thread_id FROM orchestration_v2_projection_provider_threads
           WHERE status = 'active'
             OR CASE WHEN json_valid(payload_json)
               THEN json_array_length(payload_json, '$.pendingBackgroundTasks') > 0
               ELSE 0 END
           UNION
           SELECT thread_id FROM orchestration_v2_projection_turn_items
           WHERE type IN ('command_execution', 'dynamic_tool', 'subagent')
             AND status IN ('pending', 'running', 'waiting')
         )
         UNION
         SELECT thread_id FROM orchestration_v2_projection_runs
         WHERE status = 'starting'
           AND CASE WHEN json_valid(payload_json)
             THEN json_extract(payload_json, '$.restartContinuationOfRunId') IS NOT NULL
             ELSE 0 END",
    )?;
    let threads: Vec<String> = statement
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let now_ms = crate::time::now_ms();
    let mut effects = Vec::new();
    for thread_id in threads {
        let Some(mut records) = Records::load(connection, &thread_id)? else {
            continue;
        };
        if !continue_enabled(settings, str_field(&records.thread, "projectId")) {
            continue;
        }
        records.rewind_unaccepted_runs();
        records.restrict_to_recovery();
        let Some(run) = continuation_run(&records, now_ms) else {
            continue;
        };
        let run_id = str_field(&run, "id").unwrap_or_default();
        effects.push(effect(
            &format!("command:restart-prepare:{run_id}"),
            &thread_id,
            run_id,
            0,
        ));
    }
    Ok(effects)
}

/// `restartCancelledBackgroundWorkNote`: bounded entries to protect the context budget.
pub(super) fn background_work_note(work: &[Value], provider_exit: bool) -> String {
    let mut lines = vec![format!(
        "Note: {}, and this background work was cancelled before it finished. It will not report back on its own, so resume or restart what you still need and wait for its result:",
        if provider_exit {
            "the agent runtime process exited"
        } else {
            "the T3 server restarted"
        }
    )];
    for entry in work.iter().take(MAX_NOTE_ENTRIES) {
        lines.push(format!(
            "- {}: {}",
            str_field(entry, "kind").unwrap_or_default(),
            str_field(entry, "label").unwrap_or_default()
        ));
    }
    if work.len() > MAX_NOTE_ENTRIES {
        lines.push(format!("- and {} more", work.len() - MAX_NOTE_ENTRIES));
    }
    lines.join("\n")
}

/// `restartContinuationNote`: the lost work of the source and the continuations it continues,
/// until a completed turn proves an earlier note was delivered.
pub(super) fn continuation_note(
    source: &Value,
    runs: &[Value],
    attempts: &[Value],
    provider_turns: &[Value],
) -> (Vec<Value>, bool) {
    let mut runs_by_id: HashMap<&str, &Value> = HashMap::new();
    for run in runs {
        if let Some(id) = str_field(run, "id") {
            runs_by_id.entry(id).or_insert(run);
        }
    }
    let mut completed_attempts = HashSet::new();
    let mut cancelled_attempts = HashSet::new();
    for turn in provider_turns {
        let attempt = str_field(turn, "runAttemptId");
        match str_field(turn, "status") {
            Some("completed") => {
                completed_attempts.insert(attempt);
            }
            Some("cancelled") => {
                cancelled_attempts.insert(attempt);
            }
            _ => {}
        }
    }
    let completed_runs: HashSet<&str> = attempts
        .iter()
        .filter(|attempt| completed_attempts.contains(&str_field(attempt, "id")))
        .filter_map(|attempt| str_field(attempt, "runId"))
        .collect();
    let mut current = source;
    let mut work = lost_work(current);
    let mut visited = HashSet::from([str_field(current, "id").unwrap_or_default()]);
    while let Some(previous_id) = str_field(current, "restartContinuationOfRunId") {
        let id = str_field(current, "id").unwrap_or_default();
        let attempt = str_field(current, "activeAttemptId");
        if completed_runs.contains(id)
            || (attempt.is_some() && completed_attempts.contains(&attempt))
        {
            break;
        }
        let Some(previous) = runs_by_id.get(previous_id) else {
            break;
        };
        if !visited.insert(previous_id) {
            break;
        }
        current = previous;
        work = merge_work(&lost_work(current), &work);
    }
    let settled = is_note_source(current, |attempt| cancelled_attempts.contains(&attempt));
    (work, settled)
}

/// `restartStopRequested`: a Stop from the user, or from the parent that delegated the task,
/// that the restart cut short.
pub(super) fn stop_requested(
    connection: &Connection,
    records: &Records,
    source: &Value,
) -> rusqlite::Result<bool> {
    let thread_id = str_field(&records.thread, "id").unwrap_or_default();
    let stopped = |thread: &str, run: &str| -> rusqlite::Result<bool> {
        connection.query_row(
            "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_turn_items
               WHERE thread_id = ?1 AND run_id = ?2 AND type = 'run_interrupt_request'
                 AND status = 'completed')",
            [thread, run],
            |row| row.get(0),
        )
    };
    if stopped(thread_id, str_field(source, "id").unwrap_or_default())? {
        return Ok(true);
    }
    let lineage = &records.thread["lineage"];
    let forked = &records.thread["forkedFrom"];
    let task_id = str_field(source, "delegatedTaskId").or_else(|| {
        (forked["type"] == "node")
            .then(|| str_field(forked, "nodeId"))
            .flatten()
    });
    let (Some(parent), Some(task_id)) = (str_field(lineage, "parentThreadId"), task_id) else {
        return Ok(false);
    };
    if lineage["relationshipToParent"] != "subagent" {
        return Ok(false);
    }
    let task = super::delegation::subagents(connection, parent)
        .ok()
        .and_then(|tasks| tasks.into_iter().find(|task| task["id"] == task_id));
    // A settled task no longer owns later work in its thread.
    let Some(task) = task else { return Ok(false) };
    let Some(task_run) = str_field(&task, "runId") else {
        return Ok(false);
    };
    if !task["result"].is_null() || !is_active_work(str_field(&task, "status")) {
        return Ok(false);
    }
    stopped(parent, task_run)
}

/// What [`continue_restarted_run`] decided to send.
struct Continuation {
    command: Value,
}

fn decide_continuation(
    connection: &Connection,
    thread_id: &str,
    source_run_id: &str,
    process_loss_count: Option<i64>,
    provider_exit: bool,
    settings: &Map<String, Value>,
) -> rusqlite::Result<Option<Continuation>> {
    let message_id = format!("message:restart-continuation:{source_run_id}");
    let Some(records) = Records::load(connection, thread_id)? else {
        return Ok(None);
    };
    if !continue_enabled(settings, str_field(&records.thread, "projectId")) {
        return Ok(None);
    }
    let sent: bool = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_messages
           WHERE thread_id = ?1 AND message_id = ?2)",
        [thread_id, message_id.as_str()],
        |row| row.get(0),
    )?;
    if sent {
        return Ok(None);
    }
    let Some(source) = records.runs.iter().find(|run| run["id"] == source_run_id) else {
        return Ok(None);
    };
    let turns = &records.provider_turns;
    let now_ms = crate::time::now_ms();
    if !(is_restart_continuation_source(source, turns)
        || continuation_failed_before_prompt(source, turns))
        || blocked(
            &records,
            source,
            now_ms,
            is_restart_note_source(source, turns),
        )
    {
        return Ok(None);
    }
    if records.runs.iter().any(|run| {
        run["id"] != source["id"]
            && run["status"] != "queued"
            && !cancelled_before_start(run)
            && ran_after(run, source)
    }) {
        return Ok(None);
    }
    if records.thread["providerInstanceId"] != source["providerInstanceId"] {
        return Ok(None);
    }
    // A turn that keeps crashing the server would otherwise restart it forever.
    let mut chain = 0;
    let window_start = date_ms(source, "completedAt")
        .or_else(|| date_ms(source, "requestedAt"))
        .unwrap_or_default()
        - CONTINUATION_LOOP_WINDOW_MS;
    let mut run = Some(source);
    while let Some(current) = run {
        let Some(previous) = str_field(current, "restartContinuationOfRunId") else {
            break;
        };
        if chain >= MAX_CONTINUATION_CHAIN {
            break;
        }
        if date_ms(current, "requestedAt").unwrap_or_default() < window_start {
            break;
        }
        chain += 1;
        run = records
            .runs
            .iter()
            .find(|candidate| candidate["id"] == previous);
    }
    let exhausted = match process_loss_count {
        None => chain >= MAX_CONTINUATION_CHAIN,
        Some(count) => count > MAX_CONTINUATION_CHAIN,
    };
    if exhausted {
        eprintln!(
            "Not continuing a run restarted too many times in a row (thread {thread_id}, run {source_run_id})"
        );
        return Ok(None);
    }
    if stop_requested(connection, &records, source)? {
        return Ok(None);
    }
    if let Some(message) = str_field(source, "userMessageId")
        .map(|id| {
            super::sink::read_payload(
                connection,
                "orchestration_v2_projection_messages",
                "message_id",
                id,
            )
        })
        .transpose()?
        .flatten()
        && super::titles::is_maintenance(
            str_field(&message, "text").unwrap_or_default(),
            message["attachments"].as_array().map_or(0, Vec::len),
        )
    {
        return Ok(None);
    }
    let (work, settled) = continuation_note(
        source,
        &records.runs,
        &records.attempts,
        &records.provider_turns,
    );
    let note = (!work.is_empty()).then(|| background_work_note(&work, provider_exit));
    let text = match note {
        None => CONTINUE_PROMPT.to_owned(),
        Some(note) if settled => note,
        Some(note) => format!("{note}\n\n{CONTINUE_PROMPT}"),
    };
    let summary = if provider_exit {
        "The agent runtime exited and stopped background work"
    } else if settled {
        "T3 Code restarted and stopped background work"
    } else {
        "T3 Code restarted and resumed this turn"
    };
    Ok(Some(Continuation {
        command: json!({
            "type": "message.dispatch",
            "commandId": format!("command:restart-continuation:{source_run_id}"),
            "threadId": thread_id,
            "messageId": message_id,
            "text": text,
            "notification": {
                "source": {"kind": "system"},
                "outcome": "updated",
                "summary": summary,
                "detail": text,
            },
            "attachments": [],
            "modelSelection": source["modelSelection"],
            "dispatchMode": {"type": "start_immediately"},
            "createdBy": "agent",
            "creationSource": "server",
            "restartContinuationOfRunId": source_run_id,
        }),
    }))
}

/// `continueRestartedRun`, the `provider-runtime.continue` effect.
pub async fn continue_restarted_run(
    orchestrator: &Arc<Orchestrator>,
    thread_id: &str,
    request: &Value,
) -> Result<(), String> {
    let source_run_id = str_field(request, "sourceRunId")
        .unwrap_or_default()
        .to_owned();
    let process_loss_count = request["processLossCount"].as_i64();
    let provider_exit = request["cause"] == "provider_exit";
    let config = &orchestrator.engine.config;
    let settings =
        crate::host::settings::SettingsStore::new(config.settings_path(), config.secrets_dir())
            .get();
    let thread = thread_id.to_owned();
    let decided = orchestrator
        .engine
        .read(move |connection| {
            decide_continuation(
                connection,
                &thread,
                &source_run_id,
                process_loss_count,
                provider_exit,
                &settings,
            )
        })
        .await
        .map_err(|error| error.to_string())?;
    if let Some(continuation) = decided {
        Box::pin(orchestrator.dispatch_server_json(continuation.command))
            .await
            .map_err(|error| error.to_string())?;
    }
    // Declined child continuations still owe parent results; existing continuation runs settle
    // them instead (`recoverDelegatedTask` with `sourceRunId`).
    let source = str_field(request, "sourceRunId").unwrap_or_default();
    Box::pin(orchestrator.finalize_child(thread_id, Some(source), None)).await;
    Ok(())
}

/// The `message.dispatch` guard for a continuation (`dispatchMessage`): one that is stale (its
/// source no longer qualifies, or later work ran) is accepted without changing anything.
pub fn stale_continuation(
    connection: &Connection,
    thread: &Value,
    source_run_id: &str,
) -> rusqlite::Result<bool> {
    let thread_id = str_field(thread, "id").unwrap_or_default();
    let Some(records) = Records::load(connection, thread_id)? else {
        return Ok(true);
    };
    let Some(source) = records.runs.iter().find(|run| run["id"] == source_run_id) else {
        return Ok(true);
    };
    let turns = &records.provider_turns;
    Ok(!(is_restart_continuation_source(source, turns)
        || continuation_failed_before_prompt(source, turns))
        || !thread["archivedAt"].is_null()
        || !thread["deletedAt"].is_null()
        || thread["providerInstanceId"] != source["providerInstanceId"]
        || records.runs.iter().any(|run| {
            run["id"] != source["id"]
                && run["status"] != "queued"
                && !cancelled_before_start(run)
                && ran_after(run, source)
        }))
}

fn thread_ids(connection: &Connection, sql: &str) -> rusqlite::Result<Vec<String>> {
    let mut statement = connection.prepare(sql)?;
    let mut ids: Vec<String> = statement
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    ids.dedup();
    Ok(ids)
}

/// `getRecoveryThreadIds("subagent-results")`: app-owned delegated children whose task ended
/// without its result reaching the parent.
pub fn subagent_result_threads(connection: &Connection) -> rusqlite::Result<Vec<String>> {
    thread_ids(
        connection,
        "SELECT child.thread_id FROM orchestration_v2_projection_threads AS child
         WHERE CASE WHEN json_valid(child.payload_json) THEN
           json_extract(child.payload_json, '$.lineage.relationshipToParent') = 'subagent'
           AND json_extract(child.payload_json, '$.lineage.parentThreadId') IS NOT NULL
           AND json_extract(child.payload_json, '$.forkedFrom.type') = 'node'
           ELSE 0 END
           AND (EXISTS (
             SELECT 1 FROM orchestration_v2_projection_runs AS requested
             JOIN orchestration_v2_projection_subagents AS task
               ON task.subagent_id = json_extract(requested.payload_json, '$.delegatedTaskId')
             WHERE requested.thread_id = child.thread_id
               AND requested.status IN ('completed', 'interrupted', 'failed', 'cancelled', 'rolled_back')
               AND task.child_thread_id = child.thread_id
               AND json_extract(task.payload_json, '$.origin') = 'app_owned'
               AND json_extract(task.payload_json, '$.result') IS NULL
           ) OR (
             (SELECT status FROM orchestration_v2_projection_runs
              WHERE thread_id = child.thread_id
                AND NOT (status = 'queued' AND json_extract(payload_json, '$.queueHeld') IS 1)
              ORDER BY ordinal DESC LIMIT 1
             ) IN ('completed', 'interrupted', 'failed', 'cancelled', 'rolled_back')
             AND NOT EXISTS (
               SELECT 1 FROM orchestration_v2_projection_context_transfers
               WHERE source_thread_id = child.thread_id
                 AND target_thread_id = json_extract(child.payload_json, '$.lineage.parentThreadId')
                 AND type = 'subagent_result'
           )))",
    )
}

/// `getRecoveryThreadIds("delegated-completions")`: threads with a reserved completion wake.
pub fn delegated_completion_threads(connection: &Connection) -> rusqlite::Result<Vec<String>> {
    thread_ids(
        connection,
        "SELECT DISTINCT thread_id FROM orchestration_v2_projection_runs
         WHERE CASE WHEN json_valid(payload_json)
           THEN json_type(payload_json, '$.delegatedCompletion.delivery') = 'object'
           ELSE 0 END
         ORDER BY thread_id",
    )
}

/// The ended runs that carried a thread's current completion wakes; only these settle a cohort.
pub fn terminal_delivery_runs(
    connection: &Connection,
    thread_id: &str,
) -> rusqlite::Result<Vec<String>> {
    let runs = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_runs WHERE thread_id = ?1
         ORDER BY ordinal",
        thread_id,
    )?;
    let open: HashSet<&str> = runs
        .iter()
        .filter_map(|run| str_field(&run["delegatedCompletion"]["delivery"], "messageId"))
        .collect();
    Ok(runs
        .iter()
        .filter(|run| {
            super::delivery::task_terminal_status(str_field(run, "status").unwrap_or_default())
                .is_some()
                && str_field(run, "userMessageId").is_some_and(|id| open.contains(id))
        })
        .filter_map(|run| str_field(run, "id").map(str::to_owned))
        .collect())
}
