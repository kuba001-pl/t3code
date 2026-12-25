//! Codex sessions over `codex app-server` (JSON-RPC on stdio, `packages/effect-codex-app-server`):
//! one app-server per provider instance serves every thread (`provider-session:…:shared`), each
//! thread is a Codex thread (`thread/start`, or `thread/resume` after a restart) and each run a
//! Codex turn (`turn/start`, `turn/interrupt`). Launch and request parameters follow
//! `CodexAdapterV2.ts` and `CodexProvider.ts` as recorded from the TS server against Codex 0.174.

use std::collections::{HashMap, HashSet, VecDeque};

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, watch};

use super::acp::{AcpClient, Inbound};
use super::codex_adapter::{self, CodexContext, CodexTurn, Pending};
use super::codex_goals::Goals;
use super::codex_items::{APP_READ, drop_app};
use super::codex_session::asking_thread;
use super::codex_start::codex_input;
use super::codex_subagents::{Parent, Registry, Tag};
use super::mcp::McpLease;
use super::{
    Event, ProviderError, Providers, canonical_session, failed, instance_entry, lock,
    session_events,
};
use crate::agent_scope::Agent;
use crate::host::local_servers::has_agent_server_for_threads;
use crate::mcp::client_input::ApprovalRequests;
use crate::mcp::sessions::McpProviderSessionConfig;
use crate::orchestration::delivery::ChildArchive;
use crate::orchestration::engine::Engine;
use crate::orchestration::str_field;
use crate::time::now_iso;

/// The client name Codex records as the originator (`CODEX_CLIENT_NAME`).
pub const CLIENT_NAME: &str = "T3 Code";
/// The T3 Code version the TS server reports in `clientInfo`.
pub const CLIENT_VERSION: &str = "0.1.15";

