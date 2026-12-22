//! Work that dies with its provider process: what the failed run ends
//! (`RunExecutionService`'s lost runtime) and what releasing the session ends
//! (`ProviderSessionManager.writeReleasedBackgroundWorkEvents`).

use std::collections::HashSet;

use rusqlite::Connection;
use serde_json::{Value, json};

use super::background_note::{
    LostWork, awaiting_provider_thread_id, cancelled_roster_task_work, cancelled_turn_item_work,
};
use super::delegation::{payloads, subagents};
use super::engine::Refusal;
use super::force_stop::SubagentEnding;
use super::sink::{Effect, Event, read_payload};
use super::str_field;

fn sql(error: rusqlite::Error) -> Refusal {
    Refusal(error.to_string())
}

fn active(value: &Value) -> bool {
    matches!(
        str_field(value, "status"),
        Some("pending" | "running" | "waiting")
    )
}

fn native(value: &Value) -> bool {
    str_field(value, "origin") == Some("provider_native")
}

fn ended(value: &Value, status: &str, now: &str) -> Value {
    let mut value = value.clone();
    value["status"] = json!(status);
    value["completedAt"] = json!(now);
    if value.get("updatedAt").is_some() {
        value["updatedAt"] = json!(now);
    }
    if value.get("streaming").is_some() {
        value["streaming"] = json!(false);
    }
    value
}

fn open_items(connection: &Connection, thread_id: &str) -> Result<Vec<Value>, Refusal> {
    payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_turn_items
         WHERE thread_id = ?1 AND status IN ('pending', 'running', 'waiting') ORDER BY ordinal",
        thread_id,
    )
}

fn node(connection: &Connection, id: &str) -> Result<Option<Value>, Refusal> {
    read_payload(
        connection,
        "orchestration_v2_projection_nodes",
        "node_id",
        id,
    )
    .map_err(sql)
}

fn tool_call(item: &Value) -> bool {
    matches!(
        str_field(item, "type"),
        Some("command_execution" | "dynamic_tool")
    )
}

/// A run whose provider process is gone: its native subagents failed with it, its open tool calls
/// were interrupted.
pub fn run_events(connection: &Connection, run: &Value, now: &str) -> Result<Vec<Event>, Refusal> {
    let thread_id = str_field(run, "threadId").unwrap_or_default();
    let run_id = str_field(run, "id").unwrap_or_default();
    let instance = str_field(run, "providerInstanceId");
    let own: Vec<Value> = open_items(connection, thread_id)?
        .into_iter()
        .filter(|item| str_field(item, "runId") == Some(run_id))
        .collect();
    let mut events = Vec::new();
    let mut push = |kind: &'static str, value: &Value, node: Option<&str>, status: &str| {
        events.push(
            Event::new(
                str_field(value, "threadId").unwrap_or_default(),
                kind,
                now,
                ended(value, status, now),
            )
            .run(str_field(value, "runId").or(Some(run_id)))
            .node(node)
            .driver(if kind == "subagent.updated" {
                str_field(value, "driver")
            } else {
                None
            })
            .instance(instance),
        );
    };
    for subagent in subagents(connection, thread_id)?
        .iter()
        .filter(|subagent| str_field(subagent, "runId") == Some(run_id) && native(subagent))
    {
        let id = str_field(subagent, "id").unwrap_or_default();
        if active(subagent) {
            push("subagent.updated", subagent, Some(id), "failed");
        }
        if let Some(node) = node(connection, id)?.filter(active) {
            push("node.updated", &node, Some(id), "failed");
        }
        for item in own
            .iter()
            .filter(|item| str_field(item, "subagentId") == Some(id))
        {
            push(
                "turn-item.updated",
                item,
                str_field(item, "nodeId"),
                "failed",
            );
        }
        let Some(child) = str_field(subagent, "childThreadId") else {
            continue;
        };
        for node in payloads(
            connection,
            "SELECT payload_json FROM orchestration_v2_projection_nodes
             WHERE thread_id = ?1 AND status IN ('pending', 'running', 'waiting')",
            child,
        )? {
            push("node.updated", &node, str_field(&node, "id"), "failed");
        }
        for item in open_items(connection, child)? {
            push(
                "turn-item.updated",
                &item,
                str_field(&item, "nodeId"),
                "failed",
            );
        }
    }
    for item in own.iter().filter(|item| tool_call(item)) {
        push(
            "turn-item.updated",
            item,
            str_field(item, "nodeId"),
            "interrupted",
        );
    }
    Ok(events)
}

