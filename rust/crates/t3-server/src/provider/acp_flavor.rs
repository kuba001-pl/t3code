//! What differs between the ACP agents T3 runs (`AcpAdapterV2Flavor` in
//! `packages/provider-acp/src/server/adapter.ts` and the flavors in `packages/provider-{fx,kiro,
//! acp-registry}`): how each launches, what `initialize` and session setup carry, which of T3's
//! MCP transports it takes, and how a thread's model, options and runtime mode reach its session
//! (`configureSession`).

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use super::acp::{AcpClient, AcpError};
use super::instructions::{self, AcpInstructionState};
use crate::mcp::sessions::McpProviderSessionConfig;
use crate::mcp::tools::access::runtime_mode_above;
use crate::orchestration::str_field;

/// `MCP_TOOL_EXPOSURE_HEADER`.
pub const MCP_TOOL_EXPOSURE_HEADER: &str = "t3-tool-exposure";

/// One ACP agent's launch and session setup.
#[derive(Clone, Debug)]
pub struct Flavor {
    pub driver: String,
    /// `runtimeHarness`: how the runtime notes name the harness.
    pub harness: String,
    pub command: String,
    pub args: Vec<String>,
    /// Variables the instance sets for the agent.
    pub env: Vec<(String, String)>,
    /// `clientCapabilitiesMeta`.
    pub client_capabilities_meta: Option<Value>,
    /// The client handles URL elicitations (`onUrlElicitation`).
    pub url_elicitation: bool,
    /// `sessionMeta`: session setup `_meta`.
    pub session_meta: Option<Value>,
    /// `mcpToolExposureMode(deferMcpTools)`.
    pub tool_exposure: Option<&'static str>,
    /// `mcpOverHttp`: T3's endpoint offered as an HTTP MCP server.
    pub mcp_over_http: bool,
    /// The sign-in method picked in the instance's settings (`authMethodId`).
    pub auth_method_id: Option<String>,
    /// Models the user added by id (`customModels`): the agent judges them, not its catalog.
    pub custom_models: Vec<String>,
    /// The ACP Registry id of the agent, or what its local command is known to be.
    pub agent: String,
    pub kind: FlavorKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlavorKind {
    Generic,
    /// Claude's own ACP agent, once it speaks ACP v2.
    Claude,
    Fx,
    Kiro,
    Devin,
    Copilot,
    Antigravity,
}

impl FlavorKind {
    /// The agents Node's registry adapter runs.
    pub fn is_registry(self) -> bool {
        matches!(
            self,
            Self::Generic | Self::Claude | Self::Devin | Self::Copilot
        )
    }
}

const COPILOT: &str = "github-copilot-cli";

/// The file name of an instance's command, in lower case and without its Windows extension.
fn command_name(config: &Value) -> String {
    let command = str_field(config, "commandPath").unwrap_or_default().trim();
    let name = command.rsplit(['/', '\\']).next().unwrap_or_default();
    let name = name.to_ascii_lowercase();
    let stem = name
        .strip_suffix(".exe")
        .or_else(|| name.strip_suffix(".cmd"));
    stem.unwrap_or(&name).to_owned()
}

fn registry_agent(config: &Value) -> String {
    if config["source"] != "local" {
        let id = str_field(config, "agentId").unwrap_or_default();
        return id.trim().to_owned();
    }
    match command_name(config).as_str() {
        "claude-agent-acp" => "claude-acp",
        "agy" | "antigravity" | "agy.bat" | "antigravity.bat" => super::acp_wake::AGY,
        "copilot" => COPILOT,
        "kimi" => "kimi-code",
        "omp" => "omp",
        "opencode" | "opencode-v2" => "opencode",
        "droid" | "factory-droid" => "factory-droid",
        "glm" | "glm-acp-agent" => "glm-acp-agent",
        "vibe" | "vibe-acp" | "mistral-vibe" | "mistral-vibe-acp" => "mistral-vibe",
        _ => "",
    }
    .to_owned()
}

/// `prefersHttpMcpTransport`: Command Code takes T3's MCP endpoint over HTTP.
fn prefers_http_mcp(config: &Value) -> bool {
    let entry_point = |argument: &String| {
        let path = format!("/{}", argument.to_ascii_lowercase().replace('\\', "/"));
        path.contains("/node_modules/command-code/")
            || path.ends_with("/command-code/dist/index.mjs")
            || path.ends_with("/command-code/dist/cli.mjs")
    };
    config["source"] == "local"
        && (matches!(
            command_name(config).as_str(),
            "cmdc" | "command-code" | "commandcode"
        ) || string_list(&config["commandArgs"]).iter().any(entry_point))
}

fn string_list(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|arg| arg.as_str().map(str::to_owned))
        .collect()
}

/// A binary path setting, `default` when blank.
fn binary(config: &Value, default: &str) -> String {
    str_field(config, "binaryPath")
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .unwrap_or(default)
        .to_owned()
}

/// The instance's `environment` variables (`mergeProviderInstanceEnvironment`).
pub(crate) fn instance_env(instance: &Value) -> Vec<(String, String)> {
    let mut env = Vec::new();
    match &instance["environment"] {
        Value::Object(map) => {
            for (name, value) in map {
                if let Some(value) = value.as_str() {
                    env.push((name.clone(), value.to_owned()));
                }
            }
        }
        Value::Array(entries) => {
            for entry in entries {
                if let (Some(name), Some(value)) =
                    (str_field(entry, "name"), str_field(entry, "value"))
                {
                    env.push((name.to_owned(), value.to_owned()));
                }
            }
        }
        _ => {}
    }
    env
}

