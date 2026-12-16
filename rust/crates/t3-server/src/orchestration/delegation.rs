//! App-owned delegated tasks (`delegate_task`): the `delegated_task.*` deciders of
//! `apps/server/src/orchestration-v2/Orchestrator.ts`, the parent's task row once the child's work
//! ends (`finalizeAppOwnedSubagent`), and the completion delivery that wakes the parent
//! (`planDelegatedCompletionDelivery`, `offerDelegatedCompletionDelivery`).
//!
//! A task is a `subagent` node, task row and turn item on the parent's run, plus a child thread
//! (`lineage.relationshipToParent = "subagent"`, `forkedFrom = {type: node}`) whose first run
//! carries the task as its user message. The parent run's `delegatedCompletion` cohort reserves
//! one wake message at a time for the tasks whose results it has not read.

use rusqlite::Connection;
use serde_json::{Map, Value, json};

use super::commands::{canonical_run, instance_driver, reorder};
use super::engine::{Plan, Refusal};
use super::ids::enc;
use super::mutations::{canonical_thread, load_thread, runs};
use super::sink::{Effect, Event, read_payload};
use super::{ids, str_field};

fn sql(error: rusqlite::Error) -> Refusal {
    Refusal(error.to_string())
}

pub fn task_node_id(command_id: &str) -> String {
    format!("node:delegated-task:{}", enc(command_id))
}

pub fn task_thread_id(command_id: &str) -> String {
    format!("thread:delegated-task:{}", enc(command_id))
}

fn task_message_id(command_id: &str) -> String {
    format!("message:delegated-task:{}", enc(command_id))
}

fn task_turn_item_id(command_id: &str) -> String {
    format!("turn-item:delegated-task:{}", enc(command_id))
}

pub(crate) fn context_transfer_id(kind: &str, source: &str, target: &str) -> String {
    format!(
        "context-transfer:type:{kind}:source-thread:{}:target-thread:{}:{}",
        enc(source),
        enc(target),
        ids::uuid()
    )
}

/// `OrchestrationV2Subagent` in schema order.
pub fn canonical_subagent(value: Value) -> Value {
    reorder(
        value,
        &[
            "id",
            "threadId",
            "runId",
            "parentNodeId",
            "origin",
            "createdBy",
            "driver",
            "providerInstanceId",
            "providerThreadId",
            "childThreadId",
            "remoteChild",
            "nativeTaskRef",
            "prompt",
            "title",
            "model",
            "modelSelection",
            "executedModel",
            "completionWake",
            "completionDelivery",
            "cancelledRunId",
            "status",
            "progress",
            "workflow",
            "result",
            "startedAt",
            "completedAt",
            "updatedAt",
        ],
    )
}

/// `OrchestrationV2ConversationMessage` in schema order.
pub fn canonical_message(value: Value) -> Value {
    reorder(
        value,
        &[
            "notification",
            "createdBy",
            "creationSource",
            "scheduledTaskId",
            "followsThreadSelection",
            "senderThreadId",
            "linkedSender",
            "idleCompaction",
            "workflowScript",
            "id",
            "threadId",
            "runId",
            "nodeId",
            "role",
            "text",
            "context",
            "attachments",
            "streaming",
            "createdAt",
            "updatedAt",
            "delegatedCompletion",
        ],
    )
}

/// `subagentThreadTitle`: the task's title or prompt, cut to 72 UTF-16 units.
pub fn subagent_thread_title(
    parent_title: &str,
    title: Option<&str>,
    prompt: &str,
    ordinal: i64,
) -> String {
    let trimmed = |value: Option<&str>| {
        value
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    };
    let Some(detail) = trimmed(title).or_else(|| trimmed(Some(prompt))) else {
        return format!("{parent_title} subagent {ordinal}");
    };
    if detail.encode_utf16().count() <= 72 {
        return detail;
    }
    let mut prefix = String::new();
    let mut units = 0;
    for c in detail.chars() {
        if units + c.len_utf16() > 69 {
            break;
        }
        units += c.len_utf16();
        prefix.push(c);
    }
    format!("{prefix}...")
}

