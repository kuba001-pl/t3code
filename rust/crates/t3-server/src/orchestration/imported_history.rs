//! `importedHistory.ts`: the run-less events for a conversation that happened before its thread
//! ran here. A thread marked `v1_import` hands them to its first run as context.

use serde_json::{Value, json};

use super::sink::Event;

pub struct Message<'a> {
    /// `user`, `assistant` or `reasoning`.
    pub role: &'a str,
    pub text: &'a str,
    pub at: &'a str,
}

pub fn event(id: String, thread_id: &str, kind: &'static str, at: &str, payload: Value) -> Event {
    let mut event = Event::new(thread_id, kind, at, payload);
    event.id = id;
    event
}

pub fn history_item(id: &str, thread_id: &str, ordinal: usize, at: &str) -> Value {
    json!({
        "id": id,
        "threadId": thread_id,
        "runId": null,
        "nodeId": null,
        "providerThreadId": null,
        "providerTurnId": null,
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": ordinal,
        "status": "completed",
        "title": null,
        "startedAt": at,
        "completedAt": at,
        "updatedAt": at,
    })
}

/// `importedMessageEvents`. `prefix` names the importer, so two importers' ids never collide.
pub fn message_events(
    prefix: &str,
    thread_id: &str,
    index: usize,
    message: &Message<'_>,
) -> Vec<Event> {
    let at = message.at;
    let suffix = format!("{index:06}");
    let message_id = format!("{thread_id}:{suffix}");
    let item_id = format!("{prefix}:turn-item:{thread_id}:{suffix}");
    let mut item = history_item(&item_id, thread_id, index + 1, at);
    let user = message.role == "user";
    if message.role == "reasoning" {
        item["type"] = json!("reasoning");
        item["text"] = json!(message.text);
        item["streaming"] = json!(false);
        return vec![event(item_id, thread_id, "turn-item.updated", at, item)];
    }
    if user {
        item["createdBy"] = json!("user");
        item["creationSource"] = json!("server");
        item["type"] = json!("user_message");
        item["messageId"] = json!(message_id);
        item["inputIntent"] = json!("turn_start");
        item["text"] = json!(message.text);
        item["attachments"] = json!([]);
    } else {
        item["type"] = json!("assistant_message");
        item["messageId"] = json!(message_id);
        item["text"] = json!(message.text);
        item["streaming"] = json!(false);
    }
    let row = json!({
        "createdBy": if user { "user" } else { "agent" },
        "creationSource": "server",
        "id": message_id,
        "threadId": thread_id,
        "runId": null,
        "nodeId": null,
        "role": message.role,
        "text": message.text,
        "attachments": [],
        "streaming": false,
        "createdAt": at,
        "updatedAt": at,
    });
    let row_id = format!("{prefix}:message:{thread_id}:{suffix}");
    vec![
        event(row_id, thread_id, "message.updated", at, row),
        event(item_id, thread_id, "turn-item.updated", at, item),
    ]
}
