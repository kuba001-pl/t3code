//! Text from agents that answer over their own session protocol (`textGeneration.ts` of Pi, Muse
//! Code, Grok Build and the ACP registry): a hidden, tool-less session takes one prompt and is dropped.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;

use super::acp::{AcpClient, AcpError, Inbound, Spawn};
use super::acp_flavor::{self, Flavor};
use super::cursor_worker::{Worker, WorkerFailure, WorkerPool};
use super::pi_launch::{self, RpcLaunch};
use super::pi_rpc::PiClient;
use super::text_generation::{TextRequest, decode_reply};
use super::{Providers, cursor, cursor_auth, muse_rpc, status};
use crate::agent_scope::Agent;
use crate::orchestration::str_field;

const TIMEOUT: Duration = Duration::from_secs(180);
const PI_VERSION_TIMEOUT: Duration = Duration::from_secs(4);
const PI_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const DELETE_TIMEOUT: Duration = Duration::from_secs(5);

fn option<'a>(selection: &'a Value, id: &str) -> Option<&'a str> {
    selection["options"]
        .as_array()?
        .iter()
        .find(|option| option["id"] == id)?["value"]
        .as_str()
}

fn empty_folder(prefix: &str) -> std::io::Result<tempfile::TempDir> {
    tempfile::Builder::new().prefix(prefix).tempdir()
}

const PI_FAILED: &str = "Pi text generation failed.";

pub(super) async fn pi(
    instance: &Value,
    selection: &Value,
    request: &TextRequest,
) -> Result<String, String> {
    let config = &instance["config"];
    let binary = str_field(config, "binaryPath")
        .filter(|path| !path.is_empty())
        .unwrap_or("pi");
    let mut env = acp_flavor::instance_env(instance);
    let cwd = Path::new(&request.cwd);
    let work = async {
        let thinking = option(selection, "thinking")
            .filter(|level| super::pi::THINKING_LEVELS.contains(level));
        if thinking.is_some() {
            let version = tokio::process::Command::new(binary)
                .arg("--version")
                .current_dir(cwd)
                .envs(env.iter().map(|(name, value)| (name, value)))
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true)
                .output();
            let output = tokio::time::timeout(PI_VERSION_TIMEOUT, version).await;
            let output = output.ok().and_then(Result::ok);
            let version = output
                .filter(|output| output.status.success())
                .and_then(|output| {
                    status::parse_version(&String::from_utf8_lossy(&output.stdout))
                        .or_else(|| status::parse_version(&String::from_utf8_lossy(&output.stderr)))
                });
            let Some(version) = version else {
                return Err(
                    "T3 Code could not determine the Pi version. Update Pi and try again."
                        .to_owned(),
                );
            };
            if let Some(broken) = status::broken_version("pi", "Pi", &version) {
                return Err(broken);
            }
        }
        let arguments = str_field(config, "launchArgs").unwrap_or_default();
        let arguments = pi_launch::resolve_launch_args(arguments)?;
        let built = RpcLaunch {
            launch_args: &arguments,
            ephemeral: true,
            short_lived: true,
            disable_extensions: true,
            disable_tools: true,
            ..Default::default()
        }
        .build();
        env.extend(built.env);
        let (client, events) =
            PiClient::spawn(binary, &built.args, cwd, &env, &built.env_remove, None)
                .map_err(|_| PI_FAILED.to_owned())?;
        let reply = tokio::time::timeout(
            TIMEOUT,
            ask_pi(&client, events, selection, thinking, &request.prompt),
        )
        .await;
        client.terminate().await;
        reply.unwrap_or_else(|_| Err("Pi request timed out.".to_owned()))
    };
    work.await
}

