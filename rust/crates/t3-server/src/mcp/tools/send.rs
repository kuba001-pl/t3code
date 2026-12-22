//! `t3_thread_send` and `t3_thread_wait` (`OrchestratorMcpService.sendToThread` /
//! `waitForThread`, `ThreadManagementService.sendToThread` / `waitForThread`).

use std::time::Duration;

use serde_json::{Map, Value, json};

use super::access::{self, Context};
use super::threads::uri_component;
use super::{failure, ok};
use crate::SharedState;
use crate::mcp::{Caller, ToolResult};
use crate::orchestration::engine::{CommitError, Published};
use crate::orchestration::{parse_payload, str_field};

const DEFAULT_WAIT_TIMEOUT_MS: u64 = 30_000;
const MAX_WAIT_TIMEOUT_MS: u64 = 45_000;

pub(super) fn terminal(status: &str) -> bool {
    matches!(
        status,
        "completed" | "interrupted" | "failed" | "cancelled" | "rolled_back"
    )
}

/// `OrchestratorMcpService.loadScopedThread`: the caller, then the target's shell.
async fn scoped_target(
    state: &SharedState,
    caller: &Caller,
    thread_id: &str,
) -> Result<(Context, Value), Value> {
    access::require_orchestration(caller)?;
    let context = access::load_caller(state, caller).await?;
    let Some(target) = access::shell(state, thread_id).await? else {
        return Err(access::thread_not_found(
            caller,
            &format!("Thread {thread_id} was not found."),
        ));
    };
    Ok((context, target))
}

pub(super) async fn rows(
    state: &SharedState,
    sql: &'static str,
    key: &str,
) -> Result<Vec<Value>, Value> {
    let key = key.to_owned();
    state
        .read(move |connection| {
            let mut statement = connection.prepare(sql)?;
            let rows = statement.query_map([key], |row| row.get::<_, String>(0))?;
            rows.map(|text| parse_payload(&text?)).collect()
        })
        .await
        .map_err(|_| access::unavailable())
}

/// `latestSteerableRun`: the newest running run whose provider turn runs.
pub(super) async fn steerable_run(
    state: &SharedState,
    thread_id: &str,
) -> Result<Option<Value>, Value> {
    let runs = rows(
        state,
        "SELECT payload_json FROM orchestration_v2_projection_runs
         WHERE thread_id = ?1 AND status = 'running'",
        thread_id,
    )
    .await?;
    let turns = rows(
        state,
        "SELECT t.payload_json FROM orchestration_v2_projection_provider_turns t
         JOIN orchestration_v2_projection_run_attempts a ON a.attempt_id = t.run_attempt_id
         WHERE a.thread_id = ?1 AND t.status = 'running'",
        thread_id,
    )
    .await?;
    Ok(runs
        .into_iter()
        .filter(|run| {
            !run["activeAttemptId"].is_null()
                && turns
                    .iter()
                    .any(|turn| turn["runAttemptId"] == run["activeAttemptId"])
        })
        .max_by_key(|run| run["ordinal"].as_i64().unwrap_or(0)))
}

async fn has_receipt(state: &SharedState, command_id: &str) -> bool {
    let id = command_id.to_owned();
    state
        .read(move |connection| {
            connection.query_row(
                "SELECT EXISTS (SELECT 1 FROM orchestration_command_receipts WHERE command_id = ?1)",
                [id],
                |row| row.get(0),
            )
        })
        .await
        .unwrap_or(false)
}

