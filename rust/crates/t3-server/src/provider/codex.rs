//! Codex sessions over `codex app-server` (JSON-RPC on stdio, `packages/effect-codex-app-server`):
//! one app-server per provider instance serves every thread (`provider-session:…:shared`), each
//! thread is a Codex thread (`thread/start`, or `thread/resume` after a restart) and each run a
//! Codex turn (`turn/start`, `turn/interrupt`). Launch and request parameters follow
//! `CodexAdapterV2.ts` and `CodexProvider.ts` as recorded from the TS server against Codex 0.174.

use std::collections::{HashMap, HashSet};

use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use super::acp::{AcpClient, Inbound, Spawn};
use super::codex_adapter::{self, CodexContext, CodexTurn, Pending};
use super::codex_subagents::{Parent, Registry, Tag};
use super::mcp::McpLease;
use super::{
    Event, ProviderError, Providers, RunStartContext, Writer, begin_run, canonical_session,
    checkpoint_effects, failed, finalize, instance_entry, lock, run_settled, session_events,
    superseded, superseded_events,
};
use crate::host::local_servers::has_agent_server_for_threads;
use crate::mcp::client_input::ApprovalRequests;
use crate::mcp::sessions::McpProviderSessionConfig;
use crate::orchestration::str_field;
use crate::server_config::read_settings;
use crate::time::now_iso;

/// The client name Codex records as the originator (`CODEX_CLIENT_NAME`).
pub const CLIENT_NAME: &str = "T3 Code";
/// The T3 Code version the TS server reports in `clientInfo`.
pub const CLIENT_VERSION: &str = "0.1.15";

/// `CodexProviderCapabilitiesV2`, reduced to what this port implements: subagent threads cannot
/// be forked yet.
pub fn capabilities() -> Value {
    json!({
        "sessions": {"supportsMultipleProviderThreadsPerSession": true, "supportsModelSwitchInSession": true,
            "supportsProviderSwitchingViaHandoff": true, "supportsRuntimeModeSwitchInSession": true,
            "pendingRequestsSurviveRestart": false},
        "threads": {"canCreateEmptyThread": true, "canReadThreadSnapshot": false, "canRollbackThread": true,
            "canForkThread": true, "canForkFromTurn": true, "canForkWhileSourceRunning": true,
            "canForkFromSubagentThread": false, "exposesNativeThreadId": true},
        "turns": {"exposesNativeTurnId": true, "emitsTurnStarted": true, "emitsTurnCompleted": true,
            "supportsInterrupt": true, "supportsNativeResume": true, "supportsActiveSteering": true,
            "activeSteeringDuringCompaction": true, "supportsSteeringByInterruptRestart": true,
            "supportsQueuedMessages": true, "terminalStatusQuality": "strong"},
        "streaming": {"streamsAssistantText": true, "streamsReasoning": true, "streamsToolOutput": true,
            "streamsPlanText": true, "emitsMessageCompleted": true},
        "tools": {"exposesToolItemIds": true, "emitsToolStarted": true, "emitsToolCompleted": true,
            "emitsToolOutput": true, "supportsMcpTools": true, "supportsDynamicToolCallbacks": false},
        "approvals": {"supportsCommandApproval": true, "supportsFileReadApproval": true,
            "supportsFileChangeApproval": true, "supportsApplyPatchApproval": true,
            "approvalsHaveNativeRequestIds": true, "approvalCallbacksAreLiveOnly": true,
            "approvalsCanOriginateFromSubagents": true},
        "planning": {"emitsPlanUpdated": true, "emitsTodoList": true, "emitsProposedPlan": true,
            "supportsStructuredQuestions": true, "planDeltasHaveItemIds": true},
        "subagents": {"supportsSubagents": true, "exposesSubagentThreadIds": true,
            "emitsSubagentLifecycle": true, "canWaitForSubagents": true, "canCloseSubagents": true,
            "canForkSubagentThread": false},
        "context": {"acceptsSystemContext": true, "acceptsDeveloperContext": true,
            "acceptsSyntheticUserContext": true, "canGenerateSummaries": true,
            "canConsumeHandoffSummaries": true, "supportsDeltaHandoff": true,
            "supportsFullThreadHandoff": true, "maxRecommendedHandoffChars": null},
        "checkpointing": {"appCanCheckpointFilesystem": true, "supportsNestedCheckpointScopes": true,
            "providerCanRollbackConversation": true, "providerRollbackReturnsSnapshot": true,
            "providerCanReadConversationSnapshot": false},
        "identity": {"nativeThreadIds": "strong", "nativeTurnIds": "strong", "nativeItemIds": "strong",
            "nativeRequestIds": "strong"},
        "runtimePolicy": {"enforcement": "native"},
    })
}

/// `initialize` params (`buildCodexInitializeParams` + the adapter's client capabilities).
pub fn initialize_params(session: bool) -> Value {
    let mut capabilities = json!({"experimentalApi": true});
    if session {
        capabilities["optOutNotificationMethods"] = json!(["turn/diff/updated"]);
        capabilities["extensions"] =
            json!({"io.modelcontextprotocol/ui": {"mimeTypes": ["text/html;profile=mcp-app"]}});
    }
    json!({
        "capabilities": capabilities,
        "clientInfo": {"name": CLIENT_NAME, "title": CLIENT_NAME, "version": CLIENT_VERSION},
    })
}

/// How a Codex instance is launched (`makeCodexAppServerSpawnCommand`, `codexAppServerArgs`).
pub struct Launch {
    pub binary: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

pub fn launch(instance: &Value) -> Launch {
    let config = &instance["config"];
    let binary = str_field(config, "binaryPath")
        .filter(|path| !path.trim().is_empty())
        .unwrap_or("codex")
        .to_owned();
    let mut args = vec![
        "app-server".to_owned(),
        "-c".to_owned(),
        "thread_unload_delay_secs=0".to_owned(),
    ];
    args.extend(
        str_field(config, "launchArgs")
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_owned),
    );
    // Codex records the originator at spawn; the shared model cache depends on it.
    let mut env = super::acp_flavor::instance_env(instance);
    env.push((
        "CODEX_INTERNAL_ORIGINATOR_OVERRIDE".to_owned(),
        CLIENT_NAME.to_owned(),
    ));
    if let Some(home) = str_field(config, "homePath").filter(|path| !path.trim().is_empty()) {
        env.push(("CODEX_HOME".to_owned(), expand_home(home)));
    }
    Launch { binary, args, env }
}

pub fn expand_home(path: &str) -> String {
    match (path.strip_prefix('~'), std::env::var("HOME")) {
        (Some(rest), Ok(home)) if rest.is_empty() || rest.starts_with('/') => {
            format!("{home}{rest}")
        }
        _ => path.to_owned(),
    }
}

/// `codexRuntimeModeTurnDefaults`: approval policy, reviewer and sandbox per runtime mode.
pub fn turn_permissions(runtime_mode: &str) -> (Value, &'static str, Value) {
    match runtime_mode {
        "approval-required" => (json!("untrusted"), "user", json!({"type": "readOnly"})),
        "auto-accept-edits" => (
            json!("on-request"),
            "user",
            json!({"type": "workspaceWrite"}),
        ),
        "auto" => (
            json!("on-request"),
            "auto_review",
            json!({"type": "workspaceWrite"}),
        ),
        _ => (
            // `never` also rejects browser and app access prompts before the client sees them.
            json!({"granular": {"mcp_elicitations": true, "request_permissions": false,
                "rules": false, "sandbox_approval": false, "skill_approval": false}}),
            "user",
            json!({"type": "dangerFullAccess"}),
        ),
    }
}

/// `request_secret` can wait an hour; Codex's MCP timeout stays above that.
const T3_MCP_TOOL_TIMEOUT_SEC: u64 = 65 * 60;
const T3_MCP_SERVER: &str = "t3-code";
/// Holds the T3 tools Codex must call directly, never from Code Mode.
const T3_DIRECT_MCP_SERVER: &str = "t3-code-direct";
/// `CODEX_DIRECT_ONLY_T3_TOOLS`.
const DIRECT_ONLY_T3_TOOLS: [&str; 2] = ["t3_thread_wait", "delegate_task"];
/// `MCP_DIRECT_TOOLS_HEADER`.
const DIRECT_TOOLS_HEADER: &str = "t3-direct-tools";

