//! `ProviderRuntimeRecoveryService`: what a stopped or killed server left open. Runs cut mid-flight
//! are cancelled with their open work, a prompt the provider never accepted waits in the queue or
//! is sent again, pending requests end or wait for a message, live sessions are recorded as
//! stopped, and each cut run says why it ended.

use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};

use super::background_note::{LostWork, never_started};
use super::commands::canonical_run;
use super::restart::{self, Records};
use super::sink::{Effect, Event, read_payload};
use super::{ids, parse_payload, str_field};
use crate::time::now_iso;

/// Restarts that may cut the same unattended prompt before it stays cancelled.
const MAX_RESENDS: i64 = 3;

/// Why `ProviderRuntimeRecoveryService.reconcile` runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    Startup,
    Shutdown,
}

impl Trigger {
    fn name(self) -> &'static str {
        match self {
            Self::Startup => "startup",
            Self::Shutdown => "shutdown",
        }
    }

    /// "The server {verb} before ...".
    fn verb(self) -> &'static str {
        match self {
            Self::Startup => "restarted",
            Self::Shutdown => "shut down",
        }
    }
}

/// One thread's reconcile, committed as the `provider-runtime.reconcile` command.
#[derive(Default)]
pub struct Reconcile {
    pub command_id: String,
    pub events: Vec<Event>,
    pub effects: Vec<Effect>,
    /// Prompts to send again once every start of the old process is retired.
    pub resends: Vec<Effect>,
    /// Sessions this thread held live, which its events stop.
    pub live_sessions: Vec<Value>,
}

fn rows(connection: &Connection, sql: &str, key: &str) -> rusqlite::Result<Vec<Value>> {
    let mut statement = connection.prepare(sql)?;
    let rows = statement.query_map([key], |row| row.get::<_, String>(0))?;
    rows.map(|text| parse_payload(&text?)).collect()
}

fn refused(refusal: super::engine::Refusal) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(refusal.0.into())
}

/// `getRecoveryThreadIds("runtime")`.
pub fn threads(connection: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut statement = connection.prepare(
        "WITH pending_provider_threads AS MATERIALIZED (
           SELECT provider_thread_id, thread_id, owner_node_id
           FROM orchestration_v2_projection_provider_threads
           WHERE status = 'active'
             OR json_array_length(payload_json, '$.pendingBackgroundTasks') > 0
         )
         SELECT thread_id FROM orchestration_v2_projection_threads
         WHERE deleted_at IS NULL AND thread_id IN (
           SELECT thread_id FROM orchestration_v2_projection_runs
           WHERE status IN ('preparing', 'starting', 'running', 'waiting')
           UNION
           SELECT thread_id FROM orchestration_v2_projection_runs
           WHERE status = 'queued' AND json_extract(payload_json, '$.queueHeld') IS NOT 1
           UNION
           SELECT thread_id FROM orchestration_v2_projection_runtime_requests
           WHERE status = 'pending'
           UNION
           SELECT (
             SELECT bindings.thread_id
             FROM orchestration_v2_projection_provider_session_bindings AS bindings
             JOIN orchestration_v2_projection_threads AS threads
               ON threads.thread_id = bindings.thread_id
             WHERE bindings.provider_session_id = sessions.provider_session_id
               AND threads.deleted_at IS NULL
             ORDER BY bindings.thread_id LIMIT 1
           )
           FROM orchestration_v2_projection_provider_sessions AS sessions
           WHERE sessions.status NOT IN ('stopped', 'error')
             OR (sessions.status = 'error'
               AND json_array_length(sessions.payload_json, '$.extensionStatuses') > 0)
           UNION
           SELECT sessions.thread_id
           FROM orchestration_v2_projection_provider_sessions AS sessions
           WHERE sessions.status NOT IN ('stopped', 'error')
             AND sessions.thread_id IS NOT NULL
             AND NOT EXISTS (
               SELECT 1 FROM orchestration_v2_projection_provider_session_bindings AS bindings
               WHERE bindings.provider_session_id = sessions.provider_session_id
             )
           UNION
           SELECT thread_id FROM pending_provider_threads
           UNION
           SELECT nodes.thread_id FROM pending_provider_threads
           JOIN orchestration_v2_projection_nodes AS nodes
             ON nodes.node_id = pending_provider_threads.owner_node_id
           UNION
           SELECT subagents.thread_id FROM pending_provider_threads
           JOIN orchestration_v2_projection_subagents AS subagents
             ON subagents.provider_thread_id = pending_provider_threads.provider_thread_id
           WHERE subagents.origin = 'provider_native'
           UNION
           SELECT subagents.child_thread_id FROM orchestration_v2_projection_subagents AS subagents
           WHERE subagents.child_thread_id IS NOT NULL AND EXISTS (
             SELECT 1 FROM orchestration_v2_projection_nodes AS node
             WHERE node.thread_id = subagents.child_thread_id
               AND node.status IN ('pending', 'starting', 'running', 'waiting')
               AND node.run_id IS NULL AND node.kind = 'root_turn'
           )
           UNION
           SELECT thread_id FROM orchestration_v2_projection_subagents
           WHERE origin = 'provider_native' AND status IN ('pending', 'running', 'waiting')
           UNION
           SELECT item.thread_id FROM orchestration_v2_projection_turn_items AS item
           WHERE item.type IN ('command_execution', 'dynamic_tool', 'subagent')
             AND item.status IN ('pending', 'running', 'waiting')
             AND NOT EXISTS (
               SELECT 1 FROM orchestration_v2_projection_runs AS run
               WHERE run.run_id = item.run_id AND run.status = 'rolled_back'
             )
         )
         -- One batch of events shares a timestamp here, so the later event decides.
         ORDER BY updated_at ASC,
           (SELECT MAX(sequence) FROM orchestration_events
            WHERE aggregate_kind = 'thread' AND stream_id = thread_id) ASC,
           thread_id ASC",
    )?;
    statement.query_map([], |row| row.get(0))?.collect()
}

