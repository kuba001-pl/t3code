//! Grok Build sessions over the Cursor Agent SDK (`packages/provider-cursor/src/server/adapter.ts`
//! `makeCursorAdapterV2` with `CursorAgentSdkProcessRunner`): one Cursor agent per thread, held by
//! the shared SDK worker (`cursor_worker.rs`); a turn is one SDK run whose interaction updates
//! `cursor_adapter.rs` maps. The API key is the instance's `CURSOR_API_KEY` or its sign-in.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};

use super::cursor_adapter::{self, CursorContext, CursorTurn, DRIVER};
use super::cursor_worker::{RunItem, Worker, WorkerFailure, WorkerPool};
use super::mcp::McpLease;
use super::{
    ProviderError, Providers, RunStartContext, Started, Writer, begin_run, canonical_session,
    checkpoint_effects, failed, finalize, lock, run_settled, session_events, superseded,
    superseded_events,
};
use crate::host::local_servers::has_agent_server_for_threads;
use crate::orchestration::handoff_turn::Records;
use crate::orchestration::sink::Event;
use crate::orchestration::{ids, str_field};
use crate::time::now_iso;

/// How long an interrupted run gets to report its end before the turn is ended for it.
const INTERRUPT_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const WORKER_CLOSE_TIMEOUT: Duration = Duration::from_secs(3);
const T3_MCP_SERVER: &str = "t3-code";
/// `CURSOR_AGENT_SETTING_SOURCES`.
const SETTING_SOURCES: [&str; 5] = ["project", "user", "team", "mdm", "plugins"];
/// `CURSOR_BACKGROUND_WAIT_INSTRUCTIONS`.
const BACKGROUND_WAIT_INSTRUCTIONS: &str = "To wait for a background shell you started (tests, a build), call `t3_background_wait` with `taskIds: [\"<shellId or pid>\"]` (as strings) before you end your turn. It returns at once, and T3 wakes you when the shell exits. If it ends only after the user acts, such as approving a sign-in link you sent, also pass `needsUserAction: true`. Do not mark work you leave running, or PRs.";
/// The steer outcome that makes the orchestrator restart the turn instead.
pub const STEER_DECLINED: &str = "steer-declined";

/// `CursorProviderCapabilitiesV2`.
pub fn capabilities() -> Value {
    json!({
        "sessions": {"supportsMultipleProviderThreadsPerSession": false,
            "supportsModelSwitchInSession": true, "supportsProviderSwitchingViaHandoff": true,
            "supportsRuntimeModeSwitchInSession": false, "pendingRequestsSurviveRestart": false},
        "threads": {"canCreateEmptyThread": true, "canReadThreadSnapshot": true,
            "canRollbackThread": true, "canForkThread": false, "canForkFromTurn": false,
            "canForkFromSubagentThread": false, "exposesNativeThreadId": true},
        "turns": {"exposesNativeTurnId": true, "emitsTurnStarted": true, "emitsTurnCompleted": true,
            "supportsInterrupt": true, "supportsNativeResume": true, "supportsActiveSteering": true,
            "activeSteeringInterruptsTools": true, "activeSteeringAcceptsAttachments": false,
            "supportsSteeringByInterruptRestart": true, "supportsQueuedMessages": true,
            "terminalStatusQuality": "strong"},
        "streaming": {"streamsAssistantText": true, "streamsReasoning": true,
            "streamsToolOutput": true, "streamsPlanText": true, "emitsMessageCompleted": true},
        "tools": {"exposesToolItemIds": true, "emitsToolStarted": true, "emitsToolCompleted": true,
            "emitsToolOutput": true, "supportsMcpTools": true, "supportsDynamicToolCallbacks": false,
            "supportsBackgroundWait": true},
        "approvals": {"supportsCommandApproval": false, "supportsFileReadApproval": false,
            "supportsFileChangeApproval": false, "supportsApplyPatchApproval": false,
            "approvalsHaveNativeRequestIds": false, "approvalCallbacksAreLiveOnly": false,
            "approvalsCanOriginateFromSubagents": false},
        "planning": {"emitsPlanUpdated": true, "emitsTodoList": true, "emitsProposedPlan": true,
            "supportsStructuredQuestions": false, "planDeltasHaveItemIds": true},
        "subagents": {"supportsSubagents": true, "exposesSubagentThreadIds": false,
            "emitsSubagentLifecycle": true, "canWaitForSubagents": true,
            "canCloseSubagents": false, "canForkSubagentThread": false},
        "context": {"acceptsSystemContext": false, "acceptsDeveloperContext": false,
            "acceptsSyntheticUserContext": true, "canGenerateSummaries": true,
            "canConsumeHandoffSummaries": true, "supportsDeltaHandoff": true,
            "supportsFullThreadHandoff": true, "maxRecommendedHandoffChars": null},
        "checkpointing": {"appCanCheckpointFilesystem": true, "supportsNestedCheckpointScopes": true,
            "providerCanRollbackConversation": true, "providerRollbackReturnsSnapshot": true,
            "providerCanReadConversationSnapshot": true},
        "identity": {"nativeThreadIds": "strong", "nativeTurnIds": "strong",
            "nativeItemIds": "weak", "nativeRequestIds": "none"},
        "runtimePolicy": {"enforcement": "native"},
    })
}

type SdkModels = Mutex<HashMap<String, Vec<Value>>>;

/// The raw SDK model list of each instance's last catalog read (`catalogSdkModels`).
fn sdk_models() -> &'static SdkModels {
    static MODELS: OnceLock<SdkModels> = OnceLock::new();
    MODELS.get_or_init(Mutex::default)
}

pub(crate) fn remember_sdk_models(instance_id: &str, models: Vec<Value>) {
    lock(sdk_models()).insert(instance_id.to_owned(), models);
}

pub(super) fn instance_sdk_models(instance_id: &str) -> Vec<Value> {
    lock(sdk_models())
        .get(instance_id)
        .cloned()
        .unwrap_or_default()
}

/// What the native conversation was told since it started or was last compacted.
#[derive(Clone)]
struct Told {
    agent: String,
    orchestration: bool,
    device: bool,
    browser: bool,
    background_wait: bool,
    runtime: Option<String>,
}

impl Told {
    fn forgotten(agent: &str) -> Self {
        Self {
            agent: agent.to_owned(),
            orchestration: false,
            device: false,
            browser: false,
            background_wait: false,
            runtime: None,
        }
    }
}

/// A stopped run's request: Cursor drops a run stopped before its first checkpoint.
#[derive(Clone)]
struct Interrupted {
    agent: String,
    run_id: String,
    text: String,
    message: Value,
    runtime_instructions: Option<String>,
}

/// One open Cursor agent in the worker (`CursorLiveAgent` with the process runner's session).
pub(super) struct LiveAgent {
    worker: Arc<Worker>,
    session_id: u64,
    agent_id: String,
    store_cwd: String,
    closed: AtomicBool,
}

impl LiveAgent {
    fn is_alive(&self) -> bool {
        !self.closed.load(Ordering::SeqCst) && self.worker.is_alive()
    }

    async fn request(&self, mut frame: Value, method: &str) -> Result<Value, WorkerFailure> {
        frame["sessionId"] = json!(self.session_id);
        self.worker.request(frame, method).await
    }

    pub(super) async fn stop_shell(&self, id: &str) {
        let frame = json!({"type": "stopBackgroundShell", "shellId": id});
        let _ = self.request(frame, "shell.stop").await;
    }
}