impl Flavor {
    /// The flavor for a provider instance (`instance` is its `providerInstances` entry).
    pub fn for_instance(driver: &str, instance_id: &str, instance: &Value) -> Result<Self, String> {
        let config = &instance["config"];
        let env = instance_env(instance);
        let base = |harness: &str, command: String, args: Vec<String>| Flavor {
            driver: driver.to_owned(),
            harness: harness.to_owned(),
            command,
            args,
            env: env.clone(),
            client_capabilities_meta: None,
            url_elicitation: false,
            session_meta: None,
            tool_exposure: Some("deferred-proxy"),
            mcp_over_http: false,
            auth_method_id: None,
            custom_models: Vec::new(),
            agent: String::new(),
            kind: FlavorKind::Generic,
        };
        match driver {
            "fx" => Ok(Flavor {
                session_meta: Some(json!({"fx": {"profileMcpServers": true}})),
                kind: FlavorKind::Fx,
                ..base("fx", binary(config, "fx"), vec!["acp".to_owned()])
            }),
            "kiro" => Ok(Flavor {
                client_capabilities_meta: Some(
                    json!({"kiro": {"hooks": {"enabled": true, "v2": true}}}),
                ),
                kind: FlavorKind::Kiro,
                ..base(
                    "Kiro",
                    binary(config, "kiro-cli"),
                    ["acp", "--agent-engine=v3", "--auth-method=cli"]
                        .map(str::to_owned)
                        .to_vec(),
                )
            }),
            // Its own module launches the agent.
            "antigravity" => Ok(Flavor {
                mcp_over_http: true,
                kind: FlavorKind::Antigravity,
                ..base("Antigravity", String::new(), Vec::new())
            }),
            _ => {
                let command = str_field(config, "commandPath").ok_or_else(|| {
                    format!(
                        "Provider instance {instance_id} has no local ACP command; this server runs \
                         ACP agents configured with source \"local\"."
                    )
                })?;
                let agent = registry_agent(config);
                let kind = match agent.as_str() {
                    "devin" => FlavorKind::Devin,
                    COPILOT => FlavorKind::Copilot,
                    "claude-acp" => FlavorKind::Claude,
                    _ => FlavorKind::Generic,
                };
                Ok(Flavor {
                    url_elicitation: true,
                    client_capabilities_meta: match kind {
                        FlavorKind::Devin => Some(super::acp_devin::capabilities_meta()),
                        FlavorKind::Copilot => Some(super::acp_copilot::capabilities_meta()),
                        _ => None,
                    },
                    kind,
                    tool_exposure: match agent.as_str() {
                        // Claude Code searches its tools itself; Copilot follows
                        // `tools/list_changed`.
                        "claude-acp" => None,
                        COPILOT => Some("deferred"),
                        _ => Some("deferred-proxy"),
                    },
                    mcp_over_http: agent == COPILOT || prefers_http_mcp(config),
                    custom_models: super::status_cursor::custom_model_entries(config)
                        .into_iter()
                        .map(|entry| entry.slug)
                        .collect(),
                    agent,
                    auth_method_id: str_field(config, "authMethodId")
                        .map(|id| id.trim().to_owned())
                        .filter(|id| !id.is_empty()),
                    ..base(
                        driver,
                        command.to_owned(),
                        string_list(&config["commandArgs"]),
                    )
                })
            }
        }
    }

    /// The `clientCapabilities` T3 advertises (`makeRuntimeInput` + `initializeClientCapabilities`).
    pub(crate) fn client_capabilities(&self) -> Value {
        let mut elicitation = json!({"form": {}});
        if self.url_elicitation {
            elicitation["url"] = json!({});
        }
        let mut capabilities = json!({
            "fs": {"readTextFile": self.kind == FlavorKind::Antigravity, "writeTextFile": false},
            "terminal": self.kind == FlavorKind::Devin,
            "session": {"notices": {}, "compaction": {}},
            "elicitation": elicitation,
        });
        if let Some(meta) = &self.client_capabilities_meta {
            capabilities["_meta"] = meta.clone();
        }
        capabilities
    }

    /// `initialize` as effect-acp's negotiating client sends it: the ACP v2 fields, with the v1
    /// `clientCapabilities` and `clientInfo` beside them (`toNegotiatingInitializeRequest`).
    pub fn initialize_params(&self) -> Value {
        let client = if self.kind == FlavorKind::Antigravity {
            super::antigravity::client_info()
        } else {
            json!({"name": "t3-code", "version": "0.0.0"})
        };
        initialize_params(self.client_capabilities(), client)
    }

    /// `negotiatedCapabilities` over the flavor's declared capabilities.
    pub fn capabilities(&self, initialize: &Value, setup: &Value) -> Value {
        let mut capabilities = declared(&self.driver);
        if self.kind == FlavorKind::Fx {
            capabilities["turns"]["supportsActiveSteering"] = json!(fx_steers(initialize));
        }
        if self.kind == FlavorKind::Antigravity {
            capabilities["turns"]["supportsActiveSteering"] =
                json!(super::antigravity::steers(initialize));
        }
        if self.agent == COPILOT {
            // Cancelling a Copilot prompt also kills the background agents it started.
            capabilities["turns"]["supportsSteeringByInterruptRestart"] = json!(false);
        }
        capabilities["tools"]["supportsMcpTools"] = json!(true);
        let agent = &initialize["agentCapabilities"];
        let can_load = agent["loadSession"] == true;
        let can_switch = self.kind == FlavorKind::Kiro
            || ConfigState::from_setup(setup).model_option().is_some()
            || !setup["models"].is_null();
        capabilities["sessions"]["supportsModelSwitchInSession"] = json!(can_switch);
        capabilities["threads"]["canReadThreadSnapshot"] = json!(can_load);
        capabilities["checkpointing"]["providerCanReadConversationSnapshot"] = json!(can_load);
        let fork = &agent["sessionCapabilities"]["fork"];
        capabilities["threads"]["canForkThread"] = json!(!fork.is_null());
        capabilities["threads"]["canForkFromTurn"] =
            json!(self.kind == FlavorKind::Kiro && fork["_meta"]["kiro"]["messageId"] == true);
        capabilities
    }

    /// `sessionSetupFields` + `mcpServers` for `session/new`, `session/load` and `session/resume`.
    pub fn session_params(
        &self,
        mut params: Value,
        mcp_servers: Value,
        extra_directories: &[String],
    ) -> Value {
        params["mcpServers"] = mcp_servers;
        if !extra_directories.is_empty() {
            params["additionalDirectories"] = json!(extra_directories);
        }
        if let Some(meta) = &self.session_meta {
            params["_meta"] = meta.clone();
        }
        params
    }
}

/// The capabilities a driver declares before a session negotiates its own.
pub fn declared(driver: &str) -> Value {
    let mut capabilities = super::acp_capabilities();
    if driver == "antigravity" {
        capabilities["sessions"]["supportsModelSwitchInSession"] = json!(true);
        capabilities["sessions"]["supportsRuntimeModeSwitchInSession"] = json!(true);
        capabilities["tools"]["supportsMcpTools"] = json!(true);
        capabilities["tools"]["supportsBackgroundWait"] = json!(true);
        capabilities["subagents"]["supportsSubagents"] = json!(true);
        return capabilities;
    }
    if !matches!(driver, "fx" | "kiro") {
        return capabilities;
    }
    capabilities["sessions"]["supportsModelSwitchInSession"] = json!(true);
    capabilities["tools"]["supportsMcpTools"] = json!(true);
    capabilities["turns"]["activeSteeringAcceptsAttachments"] = json!(false);
    capabilities["subagents"]["supportsSubagents"] = json!(true);
    capabilities["subagents"]["emitsSubagentLifecycle"] = json!(true);
    if driver == "kiro" {
        capabilities["threads"]["canForkThread"] = json!(true);
        capabilities["threads"]["canForkFromTurn"] = json!(true);
        capabilities["turns"]["supportsActiveSteering"] = json!(true);
        capabilities["turns"]["activeSteeringInterruptsTools"] = json!(false);
    } else {
        capabilities["threads"]["canReadThreadSnapshot"] = json!(true);
        capabilities["checkpointing"]["providerCanReadConversationSnapshot"] = json!(true);
    }
    capabilities
}

/// Where a fork leaves the source session (`forkFromTurnMetaFor`).
#[derive(Debug, PartialEq, Eq)]
pub enum ForkPoint {
    /// The session as it stands.
    Head,
    /// After the reply to this prompt, by the agent's own id for it.
    Prompt(String),
    Unreachable,
}

