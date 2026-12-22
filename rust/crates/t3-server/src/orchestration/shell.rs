//! The shell: every active thread's sidebar row plus the project list, as the plain
//! (uncompacted) `OrchestrationV2ShellSnapshot`. Ports `ProjectionStore.readShellSnapshot`
//! (`selectShellThreadRows`, `shellThreadStateFromRow`, `shellFromState`) and
//! `ProjectStore.listShells`. The SQL is the TS SQL with its fragments inlined.

use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, Row, params};
use serde_json::{Map, Value, json};

use super::mcp_tools::resolve_t3_tool;
use super::{
    PROJECTION_SCHEMA_VERSION, date_ms, default_key, locale_compare, normalize_dates, or_null,
    parse_payload, str_field,
};

/// JS `String.prototype.trim` whitespace, as SQLite `char(...)` (`isIdleCompactionMessage`).
const JS_TRIM_CHARS: &str = "char(9, 10, 11, 12, 13, 32, 160, 5760, 8192, 8193, 8194, 8195, \
     8196, 8197, 8198, 8199, 8200, 8201, 8202, 8232, 8233, 8239, 8287, 12288, 65279)";

fn is_idle_compaction_message(alias: &str) -> String {
    format!(
        "({alias}.role = 'user'
        AND lower(trim(json_extract({alias}.payload_json, '$.text'), {JS_TRIM_CHARS})) = '/compact'
        AND coalesce(json_array_length({alias}.payload_json, '$.attachments'), 0) = 0
        AND (json_extract({alias}.payload_json, '$.idleCompaction') IS NOT NULL
          OR (json_extract({alias}.payload_json, '$.createdBy') = 'agent'
            AND json_extract({alias}.payload_json, '$.creationSource') = 'server')))"
    )
}

fn is_silent_run(run: &str) -> String {
    format!(
        "({run}.status <> 'failed'
        AND EXISTS (SELECT 1 FROM orchestration_v2_projection_messages prompt
          WHERE prompt.message_id = json_extract({run}.payload_json, '$.userMessageId')
            AND {idle})
        AND NOT EXISTS (SELECT 1 FROM orchestration_v2_projection_turn_items compaction
          WHERE compaction.thread_id = {run}.thread_id AND compaction.run_id = {run}.run_id
            AND compaction.type = 'compaction' AND compaction.status = 'failed'))",
        idle = is_idle_compaction_message("prompt")
    )
}

fn presented_run_id(thread_id: &str) -> String {
    format!(
        "(SELECT candidate.run_id FROM orchestration_v2_projection_runs candidate
        WHERE candidate.thread_id = {thread_id}
          AND NOT (candidate.status = 'queued' AND json_extract(candidate.payload_json, '$.queueHeld') IS 1)
          AND NOT (candidate.status = 'cancelled'
            AND json_extract(candidate.payload_json, '$.startedAt') IS NULL
            AND candidate.completed_at IS NOT NULL
            AND EXISTS (SELECT 1 FROM orchestration_v2_projection_runs earlier
              WHERE earlier.thread_id = candidate.thread_id
                AND earlier.ordinal < candidate.ordinal
                AND earlier.status <> 'queued'
                AND NOT {silent_earlier}
                AND (earlier.completed_at IS NULL
                  OR julianday(earlier.completed_at) >= julianday(candidate.completed_at))))
          AND NOT {silent_candidate}
        ORDER BY candidate.ordinal DESC, candidate.run_id DESC
        LIMIT 1)",
        silent_earlier = is_silent_run("earlier"),
        silent_candidate = is_silent_run("candidate"),
    )
}

/// The run the shell shows as the thread's latest.
pub fn presented_run(connection: &Connection, thread_id: &str) -> rusqlite::Result<Option<String>> {
    connection.query_row(
        &format!("SELECT {}", presented_run_id("?1")),
        [thread_id],
        |row| row.get(0),
    )
}

fn is_background_wake_run(run: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM orchestration_v2_projection_messages wake
        WHERE wake.message_id = json_extract({run}.payload_json, '$.userMessageId')
          AND json_extract(wake.payload_json, '$.notification.source.kind')
            IN ('background_task', 'background_command', 'command', 'monitor')
          AND json_extract(wake.payload_json, '$.notification.source.work') IS NULL
          AND json_extract(wake.payload_json, '$.notification.outcome') = 'updated'
          AND json_extract(wake.payload_json, '$.delegatedCompletion') IS NULL)
      AND NOT EXISTS (SELECT 1 FROM orchestration_v2_projection_messages steer
        WHERE steer.run_id = {run}.run_id
          AND json_extract(steer.payload_json, '$.createdBy') = 'user')"
    )
}

fn runless_work_column(column: &str) -> String {
    format!(
        "CASE WHEN json_extract(t.payload_json, '$.creationSource') = 'provider'
          AND json_extract(t.payload_json, '$.lineage.relationshipToParent') = 'subagent'
        THEN (SELECT n.{column} FROM orchestration_v2_projection_nodes n
            INDEXED BY orchestration_v2_projection_nodes_live_idx
          WHERE n.thread_id = t.thread_id
            AND n.status IN ('pending', 'starting', 'running', 'waiting')
            AND n.kind = 'root_turn' AND n.run_id IS NULL
          ORDER BY n.started_at DESC, n.node_id DESC
          LIMIT 1)
      END"
    )
}

fn stop_requested(run: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM orchestration_v2_projection_turn_items stop_request
          INDEXED BY orchestration_v2_projection_turn_items_stop_request_idx
        WHERE stop_request.thread_id = t.thread_id AND stop_request.run_id = {run}.run_id
          AND stop_request.type = 'run_interrupt_request' AND stop_request.status <> 'cancelled')"
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Location {
    Active,
    Archive,
}

enum RowFilter<'a> {
    Location(Location),
    /// Fork sources: any state, deleted included.
    Ids(&'a [String]),
}

