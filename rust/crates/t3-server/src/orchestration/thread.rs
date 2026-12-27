//! One thread's full projection (`ProjectionStore.getThreadSnapshot` → `readCanonicalProjection`
//! with no window), its `visibleTurnItems`, and the wire projection the socket sends to a client
//! that opted into none of the compact forms.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension};
use serde_json::{Map, Value, json};

use super::shell::{decode_app_thread, inherited_run_fork};
use super::wire::{project_context_handoff, project_rewind_checkpoint, turn_item_for_wire};
use super::{default_key, locale_compare, normalize_dates, parse_payload, str_field};
use crate::guest::folding::{Fold, with_deferred_work};
use crate::guest::paging::{Window, bounded_projection, window_edge};

#[derive(Debug, thiserror::Error)]
pub enum ThreadReadError {
    #[error("No orchestration projection exists for thread {0}.")]
    NotFound(String),
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
}

pub struct ThreadSnapshot {
    pub snapshot_sequence: i64,
    pub projection: Value,
    /// The ordinal the thread's work items were read from.
    pub floor: i64,
}

/// `ProviderThread` decoding defaults.
pub fn decode_provider_thread(provider_thread: &mut Value) {
    if let Some(object) = provider_thread.as_object_mut() {
        default_key(object, "pendingBackgroundTasks", json!([]));
        default_key(object, "contextUsage", Value::Null);
        default_key(object, "nativeMetadata", Value::Null);
        default_key(object, "goal", Value::Null);
        normalize_dates(object, &["createdAt", "updatedAt"]);
    }
}

fn decode_provider_session(session: &mut Value) {
    if let Some(object) = session.as_object_mut() {
        default_key(object, "extensionStatuses", json!([]));
        if let Some(Value::Object(capabilities)) = object.get_mut("capabilities") {
            default_key(
                capabilities,
                "runtimePolicy",
                json!({"enforcement": "client-boundary"}),
            );
        }
        normalize_dates(object, &["createdAt", "updatedAt"]);
    }
}

fn payloads(connection: &Connection, sql: &str, thread_id: &str) -> rusqlite::Result<Vec<Value>> {
    let mut statement = connection.prepare(sql)?;
    let rows = statement.query_map([thread_id], |row| row.get::<_, String>(0))?;
    rows.map(|text| parse_payload(&text?)).collect()
}

/// How a projection reads the items and nodes of the thread's work, which hold nearly all of its
/// bytes.
#[derive(Clone, Copy)]
enum Items {
    Whole,
    Sketched(Sketch),
}

/// Work items and nodes read as sketches: their columns alone, for a caller that keeps a few of
/// them and has [`Bodies`] load those.
#[derive(Clone, Copy)]
pub struct Sketch {
    /// Leaves out work items below this window, of a thread that shows no other's.
    pub window: Option<Window>,
    /// Also reads what decides whether whole turns fold.
    pub fold: Option<Fold>,
}

const SKETCH: &str = "sketch";
const ITEM_PAYLOAD: &str =
    "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE turn_item_id = ?1";

fn is_sketch(item: &Value) -> bool {
    item.get(SKETCH).is_some()
}

/// A sketch of the columns that hold something.
fn sketch(columns: &[(&str, Option<String>)]) -> Map<String, Value> {
    let mut out = Map::with_capacity(columns.len() + 3);
    out.insert(SKETCH.into(), json!(true));
    for (key, value) in columns {
        if let Some(value) = value {
            out.insert((*key).into(), json!(value));
        }
    }
    out
}

