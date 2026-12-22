//! `delegate_task`, `task_status` and `task_cancel` (`OrchestratorMcpService.delegateTask`,
//! `taskStatus`, `cancelTask`): a calling thread hands a task to a child thread it owns, reads
//! its state and result, and stops it.

use std::time::Duration;

use rusqlite::{Connection, OptionalExtension};
use serde_json::{Map, Value, json};

use super::access::{self, thread_link};
use super::modes::{
    advertised_model, first_line_title, model_catalog_switched_by_options,
    provider_option_descriptors, refuse_agent_mode_pick, require_advertised_model,
    resolve_interaction_mode, resolve_runtime_mode, validate_model_options,
};
use super::{failure, ok};
use crate::SharedState;
use crate::mcp::{Caller, ThreadCaller, ToolResult};
use crate::orchestration::delegation::{self, task_node_id};
use crate::orchestration::delivery::{
    self as deliveries, ChildControls, child_controls, delivery_state, progress, ran_after,
    result_for_run, run_outcome, task_awaits_work, task_result_run, task_runs,
};
use crate::orchestration::engine::{CommitError, Published};
use crate::orchestration::mutations::runs;
use crate::orchestration::str_field;
use crate::peer::delegation as remote;
use crate::server_config::{project_instance_enabled, read_providers, read_settings};

const DEFAULT_WAIT_TIMEOUT_MS: f64 = 30_000.0;
const MAX_WAIT_TIMEOUT_MS: f64 = 45_000.0;
const MAX_LISTED_TASKS: usize = 10;
/// `ORCHESTRATOR_MCP_RUNNING_TASK_NEXT`.
const RUNNING_TASK_NEXT: &str = "Completion wakes this thread. Do not wait on it or poll it. Continue other work, and end your turn when none is left.";

pub(super) fn thread_caller<'a>(
    caller: &'a Caller,
    operation: &str,
) -> Result<&'a ThreadCaller, Value> {
    caller.thread.as_ref().ok_or_else(|| {
        failure(
            "thread_credential_required",
            &format!(
                "{operation} acts as the calling T3 thread, so it needs an agent running inside T3 Code. This MCP client signed in from outside a thread."
            ),
        )
    })
}

/// `McpToolAccess.actsAsCaller`: a thread credential whose run is still live.
pub(super) async fn acts_as_caller<'a>(
    state: &SharedState,
    caller: &'a Caller,
) -> Result<&'a ThreadCaller, Value> {
    let thread = thread_caller(caller, "This tool")?;
    access::writing_caller(state, caller).await?;
    Ok(thread)
}

/// `stableCommandId`.
pub(crate) fn stable_command_id(caller: &Caller, key: &str, operation: &str) -> String {
    let part = super::threads::uri_component;
    format!(
        "command:mcp:{}:{}:{}",
        part(&caller.request_namespace()),
        part(operation),
        part(key)
    )
}

fn orchestration_error(message: String) -> Value {
    failure("orchestration_error", &message)
}

/// `latestActiveRun`.
pub(crate) fn latest_active_run(runs: &[Value]) -> Option<&Value> {
    runs.iter()
        .filter(|run| crate::orchestration::mutations::is_active_run(run))
        .max_by_key(|run| run["ordinal"].as_i64().unwrap_or_default())
}

pub(super) async fn read<T: Send + 'static>(
    state: &SharedState,
    read: impl FnOnce(&Connection) -> Result<T, Value> + Send + 'static,
) -> Result<T, Value> {
    state
        .read(move |connection| Ok(read(connection)))
        .await
        .map_err(|_| access::unavailable())?
}

fn refusal(error: crate::orchestration::engine::Refusal) -> Value {
    orchestration_error(error.0)
}

/// `taskStatusForRun`.
fn task_status_for_run(run: Option<&Value>) -> &'static str {
    match run.map(run_outcome).as_deref() {
        Some("queued") => "queued",
        Some("starting") => "starting",
        Some("waiting") => "waiting",
        Some("completed") => "completed",
        Some("failed") => "failed",
        Some("cancelled" | "rolled_back") => "cancelled",
        Some("interrupted") => "interrupted",
        _ => "running",
    }
}

fn terminal(status: &str) -> bool {
    deliveries::terminal_task_status(status)
}

fn run_terminal(status: &str) -> bool {
    matches!(
        status,
        "completed" | "failed" | "cancelled" | "interrupted" | "rolled_back"
    )
}

/// `delegatedTaskRun`: the task's own run, else the one its spawn transfer started.
fn delegated_task_run<'a>(
    runs: &'a [Value],
    transfers: &[Value],
    task: &Value,
) -> Option<&'a Value> {
    if let Some(run) = runs.iter().find(|run| run["delegatedTaskId"] == task["id"]) {
        return Some(run);
    }
    let spawn = transfers.iter().find(|t| {
        t["type"] == "subagent_spawn"
            && t["sourceThreadId"] == task["threadId"]
            && t["targetThreadId"] == task["childThreadId"]
    });
    match spawn {
        None => runs.first(),
        Some(spawn) if spawn["targetRunId"].is_null() => None,
        Some(spawn) => runs.iter().find(|run| run["id"] == spawn["targetRunId"]),
    }
}

/// `latestTerminalResultRun`.
fn latest_terminal_result_run<'a>(
    controls: &'a ChildControls,
    delegated: Option<&Value>,
) -> Option<&'a Value> {
    let monitor: Vec<&Value> = controls
        .messages
        .iter()
        .filter(|m| {
            m["notification"]["source"]["kind"] == "monitor"
                && m["notification"]["outcome"] == "updated"
        })
        .map(|m| &m["runId"])
        .collect();
    let monitor_run = |run: &Value| {
        matches!(str_field(run, "status"), Some("completed" | "queued"))
            && monitor.contains(&&run["id"])
    };
    let mut superseded: Vec<String> = Vec::new();
    for run in &controls.runs {
        let status = str_field(run, "status").unwrap_or_default();
        if !run_terminal(status) || (status != "rolled_back" && !run["startedAt"].is_null()) {
            let mut id = str_field(run, "restartContinuationOfRunId").map(str::to_owned);
            while let Some(current) = id {
                if superseded.contains(&current) {
                    break;
                }
                id = controls
                    .runs
                    .iter()
                    .find(|r| r["id"] == current.as_str())
                    .and_then(|r| str_field(r, "restartContinuationOfRunId"))
                    .map(str::to_owned);
                superseded.push(current);
            }
        }
    }
    controls
        .runs
        .iter()
        .filter(|run| {
            let status = str_field(run, "status").unwrap_or_default();
            run_terminal(status)
                && !monitor_run(run)
                && !superseded.iter().any(|id| run["id"] == id.as_str())
                && status != "rolled_back"
                && (delegated.is_some_and(|d| d["id"] == run["id"]) || !run["startedAt"].is_null())
        })
        .fold(None, |latest: Option<&Value>, run| match latest {
            Some(latest) if !ran_after(run, latest) => Some(latest),
            _ => Some(run),
        })
}