pub async fn send(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let thread_id = str_field(args, "threadId").unwrap_or_default().to_owned();
    access::writes_threads(state, caller, &[Some(&thread_id)]).await?;
    let (context, target) = scoped_target(state, caller, &thread_id).await?;
    let parent_id = context
        .shell
        .as_ref()
        .and_then(|s| str_field(s, "id"))
        .map(str::to_owned);
    if parent_id.as_deref() != Some(thread_id.as_str()) {
        access::assert_live_caller(caller, &context)?;
    }
    access::assert_target_within_limits(caller, &context.limits, &target)?;
    if target["lineage"]["relationshipToParent"] == "subagent"
        && target["creationSource"] == "provider"
    {
        let parent = target["lineage"]["parentThreadId"].as_str();
        let next = if parent.is_some() && parent == parent_id.as_deref() {
            " It is your own subagent: use your provider's subagent tool if it can still reach it."
                .to_owned()
        } else {
            parent.map_or(String::new(), |p| {
                format!(" To change its work, message its parent thread {p}.")
            })
        };
        return Err(failure(
            "thread_not_sendable",
            &format!(
                "Nothing was sent: thread {thread_id} is a subagent its provider runs, so it is read-only. Do not send to it again. t3_thread_read shows its work.{next}"
            ),
        ));
    }
    let requested = str_field(args, "mode").unwrap_or("auto");
    let key = str_field(args, "clientRequestId")
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let namespace = uri_component(&caller.request_namespace());
    let message_id = format!(
        "message:mcp:{namespace}:thread-send:{}",
        uri_component(&key)
    );
    let command_id = format!(
        "command:mcp:{namespace}:thread-send:{}",
        uri_component(&key)
    );
    let fresh = args["freshContext"] == true;
    let output_schema = args.get("outputSchema").filter(|s| !s.is_null());
    let starts_new_turn = fresh || output_schema.is_some();
    let mode = if starts_new_turn && matches!(requested, "steer" | "restart") {
        "queue"
    } else {
        requested
    };
    if !target["archivedAt"].is_null() {
        return Err(failure(
            "thread_not_sendable",
            &format!("Thread {thread_id} is archived and cannot receive messages."),
        ));
    }
    if let Some(problem) = output_schema.and_then(|schema| {
        crate::orchestration::output::request_problem(
            schema,
            args["message"].as_str().unwrap_or_default(),
            0,
        )
    }) {
        return Err(failure("invalid_request", &problem));
    }
    let steerable = if mode == "queue" {
        None
    } else {
        steerable_run(state, &thread_id).await?
    };
    let explicit_steer = matches!(mode, "steer" | "restart");
    if explicit_steer && steerable.is_none() && !has_receipt(state, &command_id).await {
        return Err(failure(
            "thread_not_sendable",
            &format!(
                "Thread {thread_id} has no running turn that can be {}. Send with mode: \"auto\" or \"queue\" to start a new turn there.",
                if mode == "steer" {
                    "steered"
                } else {
                    "restarted"
                }
            ),
        ));
    }
    let dispatch_mode = match &steerable {
        Some(run) if !starts_new_turn && (explicit_steer || mode == "auto") => json!({
            "type": if mode == "restart" { "restart_active" } else { "steer_active" },
            "targetRunId": run["id"],
        }),
        _ => json!({"type": if mode == "queue" || (starts_new_turn && steerable.is_some()) {
            "queue_after_active"
        } else {
            "start_immediately"
        }}),
    };
    // Turn start would fail on its own after the send reported success; a replay keeps its answer.
    if dispatch_mode["type"] != "steer_active"
        && let Err(cause) =
            crate::workspace::worktree_restore::restore(&state.orchestrator.engine, &thread_id)
                .await
        && !has_receipt(state, &command_id).await
    {
        return Err(failure(
            "thread_not_sendable",
            &format!(
                "Couldn't recreate the missing workspace of thread {thread_id}, so the message was not sent. {cause}"
            ),
        ));
    }
    let mut command = Map::new();
    let mut put = |key: &str, value: Value| {
        command.insert(key.to_owned(), value);
    };
    put("type", json!("message.dispatch"));
    put("commandId", json!(command_id));
    put("threadId", json!(thread_id));
    put("messageId", json!(message_id));
    if let Some(parent) = &parent_id {
        put("senderThreadId", json!(parent));
    } else if let Some(sender) = caller.client.as_ref().and_then(|c| c.sender_thread.clone()) {
        put("linkedSender", sender);
    }
    put("text", args["message"].clone());
    put("attachments", json!([]));
    if fresh {
        put("freshContext", json!(true));
    }
    if let Some(schema) = output_schema {
        put("outputSchema", schema.clone());
    }
    put("dispatchMode", dispatch_mode);
    if mode == "auto" {
        put("deliveryIntent", json!("auto"));
    }
    if mode == "queue" {
        put("explicitQueue", json!(true));
    }
    put("createdBy", json!("agent"));
    put("creationSource", json!("mcp"));
    let before = latest_thread_sequence(state, &thread_id).await;
    if let Err(error) = state
        .orchestrator
        .dispatch_json(Value::Object(command))
        .await
    {
        let detail = match error {
            CommitError::Refused(refusal) => refusal.0,
            other => other.to_string(),
        };
        return Err(failure(
            "orchestration_error",
            &format!("Unable to send to thread {thread_id}: {detail}"),
        ));
    }
    let message = rows(
        state,
        "SELECT payload_json FROM orchestration_v2_projection_messages WHERE message_id = ?1",
        &message_id,
    )
    .await?
    .pop();
    let run_id = message
        .as_ref()
        .and_then(|m| str_field(m, "runId"))
        .unwrap_or_default()
        .to_owned();
    let run = rows(
        state,
        "SELECT payload_json FROM orchestration_v2_projection_runs WHERE run_id = ?1",
        &run_id,
    )
    .await?
    .pop();
    let item = rows(
        state,
        "SELECT payload_json FROM orchestration_v2_projection_turn_items
         WHERE type = 'user_message' AND json_extract(payload_json, '$.messageId') = ?1
         ORDER BY ordinal LIMIT 1",
        &message_id,
    )
    .await?
    .pop();
    let Some(run) = run.filter(|run| item.is_some() || run["status"] == "queued") else {
        return Err(failure(
            "orchestration_error",
            &format!(
                "Thread {thread_id} accepted message {message_id}, but its run was not projected."
            ),
        ));
    };
    let restarted_as_next = mode == "restart"
        && restarted_elsewhere(state, &thread_id, &command_id, before, &run_id).await;
    let delivery = if restarted_as_next {
        "restarted"
    } else {
        match item.as_ref().and_then(|i| i["inputIntent"].as_str()) {
            None | Some("queued_turn") => "queued",
            Some("turn_start") => "started",
            _ if mode == "restart" => "restarted",
            _ => "steered",
        }
    };
    let mut result = Map::new();
    result.insert("threadId".into(), json!(thread_id));
    result.insert(
        "link".into(),
        json!(access::caller_thread_link(
            state,
            caller,
            &thread_id,
            target["title"].as_str()
        )),
    );
    result.insert("messageId".into(), json!(message_id));
    result.insert("runId".into(), run["id"].clone());
    if let Some(task) = run.get("delegatedTaskId").filter(|t| !t.is_null()) {
        result.insert("taskId".into(), task.clone());
    }
    result.insert("status".into(), run["status"].clone());
    result.insert("delivery".into(), json!(delivery));
    if delivery == "steered"
        && let Some(item) = &item
    {
        let started = item["startedAt"].as_str().and_then(crate::time::parse_iso);
        let completed = item["completedAt"]
            .as_str()
            .and_then(crate::time::parse_iso);
        let read = item["status"] == "completed"
            && matches!((started, completed), (Some(s), Some(c)) if c > s);
        result.insert("read".into(), json!(read));
    }
    ok(Value::Object(result))
}