/// `rewindUnacceptedRuns`: a run is marked running before its provider accepts the prompt, so
/// only a provider turn of one of its attempts proves the prompt arrived.
fn unaccepted_runs(connection: &Connection, thread_id: &str) -> rusqlite::Result<HashSet<String>> {
    let mut statement = connection.prepare(
        "SELECT run.run_id FROM orchestration_v2_projection_runs AS run
         WHERE run.thread_id = ?1
           AND (run.status = 'running' OR (run.status = 'starting'
             AND json_extract(run.payload_json, '$.startedAt') IS NOT NULL))
           AND json_extract(run.payload_json, '$.activeAttemptId') IS NOT NULL
           AND NOT EXISTS (
             SELECT 1 FROM orchestration_v2_projection_provider_turns AS turn
             JOIN orchestration_v2_projection_run_attempts AS attempt
               ON attempt.attempt_id = turn.run_attempt_id
             WHERE attempt.run_id = run.run_id)",
    )?;
    statement
        .query_map([thread_id], |row| row.get(0))?
        .collect()
}

fn user_message(connection: &Connection, run: &Value) -> rusqlite::Result<Option<Value>> {
    read_payload(
        connection,
        "orchestration_v2_projection_messages",
        "message_id",
        str_field(run, "userMessageId").unwrap_or_default(),
    )
}

/// What happens to a prompt its provider never accepted.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unsent {
    /// A user's own message goes back to the head of the held queue.
    Queue,
    /// Nobody reviews a scheduled or agent-sent prompt there, so it is sent again.
    Resend,
    Cancel,
}

fn unsent_prompt(message: Option<&Value>, continue_enabled: bool) -> Unsent {
    let Some(message) = message else {
        return Unsent::Cancel;
    };
    let reported = !message["notification"].is_null() || !message["delegatedCompletion"].is_null();
    let scheduled = !message["scheduledTaskId"].is_null();
    if reported {
        Unsent::Cancel
    } else if message["createdBy"] == "user" && !scheduled {
        Unsent::Queue
    } else if continue_enabled && (scheduled || message["creationSource"] == "mcp") {
        Unsent::Resend
    } else {
        Unsent::Cancel
    }
}