async fn ask_pi(
    client: &PiClient,
    mut events: UnboundedReceiver<Value>,
    selection: &Value,
    thinking: Option<&str>,
    prompt: &str,
) -> Result<String, String> {
    let model = str_field(selection, "model").unwrap_or_default();
    let failed = |_| PI_FAILED.to_owned();
    if model != "default" {
        let inventory = client
            .request(json!({"type": "get_available_models"}), PI_REQUEST_TIMEOUT)
            .await
            .unwrap_or_default();
        let (provider, id) =
            super::pi::resolve_slug(model, inventory["models"].as_array().into_iter().flatten())
                .ok_or_else(|| format!("Pi model '{model}' must use provider/model format."))?;
        let set = json!({"type": "set_model", "provider": provider, "modelId": id});
        client
            .request(set, PI_REQUEST_TIMEOUT)
            .await
            .map_err(|error| {
                let refusal = error
                    .strip_prefix("Pi RPC set_model failed: ")
                    .filter(|detail| !detail.starts_with("timed out after"));
                refusal.map_or_else(
                    || PI_FAILED.to_owned(),
                    // Model discovery loads extensions, which this run leaves out.
                    |detail| {
                        format!(
                            "Pi rejected model '{model}': {detail}. If the model comes from a Pi extension or package, text generation cannot use it because it runs Pi with --no-extensions. Pick a built-in Pi model or one defined in Pi's models.json."
                        )
                    },
                )
            })?;
    }
    if let Some(level) = thinking {
        // A level the model does not have leaves Pi's own default.
        let set = json!({"type": "set_thinking_level", "level": level});
        let _ = client.request(set, PI_REQUEST_TIMEOUT).await;
    }
    client
        .request(
            json!({"type": "prompt", "message": prompt}),
            PI_REQUEST_TIMEOUT,
        )
        .await
        .map_err(failed)?;
    // Pi can try again after a provider's error and still answer, so the last reply counts.
    let mut error = None;
    loop {
        let event = events.recv().await.ok_or_else(|| PI_FAILED.to_owned())?;
        if event["type"] == "agent_settled" {
            break;
        }
        let message = &event["message"];
        if event["type"] == "message_end" && message["role"] == "assistant" {
            error = (message["stopReason"] == "error")
                .then(|| pi_turn_error(message["errorMessage"].as_str().unwrap_or_default()));
        }
    }
    if let Some(error) = error {
        return Err(error);
    }
    let answer = client
        .request(
            json!({"type": "get_last_assistant_text"}),
            PI_REQUEST_TIMEOUT,
        )
        .await
        .map_err(failed)?;
    match answer["text"].as_str().unwrap_or_default().trim() {
        "" => Err("Pi returned empty output.".to_owned()),
        text => Ok(text.to_owned()),
    }
}

/// `piTurnErrorDetail`: the provider's raw answer can hold credentials, so only a leading HTTP
/// status is told.
fn pi_turn_error(message: &str) -> String {
    let status = message
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .next()
        .filter(|word| {
            word.len() == 3
                && word.starts_with(['4', '5'])
                && word.bytes().all(|byte| byte.is_ascii_digit())
        });
    status.map_or_else(
        || "Pi could not generate text: the model provider reported an error.".to_owned(),
        |status| format!("Pi could not generate text: the model provider returned HTTP {status}."),
    )
}

const ACP_FAILED: &str = "The ACP text generation request failed.";

/// `instance` as the local command that starts the agent (`acp_registry_install::launchable`).
pub(super) async fn acp(
    instance_id: &str,
    instance: &Value,
    selection: &Value,
    prompt: &str,
) -> Result<String, String> {
    let flavor = Flavor::for_instance("acpRegistry", instance_id, instance)
        .map_err(|_| ACP_FAILED.to_owned())?;
    let folder = empty_folder("t3-acp-text-").map_err(|_| ACP_FAILED.to_owned())?;
    let (client, inbound) = AcpClient::spawn_with(&Spawn {
        command: &flavor.command,
        args: &flavor.args,
        cwd: folder.path(),
        env: flavor.env.clone(),
        env_remove: Vec::new(),
        clean_env: false,
        watch: None,
        jsonrpc_member: true,
        log_label: "acp text",
        agent: Some(Agent::named("acp")),
    })
    .await
    .map_err(|_| ACP_FAILED.to_owned())?;
    let session = OpenSession::default();
    let work = async {
        let opened = open_acp(&client, &flavor, selection, folder.path(), &session);
        opened.await?;
        let session = super::lock(&session).as_ref().map(|(id, _)| id.clone());
        let ask = json!({"sessionId": session, "prompt": [{"type": "text", "text": prompt}]});
        client.request_in_order("session/prompt", ask).await
    };
    let answered = tokio::time::timeout(TIMEOUT, async {
        // The agent's updates are read while it opens the session as well: it may ask meanwhile.
        let (reply, sent) = tokio::join!(read_acp(&client, inbound), async {
            let sent = work.await;
            if sent.is_err() {
                delete_session(&client, &session).await;
                client.kill().await;
            }
            sent
        });
        sent.and(reply)
    })
    .await;
    delete_session(&client, &session).await;
    client.kill().await;
    match answered {
        Err(_) => Err("The ACP agent did not answer in time.".to_owned()),
        Ok(Err(_)) => Err(ACP_FAILED.to_owned()),
        Ok(Ok(text)) if text.trim().is_empty() => Err("The ACP agent returned no text.".to_owned()),
        Ok(Ok(text)) => Ok(text.trim().to_owned()),
    }
}