async fn latest_thread_sequence(state: &SharedState, thread_id: &str) -> i64 {
    let id = thread_id.to_owned();
    state
        .read(move |connection| {
            connection.query_row(
                "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events WHERE stream_id = ?1",
                [id],
                |row| row.get(0),
            )
        })
        .await
        .unwrap_or(0)
}

/// A provider without interrupt-and-restart stopped the turn and runs the restart next.
async fn restarted_elsewhere(
    state: &SharedState,
    thread_id: &str,
    command_id: &str,
    after: i64,
    run_id: &str,
) -> bool {
    let (thread, command, run) = (
        thread_id.to_owned(),
        command_id.to_owned(),
        run_id.to_owned(),
    );
    state
        .read(move |connection| {
            connection.query_row(
                "SELECT EXISTS (SELECT 1 FROM orchestration_events
                 WHERE stream_id = ?1 AND command_id = ?2 AND sequence > ?3
                   AND event_type = 'turn-item.updated'
                   AND json_extract(payload_json, '$.type') = 'run_interrupt_request'
                   AND json_extract(payload_json, '$.runId') != ?4)",
                rusqlite::params![thread, command, after, run],
                |row| row.get(0),
            )
        })
        .await
        .unwrap_or(false)
}

const RUNNING_TASK_NEXT: &str = "Completion wakes this thread. Do not wait on it or poll it. Continue other work, and end your turn when none is left.";