/// The items and the ordinal its work was read from.
fn read_items(
    connection: &Connection,
    thread: &Value,
    thread_id: &str,
    runs: &[Value],
    attempts: &[Value],
    items: Items,
) -> rusqlite::Result<(Vec<Value>, i64)> {
    let Items::Sketched(Sketch { window, fold }) = items else {
        let items = payloads(
            connection,
            "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE thread_id = ?1 ORDER BY ordinal ASC, turn_item_id ASC",
            thread_id,
        )?;
        return Ok((items, i64::MIN));
    };
    let mut statement = connection.prepare_cached(
        "SELECT ordinal, turn_item_id, payload_json FROM orchestration_v2_projection_turn_items
         WHERE thread_id = ?1
           AND type NOT IN ('command_execution', 'reasoning', 'file_change', 'file_search', 'web_search', 'dynamic_tool')
         ORDER BY ordinal ASC, turn_item_id ASC",
    )?;
    let talk: Vec<(i64, String, Value)> = statement
        .query_map([thread_id], |row| {
            let payload = parse_payload(&row.get::<_, String>(2)?)?;
            Ok((row.get(0)?, row.get(1)?, payload))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut floor = i64::MIN;
    if let Some(window) = window
        && inherited_run_fork(thread).is_none()
    {
        let items: Vec<&Value> = talk.iter().map(|(.., item)| item).collect();
        let visible = visibility(runs.iter().map(run_fields), attempts, &items);
        let shown = items.into_iter().filter(|item| visible.is_visible(item));
        let has_run = |id: &str| runs.iter().any(|run| str_field(run, "id") == Some(id));
        if let Some(edge) = window_edge(shown, window, &has_run).boundary {
            floor = edge;
            // A run folds as a whole, so its work below the window counts.
            if fold.is_some() {
                floor = connection.query_row(
                    "SELECT COALESCE(MIN(ordinal), ?2) FROM orchestration_v2_projection_turn_items
                     WHERE thread_id = ?1 AND run_id IN (
                       SELECT run_id FROM orchestration_v2_projection_turn_items
                       WHERE thread_id = ?1 AND ordinal >= ?2)",
                    rusqlite::params![thread_id, edge],
                    |row| row.get::<_, i64>(0),
                )?;
                floor = floor.min(edge);
            }
        }
    }
    let mut statement = connection.prepare_cached(
        "SELECT ordinal, turn_item_id, run_id, node_id, parent_item_id, status, type,
           CASE WHEN ?2 AND type = 'dynamic_tool' THEN json_extract(payload_json, '$.toolName') END,
           CASE WHEN ?2 AND type = 'command_execution' THEN json_extract(payload_json, '$.input') END
         FROM orchestration_v2_projection_turn_items
         WHERE thread_id = ?1 AND ordinal >= ?3
           AND type IN ('command_execution', 'reasoning', 'file_change', 'file_search', 'web_search', 'dynamic_tool')
         ORDER BY ordinal ASC, turn_item_id ASC",
    )?;
    let whole_turns = fold == Some(Fold::Turn);
    let work: Vec<(i64, String, Value)> = statement
        .query_map(rusqlite::params![thread_id, whole_turns, floor], |row| {
            let (ordinal, id): (i64, String) = (row.get(0)?, row.get(1)?);
            let mut item = sketch(&[
                ("id", Some(id.clone())),
                ("threadId", Some(thread_id.to_owned())),
                ("runId", row.get(2)?),
                ("nodeId", row.get(3)?),
                ("parentItemId", row.get(4)?),
                ("status", row.get(5)?),
                ("type", row.get(6)?),
                ("toolName", row.get(7)?),
                ("input", row.get(8)?),
            ]);
            item.insert("ordinal".into(), json!(ordinal));
            Ok((ordinal, id, Value::Object(item)))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut merged = Vec::with_capacity(talk.len() + work.len());
    let (mut talk, mut work) = (talk.into_iter().peekable(), work.into_iter().peekable());
    loop {
        let next = match (talk.peek(), work.peek()) {
            (Some(left), Some(right)) if (left.0, &left.1) < (right.0, &right.1) => talk.next(),
            (_, Some(_)) => work.next(),
            _ => talk.next(),
        };
        let Some((.., item)) = next else { break };
        merged.push(item);
    }
    Ok((merged, floor))
}

fn read_nodes(
    connection: &Connection,
    thread_id: &str,
    items: Items,
) -> rusqlite::Result<Vec<Value>> {
    if matches!(items, Items::Whole) {
        return payloads(
            connection,
            "SELECT payload_json FROM orchestration_v2_projection_nodes AS node WHERE node.thread_id = ?1 ORDER BY COALESCE(node.started_at, ''), node.node_id ASC",
            thread_id,
        );
    }
    let mut statement = connection.prepare_cached(
        "SELECT node_id, run_id, parent_node_id, kind, status FROM orchestration_v2_projection_nodes
         WHERE thread_id = ?1 ORDER BY COALESCE(started_at, ''), node_id ASC",
    )?;
    let rows = statement.query_map([thread_id], |row| {
        Ok(Value::Object(sketch(&[
            ("id", row.get(0)?),
            ("runId", row.get(1)?),
            ("parentNodeId", row.get(2)?),
            ("kind", row.get(3)?),
            ("status", row.get(4)?),
        ])))
    })?;
    rows.collect()
}

/// Loads the whole items behind a sketched projection's sketches, as the wire shows them. The
/// first failed read is kept for [`Bodies::finish`], so choosing rows needs no error of its own.
pub struct Bodies<'a> {
    connection: &'a Connection,
    failure: RefCell<Option<rusqlite::Error>>,
}

impl<'a> Bodies<'a> {
    pub const fn new(connection: &'a Connection) -> Self {
        Self {
            connection,
            failure: RefCell::new(None),
        }
    }

    /// Fills `item` in if it is a sketch; the work folded behind it stays with it.
    pub fn load(&self, item: &mut Value) {
        if !is_sketch(item) {
            return;
        }
        if let Some(mut whole) = self.stored(item) {
            turn_item_for_wire(&mut whole);
            if let Some(work) = item.get("deferredWork") {
                with_deferred_work(&mut whole, work.clone());
            }
            *item = whole;
        }
    }

    /// The stored item behind `item`, unlike [`Bodies::load`] not cut for the wire.
    pub fn stored(&self, item: &Value) -> Option<Value> {
        self.read(ITEM_PAYLOAD, item)
    }

    /// Fills `node` in if it is a sketch.
    pub fn load_node(&self, node: &mut Value) {
        if !is_sketch(node) {
            return;
        }
        let whole = self.read(
            "SELECT payload_json FROM orchestration_v2_projection_nodes WHERE node_id = ?1",
            node,
        );
        if let Some(whole) = whole {
            *node = whole;
        }
    }

    fn read(&self, sql: &str, sketch: &Value) -> Option<Value> {
        let read = || {
            let mut statement = self.connection.prepare_cached(sql)?;
            let id = str_field(sketch, "id");
            let payload: String = statement.query_row([id], |row| row.get(0))?;
            parse_payload(&payload)
        };
        read()
            .map_err(|error| self.failure.borrow_mut().get_or_insert(error).to_string())
            .ok()
    }

    pub fn finish(self) -> rusqlite::Result<()> {
        self.failure.into_inner().map_or(Ok(()), Err)
    }
}

/// `createOrchestrationV2TurnItemVisibility` (`packages/shared/src/orchestrationV2Timeline.ts`).
struct Visibility {
    statuses: HashMap<String, String>,
    superseded: HashMap<String, HashSet<String>>,
    interrupt_runs: HashSet<String>,
}

fn visibility<'a>(
    runs: impl Iterator<Item = (&'a str, &'a str, bool)>,
    attempts: &[Value],
    items: &[impl std::borrow::Borrow<Value>],
) -> Visibility {
    let mut statuses: HashMap<String, String> = HashMap::new();
    for (id, status, started) in runs {
        let held = status == "queued" || (status == "cancelled" && !started);
        if status == "rolled_back" || held {
            statuses.insert(id.to_owned(), status.to_owned());
        } else {
            statuses.remove(id);
        }
    }
    let mut superseded: HashMap<String, HashSet<String>> = HashMap::new();
    for attempt in attempts {
        if str_field(attempt, "status") != Some("superseded") {
            continue;
        }
        if let (Some(run), Some(root)) = (
            str_field(attempt, "runId"),
            str_field(attempt, "rootNodeId"),
        ) {
            superseded
                .entry(run.to_owned())
                .or_default()
                .insert(root.to_owned());
        }
    }
    let mut interrupt_runs: HashSet<String> = HashSet::new();
    if !superseded.is_empty() {
        for item in items.iter().map(std::borrow::Borrow::borrow) {
            if str_field(item, "type") == Some("run_interrupt_request")
                && str_field(item, "status") != Some("cancelled")
                && let Some(run) = str_field(item, "runId")
            {
                interrupt_runs.insert(run.to_owned());
            }
        }
    }
    Visibility {
        statuses,
        superseded,
        interrupt_runs,
    }
}

impl Visibility {
    fn is_visible(&self, item: &Value) -> bool {
        let Self {
            statuses,
            superseded,
            interrupt_runs,
        } = self;
        if statuses.is_empty() && superseded.is_empty() {
            return true;
        }
        let run_id = str_field(item, "runId");
        let status = run_id.and_then(|id| statuses.get(id)).map(String::as_str);
        if status == Some("rolled_back") {
            return false;
        }
        let item_type = str_field(item, "type");
        if matches!(status, Some("queued" | "cancelled"))
            && item_type == Some("user_message")
            && str_field(item, "inputIntent") == Some("queued_turn")
        {
            return false;
        }
        !(item_type == Some("run_interrupt_result")
            && run_id.is_some_and(|run| {
                str_field(item, "nodeId").is_some_and(|node| {
                    superseded
                        .get(run)
                        .is_some_and(|roots| roots.contains(node))
                }) && !interrupt_runs.contains(run)
            }))
    }
}

fn run_fields(run: &Value) -> (&str, &str, bool) {
    (
        str_field(run, "id").unwrap_or_default(),
        str_field(run, "status").unwrap_or_default(),
        run.get("startedAt").is_some_and(|s| !s.is_null()),
    )
}

static EMPTY: Vec<Value> = Vec::new();

/// `visibleConversationItems`: drops rolled-back runs and cancelled queued messages.
pub(crate) fn visible_items(runs: &[Value], attempts: &[Value], items: &[Value]) -> Vec<Value> {
    let visible = visibility(runs.iter().map(run_fields), attempts, items);
    items
        .iter()
        .filter(|item| visible.is_visible(item))
        .cloned()
        .collect()
}

fn local_visible_items(projection: &Value) -> Vec<&Value> {
    let runs = projection["runs"].as_array().unwrap_or(&EMPTY);
    let attempts = projection["attempts"].as_array().unwrap_or(&EMPTY);
    let items = projection["turnItems"].as_array().unwrap_or(&EMPTY);
    let visible = visibility(runs.iter().map(run_fields), attempts, items);
    items
        .iter()
        .filter(|item| visible.is_visible(item))
        .collect()
}

/// A visible row, its place not known yet.
fn projected_row(visibility: &str, source_thread_id: Value, item: Value) -> Value {
    let id = item.get("id").cloned().unwrap_or(Value::Null);
    source_row(visibility, source_thread_id, id, item)
}

fn source_row(visibility: &str, source_thread_id: Value, id: Value, item: Value) -> Value {
    let mut row = Map::with_capacity(5);
    row.insert("position".into(), json!(0));
    row.insert("visibility".into(), json!(visibility));
    row.insert("sourceThreadId".into(), source_thread_id);
    row.insert("sourceItemId".into(), id);
    row.insert("item".into(), item);
    Value::Object(row)
}

fn renumber(mut rows: Vec<Value>) -> Vec<Value> {
    for (position, row) in rows.iter_mut().enumerate() {
        row["position"] = json!(position);
    }
    rows
}

pub(crate) fn sort_messages(messages: &mut [Value], turn_items: &[Value]) {
    let mut ordinals: HashMap<String, i64> = HashMap::new();
    for item in turn_items {
        if !matches!(
            str_field(item, "type"),
            Some("user_message" | "assistant_message")
        ) {
            continue;
        }
        let (Some(message_id), Some(ordinal)) = (
            str_field(item, "messageId"),
            item.get("ordinal").and_then(Value::as_i64),
        ) else {
            continue;
        };
        let entry = ordinals.entry(message_id.to_owned()).or_insert(ordinal);
        *entry = (*entry).min(ordinal);
    }
    const MAX_SAFE_INTEGER: i64 = (1 << 53) - 1;
    messages.sort_by(|left, right| {
        let ordinal = |m: &Value| {
            str_field(m, "id")
                .and_then(|id| ordinals.get(id).copied())
                .unwrap_or(MAX_SAFE_INTEGER)
        };
        ordinal(left)
            .cmp(&ordinal(right))
            .then_with(|| {
                super::date_ms(left, "createdAt").cmp(&super::date_ms(right, "createdAt"))
            })
            .then_with(|| {
                locale_compare(
                    str_field(left, "id").unwrap_or_default(),
                    str_field(right, "id").unwrap_or_default(),
                )
            })
    });
}

/// `readProjection`: the canonical projection plus `visibleTurnItems`, following run forks.
fn read_projection(
    connection: &Connection,
    thread_id: &str,
    seen: &HashSet<String>,
    items: Items,
) -> Result<(Value, i64), ThreadReadError> {
    let thread_payload: Option<String> = connection
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id = ?1 LIMIT 1",
            [thread_id],
            |row| row.get(0),
        )
        .optional()?;
    let mut thread = parse_payload(
        &thread_payload.ok_or_else(|| ThreadReadError::NotFound(thread_id.to_owned()))?,
    )?;
    decode_app_thread(&mut thread);

    let runs = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_runs WHERE thread_id = ?1 ORDER BY ordinal ASC",
        thread_id,
    )?;
    let attempts = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_run_attempts WHERE thread_id = ?1 ORDER BY run_id ASC, attempt_ordinal ASC",
        thread_id,
    )?;
    let (turn_items, floor) = read_items(connection, &thread, thread_id, &runs, &attempts, items)?;
    let nodes = read_nodes(connection, thread_id, items)?;
    let subagents = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_subagents AS subagent WHERE thread_id = ?1 ORDER BY COALESCE(started_at, ''), subagent_id ASC",
        thread_id,
    )?;
    let mut provider_sessions = payloads(
        connection,
        "SELECT sessions.payload_json FROM orchestration_v2_projection_provider_sessions AS sessions
         INNER JOIN orchestration_v2_projection_provider_session_bindings AS bindings
           ON bindings.provider_session_id = sessions.provider_session_id
         WHERE bindings.thread_id = ?1
         ORDER BY sessions.updated_at ASC, sessions.provider_session_id ASC",
        thread_id,
    )?;
    provider_sessions
        .iter_mut()
        .for_each(decode_provider_session);
    let mut provider_threads = provider_threads(connection, thread_id)?;
    provider_threads.iter_mut().for_each(decode_provider_thread);
    let provider_turns = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_provider_turns WHERE thread_id = ?1 ORDER BY provider_thread_id ASC, ordinal ASC",
        thread_id,
    )?;
    let runtime_requests = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_runtime_requests WHERE thread_id = ?1 ORDER BY created_at ASC, runtime_request_id ASC",
        thread_id,
    )?;
    let mut messages = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_messages WHERE thread_id = ?1 ORDER BY created_at ASC, message_id ASC",
        thread_id,
    )?;
    sort_messages(&mut messages, &turn_items);
    let plans = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_plans WHERE thread_id = ?1 ORDER BY plan_id ASC",
        thread_id,
    )?;
    let checkpoint_scopes = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_checkpoint_scopes WHERE thread_id = ?1 ORDER BY ordinal_within_parent ASC, scope_id ASC",
        thread_id,
    )?;
    let checkpoints = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_checkpoints WHERE thread_id = ?1 ORDER BY scope_id ASC, ordinal_within_scope ASC",
        thread_id,
    )?;
    let context_handoffs = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_context_handoffs WHERE thread_id = ?1 ORDER BY rowid ASC",
        thread_id,
    )?;
    let context_transfers = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_context_transfers WHERE (source_thread_id = ?1 OR target_thread_id = ?1) ORDER BY rowid ASC",
        thread_id,
    )?;
    let updated_at = thread.get("updatedAt").cloned().unwrap_or(Value::Null);
    let mut projection = Map::new();
    projection.insert("thread".into(), thread);
    for (key, records) in [
        ("runs", runs),
        ("attempts", attempts),
        ("nodes", nodes),
        ("subagents", subagents),
        ("providerSessions", provider_sessions),
        ("providerThreads", provider_threads),
        ("providerTurns", provider_turns),
        ("runtimeRequests", runtime_requests),
        ("messages", messages),
        ("plans", plans),
        ("turnItems", turn_items),
        ("checkpointScopes", checkpoint_scopes),
        ("checkpoints", checkpoints),
        ("contextHandoffs", context_handoffs),
        ("contextTransfers", context_transfers),
        ("visibleTurnItems", Vec::new()),
    ] {
        projection.insert(key.into(), Value::Array(records));
    }
    projection.insert("updatedAt".into(), updated_at);
    let mut projection = Value::Object(projection);
    let visible = visible_turn_items(connection, thread_id, &projection, seen, items)?;
    projection["visibleTurnItems"] = Value::Array(visible);
    Ok((projection, floor))
}