fn select_shell_thread_rows_sql(filter: &RowFilter<'_>) -> String {
    let silent_r = is_silent_run("r");
    let idle_message = is_idle_compaction_message("message");
    let where_clause = match filter {
        RowFilter::Location(Location::Active) => {
            "t.deleted_at IS NULL AND t.archived_at IS NULL".to_owned()
        }
        RowFilter::Location(Location::Archive) => {
            "t.deleted_at IS NULL AND t.archived_at IS NOT NULL".to_owned()
        }
        RowFilter::Ids(_) => {
            "1 = 1 AND t.thread_id IN (SELECT value FROM json_each(?1))".to_owned()
        }
    };
    format!(
        "SELECT
          t.thread_id,
          t.payload_json,
          t.fork_run_ids_json,
          CASE WHEN json_extract(t.payload_json, '$.forkedFrom.type') = 'run'
              AND json_extract(t.payload_json, '$.lineage.sideChat') IS NOT 1
            THEN json_extract(t.payload_json, '$.forkedFrom.threadId') ELSE NULL
          END AS forked_from_run_source_thread_id,
          presented.run_id AS latest_run_id,
          presented.status AS latest_run_status,
          presented.requested_at AS latest_run_requested_at,
          json_extract(presented.payload_json, '$.startedAt') AS latest_run_started_at,
          presented.completed_at AS latest_run_completed_at,
          {stop_presented} AS latest_run_stop_requested,
          {wake_presented} AS latest_run_background_wake,
          active.run_id AS active_run_id,
          active.status AS active_run_status,
          (SELECT r.status FROM orchestration_v2_projection_runs r
              INDEXED BY orchestration_v2_projection_runs_thread_status_idx
            WHERE r.thread_id = t.thread_id
              AND r.status IN ('preparing', 'starting', 'running', 'waiting')
              AND NOT {silent_r}
            ORDER BY r.ordinal DESC, r.run_id DESC LIMIT 1) AS activity_run_status,
          (SELECT COALESCE(json_extract(r.payload_json, '$.workStartedAt'),
                json_extract(r.payload_json, '$.startedAt'), r.requested_at)
            FROM orchestration_v2_projection_runs r
              INDEXED BY orchestration_v2_projection_runs_thread_status_idx
            WHERE r.thread_id = t.thread_id
              AND r.status IN ('preparing', 'starting', 'running', 'waiting')
              AND NOT {silent_r}
            ORDER BY r.ordinal DESC, r.run_id DESC LIMIT 1) AS activity_run_started_at,
          {runless_status} AS runless_work_status,
          {runless_started} AS runless_work_started_at,
          (SELECT json_extract(session.payload_json, '$.lastError')
            FROM orchestration_v2_projection_provider_session_bindings binding
            CROSS JOIN orchestration_v2_projection_provider_sessions session
              ON session.provider_session_id = binding.provider_session_id
            WHERE binding.thread_id = t.thread_id
              AND session.provider_instance_id = t.provider_instance_id
            ORDER BY session.updated_at DESC, session.provider_session_id DESC
            LIMIT 1) AS last_error,
          (SELECT item.payload_json FROM orchestration_v2_projection_turn_items item
            WHERE presented.status = 'failed'
              AND item.thread_id = t.thread_id AND item.run_id = presented.run_id
              AND item.type = 'error' AND item.status = 'failed'
              AND item.node_id IS json_extract(presented.payload_json, '$.rootNodeId')
            ORDER BY item.updated_at DESC, item.ordinal DESC, item.turn_item_id DESC
            LIMIT 1) AS terminal_failure_payload_json,
          blocked.run_id AS blocking_run_id,
          blocked.requested_at AS blocking_run_requested_at,
          json_extract(blocked.payload_json, '$.startedAt') AS blocking_run_started_at,
          blocked.completed_at AS blocking_run_completed_at,
          {stop_blocked} AS blocking_run_stop_requested,
          {wake_blocked} AS blocking_run_background_wake,
          (SELECT item.payload_json FROM orchestration_v2_projection_turn_items item
            WHERE item.thread_id = t.thread_id AND item.run_id = blocked.run_id
              AND item.type = 'error' AND item.status = 'failed'
              AND item.node_id IS json_extract(blocked.payload_json, '$.rootNodeId')
            ORDER BY item.updated_at DESC, item.ordinal DESC, item.turn_item_id DESC
            LIMIT 1) AS blocking_failure_payload_json,
          (SELECT request.payload_json FROM orchestration_v2_projection_runtime_requests request
            WHERE request.thread_id = t.thread_id AND request.status = 'pending'
            ORDER BY (request.kind = 'user_input') ASC, request.created_at DESC,
              request.runtime_request_id DESC
            LIMIT 1) AS pending_request_payload_json,
          (SELECT secret.payload_json FROM orchestration_v2_projection_runs r
              INDEXED BY orchestration_v2_projection_runs_thread_status_idx
            CROSS JOIN orchestration_v2_projection_turn_items secret
              INDEXED BY orchestration_v2_projection_turn_items_active_run_idx
            WHERE r.thread_id = t.thread_id
              AND r.status IN ('preparing', 'starting', 'running', 'waiting')
              AND secret.thread_id = t.thread_id AND secret.run_id = r.run_id
              AND secret.status IN ('pending', 'running', 'waiting')
              AND secret.type = 'secret_request' AND secret.status = 'waiting'
            ORDER BY secret.updated_at DESC, secret.turn_item_id DESC
            LIMIT 1) AS pending_secret_request_payload_json,
          (SELECT link.payload_json FROM orchestration_v2_projection_turn_items link
              INDEXED BY orchestration_v2_projection_turn_items_waiting_link_idx
            WHERE link.thread_id = t.thread_id
              AND link.type = 'link_request' AND link.status = 'waiting'
              AND NOT EXISTS (SELECT 1 FROM orchestration_v2_projection_runs later
                WHERE later.thread_id = t.thread_id AND later.status = 'completed'
                  AND later.requested_at > COALESCE(json_extract(link.payload_json, '$.startedAt'), link.updated_at)
                  AND NOT {silent_later})
            ORDER BY link.updated_at DESC, link.turn_item_id DESC
            LIMIT 1) AS pending_link_request_payload_json,
          (SELECT message.updated_at FROM orchestration_v2_projection_messages message
            WHERE message.thread_id = t.thread_id AND message.role = 'user'
              AND NOT {idle_message}
            ORDER BY message.updated_at DESC, message.message_id DESC
            LIMIT 1) AS latest_user_message_at,
          (SELECT message.updated_at FROM orchestration_v2_projection_messages message
            WHERE message.thread_id = t.thread_id AND message.role = 'user'
              AND json_extract(message.payload_json, '$.createdBy') = 'user'
              AND json_extract(message.payload_json, '$.scheduledTaskId') IS NULL
              AND NOT {idle_message}
            ORDER BY message.updated_at DESC, message.message_id DESC
            LIMIT 1) AS latest_user_authored_message_at,
          EXISTS (SELECT 1 FROM orchestration_v2_projection_plans plan
            WHERE plan.thread_id = t.thread_id AND plan.kind = 'proposed_plan'
              AND plan.status = 'active') AS has_actionable_proposed_plan
        FROM orchestration_v2_projection_threads t
        LEFT JOIN orchestration_v2_projection_runs active ON active.run_id = (
          SELECT r.run_id FROM orchestration_v2_projection_runs r
            INDEXED BY orchestration_v2_projection_runs_thread_status_idx
          WHERE r.thread_id = t.thread_id
            AND r.status IN ('preparing', 'starting', 'running')
            AND NOT {silent_r}
          ORDER BY r.ordinal DESC, r.run_id DESC
          LIMIT 1)
        LEFT JOIN orchestration_v2_projection_runs presented
          ON presented.run_id = {presented}
        LEFT JOIN orchestration_v2_projection_runs blocked ON blocked.run_id = (
          SELECT candidate.run_id FROM orchestration_v2_projection_runs candidate
          WHERE candidate.thread_id = t.thread_id
            AND candidate.status <> 'queued'
            AND NOT (candidate.status = 'cancelled'
              AND json_extract(candidate.payload_json, '$.startedAt') IS NULL)
          ORDER BY candidate.completed_at IS NULL DESC, candidate.completed_at DESC,
            candidate.ordinal DESC, candidate.run_id DESC
          LIMIT 1) AND blocked.status = 'failed'
        WHERE {where_clause}
        ORDER BY t.updated_at ASC, t.thread_id ASC",
        stop_presented = stop_requested("presented"),
        wake_presented = is_background_wake_run("presented"),
        stop_blocked = stop_requested("blocked"),
        wake_blocked = is_background_wake_run("blocked"),
        runless_status = runless_work_column("status"),
        runless_started = runless_work_column("started_at"),
        silent_later = is_silent_run("later"),
        presented = presented_run_id("t.thread_id"),
    )
}

struct ShellRow {
    thread_id: String,
    payload_json: String,
    fork_run_ids_json: Option<String>,
    forked_from_run_source_thread_id: Option<String>,
    latest_run_id: Option<String>,
    latest_run_status: Option<String>,
    latest_run_requested_at: Option<String>,
    latest_run_started_at: Option<String>,
    latest_run_completed_at: Option<String>,
    latest_run_stop_requested: bool,
    latest_run_background_wake: bool,
    active_run_id: Option<String>,
    active_run_status: Option<String>,
    activity_run_status: Option<String>,
    activity_run_started_at: Option<String>,
    runless_work_status: Option<String>,
    runless_work_started_at: Option<String>,
    last_error: Option<String>,
    terminal_failure_payload_json: Option<String>,
    blocking_run_id: Option<String>,
    blocking_run_requested_at: Option<String>,
    blocking_run_started_at: Option<String>,
    blocking_run_completed_at: Option<String>,
    blocking_run_stop_requested: bool,
    blocking_run_background_wake: bool,
    blocking_failure_payload_json: Option<String>,
    pending_request_payload_json: Option<String>,
    pending_secret_request_payload_json: Option<String>,
    pending_link_request_payload_json: Option<String>,
    latest_user_message_at: Option<String>,
    latest_user_authored_message_at: Option<String>,
    has_actionable_proposed_plan: bool,
}

/// `json_extract` of a JSON string field comes back as TEXT; anything else is read as absent.
fn opt_text(row: &Row<'_>, name: &str) -> rusqlite::Result<Option<String>> {
    use rusqlite::types::ValueRef;
    Ok(match row.get_ref(name)? {
        ValueRef::Text(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Integer(value) => Some(value.to_string()),
        ValueRef::Real(value) => Some(value.to_string()),
        _ => None,
    })
}

fn flag(row: &Row<'_>, name: &str) -> rusqlite::Result<bool> {
    Ok(row.get::<_, Option<i64>>(name)? == Some(1))
}

impl ShellRow {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            thread_id: row.get("thread_id")?,
            payload_json: row.get("payload_json")?,
            fork_run_ids_json: opt_text(row, "fork_run_ids_json")?,
            forked_from_run_source_thread_id: opt_text(row, "forked_from_run_source_thread_id")?,
            latest_run_id: opt_text(row, "latest_run_id")?,
            latest_run_status: opt_text(row, "latest_run_status")?,
            latest_run_requested_at: opt_text(row, "latest_run_requested_at")?,
            latest_run_started_at: opt_text(row, "latest_run_started_at")?,
            latest_run_completed_at: opt_text(row, "latest_run_completed_at")?,
            latest_run_stop_requested: flag(row, "latest_run_stop_requested")?,
            latest_run_background_wake: flag(row, "latest_run_background_wake")?,
            active_run_id: opt_text(row, "active_run_id")?,
            active_run_status: opt_text(row, "active_run_status")?,
            activity_run_status: opt_text(row, "activity_run_status")?,
            activity_run_started_at: opt_text(row, "activity_run_started_at")?,
            runless_work_status: opt_text(row, "runless_work_status")?,
            runless_work_started_at: opt_text(row, "runless_work_started_at")?,
            last_error: opt_text(row, "last_error")?,
            terminal_failure_payload_json: opt_text(row, "terminal_failure_payload_json")?,
            blocking_run_id: opt_text(row, "blocking_run_id")?,
            blocking_run_requested_at: opt_text(row, "blocking_run_requested_at")?,
            blocking_run_started_at: opt_text(row, "blocking_run_started_at")?,
            blocking_run_completed_at: opt_text(row, "blocking_run_completed_at")?,
            blocking_run_stop_requested: flag(row, "blocking_run_stop_requested")?,
            blocking_run_background_wake: flag(row, "blocking_run_background_wake")?,
            blocking_failure_payload_json: opt_text(row, "blocking_failure_payload_json")?,
            pending_request_payload_json: opt_text(row, "pending_request_payload_json")?,
            pending_secret_request_payload_json: opt_text(
                row,
                "pending_secret_request_payload_json",
            )?,
            pending_link_request_payload_json: opt_text(row, "pending_link_request_payload_json")?,
            latest_user_message_at: opt_text(row, "latest_user_message_at")?,
            latest_user_authored_message_at: opt_text(row, "latest_user_authored_message_at")?,
            has_actionable_proposed_plan: flag(row, "has_actionable_proposed_plan")?,
        })
    }
}