pub(super) fn fork_point(
    fork: &super::native_fork::NativeFork,
    driver: &str,
    from_turn: bool,
) -> ForkPoint {
    let Some(turn_id) = &fork.provider_turn_id else {
        return ForkPoint::Head;
    };
    let turns: Vec<&Value> = fork
        .source_provider_turns
        .iter()
        .filter(|turn| turn["providerThreadId"] == fork.source_provider_thread["id"])
        .collect();
    let Some(target) = turns.iter().find(|turn| turn["id"] == turn_id.as_str()) else {
        return ForkPoint::Unreachable;
    };
    let ordinal = |turn: &Value| turn["ordinal"].as_i64().unwrap_or_default();
    if turns.iter().all(|turn| ordinal(turn) <= ordinal(target)) {
        return ForkPoint::Head;
    }
    let native = &target["nativeTurnRef"];
    match native["nativeId"].as_str() {
        Some(id) if from_turn && native["driver"] == driver && native["strength"] == "strong" => {
            ForkPoint::Prompt(id.to_owned())
        }
        _ => ForkPoint::Unreachable,
    }
}

/// `toNegotiatingInitializeRequest` over an `InitializeRequest`.
pub fn initialize_params(client_capabilities: Value, client_info: Value) -> Value {
    let mut capabilities = Map::new();
    if client_capabilities["auth"]["terminal"] == true {
        capabilities.insert("auth".into(), json!({"terminal": {}}));
    }
    if !client_capabilities["elicitation"].is_null() {
        capabilities.insert(
            "elicitation".into(),
            client_capabilities["elicitation"].clone(),
        );
    }
    if !client_capabilities["_meta"].is_null() {
        capabilities.insert("_meta".into(), client_capabilities["_meta"].clone());
    }
    json!({
        "protocolVersion": 2,
        "info": client_info,
        "capabilities": capabilities,
        "clientCapabilities": client_capabilities,
        "clientInfo": client_info,
    })
}

/// `AcpMcpContext`: T3's MCP server for a session, over each transport an agent may take.
#[derive(Clone, Debug, Default)]
pub struct McpContext {
    pub servers: Vec<Value>,
    pub acp_servers: Vec<Value>,
    pub http_servers: Vec<Value>,
    pub process_env: Vec<(String, String)>,
    pub endpoint: Option<String>,
    pub authorization: Option<String>,
}

/// How this server invokes itself for the stdio bridge (`resolveSelfInvocation`): a standalone
/// executable, so no entrypoint argument.
pub fn self_command() -> String {
    std::env::current_exe()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "t3".to_owned())
}

/// `SpawnExecutableResolution` for a user's stdio server: a bare name looked up on the agent's
/// `PATH` (the server's own `PATH` first), sent as typed if not found.
fn resolve_server_command(command: &str, env: &Map<String, Value>) -> String {
    use std::os::unix::fs::PermissionsExt;
    if command.contains('/') {
        return command.to_owned();
    }
    let path = env
        .get("PATH")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| std::env::var("PATH").ok())
        .unwrap_or_default();
    std::env::split_paths(&path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(command))
        .find(|candidate| {
            std::fs::metadata(candidate)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
        .map_or_else(|| command.to_owned(), |found| found.display().to_string())
}

fn name_values(record: Map<String, Value>) -> Vec<Value> {
    record
        .into_iter()
        .map(|(name, value)| json!({"name": name, "value": value}))
        .collect()
}

/// `acpUserMcpServers`: the user's servers as ACP entries; http entries are dropped later for
/// agents that don't advertise http.
fn user_servers<'a>(servers: impl Iterator<Item = &'a Value>) -> Vec<Value> {
    servers
        .map(|server| {
            let transport = &server["transport"];
            if transport["type"] == "stdio" {
                let env = crate::host::agent_tools::variable_record(&transport["env"]);
                // Untyped like T3's own entry: the shape every ACP version accepts.
                json!({
                    "name": server["name"],
                    "command": resolve_server_command(
                        transport["command"].as_str().unwrap_or_default(), &env),
                    "args": transport["args"].as_array().cloned().unwrap_or_default(),
                    "env": name_values(env),
                })
            } else {
                json!({
                    "type": "http",
                    "name": server["name"],
                    "url": transport["url"],
                    "headers": name_values(
                        crate::host::agent_tools::variable_record(&transport["headers"])),
                })
            }
        })
        .collect()
}

/// `isGatewayRoutedHttpMcpServer`.
pub fn gateway_routed(server: &Value, endpoint: &str) -> bool {
    server["transport"]["type"] == "http"
        && server["transport"]["url"]
            .as_str()
            .is_some_and(|url| url.starts_with(&format!("{endpoint}/up/")))
}

/// `acpMcpContext` for a thread's credential and the user's servers.
pub fn mcp_context(session: Option<&McpProviderSessionConfig>, flavor: &Flavor) -> McpContext {
    let Some(session) = session else {
        return McpContext::default();
    };
    let exposure = flavor.tool_exposure;
    let bridge_exposure = (exposure == Some("deferred-proxy")).then_some("deferred-proxy");
    let command = self_command();
    let bridge_env = |endpoint: &str| {
        vec![
            json!({"name": "ELECTRON_RUN_AS_NODE", "value": "1"}),
            json!({"name": "T3_ACP_MCP_ENDPOINT", "value": endpoint}),
            json!({"name": "T3_ACP_MCP_AUTHORIZATION", "value": session.authorization_header}),
        ]
    };
    let mut env = bridge_env(&session.endpoint);
    if let Some(mode) = bridge_exposure {
        env.push(json!({"name": "T3_ACP_MCP_TOOL_EXPOSURE", "value": mode}));
    }
    // Both lists carry them: an agent that takes T3's server over ACP or HTTP gets only that
    // list. Servers the gateway routes reach agents without HTTP MCP through the stdio bridge.
    let user = &session.tools.servers;
    let routed = |server: &&Value| gateway_routed(server, &session.endpoint);
    let mut bridged = user_servers(user.iter().filter(|server| !routed(server)));
    bridged.extend(user.iter().filter(routed).map(|server| {
        json!({
            "name": server["name"],
            "command": command,
            "args": ["acp-mcp-bridge"],
            "env": bridge_env(server["transport"]["url"].as_str().unwrap_or_default()),
        })
    }));
    let http_servers = if flavor.mcp_over_http {
        let mut headers =
            vec![json!({"name": "Authorization", "value": session.authorization_header})];
        if let Some(mode) = exposure {
            headers.push(json!({"name": MCP_TOOL_EXPOSURE_HEADER, "value": mode}));
        }
        let mut servers = vec![
            json!({"type": "http", "name": "t3-code", "url": session.endpoint, "headers": headers}),
        ];
        servers.extend(user_servers(user.iter()));
        servers
    } else {
        Vec::new()
    };
    let mut servers = vec![json!({
        "name": "t3-code",
        "command": command,
        "args": ["acp-mcp-bridge"],
        "env": env,
    })];
    servers.extend(bridged.iter().cloned());
    let mut acp_servers = vec![json!({"type": "acp", "name": "t3-code", "serverId": "t3-code"})];
    acp_servers.extend(bridged);
    McpContext {
        servers,
        acp_servers,
        http_servers,
        process_env: vec![
            ("T3CODE_THREAD_ID".to_owned(), session.thread_id.clone()),
            ("T3_ACP_MCP_ENDPOINT".to_owned(), session.endpoint.clone()),
            (
                "T3_ACP_MCP_AUTHORIZATION".to_owned(),
                session.authorization_header.clone(),
            ),
            ("T3_ACP_MCP_NODE".to_owned(), command),
        ],
        endpoint: Some(session.endpoint.clone()),
        authorization: Some(session.authorization_header.clone()),
    }
}