/// `isActiveRun`.
fn is_active_run(run: &Value) -> bool {
    super::mutations::is_active_run(run)
}

pub(crate) fn payloads(
    connection: &Connection,
    query: &str,
    id: &str,
) -> Result<Vec<Value>, Refusal> {
    let mut statement = connection.prepare(query).map_err(sql)?;
    let rows = statement
        .query_map([id], |row| row.get::<_, String>(0))
        .map_err(sql)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(super::parse_payload(&row.map_err(sql)?).map_err(sql)?);
    }
    Ok(out)
}

pub fn subagents(connection: &Connection, thread_id: &str) -> Result<Vec<Value>, Refusal> {
    payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_subagents WHERE thread_id = ?1
         ORDER BY COALESCE(started_at, ''), subagent_id",
        thread_id,
    )
}

pub fn provider_turns(connection: &Connection, thread_id: &str) -> Result<Vec<Value>, Refusal> {
    payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_provider_turns WHERE thread_id = ?1",
        thread_id,
    )
}

fn provider_threads(connection: &Connection, thread_id: &str) -> Result<Vec<Value>, Refusal> {
    payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_provider_threads WHERE thread_id = ?1",
        thread_id,
    )
}

/// `providerTurnForRun`: the latest provider turn of the run's attempt, else the one it names.
pub fn provider_turn_for_run(
    connection: &Connection,
    thread_id: &str,
    run: &Value,
) -> Result<Option<Value>, Refusal> {
    let Some(attempt) = str_field(run, "activeAttemptId") else {
        return Ok(None);
    };
    let turns = provider_turns(connection, thread_id)?;
    if let Some(latest) = turns
        .iter()
        .filter(|turn| str_field(turn, "runAttemptId") == Some(attempt))
        .max_by_key(|turn| turn["ordinal"].as_i64().unwrap_or_default())
    {
        return Ok(Some(latest.clone()));
    }
    let named = read_payload(
        connection,
        "orchestration_v2_projection_run_attempts",
        "attempt_id",
        attempt,
    )
    .map_err(sql)?
    .and_then(|attempt| str_field(&attempt, "providerTurnId").map(str::to_owned));
    Ok(named.and_then(|id| {
        turns
            .into_iter()
            .find(|turn| str_field(turn, "id") == Some(id.as_str()))
    }))
}

/// `contextSourcePointForRun`.
pub fn source_point(
    connection: &Connection,
    thread_id: &str,
    run: &Value,
) -> Result<Map<String, Value>, Refusal> {
    let mut point = Map::new();
    point.insert("threadId".into(), json!(thread_id));
    point.insert("runId".into(), run["id"].clone());
    if !run["checkpointId"].is_null() {
        point.insert("checkpointId".into(), run["checkpointId"].clone());
    }
    let provider_thread = provider_threads(connection, thread_id)?
        .into_iter()
        .find(|candidate| {
            candidate["id"] == run["providerThreadId"] && !run["providerThreadId"].is_null()
        });
    if let Some(reference) = provider_thread
        .as_ref()
        .map(|thread| &thread["nativeThreadRef"])
        .filter(|reference| reference.is_object())
    {
        point.insert("providerThreadRef".into(), reference.clone());
    }
    if let Some(reference) = provider_turn_for_run(connection, thread_id, run)?
        .map(|turn| turn["nativeTurnRef"].clone())
        .filter(Value::is_object)
    {
        point.insert("providerTurnRef".into(), reference);
    }
    Ok(point)
}

/// `OrchestrationV2ContextSourcePoint` in schema order.
pub(crate) fn canonical_point(point: Map<String, Value>) -> Value {
    reorder(
        Value::Object(point),
        &[
            "threadId",
            "runId",
            "checkpointId",
            "turnItemId",
            "providerThreadRef",
            "providerTurnRef",
        ],
    )
}

