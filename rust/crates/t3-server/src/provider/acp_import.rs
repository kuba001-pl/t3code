//! `AcpRegistrySessions.importSession` and `AgentSessionImporter.importNativeHistory`: a session
//! an ACP agent kept becomes a thread bound to it, with the conversation the agent replays.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};

use super::acp::Inbound;
use super::acp_registry::operation_error;
use super::acp_registry_manage as manage;
use super::{Providers, Reopening, acp_flavor, acp_tools, acp_updates};
use crate::orchestration::imported_history::{self, Message};
use crate::orchestration::runtime::Orchestrator;
use crate::orchestration::{ids, str_field};
use crate::schema::{self, Decoded, Presence::*};
use crate::time::now_iso;

const PREFIX: &str = "agent-session-import:v2";
/// `NATIVE_HISTORY_READ_TIMEOUT`.
const READ_TIMEOUT: Duration = Duration::from_mins(2);

/// `withSessionMutation`: sessions are imported and deleted one at a time.
pub(super) static MUTATION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn import_failed(message: &str, thread_id: Option<&str>, cause: &str) -> Value {
    let mut error = operation_error("session_import_failed", message);
    if let Some(thread_id) = thread_id {
        error["threadId"] = json!(thread_id);
    }
    error["cause"] = json!({"message": cause, "name": "Error"});
    error
}

/// `AcpRegistryImportSessionInput`.
pub(crate) fn decode(payload: &Value) -> Decoded {
    let nullable = |max: usize| {
        move |value: &Value| {
            if value.is_null() {
                return Ok(Value::Null);
            }
            schema::trimmed(max)(value).map_err(|issue| match &*issue {
                "Expected string" => "Expected string | null".to_owned(),
                _ => issue,
            })
        }
    };
    let id = schema::trimmed(usize::MAX);
    schema::object(
        payload,
        "{ readonly instanceId: ProviderInstanceId; readonly projectId: ProjectId; \
         readonly sessionId: string; readonly title?: string | null; \
         readonly updatedAt?: string | null }",
        &[
            ("instanceId", Required, &id),
            ("projectId", Required, &id),
            ("sessionId", Required, &schema::trimmed(1_024)),
            ("title", OptionalKey, &nullable(1_024)),
            ("updatedAt", OptionalKey, &nullable(128)),
        ],
    )
}

/// A thread bound to a native session, as an import sees it.
pub(super) struct Bound {
    pub project_id: String,
    /// `isNativeHistoryPending`: once a turn ran, the session also holds that turn's messages.
    pub is_pending: bool,
}

pub(super) fn bound(connection: &Connection, thread_id: &str) -> rusqlite::Result<Option<Bound>> {
    connection
        .query_row(
            "SELECT project_id,
                    json_extract(payload_json, '$.historyOrigin') IS NOT 'v1_import'
                    AND NOT EXISTS (SELECT 1 FROM orchestration_v2_projection_runs AS run
                                    WHERE run.thread_id = thread.thread_id)
             FROM orchestration_v2_projection_threads AS thread
             WHERE thread_id = ?1 AND deleted_at IS NULL",
            [thread_id],
            |row| {
                Ok(Bound {
                    project_id: row.get(0)?,
                    is_pending: row.get(1)?,
                })
            },
        )
        .optional()
}

