//! ACP Registry sign-in (`packages/provider-acp-registry/src/server/auth.ts`): the methods the
//! agent advertises in `initialize`, its `authenticate` (with URL elicitations shown as browser
//! steps), terminal methods run in a PTY, then a test session to confirm it worked.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use unicode_segmentation::UnicodeSegmentation;

use super::acp::{AcpClient, AcpError, Inbound, Spawn};
use super::acp_flavor::Flavor;
use super::auth_flow::{FlowCtx, SetupError, acp_request_cause};
use super::lock;
use super::status::Status;
use crate::agent_scope;
use crate::config::ServerConfig;
use crate::orchestration::str_field;

const MAX_ERROR_MESSAGE_LENGTH: usize = 500;
const MAX_LOGIN_OUTPUT_LINES: usize = 5;

/// `appendDetail`: the agent's reason after T3's sentence, at most 500 graphemes.
fn append_detail(detail: &str, reason: &str) -> String {
    let mut message = reason.trim().to_owned();
    if message.encode_utf16().count() > MAX_ERROR_MESSAGE_LENGTH {
        let mut kept = String::new();
        for grapheme in message.graphemes(true) {
            if kept.encode_utf16().count() + grapheme.encode_utf16().count()
                > MAX_ERROR_MESSAGE_LENGTH
            {
                break;
            }
            kept.push_str(grapheme);
        }
        message = format!("{}…", kept.trim_end());
    }
    if message.is_empty() {
        return detail.to_owned();
    }
    let trimmed = detail.trim_end();
    if trimmed.ends_with('.') {
        format!("{trimmed} {message}")
    } else {
        format!("{trimmed}. {message}")
    }
}

/// `failure` with `formatFailureDetail`: an agent error adds its message and becomes the cause.
fn failure(operation: &str, detail: &str, cause: Option<&AcpError>) -> SetupError {
    match cause {
        Some(AcpError::Rpc {
            code,
            message,
            data,
        }) => SetupError::new(operation, append_detail(detail, message))
            .with_cause(acp_request_cause(*code, message, data)),
        _ => SetupError::new(operation, detail),
    }
}

/// `describeFailure`: the reason an ACP SDK puts in `data` (a string or `details`).
pub(crate) fn describe_failure(error: &SetupError) -> String {
    let data = error
        .cause
        .as_ref()
        .filter(|cause| cause["name"] == "AcpRequestError")
        .map(|cause| cause["cause"]["data"].clone())
        .unwrap_or(Value::Null);
    let details = match &data {
        Value::String(text) => text.clone(),
        _ => data["details"].as_str().unwrap_or_default().to_owned(),
    };
    if error.detail.contains(details.trim()) {
        error.detail.clone()
    } else {
        append_detail(&error.detail, &details)
    }
}

/// `lastPrintedLines`: what a failed login command last showed.
fn last_printed_lines(output: &str) -> String {
    let stripped = strip_vt(output);
    let lines: Vec<String> = stripped
        .split('\n')
        .map(|line| {
            let line = line.trim_end();
            line[line.rfind('\r').map_or(0, |at| at + 1)..]
                .trim()
                .to_owned()
        })
        .filter(|line| !line.is_empty())
        .collect();
    let joined = lines[lines.len().saturating_sub(MAX_LOGIN_OUTPUT_LINES)..].join(" ");
    let units: Vec<u16> = joined.encode_utf16().collect();
    if units.len() <= MAX_ERROR_MESSAGE_LENGTH {
        return joined;
    }
    let mut tail = &units[units.len() - (MAX_ERROR_MESSAGE_LENGTH - 1)..];
    if tail
        .first()
        .is_some_and(|unit| (0xdc00..=0xdfff).contains(unit))
    {
        tail = &tail[1..];
    }
    format!("…{}", String::from_utf16_lossy(tail).trim_start())
}

/// `stripVTControlCharacters`.
fn strip_vt(text: &str) -> String {
    let re = regex::Regex::new(
        r"[\x1b\x{9b}][\[\]()#;?]*(?:(?:(?:(?:;[-a-zA-Z\d/#&.:=?%@~_]+)*|[a-zA-Z\d]+(?:;[-a-zA-Z\d/#&.:=?%@~_]*)*)?\x07)|(?:(?:\d{1,4}(?:;\d{0,4})*)?[\dA-PR-TZcf-ntqry=><~]))",
    )
    .expect("valid pattern");
    re.replace_all(text, "").into_owned()
}

