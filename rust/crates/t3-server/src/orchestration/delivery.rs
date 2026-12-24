//! A delegated task once its child's work ends (`finalizeAppOwnedSubagent`), and the completion
//! delivery that wakes the parent (`planDelegatedCompletionDelivery`,
//! `offerDelegatedCompletionDelivery`, `finalizeDelegatedCompletionDelivery`), plus the commands
//! on a task's delivery (acknowledge, dispose, wake policy).

use rusqlite::{Connection, OptionalExtension};
use serde_json::{Map, Value, json};

use super::commands::reorder;
use super::delegation::{canonical_message, canonical_subagent, payloads, source_point, subagents};
use super::engine::{Plan, Refusal};
use super::ids::enc;
use super::mutations::{load_thread, runs};
use super::sink::{Effect, Event, read_payload};
use super::{ids, str_field};

fn sql(error: rusqlite::Error) -> Refusal {
    Refusal(error.to_string())
}

const TERMINAL_RUN: [&str; 5] = [
    "completed",
    "failed",
    "cancelled",
    "interrupted",
    "rolled_back",
];
const DELEGATED_RESULT_INLINE_BYTES: usize = 16_000;

fn status(value: &Value) -> &str {
    str_field(value, "status").unwrap_or_default()
}

/// `isTerminalDelegatedTaskStatus`.
pub fn terminal_task_status(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled" | "interrupted")
}

/// `delegatedTaskTerminalStatus`.
pub fn task_terminal_status(run_status: &str) -> Option<&'static str> {
    match run_status {
        "completed" => Some("completed"),
        "failed" => Some("failed"),
        "cancelled" | "rolled_back" => Some("cancelled"),
        "interrupted" => Some("interrupted"),
        _ => None,
    }
}

/// `isLiveRun`: a waiting run's agent turn is over and still needs a wake.
pub fn is_live_run(run: &Value) -> bool {
    matches!(status(run), "preparing" | "starting" | "running")
}

/// `isOrchestrationV2WorkActive`.
pub fn work_active(status: &str) -> bool {
    matches!(status, "pending" | "running" | "waiting")
}

pub fn delivery_state(task: &Value) -> Option<&str> {
    str_field(&task["completionDelivery"], "state")
}

/// `runRanAfter`: ended later, or at the same time with a later ordinal; unfinished runs last.
pub fn ran_after(run: &Value, other: &Value) -> bool {
    let end = |candidate: &Value| super::date_ms(candidate, "completedAt").unwrap_or(i64::MAX);
    let ordinal = |candidate: &Value| candidate["ordinal"].as_i64().unwrap_or_default();
    if end(run) == end(other) {
        ordinal(run) > ordinal(other)
    } else {
        end(run) > end(other)
    }
}

fn latest_first(a: &&Value, b: &&Value) -> std::cmp::Ordering {
    if ran_after(a, b) {
        std::cmp::Ordering::Less
    } else if ran_after(b, a) {
        std::cmp::Ordering::Greater
    } else {
        std::cmp::Ordering::Equal
    }
}

/// `runOutcome`: completed work that lost awaited background work ended interrupted.
pub fn run_outcome(run: &Value) -> String {
    let lost_awaited = run["restartCancelledBackgroundWork"]
        .as_array()
        .is_some_and(|work| {
            work.iter().any(|w| {
                w["awaited"] == true || !matches!(str_field(w, "kind"), Some("shell" | "monitor"))
            })
        });
    if matches!(status(run), "completed" | "cancelled") && lost_awaited {
        "interrupted".into()
    } else {
        status(run).to_owned()
    }
}

/// `subagentHoldsCompletion`.
pub fn holds_completion(task: &Value) -> bool {
    work_active(status(task))
        || (status(task) != "idle" && matches!(delivery_state(task), Some("pending" | "claimed")))
}

/// `backgroundWorkHoldsCompletion`: subagents and awaited background tasks hold a result.
pub fn background_holds(tasks: &Value) -> bool {
    tasks.as_array().is_some_and(|tasks| {
        tasks.iter().any(|task| {
            task["awaited"] == true
                || matches!(
                    str_field(task, "kind"),
                    Some("subagent" | "background_task")
                )
        })
    })
}

