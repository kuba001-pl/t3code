//! Titles and other short texts from Antigravity (`AntigravityTextGeneration.ts`): one prompt to a
//! session of its own, which ends as soon as the agent reaches for a tool.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::super::acp::{AcpClient, Inbound};
use super::super::lock;
use super::agent::{Helper, StartError};
use super::configure;
use super::profile::SIGN_IN_REQUIRED;
use super::runtime::Instance;

const TIMEOUT: Duration = Duration::from_secs(180);
const CANCEL_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_OUTPUT: usize = 128_000;
const MAX_CONFIG_BYTES: u64 = 64_000;
const FAILED: &str = "Antigravity text generation failed.";

/// `isAntigravityTextGenerationAvailable`: global hooks and MCP servers can run before a helper can
/// deny a tool request.
pub(super) fn is_available(profile: &Path) -> bool {
    [("hooks.json", "hooks"), ("mcp_config.json", "mcpServers")]
        .iter()
        .all(|(name, key)| {
            let path = profile.join("config").join(name);
            let Ok(info) = std::fs::metadata(&path) else {
                return !path.exists();
            };
            if !info.is_file() || info.len() > MAX_CONFIG_BYTES {
                return false;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                return false;
            };
            // CLI 1.5.8 writes an empty mcp_config.json before any server exists.
            if text.trim().is_empty() {
                return true;
            }
            let Ok(Value::Object(config)) = serde_json::from_str(&text) else {
                return false;
            };
            match config.get(*key).filter(|entries| !entries.is_null()) {
                None => config.is_empty(),
                Some(entries) => entries.as_object().is_some_and(serde_json::Map::is_empty),
            }
        })
}

/// `hasOnlyRuntimeDirectories`: the agent makes these empty folders before the first prompt.
fn is_untouched(folder: &Path) -> std::io::Result<bool> {
    let root = std::fs::canonicalize(folder)?;
    let allowed = [".agents", ".agents/skills", ".gemini", ".gemini/skills"];
    let allowed = allowed.map(|name| root.join(name));
    let mut folders = vec![root];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder)? {
            let entry = entry?;
            if !allowed.contains(&entry.path()) || !entry.file_type()?.is_dir() {
                return Ok(false);
            }
            folders.push(entry.path());
        }
    }
    Ok(true)
}

fn is_session_id(id: &str) -> bool {
    id.len() == 36
        && uuid::Uuid::parse_str(id)
            .is_ok_and(|id| id.get_version_num() == 4 && id.get_variant() == uuid::Variant::RFC4122)
}

/// What the agent said so far, and the session it may say it in.
#[derive(Default)]
struct Reply {
    session: String,
    text: String,
}

/// Collects the reply; ends with why the agent went beyond one.
async fn read(
    client: &AcpClient,
    mut inbound: mpsc::UnboundedReceiver<Inbound>,
    reply: &Mutex<Reply>,
) -> String {
    while let Some(message) = inbound.recv().await {
        match message {
            Inbound::CaughtUp(reached) => {
                let _ = reached.send(());
            }
            // The helper offers neither mode, so the agent goes on without an answer.
            Inbound::Request { id, method, params }
                if method == "elicitation/create"
                    && matches!(params["mode"].as_str(), Some("form" | "url")) =>
            {
                let mode = params["mode"].as_str().unwrap_or_default();
                let refusal =
                    format!("Elicitation mode '{mode}' was not advertised by the client.");
                let _ = client.respond_error(id, -32602, &refusal).await;
            }
            Inbound::Request { id, method, .. } => {
                let (answered, detail) = match method.as_str() {
                    "session/request_permission" => (
                        client
                            .respond(id, json!({"outcome": {"outcome": "cancelled"}}))
                            .await,
                        "Antigravity text generation requested a tool permission or user input.",
                    ),
                    "elicitation/create" => (
                        client.respond(id, json!({"action": "decline"})).await,
                        "Antigravity text generation requested user input.",
                    ),
                    _ => {
                        let refusal = "Tools and user input are disabled for text generation.";
                        (
                            client.respond_error(id, -32601, refusal).await,
                            "Antigravity text generation requested a tool or user input.",
                        )
                    }
                };
                // An agent that is gone fails the request that waits for it.
                if answered.is_ok() {
                    return detail.to_owned();
                }
            }
            Inbound::Notification { method, params } if method == "session/update" => {
                let update = &params["update"];
                match update["sessionUpdate"].as_str() {
                    Some("tool_call" | "tool_call_update") => {
                        return "Antigravity attempted tool work during text generation."
                            .to_owned();
                    }
                    Some("agent_message_chunk") if update["content"]["type"] == "text" => {
                        let mut reply = lock(reply);
                        if params["sessionId"] != reply.session.as_str() {
                            continue;
                        }
                        let text = update["content"]["text"].as_str().unwrap_or_default();
                        let length = |text: &str| text.encode_utf16().count();
                        if length(&reply.text) + length(text) > MAX_OUTPUT {
                            return "Antigravity text generation exceeded the output limit."
                                .to_owned();
                        }
                        reply.text.push_str(text);
                    }
                    _ => {}
                }
            }
            Inbound::Notification { .. } | Inbound::Response { .. } => {}
            Inbound::Exited => break,
        }
    }
    std::future::pending().await
}