/// A wait that timed out on the caller's own delegated child, which nothing blocks: its
/// completion will wake the caller, so the result says not to wait again.
async fn wakes_caller(
    state: &SharedState,
    caller: &Caller,
    thread_id: &str,
    run: &Value,
) -> Result<bool, Value> {
    let Some(parent) = caller.thread.as_ref().map(|t| t.thread_id.clone()) else {
        return Ok(false);
    };
    let (child, run) = (thread_id.to_owned(), run.clone());
    state
        .read(move |connection| {
            let Ok(thread) = crate::orchestration::mutations::load_thread(connection, &child)
            else {
                return Ok(false);
            };
            let task_id = str_field(&run, "delegatedTaskId")
                .map(str::to_owned)
                .or_else(|| {
                    (thread["forkedFrom"]["type"] == "node")
                        .then(|| str_field(&thread["forkedFrom"], "nodeId").map(str::to_owned))
                        .flatten()
                });
            let Some(task_id) = task_id else {
                return Ok(false);
            };
            let owned = crate::orchestration::delegation::subagents(connection, &parent)
                .unwrap_or_default()
                .iter()
                .any(|task| {
                    task["id"] == task_id.as_str()
                        && task["origin"] == "app_owned"
                        && task["threadId"] == parent.as_str()
                        && task["childThreadId"] == child.as_str()
                        && task["completionDelivery"]["state"] != "disposed"
                        && (run.get("delegatedTaskId").is_some() || task["result"].is_null())
                });
            if !owned {
                return Ok(false);
            }
            let blocked = crate::orchestration::delegation::payloads(
                connection,
                "SELECT payload_json FROM orchestration_v2_projection_runtime_requests
                 WHERE thread_id = ?1 AND status = 'pending'",
                &child,
            )
            .unwrap_or_default()
            .iter()
            .any(|request| request["responseCapability"]["type"] == "live");
            Ok(!blocked)
        })
        .await
        .map_err(|_| access::unavailable())
}