fn select_rows(connection: &Connection, filter: &RowFilter<'_>) -> rusqlite::Result<Vec<ShellRow>> {
    let sql = select_shell_thread_rows_sql(filter);
    let mut statement = connection.prepare(&sql)?;
    let rows = match filter {
        RowFilter::Ids(ids) => statement
            .query_map([id_list(ids)], ShellRow::from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        RowFilter::Location(_) => statement
            .query_map([], ShellRow::from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?,
    };
    Ok(rows)
}

fn id_list(ids: &[String]) -> String {
    Value::from(ids.to_vec()).to_string()
}

const HELD_QUEUED_INPUT_COUNT: &str =
    "(SELECT COUNT(*) FROM orchestration_v2_projection_turn_items held
    INDEXED BY orchestration_v2_projection_turn_items_queued_input_idx
  WHERE held.run_id = counts.run_key
    AND held.type = 'user_message'
    AND json_valid(held.payload_json)
    AND json_extract(held.payload_json, '$.inputIntent') = 'queued_turn'
    AND NOT EXISTS (SELECT 1 FROM orchestration_v2_projection_runs AS started
      WHERE started.run_id = held.run_id AND started.status <> 'queued'
        AND json_extract(started.payload_json, '$.startedAt') IS NOT NULL))";

/// `selectShellItemCounts`: thread totals minus hidden runs' items, plus the runless count.
fn item_counts(
    connection: &Connection,
    ids: &[String],
) -> rusqlite::Result<HashMap<String, (i64, i64)>> {
    let sql = format!(
        "SELECT totals.thread_id,
          totals.item_count - COALESCE((
            SELECT SUM(CASE WHEN r.status = 'rolled_back' THEN counts.item_count ELSE {HELD_QUEUED_INPUT_COUNT} END)
            FROM orchestration_v2_projection_runs r
              INDEXED BY orchestration_v2_projection_runs_hidden_items_idx
            JOIN orchestration_v2_projection_turn_item_counts counts
              ON counts.thread_id = r.thread_id AND counts.run_key = r.run_id
            WHERE r.thread_id = totals.thread_id
              AND r.status IN ('rolled_back', 'queued', 'cancelled')
          ), 0) AS item_count,
          COALESCE((SELECT runless.item_count FROM orchestration_v2_projection_turn_item_counts runless
            WHERE runless.thread_id = totals.thread_id AND runless.run_key = ''), 0) AS runless_item_count
        FROM orchestration_v2_projection_thread_item_counts totals
        WHERE totals.thread_id IN (SELECT value FROM json_each(?1))"
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map([id_list(ids)], |row| {
        Ok((row.get::<_, String>(0)?, (row.get(1)?, row.get(2)?)))
    })?;
    rows.collect()
}

struct ShellRun {
    ordinal: i64,
    rolled_back_at: Option<i64>,
}

/// `selectShellRunRows` + `selectShellRunItemCounts`, for fork sources only.
#[allow(clippy::type_complexity)]
fn fork_source_runs(
    connection: &Connection,
    ids: &[String],
) -> rusqlite::Result<(
    HashMap<String, HashMap<String, ShellRun>>,
    HashMap<String, Vec<(String, i64)>>,
)> {
    let mut runs: HashMap<String, HashMap<String, ShellRun>> = HashMap::new();
    let mut statement = connection.prepare(
        "SELECT thread_id, run_id, ordinal, CASE WHEN status = 'rolled_back' THEN completed_at END
         FROM orchestration_v2_projection_runs
         WHERE thread_id IN (SELECT value FROM json_each(?1))",
    )?;
    let mut rows = statement.query([id_list(ids)])?;
    while let Some(row) = rows.next()? {
        let rolled_back_at: Option<String> = row.get(3)?;
        runs.entry(row.get(0)?).or_default().insert(
            row.get(1)?,
            ShellRun {
                ordinal: row.get(2)?,
                rolled_back_at: rolled_back_at.as_deref().and_then(crate::time::parse_iso),
            },
        );
    }
    let sql = format!(
        "SELECT per_run.thread_id, per_run.run_key,
          per_run.item_count - CASE
            WHEN EXISTS (SELECT 1 FROM orchestration_v2_projection_runs AS run
                INDEXED BY orchestration_v2_projection_runs_run_status_idx
              WHERE run.run_id = per_run.run_key
                AND (run.status IN ('queued', 'cancelled')
                  OR (run.status = 'rolled_back' AND EXISTS (
                    SELECT 1 FROM orchestration_v2_projection_run_attempts AS attempt
                    WHERE attempt.run_id = run.run_id AND attempt.status = 'cancelled'))))
            THEN {held}
            ELSE 0
          END AS item_count
        FROM orchestration_v2_projection_turn_item_counts AS per_run
        WHERE per_run.run_key <> '' AND per_run.thread_id IN (SELECT value FROM json_each(?1))",
        held = HELD_QUEUED_INPUT_COUNT.replace("counts.run_key", "per_run.run_key"),
    );
    let mut counts: HashMap<String, Vec<(String, i64)>> = HashMap::new();
    let mut statement = connection.prepare(&sql)?;
    let mut rows = statement.query([id_list(ids)])?;
    while let Some(row) = rows.next()? {
        counts
            .entry(row.get(0)?)
            .or_default()
            .push((row.get(1)?, row.get(2)?));
    }
    Ok((runs, counts))
}

/// `selectShellPendingTurnItemRows`: open background work, owed deliveries, and live tool items
/// of running runs.
fn pending_turn_items(
    connection: &Connection,
    ids: &[String],
    active_run_ids: &[String],
) -> rusqlite::Result<HashMap<String, Vec<Value>>> {
    let mut sql = String::from(
        "SELECT i.thread_id, i.payload_json, p.provider_instance_id AS owning_provider_instance_id,
           0 AS owed_delivery
         FROM orchestration_v2_projection_turn_items i
           INDEXED BY orchestration_v2_projection_turn_items_shell_pending_idx
         LEFT JOIN orchestration_v2_projection_provider_threads p
           ON p.provider_thread_id = i.provider_thread_id
         LEFT JOIN orchestration_v2_projection_runs r ON r.run_id = i.run_id
         WHERE i.type IN ('command_execution', 'dynamic_tool', 'subagent')
           AND i.status NOT IN ('completed', 'interrupted', 'failed', 'cancelled')
           AND (i.run_id IS NULL OR r.status <> 'rolled_back')
           AND i.thread_id IN (SELECT value FROM json_each(?1))
         UNION ALL
         SELECT i.thread_id, json_set(i.payload_json, '$.status', 'waiting') AS payload_json,
           NULL AS owning_provider_instance_id, 1 AS owed_delivery
         FROM orchestration_v2_projection_subagents task
           INDEXED BY orchestration_v2_projection_subagents_settled_idx
         CROSS JOIN orchestration_v2_projection_runs r ON r.run_id = task.run_id
         CROSS JOIN orchestration_v2_projection_turn_items i
           INDEXED BY orchestration_v2_projection_turn_items_node_ordinal_idx
           ON i.node_id = task.subagent_id AND i.thread_id = task.thread_id AND i.type = 'subagent'
         WHERE task.status IN ('completed', 'interrupted', 'failed', 'cancelled')
           AND r.status <> 'rolled_back'
           AND task.completion_delivery_state IN ('claimed', 'pending')
           AND task.origin = 'app_owned'
           AND task.thread_id IN (SELECT value FROM json_each(?1))
           AND i.status IN ('completed', 'interrupted', 'failed', 'cancelled')
           AND json_extract(r.payload_json, '$.delegatedCompletion.disposition') = 'open'
           AND json_extract(r.payload_json, '$.delegatedCompletion.delivery.messageId') IS NOT NULL",
    );
    if !active_run_ids.is_empty() {
        sql.push_str(
            " UNION ALL
         SELECT i.thread_id, i.payload_json, NULL AS owning_provider_instance_id, 0 AS owed_delivery
         FROM (SELECT DISTINCT value FROM json_each(?2)) active
         CROSS JOIN orchestration_v2_projection_runs active_run ON active_run.run_id = active.value
         CROSS JOIN orchestration_v2_projection_turn_items i
           INDEXED BY orchestration_v2_projection_turn_items_active_run_idx
           ON i.thread_id = active_run.thread_id AND i.run_id = active_run.run_id
         WHERE i.status IN ('pending', 'running', 'waiting')
           AND i.type IN ('file_change', 'file_search', 'web_search', 'compaction')
           AND i.status IN ('running', 'waiting')",
        );
    }
    let mut statement = connection.prepare(&sql)?;
    let mut rows = if active_run_ids.is_empty() {
        statement.query([id_list(ids)])?
    } else {
        statement.query(params![id_list(ids), id_list(active_run_ids)])?
    };
    let mut items: HashMap<String, Vec<Value>> = HashMap::new();
    while let Some(row) = rows.next()? {
        let mut item = parse_payload(&row.get::<_, String>(1)?)?;
        if let Some(object) = item.as_object_mut() {
            if let Some(owner) = row.get::<_, Option<String>>(2)? {
                object.insert("owningProviderInstanceId".into(), json!(owner));
            }
            if row.get::<_, i64>(3)? == 1 {
                object.insert("owedDelivery".into(), json!(true));
            }
        }
        items.entry(row.get(0)?).or_default().push(item);
    }
    Ok(items)
}

/// Provider threads keyed by app thread, decoded with their schema defaults.
fn provider_threads(
    connection: &Connection,
    ids: &[String],
) -> rusqlite::Result<HashMap<String, Vec<Value>>> {
    let mut statement = connection.prepare(
        "SELECT thread_id, payload_json FROM orchestration_v2_projection_provider_threads
         WHERE thread_id IN (SELECT value FROM json_each(?1))",
    )?;
    let mut rows = statement.query([id_list(ids)])?;
    let mut threads: HashMap<String, Vec<Value>> = HashMap::new();
    while let Some(row) = rows.next()? {
        let mut provider_thread = parse_payload(&row.get::<_, String>(1)?)?;
        super::thread::decode_provider_thread(&mut provider_thread);
        let thread_id = row
            .get::<_, Option<String>>(0)?
            .filter(|id| !id.is_empty())
            .or_else(|| str_field(&provider_thread, "appThreadId").map(str::to_owned));
        if let Some(thread_id) = thread_id {
            threads.entry(thread_id).or_default().push(provider_thread);
        }
    }
    Ok(threads)
}

/// `decodeThreadPayload` (`OrchestrationV2AppThreadJson`): decoding defaults, lenient keys,
/// and `DateTimeUtc` re-encoding.
pub fn decode_app_thread(thread: &mut Value) {
    let Some(object) = thread.as_object_mut() else {
        return;
    };
    default_key(object, "settledOverride", Value::Null);
    default_key(object, "settledAt", Value::Null);
    default_key(object, "lastVisitedAt", Value::Null);
    if object.get("tags").is_some_and(|tags| {
        !tags
            .as_array()
            .is_some_and(|list| list.iter().all(Value::is_string))
    }) {
        object.insert("tags".into(), json!([]));
    }
    if let Some(opens) = object.get("opens")
        && !(opens.is_null() || opens.is_object())
    {
        object.insert("opens".into(), Value::Null);
    }
    normalize_dates(
        object,
        &[
            "createdAt",
            "updatedAt",
            "archivedAt",
            "deletedAt",
            "settledAt",
            "unsettledAt",
            "snoozedUntil",
            "snoozedAt",
            "pinnedAt",
            "autoSettleDisabledAt",
            "activeOrderAt",
            "lastVisitedAt",
        ],
    );
    if let Some(Value::Array(links)) = object.get_mut("pullRequests") {
        for link in links.iter_mut().filter_map(Value::as_object_mut) {
            for key in ["watch", "endedWatch"] {
                if let Some(Value::Object(watch)) = link.get_mut(key) {
                    default_key(watch, "passedChecks", json!([]));
                }
            }
        }
    }
}

fn status_from_stored(status: Option<&str>) -> &'static str {
    match status {
        None => "idle",
        Some("preparing") => "preparing",
        Some("queued") => "queued",
        Some("starting") => "starting",
        Some("running") => "running",
        Some("waiting") => "waiting",
        Some("completed") => "completed",
        Some("interrupted") => "interrupted",
        Some("failed") => "failed",
        Some("cancelled") => "cancelled",
        Some("rolled_back") => "rolled_back",
        Some(_) => "failed",
    }
}

fn iso_or_null(text: Option<&str>) -> Value {
    text.map_or(Value::Null, |t| json!(crate::time::normalize_iso(t)))
}

/// `threadErrorSummary(failure, sessionError)`.
fn thread_error_summary(failure: Option<&Value>, session_error: Option<&str>) -> [Value; 4] {
    let failure_message = failure.and_then(|f| str_field(f, "message"));
    let current = if session_error.is_some() && session_error != failure_message {
        None
    } else {
        failure
    };
    let class = current.and_then(|f| f.get("class")).cloned();
    let usage_limit_reset_at = if class.as_ref().and_then(Value::as_str) == Some("usage_limit") {
        current.map_or(Value::Null, |f| or_null(f, "resetAt"))
    } else {
        Value::Null
    };
    [
        usage_limit_reset_at,
        session_error
            .map(|e| json!(e))
            .or_else(|| failure_message.map(|m| json!(m)))
            .unwrap_or(Value::Null),
        class.unwrap_or(Value::Null),
        current.map_or(Value::Null, |f| or_null(f, "code")),
    ]
}

fn error_failure(item: Option<&Value>) -> Option<&Value> {
    item.filter(|item| str_field(item, "type") == Some("error"))
        .and_then(|item| item.get("failure"))
}

const BACKGROUND_ITEM_TYPES: [&str; 3] = ["command_execution", "dynamic_tool", "subagent"];
const EXECUTION_ITEM_TYPES: [&str; 7] = [
    "command_execution",
    "dynamic_tool",
    "subagent",
    "file_change",
    "file_search",
    "web_search",
    "compaction",
];

fn is_work_active(status: Option<&str>) -> bool {
    matches!(status, Some("pending" | "running" | "waiting"))
}

pub(super) fn pending_background_items(items: &[Value]) -> impl Iterator<Item = &Value> {
    items.iter().filter(|item| {
        let item_type = str_field(item, "type").unwrap_or_default();
        BACKGROUND_ITEM_TYPES.contains(&item_type)
            && is_work_active(str_field(item, "status"))
            && !(item_type == "dynamic_tool"
                && item
                    .get("input")
                    .and_then(Value::as_object)
                    .is_some_and(|input| input.get("persistent") == Some(&json!(true))))
    })
}

fn native_task_id(item: &Value) -> String {
    if str_field(item, "type") == Some("subagent")
        && str_field(item, "origin") == Some("app_owned")
        && let Some(id) = str_field(item, "subagentId").filter(|id| !id.is_empty())
    {
        return id.to_owned();
    }
    item.get("nativeItemRef")
        .and_then(|r| str_field(r, "nativeId"))
        .filter(|id| !id.is_empty())
        .or_else(|| str_field(item, "id"))
        .unwrap_or_default()
        .to_owned()
}

fn trimmed_non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

fn task_description(item: &Value) -> Option<String> {
    if let Some(title) = trimmed_non_empty(str_field(item, "title")) {
        return Some(title);
    }
    match str_field(item, "type") {
        Some("command_execution") => trimmed_non_empty(str_field(item, "input")),
        Some("dynamic_tool") => trimmed_non_empty(str_field(item, "toolName")),
        Some("subagent") => trimmed_non_empty(str_field(item, "prompt")),
        _ => None,
    }
}

fn task_from_item(task_id: &str, item: &Value) -> Value {
    let mut task = Map::new();
    task.insert("taskId".into(), json!(task_id));
    if let Some(description) = task_description(item) {
        task.insert("description".into(), json!(description));
    }
    let item_id = str_field(item, "id").unwrap_or_default();
    let native_or_id = item
        .get("nativeItemRef")
        .and_then(|r| str_field(r, "nativeId"))
        .filter(|id| !id.is_empty())
        .unwrap_or(item_id);
    if task_id != native_or_id {
        task.insert("nativeItemId".into(), json!(item_id));
    }
    match str_field(item, "type") {
        Some("subagent") => {
            task.insert("kind".into(), json!("subagent"));
            if let Some(owner) = item.get("owningProviderInstanceId") {
                task.insert("providerInstanceId".into(), owner.clone());
            }
            if let Some(child) = item.get("childThreadId").filter(|c| !c.is_null()) {
                task.insert("childThreadId".into(), child.clone());
            }
        }
        Some("command_execution") => {
            let kind = if item.get("monitor") == Some(&json!(true)) {
                "monitor"
            } else {
                "command"
            };
            task.insert("kind".into(), json!(kind));
        }
        _ => {
            task.insert("kind".into(), json!("background_task"));
        }
    }
    Value::Object(task)
}

fn pull_request_watch_tasks(pull_requests: Option<&Value>) -> Vec<Value> {
    let Some(links) = pull_requests.and_then(Value::as_array) else {
        return Vec::new();
    };
    links
        .iter()
        .filter_map(|link| {
            let watch = link.get("watch")?;
            if str_field(link, "source") == Some("stack-dismissed") {
                return None;
            }
            let number = link.get("number").cloned().unwrap_or(Value::Null);
            let mut task = Map::new();
            task.insert(
                "taskId".into(),
                json!(format!(
                    "pull-request-watch:{}/{}#{}",
                    str_field(link, "host").unwrap_or_default().to_lowercase(),
                    str_field(link, "repository")
                        .unwrap_or_default()
                        .to_lowercase(),
                    number
                )),
            );
            task.insert(
                "description".into(),
                json!(format!("Watching pull request #{number}")),
            );
            task.insert("kind".into(), json!("monitor"));
            let quiet = watch.get("checksPending") == Some(&json!(false))
                && str_field(watch, "until") != Some("merged")
                && link.get("snapshot").and_then(|s| str_field(s, "state")) != Some("merged");
            if !quiet {
                task.insert("awaited".into(), json!(true));
            }
            Some(Value::Object(task))
        })
        .collect()
}

fn scoped_provider_threads<'a>(
    provider_threads: &'a [Value],
    active_provider_thread_id: Option<&str>,
) -> impl Iterator<Item = &'a Value> {
    provider_threads.iter().filter(move |thread| {
        active_provider_thread_id.is_none_or(|active| str_field(thread, "id") == Some(active))
    })
}

