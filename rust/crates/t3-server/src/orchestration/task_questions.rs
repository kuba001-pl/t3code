//! `DelegatedTaskQuestionReactor`: a delegated task that asks a question queues a message on its
//! parent, which can answer it; the message goes once the question or the task has ended.

use std::collections::HashMap;
use std::sync::Arc;

use rusqlite::Connection;
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;

use super::delegation::subagents;
use super::delivery::{child_controls, delivery_state, task_runs, terminal_task_status};
use super::engine::{Published, Refusal};
use super::mutations::{load_thread, runs};
use super::notification::report_label;
use super::runtime::Orchestrator;
use super::sink::{Event, read_payload};
use super::str_field;

fn sql(error: rusqlite::Error) -> Refusal {
    Refusal(error.to_string())
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    str_field(value, key).unwrap_or_default()
}

fn is_live_question(request: &Value) -> bool {
    request["responseCapability"]["type"] == "live"
}

fn wake_parent(task: &Value, request: &Value) -> Value {
    let (task_id, parent, child, request_id) = (
        text(task, "id"),
        text(task, "threadId"),
        text(task, "childThreadId"),
        text(request, "id"),
    );
    let title = str_field(task, "title").map_or("", str::trim);
    let label = report_label(Some(if title.is_empty() {
        text(task, "prompt")
    } else {
        title
    }))
    .map_or_else(String::new, |label| format!(" \"{label}\""));
    let situation = if request["responseCapability"]["type"] == "message" {
        format!("Delegated task {task_id} asked a question and is still working.")
    } else {
        format!(
            "Delegated task {task_id} is blocked on a question and cannot continue until it is answered."
        )
    };
    json!({
        "type": "message.dispatch",
        "commandId": format!("server:delegated-task-question:{parent}:{request_id}"),
        "threadId": parent,
        "messageId": format!("message:delegated-task-question:{parent}:{request_id}"),
        "text": format!("{situation} Read it with t3_pending_request action read, threadId {child}, and requestId {request_id}. Answer it with action respond when the answer follows from the task or the user's instructions; otherwise ask the user, then answer it. If it is no longer pending, it was answered or dismissed."),
        "notification": {
            "source": {"kind": "delegated_task", "taskIds": [task_id], "childThreadId": child},
            "outcome": "updated",
            "summary": format!("Delegated task{label} has a question"),
        },
        "attachments": [],
        "dispatchMode": {"type": "queue_after_active"},
        "createdBy": "agent",
        "creationSource": "server",
    })
}

fn cancel_queued(
    connection: &Connection,
    parent: &str,
    request_ids: &[&str],
) -> Result<Vec<Value>, Refusal> {
    if request_ids.is_empty() {
        return Ok(Vec::new());
    }
    let parent_runs = runs(connection, parent)?;
    Ok(request_ids
        .iter()
        .filter_map(|request_id| {
            let key = format!("{parent}:{request_id}");
            let message_id = format!("message:delegated-task-question:{key}");
            let queued = parent_runs.iter().find(|run| {
                run["status"] == "queued" && run["userMessageId"] == message_id.as_str()
            })?;
            Some(json!({
                "type": "queued-run.cancel",
                "commandId": format!("server:delegated-task-question-cancel:{key}"),
                "threadId": parent,
                "runId": queued["id"],
            }))
        })
        .collect())
}

fn questions(connection: &Connection, child: &str) -> Result<Vec<Value>, Refusal> {
    super::delegation::payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_runtime_requests
         WHERE thread_id = ?1 AND json_extract(payload_json, '$.kind') = 'user_input'
         ORDER BY created_at, runtime_request_id",
        child,
    )
}

fn closed(thread: &Value) -> bool {
    !thread["archivedAt"].is_null() || !thread["deletedAt"].is_null()
}

/// The parent run stopped working: a question its blocking wait never delivered goes out now.
fn after_parent_run(connection: &Connection, event: &Event) -> Result<Vec<Value>, Refusal> {
    let waiting: Vec<Value> = subagents(connection, &event.thread_id)?
        .into_iter()
        .filter(|task| {
            task["origin"] == "app_owned"
                && task["runId"] == event.payload["id"]
                && task["completionWake"] == "settled_only"
                && delivery_state(task) != Some("disposed")
                && !task["childThreadId"].is_null()
                && !terminal_task_status(text(task, "status"))
        })
        .collect();
    let mut commands = Vec::new();
    if waiting.is_empty() || closed(&load_thread(connection, &event.thread_id)?) {
        return Ok(commands);
    }
    for task in &waiting {
        for request in questions(connection, text(task, "childThreadId"))? {
            if request["status"] == "pending" && is_live_question(&request) {
                commands.push(wake_parent(task, &request));
            }
        }
    }
    Ok(commands)
}

/// A settled task can no longer use an answer to its still pending questions.
fn after_task_ended(connection: &Connection, task: &Value) -> Result<Vec<Value>, Refusal> {
    let child = text(task, "childThreadId");
    let asked = questions(connection, child)?;
    if asked.is_empty() {
        return Ok(Vec::new());
    }
    let controls = child_controls(connection, child)?;
    let run_ids: Vec<Value> = task_runs(&controls, text(task, "id"))
        .iter()
        .map(|run| run["id"].clone())
        .collect();
    let mut request_ids = Vec::new();
    for request in &asked {
        let node = read_payload(
            connection,
            "orchestration_v2_projection_nodes",
            "node_id",
            text(request, "nodeId"),
        )
        .map_err(sql)?;
        if node.is_some_and(|node| run_ids.contains(&node["runId"])) {
            request_ids.push(text(request, "id"));
        }
    }
    cancel_queued(connection, text(task, "threadId"), &request_ids)
}

