//! `secret_request.record` (`dispatchSecretRequestRecord`): the card where the user answers an
//! agent's `request_secret`. Internal, so only that tool and the card's answer open or settle one.

use rusqlite::Connection;
use serde_json::{Map, Value, json};

use super::commands::next_turn_item_ordinal;
use super::engine::{Plan, Refusal};
use super::sink::{Event, read_payload};
use super::{mutations, str_field};

pub fn decide_record(connection: &Connection, command: &Value, now: &str) -> Result<Plan, Refusal> {
    let field = |key: &str| str_field(command, key).unwrap_or_default();
    let (thread_id, run_id, item_id) = (field("threadId"), field("runId"), field("turnItemId"));
    let status = field("secretStatus");
    let run = mutations::runs(connection, thread_id)?
        .into_iter()
        .find(|run| run["id"] == run_id)
        .ok_or_else(|| Refusal(format!("Run {run_id} was not found.")))?;
    let existing = read_payload(
        connection,
        "orchestration_v2_projection_turn_items",
        "turn_item_id",
        item_id,
    )
    .map_err(|error| Refusal(error.to_string()))?
    .filter(|item| item["threadId"] == thread_id);
    // Only a new card needs its run's current root. A steer restarts the run under a new root,
    // and the card asked before it must still close.
    if existing.is_none() && run["rootNodeId"] != field("nodeId") {
        return Err(Refusal(format!(
            "Node {} is not the root of run {run_id}.",
            field("nodeId")
        )));
    }
    if let Some(existing) = &existing {
        if existing["type"] != "secret_request" {
            return Err(Refusal(format!(
                "Turn item {item_id} is not a secret request."
            )));
        }
        if existing["runId"] != run_id {
            return Err(Refusal(format!(
                "Secret request {item_id} belongs to another run."
            )));
        }
    }
    let node_id = existing
        .as_ref()
        .map_or_else(|| json!(field("nodeId")), |item| item["nodeId"].clone());
    let unchanged = existing
        .as_ref()
        .is_some_and(|item| item["secretStatus"] != "pending" || status == "pending");
    let instance = str_field(&run, "providerInstanceId");
    let mut events = Vec::new();
    let item = match existing {
        Some(existing) if unchanged => existing,
        existing => {
            let pending = status == "pending";
            let (provider_thread, provider_turn) = match &existing {
                Some(item) => (
                    item["providerThreadId"].clone(),
                    item["providerTurnId"].clone(),
                ),
                None => (
                    run["providerThreadId"].clone(),
                    super::delegation::provider_turn_for_run(connection, thread_id, &run)
                        .map_err(|refusal| Refusal(refusal.0))?
                        .map_or(Value::Null, |turn| turn["id"].clone()),
                ),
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
            item.insert("providerThreadId".into(), provider_thread);
            item.insert("providerTurnId".into(), provider_turn);
            item.insert("nativeItemRef".into(), Value::Null);
            item.insert("parentItemId".into(), Value::Null);
            item.insert("ordinal".into(), ordinal);
            item.insert(
                "status".into(),
                json!(match status {
                    "pending" => "waiting",
                    "saved" => "completed",
                    _ => "cancelled",
                }),
            );
            item.insert("title".into(), command["label"].clone());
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
            item.insert("type".into(), json!("secret_request"));
            item.insert("label".into(), command["label"].clone());
            item.insert("reason".into(), command["reason"].clone());
            for key in ["url", "placeholder", "delivery", "fields"] {
                if let Some(value) = command.get(key).filter(|v| !v.is_null()) {
                    item.insert(key.into(), value.clone());
                }
            }
            item.insert("secretStatus".into(), json!(status));
            // A saved secret wakes a snoozed thread.
            if status == "saved" {
                let thread = mutations::load_thread(connection, thread_id)?;
                if thread.get("snoozedUntil").is_some_and(|s| !s.is_null()) {
                    let mut awake = thread;
                    awake["snoozedUntil"] = Value::Null;
                    awake["snoozedAt"] = Value::Null;
                    awake["updatedAt"] = json!(now);
                    let thread_instance =
                        str_field(&awake, "providerInstanceId").map(str::to_owned);
                    events.push(
                        Event::new(thread_id, "thread.unsnoozed", now, awake)
                            .instance(thread_instance.as_deref()),
                    );
                }
            }
            Value::Object(item)
        }
    };
    events.push(
        Event::new(thread_id, "turn-item.updated", now, item)
            .run(Some(run_id))
            .node(node_id.as_str())
            .instance(instance),
    );
    Ok(Plan {
        events,
        effects: Vec::new(),
    })
}

/// `dismissPendingSecretRequests`: a steer or Stop closes the run's open cards at once, so the
/// waiting `request_secret` call ends now rather than when the run does.
pub fn dismiss_pending(
    connection: &Connection,
    thread_id: &str,
    run: &Value,
    now: &str,
) -> Result<Vec<Event>, Refusal> {
    let run_id = str_field(run, "id").unwrap_or_default();
    let instance = str_field(run, "providerInstanceId");
    let mut statement = connection
        .prepare(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE thread_id = ?1 AND run_id = ?2 AND type = 'secret_request'
               AND status = 'waiting'
             ORDER BY ordinal, turn_item_id",
        )
        .map_err(|error| Refusal(error.to_string()))?;
    let rows = statement
        .query_map([thread_id, run_id], |row| row.get::<_, String>(0))
        .map_err(|error| Refusal(error.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| Refusal(error.to_string()))?;
    let mut events = Vec::new();
    for text in rows {
        let mut item: Value =
            serde_json::from_str(&text).map_err(|error| Refusal(error.to_string()))?;
        if item["secretStatus"] != "pending" {
            continue;
        }
        item["status"] = json!("cancelled");
        item["secretStatus"] = json!("cancelled");
        item["completedAt"] = json!(now);
        item["updatedAt"] = json!(now);
        let node = str_field(&item, "nodeId").map(str::to_owned);
        events.push(
            Event::new(thread_id, "turn-item.updated", now, item)
                .run(Some(run_id))
                .node(node.as_deref())
                .instance(instance),
        );
    }
    Ok(events)
}