/// `derivePendingBackgroundWork` (`packages/shared/src/orchestrationV2PendingBackgroundWork.ts`).
pub(super) fn derive_pending_background_work(
    latest_run_status: Option<&str>,
    provider_threads: &[Value],
    items: &[Value],
    active_provider_thread_id: Option<&str>,
    has_active_run: bool,
    pull_requests: Option<&Value>,
) -> Vec<Value> {
    if has_active_run {
        return Vec::new();
    }
    let Some(status) = latest_run_status.filter(|s| *s != "rolled_back") else {
        return pull_request_watch_tasks(pull_requests);
    };
    if !matches!(
        status,
        "cancelled" | "completed" | "failed" | "interrupted" | "waiting"
    ) {
        return Vec::new();
    }
    let mut order: Vec<String> = Vec::new();
    let mut by_id: HashMap<String, Value> = HashMap::new();
    for provider_thread in scoped_provider_threads(provider_threads, active_provider_thread_id) {
        let tasks = provider_thread
            .get("pendingBackgroundTasks")
            .and_then(Value::as_array);
        for task in tasks.into_iter().flatten() {
            let Some(task_id) = str_field(task, "taskId").filter(|id| !id.is_empty()) else {
                continue;
            };
            if by_id.contains_key(task_id) {
                continue;
            }
            let mut named = task.as_object().cloned().unwrap_or_default();
            let description = named
                .remove("description")
                .and_then(|d| d.as_str().map(|d| d.trim().to_owned()));
            if str_field(task, "kind") == Some("subagent") {
                named.insert(
                    "providerInstanceId".into(),
                    or_null(provider_thread, "providerInstanceId"),
                );
            }
            if let Some(description) = description.filter(|d| !d.is_empty()) {
                named.insert("description".into(), json!(description));
            }
            order.push(task_id.to_owned());
            by_id.insert(task_id.to_owned(), Value::Object(named));
        }
    }
    for item in pending_background_items(items) {
        let task_id = native_task_id(item);
        if by_id.contains_key(&task_id) {
            continue;
        }
        order.push(task_id.clone());
        by_id.insert(task_id.clone(), task_from_item(&task_id, item));
    }
    for task in pull_request_watch_tasks(pull_requests) {
        let task_id = str_field(&task, "taskId").unwrap_or_default().to_owned();
        if !by_id.contains_key(&task_id) {
            order.push(task_id.clone());
        }
        by_id.insert(task_id, task);
    }
    let mut child_thread_ids = HashSet::new();
    order
        .into_iter()
        .filter_map(|id| by_id.remove(&id))
        .filter(|task| {
            if str_field(task, "kind") != Some("subagent") {
                return true;
            }
            match str_field(task, "childThreadId") {
                None => true,
                Some(child) => child_thread_ids.insert(child.to_owned()),
            }
        })
        .collect()
}