fn can_expose(run: Option<&Value>) -> bool {
    run.is_some_and(|run| {
        run["status"] != "rolled_back" && terminal(task_status_for_run(Some(run)))
    })
}

/// `pendingTaskApproval`: the oldest live approval on one of the task's unfinished runs.
fn pending_approval(
    connection: &Connection,
    child_id: &str,
    runs: &[Value],
    task_id: &str,
    original: Option<&Value>,
) -> Result<Value, Value> {
    let task_runs: Vec<&Value> = runs
        .iter()
        .filter(|run| {
            !run_terminal(str_field(run, "status").unwrap_or_default())
                && (run["delegatedTaskId"] == task_id
                    || (run.get("delegatedTaskId").is_none()
                        && original.is_some_and(|o| o["id"] == run["id"])))
        })
        .map(|run| &run["id"])
        .collect();
    let requests = delegation::payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_runtime_requests
         WHERE thread_id = ?1 AND status = 'pending'",
        child_id,
    )
    .map_err(refusal)?;
    let mut best: Option<(i64, Value)> = None;
    for request in requests {
        let kind = str_field(&request, "kind").unwrap_or_default();
        if request["responseCapability"]["type"] != "live"
            || !matches!(kind, "command" | "file-read" | "file-change" | "permission")
        {
            continue;
        }
        let node = crate::orchestration::sink::read_payload(
            connection,
            "orchestration_v2_projection_nodes",
            "node_id",
            str_field(&request, "nodeId").unwrap_or_default(),
        )
        .map_err(|e| orchestration_error(e.to_string()))?;
        let Some(run_id) = node
            .as_ref()
            .map(|n| n["runId"].clone())
            .filter(|r| !r.is_null())
        else {
            continue;
        };
        if !task_runs.contains(&&run_id) {
            continue;
        }
        let created = crate::orchestration::date_ms(&request, "createdAt").unwrap_or(i64::MAX);
        if best.as_ref().is_none_or(|(at, _)| created < *at) {
            best = Some((
                created,
                json!({"requestId": request["id"], "kind": kind, "runId": run_id}),
            ));
        }
    }
    Ok(best.map_or(Value::Null, |(_, approval)| approval))
}

/// The task row, or `task_not_found` with the thread's open tasks.
fn task_not_found(connection: &Connection, parent_id: &str, task_id: &str) -> Value {
    let owner: Option<String> = connection
        .query_row(
            "SELECT thread_id FROM orchestration_v2_projection_subagents
             WHERE subagent_id = ?1 AND origin = 'app_owned'",
            [task_id],
            |row| row.get(0),
        )
        .ok();
    if let Some(owner) = owner.filter(|owner| owner != parent_id) {
        return failure(
            "task_not_found",
            &format!(
                "Delegated task {task_id} belongs to thread {owner}, not thread {parent_id}. Only the thread that delegated a task can check or cancel it."
            ),
        );
    }
    let open: Vec<Value> = delegation::subagents(connection, parent_id)
        .unwrap_or_default()
        .into_iter()
        .filter(|task| {
            task["origin"] == "app_owned"
                && (!task["childThreadId"].is_null() || task.get("remoteChild").is_some())
                && !settled_task(connection, task)
        })
        .collect();
    let listed = open
        .iter()
        .take(MAX_LISTED_TASKS)
        .map(
            |task| match str_field(task, "title").filter(|t| !t.is_empty()) {
                Some(title) => format!("{} ({title})", str_field(task, "id").unwrap_or_default()),
                None => str_field(task, "id").unwrap_or_default().to_owned(),
            },
        )
        .collect::<Vec<_>>()
        .join(", ");
    let more = if open.len() > MAX_LISTED_TASKS {
        format!(", and {} more", open.len() - MAX_LISTED_TASKS)
    } else {
        String::new()
    };
    failure(
        "task_not_found",
        &format!(
            "No delegated task with id {task_id} exists on thread {parent_id}. {}",
            if open.is_empty() {
                "This thread has no open delegated tasks.".to_owned()
            } else {
                format!("Open delegated tasks on this thread: {listed}{more}.")
            }
        ),
    )
}

/// `omitSettledSubagents`: a terminal task whose delivery is settled and whose run has ended.
fn settled_task(connection: &Connection, task: &Value) -> bool {
    let run_active = str_field(task, "runId").is_some_and(|run| {
        connection
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_runs WHERE run_id = ?1
                   AND status IN ('preparing', 'queued', 'starting', 'running', 'waiting'))",
                [run],
                |row| row.get::<_, bool>(0),
            )
            .unwrap_or(false)
    });
    terminal(str_field(task, "status").unwrap_or_default())
        && matches!(
            delivery_state(task),
            Some("acknowledged" | "delivered" | "disposed")
        )
        && !run_active
}

/// What `readTask` read, and whether the caller now observed a terminal result.
struct TaskRead {
    result: Value,
    acknowledge: bool,
    /// A task still open in a linked environment, whose run there may only be starting.
    unanswered_remote: Option<Value>,
}

/// `readRemoteTask`: answered from the task's row here, where its follower records the result.
fn read_remote_task(task: Value, wait_timed_out: bool) -> TaskRead {
    let status = if task["result"].is_null() {
        "running"
    } else {
        match str_field(&task, "status") {
            Some(status) if terminal(status) => status,
            _ => "completed",
        }
    };
    let done = terminal(status);
    let child = &task["remoteChild"];
    let result = json!({
        "taskId": task["id"],
        "childThreadId": null,
        "remoteChild": {
            "environmentId": child["environmentId"],
            "threadId": child["threadId"],
            "label": child["label"],
        },
        "link": remote::child_link(child),
        "childRunId": null,
        "childNodeId": task["id"],
        "status": status,
        "workState": if done { "result_available" } else { "working" },
        "hasPendingChildRuns": false,
        "latestTerminalRunId": null,
        "latestTerminalStatus": done.then_some(status),
        "latestTerminalSummary": if done { task["result"].clone() } else { Value::Null },
        "latestTerminalResultContextTransferId": null,
        "providerInstanceId": task["providerInstanceId"],
        "model": task["model"],
        "executedModel": task.get("executedModel"),
        "options": task["modelSelection"].get("options").filter(|o| o.is_array()).cloned()
            .unwrap_or_else(|| json!([])),
        "summary": task["result"],
        "resultContextTransferId": null,
        // Its questions and approvals are answered in the environment it runs in.
        "hasPendingQuestion": false,
        "pendingApproval": null,
        "waitTimedOut": wait_timed_out,
    });
    TaskRead {
        result,
        acknowledge: done && !matches!(delivery_state(&task), Some("acknowledged" | "disposed")),
        unanswered_remote: task["result"].is_null().then_some(task),
    }
}