/// `endWorkLostAfterRootRun`: what completed runs of a dead session still had running.
pub fn settled_run_events(
    connection: &Connection,
    thread_ids: &[String],
    provider_session_id: &str,
    now: &str,
) -> Result<Vec<Event>, Refusal> {
    let mut events = Vec::new();
    for thread_id in thread_ids {
        let owned: HashSet<String> = super::thread::provider_threads(connection, thread_id)
            .map_err(sql)?
            .iter()
            .filter(|thread| str_field(thread, "providerSessionId") == Some(provider_session_id))
            .filter_map(|thread| str_field(thread, "id").map(str::to_owned))
            .collect();
        for run in payloads(
            connection,
            "SELECT payload_json FROM orchestration_v2_projection_runs AS run
             WHERE thread_id = ?1 AND status = 'completed'
               AND EXISTS (
                 SELECT 1 FROM orchestration_v2_projection_turn_items AS item
                 WHERE item.run_id = run.run_id AND item.status IN ('pending', 'running', 'waiting')
                   AND item.type IN ('command_execution', 'dynamic_tool', 'subagent')
               )
             ORDER BY json_extract(payload_json, '$.ordinal')",
            thread_id,
        )? {
            if str_field(&run, "providerThreadId").is_some_and(|id| owned.contains(id)) {
                events.extend(run_events(connection, &run, now)?);
            }
        }
    }
    Ok(events)
}

/// `backgroundTasksEndWithProcess`. OpenCode's work runs in a server that can outlive the session,
/// and ACP agents do not say.
fn ends_with_process(driver: &str) -> bool {
    matches!(
        driver,
        "antigravity" | "claudeAgent" | "codex" | "cursor" | "muse" | "pi"
    )
}

/// A provider thread as its session was released, before anything ended its work.
pub struct Released {
    thread_id: String,
    provider_thread_id: String,
    driver: String,
    task_ids: HashSet<String>,
    lost_tasks: Vec<Value>,
    lost_items: HashSet<String>,
}