fn visible_turn_items(
    connection: &Connection,
    thread_id: &str,
    projection: &Value,
    seen: &HashSet<String>,
    items: Items,
) -> Result<Vec<Value>, ThreadReadError> {
    let local: Vec<Value> = local_visible_items(projection)
        .into_iter()
        .map(|item| projected_row("local", item["threadId"].clone(), item.clone()))
        .collect();
    let thread = &projection["thread"];
    let Some(forked_from) = inherited_run_fork(thread) else {
        return Ok(renumber(local));
    };
    let Some(source_id) = str_field(forked_from, "threadId") else {
        return Ok(renumber(local));
    };
    if seen.contains(source_id) {
        return Ok(renumber(local));
    }
    let source_run_id = str_field(forked_from, "runId").unwrap_or_default();
    let inherited_run_ids: Vec<String> = connection
        .query_row(
            "SELECT COALESCE(fork.fork_run_ids_json, (
               SELECT json_group_array(run.run_id) FROM orchestration_v2_projection_runs AS run
               WHERE run.thread_id = json_extract(fork.payload_json, '$.forkedFrom.threadId')
                 AND run.ordinal <= (SELECT ordinal FROM orchestration_v2_projection_runs
                   WHERE run_id = json_extract(fork.payload_json, '$.forkedFrom.runId'))
                 AND NOT COALESCE(run.status = 'rolled_back'
                   AND julianday(run.completed_at) < julianday(fork.created_at), 0)))
             FROM orchestration_v2_projection_threads AS fork WHERE fork.thread_id = ?1",
            [thread_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten()
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default();
    let mut seen_next = seen.clone();
    seen_next.insert(thread_id.to_owned());
    let (source, _) = read_projection(connection, source_id, &seen_next, items)?;
    let inherited = visible_items_through_run(&source, source_run_id, &inherited_run_ids);
    let marker = json!({
        "id": format!("turn-item:fork:{}", str_field(thread, "id").unwrap_or(thread_id)),
        "threadId": thread.get("id").cloned().unwrap_or(Value::Null),
        "runId": null,
        "nodeId": null,
        "providerTurnId": null,
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": 0,
        "status": "completed",
        "title": "Forked from conversation",
        "startedAt": null,
        "completedAt": thread.get("createdAt").cloned().unwrap_or(Value::Null),
        "updatedAt": thread.get("createdAt").cloned().unwrap_or(Value::Null),
        "type": "fork",
        "source": {"type": "run", "threadId": source_id, "runId": source_run_id},
        "targetThreadId": thread.get("id").cloned().unwrap_or(Value::Null),
    });
    let mut rows = inherited;
    rows.push(projected_row("synthetic", json!(source_id), marker));
    rows.extend(local);
    Ok(renumber(rows))
}

