//! `GuestShareDecider.ts`: the guest share commands on a thread's `guestShare`, the guest message
//! send that `message.dispatch` makes, and the files a share change leaves behind. The orchestrator
//! runs commands one at a time per thread, so checking state here is what makes a link redeem once
//! and a message send once.

use rusqlite::Connection;
use serde_json::{Value, json};

use super::engine::{Plan, Refusal};
use super::sink::{Effect, Event};
use super::str_field;
use crate::time::parse_iso;

pub const GUEST_PENDING_MESSAGE_LIMIT: usize = 3;
pub const GUEST_RESOLVED_MESSAGE_LIMIT: usize = 20;
pub const GUEST_PENDING_ATTACHMENT_BYTES_LIMIT: i64 = 20 * 1024 * 1024;

/// `GUEST_FAILURE`: refusals a guest may be told about.
pub const INACTIVE: &str = "This guest link is no longer active.";
pub const USED: &str = "This guest link was already used.";
pub const BUSY: &str = "Wait for the owner to answer your earlier messages.";
pub const FILES_BUSY: &str =
    "Wait for the owner to answer your earlier messages before you attach more files.";

/// The guest share commands this module decides.
pub const COMMANDS: &[&str] = &[
    "thread.guest-share.open",
    "thread.guest-share.redeem",
    "thread.guest-share.close",
    "thread.guest-message.submit",
    "thread.guest-message.dismiss",
];

fn is_null(value: &Value, key: &str) -> bool {
    value.get(key).is_none_or(Value::is_null)
}

fn is_expired(share: &Value, now: &str) -> bool {
    let expires = str_field(share, "expiresAt").and_then(parse_iso);
    let now = parse_iso(now).unwrap_or_default();
    // `Date.parse` of a bad date is NaN, and `now >= NaN` is false.
    expires.is_some_and(|expires| now >= expires)
}

fn messages(share: &Value) -> &[Value] {
    share["messages"].as_array().map_or(&[], Vec::as_slice)
}

fn is_pending(message: &Value) -> bool {
    str_field(message, "status") == Some("pending")
}

fn attachments(message: &Value) -> &[Value] {
    message["attachments"].as_array().map_or(&[], Vec::as_slice)
}

fn pending_attachments(share: &Value) -> Vec<&Value> {
    if share.is_null() {
        return Vec::new();
    }
    messages(share)
        .iter()
        .filter(|message| is_pending(message))
        .flat_map(attachments)
        .collect()
}

/// `releasedGuestAttachmentIds`: the files of waiting messages a share change dismissed or
/// dropped. A sent message keeps its files, which its thread message now holds.
pub fn released_attachment_ids(before: &Value, after: &Value) -> Vec<Value> {
    let same_share = !after.is_null() && after.get("id") == before.get("id") && !before.is_null();
    let kept: Vec<&Value> = if same_share {
        messages(after)
            .iter()
            .filter(|message| str_field(message, "status") != Some("dismissed"))
            .flat_map(attachments)
            .filter_map(|attachment| attachment.get("id"))
            .collect()
    } else {
        Vec::new()
    };
    pending_attachments(before)
        .into_iter()
        .filter_map(|attachment| attachment.get("id"))
        .filter(|id| !kept.contains(id))
        .cloned()
        .collect()
}

/// `trimResolved`: every pending message and only the newest resolved ones.
fn trim_resolved(list: Vec<Value>) -> Vec<Value> {
    let mut budget = GUEST_RESOLVED_MESSAGE_LIMIT;
    let mut kept = Vec::new();
    for message in list.into_iter().rev() {
        if !is_pending(&message) {
            if budget == 0 {
                continue;
            }
            budget -= 1;
        }
        kept.push(message);
    }
    kept.reverse();
    kept
}

fn resolve_message(share: &Value, guest_message_id: &str, status: &str) -> Result<Value, Refusal> {
    let found = messages(share)
        .iter()
        .find(|message| str_field(message, "id") == Some(guest_message_id));
    if !found.is_some_and(is_pending) {
        return Err(Refusal(format!(
            "Guest message {guest_message_id} is not pending."
        )));
    }
    let updated = messages(share)
        .iter()
        .map(|message| {
            let mut message = message.clone();
            if str_field(&message, "id") == Some(guest_message_id) {
                message["status"] = json!(status);
            }
            message
        })
        .collect();
    let mut next = share.clone();
    next["messages"] = Value::Array(trim_resolved(updated));
    Ok(next)
}

fn with_share(thread: &Value, share: Value, now: &str) -> Value {
    let mut next = thread.clone();
    next["guestShare"] = share;
    next["updatedAt"] = json!(now);
    next
}