impl McpContext {
    /// `sessionMcpServers`: ACP transport when the agent takes it, then HTTP, else stdio; HTTP
    /// entries dropped for agents that do not advertise HTTP.
    pub fn session_servers(&self, initialize: &Value) -> Value {
        let mcp = &initialize["agentCapabilities"]["mcpCapabilities"];
        let selected = if mcp["acp"] == true && !self.acp_servers.is_empty() {
            &self.acp_servers
        } else if mcp["http"] == true && !self.http_servers.is_empty() {
            &self.http_servers
        } else {
            &self.servers
        };
        let accepts_http = mcp["http"] == true;
        Value::Array(
            selected
                .iter()
                .filter(|server| accepts_http || server["type"] != "http")
                .cloned()
                .collect(),
        )
    }
}

#[derive(Clone, Debug)]
struct NativeBuild {
    mode: Option<String>,
    /// The mode options' ids and values.
    options: Vec<(Value, Value)>,
}

/// A session's live configuration: `configOptions`, `models` and `modes` as the agent last
/// reported them.
#[derive(Clone, Debug, Default)]
pub struct ConfigState {
    /// What the agent ran in before T3 switched it to its plan mode.
    native_build: Option<NativeBuild>,
    /// The modes T3 left the agent in, by option (`configuredModes`).
    configured_modes: HashMap<String, String>,
    pub config_options: Vec<Value>,
    pub models: Option<Value>,
    pub modes: Option<Value>,
}

impl ConfigState {
    pub fn from_setup(result: &Value) -> Self {
        Self {
            config_options: result["configOptions"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
            models: result.get("models").filter(|m| !m.is_null()).cloned(),
            modes: result.get("modes").filter(|m| !m.is_null()).cloned(),
            native_build: None,
            configured_modes: HashMap::new(),
        }
    }

    /// An answer's configuration: a new session's replaces everything, another answer changes what
    /// it names.
    pub fn on_answer(&mut self, answer: &Value, opens: bool) {
        let named = Self::from_setup(answer);
        if opens {
            *self = named;
            return;
        }
        if answer["configOptions"].is_array() {
            self.config_options = named.config_options;
        }
        self.models = named.models.or(self.models.take());
        self.modes = named.modes.or(self.modes.take());
    }

    /// Applies a `config_option_update` / `current_mode_update` session update.
    pub fn on_update(&mut self, update: &Value) {
        match update["sessionUpdate"].as_str() {
            Some("config_option_update") => {
                if let Some(options) = update["configOptions"].as_array() {
                    self.config_options = options.clone();
                }
            }
            Some("current_mode_update") => {
                if let (Some(modes), Some(mode)) =
                    (self.modes.as_mut(), update["currentModeId"].as_str())
                {
                    modes["currentModeId"] = json!(mode);
                }
            }
            _ => {}
        }
    }

    pub(super) fn option(&self, id: &str) -> Option<&Value> {
        self.config_options
            .iter()
            .find(|option| option["id"].as_str().map(str::trim) == Some(id.trim()))
    }

    /// `findModelConfigOption`.
    pub(super) fn model_option(&self) -> Option<&Value> {
        self.config_options.iter().find(|option| {
            option["category"] == "model"
                && option["type"] == "select"
                && option["id"]
                    .as_str()
                    .is_some_and(|id| !id.trim().is_empty())
        })
    }

    fn plan_sensitive_options(&self) -> Vec<Value> {
        self.config_options
            .iter()
            .filter(|option| {
                option["type"] == "select"
                    && matches!(
                        option["category"].as_str(),
                        Some("mode" | "collaboration_mode")
                    )
            })
            .cloned()
            .collect()
    }

    /// `readModes`: what each mode option T3 offers stands on.
    fn live_modes(&self) -> HashMap<String, String> {
        let mut modes = HashMap::new();
        let mut native = false;
        for option in self.plan_sensitive_options() {
            let id = option["id"].as_str().unwrap_or_default();
            native |= id == SESSION_MODE_OPTION;
            if let Some(value) = option["currentValue"].as_str().and_then(choice_id) {
                modes.insert(id.to_owned(), value);
            }
        }
        if !native
            && let Some((current, _)) = self.mode_state()
            && let Some(value) = choice_id(&current)
        {
            modes.insert(SESSION_MODE_OPTION.to_owned(), value);
        }
        modes
    }

    /// `reportAgentModeChanges`: the picks among `options` the agent itself moved away from, as
    /// (option, its value, the agent's value).
    pub fn mode_changes(&mut self, options: &[Value]) -> Vec<(String, String, String)> {
        let live = self.live_modes();
        let changes: Vec<_> = options
            .iter()
            .filter_map(|option| {
                let (id, picked) = (option["id"].as_str()?, option["value"].as_str()?);
                let value = live.get(id)?;
                (self.configured_modes.get(id) != Some(value) && value != picked)
                    .then(|| (id.to_owned(), picked.to_owned(), value.clone()))
            })
            .collect();
        if !changes.is_empty() {
            self.configured_modes = live;
        }
        changes
    }

    fn mode_option(&self) -> Option<&Value> {
        self.config_options
            .iter()
            .find(|option| option["category"] == "mode" && option["type"] == "select")
    }

    /// `parseSessionModeState`: the current mode and the modes offered.
    pub(super) fn mode_state(&self) -> Option<(String, Vec<String>)> {
        if let Some(modes) = &self.modes {
            let current = modes["currentModeId"].as_str()?.trim().to_owned();
            let available = modes["availableModes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|mode| mode["id"].as_str().map(|id| id.trim().to_owned()))
                .collect();
            return (!current.is_empty()).then_some((current, available));
        }
        let option = self.mode_option()?;
        let current = option["currentValue"].as_str()?.trim().to_owned();
        (!current.is_empty()).then(|| (current, select_values(option)))
    }
}

/// `collectSessionConfigOptionValues`: a select's values, groups flattened.
fn select_values(option: &Value) -> Vec<String> {
    option["options"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(
            |entry| match entry.get("options").and_then(Value::as_array) {
                Some(group) => group
                    .iter()
                    .filter_map(|c| c["value"].as_str())
                    .map(str::to_owned)
                    .collect(),
                None => entry["value"]
                    .as_str()
                    .map(str::to_owned)
                    .into_iter()
                    .collect::<Vec<_>>(),
            },
        )
        .collect()
}

fn option_matches(option: &Value, value: &Value) -> bool {
    match (&option["currentValue"], value) {
        (Value::String(current), Value::String(value)) => current == value,
        (Value::Bool(current), Value::Bool(value)) => current == value,
        (Value::String(current), Value::Bool(value)) => current == &value.to_string(),
        _ => false,
    }
}

/// What a session is configured for (`ModelSelection` + the parts of the runtime policy
/// session setup reads).
pub struct Selection<'a> {
    pub model: &'a str,
    /// `modelSelection.options` as `{id, value}` entries.
    pub options: &'a [Value],
    pub runtime_mode: &'a str,
    pub plan_mode: bool,
    /// A delegated thread may not pick a mode that could widen what its parent allows.
    pub may_pick_mode: bool,
    /// The model "Kiro default" stands for (`kiroDefaultModelId`).
    pub kiro_default: &'a str,
    /// The model Antigravity's default stands for.
    pub antigravity_default: Option<&'a str>,
}

/// The option T3 offers an agent's session modes under (`ACP_SESSION_MODE_OPTION_ID`).
pub(super) const SESSION_MODE_OPTION: &str = "_t3/session-mode";

/// The choice T3 offers an agent's empty value as (`ACP_EMPTY_OPTION_VALUE`).
const EMPTY_CHOICE: &str = "_t3/empty";

/// The choice for an agent's own value that reads like [`EMPTY_CHOICE`]; longer than any value T3
/// takes from an agent.
fn literal_empty_choice() -> String {
    format!("{:_<257}", format_args!("{EMPTY_CHOICE}/").to_string())
}

/// `acpChoiceId`: the choice T3 offers a select value as, `None` when it cannot.
pub(super) fn choice_id(value: &str) -> Option<String> {
    match value {
        "" => Some(EMPTY_CHOICE.to_owned()),
        EMPTY_CHOICE => Some(literal_empty_choice()),
        value => {
            (value == value.trim() && value.encode_utf16().count() <= 256).then(|| value.to_owned())
        }
    }
}

/// Why a session could not be configured.
#[derive(Debug, thiserror::Error)]
pub enum ConfigureError {
    #[error("the agent did not accept the model")]
    ModelRejected,
    #[error(transparent)]
    Acp(#[from] AcpError),
}

impl Selection<'_> {
    fn string_option(&self, id: &str) -> Option<&str> {
        self.options
            .iter()
            .find(|option| option["id"] == id)
            .and_then(|option| option["value"].as_str())
            .filter(|value| !value.trim().is_empty())
    }
}

/// A session being configured: the client, its id and the live configuration.
pub struct Configurer<'a> {
    pub client: &'a AcpClient,
    pub session_id: &'a str,
    pub state: &'a std::sync::Mutex<ConfigState>,
    /// The session's folder (`fx status` reads that folder's settings).
    pub cwd: &'a str,
}

impl Configurer<'_> {
    fn snapshot(&self) -> ConfigState {
        super::lock(self.state).clone()
    }