/// `visibleTurnItemsThroughRun`: the source's visible history up to the fork run.
fn visible_items_through_run(
    source: &Value,
    source_run_id: &str,
    inherited_run_ids: &[String],
) -> Vec<Value> {
    let empty = Vec::new();
    let runs = source["runs"].as_array().unwrap_or(&empty);
    let Some(source_run) = runs
        .iter()
        .find(|run| str_field(run, "id") == Some(source_run_id))
    else {
        return Vec::new();
    };
    let source_ordinal = source_run
        .get("ordinal")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let ordinal_by_run: HashMap<&str, i64> = runs
        .iter()
        .filter(|run| {
            str_field(run, "id").is_some_and(|id| inherited_run_ids.iter().any(|i| i == id))
        })
        .filter_map(|run| Some((str_field(run, "id")?, run.get("ordinal")?.as_i64()?)))
        .collect();
    let attempts = source["attempts"].as_array().unwrap_or(&empty);
    let items = source["turnItems"].as_array().unwrap_or(&empty);
    // `createInheritedTurnItemVisibility`: rolled-back runs count as cancelled if an attempt was.
    let cancelled_runs: HashSet<&str> = attempts
        .iter()
        .filter(|a| str_field(a, "status") == Some("cancelled"))
        .filter_map(|a| str_field(a, "runId"))
        .collect();
    let adjusted = runs.iter().filter_map(|run| {
        let (id, status, started) = run_fields(run);
        if status != "rolled_back" {
            Some((id, status, started))
        } else if cancelled_runs.contains(id) {
            Some((id, "cancelled", started))
        } else {
            None
        }
    });
    let is_visible = visibility(adjusted, attempts, items);
    let source_thread_id = str_field(&source["thread"], "id").unwrap_or_default();
    let history_origin_v1 = str_field(&source["thread"], "historyOrigin") == Some("v1_import");
    let mut rows: Vec<Value> = source["visibleTurnItems"]
        .as_array()
        .unwrap_or(&empty)
        .iter()
        .filter(|row| {
            str_field(&row["item"], "threadId") != Some(source_thread_id)
                || str_field(&row["item"], "type") == Some("fork")
        })
        .map(|row| {
            source_row(
                "inherited",
                row["sourceThreadId"].clone(),
                row["sourceItemId"].clone(),
                row["item"].clone(),
            )
        })
        .collect();
    rows.extend(
        items
            .iter()
            .filter(|item| {
                is_visible.is_visible(item)
                    && match str_field(item, "runId") {
                        None => history_origin_v1,
                        Some(run) => ordinal_by_run
                            .get(run)
                            .is_some_and(|o| *o <= source_ordinal),
                    }
            })
            .map(|item| projected_row("inherited", item["threadId"].clone(), item.clone())),
    );
    rows
}

