//! Threads stopped by a provider's usage limit (`usageLimitRecovery.ts`,
//! `UsageLimitRecoveryWorker.ts` and the `limitRecovery` rules of `Orchestrator.ts`): the worker
//! arms a failed run for its reset as the settings ask, and sends "Continue where you left off."
//! once the reset has passed.

use std::sync::Arc;
use std::time::Duration;

use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};

use super::commands::{latest_executed_run, run_interrupted};
use super::engine::{Published, Refusal};
use super::mutations::{Cmd, canonical_thread, load_thread, runs};
use super::queue_hold::root_failure;
use super::runtime::Orchestrator;
use super::sink::Event;
use super::{date_ms, ids, parse_payload, str_field};
use crate::time::{now_iso, now_ms, parse_iso};

/// A reset further behind than this no longer arms a thread.
pub const MAX_OVERDUE_ARM_MS: i64 = 24 * 60 * 60 * 1000;

const TICK: Duration = Duration::from_secs(5);

fn sql(error: rusqlite::Error) -> Refusal {
    Refusal(error.to_string())
}

#[derive(Clone, Copy)]
pub struct Preferences {
    pub auto_resume: bool,
    pub snooze: bool,
}

impl Preferences {
    pub fn read(settings: &Map<String, Value>) -> Self {
        let on = |key: &str| settings.get(key) == Some(&json!(true));
        Self {
            auto_resume: on("autoResumeLimitedThreads"),
            snooze: on("snoozeLimitedThreads"),
        }
    }
}

/// A thread whose last run stopped on a usage limit with a reset after it ended.
#[derive(Debug, Clone)]
pub struct Candidate {
    thread: Value,
    run_id: String,
    completed_at: Option<String>,
    reset_at: String,
}

