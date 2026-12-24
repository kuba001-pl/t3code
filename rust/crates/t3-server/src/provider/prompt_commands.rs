//! Slash commands a run answers before any provider turn starts (`ProviderTurnStartService`'s
//! `writeBeforeStart`): `/compact` on a thread with nothing to compact, and `/logout` on a
//! provider that signs out from chat (`ProviderAuthService.tryHandlePromptCommand`).

use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};

use super::{Providers, RunStartContext};
use crate::orchestration::sink::Event;
use crate::orchestration::title_prompt::js_trim;
use crate::orchestration::{ids, parse_payload, str_field};
use crate::time::now_iso;

/// What the run's thread holds that decides the command.
struct Projection {
    has_conversation: bool,
    sent_by_person: bool,
    /// The last native session's provider thread (`nativeThread`), whose instance signs out.
    native_thread: Option<Value>,
    max_ordinal: i64,
}

fn payloads(connection: &Connection, sql: &str, key: &str) -> rusqlite::Result<Vec<Value>> {
    let mut statement = connection.prepare(sql)?;
    let rows = statement.query_map([key], |row| row.get::<_, String>(0))?;
    Ok(rows
        .filter_map(Result::ok)
        .filter_map(|payload| parse_payload(&payload).ok())
        .collect())
}

fn payload(connection: &Connection, sql: &str, key: &str) -> rusqlite::Result<Value> {
    Ok(connection
        .query_row(sql, [key], |row| row.get::<_, String>(0))
        .optional()?
        .and_then(|payload| parse_payload(&payload).ok())
        .unwrap_or(Value::Null))
}

/// `inheritsForkConversation`: a thread forked from a run carries the source's conversation
/// unless its portable context came with no messages.
fn inherits_fork_conversation(connection: &Connection, thread: &Value) -> rusqlite::Result<bool> {
    if thread["forkedFrom"]["type"] != "run" {
        return Ok(false);
    }
    let resolution = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_context_transfers
         WHERE target_thread_id = ?1 AND type = 'fork'",
        str_field(thread, "id").unwrap_or_default(),
    )?
    .into_iter()
    .map(|transfer| transfer["resolution"].clone())
    .next()
    .unwrap_or(Value::Null);
    if resolution["strategy"] != "portable_context" {
        return Ok(true);
    }
    let handoff = payload(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_context_handoffs
         WHERE context_handoff_id = ?1",
        str_field(&resolution, "contextHandoffId").unwrap_or_default(),
    )?;
    Ok(handoff["history"]["messages"]
        .as_array()
        .is_some_and(|messages| !messages.is_empty()))
}

fn load(
    connection: &Connection,
    thread_id: &str,
    run_id: &str,
    message_id: &str,
    provider_thread_id: &str,
) -> rusqlite::Result<Projection> {
    let thread = payload(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
        thread_id,
    )?;
    let has_messages: bool = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_messages
           WHERE thread_id = ?1 AND role = 'user'
             AND (lower(trim(json_extract(payload_json, '$.text'),
                    char(9, 10, 11, 12, 13, 32, 160, 5760, 8192, 8193, 8194, 8195, 8196, 8197,
                      8198, 8199, 8200, 8201, 8202, 8232, 8233, 8239, 8287, 12288, 65279)
                  )) <> '/compact'
               OR json_array_length(payload_json, '$.attachments') > 0))",
        [thread_id],
        |row| row.get(0),
    )?;
    let has_conversation = has_messages || inherits_fork_conversation(connection, &thread)?;
    let message = payload(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_messages WHERE message_id = ?1",
        message_id,
    )?;
    // A scheduled delivery keeps its task author's createdBy.
    let sent_by_person =
        message["createdBy"] == "user" && message.get("scheduledTaskId").is_none_or(Value::is_null);
    let native: Vec<Value> = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_provider_threads
         WHERE thread_id = ?1",
        thread_id,
    )?
    .into_iter()
    .filter(|candidate| {
        candidate["ownerNodeId"].is_null() && !candidate["nativeThreadRef"].is_null()
    })
    .collect();
    let is_native = |id: &str| {
        native
            .iter()
            .any(|candidate| str_field(candidate, "id") == Some(id))
    };
    let previous = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_runs WHERE thread_id = ?1",
        thread_id,
    )?
    .into_iter()
    .filter(|run| str_field(run, "providerThreadId").is_some_and(is_native))
    .max_by_key(|run| run["ordinal"].as_i64().unwrap_or(0));
    let wanted = previous
        .as_ref()
        .and_then(|run| str_field(run, "providerThreadId"))
        .or_else(|| str_field(&thread, "activeProviderThreadId"))
        .unwrap_or(provider_thread_id)
        .to_owned();
    let native_thread = native
        .into_iter()
        .find(|candidate| str_field(candidate, "id") == Some(wanted.as_str()));
    let max_ordinal: i64 = connection.query_row(
        "SELECT COALESCE(MAX(ordinal), 0) FROM orchestration_v2_projection_turn_items
         WHERE run_id = ?1",
        [run_id],
        |row| row.get(0),
    )?;
    Ok(Projection {
        has_conversation,
        sent_by_person,
        native_thread,
        max_ordinal,
    })
}

fn failure(class: &str, message: &str) -> Value {
    json!({"class": class, "message": message, "code": null, "retryable": null})
}