pub(crate) async fn import(
    orchestrator: &Arc<Orchestrator>,
    input: &Value,
) -> Result<Value, Value> {
    let _alone = MUTATION.lock().await;
    let providers = &orchestrator.providers;
    let text = |key: &str| str_field(input, key).unwrap_or_default();
    let (instance_id, project_id, session_id) =
        (text("instanceId"), text("projectId"), text("sessionId"));
    let root = manage::project_root(providers, project_id).await?;
    let (_, snapshot) = manage::session_manager(providers, instance_id).await?;
    let sessions = &snapshot["nativeSessions"];
    if sessions["canLoad"] != true && sessions["canResume"] != true {
        return Err(operation_error(
            "session_resume_unsupported",
            "The ACP agent cannot load or resume native sessions.",
        ));
    }
    let owner = manage::find_owner(providers, instance_id, session_id).await;
    let thread_id = owner
        .clone()
        .unwrap_or_else(|| manage::imported_thread_id(instance_id, session_id));
    let id = thread_id.clone();
    let existing = providers
        .engine()
        .read(move |connection| bound(connection, &id))
        .await
        .map_err(|error| {
            let message = "Could not inspect the imported ACP session mapping.";
            import_failed(message, None, &error.to_string())
        })?;
    let history_failed = |thread_id: &str, error: String| {
        eprintln!("acp import: {thread_id}: {error}");
        let message = "Could not import the ACP session history.";
        import_failed(message, Some(thread_id), &error)
    };
    if let Some(existing) = existing {
        // A derived id alone does not prove that a thread of another project has this session.
        let is_elsewhere = owner.is_none() && existing.project_id != project_id;
        if is_elsewhere || !existing.is_pending {
            return Ok(json!({"threadId": thread_id, "imported": false}));
        }
        import_history(providers, &thread_id, &root)
            .await
            .map_err(|error| history_failed(&thread_id, error))?;
        return Ok(json!({"threadId": thread_id, "imported": true}));
    }

    let models = snapshot["models"].as_array().map_or(&[][..], Vec::as_slice);
    let model = models
        .iter()
        .find(|model| model["isDefault"] == true)
        .or(models.first())
        .and_then(|model| str_field(model, "slug"))
        .unwrap_or("default");
    let mut metadata = json!({"itemIdentityVersion": 2});
    for key in ["title", "updatedAt"] {
        if let Some(value) = input.get(key) {
            metadata[key] = value.clone();
        }
    }
    let launch = json!({
        "commandId": ids::uuid(),
        "projectId": project_id,
        "title": str_field(input, "title").unwrap_or("Imported ACP session"),
        "modelSelection": {"instanceId": instance_id, "model": model},
        "runtimeMode": "approval-required",
        "interactionMode": "default",
        "workspaceStrategy": {"type": "root"},
        "importedNativeThread": {
            "ref": {"driver": "acpRegistry", "nativeId": session_id, "strength": "strong"},
            "metadata": metadata,
        },
        "creationSource": "web",
    });
    let launched = match serde_json::from_value(launch) {
        Ok(launch) => orchestrator
            .launch(launch)
            .await
            .map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    };
    let thread_id = match launched {
        Ok(launched) => launched.thread_id,
        Err(error) => {
            let raced = manage::find_owner(providers, instance_id, session_id).await;
            return match raced {
                Some(owner) => Ok(json!({"threadId": owner, "imported": false})),
                None => Err(import_failed(
                    "Could not create a T3 thread for the ACP session.",
                    None,
                    &error,
                )),
            };
        }
    };
    // The thread stays without its history when this fails, so a second import repairs it.
    import_history(providers, &thread_id, &root)
        .await
        .map_err(|error| history_failed(&thread_id, error))?;
    Ok(json!({"threadId": thread_id, "imported": true}))
}

/// The thread and the provider thread of its native session, while its history is missing.
fn pending(connection: &Connection, thread_id: &str) -> rusqlite::Result<Option<(Value, Value)>> {
    if !bound(connection, thread_id)?.is_some_and(|bound| bound.is_pending) {
        return Ok(None);
    }
    let parse = |text: String| serde_json::from_str::<Value>(&text).unwrap_or(Value::Null);
    let thread = connection.query_row(
        "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
        [thread_id],
        |row| row.get(0).map(parse),
    )?;
    let provider_thread = connection
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_provider_threads
             WHERE thread_id = ?1 AND json_extract(payload_json, '$.appThreadId') = ?1
               AND json_extract(payload_json, '$.nativeThreadRef.nativeId') IS NOT NULL
             ORDER BY rowid LIMIT 1",
            [thread_id],
            |row| row.get(0).map(parse),
        )
        .optional()?;
    Ok(provider_thread.map(|provider_thread| (thread, provider_thread)))
}