/// The background tasks of a provider thread that hold its result back.
pub fn holding_task_ids(provider_thread: &Value) -> std::collections::HashSet<String> {
    provider_thread["pendingBackgroundTasks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|task| background_holds(&json!([task])))
        .filter_map(|task| str_field(task, "taskId").map(str::to_owned))
        .collect()
}

/// `wakeWorkStartedAt`: a run a wake (a notice, a delegated result, a continuation, or a child's
/// message) starts continues the thread's work, so it keeps when that work started.
/// `delivery` is `immediate`, `automatic-queue` or `explicit-queue`.
pub fn wake_work_started_at(
    connection: &Connection,
    thread_id: &str,
    trigger: &Value,
    restart_continuation: bool,
    delivery: &str,
) -> Result<Option<Value>, Refusal> {
    let present = |key: &str| trigger.get(key).is_some_and(|v| !v.is_null());
    let sender = str_field(trigger, "senderThreadId");
    let child_message = trigger["createdBy"] == "agent"
        && trigger["creationSource"] == "mcp"
        && sender.is_some()
        && (delivery == "automatic-queue"
            || (delivery == "immediate"
                && subagents(connection, thread_id)?.iter().any(|task| {
                    task["origin"] == "app_owned" && task["childThreadId"].as_str() == sender
                })));
    if !present("notification")
        && !present("delegatedCompletion")
        && !restart_continuation
        && !child_message
    {
        return Ok(None);
    }
    let previous = runs(connection, thread_id)?
        .into_iter()
        .filter(|run| !run["startedAt"].is_null())
        .max_by_key(|run| {
            (
                super::date_ms(run, "startedAt").unwrap_or_default(),
                run["ordinal"].as_i64().unwrap_or_default(),
            )
        });
    Ok(previous.map(|run| {
        ["workStartedAt", "startedAt", "requestedAt"]
            .iter()
            .map(|key| run[*key].clone())
            .find(|value| !value.is_null())
            .unwrap_or(Value::Null)
    }))
}

/// The child records `delegatedTaskProgress` reads.
pub struct ChildControls {
    pub thread: Value,
    pub runs: Vec<Value>,
    /// User messages.
    pub messages: Vec<Value>,
    pub subagents: Vec<Value>,
    pub provider_threads: Vec<Value>,
}

pub fn child_controls(connection: &Connection, child_id: &str) -> Result<ChildControls, Refusal> {
    Ok(ChildControls {
        thread: load_thread(connection, child_id)?,
        runs: runs(connection, child_id)?,
        messages: payloads(
            connection,
            "SELECT payload_json FROM orchestration_v2_projection_messages
             WHERE thread_id = ?1 AND role = 'user' ORDER BY created_at, message_id",
            child_id,
        )?,
        subagents: subagents(connection, child_id)?,
        provider_threads: payloads(
            connection,
            "SELECT payload_json FROM orchestration_v2_projection_provider_threads WHERE thread_id = ?1",
            child_id,
        )?,
    })
}

/// `monitorUpdateRunIds`.
fn monitor_update_run_ids(messages: &[Value], runs: &[&Value]) -> Vec<String> {
    let update_runs: Vec<&Value> = messages
        .iter()
        .filter(|m| {
            m["notification"]["source"]["kind"] == "monitor"
                && m["notification"]["outcome"] == "updated"
        })
        .map(|m| &m["runId"])
        .collect();
    runs.iter()
        .filter(|run| {
            matches!(status(run), "completed" | "queued") && update_runs.contains(&&run["id"])
        })
        .filter_map(|run| str_field(run, "id").map(str::to_owned))
        .collect()
}

pub struct Progress {
    pub state: &'static str,
    pub result_run: Option<Value>,
    pub only_awaits_user_run: bool,
}

/// `delegatedTaskProgress`.
pub fn progress(controls: &ChildControls, unsettled: bool) -> Progress {
    let terminal = |s: &str| TERMINAL_RUN.contains(&s);
    let monitor_scope: Vec<&Value> = controls
        .runs
        .iter()
        .filter(|run| !unsettled || status(run) == "queued")
        .collect();
    let monitor_runs = monitor_update_run_ids(&controls.messages, &monitor_scope);
    let work_runs: Vec<&Value> = controls
        .runs
        .iter()
        .filter(|run| {
            !monitor_runs.iter().any(|id| run["id"] == id.as_str()) && status(run) != "rolled_back"
        })
        .collect();
    let held = |run: &Value| status(run) == "queued" && run["queueHeld"] == true;
    let active = work_runs
        .iter()
        .any(|run| !terminal(status(run)) && !held(run));
    let user_runs: Vec<&Value> = controls
        .messages
        .iter()
        .filter(|m| {
            m["createdBy"] == "user" && m.get("notification").is_none() && !m["runId"].is_null()
        })
        .map(|m| &m["runId"])
        .collect();
    let awaits_user_run = work_runs
        .iter()
        .any(|run| held(run) && user_runs.contains(&&run["id"]));
    let children = controls.subagents.iter().any(holds_completion)
        || controls
            .provider_threads
            .iter()
            .any(|thread| background_holds(&thread["pendingBackgroundTasks"]));
    let mut finished: Vec<&Value> = work_runs
        .iter()
        .copied()
        .filter(|run| terminal(status(run)) && (!run["startedAt"].is_null() || run["ordinal"] == 1))
        .collect();
    finished.sort_by(latest_first);
    let result_run = finished.first().map(|run| (*run).clone());
    let state = if active || awaits_user_run || result_run.is_none() {
        "working"
    } else if children {
        "waiting_for_children"
    } else {
        "result_available"
    };
    Progress {
        state,
        only_awaits_user_run: awaits_user_run && !active && result_run.is_some(),
        result_run,
    }
}

/// `delegatedTaskRuns`: a follow-up's runs, and the untagged wakes for subagents they started.
pub fn task_runs(controls: &ChildControls, task_id: &str) -> Vec<Value> {
    let mut owned: Vec<String> = controls
        .runs
        .iter()
        .filter(|run| str_field(run, "delegatedTaskId") == Some(task_id))
        .filter_map(|run| str_field(run, "id").map(str::to_owned))
        .collect();
    let untagged: Vec<String> = controls
        .runs
        .iter()
        .filter(|run| run.get("delegatedTaskId").is_none())
        .filter_map(|run| str_field(run, "id").map(str::to_owned))
        .collect();
    let mut grew = !owned.is_empty();
    while grew {
        grew = false;
        for message in &controls.messages {
            let Some(run_id) = str_field(message, "runId") else {
                continue;
            };
            let Some(parent_run) = str_field(&message["delegatedCompletion"], "parentRunId") else {
                continue;
            };
            if untagged.iter().any(|id| id == run_id)
                && !owned.iter().any(|id| id == run_id)
                && owned.iter().any(|id| id == parent_run)
            {
                owned.push(run_id.to_owned());
                grew = true;
            }
        }
    }
    controls
        .runs
        .iter()
        .filter(|run| owned.iter().any(|id| run["id"] == id.as_str()))
        .cloned()
        .collect()
}

/// `delegatedTaskResultRun`.
pub fn task_result_run(runs: &[Value]) -> Option<Value> {
    let mut sorted: Vec<&Value> = runs.iter().collect();
    sorted.sort_by_key(|run| std::cmp::Reverse(run["ordinal"].as_i64().unwrap_or_default()));
    let cancelled_before_start = |run: &Value| {
        status(run) == "cancelled"
            && run["startedAt"].is_null()
            && run.get("restartContinuationOfRunId").is_none()
    };
    let awaited: Vec<&Value> = sorted
        .iter()
        .copied()
        .filter(|run| {
            !cancelled_before_start(run) && !(status(run) == "queued" && run["queueHeld"] == true)
        })
        .collect();
    awaited
        .iter()
        .find(|run| {
            matches!(
                status(run),
                "preparing" | "starting" | "running" | "waiting"
            )
        })
        .or_else(|| awaited.iter().find(|run| status(run) == "queued"))
        .or_else(|| awaited.first())
        .or_else(|| sorted.first())
        .map(|run| (*run).clone())
}

/// `delegatedTaskAwaitsWork`.
pub fn task_awaits_work(runs: &[Value], subagents: &[Value], provider_threads: &[Value]) -> bool {
    let ids: Vec<&Value> = runs.iter().map(|run| &run["id"]).collect();
    subagents
        .iter()
        .any(|task| ids.contains(&&task["runId"]) && holds_completion(task))
        || provider_threads.iter().any(|thread| {
            let tasks: Vec<Value> = thread["pendingBackgroundTasks"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|task| ids.contains(&&task["runId"]))
                .cloned()
                .collect();
            background_holds(&Value::Array(tasks))
        })
}

/// `delegatedTaskReportRuns`: the same task's completed runs before `run`, latest first.
pub fn report_runs(controls: &ChildControls, run: &Value) -> Vec<Value> {
    if status(run) != "completed" {
        return Vec::new();
    }
    let all: Vec<&Value> = controls.runs.iter().collect();
    let monitor_runs = monitor_update_run_ids(&controls.messages, &all);
    let mut earlier: Vec<&Value> = controls
        .runs
        .iter()
        .filter(|candidate| {
            candidate["id"] != run["id"]
                && !candidate["startedAt"].is_null()
                && status(candidate) != "rolled_back"
                && !monitor_runs.iter().any(|id| candidate["id"] == id.as_str())
                && ran_after(run, candidate)
        })
        .collect();
    earlier.sort_by(latest_first);
    let end = earlier.iter().position(|candidate| {
        status(candidate) != "completed"
            || candidate.get("delegatedTaskId") != run.get("delegatedTaskId")
    });
    earlier
        .into_iter()
        .take(end.unwrap_or(usize::MAX))
        .cloned()
        .collect()
}

/// The result text of one run (`resultOfRun`), with its message and turn item.
pub struct RunResult {
    pub text: String,
    pub message_id: Option<String>,
    pub turn_item_id: Option<String>,
}

fn json_rows(
    connection: &Connection,
    query: &str,
    thread_id: &str,
    run_id: &str,
) -> Result<Vec<Value>, Refusal> {
    let mut statement = connection.prepare(query).map_err(sql)?;
    let rows = statement
        .query_map([thread_id, run_id], |row| row.get::<_, String>(0))
        .map_err(sql)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(super::parse_payload(&row.map_err(sql)?).map_err(sql)?);
    }
    Ok(out)
}

/// A run's assistant messages and the turn items a result reads.
pub fn run_records(
    connection: &Connection,
    thread_id: &str,
    run_id: &str,
) -> Result<(Vec<Value>, Vec<Value>), Refusal> {
    let messages = json_rows(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_messages
         WHERE thread_id = ?1 AND run_id = ?2 AND role = 'assistant'",
        thread_id,
        run_id,
    )?;
    let items = json_rows(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_turn_items
         WHERE thread_id = ?1 AND run_id = ?2
           AND type IN ('assistant_message', 'error', 'system_notice', 'run_interrupt_result',
                        'run_interrupt_request')",
        thread_id,
        run_id,
    )?;
    Ok((messages, items))
}

fn result_of_run(
    connection: &Connection,
    thread_id: &str,
    run: &Value,
) -> Result<RunResult, Refusal> {
    let run_id = str_field(run, "id").unwrap_or_default();
    let (messages, items) = run_records(connection, thread_id, run_id)?;
    let ordinal = |item: &Value| item["ordinal"].as_i64().unwrap_or_default();
    let has_text = |value: &Value| {
        !str_field(value, "text")
            .unwrap_or_default()
            .trim()
            .is_empty()
    };
    let turn_item = items
        .iter()
        .filter(|item| item["type"] == "assistant_message" && has_text(item))
        .max_by_key(|item| ordinal(item));
    let texts: Vec<&Value> = messages.iter().filter(|m| has_text(m)).collect();
    let message = texts
        .iter()
        .find(|m| turn_item.is_some_and(|item| item["messageId"] == m["id"]))
        .copied()
        .or_else(|| {
            texts.iter().copied().max_by_key(|m| {
                (
                    super::date_ms(m, "updatedAt").unwrap_or_default(),
                    super::date_ms(m, "createdAt").unwrap_or_default(),
                )
            })
        });
    let failure = if status(run) == "failed" {
        items
            .iter()
            .filter(|item| item["type"] == "error")
            .max_by_key(|item| ordinal(item))
    } else {
        None
    };
    let report = message
        .and_then(|m| str_field(m, "text"))
        .or_else(|| turn_item.and_then(|item| str_field(item, "text")));
    let text = if let Some(failure) = failure {
        let reason = str_field(&failure["failure"], "message").unwrap_or_default();
        match turn_item.filter(|item| ordinal(item) < ordinal(failure)) {
            Some(item) => format!(
                "{reason}\n\nLast assistant message before the run failed:\n\n{}",
                message
                    .and_then(|m| str_field(m, "text"))
                    .or_else(|| str_field(item, "text"))
                    .unwrap_or_default()
            ),
            None => reason.to_owned(),
        }
    } else {
        let base = report.map_or_else(
            || {
                if status(run) == "completed" {
                    "Child task completed without an assistant result.".to_owned()
                } else {
                    format!("Child task ended with status {}.", status(run))
                }
            },
            str::to_owned,
        );
        let notices = [
            ids::run_signal_item(run_id, "provider-stop-reason"),
            ids::run_signal_item(run_id, "interrupt-result"),
        ];
        match items.iter().find(|item| {
            notices.iter().any(|id| item["id"] == id.as_str())
                && status(item) != "cancelled"
                && matches!(
                    str_field(item, "type"),
                    Some("system_notice" | "run_interrupt_result")
                )
        }) {
            Some(notice) => format!(
                "{base}\n\n{}",
                str_field(notice, "message").unwrap_or_default()
            ),
            None => base,
        }
    };
    let executed: Option<String> = str_field(run, "activeAttemptId")
        .and_then(|attempt| {
            connection
                .query_row(
                    "SELECT json_extract(payload_json, '$.model')
                     FROM orchestration_v2_projection_provider_turns
                     WHERE thread_id = ?1 AND json_extract(payload_json, '$.runAttemptId') = ?2
                     ORDER BY json_extract(payload_json, '$.ordinal') DESC LIMIT 1",
                    [thread_id, attempt],
                    |row| row.get(0),
                )
                .optional()
                .transpose()
        })
        .transpose()
        .map_err(sql)?
        .flatten();
    Ok(RunResult {
        text: with_executed_model_note(
            text,
            str_field(&run["modelSelection"], "model").unwrap_or_default(),
            executed.as_deref(),
        ),
        message_id: if failure.is_none() {
            message
                .and_then(|m| str_field(m, "id"))
                .or_else(|| turn_item.and_then(|item| str_field(item, "messageId")))
                .map(str::to_owned)
        } else {
            None
        },
        turn_item_id: failure
            .or(turn_item)
            .and_then(|item| str_field(item, "id"))
            .map(str::to_owned),
    })
}