    /// `setConfigOption`: skipped when the option already holds the value.
    pub(super) async fn set_option(
        &self,
        id: &str,
        value: Value,
        resend: bool,
    ) -> Result<(), AcpError> {
        if !resend
            && self
                .snapshot()
                .option(id)
                .is_some_and(|option| option_matches(option, &value))
        {
            return Ok(());
        }
        let params = match &value {
            Value::Bool(_) => {
                json!({"sessionId": self.session_id, "configId": id, "type": "boolean", "value": value})
            }
            Value::String(text) => {
                json!({"sessionId": self.session_id, "configId": id, "value": text})
            }
            other => {
                json!({"sessionId": self.session_id, "configId": id, "value": other.to_string()})
            }
        };
        self.client
            .request("session/set_config_option", params)
            .await
            .map(drop)
    }

    async fn set_model(&self, model: &str) -> Result<(), AcpError> {
        self.client
            .request(
                "session/set_model",
                json!({"sessionId": self.session_id, "modelId": model}),
            )
            .await?;
        if let Some(models) = super::lock(self.state).models.as_mut() {
            models["currentModelId"] = json!(model);
        }
        Ok(())
    }

    /// `runtime.setMode`.
    pub(super) async fn set_mode(&self, mode: &str) -> Result<(), AcpError> {
        let state = self.snapshot();
        if state
            .mode_state()
            .is_some_and(|(current, _)| current == mode)
        {
            return Ok(());
        }
        if state.mode_option().is_none() && state.modes.is_some() {
            self.client
                .request(
                    "session/set_mode",
                    json!({"sessionId": self.session_id, "modeId": mode}),
                )
                .await?;
            if let Some(modes) = super::lock(self.state).modes.as_mut() {
                modes["currentModeId"] = json!(mode);
            }
            return Ok(());
        }
        let id = state
            .mode_option()
            .and_then(|option| option["id"].as_str())
            .unwrap_or("mode")
            .to_owned();
        self.set_option(&id, json!(mode), false).await
    }

    /// The generic catalog write (`applyCatalogModel`); false when the session does not offer it.
    pub(super) async fn apply_catalog_model(
        &self,
        flavor: &Flavor,
        model: &str,
    ) -> Result<bool, AcpError> {
        let state = self.snapshot();
        let custom = flavor.custom_models.iter().any(|custom| custom == model);
        if let Some(option) = state.model_option() {
            if !custom && !select_values(option).iter().any(|value| value == model) {
                return Ok(false);
            }
            let id = option["id"].as_str().unwrap_or("model").to_owned();
            // A new Copilot session names a built-in default, not the model it runs.
            let resend = flavor.agent == COPILOT;
            self.set_option(&id, json!(model), resend).await?;
            return Ok(true);
        }
        if let Some(models) = &state.models {
            let offered = models["availableModels"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|entry| entry["modelId"] == model);
            if !offered && !custom {
                return Ok(false);
            }
            if models["currentModelId"] != model {
                self.set_model(model).await?;
            }
            return Ok(true);
        }
        Ok(false)
    }