/// The provider was never handed the run's prompt, and nothing waits on its behalf.
fn unstarted(connection: &Connection, run: &Value) -> rusqlite::Result<bool> {
    if run["status"] != "starting" || !never_started(run) {
        return Ok(false);
    }
    connection.query_row(
        "SELECT NOT EXISTS (
           SELECT 1 FROM orchestration_v2_projection_provider_turns
           WHERE run_attempt_id = ?2 AND status IN ('pending', 'starting', 'running', 'waiting'))
         AND NOT EXISTS (
           SELECT 1 FROM orchestration_v2_projection_runtime_requests r
           JOIN orchestration_v2_projection_nodes n ON n.node_id = r.node_id
           WHERE n.run_id = ?1 AND r.status = 'pending')",
        params![str_field(run, "id"), str_field(run, "activeAttemptId")],
        |row| row.get(0),
    )
}

/// The start effect of a prompt to send again, unless its thread is put away, waits on a person,
/// was stopped, or the prompt keeps crashing the server.
fn resend_effect(
    connection: &Connection,
    records: &Records,
    run: &Value,
    command_id: &str,
) -> rusqlite::Result<Option<Effect>> {
    let thread_id = str_field(&records.thread, "id").unwrap_or_default();
    let run_id = str_field(run, "id").unwrap_or_default();
    if restart::blocked(records, run, crate::time::now_ms(), false)
        || restart::stop_requested(connection, records, run)?
    {
        return Ok(None);
    }
    let resend_command = format!("command:restart-resend:{run_id}");
    let cut: i64 = connection.query_row(
        "SELECT COUNT(*) FROM orchestration_v2_effect_outbox
         WHERE command_id = ?1 AND attempt_count > 0",
        [&resend_command],
        |row| row.get(0),
    )?;
    if cut >= MAX_RESENDS {
        eprintln!(
            "Not resending a prompt that restarts cut too many times (thread {thread_id}, run {run_id})"
        );
        return Ok(None);
    }
    Ok(Some(Effect {
        id: format!("effect:restart-resend:{run_id}:{command_id}"),
        command_id: resend_command,
        thread_id: thread_id.to_owned(),
        request: json!({"type": "provider-turn.start", "runId": run_id}),
    }))
}

/// The attempt and root node of a prompt that waits to be sent again.
fn unstart_events(
    connection: &Connection,
    thread_id: &str,
    run: &Value,
    now: &str,
) -> rusqlite::Result<Vec<Event>> {
    let mut events = Vec::new();
    for (kind, table, column, id, node) in [
        (
            "run-attempt.updated",
            "orchestration_v2_projection_run_attempts",
            "attempt_id",
            "activeAttemptId",
            "rootNodeId",
        ),
        (
            "node.updated",
            "orchestration_v2_projection_nodes",
            "node_id",
            "rootNodeId",
            "id",
        ),
    ] {
        let id = str_field(run, id).unwrap_or_default();
        if let Some(mut row) = read_payload(connection, table, column, id)?
            && row["status"] == "running"
        {
            row["status"] = json!("pending");
            row["startedAt"] = Value::Null;
            let node = str_field(&row, node).map(str::to_owned);
            events.push(
                Event::new(thread_id, kind, now, row)
                    .run(str_field(run, "id"))
                    .node(node.as_deref())
                    .instance(str_field(run, "providerInstanceId")),
            );
        }
    }
    Ok(events)
}

const USER_MESSAGE_ITEMS: &str = "SELECT payload_json FROM orchestration_v2_projection_turn_items
     WHERE run_id = ?1 AND type = 'user_message' ORDER BY ordinal, turn_item_id";

fn cancelled(mut value: Value, now: &str) -> Value {
    value["status"] = json!("cancelled");
    value["completedAt"] = json!(now);
    value
}

fn cancelled_item(item: Value, now: &str) -> Value {
    let secret = item["type"] == "secret_request" && item["secretStatus"] == "pending";
    let mut item = cancelled(item, now);
    item["updatedAt"] = json!(now);
    if secret {
        item["secretStatus"] = json!("cancelled");
    } else if item.get("streaming").is_some() {
        item["streaming"] = json!(false);
    }
    item
}