/// T3 Code's own MCP servers for a thread, as `thread/start` config entries
/// (`codexThreadRuntimeParams`): `t3-code`, and a direct-only registration of the tools Code
/// Mode would otherwise run as nested calls.
fn t3_mcp_config(session: Option<&McpProviderSessionConfig>) -> Map<String, Value> {
    let mut config = Map::new();
    let Some(session) = session else {
        return config;
    };
    // Only T3's servers are overridden, so launch-argument MCP servers survive; the user's go in
    // the same way, one key each.
    for server in &session.tools.servers {
        let transport = &server["transport"];
        let entry = if transport["type"] == "stdio" {
            let mut env = crate::host::agent_tools::variable_record(&transport["env"]);
            env.insert("T3CODE_THREAD_ID".into(), json!(session.thread_id));
            json!({"command": transport["command"], "args": transport["args"], "env": env})
        } else {
            let mut entry = json!({
                "url": transport["url"],
                "http_headers": crate::host::agent_tools::variable_record(&transport["headers"]),
            });
            if let Some(oauth) = transport.get("oauth").filter(|o| o.is_object()) {
                let mut client = json!({"client_id": oauth["clientId"]});
                if let Some(secret) = oauth["clientSecret"]["value"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                {
                    client["client_secret"] = json!(secret);
                }
                entry["oauth"] = client;
            }
            entry
        };
        config.insert(
            format!(
                "mcp_servers.{}",
                server["name"].as_str().unwrap_or_default()
            ),
            entry,
        );
    }
    let server = |headers: Value| {
        json!({
            "url": session.endpoint,
            "tool_timeout_sec": T3_MCP_TOOL_TIMEOUT_SEC,
            "http_headers": headers,
        })
    };
    let mut t3 = server(json!({"Authorization": session.authorization_header}));
    t3["disabled_tools"] = json!(DIRECT_ONLY_T3_TOOLS);
    let mut direct = server(json!({
        "Authorization": session.authorization_header,
        DIRECT_TOOLS_HEADER: "1",
    }));
    direct["enabled_tools"] = json!(DIRECT_ONLY_T3_TOOLS);
    direct["omit_tools_from"] = json!(["code_mode", "deferred"]);
    config.insert(format!("mcp_servers.{T3_MCP_SERVER}"), t3);
    config.insert(format!("mcp_servers.{T3_DIRECT_MCP_SERVER}"), direct);
    config
}

pub struct CodexSession {
    client: Arc<AcpClient>,
    provider_session_id: String,
    payload: Mutex<Value>,
    /// Inbound traffic routed by native thread id.
    routes: Mutex<HashMap<String, mpsc::UnboundedSender<Inbound>>>,
    /// Requests from subagent turns that outlived their root turn, by runtime request id, with
    /// the child turn that asked.
    late_pending: Mutex<HashMap<String, (Pending, String)>>,
    /// App threads attached to this session, in attach order (`attachedThreadIds`).
    bound: Mutex<Vec<String>>,
    phase: Mutex<PhaseState>,
    /// Native threads loaded in this app-server.
    loaded: Mutex<HashSet<String>>,
    /// The title each native thread was last named (`appliedThreadNames`).
    names: Mutex<HashMap<String, String>>,
    turns: Mutex<HashMap<String, Arc<ActiveTurn>>>,
    /// Turns started per app thread; the idle detach only fires if none started since.
    thread_turns: Mutex<HashMap<String, u64>>,
    /// The MCP credential each attached thread's config carries, held while this app-server runs.
    mcp: Mutex<HashMap<String, McpLease>>,
    reported: Mutex<ReportedModels>,
    /// Token usage state by native thread (`turnTokenUsageByThread`).
    usage: Mutex<HashMap<String, codex_adapter::TurnTokenUsageState>>,
    /// Native subagents of every thread on this app-server (`subagentThreads`).
    subagents: Mutex<Registry>,
    /// The root native thread each native subagent thread reports through.
    child_roots: Mutex<HashMap<String, String>>,
    /// The last root turn per root native thread: subagent work that outlives it still reports
    /// through it (subagent contexts stay in `activeTurns` after their parent turn ends).
    last_roots: Mutex<HashMap<String, LastRoot>>,
    /// MCP servers that failed to start and no turn has shown yet, by native thread
    /// (`mcpStartupFailures`).
    mcp_failures: Mutex<HashMap<String, Vec<McpStartupFailure>>>,
    /// Completed root turns whose commands or persistent tools still run, by native turn
    /// (`settledTurns`).
    settled_turns: Mutex<HashMap<String, SettledTurn>>,
    /// The `additionalContext` each native thread was last sent (`additionalContextByThread`).
    contexts: Mutex<HashMap<String, Value>>,
    /// Native threads whose compaction dropped that context (`threadsAwaitingContextRestore`).
    compacted: Mutex<HashSet<String>>,
    /// Codex keeps the context in the compacted history since 0.171.
    keeps_context: bool,
    last_activity: Mutex<tokio::time::Instant>,
}

impl CodexSession {
    /// `restoreAdditionalContext`: older Codex drops T3's context when it compacts and resends it
    /// only once it changes. It goes back after the turn: items added during one sample again.
    fn restore_context(self: &Arc<Self>, method: &str, params: &Value) {
        let Some(thread) = params["threadId"].as_str() else {
            return;
        };
        if method == "item/completed" && params["item"]["type"] == "contextCompaction" {
            lock(&self.compacted).insert(thread.to_owned());
        }
        if method != "turn/completed" || !lock(&self.compacted).remove(thread) || self.keeps_context
        {
            return;
        }
        let Some(context) = lock(&self.contexts).get(thread).cloned() else {
            return;
        };
        let items: Vec<Value> = context
            .as_object()
            .into_iter()
            .flatten()
            .map(|(key, entry)| {
                let (role, text) = if entry["kind"] == "untrusted" {
                    ("user", external(key, &entry["value"]))
                } else {
                    let text = entry["value"].as_str().unwrap_or_default();
                    ("developer", format!("<{key}>{text}</{key}>"))
                };
                json!({"type": "message", "role": role,
                    "content": [{"type": "input_text", "text": text}]})
            })
            .collect();
        let session = self.clone();
        let params = json!({"threadId": thread, "items": items});
        tokio::spawn(async move {
            let restored = session.client.request("thread/inject_items", params);
            if !matches!(
                tokio::time::timeout(Duration::from_secs(10), restored).await,
                Ok(Ok(_))
            ) {
                eprintln!("provider: codex context not restored after compaction");
            }
        });
    }
}

struct SettledTurn {
    native_thread_id: String,
    turn: CodexTurn,
    /// Commands settled as cancelled because their shell had exited: a late result still lands
    /// (`unknownOutcomeCommandItemsByTurn`).
    unknown: HashSet<String>,
    /// Commands whose end already woke the thread (`offeredContinuationItemsByTurn`).
    offered: HashSet<String>,
}

struct McpStartupFailure {
    server: String,
    message: String,
    sign_in: bool,
}

/// A root native thread's last turn and how it ended, once it has.
type LastRoot = (Parent, Tag, Option<&'static str>);

/// The models Codex reports per native thread (`subagentSelections`). A reroute names one turn;
/// until new settings arrive, the thread's model is unknown.
#[derive(Default)]
struct ReportedModels {
    threads: HashMap<String, String>,
    rerouted_turns: HashMap<String, String>,
    rerouted_threads: HashSet<String>,
}

impl ReportedModels {
    fn settings(&mut self, native_thread_id: &str, model: Option<&str>) {
        self.rerouted_threads.remove(native_thread_id);
        self.set(native_thread_id, model);
    }

    fn set(&mut self, native_thread_id: &str, model: Option<&str>) {
        if let Some(model) = model.map(str::trim).filter(|model| !model.is_empty()) {
            self.threads
                .insert(native_thread_id.to_owned(), model.to_owned());
        }
    }

    fn on_notification(&mut self, method: &str, params: &Value) {
        let thread = params["threadId"].as_str().unwrap_or_default();
        match method {
            "thread/settings/updated" => {
                self.settings(thread, params["threadSettings"]["model"].as_str());
            }
            "model/rerouted" => {
                let to_model = params["toModel"].as_str().unwrap_or_default();
                self.rerouted_turns.insert(
                    params["turnId"].as_str().unwrap_or_default().to_owned(),
                    to_model.to_owned(),
                );
                self.rerouted_threads.insert(thread.to_owned());
                self.set(thread, Some(to_model));
            }
            _ => {}
        }
    }

    /// `reportedTurnModel`.
    fn turn_model(&mut self, native_thread_id: &str, native_turn_id: &str) -> Option<String> {
        if let Some(rerouted) = self.rerouted_turns.remove(native_turn_id) {
            return Some(rerouted);
        }
        if self.rerouted_threads.contains(native_thread_id) {
            return None;
        }
        self.threads.get(native_thread_id).cloned()
    }
}

/// What `startupPhase` describes (`currentStartupPhase`): a thread resuming, else the latest
/// thread whose MCP servers are still starting before its first turn opens.
#[derive(Default)]
struct PhaseState {
    app_by_native: HashMap<String, String>,
    /// Native threads with MCP servers still starting, in insertion order.
    starting: Vec<(String, HashSet<String>)>,
    resuming: Vec<String>,
    /// Native threads with an open turn.
    open: HashSet<String>,
    reported: Option<(&'static str, String)>,
}

impl PhaseState {
    fn current(&self) -> Option<(&'static str, String)> {
        if let Some(thread) = self.resuming.last() {
            return Some(("resume", thread.clone()));
        }
        self.starting.iter().rev().find_map(|(native, _)| {
            self.app_by_native
                .get(native)
                .map(|thread| ("mcp", thread.clone()))
        })
    }

    fn forget_starting(&mut self, native: &str) {
        self.starting.retain(|(starting, _)| starting != native);
    }
}

struct ActiveTurn {
    thread_id: String,
    interrupt: mpsc::UnboundedSender<()>,
    pending: Mutex<HashMap<String, Pending>>,
    native_thread_id: String,
    native_turn_id: String,
    instance_id: String,
    model: String,
    /// Steers Codex acknowledged but has not recorded, by the client id sent with each.
    steers: Mutex<HashSet<String>>,
    /// Steer status changes, written in order with the turn's own events.
    steer_updates: mpsc::UnboundedSender<SteerUpdate>,
}

struct SteerUpdate {
    message_id: String,
    status: &'static str,
    written: tokio::sync::oneshot::Sender<()>,
}

impl ActiveTurn {
    async fn steer_status(&self, message_id: &str, status: &'static str) {
        let (written, done) = tokio::sync::oneshot::channel();
        let update = SteerUpdate {
            message_id: message_id.to_owned(),
            status,
            written,
        };
        if self.steer_updates.send(update).is_ok() {
            let _ = done.await;
        }
    }
}

#[derive(Default)]
pub struct Sessions {
    by_instance: tokio::sync::Mutex<HashMap<String, Arc<CodexSession>>>,
    /// The startup failure each native thread last showed per MCP server
    /// (`shownMcpStartupFailures`); it outlives the app-server.
    shown_mcp_failures: Mutex<HashMap<String, HashMap<String, String>>>,
}

impl Sessions {
    fn note_mcp_startup(&self, session: &CodexSession, params: &Value) {
        let (Some(native), Some(server)) =
            (str_field(params, "threadId"), str_field(params, "name"))
        else {
            return;
        };
        let mut failures = lock(&session.mcp_failures);
        let known = failures.entry(native.to_owned()).or_default();
        if params["status"] == "failed" {
            let error = params["error"].as_str().unwrap_or_default();
            let failure = McpStartupFailure {
                server: server.to_owned(),
                message: Some(error.trim())
                    .filter(|text| !text.is_empty())
                    .map_or_else(
                        || format!("MCP server {server} failed to start."),
                        str::to_owned,
                    ),
                // Codex names an expired sign-in, but a missing one only in its text.
                sign_in: params["failureReason"] == "reauthenticationRequired"
                    || error.contains("mcp login"),
            };
            match known.iter_mut().find(|entry| entry.server == server) {
                Some(entry) => *entry = failure,
                None => known.push(failure),
            }
            return;
        }
        known.retain(|entry| entry.server != server);
        if params["status"] == "ready"
            && let Some(shown) = lock(&self.shown_mcp_failures).get_mut(native)
        {
            shown.remove(server);
        }
    }

    /// `emitMcpStartupFailures`: the failures this thread has not shown yet, as notices.
    fn mcp_notices(
        &self,
        session: &CodexSession,
        native_thread_id: &str,
        settings: &Map<String, Value>,
        turn: &mut CodexTurn,
    ) -> Vec<Event> {
        let Some(failures) = lock(&session.mcp_failures).remove(native_thread_id) else {
            return Vec::new();
        };
        let mut all_shown = lock(&self.shown_mcp_failures);
        let shown = all_shown.entry(native_thread_id.to_owned()).or_default();
        let listed = |key: &str, server: &str| {
            settings
                .get(key)
                .and_then(Value::as_array)
                .is_some_and(|names| names.iter().any(|name| name == server))
        };
        failures
            .into_iter()
            .filter_map(|failure| {
                if shown.get(&failure.server) == Some(&failure.message)
                    || (failure.sign_in
                        && (listed("dismissedMcpSignIns", &failure.server)
                            || listed("disabledAgentMcpServers", &failure.server)))
                {
                    return None;
                }
                shown.insert(failure.server.clone(), failure.message.clone());
                Some(turn.mcp_startup_notice(&failure.server, &failure.message, failure.sign_in))
            })
            .collect()
    }
}

impl CodexSession {
    /// Routes a native subagent's traffic through its root thread from the moment its parent
    /// reports it, and keeps the selections Codex reports before a child registers.
    fn note_children(&self, method: &str, params: &Value) {
        let thread = params["threadId"].as_str().unwrap_or_default();
        match method {
            "item/started" | "item/completed" => {
                let item = &params["item"];
                let children: Vec<String> = match item["type"].as_str() {
                    Some("subAgentActivity")
                        if matches!(item["kind"].as_str(), Some("started" | "interacted")) =>
                    {
                        item["agentThreadId"]
                            .as_str()
                            .map(str::to_owned)
                            .into_iter()
                            .collect()
                    }
                    Some("collabAgentToolCall") => item["receiverThreadIds"]
                        .as_array()
                        .map(|ids| {
                            ids.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default(),
                    _ => Vec::new(),
                };
                if children.is_empty() {
                    return;
                }
                let mut roots = lock(&self.child_roots);
                let root = roots
                    .get(thread)
                    .cloned()
                    .unwrap_or_else(|| thread.to_owned());
                for child in children {
                    if child != root {
                        roots.entry(child).or_insert_with(|| root.clone());
                    }
                }
            }
            // A turn's usage reports can follow its turn/started at once, before its task runs.
            "turn/started" => {
                lock(&self.usage)
                    .entry(thread.to_owned())
                    .or_default()
                    .begin(params["turn"]["id"].as_str().unwrap_or_default());
            }
            "thread/settings/updated" | "model/rerouted" => {
                let mut registry = lock(&self.subagents);
                if registry.subagents.contains_key(thread) {
                    return;
                }
                let tag = Tag {
                    run_id: String::new(),
                    root_node_id: String::new(),
                    instance_id: String::new(),
                };
                if method == "model/rerouted" {
                    registry.update_selection(thread, params["toModel"].as_str(), None, None, &tag);
                } else {
                    let settings = &params["threadSettings"];
                    registry.update_selection(
                        thread,
                        settings["model"].as_str(),
                        settings.get("effort").map(Value::as_str),
                        settings.get("serviceTier").map(Value::as_str),
                        &tag,
                    );
                }
            }
            _ => {}
        }
    }

    /// Forgets a reverted thread's token usage baseline.
    /// Live output bypasses persistence (`command_output.delta`); background commands stream
    /// after their turn settled too. `root_thread` is the running root turn's app thread.
    fn output_delta(&self, providers: &Providers, params: &Value, root_thread: Option<&str>) {
        let turn = params["turnId"].as_str().unwrap_or_default();
        let thread = self.turn_thread(turn).or_else(|| {
            root_thread
                .filter(|_| !lock(&self.subagents).turns.contains_key(turn))
                .map(str::to_owned)
        });
        if let (Some(thread), Some(item), Some(delta)) =
            (thread, params["itemId"].as_str(), params["delta"].as_str())
        {
            providers
                .command_output
                .append(&thread, &codex_adapter::turn_item_id(item), delta);
        }
    }

    /// The app thread a live or settled native turn projects into.
    fn turn_thread(&self, native_turn_id: &str) -> Option<String> {
        if let Some(child) = lock(&self.subagents).turns.get(native_turn_id) {
            return Some(child.turn.ctx.thread_id.clone());
        }
        if let Some(settled) = lock(&self.settled_turns).get(native_turn_id) {
            return Some(settled.turn.ctx.thread_id.clone());
        }
        lock(&self.last_roots)
            .values()
            .find(|(root, ..)| root.native_turn_id == native_turn_id)
            .map(|(root, ..)| root.thread_id.clone())
    }

    pub(crate) fn forget_usage(&self, native_thread_id: &str) {
        lock(&self.usage).remove(native_thread_id);
    }

    pub(crate) fn client(&self) -> Arc<AcpClient> {
        self.client.clone()
    }

    /// `applyThreadName`: names the native thread unless it already has this name. A failed
    /// rename is forgotten so the next turn sends it again.
    async fn apply_thread_name(&self, native_thread_id: &str, name: &str) {
        if lock(&self.names).get(native_thread_id).map(String::as_str) == Some(name) {
            return;
        }
        let renamed = tokio::time::timeout(
            Duration::from_secs(10),
            self.client.request(
                "thread/name/set",
                json!({"name": name, "threadId": native_thread_id}),
            ),
        )
        .await;
        let mut names = lock(&self.names);
        if matches!(renamed, Ok(Ok(_))) {
            names.insert(native_thread_id.to_owned(), name.to_owned());
        } else {
            names.remove(native_thread_id);
        }
    }

    /// The resume a rewind does when the thread is not loaded (`resumeNativeThread` with
    /// `excludeTurns`): no cwd or model, so Codex keeps the thread's saved ones; the user's MCP
    /// servers come from the saved cwd. It does not count as a load for the next turn, which
    /// resumes again with the run's settings.
    pub(crate) async fn resume_for_rewind(
        &self,
        providers: &Providers,
        thread_id: &str,
        native_thread_id: &str,
        saved_cwd: Option<&str>,
    ) -> Result<(), ProviderError> {
        let mut params = json!({"includeLayers": false});
        if let Some(cwd) = saved_cwd {
            params["cwd"] = json!(cwd);
        }
        let codex_config = self
            .client
            .request("config/read", params)
            .await
            .map(|result| result["config"].clone())
            .unwrap_or(Value::Null);
        let mcp = providers.mcp.read(thread_id);
        self.client
            .request(
                "thread/resume",
                json!({
                    "threadId": native_thread_id,
                    "config": thread_config(thread_id, None, &codex_config, mcp.as_ref()),
                    "excludeTurns": true,
                }),
            )
            .await?;
        Ok(())
    }
}

impl Sessions {
    async fn find(&self, provider_session_id: &str) -> Option<Arc<CodexSession>> {
        self.by_instance
            .lock()
            .await
            .values()
            .find(|session| session.provider_session_id == provider_session_id)
            .cloned()
    }

    pub async fn is_live(&self, provider_session_id: &str) -> bool {
        self.find(provider_session_id).await.is_some()
    }

    pub async fn live_ids(&self) -> Vec<String> {
        self.by_instance
            .lock()
            .await
            .values()
            .map(|session| session.provider_session_id.clone())
            .collect()
    }

    /// `steerTurn`: `turn/steer` into the running turn; `None` when the session is not Codex's.
    pub async fn steer(
        &self,
        providers: &Providers,
        provider_session_id: &str,
        provider_turn_id: &str,
        message: &super::SteerMessage,
    ) -> Option<Result<(), String>> {
        let session = self.find(provider_session_id).await?;
        let failure = || {
            format!(
                "Failed to steer active run {provider_turn_id} on codex provider thread {}.",
                message.provider_thread_id
            )
        };
        let active = lock(&session.turns).get(provider_turn_id).cloned();
        let Some(active) = active else {
            return Some(Err(failure()));
        };
        if let Some(tier) = service_tier(message.model_selection.as_ref()) {
            // A tier Codex refuses leaves the turn on its current one.
            let _ = session
                .client
                .request(
                    "thread/settings/update",
                    json!({"threadId": active.native_thread_id, "serviceTier": tier}),
                )
                .await;
        }
        let Ok(input) = codex_input(
            providers,
            &message.attachments,
            &active.instance_id,
            &active.model,
            &message.text,
        ) else {
            return Some(Err(failure()));
        };
        // `turn/steer` takes no `additionalContext`, so app notes go as quoted user input.
        let notes = super::app_context::of_thread(providers, &active.thread_id).await;
        let unsent = {
            let contexts = lock(&session.contexts);
            let sent = contexts
                .get(&active.native_thread_id)
                .unwrap_or(&Value::Null);
            super::app_context::untrusted(&notes, sent)
        };
        let input = if unsent.is_empty() {
            input
        } else {
            let texts = unsent.iter().map(
                |(key, entry)| json!({"type": "text", "text": external(key, &entry["value"])}),
            );
            texts
                .chain(input.as_array().cloned().unwrap_or_default())
                .collect()
        };
        // Register before sending: Codex can record the steer before it answers the request.
        let client_id = message.message_id.clone();
        lock(&active.steers).insert(client_id.clone());
        active.steer_status(&client_id, "pending").await;
        let sent = session
            .client
            .request(
                "turn/steer",
                json!({
                    "clientUserMessageId": client_id,
                    "expectedTurnId": active.native_turn_id,
                    "input": input,
                    "threadId": active.native_thread_id,
                }),
            )
            .await;
        if sent.is_err() {
            // A steer Codex did not take is not waiting to be read; the caller handles the failure.
            if lock(&active.steers).remove(&client_id) {
                active.steer_status(&client_id, "completed").await;
            }
            return Some(Err(failure()));
        }
        if !unsent.is_empty() {
            let mut contexts = lock(&session.contexts);
            let sent = contexts
                .entry(active.native_thread_id.clone())
                .or_insert_with(|| json!({}));
            if let Some(sent) = sent.as_object_mut() {
                sent.extend(unsent);
            }
        }
        Some(Ok(()))
    }

    /// Delivers an answer; `false` when the session is not a Codex session.
    pub async fn respond(
        &self,
        approvals: &ApprovalRequests,
        provider_session_id: &str,
        request_id: &str,
        decision: Option<&str>,
        answers: Option<&Map<String, Value>>,
    ) -> Result<bool, ProviderError> {
        let Some(session) = self.find(provider_session_id).await else {
            return Ok(false);
        };
        let turns: Vec<Arc<ActiveTurn>> = lock(&session.turns).values().cloned().collect();
        let late = lock(&session.late_pending).remove(request_id);
        if let Some((pending, _)) = late {
            let result = codex_adapter::answer_result(&pending, decision, answers);
            leave_answer(approvals, &pending, &result);
            session
                .client
                .respond(pending.transport_id.clone(), result)
                .await?;
            return Ok(true);
        }
        for turn in turns {
            let pending = lock(&turn.pending).remove(request_id);
            if let Some(pending) = pending {
                let result = codex_adapter::answer_result(&pending, decision, answers);
                leave_answer(approvals, &pending, &result);
                session
                    .client
                    .respond(pending.transport_id.clone(), result)
                    .await?;
                return Ok(true);
            }
        }
        Err(failed(format!(
            "Runtime request {request_id} is not pending."
        )))
    }

    /// `interruptTurn`. A Stop after the turn ended reaches the commands it left running.
    pub async fn interrupt(
        &self,
        engine: &crate::orchestration::engine::Engine,
        provider_session_id: &str,
        provider_thread_id: &str,
        provider_turn_id: &str,
    ) -> bool {
        let Some(session) = self.find(provider_session_id).await else {
            return false;
        };
        if let Some(turn) = lock(&session.turns).get(provider_turn_id) {
            let _ = turn.interrupt.send(());
            return true;
        }
        let settled: Vec<(String, String, Vec<String>)> = {
            let mut turns = lock(&session.settled_turns);
            turns
                .iter_mut()
                .filter(|(_, settled)| settled.turn.ctx.provider_thread_id == provider_thread_id)
                .map(|(native_turn, settled)| {
                    let commands = settled.turn.running_commands();
                    // A command Stop ended does not wake the thread.
                    settled
                        .offered
                        .extend(commands.iter().map(|(id, _)| id.clone()));
                    (
                        native_turn.clone(),
                        settled.native_thread_id.clone(),
                        settled.turn.terminals(),
                    )
                })
                .collect()
        };
        for (native_turn, native_thread, terminals) in settled {
            interrupt_lineage(&session, &native_thread).await;
            end_terminals(&session, &native_thread, terminals).await;
            // The settle that follows this Stop writes the commands' items.
            let ended = {
                let mut turns = lock(&session.settled_turns);
                let Some(settled) = turns.get_mut(&native_turn) else {
                    continue;
                };
                let running: Vec<String> = settled
                    .turn
                    .running_commands()
                    .into_iter()
                    .map(|(id, _)| id)
                    .collect();
                let events = settled.turn.close_commands(&running, "interrupted");
                if !settled.turn.has_background_work() && settled.unknown.is_empty() {
                    turns.remove(&native_turn);
                }
                events
            };
            let nodes = ended
                .into_iter()
                .filter(|event| event.kind == "node.updated")
                .collect();
            let _ = write_by_thread(engine, nodes).await;
        }
        true
    }

    /// Server shutdown: every app-server is stopped and its session recorded `stopped` on each
    /// thread it served (`ProviderSessionManager` stops every session it holds).
    pub async fn shutdown(&self) {
        let sessions: Vec<Arc<CodexSession>> = self
            .by_instance
            .lock()
            .await
            .drain()
            .map(|(_, s)| s)
            .collect();
        for session in sessions {
            session.client.shutdown(Duration::from_secs(2)).await;
            lock(&session.mcp).clear();
        }
    }

    /// `closeInstance`: the instance's shared app-server stops; its id, for the release records.
    pub async fn release_instance(&self, instance_id: &str) -> Vec<String> {
        let Some(session) = self.by_instance.lock().await.remove(instance_id) else {
            return Vec::new();
        };
        session.client.shutdown(Duration::from_secs(2)).await;
        lock(&session.mcp).clear();
        vec![session.provider_session_id.clone()]
    }

    /// `provider-session.detach` for one thread of the shared app-server: the thread is unloaded
    /// (`unloadThread`); its MCP credential stays with the live app-server unless revoked.
    pub async fn detach(&self, provider_session_id: &str, thread_id: &str, revoke: bool) -> bool {
        let Some(session) = self.find(provider_session_id).await else {
            return false;
        };
        if revoke {
            lock(&session.mcp).remove(thread_id);
        }
        let native = lock(&session.phase)
            .app_by_native
            .iter()
            .find(|(_, app)| *app == thread_id)
            .map(|(native, _)| native.clone());
        if let Some(native) = native {
            session.unload(&native, thread_id).await;
        }
        true
    }
}

/// The models the last status probe found, for default option values.
fn cached_models(providers: &Providers, instance_id: &str) -> Vec<Value> {
    super::status::cached_snapshot(&providers.engine().config.caches_dir(), instance_id)
        .and_then(|snapshot| snapshot["models"].as_array().cloned())
        .unwrap_or_default()
}

/// `codexReasoningEffort`: the selected effort, else the model's catalog default.
fn reasoning_effort(start: &RunStartContext, models: &[Value]) -> Option<String> {
    if let Some(effort) = start
        .model_option("reasoningEffort")
        .and_then(Value::as_str)
    {
        return Some(effort.to_owned());
    }
    let model = start.model();
    models
        .iter()
        .find(|candidate| candidate["slug"] == model)
        .and_then(|candidate| {
            candidate["capabilities"]["optionDescriptors"]
                .as_array()?
                .iter()
                .find(|descriptor| descriptor["id"] == "reasoningEffort")?["currentValue"]
                .as_str()
                .map(str::to_owned)
        })
        .or_else(|| model.contains("astra").then(|| "medium".to_owned()))
}

pub(crate) async fn open_session(
    providers: &Arc<Providers>,
    instance_id: &str,
    cwd: &str,
    model: &str,
) -> Result<Arc<CodexSession>, ProviderError> {
    let mut sessions = providers.codex.by_instance.lock().await;
    if let Some(session) = sessions.get(instance_id) {
        *lock(&session.last_activity) = tokio::time::Instant::now();
        return Ok(session.clone());
    }
    let launch = launch(&instance_entry(&providers.engine().config, instance_id));
    let server_cwd = providers.engine().config.cwd.clone();
    let (client, mut inbound) = AcpClient::spawn_with(&Spawn {
        command: &launch.binary,
        args: &launch.args,
        cwd: &server_cwd,
        env: launch.env,
        env_remove: Vec::new(),
        jsonrpc_member: false,
        log_label: "codex app-server",
    })?;
    let initialized = tokio::time::timeout(
        Duration::from_secs(120),
        client.request("initialize", initialize_params(true)),
    )
    .await
    .map_err(|_| {
        ProviderError::Known(
            "Codex app-server did not answer initialize within 2 minutes.".to_owned(),
        )
    })?;
    if let Err(super::acp::AcpError::Closed) = &initialized {
        return Err(ProviderError::Known(format!(
            "The provider session could not be opened: the {}",
            client.exit_reason().await
        )));
    }
    let initialized = initialized?;
    if let Some(broken) = agent_version(&initialized)
        .and_then(|version| super::status::broken_version("codex", "Codex", version))
    {
        client.kill().await;
        return Err(ProviderError::Known(broken));
    }
    client.notify("initialized", Value::Null).await?;
    let now = now_iso();
    let provider_session_id = super::session_id_for("codex", instance_id, "");
    let session = Arc::new(CodexSession {
        client,
        provider_session_id: provider_session_id.clone(),
        payload: Mutex::new(json!({
            "id": provider_session_id,
            "driver": "codex",
            "providerInstanceId": instance_id,
            "status": "ready",
            "cwd": cwd,
            "model": model,
            "capabilities": capabilities(),
            "createdAt": now,
            "updatedAt": now,
            "lastError": null,
        })),
        routes: Mutex::new(HashMap::new()),
        late_pending: Mutex::new(HashMap::new()),
        bound: Mutex::new(Vec::new()),
        phase: Mutex::new(PhaseState::default()),
        loaded: Mutex::new(HashSet::new()),
        names: Mutex::new(HashMap::new()),
        turns: Mutex::new(HashMap::new()),
        thread_turns: Mutex::new(HashMap::new()),
        mcp: Mutex::new(HashMap::new()),
        reported: Mutex::new(ReportedModels::default()),
        usage: Mutex::new(HashMap::new()),
        subagents: Mutex::new(Registry::default()),
        child_roots: Mutex::new(HashMap::new()),
        last_roots: Mutex::new(HashMap::new()),
        mcp_failures: Mutex::default(),
        settled_turns: Mutex::new(HashMap::new()),
        contexts: Mutex::default(),
        compacted: Mutex::default(),
        keeps_context: keeps_context(&initialized),
        last_activity: Mutex::new(tokio::time::Instant::now()),
    });
    let routed = Arc::downgrade(&session);
    let weak_providers = Arc::downgrade(providers);
    let instance = instance_id.to_owned();
    tokio::spawn(async move {
        while let Some(message) = inbound.recv().await {
            let Some(session) = routed.upgrade() else {
                break;
            };
            // An unload's own answer is not activity.
            if !matches!(&message, Inbound::Notification { method, .. } if method == "thread/closed")
            {
                *lock(&session.last_activity) = tokio::time::Instant::now();
            }
            let thread_id = match &message {
                Inbound::Notification { params, .. } | Inbound::Request { params, .. } => {
                    params["threadId"]
                        .as_str()
                        .or_else(|| params["thread"]["id"].as_str())
                        .map(str::to_owned)
                }
                Inbound::Exited => None,
                Inbound::Response { .. } | Inbound::CaughtUp(_) => continue,
            };
            if let Inbound::Notification { method, params } = &message
                && method == "mcpServer/startupStatus/updated"
            {
                let events = session.on_mcp_startup(params);
                if let Some(providers) = weak_providers.upgrade() {
                    let _ = write_by_thread(providers.engine(), events).await;
                    providers.codex.note_mcp_startup(&session, params);
                }
                // The turn shows the failure among its own rows.
                if params["status"] == "failed"
                    && let Some(route) =
                        lock(&session.routes).get(params["threadId"].as_str().unwrap_or_default())
                {
                    let _ = route.send(message);
                }
                continue;
            }
            // Live output bypasses persistence; background commands stream after settlement too.
            if let Inbound::Notification { method, params } = &message
                && method == "item/commandExecution/outputDelta"
            {
                if let Some(providers) = weak_providers.upgrade()
                    && let Some(thread) =
                        session.turn_thread(params["turnId"].as_str().unwrap_or_default())
                    && let (Some(item), Some(delta)) =
                        (params["itemId"].as_str(), params["delta"].as_str())
                {
                    providers.command_output.append(
                        &thread,
                        &codex_adapter::turn_item_id(item),
                        delta,
                    );
                }
                continue;
            }
            if let Inbound::Notification { method, params } = &message {
                session.note_children(method, params);
                lock(&session.reported).on_notification(method, params);
                if method == "thread/tokenUsage/updated" {
                    let thread = params["threadId"].as_str().unwrap_or_default();
                    lock(&session.usage)
                        .entry(thread.to_owned())
                        .or_default()
                        .accumulate(
                            params["turnId"].as_str().unwrap_or_default(),
                            &params["tokenUsage"],
                        );
                }
            }
            if matches!(message, Inbound::Exited) {
                for (_, route) in lock(&session.routes).drain() {
                    let _ = route.send(Inbound::Exited);
                }
                // Credentials end with the process that held them.
                lock(&session.mcp).clear();
                lock(&session.settled_turns).clear();
                break;
            }
            if let Inbound::Notification { method, params } = &message {
                session.restore_context(method, params);
            }
            if let Inbound::Notification { method, params } = &message
                && let Some(providers) = weak_providers.upgrade()
                && settled_item(&providers, &session, method, params).await
            {
                continue;
            }
            let route = thread_id.and_then(|id| {
                let root = lock(&session.child_roots).get(&id).cloned();
                let routes = lock(&session.routes);
                routes
                    .get(&id)
                    .or_else(|| root.and_then(|root| routes.get(&root)))
                    .cloned()
            });
            let message = match route {
                Some(route) => match route.send(message) {
                    Ok(()) => continue,
                    Err(mpsc::error::SendError(message)) => message,
                },
                None => message,
            };
            match message {
                Inbound::Request { id, method, params } => {
                    let handled = match weak_providers.upgrade() {
                        Some(providers) => {
                            late_request(&providers, &session, id.clone(), &method, &params).await
                        }
                        None => false,
                    };
                    if !handled {
                        let _ = session
                            .client
                            .respond_error(
                                id,
                                -32000,
                                "No T3 Code turn is waiting for this request.",
                            )
                            .await;
                    }
                }
                Inbound::Notification { method, params } => {
                    if let Some(providers) = weak_providers.upgrade() {
                        late_notification(&providers, &session, &method, &params).await;
                    }
                }
                _ => {}
            }
        }
        // The app-server exited: forget it so the next turn starts another.
        if let (Some(providers), Some(session)) = (weak_providers.upgrade(), routed.upgrade()) {
            let mut sessions = providers.codex.by_instance.lock().await;
            if !sessions
                .get(&instance)
                .is_some_and(|live| Arc::ptr_eq(live, &session))
            {
                return;
            }
            sessions.remove(&instance);
            drop(sessions);
            if providers.closing.load(Ordering::SeqCst) {
                return;
            }
            let message = format!(
                "The provider event stream closed unexpectedly: the {}",
                session.client.exit_reason().await
            );
            let now = now_iso();
            let payload = {
                let mut payload = lock(&session.payload);
                payload["status"] = json!("error");
                payload["lastError"] = json!(message);
                payload["updatedAt"] = json!(now);
                payload.clone()
            };
            let bound = lock(&session.bound).clone();
            let events = bound
                .iter()
                .map(|thread| {
                    Event::new(thread, "provider-session.updated", &now, payload.clone())
                        .driver(Some("codex"))
                        .instance(Some(&instance))
                })
                .collect();
            let _ = write_by_thread(providers.engine(), events).await;
        }
    });
    sessions.insert(instance_id.to_owned(), session.clone());
    Ok(session)
}

/// The base `thread/start`/`thread/resume` config (`codexThreadRuntimeParams`).
fn thread_config(
    thread_id: &str,
    effort: Option<&str>,
    codex_config: &Value,
    mcp: Option<&McpProviderSessionConfig>,
) -> Map<String, Value> {
    let mcp_config = t3_mcp_config(mcp);
    let mut config = Map::new();
    config.insert("tools.update_plan.enabled".into(), json!(true));
    config.insert("mcp_optional_startup_grace_ms".into(), json!(10000));
    config.insert(
        "features.concurrent_reasoning_summaries".into(),
        json!(true),
    );
    if let Some(effort) = effort {
        config.insert("model_reasoning_effort".into(), json!(effort));
    }
    config.insert(
        "shell_environment_policy.set.T3CODE_THREAD_ID".into(),
        json!(thread_id),
    );
    // User stdio MCP servers see the thread too. Codex splits override keys on every dot, and
    // may apply overlapping parent and child overrides in either order.
    for (name, server) in codex_config["mcp_servers"]
        .as_object()
        .into_iter()
        .flatten()
    {
        if !name.contains('.')
            && server.get("command").is_some_and(Value::is_string)
            && !mcp_config.contains_key(&format!("mcp_servers.{name}"))
        {
            config.insert(
                format!("mcp_servers.{name}.env.T3CODE_THREAD_ID"),
                json!(thread_id),
            );
        }
    }
    let defined = |name: &str| {
        !name.contains('.')
            && codex_config["mcp_servers"]
                .get(name)
                .is_some_and(Value::is_object)
    };
    let tools = mcp.map(|session| &session.tools);
    // A partial entry for a server Codex has no definition of fails the thread, so only the names
    // its config defines are switched off.
    let switched_off: Vec<String> = tools
        .map(|tools| tools.disabled_agent_mcp_servers.clone())
        .unwrap_or_default()
        .into_iter()
        .filter(|name| defined(name) && !mcp_config.contains_key(&format!("mcp_servers.{name}")))
        .collect();
    config.extend(mcp_config);
    for name in switched_off {
        config.insert(format!("mcp_servers.{name}.enabled"), json!(false));
    }
    // Thread config is Codex's session-flags layer, which its skill rules read alongside the
    // user's config.toml; a later name rule wins.
    if let Some(tools) = tools.filter(|tools| !tools.disabled_skills.is_empty()) {
        config.insert(
            "skills".into(),
            json!({"config": tools.disabled_skills.iter()
                .map(|name| json!({"name": name, "enabled": false}))
                .collect::<Vec<_>>()}),
        );
    }
    config
}

/// `wavBytes`: a dragged WAV's size, or 0 when it is not a complete RIFF/WAVE file.
fn wav_bytes(path: &std::path::Path) -> u64 {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(path) else {
        return 0;
    };
    let size = file.metadata().map_or(0, |meta| meta.len());
    let mut header = [0u8; 12];
    if size <= 44 || file.read_exact(&mut header).is_err() {
        return 0;
    }
    if &header[0..4] != b"RIFF" || &header[8..12] != b"WAVE" {
        return 0;
    }
    // Streaming encoders can leave the RIFF length unknown.
    let length = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    if length == u32::MAX || u64::from(length) + 8 <= size {
        size
    } else {
        0
    }
}

/// `toCodexInput`: the text with attachment paths, each native image as a data URL, and WAV
/// files as local audio when the model takes audio (all of it only within 50 MiB).
/// `getCodexServiceTierOptionValue`.
fn service_tier(selection: Option<&Value>) -> Option<String> {
    let options = selection?["options"].as_array()?;
    let option = |id: &str| {
        options
            .iter()
            .find(|option| option["id"] == id)
            .map(|option| &option["value"])
    };
    if let Some(tier) = option("serviceTier").and_then(Value::as_str) {
        return Some(tier.to_owned());
    }
    (option("fastMode").and_then(Value::as_bool) == Some(true)).then(|| "fast".to_owned())
}

fn codex_input(
    providers: &Providers,
    attachments: &[Value],
    instance_id: &str,
    model: &str,
    text: &str,
) -> Result<Value, String> {
    use super::attachments as files;
    let dir = providers.engine().config.attachments_dir();
    let mut items = Vec::new();
    let text = files::text_with_paths(
        &super::cursor_skills::codex_skill_mention_text(text),
        attachments,
        &dir,
    );
    if !text.is_empty() {
        items.push(json!({"text": text, "type": "text"}));
    }
    let mut send_audio: Option<bool> = None;
    let mut audio_bytes = 0u64;
    for attachment in attachments {
        if files::is_native_image(attachment) {
            let image = files::read_image(&dir, attachment).map_err(|error| error.detail(true))?;
            items.push(json!({
                "type": "image",
                "url": format!("data:{};base64,{}", image.mime_type, image.data),
            }));
            continue;
        }
        let name = str_field(attachment, "name").unwrap_or_default();
        if str_field(attachment, "type") != Some("file")
            || crate::host::assets::store::attachment_file_extension(name) != ".wav"
        {
            continue;
        }
        let audio = *send_audio.get_or_insert_with(|| {
            super::status::cached_snapshot(&providers.engine().config.caches_dir(), instance_id)
                .and_then(|snapshot| snapshot["models"].as_array().cloned())
                .is_some_and(|models| {
                    models.iter().any(|candidate| {
                        candidate["slug"] == model && candidate["supportsAudioInput"] == true
                    })
                })
        });
        if !audio {
            continue;
        }
        let Some(path) = files::resolve_path(&dir, attachment) else {
            continue;
        };
        let size = wav_bytes(&path);
        if size == 0 {
            continue;
        }
        audio_bytes += size;
        items.push(json!({"path": path, "type": "localAudio"}));
    }
    // Codex limits each local audio file to 50 MiB. Bound each request to that budget.
    if audio_bytes > 50 * 1024 * 1024 {
        items.retain(|item| item["type"] != "localAudio");
    }
    if items.is_empty() {
        return Err("Turn requires non-empty text or attachments.".to_owned());
    }
    Ok(Value::Array(items))
}

async fn config_read(client: &AcpClient, cwd: &str) -> Value {
    client
        .request("config/read", json!({"cwd": cwd, "includeLayers": false}))
        .await
        .map(|result| result["config"].clone())
        .unwrap_or(Value::Null)
}

const THREAD_IN_USE: &str = "This conversation is open in another Codex client, such as the Codex app, the Codex CLI, or an IDE extension. Codex lets one client write to a conversation at a time. Quit that client, then send your message again.";

/// What a thread that did not load shows: managed requirements and a dead app-server in T3's own
/// words, else Codex's.
async fn load_error(client: &AcpClient, error: super::acp::AcpError) -> String {
    static ACCESS: LazyLock<Regex> = LazyLock::new(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"invalid value for `(approval_policy|sandbox_mode)`: `([A-Za-z]{1,32})(?:\([^`]{0,512}\)| \{[^`]{0,512}\})?` is not in the allowed set ")
            .expect("a valid built-in pattern")
    });
    static PROFILE: LazyLock<Regex> = LazyLock::new(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"managed requirements do not allow `(:?[A-Za-z][A-Za-z0-9_-]{0,63})`")
            .expect("a valid built-in pattern")
    });
    match error {
        super::acp::AcpError::Closed => format!("The {}", client.exit_reason().await),
        super::acp::AcpError::Rpc { message, .. } => {
            if let Some(access) = ACCESS.captures(&message) {
                format!(
                    "Codex's managed requirements do not allow `{}` `{}`, which this thread's access mode uses. Switch the thread to an access mode the policy allows.",
                    &access[1], &access[2]
                )
            } else if let Some(profile) = PROFILE.captures(&message) {
                format!(
                    "Codex's managed requirements do not allow the `{}` permission profile, which this thread's access mode uses. Switch the thread to an access mode the policy allows.",
                    &profile[1]
                )
            } else {
                message
            }
        }
        error => error.to_string(),
    }
}

/// The `provider-turn.start` effect for a Codex run.
pub(crate) async fn start_turn(
    providers: &Arc<Providers>,
    mut start: RunStartContext,
    run_id: &str,
) -> Result<(), ProviderError> {
    let instance_id = start.instance_id().to_owned();
    let model = start.model().to_owned();
    let session = open_session(providers, &instance_id, &start.cwd, &model)
        .await
        .map_err(|error| {
            let id = super::session_id_for("codex", &instance_id, "");
            super::open_failure("codex", &id, error)
        })?;
    let client = session.client.clone();
    let models = cached_models(providers, &instance_id);
    let effort = reasoning_effort(&start, &models);

    let recorded = start.provider_thread["nativeThreadRef"]["nativeId"]
        .as_str()
        .map(str::to_owned);
    let attached = {
        let mut bound = lock(&session.bound);
        let attached = !bound.contains(&start.thread_id);
        if attached {
            bound.push(start.thread_id.clone());
        }
        attached
    };
    let write = |events: Vec<Event>| async {
        write_by_thread(providers.engine(), events)
            .await
            .map_err(|error| failed(error.to_string()))
    };
    if attached && let Some((credential, _)) = start.prepare_mcp(providers, false).await {
        let lease = providers.mcp.hold(&credential);
        lock(&session.mcp).insert(start.thread_id.clone(), lease);
    }
    providers.mcp.approvals.shows(&instance_id);
    let mcp = providers.mcp.read(&start.thread_id);
    if attached {
        let payload = lock(&session.payload).clone();
        write(vec![
            Event::new(
                &start.thread_id,
                "provider-session.attached",
                &now_iso(),
                payload,
            )
            .driver(Some("codex"))
            .instance(Some(&instance_id)),
        ])
        .await?;
    }
    let (route_tx, mut route_rx) = mpsc::unbounded_channel();
    // A fork's first run forks the source's Codex thread (`loadProviderThread`).
    let mut forked = None;
    if recorded.is_none()
        && let Some(fork) = start.native_fork.clone()
    {
        let attempt = if fork.eligible {
            Some(
                fork_native_thread(
                    &client,
                    &start,
                    &fork,
                    &model,
                    effort.as_deref(),
                    mcp.as_ref(),
                )
                .await,
            )
        } else {
            None
        };
        match attempt {
            Some(Ok(native)) => forked = Some((fork, native)),
            Some(Err(error)) => {
                // `ProviderAdapterForkThreadError` wraps the cause, so the notice names the thread.
                let failure = format!(
                    "Failed to fork codex provider thread {}.",
                    str_field(&fork.source_provider_thread, "id").unwrap_or_default()
                );
                if start.will_retry {
                    return Err(failed(format!("{failure} {error}")));
                }
                eprintln!("provider: Starting a native fork in a fresh native session: {error}");
                providers
                    .native_fork_fallback(&mut start, &fork, Some(failure))
                    .await?;
            }
            None => {
                providers
                    .native_fork_fallback(&mut start, &fork, None)
                    .await?;
            }
        }
    }
    let native_thread_id = match recorded {
        _ if forked.is_some() => forked
            .as_ref()
            .map(|(_, native)| native.clone())
            .unwrap_or_default(),
        Some(native) if lock(&session.loaded).contains(&native) => native,
        Some(native) => {
            let codex_config = config_read(&client, &start.cwd).await;
            let mut params = json!({
                "threadId": native,
                "excludeTurns": true,
                "config": thread_config(&start.thread_id, effort.as_deref(), &codex_config, mcp.as_ref()),
                "cwd": start.cwd,
                "model": model,
            });
            // Codex continues an active goal on load with the thread's last permissions, so a
            // restart continuation loads with the run's (`codexLoadPermissions`).
            if start.run.get("restartContinuationOfRunId").is_some() {
                let (approval, reviewer, sandbox) = turn_permissions(&start.runtime_mode);
                params["approvalsReviewer"] = json!(reviewer);
                params["approvalPolicy"] = approval;
                // A load takes a sandbox mode only; anything short of full access loads read-only.
                params["sandbox"] = json!(if sandbox["type"] == "dangerFullAccess" {
                    "danger-full-access"
                } else {
                    "read-only"
                });
            }
            {
                let mut phase = lock(&session.phase);
                phase
                    .app_by_native
                    .insert(native.clone(), start.thread_id.clone());
                phase.resuming.push(start.thread_id.clone());
            }
            write(session.report_phase()).await?;
            let resumed = client.request("thread/resume", params).await;
            lock(&session.phase)
                .resuming
                .retain(|thread| *thread != start.thread_id);
            write(session.report_phase()).await?;
            let resumed = match resumed {
                Ok(resumed) => resumed,
                // Another client is still writing to the thread: a fresh one would split it.
                Err(super::acp::AcpError::Rpc {
                    code: -32600,
                    message,
                    ..
                }) if message.contains("already has an active writer") => {
                    return Err(ProviderError::ThreadLoad(THREAD_IN_USE.to_owned()));
                }
                Err(error) => return Err(start.load_failure(load_error(&client, error).await)),
            };
            // A resume applies new settings without sending thread/settings/updated.
            if resumed["thread"]["id"].as_str() == Some(native.as_str()) {
                lock(&session.reported).settings(&native, resumed["model"].as_str());
            }
            native
        }
        None => {
            let codex_config = config_read(&client, &start.cwd).await;
            let result = client
                .request(
                    "thread/start",
                    json!({
                        "config": thread_config(&start.thread_id, effort.as_deref(), &codex_config, mcp.as_ref()),
                        "cwd": start.cwd,
                        "model": model,
                        "threadSource": "user",
                    }),
                )
                .await;
            let result = match result {
                Ok(result) => result,
                Err(error) => {
                    return Err(ProviderError::ThreadLoad(load_error(&client, error).await));
                }
            };
            let native = str_field(&result["thread"], "id")
                .ok_or_else(|| failed("Codex thread/start returned no thread id."))?
                .to_owned();
            lock(&session.phase)
                .app_by_native
                .insert(native.clone(), start.thread_id.clone());
            write(session.report_phase()).await?;
            native
        }
    };
    lock(&session.loaded).insert(native_thread_id.clone());
    lock(&session.routes).insert(native_thread_id.clone(), route_tx);
    *lock(&session.thread_turns)
        .entry(start.thread_id.clone())
        .or_default() += 1;

    // Turn start republishes the session record.
    let payload = lock(&session.payload).clone();
    let mut events = session_events(&start.thread_id, "codex", &instance_id, &payload, false);
    let handoffs = providers
        .prepare_handoffs(&start, &native_thread_id, true, true)
        .await?;
    let fresh = start.provider_thread["nativeThreadRef"].is_null();
    let (started, begun) = begin_run(
        &start,
        run_id,
        "codex",
        &session.provider_session_id,
        &native_thread_id,
        |thread| {
            // Codex threads carry no adapter metadata (`withAdapterNativeMetadata`); a new one's
            // record has no such field at all.
            if fresh {
                if let Some(fields) = thread.as_object_mut() {
                    fields.remove("nativeMetadata");
                }
            } else if thread.get("nativeMetadata").is_none() {
                thread["nativeMetadata"] = Value::Null;
            }
            handoffs.shape_running_thread(&start, thread, true);
        },
    );
    let mut begun = begun;
    if let Some((fork, _)) = &forked {
        begun.insert(1, fork.consumed_event(&start, &started.provider_thread));
    }
    events.extend(begun);
    handoffs.place_recovery_item(&start, run_id, &mut events);
    providers
        .engine()
        .write(events, Vec::new())
        .await
        .map_err(|error| failed(error.to_string()))?;
    // History goes in natively (`thread/inject_items`); an app-server without it takes it inline.
    let mut prompt = handoffs.framed(&start.text);
    let mut inline = false;
    if let Some(items) = handoffs.injected_items() {
        write(handoffs.marked(&start, run_id, "pending")).await?;
        match client
            .request(
                "thread/inject_items",
                json!({"threadId": native_thread_id, "items": items}),
            )
            .await
        {
            Ok(_) => write(handoffs.marked(&start, run_id, "injected")).await?,
            Err(super::acp::AcpError::Rpc { code: -32601, .. }) => {
                prompt = handoffs.prompt(&start.text);
                inline = true;
            }
            Err(error) => {
                let events = finalize(providers.engine(), &started, "failed", Vec::new()).await;
                let _ = providers.engine().write(events, Vec::new()).await;
                return Err(error.into());
            }
        }
    }

    // Named after any history injection, right before the turn (`startTurn`).
    if !start.thread_title.is_empty() {
        session
            .apply_thread_name(&native_thread_id, &start.thread_title)
            .await;
    }
    // A fork reaches its first turn without being started or resumed.
    if forked.is_some() {
        lock(&session.phase)
            .app_by_native
            .insert(native_thread_id.clone(), start.thread_id.clone());
        write(session.report_phase()).await?;
    }
    let codex_config = config_read(&client, &start.cwd).await;
    let (approval, reviewer, sandbox) = turn_permissions(&start.runtime_mode);
    let mut settings = json!({"model": model});
    let mut params = json!({
        "approvalPolicy": approval,
        "approvalsReviewer": reviewer,
        "cwd": start.cwd,
    });
    if let Some(effort) = &effort {
        params["effort"] = json!(effort);
        settings["reasoning_effort"] = json!(effort);
    }
    let input = codex_input(
        providers,
        &start.attachments,
        start.instance_id(),
        &model,
        &prompt,
    );
    let input = match input {
        Ok(input) => input,
        Err(error) => {
            let events = finalize(providers.engine(), &started, "failed", Vec::new()).await;
            let _ = providers.engine().write(events, Vec::new()).await;
            return Err(failed(error));
        }
    };
    params["input"] = input;
    let mut context =
        additional_context(providers, mcp.as_ref(), &model, effort.as_deref()).unwrap_or_default();
    let notes = super::app_context::of_thread(providers, &start.thread_id).await;
    context.extend(super::app_context::untrusted(&notes, &Value::Null));
    if context.is_empty() {
        lock(&session.contexts).remove(&native_thread_id);
    } else {
        let context = Value::Object(context);
        lock(&session.contexts).insert(native_thread_id.clone(), context.clone());
        params["additionalContext"] = context;
    }
    params["model"] = json!(model);
    params["sandboxPolicy"] = sandbox;
    params["summary"] = codex_config["model_reasoning_summary"]
        .as_str()
        .map_or_else(|| json!("auto"), |summary| json!(summary));
    params["threadId"] = json!(native_thread_id);
    if let Some(tier) = start.model_option("serviceTier").and_then(Value::as_str)
        && tier != "default"
    {
        params["serviceTier"] = json!(tier);
    }
    params["collaborationMode"] = json!({"mode": start.interaction_mode, "settings": settings});
    let response = client.request("turn/start", params).await;
    let response = match response {
        Ok(response) => response,
        Err(error) => {
            // The run is already running: `startRootRun`'s failed terminal settles it.
            eprintln!("provider: codex turn/start failed: {error}");
            let events = super::failed_start_terminal(providers.engine(), &started).await;
            providers
                .engine()
                .write(events, checkpoint_effects(&started))
                .await
                .map_err(|error| failed(error.to_string()))?;
            return Ok(());
        }
    };
    if inline {
        write(handoffs.marked(&start, run_id, "inline")).await?;
    }
    let native_turn_id = str_field(&response["turn"], "id")
        .ok_or_else(|| failed("Codex turn/start returned no turn id."))?
        .to_owned();
    let provider_turn_id = codex_adapter::provider_turn_id(&native_turn_id);
    let ctx = CodexContext {
        thread_id: start.thread_id.clone(),
        run_id: run_id.to_owned(),
        root_node_id: started.root_node_id.clone(),
        provider_thread_id: started.provider_thread_id.clone(),
        provider_turn_id: provider_turn_id.clone(),
        provider_session_id: session.provider_session_id.clone(),
        instance_id,
        attempt_id: str_field(&started.attempt, "id")
            .unwrap_or_default()
            .to_owned(),
        native_turn_id: native_turn_id.clone(),
        provider_turn_ordinal: start.provider_turn_ordinal,
        model,
        child: false,
    };
    let (interrupt_tx, interrupt_rx) = mpsc::unbounded_channel();
    let (steer_tx, steer_rx) = mpsc::unbounded_channel();
    let active = Arc::new(ActiveTurn {
        thread_id: start.thread_id.clone(),
        interrupt: interrupt_tx,
        pending: Mutex::new(HashMap::new()),
        native_thread_id: native_thread_id.clone(),
        native_turn_id: ctx.native_turn_id.clone(),
        instance_id: ctx.instance_id.clone(),
        model: ctx.model.clone(),
        steers: Mutex::new(HashSet::new()),
        steer_updates: steer_tx,
    });
    lock(&session.usage)
        .entry(native_thread_id.clone())
        .or_default()
        .begin(&ctx.native_turn_id);
    lock(&session.turns).insert(provider_turn_id, active.clone());
    // Messages for the thread that arrived before the turn id was known stay queued in order.
    let (turn_tx, turn_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(message) = route_rx.recv().await {
            if turn_tx.send(message).is_err() {
                break;
            }
        }
    });
    // Delegated threads share this session but have no one typing, so they never sample.
    let suggest = !start.delegated
        && read_settings(&providers.engine().config.settings_path())
            .get("promptSuggestionsEnabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
    tokio::spawn(run_turn(
        providers.clone(),
        session,
        active,
        turn_rx,
        interrupt_rx,
        steer_rx,
        CodexTurn::new(ctx),
        started,
        native_thread_id,
        suggest,
    ));
    Ok(())
}

/// `CodexAdapterV2.forkThread`: the forked Codex thread's id.
async fn fork_native_thread(
    client: &AcpClient,
    start: &RunStartContext,
    fork: &super::native_fork::NativeFork,
    model: &str,
    effort: Option<&str>,
    mcp: Option<&McpProviderSessionConfig>,
) -> Result<String, ProviderError> {
    let source = &fork.source_provider_thread;
    let Some(source_native) = str_field(&source["nativeThreadRef"], "nativeId") else {
        return Err(failed(format!(
            "Provider thread {} is missing a native Codex thread id.",
            str_field(source, "id").unwrap_or_default()
        )));
    };
    let (last_turn, rollback) = super::codex_rewind::fork_boundary(&super::codex_rewind::Fork {
        source_provider_thread: source,
        source_provider_turns: &fork.source_provider_turns,
        provider_turn_id: fork.provider_turn_id.as_deref(),
    })?;
    let codex_config = config_read(client, &start.cwd).await;
    let mut params = json!({"threadId": source_native, "excludeTurns": true});
    if let Some(last_turn) = last_turn {
        params["lastTurnId"] = json!(last_turn);
    }
    params["cwd"] = json!(start.cwd);
    params["model"] = json!(model);
    params["config"] = Value::Object(thread_config(&start.thread_id, effort, &codex_config, mcp));
    let thread = super::codex_rewind::fork_thread(
        client,
        params,
        rollback,
        fork.provider_turn_id.as_deref(),
    )
    .await?;
    str_field(&thread, "id")
        .map(str::to_owned)
        .ok_or_else(|| failed("Codex thread/fork returned no thread id."))
}

#[allow(clippy::too_many_arguments)]
async fn run_turn(
    providers: Arc<Providers>,
    session: Arc<CodexSession>,
    active: Arc<ActiveTurn>,
    mut inbound: mpsc::UnboundedReceiver<Inbound>,
    mut interrupts: mpsc::UnboundedReceiver<()>,
    mut steer_updates: mpsc::UnboundedReceiver<SteerUpdate>,
    mut turn: CodexTurn,
    started: super::Started,
    native_thread_id: String,
    suggest: bool,
) {
    let engine = providers.engine().clone();
    let writer = Writer::new(engine.clone(), started.streaming);
    // The opening turn ends its thread's startup phase.
    {
        let mut phase = lock(&session.phase);
        phase.open.insert(native_thread_id.clone());
        phase.forget_starting(&native_thread_id);
    }
    // Other attached threads see the shared session change in their own commits.
    let (mut opening, others): (Vec<Event>, Vec<Event>) = session
        .report_phase()
        .into_iter()
        .partition(|event| event.thread_id == started.thread_id);
    if !others.is_empty() {
        let engine = engine.clone();
        tokio::spawn(async move { write_by_thread(&engine, others).await });
    }
    opening.push(turn.started_event());
    let settings_path = engine.config.settings_path();
    opening.extend(providers.codex.mcp_notices(
        &session,
        &native_thread_id,
        &read_settings(&settings_path),
        &mut turn,
    ));
    writer.emit(opening);
    let client = session.client.clone();
    let tag = Tag {
        run_id: started.run_id.clone(),
        root_node_id: started.root_node_id.clone(),
        instance_id: turn.ctx.instance_id.clone(),
    };
    let app_thread = {
        let thread_id = started.thread_id.clone();
        engine
            .read(move |connection| {
                Ok(crate::orchestration::mutations::load_thread(connection, &thread_id).ok())
            })
            .await
            .ok()
            .flatten()
            .unwrap_or(Value::Null)
    };
    let root = Parent {
        thread_id: turn.ctx.thread_id.clone(),
        run_id: Some(turn.ctx.run_id.clone()),
        item_parent_node_id: turn.ctx.root_node_id.clone(),
        root_node_id: turn.ctx.root_node_id.clone(),
        provider_turn_id: turn.ctx.provider_turn_id.clone(),
        provider_thread_id: turn.ctx.provider_thread_id.clone(),
        provider_session_id: turn.ctx.provider_session_id.clone(),
        native_thread_id: native_thread_id.clone(),
        native_turn_id: turn.ctx.native_turn_id.clone(),
        instance_id: turn.ctx.instance_id.clone(),
        app_thread,
        model_selection: started.run["modelSelection"].clone(),
        subagent: None,
    };
    lock(&session.subagents).set_root(root.clone());
    lock(&session.last_roots).insert(native_thread_id.clone(), (root.clone(), tag.clone(), None));
    let mut flush_at: Option<tokio::time::Instant> = None;
    let mut plan_flush_at: Option<tokio::time::Instant> = None;
    let mut interrupting = false;
    // Stop that found no provider turn settles the run itself; the turn then stops at once.
    let stopped = super::settled_by_command(&engine, &started.run_id);
    tokio::pin!(stopped);
    let mut settled_by_stop = false;
    // A stopped root that ended before its subagents waits for them (`settleInterruptedLineage`).
    let mut ended: Option<(&'static str, String)> = None;
    let mut lineage_deadline: Option<tokio::time::Instant> = None;
    let (status, completed_at) = loop {
        let lineage_wait = async {
            match lineage_deadline {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        let flush = async {
            match flush_at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        let plan_flush = async {
            match plan_flush_at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            message = inbound.recv() => match message {
                Some(Inbound::Notification { method, params })
                    if method == "item/commandExecution/outputDelta" =>
                {
                    session.output_delta(&providers, &params, Some(&turn.ctx.thread_id));
                }
                Some(Inbound::Notification { method, .. })
                    if method == "mcpServer/startupStatus/updated" =>
                {
                    writer.emit(providers.codex.mcp_notices(
                        &session,
                        &native_thread_id,
                        &read_settings(&settings_path),
                        &mut turn,
                    ));
                }
                Some(Inbound::Notification { method, params })
                    if params["threadId"].as_str().is_some_and(|thread| thread != native_thread_id) =>
                {
                    let (events, unknown) = session.child_events(&method, &params, &tag);
                    writer.emit(events);
                    for native in unknown {
                        spawn_model_lookup(&engine, &session, native, tag.clone());
                    }
                    if let Some(end) = ended.as_ref()
                        && lock(&session.subagents).lineage_turns(&native_thread_id).is_empty()
                    {
                        break end.clone();
                    }
                }
                Some(Inbound::Notification { method, params }) => {
                    seed_resumed_child(&engine, &session, &params["item"]).await;
                    let (events, unknown) = session.subagent_items(&root, &method, &params, &tag);
                    writer.emit(events);
                    for native in unknown {
                        spawn_model_lookup(&engine, &session, native, tag.clone());
                    }
                    if method == "turn/completed"
                        && params["turn"]["id"].as_str() == Some(turn.ctx.native_turn_id.as_str())
                    {
                        let native = params["turn"]["status"].as_str().unwrap_or("failed");
                        let status = match native {
                            "completed" if interrupting => "interrupted",
                            "completed" => "completed",
                            "interrupted" => "interrupted",
                            _ => "failed",
                        };
                        let end = (status, codex_adapter::codex_timestamp(params["turn"]["completedAt"].as_i64()));
                        if interrupting && !lock(&session.subagents).lineage_turns(&native_thread_id).is_empty() {
                            // The root's provider turn ends now; its run waits for the lineage.
                            writer.emit(finish_root_turn(&session, &mut turn, &native_thread_id, end.0, &end.1));
                            ended = Some(end);
                            lineage_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(10));
                            continue;
                        }
                        break end;
                    }
                    if let Some(client_id) = recorded_steer(&method, &params)
                        && lock(&active.steers).remove(client_id)
                    {
                        writer.flush().await;
                        let ctx = &turn.ctx;
                        if let Some(event) = super::steer_item_update(
                            &engine, &ctx.thread_id, &ctx.run_id, client_id, "completed", true, "codex", &ctx.instance_id,
                        )
                        .await
                        {
                            writer.emit(vec![event]);
                        }
                    }
                    writer.emit(turn.on_notification(&method, &params));
                }
                Some(Inbound::Request { id, method, params }) => {
                    let turn_id = params["turnId"].as_str();
                    let subagent_node =
                        turn_id.and_then(|turn| lock(&session.subagents).approval_subagent_node(turn));
                    let ours = turn_id == Some(turn.ctx.native_turn_id.as_str()) || subagent_node.is_some();
                    if method == ELICITATION {
                        let ours = ours
                            || turn_id.is_none() && params["threadId"] == native_thread_id.as_str();
                        let asked = if ours {
                            elicitation(
                                &providers.mcp.approvals,
                                &turn,
                                &root.app_thread,
                                &id,
                                &params,
                                subagent_node.as_deref(),
                            )
                        } else {
                            Err(json!({"action": "cancel"}))
                        };
                        match asked {
                            Ok((pending, events)) => {
                                let request_id = str_field(&pending.request, "id").unwrap_or_default().to_owned();
                                lock(&active.pending).insert(request_id, pending);
                                writer.emit(events);
                            }
                            Err(answer) => {
                                let _ = client.respond(id, answer).await;
                            }
                        }
                        continue;
                    }
                    match ours
                        .then(|| turn.on_request(id.clone(), &method, &params, subagent_node.as_deref()))
                        .flatten()
                    {
                        Some((pending, events)) => {
                            let request_id = str_field(&pending.request, "id").unwrap_or_default().to_owned();
                            lock(&active.pending).insert(request_id, pending);
                            writer.emit(events);
                        }
                        None => {
                            let _ = client.respond_error(id, -32601, "T3 Code does not handle this request.").await;
                        }
                    }
                }
                Some(Inbound::Exited) | None => break ("failed", now_iso()),
                Some(Inbound::Response { .. } | Inbound::CaughtUp(_)) => {}
            },
            Some(update) = steer_updates.recv() => {
                writer.flush().await;
                let ctx = &turn.ctx;
                if let Some(event) = super::steer_item_update(
                    &engine, &ctx.thread_id, &ctx.run_id, &update.message_id, update.status, false, "codex", &ctx.instance_id,
                )
                .await
                {
                    writer.emit(vec![event]);
                }
                let _ = update.written.send(());
            }
            Some(()) = interrupts.recv() => {
                interrupting = true;
                turn.interrupted = true;
                let _ = client
                    .request("turn/interrupt", json!({"threadId": native_thread_id, "turnId": turn.ctx.native_turn_id}))
                    .await;
                interrupt_lineage(&session, &native_thread_id).await;
                terminate_terminals(&session, &native_thread_id, turn.terminals());
                let pending: Vec<Pending> = lock(&active.pending).drain().map(|(_, p)| p).collect();
                for request in pending {
                    let result = codex_adapter::cancelled_result(&request);
                    leave_answer(&providers.mcp.approvals, &request, &result);
                    let _ = client.respond(request.transport_id.clone(), result).await;
                    writer.emit(turn.cancel_events(&request));
                }
            }
            () = &mut stopped, if !settled_by_stop => {
                settled_by_stop = true;
                if !interrupting {
                    interrupting = true;
                    turn.interrupted = true;
                    let _ = client
                        .request("turn/interrupt", json!({"threadId": native_thread_id, "turnId": turn.ctx.native_turn_id}))
                        .await;
                    interrupt_lineage(&session, &native_thread_id).await;
                    terminate_terminals(&session, &native_thread_id, turn.terminals());
                }
            }
            () = lineage_wait => {
                if let Some(end) = ended.clone() {
                    break end;
                }
                lineage_deadline = None;
            }
            () = flush => {
                flush_at = None;
                let mut events = turn.flush_text();
                events.extend(lock(&session.subagents).flush_text());
                writer.emit(events);
            }
            () = plan_flush => {
                plan_flush_at = None;
                writer.emit(turn.flush_plans());
            }
        }
        if flush_at.is_none()
            && (turn.has_dirty_text() || lock(&session.subagents).has_dirty_text())
        {
            flush_at = Some(
                tokio::time::Instant::now()
                    + Duration::from_millis(codex_adapter::TEXT_FLUSH_INTERVAL_MS),
            );
        }
        if plan_flush_at.is_none() && turn.has_dirty_plan() {
            plan_flush_at = Some(
                tokio::time::Instant::now()
                    + Duration::from_millis(codex_adapter::PLAN_FLUSH_INTERVAL_MS),
            );
        }
    };
    lock(&session.turns).remove(&turn.ctx.provider_turn_id);
    lock(&session.subagents).clear_root(&native_thread_id, &turn.ctx.native_turn_id);
    lock(&session.phase).open.remove(&native_thread_id);
    let pending: Vec<Pending> = lock(&active.pending).drain().map(|(_, p)| p).collect();
    let mut events = Vec::new();
    for request in pending {
        events.extend(turn.cancel_events(&request));
    }
    if ended.is_none() {
        events.extend(finish_root_turn(
            &session,
            &mut turn,
            &native_thread_id,
            status,
            &completed_at,
        ));
    }
    if superseded(&engine, &started).await {
        writer.finish(superseded_events(events), Vec::new()).await;
    } else if settled_by_stop || run_settled(&engine, &started.run_id).await {
        // The command that stopped the run already settled it and captured its checkpoint.
        writer.finish(events, Vec::new()).await;
    } else {
        let settled = finalize(&engine, &started, status, events).await;
        writer.finish(settled, checkpoint_effects(&started)).await;
    }
    if let Some(last) = lock(&session.last_roots).get_mut(&native_thread_id) {
        last.2 = Some(status);
    }
    let turn_ctx = turn.ctx.clone();
    if status == "completed" && turn.has_background_work() {
        let runs_commands = !turn.running_commands().is_empty();
        lock(&session.settled_turns).insert(
            turn_ctx.native_turn_id.clone(),
            SettledTurn {
                native_thread_id: native_thread_id.clone(),
                turn,
                unknown: HashSet::new(),
                offered: HashSet::new(),
            },
        );
        if runs_commands {
            tokio::spawn(settle_exited_commands(
                engine.clone(),
                session.clone(),
                native_thread_id.clone(),
                turn_ctx.native_turn_id.clone(),
            ));
        }
    }
    inbound.close();
    while let Ok(message) = inbound.try_recv() {
        match message {
            Inbound::Notification { method, params } => {
                late_notification(&providers, &session, &method, &params).await;
            }
            Inbound::Request { id, method, params } => {
                let handled =
                    late_request(&providers, &session, id.clone(), &method, &params).await;
                if !handled {
                    let _ = client
                        .respond_error(id, -32000, "No T3 Code turn is waiting for this request.")
                        .await;
                }
            }
            _ => {}
        }
    }
    if status == "completed" && suggest {
        sample_prompt_suggestion(&providers, &client, &started, &native_thread_id, &turn_ctx).await;
    }
    // A turn that ended with the app-server gone leaves no route behind.
    if status == "failed" && lock(&session.routes).get(&native_thread_id).is_none() {
        lock(&session.loaded).remove(&native_thread_id);
    }
    let generation = lock(&session.thread_turns).get(&started.thread_id).copied();
    *lock(&session.last_activity) = tokio::time::Instant::now();
    tokio::spawn(async move {
        release_when_idle(
            &providers,
            &session,
            &started,
            &native_thread_id,
            generation,
        )
        .await;
    });
}

/// An item of a completed turn whose commands outlived it. A command that ends wakes the thread
/// once with its result, as Codex itself starts no turn for it.
async fn settled_item(
    providers: &Arc<Providers>,
    session: &Arc<CodexSession>,
    method: &str,
    params: &Value,
) -> bool {
    if !method.starts_with("item/") {
        return false;
    }
    let Some(native_turn) = params["turnId"].as_str() else {
        return false;
    };
    let (events, wake) = {
        let mut settled_turns = lock(&session.settled_turns);
        let Some(settled) = settled_turns.get_mut(native_turn) else {
            return false;
        };
        let events = settled.turn.on_notification(method, params);
        let item = &params["item"];
        let mut wake = None;
        if method == "item/completed" {
            let id = item["id"].as_str().unwrap_or_default();
            settled.unknown.remove(id);
            if item["type"] == "commandExecution" && settled.offered.insert(id.to_owned()) {
                wake = command_wake(&settled.turn.ctx.thread_id, item);
            }
            if !settled.turn.has_background_work() && settled.unknown.is_empty() {
                settled_turns.remove(native_turn);
            }
        }
        (events, wake)
    };
    let _ = write_by_thread(providers.engine(), events).await;
    if let Some(wake) = wake {
        providers.continuations.offer(wake);
    }
    true
}

fn command_wake(thread_id: &str, item: &Value) -> Option<Value> {
    let command = item["command"].as_str().unwrap_or_default();
    let exit_code = item["exitCode"].as_i64();
    let mut notification =
        super::notification::background_work_notification(&[super::notification::Report {
            kind: "command",
            label: Some(command.to_owned()),
            outcome: match exit_code {
                Some(0) => "completed",
                None => "unknown",
                Some(_) => "failed",
            },
            child_thread_id: None,
            exit_code,
        }])?;
    notification["detail"] = json!(command);
    Some(super::continuations::dispatch_command(
        thread_id,
        &background_command_detail(command, exit_code, item["aggregatedOutput"].as_str()),
        notification,
        "server",
    ))
}

const COMMAND_DETAIL_MAX_LENGTH: usize = 200;
const COMMAND_DETAIL_OUTPUT_TAIL_MAX_LENGTH: usize = 1000;

/// `codexBackgroundCommandDetail`: lengths count UTF-16 units and never split a character.
fn background_command_detail(
    command: &str,
    exit_code: Option<i64>,
    output: Option<&str>,
) -> String {
    let command = if command.encode_utf16().count() > COMMAND_DETAIL_MAX_LENGTH {
        let mut units = 0;
        let head: String = command
            .chars()
            .take_while(|char| {
                units += char.len_utf16();
                units <= COMMAND_DETAIL_MAX_LENGTH
            })
            .collect();
        format!("{head}...")
    } else {
        command.to_owned()
    };
    let exit = exit_code.map_or(String::new(), |code| format!(" (exit {code})"));
    let header = format!("Background command completed{exit}: {command}");
    let output = output.unwrap_or_default().trim_end();
    if output.is_empty() {
        return header;
    }
    let mut units = 0;
    let start = output
        .char_indices()
        .rev()
        .take_while(|(_, char)| {
            units += char.len_utf16();
            units <= COMMAND_DETAIL_OUTPUT_TAIL_MAX_LENGTH
        })
        .last()
        .map_or(0, |(index, _)| index);
    let cut = if start > 0 { "..." } else { "" };
    format!("{header}\n\nOutput tail:\n{cut}{}", &output[start..])
}

/// `settleExitedCommandItems`: Codex can end a turn without `item/completed` for a command whose
/// shell already exited. Only a live terminal keeps a command running past its turn.
async fn settle_exited_commands(
    engine: Arc<super::Engine>,
    session: Arc<CodexSession>,
    native_thread_id: String,
    native_turn_id: String,
) {
    let live = match tokio::time::timeout(
        Duration::from_secs(10),
        background_terminals(&session, &native_thread_id),
    )
    .await
    {
        Ok(Ok(live)) => live,
        // Older Codex builds lack the list method.
        Ok(Err(error)) => {
            eprintln!("codex: background terminals not listed: {error}");
            return;
        }
        Err(_) => return,
    };
    let events = {
        let mut settled_turns = lock(&session.settled_turns);
        let claimed: HashSet<String> = settled_turns
            .values()
            .flat_map(|settled| settled.turn.running_commands())
            .filter_map(|(_, process)| process)
            .collect();
        let unclaimed_live = live.iter().any(|process| !claimed.contains(process));
        let Some(settled) = settled_turns.get_mut(&native_turn_id) else {
            return;
        };
        let exited: Vec<String> = settled
            .turn
            .running_commands()
            .into_iter()
            .filter(|(_, process)| match process {
                Some(process) => !live.contains(process),
                None => !unclaimed_live,
            })
            .map(|(id, _)| id)
            .collect();
        let events = settled.turn.close_commands(&exited, "cancelled");
        settled.unknown.extend(exited);
        events
    };
    let _ = write_by_thread(&engine, events).await;
}

/// The process ids of a thread's live terminals (`thread/backgroundTerminals/list`).
async fn background_terminals(
    session: &CodexSession,
    native_thread_id: &str,
) -> Result<HashSet<String>, super::acp::AcpError> {
    let mut live = HashSet::new();
    let mut cursor = Value::Null;
    loop {
        let mut request = json!({"threadId": native_thread_id});
        if !cursor.is_null() {
            request["cursor"] = cursor;
        }
        let page = session
            .client
            .request("thread/backgroundTerminals/list", request)
            .await?;
        live.extend(
            page["data"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|terminal| terminal["processId"].as_str().map(str::to_owned)),
        );
        if page["nextCursor"].is_null() {
            return Ok(live);
        }
        cursor = page["nextCursor"].clone();
    }
}

const ELICITATION: &str = "mcpServer/elicitation/request";

/// What an MCP server asks through Codex: a card, or the answer when none is needed.
fn elicitation(
    approvals: &ApprovalRequests,
    turn: &CodexTurn,
    app_thread: &Value,
    id: &Value,
    payload: &Value,
    subagent_node: Option<&str>,
) -> Result<(Pending, Vec<Event>), Value> {
    let acceptance = super::mcp_elicitation::response(payload, "accept");
    if acceptance["action"] != "accept" {
        return Err(acceptance);
    }
    // T3's own tools keep what they ask with the thread, whatever a server calls itself. They ask
    // only when a person has to answer, so Full access never answers for them.
    let own = matches!(
        payload["serverName"].as_str(),
        Some(T3_MCP_SERVER | T3_DIRECT_MCP_SERVER)
    )
    .then(|| {
        approvals.find(
            &turn.ctx.thread_id,
            payload["message"].as_str().unwrap_or_default(),
        )
    })
    .flatten();
    if own.is_none() && app_thread["runtimeMode"] == "full-access" {
        return Err(acceptance);
    }
    Ok(turn.on_elicitation(id.clone(), payload, subagent_node, own.as_ref()))
}

/// The person's answer to T3's own request goes to the tool that waits for it.
fn leave_answer(approvals: &ApprovalRequests, pending: &Pending, result: &Value) {
    if let codex_adapter::PendingKind::Elicitation { payload, own: true } = &pending.kind {
        approvals.answer(
            str_field(&pending.node, "threadId").unwrap_or_default(),
            payload["message"].as_str().unwrap_or_default(),
            result["action"] == "accept",
        );
    }
}

/// A request from a subagent turn still running after its root turn ended: it is recorded under
/// the root's last turn, the approval owner a subagent context keeps (`approvalOwnerCodexTurn`).
async fn late_request(
    providers: &Arc<Providers>,
    session: &Arc<CodexSession>,
    id: Value,
    method: &str,
    params: &Value,
) -> bool {
    let Some(child_turn) = params["turnId"].as_str() else {
        return false;
    };
    let Some((subagent_node, owner)) = lock(&session.subagents).approval_owner(child_turn) else {
        return false;
    };
    let app_thread = owner.app_thread.clone();
    let mut turn = CodexTurn::new(CodexContext {
        thread_id: owner.thread_id,
        run_id: owner.run_id.unwrap_or_default(),
        root_node_id: owner.root_node_id,
        provider_thread_id: owner.provider_thread_id,
        provider_turn_id: owner.provider_turn_id,
        provider_session_id: owner.provider_session_id,
        instance_id: owner.instance_id,
        attempt_id: String::new(),
        native_turn_id: owner.native_turn_id,
        provider_turn_ordinal: 0,
        model: String::new(),
        child: false,
    });
    let asked = if method == ELICITATION {
        let approvals = &providers.mcp.approvals;
        match elicitation(
            approvals,
            &turn,
            &app_thread,
            &id,
            params,
            Some(&subagent_node),
        ) {
            Ok(card) => Some(card),
            Err(answer) => {
                let _ = session.client.respond(id, answer).await;
                return true;
            }
        }
    } else {
        turn.on_request(id, method, params, Some(&subagent_node))
    };
    let Some((pending, events)) = asked else {
        return false;
    };
    let request_id = str_field(&pending.request, "id")
        .unwrap_or_default()
        .to_owned();
    lock(&session.late_pending).insert(request_id, (pending, child_turn.to_owned()));
    let _ = write_by_thread(providers.engine(), events).await;
    true
}

/// A subagent notification that arrives after its root turn ended: it reports through the
/// root's last turn, as a subagent context outlives its parent turn.
async fn late_notification(
    providers: &Arc<Providers>,
    session: &Arc<CodexSession>,
    method: &str,
    params: &Value,
) {
    if method == "item/commandExecution/outputDelta" {
        session.output_delta(providers, params, None);
        return;
    }
    if settled_item(providers, session, method, params).await {
        return;
    }
    let Some(thread) = params["threadId"].as_str() else {
        return;
    };
    let root_native = lock(&session.subagents).root_native_thread(thread);
    let Some((root, tag, ended)) = lock(&session.last_roots).get(&root_native).cloned() else {
        return;
    };
    // The root's run ingests its lineage's work until the last child settles; Node's consumer
    // ends there, and an ended root turn's own item starts have no context to land in.
    let ingest = lock(&session.subagents).lineage_active(&root_native)
        && !(thread == root_native && method == "item/started");
    if ingest {
        seed_resumed_child(providers.engine(), session, &params["item"]).await;
        let child_turn_ended = method == "turn/completed"
            && thread != root_native
            && params["turn"]["id"]
                .as_str()
                .is_some_and(|turn| lock(&session.subagents).is_child_turn(turn));
        let (mut events, unknown) = if thread == root_native {
            session.subagent_items(&root, method, params, &tag)
        } else {
            session.child_events(method, params, &tag)
        };
        if !method.ends_with("/delta") {
            events.extend(lock(&session.subagents).flush_text());
        }
        let engine = providers.engine().clone();
        let _ = write_by_thread(&engine, events).await;
        for native in unknown {
            spawn_model_lookup(&engine, session, native, tag.clone());
        }
        if child_turn_ended && let Some(turn) = params["turn"]["id"].as_str() {
            lock(&session.late_pending).retain(|_, (_, asked_by)| asked_by != turn);
        }
        if child_turn_ended
            && ended == Some("completed")
            && let Some(wake) = lock(&session.subagents).completion_wake(thread)
        {
            providers.continuations.offer(wake);
        }
    }
    // A subagent turn that starts after its root was stopped or failed is stopped too.
    if method == "turn/started"
        && thread != root_native
        && ended.is_some_and(|status| status != "completed")
        && let Some(turn) = params["turn"]["id"].as_str()
    {
        let client = session.client.clone();
        let request = json!({"threadId": thread, "turnId": turn});
        tokio::spawn(async move {
            let _ = client.request("turn/interrupt", request).await;
        });
    }
}

/// The root's provider turn completion with its reported model and usage.
fn finish_root_turn(
    session: &CodexSession,
    turn: &mut CodexTurn,
    native_thread_id: &str,
    status: &str,
    completed_at: &str,
) -> Vec<Event> {
    turn.executed_model =
        lock(&session.reported).turn_model(native_thread_id, &turn.ctx.native_turn_id);
    turn.turn_token_usage = lock(&session.usage)
        .entry(native_thread_id.to_owned())
        .or_default()
        .complete(
            &turn.ctx.native_turn_id,
            status == "completed",
            turn.executed_model.as_deref(),
        );
    turn.finish(status, completed_at)
}

/// Stop reaches the root's live subagent turns too, one at a time after the root's
/// (`interruptTurn`'s lineage targets).
async fn interrupt_lineage(session: &Arc<CodexSession>, root_native_thread_id: &str) {
    let targets = lock(&session.subagents).lineage_turns(root_native_thread_id);
    for (thread, turn) in targets {
        let _ = session
            .client
            .request(
                "turn/interrupt",
                json!({"threadId": thread, "turnId": turn}),
            )
            .await;
    }
}

/// `terminateTrackedTerminals`: Codex keeps a stopped turn's commands running in their terminals
/// unless each is ended. A terminal it did not end is looked up, as Node checks what is left.
fn terminate_terminals(
    session: &Arc<CodexSession>,
    native_thread_id: &str,
    processes: Vec<String>,
) {
    let session = session.clone();
    let thread = native_thread_id.to_owned();
    tokio::spawn(async move { end_terminals(&session, &thread, processes).await });
}

async fn end_terminals(session: &CodexSession, thread: &str, processes: Vec<String>) {
    for process in processes {
        let end = async {
            let ended = session
                .client
                .request(
                    "thread/backgroundTerminals/terminate",
                    json!({"threadId": thread, "processId": process}),
                )
                .await?;
            if ended["terminated"] == true {
                return Ok::<bool, super::acp::AcpError>(false);
            }
            Ok(background_terminals(session, thread)
                .await?
                .contains(&process))
        };
        match tokio::time::timeout(Duration::from_secs(10), end).await {
            Ok(Ok(false)) | Err(_) => {}
            Ok(Ok(true)) => {
                eprintln!("codex: terminal {process} remained active after termination");
            }
            Ok(Err(error)) => eprintln!("codex: terminal {process} not ended: {error}"),
        }
    }
}

/// A native subagent's model, when no report named it yet (`registerSubagentThread`'s
/// `thread/read`, then `thread/resume`).
fn spawn_model_lookup(
    engine: &Arc<crate::orchestration::engine::Engine>,
    session: &Arc<CodexSession>,
    native: String,
    tag: Tag,
) {
    let engine = engine.clone();
    let session = session.clone();
    tokio::spawn(async move {
        let client = session.client.clone();
        let lookup = async {
            let read = client
                .request(
                    "thread/read",
                    json!({"threadId": native, "includeTurns": false}),
                )
                .await
                .ok()
                .filter(|response| {
                    response["thread"]["id"] == json!(native)
                        && response["thread"]["model"]
                            .as_str()
                            .is_some_and(|model| !model.trim().is_empty())
                });
            if let Some(response) = read {
                let thread = &response["thread"];
                return Some((
                    thread["model"].clone(),
                    thread.get("reasoningEffort").cloned(),
                    None,
                ));
            }
            let resumed = client
                .request(
                    "thread/resume",
                    json!({"threadId": native, "excludeTurns": true}),
                )
                .await
                .ok()?;
            (resumed["thread"]["id"] == json!(native)).then(|| {
                (
                    resumed["model"].clone(),
                    resumed.get("reasoningEffort").cloned(),
                    resumed.get("serviceTier").cloned(),
                )
            })
        };
        let Ok(Some((model, effort, tier))) =
            tokio::time::timeout(Duration::from_secs(5), lookup).await
        else {
            return;
        };
        let events = {
            let mut registry = lock(&session.subagents);
            if registry.has_selection(&native) {
                return;
            }
            registry.update_selection(
                &native,
                model.as_str(),
                effort.as_ref().map(Value::as_str),
                tier.as_ref().map(Value::as_str),
                &tag,
            )
        };
        let _ = write_by_thread(&engine, events).await;
    });
}

/// A child a fresh app-server resumes continues after the turns stored before this session;
/// ordinals are unique per provider thread (`readLatestProviderTurnOrdinal`).
async fn seed_resumed_child(engine: &super::Engine, session: &CodexSession, item: &Value) {
    if item["type"] != "subAgentActivity" || item["kind"] != "interacted" {
        return;
    }
    let Some(agent) = item["agentThreadId"].as_str() else {
        return;
    };
    if lock(&session.subagents).subagents.contains_key(agent) {
        return;
    }
    let provider_thread = super::codex_subagents::provider_thread_id(agent);
    let id = provider_thread.clone();
    let latest = engine
        .read(move |connection| {
            connection.query_row(
                "SELECT COALESCE(MAX(ordinal), 0) FROM orchestration_v2_projection_provider_turns
                 WHERE provider_thread_id = ?1",
                [id],
                |row| row.get::<_, i64>(0),
            )
        })
        .await
        .unwrap_or(0);
    lock(&session.subagents).seed_ordinal(provider_thread, latest);
}

impl CodexSession {
    /// A parent turn's native subagent items (`registerSubagentActivity`,
    /// `registerSubagentThreads`, `updateSubagentStates`, `markSubagentUsage`). Returns the
    /// events and the children whose model Codex has not reported.
    fn subagent_items(
        &self,
        parent: &Parent,
        method: &str,
        params: &Value,
        tag: &Tag,
    ) -> (Vec<Event>, Vec<String>) {
        let item = &params["item"];
        let mark = || {
            lock(&self.usage)
                .entry(parent.native_thread_id.clone())
                .or_default()
                .mark_subagents(&parent.native_turn_id);
        };
        let mut registry = lock(&self.subagents);
        match (method, item["type"].as_str()) {
            ("item/started", Some("subAgentActivity")) => {
                mark();
                let (events, unknown) = registry.activity(Some(parent), item, tag);
                (events, unknown.into_iter().collect())
            }
            ("item/completed", Some("subAgentActivity")) => {
                let kind = item["kind"].as_str().unwrap_or_default();
                let known = item["agentThreadId"]
                    .as_str()
                    .is_some_and(|agent| registry.subagents.contains_key(agent));
                let (events, unknown) = if kind != "started" && (kind != "interacted" || known) {
                    registry.activity(None, item, tag)
                } else {
                    mark();
                    registry.activity(Some(parent), item, tag)
                };
                (events, unknown.into_iter().collect())
            }
            ("item/completed", Some("collabAgentToolCall")) => {
                if item["tool"] != "spawnAgent" {
                    return (registry.collab_states(item, tag), Vec::new());
                }
                mark();
                let (mut events, unknown) = registry.spawned(parent, item, tag);
                events.extend(registry.collab_states(item, tag));
                (events, unknown)
            }
            _ => (Vec::new(), Vec::new()),
        }
    }

    /// A child turn's end with its reported model and usage.
    fn complete_child_turn(
        &self,
        thread: &str,
        turn_id: &str,
        status: &str,
        completed_at: &str,
        tag: &Tag,
    ) -> Vec<Event> {
        let (model, rerouted) = {
            let mut reported = lock(&self.reported);
            let rerouted = reported.rerouted_threads.contains(thread);
            (reported.turn_model(thread, turn_id), rerouted)
        };
        let model = match model {
            None if !rerouted => lock(&self.subagents).selected_model(thread),
            model => model,
        };
        let usage = lock(&self.usage)
            .entry(thread.to_owned())
            .or_default()
            .complete(turn_id, status == "completed", model.as_deref());
        lock(&self.subagents).child_turn_completed(turn_id, status, completed_at, usage, model, tag)
    }

    /// `rollbackThread`'s first step: subagents can outlive the turn that spawned them, so their
    /// live turns stop before the thread reverts. Ones that register meanwhile stop too.
    pub(crate) async fn stop_subagents(
        &self,
        engine: &super::Engine,
        native_thread_id: &str,
    ) -> Result<(), ProviderError> {
        let mut stopped: HashSet<String> = HashSet::new();
        loop {
            let targets: Vec<(String, String)> = lock(&self.subagents)
                .lineage_turns(native_thread_id)
                .into_iter()
                .filter(|(_, turn)| !stopped.contains(turn))
                .collect();
            if targets.is_empty() {
                return Ok(());
            }
            let requests = targets.iter().map(|(thread, turn)| {
                self.client.request(
                    "turn/interrupt",
                    json!({"threadId": thread, "turnId": turn}),
                )
            });
            let results = tokio::time::timeout(
                Duration::from_secs(10),
                futures_util::future::join_all(requests),
            )
            .await
            .map_err(|_| {
                failed("Codex did not confirm stopping the thread's running subagents within 10 seconds; rollback was not applied.")
            })?;
            for ((_, turn), result) in targets.iter().zip(results) {
                // Codex rejects the interrupt when the turn ended on its own meanwhile.
                if let Err(error) = result
                    && lock(&self.subagents).is_child_turn(turn)
                {
                    return Err(error.into());
                }
            }
            let root = lock(&self.subagents).root_native_thread(native_thread_id);
            let Some((_, tag, _)) = lock(&self.last_roots).get(&root).cloned() else {
                return Ok(());
            };
            let completed_at = now_iso();
            let mut events = Vec::new();
            for (thread, turn) in &targets {
                stopped.insert(turn.clone());
                events.extend(self.complete_child_turn(
                    thread,
                    turn,
                    "interrupted",
                    &completed_at,
                    &tag,
                ));
            }
            write_by_thread(engine, events)
                .await
                .map_err(|error| failed(format!("{error:?}")))?;
        }
    }

    /// Traffic on a native subagent's own thread.
    fn child_events(&self, method: &str, params: &Value, tag: &Tag) -> (Vec<Event>, Vec<String>) {
        let thread = params["threadId"].as_str().unwrap_or_default();
        match method {
            "turn/started" => {
                let turn_id = params["turn"]["id"].as_str().unwrap_or_default();
                let started_at =
                    codex_adapter::codex_timestamp(params["turn"]["startedAt"].as_i64());
                lock(&self.usage)
                    .entry(thread.to_owned())
                    .or_default()
                    .begin(turn_id);
                let events =
                    lock(&self.subagents).child_turn_started(thread, turn_id, &started_at, tag);
                (events, Vec::new())
            }
            "turn/completed" => {
                let turn_id = params["turn"]["id"].as_str().unwrap_or_default();
                if !lock(&self.subagents).is_child_turn(turn_id) {
                    return (Vec::new(), Vec::new());
                }
                let status = match params["turn"]["status"].as_str() {
                    Some("completed") => "completed",
                    Some("interrupted") => "interrupted",
                    _ => "failed",
                };
                let completed_at =
                    codex_adapter::codex_timestamp(params["turn"]["completedAt"].as_i64());
                (
                    self.complete_child_turn(thread, turn_id, status, &completed_at, tag),
                    Vec::new(),
                )
            }
            "thread/settings/updated" | "model/rerouted" => {
                let mut registry = lock(&self.subagents);
                let events = if method == "model/rerouted" {
                    registry.update_selection(thread, params["toModel"].as_str(), None, None, tag)
                } else {
                    let settings = &params["threadSettings"];
                    registry.update_selection(
                        thread,
                        settings["model"].as_str(),
                        settings.get("effort").map(Value::as_str),
                        settings.get("serviceTier").map(Value::as_str),
                        tag,
                    )
                };
                (events, Vec::new())
            }
            _ => {
                let Some(turn_id) = params["turnId"].as_str() else {
                    return (Vec::new(), Vec::new());
                };
                let parent = lock(&self.subagents).parent_of_turn(turn_id);
                let Some(parent) = parent else {
                    return (Vec::new(), Vec::new());
                };
                let (mut events, unknown) = self.subagent_items(&parent, method, params, tag);
                events.extend(lock(&self.subagents).child_notification(method, params, tag));
                (events, unknown)
            }
        }
    }
}

/// The client id of a user message Codex recorded (`markSteerRecorded`).
fn recorded_steer<'a>(method: &str, params: &'a Value) -> Option<&'a str> {
    matches!(method, "item/started" | "item/completed")
        .then_some(&params["item"])
        .filter(|item| item["type"] == "userMessage")
        .and_then(|item| item["clientId"].as_str())
}

/// `buildCodexAdditionalContext`: T3's orchestration, runtime and tool notes for a thread that
/// carries T3's MCP server, one entry per section so each stays under Codex's per-entry cap.
fn additional_context(
    providers: &Providers,
    mcp: Option<&McpProviderSessionConfig>,
    model: &str,
    effort: Option<&str>,
) -> Option<Map<String, Value>> {
    use super::instructions;
    let mcp = mcp?;
    let has = |capability: &str| mcp.capabilities.iter().any(|c| c == capability);
    let settings = read_settings(&providers.engine().config.settings_path());
    let feedback = settings
        .get("agentFeedback")
        .and_then(|feedback| feedback.get("mode"))
        .and_then(Value::as_str)
        .unwrap_or("off");
    let mut context = Map::new();
    for (index, section) in instructions::orchestration_sections(true, true)
        .into_iter()
        .enumerate()
    {
        context.insert(
            format!("t3_code_orchestration_{:02}", index + 1),
            json!({"kind": "application", "value": section}),
        );
    }
    context.insert(
        "t3_code_runtime".into(),
        json!({"kind": "application", "value": instructions::runtime_instructions(
        &instructions::RuntimeInstructions {
            harness: "Codex",
            agent_feedback: feedback,
            model: Some(model),
            model_name: None,
            reasoning_effort: effort,
            pull_request_linking: true,
        })}),
    );
    let tools: Vec<String> = [
        has("preview").then(|| instructions::BROWSER_TOOL_INSTRUCTIONS.to_owned()),
        has("device").then(instructions::device_instructions),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !tools.is_empty() {
        context.insert(
            "t3_code_tools".into(),
            json!({"kind": "application", "value": tools.join("\n\n")}),
        );
    }
    Some(context)
}

fn external(key: &str, text: &Value) -> String {
    let text = text.as_str().unwrap_or_default();
    format!("<external_{key}>{text}</external_{key}>")
}

/// The version in the app-server's user agent.
fn agent_version(initialized: &Value) -> Option<&str> {
    initialized["userAgent"]
        .as_str()?
        .split_once('/')?
        .1
        .split_whitespace()
        .next()
}

/// `compactionKeepsAdditionalContext`, by the app-server's version.
fn keeps_context(initialized: &Value) -> bool {
    let mut parts = agent_version(initialized)
        .unwrap_or_default()
        .split('.')
        .map(str::parse::<u32>);
    match (parts.next(), parts.next()) {
        (Some(Ok(major)), Some(Ok(minor))) => major > 0 || minor >= 171,
        _ => false,
    }
}

/// `CODEX_PROMPT_SUGGESTION_PROMPT`.
const PROMPT_SUGGESTION_PROMPT: &str = "Predict the next message the user will send in this conversation. Reply with only that message, written as the user would type it, in under 20 words. Do not use tools. If there is no clear next step, reply with nothing.";

/// `samplePromptSuggestion`: best effort, since older Codex lacks `thread/sample` and a sample
/// fails once the user sends again.
async fn sample_prompt_suggestion(
    providers: &Providers,
    client: &AcpClient,
    started: &super::Started,
    native_thread_id: &str,
    ctx: &CodexContext,
) {
    let Ok(response) = client
        .request(
            "thread/sample",
            json!({"threadId": native_thread_id, "expectedTurnId": ctx.native_turn_id,
                "prompt": PROMPT_SUGGESTION_PROMPT, "effort": "low"}),
        )
        .await
    else {
        return;
    };
    let text = response["text"].as_str().unwrap_or_default().trim();
    // Delegated completion wakes arrive as user input, so samples can imitate one.
    if text.is_empty() || text.starts_with("Delegated task") {
        return;
    }
    providers
        .suggestions
        .set(&started.thread_id, &started.run_id, text);
}

/// Commits events one thread at a time: a commit is published to one thread's subscribers, so
/// the shared session's update for every attached thread must not go out as one batch.
pub(super) async fn write_by_thread(
    engine: &super::Engine,
    events: Vec<Event>,
) -> Result<(), crate::orchestration::engine::CommitError> {
    let mut batch: Vec<Event> = Vec::new();
    for event in events {
        if batch
            .last()
            .is_some_and(|last| last.thread_id != event.thread_id)
        {
            engine.write(std::mem::take(&mut batch), Vec::new()).await?;
        }
        batch.push(event);
    }
    engine.write(batch, Vec::new()).await
}

/// `ProviderSessionManager`'s idle release: this thread is unloaded, then the app-server closes
/// once none of its threads ran a turn or reported anything for [`super::IDLE_TIMEOUT`].
/// Background work, and a dev server an agent started, would end with either and keep it open.
async fn release_when_idle(
    providers: &Providers,
    session: &Arc<CodexSession>,
    started: &super::Started,
    native_thread_id: &str,
    generation: Option<u64>,
) {
    let thread_id = &started.thread_id;
    let mut unloaded = false;
    tokio::time::sleep(super::IDLE_TIMEOUT).await;
    loop {
        if !unloaded && lock(&session.thread_turns).get(thread_id).copied() != generation {
            return;
        }
        if !unloaded {
            if session.has_pending_work(Some(native_thread_id))
                || has_agent_server_for_threads(vec![thread_id.clone()]).await
            {
                tokio::time::sleep(super::IDLE_TIMEOUT).await;
                continue;
            }
            detach_idle(providers, session, started, native_thread_id).await;
            unloaded = true;
        }
        // The busy thread's own turn end starts the next wait.
        if !lock(&session.turns).is_empty() {
            return;
        }
        let quiet = lock(&session.last_activity).elapsed();
        if quiet < super::IDLE_TIMEOUT {
            tokio::time::sleep(super::IDLE_TIMEOUT.saturating_sub(quiet)).await;
            continue;
        }
        let bound = lock(&session.bound).clone();
        if session.has_pending_work(None) || has_agent_server_for_threads(bound).await {
            tokio::time::sleep(super::IDLE_TIMEOUT).await;
            continue;
        }
        if release_idle_session(providers, session, &started.instance_id).await {
            return;
        }
    }
}

/// Closes the app-server unless a turn arrived meanwhile, and records the session `stopped` on
/// every thread attached to it. False when a turn or activity kept it open.
async fn release_idle_session(
    providers: &Providers,
    session: &Arc<CodexSession>,
    instance_id: &str,
) -> bool {
    {
        let mut sessions = providers.codex.by_instance.lock().await;
        if !sessions
            .get(instance_id)
            .is_some_and(|live| Arc::ptr_eq(live, session))
        {
            return true;
        }
        if !lock(&session.turns).is_empty()
            || lock(&session.last_activity).elapsed() < super::IDLE_TIMEOUT
        {
            return false;
        }
        sessions.remove(instance_id);
    }
    session.client.shutdown(Duration::from_secs(2)).await;
    lock(&session.mcp).clear();
    let mut payload = lock(&session.payload).clone();
    payload["status"] = json!("stopped");
    payload["updatedAt"] = json!(now_iso());
    let threads = lock(&session.bound).clone();
    let events = threads
        .iter()
        .flat_map(|thread| session_events(thread, "codex", instance_id, &payload, false))
        .collect();
    if let Err(error) = write_by_thread(providers.engine(), events).await {
        eprintln!("codex: failed to record the idle stop: {error}");
    }
    true
}

/// Unloads an idle thread from the shared app-server (`thread/unsubscribe`) and records
/// `provider-session.detached`; its next turn resumes it.
async fn detach_idle(
    providers: &Providers,
    session: &CodexSession,
    started: &super::Started,
    native_thread_id: &str,
) {
    let thread_id = &started.thread_id;
    if !session.unload(native_thread_id, thread_id).await {
        return;
    }
    let now = now_iso();
    let event = Event::new(
        thread_id,
        "provider-session.detached",
        &now,
        json!({
            "providerSessionId": session.provider_session_id,
            "detachedAt": now,
            "reason": "Idle thread unloaded from the shared provider session.",
        }),
    )
    .driver(Some("codex"))
    .instance(Some(&started.instance_id));
    if let Err(error) = providers.engine().write(vec![event], Vec::new()).await {
        eprintln!("codex: failed to record the idle detach: {error}");
    }
}

impl CodexSession {
    /// `hasPendingBackgroundWork`, for one native thread's turns and subagents or for all.
    fn has_pending_work(&self, native_thread_id: Option<&str>) -> bool {
        lock(&self.settled_turns).values().any(|settled| {
            settled.turn.has_background_work()
                && native_thread_id.is_none_or(|native| native == settled.native_thread_id)
        }) || lock(&self.subagents).has_running(native_thread_id)
    }

    /// Unloads a thread from the app-server (`thread/unsubscribe`) and forgets it; its next turn
    /// attaches and resumes it. False when Codex refused, which keeps the thread attached.
    async fn unload(&self, native_thread_id: &str, thread_id: &str) -> bool {
        if let Err(error) = self
            .client
            .request("thread/unsubscribe", json!({"threadId": native_thread_id}))
            .await
        {
            eprintln!("codex: failed to unload an idle thread: {error}");
            return false;
        }
        lock(&self.loaded).remove(native_thread_id);
        lock(&self.routes).remove(native_thread_id);
        lock(&self.bound).retain(|bound| bound != thread_id);
        {
            let mut phase = lock(&self.phase);
            phase.app_by_native.remove(native_thread_id);
            phase.forget_starting(native_thread_id);
        }
        lock(&self.thread_turns).remove(thread_id);
        true
    }

    /// Republishes the session to every attached thread when its startup phase changed
    /// (`reportStartupPhase`).
    fn report_phase(&self) -> Vec<Event> {
        let payload = {
            let mut phase = lock(&self.phase);
            let next = phase.current();
            if next == phase.reported {
                return Vec::new();
            }
            phase.reported.clone_from(&next);
            let mut payload = lock(&self.payload);
            if let Value::Object(object) = &mut *payload {
                object.remove("startupPhase");
                object.remove("startupPhaseThreadId");
                if let Some((name, thread)) = next {
                    object.insert("startupPhase".into(), json!(name));
                    object.insert("startupPhaseThreadId".into(), json!(thread));
                }
                object.insert("updatedAt".into(), json!(now_iso()));
            }
            *payload = canonical_session(payload.clone());
            payload.clone()
        };
        let instance = str_field(&payload, "providerInstanceId")
            .unwrap_or_default()
            .to_owned();
        lock(&self.bound)
            .iter()
            .map(|thread| {
                Event::new(
                    thread,
                    "provider-session.updated",
                    &now_iso(),
                    payload.clone(),
                )
                .driver(Some("codex"))
                .instance(Some(&instance))
            })
            .collect()
    }

    /// `mcpServer/startupStatus/updated`: a thread's servers are starting until each reports in
    /// or its turn opens.
    fn on_mcp_startup(&self, params: &Value) -> Vec<Event> {
        let (Some(native), Some(name)) = (str_field(params, "threadId"), str_field(params, "name"))
        else {
            return Vec::new();
        };
        {
            let mut phase = lock(&self.phase);
            let index = phase
                .starting
                .iter()
                .position(|(starting, _)| starting == native);
            let mut servers =
                index.map_or_else(HashSet::new, |index| phase.starting.remove(index).1);
            if str_field(params, "status") == Some("starting") {
                servers.insert(name.to_owned());
            } else {
                servers.remove(name);
            }
            if !servers.is_empty() && !phase.open.contains(native) {
                match index {
                    Some(index) => phase.starting.insert(index, (native.to_owned(), servers)),
                    None => phase.starting.push((native.to_owned(), servers)),
                }
            }
        }
        self.report_phase()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_modes_map_to_codex_permissions() {
        let (approval, reviewer, sandbox) = turn_permissions("approval-required");
        assert_eq!(approval, "untrusted");
        assert_eq!(reviewer, "user");
        assert_eq!(sandbox, json!({"type": "readOnly"}));
        let (approval, _, sandbox) = turn_permissions("full-access");
        assert_eq!(approval["granular"]["mcp_elicitations"], true);
        assert_eq!(sandbox["type"], "dangerFullAccess");
    }

    #[test]
    fn thread_config_marks_user_stdio_servers() {
        let config = thread_config(
            "t1",
            Some("medium"),
            &json!({"mcp_servers": {"local": {"command": "x"}, "remote": {"url": "http://x"}}}),
            None,
        );
        assert_eq!(config["mcp_servers.local.env.T3CODE_THREAD_ID"], "t1");
        assert!(!config.contains_key("mcp_servers.remote.env.T3CODE_THREAD_ID"));
        assert_eq!(config["model_reasoning_effort"], "medium");
    }

    #[test]
    fn t3_mcp_servers_match_the_ts_adapter() {
        let session = McpProviderSessionConfig {
            environment_id: "env".into(),
            thread_id: "t1".into(),
            provider_session_id: "psid".into(),
            provider_instance_id: "codex".into(),
            endpoint: "http://127.0.0.1:3773/mcp".into(),
            authorization_header: "Bearer TOKEN".into(),
            capabilities: vec![],
            tools: Default::default(),
        };
        let config = thread_config(
            "t1",
            None,
            &json!({"mcp_servers": {"t3-code": {"command": "x"}, "a.b": {"command": "y"}}}),
            Some(&session),
        );
        assert_eq!(
            serde_json::to_string(&config["mcp_servers.t3-code"]).unwrap(),
            r#"{"url":"http://127.0.0.1:3773/mcp","tool_timeout_sec":3900,"http_headers":{"Authorization":"Bearer TOKEN"},"disabled_tools":["t3_thread_wait","delegate_task"]}"#
        );
        assert_eq!(
            serde_json::to_string(&config["mcp_servers.t3-code-direct"]).unwrap(),
            r#"{"url":"http://127.0.0.1:3773/mcp","tool_timeout_sec":3900,"http_headers":{"Authorization":"Bearer TOKEN","t3-direct-tools":"1"},"enabled_tools":["t3_thread_wait","delegate_task"],"omit_tools_from":["code_mode","deferred"]}"#
        );
        // T3's own names and dotted names get no per-thread env override.
        assert!(!config.contains_key("mcp_servers.t3-code.env.T3CODE_THREAD_ID"));
        assert!(!config.keys().any(|key| key.starts_with("mcp_servers.a.b")));
    }
}