/// `decideGuestShareCommand`; `None` when the thread is unchanged.
pub fn decide_command(
    thread: &Value,
    command: &Value,
    now: &str,
) -> Result<Option<Value>, Refusal> {
    let share = thread.get("guestShare").cloned().unwrap_or(Value::Null);
    let text = |key: &str| str_field(command, key).unwrap_or_default();
    let inactive_thread = !is_null(thread, "archivedAt") || !is_null(thread, "deletedAt");
    match text("type") {
        "thread.guest-share.open" => {
            if !is_null(thread, "archivedAt") {
                return Err(Refusal("Archived threads cannot be shared.".into()));
            }
            if !share.is_null() && messages(&share).iter().any(is_pending) {
                return Err(Refusal(
                    "Answer or dismiss waiting guest messages before replacing this link.".into(),
                ));
            }
            Ok(Some(with_share(
                thread,
                json!({
                    "id": text("shareId"),
                    "host": text("host"),
                    "createdAt": now,
                    "expiresAt": text("expiresAt"),
                    "guestName": null,
                    "messages": [],
                }),
                now,
            )))
        }
        "thread.guest-share.close" => {
            Ok((!share.is_null()).then(|| with_share(thread, Value::Null, now)))
        }
        "thread.guest-share.redeem" => {
            if inactive_thread
                || share.is_null()
                || share.get("id") != command.get("shareId")
                || is_expired(&share, now)
            {
                return Err(Refusal(INACTIVE.into()));
            }
            if !is_null(&share, "guestName") {
                return Err(Refusal(USED.into()));
            }
            let mut next = share.clone();
            next["guestName"] = json!(text("guestName"));
            Ok(Some(with_share(thread, next, now)))
        }
        "thread.guest-message.submit" => {
            if inactive_thread
                || share.is_null()
                || share.get("id") != command.get("shareId")
                || is_null(&share, "guestName")
                || is_expired(&share, now)
            {
                return Err(Refusal(INACTIVE.into()));
            }
            if messages(&share).iter().filter(|m| is_pending(m)).count()
                >= GUEST_PENDING_MESSAGE_LIMIT
            {
                return Err(Refusal(BUSY.into()));
            }
            let new_files = command["attachments"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let pending_bytes: i64 = pending_attachments(&share)
                .into_iter()
                .chain(new_files.iter())
                .map(|attachment| attachment["sizeBytes"].as_i64().unwrap_or(0))
                .sum();
            if !new_files.is_empty() && pending_bytes > GUEST_PENDING_ATTACHMENT_BYTES_LIMIT {
                return Err(Refusal(FILES_BUSY.into()));
            }
            let mut message = json!({
                "id": text("guestMessageId"),
                "text": text("text"),
                "status": "pending",
                "submittedAt": now,
            });
            if !new_files.is_empty() {
                message["attachments"] = Value::Array(new_files);
            }
            let mut list = messages(&share).to_vec();
            list.push(message);
            let mut next = share.clone();
            next["messages"] = Value::Array(trim_resolved(list));
            // A request needs the owner, so a settled thread comes back as a new message brings it.
            if str_field(thread, "settledOverride") == Some("settled") {
                let mut updated = thread.clone();
                updated["guestShare"] = next;
                updated["settledOverride"] = Value::Null;
                updated["settledAt"] = Value::Null;
                updated["unsettledAt"] = json!(now);
                updated["updatedAt"] = json!(now);
                return Ok(Some(updated));
            }
            Ok(Some(with_share(thread, next, now)))
        }
        "thread.guest-message.dismiss" => {
            if share.is_null() {
                return Err(Refusal("This thread has no guest link.".into()));
            }
            let next = resolve_message(&share, text("guestMessageId"), "dismissed")?;
            Ok(Some(with_share(thread, next, now)))
        }
        other => Err(Refusal(format!("{other} is not a guest share command."))),
    }
}

/// The `attachment.cleanup` effect for the files a share change released, if any.
pub fn release_effect(
    command_id: &str,
    thread_id: &str,
    before: &Value,
    after: &Value,
) -> Option<Effect> {
    let ids = released_attachment_ids(before, after);
    (!ids.is_empty()).then(|| Effect {
        id: format!("effect:{command_id}:guest-attachment.cleanup"),
        command_id: command_id.to_owned(),
        thread_id: thread_id.to_owned(),
        request: json!({"type": "attachment.cleanup", "attachmentIds": ids}),
    })
}

fn share_event(thread_id: &str, now: &str, thread: Value) -> Event {
    let thread = super::mutations::canonical_thread(thread);
    let instance = str_field(&thread, "providerInstanceId").map(str::to_owned);
    Event::new(thread_id, "thread.guest-share-updated", now, thread).instance(instance.as_deref())
}

/// `dispatchGuestShare`.
pub fn decide(
    connection: &Connection,
    command_id: &str,
    thread_id: &str,
    command: &Value,
    now: &str,
) -> Result<Plan, Refusal> {
    let thread = super::mutations::load_thread(connection, thread_id)?;
    if !is_null(&thread, "deletedAt") {
        return Err(Refusal(format!("Thread {thread_id} is deleted.")));
    }
    let Some(updated) = decide_command(&thread, command, now)? else {
        return Ok(Plan::default());
    };
    let effects = release_effect(
        command_id,
        thread_id,
        &thread["guestShare"],
        &updated["guestShare"],
    )
    .into_iter()
    .collect();
    Ok(Plan {
        events: vec![share_event(thread_id, now, updated)],
        effects,
    })
}

/// `decideGuestMessageSend`: the thread with the message marked sent, the text the agent
/// receives, and the attribution clients show.
pub fn decide_send(
    thread: &Value,
    guest_message_id: &str,
    now: &str,
) -> Result<(Value, String, Value), Refusal> {
    let share = thread.get("guestShare").cloned().unwrap_or(Value::Null);
    if share.is_null() {
        return Err(Refusal("This thread has no guest link.".into()));
    }
    let message = messages(&share)
        .iter()
        .find(|message| str_field(message, "id") == Some(guest_message_id));
    let name = str_field(&share, "guestName").unwrap_or("Guest").to_owned();
    let guest_text = message
        .and_then(|message| str_field(message, "text"))
        .unwrap_or_default()
        .to_owned();
    let next = resolve_message(&share, guest_message_id, "sent")?;
    let updated = with_share(thread, next, now);
    let text = format!("Message from guest {name}, sent by the owner:\n\n{guest_text}");
    let guest = json!({
        "guestMessageId": guest_message_id,
        "name": name,
        "text": guest_text,
        "shareId": share["id"],
    });
    Ok((updated, text, guest))
}

/// The `thread.guest-share-updated` event `message.dispatch` emits first for a guest send.
pub fn send_event(thread_id: &str, now: &str, thread: Value) -> Event {
    share_event(thread_id, now, thread)
}

/// `guestShareAfterCancelledSend`: a cancelled queued guest send shows as dismissed. `None` when
/// the share changed since the send or the message is not marked sent.
pub fn after_cancelled_send(thread: &Value, guest: &Value, now: &str) -> Option<Value> {
    let share = thread.get("guestShare")?;
    if share.is_null() || share.get("id") != guest.get("shareId") {
        return None;
    }
    let id = guest.get("guestMessageId")?;
    let message = messages(share).iter().find(|m| m.get("id") == Some(id))?;
    if str_field(message, "status") != Some("sent") {
        return None;
    }
    let mut next = share.clone();
    next["messages"] = Value::Array(
        messages(share)
            .iter()
            .map(|m| {
                let mut m = m.clone();
                if m.get("id") == Some(id) {
                    m["status"] = json!("dismissed");
                }
                m
            })
            .collect(),
    );
    Some(with_share(thread, next, now))
}

/// The `thread.guest-share-updated` event for [`after_cancelled_send`].
pub fn cancelled_send_event(thread_id: &str, now: &str, thread: Value) -> Event {
    share_event(thread_id, now, thread)
}

/// `ProjectionStore.findGuestShareThreadId`: the thread whose current share has this id.
pub fn find_share_thread_id(
    connection: &Connection,
    share_id: &str,
) -> rusqlite::Result<Option<String>> {
    use rusqlite::OptionalExtension;
    connection
        .query_row(
            "SELECT thread_id FROM orchestration_v2_projection_threads
             WHERE json_extract(payload_json, '$.guestShare.id') = ?1
             LIMIT 1",
            [share_id],
            |row| row.get(0),
        )
        .optional()
}

/// `withoutGuestAttribution`: a client cannot claim guest attribution.
pub fn without_guest_attribution(context: &mut Value) {
    if let Some(object) = context.as_object_mut() {
        object.remove("guest");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn share(messages: Value) -> Value {
        json!({"id": "s1", "host": "h", "createdAt": "x", "expiresAt": "2999-01-01T00:00:00.000Z",
               "guestName": "Ana", "messages": messages})
    }

    #[test]
    fn released_files_are_those_of_dropped_or_dismissed_waiting_messages() {
        let before = share(json!([
            {"id": "a", "status": "pending", "attachments": [{"id": "f1"}]},
            {"id": "b", "status": "pending", "attachments": [{"id": "f2"}]},
            {"id": "c", "status": "sent", "attachments": [{"id": "f3"}]},
        ]));
        let after = share(json!([
            {"id": "a", "status": "dismissed", "attachments": [{"id": "f1"}]},
            {"id": "b", "status": "sent", "attachments": [{"id": "f2"}]},
            {"id": "c", "status": "sent", "attachments": [{"id": "f3"}]},
        ]));
        assert_eq!(released_attachment_ids(&before, &after), vec![json!("f1")]);
        assert_eq!(
            released_attachment_ids(&before, &Value::Null),
            vec![json!("f1"), json!("f2")]
        );
    }

    #[test]
    fn trimming_keeps_pending_messages_and_the_newest_resolved_ones() {
        let mut list: Vec<Value> = (0..25)
            .map(|i| json!({"id": i, "status": "sent"}))
            .collect();
        list.insert(0, json!({"id": "p", "status": "pending"}));
        let kept = trim_resolved(list);
        assert_eq!(kept.len(), 21);
        assert_eq!(kept[0]["id"], json!("p"));
        assert_eq!(kept[1]["id"], json!(5));
    }
}