/// The pending requests of a thread: the events that end them or hand them to the user's next
/// message, and the nodes that stay open with their cards.
fn request_events(
    connection: &Connection,
    thread: &Value,
    trigger: Trigger,
    now: &str,
) -> rusqlite::Result<(Vec<Event>, HashSet<String>)> {
    let thread_id = str_field(thread, "id").unwrap_or_default();
    let native_subagent = thread["lineage"]["relationshipToParent"] == "subagent"
        && thread["creationSource"] == "provider";
    let mut questions = Vec::new();
    let mut ended = Vec::new();
    let mut open_nodes = HashSet::new();
    for mut request in rows(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_runtime_requests
         WHERE thread_id = ?1 AND status = 'pending' ORDER BY created_at, runtime_request_id",
        thread_id,
    )? {
        let node = str_field(&request, "nodeId").map(str::to_owned);
        let item: Option<String> = connection
            .query_row(
                "SELECT payload_json FROM orchestration_v2_projection_turn_items
                 WHERE thread_id = ?1 AND type = 'user_input_request'
                   AND status IN ('pending', 'running', 'waiting')
                   AND json_extract(payload_json, '$.requestId') = ?2
                 ORDER BY ordinal DESC, turn_item_id DESC LIMIT 1",
                params![thread_id, str_field(&request, "id")],
                |row| row.get(0),
            )
            .optional()?;
        let item = item.as_deref().map(parse_payload).transpose()?;
        let card = item
            .as_ref()
            .filter(|item| item["nodeId"] == request["nodeId"]);
        let capability = str_field(&request["responseCapability"], "type");
        // The lost provider callback cannot resume; a persisted question is answered by the
        // user's next message instead.
        let question = request["kind"] == "user_input"
            && capability == Some("live")
            && !native_subagent
            && card
                .and_then(|item| item["questions"].as_array())
                .is_some_and(|questions| {
                    !questions.is_empty()
                        && questions
                            .iter()
                            .all(|q| q["question"].as_str().is_some_and(|t| !t.trim().is_empty()))
                });
        let by_message =
            capability == Some("message") && (request["kind"] != "user_input" || card.is_some());
        if question || by_message {
            if question {
                request["responseCapability"] = json!({"type": "message"});
                questions.push(
                    Event::new(thread_id, "runtime-request.updated", now, request)
                        .node(node.as_deref()),
                );
            }
            open_nodes.extend(node);
            continue;
        }
        request["status"] = json!(match trigger {
            Trigger::Startup => "expired",
            Trigger::Shutdown => "cancelled",
        });
        request["responseCapability"] = json!({"type": "not_resumable",
            "reason": format!("The server {} before this runtime request was resolved.", trigger.verb())});
        request["resolvedAt"] = json!(now);
        ended.push(
            Event::new(thread_id, "runtime-request.updated", now, request).node(node.as_deref()),
        );
    }
    questions.append(&mut ended);
    Ok((questions, open_nodes))
}

fn orphaned_subagent_events(
    connection: &Connection,
    thread: &Value,
    subagents: &[Value],
    emitted: &[Event],
    now: &str,
) -> rusqlite::Result<Vec<Event>> {
    let thread_id = str_field(thread, "id").unwrap_or_default();
    let mut ending = super::force_stop::SubagentEnding::new(connection, "cancelled", now, emitted);
    for subagent in subagents
        .iter()
        .filter(|subagent| subagent["origin"] == "provider_native")
    {
        let id = str_field(subagent, "id").unwrap_or_default();
        let item: Option<String> = connection
            .query_row(
                "SELECT payload_json FROM orchestration_v2_projection_turn_items
                 WHERE thread_id = ?1 AND type = 'subagent'
                   AND status IN ('pending', 'running', 'waiting')
                   AND json_extract(payload_json, '$.subagentId') = ?2
                 ORDER BY ordinal, turn_item_id LIMIT 1",
                params![thread_id, id],
                |row| row.get(0),
            )
            .optional()?;
        let item = item.as_deref().map(parse_payload).transpose()?;
        ending.subagent(subagent, item.as_ref()).map_err(refused)?;
    }
    ending
        .runless_turns(thread_id, str_field(thread, "providerInstanceId"))
        .map_err(refused)?;
    Ok(ending.events)
}