/// `withExecutedModelNote`: a result, led by a note when the provider reported running another
/// model than requested. Some agents report the model with its thinking level appended.
pub(crate) fn with_executed_model_note(
    result: String,
    requested: &str,
    executed: Option<&str>,
) -> String {
    let as_requested = |executed: &str| {
        executed.strip_prefix(requested).is_some_and(|rest| {
            matches!(
                rest,
                "" | "-minimal" | "-low" | "-medium" | "-high" | "-xhigh" | "-max"
            )
        })
    };
    match executed.filter(|executed| !as_requested(executed)) {
        Some(executed) => format!(
            "Requested model {requested}; the provider reported running {executed}.\n\n{result}"
        ),
        None => result,
    }
}

/// `subagentResultForRun`: a run that completed without saying anything finds its report in
/// the same task's earlier runs.
pub fn result_for_run(
    connection: &Connection,
    thread_id: &str,
    run: &Value,
    reports: &[Value],
) -> Result<RunResult, Refusal> {
    let result = result_of_run(connection, thread_id, run)?;
    if status(run) != "completed" || result.message_id.is_some() || result.turn_item_id.is_some() {
        return Ok(result);
    }
    for earlier in reports {
        let report = result_of_run(connection, thread_id, earlier)?;
        if report.message_id.is_some() || report.turn_item_id.is_some() {
            return Ok(report);
        }
    }
    Ok(result)
}

/// `delegatedCompletionWakeDetail`: each task's result inline while 16 kB last, else a pointer.
pub fn wake_detail(task_ids: &[String], tasks: &[Value]) -> String {
    let mut remaining = DELEGATED_RESULT_INLINE_BYTES;
    task_ids
        .iter()
        .map(|task_id| {
            let task = tasks.iter().find(|task| task["id"] == task_id.as_str());
            let thread = task
                .and_then(|task| str_field(task, "childThreadId"))
                .map(|id| format!(" in child thread {id}"))
                .unwrap_or_default();
            let title = task
                .and_then(|task| str_field(task, "title"))
                .map(|title| format!(" ({title})"))
                .unwrap_or_default();
            let state = task.map_or_else(
                || " reached a terminal state".to_owned(),
                |task| format!(" [{}]", status(task)),
            );
            let label = format!("Delegated task {task_id}{title}{thread}{state}");
            if let Some(result) = task.and_then(|task| str_field(task, "result")) {
                let detail = format!("{label}:\n{result}");
                if detail.len() <= remaining {
                    remaining -= detail.len();
                    return detail;
                }
            }
            format!("{label}. Use task_status with taskId {task_id} to read the result.")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub fn message_by_id(connection: &Connection, message_id: &str) -> Result<Option<Value>, Refusal> {
    read_payload(
        connection,
        "orchestration_v2_projection_messages",
        "message_id",
        message_id,
    )
    .map_err(sql)
}

pub fn run_by_id(connection: &Connection, run_id: &str) -> Result<Option<Value>, Refusal> {
    read_payload(
        connection,
        "orchestration_v2_projection_runs",
        "run_id",
        run_id,
    )
    .map_err(sql)
}

/// `allocate.message`: the thread's next message ordinal with a fresh suffix.
fn new_message_id(connection: &Connection, thread_id: &str) -> Result<String, Refusal> {
    let count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM orchestration_v2_projection_messages WHERE thread_id = ?1",
            [thread_id],
            |row| row.get(0),
        )
        .map_err(sql)?;
    Ok(format!(
        "message:thread:{}:ordinal:{}:{}",
        enc(thread_id),
        count + 1,
        ids::uuid()
    ))
}

pub(super) fn task_ids_of(delivery: &Value) -> Vec<String> {
    delivery["taskIds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|id| id.as_str().map(str::to_owned))
        .collect()
}

/// What `planDelegatedCompletionDelivery` decided for one task.
pub struct DeliveryPlan {
    pub task: Value,
    pub parent_run: Option<Value>,
    pub message: Option<Value>,
    pub offer: bool,
}

fn with_delivery(task: &Value, state: &str) -> Value {
    let mut task = task.clone();
    task["completionDelivery"] = json!({"state": state, "observedByRunId": null});
    canonical_subagent(task)
}

fn cohort_order(cohort: Value) -> Value {
    reorder(
        cohort,
        &[
            "disposition",
            "reopenedAfterStop",
            "nextGeneration",
            "delivery",
        ],
    )
}

/// `planDelegatedCompletionDelivery`.
#[allow(clippy::too_many_lines)]
pub fn plan_delivery(
    connection: &Connection,
    parent: &Value,
    parent_run: Option<&Value>,
    task: &Value,
    updated: &Value,
    now: &str,
) -> Result<DeliveryPlan, Refusal> {
    let unchanged = |task: Value| DeliveryPlan {
        task,
        parent_run: None,
        message: None,
        offer: false,
    };
    if matches!(
        delivery_state(updated),
        Some("acknowledged" | "delivered" | "disposed")
    ) {
        return Ok(unchanged(updated.clone()));
    }
    let cohort = parent_run
        .map(|run| &run["delegatedCompletion"])
        .filter(|c| c.is_object());
    let Some(parent_run) = parent_run.filter(|_| {
        parent["archivedAt"].is_null()
            && parent["deletedAt"].is_null()
            && cohort.is_none_or(|c| c["disposition"] == "open")
    }) else {
        return Ok(unchanged(with_delivery(updated, "disposed")));
    };
    let wake = str_field(task, "completionWake").unwrap_or("settled_only");
    if wake == "settled_only" && is_live_run(parent_run) {
        return Ok(unchanged(updated.clone()));
    }
    let task_id = str_field(task, "id").unwrap_or_default();
    if let Some(delivery) = cohort.map(|c| &c["delivery"]).filter(|d| d.is_object()) {
        let message_id = str_field(delivery, "messageId").unwrap_or_default();
        let message = message_by_id(connection, message_id)?;
        let delivery_run = match message.as_ref().and_then(|m| str_field(m, "runId")) {
            Some(run_id) => run_by_id(connection, run_id)?,
            None => None,
        };
        let mut task_ids = task_ids_of(delivery);
        if !task_ids.iter().any(|id| id == task_id) {
            task_ids.push(task_id.to_owned());
        }
        let mut next_cohort = cohort.cloned().unwrap_or_default();
        next_cohort["delivery"]["taskIds"] = json!(task_ids);
        let mut next_run = parent_run.clone();
        next_run["delegatedCompletion"] = next_cohort;
        if let Some(run) = &delivery_run
            && status(run) == "queued"
            && str_field(run, "userMessageId") == Some(message_id)
        {
            let message = match message {
                Some(mut message) => {
                    let mut tasks =
                        subagents(connection, str_field(parent, "id").unwrap_or_default())?;
                    for candidate in &mut tasks {
                        if candidate["id"] == updated["id"] {
                            *candidate = updated.clone();
                        }
                    }
                    message["text"] = json!(wake_detail(&task_ids, &tasks));
                    message["delegatedCompletion"] = json!({
                        "parentRunId": parent_run["id"],
                        "generation": delivery["generation"],
                        "taskIds": task_ids,
                    });
                    message["updatedAt"] = json!(now);
                    Some(canonical_message(message))
                }
                None => None,
            };
            return Ok(DeliveryPlan {
                task: with_delivery(updated, "claimed"),
                parent_run: Some(next_run),
                message,
                offer: false,
            });
        }
        if delivery_run.is_some() {
            return Ok(unchanged(with_delivery(updated, "pending")));
        }
        return Ok(DeliveryPlan {
            task: with_delivery(updated, "claimed"),
            parent_run: Some(next_run),
            message: None,
            offer: true,
        });
    }
    let generation = cohort
        .and_then(|c| c["nextGeneration"].as_i64())
        .unwrap_or(1);
    let parent_id = str_field(parent_run, "threadId").unwrap_or_default();
    let message_id = new_message_id(connection, parent_id)?;
    let mut next_cohort = Map::new();
    if let Some(Value::Object(fields)) = cohort {
        next_cohort.extend(fields.clone());
    }
    next_cohort.insert("disposition".into(), json!("open"));
    next_cohort.insert("nextGeneration".into(), json!(generation + 1));
    next_cohort.insert(
        "delivery".into(),
        json!({"generation": generation, "messageId": message_id, "taskIds": [task_id]}),
    );
    let mut next_run = parent_run.clone();
    next_run["delegatedCompletion"] = cohort_order(Value::Object(next_cohort));
    Ok(DeliveryPlan {
        task: with_delivery(updated, "claimed"),
        parent_run: Some(next_run),
        message: None,
        offer: true,
    })
}

/// `delegatedCompletionPlanEvents`.
pub(super) fn plan_events(
    thread_id: &str,
    plan: &DeliveryPlan,
    thread_instance: Option<&str>,
    now: &str,
) -> Vec<Event> {
    let mut events = Vec::new();
    if let Some(run) = &plan.parent_run {
        events.push(
            Event::new(thread_id, "run.updated", now, run.clone())
                .run(str_field(run, "id"))
                .node(str_field(run, "rootNodeId"))
                .instance(str_field(run, "providerInstanceId")),
        );
    }
    if let Some(message) = &plan.message {
        events.push(
            Event::new(thread_id, "message.updated", now, message.clone())
                .run(str_field(message, "runId"))
                .node(str_field(message, "nodeId"))
                .instance(
                    plan.parent_run
                        .as_ref()
                        .and_then(|run| str_field(run, "providerInstanceId"))
                        .or(thread_instance),
                ),
        );
    }
    events
}

/// What a child's ended work writes on its parent (`finalizeAppOwnedSubagent`).
pub struct Finalized {
    pub parent_thread_id: String,
    pub events: Vec<Event>,
    /// Child runs a task settled from: their finished delegate sessions are released.
    pub released_runs: Vec<String>,
    /// Parent runs whose wake should be offered.
    pub offers: Vec<String>,
    /// Questions of a cancelled child nobody will answer.
    pub dismissed_questions: Vec<String>,
}

/// `cancelCoversRun`: `run` is a task's latest work run. A cancel also covers it when the run the
/// cancel stopped can never be a result: it ended before starting, or it completed as a monitor
/// acknowledgement.
fn cancel_covers_run(controls: &ChildControls, task: &Value, run: &Value) -> bool {
    let Some(cancelled_id) = str_field(task, "cancelledRunId") else {
        return false;
    };
    if run["id"] == cancelled_id {
        return true;
    }
    let Some(cancelled) = controls
        .runs
        .iter()
        .find(|candidate| candidate["id"] == cancelled_id && !candidate["completedAt"].is_null())
    else {
        return false;
    };
    let never_result = cancelled["startedAt"].is_null()
        || (status(cancelled) == "completed"
            && !monitor_update_run_ids(&controls.messages, &[cancelled]).is_empty());
    never_result && ran_after(cancelled, run)
}

/// Where a follow-up's run stands, for the task its parent shows.
fn open_task_status(run: &Value) -> &'static str {
    match status(run) {
        "queued" if run["queueHeld"] == true => "idle",
        "queued" => "pending",
        "waiting" => "waiting",
        _ => "running",
    }
}

/// A follow-up's run moved without ending: the parent's task, node and item follow it.
fn sync_open_task(
    connection: &Connection,
    parent_id: &str,
    task: &Value,
    run: &Value,
) -> Result<Vec<Event>, Refusal> {
    let next = open_task_status(run);
    if !task["result"].is_null() || status(task) == next {
        return Ok(Vec::new());
    }
    let task_id = str_field(task, "id").unwrap_or_default();
    let now = crate::time::now_iso();
    let event = |kind: &'static str, mut payload: Value, touched: bool| {
        payload["status"] = json!(next);
        payload["completedAt"] = Value::Null;
        if touched {
            payload["updatedAt"] = json!(now);
        }
        Event::new(parent_id, kind, &now, payload)
            .run(str_field(task, "runId"))
            .node(Some(task_id))
            .instance(str_field(task, "providerInstanceId"))
    };
    let node = read_payload(
        connection,
        "orchestration_v2_projection_nodes",
        "node_id",
        task_id,
    )
    .map_err(sql)?;
    let item = one_json(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_turn_items
         WHERE thread_id = ?1 AND node_id = ?2 AND type = 'subagent'",
        parent_id,
        task_id,
    );
    Ok([
        Some(event("subagent.updated", task.clone(), true)),
        node.map(|node| event("node.updated", node, false)),
        item.map(|item| event("turn-item.updated", item, true)),
    ]
    .into_iter()
    .flatten()
    .collect())
}

/// Pending message-mode questions of the cancelled run `result_run`, or of a run it continued.
fn unanswerable_questions(
    connection: &Connection,
    child_id: &str,
    controls: &ChildControls,
    result_run: &Value,
) -> Result<Vec<String>, Refusal> {
    let pending: Vec<Value> = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_runtime_requests WHERE thread_id = ?1",
        child_id,
    )?
    .into_iter()
    .filter(|request| {
        status(request) == "pending"
            && request["kind"] == "user_input"
            && request["responseCapability"]["type"] == "message"
    })
    .collect();
    if pending.is_empty() {
        return Ok(Vec::new());
    }
    let mut run_ids: Vec<&str> = Vec::new();
    let mut next = str_field(result_run, "id");
    while let Some(id) = next.filter(|id| !run_ids.contains(id)) {
        run_ids.push(id);
        next = controls
            .runs
            .iter()
            .find(|run| run["id"] == id)
            .and_then(|run| str_field(run, "restartContinuationOfRunId"));
    }
    let mut out = Vec::new();
    for request in &pending {
        let node = read_payload(
            connection,
            "orchestration_v2_projection_nodes",
            "node_id",
            str_field(request, "nodeId").unwrap_or_default(),
        )
        .map_err(sql)?;
        if node
            .as_ref()
            .and_then(|node| str_field(node, "runId"))
            .is_some_and(|run| run_ids.contains(&run))
        {
            out.extend(str_field(request, "id").map(str::to_owned));
        }
    }
    Ok(out)
}

