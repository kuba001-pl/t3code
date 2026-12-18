//! A conversation rewind on the provider side: `sessions.open` when the session is not live, then
//! the ACP adapter's `rollbackThread`, which replaces the native session with a fresh one.

use std::sync::Arc;

use serde_json::{Value, json};

use super::{
    ProviderError, Providers, RunStartContext, failed, ids, lock, session_events, streaming,
};
use crate::orchestration::sink::Event;
use crate::orchestration::str_field;
use crate::time::now_iso;

/// What the rewind needs from the thread.
pub struct RollbackTarget<'a> {
    pub thread_id: &'a str,
    pub project_id: &'a str,
    pub cwd: &'a str,
    pub model: &'a str,
    pub provider_thread: &'a Value,
    pub session_payload: Option<Value>,
    /// A delegated child task's thread.
    pub subagent: bool,
    /// Whether the conversation moves (some runs are discarded and the provider ever started).
    pub rewind: bool,
    /// The provider turn kept as the conversation head; none rewinds to the thread start.
    pub target_turn: Option<&'a Value>,
    /// The provider thread's turns still in its conversation.
    pub provider_thread_turns: &'a [Value],
}

impl Providers {
    /// Returns the events opening the session wrote (written before the rewind, as Node's
    /// session open commits its own) and the provider thread snapshot the rewind leaves.
    pub async fn rollback_thread(
        self: &Arc<Self>,
        target: RollbackTarget<'_>,
    ) -> Result<(Vec<Event>, Value), ProviderError> {
        let provider_thread = target.provider_thread;
        let driver = str_field(provider_thread, "driver").unwrap_or("acpRegistry");
        if driver == "codex" {
            if !target.rewind {
                // `sessions.open` only: the shared app-server serves the thread's next turn.
                let instance_id =
                    str_field(provider_thread, "providerInstanceId").unwrap_or_default();
                super::codex::open_session(self, instance_id, target.cwd, target.model).await?;
                return Ok((Vec::new(), provider_thread.clone()));
            }
            // Opening the session for the thread prepares its MCP credential (`ensureThreadAttached`).
            let access = super::mcp::access(
                &crate::server_config::read_settings(&self.engine.config.settings_path()),
                target.project_id,
            );
            self.mcp.prepare(&crate::mcp::sessions::CredentialRequest {
                thread_id: target.thread_id,
                provider_instance_id: str_field(provider_thread, "providerInstanceId")
                    .unwrap_or_default(),
                browser_tools: access.browser,
                device_tools: access.device,
                background_wait: false,
                subagent: target.subagent,
            });
            let snapshot = super::codex_rewind::rollback_thread(
                self,
                super::codex_rewind::Rewind {
                    thread_id: target.thread_id,
                    cwd: target.cwd,
                    model: target.model,
                    provider_thread,
                    target_turn: target.target_turn,
                    provider_thread_turns: target.provider_thread_turns,
                },
            )
            .await?;
            return Ok((Vec::new(), snapshot));
        }
        if matches!(driver, "claudeAgent" | "cursor") {
            return Err(failed(format!(
                "Rewinding a {driver} conversation is not supported by this server yet"
            )));
        }
        let instance_id = str_field(provider_thread, "providerInstanceId").unwrap_or_default();
        let provider_session_id = str_field(provider_thread, "providerSessionId")
            .map(str::to_owned)
            .unwrap_or_else(|| ids::provider_session(instance_id, target.thread_id));
        let existing = self
            .sessions
            .lock()
            .await
            .get(&provider_session_id)
            .cloned();
        let mut opened = Vec::new();
        let session = match existing {
            Some(session) => session,
            None => {
                let start = RunStartContext {
                    thread_id: target.thread_id.to_owned(),
                    thread_title: String::new(),
                    title_pinned: false,
                    run: json!({"providerInstanceId": instance_id,
                        "modelSelection": {"instanceId": instance_id, "model": target.model}}),
                    attempt: Value::Null,
                    root: Value::Null,
                    provider_thread: provider_thread.clone(),
                    session_payload: target.session_payload.clone(),
                    cwd: target.cwd.to_owned(),
                    text: String::new(),
                    raw_text: String::new(),
                    context_records: Vec::new(),
                    attachments: Vec::new(),
                    runtime_mode: String::new(),
                    interaction_mode: String::new(),
                    provider_turn_ordinal: 0,
                    project_id: String::new(),
                    streaming: streaming::Mode::Paragraph,
                    subagent: target.subagent,
                    delegated: target.subagent,
                };
                let (session, payload) = self
                    .open_session(
                        &start,
                        instance_id,
                        driver,
                        &provider_session_id,
                        target.model,
                        false,
                    )
                    .await?;
                opened = session_events(target.thread_id, driver, instance_id, &payload, true);
                session
            }
        };
        if !target.rewind {
            return Ok((opened, provider_thread.clone()));
        }
        if lock(&session.active).is_some() {
            return Err(failed(format!(
                "Cannot roll back ACP provider thread {} while a turn is active",
                str_field(provider_thread, "id").unwrap_or_default()
            )));
        }
        let result = session
            .client
            .request("session/new", json!({"cwd": target.cwd, "mcpServers": []}))
            .await?;
        let native_id = str_field(&result, "sessionId")
            .ok_or_else(|| failed("session/new returned no sessionId"))?
            .to_owned();
        *lock(&session.native_id) = native_id.clone();
        // The fresh session starts on its default model; the next turn selects the run's.
        *session.model.lock().await = result["models"]["currentModelId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let mut snapshot = provider_thread.clone();
        snapshot["nativeThreadRef"] =
            json!({"driver": driver, "nativeId": native_id, "strength": "strong"});
        snapshot["nativeConversationHeadRef"] = Value::Null;
        let mut metadata = match &provider_thread["nativeMetadata"] {
            Value::Object(object) => Value::Object(object.clone()),
            _ => json!({}),
        };
        metadata["itemIdentityVersion"] = json!(2);
        snapshot["nativeMetadata"] = metadata;
        snapshot["status"] = json!("idle");
        snapshot["updatedAt"] = json!(now_iso());
        Ok((opened, snapshot))
    }
}
