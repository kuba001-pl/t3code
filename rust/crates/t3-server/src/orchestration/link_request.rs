//! `link_request.record` (`dispatchLinkRequestRecord`): the card for a link an agent asked the
//! user to make. Internal, so only the link requests open or settle one; the pairing code goes
//! straight to the link and never through orchestration.

use rusqlite::Connection;
use serde_json::{Map, Value, json};
use t3_protocol::commands::MessageDispatch;

use super::commands::{decide_message_dispatch, next_turn_item_ordinal};
use super::engine::{Plan, Refusal};
use super::sink::{Event, read_payload};
use super::{mutations, str_field};

fn sql(error: rusqlite::Error) -> Refusal {
    Refusal(error.to_string())
}

fn is_active(run: &Value) -> bool {
    matches!(
        str_field(run, "status"),
        Some("preparing" | "starting" | "running" | "waiting")
    )
}

/// The command's own fields a card keeps.
const CARD_FIELDS: [&str; 11] = [
    "url",
    "label",
    "reason",
    "environmentId",
    "hint",
    "requestedAccess",
    "linkStatus",
    "linkedEnvironmentId",
    "linkedLabel",
    "linkedAccess",
    "failure",
];

pub fn decide_record(
    connection: &Connection,
    command: &Value,
    now: &str,
    live: &crate::provider::LiveSessions,
    settings: &Map<String, Value>,
) -> Result<Plan, Refusal> {
    let field = |key: &str| str_field(command, key).unwrap_or_default();
    let (thread_id, run_id, item_id) = (field("threadId"), field("runId"), field("turnItemId"));
    let status = field("linkStatus");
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
    .map_err(sql)?
    .filter(|item| item["threadId"] == thread_id);
    match &existing {
        Some(item) if item["type"] != "link_request" => {
            return Err(Refusal(format!(
                "Turn item {item_id} is not a link request."
            )));
        }
        Some(item) if item["runId"] != run_id => {
            return Err(Refusal(format!(
                "Link request {item_id} belongs to another run."
            )));
        }
        Some(_) => {}
        // Only a new card needs its run's current root and a live run. An answer may land long
        // after a steer restarted the run or the run ended, and the link it reports is made.
        None if run["rootNodeId"] != field("nodeId") => {
            return Err(Refusal(format!(
                "Node {} is not the root of run {run_id}.",
                field("nodeId")
            )));
        }
        None if !is_active(&run) || super::steer::stop_reached(connection, thread_id, run_id)? => {
            return Err(Refusal(format!("Run {run_id} is not active.")));
        }
        None => {}
    }
    let instance = str_field(&run, "providerInstanceId");
    let thread = mutations::load_thread(connection, thread_id)?;
    let updated = |item: Value| {
        let node = str_field(&item, "nodeId").map(str::to_owned);
        let run = str_field(&item, "runId").map(str::to_owned);
        Event::new(thread_id, "turn-item.updated", now, item)
            .run(run.as_deref())
            .node(node.as_deref())
    };
    // A request is answered once, and a retry finds its card as it was asked: either one records
    // the card unchanged.
    if let Some(item) = &existing
        && (item["linkStatus"] != "pending" || status == "pending")
    {
        return Ok(Plan {
            events: vec![updated(item.clone()).instance(instance)],
            effects: Vec::new(),
        });
    }
    let kept = |key: &str| existing.as_ref().map(|item| item[key].clone());
    let provider_turn = match kept("providerTurnId") {
        Some(turn) => turn,
        None => super::delegation::provider_turn_for_run(connection, thread_id, &run)
            .map_err(|refusal| Refusal(refusal.0))?
            .map_or(Value::Null, |turn| turn["id"].clone()),
    };
    let ordinal = match kept("ordinal") {
        Some(ordinal) => ordinal,
        None => json!(next_turn_item_ordinal(connection, thread_id)?),
    };
    let mut item = Map::new();
    item.insert("id".into(), json!(item_id));
    item.insert("threadId".into(), json!(thread_id));
    item.insert("runId".into(), json!(run_id));
    // An update keeps where the card was asked, even after a restart.
    item.insert(
        "nodeId".into(),
        kept("nodeId").unwrap_or_else(|| json!(field("nodeId"))),
    );
    item.insert(
        "providerThreadId".into(),
        kept("providerThreadId").unwrap_or_else(|| run["providerThreadId"].clone()),
    );
    item.insert("providerTurnId".into(), provider_turn);
    item.insert("nativeItemRef".into(), Value::Null);
    item.insert("parentItemId".into(), Value::Null);
    item.insert("ordinal".into(), ordinal.clone());
    item.insert(
        "status".into(),
        json!(match status {
            "pending" => "waiting",
            "linked" => "completed",
            "failed" => "failed",
            _ => "cancelled",
        }),
    );
    item.insert(
        "title".into(),
        json!(
            str_field(command, "label")
                .or(str_field(command, "url"))
                .unwrap_or("Link an environment")
        ),
    );
    item.insert(
        "startedAt".into(),
        kept("startedAt").unwrap_or_else(|| json!(now)),
    );
    item.insert(
        "completedAt".into(),
        if status == "pending" {
            Value::Null
        } else {
            json!(now)
        },
    );
    item.insert("updatedAt".into(), json!(now));
    item.insert("type".into(), json!("link_request"));
    for key in CARD_FIELDS {
        if let Some(value) = command.get(key).filter(|value| !value.is_null()) {
            item.insert(key.into(), value.clone());
        }
    }
    let mut plan = Plan::default();
    if status == "linked" && thread.get("snoozedUntil").is_some_and(|s| !s.is_null()) {
        let mut awake = thread.clone();
        awake["snoozedUntil"] = Value::Null;
        awake["snoozedAt"] = Value::Null;
        awake["updatedAt"] = json!(now);
        plan.events.push(
            Event::new(thread_id, "thread.unsnoozed", now, awake)
                .instance(str_field(&thread, "providerInstanceId")),
        );
    }
    plan.events
        .push(updated(Value::Object(item)).instance(instance));
    // The link answers the older cards that asked for the same machine and access. They end
    // without waking anyone: the agent hears this link. A card still being answered stays open
    // for its own answer to end.
    if status == "linked" {
        let answering = command["answeringTurnItemIds"].as_array();
        for card in pending(connection, thread_id)? {
            let older = card["ordinal"].as_i64() < ordinal.as_i64();
            if older
                && card["id"] != item_id
                && !answering.is_some_and(|ids| ids.contains(&card["id"]))
                && asked_for_linked_machine(&card, command)
            {
                plan.events.push(updated(cancelled(card, now)));
            }
        }
    }
    // The agent asked without waiting, so the answer reaches it as a notification. Only the
    // answer that closes the card wakes it, and never a closed thread.
    let open = |key: &str| thread.get(key).is_none_or(Value::is_null);
    if let Some(wake) = command.get("wake").filter(|wake| wake.is_object())
        && open("archivedAt")
        && open("deletedAt")
    {
        let mut notification = wake["notification"].clone();
        notification["sourceRunId"] = json!(run_id);
        let message: MessageDispatch = serde_json::from_value(json!({
            "type": "message.dispatch",
            "commandId": command["commandId"],
            "threadId": thread_id,
            "messageId": wake["messageId"],
            "text": wake["text"],
            "notification": notification,
            "attachments": [],
            "dispatchMode": {"type": "queue_after_active"},
            "createdBy": "agent",
            "creationSource": "server",
        }))
        .map_err(|error| Refusal(error.to_string()))?;
        let queued = decide_message_dispatch(connection, &message, live, settings)?;
        plan.append_over(queued, &thread);
    }
    Ok(plan)
}

