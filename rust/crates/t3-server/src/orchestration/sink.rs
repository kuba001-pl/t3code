//! The only writer of orchestration state (`apps/server/src/orchestration-v2/EventSink.ts`): one
//! transaction appends the events, applies them to the projection tables, records the command
//! receipt and enqueues outbox effects, so the log, read model and outbox never disagree.
//!
//! Rows are written exactly as Node writes them (`ProjectionStore.apply`,
//! `OrchestrationEventStore.append`, `EffectOutbox.enqueue`), so either server can open the
//! database the other left behind.

use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};

use super::{parse_payload, str_field};

/// `writeIfRunCurrent` for a start: the run these events set running though Stop settled it.
pub fn restarted_run(
    connection: &Connection,
    events: &[Event],
) -> rusqlite::Result<Option<String>> {
    for event in events {
        if event.kind != "run.updated" || event.payload["status"] != "running" {
            continue;
        }
        let run_id = str_field(&event.payload, "id").unwrap_or_default();
        let ended = connection.query_row(
            "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_runs
               WHERE run_id = ?1 AND status IN ('interrupted', 'cancelled', 'failed'))",
            [run_id],
            |row| row.get(0),
        )?;
        if ended {
            return Ok(Some(run_id.to_owned()));
        }
    }
    Ok(None)
}

/// A domain event (`OrchestrationV2DomainEvent`) before it has a sequence.
#[derive(Debug, Clone)]
pub struct Event {
    pub id: String,
    pub thread_id: String,
    pub kind: &'static str,
    pub run_id: Option<String>,
    pub node_id: Option<String>,
    pub driver: Option<String>,
    pub provider_instance_id: Option<String>,
    /// Ends runtime state no work is driving: the records change, the thread's activity does not.
    pub cleanup: bool,
    /// A steer the provider read at prompt start: its item moves to the end (`moveTurnItemToEnd`).
    pub move_to_end: bool,
    /// A resumed child thread: dropped when the thread is already there.
    pub create_only: bool,
    pub occurred_at: String,
    pub payload: Value,
}

impl Event {
    pub fn new(thread_id: &str, kind: &'static str, occurred_at: &str, payload: Value) -> Self {
        let payload = match kind {
            "run.created" | "run.updated" => super::commands::canonical_run(payload),
            "subagent.updated" => super::delegation::canonical_subagent(payload),
            _ => payload,
        };
        Self {
            id: super::ids::event(),
            thread_id: thread_id.to_owned(),
            kind,
            run_id: None,
            node_id: None,
            driver: None,
            provider_instance_id: None,
            cleanup: false,
            move_to_end: false,
            create_only: false,
            occurred_at: occurred_at.to_owned(),
            payload,
        }
    }

    pub fn run(mut self, run_id: Option<&str>) -> Self {
        self.run_id = run_id.map(str::to_owned);
        self
    }

    pub fn node(mut self, node_id: Option<&str>) -> Self {
        self.node_id = node_id.map(str::to_owned);
        self
    }

    pub fn driver(mut self, driver: Option<&str>) -> Self {
        self.driver = driver.map(str::to_owned);
        self
    }

    pub fn instance(mut self, instance_id: Option<&str>) -> Self {
        self.provider_instance_id = instance_id.map(str::to_owned);
        self
    }

    pub fn cleanup(mut self) -> Self {
        self.cleanup = true;
        self
    }

    pub fn move_to_end(mut self) -> Self {
        self.move_to_end = true;
        self
    }

    pub fn create_only(mut self) -> Self {
        self.create_only = true;
        self
    }

    /// `metadataForV2Event`.
    fn metadata(&self) -> Value {
        let mut metadata = Map::new();
        for (key, value) in [
            ("runId", &self.run_id),
            ("nodeId", &self.node_id),
            ("driver", &self.driver),
            ("providerInstanceId", &self.provider_instance_id),
        ] {
            if let Some(value) = value {
                metadata.insert(key.to_owned(), json!(value));
            }
        }
        if self.cleanup {
            metadata.insert("cleanup".to_owned(), json!(true));
        }
        Value::Object(metadata)
    }

    /// The event as thread streams carry it.
    pub fn wire(&self) -> Value {
        let mut wire = Map::new();
        wire.insert("id".into(), json!(self.id));
        wire.insert("threadId".into(), json!(self.thread_id));
        if let Value::Object(metadata) = self.metadata() {
            wire.extend(metadata);
        }
        wire.insert("occurredAt".into(), json!(self.occurred_at));
        wire.insert("type".into(), json!(self.kind));
        wire.insert("payload".into(), self.payload.clone());
        Value::Object(wire)
    }

    /// Entity key for coalescing superseded snapshots (`ProviderCommitBatch`).
    pub fn entity_key(&self) -> Option<String> {
        let id = str_field(&self.payload, "id")?;
        Some(format!("{}:{id}", self.kind))
    }
}

#[derive(Debug, Clone)]
pub struct Stored {
    pub sequence: i64,
    pub event: Event,
}

/// An outbox row (`PendingOrchestrationEffectV2`).
#[derive(Debug, Clone)]
pub struct Effect {
    pub id: String,
    pub command_id: String,
    pub thread_id: String,
    pub request: Value,
}

/// A client or internal command, recorded with a receipt so a retry replays its result.
pub struct CommandMeta<'a> {
    pub command_id: &'a str,
    pub command_type: &'a str,
    pub thread_id: &'a str,
    pub accepted_at: &'a str,
}

#[derive(Debug, thiserror::Error)]
pub enum SinkError {
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error("{0}")]
    Conflict(String),
}

pub enum Outcome {
    Committed(Vec<Stored>),
    /// The command id already has a receipt; its original result sequence.
    Replayed(i64),
}