/// `importNativeHistory`: what the agent replays while it loads the session goes into the thread
/// as history without runs. `v1_import` keeps it in forks and marks the import as done.
async fn import_history(
    providers: &Arc<Providers>,
    thread_id: &str,
    root: &str,
) -> Result<(), String> {
    let read = || {
        let id = thread_id.to_owned();
        providers
            .engine()
            .read(move |connection| pending(connection, &id))
    };
    let Some((thread, provider_thread)) = read().await.map_err(|error| error.to_string())? else {
        return Ok(());
    };
    let native_id = str_field(&provider_thread["nativeThreadRef"], "nativeId").unwrap_or_default();
    let cwd = str_field(&thread, "worktreePath").unwrap_or(root);
    let instance_id = str_field(&thread["modelSelection"], "instanceId").unwrap_or_default();
    let reading = replayed(providers, instance_id, cwd, native_id);
    let replay = tokio::time::timeout(READ_TIMEOUT, reading)
        .await
        .map_err(|_| "The ACP agent did not load the session in time.".to_owned())??;

    // The thread can be used meanwhile, so its lock is held from the second look to the write.
    let lock = providers.engine().thread_lock(thread_id);
    let _held = lock.lock().await;
    let Some((mut thread, _)) = read().await.map_err(|error| error.to_string())? else {
        return Ok(());
    };
    let mut events = Vec::new();
    for (index, line) in replay
        .iter()
        .filter(|line| !line.text.trim().is_empty())
        .enumerate()
    {
        let message = Message {
            role: line.role,
            text: &line.text,
            at: &line.at,
        };
        events.extend(imported_history::message_events(
            PREFIX, thread_id, index, &message,
        ));
    }
    thread["historyOrigin"] = json!("v1_import");
    let instance = str_field(&thread, "providerInstanceId").map(str::to_owned);
    let now = now_iso();
    events.push(
        imported_history::event(
            format!("{PREFIX}:thread:{thread_id}:native-history"),
            thread_id,
            "thread.metadata-updated",
            &now,
            crate::orchestration::mutations::canonical_thread(thread),
        )
        .instance(instance.as_deref()),
    );
    providers
        .engine()
        .write(events, Vec::new())
        .await
        .map(drop)
        .map_err(|error| error.to_string())
}

struct Line {
    role: &'static str,
    text: String,
    at: String,
}

/// The conversation as the agent replays it (`appendLoadedHistory`).
#[derive(Default)]
struct Replay {
    lines: Vec<Line>,
    /// Each line by its role and the agent's id of the message, or its number.
    places: HashMap<(&'static str, String), usize>,
    role: Option<&'static str>,
    message_id: Option<String>,
    number: usize,
}

impl Replay {
    fn read(&mut self, update: &Value) {
        let kind = str_field(update, "sessionUpdate").unwrap_or_default();
        let role = match kind {
            "user_message_chunk" | "user_message" => "user",
            "agent_message_chunk" | "agent_message" => "assistant",
            "agent_thought_chunk" | "agent_thought" => "reasoning",
            "tool_call" | "tool_call_update" | "plan" | "plan_update" | "plan_removed" => {
                self.role = None;
                self.message_id = None;
                return;
            }
            _ => return,
        };
        let is_chunk = kind.ends_with("_chunk");
        let text = if is_chunk {
            acp_tools::display_text(&update["content"]).filter(|text| !is_monitor_chatter(text))
        } else {
            acp_updates::message_text(update)
        };
        let Some(text) = text.filter(|text| !is_chunk || !text.is_empty()) else {
            return;
        };
        let source = str_field(update, "messageId")
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        let starts_new = self.role != Some(role) || (source.is_some() && self.message_id != source);
        if starts_new {
            self.number += 1;
            self.message_id = None;
        }
        let place = match &source {
            Some(id) => format!("message:{id}"),
            None => self.number.to_string(),
        };
        self.role = Some(role);
        self.message_id = source.or(self.message_id.take());
        let lines = &mut self.lines;
        let at = *self.places.entry((role, place)).or_insert_with(|| {
            lines.push(Line {
                role,
                text: String::new(),
                at: now_iso(),
            });
            lines.len() - 1
        });
        let line = &mut self.lines[at];
        if !is_chunk {
            line.text.clear();
        }
        line.text.push_str(&text);
    }
}

/// `acpIsMonitorChatter`.
fn is_monitor_chatter(text: &str) -> bool {
    static CHATTER: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r#"(?i)^\s*(?:<monitor-event\s|Monitor\s+["']?[0-9a-f-]{8,}["']?\s+ended)"#,
        )
        .expect("monitor chatter")
    });
    CHATTER.is_match(text)
}