    /// `configureSession` for a flavor: everything the thread picked, on a new session and again
    /// whenever a turn picks something else.
    pub async fn configure(
        &self,
        flavor: &Flavor,
        selection: &Selection<'_>,
    ) -> Result<(), ConfigureError> {
        let model = selection.model.trim();
        let applied = match flavor.kind {
            FlavorKind::Fx => self.apply_fx_model(flavor, model).await.map(|()| true),
            FlavorKind::Kiro => self.apply_kiro(selection).await.map(|()| true),
            FlavorKind::Antigravity => {
                super::antigravity::apply_model(self, model, selection.antigravity_default)
                    .await
                    .map(|()| true)
            }
            FlavorKind::Generic | FlavorKind::Claude | FlavorKind::Devin | FlavorKind::Copilot
                if model.is_empty() =>
            {
                Ok(true)
            }
            FlavorKind::Generic | FlavorKind::Claude | FlavorKind::Devin | FlavorKind::Copilot => {
                self.apply_catalog_model(flavor, model).await
            }
        };
        let rejected = |error| match error {
            AcpError::Rpc { code: -32602, .. } => ConfigureError::ModelRejected,
            error => ConfigureError::Acp(error),
        };
        // The catalog can follow another picked option (a provider switch), so the model is tried
        // again after those; without one it is refused before anything of the agent's changes.
        let mut pending = false;
        if !applied.map_err(rejected)? {
            let state = self.snapshot();
            pending = selection.options.iter().any(|option| {
                state.config_options.iter().any(|live| {
                    live["id"] == option["id"]
                        && !matches!(
                            live["category"].as_str(),
                            Some("mode" | "collaboration_mode")
                        )
                })
            });
            if !pending && model_not_offered(flavor, &state, model) {
                return Err(ConfigureError::ModelRejected);
            }
        }
        let owned: &[&str] = match flavor.kind {
            FlavorKind::Fx => {
                if selection.string_option("effort").is_none() {
                    let state = self.snapshot();
                    if state.option("effort").is_some_and(|o| {
                        o["type"] == "select" && select_values(o).iter().any(|v| v == "medium")
                    }) {
                        self.set_option("effort", json!("medium"), false).await?;
                    }
                }
                &["mode"]
            }
            FlavorKind::Kiro => &["reasoningEffort", "mode"],
            FlavorKind::Generic
            | FlavorKind::Claude
            | FlavorKind::Devin
            | FlavorKind::Copilot
            | FlavorKind::Antigravity => &[],
        };
        // The thread's other options the session offers (`configSelections`). Only Antigravity
        // maps its native modes to runtime modes, so the others' mode choices are dropped under
        // an administrator's ceiling below full access (`withinCeiling`).
        let state = self.snapshot();
        let native_mode_option = state.option(SESSION_MODE_OPTION).is_some();
        let mut picked_mode = None;
        let limit = crate::host::managed_policy::runtime_mode_ceiling().map(|(_, limit)| limit);
        let may_pick = |mode: &Value| {
            if flavor.kind == FlavorKind::Antigravity {
                let own = selection.runtime_mode;
                let limit = limit
                    .filter(|limit| runtime_mode_above(own, limit))
                    .unwrap_or(own);
                return limit == "full-access"
                    || mode
                        .as_str()
                        .and_then(super::antigravity::granted_mode)
                        .is_some_and(|granted| !runtime_mode_above(granted, limit));
            }
            selection.may_pick_mode && limit.is_none_or(|limit| limit == "full-access")
        };
        for option in selection.options {
            let Some(id) = option["id"].as_str().filter(|id| !owned.contains(id)) else {
                continue;
            };
            let live = state.option(id);
            let picks_mode = id == SESSION_MODE_OPTION
                || live.is_some_and(|live| {
                    matches!(
                        live["category"].as_str(),
                        Some("mode" | "collaboration_mode")
                    )
                });
            if picks_mode && !may_pick(&option["value"]) {
                continue;
            }
            if id == SESSION_MODE_OPTION && !native_mode_option {
                picked_mode = option["value"].as_str();
                continue;
            }
            let Some(live) = live else {
                continue;
            };
            let value = match option["value"].as_str() {
                Some(EMPTY_CHOICE) => json!(""),
                Some(value) if value == literal_empty_choice() => json!(EMPTY_CHOICE),
                _ => option["value"].clone(),
            };
            if live["type"] == "select"
                && let Some(value) = value.as_str()
                && !select_values(live).iter().any(|v| v == value)
            {
                continue;
            }
            match self.set_option(id, value, false).await {
                Err(AcpError::Rpc { code: -32602, .. }) | Ok(()) => {}
                Err(error) => return Err(error.into()),
            }
        }
        if pending
            && !self
                .apply_catalog_model(flavor, model)
                .await
                .map_err(rejected)?
            && model_not_offered(flavor, &self.snapshot(), model)
        {
            return Err(ConfigureError::ModelRejected);
        }
        // `sessionConfigForPolicy`.
        if flavor.kind == FlavorKind::Kiro {
            let value = if selection.runtime_mode == "full-access" {
                "on"
            } else {
                "off"
            };
            let state = self.snapshot();
            if let Some(option) = state.option("autopilot")
                && option["type"] == "select"
                && option["currentValue"] != value
                && select_values(option).iter().any(|v| v == value)
            {
                self.set_option("autopilot", json!(value), false).await?;
            }
        }
        // `sessionModeForPolicy` (fx locks the session mode to the runtime mode).
        let locked = flavor.kind == FlavorKind::Fx;
        if locked {
            let mode = match selection.runtime_mode {
                "auto" => "auto",
                "full-access" => "full-access",
                _ => "ask",
            };
            self.set_fx_mode(mode).await?;
        }
        let own_mode = flavor.kind == FlavorKind::Antigravity;
        if own_mode {
            self.set_antigravity_mode(selection.runtime_mode).await?;
        }
        if !locked
            && let Some(mode) = picked_mode
            && let Some((current, available)) = self.snapshot().mode_state()
            && current != mode
            && available.iter().any(|id| id == mode)
        {
            if own_mode {
                self.set_antigravity_mode(mode).await?;
            } else {
                self.set_mode(mode).await?;
            }
        }
        if selection.plan_mode {
            self.enter_plan_mode().await?;
        } else {
            self.leave_plan_mode(locked || own_mode).await?;
        }
        let mut state = super::lock(self.state);
        state.configured_modes = state.live_modes();
        Ok(())
    }

    /// The agent's own plan mode, when it offers one; what it leaves is put back afterwards.
    async fn enter_plan_mode(&self) -> Result<(), AcpError> {
        let state = self.snapshot();
        let mode = state.mode_state();
        let options = state.plan_sensitive_options();
        super::lock(self.state)
            .native_build
            .get_or_insert_with(|| NativeBuild {
                mode: mode.as_ref().map(|(current, _)| current.clone()),
                options: options
                    .iter()
                    .map(|option| (option["id"].clone(), option["currentValue"].clone()))
                    .collect(),
            });
        if let Some((current, available)) = mode
            && let Some(plan) = available.iter().find(|id| is_plan_mode_id(id))
            && *plan != current
        {
            self.set_mode(plan).await?;
        }
        for option in options {
            if let Some(plan) = select_values(&option).iter().find(|id| is_plan_mode_id(id))
                && option["currentValue"] != *plan
            {
                let id = option["id"].as_str().unwrap_or_default();
                self.set_option(id, json!(plan), false).await?;
            }
        }
        Ok(())
    }

    /// `antigravitySessionMode`: agy knows no "yolo" or "auto_edit", and its auto review only on
    /// some accounts. T3 answers from the thread's own mode instead.
    async fn set_antigravity_mode(&self, mode: &str) -> Result<(), AcpError> {
        let offers_auto = || {
            let state = self.snapshot().mode_state();
            state.is_some_and(|(_, available)| available.iter().any(|id| id == "auto"))
        };
        let mode = match mode {
            "auto" if offers_auto() => "auto",
            "auto" | "yolo" | "auto_edit" | "full-access" | "auto-accept-edits"
            | "approval-required" => "default",
            mode => mode,
        };
        self.set_mode(mode).await
    }

    async fn leave_plan_mode(&self, locked: bool) -> Result<(), AcpError> {
        let state = self.snapshot();
        let Some(build) = state.native_build.clone() else {
            return Ok(());
        };
        if !locked
            && let Some(mode) = &build.mode
            && let Some((current, available)) = state.mode_state()
            && current != *mode
            && available.contains(mode)
        {
            self.set_mode(mode).await?;
        }
        for (id, value) in &build.options {
            let Some(option) = state
                .config_options
                .iter()
                .find(|option| option["type"] == "select" && option["id"] == *id)
            else {
                continue;
            };
            if (locked && option["category"] == "mode") || option["currentValue"] == *value {
                continue;
            }
            if let (Some(id), Some(text)) = (id.as_str(), value.as_str())
                && select_values(option).iter().any(|offered| offered == text)
            {
                self.set_option(id, value.clone(), false).await?;
            }
        }
        super::lock(self.state).native_build = None;
        Ok(())
    }