/// Answers a slash command the run needs no provider turn for; `true` when the run ended.
pub(crate) async fn handle(
    providers: &Arc<Providers>,
    start: &RunStartContext,
    run_id: &str,
) -> Result<bool, super::ProviderError> {
    let text = start.raw_text.clone();
    if !start.attachments.is_empty() || !js_trim(&text).starts_with('/') {
        return Ok(false);
    }
    let (thread_id, owned_run) = (start.thread_id.clone(), run_id.to_owned());
    let message_id = str_field(&start.run, "userMessageId")
        .unwrap_or_default()
        .to_owned();
    let provider_thread_id = str_field(&start.provider_thread, "id")
        .unwrap_or_default()
        .to_owned();
    let projection = providers
        .engine
        .read(move |connection| {
            load(
                connection,
                &thread_id,
                &owned_run,
                &message_id,
                &provider_thread_id,
            )
        })
        .await?;
    let empty_compaction =
        js_trim(&text).to_lowercase() == "/compact" && !projection.has_conversation;
    let auth_instance = projection
        .native_thread
        .as_ref()
        .and_then(|thread| str_field(thread, "providerInstanceId"))
        .unwrap_or_else(|| start.instance_id())
        .to_owned();
    let (signal, status, item) = if empty_compaction {
        (
            "empty-compaction",
            "failed",
            json!({"type": "error", "title": "Cannot compact an empty thread",
                "failure": failure("validation_error",
                    "Start a conversation before compacting this thread.")}),
        )
    } else {
        match super::auth::try_handle_prompt_command(
            providers,
            &auth_instance,
            &crate::orchestration::composer_context::project_for_provider(
                &text,
                &start.context_records,
            ),
            false,
            projection.sent_by_person,
        )
        .await
        {
            Ok(false) => return Ok(false),
            Ok(true) => (
                "provider-sign-out",
                "completed",
                json!({"type": "command_execution", "title": "Provider signed out",
                    "input": js_trim(&text), "output": "Provider signed out", "exitCode": 0}),
            ),
            Err(error) => (
                "provider-sign-out",
                "failed",
                json!({"type": "error", "title": "Provider sign-out failed",
                    "failure": failure("permission_error", &error.detail)}),
            ),
        }
    };
    let now = now_iso();
    let item_provider_thread = projection
        .native_thread
        .as_ref()
        .unwrap_or(&start.provider_thread);
    let events = before_start_events(
        start,
        run_id,
        BeforeStart {
            signal,
            status,
            item,
            item_provider_thread_id: item_provider_thread["id"].clone(),
            instance_id: &auth_instance,
            provider_thread: at_rest(start, &now),
            max_ordinal: projection.max_ordinal,
            now: &now,
        },
    );
    providers
        .engine
        .write(events, Vec::new())
        .await
        .map_err(|error| super::ProviderError::Failed(error.to_string()))?;
    Ok(true)
}

/// The provider thread as a run that needed no provider turn leaves it.
pub(super) fn at_rest(start: &RunStartContext, now: &str) -> Value {
    let mut thread = start.provider_thread.clone();
    thread["status"] = json!(if thread["status"] == "error" {
        "error"
    } else if thread["nativeThreadRef"].is_null() {
        "not_loaded"
    } else {
        "idle"
    });
    thread["updatedAt"] = json!(now);
    thread
}

pub(super) struct BeforeStart<'a> {
    pub signal: &'static str,
    /// The run's own status, or `starting` when it goes on to a provider turn.
    pub status: &'static str,
    pub item: Value,
    pub item_provider_thread_id: Value,
    pub instance_id: &'a str,
    pub provider_thread: Value,
    pub max_ordinal: i64,
    pub now: &'a str,
}

/// `writeBeforeStart`: the item a starting run shows, and the run's end when it needs no turn.
pub(super) fn before_start_events(
    start: &RunStartContext,
    run_id: &str,
    written: BeforeStart,
) -> Vec<Event> {
    let BeforeStart { status, now, .. } = written;
    let ends = status != "starting";
    let thread_id = start.thread_id.as_str();
    let root_id = str_field(&start.root, "id").unwrap_or_default();
    let mut turn_item = json!({
        "id": ids::run_signal_item(run_id, written.signal),
        "threadId": thread_id,
        "runId": run_id,
        "nodeId": root_id,
        "providerThreadId": written.item_provider_thread_id,
        "providerTurnId": null,
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": written.max_ordinal.max(0) + 1,
        "status": if ends { status } else { "completed" },
        "startedAt": now,
        "completedAt": now,
        "updatedAt": now,
    });
    if let (Value::Object(target), Value::Object(fields)) = (&mut turn_item, written.item) {
        target.extend(fields);
    }
    let mut payloads = vec![("turn-item.updated", turn_item)];
    if ends {
        for (kind, record) in [
            ("run.updated", &start.run),
            ("run-attempt.updated", &start.attempt),
            ("node.updated", &start.root),
        ] {
            let mut record = record.clone();
            record["status"] = json!(status);
            record["startedAt"] = json!(now);
            record["completedAt"] = json!(now);
            payloads.push((kind, record));
        }
    }
    payloads.push(("provider-thread.updated", written.provider_thread));
    payloads
        .into_iter()
        .map(|(kind, payload)| {
            Event::new(thread_id, kind, now, payload)
                .run(Some(run_id))
                .node(Some(root_id))
                .instance(Some(written.instance_id))
        })
        .collect()
}
