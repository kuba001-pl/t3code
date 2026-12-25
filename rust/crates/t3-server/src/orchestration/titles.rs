//! Thread titles: the initial title a first message asks for (`dispatchMessage`) and the
//! `thread-title.generate` effect (`ThreadTitleRegenerationService.execute`).

use rusqlite::{Connection, OptionalExtension};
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
pub(super) fn is_maintenance(text: &str, attachments: usize) -> bool {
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

/// What the model is asked to title (`ThreadTitleRegenerationService.execute` before
/// `generateThreadTitle`).
pub struct TitleInputs {
    pub message: String,
    pub attachments: Vec<Value>,
    pub fork_source: Option<super::title_prompt::ForkSource>,
    pub project_title: String,
    pub project_id: String,
    pub cwd: String,
    pub previous_title: Option<String>,
}

pub enum Gathered {
    Stale,
    Failed(&'static str),
    Generate(TitleInputs),
}

fn thread_messages(connection: &Connection, thread_id: &str) -> rusqlite::Result<Vec<Value>> {
    let mut statement = connection.prepare(
        "SELECT payload_json FROM orchestration_v2_projection_messages
         WHERE thread_id = ?1 AND json_extract(payload_json, '$.role') IN ('user', 'assistant')
         ORDER BY created_at ASC, message_id ASC",
    )?;
    let rows = statement.query_map([thread_id], |row| row.get::<_, String>(0))?;
    Ok(rows
        .filter_map(|row| row.ok().and_then(|text| parse_payload(&text).ok()))
        .filter(|message| message["streaming"] != json!(true))
        .collect())
}

/// `forkSource`: a fork's subject lives in the history it inherited, through each fork point.
fn fork_source(
    connection: &Connection,
    thread: &Value,
) -> rusqlite::Result<Option<super::title_prompt::ForkSource>> {
    let mut title: Option<String> = None;
    let mut history: Vec<Vec<Value>> = Vec::new();
    let mut seen = vec![str_field(thread, "id").unwrap_or_default().to_owned()];
    let mut current = thread.clone();
    while str_field(&current["forkedFrom"], "type") == Some("run")
        && current["lineage"]["sideChat"] != json!(true)
    {
        let source_id = str_field(&current["forkedFrom"], "threadId")
            .unwrap_or_default()
            .to_owned();
        let run_id = str_field(&current["forkedFrom"], "runId")
            .unwrap_or_default()
            .to_owned();
        if seen.contains(&source_id) {
            break;
        }
        seen.push(source_id.clone());
        let Some(source) = read_payload(
            connection,
            "orchestration_v2_projection_threads",
            "thread_id",
            &source_id,
        )?
        else {
            break;
        };
        let fork_created = super::date_ms(&current, "createdAt").unwrap_or(i64::MAX);
        let runs = super::mutations::runs(connection, &source_id).unwrap_or_default();
        let ordinals: Vec<(String, i64)> = runs
            .iter()
            .filter(|run| {
                !(str_field(run, "status") == Some("rolled_back")
                    && super::date_ms(run, "completedAt").is_some_and(|at| at < fork_created))
            })
            .filter_map(|run| Some((str_field(run, "id")?.to_owned(), run["ordinal"].as_i64()?)))
            .collect();
        let ordinal_of = |id: &str| ordinals.iter().find(|(run, _)| run == id).map(|(_, o)| *o);
        let Some(fork_ordinal) = ordinal_of(&run_id) else {
            break;
        };
        let imported = str_field(&source, "historyOrigin") == Some("v1_import");
        let messages = thread_messages(connection, &source_id)?
            .into_iter()
            .filter(|message| match str_field(message, "runId") {
                None => imported,
                Some(run) => ordinal_of(run).is_some_and(|ordinal| ordinal <= fork_ordinal),
            })
            .collect();
        history.push(messages);
        if title.is_none() {
            title = str_field(&source, "title").map(str::to_owned);
        }
        current = source;
    }
    history.reverse();
    let flat: Vec<Value> = history.into_iter().flatten().collect();
    let (message, _) = super::title_prompt::format_context(&flat);
    Ok(match title {
        Some(title) if !message.is_empty() => Some(super::title_prompt::ForkSource {
            title,
            history: message,
        }),
        _ => None,
    })
}

/// The request's thread, project and context, or why it ends without asking the model.
pub fn gather(
    connection: &Connection,
    thread_id: &str,
    request_id: &str,
    kind: &Value,
) -> rusqlite::Result<Gathered> {
    let Some(thread) = read_payload(
        connection,
        "orchestration_v2_projection_threads",
        "thread_id",
        thread_id,
    )?
    else {
        return Ok(Gathered::Stale);
    };
    if str_field(&thread["titleRegeneration"], "requestId") != Some(request_id) {
        return Ok(Gathered::Stale);
    }
    let project_id = str_field(&thread, "projectId")
        .unwrap_or_default()
        .to_owned();
    let project: Option<(String, String)> = connection
        .query_row(
            "SELECT title, workspace_root FROM projection_projects
             WHERE project_id = ?1 AND deleted_at IS NULL",
            [&project_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((project_title, workspace_root)) = project else {
        return Ok(Gathered::Failed("This thread's project no longer exists."));
    };
    let (message, attachments) = if str_field(kind, "type") == Some("initial") {
        let message_id = str_field(kind, "messageId").unwrap_or_default();
        read_payload(
            connection,
            "orchestration_v2_projection_messages",
            "message_id",
            message_id,
        )?
        .filter(|message| message["streaming"] != json!(true))
        .map_or_else(
            || (String::new(), Vec::new()),
            |message| {
                let text = str_field(&message, "text").unwrap_or_default();
                let text = if is_attachment_only_bootstrap(text) {
                    ""
                } else {
                    text
                };
                (
                    text.to_owned(),
                    message["attachments"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default(),
                )
            },
        )
    } else {
        super::title_prompt::format_context(&thread_messages(connection, thread_id)?)
    };
    // A deleted source should not cost the fork its title.
    let fork_source = fork_source(connection, &thread)?;
    if message.is_empty() && attachments.is_empty() && fork_source.is_none() {
        return Ok(Gathered::Failed(
            "This thread has no messages to title yet.",
        ));
    }
    // Storage cleanup removes worktrees but keeps the path; CLIs cannot spawn in a missing cwd.
    let cwd = str_field(&thread, "worktreePath")
        .filter(|path| std::path::Path::new(path).exists())
        .map_or(workspace_root, str::to_owned);
    Ok(Gathered::Generate(TitleInputs {
        message,
        attachments,
        fork_source,
        project_title,
        project_id,
        cwd,
        previous_title: (str_field(kind, "type") == Some("regenerate"))
            .then(|| str_field(&thread, "title").unwrap_or_default().to_owned()),
    }))
}

/// `resolveProjectSettings(...).settings` for titles: the model and the user's instructions.
pub fn title_settings(
    settings: &serde_json::Map<String, Value>,
    project_id: &str,
) -> (Value, String) {
    let project = settings
        .get("projectSettingsOverrides")
        .and_then(|overrides| overrides.get(project_id));
    let pick = |key: &str| {
        project
            .and_then(|project| project.get(key))
            .filter(|value| !value.is_null())
            .or_else(|| settings.get(key))
            .cloned()
    };
    // A model of a provider the project turned off is no choice of the project.
    let own = project
        .and_then(|project| project.get("textGenerationModelSelection"))
        .filter(|selection| {
            let instance = selection["instanceId"].as_str().unwrap_or_default();
            selection.is_object() && generation_enabled(settings, project_id, instance)
        });
    let selection = own
        .or_else(|| settings.get("textGenerationModelSelection"))
        .cloned();
    let selection = selection.unwrap_or_else(|| {
        json!({"instanceId": "codex", "model": "gpt-6-luna",
            "options": [{"id": "reasoningEffort", "value": "low"}]})
    });
    let instructions = pick("threadTitleInstructions")
        .and_then(|value| value.as_str().map(|text| text.trim().to_owned()))
        .unwrap_or_default();
    (selection, instructions)
}

/// `resolveTextGenerationSelectionEnabled`: a model API's own switch, else the provider's in the
/// project.
pub(crate) fn generation_enabled(
    settings: &serde_json::Map<String, Value>,
    project_id: &str,
    instance: &str,
) -> bool {
    match settings.get("textGenerators").and_then(|g| g.get(instance)) {
        Some(generator) => generator["enabled"].as_bool() != Some(false),
        None => {
            crate::server_config::project_instance_enabled(settings, Some(project_id), instance)
        }
    }
}

/// `failureMessage`: the last line of the generation error, at most 300 UTF-16 units.
pub fn failure_message(detail: &str) -> String {
    let Some(line) = detail
        .split('\n')
        .map(str::trim)
        .rfind(|line| !line.is_empty())
    else {
        return "Title generation failed.".to_owned();
    };
    let units: Vec<u16> = line.encode_utf16().collect();
    if units.len() <= 300 {
        return line.to_owned();
    }
    let keep = 299;
    let end = if (0xD800..=0xDBFF).contains(&units[keep - 1]) {
        keep - 1
    } else {
        keep
    };
    format!("{}…", String::from_utf16_lossy(&units[..end]))
}

/// An auth, permission or quota refusal fails the same way on every attempt.
pub fn retryable(detail: &str) -> bool {
    static REFUSAL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\b(?:40[13]|forbidden|unauthori[sz]ed|quota|usage limit)\b")
            .expect("valid regex")
    });
    !REFUSAL.is_match(detail)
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
