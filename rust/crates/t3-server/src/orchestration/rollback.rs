//! `CheckpointRollbackService.execute` for an accepted `checkpoint.rollback`: the provider
//! conversation moves back to the checkpoint and the later runs are marked rolled back. File
//! restore is refused when the rollback is decided, so only the conversation rewinds here.

use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};

use super::sink::{Event, read_payload};
use super::{parse_payload, str_field};
use crate::time::now_iso;

/// What `getCheckpointRollbackContext` reads, already validated for a conversation rewind.
pub struct Prepared {
    pub thread_id: String,
    pub provider_thread: Value,
    pub cwd: String,
    pub target_ordinal: i64,
    pub runs_to_rollback: Vec<Value>,
    root_nodes: Vec<Value>,
    stale_checkpoints: Vec<Value>,
    discarded_plans: Vec<Value>,
    discarded_handoffs: Vec<Value>,
    /// The provider never started a native conversation, so there is nothing to rewind.
    provider_never_started: bool,
}

impl Prepared {
    /// Whether the provider conversation itself has to move (`session.rollbackThread`).
    pub fn rewinds_provider(&self) -> bool {
        !self.runs_to_rollback.is_empty() && !self.provider_never_started
    }
}

/// Why the rollback could not run (`CheckpointRollbackExecutionError.reason`).
#[derive(Debug)]
pub struct Invalid(pub &'static str);

fn payloads(
    connection: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> rusqlite::Result<Vec<Value>> {
    let mut statement = connection.prepare(sql)?;
    let rows = statement.query_map(params, |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        if let Ok(value) = parse_payload(&row?) {
            out.push(value);
        }
    }
    Ok(out)
}

fn id_list(values: &[Value], key: &str) -> String {
    json!(
        values
            .iter()
            .filter_map(|value| str_field(value, key))
            .collect::<Vec<_>>()
    )
    .to_string()
}

/// Loads and validates the rollback (`getCheckpointRollbackContext` and the checks `execute` makes
/// before it touches the provider). `None`: the thread is gone and there is nothing to do.
pub fn prepare(
    connection: &Connection,
    thread_id: &str,
    request: &Value,
) -> Result<Option<Prepared>, Invalid> {
    let read =
        |table: &str, key: &str, id: &str| read_payload(connection, table, key, id).ok().flatten();
    let Some(thread) = read(
        "orchestration_v2_projection_threads",
        "thread_id",
        thread_id,
    ) else {
        return Ok(None);
    };
    if thread.get("deletedAt").is_some_and(|d| !d.is_null()) {
        return Ok(None);
    }
    let invalid = Invalid("rollback-target-invalid");
    let provider_thread_id = str_field(request, "providerThreadId").unwrap_or_default();
    let checkpoint_id = str_field(request, "checkpointId").unwrap_or_default();
    let scope_id = str_field(request, "scopeId").unwrap_or_default();
    let provider_thread = read(
        "orchestration_v2_projection_provider_threads",
        "provider_thread_id",
        provider_thread_id,
    );
    let checkpoint = read(
        "orchestration_v2_projection_checkpoints",
        "checkpoint_id",
        checkpoint_id,
    )
    .filter(|c| str_field(c, "threadId") == Some(thread_id));
    let scope = read(
        "orchestration_v2_projection_checkpoint_scopes",
        "scope_id",
        scope_id,
    )
    .filter(|s| str_field(s, "threadId") == Some(thread_id));
    let has_active_run: bool = connection
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_runs
               WHERE thread_id = ?1 AND status IN ('running', 'waiting'))",
            [thread_id],
            |row| row.get(0),
        )
        .unwrap_or(false);
    if has_active_run {
        return Err(invalid);
    }
    let (Some(provider_thread), Some(checkpoint), Some(scope)) =
        (provider_thread, checkpoint, scope)
    else {
        return Err(invalid);
    };
    let restore_files = request["restoreFiles"].as_bool() != Some(false);
    let status = str_field(&checkpoint, "status").unwrap_or_default();
    if provider_thread["providerSessionId"].is_null()
        || scope["repositoryPath"].is_string()
        || str_field(&checkpoint, "scopeId") != str_field(&scope, "id")
        || !(status == "ready" || (!restore_files && matches!(status, "error" | "missing")))
    {
        return Err(invalid);
    }
    if str_field(&provider_thread, "id") != str_field(&thread, "activeProviderThreadId")
        || str_field(&provider_thread, "providerInstanceId")
            != str_field(&thread["modelSelection"], "instanceId")
    {
        return Err(Invalid("active-provider-changed"));
    }
    // Decided rollbacks never restore files; one that would is refused at decision time.
    if restore_files {
        return Err(Invalid("shared-workspace"));
    }
    let target_ordinal = checkpoint["appRunOrdinal"]
        .as_i64()
        .or_else(|| checkpoint["ordinalWithinScope"].as_i64())
        .unwrap_or_default();
    let sql_error = |_| Invalid("unexpected-failure");
    let target_attempt: Option<(String, Option<String>)> = connection
        .query_row(
            "SELECT attempt.attempt_id, attempt.provider_turn_id
             FROM orchestration_v2_projection_run_attempts AS attempt
             JOIN orchestration_v2_projection_runs AS run
               ON attempt.attempt_id = json_extract(run.payload_json, '$.activeAttemptId')
             WHERE run.thread_id = ?1 AND run.ordinal = ?2
               AND run.status != 'rolled_back' AND attempt.thread_id = ?1",
            rusqlite::params![thread_id, target_ordinal],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(sql_error)?;
    let runs_to_rollback = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_runs
         WHERE thread_id = ?1 AND ordinal > ?2
           AND status IN ('completed', 'interrupted', 'failed', 'cancelled')
         ORDER BY ordinal ASC",
        rusqlite::params![thread_id, target_ordinal],
    )
    .map_err(sql_error)?;
    let rolled_back_attempts: Vec<String> = {
        let mut statement = connection
            .prepare(
                "SELECT attempt.attempt_id FROM orchestration_v2_projection_run_attempts AS attempt
                 JOIN orchestration_v2_projection_runs AS run ON run.run_id = attempt.run_id
                 WHERE run.thread_id = ?1 AND run.status = 'rolled_back'
                   AND attempt.thread_id = ?1",
            )
            .map_err(sql_error)?;
        statement
            .query_map([thread_id], |row| row.get(0))
            .map_err(sql_error)?
            .filter_map(Result::ok)
            .collect()
    };
    let stale_checkpoints = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_checkpoints
         WHERE thread_id = ?1 AND status = 'ready'
           AND ((scope_id = ?2 AND app_run_ordinal > ?3)
             OR (ordinal_within_scope > ?3 AND scope_id IN (
               SELECT scope_id FROM orchestration_v2_projection_checkpoint_scopes
               WHERE thread_id = ?1 AND kind = 'manual')))
         ORDER BY scope_id = ?2 DESC, scope_id ASC, ordinal_within_scope ASC",
        rusqlite::params![thread_id, scope_id, target_ordinal],
    )
    .map_err(sql_error)?;
    let rolled_back_runs = id_list(&runs_to_rollback, "id");
    let root_nodes = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_nodes
         WHERE thread_id = ?1 AND node_id IN (SELECT value FROM json_each(?2))
         ORDER BY node_id ASC",
        rusqlite::params![thread_id, id_list(&runs_to_rollback, "rootNodeId")],
    )
    .map_err(sql_error)?;
    let target_turn_id = target_attempt.as_ref().and_then(|(_, turn)| turn.clone());
    let target_attempt_id = target_attempt.as_ref().map(|(id, _)| id.clone());
    let provider_turns = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_provider_turns
         WHERE thread_id = ?1 AND (provider_thread_id = ?2 OR provider_turn_id = ?3
           OR run_attempt_id = ?4)
         ORDER BY provider_thread_id ASC, ordinal ASC",
        rusqlite::params![
            thread_id,
            provider_thread_id,
            target_turn_id,
            target_attempt_id
        ],
    )
    .map_err(sql_error)?;
    let discarded_handoffs = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_context_handoffs
         WHERE thread_id = ?1 AND to_provider_thread_id = ?2
           AND json_extract(payload_json, '$.delivery.status') = 'inline'
           AND (json_extract(payload_json, '$.delivery.runId') IN (SELECT value FROM json_each(?3))
             OR (json_extract(payload_json, '$.delivery.runId') IS NULL
               AND target_run_id IN (SELECT value FROM json_each(?3))))
         ORDER BY rowid ASC",
        rusqlite::params![thread_id, provider_thread_id, rolled_back_runs],
    )
    .map_err(sql_error)?;
    let discarded_plans = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_plans
         WHERE thread_id = ?1 AND status <> 'superseded'
           AND run_id IN (SELECT value FROM json_each(?2))
         ORDER BY plan_id ASC",
        rusqlite::params![thread_id, rolled_back_runs],
    )
    .map_err(sql_error)?;
    if target_ordinal != 0 {
        // `latestProviderTurnForAttempt`, then the attempt's recorded turn.
        let target_turn = target_attempt_id.as_deref().and_then(|attempt| {
            provider_turns
                .iter()
                .filter(|turn| str_field(turn, "runAttemptId") == Some(attempt))
                .max_by_key(|turn| turn["ordinal"].as_i64().unwrap_or_default())
                .or_else(|| {
                    provider_turns
                        .iter()
                        .find(|turn| str_field(turn, "id") == target_turn_id.as_deref())
                })
        });
        if target_turn
            .is_none_or(|turn| str_field(turn, "providerThreadId") != Some(provider_thread_id))
        {
            return Err(Invalid("provider-turn-unavailable"));
        }
    }
    let kept_turns = provider_turns.iter().any(|turn| {
        str_field(turn, "providerThreadId") == Some(provider_thread_id)
            && str_field(turn, "runAttemptId")
                .is_none_or(|attempt| !rolled_back_attempts.iter().any(|id| id == attempt))
    });
    let provider_never_started =
        provider_thread["nativeThreadRef"]["nativeId"].is_null() && !kept_turns;
    let root_dir = super::commands::project_root(
        connection,
        str_field(&thread, "projectId").unwrap_or_default(),
    )
    .map_err(|_| Invalid("unexpected-failure"))?;
    let cwd = str_field(&thread, "worktreePath").map_or(root_dir, str::to_owned);
    Ok(Some(Prepared {
        thread_id: thread_id.to_owned(),
        provider_thread,
        cwd,
        target_ordinal,
        runs_to_rollback,
        root_nodes,
        stale_checkpoints,
        discarded_plans,
        discarded_handoffs,
        provider_never_started,
    }))
}