pub(super) enum Command {
    Interrupt,
    /// The background shells changed.
    Shells,
    Steer {
        text: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
}

pub(super) struct ActiveTurn {
    provider_turn_id: String,
    pub(super) run_id: String,
    pub(super) commands: mpsc::UnboundedSender<Command>,
    /// Cursor reported the turn's end, though the run may still settle.
    pub(super) ended: AtomicBool,
}

pub struct CursorSession {
    pub(super) thread_id: String,
    pub(super) instance_id: String,
    provider_session_id: String,
    payload: Mutex<Value>,
    live: Mutex<Option<Arc<LiveAgent>>>,
    told: Mutex<Option<Told>>,
    interrupted: Mutex<Option<Interrupted>>,
    /// The agent whose last run was a native resume: that run may stop before it checkpoints,
    /// though the request it continued is still in the history.
    resumed: Mutex<Option<String>>,
    blocked: Mutex<BTreeSet<String>>,
    startup_phase: Mutex<Option<String>>,
    pub(super) active: Mutex<Option<Arc<ActiveTurn>>>,
    pub(super) shells: Mutex<super::cursor_shells::Shells>,
    turns: AtomicU64,
    mcp: Mutex<Option<McpLease>>,
    pub(super) gone: AtomicBool,
}

#[derive(Default)]
pub struct Sessions {
    pub(super) pool: Arc<WorkerPool>,
    by_session: tokio::sync::Mutex<HashMap<String, Arc<CursorSession>>>,
}

impl Sessions {
    pub(super) async fn get(&self, provider_session_id: &str) -> Option<Arc<CursorSession>> {
        self.by_session
            .lock()
            .await
            .get(provider_session_id)
            .cloned()
    }

    pub async fn live_ids(&self) -> Vec<String> {
        self.by_session.lock().await.keys().cloned().collect()
    }

    /// The sessions with shells left running (`hasPendingBackgroundWork`).
    pub async fn busy_ids(&self) -> Vec<String> {
        self.by_session
            .lock()
            .await
            .iter()
            .filter(|(_, session)| session.runs_shells())
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub async fn interrupt(&self, provider_session_id: &str, provider_turn_id: &str) -> bool {
        let Some(session) = self.get(provider_session_id).await else {
            return false;
        };
        if let Some(active) = lock(&session.active).clone()
            && active.provider_turn_id == provider_turn_id
        {
            let _ = active.commands.send(Command::Interrupt);
        }
        true
    }

    /// `steerTurn`; `None` when the session is not a Grok Build one. A declined steer is
    /// `Err(STEER_DECLINED)`.
    pub async fn steer(
        &self,
        provider_session_id: &str,
        provider_turn_id: &str,
        text: String,
    ) -> Option<Result<(), String>> {
        let session = self.get(provider_session_id).await?;
        let not_active = || format!("Grok Build provider turn {provider_turn_id} is not active.");
        let active = lock(&session.active)
            .clone()
            .filter(|active| active.provider_turn_id == provider_turn_id);
        let Some(active) = active else {
            return Some(Err(not_active()));
        };
        if text.trim().is_empty() {
            return Some(Err("Grok Build steer requires non-empty text.".into()));
        }
        let (reply, answer) = oneshot::channel();
        if active
            .commands
            .send(Command::Steer { text, reply })
            .is_err()
        {
            return Some(Err(not_active()));
        }
        Some(answer.await.unwrap_or_else(|_| Err(not_active())))
    }

    /// The thread's session, when no turn runs in it, closed and recorded stopped.
    pub async fn release_thread(&self, thread_id: &str) -> Option<Event> {
        let session = {
            let mut sessions = self.by_session.lock().await;
            let id = sessions
                .iter()
                .find(|(_, session)| {
                    session.thread_id == thread_id && lock(&session.active).is_none()
                })
                .map(|(id, _)| id.clone())?;
            sessions.remove(&id)
        }?;
        session.close(&self.pool).await;
        let mut payload = lock(&session.payload).clone();
        payload["status"] = json!("stopped");
        payload["updatedAt"] = json!(now_iso());
        Some(session.session_event(payload))
    }

    pub async fn detach(&self, provider_session_id: &str) -> bool {
        let Some(session) = self.by_session.lock().await.remove(provider_session_id) else {
            return false;
        };
        session.close(&self.pool).await;
        true
    }

    /// `closeInstance`: the instance's Grok Build sessions close; their ids, for the release
    /// records.
    pub async fn release_instance(&self, instance_id: &str) -> Vec<String> {
        let taken: Vec<(String, Arc<CursorSession>)> = {
            let mut sessions = self.by_session.lock().await;
            let ids: Vec<String> = sessions
                .iter()
                .filter(|(_, session)| lock(&session.payload)["providerInstanceId"] == instance_id)
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| sessions.remove(&id).map(|session| (id, session)))
                .collect()
        };
        futures_util::future::join_all(taken.iter().map(|(_, session)| session.close(&self.pool)))
            .await;
        taken.into_iter().map(|(id, _)| id).collect()
    }

    pub async fn shutdown(&self) {
        let sessions: Vec<Arc<CursorSession>> = self
            .by_session
            .lock()
            .await
            .drain()
            .map(|(_, session)| session)
            .collect();
        futures_util::future::join_all(sessions.iter().map(|session| session.close(&self.pool)))
            .await;
        self.pool.shutdown().await;
    }
}

impl CursorSession {
    pub(super) fn live(&self) -> Option<Arc<LiveAgent>> {
        lock(&self.live).clone()
    }

    /// `closeSession`: the agent closes in the worker, which this session stops using.
    async fn close(&self, pool: &WorkerPool) {
        self.gone.store(true, Ordering::SeqCst);
        let live = lock(&self.live).take();
        if let Some(live) = live {
            self.end_shells(&live).await;
            close_agent(pool, &live).await;
        }
        lock(&self.mcp).take();
    }

    /// `nextTurnLaunches`: no turn is open and no agent is live.
    fn next_turn_launches(&self) -> bool {
        lock(&self.active).is_none() && self.live().is_none_or(|live| !live.is_alive())
    }

    fn session_event(&self, payload: Value) -> Event {
        Event::new(
            &self.thread_id,
            "provider-session.updated",
            &now_iso(),
            canonical_session(payload),
        )
        .driver(Some(DRIVER))
        .instance(Some(&self.instance_id))
    }

    /// The session record as the runtime reports it (the `providerSession` getter).
    fn reported_payload(&self) -> Value {
        let mut payload = lock(&self.payload).clone();
        let phase = lock(&self.startup_phase)
            .clone()
            .or_else(|| self.next_turn_launches().then(|| "launch".to_owned()));
        if let Some(phase) = phase {
            payload["startupPhase"] = json!(phase);
        }
        payload
    }

    /// `emitStartupPhase`: the session record republished when its startup phase changes.
    fn startup_phase_event(&self, requested: Option<&str>) -> Option<Event> {
        let phase = requested
            .map(str::to_owned)
            .or_else(|| self.next_turn_launches().then(|| "launch".to_owned()));
        {
            let mut current = lock(&self.startup_phase);
            if *current == phase {
                return None;
            }
            current.clone_from(&phase);
        }
        let mut payload = lock(&self.payload).clone();
        if let Some(phase) = phase {
            payload["startupPhase"] = json!(phase);
        }
        payload["updatedAt"] = json!(now_iso());
        Some(self.session_event(payload))
    }
}

/// `release(closeInWorker)` for an open agent: `closeSession` in the worker, then its lease.
async fn close_agent(pool: &WorkerPool, live: &LiveAgent) {
    if live.closed.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = tokio::time::timeout(
        WORKER_CLOSE_TIMEOUT,
        live.request(json!({"type": "closeSession"}), "agent.close"),
    )
    .await;
    live.worker.forget_shells(live.session_id);
    pool.release(&live.worker).await;
}

/// The instance's settings entry.
fn instance(providers: &Providers, instance_id: &str) -> Value {
    super::instance_entry(&providers.engine().config, instance_id)
}

/// A variable of the instance's environment over the server's
/// (`mergeProviderInstanceEnvironment`).
pub(crate) fn instance_env_value(instance: &Value, name: &str) -> Option<String> {
    super::acp_flavor::instance_env(instance)
        .into_iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value)
        .or_else(|| std::env::var(name).ok())
}