/// `CodexProviderCapabilitiesV2`.
pub fn capabilities() -> Value {
    json!({
        "sessions": {"supportsMultipleProviderThreadsPerSession": true, "supportsModelSwitchInSession": true,
            "supportsProviderSwitchingViaHandoff": true, "supportsRuntimeModeSwitchInSession": true,
            "pendingRequestsSurviveRestart": false},
        "threads": {"canCreateEmptyThread": true, "canReadThreadSnapshot": true, "canRollbackThread": true,
            "canForkThread": true, "canForkFromTurn": true, "canForkWhileSourceRunning": true,
            "canForkFromSubagentThread": true, "exposesNativeThreadId": true},
        "turns": {"exposesNativeTurnId": true, "emitsTurnStarted": true, "emitsTurnCompleted": true,
            "supportsInterrupt": true, "supportsNativeResume": true, "supportsActiveSteering": true,
            "activeSteeringDuringCompaction": true, "supportsSteeringByInterruptRestart": true,
            "supportsQueuedMessages": true, "terminalStatusQuality": "strong"},
        "streaming": {"streamsAssistantText": true, "streamsReasoning": true, "streamsToolOutput": true,
            "streamsPlanText": true, "emitsMessageCompleted": true},
        "tools": {"exposesToolItemIds": true, "emitsToolStarted": true, "emitsToolCompleted": true,
            "emitsToolOutput": true, "supportsMcpTools": true, "supportsDynamicToolCallbacks": true},
        "approvals": {"supportsCommandApproval": true, "supportsFileReadApproval": true,
            "supportsFileChangeApproval": true, "supportsApplyPatchApproval": true,
            "approvalsHaveNativeRequestIds": true, "approvalCallbacksAreLiveOnly": true,
            "approvalsCanOriginateFromSubagents": true},
        "planning": {"emitsPlanUpdated": true, "emitsTodoList": true, "emitsProposedPlan": true,
            "supportsStructuredQuestions": true, "planDeltasHaveItemIds": true},
        "subagents": {"supportsSubagents": true, "exposesSubagentThreadIds": true,
            "emitsSubagentLifecycle": true, "canWaitForSubagents": true, "canCloseSubagents": true,
            "canForkSubagentThread": true},
        "context": {"acceptsSystemContext": true, "acceptsDeveloperContext": true,
            "acceptsSyntheticUserContext": true, "canGenerateSummaries": true,
            "canConsumeHandoffSummaries": true, "supportsDeltaHandoff": true,
            "supportsFullThreadHandoff": true, "maxRecommendedHandoffChars": null},
        "checkpointing": {"appCanCheckpointFilesystem": true, "supportsNestedCheckpointScopes": true,
            "providerCanRollbackConversation": true, "providerRollbackReturnsSnapshot": true,
            "providerCanReadConversationSnapshot": true},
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

/// How long Codex may take to archive a thread before it is unloaded instead.
const UNLOAD_TIMEOUT: Duration = Duration::from_secs(10);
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
    pub(super) client: Arc<AcpClient>,
    /// It is T3's own Codex on a ChatGPT connection.
    pub(super) managed: bool,
    /// Keeps that Codex in place while this runs.
    pub(super) lease: Mutex<Option<super::codex_installation::Lease>>,
    pub(super) provider_session_id: String,
    pub(super) payload: Mutex<Value>,
    /// Inbound traffic routed by native thread id.
    pub(super) routes: Mutex<HashMap<String, mpsc::UnboundedSender<Inbound>>>,
    /// Requests from subagent turns that outlived their root turn, by runtime request id, with
    /// the child turn that asked.
    pub(super) late_pending: Mutex<HashMap<String, (Pending, String)>>,
    /// App threads attached to this session, in attach order (`attachedThreadIds`).
    pub(super) bound: Mutex<Vec<String>>,
    pub(super) phase: Mutex<PhaseState>,
    /// Native threads loaded in this app-server, with the config a later load cannot change.
    pub(super) loaded: Mutex<HashMap<String, Loaded>>,
    /// Threads being unloaded; each sender goes once Codex closed its thread (`threadClosings`).
    pub(super) closing: Mutex<HashMap<String, watch::Sender<()>>>,
    pub(super) goals: Goals,
    /// The account's rate limits as Codex last reported them.
    pub(super) limits: Mutex<Value>,
    /// The usage-limit error each provider thread last showed, for a reset time that comes later.
    pub(super) limited: Mutex<HashMap<String, Event>>,
    pub(super) zone: jiff::tz::TimeZone,
    /// What the person allowed for the session, by native thread and in one runtime mode.
    pub(super) approvals: Mutex<HashMap<String, (String, HashSet<&'static str>)>>,
    /// Commands a person is stopping; their end wakes nobody (`userStoppedCommandItemIds`).
    pub(super) stopped_commands: Mutex<HashSet<String>>,
    /// Puts T3's own notifications in line with what Codex sends.
    pub(super) injected: mpsc::UnboundedSender<Inbound>,
    /// The title each native thread was last named (`appliedThreadNames`).
    pub(super) names: Mutex<HashMap<String, String>>,
    pub(super) turns: Mutex<HashMap<String, Arc<ActiveTurn>>>,
    /// Turns started per app thread; the idle detach only fires if none started since.
    pub(super) thread_turns: Mutex<HashMap<String, u64>>,
    /// The MCP credential each attached thread's config carries, held while this app-server runs.
    pub(super) mcp: Mutex<HashMap<String, McpLease>>,
    pub(super) reported: Mutex<ReportedModels>,
    /// Token usage state by native thread (`turnTokenUsageByThread`).
    pub(super) usage: Mutex<HashMap<String, codex_adapter::TurnTokenUsageState>>,
    /// Native subagents of every thread on this app-server (`subagentThreads`).
    pub(super) subagents: Mutex<Registry>,
    /// The root native thread each native subagent thread reports through.
    pub(super) child_roots: Mutex<HashMap<String, String>>,
    /// The last root turn per root native thread: subagent work that outlives it still reports
    /// through it (subagent contexts stay in `activeTurns` after their parent turn ends).
    pub(super) last_roots: Mutex<HashMap<String, LastRoot>>,
    /// MCP servers that failed to start and no turn has shown yet, by native thread
    /// (`mcpStartupFailures`).
    pub(super) mcp_failures: Mutex<HashMap<String, Vec<McpStartupFailure>>>,
    /// MCP sign-ins this app-server waits for, by server.
    pub(super) sign_ins: Mutex<HashMap<String, Arc<super::mcp_live::CodexSignIn>>>,
    /// Completed root turns whose commands or persistent tools still run, by native turn
    /// (`settledTurns`).
    pub(super) settled_turns: Mutex<HashMap<String, SettledTurn>>,
    /// The `additionalContext` each native thread was last sent (`additionalContextByThread`).
    pub(super) contexts: Mutex<HashMap<String, Value>>,
    /// Native threads whose compaction dropped that context (`threadsAwaitingContextRestore`).
    pub(super) compacted: Mutex<HashSet<String>>,
    /// Codex keeps the context in the compacted history since 0.171.
    pub(super) keeps_context: bool,
    pub(super) last_activity: Mutex<tokio::time::Instant>,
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

/// How a native thread was loaded (`loadedConfig`).
#[derive(Default)]
pub(super) struct Loaded {
    /// The user's MCP servers a load configured.
    pub(super) servers: HashSet<String>,
    pub(super) compaction: bool,
    /// What the loading run asked for (`providerThreadLoadKey`); empty until a run loads it.
    pub(super) key: String,
}

pub(super) struct SettledTurn {
    pub(super) native_thread_id: String,
    pub(super) turn: CodexTurn,
    /// Commands settled as cancelled because their shell had exited: a late result still lands
    /// (`unknownOutcomeCommandItemsByTurn`).
    pub(super) unknown: HashSet<String>,
    /// Commands whose end already woke the thread (`offeredContinuationItemsByTurn`).
    pub(super) offered: HashSet<String>,
}

pub(super) struct McpStartupFailure {
    server: String,
    message: String,
    sign_in: bool,
}

/// A root native thread's last turn and how it ended, once it has.
pub(super) type LastRoot = (Parent, Tag, Option<&'static str>);

/// The models Codex reports per native thread (`subagentSelections`). A reroute names one turn;
/// until new settings arrive, the thread's model is unknown.
#[derive(Default)]
pub(super) struct ReportedModels {
    threads: HashMap<String, String>,
    rerouted_turns: HashMap<String, String>,
    rerouted_threads: HashSet<String>,
}

impl ReportedModels {
    pub(super) fn settings(&mut self, native_thread_id: &str, model: Option<&str>) {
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
pub(super) struct PhaseState {
    pub(super) app_by_native: HashMap<String, String>,
    /// Native threads with MCP servers still starting, in insertion order.
    starting: Vec<(String, HashSet<String>)>,
    pub(super) resuming: Vec<String>,
    /// Native threads with an open turn.
    pub(super) open: HashSet<String>,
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

    pub(super) fn forget_starting(&mut self, native: &str) {
        self.starting.retain(|(starting, _)| starting != native);
    }
}

/// The native turn a run is in.
#[derive(Clone, PartialEq)]
pub(super) enum NativeTurn {
    Running(String),
    /// Between two turns: a retry or a goal's next one.
    Waiting,
    Ended,
}

/// T3's own notification: a goal is active now, or was not made active.
pub(super) const GOAL_STARTED: &str = "thread/goal/started";

pub(super) struct ActiveTurn {
    pub(super) thread_id: String,
    pub(super) interrupt: mpsc::UnboundedSender<()>,
    pub(super) pending: Mutex<HashMap<String, Pending>>,
    pub(super) native_thread_id: String,
    pub(super) native_turn: watch::Sender<NativeTurn>,
    pub(super) instance_id: String,
    pub(super) model: String,
    pub(super) runtime_mode: String,
    /// The speed a steer changed to.
    pub(super) tier: Mutex<Option<String>>,
    /// Steers Codex acknowledged but has not recorded, by the client id sent with each.
    pub(super) steers: Mutex<HashSet<String>>,
    /// Steer status changes, written in order with the turn's own events.
    pub(super) steer_updates: mpsc::UnboundedSender<SteerUpdate>,
}

pub(super) struct SteerUpdate {
    pub(super) message_id: String,
    pub(super) status: &'static str,
    pub(super) written: tokio::sync::oneshot::Sender<()>,
}

impl ActiveTurn {
    /// The native turn to steer: while a retry or a goal's next turn is on its way, that one.
    async fn current_turn(&self) -> Option<String> {
        let mut turn = self.native_turn.subscribe();
        let current = turn
            .wait_for(|turn| *turn != NativeTurn::Waiting)
            .await
            .ok()?;
        match &*current {
            NativeTurn::Running(id) => Some(id.clone()),
            _ => None,
        }
    }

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
    pub(super) fn mcp_notices(
        &self,
        session: &CodexSession,
        native_thread_id: &str,
        settings: &Map<String, Value>,
        gateway_sign_in: impl Fn(&str) -> bool,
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
                if shown.get(&failure.server) == Some(&failure.message) {
                    return None;
                }
                // A server T3 relays fails its handshake when T3 must sign it in again.
                let sign_in = failure.sign_in || gateway_sign_in(&failure.server);
                if sign_in
                    && (listed("dismissedMcpSignIns", &failure.server)
                        || listed("disabledAgentMcpServers", &failure.server))
                {
                    return None;
                }
                shown.insert(failure.server.clone(), failure.message.clone());
                Some(turn.mcp_startup_notice(&failure.server, &failure.message, sign_in))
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
    pub(super) fn output_delta(
        &self,
        providers: &Providers,
        params: &Value,
        root_thread: Option<&str>,
    ) {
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

    /// What the process held, once it is gone.
    fn let_go(&self) {
        lock(&self.mcp).clear();
        lock(&self.lease).take();
    }

    /// The app thread a live or settled native turn projects into.
    pub(super) fn turn_thread(&self, native_turn_id: &str) -> Option<String> {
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
    pub(super) async fn apply_thread_name(&self, native_thread_id: &str, name: &str) {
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

    /// `applyServiceTier`: `turn/steer` carries no settings, and the turns Codex starts on its own
    /// reuse the thread's. A tier Codex refuses leaves the turn on its current one.
    async fn set_service_tier(&self, active: &ActiveTurn, selection: &Value) {
        let tier = service_tier(Some(selection)).filter(|_| !self.managed);
        let Some(tier) = tier else {
            return;
        };
        let settings = json!({"threadId": active.native_thread_id, "serviceTier": tier});
        let applied = self.client.request("thread/settings/update", settings);
        if applied.await.is_ok() {
            *lock(&active.tier) = Some(tier);
        }
    }

    /// A tier chosen while a turn of `thread_id` runs.
    pub(super) async fn apply_service_tier(&self, thread_id: &str, selection: &Value) {
        let turns: Vec<_> = lock(&self.turns).values().cloned().collect();
        let mut turns = turns.into_iter();
        if let Some(active) = turns.find(|turn| turn.thread_id == thread_id) {
            self.set_service_tier(&active, selection).await;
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
        let compaction = super::codex_start::background_compaction(providers);
        let config = thread_config(thread_id, None, &codex_config, mcp.as_ref(), compaction);
        let params = json!({
            "threadId": native_thread_id,
            "config": config,
            "excludeTurns": true,
        });
        self.client.request("thread/resume", params).await?;
        Ok(())
    }
}

impl Sessions {
    pub(super) async fn find(&self, provider_session_id: &str) -> Option<Arc<CodexSession>> {
        self.by_instance
            .lock()
            .await
            .values()
            .find(|session| session.provider_session_id == provider_session_id)
            .cloned()
    }

    /// The shared sessions that still run background work of this thread
    /// (`hasPendingBackgroundWorkForThread`).
    pub(super) async fn busy_ids(&self, engine: &Engine, thread_id: &str) -> Vec<String> {
        let sessions: Vec<Arc<CodexSession>> = self
            .by_instance
            .lock()
            .await
            .values()
            .filter(|session| session.has_pending_work(None))
            .cloned()
            .collect();
        if sessions.is_empty() {
            return Vec::new();
        }
        let id = thread_id.to_owned();
        let threads = engine
            .read(move |connection| crate::orchestration::thread::provider_threads(connection, &id))
            .await
            .unwrap_or_default();
        sessions
            .iter()
            .filter(|session| {
                threads.iter().any(|thread| {
                    thread["providerSessionId"] == session.provider_session_id.as_str()
                        && thread["nativeThreadRef"]["nativeId"]
                            .as_str()
                            .is_some_and(|native| session.has_pending_work(Some(native)))
                })
            })
            .map(|session| session.provider_session_id.clone())
            .collect()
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
        let Some(native_turn) = active.current_turn().await else {
            return Some(Err(failure()));
        };
        if let Some(selection) = &message.model_selection {
            session.set_service_tier(&active, selection).await;
        }
        let model = lock(&session.reported)
            .rerouted_turns
            .get(&native_turn)
            .cloned()
            .unwrap_or_else(|| active.model.clone());
        let Ok(input) = codex_input(
            providers,
            &message.attachments,
            &active.instance_id,
            &model,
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
                    "expectedTurnId": native_turn,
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
            if matches!(decision, Some("acceptForSession" | "acceptAlways")) {
                session.allow(&pending);
            }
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
                if matches!(decision, Some("acceptForSession" | "acceptAlways")) {
                    session.allow(&pending);
                }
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
        engine: &Engine,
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
            // The settle that follows this Stop writes the items it ends.
            let ended = {
                let mut turns = lock(&session.settled_turns);
                let Some(settled) = turns.get_mut(&native_turn) else {
                    continue;
                };
                let events = settled.turn.end_background();
                if settled.unknown.is_empty() {
                    turns.remove(&native_turn);
                }
                events
            };
            let shown = ended
                .into_iter()
                .filter(|event| {
                    event.kind == "node.updated" || event.payload["status"] != "interrupted"
                })
                .collect();
            let _ = write_by_thread(engine, shown).await;
        }
        true
    }

    pub async fn note_command_stop(&self, command: &str) {
        for session in self.by_instance.lock().await.values() {
            session.stop_command(command);
        }
    }

    pub async fn abandon_command_stop(&self, command: &str) {
        for session in self.by_instance.lock().await.values() {
            session.keep_command(command);
        }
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
            session.let_go();
        }
    }

    /// The shared app-server stops, with every thread it serves.
    pub async fn release(&self, provider_session_id: &str) -> bool {
        let Some(session) = self.find(provider_session_id).await else {
            return false;
        };
        let instance_id = {
            let sessions = self.by_instance.lock().await;
            sessions
                .iter()
                .find(|(_, live)| Arc::ptr_eq(live, &session))
                .map(|(id, _)| id.clone())
        };
        match instance_id {
            Some(id) => !self.release_instance(&id).await.is_empty(),
            None => false,
        }
    }

    /// `closeInstance`: the instance's shared app-server stops; its id, for the release records.
    pub async fn release_instance(&self, instance_id: &str) -> Vec<String> {
        let Some(session) = self.by_instance.lock().await.remove(instance_id) else {
            return Vec::new();
        };
        session.client.shutdown(Duration::from_secs(2)).await;
        session.let_go();
        vec![session.provider_session_id.clone()]
    }

    /// `provider-session.detach` for one thread of the shared app-server: the thread is unloaded
    /// (`unloadThread`); its MCP credential stays with the live app-server unless revoked.
    pub async fn detach(
        &self,
        engine: &Engine,
        provider_session_id: &str,
        thread_id: &str,
        revoke: bool,
    ) -> bool {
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
        let Some(native) = native else {
            return true;
        };
        lock(&session.bound).retain(|bound| bound != thread_id);
        session
            .unload_unattached(engine, thread_id, false, None)
            .await;
        if lock(&session.phase).app_by_native.contains_key(&native) {
            session.unload(&native, thread_id, false).await;
        }
        true
    }

    /// `unloadThread` with `awaitClosed`: another account resumes this thread from the same home,
    /// which Codex refuses until this app-server has closed it.
    pub async fn release_for_handoff(
        &self,
        engine: &Engine,
        provider_session_id: &str,
        provider_thread: &Value,
        thread_id: &str,
    ) -> Result<(), String> {
        let (Some(session), Some(native)) = (
            self.find(provider_session_id).await,
            provider_thread["nativeThreadRef"]["nativeId"].as_str(),
        ) else {
            return Ok(());
        };
        lock(&session.approvals).remove(native);
        session.goals.drop_load(native);
        tokio::time::timeout(UNLOAD_TIMEOUT, session.unsubscribe_and_await_closed(native))
            .await
            .map_err(|_| "Codex did not close the thread in time.".to_owned())?
            .map_err(|error| error.to_string())?;
        session.forget(native, thread_id);
        session
            .unload_unattached(engine, thread_id, false, Some(native))
            .await;
        Ok(())
    }
}

pub(crate) async fn open_session(
    providers: &Arc<Providers>,
    thread_id: &str,
    instance_id: &str,
    cwd: &str,
    model: &str,
) -> Result<Arc<CodexSession>, ProviderError> {
    let is_open = (providers.codex.by_instance.lock().await).contains_key(instance_id);
    let _installed = match is_open {
        true => None,
        false => Some(providers.installations.hold(instance_id).await),
    };
    let mut sessions = providers.codex.by_instance.lock().await;
    if let Some(session) = sessions.get(instance_id) {
        *lock(&session.last_activity) = tokio::time::Instant::now();
        return Ok(session.clone());
    }
    let mut entry = instance_entry(&providers.engine().config, instance_id);
    let mut lease = None;
    if super::codex_managed::is_managed(&entry) {
        let runtime = providers.status.managed.resolve(instance_id, &entry).await;
        let runtime = runtime.map_err(|refused| ProviderError::Known(refused.detail()))?;
        entry = runtime.entry;
        lease = Some(runtime.lease);
    }
    let agent = Agent {
        thread_id: Some(thread_id),
        shared: true,
        ..Agent::named("codex")
    };
    let launch = super::codex_launch::launch(&entry);
    let zone = super::codex_failure::time_zone(&launch.env);
    let server_cwd = providers.engine().config.cwd.clone();
    let (client, mut inbound) = launch
        .spawn(&server_cwd, "codex app-server", Some(agent))
        .await?;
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
    let (injected, mut injections) = mpsc::unbounded_channel();
    let session = Arc::new(CodexSession {
        client,
        managed: lease.is_some(),
        lease: Mutex::new(lease),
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
        loaded: Mutex::default(),
        closing: Mutex::default(),
        goals: Goals::default(),
        limits: Mutex::default(),
        limited: Mutex::default(),
        zone,
        approvals: Mutex::default(),
        stopped_commands: Mutex::default(),
        injected,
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
        sign_ins: Mutex::default(),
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
        let mut released = Vec::new();
        let mut running = Vec::new();
        let mut released_at = String::new();
        loop {
            let message = tokio::select! {
                biased;
                message = inbound.recv() => message,
                Some(message) = injections.recv() => Some(message),
            };
            let Some(message) = message else {
                break;
            };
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
                        .or_else(|| params["conversationId"].as_str())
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
                released_at = now_iso();
                if let Some(providers) = weak_providers.upgrade() {
                    let bound = lock(&session.bound).clone();
                    let id = &session.provider_session_id;
                    released = super::released_work(providers.engine(), bound, id, true).await;
                }
                running = lock(&session.routes)
                    .drain()
                    .map(|(_, route)| route)
                    .collect();
                for route in &running {
                    let _ = route.send(Inbound::Exited);
                }
                // Credentials end with the process that held them.
                session.let_go();
                lock(&session.settled_turns).clear();
                break;
            }
            if let Inbound::Notification { method, params } = &message {
                session.restore_context(method, params);
                if method == "mcpServer/oauthLogin/completed" {
                    session.sign_in_ended(params);
                }
                if let Some(providers) = weak_providers.upgrade() {
                    match method.as_str() {
                        "account/rateLimits/updated" => {
                            session.on_rate_limits(&providers, params).await;
                            continue;
                        }
                        "thread/closed" => session.on_closed(&providers, params).await,
                        "item/completed" => session.capture_app(&providers, params),
                        _ => {}
                    }
                }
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
            if let Some(providers) = weak_providers.upgrade() {
                late_message(&providers, &session, message).await;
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
            // Its runs settle first.
            for route in running {
                let _ = tokio::time::timeout(Duration::from_secs(10), route.closed()).await;
            }
            let message = exit_message(&session.client).await;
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
            // A session that took its place already told its threads.
            let sessions = providers.codex.by_instance.lock().await;
            if !sessions.contains_key(&instance) {
                let id = &session.provider_session_id;
                super::record_exit(providers.engine(), events, bound, id, "codex").await;
            }
            drop(sessions);
            super::end_released(providers.engine(), released, released_at).await;
        }
    });
    sessions.insert(instance_id.to_owned(), session.clone());
    Ok(session)
}

/// Why the app-server's connection closed, as its runs and session show it.
pub(super) async fn exit_message(client: &AcpClient) -> String {
    let reason = client.exit_reason().await;
    // Codex's client reads no exit code when a signal ended the app-server.
    if client.exit_status().contains("after signal") {
        return super::failure::STREAM_CLOSED.to_owned();
    }
    format!("The provider event stream closed unexpectedly: the {reason}")
}

/// The base `thread/start`/`thread/resume` config (`codexThreadRuntimeParams`).
pub(super) fn thread_config(
    thread_id: &str,
    effort: Option<&str>,
    codex_config: &Value,
    mcp: Option<&McpProviderSessionConfig>,
    compaction: bool,
) -> Map<String, Value> {
    let mcp_config = t3_mcp_config(mcp);
    let mut config = Map::new();
    config.insert("tools.update_plan.enabled".into(), json!(true));
    config.insert("mcp_optional_startup_grace_ms".into(), json!(10000));
    config.insert(
        "features.concurrent_reasoning_summaries".into(),
        json!(true),
    );
    if compaction {
        config.insert("features.async_compaction".into(), json!(true));
        config.insert("suppress_unstable_features_warning".into(), json!(true));
    }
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

/// `getCodexServiceTierOptionValue`.
pub(super) fn service_tier(selection: Option<&Value>) -> Option<String> {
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
            let stopped = lock(&session.stopped_commands).remove(id);
            if item["type"] == "commandExecution"
                && settled.offered.insert(id.to_owned())
                && !stopped
            {
                wake = command_wake(&settled.turn.ctx.thread_id, item);
            }
        }
        if matches!(method, "item/completed" | APP_READ)
            && !settled.turn.has_background_work()
            && settled.unknown.is_empty()
        {
            settled_turns.remove(native_turn);
        }
        (events, wake)
    };
    let _announced = announce(providers, wake.as_ref());
    let _ = write_by_thread(providers.engine(), events).await;
    if let Some(wake) = wake {
        providers.continuations.offer(wake);
    }
    true
}

/// Holds back whoever reads the end of the work this wake is about.
fn announce(
    providers: &Providers,
    wake: Option<&Value>,
) -> Option<super::continuations::Announced> {
    let thread = wake?["threadId"].as_str()?;
    Some(providers.continuations.announce(thread))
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
pub(super) async fn settle_exited_commands(
    engine: Arc<Engine>,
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

pub(super) const ELICITATION: &str = "mcpServer/elicitation/request";

/// What an MCP server asks through Codex: a card, or the answer when none is needed.
pub(super) fn elicitation(
    approvals: &ApprovalRequests,
    turn: &mut CodexTurn,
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
pub(super) fn leave_answer(approvals: &ApprovalRequests, pending: &Pending, result: &Value) {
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
pub(super) async fn late_request(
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
            &mut turn,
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
        let mode = app_thread["runtimeMode"].as_str().unwrap_or_default();
        if let Some(answer) = session.standing_answer(mode, method, params) {
            let _ = session.client.respond(id, answer).await;
            return true;
        }
        turn.on_request(id, method, params, Some(&subagent_node))
    };
    let Some((mut pending, events)) = asked else {
        return false;
    };
    pending.asked_in = asking_thread(params).map(|thread| {
        let mode = app_thread["runtimeMode"].as_str().unwrap_or_default();
        (thread.to_owned(), mode.to_owned())
    });
    let request_id = str_field(&pending.request, "id")
        .unwrap_or_default()
        .to_owned();
    lock(&session.late_pending).insert(request_id, (pending, child_turn.to_owned()));
    let _ = write_by_thread(providers.engine(), events).await;
    true
}

/// A subagent notification that arrives after its root turn ended: it reports through the
/// root's last turn, as a subagent context outlives its parent turn.
pub(super) async fn late_notification(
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
    if method == APP_READ
        && !params["turnId"]
            .as_str()
            .is_some_and(|turn| lock(&session.subagents).is_child_turn(turn))
    {
        drop_app(params);
        return;
    }
    let goal = if method == "turn/started" {
        let turn = params["turn"]["id"].as_str().unwrap_or_default();
        session.stop_orphan(thread, turn, false).await
    } else {
        session.on_goal_message(method, params)
    };
    let _ = write_by_thread(providers.engine(), goal).await;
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
        let wake = (child_turn_ended && ended == Some("completed"))
            .then(|| lock(&session.subagents).completion_wake(thread))
            .flatten();
        let _announced = announce(providers, wake.as_ref());
        let _ = write_by_thread(&engine, events).await;
        for native in unknown {
            spawn_model_lookup(&engine, session, native, tag.clone());
        }
        if child_turn_ended && let Some(turn) = params["turn"]["id"].as_str() {
            lock(&session.late_pending).retain(|_, (_, asked_by)| asked_by != turn);
        }
        if let Some(wake) = wake {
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
pub(super) fn finish_root_turn(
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
pub(super) async fn interrupt_lineage(session: &Arc<CodexSession>, root_native_thread_id: &str) {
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
pub(super) fn terminate_terminals(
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
pub(super) fn spawn_model_lookup(
    engine: &Arc<Engine>,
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
pub(super) async fn seed_resumed_child(engine: &Engine, session: &CodexSession, item: &Value) {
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
    pub(super) fn subagent_items(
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
        engine: &Engine,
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
    pub(super) fn child_events(
        &self,
        method: &str,
        params: &Value,
        tag: &Tag,
    ) -> (Vec<Event>, Vec<String>) {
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
                    if method == APP_READ {
                        drop_app(params);
                    }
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
pub(super) fn recorded_steer<'a>(method: &str, params: &'a Value) -> Option<&'a str> {
    matches!(method, "item/started" | "item/completed")
        .then_some(&params["item"])
        .filter(|item| item["type"] == "userMessage")
        .and_then(|item| item["clientId"].as_str())
}

fn external(key: &str, text: &Value) -> String {
    let text = text.as_str().unwrap_or_default();
    format!("<external_{key}>{text}</external_{key}>")
}

/// The id of the turn `turn/start` answered with.
pub(super) fn native_turn_id(answer: &Value) -> Option<&str> {
    str_field(&answer["turn"], "id")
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
pub(super) async fn sample_prompt_suggestion(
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
    engine: &Engine,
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

/// What still arrives for a run that has settled.
pub(super) async fn late_messages(
    providers: &Arc<Providers>,
    session: &Arc<CodexSession>,
    backlog: &mut VecDeque<Inbound>,
    inbound: &mut mpsc::UnboundedReceiver<Inbound>,
) {
    inbound.close();
    while let Some(message) = backlog.pop_front().or_else(|| inbound.try_recv().ok()) {
        late_message(providers, session, message).await;
    }
}

async fn late_message(providers: &Arc<Providers>, session: &Arc<CodexSession>, message: Inbound) {
    match message {
        Inbound::Notification { method, params } => {
            late_notification(providers, session, &method, &params).await;
        }
        Inbound::Request { id, method, params } => {
            let shown = late_request(providers, session, id.clone(), &method, &params).await;
            if !shown {
                let refusal = "No T3 Code turn is waiting for this request.";
                let _ = session.client.respond_error(id, -32000, refusal).await;
            }
        }
        _ => {}
    }
}

/// Starts the wait after which a settled run's thread is unloaded.
pub(super) fn release_after(
    providers: Arc<Providers>,
    session: Arc<CodexSession>,
    started: super::Started,
    native: String,
) {
    let generation = lock(&session.thread_turns).get(&started.thread_id).copied();
    *lock(&session.last_activity) = tokio::time::Instant::now();
    tokio::spawn(async move {
        release_when_idle(&providers, &session, &started, &native, generation).await;
    });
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
    let mut pin = super::idle::Pin::default();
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
            let archive = child_archive(providers.engine(), thread_id).await;
            // Unloading now would miss the archive once the parent takes the result.
            if archive == Some(ChildArchive::AwaitingDelivery) {
                tokio::time::sleep(super::IDLE_TIMEOUT).await;
                continue;
            }
            let archive = archive == Some(ChildArchive::Ready);
            detach_idle(providers, session, started, native_thread_id, archive).await;
            unloaded = true;
        }
        // The busy thread's own turn end starts the next wait.
        if !lock(&session.turns).is_empty() {
            return;
        }
        let last_activity = *lock(&session.last_activity);
        let quiet = last_activity.elapsed();
        if quiet < super::IDLE_TIMEOUT {
            tokio::time::sleep(super::IDLE_TIMEOUT.saturating_sub(quiet)).await;
            continue;
        }
        let bound = lock(&session.bound).clone();
        let mut awaited = false;
        for thread in &bound {
            awaited |= child_archive(providers.engine(), thread).await
                == Some(ChildArchive::AwaitingDelivery);
        }
        let is_working =
            session.has_pending_work(None) || has_agent_server_for_threads(bound).await;
        if (is_working || awaited) && pin.holds(last_activity, is_working) {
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
    session.let_go();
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

async fn child_archive(engine: &Engine, thread_id: &str) -> Option<ChildArchive> {
    let id = thread_id.to_owned();
    engine
        .read(move |connection| {
            Ok(crate::orchestration::delivery::child_archive(connection, &id).unwrap_or_default())
        })
        .await
        .unwrap_or_default()
}

/// Unloads an idle thread from the shared app-server and records
/// `provider-session.detached`; its next turn resumes it.
async fn detach_idle(
    providers: &Providers,
    session: &CodexSession,
    started: &super::Started,
    native_thread_id: &str,
    archive: bool,
) {
    let thread_id = &started.thread_id;
    if !session.unload(native_thread_id, thread_id, archive).await {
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
    session
        .unload_unattached(providers.engine(), thread_id, true, None)
        .await;
}

impl CodexSession {
    /// `hasPendingBackgroundWork`, for one native thread's turns and subagents or for all.
    pub(super) fn has_pending_work(&self, native_thread_id: Option<&str>) -> bool {
        lock(&self.settled_turns).values().any(|settled| {
            settled.turn.has_background_work()
                && native_thread_id.is_none_or(|native| native == settled.native_thread_id)
        }) || lock(&self.subagents).has_running(native_thread_id)
    }

    /// `unloadUnattachedProviderThreads`: a thread that is let go takes the native subagents it
    /// started with it, which hold their own MCP servers until unloaded. A child someone opened
    /// is attached and stays loaded, and `keep_busy` keeps one that still works.
    /// `closed` already left the app-server.
    async fn unload_unattached(
        &self,
        engine: &Engine,
        thread_id: &str,
        keep_busy: bool,
        closed: Option<&str>,
    ) {
        let id = thread_id.to_owned();
        let threads = engine
            .read(move |connection| crate::orchestration::thread::provider_threads(connection, &id))
            .await
            .unwrap_or_default();
        for thread in threads {
            let Some(native) = thread["nativeThreadRef"]["nativeId"].as_str() else {
                continue;
            };
            let owner = thread["appThreadId"].as_str().unwrap_or(thread_id);
            if thread["providerSessionId"] != self.provider_session_id.as_str()
                || closed == Some(native)
                || lock(&self.bound).iter().any(|bound| bound == owner)
                || (keep_busy && (owner == thread_id || self.has_pending_work(Some(native))))
            {
                continue;
            }
            let archive = child_archive(engine, owner).await == Some(ChildArchive::Ready);
            self.unload(native, owner, archive).await;
        }
    }

    /// Unloads a thread from the app-server (`thread/unsubscribe`, or `thread/archive`, which
    /// closes it at once) and forgets it; its next turn attaches and resumes it. False when Codex
    /// refused, which keeps the thread attached.
    async fn unload(&self, native_thread_id: &str, thread_id: &str, archive: bool) -> bool {
        lock(&self.approvals).remove(native_thread_id);
        // Another writer can take an unloaded thread, so its goal is no longer T3's to pause.
        self.goals.drop_load(native_thread_id);
        let archived = archive
            && match tokio::time::timeout(
                UNLOAD_TIMEOUT,
                self.client
                    .request("thread/archive", json!({"threadId": native_thread_id})),
            )
            .await
            {
                Ok(Ok(_)) => true,
                Ok(Err(error)) => {
                    eprintln!("codex: failed to archive a finished delegated thread: {error}");
                    false
                }
                Err(_) => {
                    eprintln!("codex: archiving a finished delegated thread timed out");
                    false
                }
            };
        // A failed archive may have left the thread loaded.
        if !archived && let Err(error) = self.unsubscribe(native_thread_id).await {
            eprintln!("codex: failed to unload an idle thread: {error}");
            return false;
        }
        self.forget(native_thread_id, thread_id);
        true
    }

    /// Codex no longer has the thread loaded.
    fn forget(&self, native_thread_id: &str, thread_id: &str) {
        self.goals.end_orphan(native_thread_id, None);
        lock(&self.loaded).remove(native_thread_id);
        lock(&self.routes).remove(native_thread_id);
        lock(&self.bound).retain(|bound| bound != thread_id);
        {
            let mut phase = lock(&self.phase);
            phase.app_by_native.remove(native_thread_id);
            phase.forget_starting(native_thread_id);
        }
        lock(&self.thread_turns).remove(thread_id);
    }

    /// Republishes the session to every attached thread when its startup phase changed
    /// (`reportStartupPhase`).
    pub(super) fn report_phase(&self) -> Vec<Event> {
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
            false,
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
            true,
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