/// `projectThreadProjectionForWire` with every compaction off.
fn project_for_wire(mut projection: Value) -> Value {
    let map = |projection: &mut Value, key: &str, f: &dyn Fn(&Value) -> Value| {
        if let Some(Value::Array(rows)) = projection.get_mut(key) {
            for row in rows.iter_mut() {
                *row = f(row);
            }
        }
    };
    map(&mut projection, "checkpoints", &project_rewind_checkpoint);
    map(&mut projection, "contextHandoffs", &project_context_handoff);
    let rows = |projection: &mut Value, key: &str| match projection.get_mut(key) {
        Some(Value::Array(rows)) => std::mem::take(rows),
        _ => Vec::new(),
    };
    let mut items = rows(&mut projection, "turnItems");
    for item in items.iter_mut().filter(|item| !is_sketch(item)) {
        turn_item_for_wire(item);
    }
    let mut visible = rows(&mut projection, "visibleTurnItems");
    for row in &mut visible {
        if let Some(item) = row.get_mut("item").filter(|item| !is_sketch(item)) {
            turn_item_for_wire(item);
        }
    }
    projection["turnItems"] = Value::Array(items);
    projection["visibleTurnItems"] = Value::Array(visible);
    projection
}

/// The first `subscribeThread` snapshot for a thread: its full projection, wire-projected.
pub fn read_thread_snapshot(
    connection: &Connection,
    thread_id: &str,
) -> Result<ThreadSnapshot, ThreadReadError> {
    read_snapshot(connection, thread_id, Items::Whole)
}