/// `makeSubagentChildThread`, with the modes and workspace the request gives it.
fn child_thread(
    parent: &Value,
    child_id: &str,
    task_node: &str,
    command: &Value,
    title: &str,
    now: &str,
) -> Value {
    let mut child = parent.clone();
    if let Value::Object(fields) = &mut child {
        fields.remove("delegatedFrom");
        fields.remove("handoff");
        fields.remove("historyOrigin");
    }
    let model_selection = command["modelSelection"].clone();
    for (key, value) in [
        ("createdBy", command["createdBy"].clone()),
        ("creationSource", command["creationSource"].clone()),
        ("id", json!(child_id)),
        ("title", json!(title)),
        ("titleRegeneration", Value::Null),
        ("titleRenamed", json!(false)),
        ("linkedPullRequest", Value::Null),
        ("pullRequests", json!([])),
        ("providerInstanceId", model_selection["instanceId"].clone()),
        ("modelSelection", model_selection),
        ("activeProviderThreadId", Value::Null),
        (
            "lineage",
            json!({
                "parentThreadId": parent["id"],
                "relationshipToParent": "subagent",
                "rootThreadId": parent["lineage"]["rootThreadId"],
            }),
        ),
        ("forkedFrom", json!({"type": "node", "nodeId": task_node})),
        ("createdAt", json!(now)),
        ("updatedAt", json!(now)),
        ("archivedAt", Value::Null),
        ("settledOverride", Value::Null),
        ("settledAt", Value::Null),
        ("snoozedUntil", Value::Null),
        ("snoozedAt", Value::Null),
        ("pinnedAt", Value::Null),
        ("pinOrderKey", Value::Null),
        ("autoSettleDisabledAt", Value::Null),
        ("guestShare", Value::Null),
        ("lastVisitedAt", Value::Null),
        ("deletedAt", Value::Null),
        ("runtimeMode", command["runtimeMode"].clone()),
        ("interactionMode", command["interactionMode"].clone()),
    ] {
        child[key] = value;
    }
    if command
        .get("workspaceStrategy")
        .is_some_and(|s| !s.is_null())
    {
        child["branch"] = Value::Null;
        child["worktreePath"] = Value::Null;
    }
    canonical_thread(child)
}

