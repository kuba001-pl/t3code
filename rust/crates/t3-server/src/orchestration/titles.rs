//! Thread titles: the initial title a first message asks for (`dispatchMessage`) and the
//! `thread-title.generate` effect (`ThreadTitleRegenerationService.execute`).

use rusqlite::Connection;
use serde_json::{Value, json};

use super::engine::Refusal;
use super::sink::{Effect, Event, read_payload};
use super::{parse_payload, str_field};

/// `ATTACHMENT_ONLY_BOOTSTRAP_PROMPT`.
const ATTACHMENT_ONLY_BOOTSTRAP_PROMPT: &str = "[User attached one or more files without additional text. Respond using the conversation context and the attached files.]";

/// `isAttachmentOnlyBootstrapPrompt`: Claude's ultrathink prefix aside, the placeholder text.
fn is_attachment_only_bootstrap(text: &str) -> bool {
    const PREFIX: &str = "ultrathink:";
    let stripped = match text.get(..PREFIX.len()) {
        Some(head) if head.eq_ignore_ascii_case(PREFIX) => text[PREFIX.len()..].trim_start(),
        _ => text,
    };
    stripped == ATTACHMENT_ONLY_BOOTSTRAP_PROMPT
}

/// `isNativeMaintenanceCommand`.
fn is_maintenance(text: &str, attachments: usize) -> bool {
    attachments == 0 && matches!(text.trim().to_lowercase().as_str(), "/compact" | "/logout")
}

/// `isPlaceholderThreadTitle`.
fn is_placeholder_title(title: &str) -> bool {
    title
        .rsplit_once(" thread ")
        .is_some_and(|(_, number)| !number.is_empty() && number.chars().all(|c| c.is_ascii_digit()))
}

/// `hasTitleSetBeforeFirstMessage`: a name the thread got before its first message stays.
fn titled_before_first_message(thread: &Value, seed: Option<&str>) -> bool {
    if thread["titleRenamed"] == json!(true) {
        return true;
    }
    let title = str_field(thread, "title").unwrap_or_default().trim();
    thread["forkedFrom"].is_null()
        && thread["lineage"]["sideChat"] != json!(true)
        && !title.is_empty()
        && title != "New thread"
        && !is_placeholder_title(title)
        && Some(title) != seed.map(str::trim)
}

fn attachment_count(message: &Value) -> usize {
    message["attachments"].as_array().map_or(0, Vec::len)
}

fn user_messages(connection: &Connection, thread_id: &str) -> rusqlite::Result<Vec<Value>> {
    let mut statement = connection.prepare(
        "SELECT payload_json FROM orchestration_v2_projection_messages
         WHERE thread_id = ?1 AND json_extract(payload_json, '$.role') = 'user'",
    )?;
    let rows = statement.query_map([thread_id], |row| row.get::<_, String>(0))?;
    Ok(rows
        .filter_map(|row| row.ok().and_then(|text| parse_payload(&text).ok()))
        .collect())
}

/// What a sent message needs to know to ask for the thread's first title.
pub struct Send<'a> {
    pub command_id: &'a str,
    pub message_id: &'a str,
    pub text: &'a str,
    pub attachments: usize,
    pub created_by_user: bool,
    pub title_seed: Option<&'a str>,
}

/// The initial title request a message makes (`dispatchMessage`): a first message seeding an
/// untitled thread, or a user's first real request after only `/compact`-style commands.
/// `thread` is the thread as the message's earlier events left it.
pub fn initial_title(
    connection: &Connection,
    thread: &mut Value,
    thread_id: &str,
    send: &Send<'_>,
    now: &str,
) -> Result<Option<(Event, Effect)>, Refusal> {
    if is_maintenance(send.text, send.attachments) {
        return Ok(None);
    }
    let sql = |error: rusqlite::Error| Refusal(error.to_string());
    let messages = user_messages(connection, thread_id).map_err(sql)?;
    let message_count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM orchestration_v2_projection_messages WHERE thread_id = ?1",
            [thread_id],
            |row| row.get(0),
        )
        .map_err(sql)?;
    let seeds_untitled = send.title_seed.is_some()
        && message_count == 0
        && !titled_before_first_message(thread, send.title_seed);
    let only_maintenance_history = !messages.is_empty()
        && messages.iter().all(|message| {
            is_maintenance(
                str_field(message, "text").unwrap_or_default(),
                attachment_count(message),
            )
        });
    if !(seeds_untitled
        || (send.created_by_user
            && thread["titleRenamed"] != json!(true)
            && only_maintenance_history))
    {
        return Ok(None);
    }
    if let Some(seed) = send.title_seed {
        thread["title"] = json!(seed);
    }
    thread["titleRegeneration"] = json!({"requestId": send.command_id, "startedAt": now});
    thread["updatedAt"] = json!(now);
    let event = Event::new(
        thread_id,
        "thread.metadata-updated",
        now,
        super::mutations::canonical_thread(thread.clone()),
    )
    .instance(str_field(thread, "providerInstanceId"));
    let effect = Effect {
        id: format!("effect:{}:thread-title.generate", send.command_id),
        command_id: send.command_id.to_owned(),
        thread_id: thread_id.to_owned(),
        request: json!({"type": "thread-title.generate",
            "kind": {"type": "initial", "messageId": send.message_id}}),
    };
    Ok(Some((event, effect)))
}

