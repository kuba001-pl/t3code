//! `stopDelegatedTasks`: Stop on a thread also stops the tasks it delegated, and theirs.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;

use rusqlite::Connection;
use serde_json::{Value, json};

use super::delegation::{payloads, subagents};
use super::engine::Refusal;
use super::mutations::{is_active_run, load_thread, runs};
use super::remote_task::Completion;
use super::runtime::Orchestrator;
use super::shell::derive_pending_background_work;
use super::sink::Event;
use super::str_field;

/// `isOrchestrationV2WorkActive`.
fn work_active(status: Option<&str>) -> bool {
    matches!(status, Some("pending" | "running" | "waiting"))
}

/// `childNeedsStop`: whether a Stop would change anything on the thread.
fn child_needs_stop(connection: &Connection, child_id: &str) -> Result<bool, Refusal> {
    let thread = load_thread(connection, child_id)?;
    if !thread["deletedAt"].is_null() {
        return Ok(false);
    }
    let child_runs = runs(connection, child_id)?;
    let latest = child_runs
        .iter()
        .rev()
        .find(|run| run["status"] != "queued");
    let latest_status = latest.and_then(|run| str_field(run, "status"));
    let recovery = &thread["limitRecovery"];
    let pending_recovery = latest.is_some_and(|run| {
        latest_status == Some("cancelled")
            || (latest_status == Some("failed")
                && (!run["restartContinuationOfRunId"].is_null()
                    || recovery["runId"] != run["id"]
                    || recovery["autoResume"] != false))
    });
    let stoppable_run = child_runs.iter().any(|run| {
        matches!(
            str_field(run, "status"),
            Some("preparing" | "starting" | "running" | "queued")
        ) || !run["delegatedCompletion"]["delivery"].is_null()
    });
    let watched = thread["pullRequests"]
        .as_array()
        .is_some_and(|links| links.iter().any(|link| !link["watch"].is_null()));
    if stoppable_run || pending_recovery || recovery["autoResume"] == true || watched {
        return Ok(true);
    }
    let pending_task = subagents(connection, child_id)?.iter().any(|task| {
        let active = work_active(str_field(task, "status"));
        let in_run = !task["runId"].is_null();
        match str_field(task, "origin") {
            Some("provider_native") => in_run && active,
            Some("app_owned") => {
                active
                    || (in_run
                        && !matches!(
                            str_field(&task["completionDelivery"], "state"),
                            Some("acknowledged" | "delivered" | "disposed")
                        ))
            }
            _ => false,
        }
    });
    let items = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_turn_items
         WHERE thread_id = ?1 AND status IN ('pending', 'running', 'waiting')
           AND type IN ('command_execution', 'dynamic_tool', 'subagent', 'link_request')
         ORDER BY ordinal",
        child_id,
    )?;
    let (cards, items): (Vec<Value>, Vec<Value>) = items
        .into_iter()
        .partition(|item| item["type"] == "link_request");
    if pending_task || cards.iter().any(|card| card["linkStatus"] == "pending") {
        return Ok(true);
    }
    let provider_threads = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_provider_threads WHERE thread_id = ?1",
        child_id,
    )?;
    Ok(!derive_pending_background_work(
        latest_status,
        &provider_threads,
        &items,
        str_field(&thread, "activeProviderThreadId"),
        child_runs.iter().any(is_active_run),
        None,
    )
    .is_empty())
}