/// `getLimitRecoveryCandidates`: threads to arm, and armed ones due for their resume.
pub fn candidates(
    connection: &Connection,
    now: &str,
    preferences: Preferences,
    only: Option<&str>,
    include_pending: bool,
) -> rusqlite::Result<Vec<Candidate>> {
    let mut statement = connection.prepare(
        "SELECT t.payload_json, r.run_id, r.completed_at,
           json_extract(item.payload_json, '$.failure.resetAt'),
           json_extract(item.payload_json, '$.failure.message'),
           (SELECT json_extract(session.payload_json, '$.lastError')
            FROM orchestration_v2_projection_provider_session_bindings binding
            CROSS JOIN orchestration_v2_projection_provider_sessions session
              ON session.provider_session_id = binding.provider_session_id
            WHERE binding.thread_id = t.thread_id
              AND session.provider_instance_id = t.provider_instance_id
            ORDER BY session.updated_at DESC, session.provider_session_id DESC LIMIT 1)
         FROM orchestration_v2_projection_threads t
         JOIN orchestration_v2_projection_runs r ON r.run_id = (
           SELECT latest.run_id FROM orchestration_v2_projection_runs latest
           WHERE latest.thread_id = t.thread_id AND latest.status <> 'queued'
             AND NOT (latest.status = 'cancelled'
               AND json_extract(latest.payload_json, '$.startedAt') IS NULL)
           ORDER BY latest.completed_at IS NULL DESC, latest.completed_at DESC,
             latest.ordinal DESC, latest.run_id DESC
           LIMIT 1) AND r.status = 'failed'
         JOIN orchestration_v2_projection_turn_items item ON item.turn_item_id = (
           SELECT error.turn_item_id FROM orchestration_v2_projection_turn_items error
           WHERE error.thread_id = t.thread_id AND error.run_id = r.run_id
             AND error.type = 'error' AND error.status = 'failed'
             AND error.node_id IS json_extract(r.payload_json, '$.rootNodeId')
           ORDER BY error.updated_at DESC, error.ordinal DESC, error.turn_item_id DESC
           LIMIT 1)
         WHERE t.deleted_at IS NULL AND t.archived_at IS NULL
           AND (?1 IS NULL OR t.thread_id = ?1)
           AND t.provider_instance_id = r.provider_instance_id
           -- Runs every few seconds: only threads with such a failure reach the lookups above.
           AND t.thread_id IN (
             SELECT failure.thread_id FROM orchestration_v2_projection_turn_items failure
             WHERE failure.type = 'error' AND failure.status = 'failed'
               AND CASE WHEN json_valid(failure.payload_json) THEN
                 json_extract(failure.payload_json, '$.failure.class') = 'usage_limit'
                 ELSE 0 END)
           AND json_extract(t.payload_json, '$.settledOverride') IS NOT 'settled'
           AND json_extract(item.payload_json, '$.failure.class') = 'usage_limit'
           AND json_extract(item.payload_json, '$.failure.resetAt') IS NOT NULL
           AND julianday(json_extract(item.payload_json, '$.failure.resetAt'))
             > julianday(COALESCE(r.completed_at, json_extract(t.payload_json, '$.updatedAt')))
           AND ((json_extract(t.payload_json, '$.limitRecovery.runId') IS r.run_id
               AND json_extract(t.payload_json, '$.limitRecovery.resetAt')
                 IS json_extract(item.payload_json, '$.failure.resetAt')
               AND json_extract(t.payload_json, '$.limitRecovery.autoResume') = 1
               AND (?5 OR (
                 julianday(json_extract(item.payload_json, '$.failure.resetAt')) <= julianday(?2)
                 AND (json_extract(t.payload_json, '$.snoozedUntil') IS NULL
                   OR julianday(json_extract(t.payload_json, '$.snoozedUntil')) <= julianday(?2)))))
             OR ((json_extract(t.payload_json, '$.limitRecovery.runId') IS NOT r.run_id
                 OR json_extract(t.payload_json, '$.limitRecovery.resetAt')
                   IS NOT json_extract(item.payload_json, '$.failure.resetAt'))
               AND (?3 OR (?4 AND
                 julianday(json_extract(item.payload_json, '$.failure.resetAt')) > julianday(?2)))
               -- A subagent of a settled, archived or deleted parent is abandoned work.
               AND NOT EXISTS (
                 SELECT 1 FROM orchestration_v2_projection_threads parent
                 WHERE json_extract(t.payload_json, '$.lineage.relationshipToParent') = 'subagent'
                   AND parent.thread_id = json_extract(t.payload_json, '$.lineage.parentThreadId')
                   AND (json_extract(parent.payload_json, '$.settledOverride') = 'settled'
                     OR json_extract(parent.payload_json, '$.archivedAt') IS NOT NULL
                     OR parent.deleted_at IS NOT NULL))))
           AND NOT EXISTS (
             SELECT 1 FROM orchestration_v2_projection_runtime_requests request
             WHERE request.thread_id = t.thread_id AND request.status = 'pending')
         ORDER BY t.thread_id",
    )?;
    let rows = statement.query_map(
        params![
            only,
            now,
            preferences.auto_resume,
            preferences.snooze,
            include_pending
        ],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        },
    )?;
    let mut found = Vec::new();
    for row in rows {
        let (thread, run_id, completed_at, reset_at, message, session_error) = row?;
        // `threadErrorSummary`: a later session error is what the thread shows, not the limit.
        if session_error.is_some() && session_error != message {
            continue;
        }
        found.push(Candidate {
            thread: parse_payload(&thread)?,
            run_id,
            completed_at,
            reset_at,
        });
    }
    Ok(found)
}

/// `limitRecoveryCommand`: arm the thread for its reset, or resume it once that has passed.
pub fn command(candidate: &Candidate, preferences: Preferences, now_ms: i64) -> Option<Value> {
    let Candidate {
        thread,
        run_id,
        completed_at,
        reset_at,
    } = candidate;
    let reset_ms = parse_iso(reset_at)?;
    let ended = completed_at
        .as_deref()
        .and_then(parse_iso)
        .or_else(|| date_ms(thread, "updatedAt"))
        .unwrap_or(i64::MIN);
    // An already-expired window reported with a fresh failure cannot start a retry loop.
    if reset_ms <= ended {
        return None;
    }
    let thread_id = str_field(thread, "id")?;
    let identity = format!("{thread_id}:{run_id}:{reset_ms}");
    let recovery = &thread["limitRecovery"];
    if recovery["runId"] != run_id.as_str() || recovery["resetAt"] != reset_at.as_str() {
        if now_ms - reset_ms > MAX_OVERDUE_ARM_MS
            || (!preferences.auto_resume && (!preferences.snooze || reset_ms <= now_ms))
        {
            return None;
        }
        return Some(json!({
            "type": "thread.metadata.update",
            "commandId": format!("limit-arm:{identity}"),
            "threadId": thread_id,
            "limitRecovery": {
                "runId": run_id,
                "resetAt": reset_at,
                "autoResume": preferences.auto_resume,
                "snooze": preferences.snooze && reset_ms > now_ms,
            },
        }));
    }
    if recovery["autoResume"] != true
        || reset_ms > now_ms
        || date_ms(thread, "snoozedUntil").is_some_and(|until| until > now_ms)
    {
        return None;
    }
    let request = str_field(recovery, "requestId");
    let id = format!("limit-resume:{identity}:{}", request.unwrap_or("legacy"));
    let mut resume = json!({
        "type": "message.dispatch",
        "commandId": id,
        "messageId": id,
        "threadId": thread_id,
        "usageLimitContinuationOfRunId": run_id,
        "text": "Continue where you left off.",
        "attachments": [],
        "dispatchMode": {"type": "start_immediately"},
        "createdBy": "agent",
        "creationSource": "server",
    });
    if let Some(request) = request {
        resume["usageLimitRecoveryRequestId"] = json!(request);
    }
    Some(resume)
}

