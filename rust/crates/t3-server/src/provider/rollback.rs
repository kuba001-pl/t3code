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
use crate::workspace::thread_folders::ThreadWorkspace;

/// What the rewind needs from the thread.
pub struct RollbackTarget<'a> {
    pub thread_id: &'a str,
    pub project_id: &'a str,
    pub cwd: &'a str,
    pub workspace: ThreadWorkspace,
    pub model: &'a str,
    pub runtime_mode: &'a str,
    pub provider_thread: &'a Value,
    pub session_payload: Option<Value>,
    /// A delegated child task's thread.
    pub subagent: bool,
    /// Whether the conversation moves (some runs are discarded and the provider ever started).
    pub rewind: bool,
    /// The provider turn kept as the conversation head; none rewinds to the thread start.
    pub target_turn: Option<&'a Value>,
    /// The kept run was a `/compact` command.
    pub target_compacted: bool,
    /// The provider thread's turns still in its conversation.
    pub provider_thread_turns: &'a [Value],
}

impl RollbackTarget<'_> {
    /// What opening the thread's session for the rewind takes.
    fn opening(&self, instance_id: &str) -> RunStartContext {
        RunStartContext {
            thread_id: self.thread_id.to_owned(),
            thread_title: String::new(),
            title_pinned: false,
            run: json!({"providerInstanceId": instance_id,
                "modelSelection": {"instanceId": instance_id, "model": self.model}}),
            attempt: Value::Null,
            root: Value::Null,
            provider_thread: self.provider_thread.clone(),
            session_payload: self.session_payload.clone(),
            cwd: self.cwd.to_owned(),
            workspace: self.workspace.clone(),
            text: String::new(),
            raw_text: String::new(),
            context_records: Vec::new(),
            attachments: Vec::new(),
            runtime_mode: self.runtime_mode.to_owned(),
            thread_runtime_mode: self.runtime_mode.to_owned(),
            interaction_mode: String::new(),
            provider_turn_ordinal: 0,
            project_id: self.project_id.to_owned(),
            streaming: streaming::Mode::Paragraph,
            subagent: self.subagent,
            delegated: self.subagent,
            native_fork: None,
            will_retry: false,
            provider_continuation: false,
            resume: false,
            app_wake: false,
            recover: false,
        }
    }
}

/// `claudeTurnCursor`: the turn's last root assistant message, unless it never recorded one.
pub(super) fn claude_turn_cursor(turn: &Value) -> Option<&str> {
    let reference = &turn["nativeTurnRef"];
    if reference["driver"] != "claudeAgent" {
        return None;
    }
    reference["nativeId"]
        .as_str()
        .filter(|native| !native.starts_with("turn:"))
}