/// `deriveRunningSubagentCount`.
fn derive_running_subagent_count(
    latest_run_status: Option<&str>,
    provider_threads: &[Value],
    items: &[Value],
    active_provider_thread_id: Option<&str>,
) -> usize {
    if latest_run_status == Some("rolled_back") {
        return 0;
    }
    let mut order: Vec<String> = Vec::new();
    let mut by_id: HashMap<String, Option<String>> = HashMap::new();
    let mut record = |task_id: String, child: Option<String>| match by_id.get(&task_id) {
        None => {
            order.push(task_id.clone());
            by_id.insert(task_id, child);
        }
        Some(None) if child.is_some() => {
            by_id.insert(task_id, child);
        }
        Some(_) => {}
    };
    for provider_thread in scoped_provider_threads(provider_threads, active_provider_thread_id) {
        let tasks = provider_thread
            .get("pendingBackgroundTasks")
            .and_then(Value::as_array);
        for task in tasks.into_iter().flatten() {
            let task_id = str_field(task, "taskId").unwrap_or_default();
            if str_field(task, "kind") != Some("subagent") || task_id.is_empty() {
                continue;
            }
            record(
                task_id.to_owned(),
                str_field(task, "childThreadId").map(str::to_owned),
            );
        }
    }
    for item in pending_background_items(items) {
        if str_field(item, "type") != Some("subagent") {
            continue;
        }
        record(
            native_task_id(item),
            str_field(item, "childThreadId").map(str::to_owned),
        );
    }
    let mut children = HashSet::new();
    order
        .iter()
        .filter(|id| match by_id.get(*id).cloned().flatten() {
            Some(child) => children.insert(child),
            None => true,
        })
        .count()
}

/// `deriveBlockedOnThreadWait`: every live execution item of the running run is a thread wait.
fn derive_blocked_on_thread_wait(active_running_run_id: Option<&str>, items: &[Value]) -> bool {
    let Some(run_id) = active_running_run_id else {
        return false;
    };
    let mut has_wait = false;
    for item in items {
        let item_type = str_field(item, "type").unwrap_or_default();
        let status = str_field(item, "status");
        if str_field(item, "runId") != Some(run_id)
            || !EXECUTION_ITEM_TYPES.contains(&item_type)
            || !matches!(status, Some("running" | "waiting"))
            || (item_type == "subagent" && str_field(item, "origin") == Some("app_owned"))
        {
            continue;
        }
        if item_type != "dynamic_tool" {
            return false;
        }
        let tool = resolve_t3_tool(str_field(item, "toolName"));
        let waits = tool == Some("t3_thread_wait")
            || (tool == Some("delegate_task")
                && item
                    .get("input")
                    .and_then(Value::as_object)
                    .is_some_and(|input| input.get("mode") == Some(&json!("wait"))));
        if !waits {
            return false;
        }
        has_wait = true;
    }
    has_wait
}

fn provider_instance_history(thread_id: &str, provider_threads: &[Value]) -> Vec<Value> {
    let mut owned: Vec<&Value> = provider_threads
        .iter()
        .filter(|t| {
            str_field(t, "appThreadId") == Some(thread_id)
                && t.get("ownerNodeId").is_none_or(Value::is_null)
        })
        .collect();
    owned.sort_by(|left, right| {
        date_ms(left, "createdAt")
            .cmp(&date_ms(right, "createdAt"))
            .then_with(|| {
                locale_compare(
                    str_field(left, "id").unwrap_or_default(),
                    str_field(right, "id").unwrap_or_default(),
                )
            })
    });
    let mut history: Vec<Value> = Vec::new();
    for thread in owned {
        let instance = or_null(thread, "providerInstanceId");
        if !history.contains(&instance) {
            history.push(instance);
        }
    }
    history
}

