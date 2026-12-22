//! `t3_thread_handoff` (`ThreadHandoff.propose`): an agent only asks. A card in its thread lets
//! the user confirm the move and pick the machine.

use serde_json::{Value, json};

use super::delegate::{latest_active_run, read_runs};
use super::{access, failure, ok};
use crate::SharedState;
use crate::mcp::{Caller, ToolResult};
use crate::orchestration::str_field;
use crate::peer::handoff;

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
    handoff::refuse_unmovable(&thread).map_err(|error| refused(&error.message))?;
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
    let mut card = json!({
        "id": format!("turn-item:handoff-request:{}", uuid::Uuid::new_v4().simple()),
        "threadId": thread_id,
        "runId": run["id"],
        "nodeId": run["rootNodeId"],
        "continuationPrompt": args["continuationPrompt"],
    });
    let environment = str_field(args, "environmentId");
    let mut label = None;
    if let Some(environment) = environment {
        label = crate::peer::get(state, environment)
            .await
            .ok()
            .flatten()
            .map(|link| link.label);
        card["environmentId"] = json!(environment);
        card["label"] = json!(label);
        card["projectId"] = args["projectId"].clone();
    }
    let recorded = async {
        handoff::close_open_requests(state, &thread_id).await?;
        handoff::record_request(state, &card, "pending").await
    };
    recorded.await.map_err(|error| match error.reason {
        "not_found" => failure("thread_not_found", &error.message),
        _ => refused(&error.message),
    })?;
    let there = label
        .as_ref()
        .map_or(String::new(), |label| format!(" to {label}"));
    ok(json!({
        "state": "proposed",
        "environmentId": environment,
        "label": label,
        "message": format!("The user was asked to confirm the move{there} in a card. End your turn: the thread moves if they accept and stays here if they decline. Do not ask again."),
    }))
}