/// The receipt of a command that already ran, checked before deciding it again.
pub fn existing_receipt(
    connection: &Connection,
    command: &CommandMeta<'_>,
) -> Result<Option<i64>, SinkError> {
    let row: Option<(String, String, String, i64, String, Option<String>)> = connection
        .query_row(
            "SELECT aggregate_kind, aggregate_id, command_type, result_sequence, status, error
             FROM orchestration_command_receipts WHERE command_id = ?1",
            [command.command_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()?;
    let Some((kind, aggregate, command_type, sequence, status, error)) = row else {
        return Ok(None);
    };
    if kind != "thread" {
        return Err(SinkError::Conflict(format!(
            "Command {} was already used by a project command.",
            command.command_id
        )));
    }
    if aggregate != command.thread_id || command_type != command.command_type {
        return Err(SinkError::Conflict(format!(
            "Command {} was already used by {command_type} for {aggregate}.",
            command.command_id
        )));
    }
    if status == "rejected" {
        return Err(SinkError::Conflict(
            error.unwrap_or_else(|| "The command was previously rejected.".into()),
        ));
    }
    Ok(Some(sequence))
}

/// `EventSink.commitCommand` (with a command) or `EventSink.write` (provider events).
pub fn commit(
    connection: &Connection,
    command: Option<&CommandMeta<'_>>,
    events: Vec<Event>,
    effects: &[Effect],
) -> Result<Outcome, SinkError> {
    if let Some(command) = command {
        let reserved = connection.execute(
            "INSERT INTO orchestration_command_receipts (command_id, aggregate_kind, aggregate_id,
               command_type, accepted_at, result_sequence, status, error)
             VALUES (?1, 'thread', ?2, ?3, ?4, 0, 'accepted', NULL)
             ON CONFLICT(command_id) DO NOTHING",
            params![
                command.command_id,
                command.thread_id,
                command.command_type,
                command.accepted_at
            ],
        )?;
        if reserved == 0 {
            let sequence = existing_receipt(connection, command)?.unwrap_or_default();
            return Ok(Outcome::Replayed(sequence));
        }
    }
    let events = if command.is_none() {
        keep_answered_questions(connection, events)?
    } else {
        events
    };
    let mut events = normalize_ordinals(connection, follow_subagents(connection, events)?)?;
    for event in &mut events {
        keep_recorded_answer(connection, event)?;
        if event.kind == "turn-item.updated" && event.driver.is_some() {
            super::stored_item::bound(&mut event.payload);
        }
    }
    let mut stored = Vec::with_capacity(events.len());
    for event in events {
        let sequence = append(connection, &event, command.map(|c| c.command_id))?;
        stored.push(Stored { sequence, event });
    }
    for entry in &stored {
        apply(connection, &entry.event)?;
    }
    if let Some(last) = stored.last() {
        connection.execute(
            "INSERT INTO orchestration_v2_projection_metadata (projection_name, schema_version,
               last_sequence, updated_at)
             VALUES ('thread-projections', ?1, ?2, ?3)
             ON CONFLICT(projection_name) DO UPDATE SET schema_version = excluded.schema_version,
               last_sequence = excluded.last_sequence, updated_at = excluded.updated_at",
            params![
                super::PROJECTION_SCHEMA_VERSION,
                last.sequence,
                crate::time::now_iso()
            ],
        )?;
    }
    enqueue(connection, effects)?;
    if let Some(command) = command {
        let sequence = match stored.last() {
            Some(last) => last.sequence,
            None => latest_thread_sequence(connection, command.thread_id)?,
        };
        connection.execute(
            "UPDATE orchestration_command_receipts SET result_sequence = ?2 WHERE command_id = ?1",
            params![command.command_id, sequence],
        )?;
        if stored.is_empty() {
            // Nothing to publish: the receipt answers with the thread's latest sequence.
            return Ok(Outcome::Replayed(sequence));
        }
    }
    Ok(Outcome::Committed(stored))
}

/// `guardUserInputCancellations`: a question answered since the provider read it as pending is not
/// cancelled by that provider's cleanup.
fn keep_answered_questions(
    connection: &Connection,
    events: Vec<Event>,
) -> rusqlite::Result<Vec<Event>> {
    let mut requests = HashSet::new();
    let mut nodes = HashSet::new();
    for event in &events {
        let request = &event.payload;
        if event.kind != "runtime-request.updated"
            || request["kind"] != "user_input"
            || request["status"] != "cancelled"
        {
            continue;
        }
        let current = read_payload(
            connection,
            "orchestration_v2_projection_runtime_requests",
            "runtime_request_id",
            str_field(request, "id").unwrap_or_default(),
        )?;
        // One batch can open and cancel a question, which is then not stored yet.
        let open = current.is_none_or(|current| {
            current["status"] == "pending"
                && current["kind"] == "user_input"
                && current["providerTurnId"] == request["providerTurnId"]
                && current["responseCapability"]["type"] != "message"
        });
        if !open {
            requests.insert(request["id"].to_string());
            nodes.insert(request["nodeId"].to_string());
        }
    }
    if requests.is_empty() {
        return Ok(events);
    }
    let stale = |event: &Event| {
        let payload = &event.payload;
        payload["status"] == "cancelled"
            && match event.kind {
                "runtime-request.updated" => requests.contains(&payload["id"].to_string()),
                "node.updated" => nodes.contains(&payload["id"].to_string()),
                "turn-item.updated" => {
                    payload["type"] == "user_input_request"
                        && requests.contains(&payload["requestId"].to_string())
                }
                _ => false,
            }
    };
    Ok(events.into_iter().filter(|event| !stale(event)).collect())
}

/// `keepRecordedAnswer`: an adapter reports a resolved question from its own copy, which never
/// carries the user's answer.
fn keep_recorded_answer(connection: &Connection, event: &mut Event) -> rusqlite::Result<()> {
    let payload = &mut event.payload;
    let (table, column, key) = match event.kind {
        "runtime-request.updated" if payload["kind"] == "user_input" => (
            "orchestration_v2_projection_runtime_requests",
            "runtime_request_id",
            "answers",
        ),
        "turn-item.updated" if payload["type"] == "user_input_request" => (
            "orchestration_v2_projection_turn_items",
            "turn_item_id",
            "questionAnswer",
        ),
        _ => return Ok(()),
    };
    if payload.get(key).is_some() {
        return Ok(());
    }
    let id = str_field(payload, "id").unwrap_or_default();
    let stored = read_payload(connection, table, column, id)?
        .and_then(|mut stored| stored.get_mut(key).map(Value::take))
        .filter(|answer| {
            !answer.is_null() && (key == "answers" || answer["requestId"] == payload["requestId"])
        });
    if let Some(answer) = stored {
        payload[key] = answer;
    }
    Ok(())
}

pub fn latest_thread_sequence(connection: &Connection, thread_id: &str) -> rusqlite::Result<i64> {
    connection.query_row(
        "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events
         WHERE aggregate_kind = 'thread' AND stream_id = ?1",
        [thread_id],
        |row| row.get(0),
    )
}

/// `OrchestrationEventStore`'s `promptHints`: the sequence of the last event that stored a task's
/// full prompt, per thread, event type and task. Process memory, as in Node, so a restart stores
/// the next prompt in full again.
type PromptHints = (
    std::collections::HashMap<String, i64>,
    std::collections::VecDeque<String>,
);
static PROMPT_HINTS: std::sync::LazyLock<std::sync::Mutex<PromptHints>> =
    std::sync::LazyLock::new(Default::default);
const PROMPT_HINT_LIMIT: usize = 4096;

/// The task a `subagent.updated` or subagent turn item carries, whose prompt repeats.
fn prompt_key(event: &Event) -> Option<(String, String)> {
    let task = match event.kind {
        "subagent.updated" => &event.payload,
        "turn-item.updated" if str_field(&event.payload, "type") == Some("subagent") => {
            &event.payload
        }
        _ => return None,
    };
    let id = str_field(task, "id")?;
    let prompt = str_field(task, "prompt")?.to_owned();
    Some((format!("{}:{}:{id}", event.thread_id, event.kind), prompt))
}