/// `auth.requireApiKey`: the configured key, else the instance's Grok Build sign-in, and neither
/// while a sign-in or sign-out is changing it (`withAccess`).
fn api_key(providers: &Providers, instance_id: &str) -> Result<String, String> {
    if super::auth::is_changing(providers, instance_id) {
        return Err(
            "Grok Build sign-in or sign-out is in progress. Try again after it finishes.".into(),
        );
    }
    super::cursor_auth::api_key(
        &providers.engine().config.secrets_dir(),
        instance_id,
        &instance(providers, instance_id),
    )
    .ok_or_else(|| "Sign in with Grok Build or add CURSOR_API_KEY in provider settings.".into())
}

/// The instance's model catalog: the models its last status probe found.
fn catalog(providers: &Providers, instance_id: &str) -> Vec<Value> {
    super::status::cached_snapshot(&providers.engine().config.caches_dir(), instance_id)
        .and_then(|snapshot| snapshot["models"].as_array().cloned())
        .unwrap_or_default()
}

/// `getProviderOptionCurrentValue` without a selection.
fn option_current_value(descriptor: &Value) -> Option<Value> {
    if descriptor["type"] == "boolean" {
        return descriptor
            .get("currentValue")
            .filter(|value| value.is_boolean())
            .cloned();
    }
    if let Some(current) = descriptor
        .get("currentValue")
        .filter(|value| value.as_str().is_some_and(|text| !text.is_empty()))
    {
        return Some(current.clone());
    }
    descriptor["options"]
        .as_array()?
        .iter()
        .find(|option| option["isDefault"] == true)
        .map(|option| option["id"].clone())
}

/// `String(value)`.
fn js_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(flag) => flag.to_string(),
        other => cursor_adapter::number(other),
    }
}

fn same_trimmed(left: &Value, right: &Value) -> bool {
    left.as_str().map(str::trim) == right.as_str().map(str::trim)
}

/// `cursorSdkModelSelection`.
pub(crate) fn sdk_model_selection(selection: &Value, models: &[Value], sdk: &[Value]) -> Value {
    let model = str_field(selection, "model").unwrap_or_default();
    let explicit: Vec<Value> = selection["options"].as_array().cloned().unwrap_or_default();
    let descriptors: Vec<Value> = models
        .iter()
        .find(|entry| entry["slug"] == model)
        .and_then(|entry| {
            entry["capabilities"]["optionDescriptors"]
                .as_array()
                .cloned()
        })
        .unwrap_or_default();
    // Some Cursor plans reject runs that leave a catalog parameter unset; Fast stays off.
    let defaults = descriptors.iter().filter_map(|descriptor| {
        if explicit
            .iter()
            .any(|option| option["id"] == descriptor["id"])
        {
            return None;
        }
        let value = if descriptor["id"] == "fastMode" {
            Some(json!(false))
        } else {
            option_current_value(descriptor)
        }?;
        Some(json!({"id": descriptor["id"], "value": value}))
    });
    let params: Vec<Value> = explicit
        .iter()
        .cloned()
        .chain(defaults)
        .map(|option| {
            let id = match option["id"].as_str() {
                Some("contextWindow") => "context",
                Some("fastMode") => "fast",
                Some(other) => other,
                None => "",
            };
            json!({"id": id, "value": js_string(&option["value"])})
        })
        .collect();
    let sdk_model = sdk.iter().find(|entry| {
        entry["id"] == model
            || entry["aliases"]
                .as_array()
                .is_some_and(|aliases| aliases.iter().any(|alias| alias == model))
    });
    // The SDK infers Max Mode from a model list it never refreshes.
    let max_mode = !params.is_empty() && {
        let variants: Vec<&Value> = sdk_model
            .and_then(|entry| entry["variants"].as_array())
            .into_iter()
            .flatten()
            .filter(|variant| {
                params.iter().all(|param| {
                    variant["params"].as_array().is_some_and(|candidates| {
                        candidates.iter().any(|candidate| {
                            same_trimmed(&candidate["id"], &param["id"])
                                && same_trimmed(&candidate["value"], &param["value"])
                        })
                    })
                })
            })
            .collect();
        !variants.is_empty() && variants.iter().all(|variant| variant["isMaxMode"] == true)
    };
    let mut out = json!({"id": if model == "auto" { "default" } else { model }});
    if !params.is_empty() {
        out["params"] = Value::Array(params);
    }
    if max_mode {
        out["maxMode"] = json!(true);
    }
    out
}

/// `cursorRuntimeAgentPolicy`: `(autoReview, sandboxEnabled)` for a runtime mode.
fn runtime_policy(runtime_mode: &str) -> (bool, bool) {
    let auto_review = runtime_mode == "approval-required" || runtime_mode == "auto";
    (
        auto_review,
        runtime_mode != "full-access" && !(cfg!(windows) && auto_review),
    )
}

/// `cursorLoadsProjectConfig`.
fn loads_project_config(runtime_mode: &str) -> bool {
    let (auto_review, sandbox) = runtime_policy(runtime_mode);
    runtime_mode == "full-access" && !auto_review && !sandbox
}

fn agent_mode(start: &RunStartContext) -> &'static str {
    if start.interaction_mode == "plan" {
        "plan"
    } else {
        "agent"
    }
}

/// `makeCursorAgentOptions` with the driver's API key.
fn agent_options(start: &RunStartContext, models: &[Value], sdk: &[Value], api_key: &str) -> Value {
    let (auto_review, sandbox) = runtime_policy(&start.runtime_mode);
    let sources: Vec<&str> = SETTING_SOURCES
        .iter()
        .copied()
        .filter(|source| *source != "project" || loads_project_config(&start.runtime_mode))
        .collect();
    let mut local = json!({"cwd": start.cwd});
    if !start.workspace.folders.is_empty() {
        local["dirs"] = json!(start.workspace.extra_roots);
    }
    local["autoReview"] = json!(auto_review);
    local["settingSources"] = json!(sources);
    local["sandboxOptions"] = json!({"enabled": sandbox});
    local["enableAgentRetries"] = json!(true);
    json!({
        "model": sdk_model_selection(&start.run["modelSelection"], models, sdk),
        "name": format!("T3 Code {}", start.thread_id),
        "mode": agent_mode(start),
        "apiKey": api_key,
        "local": local,
    })
}

/// `cursorMcpServers`: the user's servers, then T3's own.
fn mcp_servers(config: &crate::mcp::sessions::McpProviderSessionConfig) -> Map<String, Value> {
    use crate::host::agent_tools::variable_record;
    let mut servers = Map::new();
    for server in &config.tools.servers {
        let transport = &server["transport"];
        servers.insert(
            server["name"].as_str().unwrap_or_default().to_owned(),
            if transport["type"] == "stdio" {
                json!({"type": "stdio", "command": transport["command"],
                    "args": transport["args"], "env": variable_record(&transport["env"])})
            } else {
                json!({"type": "http", "url": transport["url"],
                    "headers": variable_record(&transport["headers"])})
            },
        );
    }
    servers.insert(
        T3_MCP_SERVER.into(),
        json!({"type": "http", "url": config.endpoint,
            "headers": {"Authorization": config.authorization_header}}),
    );
    servers
}

/// The T3 tools a send carries.
#[derive(Clone, Copy)]
struct Tools {
    mcp: bool,
    device: bool,
    browser: bool,
}

/// `t3OrchestrationPrompt` with Cursor's background-wait note.
fn orchestration_prompt(prompt: &str, tools: Tools, delivered: &Told) -> String {
    if !tools.mcp {
        return prompt.to_owned();
    }
    let mut parts: Vec<String> = Vec::new();
    if delivered.orchestration {
        if tools.browser && !delivered.browser {
            parts.push(
                super::instructions::BROWSER_TOOL_INSTRUCTIONS
                    .trim()
                    .to_owned(),
            );
        }
        if tools.device && !delivered.device {
            parts.push(super::instructions::device_instructions().trim().to_owned());
        }
    } else {
        let mut text = super::instructions::orchestration_instructions();
        if tools.browser {
            text.push_str(&format!(
                "\n{}\n",
                super::instructions::BROWSER_TOOL_INSTRUCTIONS.trim()
            ));
        }
        if tools.device {
            text.push_str(&format!(
                "\n{}\n",
                super::instructions::device_instructions()
            ));
        }
        parts.push(text.trim().to_owned());
    }
    if !delivered.background_wait {
        parts.push(BACKGROUND_WAIT_INSTRUCTIONS.trim().to_owned());
    }
    if parts.is_empty() {
        return prompt.to_owned();
    }
    format!(
        "<t3_code_orchestration_instructions>{}</t3_code_orchestration_instructions>\n\n<user_request>\n{prompt}\n</user_request>",
        parts.join("\n\n").trim()
    )
}