/// `waitForThread`'s `delegatedWorkResult`: the run with the thread's final answer once the work
/// it delegated has settled, counting only the anchor run's own work and the wakes it led to.
fn delegated_work_result(
    connection: &rusqlite::Connection,
    thread_id: &str,
    anchor_ordinal: i64,
    named_run: bool,
) -> Result<Option<Value>, crate::orchestration::engine::Refusal> {
    use crate::orchestration::delivery::{ChildControls, child_controls, progress};
    let all = child_controls(connection, thread_id)?;
    let ordinal = |run: &Value| run["ordinal"].as_i64().unwrap_or_default();
    let mut dropped: Vec<String> = Vec::new();
    let id = |run: &Value| str_field(run, "id").unwrap_or_default().to_owned();
    if named_run {
        let anchor = all.runs.iter().find(|run| ordinal(run) == anchor_ordinal);
        let mut continued: Vec<String> = Vec::new();
        let mut ancestor = anchor
            .and_then(|run| str_field(run, "restartContinuationOfRunId"))
            .map(str::to_owned);
        while let Some(current) = ancestor.filter(|a| !continued.contains(a)) {
            ancestor = all
                .runs
                .iter()
                .find(|run| run["id"] == current.as_str())
                .and_then(|run| str_field(run, "restartContinuationOfRunId"))
                .map(str::to_owned);
            continued.push(current);
        }
        for run in &all.runs {
            if ordinal(run) < anchor_ordinal && !continued.contains(&id(run)) {
                dropped.push(id(run));
            }
        }
        let mut later: Vec<&Value> = all
            .runs
            .iter()
            .filter(|run| ordinal(run) > anchor_ordinal)
            .collect();
        later.sort_by_key(|run| ordinal(run));
        for run in later {
            if let Some(source) = str_field(run, "restartContinuationOfRunId") {
                if dropped.iter().any(|d| d == source) {
                    dropped.push(id(run));
                }
                continue;
            }
            let own: Vec<&Value> = all
                .messages
                .iter()
                .filter(|m| m["runId"] == run["id"])
                .collect();
            let wakes: Vec<&str> = own
                .iter()
                .filter_map(|m| {
                    str_field(&m["delegatedCompletion"], "parentRunId")
                        .or_else(|| str_field(&m["notification"], "sourceRunId"))
                })
                .collect();
            if wakes.iter().any(|w| !dropped.iter().any(|d| d == w)) {
                continue;
            }
            if !wakes.is_empty() || own.iter().any(|m| m.get("notification").is_none()) {
                dropped.push(id(run));
            }
        }
    }
    let kept = |run_id: &Value| {
        run_id
            .as_str()
            .is_none_or(|r| !dropped.iter().any(|d| d == r))
    };
    // `monitorNotificationsOnly`: the progress reads only monitor notices among the messages.
    let records = ChildControls {
        thread: all.thread.clone(),
        runs: all
            .runs
            .iter()
            .filter(|run| kept(&run["id"]))
            .cloned()
            .collect(),
        messages: all
            .messages
            .iter()
            .filter(|m| kept(&m["runId"]) && m["notification"]["source"]["kind"] == "monitor")
            .cloned()
            .collect(),
        subagents: all
            .subagents
            .iter()
            .filter(|task| kept(&task["runId"]))
            .cloned()
            .collect(),
        provider_threads: all
            .provider_threads
            .iter()
            .map(|thread| {
                let mut thread = thread.clone();
                if let Some(tasks) = thread["pendingBackgroundTasks"].as_array() {
                    let tasks: Vec<Value> = tasks
                        .iter()
                        .filter(|t| kept(&t["runId"]))
                        .cloned()
                        .collect();
                    thread["pendingBackgroundTasks"] = json!(tasks);
                }
                thread
            })
            .collect(),
    };
    let progress = progress(&records, false);
    if progress.result_run.is_none()
        && records
            .runs
            .iter()
            .all(|run| terminal(str_field(run, "status").unwrap_or_default()))
    {
        return Ok(records.runs.iter().max_by_key(|run| ordinal(run)).cloned());
    }
    if progress.state != "result_available" {
        return Ok(None);
    }
    Ok(progress.result_run)
}

/// `latestUnheldRun`.
fn latest_unheld(runs: &[Value]) -> Option<&Value> {
    let ms = |value: &Value| value.as_str().and_then(crate::time::parse_iso);
    // `outlivedBeforeStart`: a queued run a steer cancelled hands its message to an earlier run.
    let outlived = |run: &Value| {
        if run["status"] != "cancelled" || !run["startedAt"].is_null() {
            return false;
        }
        let Some(cancelled_at) = ms(&run["completedAt"]) else {
            return false;
        };
        runs.iter().any(|earlier| {
            earlier["ordinal"].as_i64() < run["ordinal"].as_i64()
                && earlier["status"] != "queued"
                && ms(&earlier["completedAt"]).is_none_or(|at| at >= cancelled_at)
        })
    };
    runs.iter()
        .filter(|run| !(run["status"] == "queued" && run["queueHeld"] == true))
        .filter(|run| !outlived(run))
        .max_by_key(|run| run["ordinal"].as_i64().unwrap_or(0))
}

