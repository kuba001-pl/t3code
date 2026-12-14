//! `issues.*` RPCs. Only `issues.linkedThreads` (`listLinkedIssueThreads`) is ported: the
//! threads an issue is linked to, most recently active first, without side chats.

use serde_json::{Value, json};

use crate::SharedState;
use crate::auth::Session;
use crate::rpc::Reply;
use crate::workspace::wire::{die, fail, require, success};

/// `threadIssueKeyOf`.
fn key_of(tracker: &str, host: &str, scope: &str, key: &str) -> String {
    format!(
        "{tracker}\u{0}{}\u{0}{}\u{0}{}",
        host.trim().to_lowercase(),
        scope.trim().to_lowercase(),
        key.trim()
    )
}

fn field<'a>(payload: &'a Value, name: &str) -> Result<&'a str, Reply> {
    match &payload[name] {
        Value::Null => Err(die(format!("Missing key\n  at [\"{name}\"]"))),
        Value::String(text) if !text.trim().is_empty() => Ok(text.as_str()),
        _ => Err(die(format!(
            "Expected a non-blank string\n  at [\"{name}\"]"
        ))),
    }
}

async fn linked_threads(state: &SharedState, payload: &Value) -> Result<Value, Reply> {
    let tracker = field(payload, "tracker")?;
    let kind = tracker.trim();
    let mut chars = kind.chars();
    let valid = kind.len() <= 64
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !valid {
        return Err(die(format!(
            "Expected a string matching the RegExp ^[a-z][a-z0-9-]*$, got {}\n  at [\"tracker\"]",
            json!(tracker)
        )));
    }
    let wanted = key_of(
        tracker,
        field(payload, "host")?,
        field(payload, "scope")?,
        field(payload, "key")?,
    );
    let key = field(payload, "key")?.trim().to_owned();
    let rows = state
        .read(move |conn| {
            let mut statement = conn.prepare(
                "SELECT t.thread_id, t.project_id, t.title, t.archived_at,
                   (json_extract(t.payload_json, '$.settledAt') IS NOT NULL
                     OR json_extract(t.payload_json, '$.settledOverride') IS 'settled') AS settled,
                   json_extract(link.value, '$.tracker'),
                   json_extract(link.value, '$.host'),
                   json_extract(link.value, '$.scope'),
                   json_extract(link.value, '$.key'),
                   t.updated_at AS updated_at
                 FROM orchestration_v2_projection_threads AS t
                 JOIN json_each(t.payload_json, '$.issues') AS link
                 WHERE t.deleted_at IS NULL
                   AND CASE WHEN json_extract(link.value, '$.key') = ?1
                     THEN json_extract(t.payload_json, '$.lineage.sideChat') IS NOT 1
                     ELSE 0
                   END
                 ORDER BY updated_at DESC, t.thread_id ASC",
            )?;
            let rows = statement
                .query_map([key], |row| {
                    let text = |i: usize| row.get::<_, Option<String>>(i);
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        text(3)?,
                        row.get::<_, i64>(4)?,
                        [text(5)?, text(6)?, text(7)?, text(8)?],
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
        .map_err(|_| {
            fail(json!({
                "_tag": "IssueOperationError",
                "operation": "linkedThreads",
                "detail": "Could not load linked threads.",
            }))
        })?;
    let threads: Vec<Value> = rows
        .into_iter()
        .filter(|(.., link)| {
            let [tracker, host, scope, key] = link.clone().map(Option::unwrap_or_default);
            key_of(&tracker, &host, &scope, &key) == wanted
        })
        .map(|(id, project_id, title, archived_at, settled, _)| {
            json!({
                "id": id,
                "projectId": project_id,
                "title": title,
                "archivedAt": archived_at,
                "settled": settled == 1,
            })
        })
        .collect();
    Ok(json!({"threads": threads}))
}

pub async fn dispatch(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Option<Reply> {
    if tag != "issues.linkedThreads" {
        return None;
    }
    if let Some(denied) = require(session, &["orchestration:read"]) {
        return Some(denied);
    }
    Some(match linked_threads(state, payload).await {
        Ok(value) => success(value),
        Err(reply) => reply,
    })
}