fn append(
    connection: &Connection,
    event: &Event,
    command_id: Option<&str>,
) -> rusqlite::Result<i64> {
    let prompt = prompt_key(event);
    let hint = prompt.as_ref().and_then(|(key, _)| {
        PROMPT_HINTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0
            .get(key)
            .copied()
    });
    // Repeated progress prompts point at the anchor row that stored the prompt in full.
    let payload = match (&prompt, hint) {
        (Some((_, prompt)), Some(hint)) => {
            let anchored: bool = connection.query_row(
                "SELECT EXISTS (SELECT 1 FROM orchestration_events
                   WHERE sequence = ?1 AND aggregate_kind = 'thread' AND stream_id = ?2
                     AND json_type(payload_json, '$.promptSequence') IS NULL
                     AND json_extract(payload_json, '$.prompt') = ?3)",
                params![hint, event.thread_id, prompt],
                |row| row.get(0),
            )?;
            if anchored {
                let mut compact = event.payload.clone();
                compact["prompt"] = json!("");
                compact["promptSequence"] = json!(hint);
                compact
            } else {
                event.payload.clone()
            }
        }
        _ => event.payload.clone(),
    };
    let stores_full_prompt = payload.get("promptSequence").is_none();
    let sequence = connection.query_row(
        "INSERT INTO orchestration_events (event_id, aggregate_kind, stream_id, stream_version,
           event_type, occurred_at, command_id, causation_event_id, correlation_id, actor_kind,
           payload_json, metadata_json, application_event_version)
         VALUES (?1, 'thread', ?2,
           COALESCE((SELECT MAX(stream_version) + 1 FROM orchestration_events
                     WHERE aggregate_kind = 'thread' AND stream_id = ?2), 0),
           ?3, ?4, ?5, NULL, ?5, 'server', ?6, ?7, 2)
         RETURNING sequence",
        params![
            event.id,
            event.thread_id,
            event.kind,
            event.occurred_at,
            command_id,
            payload.to_string(),
            event.metadata().to_string(),
        ],
        |row| row.get(0),
    )?;
    if let Some((key, _)) = prompt {
        let mut hints = PROMPT_HINTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (map, order) = &mut *hints;
        let anchor = match hint {
            Some(hint) if !stores_full_prompt => hint,
            _ => sequence,
        };
        if map.insert(key.clone(), anchor).is_some() {
            order.retain(|k| k != &key);
        }
        order.push_back(key);
        if map.len() > PROMPT_HINT_LIMIT
            && let Some(oldest) = order.pop_front()
        {
            map.remove(&oldest);
        }
    }
    Ok(sequence)
}

fn enqueue(connection: &Connection, effects: &[Effect]) -> rusqlite::Result<()> {
    let now = crate::time::now_iso();
    for effect in effects {
        let effect_type = str_field(&effect.request, "type").unwrap_or_default();
        connection.execute(
            "INSERT INTO orchestration_v2_effect_outbox (effect_id, command_id, thread_id,
               effect_type, payload_json, status, attempt_count, available_at, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'pending', 0, ?6, ?6, ?6)
             ON CONFLICT(effect_id) DO NOTHING",
            params![
                effect.id,
                effect.command_id,
                effect.thread_id,
                effect_type,
                effect.request.to_string(),
                now
            ],
        )?;
    }
    Ok(())
}

/// What `ProviderEventIngestor` adds for a provider's own subagents: a child thread that already
/// exists is kept, follows the model its subagent reports (`syncSubagentThreadModel`), and leaves
/// the settled list when its parent resumes the task (`unsettleResumedSubagentThread`).
fn follow_subagents(connection: &Connection, events: Vec<Event>) -> rusqlite::Result<Vec<Event>> {
    let is_child = |event: &Event| {
        event.kind == "thread.created"
            && event.driver.is_some()
            && event.payload["lineage"]["relationshipToParent"] == "subagent"
    };
    let is_task = |event: &Event| {
        event.kind == "subagent.updated" && event.payload["origin"] == "provider_native"
    };
    if !events.iter().any(|event| is_child(event) || is_task(event)) {
        return Ok(events);
    }
    let stored = |id: &str| {
        read_payload(
            connection,
            "orchestration_v2_projection_threads",
            "thread_id",
            id,
        )
    };
    let mut written: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
    let mut followed = Vec::with_capacity(events.len());
    for mut event in events {
        if is_child(&event) {
            let existing = match written.get(&event.thread_id) {
                Some(thread) => Some(thread.clone()),
                None => stored(&event.thread_id)?,
            };
            if let Some(mut existing) = existing {
                let offered = &event.payload;
                let same = existing["title"] == offered["title"]
                    && super::switch::same_selection(
                        &existing["modelSelection"],
                        &offered["modelSelection"],
                    );
                if event.create_only || same {
                    continue;
                }
                existing["title"] = offered["title"].clone();
                existing["modelSelection"] = offered["modelSelection"].clone();
                existing["updatedAt"] = json!(event.occurred_at);
                event.kind = "thread.metadata-updated";
                event.payload = existing;
            }
        }
        if event.kind.starts_with("thread.") {
            written.insert(event.thread_id.clone(), event.payload.clone());
        }
        if !is_task(&event) {
            followed.push(event);
            continue;
        }
        let task = event.payload.clone();
        let (run_id, driver, instance) = (
            event.run_id.clone(),
            event.driver.clone(),
            event.provider_instance_id.clone(),
        );
        followed.push(event);
        let Some(child_id) = str_field(&task, "childThreadId") else {
            continue;
        };
        let thread = match written.get(child_id) {
            Some(thread) => Some(thread.clone()),
            None => stored(child_id)?,
        };
        let Some(mut thread) = thread else {
            continue;
        };
        let now = crate::time::now_iso();
        let root = match &run_id {
            Some(run_id) => read_payload(
                connection,
                "orchestration_v2_projection_runs",
                "run_id",
                run_id,
            )?
            .and_then(|run| str_field(&run, "rootNodeId").map(str::to_owned)),
            None => None,
        };
        let mut change = |thread: &mut Value, kind: &'static str| {
            thread["updatedAt"] = json!(now);
            written.insert(child_id.to_owned(), thread.clone());
            followed.push(
                Event::new(child_id, kind, &now, thread.clone())
                    .run(run_id.as_deref())
                    .node(root.as_deref())
                    .driver(driver.as_deref())
                    .instance(instance.as_deref()),
            );
        };
        let current = &thread["modelSelection"];
        let model = &task["model"];
        let reported = match task.get("modelSelection").filter(|value| value.is_object()) {
            Some(selection) => selection.clone(),
            None if model.is_null() || *model == current["model"] => current.clone(),
            None => json!({"instanceId": current["instanceId"], "model": model}),
        };
        if !super::switch::same_selection(current, &reported) {
            thread["modelSelection"] = reported;
            change(&mut thread, "thread.model-selection-updated");
        }
        // Settled after the work started means the user settled it mid-task; keep that.
        let resumed = matches!(
            str_field(&task, "status"),
            Some("pending" | "running" | "waiting")
        ) && thread["settledOverride"] == "settled"
            && str_field(&thread, "settledAt")
                .zip(str_field(&task, "startedAt"))
                .is_some_and(|(settled, started)| settled <= started);
        if resumed {
            thread["settledOverride"] = Value::Null;
            thread["settledAt"] = Value::Null;
            thread["unsettledAt"] = json!(now);
            change(&mut thread, "thread.unsettled");
        }
    }
    Ok(followed)
}