/// `dispatchDelegatedTaskRequest`: the child thread, the parent's task (node, row and turn item),
/// the child's first run with the task as its message, and the spawn transfer between them.
#[allow(clippy::too_many_lines)]
pub fn decide_request(
    connection: &Connection,
    command: &Value,
    settings: &Map<String, Value>,
) -> Result<Plan, Refusal> {
    let command_id = str_field(command, "commandId").unwrap_or_default();
    let parent_id = str_field(command, "parentThreadId").unwrap_or_default();
    let parent_run_id = str_field(command, "parentRunId").unwrap_or_default();
    let parent_node_id = str_field(command, "parentNodeId").unwrap_or_default();
    let parent = load_thread(connection, parent_id)?;
    let parent_run = runs(connection, parent_id)?
        .into_iter()
        .find(|run| str_field(run, "id") == Some(parent_run_id))
        .filter(is_active_run)
        .ok_or_else(|| Refusal(format!("Parent run {parent_run_id} is not active.")))?;
    let parent_node = read_payload(
        connection,
        "orchestration_v2_projection_nodes",
        "node_id",
        parent_node_id,
    )
    .map_err(sql)?;
    let root_node = str_field(&parent_run, "rootNodeId").map(str::to_owned);
    if parent_node.as_ref().and_then(|n| str_field(n, "runId")) != Some(parent_run_id)
        || root_node.is_none()
    {
        return Err(Refusal(format!(
            "Parent node {parent_node_id} is not part of active run {parent_run_id}."
        )));
    }
    let root_node = root_node.unwrap_or_default();
    let selection = &command["modelSelection"];
    let instance = str_field(selection, "instanceId")
        .unwrap_or_default()
        .to_owned();
    let driver = instance_driver(settings, &instance);
    let now = crate::time::now_iso();
    let task_id = task_node_id(command_id);
    let child_id = task_thread_id(command_id);
    let message_id = task_message_id(command_id);
    let item_id = task_turn_item_id(command_id);
    let prompt = str_field(command, "task").unwrap_or_default();
    let title = str_field(command, "title");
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
    let child = child_thread(&parent, &child_id, &task_id, command, &task_title, &now);
    let mut task = json!({
        "id": task_id,
        "threadId": parent_id,
        "runId": parent_run_id,
        "parentNodeId": parent_node_id,
        "origin": "app_owned",
        "createdBy": command["createdBy"],
        "driver": driver,
        "providerInstanceId": instance,
        "providerThreadId": null,
        "childThreadId": child_id,
        "nativeTaskRef": null,
        "prompt": prompt,
        "title": title,
        "model": selection["model"],
        "modelSelection": selection,
    });
    if let Some(wake) = command.get("completionWake").filter(|w| !w.is_null()) {
        task["completionWake"] = wake.clone();
    }
    for (key, value) in [
        ("status", json!("running")),
        ("result", Value::Null),
        ("startedAt", json!(now)),
        ("completedAt", Value::Null),
        ("updatedAt", json!(now)),
    ] {
        task[key] = value;
    }
    let node = json!({
        "id": task_id,
        "threadId": parent_id,
        "runId": parent_run_id,
        "parentNodeId": parent_node_id,
        "rootNodeId": root_node,
        "kind": "subagent",
        "status": "running",
        "countsForRun": false,
        "providerThreadId": null,
        "providerTurnId": null,
        "nativeItemRef": null,
        "runtimeRequestId": null,
        "checkpointScopeId": null,
        "startedAt": now,
        "completedAt": null,
    });
    let parent_turn = provider_turn_for_run(connection, parent_id, &parent_run)?;
    let item = json!({
        "id": item_id,
        "threadId": parent_id,
        "runId": parent_run_id,
        "nodeId": task_id,
        "providerThreadId": parent_run["providerThreadId"],
        "providerTurnId": parent_turn.as_ref().map_or(Value::Null, |turn| turn["id"].clone()),
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": 0,
        "status": "running",
        "title": title.unwrap_or(&task_title),
        "startedAt": now,
        "completedAt": null,
        "updatedAt": now,
        "type": "subagent",
        "subagentId": task_id,
        "origin": "app_owned",
        "driver": driver,
        "providerInstanceId": instance,
        "childThreadId": child_id,
        "prompt": prompt,
        "result": null,
    });
    let on_parent = |kind: &'static str, payload: Value| {
        Event::new(parent_id, kind, &now, payload)
            .run(Some(parent_run_id))
            .node(Some(&task_id))
            .driver(Some(&driver))
            .instance(Some(&instance))
    };
    let mut events = vec![
        Event::new(&child_id, "thread.created", &now, child.clone())
            .driver(Some(&driver))
            .instance(Some(&instance)),
        on_parent("node.updated", node),
        on_parent("subagent.updated", task),
        on_parent("turn-item.updated", item),
    ];
    let mut effects = Vec::new();
    let child_run = first_child_run(
        connection,
        &child,
        command,
        &FirstRun {
            command_id,
            message_id: &message_id,
            text: prompt,
            driver: &driver,
            instance: &instance,
            sender: Some(parent_id),
        },
        &mut events,
        &mut effects,
    )?;
    let mut point = source_point(connection, parent_id, &parent_run)?;
    point.insert("turnItemId".into(), json!(item_id));
    let now = crate::time::now_iso();
    events.push(
        Event::new(
            &child_id,
            "context-transfer.created",
            &now,
            json!({
                "id": context_transfer_id("subagent_spawn", parent_id, &child_id),
                "type": "subagent_spawn",
                "sourceThreadId": parent_id,
                "targetThreadId": child_id,
                "sourcePoint": canonical_point(point),
                "basePoint": null,
                "sourceProviderInstanceId": parent_run["providerInstanceId"],
                "targetProviderInstanceId": instance,
                "targetRunId": child_run,
                "status": "consumed",
                "resolution": null,
                "createdBy": command["createdBy"],
                "error": null,
                "createdAt": now,
                "updatedAt": now,
                "consumedAt": now,
            }),
        )
        .run(Some(&child_run))
        .instance(Some(&instance)),
    );
    Ok(Plan { events, effects })
}