/// `latestRestartContinuation`: a cut run continues as the run that names it.
pub(crate) fn restart_continuation<'a>(runs: &'a [Value], run: &'a Value) -> &'a Value {
    let mut current = run;
    for _ in 0..runs.len() {
        match runs
            .iter()
            .find(|candidate| candidate["restartContinuationOfRunId"] == current["id"])
        {
            Some(next) => current = next,
            None => break,
        }
    }
    current
}

/// `runOutcome`: a run that ended with awaited background work cut is interrupted.
pub(super) fn run_outcome(run: &Value) -> Value {
    let cut_awaited = run["restartCancelledBackgroundWork"]
        .as_array()
        .is_some_and(|work| {
            work.iter().any(|w| {
                w["awaited"] == true || !matches!(w["kind"].as_str(), Some("shell" | "monitor"))
            })
        });
    if matches!(run["status"].as_str(), Some("completed" | "cancelled")) && cut_awaited {
        json!("interrupted")
    } else {
        run["status"].clone()
    }
}

/// `validateThreadWaitTimeoutMs`.
pub fn wait_timeout(asked: Option<&Value>) -> Result<u64, Value> {
    let Some(ms) = asked.and_then(Value::as_f64) else {
        return Ok(DEFAULT_WAIT_TIMEOUT_MS);
    };
    let given = asked.map(Value::to_string).unwrap_or_default();
    let refusal = if ms.is_nan() || ms < 1.0 {
        format!(
            "timeoutMs ({given}) must be between 1 and {MAX_WAIT_TIMEOUT_MS} ms for t3_thread_wait (default {DEFAULT_WAIT_TIMEOUT_MS})."
        )
    } else if ms > MAX_WAIT_TIMEOUT_MS as f64 {
        format!(
            "timeoutMs ({given}) exceeds the {MAX_WAIT_TIMEOUT_MS} ms maximum for t3_thread_wait. Pass timeoutMs <= {MAX_WAIT_TIMEOUT_MS} (default {DEFAULT_WAIT_TIMEOUT_MS}) and call again on timeout."
        )
    } else {
        return Ok(ms as u64);
    };
    Err(failure("invalid_request", &refusal))
}

pub async fn wait(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let thread_id = str_field(args, "threadId").unwrap_or_default().to_owned();
    let (_, _) = scoped_target(state, caller, &thread_id).await?;
    let asked = args.get("timeoutMs");
    let timeout_ms = match asked.and_then(Value::as_f64) {
        // Older linked peers send 50 s wait slices and treat invalid_request as terminal.
        Some(ms) if caller.client.as_ref().is_some_and(|client| client.linked) => {
            ms.clamp(1.0, MAX_WAIT_TIMEOUT_MS as f64) as u64
        }
        _ => wait_timeout(asked)?,
    };
    let requested = str_field(args, "runId");
    let waited = wait_for_run(
        state,
        &thread_id,
        requested,
        &WaitOptions {
            until_output: args["untilOutput"] == true,
            until_delegated: args["untilDelegatedWorkSettled"] == true,
            timeout_ms,
        },
    )
    .await?;
    let Some(run) = &waited.run else {
        return ok(json!({
            "threadId": thread_id, "runId": null, "status": "idle", "timedOut": false,
        }));
    };
    let status = run_outcome(run);
    let mut result = Map::new();
    result.insert("threadId".into(), json!(thread_id));
    result.insert("runId".into(), run["id"].clone());
    result.insert("status".into(), status.clone());
    result.insert("timedOut".into(), json!(waited.timed_out));
    if waited.timed_out
        && status != "waiting"
        && wakes_caller(state, caller, &thread_id, run).await?
    {
        result.insert("next".into(), json!(RUNNING_TASK_NEXT));
    }
    if let Some(answer) = &waited.result_run {
        result.insert(
            "resultRun".into(),
            json!({"runId": answer["id"], "status": run_outcome(answer)}),
        );
    }
    if let Some(output) = run.get("output").filter(|o| !o.is_null()) {
        result.insert("output".into(), output["value"].clone());
    }
    ok(Value::Object(result))
}