/// The id of the opened session and whether the agent can delete it.
type OpenSession = std::sync::Mutex<Option<(String, bool)>>;

async fn delete_session(client: &AcpClient, session: &OpenSession) {
    let opened = super::lock(session).take();
    if let Some((id, true)) = opened {
        let delete = client.request("session/delete", json!({"sessionId": id}));
        let _ = tokio::time::timeout(DELETE_TIMEOUT, delete).await;
    }
}

/// Opens the session on the picked model.
async fn open_acp(
    client: &AcpClient,
    flavor: &Flavor,
    selection: &Value,
    cwd: &Path,
    session: &OpenSession,
) -> Result<(), AcpError> {
    let initialized = client
        .request(
            "initialize",
            super::acp_registry_manage::initialize_params(),
        )
        .await?;
    let setup = client
        .request("session/new", json!({"cwd": cwd, "mcpServers": []}))
        .await?;
    let id = str_field(&setup, "sessionId")
        .unwrap_or_default()
        .to_owned();
    let deletes = &initialized["agentCapabilities"]["sessionCapabilities"]["delete"];
    *super::lock(session) = Some((id.clone(), !deletes.is_null()));
    let model = str_field(selection, "model").unwrap_or_default();
    if model.is_empty() || model == "default" {
        return Ok(());
    }
    let configurer = acp_flavor::Configurer {
        client,
        session_id: &id,
        state: &client.config,
        cwd: "",
    };
    // An agent that no longer offers the model answers with its own.
    configurer
        .apply_catalog_model(flavor, model)
        .await
        .map(drop)
}

/// The agent's reply once it answered the prompt. ACP replaces a message by its id, so each
/// message keeps its own text.
async fn read_acp(
    client: &AcpClient,
    mut inbound: UnboundedReceiver<Inbound>,
) -> Result<String, AcpError> {
    let mut messages: Vec<(String, String)> = Vec::new();
    loop {
        match inbound.recv().await {
            None | Some(Inbound::Exited) => return Err(AcpError::Closed),
            Some(Inbound::Response { result, .. }) => {
                result?;
                return Ok(messages.into_iter().map(|(_, text)| text).collect());
            }
            Some(Inbound::CaughtUp(reached)) => {
                let _ = reached.send(());
            }
            Some(Inbound::Request { id, method, .. }) => {
                // A hidden session never acts on anything.
                match method.as_str() {
                    "session/request_permission" => {
                        let refusal = json!({"outcome": {"outcome": "cancelled"}});
                        client.respond(id, refusal).await?;
                    }
                    "elicitation/create" => {
                        client.respond(id, json!({"action": "decline"})).await?;
                    }
                    _ => client.respond_error(id, -32601, "Method not found").await?,
                }
            }
            Some(Inbound::Notification { method, params }) => {
                let update = &params["update"];
                let kind = update["sessionUpdate"].as_str().unwrap_or_default();
                let whole = kind == "agent_message" && update.get("content").is_some();
                if method != "session/update"
                    || !(whole
                        || kind == "agent_message_chunk" && update["content"]["type"] == "text")
                {
                    continue;
                }
                let id = update["messageId"].as_str().unwrap_or_default();
                let at = messages.iter().position(|(known, _)| known == id);
                let at = at.unwrap_or_else(|| {
                    messages.push((id.to_owned(), String::new()));
                    messages.len() - 1
                });
                let text = &mut messages[at].1;
                if whole {
                    let blocks = update["content"].as_array().into_iter().flatten();
                    *text = blocks
                        .filter(|block| block["type"] == "text")
                        .filter_map(|block| block["text"].as_str())
                        .collect();
                } else {
                    text.push_str(update["content"]["text"].as_str().unwrap_or_default());
                }
            }
        }
    }
}