/// [`read_thread_snapshot`] with its work as sketches, for a caller that shows a few rows and
/// loads them through [`Bodies`].
pub fn read_thread_sketch(
    connection: &Connection,
    thread_id: &str,
    sketch: Sketch,
) -> Result<ThreadSnapshot, ThreadReadError> {
    read_snapshot(connection, thread_id, Items::Sketched(sketch))
}

fn read_snapshot(
    connection: &Connection,
    thread_id: &str,
    items: Items,
) -> Result<ThreadSnapshot, ThreadReadError> {
    let (projection, floor) = read_projection(connection, thread_id, &HashSet::new(), items)?;
    if projection["thread"]
        .get("deletedAt")
        .is_some_and(|d| !d.is_null())
    {
        return Err(ThreadReadError::NotFound(thread_id.to_owned()));
    }
    let snapshot_sequence: i64 = connection.query_row(
        "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events
         WHERE application_event_version = 2 AND aggregate_kind = 'thread' AND stream_id = ?1",
        [thread_id],
        |row| row.get(0),
    )?;
    Ok(ThreadSnapshot {
        snapshot_sequence,
        projection: project_for_wire(projection),
        floor,
    })
}

/// `PROVIDER_SEND_TURN_MAX_FILE_BYTES`: a transcript is attached as one file elsewhere.
const MAX_TRANSCRIPT_BYTES: usize = 50 * 1024 * 1024;