/// The agent feedback mode the settings ask for.
fn agent_feedback(providers: &Providers) -> String {
    crate::server_config::read_settings(&providers.engine().config.settings_path())
        .get("agentFeedback")
        .and_then(|feedback| feedback.get("mode"))
        .and_then(Value::as_str)
        .unwrap_or("off")
        .to_owned()
}

fn model_rejected(model: &str) -> String {
    format!(
        "Grok Build cannot run the model \"{model}\". Choose a model available in your Grok Build account, or use OpenCode for OpenRouter and other API-key models."
    )
}

/// `openAgent`: reuses the live agent when it is the one asked for, else opens it in the worker.
/// The session events it emits go to `emitted`: they are written only once the thread loads, as
/// a failed load discards the adapter's queued events. An error is the start failure's message
/// (`startFailureMessage`).
async fn open_agent(
    providers: &Arc<Providers>,
    session: &Arc<CursorSession>,
    start: &RunStartContext,
    agent_id: Option<&str>,
    store_cwd: Option<String>,
    reports_launch: bool,
    emitted: &mut Vec<Event>,
) -> Result<Arc<LiveAgent>, String> {
    let operation = if agent_id.is_some() {
        "resume"
    } else {
        "create"
    };
    let existing = session.live();
    let store_cwd = store_cwd
        .or_else(|| {
            existing
                .as_ref()
                .filter(|live| agent_id.is_some() && Some(live.agent_id.as_str()) == agent_id)
                .map(|live| live.store_cwd.clone())
        })
        .unwrap_or_else(|| start.cwd.clone());
    if let Some(live) = &existing
        && agent_id.is_some()
        && Some(live.agent_id.as_str()) == agent_id
        && live.is_alive()
    {
        return Ok(live.clone());
    }
    if let Some(live) = existing {
        close_agent(&providers.cursor.pool, &live).await;
        lock(&session.live).take();
    }
    if reports_launch {
        emitted.extend(session.startup_phase_event(Some("launch")));
    }
    let opened = async {
        let key = api_key(providers, start.instance_id())?;
        let options = agent_options(
            start,
            &catalog(providers, start.instance_id()),
            &instance_sdk_models(start.instance_id()),
            &key,
        );
        let worker = providers
            .cursor
            .pool
            .acquire()
            .await
            // Only this server starts the worker itself, so its launch failure says what to fix.
            .map_err(|error| error.detailed_message())?;
        let session_id = worker.next_id();
        let mut frame = json!({"id": session_id, "type": "open", "operation": operation});
        if let Some(agent_id) = agent_id {
            frame["agentId"] = json!(agent_id);
        }
        frame["storeCwd"] = json!(store_cwd);
        frame["options"] = options;
        frame["threadId"] = json!(start.thread_id);
        frame["providerSessionId"] = json!(session.provider_session_id);
        match worker
            .request_with_id(session_id, frame, &format!("agent.{operation}"))
            .await
        {
            Ok(result) => Ok(Arc::new(LiveAgent {
                worker,
                session_id,
                agent_id: str_field(&result, "agentId").unwrap_or_default().to_owned(),
                store_cwd: store_cwd.clone(),
                closed: AtomicBool::new(false),
            })),
            Err(error) => {
                providers.cursor.pool.release(&worker).await;
                eprintln!("cursor: {}", error.detailed_message());
                Err(if error.is_model_rejection() {
                    model_rejected(start.model())
                } else {
                    error.message()
                })
            }
        }
    }
    .await;
    match opened {
        Ok(live) => {
            *lock(&session.live) = Some(live.clone());
            super::cursor_shells::follow(
                Arc::downgrade(providers),
                Arc::downgrade(session),
                live.clone(),
                live.worker.listen_shells(live.session_id),
            );
            Ok(live)
        }
        Err(error) => {
            emitted.extend(session.startup_phase_event(None));
            Err(error)
        }
    }
}

/// What `resolveUserMessage` produced for a send.
struct Prepared {
    message: Value,
    prompt: Option<String>,
    runtime_instructions: Option<String>,
}

/// `resolveUserMessage`.
fn resolve_user_message(
    providers: &Providers,
    start: &RunStartContext,
    raw_text: &str,
    tools: Tools,
    delivered: &Told,
    interrupted: Option<&str>,
) -> Result<Prepared, String> {
    if raw_text.trim() == "/compress" && start.attachments.is_empty() {
        return Ok(Prepared {
            message: json!("/compress"),
            prompt: None,
            runtime_instructions: None,
        });
    }
    let dir = providers.engine().config.attachments_dir();
    let text = super::attachments::text_with_paths(
        &super::cursor_skills::resolve_skill_text(raw_text, &start.cwd),
        &start.attachments,
        &dir,
    );
    let new_text = orchestration_prompt(&text, tools, delivered);
    let user_text = match interrupted {
        None => new_text,
        Some(previous) => format!(
            "Your previous turn was interrupted and is missing from your history. Some of its work may already be done. Its request was:\n\n{previous}\n\nThe new message, which may continue or change that request:\n\n{new_text}"
        ),
    };
    let images: Vec<Value> = super::attachments::native_images(&dir, &start.attachments)
        .map_err(|error| error.detail(true))?
        .into_iter()
        .map(|image| json!({"data": image.data, "mimeType": image.mime_type}))
        .collect();
    if user_text.is_empty() && images.is_empty() {
        return Err("Grok Build turn requires non-empty text or attachments.".into());
    }
    let feedback = if tools.mcp {
        agent_feedback(providers)
    } else {
        "off".to_owned()
    };
    let runtime =
        super::instructions::runtime_instructions(&super::instructions::RuntimeInstructions {
            harness: "Cursor",
            agent_feedback: &feedback,
            model: Some(start.model()),
            pull_request_linking: true,
            workspace: &start.workspace_instructions(),
            ..Default::default()
        });
    // Resend only on a new/compacted/rewound conversation or when the instructions change.
    let send_runtime = delivered.runtime.as_deref() != Some(runtime.as_str());
    let text = match (send_runtime, user_text.is_empty()) {
        (true, true) => runtime.clone(),
        (true, false) => format!("{user_text}\n\n{runtime}"),
        (false, _) => user_text.clone(),
    };
    Ok(Prepared {
        message: if images.is_empty() {
            json!(text)
        } else {
            json!({"text": text, "images": images})
        },
        prompt: Some(user_text),
        runtime_instructions: send_runtime.then_some(runtime),
    })
}

/// How a stopped turn goes on without a message.
enum Resume {
    /// Cursor kept the request; the instructions it was sent with.
    Native(Option<String>),
    Replay(Interrupted),
}

/// A started SDK run.
struct SentRun {
    send_id: u64,
    run_id: String,
    agent_id: String,
    items: mpsc::UnboundedReceiver<RunItem>,
}

/// `session.send` through the worker.
async fn send(
    live: &LiveAgent,
    message: &Value,
    options: Value,
    summarize: bool,
    resume: bool,
) -> Result<SentRun, WorkerFailure> {
    let send_id = live.worker.next_id();
    let items = live.worker.register_run(send_id);
    let frame = json!({
        "id": send_id,
        "type": "send",
        "sessionId": live.session_id,
        "message": message,
        "options": options,
        "summarize": summarize,
        "resume": resume,
        "listenBackgroundShells": true,
    });
    match live
        .worker
        .request_with_id(
            send_id,
            frame,
            if resume { "run.resume" } else { "run.start" },
        )
        .await
    {
        Ok(started) => Ok(SentRun {
            send_id,
            run_id: str_field(&started, "runId").unwrap_or_default().to_owned(),
            agent_id: str_field(&started, "agentId")
                .unwrap_or_default()
                .to_owned(),
            items,
        }),
        Err(error) => {
            live.worker.unregister_run(send_id);
            Err(error)
        }
    }
}