fn after_question(
    connection: &Connection,
    event: &Event,
    parent_id: &str,
) -> Result<Vec<Value>, Refusal> {
    let request_id = text(&event.payload, "id");
    let current = read_payload(
        connection,
        "orchestration_v2_projection_runtime_requests",
        "runtime_request_id",
        request_id,
    )
    .map_err(sql)?;
    let Some(request) = current
        .filter(|request| request["status"] == "pending" && event.payload["status"] == "pending")
    else {
        return cancel_queued(connection, parent_id, &[request_id]);
    };
    let child = load_thread(connection, &event.thread_id)?;
    let child_runs = runs(connection, &event.thread_id)?;
    let run = child_runs
        .iter()
        .find(|run| str_field(run, "id").is_some_and(|id| event.run_id.as_deref() == Some(id)))
        .or_else(|| child_runs.iter().max_by_key(|run| run["ordinal"].as_i64()));
    let forked = (child["forkedFrom"]["type"] == "node")
        .then(|| str_field(&child["forkedFrom"], "nodeId"))
        .flatten();
    let task_id = run
        .and_then(|run| str_field(run, "delegatedTaskId"))
        .or(forked);
    let task = subagents(connection, parent_id)?.into_iter().find(|task| {
        task["origin"] == "app_owned" && task_id.is_some() && str_field(task, "id") == task_id
    });
    let Some(task) = task.filter(|task| !task["childThreadId"].is_null()) else {
        return Ok(Vec::new());
    };
    if closed(&load_thread(connection, parent_id)?) {
        return Ok(Vec::new());
    }
    // A blocking delegate_task wait delivers the question itself.
    let delivered_by_wait = task["completionWake"] == "settled_only"
        && is_live_question(&request)
        && runs(connection, parent_id)?.iter().any(|run| {
            run["id"] == task["runId"]
                && matches!(text(run, "status"), "preparing" | "starting" | "running")
        });
    Ok(if delivered_by_wait {
        Vec::new()
    } else {
        vec![wake_parent(&task, &request)]
    })
}

/// The events that can change what a parent is told, before any read.
fn concerns(event: &Event) -> bool {
    let status = text(&event.payload, "status");
    match event.kind {
        "run.updated" => matches!(status, "completed" | "failed" | "waiting"),
        "subagent.updated" => {
            event.payload["origin"] == "app_owned"
                && !event.payload["childThreadId"].is_null()
                && terminal_task_status(status)
        }
        "runtime-request.updated" => event.payload["kind"] == "user_input",
        _ => false,
    }
}

impl Orchestrator {
    async fn parent_of(&self, event: &Event) -> Option<String> {
        match event.kind {
            "run.updated" => Some(event.thread_id.clone()),
            "subagent.updated" => str_field(&event.payload, "threadId").map(str::to_owned),
            _ => {
                let child = event.thread_id.clone();
                let thread = self
                    .engine
                    .read(move |connection| Ok(load_thread(connection, &child)))
                    .await
                    .ok()?
                    .ok()?;
                str_field(&thread["lineage"], "parentThreadId").map(str::to_owned)
            }
        }
    }

    async fn react_to_question(&self, parent: String, event: Event) {
        let thread_id = event.thread_id.clone();
        let decided = self
            .engine
            .read(move |connection| {
                Ok(match event.kind {
                    "run.updated" => after_parent_run(connection, &event),
                    "subagent.updated" => after_task_ended(connection, &event.payload),
                    _ => after_question(connection, &event, &parent),
                })
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|commands| commands.map_err(|refusal| refusal.0));
        let commands = match decided {
            Ok(commands) => commands,
            Err(error) => {
                eprintln!("the question of a delegated task of {thread_id} was not read: {error}");
                return;
            }
        };
        for command in commands {
            if let Err(error) = Box::pin(self.dispatch_server_json(command)).await {
                eprintln!("the parent of {thread_id} was not told of its question: {error}");
            }
        }
    }

    /// One parent's reactions run in order, so a question's message stays ahead of its cancel,
    /// while a busy parent delays only its own.
    pub fn start_question_reactions(self: &Arc<Self>) {
        let mut published = self.engine.subscribe();
        let orchestrator = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut last: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
            loop {
                let batch = match published.recv().await {
                    Ok(batch) => batch,
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => return,
                };
                let Published::Thread { events, .. } = &*batch else {
                    continue;
                };
                for stored in events.iter().filter(|stored| concerns(&stored.event)) {
                    let Some(orchestrator) = orchestrator.upgrade() else {
                        return;
                    };
                    let Some(parent) = orchestrator.parent_of(&stored.event).await else {
                        continue;
                    };
                    last.retain(|_, reaction| !reaction.is_finished());
                    let before = last.remove(&parent);
                    let event = stored.event.clone();
                    let of = parent.clone();
                    let reaction = tokio::spawn(async move {
                        if let Some(before) = before {
                            let _ = before.await;
                        }
                        orchestrator.react_to_question(of, event).await;
                    });
                    last.insert(parent, reaction);
                }
            }
        });
    }
}