/// `isPendingRestartContinuation` for any of the child's runs.
fn awaits_restart(connection: &Connection, child_runs: &[Value]) -> Result<bool, Refusal> {
    for id in child_runs.iter().filter_map(|run| str_field(run, "id")) {
        let pending: bool = connection
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM orchestration_v2_effect_outbox
                   WHERE effect_id = ?1 AND status IN ('pending', 'running'))",
                [format!("effect:restart-continuation:{id}")],
                |row| row.get(0),
            )
            .map_err(|error| Refusal(error.to_string()))?;
        if pending {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the child has nothing running, queued or waiting.
fn child_is_idle(
    connection: &Connection,
    child_id: &str,
    child_runs: &[Value],
) -> Result<bool, Refusal> {
    if child_runs
        .iter()
        .any(|run| run["status"] == "queued" || is_active_run(run))
    {
        return Ok(false);
    }
    let busy_thread = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_provider_threads WHERE thread_id = ?1",
        child_id,
    )?
    .iter()
    .any(|thread| {
        thread["status"] == "active"
            || thread["pendingBackgroundTasks"]
                .as_array()
                .is_some_and(|tasks| !tasks.is_empty())
    });
    if busy_thread {
        return Ok(false);
    }
    let open: bool = connection
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_runtime_requests
                 WHERE thread_id = ?1 AND status = 'pending')
               OR EXISTS (SELECT 1 FROM orchestration_v2_projection_turn_items
                 WHERE thread_id = ?1 AND status IN ('pending', 'running', 'waiting')
                   AND type IN ('command_execution', 'dynamic_tool', 'subagent'))",
            [child_id],
            |row| row.get(0),
        )
        .map_err(|error| Refusal(error.to_string()))?;
    Ok(!open && !awaits_restart(connection, child_runs)?)
}

/// `cancelIdleOrphans`: a follow-up task whose idle child thread never ran it has no run to report
/// its end, so Stop ends it here.
pub fn cancel_idle_orphans(
    connection: &Connection,
    thread_id: &str,
    now: &str,
    events: &mut Vec<Event>,
) -> Result<(), Refusal> {
    let mut idle: HashMap<String, bool> = HashMap::new();
    for recorded in subagents(connection, thread_id)? {
        let task = events
            .iter()
            .rfind(|event| {
                event.kind == "subagent.updated" && event.payload["id"] == recorded["id"]
            })
            .map_or(recorded, |event| event.payload.clone());
        let (Some(id), Some(child_id)) =
            (str_field(&task, "id"), str_field(&task, "childThreadId"))
        else {
            continue;
        };
        if task["origin"] != "app_owned" || !work_active(str_field(&task, "status")) {
            continue;
        }
        let Ok(child) = load_thread(connection, child_id) else {
            continue;
        };
        let child_runs = runs(connection, child_id)?;
        if child["lineage"]["parentThreadId"] != thread_id
            || child["lineage"]["relationshipToParent"] != "subagent"
            || (child["forkedFrom"]["type"] == "node" && child["forkedFrom"]["nodeId"] == id)
            || child_runs.iter().any(|run| run["delegatedTaskId"] == id)
        {
            continue;
        }
        let is_idle = match idle.get(child_id) {
            Some(known) => *known,
            None => {
                let found = child_is_idle(connection, child_id, &child_runs)?;
                idle.insert(child_id.to_owned(), found);
                found
            }
        };
        if !is_idle {
            continue;
        }
        let ends = |mut value: Value| {
            value["status"] = json!("cancelled");
            value["completedAt"] = json!(now);
            value
        };
        let id = id.to_owned();
        let mut cancelled = ends(task);
        cancelled["updatedAt"] = json!(now);
        cancelled["completionDelivery"] = json!({"state": "disposed", "observedByRunId": null});
        let mut push = |kind: &'static str, payload: Value| {
            events.push(
                Event::new(thread_id, kind, now, payload)
                    .node(Some(&id))
                    .cleanup(),
            );
        };
        push("subagent.updated", cancelled);
        for node in payloads(
            connection,
            "SELECT payload_json FROM orchestration_v2_projection_nodes WHERE node_id = ?1",
            &id,
        )? {
            push("node.updated", ends(node));
        }
        for item in payloads(
            connection,
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE thread_id = ?1 AND type = 'subagent' AND status IN ('pending', 'running', 'waiting')
             ORDER BY ordinal",
            thread_id,
        )?
        .into_iter()
        .filter(|item| item["subagentId"] == id.as_str())
        {
            let mut item = ends(item);
            item["updatedAt"] = json!(now);
            push("turn-item.updated", item);
        }
    }
    Ok(())
}