/// What [`wait_for_run`] waits for besides the run's end.
pub(crate) struct WaitOptions {
    pub until_output: bool,
    pub until_delegated: bool,
    pub timeout_ms: u64,
}

/// `ThreadManagementWaitResult`: no run when the thread has none.
#[derive(Default)]
pub(crate) struct Waited {
    pub run: Option<Value>,
    pub timed_out: bool,
    pub result_run: Option<Value>,
}

/// `ThreadManagementService.waitForThread`.
pub(crate) async fn wait_for_run(
    state: &SharedState,
    thread_id: &str,
    requested: Option<&str>,
    options: &WaitOptions,
) -> Result<Waited, Value> {
    // Subscribed before the first read, so an update between them still wakes the wait.
    let mut updates = state.orchestrator.engine.subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(options.timeout_ms);
    let mut target: Option<String> = None;
    let mut anchor_ordinal = 0;
    loop {
        let runs = rows(
            state,
            "SELECT payload_json FROM orchestration_v2_projection_runs WHERE thread_id = ?1",
            thread_id,
        )
        .await?;
        if target.is_none() {
            let selected = match requested {
                Some(id) => runs.iter().find(|run| run["id"] == *id),
                None => latest_unheld(&runs),
            };
            match (selected, requested) {
                (None, Some(id)) => {
                    return Err(failure(
                        "run_not_found",
                        &format!("Run {id} does not belong to thread {thread_id}."),
                    ));
                }
                (None, None) => {
                    return Ok(Waited::default());
                }
                (Some(run), _) => {
                    target = run["id"].as_str().map(str::to_owned);
                    anchor_ordinal = run["ordinal"].as_i64().unwrap_or_default();
                }
            }
        }
        let found = runs
            .iter()
            .find(|run| run["id"].as_str() == target.as_deref());
        let Some(found) = found else {
            return Err(failure(
                "run_not_found",
                &format!(
                    "Run {} does not belong to thread {thread_id}.",
                    target.unwrap_or_default()
                ),
            ));
        };
        let current = if requested.is_none() && found["status"] == "cancelled" {
            let ordinal = found["ordinal"].as_i64();
            let earlier: Vec<Value> = runs
                .iter()
                .filter(|run| run["ordinal"].as_i64() <= ordinal)
                .cloned()
                .collect();
            latest_unheld(&earlier)
                .cloned()
                .unwrap_or_else(|| found.clone())
        } else {
            found.clone()
        };
        target = current["id"].as_str().map(str::to_owned);
        let run = restart_continuation(&runs, &current).clone();
        let owes_output = options.until_output
            && run["status"] == "completed"
            && run.get("outputSchema").is_some_and(|s| !s.is_null())
            && run.get("output").is_none_or(Value::is_null);
        let mut settled = terminal(run["status"].as_str().unwrap_or_default()) && !owes_output;
        let mut result_run = None;
        if settled && options.until_delegated {
            if requested.is_some()
                && run["startedAt"].is_null()
                && run.get("restartContinuationOfRunId").is_none()
            {
                result_run = Some(run.clone());
            } else {
                let (id, named) = (thread_id.to_owned(), requested.is_some());
                result_run = state
                    .read(move |connection| {
                        Ok(delegated_work_result(
                            connection,
                            &id,
                            anchor_ordinal,
                            named,
                        ))
                    })
                    .await
                    .map_err(|_| access::unavailable())?
                    .map_err(|error| failure("orchestration_error", &error.0))?;
                settled = result_run.is_some();
            }
        }
        let now = tokio::time::Instant::now();
        if settled || now >= deadline {
            return Ok(Waited {
                run: Some(run),
                timed_out: !settled,
                result_run,
            });
        }
        // Wake on this thread's next commit, or at the deadline.
        let _ = tokio::time::timeout_at(deadline, async {
            loop {
                match updates.recv().await {
                    Ok(published) => {
                        if matches!(&*published, Published::Thread { thread_id: id, .. } if *id == thread_id)
                        {
                            return;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => return,
                    Err(_) => std::future::pending::<()>().await,
                }
            }
        })
        .await;
    }
}