/// `cursorBlockedMcpServersNotice`.
fn blocked_notice(servers: &[String]) -> String {
    let others: Vec<&str> = servers
        .iter()
        .map(String::as_str)
        .filter(|server| *server != T3_MCP_SERVER)
        .collect();
    let mut parts = Vec::new();
    if servers.iter().any(|server| server == T3_MCP_SERVER) {
        parts.push("Your Grok Build team's MCP policy blocks T3 Code's MCP server, so Grok Build runs in this thread without T3 Code tools such as delegation, thread tools, and device control. A Grok Build team admin can allow the t3-code server.".to_owned());
    }
    if !others.is_empty() {
        parts.push(format!(
            "Your Grok Build team's MCP policy blocks {}, so Grok Build runs without {}.",
            others.join(", "),
            if others.len() == 1 {
                "that server"
            } else {
                "those servers"
            }
        ));
    }
    parts.join("\n\n")
}

fn new_session(start: &RunStartContext, provider_session_id: &str) -> Arc<CursorSession> {
    let now = now_iso();
    let instance_id = start.instance_id();
    Arc::new(CursorSession {
        thread_id: start.thread_id.clone(),
        instance_id: instance_id.to_owned(),
        provider_session_id: provider_session_id.to_owned(),
        payload: Mutex::new(json!({
            "id": provider_session_id,
            "driver": DRIVER,
            "providerInstanceId": instance_id,
            "status": "ready",
            "cwd": start.cwd,
            "model": start.model(),
            "capabilities": capabilities(),
            "createdAt": now,
            "updatedAt": now,
            "lastError": null,
        })),
        live: Mutex::new(None),
        told: Mutex::new(None),
        interrupted: Mutex::new(None),
        resumed: Mutex::new(None),
        blocked: Mutex::new(BTreeSet::new()),
        startup_phase: Mutex::new(None),
        active: Mutex::new(None),
        shells: Mutex::default(),
        turns: AtomicU64::new(0),
        mcp: Mutex::new(None),
        gone: AtomicBool::new(false),
    })
}