/// Opens the helper's session and asks; the outer error is the start's, the inner one T3's own.
async fn ask(
    instance: &Arc<Instance>,
    helper: &mut Helper,
    selection: &Value,
    prompt: &str,
    reply: &Mutex<Reply>,
) -> Result<Result<(), String>, StartError> {
    let opened = match helper.initialize(instance).await {
        Ok(()) => helper.open(instance).await,
        refused => refused,
    };
    instance.note_start(&opened);
    opened?;
    if !is_session_id(&helper.id) {
        return Ok(Err(
            "Antigravity returned an invalid text helper session ID.".to_owned(),
        ));
    }
    lock(reply).session.clone_from(&helper.id);
    let session = helper.configurer();
    let acp = |method| move |error| StartError::Acp { method, error };
    session
        .set_mode("default")
        .await
        .map_err(acp("session/set_mode"))?;
    let model = selection["model"].as_str().unwrap_or_default();
    let default_model = instance.default_model().await;
    if configure::apply_model(&session, model, default_model.as_deref())
        .await
        .is_err()
    {
        return Ok(Err(
            "Could not select the Antigravity model for text generation.".to_owned(),
        ));
    }
    let saved = selection["options"].as_array();
    configure::apply_thinking(&session, saved.map(Vec::as_slice).unwrap_or_default())
        .await
        .map_err(acp("session/set_config_option"))?;
    let text = format!(
        "Use only the input below. Do not use tools, read or write files, run commands, or ask questions.\nReturn only the requested JSON object.\n\n{prompt}"
    );
    let params = json!({"sessionId": helper.id, "prompt": [{"type": "text", "text": text}]});
    let answer = helper
        .client
        .request("session/prompt", params)
        .await
        .map_err(acp("session/prompt"))?;
    // What the agent sent before its answer counts.
    helper.client.caught_up().await;
    if answer["stopReason"] == "cancelled" {
        return Ok(Err("Antigravity text generation was cancelled.".to_owned()));
    }
    Ok(Ok(()))
}

async fn run(
    instance: &Arc<Instance>,
    selection: &Value,
    prompt: &str,
) -> Result<Result<String, String>, StartError> {
    if !is_available(&instance.profile) {
        return Ok(Err("Antigravity text generation is unavailable for profiles with global hooks or MCP configuration. Select another system model.".to_owned()));
    }
    let mut helper = Helper::launch(instance, "t3-antigravity-text-", FAILED, None).await?;
    let reply = Mutex::new(Reply::default());
    let (client, inbound) = (helper.client.clone(), helper.inbound.take());
    let Some(inbound) = inbound else {
        return Ok(Err(FAILED.to_owned()));
    };
    let rejected = read(&client, inbound, &reply);
    let asked = tokio::select! {
        biased;
        detail = rejected => Ok(Err(detail)),
        asked = ask(instance, &mut helper, selection, prompt, &reply) => asked,
    };
    let session = lock(&reply).session.clone();
    if !matches!(asked, Ok(Ok(()))) && !session.is_empty() {
        let cancel = client.notify("session/cancel", json!({"sessionId": session}));
        let _ = tokio::time::timeout(CANCEL_TIMEOUT, cancel).await;
    }
    client.kill().await;
    let untouched = is_untouched(helper.cwd());
    helper.close().await;
    Ok(match asked? {
        Err(detail) => Err(detail),
        Ok(()) => {
            let text = lock(&reply).text.trim().to_owned();
            match untouched {
                Err(_) => Err(FAILED.to_owned()),
                Ok(false) => Err("Antigravity wrote files during text generation.".to_owned()),
                Ok(true) if text.is_empty() => {
                    Err("Antigravity returned empty text generation output.".to_owned())
                }
                Ok(true) => Ok(text),
            }
        }
    })
}

impl Instance {
    /// The agent's raw reply to `prompt`.
    pub(crate) async fn generate_text(
        self: &Arc<Self>,
        selection: &Value,
        prompt: &str,
    ) -> Result<String, String> {
        let task = async {
            tokio::time::timeout(TIMEOUT, run(self, selection, prompt))
                .await
                .unwrap_or_else(|_| Ok(Err("Antigravity text generation timed out.".to_owned())))
        };
        match self.sign_in.with_process(task).await {
            Ok(answer) => answer,
            Err(StartError::Setup(error)) => Err(error.detail),
            Err(error) if error.wants_sign_in() => Err(SIGN_IN_REQUIRED.to_owned()),
            Err(_) => Err(FAILED.to_owned()),
        }
    }
}