    /// `withFxSessionMode.setMode`: fx enforces its saved mode until a client writes one, so the
    /// first write after session setup always goes out.
    async fn set_fx_mode(&self, requested: &str) -> Result<(), AcpError> {
        let state = self.snapshot();
        let advertised = state
            .mode_state()
            .map(|(_, modes)| modes)
            .unwrap_or_default();
        let candidates: &[&str] = match requested {
            "ask" => &["ask"],
            "full-access" => &["full-access"],
            _ => &["auto", "code"],
        };
        let Some(target) = candidates
            .iter()
            .find(|id| advertised.iter().any(|a| a == *id))
        else {
            return Err(AcpError::Rpc {
                code: -32602,
                message: format!(
                    "fx cannot run in mode \"{requested}\"; it advertises {}.",
                    if advertised.is_empty() {
                        "no modes".to_owned()
                    } else {
                        advertised.join(", ")
                    }
                ),
                data: Value::Null,
            });
        };
        if state
            .mode_state()
            .is_none_or(|(current, _)| current != *target)
        {
            return self.set_option("mode", json!(target), true).await;
        }
        self.client
            .request_extension(
                "session/set_config_option",
                json!({"sessionId": self.session_id, "configId": "mode", "value": target}),
            )
            .await
            .map(drop)
    }

    /// `applyFxModelSelection`: "Default" runs what `fx status` names for the session's folder;
    /// a failed write restores the backend and model the session had.
    async fn apply_fx_model(&self, flavor: &Flavor, requested: &str) -> Result<(), AcpError> {
        let original = self.snapshot();
        let backend_option = original.option("provider").cloned();
        let original_backend = backend_option
            .as_ref()
            .and_then(|o| o["currentValue"].as_str())
            .map(str::to_owned);
        let original_model = original
            .option("model")
            .and_then(|o| o["currentValue"].as_str())
            .map(str::to_owned);
        let backends = backend_option
            .as_ref()
            .map(select_values)
            .unwrap_or_default();
        let is_default = requested.is_empty() || requested == "default";
        let target: Option<(Option<String>, String)> = if is_default {
            fx_default_choice(flavor, self.cwd)
                .await
                .map(|(backend, model)| (Some(backend), model))
        } else {
            Some(match requested.split_once(':') {
                Some((backend, model))
                    if !backend.is_empty() && backends.iter().any(|b| b == backend) =>
                {
                    (Some(backend.to_owned()), model.to_owned())
                }
                _ => (None, requested.to_owned()),
            })
        };
        let target_backend = target.as_ref().and_then(|(backend, _)| backend.clone());
        let can_select_backend = match &target_backend {
            None => true,
            Some(backend) => {
                backend_option.is_some()
                    && (original_backend.as_deref() == Some(backend.as_str())
                        || backends.iter().any(|b| b == backend))
            }
        };
        let changing_backend = target_backend.is_some()
            && backend_option.is_some()
            && can_select_backend
            && target_backend != original_backend;
        let result = async {
            if changing_backend && let Some(backend) = &target_backend {
                self.set_option("provider", json!(backend), true).await?;
            }
            let state = self.snapshot();
            let model_option = state.option("model");
            let current = model_option.and_then(|o| o["currentValue"].as_str());
            let Some((_, model)) = &target else {
                return Ok(());
            };
            if Some(model.as_str()) == current || (is_default && !can_select_backend) {
                return Ok(());
            }
            if is_default && !model_option.is_some_and(|o| select_values(o).contains(model)) {
                return Err(AcpError::Rpc {
                    code: -32602,
                    message: "The default fx model is unavailable on its configured backend."
                        .to_owned(),
                    data: Value::Null,
                });
            }
            self.set_option("model", json!(model), true).await
        }
        .await;
        if result.is_err()
            && changing_backend
            && let Some(backend) = original_backend
        {
            let _ = self.set_option("provider", json!(backend), true).await;
            let restored = self
                .snapshot()
                .option("model")
                .and_then(|o| o["currentValue"].as_str())
                .map(str::to_owned);
            if let Some(model) = original_model
                && restored.as_deref() != Some(model.as_str())
            {
                let _ = self.set_option("model", json!(model), true).await;
            }
        }
        result
    }

    /// `applyKiroModelSelection`: agent, then model (Kiro's "auto" for its default), then effort.
    async fn apply_kiro(&self, selection: &Selection<'_>) -> Result<(), AcpError> {
        let mut agent_switched = false;
        if let Some(agent) = selection.string_option("mode") {
            let state = self.snapshot();
            if let Some(option) = state.option("mode")
                && option["type"] == "select"
                && option["currentValue"] != agent
                && select_values(option).iter().any(|v| v == agent)
            {
                self.set_option("mode", json!(agent), false).await?;
                agent_switched = true;
            }
        }
        let state = self.snapshot();
        let model_option = state
            .config_options
            .iter()
            .find(|option| option["id"] == "model" || option["category"] == "model")
            .cloned();
        let current = model_option
            .as_ref()
            .filter(|option| option["type"] == "select")
            .and_then(|option| option["currentValue"].as_str())
            .map(str::to_owned);
        let selected = selection.model.trim();
        let is_default = selected.is_empty() || selected == "default";
        let advertised = model_option
            .as_ref()
            .is_some_and(|option| option["type"] == "select");
        let applied = if is_default && !advertised && !agent_switched {
            None
        } else {
            let requested = if is_default {
                selection.kiro_default
            } else {
                selected
            };
            if current.as_deref() != Some(requested) {
                let id = model_option
                    .as_ref()
                    .and_then(|o| o["id"].as_str())
                    .unwrap_or("model")
                    .to_owned();
                self.set_option(&id, json!(requested), false).await?;
            }
            Some(requested)
        };
        self.apply_kiro_effort(selection, applied).await
    }