/// The `provider-turn.start` effect for a Grok Build run.
#[allow(clippy::too_many_lines)]
pub(crate) async fn start_turn(
    providers: &Arc<Providers>,
    start: RunStartContext,
    run_id: &str,
) -> Result<(), ProviderError> {
    let instance_id = start.instance_id().to_owned();
    let provider_session_id = str_field(&start.provider_thread, "providerSessionId")
        .map(str::to_owned)
        .unwrap_or_else(|| ids::provider_session(&instance_id, &start.thread_id));
    let engine = providers.engine().clone();
    let live_session = providers
        .cursor
        .get(&provider_session_id)
        .await
        .filter(|session| !session.gone.load(Ordering::SeqCst));
    let attached = live_session.is_none();
    let session = match live_session {
        Some(session) => session,
        None => {
            let session = new_session(&start, &provider_session_id);
            providers
                .cursor
                .by_session
                .lock()
                .await
                .insert(provider_session_id.clone(), session.clone());
            session
        }
    };
    if let Some(active) = lock(&session.active).as_ref() {
        return Err(failed(format!(
            "Grok Build provider turn {} is still active.",
            active.provider_turn_id
        )));
    }
    let generation = session.turns.fetch_add(1, Ordering::SeqCst) + 1;
    let prepared_mcp = start.prepare_mcp(providers, true).await;
    if let Some((credential, _)) = &prepared_mcp {
        let mut held = lock(&session.mcp);
        if held.is_none() {
            *held = Some(providers.mcp.hold(credential));
        }
    }
    let native = start.provider_thread["nativeThreadRef"]["nativeId"]
        .as_str()
        .map(str::to_owned);
    let store_cwd = start.provider_thread["nativeMetadata"]["cursorStoreCwd"]
        .as_str()
        .map(str::to_owned);
    // The session still holding a stopped request replays it on this turn itself.
    let holds = |turn: &str| {
        lock(&session.interrupted).as_ref().is_some_and(|held| {
            held.run_id == turn && Some(held.agent.as_str()) == native.as_deref()
        })
    };
    let mut cut_turns = match &native {
        Some(_) => providers.cut_turns(&start).await?,
        None => Vec::new(),
    };
    if cut_turns.first().is_some_and(|turn| holds(turn)) {
        cut_turns.clear();
    }
    // Asking whether Cursor kept a stopped request opens the agent without saying so.
    let is_silent = !cut_turns.is_empty();
    // A thread binding to the session announces it at once; a turn on a bound thread
    // republishes it once the thread has loaded.
    if attached {
        let payload = canonical_session(session.reported_payload());
        let mut events = session_events(&start.thread_id, DRIVER, &instance_id, &payload, true);
        if is_silent {
            events.truncate(1);
        }
        engine
            .write(events, Vec::new())
            .await
            .map_err(|error| failed(error.to_string()))?;
    }
    if super::background_compaction::nothing_to_compact(providers, &start, run_id, None).await? {
        return Ok(());
    }
    let mut emitted = Vec::new();
    let agent = open_agent(
        providers,
        &session,
        &start,
        native.as_deref(),
        store_cwd,
        !is_silent,
        &mut emitted,
    )
    .await
    .map_err(|error| start.load_failure(error))?;
    let checkpointed = async |run_id: Option<&str>| {
        let mut frame = json!({"type": "runCheckpointed"});
        if let Some(run_id) = run_id {
            frame["runId"] = json!(run_id);
        }
        agent
            .request(frame, "agent.run.get")
            .await
            .is_ok_and(|result| result == true)
    };
    let mut lost = 0;
    for turn in &cut_turns {
        if holds(turn) || checkpointed(Some(turn)).await {
            break;
        }
        lost += 1;
    }
    if lost > 0 {
        providers.drop_cut_turns(&start, lost).await?;
        return Err(ProviderError::CutTurnSettled);
    }
    if !attached || is_silent {
        let payload = canonical_session(session.reported_payload());
        emitted.extend(session_events(
            &start.thread_id,
            DRIVER,
            &instance_id,
            &payload,
            false,
        ));
    }
    engine
        .write(emitted, Vec::new())
        .await
        .map_err(|error| failed(error.to_string()))?;
    let handoffs = providers
        .prepare_handoffs(&start, &agent.agent_id, true, false)
        .await?;
    let agent_store_cwd = agent.store_cwd.clone();
    let (started, mut events) = begin_run(
        &start,
        run_id,
        DRIVER,
        &provider_session_id,
        &agent.agent_id,
        |thread| {
            let mut metadata = thread["nativeMetadata"]
                .as_object()
                .cloned()
                .unwrap_or_default();
            metadata.insert("cursorStoreCwd".into(), json!(agent_store_cwd));
            thread["nativeMetadata"] = Value::Object(metadata);
            handoffs.shape_running_thread(&start, thread, true);
        },
    );
    handoffs.place_recovery_item(&start, run_id, &mut events);
    engine
        .write(events, Vec::new())
        .await
        .map_err(|error| failed(error.to_string()))?;
    engine
        .write(handoffs.marked(&start, run_id, "pending"), Vec::new())
        .await
        .map_err(|error| failed(error.to_string()))?;
    if run_settled(&engine, run_id).await {
        schedule_idle_stop(providers.clone(), session, provider_session_id, generation);
        return Ok(());
    }
    engine
        .write(handoffs.marked(&start, run_id, "inline"), Vec::new())
        .await
        .map_err(|error| failed(error.to_string()))?;

    // A conversation this process has not sent to was told on its first run.
    let known = lock(&session.told)
        .clone()
        .filter(|told| told.agent == agent.agent_id);
    let delivered = match known {
        Some(known) => known,
        None => {
            let (thread_id, provider_thread, native) = (
                start.thread_id.clone(),
                start.provider_thread.clone(),
                agent.agent_id.clone(),
            );
            let has_turns = engine
                .read(move |connection| {
                    let records = Records::load(connection, &thread_id)?;
                    Ok(records.has_native_turns(&provider_thread, &native))
                })
                .await
                .map_err(|error| failed(error.to_string()))?;
            Told {
                orchestration: has_turns,
                ..Told::forgotten(&agent.agent_id)
            }
        }
    };
    let interrupted = lock(&session.interrupted)
        .clone()
        .filter(|previous| previous.agent == agent.agent_id);
    let dropped = match interrupted.clone() {
        Some(previous) if !checkpointed(Some(&previous.run_id)).await => Some(previous),
        _ => None,
    };
    // Cursor continues from its latest checkpoint, which only holds a stopped request once that
    // run checkpointed; an earlier stop replays the request it dropped.
    let resume = if !handoffs.resumes_natively(&start, true) {
        None
    } else if let Some(dropped) = dropped.clone() {
        Some(Resume::Replay(dropped))
    } else if interrupted.is_some()
        || lock(&session.resumed).as_deref() == Some(agent.agent_id.as_str())
        || checkpointed(None).await
    {
        Some(Resume::Native(
            interrupted.and_then(|previous| previous.runtime_instructions),
        ))
    } else {
        return super::record_failed_start(
            &engine,
            &started,
            &ProviderError::ResumeUnsupported.to_string(),
        )
        .await;
    };
    let raw_text = handoffs.prompt(&start.text);
    let initially_blocked: BTreeSet<String> = lock(&session.blocked).clone();
    let mut skipped = initially_blocked.clone();
    let mut notice_servers: Vec<String> = Vec::new();
    let mut retried = false;
    // The message depends on which servers run, so a retry without blocked servers rebuilds it.
    let outcome = loop {
        let servers = prepared_mcp
            .as_ref()
            .filter(|_| !skipped.contains(T3_MCP_SERVER))
            .map(|(credential, _)| (mcp_servers(credential), credential.capabilities.clone()));
        let tools = Tools {
            mcp: servers.is_some(),
            device: servers
                .as_ref()
                .is_some_and(|(_, caps)| caps.iter().any(|c| c == "device")),
            browser: servers
                .as_ref()
                .is_some_and(|(_, caps)| caps.iter().any(|c| c == "preview")),
        };
        let prepared = match &resume {
            // A replay resends the stopped request as written, T3 instructions included.
            Some(Resume::Replay(stopped)) => Prepared {
                message: stopped.message.clone(),
                prompt: Some(stopped.text.clone()),
                runtime_instructions: stopped.runtime_instructions.clone(),
            },
            Some(Resume::Native(instructions)) => Prepared {
                message: json!(""),
                prompt: None,
                runtime_instructions: instructions.clone(),
            },
            None => match resolve_user_message(
                providers,
                &start,
                &raw_text,
                tools,
                &delivered,
                dropped.as_ref().map(|previous| previous.text.as_str()),
            ) {
                Ok(prepared) => prepared,
                Err(detail) => break Err(detail),
            },
        };
        let compacted = resume.is_none() && prepared.prompt.is_none();
        // Every inline server goes only here, read again each turn: Cursor checks an agent's
        // own servers against team MCP policy on every run.
        let mut turn_servers = super::cursor_skills::workspace_mcp_servers(
            &start.cwd,
            loads_project_config(&start.runtime_mode),
        );
        if let Some((servers, _)) = &servers {
            turn_servers.extend(servers.clone());
        }
        for name in &skipped {
            turn_servers.remove(name);
        }
        let mut options = json!({
            "model": sdk_model_selection(
                &start.run["modelSelection"],
                &catalog(providers, &instance_id),
                &instance_sdk_models(&instance_id),
            ),
            "mode": agent_mode(&start),
        });
        if !turn_servers.is_empty() {
            options["mcpServers"] = Value::Object(turn_servers);
        }
        let native = matches!(resume, Some(Resume::Native(_)));
        session.shells_belong_to(run_id);
        match send(&agent, &prepared.message, options, compacted, native).await {
            Ok(run) => break Ok((run, prepared, tools, compacted)),
            Err(error) => {
                let blocked = error.blocked_mcp_servers();
                if blocked.is_empty() || retried {
                    break Err(if error.is_model_rejection() {
                        model_rejected(start.model())
                    } else {
                        error.detailed_message()
                    });
                }
                eprintln!("cursor: the team MCP policy blocks {blocked:?}; retrying without them");
                retried = true;
                skipped = initially_blocked.clone();
                skipped.extend(blocked.iter().cloned());
                notice_servers = blocked;
            }
        }
    };
    // `starting = false; emitStartupPhase(undefined)`.
    if let Some(event) = session.startup_phase_event(None) {
        let _ = engine.write(vec![event], Vec::new()).await;
    }
    let (run, prepared, tools, compacted) = outcome.map_err(failed)?;
    if !notice_servers.is_empty() {
        *lock(&session.blocked) = skipped;
    }
    // A resume sends no new instructions.
    if resume.is_none() {
        *lock(&session.told) = Some(Told {
            agent: agent.agent_id.clone(),
            orchestration: !compacted && (delivered.orchestration || tools.mcp),
            device: !compacted && tools.device,
            browser: !compacted && tools.browser,
            background_wait: !compacted && (delivered.background_wait || tools.mcp),
            runtime: if compacted {
                None
            } else {
                delivered.runtime.clone()
            },
        });
    }
    if !compacted {
        // A native resume still continues the stopped request.
        let native = matches!(resume, Some(Resume::Native(_)));
        *lock(&session.resumed) = native.then(|| agent.agent_id.clone());
        if !native {
            *lock(&session.interrupted) = None;
        }
    }
    let app_thread = {
        let thread_id = start.thread_id.clone();
        engine
            .read(move |connection| {
                Ok(crate::orchestration::mutations::load_thread(connection, &thread_id).ok())
            })
            .await
            .ok()
            .flatten()
            .unwrap_or(Value::Null)
    };
    let ctx = CursorContext {
        app_thread,
        model_selection: start.run["modelSelection"].clone(),
        thread_id: start.thread_id.clone(),
        run_id: run_id.to_owned(),
        root_node_id: started.root_node_id.clone(),
        provider_thread_id: started.provider_thread_id.clone(),
        instance_id: instance_id.clone(),
        provider_session_id: provider_session_id.clone(),
    };
    let attempt_id = str_field(&started.attempt, "id")
        .unwrap_or_default()
        .to_owned();
    let mut turn = CursorTurn::new(
        ctx,
        run.run_id.clone(),
        run.agent_id.clone(),
        &attempt_id,
        start.provider_turn_ordinal,
        started.provider_thread.clone(),
        prepared.prompt,
        prepared.message,
        prepared.runtime_instructions,
        compacted,
    );
    let (commands_tx, commands_rx) = mpsc::unbounded_channel();
    let (shells, started_shells) = session.opening_shells(run_id);
    *lock(&session.active) = Some(Arc::new(ActiveTurn {
        provider_turn_id: turn.provider_turn_id().to_owned(),
        run_id: run_id.to_owned(),
        commands: commands_tx,
        ended: AtomicBool::new(false),
    }));
    let mut opening = vec![turn.running_turn_event()];
    opening.push(turn.thread_event(
        json!({"providerSessionId": provider_session_id, "status": "active"}),
        shells,
    ));
    if let Some(shells) = started_shells {
        opening.push(turn.thread_event(json!({}), shells));
    }
    if !notice_servers.is_empty() {
        opening.extend(turn.notice(&blocked_notice(&notice_servers)));
    }
    engine
        .write(opening, Vec::new())
        .await
        .map_err(|error| failed(error.to_string()))?;
    tokio::spawn(run_turn(
        providers.clone(),
        session,
        agent,
        run,
        commands_rx,
        turn,
        started,
        provider_session_id,
        generation,
    ));
    Ok(())
}

