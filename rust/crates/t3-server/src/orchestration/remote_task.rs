//! A delegated task whose child runs in a linked environment (`dispatchRemoteDelegatedTask*`):
//! the parent records the task, its node and its turn item as for a child here, without a child
//! thread.

use rusqlite::Connection;
use serde_json::{Map, Value, json};

use super::commands::{latest_executed_run, next_turn_item_ordinal, reorder, run_interrupted};
use super::delegation::{
    canonical_subagent, provider_turn_for_run, subagent_thread_title, subagents, task_node_id,
    task_turn_item_id,
};
use super::delivery::{plan_delivery, plan_events, run_by_id};
use super::engine::{Plan, Refusal};
use super::mutations::{is_active_run, load_thread, runs};
use super::sink::{Event, read_payload};
use super::str_field;

fn sql(error: rusqlite::Error) -> Refusal {
    Refusal(error.to_string())
}

fn canonical_remote_child(child: Value) -> Value {
    reorder(
        child,
        &[
            "environmentId",
            "threadId",
            "label",
            "title",
            "runId",
            "stoppedThere",
            "stopCount",
        ],
    )
}

/// `followUpOwnerRun`: the run a follow-up to a finished task binds to.
pub(crate) fn follow_up_owner_run(runs: &[Value]) -> Option<&Value> {
    runs.iter()
        .filter(|run| is_active_run(run))
        .max_by_key(|run| run["ordinal"].as_i64().unwrap_or_default())
        .or_else(|| latest_executed_run(runs))
}

/// Whether `task` runs in the thread `child` names.
pub(crate) fn runs_in(task: &Value, environment_id: &str, thread_id: &str) -> bool {
    task["remoteChild"]["environmentId"] == environment_id
        && task["remoteChild"]["threadId"] == thread_id
}

pub(crate) fn remote_task(
    connection: &Connection,
    parent_id: &str,
    task_id: &str,
) -> Result<Option<Value>, Refusal> {
    Ok(subagents(connection, parent_id)?.into_iter().find(|task| {
        task["id"] == task_id && task["origin"] == "app_owned" && task["remoteChild"].is_object()
    }))
}

/// `getOpenRemoteDelegatedTasks`: tasks without a result, and those that still owe a stop there.
pub(crate) fn open_remote_tasks(
    connection: &Connection,
) -> rusqlite::Result<Vec<(String, String)>> {
    connection
        .prepare(
            "SELECT thread_id, subagent_id FROM orchestration_v2_projection_subagents
             WHERE origin = 'app_owned'
               AND child_thread_id IS NULL
               AND json_type(payload_json, '$.remoteChild') = 'object'
               AND (
                 json_type(payload_json, '$.result') = 'null'
                 OR (
                   json_extract(payload_json, '$.status') IN ('cancelled', 'interrupted')
                   AND json_type(payload_json, '$.remoteChild.stoppedThere') IS NOT 'true'
                 )
                 OR json_type(payload_json, '$.remoteChild.stoppedThere') = 'false'
               )",
        )?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect()
}

