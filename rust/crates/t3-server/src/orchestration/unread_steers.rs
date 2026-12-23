//! `requeueUnreadSteers`: a steer still pending after its run ended was never read. It runs next,
//! in its place among waiting messages; one that Stop reached says so instead.

use rusqlite::Connection;
use serde_json::{Value, json};

use super::commands::{active_or_capturing_run, run_interrupted};
use super::engine::Refusal;
use super::sink::{Event, read_payload};
use super::{ids, str_field};

/// Threads whose last process ended before a steer was read.
pub fn threads(connection: &Connection) -> rusqlite::Result<Vec<String>> {
    connection
        .prepare(
            "SELECT DISTINCT item.thread_id FROM orchestration_v2_projection_turn_items AS item
             JOIN orchestration_v2_projection_runs AS run ON run.run_id = item.run_id
             WHERE item.type = 'user_message' AND item.status = 'pending'
               AND run.status IN ('completed', 'interrupted', 'failed', 'cancelled')
               AND json_extract(item.payload_json, '$.inputIntent')
                 IN ('steer', 'promoted_queued_to_steer')",
        )?
        .query_map([], |row| row.get(0))?
        .collect()
}

/// What to write for steers Stop reached, and the sends for the others, in queue order.
pub fn decide(
    connection: &Connection,
    thread_id: &str,
) -> Result<(Vec<Event>, Vec<Value>), Refusal> {
    let sql = |error: rusqlite::Error| Refusal(error.to_string());
    let unread: Vec<Value> = connection
        .prepare(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE thread_id = ?1 AND type = 'user_message' AND status = 'pending'
             ORDER BY ordinal",
        )
        .map_err(sql)?
        .query_map([thread_id], |row| row.get::<_, String>(0))
        .map_err(sql)?
        .filter_map(|text| serde_json::from_str::<Value>(&text.ok()?).ok())
        .filter(|item| {
            matches!(
                str_field(item, "inputIntent"),
                Some("steer" | "promoted_queued_to_steer")
            )
        })
        .collect();
    if unread.is_empty() || active_or_capturing_run(connection, thread_id)?.is_some() {
        return Ok((Vec::new(), Vec::new()));
    }
    let runs = super::mutations::runs(connection, thread_id)?;
    let ordinal = |run: &Value| run["ordinal"].as_i64().unwrap_or_default();
    let now = crate::time::now_iso();
    let mut events = Vec::new();
    let mut placed = Vec::new();
    for item in unread {
        let run_id = str_field(&item, "runId").unwrap_or_default();
        let message_id = str_field(&item, "messageId").unwrap_or_default();
        let Some(run) = runs.iter().find(|run| str_field(run, "id") == Some(run_id)) else {
            continue;
        };
        let Some(message) = read_payload(
            connection,
            "orchestration_v2_projection_messages",
            "message_id",
            message_id,
        )
        .map_err(sql)?
        .filter(|message| str_field(message, "runId") == Some(run_id)) else {
            continue;
        };
        if run_interrupted(connection, thread_id, run_id)? {
            events.extend(dropped(thread_id, run, &item, &message, &now));
            continue;
        }
        let first_steer = connection
            .prepare(
                "SELECT payload_json FROM orchestration_v2_effect_outbox
                 WHERE thread_id = ?1 AND effect_type = 'provider-turn.steer'
                   AND json_extract(payload_json, '$.messageId') = ?2
                 ORDER BY created_at, effect_id LIMIT 1",
            )
            .and_then(|mut statement| {
                statement
                    .query_map([thread_id, message_id], |row| row.get(0))?
                    .next()
                    .transpose()
            })
            .map_err(sql)?
            .and_then(|text: String| serde_json::from_str(&text).ok())
            .unwrap_or(Value::Null);
        // A promoted message also stays behind only the runs queued before its own.
        let after = runs
            .iter()
            .filter(|run| str_field(run, "userMessageId") == Some(message_id))
            .map(|run| ordinal(run) - 1)
            .chain([first_steer["steerFollowUpAfterRunOrdinal"]
                .as_i64()
                .unwrap_or_else(|| runs.iter().map(ordinal).max().unwrap_or_default())])
            .min()
            .unwrap_or_default()
            .max(0);
        let mut send = json!({
            "type": "message.dispatch",
            "commandId": format!("command:unread-steer:{run_id}:{message_id}"),
            "threadId": thread_id,
            "messageId": message_id,
            "steerFollowUpOfRunId": run_id,
            "steerFollowUpAfterRunOrdinal": after,
            "text": message["text"],
            "attachments": message.get("attachments").cloned().unwrap_or(json!([])),
            "dispatchMode": {"type": "queue_after_active"},
            "createdBy": message["createdBy"],
            "creationSource": message["creationSource"],
        });
        if message.get("followsThreadSelection") != Some(&json!(true)) {
            send["modelSelection"] = [&first_steer["modelSelection"], &run["modelSelection"]]
                .into_iter()
                .find(|selection| !selection.is_null())
                .cloned()
                .unwrap_or_default();
        }
        for key in [
            "context",
            "delegatedCompletion",
            "notification",
            "scheduledTaskId",
            "senderThreadId",
            "linkedSender",
        ] {
            if let Some(value) = message.get(key).filter(|value| !value.is_null()) {
                send[key] = value.clone();
            }
        }
        placed.push((after, item["ordinal"].as_i64().unwrap_or_default(), send));
    }
    placed.sort_by_key(|(after, ordinal, _)| (*after, *ordinal));
    Ok((events, placed.into_iter().map(|(.., send)| send).collect()))
}

/// The steer ends cancelled, with the notice the adapter writes for one it still held.
fn dropped(thread_id: &str, run: &Value, item: &Value, message: &Value, now: &str) -> [Event; 2] {
    let run_id = str_field(run, "id").unwrap_or_default();
    let mut cancelled = item.clone();
    cancelled["status"] = json!("cancelled");
    cancelled["completedAt"] = json!(now);
    cancelled["updatedAt"] = json!(now);
    let signal = format!(
        "unread-steer:{}",
        str_field(message, "id").unwrap_or_default()
    );
    let notice = json!({
        "id": ids::run_signal_item(run_id, &signal),
        "threadId": thread_id,
        "runId": run_id,
        "nodeId": super::or_null(item, "nodeId"),
        "providerThreadId": super::or_null(item, "providerThreadId"),
        "providerTurnId": super::or_null(item, "providerTurnId"),
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": item["ordinal"],
        "type": "system_notice",
        "status": "completed",
        "title": "Steer delivery not confirmed",
        "message": format!(
            "The agent did not confirm reading your steer before Stop. It may not have been delivered. Resend it if needed: \"{}\"",
            str_field(message, "text").unwrap_or_default()
        ),
        "startedAt": now,
        "completedAt": now,
        "updatedAt": now,
    });
    [cancelled, notice].map(|payload| {
        Event::new(thread_id, "turn-item.updated", now, payload)
            .run(Some(run_id))
            .node(str_field(item, "nodeId"))
            .instance(str_field(run, "providerInstanceId"))
    })
}