/// `getLimitRecoveryWakeAt`: the next reset or snooze end an armed thread waits for.
fn wake_at(connection: &Connection, now: &str) -> rusqlite::Result<Option<i64>> {
    connection.query_row(
        "SELECT MIN(at) FROM (
           SELECT MIN(CASE WHEN julianday(reset_at) > julianday(?1)
               THEN CAST(ROUND((julianday(reset_at) - 2440587.5) * 86400000) AS INTEGER) END) AS at
           FROM (SELECT json_extract(payload_json, '$.limitRecovery.resetAt') AS reset_at
             FROM orchestration_v2_projection_threads
             WHERE deleted_at IS NULL AND json_extract(payload_json, '$.limitRecovery.autoResume') = 1)
           UNION ALL
           SELECT MIN(CASE WHEN julianday(snoozed_until) > julianday(?1)
               THEN CAST(ROUND((julianday(snoozed_until) - 2440587.5) * 86400000) AS INTEGER) END)
           FROM (SELECT json_extract(payload_json, '$.snoozedUntil') AS snoozed_until
             FROM orchestration_v2_projection_threads
             WHERE deleted_at IS NULL AND json_extract(payload_json, '$.limitRecovery.autoResume') = 1)
         )",
        [now],
        |row| row.get(0),
    )
}

/// The run a usage limit stopped last, with its failure (`usageLimitBlockedRun`).
fn blocked_run(
    connection: &Connection,
    thread_id: &str,
) -> Result<Option<(Value, Value)>, Refusal> {
    let runs = runs(connection, thread_id)?;
    let Some(run) = latest_executed_run(&runs) else {
        return Ok(None);
    };
    Ok(root_failure(connection, run)?
        .filter(|failure| failure["class"] == "usage_limit")
        .map(|failure| (run.clone(), failure)))
}

fn waits_on_request(connection: &Connection, thread_id: &str) -> Result<bool, Refusal> {
    connection
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_runtime_requests
               WHERE thread_id = ?1 AND status = 'pending')",
            [thread_id],
            |row| row.get(0),
        )
        .map_err(sql)
}

/// Why `thread.metadata.update` cannot configure the recovery it names.
pub fn check_update(
    connection: &Connection,
    thread: &Value,
    update: &Value,
    now_ms: i64,
) -> Result<(), Refusal> {
    if update.is_null() {
        return Ok(());
    }
    let refuse = |message: &str| Err(Refusal(message.to_owned()));
    let reset = str_field(update, "resetAt").and_then(parse_iso);
    if update["snooze"] == true && reset.is_some_and(|at| at <= now_ms) {
        return refuse("The reset time has passed. Retry the thread manually.");
    }
    if thread["settledOverride"] == "settled" {
        return refuse("The thread is settled. Un-settle it to resume at the reset.");
    }
    let thread_id = str_field(thread, "id").unwrap_or_default();
    let applies = match (reset, blocked_run(connection, thread_id)?) {
        (Some(reset), Some((run, failure))) => {
            let ended = date_ms(&run, "completedAt").or_else(|| date_ms(&run, "requestedAt"));
            run["id"] == update["runId"]
                && failure["resetAt"] == update["resetAt"]
                && ended.is_none_or(|ended| reset > ended)
        }
        _ => false,
    };
    if !applies || !thread["archivedAt"].is_null() || waits_on_request(connection, thread_id)? {
        return refuse("The provider limit changed before recovery could be configured.");
    }
    Ok(())
}