fn one_json(connection: &Connection, query: &str, a: &str, b: &str) -> Option<Value> {
    connection
        .query_row(query, [a, b], |row| row.get::<_, String>(0))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
}

/// `finalizeAppOwnedSubagent` for a child thread, under the parent's lock.
#[allow(clippy::too_many_lines)]
/// `childAwaitsRestartContinuation`: the result run, or a run after it, still has a restart
/// continuation to run (other than the one that just settled).
fn child_awaits_restart_continuation(
    connection: &Connection,
    runs: &[Value],
    result_run: &Value,
    settled_continuation_of: Option<&str>,
) -> Result<bool, Refusal> {
    for run in runs {
        let Some(id) = str_field(run, "id") else {
            continue;
        };
        if Some(id) == settled_continuation_of
            || !(run["id"] == result_run["id"] || ran_after(run, result_run))
        {
            continue;
        }
        let pending: bool = connection
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM orchestration_v2_effect_outbox
                   WHERE effect_id = ?1 AND status IN ('pending', 'running'))",
                [format!("effect:restart-continuation:{id}")],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if pending {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `finalizeAppOwnedSubagent`. `sync_run_id` is the run whose update asks for this.
pub fn finalize(
    connection: &Connection,
    child_id: &str,
    settled_continuation_of: Option<&str>,
    sync_run_id: Option<&str>,
) -> Result<Option<Finalized>, Refusal> {
    let Ok(child) = load_thread(connection, child_id) else {
        return Ok(None);
    };
    let Some(parent_id) = str_field(&child["lineage"], "parentThreadId").map(str::to_owned) else {
        return Ok(None);
    };
    if child["lineage"]["relationshipToParent"] != "subagent"
        || child["forkedFrom"]["type"] != "node"
    {
        return Ok(None);
    }
    let forked_node = str_field(&child["forkedFrom"], "nodeId")
        .unwrap_or_default()
        .to_owned();
    let result_transfers: Vec<Value> = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_context_transfers
         WHERE source_thread_id = ?1 AND type = 'subagent_result'",
        child_id,
    )?
    .into_iter()
    .filter(|t| t["targetThreadId"] == parent_id.as_str())
    .collect();
    let result_sent = !result_transfers.is_empty();
    let parent_tasks: Vec<Value> = subagents(connection, &parent_id)?
        .into_iter()
        .filter(|task| task["origin"] == "app_owned" && task["childThreadId"] == child_id)
        .collect();
    let open_tasks: Vec<&Value> = parent_tasks
        .iter()
        .filter(|task| task["result"].is_null() || !result_sent)
        .collect();
    let controls = child_controls(connection, child_id)?;
    let unsettled = open_tasks
        .iter()
        .any(|task| task["id"] == forked_node.as_str() && task.get("cancelledRunId").is_none());
    let progress = progress(&controls, unsettled);
    let cancel_awaits_work = progress.state == "working" && !progress.only_awaits_user_run;
    let parent = load_thread(connection, &parent_id)?;
    let mut out = Finalized {
        parent_thread_id: parent_id.clone(),
        events: Vec::new(),
        released_runs: Vec::new(),
        offers: Vec::new(),
        dismissed_questions: Vec::new(),
    };
    if let Some(result_run) = &progress.result_run {
        let result_task_id = str_field(result_run, "delegatedTaskId").unwrap_or(&forked_node);
        let cancelled = parent_tasks
            .iter()
            .find(|task| task["id"] == result_task_id)
            .is_some_and(|task| cancel_covers_run(&controls, task, result_run));
        let settled = if cancelled {
            !cancel_awaits_work
        } else {
            progress.state == "result_available"
        };
        let ended = matches!(
            task_terminal_status(&run_outcome(result_run)),
            Some("interrupted" | "cancelled")
        );
        if settled
            && (cancelled || ended)
            && !child_awaits_restart_continuation(
                connection,
                &controls.runs,
                result_run,
                settled_continuation_of,
            )?
        {
            out.dismissed_questions =
                unanswerable_questions(connection, child_id, &controls, result_run)?;
        }
    }
    for task in open_tasks {
        let cancelled = task.get("cancelledRunId").is_some();
        let waits = if cancelled {
            cancel_awaits_work
        } else {
            progress.state != "result_available"
        };
        if task["id"] == forked_node.as_str() && waits {
            continue;
        }
        let task_id = str_field(task, "id").unwrap_or_default();
        let runs = task_runs(&controls, task_id);
        let child_run = if runs.is_empty() {
            if task_id == forked_node {
                progress.result_run.clone()
            } else {
                None
            }
        } else {
            task_result_run(&runs)
        };
        let Some(child_run) = child_run else {
            continue;
        };
        let mut outcome = run_outcome(&child_run);
        let Some(mut terminal) = task_terminal_status(&outcome) else {
            if child_run.get("delegatedTaskId").is_some()
                && str_field(&child_run, "id") == sync_run_id
            {
                out.events
                    .extend(sync_open_task(connection, &parent_id, task, &child_run)?);
            }
            continue;
        };
        let threads: &[Value] = if cancelled {
            &[]
        } else {
            &controls.provider_threads
        };
        if task_awaits_work(&runs, &controls.subagents, threads) {
            continue;
        }
        if child_awaits_restart_continuation(
            connection,
            if runs.is_empty() {
                &controls.runs
            } else {
                &runs
            },
            &child_run,
            settled_continuation_of,
        )? {
            continue;
        }
        let mut report_from = child_run.clone();
        report_from["status"] = json!(outcome);
        let reports = report_runs(&controls, &report_from);
        let child_run_id = str_field(&child_run, "id").unwrap_or_default().to_owned();
        let cancelled_run = cancel_covers_run(&controls, task, &child_run);
        let (_, items) = run_records(connection, child_id, &child_run_id)?;
        let stopped = delivery_state(task) == Some("disposed")
            && items.iter().any(|item| {
                item["type"] == "run_interrupt_request" && !item["providerTurnId"].is_null()
            });
        if (cancelled_run || stopped) && terminal == "completed" {
            terminal = "interrupted";
            outcome = "interrupted".into();
        }
        let existing = result_transfers.iter().any(|t| {
            t["sourcePoint"]["runId"] == child_run_id.as_str()
                || (task_id == forked_node && t["sourcePoint"].get("runId").is_none())
        });
        if existing && (task_id == forked_node || !task["completedAt"].is_null()) {
            continue;
        }
        let now = crate::time::now_iso();
        let mut result_run = child_run.clone();
        result_run["status"] = json!(outcome);
        let result = result_for_run(connection, child_id, &result_run, &reports)?;
        let parent_run = match str_field(task, "runId") {
            Some(run_id) => run_by_id(connection, run_id)?,
            None => None,
        };
        let mut updated = task.clone();
        updated["providerThreadId"] = child_run["providerThreadId"].clone();
        updated["status"] = json!(terminal);
        updated["result"] = json!(result.text);
        updated["completedAt"] = json!(now);
        updated["updatedAt"] = json!(now);
        if cancelled_run {
            updated["cancelledRunId"] = json!(child_run_id);
            updated["completionDelivery"] = json!({"state": "disposed", "observedByRunId": null});
        }
        let updated = canonical_subagent(updated);
        let plan = plan_delivery(
            connection,
            &parent,
            parent_run.as_ref(),
            task,
            &updated,
            &now,
        )?;
        let driver = str_field(task, "driver");
        out.events.push(
            Event::new(&parent_id, "subagent.updated", &now, plan.task.clone())
                .run(str_field(task, "runId"))
                .node(Some(task_id))
                .driver(driver),
        );
        out.events.extend(plan_events(
            &parent_id,
            &plan,
            str_field(&parent, "providerInstanceId"),
            &now,
        ));
        if let Some(mut node) = read_payload(
            connection,
            "orchestration_v2_projection_nodes",
            "node_id",
            task_id,
        )
        .map_err(sql)?
        {
            node["status"] = json!(terminal);
            node["providerThreadId"] = child_run["providerThreadId"].clone();
            node["completedAt"] = json!(now);
            out.events.push(
                Event::new(&parent_id, "node.updated", &now, node.clone())
                    .run(str_field(&node, "runId"))
                    .node(Some(task_id))
                    .driver(driver),
            );
        }
        if let Some(mut item) = one_json(
            connection,
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE thread_id = ?1 AND node_id = ?2 AND type = 'subagent'",
            &parent_id,
            task_id,
        ) {
            item["status"] = json!(terminal);
            item["result"] = json!(result.text);
            item["completedAt"] = json!(now);
            item["updatedAt"] = json!(now);
            out.events.push(
                Event::new(&parent_id, "turn-item.updated", &now, item.clone())
                    .run(str_field(&item, "runId"))
                    .node(str_field(&item, "nodeId"))
                    .driver(driver),
            );
        }
        let mut point = source_point(connection, child_id, &child_run)?;
        if let Some(item) = &result.turn_item_id {
            point.insert("turnItemId".into(), json!(item));
        }
        let target_instance = parent_run.as_ref().map_or_else(
            || parent["providerInstanceId"].clone(),
            |run| run["providerInstanceId"].clone(),
        );
        out.events.push(
            Event::new(
                &parent_id,
                "context-transfer.created",
                &now,
                json!({
                    "id": super::delegation::context_transfer_id("subagent_result", child_id, &parent_id),
                    "type": "subagent_result",
                    "sourceThreadId": child_id,
                    "targetThreadId": parent_id,
                    "sourcePoint": super::delegation::canonical_point(point),
                    "basePoint": null,
                    "sourceProviderInstanceId": child_run["providerInstanceId"],
                    "targetProviderInstanceId": target_instance,
                    "targetRunId": parent_run.as_ref().map_or(Value::Null, |run| run["id"].clone()),
                    "status": "consumed",
                    "resolution": null,
                    "createdBy": "system",
                    "error": null,
                    "createdAt": now,
                    "updatedAt": now,
                    "consumedAt": now,
                }),
            )
            .run(parent_run.as_ref().and_then(|run| str_field(run, "id")))
            .instance(str_field(&child_run, "providerInstanceId")),
        );
        out.released_runs.push(child_run_id.clone());
        if plan.offer
            && let Some(run) = &plan.parent_run
        {
            out.offers
                .push(str_field(run, "id").unwrap_or_default().to_owned());
        }
    }
    Ok(Some(out))
}

/// Whether a delegated child's native thread can be archived.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ChildArchive {
    /// Its result has not reached the parent yet.
    AwaitingDelivery,
    Ready,
}