/// `readTask` without its acknowledgement.
#[allow(clippy::too_many_lines)]
fn read_task_records(
    connection: &Connection,
    environment_id: &str,
    parent_id: &str,
    task_id: &str,
    wait_timed_out: bool,
) -> Result<TaskRead, Value> {
    let task = delegation::subagents(connection, parent_id)
        .map_err(refusal)?
        .into_iter()
        .find(|task| {
            task["id"] == task_id && task["origin"] == "app_owned" && task["threadId"] == parent_id
        });
    let Some(task) =
        task.filter(|task| !task["childThreadId"].is_null() || task.get("remoteChild").is_some())
    else {
        return Err(task_not_found(connection, parent_id, task_id));
    };
    if task["childThreadId"].is_null() {
        return Ok(read_remote_task(task, wait_timed_out));
    }
    let child_id = str_field(&task, "childThreadId")
        .unwrap_or_default()
        .to_owned();
    let controls = child_controls(connection, &child_id).map_err(refusal)?;
    let transfers = delegation::payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_context_transfers
         WHERE source_thread_id = ?1 OR target_thread_id = ?1",
        &child_id,
    )
    .map_err(refusal)?;
    let child_run = delegated_task_run(&controls.runs, &transfers, &task).cloned();
    let unsettled = task["result"].is_null() && task.get("cancelledRunId").is_none();
    let progress = progress(&controls, unsettled);
    let followups = child_run
        .as_ref()
        .filter(|run| run["delegatedTaskId"] == task["id"])
        .map(|_| task_runs(&controls, task_id));
    let task_result_run = match &followups {
        None => progress.result_run.clone(),
        Some(runs) => task_result_run(runs),
    };
    let task_work_state = match &followups {
        None => progress.state,
        Some(_) if !terminal(task_status_for_run(task_result_run.as_ref())) => "working",
        Some(runs) if task_awaits_work(runs, &controls.subagents, &controls.provider_threads) => {
            "waiting_for_children"
        }
        Some(_) => "result_available",
    };
    let terminal_run = latest_terminal_result_run(&controls, child_run.as_ref()).cloned();
    let work_state = if task["result"].is_null() {
        task_work_state
    } else {
        "result_available"
    };
    let run_status = task_status_for_run(task_result_run.as_ref().or(child_run.as_ref()));
    let status = if !task["result"].is_null() {
        let task_status = str_field(&task, "status").unwrap_or_default();
        if terminal(task_status) {
            task_status_for_run(Some(&json!({"status": task_status})))
        } else {
            task_status_for_run(child_run.as_ref())
        }
    } else if work_state == "result_available" {
        if task.get("cancelledRunId").is_some() && run_status == "completed" {
            "interrupted"
        } else {
            run_status
        }
    } else if matches!(run_status, "queued" | "starting") {
        run_status
    } else {
        "running"
    };
    let summary_run = task_result_run
        .clone()
        .filter(|_| task["result"].is_null() && terminal(status));
    let latest_summary_run = terminal_run.clone().filter(|run| {
        can_expose(Some(run))
            && child_run.as_ref().is_none_or(|c| c["id"] != run["id"])
            && summary_run.as_ref().is_none_or(|s| s["id"] != run["id"])
    });
    let reports_for = |run: &Value| {
        if task["result"].is_null()
            && task_result_run
                .as_ref()
                .is_some_and(|r| r["id"] == run["id"])
        {
            deliveries::report_runs(&controls, run)
        } else {
            Vec::new()
        }
    };
    let result_text = |run: &Value| -> Result<String, Value> {
        Ok(
            result_for_run(connection, &child_id, run, &reports_for(run))
                .map_err(refusal)?
                .text,
        )
    };
    let derived = match &summary_run {
        None => task["result"].clone(),
        Some(run) => json!(result_text(run)?),
    };
    let latest_summary = match &latest_summary_run {
        None => Value::Null,
        Some(run) => json!(result_text(run)?),
    };
    let result_transfers: Vec<&Value> = transfers
        .iter()
        .filter(|t| {
            t["type"] == "subagent_result"
                && t["sourceThreadId"] == child_id.as_str()
                && t["targetThreadId"] == parent_id
        })
        .collect();
    let transfer_for_run = |run: Option<&Value>| -> Value {
        let Some(run) = run.filter(|run| can_expose(Some(run))) else {
            return Value::Null;
        };
        result_transfers
            .iter()
            .find(|t| t["sourcePoint"]["runId"] == run["id"])
            .or_else(|| {
                child_run
                    .as_ref()
                    .filter(|c| c["id"] == run["id"])
                    .and_then(|_| {
                        result_transfers
                            .iter()
                            .find(|t| t["sourcePoint"].get("runId").is_none())
                    })
            })
            .map_or(Value::Null, |t| t["id"].clone())
    };
    // `taskResultTransfer`.
    let original = child_run.as_ref();
    let result_run_ids: Vec<&Value> = controls
        .runs
        .iter()
        .filter(|run| {
            run["delegatedTaskId"] == task["id"]
                || (original.is_none_or(|o| o.get("delegatedTaskId").is_none())
                    && run.get("delegatedTaskId").is_none())
        })
        .map(|run| &run["id"])
        .chain(original.map(|o| &o["id"]))
        .collect();
    let result_transfer = result_transfers.iter().find(|t| {
        let source_run = &t["sourcePoint"]["runId"];
        (!source_run.is_null() && result_run_ids.contains(&source_run))
            || (t["sourcePoint"].get("runId").is_none()
                && original.is_none_or(|o| o.get("delegatedTaskId").is_none()))
    });
    let result_transfer_id = result_transfer.map_or(Value::Null, |t| t["id"].clone());
    let latest_transfer = transfer_for_run(terminal_run.as_ref());
    let execution_run = if task["result"].is_null() {
        task_result_run.clone().or_else(|| child_run.clone())
    } else {
        result_transfer
            .and_then(|t| {
                controls
                    .runs
                    .iter()
                    .find(|run| run["id"] == t["sourcePoint"]["runId"])
            })
            .cloned()
            .or_else(|| child_run.clone())
    };
    let selection = execution_run
        .as_ref()
        .map(|run| run["modelSelection"].clone())
        .filter(|s| !s.is_null())
        .or_else(|| Some(controls.thread["modelSelection"].clone()).filter(|s| !s.is_null()))
        .unwrap_or_else(
            || json!({"instanceId": task["providerInstanceId"], "model": task["model"]}),
        );
    let executed_model = match &execution_run {
        Some(run) => delegation::provider_turn_for_run(connection, &child_id, run)
            .map_err(refusal)?
            .filter(|turn| str_field(turn, "runAttemptId") == str_field(run, "activeAttemptId"))
            .map_or(Value::Null, |turn| {
                turn.get("model").cloned().unwrap_or(Value::Null)
            }),
        None => Value::Null,
    };
    let pending_runs = controls.runs.iter().any(|run| {
        !run_terminal(str_field(run, "status").unwrap_or_default())
            && !(run["status"] == "queued" && run["queueHeld"] == true)
            && child_run
                .as_ref()
                .is_none_or(|c| run["ordinal"].as_i64() > c["ordinal"].as_i64())
    });
    let has_question = !terminal(status)
        && delegation::payloads(
            connection,
            "SELECT payload_json FROM orchestration_v2_projection_runtime_requests
             WHERE thread_id = ?1 AND status = 'pending' AND kind = 'user_input'",
            &child_id,
        )
        .map_err(refusal)?
        .iter()
        .any(|request| request["responseCapability"]["type"] == "live");
    let approval = if terminal(status) || delivery_state(&task) == Some("disposed") {
        Value::Null
    } else {
        pending_approval(
            connection,
            &child_id,
            &controls.runs,
            task_id,
            child_run.as_ref(),
        )?
    };
    let latest_status = terminal_run
        .as_ref()
        .map(|run| task_status_for_run(Some(run)));
    let mut result = Map::new();
    result.insert("taskId".into(), task["id"].clone());
    result.insert("childThreadId".into(), json!(child_id));
    result.insert(
        "link".into(),
        json!(thread_link(
            environment_id,
            &child_id,
            str_field(&controls.thread, "title")
        )),
    );
    result.insert(
        "childRunId".into(),
        child_run.as_ref().map_or(Value::Null, |r| r["id"].clone()),
    );
    result.insert("childNodeId".into(), task["id"].clone());
    result.insert("status".into(), json!(status));
    result.insert("workState".into(), json!(work_state));
    result.insert("hasPendingChildRuns".into(), json!(pending_runs));
    result.insert(
        "latestTerminalRunId".into(),
        terminal_run
            .as_ref()
            .map_or(Value::Null, |r| r["id"].clone()),
    );
    result.insert(
        "latestTerminalStatus".into(),
        latest_status
            .filter(|s| terminal(s))
            .map_or(Value::Null, |s| json!(s)),
    );
    result.insert(
        "latestTerminalSummary".into(),
        if latest_summary == derived {
            Value::Null
        } else {
            latest_summary
        },
    );
    result.insert(
        "latestTerminalResultContextTransferId".into(),
        if latest_transfer == result_transfer_id {
            Value::Null
        } else {
            latest_transfer
        },
    );
    result.insert("providerInstanceId".into(), selection["instanceId"].clone());
    result.insert("model".into(), selection["model"].clone());
    result.insert("executedModel".into(), executed_model);
    result.insert(
        "options".into(),
        selection
            .get("options")
            .filter(|o| o.is_array())
            .cloned()
            .unwrap_or_else(|| json!([])),
    );
    result.insert("summary".into(), derived);
    result.insert("resultContextTransferId".into(), result_transfer_id);
    result.insert("hasPendingQuestion".into(), json!(has_question));
    result.insert("pendingApproval".into(), approval);
    result.insert("waitTimedOut".into(), json!(wait_timed_out));
    let ends_wait = has_question || !result["pendingApproval"].is_null() || terminal(status);
    if !(ends_wait || delivery_state(&task) == Some("disposed")) {
        result.insert("next".into(), json!(RUNNING_TASK_NEXT));
    }
    let acknowledge =
        terminal(status) && !matches!(delivery_state(&task), Some("acknowledged" | "disposed"));
    Ok(TaskRead {
        result: Value::Object(result),
        acknowledge,
        unanswered_remote: None,
    })
}