/// `inheritedRunFork`: forks from a run, side chats excluded.
pub fn inherited_run_fork(thread: &Value) -> Option<&Value> {
    let forked_from = thread.get("forkedFrom")?;
    let side_chat = thread
        .get("lineage")
        .and_then(|l| l.get("sideChat"))
        .is_some_and(|s| s == &json!(true));
    (str_field(forked_from, "type") == Some("run") && !side_chat).then_some(forked_from)
}

struct ShellState {
    thread: Value,
    shell: Map<String, Value>,
    item_count: i64,
    runless_item_count: i64,
    inherited_run_ids: Option<HashSet<String>>,
}

#[allow(clippy::too_many_lines)]
fn shell_state(
    row: &ShellRow,
    item_counts: &HashMap<String, (i64, i64)>,
    provider_threads_by_thread: &HashMap<String, Vec<Value>>,
    pending_items_by_thread: &HashMap<String, Vec<Value>>,
) -> rusqlite::Result<ShellState> {
    let mut thread = parse_payload(&row.payload_json)?;
    decode_app_thread(&mut thread);
    let thread_id = str_field(&thread, "id")
        .unwrap_or(&row.thread_id)
        .to_owned();
    let latest_user_authored_ms = row
        .latest_user_authored_message_at
        .as_deref()
        .and_then(crate::time::parse_iso);

    let mut waiting_cards: Vec<Value> = Vec::new();
    for payload in [
        &row.pending_secret_request_payload_json,
        &row.pending_link_request_payload_json,
    ]
    .into_iter()
    .flatten()
    {
        waiting_cards.push(parse_payload(payload)?);
    }
    let card_moment =
        |item: &Value| date_ms(item, "startedAt").or_else(|| date_ms(item, "updatedAt"));
    waiting_cards.retain(|item| {
        str_field(item, "type") != Some("link_request")
            || latest_user_authored_ms
                .is_none_or(|moved| card_moment(item).is_some_and(|at| moved <= at))
    });
    let mut pending_runtime_request = match &row.pending_request_payload_json {
        None => Value::Null,
        Some(payload) => {
            let request = parse_payload(payload)?;
            let blocking = request
                .get("responseCapability")
                .and_then(|c| str_field(c, "type"))
                != Some("message");
            json!({
                "id": or_null(&request, "id"),
                "kind": or_null(&request, "kind"),
                "createdAt": iso_or_null(str_field(&request, "createdAt")),
                "blocking": blocking,
            })
        }
    };
    if (pending_runtime_request.is_null()
        || str_field(&pending_runtime_request, "kind") == Some("user_input"))
        && !waiting_cards.is_empty()
    {
        let mut sorted: Vec<&Value> = waiting_cards.iter().collect();
        sorted.sort_by_key(|card| std::cmp::Reverse(date_ms(card, "updatedAt")));
        let card = sorted.first().copied().filter(|card| {
            matches!(
                str_field(card, "type"),
                Some("secret_request" | "link_request")
            ) && card.get("nodeId").is_some_and(|n| !n.is_null())
        });
        if let Some(card) = card {
            let created_at = str_field(card, "startedAt").or_else(|| str_field(card, "updatedAt"));
            let as_input = json!({
                "id": or_null(card, "id"),
                "kind": "user_input",
                "createdAt": iso_or_null(created_at),
                "blocking": true,
                "userOnly": true,
            });
            let newer = pending_runtime_request.is_null()
                || date_ms(&as_input, "createdAt")
                    >= date_ms(&pending_runtime_request, "createdAt");
            if newer {
                pending_runtime_request = as_input;
            }
        }
    }

    let mut terminal_failure_item = row
        .terminal_failure_payload_json
        .as_deref()
        .map(parse_payload)
        .transpose()?;
    let mut latest_run_id = row.latest_run_id.clone();
    let mut latest_run_status = status_from_stored(row.latest_run_status.as_deref());
    let mut latest_run_requested_at = row.latest_run_requested_at.clone();
    let mut latest_run_started_at = row.latest_run_started_at.clone();
    let mut latest_run_completed_at = row.latest_run_completed_at.clone();
    let mut latest_run_stop_requested = row.latest_run_stop_requested;
    let mut latest_run_background_wake = row.latest_run_background_wake;
    if let (Some(blocking_run_id), Some(payload)) =
        (&row.blocking_run_id, &row.blocking_failure_payload_json)
        && let Ok(blocking_failure) = serde_json::from_str::<Value>(payload)
    {
        let [_, _, class, _] = thread_error_summary(
            error_failure(Some(&blocking_failure)),
            row.last_error.as_deref(),
        );
        if class == json!("usage_limit") {
            terminal_failure_item = Some(blocking_failure);
            latest_run_id = Some(blocking_run_id.clone());
            latest_run_stop_requested = row.blocking_run_stop_requested;
            latest_run_background_wake = row.blocking_run_background_wake;
            latest_run_status = "failed";
            latest_run_requested_at = row.blocking_run_requested_at.clone();
            latest_run_started_at = row.blocking_run_started_at.clone();
            latest_run_completed_at = row.blocking_run_completed_at.clone();
        }
    }

    let empty = Vec::new();
    let provider_threads = provider_threads_by_thread.get(&thread_id).unwrap_or(&empty);
    let pending_items = pending_items_by_thread.get(&thread_id).unwrap_or(&empty);
    let active_provider_thread_id = str_field(&thread, "activeProviderThreadId");
    let background_run_status = latest_run_id
        .as_ref()
        .filter(|_| latest_run_status != "idle")
        .map(|_| latest_run_status);
    let pending_background_tasks = derive_pending_background_work(
        background_run_status,
        provider_threads,
        pending_items,
        active_provider_thread_id,
        row.active_run_id.is_some(),
        thread.get("pullRequests"),
    );
    let not_owed: Vec<Value> = pending_items
        .iter()
        .filter(|item| item.get("owedDelivery") != Some(&json!(true)))
        .cloned()
        .collect();
    let running_subagent_count = derive_running_subagent_count(
        background_run_status,
        provider_threads,
        &not_owed,
        active_provider_thread_id,
    );
    let blocked_on_thread_wait = derive_blocked_on_thread_wait(
        row.active_run_id
            .as_deref()
            .filter(|_| row.active_run_status.as_deref() == Some("running")),
        pending_items,
    );

    let run_activity = row
        .activity_run_status
        .as_deref()
        .filter(|s| matches!(*s, "preparing" | "starting" | "running" | "waiting"));
    let runless_activity = if run_activity.is_none() {
        match row.runless_work_status.as_deref() {
            Some("pending") => Some("starting"),
            Some(status @ ("running" | "waiting")) => Some(status),
            _ => None,
        }
    } else {
        None
    };
    let activity_started_at = if runless_activity.is_none() {
        row.activity_run_started_at.as_deref()
    } else {
        row.runless_work_started_at.as_deref()
    };
    let [
        usage_limit_reset_at,
        last_error,
        last_error_class,
        last_error_code,
    ] = thread_error_summary(
        error_failure(terminal_failure_item.as_ref()),
        row.last_error.as_deref(),
    );
    let goal = provider_threads
        .iter()
        .find(|t| {
            active_provider_thread_id.is_some() && str_field(t, "id") == active_provider_thread_id
        })
        .map_or(Value::Null, |t| or_null(t, "goal"));
    let (item_count, runless_item_count) = item_counts.get(&thread_id).copied().unwrap_or((0, 0));

    // `shellFromState`, keys in `OrchestrationV2ThreadShell` field order.
    let t = &thread;
    let mut shell = Map::new();
    let mut put = |key: &str, value: Value| {
        shell.insert(key.to_owned(), value);
    };
    put("createdBy", or_null(t, "createdBy"));
    put("creationSource", or_null(t, "creationSource"));
    put("id", or_null(t, "id"));
    put("projectId", or_null(t, "projectId"));
    put("title", or_null(t, "title"));
    put("providerInstanceId", or_null(t, "providerInstanceId"));
    put("modelSelection", or_null(t, "modelSelection"));
    put("runtimeMode", or_null(t, "runtimeMode"));
    put("interactionMode", or_null(t, "interactionMode"));
    put("branch", or_null(t, "branch"));
    put("worktreePath", or_null(t, "worktreePath"));
    if let Some(linked) = t.get("linkedPullRequest") {
        put("linkedPullRequest", linked.clone());
    }
    put("pullRequests", thread_pull_requests(t));
    if let Some(value) = t.get("branchPullRequest") {
        put("branchPullRequest", value.clone());
    }
    if let Some(value) = t.get("issues") {
        put("issues", value.clone());
    }
    put("lineage", or_null(t, "lineage"));
    put("forkedFrom", or_null(t, "forkedFrom"));
    put(
        "activeProviderThreadId",
        or_null(t, "activeProviderThreadId"),
    );
    for key in [
        "historyOrigin",
        "linkOrigin",
        "delegatedFrom",
        "workflowRun",
        "workflowRun",
        "handoff",
    ] {
        if let Some(value) = t.get(key) {
            put(key, value.clone());
        }
    }
    put(
        "latestRunId",
        latest_run_id.map_or(Value::Null, Value::from),
    );
    put(
        "latestRunRequestedAt",
        iso_or_null(latest_run_requested_at.as_deref()),
    );
    put(
        "latestRunStartedAt",
        iso_or_null(latest_run_started_at.as_deref()),
    );
    put(
        "latestRunCompletedAt",
        iso_or_null(latest_run_completed_at.as_deref()),
    );
    put("latestRunStopRequested", json!(latest_run_stop_requested));
    put("latestRunBackgroundWake", json!(latest_run_background_wake));
    put(
        "activeRunId",
        row.active_run_id.clone().map_or(Value::Null, Value::from),
    );
    put("activityRunStartedAt", iso_or_null(activity_started_at));
    put(
        "activityRunStatus",
        run_activity
            .or(runless_activity)
            .map_or(Value::Null, Value::from),
    );
    put("blockedOnThreadWait", json!(blocked_on_thread_wait));
    put("status", json!(latest_run_status));
    put("lastError", last_error);
    put("lastErrorClass", last_error_class);
    put("lastErrorCode", last_error_code);
    put("usageLimitResetAt", usage_limit_reset_at);
    put("pendingRuntimeRequest", pending_runtime_request);
    let guest_pending = t
        .get("guestShare")
        .and_then(|share| share.get("messages"))
        .and_then(Value::as_array)
        .map_or(0, |messages| {
            messages
                .iter()
                .filter(|m| str_field(m, "status") == Some("pending"))
                .count()
        });
    put("pendingGuestMessageCount", json!(guest_pending));
    put("latestVisibleMessage", Value::Null);
    put(
        "latestUserMessageAt",
        iso_or_null(row.latest_user_message_at.as_deref()),
    );
    put(
        "latestUserAuthoredMessageAt",
        iso_or_null(row.latest_user_authored_message_at.as_deref()),
    );
    put(
        "hasActionableProposedPlan",
        json!(row.has_actionable_proposed_plan),
    );
    let has_subagent_task = pending_background_tasks
        .iter()
        .any(|task| str_field(task, "kind") == Some("subagent"));
    put(
        "pendingBackgroundTasks",
        Value::from(pending_background_tasks),
    );
    if running_subagent_count > 0 || has_subagent_task {
        put("runningSubagentCount", json!(running_subagent_count));
    }
    put(
        "providerInstanceHistory",
        Value::from(provider_instance_history(&thread_id, provider_threads)),
    );
    put("goal", goal);
    put("itemCount", json!(item_count));
    // visibleItemCount is filled in once every state (fork sources included) is known.
    put("visibleItemCount", json!(item_count));
    put("createdAt", or_null(t, "createdAt"));
    put("updatedAt", or_null(t, "updatedAt"));
    put("archivedAt", or_null(t, "archivedAt"));
    put("settledOverride", or_null(t, "settledOverride"));
    put("settledAt", or_null(t, "settledAt"));
    for key in ["unsettledAt", "snoozedUntil", "snoozedAt"] {
        put(key, or_null(t, key));
    }
    put("limitRecovery", or_null(t, "limitRecovery"));
    for key in ["pinnedAt", "autoSettleDisabledAt", "pinOrderKey"] {
        put(key, or_null(t, key));
    }
    if let Some(key) = t.get("activeOrderKey") {
        put("activeOrderKey", key.clone());
        if !key.is_null() {
            put("activeOrderAt", or_null(t, "activeOrderAt"));
        }
    }
    if t.get("tags")
        .and_then(Value::as_array)
        .is_some_and(|tags| !tags.is_empty())
    {
        put("tags", or_null(t, "tags"));
    }
    if t.get("group").is_some_and(|g| !g.is_null()) {
        put("group", or_null(t, "group"));
    }
    if let Some(value) = t.get("toolOverrides") {
        put("toolOverrides", value.clone());
    }
    put("lastVisitedAt", or_null(t, "lastVisitedAt"));
    for key in ["opens", "titleRegeneration", "lastTitleRegeneration"] {
        put(key, or_null(t, key));
    }
    put("deletedAt", or_null(t, "deletedAt"));

    let inherited_run_ids = row
        .fork_run_ids_json
        .as_deref()
        .and_then(|json| serde_json::from_str::<Vec<String>>(json).ok())
        .map(|ids| ids.into_iter().collect());
    Ok(ShellState {
        thread,
        shell,
        item_count,
        runless_item_count,
        inherited_run_ids,
    })
}