const MUSE_FAILED: &str =
    "Muse Code text generation failed. Check Muse login and availability on this T3 server host.";

/// `models` are the instance's models as last checked.
pub(super) async fn muse(
    instance: &Value,
    models: &[Value],
    selection: &Value,
    request: &TextRequest,
) -> Result<String, String> {
    if instance["enabled"] == false {
        return Err("Muse Code is disabled.".to_owned());
    }
    let picked = str_field(selection, "model").unwrap_or_default().trim();
    let picked = if picked.is_empty() {
        super::muse::DEFAULT_MODEL
    } else {
        picked
    };
    let model = super::muse::resolve_model(picked, models);
    let effort = super::muse::effort_for(
        model.as_deref().unwrap_or_default(),
        models,
        Some(option(selection, "reasoningEffort").unwrap_or("low")),
    );
    let schema: Value = serde_json::from_str(&request.schema).unwrap_or_default();
    let prompt = format!(
        "{}\n\nReturn only a JSON object matching this schema, with no markdown fences. Do not use tools or ask questions.\n{schema}",
        request.prompt
    );
    let failed = |_| MUSE_FAILED.to_owned();
    let folder = empty_folder("t3code-muse-text-").map_err(|_| MUSE_FAILED.to_owned())?;
    let work = async {
        // Muse derives a turn's events from its session log, so this host keeps one.
        let args = ["serve", "--disable-shell", "--disable-write"].map(str::to_owned);
        let mut host = muse_rpc::MuseHost::start(
            &muse_rpc::binary(&instance["config"]),
            &args,
            folder.path(),
            &muse_rpc::environment(instance),
            true,
            None,
        )
        .await
        .map_err(failed)?;
        let reply = ask_muse(&mut host, folder.path(), model.as_deref(), effort, &prompt).await;
        host.close().await;
        reply
    };
    tokio::time::timeout(TIMEOUT, work)
        .await
        .unwrap_or_else(|_| Err("Muse request timed out.".to_owned()))
}