impl Orchestrator {
    /// Every task is tried; the first failure is returned, so the effect retries.
    pub fn stop_delegated_tasks<'a>(
        &'a self,
        thread_id: &'a str,
        command_id: &'a str,
        reason: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            let id = thread_id.to_owned();
            let tasks = self
                .engine
                .read(move |connection| Ok(subagents(connection, &id)))
                .await
                .map_err(|error| error.to_string())?
                .map_err(|refusal| refusal.0)?;
            let active: HashSet<&str> = tasks
                .iter()
                .filter(|task| {
                    task["origin"] == "app_owned" && work_active(str_field(task, "status"))
                })
                .filter_map(|task| str_field(task, "childThreadId"))
                .collect();
            let mut stopped = HashSet::new();
            let mut failure = None;
            for task in tasks.iter().filter(|task| task["origin"] == "app_owned") {
                let outcome = match str_field(task, "childThreadId") {
                    None if task["remoteChild"].is_object() => {
                        self.stop_remote_task(thread_id, command_id, reason, task)
                            .await
                    }
                    None => Ok(()),
                    // Follow-up tasks reuse a child thread; walk its subtree only once.
                    Some(child) if !stopped.insert(child) => Ok(()),
                    Some(child) => {
                        self.stop_child(child, command_id, reason, active.contains(child))
                            .await
                    }
                };
                if let Err(error) = outcome {
                    eprintln!("unable to stop a delegated task of {thread_id}: {error}");
                    failure.get_or_insert(error);
                }
            }
            failure.map_or(Ok(()), Err)
        })
    }

    /// A task in a linked environment ends here; its follower then stops it there. One with its
    /// result keeps it, but its thread there may run follow-up work.
    async fn stop_remote_task(
        &self,
        thread_id: &str,
        command_id: &str,
        reason: Option<&str>,
        task: &Value,
    ) -> Result<(), String> {
        let task_id = str_field(task, "id").unwrap_or_default();
        let command_id = format!("{command_id}:stop:{task_id}");
        let command = if task["result"].is_null() {
            Completion {
                parent_thread_id: thread_id,
                task_id,
                status: "interrupted",
                result: &reason.map_or_else(
                    || "Stopped with its parent.".to_owned(),
                    |reason| format!("Stopped with its parent: {reason}"),
                ),
                executed_model: None,
                stopped_there: None,
                stop_count: None,
            }
            .command(&command_id)
        } else {
            json!({
                "type": "delegated_task.remote.stop",
                "commandId": command_id,
                "parentThreadId": thread_id,
                "taskId": task_id,
            })
        };
        Box::pin(self.dispatch_server_json(command))
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    async fn stop_child(
        &self,
        child_id: &str,
        command_id: &str,
        reason: Option<&str>,
        active: bool,
    ) -> Result<(), String> {
        let (needs_stop, has_tasks) = if active {
            (true, true)
        } else {
            let id = child_id.to_owned();
            self.engine
                .read(move |connection| {
                    Ok(child_needs_stop(connection, &id).and_then(|needs| {
                        let owned = subagents(connection, &id)?
                            .iter()
                            .any(|task| task["origin"] == "app_owned");
                        Ok((needs, owned))
                    }))
                })
                .await
                .map_err(|error| error.to_string())?
                .map_err(|refusal| refusal.0)?
        };
        if needs_stop {
            let mut stop = json!({
                "type": "thread.stop",
                "commandId": format!("{command_id}:stop:{child_id}"),
                "threadId": child_id,
                "stopDelegatedTasks": false,
            });
            if let Some(reason) = reason {
                stop["reason"] = json!(reason);
            }
            Box::pin(self.dispatch_json(stop))
                .await
                .map_err(|error| error.to_string())?;
        }
        if has_tasks {
            self.stop_delegated_tasks(child_id, command_id, reason)
                .await?;
        }
        Ok(())
    }
}