/// `TurnItemPositionStore.normalize`: each turn item gets a stable timeline position inside its
/// run's range (`runOrdinal * 1_000_000 + n`).
fn normalize_ordinals(connection: &Connection, events: Vec<Event>) -> rusqlite::Result<Vec<Event>> {
    let run_ordinals: std::collections::HashMap<String, i64> = events
        .iter()
        .filter(|e| e.kind == "run.created" || e.kind == "run.updated")
        .filter_map(|e| {
            Some((
                str_field(&e.payload, "id")?.to_owned(),
                e.payload.get("ordinal")?.as_i64()?,
            ))
        })
        .collect();
    events
        .into_iter()
        .map(|mut event| {
            if event.kind == "turn-item.updated" {
                let run_id = str_field(&event.payload, "runId").map(str::to_owned);
                let run_ordinal = run_id.as_ref().and_then(|id| run_ordinals.get(id).copied());
                let ordinal = allocate_position(
                    connection,
                    &event.thread_id,
                    str_field(&event.payload, "id").unwrap_or_default(),
                    run_id.as_deref(),
                    run_ordinal,
                    str_field(&event.payload, "status") == Some("pending"),
                    event.move_to_end,
                )?;
                event.payload["ordinal"] = json!(ordinal);
            }
            Ok(event)
        })
        .collect()
}

pub fn allocate_position(
    connection: &Connection,
    thread_id: &str,
    item_id: &str,
    run_id: Option<&str>,
    run_ordinal: Option<i64>,
    keep_existing: bool,
    move_to_end: bool,
) -> rusqlite::Result<i64> {
    let existing: Option<i64> = connection
        .query_row(
            "SELECT ordinal FROM orchestration_v2_turn_item_positions
             WHERE thread_id = ?1 AND turn_item_id = ?2",
            params![thread_id, item_id],
            |row| row.get(0),
        )
        .optional()?;
    let run_ordinal = match (run_ordinal, run_id) {
        (Some(ordinal), _) => Some(ordinal),
        (None, Some(run_id)) => connection
            .query_row(
                "SELECT ordinal FROM orchestration_v2_projection_runs
                 WHERE thread_id = ?1 AND run_id = ?2",
                params![thread_id, run_id],
                |row| row.get(0),
            )
            .optional()?,
        (None, None) => None,
    };
    let lower = run_ordinal.map_or(0, |ordinal| ordinal * 1_000_000);
    let upper = run_ordinal.map_or(999_999, |_| lower + 999_999);
    if let Some(current) = existing {
        if !move_to_end
            && (keep_existing || run_ordinal.is_none() || (lower..=upper).contains(&current))
        {
            return Ok(current);
        }
        connection.execute(
            "UPDATE orchestration_v2_turn_item_positions SET ordinal = (
               SELECT CASE WHEN MAX(ordinal) = ?3 THEN ?3 ELSE COALESCE(MAX(ordinal), ?4) + 1 END
               FROM orchestration_v2_turn_item_positions
               WHERE thread_id = ?1 AND ordinal >= ?4 AND ordinal <= ?5)
             WHERE thread_id = ?1 AND turn_item_id = ?2",
            params![thread_id, item_id, current, lower, upper],
        )?;
    } else {
        connection.execute(
            "INSERT INTO orchestration_v2_turn_item_positions (thread_id, turn_item_id, ordinal)
             SELECT ?1, ?2, COALESCE(MAX(ordinal), ?3) + 1
             FROM orchestration_v2_turn_item_positions
             WHERE thread_id = ?1 AND ordinal >= ?3 AND ordinal <= ?4
             ON CONFLICT(thread_id, turn_item_id) DO NOTHING",
            params![thread_id, item_id, lower, upper],
        )?;
    }
    connection.query_row(
        "SELECT ordinal FROM orchestration_v2_turn_item_positions
         WHERE thread_id = ?1 AND turn_item_id = ?2",
        params![thread_id, item_id],
        |row| row.get(0),
    )
}

/// `TurnItemPositionStore.allocate` with `placement: "run_start"`: the run's unused first slot,
/// ahead of its items, or the next slot once it is taken. A reserved position survives the
/// item's later write.
pub fn allocate_run_start_position(
    connection: &Connection,
    thread_id: &str,
    item_id: &str,
    run_ordinal: i64,
) -> rusqlite::Result<i64> {
    let lower = run_ordinal * 1_000_000;
    let upper = lower + 999_999;
    connection.execute(
        "INSERT INTO orchestration_v2_turn_item_positions (thread_id, turn_item_id, ordinal)
         SELECT ?1, ?2, CASE WHEN COALESCE(MIN(ordinal), ?4) > ?3 THEN ?3 ELSE MAX(ordinal) + 1 END
         FROM orchestration_v2_turn_item_positions
         WHERE thread_id = ?1 AND ordinal >= ?3 AND ordinal <= ?4
         ON CONFLICT(thread_id, turn_item_id) DO NOTHING",
        params![thread_id, item_id, lower, upper],
    )?;
    connection.query_row(
        "SELECT ordinal FROM orchestration_v2_turn_item_positions
         WHERE thread_id = ?1 AND turn_item_id = ?2",
        params![thread_id, item_id],
        |row| row.get(0),
    )
}

fn text(payload: &Value, key: &str) -> Option<String> {
    str_field(payload, key).map(str::to_owned)
}

fn int(payload: &Value, key: &str) -> Option<i64> {
    payload.get(key).and_then(Value::as_i64)
}

fn bool_int(payload: &Value, key: &str) -> i64 {
    i64::from(payload.get(key).and_then(Value::as_bool) == Some(true))
}

/// Events that rewrite the whole thread row, or only touch sessions, leave `updatedAt` alone.
fn touches_thread(kind: &str) -> bool {
    !(kind.starts_with("thread.") || kind.starts_with("provider-session."))
}

/// `keepRecordedRunField` / `keepRecordedRunOutput`: a lifecycle write carries the run as it
/// was read, so fields other writes own (the completion cohort, cut background work, the
/// explicit-queue mark, a submitted output) keep their recorded value when it leaves them out.
static KEEP_RECORDED_RUN_FIELDS: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    let keep = |payload: String, path: &str| {
        format!(
            "CASE WHEN json_type(excluded.payload_json, '{path}') IS NULL
               AND json_type(orchestration_v2_projection_runs.payload_json, '{path}') IS NOT NULL
             THEN json_set({payload}, '{path}', orchestration_v2_projection_runs.payload_json -> '{path}')
             ELSE {payload} END"
        )
    };
    let fields = keep(
        keep(
            keep("excluded.payload_json".into(), "$.delegatedCompletion"),
            "$.restartCancelledBackgroundWork",
        ),
        "$.explicitQueue",
    );
    format!(
        "CASE WHEN json_type(orchestration_v2_projection_runs.payload_json, '$.output') IS NOT NULL
         THEN json_set({fields}, '$.output',
           json_extract(orchestration_v2_projection_runs.payload_json, '$.output'))
         ELSE {fields} END"
    )
});