/// `readTask`: the task's state, acknowledging a terminal result the caller now saw.
async fn read_task(
    state: &SharedState,
    caller: &Caller,
    thread: &ThreadCaller,
    task_id: &str,
    wait_timed_out: bool,
    acknowledge: bool,
) -> Result<Value, Value> {
    access::require_orchestration(caller)?;
    let (environment, parent, task) = (
        state.environment_id.clone(),
        thread.thread_id.clone(),
        task_id.to_owned(),
    );
    let mut read = read(state, move |connection| {
        read_task_records(connection, &environment, &parent, &task, wait_timed_out)
    })
    .await?;
    if let Some(task) = read.unanswered_remote.take()
        && remote::run_status(state, thread, &task).await.as_deref() == Some("starting")
    {
        read.result["status"] = json!("starting");
    }
    if acknowledge && read.acknowledge {
        let parent = thread.thread_id.clone();
        let instance = thread.provider_instance_id.clone();
        let observing = read_runs(state, &parent)
            .await?
            .into_iter()
            .filter(|run| run["providerInstanceId"] == instance.as_str())
            .collect::<Vec<_>>();
        let observed = latest_active_run(&observing).map_or(Value::Null, |run| run["id"].clone());
        let command = json!({
            "type": "delegated_task.completion-delivery.acknowledge",
            "commandId": stable_command_id(caller, &uuid::Uuid::new_v4().to_string(), "task-status-acknowledge"),
            "parentThreadId": thread.thread_id,
            "taskId": task_id,
            "observedByRunId": observed,
        });
        if let Err(error) = state.orchestrator.dispatch_json(command).await {
            return Err(orchestration_error(format!(
                "Unable to acknowledge delegated task {task_id}: {error}"
            )));
        }
    }
    Ok(read.result)
}

pub(crate) async fn read_runs(state: &SharedState, thread_id: &str) -> Result<Vec<Value>, Value> {
    let id = thread_id.to_owned();
    read(state, move |connection| {
        runs(connection, &id).map_err(refusal)
    })
    .await
}

fn ends_wait(result: &Value) -> bool {
    result["hasPendingQuestion"] == true
        || !result["pendingApproval"].is_null()
        || terminal(str_field(result, "status").unwrap_or_default())
}