/// How a title request ends (`Outcome`), before the model is asked when that is already known.
pub enum Prepared {
    /// Another request replaced this one; it ends silently.
    Stale,
    Failed(&'static str),
    /// There is something to title: the model decides.
    Generate,
}

/// The checks `execute` makes before it asks the model for a title.
pub fn prepare(
    connection: &Connection,
    thread_id: &str,
    request_id: &str,
    kind: &Value,
) -> rusqlite::Result<Prepared> {
    let Some(thread) = read_payload(
        connection,
        "orchestration_v2_projection_threads",
        "thread_id",
        thread_id,
    )?
    else {
        return Ok(Prepared::Stale);
    };
    if str_field(&thread["titleRegeneration"], "requestId") != Some(request_id) {
        return Ok(Prepared::Stale);
    }
    if super::commands::project_root(
        connection,
        str_field(&thread, "projectId").unwrap_or_default(),
    )
    .is_err()
    {
        return Ok(Prepared::Failed("This thread's project no longer exists."));
    }
    let has_context = if str_field(kind, "type") == Some("initial") {
        let message_id = str_field(kind, "messageId").unwrap_or_default();
        read_payload(
            connection,
            "orchestration_v2_projection_messages",
            "message_id",
            message_id,
        )?
        .filter(|message| message["streaming"] != json!(true))
        .is_some_and(|message| {
            let text = str_field(&message, "text").unwrap_or_default();
            (!text.is_empty() && !is_attachment_only_bootstrap(text))
                || attachment_count(&message) > 0
        })
    } else {
        // `formatThreadTitleContext` keeps any user or assistant message with text or files that
        // is not an automated notice.
        let mut statement = connection.prepare(
            "SELECT payload_json FROM orchestration_v2_projection_messages
             WHERE thread_id = ?1 AND json_extract(payload_json, '$.role') IN ('user', 'assistant')",
        )?;
        let rows = statement.query_map([thread_id], |row| row.get::<_, String>(0))?;
        rows.filter_map(|row| row.ok().and_then(|text| parse_payload(&text).ok()))
            .filter(|message| message["streaming"] != json!(true))
            .any(|message| {
                let text = str_field(&message, "text").unwrap_or_default();
                let text = if is_attachment_only_bootstrap(text) {
                    ""
                } else {
                    text
                };
                let user = str_field(&message, "role") == Some("user");
                let compaction = user
                    && text.trim().eq_ignore_ascii_case("/compact")
                    && attachment_count(&message) == 0;
                let server_notice = user
                    && str_field(&message, "createdBy") == Some("agent")
                    && str_field(&message, "creationSource") == Some("server");
                !compaction
                    && !server_notice
                    && (!text.trim().is_empty() || attachment_count(&message) > 0)
            })
    };
    // A fork's inherited history would also count; forks are not titled from it here.
    Ok(if has_context {
        Prepared::Generate
    } else {
        Prepared::Failed("This thread has no messages to title yet.")
    })
}

/// The `thread.title.regeneration.complete` command a request ends with.
pub fn complete_command(
    thread_id: &str,
    request_id: &str,
    kind: &Value,
    title: Option<&str>,
    failure: Option<&str>,
) -> Value {
    let mut command = json!({
        "type": "thread.title.regeneration.complete",
        "commandId": format!("{request_id}:title-complete"),
        "threadId": thread_id,
        "requestId": request_id,
    });
    if let Some(title) = title {
        command["title"] = json!(title);
    }
    if str_field(kind, "type") == Some("regenerate") {
        command["outcome"] = match (title, failure) {
            (_, Some(message)) => json!({"status": "failed", "message": message}),
            (Some(_), None) => json!({"status": "renamed"}),
            (None, None) => json!({"status": "unchanged"}),
        };
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholder_and_bootstrap_titles() {
        assert!(is_placeholder_title("Untitled thread 3"));
        assert!(!is_placeholder_title("Fix the thread 3 bug now"));
        assert!(is_attachment_only_bootstrap(
            ATTACHMENT_ONLY_BOOTSTRAP_PROMPT
        ));
        assert!(is_attachment_only_bootstrap(&format!(
            "Ultrathink:\n{ATTACHMENT_ONLY_BOOTSTRAP_PROMPT}"
        )));
    }
}