/// `rollbackThread`: Cursor rewinds its agent to the end of the kept run; with no run kept, a new
/// agent takes the thread over.
pub(super) async fn rollback_thread(
    providers: &Arc<Providers>,
    target: &super::rollback::RollbackTarget<'_>,
    start: RunStartContext,
    provider_session_id: &str,
) -> Result<(Vec<Event>, Value), ProviderError> {
    let live_session = providers
        .cursor
        .get(provider_session_id)
        .await
        .filter(|session| !session.gone.load(Ordering::SeqCst));
    let mut events = Vec::new();
    let session = match live_session {
        Some(session) => session,
        None => {
            let session = new_session(&start, provider_session_id);
            if let Some((credential, _)) = &start.prepare_mcp(providers, true).await {
                *lock(&session.mcp) = Some(providers.mcp.hold(credential));
            }
            providers
                .cursor
                .by_session
                .lock()
                .await
                .insert(provider_session_id.to_owned(), session.clone());
            events = session_events(
                target.thread_id,
                DRIVER,
                start.instance_id(),
                &canonical_session(session.reported_payload()),
                true,
            );
            session
        }
    };
    let generation = session.turns.fetch_add(1, Ordering::SeqCst) + 1;
    let rewound = if target.rewind {
        rewind(providers, target, &start, &session).await
    } else {
        Ok(target.provider_thread.clone())
    };
    schedule_idle_stop(
        providers.clone(),
        session,
        provider_session_id.to_owned(),
        generation,
    );
    Ok((events, rewound?))
}

async fn rewind(
    providers: &Arc<Providers>,
    target: &super::rollback::RollbackTarget<'_>,
    start: &RunStartContext,
    session: &Arc<CursorSession>,
) -> Result<Value, ProviderError> {
    let provider_thread = target.provider_thread;
    let provider_thread_id = str_field(provider_thread, "id").unwrap_or_default();
    if let Some(active) = lock(&session.active).as_ref() {
        return Err(failed(format!(
            "Cannot roll back Grok Build provider thread {provider_thread_id} while turn {} is active.",
            active.provider_turn_id
        )));
    }
    let store_cwd = provider_thread["nativeMetadata"]["cursorStoreCwd"].as_str();
    let native = provider_thread["nativeThreadRef"]["nativeId"].as_str();
    // The kept turns may predate a compaction, so the instructions are sent again.
    let forget = |live: &Arc<LiveAgent>| {
        *lock(&session.told) = Some(Told::forgotten(&live.agent_id));
        *lock(&session.interrupted) = None;
        *lock(&session.resumed) = None;
        session.discard_shells(live);
    };
    let mut snapshot = provider_thread.clone();
    snapshot["providerSessionId"] = json!(session.provider_session_id);
    let mut unreported = Vec::new();
    if let Some(turn) = target.target_turn {
        let kept_run = turn["nativeTurnRef"]["nativeId"].as_str().ok_or_else(|| {
            failed(format!(
                "Provider turn {} has no Grok Build run id.",
                str_field(turn, "id").unwrap_or_default()
            ))
        })?;
        let live = open_agent(
            providers,
            session,
            start,
            native,
            store_cwd.map(str::to_owned),
            false,
            &mut unreported,
        )
        .await
        .map_err(failed)?;
        live.request(
            json!({"type": "rewindAfterRun", "runId": kept_run}),
            "agent.rewind",
        )
        .await
        .map_err(|error| failed(error.detailed_message()))?;
        forget(&live);
        close_agent(&providers.cursor.pool, &live).await;
        lock(&session.live).take();
    } else {
        // The first run starts without a checkpoint, so there is nothing to rewind onto.
        let live = open_agent(
            providers,
            session,
            start,
            None,
            None,
            false,
            &mut unreported,
        )
        .await
        .map_err(failed)?;
        forget(&live);
        snapshot["nativeThreadRef"] =
            json!({"driver": DRIVER, "nativeId": live.agent_id, "strength": "strong"});
        snapshot["nativeConversationHeadRef"] = Value::Null;
        let mut metadata = provider_thread["nativeMetadata"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        metadata.insert("cursorStoreCwd".into(), json!(live.store_cwd));
        snapshot["nativeMetadata"] = Value::Object(metadata);
    }
    snapshot["status"] = json!("idle");
    snapshot["updatedAt"] = json!(now_iso());
    if snapshot.get("pendingBackgroundTasks").is_some() {
        snapshot["pendingBackgroundTasks"] = session.pending_shells();
    }
    Ok(snapshot)
}

fn schedule_idle_stop(
    providers: Arc<Providers>,
    session: Arc<CursorSession>,
    provider_session_id: String,
    generation: u64,
) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(super::IDLE_TIMEOUT).await;
            if session.turns.load(Ordering::SeqCst) != generation || lock(&session.active).is_some()
            {
                return;
            }
            // Closing the session would kill its shells, or a dev server its agent started.
            if !session.runs_shells()
                && !has_agent_server_for_threads(vec![session.thread_id.clone()]).await
            {
                break;
            }
        }
        {
            let mut sessions = providers.cursor.by_session.lock().await;
            if !sessions
                .get(&provider_session_id)
                .is_some_and(|live| Arc::ptr_eq(live, &session))
            {
                return;
            }
            sessions.remove(&provider_session_id);
        }
        session.close(&providers.cursor.pool).await;
        let mut payload = lock(&session.payload).clone();
        payload["status"] = json!("stopped");
        payload["updatedAt"] = json!(now_iso());
        let event = session.session_event(payload);
        if let Err(error) = providers.engine().write(vec![event], Vec::new()).await {
            eprintln!("cursor: failed to record the idle stop: {error}");
        }
    });
}

/// `makeProviderFailure` for a finished run's error.
fn result_failure(error: &Value) -> Value {
    let class = if super::cursor_worker::error_is_usage_limit(error) {
        "usage_limit"
    } else {
        "provider_error"
    };
    cursor_adapter::failure(
        error["message"].as_str().unwrap_or_default(),
        class,
        error["code"].as_str().map(str::to_owned),
    )
}