/// The provider threads of a thread, its nodes and its native subagents that still show work.
const OPEN_PROVIDER_THREADS: &str =
    "SELECT payload_json FROM orchestration_v2_projection_provider_threads
     WHERE (status = 'active' OR json_array_length(payload_json, '$.pendingBackgroundTasks') > 0)
       AND provider_thread_id IN (
         SELECT provider_thread_id FROM orchestration_v2_projection_provider_threads
         WHERE thread_id = ?1
         UNION
         SELECT owned.provider_thread_id
         FROM orchestration_v2_projection_provider_threads AS owned
         JOIN orchestration_v2_projection_nodes AS owner ON owner.node_id = owned.owner_node_id
         WHERE owner.thread_id = ?1
         UNION
         SELECT provider_thread_id FROM orchestration_v2_projection_subagents
         WHERE thread_id = ?1 AND provider_thread_id IS NOT NULL AND origin = 'provider_native')
     ORDER BY COALESCE(first_run_ordinal, 0), provider_thread_id";

/// The sessions attached to a thread, and those it detached, that no process holds any more.
const OPEN_SESSIONS: &str =
    "SELECT payload_json FROM orchestration_v2_projection_provider_sessions AS session
     WHERE (status NOT IN ('stopped', 'error')
         OR (status = 'error' AND json_array_length(payload_json, '$.extensionStatuses') > 0))
       AND (provider_session_id IN (
           SELECT provider_session_id FROM orchestration_v2_projection_provider_session_bindings
           WHERE thread_id = ?1)
         OR (thread_id = ?1 AND status NOT IN ('stopped', 'error') AND NOT EXISTS (
           SELECT 1 FROM orchestration_v2_projection_provider_session_bindings AS binding
           WHERE binding.provider_session_id = session.provider_session_id)))
     ORDER BY updated_at, provider_session_id";