async fn ask_muse(
    host: &mut muse_rpc::MuseHost,
    folder: &Path,
    model: Option<&str>,
    effort: Option<String>,
    prompt: &str,
) -> Result<String, String> {
    let client = host.client.clone();
    let failed = |_| MUSE_FAILED.to_owned();
    let command = |method: &'static str, id: Option<&str>, body: Value, command: &str| {
        let params = muse_rpc::params(id, body, Some(command));
        let client = client.clone();
        async move { client.request_in_order(method, params).await }
    };
    let mut start = json!({"workspaceRoot": folder, "providerId": "meta"});
    if let Some(model) = model {
        start["modelId"] = json!(model);
    }
    start["approvalMode"] = json!("denyUnmatched");
    let opened = client
        .request(
            "session/start",
            muse_rpc::params(None, start, Some(&muse_rpc::mint())),
        )
        .await
        .map_err(failed)?;
    let session =
        str_field(&opened["session"], "sessionId").ok_or_else(|| MUSE_FAILED.to_owned())?;
    let turn_id = muse_rpc::mint();
    let mut turn = json!({"input": [{"type": "text", "text": prompt}]});
    if let Some(effort) = effort {
        turn["reasoningEffort"] = json!(effort);
    }
    let sent = command("turn/start", Some(session), turn, &turn_id).await;
    let sent = sent.map_err(failed)?;
    let mut items: Vec<Value> = Vec::new();
    loop {
        match host.inbound.recv().await {
            None | Some(Inbound::Exited) => return Err(MUSE_FAILED.to_owned()),
            Some(Inbound::Response { id, result }) if id == sent => {
                result.map_err(failed)?;
            }
            Some(Inbound::Response { .. }) => {}
            Some(Inbound::CaughtUp(reached)) => {
                let _ = reached.send(());
            }
            Some(Inbound::Request { id, .. }) => {
                let refusal = "T3 Code text generation cannot approve interactive requests.";
                let _ = client.respond_error(id, -32603, refusal).await;
                return Err(MUSE_FAILED.to_owned());
            }
            Some(Inbound::Notification { method, params }) => match method.as_str() {
                "view/gap" => return Err(MUSE_FAILED.to_owned()),
                _ if params["sessionId"] != session => {}
                "item/completed" | "item/updated" => {
                    let item = &params["item"];
                    if item["turnId"] != turn_id.as_str() || item["kind"] != "agentMessage" {
                        continue;
                    }
                    let known = items.iter_mut().find(|k| k["itemId"] == item["itemId"]);
                    match known {
                        Some(known) => {
                            if item["revision"].as_i64() > known["revision"].as_i64() {
                                *known = item.clone();
                            }
                        }
                        None => items.push(item.clone()),
                    }
                }
                "turn/completed" if params["turnId"] == turn_id.as_str() => {
                    if params["terminal"] != "completed" {
                        return Err(muse_failure(&params));
                    }
                    let answer = items.iter().rfind(|item| item["retracted"] != true);
                    let Some(answer) = answer else {
                        return Ok(String::new());
                    };
                    if answer["truncated"] == true {
                        return Err(MUSE_FAILED.to_owned());
                    }
                    return Ok(answer["text"].as_str().unwrap_or_default().to_owned());
                }
                "approval/requested" => {
                    let deny = params["availableChoices"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|choice| choice["decision"] == "denied");
                    if let Some(deny) = deny {
                        let answer = json!({"approvalId": params["approvalId"],
                            "requirementId": params["currentRequirementId"],
                            "choiceId": deny["choiceId"]});
                        let id = muse_rpc::mint();
                        let _ = command("approval/decide", Some(session), answer, &id).await;
                    }
                    return Err(MUSE_FAILED.to_owned());
                }
                "userInput/requested" => {
                    let answer = json!({"userInputId": params["userInputId"],
                        "reason": "T3 Code text generation cannot request user input."});
                    let id = muse_rpc::mint();
                    let _ = command("userInput/cancel", Some(session), answer, &id).await;
                    return Err(MUSE_FAILED.to_owned());
                }
                _ => {}
            },
        }
    }
}

/// `museFailureDetail`. Muse sends `quota` only when it is used up, still as a `modelError`.
fn muse_failure(completed: &Value) -> String {
    let error = &completed["error"];
    let message = error["message"]
        .as_str()
        .or(completed["reason"].as_str())
        .unwrap_or_default();
    if error.get("quota").is_some() || super::muse_adapter::is_usage_limit_failure(message) {
        return "Muse Code usage limit reached. Try again after it resets.".to_owned();
    }
    match error["kind"].as_str() {
        Some("authRequired") => {
            "Muse Code is not signed in. Run `muse login` on this T3 server host."
        }
        Some("modelError") => {
            "Muse Code's model request failed. Try again or choose another Muse model."
        }
        _ => MUSE_FAILED,
    }
    .to_owned()
}

const CURSOR_CANCEL_TIMEOUT: Duration = Duration::from_secs(3);

fn cursor_failure(failure: &WorkerFailure) -> String {
    match failure.method.as_str() {
        "textGenerate.load" => "Cursor SDK could not be loaded.",
        "textGenerate.store" => "Cursor SDK agent store could not be opened.",
        "textGenerate.create" => "Cursor SDK agent could not be created.",
        "textGenerate.dispose" => "Cursor SDK agent could not be disposed.",
        "textGenerate.send" => "Cursor SDK request could not be sent.",
        "textGenerate.cancel" => "Cursor SDK run could not be cancelled.",
        "textGenerate.wait" => "Cursor SDK run failed.",
        _ => "Cursor SDK text generation failed.",
    }
    .to_owned()
}

