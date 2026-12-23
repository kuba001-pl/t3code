//! Native subagents whose provider process is gone (`subagentProjection.ts`): their rows, nodes
//! and items end, and so do the turns of the threads that showed them.

use std::collections::HashSet;

use rusqlite::Connection;
use serde_json::{Value, json};

use super::sink::Event;
use super::{parse_payload, str_field};

const ACTIVE: &str = "('pending', 'running', 'waiting')";

fn rows(connection: &Connection, sql: &str, key: &str) -> rusqlite::Result<Vec<Value>> {
    let mut statement = connection.prepare(sql)?;
    let rows = statement.query_map([key], |row| row.get::<_, String>(0))?;
    rows.map(|text| parse_payload(&text?)).collect()
}

/// What `events` already say, so nothing is ended twice.
struct Written(HashSet<(&'static str, String)>);

impl Written {
    fn of(events: &[Event]) -> Self {
        Self(
            events
                .iter()
                .filter_map(|event| Some((event.kind, str_field(&event.payload, "id")?.to_owned())))
                .collect(),
        )
    }

    fn has(&self, kind: &'static str, row: &Value) -> bool {
        str_field(row, "id").is_some_and(|id| self.0.contains(&(kind, id.to_owned())))
    }
}

fn cancelled(mut row: Value, now: &str, updated: bool) -> Value {
    row["status"] = json!("cancelled");
    row["completedAt"] = json!(now);
    if updated {
        row["updatedAt"] = json!(now);
    }
    row
}

/// `endOrphanedNativeSubagent` for each native subagent of the thread, as cancelled.
pub fn native_subagents(
    connection: &Connection,
    thread_id: &str,
    emitted: &[Event],
    now: &str,
) -> rusqlite::Result<Vec<Event>> {
    let written = Written::of(emitted);
    let items = rows(
        connection,
        &format!(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE thread_id = ?1 AND type = 'subagent' AND status IN {ACTIVE}
             ORDER BY ordinal, turn_item_id"
        ),
        thread_id,
    )?;
    let mut events = Vec::new();
    for task in rows(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_subagents
         WHERE thread_id = ?1 AND origin = 'provider_native'
         ORDER BY COALESCE(started_at, ''), subagent_id",
        thread_id,
    )? {
        let Some(id) = str_field(&task, "id").map(str::to_owned) else {
            continue;
        };
        let run = str_field(&task, "runId").map(str::to_owned);
        let instance = str_field(&task, "providerInstanceId").map(str::to_owned);
        let driver = str_field(&task, "driver").map(str::to_owned);
        let event = |kind: &'static str, row: Value| {
            Event::new(thread_id, kind, now, row)
                .run(run.as_deref())
                .node(Some(&id))
                .instance(instance.as_deref())
                .cleanup()
        };
        let nodes = rows(
            connection,
            &format!(
                "SELECT payload_json FROM orchestration_v2_projection_nodes
                 WHERE node_id = ?1 AND status IN {ACTIVE}"
            ),
            &id,
        )?;
        let item = items
            .iter()
            .find(|item| str_field(item, "subagentId") == Some(id.as_str()));
        if super::delivery::work_active(str_field(&task, "status").unwrap_or_default())
            && !written.has("subagent.updated", &task)
        {
            events.push(
                event("subagent.updated", cancelled(task, now, true)).driver(driver.as_deref()),
            );
        }
        for node in nodes {
            if !written.has("node.updated", &node) {
                events.push(event("node.updated", cancelled(node, now, false)));
            }
        }
        if let Some(item) = item
            && !written.has("turn-item.updated", item)
        {
            events.push(event(
                "turn-item.updated",
                cancelled(item.clone(), now, true),
            ));
        }
    }
    Ok(events)
}

/// `endRunlessRootTurns`, as cancelled: a native subagent's own thread has no run to settle.
pub fn root_turns(
    connection: &Connection,
    thread_id: &str,
    emitted: &[Event],
    now: &str,
) -> rusqlite::Result<Vec<Event>> {
    let nodes = rows(
        connection,
        &format!(
            "SELECT payload_json FROM orchestration_v2_projection_nodes
             WHERE thread_id = ?1 AND kind = 'root_turn' AND run_id IS NULL AND status IN {ACTIVE}"
        ),
        thread_id,
    )?;
    if nodes.is_empty() {
        return Ok(Vec::new());
    }
    let written = Written::of(emitted);
    let instance = super::sink::read_payload(
        connection,
        "orchestration_v2_projection_threads",
        "thread_id",
        thread_id,
    )?
    .and_then(|thread| str_field(&thread, "providerInstanceId").map(str::to_owned));
    let items = rows(
        connection,
        &format!(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE thread_id = ?1 AND run_id IS NULL AND status IN {ACTIVE}
             ORDER BY ordinal, turn_item_id"
        ),
        thread_id,
    )?;
    let mut events = Vec::new();
    for node in nodes {
        let id = str_field(&node, "id").unwrap_or_default().to_owned();
        let event = |kind: &'static str, row: Value| {
            Event::new(thread_id, kind, now, row)
                .node(Some(&id))
                .instance(instance.as_deref())
                .cleanup()
        };
        if !written.has("node.updated", &node) {
            events.push(event("node.updated", cancelled(node, now, false)));
        }
        for item in &items {
            if str_field(item, "nodeId") != Some(id.as_str())
                || written.has("turn-item.updated", item)
            {
                continue;
            }
            let mut item = cancelled(item.clone(), now, true);
            if matches!(
                str_field(&item, "type"),
                Some("reasoning" | "assistant_message")
            ) {
                item["streaming"] = json!(false);
            }
            events.push(event("turn-item.updated", item));
        }
        for turn in rows(
            connection,
            &format!(
                "SELECT payload_json FROM orchestration_v2_projection_provider_turns
                 WHERE thread_id = ?1 AND run_attempt_id IS NULL AND status IN {ACTIVE}
                 ORDER BY ordinal"
            ),
            thread_id,
        )? {
            if str_field(&turn, "nodeId") == Some(id.as_str())
                && !written.has("provider-turn.updated", &turn)
            {
                events.push(event("provider-turn.updated", cancelled(turn, now, false)));
            }
        }
    }
    Ok(events)
}