/// `readReleasedProviderThreads`. `exited`: the process ended by itself, so the agent hears what
/// it lost.
pub fn released(
    connection: &Connection,
    thread_ids: &[String],
    provider_session_id: &str,
    exited: bool,
) -> Result<Vec<Released>, Refusal> {
    let mut out = Vec::new();
    for thread_id in thread_ids {
        let items = if exited {
            open_items(connection, thread_id)?
        } else {
            Vec::new()
        };
        for thread in super::thread::provider_threads(connection, thread_id).map_err(sql)? {
            if str_field(&thread, "providerSessionId") != Some(provider_session_id)
                || !ends_with_process(str_field(&thread, "driver").unwrap_or_default())
            {
                continue;
            }
            let id = str_field(&thread, "id").unwrap_or_default();
            let tasks = thread["pendingBackgroundTasks"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let noted = exited && thread["ownerNodeId"].is_null();
            out.push(Released {
                thread_id: thread_id.clone(),
                provider_thread_id: id.to_owned(),
                driver: str_field(&thread, "driver").unwrap_or_default().to_owned(),
                task_ids: tasks
                    .iter()
                    .filter_map(|task| str_field(task, "taskId").map(str::to_owned))
                    .collect(),
                lost_tasks: if noted { tasks } else { Vec::new() },
                lost_items: items
                    .iter()
                    .filter(|item| {
                        noted
                            && str_field(item, "providerThreadId") == Some(id)
                            && (tool_call(item)
                                || (str_field(item, "type") == Some("subagent") && native(item)))
                    })
                    .filter_map(|item| str_field(item, "id").map(str::to_owned))
                    .collect(),
            });
        }
    }
    Ok(out)
}

/// `writeReleasedBackgroundWorkEvents`: the roster empties and what still runs is interrupted.
/// Work an exit cut is noted on the run that started it, which goes on.
pub fn released_events(
    connection: &Connection,
    released: &Released,
    released_at: &str,
) -> Result<(Vec<Event>, Vec<Effect>), Refusal> {
    let Released {
        thread_id,
        provider_thread_id,
        driver,
        ..
    } = released;
    let now = crate::time::now_iso();
    let mut events = Vec::new();
    if !released.task_ids.is_empty()
        && let Some(mut thread) = read_payload(
            connection,
            "orchestration_v2_projection_provider_threads",
            "provider_thread_id",
            provider_thread_id,
        )
        .map_err(sql)?
        && let Some(tasks) = thread["pendingBackgroundTasks"].as_array_mut()
    {
        let before = tasks.len();
        tasks.retain(|task| {
            !str_field(task, "taskId").is_some_and(|id| released.task_ids.contains(id))
        });
        if tasks.len() != before {
            thread["updatedAt"] = json!(now);
            let instance = str_field(&thread, "providerInstanceId").map(str::to_owned);
            events.push(
                Event::new(thread_id, "provider-thread.updated", &now, thread)
                    .driver(Some(driver))
                    .instance(instance.as_deref()),
            );
        }
    }
    let before_release = |value: &Value| {
        str_field(value, "startedAt")
            .or_else(|| str_field(value, "updatedAt"))
            .is_none_or(|at| at <= released_at)
    };
    let items = open_items(connection, thread_id)?;
    let interrupted: HashSet<&str> = items
        .iter()
        .filter(|item| {
            tool_call(item)
                && str_field(item, "providerThreadId") == Some(provider_thread_id)
                && before_release(item)
        })
        .filter_map(|item| str_field(item, "id"))
        .collect();
    for item in &items {
        if !str_field(item, "id").is_some_and(|id| interrupted.contains(id)) {
            continue;
        }
        let node_id = str_field(item, "nodeId");
        if let Some(node) = node_id
            .map(|id| node(connection, id))
            .transpose()?
            .flatten()
            .filter(active)
        {
            events.push(
                Event::new(
                    thread_id,
                    "node.updated",
                    &now,
                    ended(&node, "interrupted", &now),
                )
                .run(str_field(&node, "runId"))
                .node(node_id)
                .driver(Some(driver)),
            );
        }
        events.push(
            Event::new(
                thread_id,
                "turn-item.updated",
                &now,
                ended(item, "interrupted", &now),
            )
            .run(str_field(item, "runId"))
            .node(node_id)
            .driver(Some(driver)),
        );
    }
    for subagent in subagents(connection, thread_id)?.iter().filter(|subagent| {
        native(subagent)
            && active(subagent)
            && str_field(subagent, "driver") == Some(driver)
            && before_release(subagent)
    }) {
        let id = str_field(subagent, "id").unwrap_or_default();
        let shown = items
            .iter()
            .find(|item| str_field(item, "subagentId") == Some(id));
        if shown.is_some_and(|item| str_field(item, "providerThreadId") != Some(provider_thread_id))
        {
            continue;
        }
        let mut ending = SubagentEnding::new(connection, "interrupted", &now, &events);
        ending.subagent(subagent, shown)?;
        if let Some(child) = str_field(subagent, "childThreadId") {
            ending.runless_turns(child, str_field(subagent, "providerInstanceId"))?;
        }
        let mut ended = ending.events;
        events.append(&mut ended);
    }
    let (note, effects) = lost_work_note(connection, released, &events)?;
    events.extend(note);
    Ok((events, effects))
}

/// `writeReleasedWorkNote`; `ending` is what this release ends itself.
fn lost_work_note(
    connection: &Connection,
    released: &Released,
    ending: &[Event],
) -> Result<(Vec<Event>, Vec<Effect>), Refusal> {
    if released.lost_tasks.is_empty() && released.lost_items.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut lost = LostWork::load(connection, &released.thread_id).map_err(sql)?;
    let mut work: Vec<(String, Value)> = released
        .lost_tasks
        .iter()
        .map(|task| {
            (
                released.provider_thread_id.clone(),
                cancelled_roster_task_work(task),
            )
        })
        .collect();
    let mut items = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_turn_items
         WHERE thread_id = ?1 AND type IN ('command_execution', 'dynamic_tool', 'subagent')
         ORDER BY ordinal",
        &released.thread_id,
    )?;
    items.retain(|item| str_field(item, "id").is_some_and(|id| released.lost_items.contains(id)));
    for item in &items {
        // A late completion means it finished.
        let cut = matches!(
            str_field(item, "status"),
            Some("interrupted" | "failed" | "cancelled")
        ) || ending
            .iter()
            .any(|event| event.kind == "turn-item.updated" && event.payload["id"] == item["id"]);
        if cut
            && let Some(cancelled) = cancelled_turn_item_work(item, None)
            && let Some(thread) = awaiting_provider_thread_id(item, lost.runs())
        {
            work.push((thread, cancelled));
        }
    }
    Ok(lost.wake(&released.thread_id, work))
}