    /// `applyKiroEffort`: Kiro ignores the effort until it advertises the model just written, and
    /// a level the model does not offer is not sent.
    async fn apply_kiro_effort(
        &self,
        selection: &Selection<'_>,
        applied_model: Option<&str>,
    ) -> Result<(), AcpError> {
        let Some(requested) = selection.string_option("reasoningEffort") else {
            return Ok(());
        };
        let deadline = tokio::time::Instant::now() + KIRO_MODEL_ADVERT_BOUND;
        let state = loop {
            let state = self.snapshot();
            let advertised = applied_model.is_none_or(|model| {
                state.config_options.iter().any(|option| {
                    (option["id"] == "model" || option["category"] == "model")
                        && option["currentValue"] == model
                })
            });
            if advertised {
                break state;
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        if !state.option("effortLevel").is_some_and(|option| {
            option["type"] == "select" && select_values(option).iter().any(|v| v == requested)
        }) {
            return Ok(());
        }
        match self
            .set_option("effortLevel", json!(requested), false)
            .await
        {
            // Kiro keeps its own level rather than failing the turn.
            Err(AcpError::Rpc { .. }) | Ok(()) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

/// Kiro 2.27.0 advertised the written model 40-90 ms after the write's result.
const KIRO_MODEL_ADVERT_BOUND: std::time::Duration = std::time::Duration::from_secs(2);

/// `isAcpPlanModeId`.
fn is_plan_mode_id(id: &str) -> bool {
    matches!(id.rsplit('#').next().unwrap_or(id), "plan" | "architect")
}

/// The instruction state a prompt describes (`resolvePromptParts`).
pub fn instruction_state(
    flavor: &Flavor,
    mcp: Option<&McpProviderSessionConfig>,
    plan_mode: bool,
) -> AcpInstructionState {
    let has = |capability: &str| {
        mcp.is_some_and(|session| session.capabilities.iter().any(|c| c == capability))
    };
    AcpInstructionState {
        plan_mode,
        has_t3_mcp: mcp.is_some(),
        has_device_tools: has("device"),
        has_browser_tools: has("preview"),
        tool_exposure: flavor.tool_exposure,
    }
}

/// The runtime notes a prompt ends with until the agent has them.
pub fn runtime_notes(
    flavor: &Flavor,
    model: &str,
    has_t3_mcp: bool,
    agent_feedback: &str,
    workspace: &str,
) -> String {
    instructions::runtime_instructions(&instructions::RuntimeInstructions {
        harness: &flavor.harness,
        agent_feedback: if has_t3_mcp { agent_feedback } else { "off" },
        model: Some(model),
        model_name: None,
        reasoning_effort: None,
        // The system prompt carries it where the agent takes one.
        pull_request_linking: flavor.kind != FlavorKind::Antigravity
            || flavor.session_meta.is_none(),
        workspace,
    })
}

/// `readFxDefaultChoice`: the backend and model `fx status --json` names for `cwd`.
async fn fx_default_choice(flavor: &Flavor, cwd: &str) -> Option<(String, String)> {
    let output = tokio::process::Command::new(&flavor.command)
        .args(["status", "--json"])
        .current_dir(cwd)
        .envs(flavor.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(std::time::Duration::from_secs(10), output)
        .await
        .ok()?
        .ok()
        .filter(|output| output.status.success())?;
    let status: Value = serde_json::from_slice(&output.stdout).ok()?;
    let model = status["model"]
        .as_str()
        .map(str::trim)
        .filter(|m| !m.is_empty())?;
    let backend = match status["model_source"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => "gateway".to_owned(),
        Some(source) => [
            ("gateway", "Vercel AI Gateway"),
            ("google", "Google"),
            ("codex", "Codex subscription"),
            ("grok", "Grok subscription"),
        ]
        .iter()
        .find(|(_, name)| *name == source)
        .map_or(source, |(id, _)| id)
        .to_owned(),
    };
    Some((backend, model.to_owned()))
}

/// `validateModelSelection`: the session advertises its models and this one is not among them
/// (flavors that apply models themselves, and `default`/`auto`, always pass).
pub(crate) fn model_not_offered(flavor: &Flavor, state: &ConfigState, model: &str) -> bool {
    let model = model.trim();
    if matches!(
        flavor.kind,
        FlavorKind::Fx | FlavorKind::Kiro | FlavorKind::Antigravity
    ) || model.is_empty()
        || model == "default"
        || model == "auto"
        || flavor.custom_models.iter().any(|custom| custom == model)
    {
        return false;
    }
    if let Some(option) = state.model_option() {
        return option["type"] == "select"
            && !select_values(option).iter().any(|value| value == model);
    }
    state.models.as_ref().is_some_and(|models| {
        !models["availableModels"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|entry| entry["modelId"] == model)
    })
}

/// `fxSteersWithPrompt`: a prompt marked `fx.steer` joins the running turn.
pub(crate) fn fx_steers(initialize: &Value) -> bool {
    initialize["agentCapabilities"]["_meta"]["fx"]["steering"] == true
}

/// `fxToolCallWasCancelled`: the failure is Stop's own, not one the tool had.
pub(crate) fn fx_cancelled(update: &Value) -> bool {
    let texts: Vec<Option<&str>> = update["content"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|item| item["content"]["text"].as_str())
        .collect();
    if let Some(Some(first)) = texts.first() {
        let error = serde_json::from_str::<Value>(first).unwrap_or_default();
        if matches!(*first, "Cancelled" | "Cancelled.")
            || error["error"]["details"]["error"] == "Cancelled"
            || error["error"]["code"] == "Cancelled"
        {
            return true;
        }
    }
    let result = &update["command_result"];
    // fx also marks real failures indeterminate; their error JSON can be clipped.
    result.get("exit_code").is_some_and(Value::is_null)
        && result.get("signal").is_some_and(Value::is_null)
        && result["timed_out"] == false
        && result["termination_indeterminate"] == true
        && texts.iter().flatten().all(|text| {
            !text
                .trim_start()
                .strip_prefix('{')
                .is_some_and(|rest| rest.trim_start().starts_with("\"error\""))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_negotiates_like_effect_acp() {
        let flavor =
            Flavor::for_instance("kiro", "kiro", &json!({"driver": "kiro", "config": {}})).unwrap();
        let params = flavor.initialize_params();
        assert_eq!(
            params,
            json!({
                "protocolVersion": 2,
                "info": {"name": "t3-code", "version": "0.0.0"},
                "capabilities": {"elicitation": {"form": {}}, "_meta": {"kiro": {"hooks": {"enabled": true, "v2": true}}}},
                "clientCapabilities": {
                    "fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false,
                    "session": {"notices": {}, "compaction": {}}, "elicitation": {"form": {}},
                    "_meta": {"kiro": {"hooks": {"enabled": true, "v2": true}}}},
                "clientInfo": {"name": "t3-code", "version": "0.0.0"},
            })
        );
        assert_eq!(
            flavor.args,
            ["acp", "--agent-engine=v3", "--auth-method=cli"]
        );
    }

    #[test]
    fn session_servers_follow_the_agents_transports() {
        let flavor = Flavor::for_instance(
            "acpRegistry",
            "r",
            &json!({"config": {"commandPath": "/bin/agent"}}),
        )
        .unwrap();
        let session = McpProviderSessionConfig {
            environment_id: "e".into(),
            thread_id: "t".into(),
            provider_session_id: "p".into(),
            provider_instance_id: "r".into(),
            endpoint: "http://127.0.0.1:1/mcp".into(),
            authorization_header: "Bearer x".into(),
            capabilities: vec![],
            tools: Default::default(),
        };
        let context = mcp_context(Some(&session), &flavor);
        let stdio = context
            .session_servers(&json!({"agentCapabilities": {"mcpCapabilities": {"http": true}}}));
        assert_eq!(stdio[0]["args"], json!(["acp-mcp-bridge"]));
        assert_eq!(
            stdio[0]["env"][3],
            json!({"name": "T3_ACP_MCP_TOOL_EXPOSURE", "value": "deferred-proxy"})
        );
        let acp = context
            .session_servers(&json!({"agentCapabilities": {"mcpCapabilities": {"acp": true}}}));
        assert_eq!(
            acp,
            json!([{"type": "acp", "name": "t3-code", "serverId": "t3-code"}])
        );
        assert_eq!(
            mcp_context(None, &flavor).session_servers(&json!({})),
            json!([])
        );
    }
}