fn cancelled(mut card: Value, now: &str) -> Value {
    card["status"] = json!("cancelled");
    card["linkStatus"] = json!("cancelled");
    card["completedAt"] = json!(now);
    card["updatedAt"] = json!(now);
    card
}

fn asked_for_linked_machine(card: &Value, linked: &Value) -> bool {
    if card.get("requestedAccess") != linked.get("requestedAccess") {
        return false;
    }
    if let Some(environment) = str_field(card, "environmentId") {
        return str_field(linked, "linkedEnvironmentId") == Some(environment);
    }
    if let Some(url) = str_field(card, "url") {
        return str_field(linked, "url") == Some(url);
    }
    let normalize = |value: &Value, key: &str| {
        str_field(value, key)
            .unwrap_or_default()
            .trim()
            .to_lowercase()
    };
    let hint = normalize(card, "hint");
    !hint.is_empty()
        && hint == normalize(linked, "hint")
        && hint == normalize(linked, "linkedLabel")
}

/// The thread's link cards still waiting for the user, oldest first.
fn pending(connection: &Connection, thread_id: &str) -> Result<Vec<Value>, Refusal> {
    let mut statement = connection
        .prepare(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE thread_id = ?1 AND type = 'link_request' AND status = 'waiting'
             ORDER BY ordinal, turn_item_id",
        )
        .map_err(sql)?;
    let rows = statement
        .query_map([thread_id], |row| row.get::<_, String>(0))
        .map_err(sql)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql)?;
    let mut cards = Vec::new();
    for text in rows {
        let card = super::parse_payload(&text).map_err(sql)?;
        if card["linkStatus"] == "pending" {
            cards.push(card);
        }
    }
    Ok(cards)
}

/// `closePendingLinkRequests`: stopping, settling or archiving a thread means the user is done
/// with its open cards. Their agent stopped waiting long ago, so nobody is woken.
pub fn close_pending(
    connection: &Connection,
    thread_id: &str,
    now: &str,
) -> Result<Vec<Event>, Refusal> {
    Ok(pending(connection, thread_id)?
        .into_iter()
        .map(|card| {
            let node = str_field(&card, "nodeId").map(str::to_owned);
            let run = str_field(&card, "runId").map(str::to_owned);
            Event::new(thread_id, "turn-item.updated", now, cancelled(card, now))
                .run(run.as_deref())
                .node(node.as_deref())
        })
        .collect())
}
