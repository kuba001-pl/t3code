//! Why a queue waits although its thread is idle (`startNextQueuedRunOnce`), and what lets it go
//! again (`releaseUnattendedHolds`).

use rusqlite::Connection;
use serde_json::{Map, Value, json};

use super::commands::{canonical_run, latest_executed_run, queued_runs};
use super::engine::Refusal;
use super::sink::{Event, read_payload};
use super::{date_ms, str_field};
use crate::server_config::project_instance_enabled;

/// What asked for the next queued run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// The thread's latest run just ended.
    RunEnded,
    /// The user resumed the queue or picked a run.
    User,
    Other,
}

pub enum Hold {
    /// The queue waits as it is.
    Wait,
    /// Every queued run waits for the user, except the wakes that only replay output.
    Runs { wakes_go: bool, held: Vec<Event> },
}

fn sql(error: rusqlite::Error) -> Refusal {
    Refusal(error.to_string())
}

/// `latestRootProviderFailure`.
pub(super) fn root_failure(connection: &Connection, run: &Value) -> Result<Option<Value>, Refusal> {
    if run["status"] != "failed" {
        return Ok(None);
    }
    let items = connection
        .prepare(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE thread_id = ?1 AND run_id = ?2 AND type = 'error'",
        )
        .and_then(|mut statement| {
            statement
                .query_map(
                    [
                        str_field(run, "threadId").unwrap_or_default(),
                        str_field(run, "id").unwrap_or_default(),
                    ],
                    |row| row.get::<_, String>(0),
                )?
                .collect::<Result<Vec<_>, _>>()
        })
        .map_err(sql)?;
    Ok(items
        .iter()
        .filter_map(|item| serde_json::from_str::<Value>(item).ok())
        .filter(|item| item["status"] == "failed" && item["nodeId"] == run["rootNodeId"])
        .max_by_key(|item| {
            (
                date_ms(item, "updatedAt"),
                item["ordinal"].as_i64(),
                str_field(item, "id").map(str::to_owned),
            )
        })
        .map(|mut item| item["failure"].take())
        .filter(|failure| !failure.is_null()))
}

/// `usageLimitHoldsQueue`: the provider's latest run stopped on its usage limit and nothing ran
/// after it, or its reported reset is still ahead of an automatic start.
fn usage_limited(
    connection: &Connection,
    runs: &[Value],
    instance: &str,
    trigger: Trigger,
) -> Result<bool, Refusal> {
    let own: Vec<Value> = runs
        .iter()
        .filter(|run| str_field(run, "providerInstanceId") == Some(instance))
        .cloned()
        .collect();
    let Some(limited) = latest_executed_run(&own) else {
        return Ok(false);
    };
    let Some(failure) =
        root_failure(connection, limited)?.filter(|failure| failure["class"] == "usage_limit")
    else {
        return Ok(false);
    };
    let session_error = connection
        .prepare(
            "SELECT json_extract(s.payload_json, '$.lastError')
             FROM orchestration_v2_projection_provider_session_bindings b
             JOIN orchestration_v2_projection_provider_sessions s
               ON s.provider_session_id = b.provider_session_id
             WHERE b.thread_id = ?1 AND s.provider_instance_id = ?2
             ORDER BY s.updated_at DESC LIMIT 1",
        )
        .and_then(|mut statement| {
            statement
                .query_map(
                    [str_field(limited, "threadId").unwrap_or_default(), instance],
                    |row| row.get::<_, Option<String>>(0),
                )?
                .next()
                .transpose()
        })
        .map_err(sql)?
        .flatten();
    if session_error.is_some() && session_error.as_deref() != str_field(&failure, "message") {
        return Ok(false);
    }
    if latest_executed_run(runs).is_some_and(|run| run["id"] == limited["id"]) {
        return Ok(true);
    }
    Ok(trigger != Trigger::User
        && date_ms(&failure, "resetAt").is_some_and(|reset| reset > crate::time::now_ms()))
}