/// `threadPullRequestsOf`: the stored list, else one entry synthesized from the legacy link.
pub(crate) fn thread_pull_requests(thread: &Value) -> Value {
    if let Some(list) = thread.get("pullRequests") {
        return list.clone();
    }
    match thread.get("linkedPullRequest").filter(|l| !l.is_null()) {
        None => json!([]),
        Some(linked) => {
            let url = str_field(linked, "url").unwrap_or_default();
            let (host, repository) = legacy_pull_request_key(linked, url);
            json!([{
                "host": host,
                "repository": repository,
                "number": or_null(linked, "number"),
                "url": url,
                "source": "manual",
                "linkedAt": "1970-01-01T00:00:00.000Z",
                "snapshot": null,
                "stack": null,
            }])
        }
    }
}

/// `legacyThreadPullRequestKey`'s common path: the URL's host name and the stored repository,
/// both lowercased. (The TS code also canonicalizes Azure DevOps and custom-port GitLab URLs.)
pub(crate) fn legacy_pull_request_key(linked: &Value, url: &str) -> (String, String) {
    let host = url
        .split_once("://")
        .and_then(|(_, rest)| rest.split(['/', '?', '#']).next())
        .map(|authority| {
            let authority = authority.rsplit('@').next().unwrap_or(authority);
            authority
                .split(':')
                .next()
                .unwrap_or(authority)
                .trim()
                .to_lowercase()
        })
        .filter(|host| !host.is_empty())
        .unwrap_or_else(|| "unknown".to_owned());
    (
        host,
        str_field(linked, "repository")
            .unwrap_or_default()
            .trim()
            .to_lowercase(),
    )
}

#[allow(clippy::type_complexity)]
fn visible_item_count(
    thread_id: &str,
    states: &HashMap<String, ShellState>,
    runs: &HashMap<String, HashMap<String, ShellRun>>,
    run_item_counts: &HashMap<String, Vec<(String, i64)>>,
    seen: &HashSet<String>,
) -> i64 {
    let Some(state) = states.get(thread_id) else {
        return 0;
    };
    let Some(forked_from) = inherited_run_fork(&state.thread) else {
        return state.item_count;
    };
    if seen.contains(thread_id) {
        return state.item_count;
    }
    let Some(source_id) = str_field(forked_from, "threadId") else {
        return state.item_count;
    };
    let Some(source) = states.get(source_id) else {
        return state.item_count;
    };
    let mut seen_next = seen.clone();
    seen_next.insert(thread_id.to_owned());
    let inherited_prefix = if inherited_run_fork(&source.thread).is_some() {
        visible_item_count(source_id, states, runs, run_item_counts, &seen_next) - source.item_count
    } else {
        0
    };
    let fork_created_at = date_ms(&state.thread, "createdAt").unwrap_or(i64::MAX);
    let empty_runs = HashMap::new();
    let source_runs = runs.get(source_id).unwrap_or(&empty_runs);
    let through_run = match str_field(forked_from, "runId").and_then(|id| source_runs.get(id)) {
        None => 0,
        Some(fork_run) => {
            let mut count = if str_field(&source.thread, "historyOrigin") == Some("v1_import") {
                source.runless_item_count
            } else {
                0
            };
            for (run_id, items) in run_item_counts.get(source_id).into_iter().flatten() {
                let Some(run) = source_runs.get(run_id) else {
                    continue;
                };
                let inherited = match &state.inherited_run_ids {
                    Some(ids) => ids.contains(run_id),
                    None => !run.rolled_back_at.is_some_and(|at| at < fork_created_at),
                };
                if run.ordinal <= fork_run.ordinal && inherited {
                    count += items;
                }
            }
            count
        }
    };
    inherited_prefix + through_run + 1 + state.item_count
}

/// Thread shell rows at `location`, in `updated_at, thread_id` order.
pub fn read_thread_shells(
    connection: &Connection,
    location: Location,
) -> rusqlite::Result<Vec<Value>> {
    read_shells(connection, &RowFilter::Location(location), Some(location))
}