/// `ProjectionStore.apply` for the event types this server emits.
pub fn apply(connection: &Connection, event: &Event) -> rusqlite::Result<()> {
    if event.kind == "thread.pull-request-link-updated" {
        // A link alone: the row takes it in place of the stored one.
        let Ok(mut thread) = super::mutations::load_thread(connection, &event.thread_id) else {
            return Ok(());
        };
        super::pr_watch::apply_link_update(&mut thread, &event.payload);
        let mut synced = event.clone();
        synced.kind = "thread.pull-request-synced";
        synced.payload = super::mutations::canonical_thread(thread);
        return apply(connection, &synced);
    }
    if event.kind == "thread.visit-recorded" {
        // A partial payload: the row takes the visit merged into the stored thread.
        let Ok(mut thread) = super::mutations::load_thread(connection, &event.thread_id) else {
            return Ok(());
        };
        super::mutations::apply_visit(&mut thread, &event.payload);
        let mut visited = event.clone();
        visited.kind = "thread.visited";
        visited.payload = super::mutations::canonical_thread(thread);
        return apply(connection, &visited);
    }
    let p = &event.payload;
    let json = p.to_string();
    match event.kind {
        kind if kind.starts_with("thread.") => {
            if kind == "thread.settled" {
                super::settle_scripts::queue_with_settlement(connection, p)?;
            }
            connection.execute(
                "INSERT INTO orchestration_v2_projection_threads (thread_id, project_id, title,
                   default_provider, provider_instance_id, runtime_mode, interaction_mode,
                   active_provider_thread_id, created_at, updated_at, archived_at, deleted_at,
                   payload_json)
                 VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                 ON CONFLICT(thread_id) DO UPDATE SET project_id = excluded.project_id,
                   title = excluded.title, default_provider = excluded.default_provider,
                   provider_instance_id = excluded.provider_instance_id,
                   runtime_mode = excluded.runtime_mode, interaction_mode = excluded.interaction_mode,
                   active_provider_thread_id = excluded.active_provider_thread_id,
                   created_at = excluded.created_at, updated_at = excluded.updated_at,
                   archived_at = excluded.archived_at, deleted_at = excluded.deleted_at,
                   payload_json = excluded.payload_json",
                params![
                    text(p, "id"),
                    text(p, "projectId"),
                    text(p, "title"),
                    text(p, "providerInstanceId"),
                    text(p, "runtimeMode"),
                    text(p, "interactionMode"),
                    text(p, "activeProviderThreadId"),
                    text(p, "createdAt"),
                    text(p, "updatedAt"),
                    text(p, "archivedAt"),
                    text(p, "deletedAt"),
                    json
                ],
            )?;
            if event.kind == "thread.created" && str_field(&p["forkedFrom"], "type") == Some("run")
            {
                connection.execute(
                    "UPDATE orchestration_v2_projection_threads
                     SET fork_run_ids_json = (
                       SELECT json_group_array(run_id) FROM orchestration_v2_projection_runs
                       WHERE thread_id = ?2
                         AND ordinal <= (SELECT ordinal FROM orchestration_v2_projection_runs
                                         WHERE thread_id = ?2 AND run_id = ?3)
                         AND status <> 'rolled_back')
                     WHERE thread_id = ?1 AND fork_run_ids_json IS NULL",
                    params![
                        event.thread_id,
                        text(&p["forkedFrom"], "threadId"),
                        text(&p["forkedFrom"], "runId")
                    ],
                )?;
            }
        }
        "provider-session.detached" => {
            connection.execute(
                "DELETE FROM orchestration_v2_projection_provider_session_bindings
                 WHERE provider_session_id = ?1 AND thread_id = ?2",
                params![text(p, "providerSessionId"), event.thread_id],
            )?;
        }
        "context-transfer.created" | "context-transfer.updated" => {
            connection.execute(
                "INSERT INTO orchestration_v2_projection_context_transfers (context_transfer_id,
                   source_thread_id, target_thread_id, target_run_id, type, status, updated_at,
                   payload_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(context_transfer_id) DO UPDATE SET
                   source_thread_id = excluded.source_thread_id,
                   target_thread_id = excluded.target_thread_id,
                   target_run_id = excluded.target_run_id, type = excluded.type,
                   status = excluded.status, updated_at = excluded.updated_at,
                   payload_json = excluded.payload_json",
                params![
                    text(p, "id"),
                    text(p, "sourceThreadId"),
                    text(p, "targetThreadId"),
                    text(p, "targetRunId"),
                    text(p, "type"),
                    text(p, "status"),
                    text(p, "updatedAt"),
                    json
                ],
            )?;
        }
        "run.created" | "run.updated" => {
            connection.execute(
                &format!(
                    "INSERT INTO orchestration_v2_projection_runs (run_id, thread_id, ordinal, provider,
                   provider_instance_id, provider_thread_id, status, requested_at, completed_at,
                   payload_json)
                 VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(run_id) DO UPDATE SET thread_id = excluded.thread_id,
                   ordinal = excluded.ordinal, provider = excluded.provider,
                   provider_instance_id = excluded.provider_instance_id,
                   provider_thread_id = excluded.provider_thread_id, status = excluded.status,
                   requested_at = excluded.requested_at, completed_at = excluded.completed_at,
                   payload_json = {}",
                    *KEEP_RECORDED_RUN_FIELDS
                ),
                params![
                    text(p, "id"),
                    text(p, "threadId"),
                    int(p, "ordinal"),
                    text(p, "providerInstanceId"),
                    text(p, "providerThreadId"),
                    text(p, "status"),
                    text(p, "requestedAt"),
                    text(p, "completedAt"),
                    json
                ],
            )?;
        }
        "run-attempt.created" | "run-attempt.updated" => {
            connection.execute(
                "INSERT INTO orchestration_v2_projection_run_attempts (attempt_id, thread_id, run_id,
                   attempt_ordinal, root_node_id, provider, provider_instance_id, provider_thread_id,
                   provider_turn_id, status, payload_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(attempt_id) DO UPDATE SET thread_id = excluded.thread_id,
                   run_id = excluded.run_id, attempt_ordinal = excluded.attempt_ordinal,
                   root_node_id = excluded.root_node_id, provider = excluded.provider,
                   provider_instance_id = excluded.provider_instance_id,
                   provider_thread_id = excluded.provider_thread_id,
                   provider_turn_id = excluded.provider_turn_id, status = excluded.status,
                   payload_json = excluded.payload_json",
                params![
                    text(p, "id"),
                    event.thread_id,
                    text(p, "runId"),
                    int(p, "attemptOrdinal"),
                    text(p, "rootNodeId"),
                    text(p, "providerInstanceId"),
                    text(p, "providerThreadId"),
                    text(p, "providerTurnId"),
                    text(p, "status"),
                    json
                ],
            )?;
        }
        "node.updated" => {
            connection.execute(
                "INSERT INTO orchestration_v2_projection_nodes (node_id, thread_id, run_id,
                   parent_node_id, root_node_id, kind, status, provider_thread_id, provider_turn_id,
                   started_at, completed_at, payload_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                 ON CONFLICT(node_id) DO UPDATE SET thread_id = excluded.thread_id,
                   run_id = excluded.run_id, parent_node_id = excluded.parent_node_id,
                   root_node_id = excluded.root_node_id, kind = excluded.kind,
                   status = excluded.status, provider_thread_id = excluded.provider_thread_id,
                   provider_turn_id = excluded.provider_turn_id, started_at = excluded.started_at,
                   completed_at = excluded.completed_at, payload_json = excluded.payload_json",
                params![
                    text(p, "id"),
                    text(p, "threadId"),
                    text(p, "runId"),
                    text(p, "parentNodeId"),
                    text(p, "rootNodeId"),
                    text(p, "kind"),
                    text(p, "status"),
                    text(p, "providerThreadId"),
                    text(p, "providerTurnId"),
                    text(p, "startedAt"),
                    text(p, "completedAt"),
                    json
                ],
            )?;
        }
        "run.output-submitted" => {
            // Only this field changes, so a concurrent lifecycle write is never regressed.
            connection.execute(
                "UPDATE orchestration_v2_projection_runs
                 SET payload_json = json_set(payload_json, '$.output', json(?1))
                 WHERE run_id = ?2 AND thread_id = ?3",
                params![p["output"].to_string(), text(p, "runId"), event.thread_id],
            )?;
        }
        "run.background-work-cancelled" => {
            // Only this field changes, so a concurrent lifecycle write is never regressed.
            connection.execute(
                "UPDATE orchestration_v2_projection_runs
                 SET payload_json = json_set(payload_json, '$.restartCancelledBackgroundWork',
                   json(?1))
                 WHERE run_id = ?2 AND thread_id = ?3",
                params![
                    p["restartCancelledBackgroundWork"].to_string(),
                    text(p, "runId"),
                    event.thread_id
                ],
            )?;
        }
        "subagent.updated" => {
            connection.execute(
                "INSERT INTO orchestration_v2_projection_subagents (subagent_id, thread_id, run_id,
                   parent_node_id, provider, driver, provider_instance_id, provider_thread_id,
                   child_thread_id, origin, status, started_at, completed_at, updated_at,
                   completion_delivery_state, payload_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?5, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
                 ON CONFLICT(subagent_id) DO UPDATE SET thread_id = excluded.thread_id,
                   run_id = excluded.run_id, parent_node_id = excluded.parent_node_id,
                   provider = excluded.provider, driver = excluded.driver,
                   provider_instance_id = excluded.provider_instance_id,
                   provider_thread_id = excluded.provider_thread_id,
                   child_thread_id = excluded.child_thread_id, origin = excluded.origin,
                   status = excluded.status, started_at = excluded.started_at,
                   completed_at = excluded.completed_at, updated_at = excluded.updated_at,
                   completion_delivery_state = COALESCE(excluded.completion_delivery_state,
                     orchestration_v2_projection_subagents.completion_delivery_state),
                   payload_json = CASE
                     WHEN json_type(excluded.payload_json, '$.completionDelivery') IS NULL
                       AND json_type(orchestration_v2_projection_subagents.payload_json,
                         '$.completionDelivery') IS NOT NULL
                     THEN json_set(excluded.payload_json, '$.completionDelivery',
                       json_extract(orchestration_v2_projection_subagents.payload_json,
                         '$.completionDelivery'))
                     ELSE excluded.payload_json
                   END",
                params![
                    text(p, "id"),
                    text(p, "threadId"),
                    text(p, "runId"),
                    text(p, "parentNodeId"),
                    text(p, "providerInstanceId"),
                    text(p, "driver"),
                    text(p, "providerThreadId"),
                    text(p, "childThreadId"),
                    text(p, "origin"),
                    text(p, "status"),
                    text(p, "startedAt"),
                    text(p, "completedAt"),
                    text(p, "updatedAt"),
                    text(&p["completionDelivery"], "state"),
                    json
                ],
            )?;
        }
        "provider-session.attached" | "provider-session.updated" => {
            connection.execute(
                "INSERT INTO orchestration_v2_projection_provider_sessions (provider_session_id,
                   thread_id, provider, driver, provider_instance_id, status, updated_at, payload_json)
                 VALUES (?1, ?2, ?3, ?4, ?3, ?5, ?6, ?7)
                 ON CONFLICT(provider_session_id) DO UPDATE SET thread_id = excluded.thread_id,
                   provider = excluded.provider, driver = excluded.driver,
                   provider_instance_id = excluded.provider_instance_id, status = excluded.status,
                   updated_at = excluded.updated_at, payload_json = excluded.payload_json",
                params![
                    text(p, "id"),
                    event.thread_id,
                    text(p, "providerInstanceId"),
                    text(p, "driver"),
                    text(p, "status"),
                    text(p, "updatedAt"),
                    session_row(p).to_string()
                ],
            )?;
            if event.kind == "provider-session.attached" {
                connection.execute(
                    "INSERT OR IGNORE INTO orchestration_v2_projection_provider_session_bindings
                       (provider_session_id, thread_id) VALUES (?1, ?2)",
                    params![text(p, "id"), event.thread_id],
                )?;
            }
        }
        "provider-thread.updated" => {
            let row =
                attribute_pending_background_tasks(connection, provider_thread_row(p), event)?;
            apply_provider_thread(connection, event, &row.to_string())?;
        }
        "provider-turn.updated" => {
            // A terminal update without usage keeps usage an earlier report stored.
            let mut turn = p.clone();
            if p.get("tokenUsage").is_none()
                && let Some(previous) = read_payload(
                    connection,
                    "orchestration_v2_projection_provider_turns",
                    "provider_turn_id",
                    str_field(p, "id").unwrap_or_default(),
                )?
                && let Some(usage) = previous.get("tokenUsage")
            {
                turn["tokenUsage"] = usage.clone();
            }
            connection.execute(
                "INSERT INTO orchestration_v2_projection_provider_turns (provider_turn_id, thread_id,
                   provider_thread_id, node_id, run_attempt_id, ordinal, status, started_at,
                   completed_at, payload_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(provider_turn_id) DO UPDATE SET thread_id = excluded.thread_id,
                   provider_thread_id = excluded.provider_thread_id, node_id = excluded.node_id,
                   run_attempt_id = excluded.run_attempt_id, ordinal = excluded.ordinal,
                   status = excluded.status, started_at = excluded.started_at,
                   completed_at = excluded.completed_at, payload_json = excluded.payload_json",
                params![
                    text(&turn, "id"),
                    event.thread_id,
                    text(&turn, "providerThreadId"),
                    text(&turn, "nodeId"),
                    text(&turn, "runAttemptId"),
                    int(&turn, "ordinal"),
                    text(&turn, "status"),
                    text(&turn, "startedAt"),
                    text(&turn, "completedAt"),
                    turn.to_string()
                ],
            )?;
        }
        "runtime-request.updated" => {
            connection.execute(
                "INSERT INTO orchestration_v2_projection_runtime_requests (runtime_request_id,
                   thread_id, node_id, provider_turn_id, kind, status, created_at, resolved_at,
                   payload_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(runtime_request_id) DO UPDATE SET thread_id = excluded.thread_id,
                   node_id = excluded.node_id, provider_turn_id = excluded.provider_turn_id,
                   kind = excluded.kind, status = excluded.status, created_at = excluded.created_at,
                   resolved_at = excluded.resolved_at, payload_json = excluded.payload_json",
                params![
                    text(p, "id"),
                    event.thread_id,
                    text(p, "nodeId"),
                    text(p, "providerTurnId"),
                    text(p, "kind"),
                    text(p, "status"),
                    text(p, "createdAt"),
                    text(p, "resolvedAt"),
                    json
                ],
            )?;
        }
        "message.updated" => {
            let streaming = p.get("streaming").and_then(Value::as_bool) == Some(true);
            connection.execute(
                "INSERT INTO orchestration_v2_projection_messages (message_id, thread_id, run_id,
                   node_id, role, streaming, created_at, updated_at, payload_json, search_text)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(message_id) DO UPDATE SET thread_id = excluded.thread_id,
                   run_id = excluded.run_id, node_id = excluded.node_id, role = excluded.role,
                   streaming = excluded.streaming, created_at = excluded.created_at,
                   updated_at = excluded.updated_at, payload_json = excluded.payload_json,
                   search_text = excluded.search_text",
                params![
                    text(p, "id"),
                    text(p, "threadId"),
                    text(p, "runId"),
                    text(p, "nodeId"),
                    text(p, "role"),
                    i64::from(streaming),
                    text(p, "createdAt"),
                    text(p, "updatedAt"),
                    json,
                    (!streaming)
                        .then(|| p.get("text").and_then(Value::as_str))
                        .flatten()
                        .and_then(crate::orchestration::search::text::readable_search_text)
                ],
            )?;
        }
        "context-handoff.updated" => {
            connection.execute(
                "INSERT INTO orchestration_v2_projection_context_handoffs (context_handoff_id,
                   thread_id, target_run_id, to_provider_thread_id, strategy, status, updated_at,
                   payload_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(context_handoff_id) DO UPDATE SET thread_id = excluded.thread_id,
                   target_run_id = excluded.target_run_id,
                   to_provider_thread_id = excluded.to_provider_thread_id,
                   strategy = excluded.strategy, status = excluded.status,
                   updated_at = excluded.updated_at, payload_json = excluded.payload_json",
                params![
                    text(p, "id"),
                    text(p, "threadId"),
                    text(p, "targetRunId"),
                    text(p, "toProviderThreadId"),
                    text(p, "strategy"),
                    text(p, "status"),
                    text(p, "updatedAt"),
                    json
                ],
            )?;
        }
        "plan.updated" => {
            connection.execute(
                "INSERT INTO orchestration_v2_projection_plans (plan_id, thread_id, run_id, node_id,
                   kind, status, payload_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(plan_id) DO UPDATE SET thread_id = excluded.thread_id,
                   run_id = excluded.run_id, node_id = excluded.node_id, kind = excluded.kind,
                   status = excluded.status, payload_json = excluded.payload_json",
                params![
                    text(p, "id"),
                    text(p, "threadId"),
                    text(p, "runId"),
                    text(p, "nodeId"),
                    text(p, "kind"),
                    text(p, "status"),
                    json
                ],
            )?;
        }
        "turn-item.updated" => {
            connection.execute(
                "INSERT INTO orchestration_v2_projection_turn_items (turn_item_id, thread_id, run_id,
                   node_id, provider_thread_id, provider_turn_id, parent_item_id, ordinal, type,
                   status, updated_at, payload_json, inline_work_output)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 0)
                 ON CONFLICT(turn_item_id) DO UPDATE SET thread_id = excluded.thread_id,
                   run_id = excluded.run_id, node_id = excluded.node_id,
                   provider_thread_id = excluded.provider_thread_id,
                   provider_turn_id = excluded.provider_turn_id,
                   parent_item_id = excluded.parent_item_id, ordinal = excluded.ordinal,
                   type = excluded.type, status = excluded.status, updated_at = excluded.updated_at,
                   payload_json = excluded.payload_json,
                   inline_work_output = excluded.inline_work_output",
                params![
                    text(p, "id"),
                    text(p, "threadId"),
                    text(p, "runId"),
                    text(p, "nodeId"),
                    text(p, "providerThreadId"),
                    text(p, "providerTurnId"),
                    text(p, "parentItemId"),
                    int(p, "ordinal"),
                    text(p, "type"),
                    text(p, "status"),
                    text(p, "updatedAt"),
                    json
                ],
            )?;
        }
        "checkpoint-scope.created" => {
            connection.execute(
                "INSERT INTO orchestration_v2_projection_checkpoint_scopes (scope_id, thread_id,
                   run_id, node_id, provider_thread_id, kind, ordinal_within_parent,
                   advances_app_run_count, created_at, payload_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(scope_id) DO UPDATE SET thread_id = excluded.thread_id,
                   run_id = excluded.run_id, node_id = excluded.node_id,
                   provider_thread_id = excluded.provider_thread_id, kind = excluded.kind,
                   ordinal_within_parent = excluded.ordinal_within_parent,
                   advances_app_run_count = excluded.advances_app_run_count,
                   created_at = excluded.created_at, payload_json = excluded.payload_json",
                params![
                    text(p, "id"),
                    text(p, "threadId"),
                    text(p, "runId"),
                    text(p, "nodeId"),
                    text(p, "providerThreadId"),
                    text(p, "kind"),
                    int(p, "ordinalWithinParent"),
                    bool_int(p, "advancesAppRunCount"),
                    text(p, "createdAt"),
                    json
                ],
            )?;
        }
        "checkpoint.captured" => {
            connection.execute(
                "INSERT INTO orchestration_v2_projection_checkpoints (checkpoint_id, thread_id,
                   scope_id, run_id, node_id, ordinal_within_scope, app_run_ordinal, status,
                   captured_at, payload_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(checkpoint_id) DO UPDATE SET thread_id = excluded.thread_id,
                   scope_id = excluded.scope_id, run_id = excluded.run_id,
                   node_id = excluded.node_id, ordinal_within_scope = excluded.ordinal_within_scope,
                   app_run_ordinal = excluded.app_run_ordinal, status = excluded.status,
                   captured_at = excluded.captured_at, payload_json = excluded.payload_json",
                params![
                    text(p, "id"),
                    text(p, "threadId"),
                    text(p, "scopeId"),
                    text(p, "runId"),
                    text(p, "nodeId"),
                    int(p, "ordinalWithinScope"),
                    int(p, "appRunOrdinal"),
                    text(p, "status"),
                    text(p, "capturedAt"),
                    json
                ],
            )?;
        }
        _ => {}
    }
    if touches_thread(event.kind) && !event.cleanup {
        connection.execute(
            "UPDATE orchestration_v2_projection_threads
             SET updated_at = ?2, payload_json = json_set(payload_json, '$.updatedAt', ?2)
             WHERE thread_id = ?1",
            params![event.thread_id, event.occurred_at],
        )?;
    }
    Ok(())
}