/// Whether the queue's next run, on `instance`, must wait.
pub fn decide(
    connection: &Connection,
    thread: &Value,
    runs: &[Value],
    instance: &str,
    trigger: Trigger,
    settings: &Map<String, Value>,
) -> Result<Option<Hold>, Refusal> {
    if usage_limited(connection, runs, instance, trigger)? {
        return Ok(Some(Hold::Wait));
    }
    let ended = latest_executed_run(runs).filter(|_| trigger == Trigger::RunEnded);
    // Queued work would run in the project checkout instead.
    let worktree_missing = thread["worktreePath"].is_null()
        && ended.is_some_and(|run| {
            run["startedAt"].is_null()
                && run.pointer("/workspacePreparation/type") == Some(&json!("worktree"))
        });
    let disabled = !project_instance_enabled(settings, str_field(thread, "projectId"), instance);
    let failed = match ended {
        Some(run) if str_field(run, "providerInstanceId") == Some(instance) => {
            root_failure(connection, run)?
                .is_some_and(|failure| failure["class"] != "validation_error")
        }
        _ => false,
    };
    if !worktree_missing && !disabled && !failed {
        return Ok(None);
    }
    let thread_id = str_field(thread, "id").unwrap_or_default();
    let now = crate::time::now_iso();
    let mut wakes_go = false;
    let mut held = Vec::new();
    let mut queued = queued_runs(connection, thread_id)?;
    queued.sort_by_key(|run| run["ordinal"].as_i64());
    for mut run in queued {
        if !worktree_missing && !disabled && run["queueHeld"] != true {
            let message = read_payload(
                connection,
                "orchestration_v2_projection_messages",
                "message_id",
                str_field(&run, "userMessageId").unwrap_or_default(),
            )
            .map_err(sql)?;
            if message.is_some_and(|m| super::queued_start::is_buffered_notification(&m)) {
                wakes_go = true;
                continue;
            }
        }
        run["queueHeld"] = json!(true);
        let (id, owner) = (run["id"].clone(), run["providerInstanceId"].clone());
        held.push(
            Event::new(thread_id, "run.updated", &now, canonical_run(run))
                .run(id.as_str())
                .instance(owner.as_str()),
        );
    }
    Ok(Some(Hold::Runs { wakes_go, held }))
}

/// `releaseUnattendedHolds`: a completed run shows the thread moved past the hold, so held
/// messages nobody is watching go again.
pub fn release_unattended(connection: &Connection, thread_id: &str) -> Result<Vec<Event>, Refusal> {
    let held: Vec<Value> = queued_runs(connection, thread_id)?
        .into_iter()
        .filter(|run| run["queueHeld"] == true)
        .collect();
    if held.is_empty() {
        return Ok(Vec::new());
    }
    let thread = super::mutations::load_thread(connection, thread_id)?;
    let runs = super::mutations::runs(connection, thread_id)?;
    let Some(latest) = latest_executed_run(&runs).filter(|run| run["status"] == "completed") else {
        return Ok(Vec::new());
    };
    let stopped = connection
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_turn_items
             WHERE thread_id = ?1 AND run_id = ?2 AND type = 'run_interrupt_request'
               AND json_extract(payload_json, '$.status') = 'completed')",
            [thread_id, str_field(latest, "id").unwrap_or_default()],
            |row| row.get::<_, bool>(0),
        )
        .map_err(sql)?;
    if stopped || super::mutations::worktree_setup_pending(&thread, &runs) {
        return Ok(Vec::new());
    }
    let now = crate::time::now_iso();
    let mut events = Vec::new();
    for mut run in held {
        let unattended = read_payload(
            connection,
            "orchestration_v2_projection_messages",
            "message_id",
            str_field(&run, "userMessageId").unwrap_or_default(),
        )
        .map_err(sql)?
        .is_some_and(|message| {
            str_field(&message, "createdBy") != Some("user")
                || message.get("scheduledTaskId").is_some()
        });
        if unattended {
            run["queueHeld"] = json!(false);
            let (id, owner) = (run["id"].clone(), run["providerInstanceId"].clone());
            events.push(
                Event::new(thread_id, "run.updated", &now, canonical_run(run))
                    .run(id.as_str())
                    .instance(owner.as_str()),
            );
        }
    }
    Ok(events)
}