/// `waitForTask`: re-read on each parent or child commit until the wait ends or times out.
async fn wait_for_task(
    state: &SharedState,
    caller: &Caller,
    thread: &ThreadCaller,
    task_id: &str,
    timeout: Duration,
) -> Result<Option<Value>, Value> {
    let mut updates = state.orchestrator.engine.subscribe();
    let deadline = tokio::time::Instant::now() + timeout;
    let initial = read_task(state, caller, thread, task_id, false, true).await?;
    if ends_wait(&initial) {
        return Ok(Some(initial));
    }
    let child = str_field(&initial, "childThreadId")
        .unwrap_or_default()
        .to_owned();
    let parent = thread.thread_id.clone();
    loop {
        let woke = tokio::time::timeout_at(deadline, async {
            loop {
                match updates.recv().await {
                    Ok(published) => {
                        if let Published::Thread { thread_id, events } = &*published
                            && events.iter().any(|stored| {
                                let event = &stored.event;
                                (*thread_id == child
                                    && matches!(
                                        event.kind,
                                        "run.updated"
                                            | "runtime-request.updated"
                                            | "subagent.updated"
                                    ))
                                    || (*thread_id == parent
                                        && event.kind == "subagent.updated"
                                        && event.payload["id"] == task_id)
                            })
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
        if woke.is_err() {
            return Ok(None);
        }
        let read = read_task(state, caller, thread, task_id, false, true).await?;
        if ends_wait(&read) {
            return Ok(Some(read));
        }
    }
}

/// `awaitTask`: blocks for `mode=wait`; a wait that ends without a terminal result upgrades the
/// task's wake so a later result still reaches the parent.
async fn await_task(
    state: &SharedState,
    caller: &Caller,
    thread: &ThreadCaller,
    task_id: &str,
    wake_key: &str,
    timeout_ms: Option<f64>,
) -> Result<Value, Value> {
    let timeout = timeout_ms
        .unwrap_or(DEFAULT_WAIT_TIMEOUT_MS)
        .clamp(1.0, MAX_WAIT_TIMEOUT_MS);
    let waited = wait_for_task(
        state,
        caller,
        thread,
        task_id,
        Duration::from_millis(timeout as u64),
    )
    .await;
    let delivered = matches!(&waited, Ok(Some(result)) if terminal(str_field(result, "status").unwrap_or_default()));
    if !delivered {
        let command = json!({
            "type": "delegated_task.wake-policy",
            "commandId": stable_command_id(caller, wake_key, "delegate-task-wake-policy"),
            "parentThreadId": thread.thread_id,
            "taskId": task_id,
            "completionWake": "always",
        });
        if let Err(error) = state.orchestrator.dispatch_json(command).await {
            eprintln!("delegate_task wake policy for {task_id} failed: {error}");
        }
    }
    match waited? {
        Some(result) if delivered => Ok(result),
        waited => read_task(state, caller, thread, task_id, waited.is_none(), true).await,
    }
}

/// The target a delegation names, as `resolveTarget` resolves it.
pub(super) struct Target {
    pub model_selection: Value,
    pub supported_runtime_modes: Vec<Value>,
}

/// `instanceDefaultModel`: the user's top starred model on the instance, else the top visible one.
fn instance_default_model(settings: &Map<String, Value>, provider: &Value) -> Option<String> {
    let instance = str_field(provider, "instanceId").unwrap_or_default();
    let starred: Vec<String> = settings
        .get("favorites")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|f| f["provider"] == instance)
        .filter_map(|f| str_field(f, "model"))
        .map(|m| super::capabilities::favorite_slug(provider, m))
        .collect();
    let preferences = settings
        .get("providerModelPreferences")
        .and_then(|p| p.get(instance))
        .cloned()
        .unwrap_or(Value::Null);
    let models = super::capabilities::visible_models(provider, &preferences);
    models
        .iter()
        .find(|m| starred.iter().any(|s| m["slug"] == s.as_str()))
        .or_else(|| models.first())
        .map(|m| str_field(m, "slug").unwrap_or_default().to_owned())
        .or_else(|| {
            provider["models"]
                .as_array()
                .and_then(|models| models.first())
                .and_then(|m| str_field(m, "slug"))
                .map(str::to_owned)
        })
}

/// `knownOptions`.
fn known_options(options: &Value, descriptors: Option<&Value>) -> Value {
    let Some(options) = options.as_array() else {
        return Value::Null;
    };
    match descriptors.and_then(Value::as_array) {
        None => json!(options),
        Some(descriptors) => json!(
            options
                .iter()
                .filter(|o| descriptors.iter().any(|d| d["id"] == o["id"]))
                .cloned()
                .collect::<Vec<_>>()
        ),
    }
}

/// `resolveTarget`.
#[allow(clippy::too_many_lines)]
pub(super) fn resolve_target(
    settings: &Map<String, Value>,
    providers: &[Value],
    parent: &Value,
    target: Option<&Value>,
    replay: bool,
) -> Result<Target, Value> {
    let inherited = &parent["modelSelection"];
    let inherited_instance = str_field(inherited, "instanceId").unwrap_or_default();
    let project = str_field(parent, "projectId");
    let requested_driver = target.and_then(|t| str_field(t, "driverKind"));
    let mut instance = target
        .and_then(|t| str_field(t, "providerInstanceId"))
        .map(str::to_owned);
    let enabled = |provider: &Value| provider["enabled"] == true;
    if instance.is_none()
        && let Some(driver) = requested_driver
    {
        let candidates: Vec<&Value> = providers
            .iter()
            .filter(|p| p["driver"] == driver && enabled(p))
            .collect();
        if candidates.is_empty() {
            return Err(failure(
                "provider_unavailable",
                &format!("No V2 provider adapter is registered for driver {driver}."),
            ));
        }
        let healthy: Vec<&Value> = candidates
            .into_iter()
            .filter(|c| super::capabilities::constraints(c, true).is_empty())
            .collect();
        let mut ordered: Vec<&Value> = healthy
            .iter()
            .copied()
            .filter(|c| c["instanceId"] == inherited_instance)
            .collect();
        ordered.extend(
            healthy
                .iter()
                .copied()
                .filter(|c| c["instanceId"] != inherited_instance),
        );
        instance = ordered
            .into_iter()
            .map(|c| str_field(c, "instanceId").unwrap_or_default())
            .find(|id| replay || project_instance_enabled(settings, project, id))
            .map(str::to_owned);
        if instance.is_none() {
            return Err(failure(
                "provider_unavailable",
                &if healthy.is_empty() {
                    format!("No available V2 provider instance for driver {driver}.")
                } else {
                    format!("No instance of driver {driver} is enabled for this project.")
                },
            ));
        }
    }
    let instance = instance.unwrap_or_else(|| inherited_instance.to_owned());
    let Some(provider) = providers
        .iter()
        .find(|p| p["instanceId"] == instance.as_str())
    else {
        return Err(failure(
            "provider_unavailable",
            &format!("Provider instance {instance} is not registered."),
        ));
    };
    if let Some(driver) = requested_driver
        && provider["driver"] != driver
    {
        return Err(failure(
            "invalid_request",
            &format!(
                "Provider instance {instance} uses driver {}, not {driver}.",
                str_field(provider, "driver").unwrap_or_default()
            ),
        ));
    }
    let constraints = super::capabilities::constraints(provider, enabled(provider));
    if !constraints.is_empty() {
        return Err(failure(
            "provider_unavailable",
            &format!(
                "Provider {instance} cannot run a child task: {}",
                constraints.join(" ")
            ),
        ));
    }
    let requested_model = target.and_then(|t| str_field(t, "model"));
    let model = match requested_model {
        Some(model) => Some(model.to_owned()),
        None if instance == inherited_instance => str_field(inherited, "model").map(str::to_owned),
        None if replay => provider["models"]
            .as_array()
            .and_then(|m| m.first())
            .and_then(|m| str_field(m, "slug"))
            .map(str::to_owned),
        None => instance_default_model(settings, provider),
    };
    let Some(model) = model else {
        return Err(failure(
            "model_unavailable",
            &format!("Provider {instance} has no model available for inheritance."),
        ));
    };
    let requested_options = target
        .and_then(|t| t.get("options"))
        .filter(|o| !o.is_null());
    let catalog_model = requested_model
        .and_then(|_| model_catalog_switched_by_options(provider, &model, requested_options));
    if requested_model.is_some() && catalog_model.is_none() {
        require_advertised_model(provider, &model)?;
    }
    let advertised = advertised_model(provider, &model);
    let descriptors = advertised
        .or(catalog_model)
        .and_then(|m| m["capabilities"].get("optionDescriptors"));
    let validated = validate_model_options(provider, &model, requested_options, catalog_model);
    let requested = if replay {
        validated.ok().flatten()
    } else {
        validated?
    };
    if !replay {
        let held = (instance == inherited_instance).then(|| &inherited["options"]);
        let all_descriptors = descriptors
            .and_then(Value::as_array)
            .map(|d| d.iter().collect::<Vec<_>>())
            .unwrap_or_default();
        refuse_agent_mode_pick(
            str_field(parent, "runtimeMode").unwrap_or_default(),
            requested.as_ref().or(requested_options),
            &all_descriptors,
            held,
        )?;
    }
    let inherited_advertised =
        advertised_model(provider, str_field(inherited, "model").unwrap_or_default())
            .and_then(|m| str_field(m, "slug"))
            .unwrap_or(str_field(inherited, "model").unwrap_or_default());
    let inherits = instance == inherited_instance
        && advertised
            .and_then(|m| str_field(m, "slug"))
            .unwrap_or(&model)
            == inherited_advertised;
    let mut options = if inherits {
        known_options(&inherited["options"], descriptors)
    } else {
        Value::Null
    };
    if let Some(requested) = requested
        .as_ref()
        .or(requested_options)
        .filter(|o| o.is_array())
    {
        let mut selections: Vec<Value> = if requested.as_array().is_some_and(Vec::is_empty) {
            Vec::new()
        } else {
            options.as_array().cloned().unwrap_or_default()
        };
        for selection in requested.as_array().into_iter().flatten() {
            match selections.iter_mut().find(|s| s["id"] == selection["id"]) {
                Some(existing) => *existing = selection.clone(),
                None => selections.push(selection.clone()),
            }
        }
        options = json!(selections);
    }
    let mut model_selection = json!({"instanceId": instance, "model": model});
    if !options.is_null() {
        model_selection["options"] = options;
    }
    let _ = provider_option_descriptors;
    Ok(Target {
        model_selection,
        supported_runtime_modes: provider["supportedRuntimeModes"]
            .as_array()
            .cloned()
            .unwrap_or_default(),
    })
}

/// `taskPrompt`.
pub(crate) fn task_prompt(args: &Value) -> String {
    let task = str_field(args, "task").unwrap_or_default();
    match str_field(args, "role") {
        None | Some("general") => task.to_owned(),
        Some(role) => format!("Act as the {role} sub-agent for this task.\n\n{task}"),
    }
}

#[allow(clippy::too_many_lines)]
pub async fn delegate(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let title = first_line_title(str_field(args, "title"));
    // Some providers send the whole target object as JSON text.
    let target = match args.get("target") {
        Some(Value::String(text)) => serde_json::from_str::<Value>(text).ok(),
        other => other.cloned(),
    };
    if let Some(environment) = target.as_ref().and_then(|t| str_field(t, "environmentId"))
        && environment != state.environment_id
    {
        access::require_orchestration(caller)?;
        let thread = thread_caller(caller, "delegate_task")?;
        let target = target.as_ref().unwrap_or(&Value::Null);
        // The task's child runs as an ordinary thread there; this thread keeps the task.
        let task_id = remote::delegate(
            state,
            caller,
            thread,
            environment,
            target,
            title.as_deref(),
            args,
        )
        .await?;
        return ok(if str_field(args, "mode") == Some("wait") {
            let timeout = args.get("timeoutMs").and_then(Value::as_f64);
            await_task(state, caller, thread, &task_id, &task_id, timeout).await?
        } else {
            read_task(state, caller, thread, &task_id, false, true).await?
        });
    }
    access::require_orchestration(caller)?;
    let thread = acts_as_caller(state, caller).await?;
    let Some(parent) = access::shell(state, &thread.thread_id).await? else {
        return Err(orchestration_error(format!(
            "Unable to read thread {}: thread not found",
            thread.thread_id
        )));
    };
    if let Some(project) = target.as_ref().and_then(|t| str_field(t, "projectId"))
        && Some(project) != str_field(&parent, "projectId")
    {
        return Err(failure(
            "invalid_request",
            "A local task runs in this thread's project. Omit target.projectId, or pass target.environmentId to run it in that environment's project.",
        ));
    }
    let parent_runs = read_runs(state, &thread.thread_id).await?;
    let parent_run = latest_active_run(&parent_runs).cloned();
    let Some(parent_run) = parent_run.filter(|run| {
        !run["rootNodeId"].is_null()
            && run["providerInstanceId"] == thread.provider_instance_id.as_str()
    }) else {
        return Err(failure(
            "parent_not_active",
            "Delegated tasks require an active run owned by this MCP provider session.",
        ));
    };
    let settings = read_settings(&state.config.settings_path());
    let providers = read_providers(&state.config.caches_dir(), &settings);
    let key = str_field(args, "clientRequestId")
        .map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_owned);
    let command_id = stable_command_id(caller, &key, "delegate-task");
    let replay = {
        let id = command_id.clone();
        read(state, move |connection| {
            connection
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM orchestration_command_receipts WHERE command_id = ?1)",
                    [id],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(|e| orchestration_error(e.to_string()))
        })
        .await?
    };
    let resolved = resolve_target(&settings, &providers, &parent, target.as_ref(), replay)?;
    let instance = str_field(&resolved.model_selection, "instanceId")
        .unwrap_or_default()
        .to_owned();
    let runtime_mode = resolve_runtime_mode(
        str_field(&parent, "runtimeMode").unwrap_or_default(),
        str_field(args, "runtimeMode"),
        Some((&instance, &resolved.supported_runtime_modes)),
    )?;
    let interaction_mode = resolve_interaction_mode(
        str_field(&parent, "interactionMode").unwrap_or_default(),
        str_field(args, "interactionMode"),
    )?;
    let workspace_strategy = if str_field(args, "isolation") == Some("worktree") && !replay {
        Some(child_worktree_strategy(state, &parent).await?)
    } else {
        None
    };
    if !replay && !project_instance_enabled(&settings, str_field(&parent, "projectId"), &instance) {
        return Err(failure(
            "invalid_request",
            &format!(
                "Provider instance \"{instance}\" is disabled for project {}.",
                str_field(&parent, "projectId").unwrap_or_default()
            ),
        ));
    }
    let wait = str_field(args, "mode") == Some("wait");
    let mut command = json!({
        "type": "delegated_task.request",
        "createdBy": "agent",
        "creationSource": "mcp",
        "commandId": command_id,
        "parentThreadId": thread.thread_id,
        "parentRunId": parent_run["id"],
        "parentNodeId": parent_run["rootNodeId"],
        "task": task_prompt(args),
    });
    if let Some(title) = &title {
        command["title"] = json!(title);
    }
    command["modelSelection"] = resolved.model_selection;
    command["runtimeMode"] = json!(runtime_mode);
    command["interactionMode"] = json!(interaction_mode);
    if let Some(strategy) = workspace_strategy {
        command["workspaceStrategy"] = strategy;
    }
    command["completionWake"] = json!(if wait { "settled_only" } else { "always" });
    if let Err(error) = state.orchestrator.dispatch_json(command).await {
        let message = match error {
            CommitError::Refused(refusal) => refusal.0,
            other => other.to_string(),
        };
        return Err(orchestration_error(format!(
            "Unable to create delegated task: {message}"
        )));
    }
    // `threadLaunch.prepareRun`: a child run waiting for its worktree is prepared here; it
    // finds nothing to do when the child has none (or a retry already prepared it).
    let (orchestrator, child, prepared_by) = (
        state.orchestrator.clone(),
        delegation::task_thread_id(&command_id),
        command_id.clone(),
    );
    tokio::spawn(async move { orchestrator.prepare_workspace(&child, &prepared_by).await });
    let task_id = task_node_id(&command_id);
    let result = if wait {
        await_task(
            state,
            caller,
            thread,
            &task_id,
            &key,
            args.get("timeoutMs").and_then(Value::as_f64),
        )
        .await?
    } else {
        read_task(state, caller, thread, &task_id, false, true).await?
    };
    ok(result)
}

/// `isolation: "worktree"`: the child's new worktree starts from the parent checkout's commit,
/// named by the parent's branch when that branch still points there.
async fn child_worktree_strategy(state: &SharedState, parent: &Value) -> Result<Value, Value> {
    use crate::vcs::worktree::resolve_commit;
    let project_id = str_field(parent, "projectId")
        .unwrap_or_default()
        .to_owned();
    let lookup = project_id.clone();
    let project: Option<(String, String)> = read(state, move |connection| {
        connection
            .query_row(
                "SELECT workspace_root, title FROM projection_projects
                 WHERE project_id = ?1 AND deleted_at IS NULL",
                [&lookup],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| {
                orchestration_error(format!("Unable to read project {lookup}: {error}"))
            })
    })
    .await?;
    let non_git = match &project {
        Some((root, _)) => !crate::vcs::checkpoints::is_git_repository(root)
            .await
            .unwrap_or(true),
        None => false,
    };
    if non_git {
        return child_folder_strategy(state, &project_id, parent).await;
    }
    let Some((root, title)) = project else {
        return Err(failure(
            "invalid_request",
            &format!("Project {project_id} was not found."),
        ));
    };
    let parent_worktree = str_field(parent, "worktreePath");
    let base = resolve_commit(parent_worktree.unwrap_or(&root), "HEAD")
        .await
        .map_err(|_| {
            failure(
                "invalid_request",
                "Unable to resolve the parent checkout commit.",
            )
        })?;
    // Preparation creates the worktree from the project root, which must have the commit.
    if parent_worktree.is_some() && resolve_commit(&root, &base).await.is_err() {
        return Err(failure(
            "invalid_request",
            &format!(
                "Isolation \"worktree\" creates the child checkout in project \"{title}\" ({root}), which does not contain the parent checkout's commit. Use isolation \"shared\" to work in the parent's checkout."
            ),
        ));
    }
    let branch = str_field(parent, "branch");
    let branch_at_base = match branch {
        Some(branch) => resolve_commit(&root, &format!("refs/heads/{branch}"))
            .await
            .is_ok_and(|sha| sha == base),
        None => false,
    };
    Ok(json!({
        "type": "worktree",
        "baseRef": if branch_at_base { branch.unwrap_or_default() } else { base.as_str() },
        "startFromOrigin": false,
    }))
}

/// `childWorktreeRepositories`: a plain project folder has no commit of its own, so each repository
/// starts from the parent's branch where it has it; `HEAD` leaves it on its default branch.
async fn child_folder_strategy(
    state: &SharedState,
    project_id: &str,
    parent: &Value,
) -> Result<Value, Value> {
    use crate::workspace::{task_folder_create, task_folders};
    let engine = &state.orchestrator.engine;
    let refused = |detail: &str| {
        failure(
            "invalid_request",
            &format!("{detail} Use isolation \"shared\" to work in the parent's folder."),
        )
    };
    let folder = match str_field(parent, "worktreePath") {
        Some(path) => task_folders::find(engine, path)
            .await
            .map_err(|_| refused("Could not read task folders."))?,
        None => None,
    };
    let chosen: Option<Vec<String>> = folder.map(|folder| {
        let checkouts = folder.repositories();
        checkouts.into_iter().map(|c| c.repository).collect()
    });
    let plan = task_folder_create::plan(engine, project_id, chosen.as_deref())
        .await
        .map_err(|error| refused(&error.detail))?;
    if let Some(plan) = plan {
        plan.require_some_repository()
            .map_err(|error| refused(&error.detail))?;
    }
    let mut strategy = json!({
        "type": "worktree",
        "baseRef": str_field(parent, "branch").unwrap_or("HEAD"),
    });
    if let Some(chosen) = chosen {
        let repositories: Vec<Value> = chosen.iter().map(|path| json!({"path": path})).collect();
        strategy["repositories"] = json!(repositories);
    }
    Ok(strategy)
}

pub async fn status(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let thread = acts_as_caller(state, caller).await?;
    let task_id = str_field(args, "taskId").unwrap_or_default();
    ok(read_task(state, caller, thread, task_id, false, true).await?)
}

fn agent_stop_reason(reason: Option<&str>) -> String {
    match reason {
        None => "Stopped by an agent".into(),
        Some(reason) => format!("Stopped by an agent: {reason}"),
    }
}

/// `cancelTask`: the child stops (with every task under it), its queued turns for the task are
/// removed, and the task's completion delivery is disposed.
#[allow(clippy::too_many_lines)]
pub async fn cancel(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let thread = acts_as_caller(state, caller).await?;
    let task_id = str_field(args, "taskId").unwrap_or_default().to_owned();
    let current = read_task(state, caller, thread, &task_id, false, false).await?;
    if current["childThreadId"].is_null() {
        // The task runs in a linked environment: its thread there is stopped through the link.
        let (parent, id) = (thread.thread_id.clone(), task_id.clone());
        let task = read(state, move |connection| {
            crate::orchestration::remote_task::remote_task(connection, &parent, &id)
                .map_err(refusal)?
                .ok_or_else(|| task_not_found(connection, &parent, &id))
        })
        .await?;
        return remote::cancel(state, caller, thread, &task, args).await;
    }
    let child_id = str_field(&current, "childThreadId")
        .unwrap_or_default()
        .to_owned();
    let key = str_field(args, "clientRequestId")
        .map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_owned);
    let parent = access::shell(state, &thread.thread_id)
        .await?
        .unwrap_or(Value::Null);
    let limits_runtime = str_field(&parent, "runtimeMode")
        .unwrap_or_default()
        .to_owned();
    let limits_interaction = str_field(&parent, "interactionMode")
        .unwrap_or_default()
        .to_owned();
    // Every thread the cancel stops is checked against the caller's modes first.
    let mut pending = vec![child_id.clone()];
    while let Some(id) = pending.pop() {
        if let Some(shell) = access::shell(state, &id).await? {
            resolve_runtime_mode(&limits_runtime, str_field(&shell, "runtimeMode"), None)?;
            resolve_interaction_mode(&limits_interaction, str_field(&shell, "interactionMode"))?;
        }
        let owner = id.clone();
        let children = read(state, move |connection| {
            Ok(delegation::subagents(connection, &owner)
                .map_err(refusal)?
                .into_iter()
                .filter(|task| task["origin"] == "app_owned")
                .filter_map(|task| str_field(&task, "childThreadId").map(str::to_owned))
                .collect::<Vec<_>>())
        })
        .await?;
        pending.extend(children);
    }
    let (parent_id, lookup) = (thread.thread_id.clone(), task_id.clone());
    let parent_task = read(state, move |connection| {
        Ok(delegation::subagents(connection, &parent_id)
            .map_err(refusal)?
            .into_iter()
            .find(|task| task["id"] == lookup.as_str() && task["origin"] == "app_owned"))
    })
    .await?;
    let reason = agent_stop_reason(str_field(args, "reason"));
    let stop_command_id = stable_command_id(caller, &key, "cancel-task");
    let not_cancellable = |error: String| {
        failure(
            "task_not_cancellable",
            &format!("Unable to stop delegated task {task_id}: {error}"),
        )
    };
    let stop_child = async {
        state
            .orchestrator
            .stop_delegated_tasks(&child_id, &stop_command_id, Some(&reason))
            .await
            .map_err(not_cancellable)?;
        state
            .orchestrator
            .dispatch_json(json!({
                "type": "thread.stop",
                "commandId": stop_command_id,
                "threadId": child_id,
                "stopDelegatedTasks": false,
                "reason": reason,
            }))
            .await
            .map_err(|error| not_cancellable(error.to_string()))?;
        let child_runs = read_runs(state, &child_id).await?;
        let (child, parent_thread) = (child_id.clone(), thread.thread_id.clone());
        let parent_messages = read(state, move |connection| {
            delegation::payloads(
                connection,
                "SELECT payload_json FROM orchestration_v2_projection_messages
                 WHERE thread_id = ?1 AND role = 'user'",
                &child,
            )
            .map_err(refusal)
            .map(|messages| {
                messages
                    .into_iter()
                    .filter(|m| m["senderThreadId"] == parent_thread.as_str())
                    .map(|m| m["id"].clone())
                    .collect::<Vec<_>>()
            })
        })
        .await?;
        for run in child_runs {
            if run["status"] != "queued"
                || (run["delegatedTaskId"] != task_id.as_str()
                    && run["id"] != current["childRunId"]
                    && !parent_messages.contains(&run["userMessageId"]))
            {
                continue;
            }
            let run_id = str_field(&run, "id").unwrap_or_default();
            state
                .orchestrator
                .dispatch_json(json!({
                    "type": "queued-run.cancel",
                    "commandId": stable_command_id(caller, &key, &format!("cancel-task-queued-run:{run_id}")),
                    "threadId": child_id,
                    "runId": run_id,
                }))
                .await
                .map_err(|error| orchestration_error(error.to_string()))?;
        }
        Ok::<(), Value>(())
    };
    let dispose = async {
        if parent_task.as_ref().and_then(delivery_state) == Some("disposed") {
            return Ok(());
        }
        state
            .orchestrator
            .dispatch_json(json!({
                "type": "delegated_task.completion-delivery.dispose",
                "commandId": stable_command_id(caller, &key, "cancel-task-completion-delivery"),
                "parentThreadId": thread.thread_id,
                "taskId": task_id,
            }))
            .await
            .map(|_| ())
            .map_err(|error| {
                orchestration_error(format!(
                    "Unable to dispose delegated task {task_id} completion delivery: {error}"
                ))
            })
    };
    let status = str_field(&current, "status").unwrap_or_default().to_owned();
    if terminal(&status) {
        stop_child.await?;
        dispose.await?;
        return ok(json!({"taskId": task_id, "status": status}));
    }
    let child_runs = read_runs(state, &child_id).await?;
    if current["workState"] != "waiting_for_children"
        && latest_active_run(&child_runs).is_none()
        && !child_runs.iter().any(|run| {
            run["status"] == "queued"
                && (run["delegatedTaskId"] == task_id.as_str()
                    || run["id"] == current["childRunId"])
        })
    {
        return Err(failure(
            "task_not_cancellable",
            &format!("Delegated task {task_id} has no interruptible child run."),
        ));
    }
    stop_child.await?;
    if let Err(error) = dispose.await {
        eprintln!("task_cancel: delivery dispose failed: {error}");
    }
    ok(json!({"taskId": task_id, "status": "cancel_requested"}))
}