/// `delegated_task.remote.request`.
pub fn decide_request(connection: &Connection, command: &Value) -> Result<Plan, Refusal> {
    let text = |key: &str| str_field(command, key).unwrap_or_default();
    let command_id = text("commandId");
    let parent_id = text("parentThreadId");
    let parent_run_id = text("parentRunId");
    let parent = load_thread(connection, parent_id)?;
    let parent_runs = runs(connection, parent_id)?;
    let remote_child = canonical_remote_child(command["remoteChild"].clone());
    let follows_up = subagents(connection, parent_id)?.iter().any(|task| {
        !task["result"].is_null()
            && runs_in(
                task,
                str_field(&remote_child, "environmentId").unwrap_or_default(),
                str_field(&remote_child, "threadId").unwrap_or_default(),
            )
    });
    let parent_run = parent_runs
        .iter()
        .find(|run| run["id"] == parent_run_id)
        .filter(|run| {
            if follows_up {
                follow_up_owner_run(&parent_runs).is_some_and(|owner| owner["id"] == run["id"])
            } else {
                is_active_run(run)
            }
        })
        .filter(|run| !run["rootNodeId"].is_null())
        .ok_or_else(|| Refusal(format!("Parent run {parent_run_id} is not active.")))?;
    if run_interrupted(connection, parent_id, parent_run_id)? {
        return Err(Refusal(format!("Parent run {parent_run_id} is stopping.")));
    }
    let now = crate::time::now_iso();
    let task_id = task_node_id(command_id);
    let title = str_field(command, "title");
    let prompt = text("task");
    let count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM orchestration_v2_projection_subagents WHERE thread_id = ?1",
            [parent_id],
            |row| row.get(0),
        )
        .map_err(sql)?;
    let task_title = subagent_thread_title(
        str_field(&parent, "title").unwrap_or_default(),
        title,
        prompt,
        count + 1,
    );
    let selection = &command["modelSelection"];
    let status = if command["queued"] == true {
        "pending"
    } else {
        "running"
    };
    let node = json!({
        "id": task_id,
        "threadId": parent_id,
        "runId": parent_run_id,
        "parentNodeId": command["parentNodeId"],
        "rootNodeId": parent_run["rootNodeId"],
        "kind": "subagent",
        "status": status,
        "countsForRun": false,
        "providerThreadId": null,
        "providerTurnId": null,
        "nativeItemRef": null,
        "runtimeRequestId": null,
        "checkpointScopeId": null,
        "startedAt": now,
        "completedAt": null,
    });
    let mut task = json!({
        "id": task_id,
        "threadId": parent_id,
        "runId": parent_run_id,
        "parentNodeId": command["parentNodeId"],
        "origin": "app_owned",
        "createdBy": "agent",
        "driver": command["driver"],
        "providerInstanceId": selection["instanceId"],
        "providerThreadId": null,
        "childThreadId": null,
        "remoteChild": remote_child,
        "nativeTaskRef": null,
        "prompt": prompt,
        "title": title,
        "model": selection["model"],
        "modelSelection": selection,
        "status": status,
        "result": null,
        "startedAt": now,
        "completedAt": null,
        "updatedAt": now,
    });
    if let Some(wake) = command.get("completionWake").filter(|w| !w.is_null()) {
        task["completionWake"] = wake.clone();
    }
    let turn = provider_turn_for_run(connection, parent_id, parent_run)?;
    let item = json!({
        "id": task_turn_item_id(command_id),
        "threadId": parent_id,
        "runId": parent_run_id,
        "nodeId": task_id,
        "providerThreadId": parent_run["providerThreadId"],
        "providerTurnId": turn.as_ref().map_or(Value::Null, |turn| turn["id"].clone()),
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": next_turn_item_ordinal(connection, parent_id)?,
        "status": status,
        "title": title.unwrap_or(&task_title),
        "startedAt": now,
        "completedAt": null,
        "updatedAt": now,
        "type": "subagent",
        "subagentId": task_id,
        "origin": "app_owned",
        "driver": command["driver"],
        "providerInstanceId": selection["instanceId"],
        "childThreadId": null,
        "remoteChild": remote_child,
        "prompt": prompt,
        "result": null,
    });
    let events = [
        ("node.updated", node),
        ("subagent.updated", canonical_subagent(task)),
        ("turn-item.updated", item),
    ]
    .into_iter()
    .map(|(kind, payload)| {
        Event::new(parent_id, kind, &now, payload)
            .run(Some(parent_run_id))
            .node(Some(&task_id))
            .driver(str_field(command, "driver"))
            .instance(str_field(selection, "instanceId"))
    })
    .collect();
    Ok(Plan {
        events,
        effects: Vec::new(),
    })
}

fn task_event(parent_id: &str, task: &Value, payload: Value, now: &str) -> Event {
    Event::new(
        parent_id,
        "subagent.updated",
        now,
        canonical_subagent(payload),
    )
    .run(str_field(task, "runId"))
    .node(str_field(task, "id"))
    .driver(str_field(task, "driver"))
}