/// `delegatedChildArchive`: provider clients list a delegated child as an ordinary conversation, so
/// a finished one is archived once its parent has the result. `None` for any other thread.
pub fn child_archive(
    connection: &Connection,
    thread_id: &str,
) -> Result<Option<ChildArchive>, Refusal> {
    let thread = load_thread(connection, thread_id)?;
    let Some(parent) = str_field(&thread["lineage"], "parentThreadId") else {
        return Ok(None);
    };
    // Follow-up tasks name their run; the initial task is the node the child forked from.
    let runs = runs(connection, thread_id)?;
    let latest = runs.iter().max_by_key(|run| run["ordinal"].as_i64());
    let origin = &thread["forkedFrom"];
    let Some(task_id) = latest
        .and_then(|run| str_field(run, "delegatedTaskId"))
        .or_else(|| str_field(origin, "nodeId").filter(|_| origin["type"] == "node"))
    else {
        return Ok(None);
    };
    let task = subagents(connection, parent)?
        .into_iter()
        .find(|task| task["id"] == task_id)
        .filter(|task| {
            task["origin"] == "app_owned"
                && task["childThreadId"] == thread_id
                && status(task) == "completed"
        });
    Ok(match task.as_ref().and_then(delivery_state) {
        Some("pending" | "claimed") => Some(ChildArchive::AwaitingDelivery),
        Some("delivered" | "acknowledged") => Some(ChildArchive::Ready),
        _ => None,
    })
}

/// A system write with its own receipt: command id, events, effects.
pub type Receipted = (String, Vec<Event>, Vec<Effect>);