/// `reconcileProjection` of one thread. `stopped_this_pass` are the sessions threads before it
/// held live: a shared session stops with its first thread, and later threads still decide what
/// to continue as if it ran.
pub fn reconcile(
    connection: &Connection,
    thread_id: &str,
    trigger: Trigger,
    settings: &Map<String, Value>,
    stopped_this_pass: &HashMap<String, Value>,
) -> rusqlite::Result<Reconcile> {
    let now = now_iso();
    let Some(mut records) = Records::load(connection, thread_id)? else {
        return Ok(Reconcile::default());
    };
    records.rewind_unaccepted_runs();
    records.restrict_to_recovery();
    records.sessions_live_at_start(stopped_this_pass);
    let continue_enabled =
        restart::continue_enabled(settings, str_field(&records.thread, "projectId"));
    let command_id = format!(
        "command:runtime-reconcile:{}:{thread_id}:{now}",
        trigger.name()
    );
    let mut events = Vec::new();
    let mut resends = Vec::new();
    let mut lost = LostWork::load(connection, thread_id)?;
    lost.rewind(&unaccepted_runs(connection, thread_id)?);

    let mut runs = Vec::new();
    let mut queued = Vec::new();
    let mut resent = Vec::new();
    for run in lost.runs() {
        let run_id = str_field(run, "id").unwrap_or_default();
        match str_field(run, "status") {
            Some("preparing" | "starting" | "running") => {}
            // A run that only waits for its checkpoint ended its turn, and the capture runs again.
            Some("waiting") => {
                let captures: bool = connection.query_row(
                    "SELECT EXISTS (SELECT 1 FROM orchestration_v2_effect_outbox
                       WHERE command_id = 'command:effect:checkpoint.capture:' || ?1
                         AND effect_type = 'checkpoint.capture'
                         AND status IN ('pending', 'running'))",
                    [run_id],
                    |row| row.get(0),
                )?;
                if captures {
                    continue;
                }
            }
            _ => continue,
        }
        let unsent = if unstarted(connection, run)? {
            unsent_prompt(user_message(connection, run)?.as_ref(), continue_enabled)
        } else {
            Unsent::Cancel
        };
        match unsent {
            Unsent::Queue => queued.push(run.clone()),
            Unsent::Resend => match resend_effect(connection, &records, run, &command_id)? {
                Some(effect) => {
                    resends.push(effect);
                    resent.push(run.clone());
                }
                None => runs.push(run.clone()),
            },
            Unsent::Cancel => runs.push(run.clone()),
        }
    }
    for run in &resent {
        events.push(
            Event::new(thread_id, "run.updated", &now, run.clone())
                .run(str_field(run, "id"))
                .instance(str_field(run, "providerInstanceId")),
        );
    }
    for run in queued.iter().chain(&resent) {
        events.extend(unstart_events(connection, thread_id, run, &now)?);
    }
    for run in &queued {
        let run_id = str_field(run, "id");
        for mut item in rows(connection, USER_MESSAGE_ITEMS, run_id.unwrap_or_default())? {
            if item["messageId"] != run["userMessageId"] {
                continue;
            }
            item["inputIntent"] = json!("queued_turn");
            item["status"] = json!("pending");
            item["startedAt"] = Value::Null;
            item["completedAt"] = Value::Null;
            item["updatedAt"] = json!(now);
            events.push(Event::new(thread_id, "turn-item.updated", &now, item).run(run_id));
        }
    }
    // Queued messages wait for the user; an agent's own reports are read from its runtime again.
    let renumber = !queued.is_empty();
    queued.extend(super::commands::queued_runs(connection, thread_id).map_err(refused)?);
    for (index, mut run) in queued.into_iter().enumerate() {
        if user_message(connection, &run)?
            .as_ref()
            .is_some_and(super::queued_start::is_buffered_notification)
        {
            runs.push(run);
        } else if renumber || run["queueHeld"] != true {
            run["status"] = json!("queued");
            run["queueHeld"] = json!(true);
            if renumber {
                run["queuePosition"] = json!(index + 1);
            }
            let (id, instance) = (run["id"].clone(), run["providerInstanceId"].clone());
            events.push(
                Event::new(thread_id, "run.updated", &now, canonical_run(run))
                    .run(id.as_str())
                    .instance(instance.as_str()),
            );
        }
    }
    // An auto-resume after a usage limit that never left: its worker sends it again, so the
    // unsent copy leaves the transcript the way cancelled queued input does.
    let unsent_resumes: HashSet<String> = runs
        .iter()
        .filter(|run| run["startedAt"].is_null() && !run["usageLimitContinuationOfRunId"].is_null())
        .filter_map(|run| str_field(run, "id").map(str::to_owned))
        .collect();
    if records.thread["limitRecovery"]["autoResume"] == true && !unsent_resumes.is_empty() {
        let mut thread = records.thread.clone();
        // The unsent resume spent the worker's request id.
        thread["limitRecovery"]["requestId"] = json!(command_id);
        thread["updatedAt"] = json!(now);
        events.push(Event::new(
            thread_id,
            "thread.metadata-updated",
            &now,
            thread,
        ));
    }
    for run in runs
        .iter()
        .filter(|run| unsent_resumes.contains(str_field(run, "id").unwrap_or_default()))
    {
        let run_id = str_field(run, "id");
        for mut item in rows(connection, USER_MESSAGE_ITEMS, run_id.unwrap_or_default())? {
            if restart::is_active_work(str_field(&item, "status")) {
                item = cancelled(item, &now);
            }
            item["inputIntent"] = json!("queued_turn");
            item["updatedAt"] = json!(now);
            events.push(Event::new(thread_id, "turn-item.updated", &now, item).run(run_id));
        }
    }
    let (requests, message_nodes) = request_events(connection, &records.thread, trigger, &now)?;
    events.extend(requests);

    let cut_runs: HashSet<String> = runs
        .iter()
        .filter_map(|run| str_field(run, "id").map(str::to_owned))
        .collect();
    let subagents: Vec<Value> = super::delegation::subagents(connection, thread_id)
        .map_err(refused)?
        .into_iter()
        .filter(|task| restart::is_active_work(str_field(task, "status")))
        .collect();
    // Delegated task rows, items and nodes stay open: the child settles them.
    let mut delegated_nodes: HashSet<String> = subagents
        .iter()
        .filter(|task| {
            task["origin"] == "app_owned"
                && (!task["childThreadId"].is_null() || task.get("remoteChild").is_some())
        })
        .filter_map(|task| str_field(task, "id").map(str::to_owned))
        .collect();
    delegated_nodes.extend(
        records
            .turn_items
            .iter()
            .filter(|item| super::background_note::is_app_owned_delegation(item))
            .filter_map(|item| str_field(item, "subagentId").map(str::to_owned)),
    );
    for run in &runs {
        let run_id = str_field(run, "id").unwrap_or_default();
        let resume = unsent_resumes.contains(run_id);
        let tag = |event: Event, node: Option<&str>| {
            event
                .run(Some(run_id))
                .node(node)
                .instance(str_field(run, "providerInstanceId"))
        };
        let mut stopped = cancelled(run.clone(), &now);
        stopped["queuePosition"] = Value::Null;
        events.push(tag(
            Event::new(thread_id, "run.updated", &now, stopped),
            None,
        ));
        for attempt in rows(
            connection,
            "SELECT payload_json FROM orchestration_v2_projection_run_attempts
             WHERE run_id = ?1 AND status IN ('pending', 'running') ORDER BY attempt_ordinal",
            run_id,
        )? {
            let root = str_field(&attempt, "rootNodeId").map(str::to_owned);
            events.push(tag(
                Event::new(
                    thread_id,
                    "run-attempt.updated",
                    &now,
                    cancelled(attempt, &now),
                ),
                root.as_deref(),
            ));
        }
        for node in rows(
            connection,
            "SELECT payload_json FROM orchestration_v2_projection_nodes
             WHERE run_id = ?1 AND status IN ('pending', 'running', 'waiting')
             ORDER BY COALESCE(started_at, ''), node_id",
            run_id,
        )? {
            let id = str_field(&node, "id").unwrap_or_default().to_owned();
            if message_nodes.contains(&id) || delegated_nodes.contains(&id) {
                continue;
            }
            events.push(tag(
                Event::new(thread_id, "node.updated", &now, cancelled(node, &now)),
                Some(&id),
            ));
        }
        for turn in rows(
            connection,
            "SELECT t.payload_json FROM orchestration_v2_projection_provider_turns t
             JOIN orchestration_v2_projection_run_attempts a ON a.attempt_id = t.run_attempt_id
             WHERE a.run_id = ?1 AND t.status IN ('pending', 'running')
             ORDER BY t.provider_thread_id, t.ordinal",
            run_id,
        )? {
            let node = str_field(&turn, "nodeId").map(str::to_owned);
            events.push(tag(
                Event::new(
                    thread_id,
                    "provider-turn.updated",
                    &now,
                    cancelled(turn, &now),
                ),
                node.as_deref(),
            ));
        }
        for mut message in rows(
            connection,
            "SELECT payload_json FROM orchestration_v2_projection_messages
             WHERE run_id = ?1 AND streaming = 1 ORDER BY created_at, message_id",
            run_id,
        )? {
            let node = str_field(&message, "nodeId").map(str::to_owned);
            message["streaming"] = json!(false);
            message["updatedAt"] = json!(now);
            events.push(tag(
                Event::new(thread_id, "message.updated", &now, message),
                node.as_deref(),
            ));
        }
        for item in rows(
            connection,
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE run_id = ?1 AND status IN ('pending', 'running', 'waiting')
             ORDER BY ordinal, turn_item_id",
            run_id,
        )? {
            let node = str_field(&item, "nodeId").map(str::to_owned);
            let kind = str_field(&item, "type");
            if (resume && kind == Some("user_message"))
                || node
                    .as_ref()
                    .is_some_and(|node| message_nodes.contains(node))
                || super::background_note::is_app_owned_delegation(&item)
                // Link, feedback and handoff cards wait on the user and answer by message.
                || matches!(
                    kind,
                    Some("link_request" | "feedback_request" | "handoff_request")
                )
                // The orchestrator queues a steer the provider never reported reading.
                || (kind == Some("user_message")
                    && item["status"] == "pending"
                    && matches!(
                        str_field(&item, "inputIntent"),
                        Some("steer" | "promoted_queued_to_steer")
                    ))
            {
                continue;
            }
            // Cut native subagents do not resume; the continuation restarts them.
            if run["status"] == "waiting"
                || (kind == Some("subagent") && item["origin"] == "provider_native")
            {
                lost.record_item(&item);
            }
            events.push(tag(
                Event::new(
                    thread_id,
                    "turn-item.updated",
                    &now,
                    cancelled_item(item, &now),
                ),
                node.as_deref(),
            ));
        }
        // Queued runs and unsent resumes leave no visible turn behind.
        if run["status"] == "queued" || resume {
            continue;
        }
        let root = str_field(run, "rootNodeId");
        events.push(tag(
            Event::new(
                thread_id,
                "turn-item.updated",
                &now,
                json!({
                    "id": ids::run_signal_item(run_id, "server-recovery"),
                    "threadId": thread_id,
                    "runId": run_id,
                    "nodeId": root,
                    "providerThreadId": run["providerThreadId"],
                    "providerTurnId": null,
                    "nativeItemRef": null,
                    "parentItemId": null,
                    "ordinal": 0,
                    "status": "completed",
                    "title": match trigger {
                        Trigger::Startup => "Server restarted",
                        Trigger::Shutdown => "Server shut down",
                    },
                    "startedAt": now,
                    "completedAt": now,
                    "updatedAt": now,
                    "type": "system_notice",
                    "message": format!(
                        "Cancelled because the server {} before the provider work completed.",
                        trigger.verb()
                    ),
                }),
            ),
            root,
        ));
    }
    // Blocking waits die with their turn; child results wake the parent's continuation as async
    // tasks.
    for task in &subagents {
        let run_id = str_field(task, "runId");
        if task["origin"] != "app_owned"
            || !run_id.is_some_and(|run| cut_runs.contains(run))
            || task["completionWake"] != "settled_only"
        {
            continue;
        }
        let mut woken = task.clone();
        woken["completionWake"] = json!("always");
        woken["updatedAt"] = json!(now);
        events.push(
            Event::new(thread_id, "subagent.updated", &now, woken)
                .run(run_id)
                .node(str_field(task, "id"))
                .driver(str_field(task, "driver"))
                .instance(str_field(task, "providerInstanceId")),
        );
    }

    // Past this point nothing belongs to a run this pass cut: the rest ends leftover state.
    let cut_events = events.len();
    events.extend(lost.cancel_stale_items(connection, thread_id, &cut_runs, &now)?);
    // No provider process survives the server, so nothing else can end these.
    events.extend(orphaned_subagent_events(
        connection,
        &records.thread,
        &subagents,
        &events,
        &now,
    )?);
    for mut provider_thread in rows(connection, OPEN_PROVIDER_THREADS, thread_id)? {
        lost.record_roster(&provider_thread);
        let driver = str_field(&provider_thread, "driver").map(str::to_owned);
        let instance = str_field(&provider_thread, "providerInstanceId").map(str::to_owned);
        if provider_thread["status"] == "active" {
            provider_thread["status"] = json!("idle");
        }
        provider_thread["pendingBackgroundTasks"] = json!([]);
        provider_thread["updatedAt"] = json!(now);
        events.push(
            Event::new(thread_id, "provider-thread.updated", &now, provider_thread)
                .driver(driver.as_deref())
                .instance(instance.as_deref()),
        );
    }
    let mut live_sessions = Vec::new();
    for mut session in rows(connection, OPEN_SESSIONS, thread_id)? {
        let driver = str_field(&session, "driver").map(str::to_owned);
        let instance = str_field(&session, "providerInstanceId").map(str::to_owned);
        if session["status"] != "error" {
            live_sessions.push(session.clone());
            session["status"] = json!("stopped");
            session["lastError"] = Value::Null;
        }
        if session.get("extensionStatuses").is_some() {
            session["extensionStatuses"] = json!([]);
        }
        session["updatedAt"] = json!(now);
        events.push(
            Event::new(thread_id, "provider-session.updated", &now, session)
                .driver(driver.as_deref())
                .instance(instance.as_deref()),
        );
    }
    events.extend(lost.note_events(thread_id, &now));
    for event in &mut events[cut_events..] {
        event.cleanup = true;
    }
    let mut effects = Vec::new();
    if trigger == Trigger::Startup && continue_enabled && !events.is_empty() {
        effects.extend(restart::continuation_effect(
            connection,
            &records,
            &command_id,
        )?);
    }
    Ok(Reconcile {
        command_id,
        events,
        effects,
        resends,
        live_sessions,
    })
}