/// The thread after `thread.metadata.update` sets or clears its recovery.
pub fn apply_update(thread: &mut Value, cmd: &Cmd<'_>, now: &str) {
    let Some(update) = cmd.value.get("limitRecovery") else {
        return;
    };
    let now_ms = parse_iso(now).unwrap_or_default();
    let before = thread["limitRecovery"].clone();
    let previous = (before["runId"] == update["runId"] && before["resetAt"] == update["resetAt"])
        .then_some(&before);
    let recovery = if update.is_null() {
        Value::Null
    } else {
        let choice = |key: &str| {
            update
                .get(key)
                .or_else(|| previous.and_then(|before| before.get(key)))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        };
        json!({
            "runId": update["runId"],
            "resetAt": update["resetAt"],
            "autoResume": choice("autoResume"),
            "snooze": choice("snooze"),
            "requestId": cmd.id,
        })
    };
    if recovery["snooze"] == true && date_ms(&recovery, "resetAt").is_some_and(|at| at > now_ms) {
        thread["snoozedUntil"] = recovery["resetAt"].clone();
        thread["snoozedAt"] = json!(now);
    } else if before["snooze"] == true
        && date_ms(thread, "snoozedUntil").is_some()
        && date_ms(thread, "snoozedUntil") == date_ms(&before, "resetAt")
    {
        thread["snoozedUntil"] = Value::Null;
        thread["snoozedAt"] = Value::Null;
        thread["lastSnoozeWakeAt"] = json!(now);
    }
    thread["limitRecovery"] = recovery;
}

/// Whether the user can still resume the thread from the run they saw stopped.
pub fn check_manual(
    connection: &Connection,
    thread_id: &str,
    source_run_id: &str,
    immediate: bool,
) -> Result<(), Refusal> {
    let thread = load_thread(connection, thread_id)?;
    let runs = runs(connection, thread_id)?;
    let source = latest_executed_run(&runs).filter(|run| run["id"] == source_run_id);
    let resumable = match source {
        Some(run) if run["status"] == "interrupted" => true,
        Some(run) => {
            root_failure(connection, run)?.is_some_and(|failure| failure["class"] == "usage_limit")
        }
        None => false,
    };
    if !immediate
        || !resumable
        || !thread["archivedAt"].is_null()
        || !thread["deletedAt"].is_null()
        || waits_on_request(connection, thread_id)?
    {
        return Err(Refusal(
            "This thread can no longer be resumed from that run.".to_owned(),
        ));
    }
    Ok(())
}

/// A resume that no longer applies gets an accepted receipt without starting work: the event that
/// records it. A thread merely held (another provider, a request, a snooze) keeps its recovery
/// under a fresh request id, so the worker can send again.
pub fn stale_resume(
    connection: &Connection,
    thread_id: &str,
    command_id: &str,
    source_run_id: &str,
    request_id: Option<&str>,
) -> Result<Option<Event>, Refusal> {
    let mut thread = load_thread(connection, thread_id)?;
    let now = now_iso();
    let now_ms = parse_iso(&now).unwrap_or_default();
    let blocked = blocked_run(connection, thread_id)?;
    let recovery = thread["limitRecovery"].clone();
    let requested = str_field(&recovery, "requestId") == request_id;
    let waiting = waits_on_request(connection, thread_id)?;
    let snoozed = date_ms(&thread, "snoozedUntil").is_some_and(|until| until > now_ms);
    let run_instance = blocked
        .as_ref()
        .map_or(Value::Null, |(run, _)| run["providerInstanceId"].clone());
    let moved = thread["providerInstanceId"] != run_instance;
    let shows_limit = !candidates(
        connection,
        &now,
        Preferences {
            auto_resume: true,
            snooze: true,
        },
        Some(thread_id),
        true,
    )
    .map_err(sql)?
    .is_empty();
    let applies = blocked.as_ref().is_some_and(|(run, failure)| {
        run["id"] == source_run_id
            && recovery["autoResume"] == true
            && requested
            && recovery["runId"] == run["id"]
            && recovery["resetAt"] == failure["resetAt"]
            && date_ms(&recovery, "resetAt").is_some_and(|at| at <= now_ms)
    }) && shows_limit
        && thread["archivedAt"].is_null()
        && thread["deletedAt"].is_null()
        && thread["settledOverride"] != "settled"
        && !moved
        && !waiting
        && !snoozed;
    if applies {
        return Ok(None);
    }
    if recovery["autoResume"] == true
        && requested
        && recovery["runId"] == source_run_id
        && (moved || waiting || snoozed)
    {
        thread["limitRecovery"]["requestId"] = json!(command_id);
    }
    Ok(Some(Event::new(
        thread_id,
        "thread.metadata-updated",
        &now,
        canonical_thread(thread),
    )))
}