/// The task's node and turn item, with `node` and `item` written over them.
fn task_record_events(
    connection: &Connection,
    parent_id: &str,
    task: &Value,
    now: &str,
    node: &Value,
    item: &Value,
) -> Result<Vec<Event>, Refusal> {
    let task_id = str_field(task, "id").unwrap_or_default();
    let driver = str_field(task, "driver");
    let over = |mut record: Value, fields: &Value| {
        if let (Some(record), Some(fields)) = (record.as_object_mut(), fields.as_object()) {
            for (key, value) in fields {
                record.insert(key.clone(), value.clone());
            }
        }
        record
    };
    let mut events = Vec::new();
    if let Some(record) = read_payload(
        connection,
        "orchestration_v2_projection_nodes",
        "node_id",
        task_id,
    )
    .map_err(sql)?
    {
        let record = over(record, node);
        let run = str_field(&record, "runId").map(str::to_owned);
        events.push(
            Event::new(parent_id, "node.updated", now, record)
                .run(run.as_deref())
                .node(Some(task_id))
                .driver(driver),
        );
    }
    let stored = super::delegation::payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_turn_items
         WHERE thread_id = ?1 AND type = 'subagent'",
        parent_id,
    )?
    .into_iter()
    .find(|item| item["subagentId"] == task_id);
    if let Some(record) = stored {
        let record = over(record, item);
        let (run, node) = (
            str_field(&record, "runId").map(str::to_owned),
            str_field(&record, "nodeId").map(str::to_owned),
        );
        events.push(
            Event::new(parent_id, "turn-item.updated", now, record)
                .run(run.as_deref())
                .node(node.as_deref())
                .driver(driver),
        );
    }
    Ok(events)
}

/// `emitRemoteStopOwed`: only `stoppedThere` changes, so the result and its delivery stand.
fn stop_owed(parent_id: &str, task: &Value) -> Plan {
    let now = crate::time::now_iso();
    let mut owed = task.clone();
    let count = task["remoteChild"]["stopCount"].as_i64().unwrap_or(0) + 1;
    owed["remoteChild"]["stoppedThere"] = json!(false);
    owed["remoteChild"]["stopCount"] = json!(count);
    owed["remoteChild"] = canonical_remote_child(owed["remoteChild"].take());
    owed["updatedAt"] = json!(now);
    Plan {
        events: vec![task_event(parent_id, task, owed, &now)],
        effects: Vec::new(),
    }
}

/// `delegated_task.remote.complete`. No events when there is nothing new to record.
pub fn decide_complete(connection: &Connection, command: &Value) -> Result<Plan, Refusal> {
    let parent_id = str_field(command, "parentThreadId").unwrap_or_default();
    let task_id = str_field(command, "taskId").unwrap_or_default();
    let Some(task) = remote_task(connection, parent_id, task_id)? else {
        return Err(Refusal(format!(
            "Delegated task {task_id} is not a remote task of thread {parent_id}."
        )));
    };
    let stopped_there = str_field(command, "stoppedThere");
    let count = |value: &Value| value["stopCount"].as_i64().unwrap_or(0);
    if stopped_there == Some("stopped") && count(command) != count(&task["remoteChild"]) {
        return Ok(Plan::default());
    }
    let mut remote_child = task["remoteChild"].clone();
    if stopped_there.is_some() {
        remote_child["stoppedThere"] = json!(true);
        remote_child = canonical_remote_child(remote_child);
    }
    let now = crate::time::now_iso();
    if !task["result"].is_null() {
        // A Stop or cancel here that lost the race to the result still owes its stop.
        if stopped_there.is_none() {
            return Ok(stop_owed(parent_id, &task));
        }
        let recorded = &task["remoteChild"]["stoppedThere"];
        let owes_stop = matches!(
            str_field(&task, "status"),
            Some("cancelled" | "interrupted")
        ) || *recorded == false;
        if *recorded == true || (owes_stop && stopped_there != Some("stopped")) {
            return Ok(Plan::default());
        }
        let mut updated = task.clone();
        updated["remoteChild"] = remote_child;
        updated["updatedAt"] = json!(now);
        return Ok(Plan {
            events: vec![task_event(parent_id, &task, updated, &now)],
            effects: Vec::new(),
        });
    }
    let parent = load_thread(connection, parent_id)?;
    let status = &command["status"];
    let result = &command["result"];
    let mut updated = task.clone();
    updated["remoteChild"] = remote_child;
    updated["status"] = status.clone();
    updated["result"] = result.clone();
    if let Some(model) = command.get("executedModel").filter(|m| !m.is_null()) {
        updated["executedModel"] = model.clone();
    }
    updated["completedAt"] = json!(now);
    updated["updatedAt"] = json!(now);
    let parent_run = match str_field(&task, "runId") {
        Some(run_id) => run_by_id(connection, run_id)?,
        None => None,
    };
    let plan = plan_delivery(
        connection,
        &parent,
        parent_run.as_ref(),
        &task,
        &canonical_subagent(updated),
        &now,
    )?;
    let mut events = vec![task_event(parent_id, &task, plan.task.clone(), &now)];
    events.extend(plan_events(
        parent_id,
        &plan,
        str_field(&parent, "providerInstanceId"),
        &now,
    ));
    events.extend(task_record_events(
        connection,
        parent_id,
        &task,
        &now,
        &json!({"status": status, "completedAt": now}),
        &json!({"status": status, "result": result, "completedAt": now, "updatedAt": now}),
    )?);
    Ok(Plan {
        events,
        effects: Vec::new(),
    })
}

