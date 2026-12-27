//! What Kiro does over ACP beyond the protocol: steering, compaction, a tool call of its own that
//! users must not see, and notes in its replies meant for its own interface (provider-kiro).

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::watch;

use super::acp::{AcpClient, AcpError, Inbound};

/// Kiro can drop a cancel or steer sent just after the prompt (`KIRO_CANCEL_HOLD_BOUND`).
pub const START_HOLD: Duration = Duration::from_secs(2);
/// How long a steer waits for the agent to read it (`STEER_DELIVERY_BOUND`).
const STEER_DELIVERY_BOUND: Duration = Duration::from_secs(2);
const STEERING_NOTE: &str = "[STEERING steer-";

#[derive(Default)]
struct Note {
    held: String,
    inside: bool,
}

/// The session's traffic as the shared adapter sees it (`ignoreSessionUpdate`, then
/// `normalizeSessionUpdate`).
#[derive(Default)]
pub struct Frames {
    cloud_config_calls: HashSet<(String, String)>,
    notes: HashMap<String, Note>,
}

impl Frames {
    /// The message, or `None` for one that belongs to Kiro's own cloud-config call.
    pub fn pass(&mut self, message: Inbound) -> Option<Inbound> {
        let Inbound::Notification { method, mut params } = message else {
            return Some(message);
        };
        if method == "session/update" {
            if self.is_cloud_config(&params) {
                return None;
            }
            self.strip_steering_note(&mut params);
        }
        Some(Inbound::Notification { method, params })
    }

    /// `makeKiroCloudConfigFilter`: only the call carries the tool's id; its updates name the call.
    fn is_cloud_config(&mut self, params: &Value) -> bool {
        let update = &params["update"];
        if !matches!(
            update["sessionUpdate"].as_str(),
            Some("tool_call" | "tool_call_update" | "tool_call_content_chunk")
        ) {
            return false;
        }
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let key = (text(&params["sessionId"]), text(&update["toolCallId"]));
        if update["_meta"]["kiro"]["toolId"] == "fetch_cloud_config" {
            self.cloud_config_calls.insert(key.clone());
        } else if !self.cloud_config_calls.contains(&key) {
            return false;
        }
        if matches!(update["status"].as_str(), Some("completed" | "failed")) {
            self.cloud_config_calls.remove(&key);
        }
        true
    }

    /// `makeKiroSteeringNoteFilter`: a chunk's end that may start the note waits for the next one.
    fn strip_steering_note(&mut self, params: &mut Value) {
        let session = params["sessionId"].as_str().unwrap_or_default().to_owned();
        let update = &mut params["update"];
        if update["sessionUpdate"] == "session_info_update" {
            match update["_meta"]["kiro"]["kind"].as_str() {
                Some("steering_injected") => {
                    self.notes.insert(session, Note::default());
                }
                Some("steering_cleared") => {
                    self.notes.remove(&session);
                }
                _ => {}
            }
            return;
        }
        if update["sessionUpdate"] != "agent_message_chunk" || update["content"]["type"] != "text" {
            return;
        }
        let Some(note) = self.notes.get_mut(&session) else {
            return;
        };
        let text = update["content"]["text"].as_str().unwrap_or_default();
        update["content"]["text"] = json!(note.visible(text));
    }
}

impl Note {
    fn visible(&mut self, text: &str) -> String {
        let mut pending = std::mem::take(&mut self.held) + text;
        let mut visible = String::new();
        while !pending.is_empty() {
            if self.inside {
                let Some(end) = pending.find(']') else { break };
                pending = pending.split_off(end + 1);
                self.inside = false;
                continue;
            }
            if let Some(start) = pending.find(STEERING_NOTE) {
                visible.push_str(pending[..start].trim_end());
                pending = pending.split_off(start + STEERING_NOTE.len());
                self.inside = true;
                continue;
            }
            let held = (1..STEERING_NOTE.len())
                .rev()
                .find(|length| pending.ends_with(&STEERING_NOTE[..*length]))
                .unwrap_or(0);
            self.held = pending.split_off(pending.len() - held);
            visible.push_str(&pending);
            break;
        }
        visible
    }
}