/// `releaseFinishedDelegateSessions`: a finished delegate's per-thread provider process ends.
pub fn release_sessions(
    connection: &Connection,
    child_id: &str,
    result_run_id: &str,
) -> Result<Vec<Receipted>, Refusal> {
    let controls = child_controls(connection, child_id)?;
    if progress(&controls, false).state != "result_available"
        || controls.provider_threads.iter().any(|thread| {
            thread["pendingBackgroundTasks"]
                .as_array()
                .is_some_and(|tasks| !tasks.is_empty())
        })
    {
        return Ok(Vec::new());
    }
    let sessions = payloads(
        connection,
        "SELECT s.payload_json FROM orchestration_v2_projection_provider_sessions s
         JOIN orchestration_v2_projection_provider_session_bindings b
           ON b.provider_session_id = s.provider_session_id
         WHERE b.thread_id = ?1 ORDER BY s.provider_session_id",
        child_id,
    )?;
    let now = crate::time::now_iso();
    let mut out = Vec::new();
    for session in sessions {
        if matches!(status(&session), "stopped" | "error")
            || session["capabilities"]["sessions"]["supportsMultipleProviderThreadsPerSession"]
                == true
        {
            continue;
        }
        let id = str_field(&session, "id").unwrap_or_default();
        let command_id = format!("command:system:delegated-task-release:{result_run_id}:{id}");
        let event = Event::new(
            child_id,
            "provider-session.detached",
            &now,
            json!({"providerSessionId": id, "detachedAt": now, "reason": "Delegated task finished."}),
        )
        .driver(str_field(&session, "driver"))
        .instance(str_field(&session, "providerInstanceId"));
        let effect = Effect {
            id: format!("effect:{command_id}:provider-session.detach:{id}"),
            command_id: command_id.clone(),
            thread_id: child_id.to_owned(),
            request: json!({
                "type": "provider-session.detach",
                "providerSessionId": id,
                "detail": "Delegated task finished.",
            }),
        };
        out.push((command_id, vec![event], vec![effect]));
    }
    Ok(out)
}

/// `currentDelegatedCompletionDelivery` + the dispatch `ProviderContinuationService` makes: the
/// wake message for a parent run's reserved delivery, when one is still owed.
pub fn wake_dispatch(
    connection: &Connection,
    thread_id: &str,
    parent_run_id: &str,
) -> Result<Option<Value>, Refusal> {
    let Some(run) = run_by_id(connection, parent_run_id)? else {
        return Ok(None);
    };
    let cohort = &run["delegatedCompletion"];
    let delivery = &cohort["delivery"];
    let ids = task_ids_of(delivery);
    let Ok(thread) = load_thread(connection, thread_id) else {
        return Ok(None);
    };
    if cohort["disposition"] != "open"
        || !delivery.is_object()
        || ids.is_empty()
        || !thread["archivedAt"].is_null()
        || !thread["deletedAt"].is_null()
    {
        return Ok(None);
    }
    let message_id = str_field(delivery, "messageId").unwrap_or_default();
    if message_by_id(connection, message_id)?.is_some()
        && !undelivered_steer(connection, thread_id, message_id)?
    {
        return Ok(None);
    }
    let has_provider_thread = match str_field(&run, "providerThreadId") {
        Some(id) => read_payload(
            connection,
            "orchestration_v2_projection_provider_threads",
            "provider_thread_id",
            id,
        )
        .map_err(sql)?
        .is_some(),
        None => false,
    };
    if !has_provider_thread {
        return Ok(None);
    }
    let text = if ids.len() == 1 {
        format!(
            "Delegated task {0} reached a terminal state. Use task_status with taskId {0} to read the result.",
            ids[0]
        )
    } else {
        format!(
            "Delegated tasks {} reached terminal states. Use task_status with each taskId to read the results.",
            ids.join(", ")
        )
    };
    Ok(Some(json!({
        "type": "message.dispatch",
        "commandId": format!("command:fixture:delegated-completion:dispatch:{}", ids::uuid()),
        "threadId": thread_id,
        "messageId": message_id,
        "text": text,
        "attachments": [],
        "dispatchMode": {"type": "queue_after_active"},
        "createdBy": "agent",
        "creationSource": "server",
        "delegatedCompletion": {
            "parentRunId": parent_run_id,
            "generation": delivery["generation"],
            "taskIds": ids,
        },
    })))
}

/// The wake text a `delegatedCompletion` message carries (`dispatchText`).
pub fn wake_message_text(
    connection: &Connection,
    thread_id: &str,
    completion: &Value,
) -> Result<String, Refusal> {
    Ok(wake_detail(
        &task_ids_of(completion),
        &subagents(connection, thread_id)?,
    ))
}

fn app_owned_task(
    connection: &Connection,
    parent_id: &str,
    task_id: &str,
) -> Result<Value, Refusal> {
    subagents(connection, parent_id)?
        .into_iter()
        .find(|task| task["id"] == task_id && task["origin"] == "app_owned")
        .ok_or_else(|| {
            Refusal(format!(
                "Delegated task {task_id} is not an app-owned task of thread {parent_id}."
            ))
        })
}

pub(super) fn task_event(parent_id: &str, task: &Value, now: &str) -> Event {
    Event::new(parent_id, "subagent.updated", now, task.clone())
        .run(str_field(task, "runId"))
        .node(str_field(task, "id"))
        .driver(str_field(task, "driver"))
        .instance(str_field(task, "providerInstanceId"))
}

/// `dispatchDelegatedTaskCompletionDeliveryResolution`: acknowledge (a read of the result) or
/// dispose (a cancel) one task's delivery; an emptied queued wake is cancelled.
#[allow(clippy::too_many_lines)]
pub fn decide_resolution(
    connection: &Connection,
    command: &Value,
    now: &str,
) -> Result<Plan, Refusal> {
    let parent_id = str_field(command, "parentThreadId").unwrap_or_default();
    let task_id = str_field(command, "taskId").unwrap_or_default();
    let task = app_owned_task(connection, parent_id, task_id)?;
    let acknowledge = command["type"] == "delegated_task.completion-delivery.acknowledge";
    let state = if acknowledge {
        "acknowledged"
    } else {
        "disposed"
    };
    let parent_run = match str_field(&task, "runId") {
        Some(run_id) => run_by_id(connection, run_id)?,
        None => None,
    };
    let mut events = Vec::new();
    if acknowledge && command["observedByRunId"].is_null() {
        if !terminal_task_status(status(&task)) || delivery_state(&task) != Some("pending") {
            return Ok(Plan::default());
        }
        if parent_run.as_ref().is_some_and(is_live_run) {
            return Ok(Plan::default());
        }
        let parent = load_thread(connection, parent_id)?;
        let plan = plan_delivery(connection, &parent, parent_run.as_ref(), &task, &task, now)?;
        if delivery_state(&plan.task) == Some("pending") {
            return Ok(Plan::default());
        }
        events.push(task_event(parent_id, &plan.task, now));
        events.extend(plan_events(
            parent_id,
            &plan,
            str_field(&parent, "providerInstanceId"),
            now,
        ));
        return Ok(Plan {
            events,
            effects: Vec::new(),
        });
    }
    if delivery_state(&task) == Some(state)
        || (acknowledge && delivery_state(&task) == Some("disposed"))
    {
        events.push(task_event(parent_id, &task, now));
        return Ok(Plan {
            events,
            effects: Vec::new(),
        });
    }
    let mut updated = task.clone();
    updated["completionDelivery"] = json!({
        "state": state,
        "observedByRunId": if acknowledge { command["observedByRunId"].clone() } else { Value::Null },
    });
    updated["updatedAt"] = json!(now);
    events.push(task_event(parent_id, &canonical_subagent(updated), now));
    let Some(parent_run) = parent_run else {
        return Ok(Plan {
            events,
            effects: Vec::new(),
        });
    };
    let cohort = &parent_run["delegatedCompletion"];
    let delivery = &cohort["delivery"];
    let task_ids = task_ids_of(delivery);
    if !cohort.is_object() || !delivery.is_object() || !task_ids.iter().any(|id| id == task_id) {
        return Ok(Plan {
            events,
            effects: Vec::new(),
        });
    }
    let message_id = str_field(delivery, "messageId").unwrap_or_default();
    let message = message_by_id(connection, message_id)?.filter(|m| m["role"] == "user");
    let delivery_run = match message.as_ref().and_then(|m| str_field(m, "runId")) {
        Some(run_id) => run_by_id(connection, run_id)?,
        None => None,
    };
    let remaining: Vec<String> = task_ids.into_iter().filter(|id| id != task_id).collect();
    let clear = remaining.is_empty()
        && delivery_run
            .as_ref()
            .is_none_or(|run| status(run) == "queued");
    let mut next_cohort = cohort.clone();
    next_cohort["delivery"] = if clear {
        Value::Null
    } else {
        let mut next = delivery.clone();
        next["taskIds"] = json!(remaining);
        next
    };
    let mut run = parent_run.clone();
    run["delegatedCompletion"] = next_cohort;
    events.push(
        Event::new(parent_id, "run.updated", now, run)
            .run(str_field(&parent_run, "id"))
            .node(str_field(&parent_run, "rootNodeId"))
            .instance(str_field(&parent_run, "providerInstanceId")),
    );
    if let Some(delivery_run) = delivery_run.filter(|run| status(run) == "queued") {
        if remaining.is_empty() {
            events.extend(super::mutations::queued_cancel_events(
                connection,
                parent_id,
                &delivery_run,
                now,
            )?);
        } else if let Some(mut message) = message {
            message["text"] = json!(wake_detail(&remaining, &subagents(connection, parent_id)?));
            message["delegatedCompletion"] = json!({
                "parentRunId": parent_run["id"],
                "generation": delivery["generation"],
                "taskIds": remaining,
            });
            message["updatedAt"] = json!(now);
            events.push(
                Event::new(
                    parent_id,
                    "message.updated",
                    now,
                    canonical_message(message),
                )
                .run(str_field(&delivery_run, "id"))
                .node(str_field(&delivery_run, "rootNodeId"))
                .instance(str_field(&delivery_run, "providerInstanceId")),
            );
        }
    }
    Ok(Plan {
        events,
        effects: Vec::new(),
    })
}