/// The one write that records the rewind, after the provider moved (`snapshot` is the provider
/// thread it returned, or the unchanged one).
pub fn events(prepared: &Prepared, snapshot: &Value) -> Vec<Event> {
    let now = now_iso();
    let thread_id = prepared.thread_id.as_str();
    let provider_thread = &prepared.provider_thread;
    let instance = str_field(provider_thread, "providerInstanceId");
    let mut events = Vec::new();
    let mut updated = snapshot.clone();
    // Usage measured before the rewind counts discarded turns; the kept turns' reports remain.
    updated["contextUsage"] = Value::Null;
    updated["lastRunOrdinal"] = if prepared.target_ordinal == 0 {
        Value::Null
    } else {
        json!(prepared.target_ordinal)
    };
    updated["updatedAt"] = json!(now);
    events.push(
        Event::new(
            thread_id,
            "provider-thread.updated",
            &now,
            super::commands::canonical_provider_thread(updated),
        )
        .driver(str_field(provider_thread, "driver"))
        .instance(instance),
    );
    for handoff in &prepared.discarded_handoffs {
        // Inline history was part of the discarded prompt, even if the native session kept its id.
        let mut cleared = handoff.clone();
        if let Some(object) = cleared.as_object_mut() {
            object.remove("delivery");
        }
        cleared["toProviderThreadId"] = snapshot["id"].clone();
        cleared["updatedAt"] = json!(now);
        events.push(
            Event::new(thread_id, "context-handoff.updated", &now, cleared).instance(instance),
        );
    }
    for checkpoint in &prepared.stale_checkpoints {
        let mut stale = checkpoint.clone();
        stale["status"] = json!("stale");
        events.push(
            Event::new(thread_id, "checkpoint.captured", &now, stale)
                .run(str_field(checkpoint, "runId"))
                .node(str_field(checkpoint, "nodeId"))
                .instance(instance),
        );
    }
    // Every reader skips superseded plans, so the discarded turn's tasks and plan stop showing.
    for plan in &prepared.discarded_plans {
        let mut superseded = plan.clone();
        superseded["status"] = json!("superseded");
        events.push(
            Event::new(thread_id, "plan.updated", &now, superseded)
                .run(str_field(plan, "runId"))
                .node(str_field(plan, "nodeId"))
                .instance(instance),
        );
    }
    for run in &prepared.runs_to_rollback {
        let run_id = str_field(run, "id");
        let run_instance = str_field(run, "providerInstanceId");
        let root = prepared
            .root_nodes
            .iter()
            .find(|node| str_field(node, "id") == str_field(run, "rootNodeId"));
        let mut rolled_back = run.clone();
        rolled_back["status"] = json!("rolled_back");
        rolled_back["completedAt"] = json!(now);
        events.push(
            Event::new(thread_id, "run.updated", &now, rolled_back)
                .run(run_id)
                .node(root.and_then(|node| str_field(node, "id")))
                .instance(run_instance),
        );
        if let Some(root) = root {
            let mut node = root.clone();
            node["status"] = json!("rolled_back");
            node["completedAt"] = json!(now);
            events.push(
                Event::new(thread_id, "node.updated", &now, node)
                    .run(run_id)
                    .node(str_field(root, "id"))
                    .instance(run_instance),
            );
        }
    }
    events
}
