//! Migrations 81, 133 and 134: what is stored of messages and of tools' pictures.

use rusqlite::Connection;
use serde_json::Value;

use super::{failed, pages};
use crate::host::usage::js_json;
use crate::orchestration::search::text::readable_search_text;
use crate::orchestration::stored_item::strip_unserved_images;

fn set_search_text(
    connection: &Connection,
    message: &str,
    text: Option<&str>,
) -> rusqlite::Result<()> {
    connection
        .prepare_cached(
            "UPDATE orchestration_v2_projection_messages SET search_text = ?2
             WHERE message_id = ?1",
        )?
        .execute((message, text))
        .map(drop)
}

/// Migration 81: messages that quote, whose link holds the quoted words encoded.
pub(super) fn fill_search_text(connection: &Connection) -> rusqlite::Result<()> {
    pages(
        connection,
        "SELECT message_id, json_extract(payload_json, '$.text')
         FROM orchestration_v2_projection_messages
         WHERE message_id > ?1 AND payload_json LIKE '%t3-citation://%'
           AND json_type(payload_json, '$.text') = 'text'
         ORDER BY message_id LIMIT ?2",
        500,
        String::new(),
        |row| Ok((row.get(0)?, row.get::<_, String>(1)?)),
        |message, text| match readable_search_text(&text) {
            Some(text) => set_search_text(connection, message, Some(&text)),
            None => Ok(()),
        },
    )
}

/// Migration 134: labels of links read with every escape decoded since.
pub(super) fn refresh_link_labels(connection: &Connection) -> rusqlite::Result<()> {
    pages(
        connection,
        "SELECT message_id, json_extract(payload_json, '$.text'), search_text
         FROM orchestration_v2_projection_messages
         WHERE message_id > ?1 AND streaming = 0 AND payload_json LIKE '%](%'
           AND json_valid(payload_json) AND json_type(payload_json, '$.text') = 'text'
         ORDER BY message_id LIMIT ?2",
        500,
        String::new(),
        |row| {
            let (text, stored) = (row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?);
            Ok((row.get(0)?, (text, stored)))
        },
        |message, (text, stored)| {
            let text = readable_search_text(&text);
            if text == stored {
                return Ok(());
            }
            set_search_text(connection, message, text.as_deref())
        },
    )
}

/// Migration 133: the bytes of pictures no client is served. Rows can hold many MB each, so only
/// their keys are read in pages.
pub(super) fn strip_images(connection: &Connection) -> rusqlite::Result<()> {
    let tables = [
        (
            "SELECT rowid, NULL FROM orchestration_v2_projection_turn_items
             WHERE rowid > ?1 AND type = 'dynamic_tool' AND instr(payload_json, 'image') > 0
               AND json_valid(payload_json)
             ORDER BY rowid LIMIT ?2",
            "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE rowid = ?1",
            "UPDATE orchestration_v2_projection_turn_items SET payload_json = ?2 WHERE rowid = ?1",
        ),
        (
            "SELECT sequence, NULL FROM orchestration_events
             WHERE sequence > ?1 AND application_event_version = 2 AND aggregate_kind = 'thread'
               AND event_type = 'turn-item.updated' AND instr(payload_json, 'image') > 0
               AND json_valid(payload_json)
               AND json_extract(payload_json, '$.type') = 'dynamic_tool'
             ORDER BY sequence LIMIT ?2",
            "SELECT payload_json FROM orchestration_events WHERE sequence = ?1",
            "UPDATE orchestration_events SET payload_json = ?2 WHERE sequence = ?1",
        ),
    ];
    for (keys, read, write) in tables {
        pages(
            connection,
            keys,
            200,
            0_i64,
            |row| Ok((row.get(0)?, ())),
            |key, ()| {
                let payload: String = connection
                    .prepare_cached(read)?
                    .query_row([key], |row| row.get(0))?;
                let mut item: Value =
                    serde_json::from_str(&payload).map_err(|error| failed(error.to_string()))?;
                if !strip_unserved_images(&mut item) {
                    return Ok(());
                }
                connection
                    .prepare_cached(write)?
                    .execute((key, js_json(&item)))
                    .map(drop)
            },
        )?;
    }
    Ok(())
}