/// `getThreadTranscript`: the whole visible timeline with its full bodies, or `None` when it is
/// too large to attach.
pub fn read_thread_transcript(
    connection: &Connection,
    thread_id: &str,
) -> Result<Option<Value>, ThreadReadError> {
    let (mut projection, _) =
        read_projection(connection, thread_id, &HashSet::new(), Items::Whole)?;
    let thread = &projection["thread"];
    if !thread["deletedAt"].is_null() {
        return Err(ThreadReadError::NotFound(thread_id.to_owned()));
    }
    let (id, title) = (thread["id"].clone(), thread["title"].clone());
    let rows = projection["visibleTurnItems"].take();
    let bytes: usize = rows
        .as_array()
        .into_iter()
        .flatten()
        .map(|row| row.to_string().len() + 1)
        .sum();
    Ok((bytes <= MAX_TRANSCRIPT_BYTES).then(|| {
        json!({
            "threadId": id,
            "title": title,
            "updatedAt": projection["updatedAt"],
            "items": rows,
        })
    }))
}

/// `getTurnItem`: one item of the thread in full, or null.
pub fn read_turn_item(
    connection: &Connection,
    thread_id: &str,
    item_id: &str,
) -> rusqlite::Result<Value> {
    let item = super::sink::read_payload(
        connection,
        "orchestration_v2_projection_turn_items",
        "turn_item_id",
        item_id,
    )?
    .filter(|item| item["threadId"] == thread_id);
    Ok(json!({
        "item": item.map_or(Value::Null, |item| super::wire::project_turn_item_detail(&item)),
    }))
}

/// The projection arrays `orchestration.getThreadProjection` can return, in wire order.
const PROJECTION_FIELDS: [&str; 15] = [
    "runs",
    "attempts",
    "nodes",
    "subagents",
    "providerSessions",
    "providerThreads",
    "providerTurns",
    "runtimeRequests",
    "messages",
    "plans",
    "turnItems",
    "checkpointScopes",
    "checkpoints",
    "contextHandoffs",
    "contextTransfers",
];