/// `holdStoppedThread`: a Stop also cancels the resume a usage limit armed, or would arm.
pub fn disarm(
    connection: &Connection,
    thread_id: &str,
    command_id: &str,
    now: &str,
) -> Result<Option<Event>, Refusal> {
    let mut thread = load_thread(connection, thread_id)?;
    let stored = thread["limitRecovery"].clone();
    let mut recovery = stored.clone();
    if let Some((run, failure)) = blocked_run(connection, thread_id)?
        && str_field(&failure, "resetAt").and_then(parse_iso).is_some()
        && (recovery["runId"] != run["id"] || recovery["resetAt"] != failure["resetAt"])
    {
        recovery = json!({
            "runId": run["id"],
            "resetAt": failure["resetAt"],
            "autoResume": false,
            "snooze": false,
        });
    }
    if !recovery.is_object() || (recovery == stored && recovery["autoResume"] != true) {
        return Ok(None);
    }
    recovery["autoResume"] = json!(false);
    recovery["requestId"] = json!(command_id);
    thread["limitRecovery"] = recovery;
    thread["updatedAt"] = json!(now);
    Ok(Some(Event::new(
        thread_id,
        "thread.metadata-updated",
        now,
        canonical_thread(thread),
    )))
}

/// A delegated thread that will resume by itself is not settled automatically.
pub fn awaits_resume(
    connection: &Connection,
    thread: &Value,
    settings: &Map<String, Value>,
    now: &str,
) -> Result<bool, Refusal> {
    let thread_id = str_field(thread, "id").unwrap_or_default();
    let delegated = thread["lineage"]["relationshipToParent"] == "subagent"
        && thread["creationSource"] != "provider";
    let Some((run, _)) = blocked_run(connection, thread_id)?.filter(|_| delegated) else {
        return Ok(false);
    };
    if run["providerInstanceId"] != thread["providerInstanceId"] {
        return Ok(false);
    }
    let preferences = Preferences::read(settings);
    let found = candidates(connection, now, preferences, Some(thread_id), true).map_err(sql)?;
    let Some(candidate) = found.first() else {
        return Ok(false);
    };
    let recovery = &candidate.thread["limitRecovery"];
    if recovery["autoResume"] == true
        && recovery["runId"] == candidate.run_id.as_str()
        && recovery["resetAt"] == candidate.reset_at.as_str()
    {
        return Ok(true);
    }
    let arm = command(candidate, preferences, parse_iso(now).unwrap_or_default());
    Ok(
        arm.is_some_and(|arm| arm["limitRecovery"]["autoResume"] == true)
            && !run_interrupted(connection, thread_id, &candidate.run_id)?,
    )
}

/// What the sweep's arm becomes under the thread's lock (`autoArmLimitRecovery`): nothing when a
/// Stop or the user's own choice came first, and an arm without resume when a Stop reached the run
/// before its failure landed.
fn decide_arm(connection: &Connection, arm: &Value) -> Result<Option<Value>, Refusal> {
    let thread_id = str_field(arm, "threadId").unwrap_or_default();
    let wanted = &arm["limitRecovery"];
    let current = &load_thread(connection, thread_id)?["limitRecovery"];
    if current["runId"] == wanted["runId"] && current["resetAt"] == wanted["resetAt"] {
        return Ok(None);
    }
    let mut arm = arm.clone();
    let command_id = str_field(&arm, "commandId").unwrap_or_default();
    // A consumed receipt cannot restore an arm rejected or cleared by earlier settlement.
    if super::provider_gate::has_receipt(connection, command_id).map_err(sql)? {
        arm["commandId"] = json!(format!(
            "command:fixture:usage-limit-recovery:retry-arm:{}",
            ids::uuid()
        ));
    }
    let run_id = str_field(&arm["limitRecovery"], "runId")
        .unwrap_or_default()
        .to_owned();
    if run_interrupted(connection, thread_id, &run_id)? {
        arm["limitRecovery"]["autoResume"] = json!(false);
        arm["limitRecovery"]["snooze"] = json!(false);
    }
    Ok(Some(arm))
}

