//! `t3_thread_handoff` (`ThreadHandoff.propose`): an agent only asks. A card in its thread lets
//! the user confirm the move and pick the machine. This server links no environments, so the
//! move itself (`start`) is not ported: a suggested environment carries no label.

use serde_json::{Value, json};

use super::delegate::{latest_active_run, read_runs};
use super::{access, failure, ok};
use crate::SharedState;
use crate::mcp::{Caller, ToolResult};
use crate::orchestration::str_field;

pub async fn propose(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    access::writes_threads(state, caller, &[]).await?;
    let refused = |message: &str| failure("invalid_request", message);
    let Some(scope) = &caller.thread else {
        return Err(refused(
            "Only an agent running in a T3 thread can ask to move it.",
        ));
    };
    let thread_id = scope.thread_id.clone();
    let Some(thread) = access::shell(state, &thread_id).await? else {
        return Err(failure("thread_not_found", "The thread was not found."));
    };
    if !thread["archivedAt"].is_null() {
        return Err(refused("Unarchive the thread to move it."));
    }
    if let Some(current) = str_field(&thread["handoff"], "state")
        && matches!(current, "pending" | "departing" | "departed")
    {
        return Err(refused(&format!(
            "This thread's move is already {current}."
        )));
    }
    // The card belongs to the turn that asks, as a link or secret request does.
    let runs = read_runs(state, &thread_id).await?;
    let Some(run) = latest_active_run(&runs).filter(|run| {
        !run["rootNodeId"].is_null()
            && run["providerInstanceId"] == scope.provider_instance_id.as_str()
    }) else {
        return Err(refused(
            "Asking to move a thread requires an active run of that thread's own agent.",
        ));
    };
    let environment = str_field(args, "environmentId");
    let mut suggestion = serde_json::Map::new();
    if let Some(environment) = environment {
        suggestion.insert("environmentId".into(), json!(environment));
        if let Some(project) = str_field(args, "projectId") {
            suggestion.insert("projectId".into(), json!(project));
        }
    }
    let record = |item_id: &str,
                  run_id: &Value,
                  node_id: &Value,
                  fields: &serde_json::Map<String, Value>,
                  status: &str| {
        let mut command = json!({
            "type": "handoff_request.record",
            "commandId": format!("handoff-request:{item_id}:{status}"),
            "threadId": thread_id,
            "runId": run_id,
            "nodeId": node_id,
            "turnItemId": item_id,
        });
        for key in ["environmentId", "label", "projectId", "continuationPrompt"] {
            if let Some(value) = fields.get(key) {
                command[key] = value.clone();
            }
        }
        command["handoffStatus"] = json!(status);
        command
    };
    let id = thread_id.clone();
    let open = state
        .read(move |connection| {
            crate::orchestration::handoff_request::pending_requests(connection, &id)
        })
        .await
        .map_err(|_| failure("thread_not_found", "The thread was not found."))?;
    for card in open {
        let mut fields = serde_json::Map::new();
        for key in ["environmentId", "label", "projectId", "continuationPrompt"] {
            if let Some(value) = card.get(key) {
                fields.insert(key.into(), value.clone());
            }
        }
        let command = record(
            str_field(&card, "id").unwrap_or_default(),
            &card["runId"],
            &card["nodeId"],
            &fields,
            "cancelled",
        );
        dispatch(state, command).await?;
    }
    let item_id = format!(
        "turn-item:handoff-request:{}",
        uuid::Uuid::new_v4().simple()
    );
    let mut fields = suggestion.clone();
    if let Some(prompt) = args.get("continuationPrompt").filter(|v| v.is_string()) {
        fields.insert("continuationPrompt".into(), prompt.clone());
    }
    let command = record(&item_id, &run["id"], &run["rootNodeId"], &fields, "pending");
    dispatch(state, command).await?;
    ok(json!({
        "state": "proposed",
        "environmentId": suggestion.get("environmentId").cloned().unwrap_or(Value::Null),
        "label": null,
        "message": "The user was asked to confirm the move in a card. End your turn: the thread moves if they accept and stays here if they decline. Do not ask again.",
    }))
}

async fn dispatch(state: &SharedState, command: Value) -> Result<(), Value> {
    Box::pin(state.orchestrator.dispatch_server_json(command))
        .await
        .map(|_| ())
        .map_err(|error| failure("invalid_request", &error.to_string()))
}