/// `dispatchDelegatedTaskWakePolicy`: a wait that gave up asks for a wake after all.
pub fn decide_wake_policy(
    connection: &Connection,
    command: &Value,
    now: &str,
) -> Result<Plan, Refusal> {
    let parent_id = str_field(command, "parentThreadId").unwrap_or_default();
    let task_id = str_field(command, "taskId").unwrap_or_default();
    let wake = str_field(command, "completionWake").unwrap_or_default();
    let task = app_owned_task(connection, parent_id, task_id)?;
    if str_field(&task, "completionWake") == Some(wake) {
        return Err(Refusal(format!(
            "Delegated task {task_id} already wakes the parent with completionWake {wake}."
        )));
    }
    let mut updated = task.clone();
    updated["completionWake"] = json!(wake);
    updated["updatedAt"] = json!(now);
    let updated = canonical_subagent(updated);
    let parent_run = match str_field(&task, "runId") {
        Some(run_id) => run_by_id(connection, run_id)?,
        None => None,
    };
    let plan = match &parent_run {
        Some(run)
            if wake == "always" && terminal_task_status(status(&task)) && is_live_run(run) =>
        {
            let parent = load_thread(connection, parent_id)?;
            let plan = plan_delivery(connection, &parent, Some(run), &updated, &updated, now)?;
            Some((plan, parent))
        }
        _ => None,
    };
    let mut events = vec![task_event(
        parent_id,
        plan.as_ref().map_or(&updated, |(plan, _)| &plan.task),
        now,
    )];
    if let Some((plan, parent)) = &plan {
        events.extend(plan_events(
            parent_id,
            plan,
            str_field(parent, "providerInstanceId"),
            now,
        ));
    }
    Ok(Plan {
        events,
        effects: Vec::new(),
    })
}

/// The parent runs whose cohort holds a reserved delivery (`offerDelegatedCompletionDeliveries`).
pub fn runs_with_delivery(
    connection: &Connection,
    thread_id: &str,
) -> Result<Vec<String>, Refusal> {
    Ok(runs(connection, thread_id)?
        .into_iter()
        .filter(|run| run["delegatedCompletion"]["delivery"].is_object())
        .filter_map(|run| str_field(&run, "id").map(str::to_owned))
        .collect())
}

/// A settled wake's events, and the parent run whose next wake to offer.
pub type SettledWake = (Vec<Event>, Option<String>);

/// Whether a command reserved a wake, which is offered once the command commits.
pub fn reserves_wake(events: &[Event]) -> bool {
    events.iter().any(|event| {
        event.kind == "subagent.updated" && delivery_state(&event.payload) == Some("claimed")
    })
}

/// The same for every parent run whose wakes one ended run held.
#[derive(Default)]
pub struct SettledWakes {
    pub events: Vec<Event>,
    pub offers: Vec<String>,
}

/// `isUndeliveredMailboxSteer`: a wake steered into a run whose turn ended before the provider
/// accepted it.
pub fn undelivered_steer(
    connection: &Connection,
    thread_id: &str,
    message_id: &str,
) -> Result<bool, Refusal> {
    let Some(message) =
        message_by_id(connection, message_id)?.filter(|m| m["delegatedCompletion"].is_object())
    else {
        return Ok(false);
    };
    let Some(run) = run_by_id(connection, str_field(&message, "runId").unwrap_or_default())?
        .filter(|run| run["userMessageId"] != message["id"])
    else {
        return Ok(false);
    };
    Ok(TERMINAL_RUN.contains(&status(&run))
        || super::steer::latest_turn(connection, thread_id, &run)?
            .is_some_and(|turn| status(&turn) == "completed"))
}

/// `dispatchMessage`'s check of a completion wake: the parent run still owes exactly this
/// delivery. Returns the completion with the tasks it covers now.
pub fn dispatchable(
    connection: &Connection,
    command: &t3_protocol::commands::MessageDispatch,
    requested: &Value,
) -> Result<Value, Refusal> {
    let thread_id = command.thread_id.as_str();
    let message_id = command.message_id.as_str();
    let origin = |value: Option<String>, expected: &str| value.as_deref() == Some(expected);
    if !origin(super::commands::enum_text(&command.created_by), "agent")
        || !origin(
            super::commands::enum_text(&command.creation_source),
            "server",
        )
        || !matches!(
            command.dispatch_mode,
            t3_protocol::commands::DispatchMode::QueueAfterActive
        )
    {
        return Err(Refusal(
            "Delegated completion delivery must be a server-created queued message.".into(),
        ));
    }
    let parent_run = str_field(requested, "parentRunId").unwrap_or_default();
    let cohort = run_by_id(connection, parent_run)?
        .map(|run| run["delegatedCompletion"].clone())
        .unwrap_or_default();
    let delivery = &cohort["delivery"];
    if cohort["disposition"] != "open"
        || !delivery.is_object()
        || delivery["generation"] != requested["generation"]
        || delivery["messageId"] != message_id
        || (message_by_id(connection, message_id)?.is_some()
            && !command.extra.contains_key("steerFollowUpOfRunId")
            && !undelivered_steer(connection, thread_id, message_id)?)
    {
        return Err(Refusal(
            "Delegated completion delivery is no longer dispatchable.".into(),
        ));
    }
    Ok(json!({
        "parentRunId": parent_run,
        "generation": delivery["generation"],
        "taskIds": delivery["taskIds"],
    }))
}

/// `acceptDelegatedCompletionDelivery`: marks a wake the provider received delivered and reserves
/// the next one for pending siblings. Empty when the message is not the delivery still owed.
pub fn accept_events(
    connection: &Connection,
    thread_id: &str,
    message_id: &str,
    now: &str,
) -> Result<Vec<Event>, Refusal> {
    let ownership = message_by_id(connection, message_id)?
        .map(|message| message["delegatedCompletion"].clone())
        .unwrap_or_default();
    let Some(parent_run) = (match str_field(&ownership, "parentRunId") {
        Some(id) => run_by_id(connection, id)?,
        None => None,
    }) else {
        return Ok(Vec::new());
    };
    let parent_run_id = str_field(&parent_run, "id").unwrap_or_default();
    let cohort = &parent_run["delegatedCompletion"];
    let delivery = &cohort["delivery"];
    if cohort["disposition"] != "open"
        || !delivery.is_object()
        || delivery["messageId"] != message_id
        || delivery["generation"] != ownership["generation"]
    {
        return Ok(Vec::new());
    }
    let thread = load_thread(connection, thread_id)?;
    let reachable = thread["archivedAt"].is_null() && thread["deletedAt"].is_null();
    let live = is_live_run(&parent_run);
    let accepted = task_ids_of(delivery);
    let mut pending = Vec::new();
    let mut events = Vec::new();
    for task in subagents(connection, thread_id)? {
        if task["runId"] != parent_run_id {
            continue;
        }
        let id = str_field(&task, "id").unwrap_or_default().to_owned();
        let state = if reachable
            && task["origin"] == "app_owned"
            && delivery_state(&task) == Some("pending")
            && terminal_task_status(status(&task))
            && (!live || task["completionWake"] == "always")
        {
            pending.push(id);
            "claimed"
        } else if accepted.contains(&id) && delivery_state(&task) == Some("claimed") {
            "delivered"
        } else {
            continue;
        };
        let mut updated = with_delivery(&task, state);
        updated["updatedAt"] = json!(now);
        events.push(task_event(thread_id, &updated, now));
    }
    let generation = cohort["nextGeneration"].as_i64().unwrap_or(1);
    let mut updated_run = parent_run.clone();
    let next = &mut updated_run["delegatedCompletion"];
    if pending.is_empty() {
        next["delivery"] = Value::Null;
    } else {
        next["nextGeneration"] = json!(generation + 1);
        next["delivery"] = json!({
            "generation": generation,
            "messageId": new_message_id(connection, thread_id)?,
            "taskIds": pending,
        });
    }
    events.push(
        Event::new(thread_id, "run.updated", now, updated_run)
            .run(Some(parent_run_id))
            .instance(str_field(&parent_run, "providerInstanceId")),
    );
    Ok(events)
}

/// The timeline item of a steered wake the provider never read.
fn unread_item(connection: &Connection, message_id: &str) -> Result<Option<Value>, Refusal> {
    Ok(read_payload(
        connection,
        "orchestration_v2_projection_turn_items",
        "turn_item_id",
        &ids::user_turn_item(message_id),
    )
    .map_err(sql)?
    .filter(|item| {
        item["type"] == "notification" && matches!(status(item), "pending" | "cancelled")
    }))
}