/// `normalizeAcpRegistryWebUrl`.
fn web_url(text: &str) -> Option<String> {
    if text.len() > 2_048 {
        return None;
    }
    let url = url::Url::parse(text).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| url.to_string())
}

pub(crate) struct RegistryAuth {
    instance_id: String,
    instance: Value,
    config: ServerConfig,
    status: Arc<Status>,
}

struct Agent {
    client: Arc<AcpClient>,
    inbound: mpsc::UnboundedReceiver<Inbound>,
}

impl RegistryAuth {
    pub fn new(
        instance_id: &str,
        instance: &Value,
        config: ServerConfig,
        status: Arc<Status>,
    ) -> Self {
        Self {
            instance_id: instance_id.to_owned(),
            instance: instance.clone(),
            config,
            status,
        }
    }

    /// ACP omits credential scope; an agent's instances share credentials in this environment.
    pub fn credential_key(&self) -> String {
        let config = &self.instance["config"];
        if config["source"] == "local" || config["agentId"].is_null() {
            format!("acp:local:{}", self.instance_id)
        } else {
            format!("acp:{}", config["agentId"].as_str().unwrap_or_default())
        }
    }

    pub fn default_method(&self) -> Option<String> {
        str_field(&self.instance["config"], "authMethodId")
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
    }

    async fn flavor(&self, operation: &str) -> Result<Flavor, SetupError> {
        let unprepared = || SetupError::new(operation, "Could not prepare the selected ACP agent.");
        let instance = super::acp_registry_install::launchable(
            &self.config.base_dir,
            &self.config.caches_dir(),
            &self.instance,
        )
        .await
        .map_err(|_| unprepared())?;
        Flavor::for_instance("acpRegistry", &self.instance_id, &instance).map_err(|_| unprepared())
    }

    async fn spawn(&self, flavor: &Flavor, operation: &str) -> Result<Agent, SetupError> {
        let (client, inbound) = AcpClient::spawn_with(&Spawn {
            command: &flavor.command,
            args: &flavor.args,
            cwd: &self.config.cwd,
            env: flavor.env.clone(),
            env_remove: Vec::new(),
            clean_env: false,
            watch: None,
            jsonrpc_member: true,
            log_label: "acp provider auth",
            agent: Some(agent_scope::Agent::named("acp")),
        })
        .await
        .map_err(|error| {
            failure(
                operation,
                "Could not start the selected ACP agent.",
                Some(&error),
            )
        })?;
        Ok(Agent { client, inbound })
    }

    async fn initialize(&self, agent: &Agent) -> Result<Value, AcpError> {
        self.initialize_on(&agent.client).await
    }

    async fn on_changed(&self, authenticated: bool) {
        let caches = self.config.caches_dir();
        super::acp_sign_in::Confirmed::of(&caches, &self.instance_id, &self.instance)
            .set(authenticated);
        if !authenticated {
            super::status_acp::forget_learned(&caches, &self.instance_id);
        }
        self.status.forget_test(&self.instance_id);
        self.status.refresh_only(Some(&self.instance_id)).await;
    }

    /// `discoverMethods`.
    pub async fn methods(&self) -> Result<Vec<Value>, SetupError> {
        let discover = async {
            let flavor = self.flavor("methods").await?;
            let agent = self.spawn(&flavor, "methods").await?;
            let initialized = self.initialize(&agent).await;
            agent.client.shutdown(Duration::from_secs(3)).await;
            let initialized = initialized.map_err(|error| {
                failure(
                    "methods",
                    "Could not discover this agent's sign-in methods.",
                    Some(&error),
                )
            })?;
            Ok(advertised(&initialized))
        };
        match tokio::time::timeout(Duration::from_secs(30), discover).await {
            Ok(result) => result,
            Err(_) => Err(SetupError::new(
                "methods",
                "The ACP agent did not advertise sign-in methods in time.",
            )),
        }
    }