fn apply_provider_thread(
    connection: &Connection,
    event: &Event,
    json: &str,
) -> rusqlite::Result<()> {
    let p = &event.payload;
    connection.execute(
        "INSERT INTO orchestration_v2_projection_provider_threads (provider_thread_id, thread_id,
           owner_node_id, provider, driver, provider_instance_id, provider_session_id, status,
           first_run_ordinal, last_run_ordinal, updated_at, payload_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?4, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(provider_thread_id) DO UPDATE SET thread_id = excluded.thread_id,
           owner_node_id = excluded.owner_node_id, provider = excluded.provider,
           driver = excluded.driver, provider_instance_id = excluded.provider_instance_id,
           provider_session_id = excluded.provider_session_id, status = excluded.status,
           first_run_ordinal = excluded.first_run_ordinal,
           last_run_ordinal = excluded.last_run_ordinal, updated_at = excluded.updated_at,
           payload_json = excluded.payload_json",
        params![
            text(p, "id"),
            text(p, "appThreadId"),
            text(p, "ownerNodeId"),
            text(p, "providerInstanceId"),
            text(p, "driver"),
            text(p, "providerSessionId"),
            text(p, "status"),
            int(p, "firstRunOrdinal"),
            int(p, "lastRunOrdinal"),
            text(p, "updatedAt"),
            json
        ],
    )?;
    let placeholder = str_field(p, "status") == Some("not_loaded")
        && p.get("firstRunOrdinal").is_none_or(Value::is_null)
        && p.get("nativeThreadRef").is_none_or(Value::is_null)
        && p.get("providerSessionId").is_none_or(Value::is_null);
    let Some(thread_id) = str_field(p, "appThreadId") else {
        return Ok(());
    };
    if placeholder {
        return Ok(());
    }
    // The thread follows its active provider thread.
    if let Some(mut thread) = read_payload(
        connection,
        "orchestration_v2_projection_threads",
        "thread_id",
        thread_id,
    )? {
        let updated_at = if event.cleanup {
            or_null(&thread, "updatedAt")
        } else {
            or_null(p, "updatedAt")
        };
        thread["activeProviderThreadId"] = or_null(p, "id");
        thread["updatedAt"] = updated_at.clone();
        connection.execute(
            "UPDATE orchestration_v2_projection_threads
             SET active_provider_thread_id = ?2, updated_at = ?3, payload_json = ?4
             WHERE thread_id = ?1",
            params![
                thread_id,
                text(p, "id"),
                updated_at.as_str(),
                thread.to_string()
            ],
        )?;
    }
    Ok(())
}