/// Loads the session in an agent of its own, which ends with the read.
async fn replayed(
    providers: &Arc<Providers>,
    instance_id: &str,
    cwd: &str,
    native_id: &str,
) -> Result<Vec<Line>, String> {
    let flavor = providers
        .flavor("acpRegistry", instance_id)
        .await
        .map_err(|error| error.to_string())?;
    let context = acp_flavor::mcp_context(None, &flavor);
    let mut env = flavor.env.clone();
    env.extend(context.process_env.iter().cloned());
    env.extend(super::claude_acp_env(&flavor, &env));
    let resume = Some(native_id.to_owned());
    let mut opened =
        super::open_agent(cwd, &[], &flavor, &context, env, resume, Reopening::History)
            .await
            .map_err(|error| error.to_string())?;
    let mut replay = Replay::default();
    while let Ok(message) = opened.inbound.try_recv() {
        if let Inbound::Notification { method, params } = message
            && method == "session/update"
            && params["sessionId"] == native_id
        {
            replay.read(&params["update"]);
        }
    }
    if !opened.initialize["agentCapabilities"]["sessionCapabilities"]["close"].is_null() {
        let close = opened
            .client
            .request("session/close", json!({"sessionId": native_id}));
        let _ = tokio::time::timeout(Duration::from_secs(5), close).await;
    }
    opened.client.shutdown(Duration::from_secs(2)).await;
    Ok(replay.lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replay_joins_chunks_and_splits_at_tools_roles_and_message_ids() {
        let mut replay = Replay::default();
        let chunk = |kind: &str, id: Option<&str>, text: &str| {
            let mut update =
                json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}});
            if let Some(id) = id {
                update["messageId"] = json!(id);
            }
            update
        };
        for update in [
            chunk("user_message_chunk", None, "Hi"),
            chunk("agent_thought_chunk", None, "Hm"),
            chunk("agent_message_chunk", None, "One "),
            chunk("agent_message_chunk", None, "two"),
            json!({"sessionUpdate": "tool_call", "toolCallId": "1"}),
            chunk("agent_message_chunk", None, "three"),
            chunk("agent_message_chunk", Some("a"), "four"),
            chunk("agent_message_chunk", Some("b"), "five"),
            chunk("agent_message_chunk", Some("a"), "!"),
        ] {
            replay.read(&update);
        }
        let lines: Vec<(&str, &str)> = replay
            .lines
            .iter()
            .map(|line| (line.role, line.text.as_str()))
            .collect();
        assert_eq!(
            lines,
            [
                ("user", "Hi"),
                ("reasoning", "Hm"),
                ("assistant", "One two"),
                ("assistant", "three"),
                ("assistant", "four!"),
                ("assistant", "five"),
            ]
        );
    }
}
