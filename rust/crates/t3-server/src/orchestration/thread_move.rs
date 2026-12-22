//! `thread.handoff.update` and `thread.link-origin.adopt` (`Orchestrator.ts`): a thread's move to a
//! linked environment, step by step, and the fence a moved-in thread arrives with. Only
//! `peer::handoff` sends them.

use rusqlite::Connection;
use serde_json::{Value, json};

use super::engine::{Plan, Refusal};
use super::sink::{Event, read_payload};
use super::{mutations, str_field};

fn refuse<T>(message: impl Into<String>) -> Result<T, Refusal> {
    Err(Refusal(message.into()))
}

/// `refuseMovedThread`: a thread that moves, or moved, takes no more turns here.
pub fn refuse_moved(thread: &Value) -> Result<(), Refusal> {
    let label = str_field(&thread["handoff"], "label").unwrap_or_default();
    match str_field(&thread["handoff"], "state") {
        Some("departed") => refuse(format!("This thread moved to {label}. Continue it there.")),
        Some("departing") => refuse(format!("This thread is moving to {label}.")),
        _ => Ok(()),
    }
}

/// Whether `message` is [`refuse_moved`]'s, which Node raises as an error of its own.
pub fn is_moved_refusal(message: &str) -> bool {
    let moved =
        message.starts_with("This thread moved to ") && message.ends_with(". Continue it there.");
    moved || message.starts_with("This thread is moving to ")
}

/// Whether the thread waits to move, moves or moved, so its queue starts nothing here.
pub fn holds_queue(thread: &Value) -> bool {
    str_field(&thread["handoff"], "state").is_some_and(|state| state != "failed")
}

fn live_thread(connection: &Connection, thread_id: &str) -> Result<Value, Refusal> {
    let thread = mutations::load_thread(connection, thread_id)?;
    if !thread["deletedAt"].is_null() {
        return refuse(format!("Thread {thread_id} is deleted."));
    }
    Ok(thread)
}

fn thread_updated(thread_id: &str, now: &str, mut thread: Value) -> Event {
    thread["updatedAt"] = json!(now);
    let instance = str_field(&thread, "providerInstanceId").map(str::to_owned);
    Event::new(
        thread_id,
        "thread.metadata-updated",
        now,
        mutations::canonical_thread(thread),
    )
    .instance(instance.as_deref())
}

/// The request card's update, on the run that asked.
fn card_updated(thread_id: &str, now: &str, run: &Value, card: Value) -> Event {
    let node = str_field(&card, "nodeId").map(str::to_owned);
    Event::new(thread_id, "turn-item.updated", now, card)
        .run(str_field(run, "id"))
        .node(node.as_deref())
        .instance(str_field(run, "providerInstanceId"))
}

pub fn decide_adopt(connection: &Connection, thread_id: &str, now: &str) -> Result<Plan, Refusal> {
    let mut thread = live_thread(connection, thread_id)?;
    if !thread["linkOrigin"].is_object() || thread["linkOrigin"]["adopted"] == true {
        return Ok(Plan::default());
    }
    thread["linkOrigin"]["adopted"] = json!(true);
    Ok(Plan {
        events: vec![thread_updated(thread_id, now, thread)],
        effects: Vec::new(),
    })
}

pub fn decide_update(
    connection: &Connection,
    command: &Value,
    thread_id: &str,
    now: &str,
) -> Result<Plan, Refusal> {
    let mut thread = live_thread(connection, thread_id)?;
    let current = str_field(&thread["handoff"], "state");
    let expected = str_field(command, "expected");
    if current != expected {
        return refuse(match current {
            None => "This thread is not being moved.".to_owned(),
            Some(current) => format!(
                "This thread's move is {current}, not {}.",
                expected.unwrap_or("absent")
            ),
        });
    }
    let handoff = &command["handoff"];
    let next = str_field(handoff, "state");
    let runs = mutations::runs(connection, thread_id)?;
    if next == Some("departing")
        && runs
            .iter()
            .any(|run| mutations::is_active_run(run) || run["status"] == "queued")
    {
        return refuse("A thread moves only while no turn runs or waits on it.");
    }
    let run_of = |card: &Value| runs.iter().find(|run| run["id"] == card["runId"]);
    let mut events = Vec::new();
    if let Some(request_id) = str_field(command, "acceptRequestId") {
        if !matches!(next, Some("pending" | "departing")) {
            return refuse("A move request can only be accepted when starting a move.");
        }
        let request = read_payload(
            connection,
            "orchestration_v2_projection_turn_items",
            "turn_item_id",
            request_id,
        )
        .map_err(|error| Refusal(error.to_string()))?
        .filter(|item| {
            item["threadId"] == thread_id
                && item["type"] == "handoff_request"
                && item["handoffStatus"] == "pending"
        });
        let Some(mut request) = request else {
            return refuse("This request to move the thread was already answered.");
        };
        let Some(run) = run_of(&request) else {
            return refuse("The move request's run no longer exists.");
        };
        request["handoffStatus"] = json!("accepted");
        request["status"] = json!("completed");
        request["completedAt"] = json!(now);
        request["updatedAt"] = json!(now);
        request["acceptedEnvironmentId"] = handoff["environmentId"].clone();
        request["acceptedLabel"] = handoff["label"].clone();
        request["acceptedHandoffId"] = handoff["handoffId"].clone();
        events.push(card_updated(thread_id, now, run, request));
    }
    // The agent that asked reads its card, not the thread's move.
    if next == Some("failed") {
        let cards = super::handoff_request::cards(connection, thread_id)
            .map_err(|error| Refusal(error.to_string()))?;
        for mut card in cards {
            if card["handoffStatus"] != "accepted"
                || card["acceptedHandoffId"] != handoff["handoffId"]
                || card.get("failure").is_some()
            {
                continue;
            }
            let Some(run) = run_of(&card) else { continue };
            card["failure"] = handoff["lastError"].clone();
            card["updatedAt"] = json!(now);
            events.push(card_updated(thread_id, now, run, card));
        }
    }
    if let Some(fields) = thread.as_object_mut() {
        fields.shift_remove("handoff");
    }
    if handoff.is_object() {
        thread["handoff"] = handoff.clone();
    }
    events.push(thread_updated(thread_id, now, thread));
    Ok(Plan {
        events,
        effects: Vec::new(),
    })
}
