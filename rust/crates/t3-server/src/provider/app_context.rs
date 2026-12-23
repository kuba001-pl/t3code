//! What a thread's MCP apps told the model (`McpAppModelContext.ts`), sent with the next prompt or
//! steer as quoted user input: an app writes it, so it is never an instruction.

use base64::Engine as _;
use rusqlite::Connection;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::Providers;

pub(crate) struct Note {
    pub(crate) key: String,
    pub(crate) text: String,
    updated_at: String,
}

/// `McpAppModelContext.forProvider`: a failed read sends none.
pub(crate) async fn of_thread(providers: &Providers, thread_id: &str) -> Vec<Note> {
    let thread_id = thread_id.to_owned();
    let read = providers
        .engine()
        .read(move |connection| notes(connection, &thread_id))
        .await;
    read.unwrap_or_else(|error| {
        eprintln!("mcp app model context not read: {error}");
        Vec::new()
    })
}

/// `forThread`. A fork keeps the notes of runs its source rolls back later; a started `/clear`
/// that no scheduled task sent drops the older ones.
fn notes(connection: &Connection, thread_id: &str) -> rusqlite::Result<Vec<Note>> {
    let mut statement = connection.prepare_cached(
        "WITH boundary AS (
           SELECT COALESCE(MAX(b.ordinal), 0) AS min_ordinal
           FROM orchestration_v2_projection_runs AS b
           WHERE b.thread_id = ?1
             AND json_extract(b.payload_json, '$.freshContext') = 1
             AND b.status <> 'queued'
             AND NOT (
               b.status = 'cancelled'
               AND json_extract(b.payload_json, '$.startedAt') IS NULL
               AND json_extract(b.payload_json, '$.restartContinuationOfRunId') IS NULL
             )
             AND (
               CASE
                 WHEN EXISTS (
                   SELECT 1 FROM orchestration_v2_projection_turn_items AS own
                   WHERE own.thread_id = b.thread_id AND own.type = 'user_message'
                     AND own.run_id = b.run_id
                 )
                 THEN (
                   SELECT json_extract(ti.payload_json, '$.scheduledTaskId')
                   FROM orchestration_v2_projection_turn_items AS ti
                   WHERE ti.thread_id = b.thread_id AND ti.type = 'user_message'
                     AND ti.run_id = b.run_id
                   ORDER BY ti.ordinal LIMIT 1
                 )
                 ELSE (
                   SELECT json_extract(ti.payload_json, '$.scheduledTaskId')
                   FROM orchestration_v2_projection_turn_items AS ti
                   WHERE ti.thread_id = b.thread_id AND ti.type = 'user_message'
                     AND json_extract(ti.payload_json, '$.messageId')
                       = json_extract(b.payload_json, '$.userMessageId')
                   ORDER BY ti.ordinal LIMIT 1
                 )
               END
             ) IS NULL
         )
         SELECT context.item_id, context.text, context.updated_at
         FROM mcp_app_model_context AS context
         CROSS JOIN boundary
         JOIN orchestration_v2_projection_turn_items AS item
           ON item.turn_item_id = context.item_id
         LEFT JOIN orchestration_v2_projection_runs AS run ON run.run_id = item.run_id
         WHERE context.thread_id = ?1
           AND (
             run.status IS NULL
             OR run.status <> 'rolled_back'
             OR run.thread_id <> context.thread_id
           )
           AND (
             boundary.min_ordinal = 0
             OR (run.thread_id = context.thread_id AND run.ordinal >= boundary.min_ordinal)
           )
         ORDER BY context.updated_at, context.item_id",
    )?;
    let rows = statement.query_map([thread_id], |row| {
        let item: String = row.get(0)?;
        Ok(Note {
            key: format!("mcp_app_{}", key_part(&item)),
            text: row.get(1)?,
            updated_at: row.get(2)?,
        })
    })?;
    rows.collect()
}

/// The item id alone is unique and needs no escaping; server and tool names are free text.
fn key_part(item: &str) -> String {
    item.encode_utf16()
        .map(|unit| match char::from_u32(u32::from(unit)) {
            Some(c) if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') => c,
            _ => '_',
        })
        .collect()
}

/// `claudeAppContextDigests`, by key.
pub(crate) fn digests(notes: &[Note]) -> Value {
    let digest = |note: &Note| {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(&note.text))
    };
    let digests: Map<String, Value> = notes
        .iter()
        .map(|note| (note.key.clone(), json!(digest(note))))
        .collect();
    Value::Object(digests)
}

/// The notes `sent` lacks as Codex context entries, by key.
pub(crate) fn untrusted(notes: &[Note], sent: &Value) -> Map<String, Value> {
    notes
        .iter()
        .filter(|note| sent[&note.key]["value"] != note.text.as_str())
        .map(|note| {
            let entry = json!({"kind": "untrusted", "value": note.text});
            (note.key.clone(), entry)
        })
        .collect()
}

/// `withClaudeAppContext`: the notes `seen` lacks go before the prompt. A slash command runs only
/// when it opens a plain prompt, so its notes wait for the next turn. `None` when nothing is sent,
/// else the bytes the notes add.
pub(crate) fn add(content: &mut Value, notes: &[Note], seen: &Value) -> Option<i64> {
    let sent = digests(notes);
    let blocks: Vec<Value> = notes
        .iter()
        .filter(|note| seen[&note.key] != sent[&note.key])
        .map(|note| {
            let Note {
                key,
                text,
                updated_at,
            } = note;
            json!({"type": "text", "text":
                format!("<external_{key} updated_at=\"{updated_at}\">{text}</external_{key}>")})
        })
        .collect();
    let command = content.as_str().is_some_and(|text| text.starts_with('/'));
    if blocks.is_empty() || command {
        return None;
    }
    let mut blocks = Value::Array(blocks);
    let bytes = i64::try_from(blocks.to_string().len()).unwrap_or(i64::MAX);
    if let Some(blocks) = blocks.as_array_mut() {
        match content.take() {
            Value::Array(rest) => blocks.extend(rest),
            text => blocks.push(json!({"type": "text", "text": text})),
        }
    }
    *content = blocks;
    Some(bytes)
}