/// `orchestration.getThreadProjection`: the wire projection, sliced to `fields` when given
/// (the thread itself always, `visibleTurnItems` never) and without checkpoint file lists when
/// `omitCheckpointFiles` is set. A slice with messages or turn items is the bounded window a
/// thread opens with.
pub fn read_thread_projection_slice(
    connection: &Connection,
    input: &Value,
    thread_id: &str,
) -> Result<Value, ThreadReadError> {
    let fields = input.get("fields").and_then(Value::as_array);
    let is_records = fields.is_some_and(|fields| {
        !fields
            .iter()
            .any(|field| field == "turnItems" || field == "messages")
    });
    let prune = input.get("acceptPrunedOffWindowMessages") == Some(&json!(true));
    let snapshot = if is_records {
        read_thread_snapshot(connection, thread_id)?
    } else {
        super::thread_stream::read_window(connection, thread_id, Window::owner(prune), None)?
    };
    let mut projection = snapshot.projection;
    if input.get("omitCheckpointFiles") == Some(&json!(true)) {
        omit_checkpoint_files(&mut projection);
    }
    if !is_records {
        projection = bounded_projection(projection, snapshot.snapshot_sequence, prune).projection;
    }
    let Some(fields) = fields else {
        return Ok(projection);
    };
    let requested: HashSet<&str> = fields.iter().filter_map(Value::as_str).collect();
    let subagent_id = input.get("subagentId").and_then(Value::as_str);
    let mut sliced = Map::new();
    sliced.insert("thread".into(), projection["thread"].clone());
    for field in PROJECTION_FIELDS {
        let mut rows = match projection.get_mut(field).map(Value::take) {
            Some(Value::Array(rows)) if requested.contains(field) => rows,
            _ => Vec::new(),
        };
        if let (true, Some(id)) = (field == "subagents", subagent_id) {
            rows.retain(|row| row.get("id").and_then(Value::as_str) == Some(id));
        }
        sliced.insert(field.into(), Value::Array(rows));
    }
    sliced.insert("visibleTurnItems".into(), json!([]));
    sliced.insert(
        "updatedAt".into(),
        projection["thread"]["updatedAt"].clone(),
    );
    Ok(Value::Object(sliced))
}

/// `omitProjectionCheckpointFilesForWire`: checkpoint records and checkpoint turn items keep
/// their totals but drop the file list.
fn omit_checkpoint_files(projection: &mut Value) {
    let omit = |row: &mut Value, mark: bool| {
        let Some(files) = row.get("files").and_then(Value::as_array) else {
            return;
        };
        if files.is_empty() {
            return;
        }
        if row.get("filesTotal").is_none_or(Value::is_null) {
            let sum = |key: &str| -> i64 {
                files
                    .iter()
                    .filter_map(|f| f.get(key).and_then(Value::as_i64))
                    .sum()
            };
            row["filesTotal"] = json!({"count": files.len(), "additions": sum("additions"), "deletions": sum("deletions")});
        }
        row["files"] = json!([]);
        if mark {
            row["filesOmitted"] = json!(true);
        }
    };
    if let Some(Value::Array(rows)) = projection.get_mut("checkpoints") {
        rows.iter_mut().for_each(|row| omit(row, false));
    }
    let is_checkpoint =
        |item: &Value| item.get("type").and_then(Value::as_str) == Some("checkpoint");
    if let Some(Value::Array(rows)) = projection.get_mut("turnItems") {
        rows.iter_mut()
            .filter(|row| is_checkpoint(row))
            .for_each(|row| omit(row, true));
    }
    if let Some(Value::Array(rows)) = projection.get_mut("visibleTurnItems") {
        for row in rows.iter_mut() {
            if let Some(item) = row.get_mut("item").filter(|item| is_checkpoint(item)) {
                omit(item, true);
            }
        }
    }
}

/// [`read_thread_projection`] with all its work as sketches.
pub fn read_sketched_projection(
    connection: &Connection,
    thread_id: &str,
) -> Result<Value, ThreadReadError> {
    let sketch = Sketch {
        window: None,
        fold: None,
    };
    read_projection(
        connection,
        thread_id,
        &HashSet::new(),
        Items::Sketched(sketch),
    )
    .map(|(projection, _)| projection)
}

/// One thread's canonical projection with `visibleTurnItems` (domain rows, not wire-projected).
pub fn read_thread_projection(
    connection: &Connection,
    thread_id: &str,
) -> Result<Value, ThreadReadError> {
    read_projection(connection, thread_id, &HashSet::new(), Items::Whole)
        .map(|(projection, _)| projection)
}

/// The thread's provider threads and those of its native subagents.
pub fn provider_threads(connection: &Connection, thread_id: &str) -> rusqlite::Result<Vec<Value>> {
    payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_provider_threads
         WHERE (thread_id = ?1
            OR owner_node_id IN (
              SELECT owner.node_id FROM orchestration_v2_projection_provider_threads AS owned
                INDEXED BY orchestration_v2_projection_provider_threads_owner_idx
              CROSS JOIN orchestration_v2_projection_nodes AS owner ON owner.node_id = owned.owner_node_id
              WHERE owned.owner_node_id IS NOT NULL AND owner.thread_id = ?1)
            OR provider_thread_id IN (
              SELECT provider_thread_id FROM orchestration_v2_projection_subagents
              WHERE thread_id = ?1 AND provider_thread_id IS NOT NULL))
         ORDER BY COALESCE(first_run_ordinal, 0), provider_thread_id ASC",
        thread_id,
    )
}