/// Rows hold the schema-encoded form, which fills the decoding defaults event payloads omit.
pub fn session_row(payload: &Value) -> Value {
    let mut row = payload.clone();
    if row.get("extensionStatuses").is_none() {
        row["extensionStatuses"] = json!([]);
    }
    super::commands::reorder(
        row,
        &[
            "id",
            "driver",
            "providerInstanceId",
            "status",
            "cwd",
            "model",
            "capabilities",
            "extensionStatuses",
            "createdAt",
            "updatedAt",
            "lastError",
        ],
    )
}

/// `attributePendingBackgroundTasks`: adapters resend whole rosters without runs, so a task
/// keeps the run it first appeared under, and a wait that needs the user keeps when it was marked.
fn attribute_pending_background_tasks(
    connection: &Connection,
    mut row: Value,
    event: &Event,
) -> rusqlite::Result<Value> {
    let needs_stamps = |tasks: &Value| {
        tasks.as_array().is_some_and(|tasks| {
            tasks.iter().any(|task| {
                task.get("runId").is_none()
                    || (task["needsUserAction"] == true && task.get("needsUserActionAt").is_none())
            })
        })
    };
    if !needs_stamps(&row["pendingBackgroundTasks"]) {
        return Ok(row);
    }
    let previous = read_payload(
        connection,
        "orchestration_v2_projection_provider_threads",
        "provider_thread_id",
        str_field(&row, "id").unwrap_or_default(),
    )?;
    let known: Vec<Value> = previous
        .as_ref()
        .and_then(|previous| previous["pendingBackgroundTasks"].as_array().cloned())
        .unwrap_or_default();
    if let Some(tasks) = row["pendingBackgroundTasks"].as_array_mut() {
        for task in tasks {
            let prior = known.iter().find(|prior| prior["taskId"] == task["taskId"]);
            let owner = match (task.get("runId"), prior) {
                (Some(run), _) => Some(run.clone()),
                (None, None) => event.run_id.clone().map(Value::from),
                (None, Some(prior)) => prior.get("runId").cloned(),
            };
            let marked_at = (task["needsUserAction"] == true).then(|| {
                task.get("needsUserActionAt")
                    .cloned()
                    .or_else(|| {
                        prior
                            .filter(|prior| prior["needsUserAction"] == true)
                            .and_then(|prior| prior.get("needsUserActionAt").cloned())
                    })
                    .unwrap_or_else(|| json!(event.occurred_at))
            });
            if let Some(owner) = owner {
                task["runId"] = owner;
            }
            if let Some(marked_at) = marked_at {
                task["needsUserActionAt"] = marked_at;
            }
        }
    }
    Ok(row)
}