/// `run.cancel` through the worker.
async fn cancel(agent: &LiveAgent, send_id: u64) {
    if let Err(error) = agent
        .worker
        .request(json!({"type": "cancel", "sendId": send_id}), "run.cancel")
        .await
    {
        eprintln!("cursor: {}", error.detailed_message());
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn run_turn(
    providers: Arc<Providers>,
    session: Arc<CursorSession>,
    agent: Arc<LiveAgent>,
    mut run: SentRun,
    mut commands: mpsc::UnboundedReceiver<Command>,
    mut turn: CursorTurn,
    mut started: Started,
    provider_session_id: String,
    generation: u64,
) {
    let engine = providers.engine().clone();
    let writer = Writer::new(engine.clone(), &started);
    let stopped = super::settled_by_command(&engine, &started.run_id);
    tokio::pin!(stopped);
    let mut stop_seen = false;
    let mut interrupt_deadline: Option<tokio::time::Instant> = None;
    let outcome: Result<Value, WorkerFailure> = loop {
        let wait = |at: Option<tokio::time::Instant>| async move {
            match at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            item = run.items.recv() => match item {
                Some(RunItem::Delta(update)) => {
                    writer.emit(turn.on_update(&update));
                    if let Some(active) = lock(&session.active).as_ref() {
                        active.ended.store(turn.turn_ended, Ordering::SeqCst);
                    }
                }
                Some(RunItem::StartupPhase(_)) => {}
                Some(RunItem::Done(result)) => break result,
                None => break Err(WorkerFailure::new("run.wait", "Cursor SDK session was closed.")),
            },
            Some(command) = commands.recv() => match command {
                Command::Shells => {
                    writer.emit(vec![turn.thread_event(json!({}), session.pending_shells())]);
                }
                Command::Interrupt => {
                    if !turn.interrupted {
                        turn.interrupted = true;
                        interrupt_deadline = Some(tokio::time::Instant::now() + INTERRUPT_TIMEOUT);
                        cancel(&agent, run.send_id).await;
                    }
                }
                Command::Steer { text, reply } => {
                    let outcome = agent
                        .worker
                        .request(json!({"type": "steer", "sendId": run.send_id, "text": text}), "run.steer")
                        .await;
                    let _ = reply.send(match outcome {
                        Ok(outcome) if outcome == "complete_delivered" => Ok(()),
                        Ok(_) if turn.interrupted => {
                            Err("Grok Build steer was interrupted before the run could take it.".into())
                        }
                        Ok(_) => Err(STEER_DECLINED.into()),
                        Err(error) => Err(error.detailed_message()),
                    });
                }
            },
            () = &mut stopped, if !stop_seen => {
                stop_seen = true;
                if !turn.interrupted {
                    turn.interrupted = true;
                    interrupt_deadline = Some(tokio::time::Instant::now() + INTERRUPT_TIMEOUT);
                    cancel(&agent, run.send_id).await;
                }
            }
            () = wait(interrupt_deadline) => {
                eprintln!("cursor: run {} did not confirm its interruption", turn.native_run_id);
                break Err(WorkerFailure::new("run.cancel", "The run did not stop in time."));
            }
        }
    };
    agent.worker.unregister_run(run.send_id);
    let (status, failure) = match &outcome {
        Ok(result) => {
            let resume_failure = turn.resume_failure_after_turn_ended(result);
            // A summarize run's result is the summary, and a no-progress resume's text is not
            // the turn's answer.
            if !turn.has_assistant_text()
                && !turn.compacted
                && !resume_failure
                && let Some(text) = result["result"].as_str().filter(|text| !text.is_empty())
            {
                turn.append_result_text(text);
            }
            if resume_failure {
                eprintln!(
                    "cursor: run {} failed resuming after its turn ended",
                    turn.native_run_id
                );
            }
            match turn.assistant_reply.failure() {
                Some(transport) => (
                    "failed",
                    Some(cursor_adapter::failure(&transport, "transport_error", None)),
                ),
                None => {
                    let status = turn.terminal_status(result);
                    let failure = (status == "failed").then(|| result_failure(&result["error"]));
                    (status, failure)
                }
            }
        }
        Err(_) if turn.interrupted => ("interrupted", None),
        Err(error) => {
            let class = if error.is_usage_limit() {
                "usage_limit"
            } else {
                "transport_error"
            };
            (
                "failed",
                Some(cursor_adapter::failure(
                    &error.detailed_message(),
                    class,
                    None,
                )),
            )
        }
    };
    // The turn's billed totals count every step; only the checkpoint knows the context fill.
    let context_usage = agent
        .request(json!({"type": "readContextUsage"}), "agent.checkpoint.load")
        .await
        .ok()
        .and_then(|usage| Some((usage["usedTokens"].as_i64()?, usage["maxTokens"].as_i64()?)));
    // Cursor only keeps a run in conversation history once it saves its first checkpoint.
    let prompt_dropped = matches!(status, "failed" | "cancelled")
        && !turn.compacted
        && turn.prompt.is_some()
        && !agent
            .request(
                json!({"type": "runCheckpointed", "runId": turn.native_run_id}),
                "agent.run.get",
            )
            .await
            .is_ok_and(|result| result == true);
    let run_ordinal = started.run["ordinal"].clone();
    // A usage limit refreshes the account's usage windows (`ProviderEventIngestor`).
    if failure
        .as_ref()
        .is_some_and(|failure| failure["class"] == "usage_limit")
    {
        let status = providers.status.clone();
        let instance_id = started.instance_id.clone();
        tokio::spawn(async move { status.refresh_usage(&instance_id).await });
    }
    let (shells, shells_seen) = session.settled_shells();
    let ended = turn.finish(
        status,
        failure,
        context_usage,
        prompt_dropped,
        &run_ordinal,
        shells,
    );
    if turn.summary_completed {
        *lock(&session.told) = Some(Told::forgotten(&turn.agent_id));
        if let Some(previous) = lock(&session.interrupted).as_mut()
            && previous.agent == turn.agent_id
        {
            previous.runtime_instructions = None;
        }
    }
    if turn.runtime_instructions.is_some()
        && let Some(told) = lock(&session.told).as_mut()
        && told.agent == turn.agent_id
    {
        told.runtime = if status == "completed" && !turn.compacted {
            turn.runtime_instructions.clone()
        } else {
            None
        };
    }
    if status == "interrupted"
        && let Some(prompt) = &turn.prompt
    {
        *lock(&session.interrupted) = Some(Interrupted {
            agent: turn.agent_id.clone(),
            run_id: turn.native_run_id.clone(),
            text: prompt.clone(),
            message: turn.message.clone(),
            runtime_instructions: if turn.compacted {
                None
            } else {
                turn.runtime_instructions.clone()
            },
        });
    }
    // A restart starts the next turn as soon as this one is recorded ended.
    if !agent.is_alive() {
        session.cut_shells();
    }
    *lock(&session.active) = None;
    let restarted = superseded(&engine, &started).await;
    writer.emit(if restarted {
        superseded_events(ended)
    } else {
        ended
    });
    // `reportAgentGone`.
    let mut terminal = Vec::new();
    if lock(&session.startup_phase).is_none()
        && let Some(event) = session.startup_phase_event(None)
    {
        terminal.push(event);
    }
    // The run settles the thread the adapter last published, without the stream's `goal`.
    let had_goal = started.provider_thread.get("goal").is_some();
    started.provider_thread = turn.thread.clone();
    if !had_goal && let Value::Object(thread) = &mut started.provider_thread {
        thread.remove("goal");
    }
    if restarted || stop_seen || run_settled(&engine, &started.run_id).await {
        writer.finish(terminal, Vec::new()).await;
    } else {
        let terminal = finalize(&engine, &started, status, terminal).await;
        writer.finish(terminal, checkpoint_effects(&started)).await;
    }
    session
        .shells_outlive_turn(&providers, turn.thread.clone(), shells_seen)
        .await;
    schedule_idle_stop(providers, session, provider_session_id, generation);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_selection_fills_catalog_defaults() {
        let models = vec![
            json!({"slug": "gpt-5.5", "capabilities": {"optionDescriptors": [
                {"id": "reasoning", "type": "select", "currentValue": "medium",
                    "options": [{"id": "low"}, {"id": "medium", "isDefault": true}]},
                {"id": "contextWindow", "type": "select", "options": [{"id": "200k"}]},
                {"id": "fastMode", "type": "boolean", "currentValue": true},
            ]}}),
        ];
        let selection = json!({"instanceId": "cursor", "model": "gpt-5.5",
            "options": [{"id": "contextWindow", "value": "1m"}]});
        assert_eq!(
            sdk_model_selection(&selection, &models, &[]),
            json!({"id": "gpt-5.5", "params": [
                {"id": "context", "value": "1m"},
                {"id": "reasoning", "value": "medium"},
                {"id": "fast", "value": "false"},
            ]})
        );
        assert_eq!(
            sdk_model_selection(&json!({"model": "auto"}), &[], &[]),
            json!({"id": "default"})
        );
    }

    #[test]
    fn orchestration_notes_ride_until_delivered() {
        let tools = Tools {
            mcp: true,
            device: false,
            browser: false,
        };
        let fresh = orchestration_prompt("hi", tools, &Told::forgotten("a"));
        assert!(fresh.starts_with("<t3_code_orchestration_instructions>## T3 Code orchestration"));
        assert!(fresh.ends_with(
            "</t3_code_orchestration_instructions>\n\n<user_request>\nhi\n</user_request>"
        ));
        let told = Told {
            orchestration: true,
            background_wait: true,
            ..Told::forgotten("a")
        };
        assert_eq!(orchestration_prompt("hi", tools, &told), "hi");
    }
}
