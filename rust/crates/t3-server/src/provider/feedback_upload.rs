//! `provider.uploadFeedback`: `/feedback` hands a thread's session log to its agent's maker. Only
//! Codex takes one.

use std::sync::Arc;

use rusqlite::OptionalExtension;
use serde_json::{Value, json};

use super::codex::CodexSession;
use crate::SharedState;
use crate::orchestration::str_field;
use crate::rpc::Reply;
use crate::schema::Presence::{Optional, Required};
use crate::schema::{object, trimmed};
use crate::workspace::wire::{die, fail, success, tagged_defect};

fn refused(thread_id: &str, cause: Value) -> Reply {
    fail(json!({"_tag": "ProviderUploadFeedbackError", "threadId": thread_id, "cause": cause}))
}

fn not_loaded(thread_id: &str, tag: &str, message: String) -> Value {
    tagged_defect(
        "OrchestratorProjectionError",
        format!("Failed to load orchestration projection for thread {thread_id}."),
        Some(tagged_defect(tag, message, None)),
    )
}

/// The provider thread the thread runs on, else its last one; `None` for an unknown thread.
fn provider_thread(
    connection: &rusqlite::Connection,
    thread_id: &str,
) -> rusqlite::Result<Option<Option<Value>>> {
    let thread: Option<String> = connection
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
            [thread_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(thread) = thread else {
        return Ok(None);
    };
    let thread: Value = serde_json::from_str(&thread).unwrap_or_default();
    let mut listed = connection
        .prepare(
            "SELECT payload_json FROM orchestration_v2_projection_provider_threads
             WHERE thread_id = ?1 ORDER BY COALESCE(first_run_ordinal, 0), provider_thread_id",
        )?
        .query_map([thread_id], |row| row.get::<_, String>(0))?
        .map(|text| Ok(serde_json::from_str(&text?).unwrap_or_default()))
        .collect::<rusqlite::Result<Vec<Value>>>()?;
    let active = listed
        .iter()
        .position(|one| one["id"] == thread["activeProviderThreadId"]);
    Ok(Some(match active {
        Some(at) => Some(listed.swap_remove(at)),
        None => listed.pop(),
    }))
}

async fn upload_codex(
    session: &Arc<CodexSession>,
    provider_thread: &Value,
    reason: Option<&Value>,
) -> Option<String> {
    let native = str_field(&provider_thread["nativeThreadRef"], "nativeId")?;
    let mut params = json!({"classification": "bug", "includeLogs": true, "threadId": native});
    if let Some(reason) = reason {
        params["reason"] = reason.clone();
    }
    let answer = session.client().request("feedback/upload", params).await;
    answer.ok()?["threadId"].as_str().map(str::to_owned)
}

fn decode(payload: &Value) -> Result<Value, String> {
    let text = trimmed(usize::MAX);
    object(
        payload,
        "object",
        &[("threadId", Required, &text), ("reason", Optional, &text)],
    )
}

pub(crate) async fn upload(state: &SharedState, payload: &Value) -> Reply {
    let input = match decode(payload) {
        Ok(input) => input,
        Err(issue) => return die(issue),
    };
    let thread_id = input["threadId"].as_str().unwrap_or_default().to_owned();
    let id = thread_id.clone();
    let read = state.read(move |connection| provider_thread(connection, &id));
    let provider_thread = match read.await {
        Ok(Some(provider_thread)) => provider_thread.unwrap_or_default(),
        Ok(None) => {
            let missing = format!("No orchestration projection exists for thread {thread_id}.");
            let tag = "ProjectionStoreThreadNotFoundError";
            return refused(&thread_id, not_loaded(&thread_id, tag, missing));
        }
        Err(error) => {
            let cause = not_loaded(&thread_id, "ProjectionStoreReadError", error.to_string());
            return refused(&thread_id, cause);
        }
    };
    let Some(session_id) = str_field(&provider_thread, "providerSessionId") else {
        let cause = json!("No provider session has run in this thread yet.");
        return refused(&thread_id, cause);
    };
    let providers = &state.orchestrator.providers;
    let Some(session) = providers.codex.find(session_id).await else {
        let driver = str_field(&provider_thread, "driver").unwrap_or_default();
        let cause = if providers.is_live(session_id).await {
            format!("Provider '{driver}' does not support feedback uploads.")
        } else {
            "The provider session is no longer running. Send a message first.".to_owned()
        };
        return refused(&thread_id, json!(cause));
    };
    match upload_codex(&session, &provider_thread, input.get("reason")).await {
        Some(id) => success(json!({"feedbackId": id})),
        None => refused(
            &thread_id,
            tagged_defect(
                "ProviderAdapterProtocolError",
                "codex provider protocol error: Failed to upload Codex thread feedback..",
                None,
            ),
        ),
    }
}