/// `notification.delivery.accept` (`dispatchNotificationAccepted`): the provider took a steered
/// wake. One whose run ended first, still unread, stays undelivered so it is offered again.
pub fn decide_accept(
    connection: &Connection,
    thread_id: &str,
    message_id: &str,
    now: &str,
) -> Result<Plan, Refusal> {
    let host_ended = match message_by_id(connection, message_id)?
        .as_ref()
        .and_then(|message| str_field(message, "runId"))
    {
        Some(run_id) => run_by_id(connection, run_id)?
            .is_some_and(|run| task_terminal_status(status(&run)).is_some()),
        None => false,
    };
    let mut events = if host_ended && unread_item(connection, message_id)?.is_some() {
        Vec::new()
    } else {
        accept_events(connection, thread_id, message_id, now)?
    };
    if events.is_empty() {
        let thread = super::mutations::canonical_thread(load_thread(connection, thread_id)?);
        events.push(Event::new(
            thread_id,
            "thread.metadata-updated",
            now,
            thread,
        ));
    }
    Ok(Plan {
        events,
        effects: Vec::new(),
    })
}

/// `settleDelegatedCompletionTasks`: writes settled task states and, when no wake is outstanding,
/// reserves one for tasks still pending.
fn settle_tasks(
    connection: &Connection,
    thread_id: &str,
    parent_run: &Value,
    mut next: Vec<(String, &'static str)>,
    now: &str,
) -> Result<SettledWake, Refusal> {
    let parent_run_id = str_field(parent_run, "id").unwrap_or_default();
    let cohort = &parent_run["delegatedCompletion"];
    let thread = load_thread(connection, thread_id)?;
    let tasks: Vec<Value> = subagents(connection, thread_id)?
        .into_iter()
        .filter(|task| task["runId"] == parent_run_id)
        .collect();
    let pending: Vec<String> = tasks
        .iter()
        .filter(|task| {
            task["origin"] == "app_owned"
                && terminal_task_status(status(task))
                && (delivery_state(task) == Some("pending")
                    || next
                        .iter()
                        .any(|(id, s)| task["id"] == id.as_str() && *s == "pending"))
        })
        .filter_map(|task| str_field(task, "id").map(str::to_owned))
        .collect();
    let reserve = cohort["delivery"].is_null()
        && cohort["disposition"] == "open"
        && thread["archivedAt"].is_null()
        && thread["deletedAt"].is_null()
        && !pending.is_empty();
    let generation = cohort["nextGeneration"].as_i64().unwrap_or(1);
    let next_delivery = if reserve {
        for id in &pending {
            next.retain(|(task, _)| task != id);
            next.push((id.clone(), "claimed"));
        }
        json!({
            "generation": generation,
            "messageId": new_message_id(connection, thread_id)?,
            "taskIds": pending,
        })
    } else {
        cohort["delivery"].clone()
    };
    let mut events = Vec::new();
    for task in &tasks {
        if let Some((_, state)) = next.iter().find(|(id, _)| task["id"] == id.as_str()) {
            let mut updated = task.clone();
            updated["completionDelivery"] = json!({"state": state, "observedByRunId": null});
            updated["updatedAt"] = json!(now);
            events.push(task_event(thread_id, &canonical_subagent(updated), now));
        }
    }
    let mut updated_run = parent_run.clone();
    updated_run["delegatedCompletion"]["nextGeneration"] =
        json!(if reserve { generation + 1 } else { generation });
    updated_run["delegatedCompletion"]["delivery"] = next_delivery;
    events.push(
        Event::new(thread_id, "run.updated", now, updated_run)
            .run(Some(parent_run_id))
            .node(str_field(parent_run, "rootNodeId"))
            .instance(str_field(parent_run, "providerInstanceId")),
    );
    Ok((events, reserve.then(|| parent_run_id.to_owned())))
}

/// `finalizeDelegatedCompletionDelivery` once a wake run ends: its tasks were delivered (or go
/// back to pending when it never ran), and a sibling still pending gets the next wake. Returns
/// the events and the parent run whose next wake to offer, if one was reserved.
pub fn settle_wake(
    connection: &Connection,
    thread_id: &str,
    run_id: &str,
) -> Result<Option<SettledWake>, Refusal> {
    let Some(run) = run_by_id(connection, run_id)? else {
        return Ok(None);
    };
    let Some(message) = message_by_id(
        connection,
        str_field(&run, "userMessageId").unwrap_or_default(),
    )?
    else {
        return Ok(None);
    };
    let ownership = &message["delegatedCompletion"];
    let Some(parent_run_id) = str_field(ownership, "parentRunId") else {
        return Ok(None);
    };
    let Some(parent_run) = run_by_id(connection, parent_run_id)? else {
        return Ok(None);
    };
    let cohort = &parent_run["delegatedCompletion"];
    let delivery = &cohort["delivery"];
    if !delivery.is_object()
        || delivery["messageId"] != run["userMessageId"]
        || delivery["generation"] != ownership["generation"]
    {
        return Ok(None);
    }
    let now = crate::time::now_iso();
    let delivered = task_ids_of(delivery);
    let tasks: Vec<Value> = subagents(connection, thread_id)?
        .into_iter()
        .filter(|task| task["runId"] == parent_run_id)
        .collect();
    let next: Vec<(String, &'static str)> = tasks
        .iter()
        .filter(|task| {
            task["origin"] == "app_owned"
                && delivered.iter().any(|id| task["id"] == id.as_str())
                && delivery_state(task) == Some("claimed")
        })
        .map(|task| {
            let state = if status(&run) == "cancelled" {
                "pending"
            } else {
                "delivered"
            };
            (str_field(task, "id").unwrap_or_default().to_owned(), state)
        })
        .collect();
    let mut parent_run = parent_run.clone();
    parent_run["delegatedCompletion"]["delivery"] = Value::Null;
    settle_tasks(connection, thread_id, &parent_run, next, &now).map(Some)
}

/// `reopenUnreadDelegatedSteers`: a provider can queue a steered wake and drop it unread after its
/// tasks were accepted (Claude when its process exits). Those tasks go back to pending so another
/// wake delivers them. Stop drops queued wakes on purpose, so nothing new starts for it. Returns
/// what to write per parent run, and the parent runs whose wake to offer.
pub fn reopen_unread(
    connection: &Connection,
    thread_id: &str,
    run_id: &str,
) -> Result<SettledWakes, Refusal> {
    let steered = json_rows(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_messages
         WHERE thread_id = ?1 AND run_id = ?2 AND role = 'user'
           AND json_type(payload_json, '$.delegatedCompletion') = 'object'
         ORDER BY created_at, message_id",
        thread_id,
        run_id,
    )?;
    let mut unread = Vec::new();
    for message in steered {
        let id = str_field(&message, "id").unwrap_or_default();
        if let Some(item) = unread_item(connection, id)?.filter(|item| item["runId"] == run_id) {
            unread.push((message, item));
        }
    }
    let mut settled = SettledWakes::default();
    if unread.is_empty() || super::steer::stop_reached(connection, thread_id, run_id)? {
        return Ok(settled);
    }
    let mut parents: Vec<String> = Vec::new();
    for (message, _) in &unread {
        let parent = str_field(&message["delegatedCompletion"], "parentRunId").unwrap_or_default();
        if !parents.iter().any(|known| known == parent) {
            parents.push(parent.to_owned());
        }
    }
    let now = crate::time::now_iso();
    for parent_run_id in parents {
        let Some(parent_run) = run_by_id(connection, &parent_run_id)?
            .filter(|run| run["delegatedCompletion"]["disposition"] == "open")
        else {
            continue;
        };
        let owed = &parent_run["delegatedCompletion"]["delivery"]["messageId"];
        // An unaccepted wake is still the cohort's delivery and is offered again as it is.
        let (unaccepted, accepted): (Vec<_>, Vec<_>) = unread
            .iter()
            .filter(|(message, _)| {
                message["delegatedCompletion"]["parentRunId"] == parent_run_id.as_str()
            })
            .partition(|(message, _)| *owed == message["id"]);
        if !unaccepted.is_empty() {
            settled.offers.push(parent_run_id.clone());
        }
        if accepted.is_empty() {
            continue;
        }
        // Interrupted marks a dropped wake as handed to a new one, so it is reopened only once.
        settled.events.extend(accepted.iter().map(|(_, item)| {
            let mut marker = item.clone();
            marker["status"] = json!("interrupted");
            marker["completedAt"] = json!(now);
            marker["updatedAt"] = json!(now);
            Event::new(thread_id, "turn-item.updated", &now, marker)
                .run(Some(run_id))
                .node(str_field(item, "nodeId"))
                .instance(str_field(&parent_run, "providerInstanceId"))
        }));
        let covered: Vec<String> = accepted
            .iter()
            .flat_map(|(message, _)| task_ids_of(&message["delegatedCompletion"]))
            .collect();
        let next: Vec<(String, &'static str)> = subagents(connection, thread_id)?
            .iter()
            .filter(|task| {
                task["origin"] == "app_owned"
                    && task["runId"] == parent_run_id.as_str()
                    && delivery_state(task) == Some("delivered")
            })
            .filter_map(|task| str_field(task, "id"))
            .filter(|id| covered.iter().any(|task| task == id))
            .map(|id| (id.to_owned(), "pending"))
            .collect();
        if next.is_empty() {
            continue;
        }
        let (events, offer) = settle_tasks(connection, thread_id, &parent_run, next, &now)?;
        settled.events.extend(events);
        settled.offers.extend(offer);
    }
    Ok(settled)
}