pub(crate) struct FirstRun<'a> {
    pub command_id: &'a str,
    pub message_id: &'a str,
    pub text: &'a str,
    pub driver: &'a str,
    pub instance: &'a str,
    pub sender: Option<&'a str>,
}

/// `dispatchMessage` for the child's first message: the visit, a fresh provider thread, and a
/// run that starts at once (or prepares its worktree first, `defer_start`). Returns the run id.
pub(crate) fn first_child_run(
    connection: &Connection,
    child: &Value,
    command: &Value,
    first: &FirstRun<'_>,
    events: &mut Vec<Event>,
    effects: &mut Vec<Effect>,
) -> Result<String, Refusal> {
    let child_id = str_field(child, "id").unwrap_or_default();
    let now = crate::time::now_iso();
    let now_ms = crate::time::parse_iso(&now).unwrap_or_default();
    let mut visited = child.clone();
    visited["lastVisitedAt"] = json!(crate::time::format_iso(now_ms - 1));
    events.push(
        Event::new(
            child_id,
            "thread.metadata-updated",
            &now,
            canonical_thread(visited),
        )
        .instance(Some(first.instance)),
    );
    let run_id = ids::run(child_id, 1);
    let node_id = ids::root_node(&run_id);
    let attempt_id = ids::attempt(&run_id, 1);
    let provider_thread_id = ids::pending_provider_thread(first.driver, &run_id);
    let strategy = command
        .get("workspaceStrategy")
        .filter(|s| !s.is_null())
        .cloned();
    events.push(
        Event::new(
            child_id,
            "provider-thread.updated",
            &now,
            json!({
                "id": provider_thread_id,
                "driver": first.driver,
                "providerInstanceId": first.instance,
                "providerSessionId": crate::provider::session_id_for(first.driver, first.instance, child_id),
                "appThreadId": child_id,
                "ownerNodeId": null,
                "nativeThreadRef": null,
                "nativeConversationHeadRef": null,
                "status": "not_loaded",
                "firstRunOrdinal": 1,
                "lastRunOrdinal": 1,
                "handoffIds": [],
                "forkedFrom": null,
                "createdAt": now,
                "updatedAt": now,
            }),
        )
        .driver(Some(first.driver))
        .instance(Some(first.instance)),
    );
    let scope_id = ids::root_scope(child_id);
    let tag = |event: Event| {
        event
            .run(Some(&run_id))
            .node(Some(&node_id))
            .instance(Some(first.instance))
    };
    let mut run = json!({
        "id": run_id,
        "threadId": child_id,
        "ordinal": 1,
        "providerInstanceId": first.instance,
        "modelSelection": command["modelSelection"],
        "providerThreadId": provider_thread_id,
        "userMessageId": first.message_id,
        "rootNodeId": node_id,
        "activeAttemptId": attempt_id,
        "status": if strategy.is_some() { "preparing" } else { "starting" },
        "queuePosition": null,
        "requestedAt": now,
        "startedAt": null,
        "completedAt": null,
        "checkpointId": null,
        "contextHandoffId": null,
    });
    if let Some(strategy) = &strategy {
        run["workspacePreparation"] = strategy.clone();
    }
    events.push(tag(Event::new(
        child_id,
        "run.created",
        &now,
        canonical_run(run),
    )));
    events.push(tag(Event::new(
        child_id,
        "run-attempt.created",
        &now,
        json!({
            "id": attempt_id,
            "runId": run_id,
            "attemptOrdinal": 1,
            "rootNodeId": node_id,
            "providerInstanceId": first.instance,
            "providerThreadId": provider_thread_id,
            "providerTurnId": null,
            "reason": "initial",
            "status": "pending",
            "startedAt": null,
            "completedAt": null,
        }),
    )));
    let scoped = strategy.is_none();
    events.push(tag(Event::new(
        child_id,
        "node.updated",
        &now,
        json!({
            "id": node_id,
            "threadId": child_id,
            "runId": run_id,
            "parentNodeId": null,
            "rootNodeId": node_id,
            "kind": "root_turn",
            "status": "pending",
            "countsForRun": true,
            "providerThreadId": provider_thread_id,
            "providerTurnId": null,
            "nativeItemRef": null,
            "runtimeRequestId": null,
            "checkpointScopeId": if scoped { json!(scope_id) } else { Value::Null },
            "startedAt": null,
            "completedAt": null,
        }),
    )));
    if scoped {
        let cwd = match str_field(child, "worktreePath") {
            Some(path) => path.to_owned(),
            None => super::commands::project_root(
                connection,
                str_field(child, "projectId").unwrap_or_default(),
            )?,
        };
        events.push(tag(Event::new(
            child_id,
            "checkpoint-scope.created",
            &now,
            json!({
                "id": scope_id,
                "threadId": child_id,
                "runId": run_id,
                "nodeId": node_id,
                "parentScopeId": null,
                "providerThreadId": provider_thread_id,
                "kind": "root_run",
                "ordinalWithinParent": 0,
                "advancesAppRunCount": true,
                "cwd": cwd,
                "createdAt": now,
            }),
        )));
    }
    let without_sender = |mut value: Value| {
        if first.sender.is_none()
            && let Value::Object(fields) = &mut value
        {
            fields.remove("senderThreadId");
        }
        value
    };
    events.push(tag(Event::new(
        child_id,
        "message.updated",
        &now,
        without_sender(json!({
            "createdBy": command["createdBy"],
            "creationSource": command["creationSource"],
            "senderThreadId": first.sender,
            "id": first.message_id,
            "threadId": child_id,
            "runId": run_id,
            "nodeId": node_id,
            "role": "user",
            "text": first.text,
            "attachments": [],
            "streaming": false,
            "createdAt": now,
            "updatedAt": now,
        })),
    )));
    events.push(tag(Event::new(
        child_id,
        "turn-item.updated",
        &now,
        without_sender(json!({
            "id": ids::user_turn_item(first.message_id),
            "threadId": child_id,
            "runId": run_id,
            "nodeId": node_id,
            "providerThreadId": provider_thread_id,
            "providerTurnId": null,
            "nativeItemRef": null,
            "parentItemId": null,
            "ordinal": 0,
            "status": "completed",
            "title": null,
            "startedAt": now,
            "completedAt": now,
            "updatedAt": now,
            "createdBy": command["createdBy"],
            "creationSource": command["creationSource"],
            "type": "user_message",
            "messageId": first.message_id,
            "senderThreadId": first.sender,
            "inputIntent": "turn_start",
            "text": first.text,
            "attachments": [],
        })),
    )));
    if !scoped {
        // `defer_start`: the child's first run waits for its worktree.
        events.push(tag(Event::new(
            child_id,
            "turn-item.updated",
            &now,
            super::commands::workspace_preparation_item(
                first.driver,
                &run_id,
                child_id,
                &node_id,
                &provider_thread_id,
                1,
                &now,
            ),
        )));
    }
    if scoped {
        effects.push(Effect {
            id: format!("effect:{}:provider-turn.start:{run_id}", first.command_id),
            command_id: first.command_id.to_owned(),
            thread_id: child_id.to_owned(),
            request: json!({"type": "provider-turn.start", "runId": run_id}),
        });
    }
    Ok(run_id)
}