fn provider_thread_row(payload: &Value) -> Value {
    let mut row = payload.clone();
    if row.get("pendingBackgroundTasks").is_none() {
        row["pendingBackgroundTasks"] = json!([]);
    }
    // The decoding defaults Node's stored rows carry.
    for key in ["contextUsage", "nativeMetadata", "goal"] {
        if row.get(key).is_none() {
            row[key] = Value::Null;
        }
    }
    super::commands::canonical_provider_thread(row)
}

fn or_null(value: &Value, key: &str) -> Value {
    value.get(key).cloned().unwrap_or(Value::Null)
}

/// Whether a later run owns the provider thread `payload` is a row of.
pub fn taken_over(connection: &Connection, payload: &Value) -> bool {
    connection
        .query_row(
            "SELECT 1 FROM orchestration_v2_projection_provider_threads
             WHERE provider_thread_id = ?1 AND last_run_ordinal > ?2",
            params![str_field(payload, "id"), int(payload, "lastRunOrdinal")],
            |_| Ok(()),
        )
        .is_ok()
}

/// One projection row's payload.
pub fn read_payload(
    connection: &Connection,
    table: &str,
    id_column: &str,
    id: &str,
) -> rusqlite::Result<Option<Value>> {
    let text: Option<String> = connection
        .query_row(
            &format!("SELECT payload_json FROM {table} WHERE {id_column} = ?1"),
            [id],
            |row| row.get(0),
        )
        .optional()?;
    text.map(|text| parse_payload(&text)).transpose()
}