/// `delegated_task.remote.start`: the queued run there that carries a pending task started.
pub fn decide_start(connection: &Connection, command: &Value) -> Result<Plan, Refusal> {
    let parent_id = str_field(command, "parentThreadId").unwrap_or_default();
    let task_id = str_field(command, "taskId").unwrap_or_default();
    let Some(task) = remote_task(connection, parent_id, task_id)?
        .filter(|task| task["status"] == "pending" && task["result"].is_null())
    else {
        return Err(Refusal(format!(
            "Delegated task {task_id} is not a pending remote task of thread {parent_id}."
        )));
    };
    let now = crate::time::now_iso();
    let mut running = task.clone();
    running["status"] = json!("running");
    running["updatedAt"] = json!(now);
    let mut events = vec![task_event(parent_id, &task, running, &now)];
    events.extend(task_record_events(
        connection,
        parent_id,
        &task,
        &now,
        &json!({"status": "running"}),
        &json!({"status": "running", "updatedAt": now}),
    )?);
    Ok(Plan {
        events,
        effects: Vec::new(),
    })
}

/// `delegated_task.remote.stop`: owes a stop to the thread there of a finished task.
pub fn decide_stop(connection: &Connection, command: &Value) -> Result<Plan, Refusal> {
    let parent_id = str_field(command, "parentThreadId").unwrap_or_default();
    let task_id = str_field(command, "taskId").unwrap_or_default();
    match remote_task(connection, parent_id, task_id)?.filter(|task| !task["result"].is_null()) {
        Some(task) => Ok(stop_owed(parent_id, &task)),
        None => Err(Refusal(format!(
            "Delegated task {task_id} is not a finished remote task of thread {parent_id}."
        ))),
    }
}

/// Fields of `delegated_task.remote.complete`, in the order the schema lists them.
pub(crate) struct Completion<'a> {
    pub parent_thread_id: &'a str,
    pub task_id: &'a str,
    pub status: &'a str,
    pub result: &'a str,
    pub executed_model: Option<&'a str>,
    pub stopped_there: Option<&'static str>,
    pub stop_count: Option<i64>,
}

impl Completion<'_> {
    pub(crate) fn command(&self, command_id: &str) -> Value {
        let mut command = Map::new();
        command.insert("type".into(), json!("delegated_task.remote.complete"));
        command.insert("commandId".into(), json!(command_id));
        command.insert("parentThreadId".into(), json!(self.parent_thread_id));
        command.insert("taskId".into(), json!(self.task_id));
        command.insert("status".into(), json!(self.status));
        command.insert("result".into(), json!(self.result));
        if let Some(model) = self.executed_model {
            command.insert("executedModel".into(), json!(model));
        }
        if let Some(stopped) = self.stopped_there {
            command.insert("stoppedThere".into(), json!(stopped));
        }
        if let Some(count) = self.stop_count {
            command.insert("stopCount".into(), json!(count));
        }
        Value::Object(command)
    }
}