impl Orchestrator {
    /// One pass over the limited threads; whether it had anything to do.
    async fn sweep_limits(&self) -> Result<(bool, Option<i64>), String> {
        let preferences = Preferences::read(&self.settings());
        let now = now_iso();
        let at = now.clone();
        let (found, wake) = self
            .engine
            .read(move |connection| {
                Ok((
                    candidates(connection, &at, preferences, None, false)?,
                    wake_at(connection, &at)?,
                ))
            })
            .await
            .map_err(|error| error.to_string())?;
        let mut acted = false;
        for candidate in found {
            let Some(mut wanted) =
                command(&candidate, preferences, parse_iso(&now).unwrap_or_default())
            else {
                continue;
            };
            acted = true;
            if wanted["type"] == "thread.metadata.update" {
                let decided = self
                    .engine
                    .read(move |connection| Ok(decide_arm(connection, &wanted)))
                    .await
                    .map_err(|error| error.to_string())?;
                match decided {
                    Ok(Some(arm)) => wanted = arm,
                    Ok(None) => continue,
                    Err(refusal) => {
                        eprintln!("usage-limit recovery: {}", refusal.0);
                        continue;
                    }
                }
            }
            if let Err(error) = Box::pin(self.dispatch_server_json(wanted)).await {
                eprintln!("usage-limit recovery: {error}");
            }
        }
        Ok((acted, wake))
    }

    /// `UsageLimitRecoveryWorker`: sweeps when something about a thread, a run or the settings
    /// changed, and when an armed reset comes due.
    pub(super) async fn recover_limited_threads(self: Arc<Self>) {
        let mut updates = self.engine.subscribe();
        let mut settings = None;
        let mut due = Some(i64::MIN);
        loop {
            tokio::time::sleep(TICK).await;
            if self
                .engine
                .stopping
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return;
            }
            loop {
                use tokio::sync::broadcast::error::TryRecvError;
                match updates.try_recv() {
                    Ok(published) => {
                        if let Published::Thread { events, .. } = &*published
                            && events.iter().any(|stored| affects_recovery(&stored.event))
                        {
                            due = Some(i64::MIN);
                        }
                    }
                    Err(TryRecvError::Lagged(_)) => due = Some(i64::MIN),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Closed) => return,
                }
            }
            let current = Preferences::read(&self.settings());
            let current = (current.auto_resume, current.snooze);
            if settings.replace(current) != Some(current) {
                due = Some(i64::MIN);
            }
            if due.is_none_or(|at| at > now_ms()) {
                continue;
            }
            due = match self.sweep_limits().await {
                // A sweep that acted looks again on the next tick.
                Ok((true, _)) => Some(i64::MIN),
                Ok((false, wake)) => wake,
                Err(error) => {
                    eprintln!("usage-limit recovery failed: {error}");
                    Some(i64::MIN)
                }
            };
        }
    }
}

fn affects_recovery(event: &Event) -> bool {
    event.kind.starts_with("thread.")
        || matches!(
            event.kind,
            "run.created" | "run.updated" | "runtime-request.updated"
        )
        || event.kind.starts_with("provider-session.")
        || (event.kind == "turn-item.updated" && event.payload["type"] == "error")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(recovery: Value) -> Candidate {
        Candidate {
            thread: json!({"id": "t1", "limitRecovery": recovery}),
            run_id: "r1".into(),
            completed_at: Some("2026-01-01T10:00:00.000Z".into()),
            reset_at: "2026-01-01T12:00:00.000Z".into(),
        }
    }

    #[test]
    fn a_limited_run_is_armed_once_and_resumed_after_its_reset() {
        let at = |text: &str| parse_iso(text).unwrap();
        let both = Preferences {
            auto_resume: true,
            snooze: true,
        };
        let before = at("2026-01-01T11:00:00.000Z");
        let after = at("2026-01-01T12:00:00.000Z");
        let arm = command(&candidate(Value::Null), both, before).unwrap();
        assert_eq!(arm["type"], "thread.metadata.update");
        assert_eq!(arm["limitRecovery"]["snooze"], true);
        // Two days late, nothing starts by itself.
        assert!(
            command(
                &candidate(Value::Null),
                both,
                after + 2 * MAX_OVERDUE_ARM_MS
            )
            .is_none()
        );

        let armed = candidate(json!({"runId": "r1", "resetAt": "2026-01-01T12:00:00.000Z",
            "autoResume": true, "snooze": false, "requestId": "q1"}));
        assert!(command(&armed, both, before).is_none());
        let resume = command(&armed, both, after).unwrap();
        assert_eq!(resume["usageLimitContinuationOfRunId"], "r1");
        assert_eq!(resume["usageLimitRecoveryRequestId"], "q1");
        assert_eq!(resume["createdBy"], "agent");
    }
}