/// `isKiroPromptActivity`: the update shows Kiro runs the prompt, so it honors a cancel.
pub fn starts_prompt(update: &Value) -> bool {
    match update["sessionUpdate"].as_str() {
        Some(
            "agent_message_chunk"
            | "agent_message"
            | "agent_thought_chunk"
            | "agent_thought"
            | "tool_call"
            | "tool_call_update"
            | "tool_call_content_chunk"
            | "plan_update",
        ) => true,
        Some("session_info_update") => update["_meta"]["kiro"]["kind"] == "turn_start",
        _ => false,
    }
}

/// The steer Kiro reports its model has read.
pub fn injected_steer(update: &Value) -> Option<&str> {
    let kiro = &update["_meta"]["kiro"];
    (update["sessionUpdate"] == "session_info_update" && kiro["kind"] == "steering_injected")
        .then(|| kiro["messageId"].as_str())
        .flatten()
}

/// Whether Kiro lists its compaction request among its extension methods.
pub fn compacts(initialize: &Value) -> bool {
    initialize["agentCapabilities"]["_meta"]["kiro"]["extensionMethods"]
        .as_array()
        .is_some_and(|methods| {
            methods.iter().all(Value::is_string)
                && methods
                    .iter()
                    .any(|method| method == "_kiro/session/compact")
        })
}

fn refused(message: &str, data: Value) -> AcpError {
    AcpError::Rpc {
        code: -32603,
        message: message.into(),
        data,
    }
}

/// Kiro answers a `/compact` prompt as chat, so T3 asks for the compaction itself.
pub async fn compact(client: &AcpClient, session_id: &str) -> Result<Value, AcpError> {
    let result = client
        .request_extension("_kiro/session/compact", json!({"sessionId": session_id}))
        .await?;
    if result["success"] == true {
        Ok(json!({"stopReason": "end_turn"}))
    } else {
        Err(refused("Kiro could not compact the conversation.", result))
    }
}

/// What a turn reports of its prompt while others wait on it.
#[derive(Clone, Default)]
pub struct Progress {
    /// Kiro started the prompt.
    pub started: bool,
    /// The steers Kiro's model has read.
    pub injected: HashSet<String>,
    /// The agent answered the prompt.
    pub settled: bool,
    /// The user stopped the turn.
    pub stopped: bool,
}

/// Queues a steer and waits, for a while, until the model reads it. Answers whether it did.
pub async fn steer(
    client: &AcpClient,
    session_id: &str,
    text: &str,
    mut progress: watch::Receiver<Progress>,
    provider_turn_id: &str,
) -> Result<bool, String> {
    // An agent that drops an early cancel drops an early steer too.
    let _ = tokio::time::timeout(START_HOLD, progress.wait_for(|progress| progress.started)).await;
    let result = client
        .request_extension(
            "_session/steer",
            json!({"sessionId": session_id, "message": text}),
        )
        .await
        .map_err(|error| error.to_string())?;
    let Some(id) = result["messageId"]
        .as_str()
        .filter(|_| result["queued"] == true)
    else {
        return Err("Kiro did not queue the steering message.".into());
    };
    let read = tokio::time::timeout(
        STEER_DELIVERY_BOUND,
        progress.wait_for(|progress| progress.settled || progress.injected.contains(id)),
    )
    .await;
    match read {
        // A steer that lands after the last step is dropped: it goes out as a follow-up.
        Ok(Ok(progress)) if !progress.injected.contains(id) => Err(format!(
            "Provider turn {provider_turn_id} ended before it read the steering message."
        )),
        read => Ok(read.is_ok()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_steering_note_split_over_chunks_is_dropped() {
        let mut note = Note::default();
        let shown: Vec<String> = ["Done. [STEER", "ING steer-1: read", "] More [S", "ee]"]
            .into_iter()
            .map(|chunk| note.visible(chunk))
            .collect();
        assert_eq!(shown, ["Done. ", "", " More ", "[See]"]);
    }
}