    pub async fn authenticate(&self, method_id: &str, ctx: FlowCtx) -> Result<(), SetupError> {
        if self.instance["enabled"] == false || self.instance["config"]["enabled"] == false {
            return Err(SetupError::new(
                "start",
                "Enable this provider before signing in.",
            ));
        }
        let flavor = self.flavor("start").await?;
        let agent = self.spawn(&flavor, "start").await?;
        let closing = agent.client.clone();
        ctx.add_finalizer(async move { closing.shutdown(Duration::from_secs(3)).await });
        let Agent { client, inbound } = agent;
        let requests = tokio::spawn(answer_requests(client.clone(), inbound, ctx.clone()));
        let _requests = AbortOnDrop(requests);
        let initialized = self.initialize_on(&client).await.map_err(|error| {
            failure(
                "start",
                "Could not initialize the selected ACP agent.",
                Some(&error),
            )
        })?;
        let method = initialized["authMethods"]
            .as_array()
            .and_then(|methods| methods.iter().find(|m| m["id"] == method_id))
            .cloned();
        let Some(method) = method else {
            return Err(SetupError::new(
                "start",
                "The agent no longer advertises this sign-in method.",
            ));
        };
        if method["type"] == "terminal" {
            client.shutdown(Duration::from_secs(3)).await;
            self.run_terminal(&flavor, &method, &ctx).await?;
            // Terminal login is a separate invocation: a new agent reads what it saved.
            let verified = self.spawn(&flavor, "start").await?;
            let closing = verified.client.clone();
            ctx.add_finalizer(async move { closing.shutdown(Duration::from_secs(3)).await });
            ctx.verifying();
            self.start_session(&verified.client, true)
                .await
                .map_err(|error| {
                    failure(
                        "verify",
                        "The provider could not create a session after terminal sign-in.",
                        Some(&error),
                    )
                })?;
        } else {
            // A key the agent reads from its variables is set in the provider settings.
            if method["type"] != "env_var" || initialized["protocolVersion"] != 2 {
                client
                    .request("authenticate", json!({"methodId": method_id}))
                    .await
                    .map_err(|error| {
                        failure(
                            "start",
                            "The ACP agent could not complete sign-in.",
                            Some(&error),
                        )
                    })?;
            }
            ctx.verifying();
            self.start_session(&client, false).await.map_err(|error| {
                failure(
                    "verify",
                    "The provider could not create a session after sign-in.",
                    Some(&error),
                )
            })?;
        }
        self.on_changed(true).await;
        Ok(())
    }

    async fn initialize_on(&self, client: &AcpClient) -> Result<Value, AcpError> {
        let params = super::acp_flavor::initialize_params(
            json!({
                "fs": {"readTextFile": false, "writeTextFile": false},
                "terminal": false,
                "session": {"notices": {}, "compaction": {}},
                "auth": {"terminal": true},
                "elicitation": {"url": {}},
            }),
            json!({"name": "t3-code-provider-auth", "version": "0.0.0"}),
        );
        client.request("initialize", params).await
    }

    /// `runtime.start()`: a test session (on a fresh agent, after its `initialize`).
    async fn start_session(&self, client: &AcpClient, fresh: bool) -> Result<(), AcpError> {
        if fresh {
            self.initialize_on(client).await?;
        }
        client
            .request(
                "session/new",
                json!({"cwd": self.config.cwd.display().to_string(), "mcpServers": []}),
            )
            .await
            .map(|_| ())
    }