/// `resolveClaudeRollbackResumeSessionAt`: the message the kept conversation ends at.
fn claude_rewind_cursor(target: &RollbackTarget<'_>) -> Result<Option<String>, ProviderError> {
    let provider_thread = target.provider_thread;
    let provider_thread_id = str_field(provider_thread, "id").unwrap_or_default();
    let Some(turn) = target.target_turn else {
        return Ok(
            str_field(&provider_thread["nativeMetadata"], "forkHeadMessageId").map(str::to_owned),
        );
    };
    if let Some(cursor) = claude_turn_cursor(turn) {
        return Ok(Some(cursor.to_owned()));
    }
    let ordinal = turn["ordinal"].as_i64().unwrap_or_default();
    let later = target.provider_thread_turns.iter().any(|other| {
        other["ordinal"].as_i64().unwrap_or_default() > ordinal
            && matches!(
                other["status"].as_str(),
                Some("completed" | "interrupted" | "failed" | "cancelled")
            )
    });
    if !later {
        return Ok(None);
    }
    if target.target_compacted
        && let Some(cursor) = target
            .provider_thread_turns
            .iter()
            .filter(|other| other["ordinal"].as_i64().unwrap_or_default() < ordinal)
            .max_by_key(|other| other["ordinal"].as_i64().unwrap_or_default())
            .and_then(claude_turn_cursor)
    {
        return Ok(Some(cursor.to_owned()));
    }
    Err(failed(format!(
        "Cannot roll back Claude thread {provider_thread_id} to provider turn {}: no SDK assistant message cursor was recorded for that turn.",
        str_field(turn, "id").unwrap_or_default()
    )))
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
                super::codex::open_session(
                    self,
                    target.thread_id,
                    instance_id,
                    target.cwd,
                    target.model,
                )
                .await?;
                return Ok((Vec::new(), provider_thread.clone()));
            }
            // Opening the session for the thread prepares its MCP credential (`ensureThreadAttached`).
            let access = super::mcp::access(
                &crate::server_config::read_settings(&self.engine.config.settings_path()),
                target.project_id,
            );
            self.mcp
                .prepare(&crate::mcp::sessions::CredentialRequest {
                    thread_id: target.thread_id,
                    provider_instance_id: str_field(provider_thread, "providerInstanceId")
                        .unwrap_or_default(),
                    browser_tools: access.browser,
                    device_tools: access.device,
                    background_wait: false,
                    subagent: target.subagent,
                })
                .await;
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
        if driver == "claudeAgent" {
            if !target.rewind {
                return Ok((Vec::new(), provider_thread.clone()));
            }
            let instance_id = str_field(provider_thread, "providerInstanceId").unwrap_or_default();
            let provider_thread_id = str_field(provider_thread, "id").unwrap_or_default();
            let provider_session_id = str_field(provider_thread, "providerSessionId")
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    super::session_id_for("claudeAgent", instance_id, target.thread_id)
                });
            let closed = self
                .claude
                .close_for_rewind(&provider_session_id, provider_thread_id)
                .await?;
            let mut cursor = claude_rewind_cursor(&target)?;
            let native_id =
                str_field(&provider_thread["nativeThreadRef"], "nativeId").unwrap_or_default();
            let base = super::claude::launch_base(&super::instance_entry(
                &self.engine.config,
                instance_id,
            ));
            if let Some(config_dir) = super::claude_fork::config_dir(&base.env) {
                let config_dir = std::path::Path::new(target.cwd).join(config_dir);
                cursor = cursor.map(|cursor| {
                    super::claude_fork::resolve_copied_cursor(
                        &config_dir,
                        native_id,
                        &cursor,
                        &std::collections::HashSet::new(),
                    )
                    .unwrap_or(cursor)
                });
                // A turn rollback without a cursor has nothing native to remove.
                if target.target_turn.is_none() || cursor.is_some() {
                    super::claude_memory_undo::undo(
                        &config_dir,
                        native_id,
                        str_field(&provider_thread["nativeConversationHeadRef"], "nativeId"),
                        cursor.as_deref(),
                    );
                }
            }
            let now = now_iso();
            if target.target_turn.is_none() && cursor.is_none() {
                // Nothing native to keep: the thread starts over in a new, empty session.
                let native = ids::uuid();
                return Ok((
                    closed,
                    json!({
                        "id": format!(
                            "provider-thread:provider:claudeAgent:native-thread:{}",
                            ids::enc(&native)
                        ),
                        "driver": "claudeAgent",
                        "providerInstanceId": instance_id,
                        "providerSessionId": provider_session_id,
                        "appThreadId": provider_thread["appThreadId"],
                        "ownerNodeId": provider_thread["ownerNodeId"],
                        "nativeThreadRef": {"driver": "claudeAgent", "nativeId": native,
                            "strength": "strong"},
                        "nativeConversationHeadRef": null,
                        "status": "idle",
                        "firstRunOrdinal": null,
                        "lastRunOrdinal": null,
                        "handoffIds": provider_thread["handoffIds"],
                        "forkedFrom": provider_thread["forkedFrom"],
                        "createdAt": now,
                        "updatedAt": now,
                    }),
                ));
            }
            let mut snapshot = provider_thread.clone();
            if let Some(metadata) = snapshot["nativeMetadata"].as_object_mut() {
                // The rewound history may no longer hold the turns that carried app notes.
                metadata.remove("claudeDeliveredAppContext");
            }
            snapshot["providerSessionId"] = json!(provider_session_id);
            snapshot["nativeConversationHeadRef"] = cursor.map_or(
                Value::Null,
                |cursor| json!({"driver": "claudeAgent", "nativeId": cursor, "strength": "weak"}),
            );
            snapshot["status"] = json!("idle");
            snapshot["updatedAt"] = json!(now);
            return Ok((closed, snapshot));
        }
        if driver == "opencode" {
            let instance_id = str_field(provider_thread, "providerInstanceId").unwrap_or_default();
            let (launch, v2) = super::opencode1::resolve(self, instance_id).await;
            if !v2 {
                let opening = target.opening(instance_id);
                return Box::pin(super::opencode1::rollback_thread(
                    self, &launch, &target, opening,
                ))
                .await;
            }
            let snapshot = Box::pin(super::opencode::rollback_thread(self, &target)).await?;
            return Ok((Vec::new(), snapshot));
        }
        let instance_id = str_field(provider_thread, "providerInstanceId").unwrap_or_default();
        let provider_session_id = str_field(provider_thread, "providerSessionId")
            .map(str::to_owned)
            .unwrap_or_else(|| ids::provider_session(instance_id, target.thread_id));
        if driver == "cursor" {
            return Box::pin(super::cursor::rollback_thread(
                self,
                &target,
                target.opening(instance_id),
                &provider_session_id,
            ))
            .await;
        }
        if driver == "pi" {
            return Box::pin(super::pi::rollback_thread(
                self,
                &target,
                target.opening(instance_id),
                &provider_session_id,
            ))
            .await;
        }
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
                let start = target.opening(instance_id);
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
        let fresh = session.flavor.session_params(
            json!({"cwd": target.cwd}),
            session.mcp_servers.clone(),
            &session.extra_directories,
        );
        let result = match session.client.request("session/new", fresh.clone()).await {
            Ok(result) => result,
            Err(_) => session.client.request("session/new", fresh).await?,
        };
        let native_id = str_field(&result, "sessionId")
            .ok_or_else(|| failed("session/new returned no sessionId"))?
            .to_owned();
        *lock(&session.native_id) = native_id.clone();
        // The fresh session starts on the agent's defaults; the next turn sets it up.
        *lock(&session.delivered) = (None, None);
        *session.configured.lock().await = None;
        *session.idle_thread.lock().await = None;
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
