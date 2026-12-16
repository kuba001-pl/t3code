//! `thread.create` (`dispatchThreadCreate`, with its first message started at once) and
//! `thread.created.record` (`dispatchCreatedThreadRecord`): the threads an agent makes with
//! `create_threads`, and the `thread_created` item that shows them on the caller's run.

use rusqlite::Connection;
use serde_json::{Map, Value, json};

use super::commands::instance_driver;
use super::delegation::{FirstRun, first_child_run, provider_turn_for_run};
use super::engine::{Plan, Refusal};
use super::ids::enc;
use super::mutations::{canonical_thread, load_thread, runs};
use super::sink::{Event, read_payload};
use super::str_field;

fn sql(error: rusqlite::Error) -> Refusal {
    Refusal(error.to_string())
}

/// `dispatchThreadCreate`, then `dispatchMessage` with `start_immediately` for an
/// `initialMessage`.
pub fn decide_thread_create(
    connection: &Connection,
    command: &Value,
    settings: &Map<String, Value>,
) -> Result<Plan, Refusal> {
    let command_id = str_field(command, "commandId").unwrap_or_default();
    let thread_id = str_field(command, "threadId").unwrap_or_default();
    if read_payload(
        connection,
        "orchestration_v2_projection_threads",
        "thread_id",
        thread_id,
    )
    .map_err(sql)?
    .is_some()
    {
        return Err(Refusal(format!("Thread {thread_id} already exists.")));
    }
    let selection = &command["modelSelection"];
    let instance = str_field(selection, "instanceId")
        .unwrap_or_default()
        .to_owned();
    let now = crate::time::now_iso();
    let mut thread = json!({
        "createdBy": command["createdBy"],
        "creationSource": command["creationSource"],
        "id": thread_id,
        "projectId": command["projectId"],
        "title": command["title"],
    });
    if command["titleRenamed"] == true {
        thread["titleRenamed"] = json!(true);
    }
    for (key, value) in [
        ("providerInstanceId", json!(instance)),
        ("modelSelection", selection.clone()),
        ("runtimeMode", command["runtimeMode"].clone()),
        ("interactionMode", command["interactionMode"].clone()),
        ("branch", command["branch"].clone()),
        ("worktreePath", command["worktreePath"].clone()),
    ] {
        thread[key] = value;
    }
    if let Some(overrides) = command.get("toolOverrides").filter(|o| !o.is_null()) {
        thread["toolOverrides"] = overrides.clone();
    }
    let groups_on = settings.get("threadGroupsEnabled") == Some(&json!(true));
    if let Some(group) = command.get("group").filter(|g| !g.is_null() && groups_on) {
        thread["group"] = group.clone();
    }
    thread["activeProviderThreadId"] = Value::Null;
    thread["pullRequests"] = json!([]);
    if let Some(origin) = command.get("linkOrigin").filter(|o| !o.is_null()) {
        thread["linkOrigin"] = origin.clone();
    }
    for (key, value) in [
        (
            "lineage",
            json!({"parentThreadId": null, "relationshipToParent": null, "rootThreadId": thread_id}),
        ),
        ("forkedFrom", Value::Null),
        ("createdAt", json!(now)),
        ("updatedAt", json!(now)),
        ("archivedAt", Value::Null),
        ("settledOverride", Value::Null),
        ("settledAt", Value::Null),
        ("snoozedUntil", Value::Null),
        ("snoozedAt", Value::Null),
        ("lastVisitedAt", Value::Null),
        ("deletedAt", Value::Null),
    ] {
        thread[key] = value;
    }
    let thread = canonical_thread(thread);
    let mut events = vec![
        Event::new(thread_id, "thread.created", &now, thread.clone()).instance(Some(&instance)),
    ];
    let mut effects = Vec::new();
    if let Some(initial) = command.get("initialMessage").filter(|m| m.is_object()) {
        let driver = instance_driver(settings, &instance);
        first_child_run(
            connection,
            &thread,
            command,
            &FirstRun {
                command_id,
                message_id: str_field(initial, "messageId").unwrap_or_default(),
                text: str_field(initial, "text").unwrap_or_default(),
                driver: &driver,
                instance: &instance,
                sender: str_field(initial, "senderThreadId"),
            },
            &mut events,
            &mut effects,
        )?;
    }
    Ok(Plan { events, effects })
}

/// `dispatchCreatedThreadRecord`: the caller's run shows the thread it created.
pub fn decide_created_thread_record(
    connection: &Connection,
    command: &Value,
) -> Result<Plan, Refusal> {
    let command_id = str_field(command, "commandId").unwrap_or_default();
    let parent_id = str_field(command, "parentThreadId").unwrap_or_default();
    let parent_run_id = str_field(command, "parentRunId").unwrap_or_default();
    let parent_node_id = str_field(command, "parentNodeId").unwrap_or_default();
    let target_id = str_field(command, "targetThreadId").unwrap_or_default();
    let parent = load_thread(connection, parent_id)?;
    let target = load_thread(connection, target_id)?;
    let parent_run = runs(connection, parent_id)?
        .into_iter()
        .find(|run| run["id"] == parent_run_id);
    let parent_node = read_payload(
        connection,
        "orchestration_v2_projection_nodes",
        "node_id",
        parent_node_id,
    )
    .map_err(sql)?;
    let Some(parent_run) = parent_run.filter(|run| {
        run["rootNodeId"] == parent_node_id
            && parent_node
                .as_ref()
                .is_some_and(|node| node["runId"] == parent_run_id)
    }) else {
        return Err(Refusal(format!(
            "Parent node {parent_node_id} is not the root of run {parent_run_id}."
        )));
    };
    if parent["projectId"] != target["projectId"] {
        return Err(Refusal(format!(
            "Target thread {target_id} belongs to another project."
        )));
    }
    let target_run = command["targetRunId"].clone();
    if let Some(run_id) = target_run.as_str()
        && !runs(connection, target_id)?
            .iter()
            .any(|run| run["id"] == run_id)
    {
        return Err(Refusal(format!(
            "Target run {run_id} does not belong to thread {target_id}."
        )));
    }
    let now = crate::time::now_iso();
    let turn = provider_turn_for_run(connection, parent_id, &parent_run)?;
    let item = json!({
        "id": format!("turn-item:created-thread:{}", enc(command_id)),
        "threadId": parent_id,
        "runId": parent_run_id,
        "nodeId": parent_node_id,
        "providerThreadId": parent_run["providerThreadId"],
        "providerTurnId": turn.map_or(Value::Null, |turn| turn["id"].clone()),
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": 0,
        "status": "completed",
        "title": target["title"],
        "startedAt": now,
        "completedAt": now,
        "updatedAt": now,
        "type": "thread_created",
        "targetThreadId": target_id,
        "targetRunId": target_run,
        "targetProviderInstanceId": target["modelSelection"]["instanceId"],
        "targetModel": target["modelSelection"]["model"],
    });
    Ok(Plan {
        events: vec![
            Event::new(parent_id, "turn-item.updated", &now, item)
                .run(Some(parent_run_id))
                .node(Some(parent_node_id))
                .instance(str_field(&parent_run, "providerInstanceId")),
        ],
        effects: Vec::new(),
    })
}