    async fn run_terminal(
        &self,
        flavor: &Flavor,
        method: &Value,
        ctx: &FlowCtx,
    ) -> Result<(), SetupError> {
        use portable_pty::{CommandBuilder, PtySize, native_pty_system};
        let open_failed =
            || SetupError::new("start", "Could not open the provider sign-in terminal.");
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|_| open_failed())?;
        let mut command = CommandBuilder::new(&flavor.command);
        command.args(&flavor.args);
        if let Some(args) = method["args"].as_array() {
            command.args(args.iter().filter_map(Value::as_str));
        }
        command.cwd(&self.config.cwd);
        for (name, value) in &flavor.env {
            command.env(name, value);
        }
        match &method["env"] {
            Value::Object(map) => {
                for (name, value) in map {
                    if let Some(value) = value.as_str() {
                        command.env(name, value);
                    }
                }
            }
            Value::Array(entries) => {
                for entry in entries {
                    if let (Some(name), Some(value)) =
                        (entry["name"].as_str(), entry["value"].as_str())
                    {
                        command.env(name, value);
                    }
                }
            }
            _ => {}
        }
        let mut child = pair
            .slave
            .spawn_command(command)
            .map_err(|_| open_failed())?;
        drop(pair.slave);
        let mut killer = child.clone_killer();
        let mut reader = pair.master.try_clone_reader().map_err(|_| open_failed())?;
        let writer = Arc::new(Mutex::new(
            pair.master.take_writer().map_err(|_| open_failed())?,
        ));
        let master = Arc::new(Mutex::new(pair.master));
        let (output_tx, mut output_rx) = mpsc::unbounded_channel::<String>();
        std::thread::spawn(move || {
            let mut buffer = [0u8; 8192];
            let mut pending = Vec::new();
            while let Ok(read) = reader.read(&mut buffer) {
                if read == 0 {
                    break;
                }
                pending.extend_from_slice(&buffer[..read]);
                let valid = match std::str::from_utf8(&pending) {
                    Ok(text) => text.len(),
                    Err(error) if error.error_len().is_none() => error.valid_up_to(),
                    Err(_) => pending.len(),
                };
                let text = String::from_utf8_lossy(&pending[..valid]).into_owned();
                pending.drain(..valid);
                if !text.is_empty() && output_tx.send(text).is_err() {
                    break;
                }
            }
        });
        let (exit_tx, exit_rx) = oneshot::channel::<u32>();
        std::thread::spawn(move || {
            let code = child.wait().map(|status| status.exit_code()).unwrap_or(1);
            let _ = exit_tx.send(code);
        });
        let respond_writer = writer.clone();
        let respond_master = master.clone();
        let respond: super::auth_flow::Respond = Arc::new(move |response: &Value| {
            if response["type"] != "terminal" {
                return Ok(());
            }
            let gone = || {
                SetupError::new(
                    "respond",
                    "The provider sign-in terminal is no longer available.",
                )
            };
            if let (Some(cols), Some(rows)) = (
                response["size"]["cols"].as_u64(),
                response["size"]["rows"].as_u64(),
            ) {
                lock(&respond_master)
                    .resize(PtySize {
                        rows: rows as u16,
                        cols: cols as u16,
                        pixel_width: 0,
                        pixel_height: 0,
                    })
                    .map_err(|_| gone())?;
            }
            let data = response["data"].as_str().unwrap_or_default();
            if !data.is_empty() {
                let bytes: Vec<u8> = if response["binary"] == true {
                    data.chars().map(|c| c as u32 as u8).collect()
                } else {
                    data.as_bytes().to_vec()
                };
                lock(&respond_writer)
                    .write_all(&bytes)
                    .map_err(|_| gone())?;
            }
            Ok(())
        });
        let mut transcript: Vec<u16> = Vec::new();
        let mut offset: usize = 0;
        let mut printed = String::new();
        let update = |transcript: &[u16], offset: usize| {
            ctx.set_interaction(
                json!({"type": "terminal", "id": "terminal",
                    "output": String::from_utf16_lossy(transcript), "outputOffset": offset}),
                Some(respond.clone()),
                None,
            );
        };
        update(&transcript, offset);
        let mut exit_rx = exit_rx;
        let mut reading = true;
        let remember = |printed: &mut String, data: &str| {
            printed.push_str(data);
            let units: Vec<u16> = printed.encode_utf16().collect();
            if units.len() > 4_096 {
                *printed = String::from_utf16_lossy(&units[units.len() - 4_096..]);
            }
        };
        let code = loop {
            tokio::select! {
                data = output_rx.recv(), if reading => match data {
                    Some(data) => {
                        remember(&mut printed, &data);
                        let units: Vec<u16> = data.encode_utf16().collect();
                        let chunk = &units[units.len().saturating_sub(16_384)..];
                        offset += chunk.len();
                        transcript.extend_from_slice(chunk);
                        if transcript.len() > 16_384 {
                            transcript.drain(..transcript.len() - 16_384);
                        }
                        update(&transcript, offset);
                    }
                    None => reading = false,
                },
                code = &mut exit_rx => break code.unwrap_or(1),
            }
        };
        while let Ok(data) = output_rx.try_recv() {
            remember(&mut printed, &data);
        }
        let _ = killer.kill();
        if code != 0 {
            return Err(SetupError::new(
                "start",
                append_detail(
                    "The provider login command did not finish successfully.",
                    &last_printed_lines(&printed),
                ),
            ));
        }
        Ok(())
    }

    pub async fn logout(&self) -> Result<(), SetupError> {
        let run = async {
            let flavor = self.flavor("start").await?;
            let agent = self.spawn(&flavor, "start").await?;
            const REFUSED: &str =
                "This ACP agent could not sign out. It may not advertise logout support.";
            const UNADVERTISED: &str = "ACP agent does not advertise logout support";
            let result = async {
                let answer = self.initialize(&agent).await?;
                if answer["agentCapabilities"]["auth"]["logout"].is_null() {
                    return Ok(false);
                }
                let logout = agent.client.request("auth/logout", json!({}));
                logout.await.map(|_| true)
            }
            .await;
            agent.client.shutdown(Duration::from_secs(3)).await;
            let asked = result.map_err(|error| failure("logout", REFUSED, Some(&error)))?;
            if !asked {
                let detail = append_detail(REFUSED, UNADVERTISED);
                return Err(SetupError::new("logout", detail)
                    .with_cause(json!({"name": "AcpRequestError", "message": UNADVERTISED})));
            }
            Ok::<_, SetupError>(())
        };
        match tokio::time::timeout(Duration::from_secs(60), run).await {
            Ok(result) => result?,
            Err(_) => {
                return Err(SetupError::new(
                    "logout",
                    "The ACP agent did not finish signing out in time.",
                ));
            }
        }
        self.on_changed(false).await;
        Ok(())
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The agent's own requests during sign-in: URL elicitations become browser steps the client
/// accepts or declines; anything else is declined.
async fn answer_requests(
    client: Arc<AcpClient>,
    mut inbound: mpsc::UnboundedReceiver<Inbound>,
    ctx: FlowCtx,
) {
    while let Some(message) = inbound.recv().await {
        let Inbound::Request { id, method, params } = message else {
            continue;
        };
        if method != "elicitation/create" {
            let _ = client
                .respond_error(id, -32601, &format!("Method not found: {method}"))
                .await;
            continue;
        }
        let url = params["url"].as_str().and_then(web_url);
        let elicitation = params["elicitationId"].as_str().map(str::trim);
        let (Some(url), Some(elicitation), true) = (
            url,
            elicitation.filter(|id| !id.is_empty() && id.chars().count() <= 128),
            params["mode"] == "url",
        ) else {
            let _ = client.respond(id, json!({"action": "decline"})).await;
            continue;
        };
        let (tx, rx) = oneshot::channel::<bool>();
        let tx = Mutex::new(Some(tx));
        ctx.set_interaction(
            json!({"type": "browser", "id": elicitation, "url": url, "requiresConsent": true}),
            Some(Arc::new(move |response: &Value| {
                if response["type"] == "browser"
                    && let Some(tx) = lock(&tx).take()
                {
                    let _ = tx.send(response["action"] == "accept");
                }
                Ok(())
            })),
            None,
        );
        let accepted = rx.await.unwrap_or(false);
        let action = if accepted { "accept" } else { "decline" };
        let _ = client.respond(id, json!({"action": action})).await;
    }
}

/// `normalizeAcpRegistryAuthMethods` as sign-in methods (terminal ones need a PTY, which this
/// server has).
fn advertised(initialized: &Value) -> Vec<Value> {
    let mut methods = Vec::new();
    for method in initialized["authMethods"].as_array().into_iter().flatten() {
        // `boundedOpaqueValue` and `boundedText` (lengths in UTF-16 units).
        let Some(id) = method["id"]
            .as_str()
            .filter(|id| !id.is_empty() && *id == id.trim() && id.encode_utf16().count() <= 128)
        else {
            continue;
        };
        let bounded = |text: &str, max: usize| {
            let units: Vec<u16> = text.trim().encode_utf16().take(max).collect();
            String::from_utf16_lossy(&units)
        };
        let name = method["name"]
            .as_str()
            .map(|name| bounded(name, 160))
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| id.to_owned());
        let description = method["description"]
            .as_str()
            .map(|text| bounded(text, 1_024))
            .filter(|text| !text.is_empty());
        let kind = match method["type"].as_str() {
            Some("terminal") => "terminal",
            Some("env_var") if initialized["protocolVersion"] == 2 => "credentials",
            _ => "agent",
        };
        methods.push(json!({"id": id, "name": name, "description": description, "type": kind}));
        if methods.len() == 32 {
            break;
        }
    }
    methods
}
