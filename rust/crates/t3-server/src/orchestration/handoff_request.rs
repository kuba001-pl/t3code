//! `handoff_request.record` (`dispatchHandoffRequestRecord`): the card in a thread where its agent
//! asked the user to move the thread to a linked environment. Internal, so no client can mark a
//! move accepted without the move starting.

use rusqlite::Connection;
use serde_json::{Map, Value, json};

use super::commands::next_turn_item_ordinal;
use super::engine::{Plan, Refusal};
use super::sink::{Event, read_payload};
use super::{mutations, str_field};

fn sql(error: rusqlite::Error) -> Refusal {
    Refusal(error.to_string())
}

pub fn decide_record(connection: &Connection, command: &Value, now: &str) -> Result<Plan, Refusal> {
    let field = |key: &str| str_field(command, key).unwrap_or_default();
    let (thread_id, run_id, item_id) = (field("threadId"), field("runId"), field("turnItemId"));
    let status = field("handoffStatus");
    let existing = read_payload(
        connection,
        "orchestration_v2_projection_turn_items",
        "turn_item_id",
        item_id,
    )
    .map_err(sql)?
    .filter(|item| item["threadId"] == thread_id);
    if let Some(existing) = &existing
        && (existing["type"] != "handoff_request" || existing["runId"] != run_id)
    {
        return Err(Refusal(format!(
            "Turn item {item_id} is not a move request of run {run_id}."
        )));
    }
    // An answered card stays answered, so a late close cannot reopen or relabel it.
    if let Some(existing) = &existing
        && existing["handoffStatus"] != "pending"
    {
        if status == "declined" {
            return Err(Refusal(
                "This request to move the thread was already answered.".into(),
            ));
        }
        return Ok(Plan::default());
    }
    if existing.is_some() && status == "pending" {
        return Ok(Plan::default());
    }
    let run = mutations::runs(connection, thread_id)
        .map_err(|error| Refusal(error.to_string()))?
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
            "accepted" => "completed",
            _ => "cancelled",
        }),
    );
    item.insert("title".into(), json!("Move this thread"));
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
    item.insert("type".into(), json!("handoff_request"));
    for key in ["environmentId", "label", "projectId", "continuationPrompt"] {
        if let Some(value) = command.get(key).filter(|v| v.is_string()) {
            item.insert(key.into(), value.clone());
        }
    }
    item.insert("handoffStatus".into(), json!(status));
    for key in ["acceptedEnvironmentId", "acceptedLabel"] {
        if let Some(value) = command.get(key).filter(|v| v.is_string()) {
            item.insert(key.into(), value.clone());
        }
    }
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

/// `requestCards`: every move request made in the thread.
pub fn cards(connection: &Connection, thread_id: &str) -> rusqlite::Result<Vec<Value>> {
    let mut statement = connection.prepare(
        "SELECT payload_json FROM orchestration_v2_projection_turn_items
         WHERE thread_id = ?1 AND type = 'handoff_request'
         ORDER BY ordinal, turn_item_id",
    )?;
    let rows = statement.query_map([thread_id], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for text in rows {
        let item = super::parse_payload(&text?)?;
        if !item["runId"].is_null() && !item["nodeId"].is_null() {
            out.push(item);
        }
    }
    Ok(out)
}

/// The requests still open, which a newer one replaces.
pub fn pending_requests(connection: &Connection, thread_id: &str) -> rusqlite::Result<Vec<Value>> {
    let mut open = cards(connection, thread_id)?;
    open.retain(|item| item["handoffStatus"] == "pending");
    Ok(open)
}