/// One thread's shell row in either location, for live shell deltas; `None` once it is deleted.
pub fn read_thread_shell(
    connection: &Connection,
    thread_id: &str,
) -> rusqlite::Result<Option<Value>> {
    let live: bool = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_threads
         WHERE thread_id = ?1 AND deleted_at IS NULL)",
        [thread_id],
        |row| row.get(0),
    )?;
    if !live {
        return Ok(None);
    }
    let ids = [thread_id.to_owned()];
    Ok(read_shells(connection, &RowFilter::Ids(&ids), None)?.pop())
}

/// `readShellSnapshot({ location: "active", threadIds })`: the active shells among these threads.
pub fn read_active_thread_shells(
    connection: &Connection,
    thread_ids: &[String],
) -> rusqlite::Result<Vec<Value>> {
    let mut statement = connection.prepare(
        "SELECT thread_id FROM orchestration_v2_projection_threads
         WHERE thread_id IN (SELECT value FROM json_each(?1))
           AND deleted_at IS NULL AND archived_at IS NULL",
    )?;
    let live: Vec<String> = statement
        .query_map([json!(thread_ids).to_string()], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let ids: Vec<String> = thread_ids
        .iter()
        .filter(|id| live.contains(id))
        .cloned()
        .collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    read_shells(connection, &RowFilter::Ids(&ids), Some(Location::Active))
}

fn read_shells(
    connection: &Connection,
    filter: &RowFilter<'_>,
    location: Option<Location>,
) -> rusqlite::Result<Vec<Value>> {
    let target_rows = select_rows(connection, filter)?;
    let target_ids: Vec<String> = target_rows.iter().map(|r| r.thread_id.clone()).collect();
    let mut requested: HashSet<String> = target_ids.iter().cloned().collect();
    let mut all_rows = target_rows;
    let mut frontier: Vec<usize> = (0..all_rows.len()).collect();
    loop {
        let mut source_ids: Vec<String> = Vec::new();
        for index in &frontier {
            if let Some(source) = &all_rows[*index].forked_from_run_source_thread_id
                && !requested.contains(source)
                && !source_ids.contains(source)
            {
                source_ids.push(source.clone());
            }
        }
        if source_ids.is_empty() {
            break;
        }
        requested.extend(source_ids.iter().cloned());
        let start = all_rows.len();
        all_rows.extend(select_rows(connection, &RowFilter::Ids(&source_ids))?);
        frontier = (start..all_rows.len()).collect();
    }
    let ids: Vec<String> = all_rows.iter().map(|r| r.thread_id.clone()).collect();
    let mut fork_sources: Vec<String> = Vec::new();
    for row in &all_rows {
        if let Some(source) = &row.forked_from_run_source_thread_id
            && !fork_sources.contains(source)
        {
            fork_sources.push(source.clone());
        }
    }
    let active_running: Vec<String> = all_rows
        .iter()
        .filter(|r| r.active_run_status.as_deref() == Some("running"))
        .filter_map(|r| r.active_run_id.clone())
        .collect();
    let (counts, provider_threads, pending_items, (runs, run_item_counts)) = if ids.is_empty() {
        Default::default()
    } else {
        (
            item_counts(connection, &ids)?,
            provider_threads(connection, &ids)?,
            pending_turn_items(connection, &ids, &active_running)?,
            if fork_sources.is_empty() {
                Default::default()
            } else {
                fork_source_runs(connection, &fork_sources)?
            },
        )
    };
    let mut states: HashMap<String, ShellState> = HashMap::new();
    for row in &all_rows {
        let state = shell_state(row, &counts, &provider_threads, &pending_items)?;
        let id = str_field(&state.thread, "id")
            .unwrap_or(&row.thread_id)
            .to_owned();
        states.insert(id, state);
    }
    let mut shells = Vec::with_capacity(target_ids.len());
    for id in &target_ids {
        let visible = visible_item_count(id, &states, &runs, &run_item_counts, &HashSet::new());
        let Some(state) = states.get(id) else {
            continue;
        };
        let mut shell = state.shell.clone();
        shell.insert("visibleItemCount".into(), json!(visible));
        let archived = shell.get("archivedAt").is_some_and(|a| !a.is_null());
        if location.is_none_or(|location| archived == (location == Location::Archive)) {
            shells.push(Value::Object(shell));
        }
    }
    Ok(shells)
}

/// `ProjectStore.listShells`: live projects (archived included), oldest first.
pub fn read_project_shells(connection: &Connection) -> rusqlite::Result<Vec<Value>> {
    let mut statement = connection.prepare(
        "SELECT project_id, title, has_custom_title, workspace_root, default_model_selection_json,
           default_thread_env_mode, auto_pull, favicon_path, project_icon_json, scripts_json,
           tracked_folders_json, pinned_at, archived_at, created_at, updated_at
         FROM projection_projects WHERE deleted_at IS NULL ORDER BY created_at ASC, project_id ASC",
    )?;
    let rows = statement.query_map([], |row| {
        let json_or_null = |index: usize| -> rusqlite::Result<Value> {
            Ok(match row.get::<_, Option<String>>(index)? {
                None => Value::Null,
                Some(text) => parse_payload(&text)?,
            })
        };
        let project_icon = json_or_null(8)?;
        let project_icon = match str_field(&project_icon, "kind") {
            Some("lucide" | "emoji" | "monogram") => project_icon,
            _ => Value::Null,
        };
        Ok(json!({
            "id": row.get::<_, String>(0)?,
            "title": row.get::<_, String>(1)?,
            "hasCustomTitle": row.get::<_, i64>(2)? != 0,
            "workspaceRoot": row.get::<_, String>(3)?,
            "repositoryIdentity": null,
            "defaultModelSelection": json_or_null(4)?,
            "defaultThreadEnvMode": row.get::<_, Option<String>>(5)?,
            "autoPull": row.get::<_, i64>(6)? != 0,
            "faviconPath": row.get::<_, Option<String>>(7)?,
            "projectIcon": project_icon,
            "scripts": json_or_null(9)?,
            "trackedFolders": json_or_null(10)?,
            "pinnedAt": row.get::<_, Option<String>>(11)?,
            "archivedAt": row.get::<_, Option<String>>(12)?,
            "createdAt": row.get::<_, String>(13)?,
            "updatedAt": row.get::<_, String>(14)?,
        }))
    })?;
    rows.collect()
}

/// `getThreadTitles`, or with `projects` `getThreadLinkMetadata`: the live threads among `ids`.
pub fn read_thread_names(
    connection: &Connection,
    ids: &str,
    projects: bool,
) -> rusqlite::Result<Value> {
    let mut statement = connection.prepare_cached(
        "SELECT thread_id, title, project_id FROM orchestration_v2_projection_threads
         WHERE deleted_at IS NULL AND thread_id IN (SELECT value FROM json_each(?1))",
    )?;
    let rows = statement.query_map([ids], |row| {
        let title: String = row.get(1)?;
        let value = if projects {
            json!({"title": title, "projectId": row.get::<_, String>(2)?})
        } else {
            json!(title)
        };
        Ok((row.get(0)?, value))
    })?;
    Ok(Value::Object(rows.collect::<rusqlite::Result<_>>()?))
}

/// The application event high-water mark the shell cursor follows.
pub fn latest_application_sequence(connection: &Connection) -> rusqlite::Result<i64> {
    connection.query_row(
        "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events
           INDEXED BY idx_orchestration_events_application_high_water
         WHERE aggregate_kind = 'project'
           OR (application_event_version = 2 AND aggregate_kind = 'thread')",
        [],
        |row| row.get(0),
    )
}

/// The authoritative plain shell snapshot (`buildActiveShellSnapshot`), of every active thread or
/// only of `thread_ids`.
pub fn read_shell_snapshot(
    connection: &Connection,
    thread_ids: Option<&[String]>,
) -> rusqlite::Result<Value> {
    let threads = match thread_ids {
        None => read_thread_shells(connection, Location::Active)?,
        Some(ids) => read_active_thread_shells(connection, ids)?,
    };
    let projects = read_project_shells(connection)?;
    let sequence = latest_application_sequence(connection)?;
    Ok(json!({
        "schemaVersion": PROJECTION_SCHEMA_VERSION,
        "snapshotSequence": sequence,
        "threads": threads,
        "archivedThreads": [],
        "projects": projects,
    }))
}

/// `orchestration.getArchivedShellSnapshot`, plain form.
pub fn read_archived_shell_snapshot(connection: &Connection) -> rusqlite::Result<Value> {
    let threads = read_thread_shells(connection, Location::Archive)?;
    let projects = read_project_shells(connection)?;
    let sequence = latest_application_sequence(connection)?;
    Ok(json!({
        "schemaVersion": PROJECTION_SCHEMA_VERSION,
        "snapshotSequence": sequence,
        "projects": projects,
        "threads": threads,
    }))
}