/// The decoded reply: unlike the others, Grok Build is asked again when it does not fit.
pub(super) async fn cursor(
    providers: &Providers,
    instance_id: &str,
    instance: &Value,
    selection: &Value,
    request: &TextRequest,
) -> Result<Value, String> {
    if instance["enabled"] == false {
        return Err("Grok Build is disabled in T3 Code settings.".to_owned());
    }
    let config = &providers.engine().config;
    let key = cursor_auth::api_key(&config.secrets_dir(), instance_id, instance)
        .filter(|key| !key.is_empty())
        .ok_or("Cursor SDK text generation failed.")?;
    // The SDK takes this file's extra writable folders whatever T3 asks for.
    let sandbox = std::env::home_dir().map(|home| home.join(".cursor/sandbox.json"));
    if sandbox.is_some_and(|path| path.exists()) {
        return Err("Grok Build text generation cannot enforce workspace isolation with a custom ~/.cursor/sandbox.json. Use another text-generation provider.".to_owned());
    }
    let folder =
        |prefix| empty_folder(prefix).map_err(|_| "Cursor SDK text generation failed.".to_owned());
    let cwd = folder("t3-cursor-text-")?;
    let state_root = folder("t3-cursor-text-state-")?;
    let snapshot = status::cached_snapshot(&config.caches_dir(), instance_id);
    let models = snapshot.as_ref().and_then(|s| s["models"].as_array());
    let models = models.map(Vec::as_slice).unwrap_or_default();
    let frame = json!({
        "type": "textGenerate",
        "prompt": request.prompt,
        "apiKey": key,
        "model": cursor::sdk_model_selection(selection, models, &cursor::instance_sdk_models(instance_id)),
        "cwd": cwd.path(),
        "stateRoot": state_root.path(),
    });
    let ask = async {
        let mut last = Err(String::new());
        for _ in 0..2 {
            let text = ask_cursor(&providers.cursor.pool, frame.clone()).await?;
            last = decode_reply(request, "Cursor SDK", &text).map_err(|error| error.detail);
            if last.is_ok() {
                break;
            }
        }
        last
    };
    tokio::time::timeout(TIMEOUT, ask)
        .await
        .unwrap_or_else(|_| Err("Cursor SDK request timed out.".to_owned()))
}

/// A generation still running in the worker. Dropped by a caller that no longer waits, it is
/// cancelled before the worker is let go.
struct Generation(Option<(Arc<WorkerPool>, Arc<Worker>, u64)>);

impl Drop for Generation {
    fn drop(&mut self) {
        if let Some((pool, worker, id)) = self.0.take() {
            tokio::spawn(async move {
                let cancel = json!({"type": "cancelTextGenerate", "textGenerateId": id});
                let cancel = worker.request(cancel, "textGenerate");
                let _ = tokio::time::timeout(CURSOR_CANCEL_TIMEOUT, cancel).await;
                pool.release(&worker).await;
            });
        }
    }
}

async fn ask_cursor(pool: &Arc<WorkerPool>, mut frame: Value) -> Result<String, String> {
    let worker = pool
        .acquire()
        .await
        .map_err(|error| cursor_failure(&error))?;
    let id = worker.next_id();
    frame["id"] = json!(id);
    let mut running = Generation(Some((pool.clone(), worker.clone(), id)));
    let answer = worker.request_with_id(id, frame, "textGenerate").await;
    running.0 = None;
    pool.release(&worker).await;
    let result = answer.map_err(|error| cursor_failure(&error))?;
    let text = result["result"].as_str().unwrap_or_default().trim();
    match result["status"].as_str() {
        Some("cancelled") => Err("Cursor SDK request was cancelled.".to_owned()),
        Some("error") if super::cursor_worker::error_is_usage_limit(&result["error"]) => Err("Grok Build usage limit reached. Try again later or choose another text-generation provider.".to_owned()),
        Some("error") => Err("Cursor SDK request finished with an error.".to_owned()),
        _ if text.is_empty() => Err("Cursor SDK returned empty output.".to_owned()),
        _ => Ok(text.to_owned()),
    }
}
