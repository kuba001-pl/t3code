//! `feedback_request.record` (`dispatchFeedbackRequestRecord`): the card for a feedback report the
//! user asked the agent to send. Internal, so only the feedback store opens or settles one.

use rusqlite::Connection;
use serde_json::{Map, Value, json};

use super::commands::next_turn_item_ordinal;
use super::engine::{Plan, Refusal};
use super::sink::{Event, read_payload};
use super::{mutations, str_field};

pub fn decide_record(connection: &Connection, command: &Value, now: &str) -> Result<Plan, Refusal> {
    let field = |key: &str| str_field(command, key).unwrap_or_default();
    let (thread_id, run_id, item_id) = (field("threadId"), field("runId"), field("turnItemId"));
    let status = field("feedbackStatus");
    let existing = read_payload(
        connection,
        "orchestration_v2_projection_turn_items",
        "turn_item_id",
        item_id,
    )
    .map_err(|error| Refusal(error.to_string()))?
    .filter(|item| item["threadId"] == thread_id);
    if let Some(existing) = &existing
        && (existing["type"] != "feedback_request" || existing["runId"] != run_id)
    {
        return Err(Refusal(format!(
            "Turn item {item_id} is not a feedback report of run {run_id}."
        )));
    }
    // A decided card stays decided, so a late close cannot reopen or relabel it.
    if existing
        .as_ref()
        .is_some_and(|item| item["feedbackStatus"] != "pending" || status == "pending")
    {
        return Ok(Plan::default());
    }
    let run = mutations::runs(connection, thread_id)?
        .into_iter()
        .find(|run| run["id"] == run_id)
        .ok_or_else(|| Refusal(format!("Run {run_id} does not exist.")))?;
    // Only a new card must sit on the run's current root: a steering restart can replace it.
    if existing.is_none() && run["rootNodeId"] != field("nodeId") {
        return Err(Refusal(format!(
            "Node {} is not the root of run {run_id}.",
            field("nodeId")
        )));
    }
    let node_id = existing
        .as_ref()
        .map_or_else(|| json!(field("nodeId")), |item| item["nodeId"].clone());
    let pending = status == "pending";
    let provider_turn = match &existing {
        Some(item) => item["providerTurnId"].clone(),
        None => super::delegation::provider_turn_for_run(connection, thread_id, &run)
            .map_err(|refusal| Refusal(refusal.0))?
            .map_or(Value::Null, |turn| turn["id"].clone()),
    };
    let ordinal = match &existing {
        Some(item) => item["ordinal"].clone(),
        None => json!(next_turn_item_ordinal(connection, thread_id)?),
    };
    let mut item = Map::new();
    item.insert("id".into(), json!(item_id));
    item.insert("threadId".into(), json!(thread_id));
    item.insert("runId".into(), json!(run_id));
    item.insert("nodeId".into(), node_id.clone());
    item.insert(
        "providerThreadId".into(),
        existing.as_ref().map_or_else(
            || run["providerThreadId"].clone(),
            |e| e["providerThreadId"].clone(),
        ),
    );
    item.insert("providerTurnId".into(), provider_turn);
    item.insert("nativeItemRef".into(), Value::Null);
    item.insert("parentItemId".into(), Value::Null);
    item.insert("ordinal".into(), ordinal);
    item.insert(
        "status".into(),
        json!(match status {
            "pending" => "waiting",
            "sent" => "completed",
            _ => "cancelled",
        }),
    );
    item.insert("title".into(), json!("Feedback for the T3 team"));
    item.insert(
        "startedAt".into(),
        existing
            .as_ref()
            .map_or_else(|| json!(now), |e| e["startedAt"].clone()),
    );
    item.insert(
        "completedAt".into(),
        if pending { Value::Null } else { json!(now) },
    );
    item.insert("updatedAt".into(), json!(now));
    item.insert("type".into(), json!("feedback_request"));
    item.insert("preview".into(), command["preview"].clone());
    // An answered card keeps only what was sent, so its answer drops the unsent text.
    if let Some(conversation) = command.get("conversationTrace") {
        item.insert("conversationTrace".into(), conversation.clone());
    }
    item.insert("feedbackStatus".into(), json!(status));
    Ok(Plan {
        events: vec![
            Event::new(thread_id, "turn-item.updated", now, Value::Object(item))
                .run(Some(run_id))
                .node(node_id.as_str())
                .instance(str_field(&run, "providerInstanceId")),
        ],
        effects: Vec::new(),
    })
}
