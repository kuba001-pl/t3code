//! Provider sessions: the agent processes behind each thread, the turns they run, and the bridge
//! from their native events to committed domain events (`ProviderSessionManager`,
//! `ProviderTurnStartService`, `RunExecutionService` in `apps/server/src/orchestration-v2`).
//!
//! Drivers served here: `codex` (the `codex app-server` JSON-RPC protocol, [`codex`]),
//! `claudeAgent` (the Claude Code CLI's stream-json protocol, [`claude`]) and the ACP family
//! (`acpRegistry` instances with a local command, which is how Replay (dev) and other local ACP
//! agents are configured). [`status`] probes every built-in driver for the config's provider list.

pub mod acp;
pub mod acp_adapter;
mod acp_children;
mod acp_copilot;
mod acp_devin;
mod acp_elicitation;
pub mod acp_flavor;
mod acp_forms;
pub(crate) mod acp_import;
mod acp_kimi;
mod acp_kiro;
pub(crate) mod acp_permission;
pub(crate) mod acp_registry;
pub(crate) mod acp_registry_install;
pub(crate) mod acp_registry_manage;
mod acp_sign_in;
mod acp_subagents;
mod acp_terminals;
pub(crate) mod acp_tools;
mod acp_updates;
mod acp_usage;
mod acp_v2;
mod acp_wake;
pub mod attachments;
pub(crate) mod auth;
pub(crate) mod auth_flow;
pub(crate) mod background_compaction;
pub mod child;
pub mod command_output;
pub mod document_text;
pub(crate) mod failure;
mod installation_gate;
mod rollback;
pub(crate) use native_fork::is_compaction_run;
pub use rollback::RollbackTarget;
mod agent_text;
pub(crate) mod antigravity;
pub mod app_context;
mod chatgpt_auth;
pub mod chatgpt_broker;
mod chatgpt_lock;
mod chatgpt_token;
pub mod claude;
pub mod claude_adapter;
mod claude_attachments;
mod claude_auth;
mod claude_catalog;
mod claude_compaction;
mod claude_echo;
mod claude_fork;
mod claude_goals;
mod claude_history;
mod claude_launch;
mod claude_memory_undo;
mod claude_modes;
pub(crate) use claude_modes::mode_limits;
mod claude_outcome;
mod claude_output_tail;
mod claude_probe;
mod claude_process;
mod claude_roster;
mod claude_routes;
mod claude_skills;
mod claude_subagents;
mod claude_tasks;
mod claude_tools;
mod claude_transcripts;
mod claude_usage;
mod claude_wake;
mod claude_workflows;
pub mod codex;
pub mod codex_adapter;
mod codex_auth;
mod codex_failure;
mod codex_goals;
pub(crate) mod codex_home;
mod codex_installation;
mod codex_items;
mod codex_launch;
pub(crate) mod codex_managed;
mod codex_outcome;
mod codex_rewind;
mod codex_run;
mod codex_session;
mod codex_start;
mod codex_subagents;
mod codex_watch;
pub(crate) mod continuations;
pub mod cursor;
pub mod cursor_adapter;
mod cursor_auth;
mod cursor_shells;
mod cursor_skills;
mod cursor_subagents;
pub mod cursor_worker;
pub(crate) mod feedback_upload;
mod fx_skills;
mod handoffs;
mod idle;
pub mod instructions;
pub(crate) mod maintenance;
pub(crate) mod maintenance_runner;
pub mod mcp;
pub(crate) mod mcp_app;
pub mod mcp_bridge;
mod mcp_elicitation;
pub(crate) mod mcp_live;
mod model_manifest;
mod muse;
pub mod muse_adapter;
pub(crate) mod muse_protocol;
mod muse_rpc;
mod muse_subagents;
mod native_fork;
pub(crate) mod notification;
pub mod opencode;
pub mod opencode1;
mod opencode1_compaction;
pub mod opencode1_server;
mod opencode1_state;
pub mod opencode_adapter;
mod opencode_catalog;
mod opencode_goals;
pub mod opencode_graph;
mod opencode_runs;
pub mod opencode_server;
mod opencode_text;
mod opencode_usage;
pub mod pi;
pub mod pi_adapter;
pub(crate) mod pi_compaction;
mod pi_dialogs;
mod pi_history;
pub mod pi_launch;
mod pi_pump;
pub mod pi_rpc;
mod pi_subagents;
mod prompt_commands;
pub mod reconfigure;
mod registry_auth;
pub(crate) mod reset_credits;
pub(crate) mod secret_references;
pub(crate) mod setup;
pub(crate) mod start_cancel;
pub mod status;
mod status_acp;
mod status_advisory;
mod status_codex;
mod status_cursor;
mod status_flavors;
mod status_merge;
mod status_muse;
pub(crate) use status_muse::usage_home as muse_usage_home;
mod status_opencode;
mod status_pi;
pub mod stream_json;
pub mod streaming;
pub mod suggestions;
pub mod text_generation;
pub(crate) mod vendor_install;
pub(crate) mod vendor_path;
pub(crate) mod workspace_snapshots;

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use self::acp::{AcpClient, Inbound};
use self::acp_adapter::{AcpTurn, PendingRequest, TurnContext};
use crate::agent_scope::{self, Agent};
use crate::host::local_servers::has_agent_server_for_threads;
use crate::orchestration::commands::{self, canonical_provider_thread, checkpoint_capture_effect};
use crate::orchestration::engine::{CommitError, Engine, Published, Refusal};
use crate::orchestration::goal_command::{self, GoalCommand};
use crate::orchestration::lost_runtime::{self, Released};
use crate::orchestration::manual_resume;
use crate::orchestration::mutations::canonical_thread;
use crate::orchestration::sink::{Effect, Event, read_payload};
use crate::orchestration::start_note;
use crate::orchestration::worker::{Release, released_request_events};
use crate::orchestration::{ids, or_null, parse_payload, str_field};
use crate::server_config::read_settings;
use crate::time::now_iso;
use crate::workspace::thread_folders::{self, ThreadWorkspace};

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("{0}")]
    Failed(String),
    #[error(transparent)]
    Acp(#[from] acp::AcpError),
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    /// `ProviderSessionOpenError`: the run fails with a "Provider session failed to open" item.
    #[error("{0}")]
    SessionOpen(String),
    /// `ProviderAdapterOpenSessionError.requiresSignIn`: a session that another attempt opens no
    /// better. Without a text of its own it reads as any session that failed to open.
    #[error("{0}")]
    SignInRequired(String),
    /// A failure with text of T3's own (`knownProviderFailureMessage`), shown as it is.
    #[error("{0}")]
    Known(String),
    /// `ensureThread` / `resumeThread` failed: the run fails with a "Provider turn failed to
    /// start" item (`provider-thread-load-failure`).
    #[error("{0}")]
    ThreadLoad(String),
    /// `resumeThread` failed: the native session no longer loads, so the run continues in a
    /// fresh one that gets the conversation so far.
    #[error("{0}")]
    ResumeLost(String),
    /// The turn an earlier run left running could not be stopped (`provider-turn-recovery-failure`).
    #[error("{0}")]
    TurnRecovery(String),
    /// `ProviderAdapterInterruptTimeoutError`: the agent may still be running.
    #[error("{0}")]
    Unresponsive(String),
    /// The provider has no resume of its own and there is nothing to send it (`resume-unsupported`).
    #[error("This provider cannot resume without a new message. Send a message to continue.")]
    ResumeUnsupported,
    /// The start settled turns an earlier stop had left open: it begins again and reads them so.
    #[error("The start has to begin again.")]
    CutTurnSettled,
    /// An interrupt cancelled the start before it reached the running transition.
    #[error("The run was interrupted before its provider start.")]
    StartCancelled,
}

fn failed(message: impl Into<String>) -> ProviderError {
    ProviderError::Failed(message.into())
}

/// `settleStartFailure` for a session that did not open: T3's own reason if there is one.
pub(crate) fn open_failure(
    driver: &str,
    provider_session_id: &str,
    error: ProviderError,
) -> ProviderError {
    eprintln!("provider: {driver} session failed to open: {error}");
    ProviderError::SessionOpen(match error {
        ProviderError::SignInRequired(text) if text.is_empty() => {
            let text = open_failure_text(driver, provider_session_id);
            return ProviderError::SignInRequired(text);
        }
        ProviderError::SignInRequired(_) => return error,
        ProviderError::Known(message) => message,
        _ => open_failure_text(driver, provider_session_id),
    })
}

pub(crate) fn open_failure_text(driver: &str, provider_session_id: &str) -> String {
    format!("Failed to open {driver} provider session {provider_session_id}.")
}

fn shared_session_id(instance_id: &str) -> String {
    format!("provider-session:provider-instance:{instance_id}:shared")
}

/// What the providers hold while a command is decided.
#[derive(Default)]
pub struct LiveSessions {
    /// The sessions `providerSessions.get` finds.
    pub ids: Vec<String>,
    /// Those whose background work a release would end.
    pub busy: Vec<String>,
}

/// The provider session id a thread binds to: one shared session per instance for providers that
/// serve many threads from one process (`IdAllocator.derive.providerSession`), else one per thread.
pub fn session_id_for(driver: &str, instance_id: &str, thread_id: &str) -> String {
    if driver == "codex" || (driver == "opencode" && opencode1_server::is_known_v2(instance_id)) {
        shared_session_id(instance_id)
    } else {
        ids::provider_session(instance_id, thread_id)
    }
}

/// `AcpProviderCapabilitiesV2`.
pub(crate) fn acp_capabilities() -> Value {
    json!({
        "sessions": {"supportsMultipleProviderThreadsPerSession": false, "supportsModelSwitchInSession": false,
            "supportsProviderSwitchingViaHandoff": true, "supportsRuntimeModeSwitchInSession": false,
            "pendingRequestsSurviveRestart": false},
        "threads": {"canCreateEmptyThread": true, "canReadThreadSnapshot": false, "canRollbackThread": true,
            "canForkThread": false, "canForkFromTurn": false, "canForkFromSubagentThread": false,
            "exposesNativeThreadId": true},
        "turns": {"exposesNativeTurnId": false, "emitsTurnStarted": true, "emitsTurnCompleted": true,
            "supportsInterrupt": true, "supportsNativeResume": false, "supportsActiveSteering": false,
            "supportsSteeringByInterruptRestart": true, "supportsQueuedMessages": true,
            "terminalStatusQuality": "strong"},
        "streaming": {"streamsAssistantText": true, "streamsReasoning": true, "streamsToolOutput": true,
            "streamsPlanText": false, "emitsMessageCompleted": true},
        "tools": {"exposesToolItemIds": true, "emitsToolStarted": true, "emitsToolCompleted": true,
            "emitsToolOutput": true, "supportsMcpTools": false, "supportsDynamicToolCallbacks": false},
        "approvals": {"supportsCommandApproval": true, "supportsFileReadApproval": true,
            "supportsFileChangeApproval": true, "supportsApplyPatchApproval": false,
            "approvalsHaveNativeRequestIds": false, "approvalCallbacksAreLiveOnly": true,
            "approvalsCanOriginateFromSubagents": false},
        "planning": {"emitsPlanUpdated": true, "emitsTodoList": true, "emitsProposedPlan": false,
            "supportsStructuredQuestions": true, "planDeltasHaveItemIds": false},
        "subagents": {"supportsSubagents": false, "exposesSubagentThreadIds": false,
            "emitsSubagentLifecycle": false, "canWaitForSubagents": false, "canCloseSubagents": false,
            "canForkSubagentThread": false},
        "context": {"acceptsSystemContext": false, "acceptsDeveloperContext": false,
            "acceptsSyntheticUserContext": true, "canGenerateSummaries": true,
            "canConsumeHandoffSummaries": true, "supportsDeltaHandoff": true,
            "supportsFullThreadHandoff": true, "maxRecommendedHandoffChars": null},
        "checkpointing": {"appCanCheckpointFilesystem": true, "supportsNestedCheckpointScopes": true,
            "providerCanRollbackConversation": false, "providerRollbackReturnsSnapshot": true,
            "providerCanReadConversationSnapshot": false},
        "identity": {"nativeThreadIds": "strong", "nativeTurnIds": "weak", "nativeItemIds": "weak",
            "nativeRequestIds": "weak"},
        "runtimePolicy": {"enforcement": "client-boundary"},
    })
}

/// The picks a session is set up for (`activeSelection`, `activeInteractionMode`,
/// `configuredRuntimeMode`).
#[derive(PartialEq)]
struct Configured {
    model_selection: Value,
    interaction_mode: String,
    runtime_mode: String,
}

impl Configured {
    fn of(start: &RunStartContext) -> Self {
        let mut model_selection = start.run["modelSelection"].clone();
        if model_selection["options"]
            .as_array()
            .is_some_and(Vec::is_empty)
            && let Value::Object(selection) = &mut model_selection
        {
            selection.shift_remove("options");
        }
        Self {
            model_selection,
            interaction_mode: start.interaction_mode.clone(),
            runtime_mode: start.runtime_mode.clone(),
        }
    }
}

struct IdleThread {
    record: Value,
    /// What the agent reported about the session (`nativeMetadataBySessionId`).
    metadata: Option<Map<String, Value>>,
    /// The last turn's context, for a question the agent asks before a new one runs.
    last: Option<TurnContext>,
}

struct Session {
    client: Arc<AcpClient>,
    /// Replaced when a rewind moves the thread to a fresh native session.
    native_id: Mutex<String>,
    thread_id: String,
    /// What the session was last set up for; `None` for a session that must be set up again.
    configured: tokio::sync::Mutex<Option<Configured>>,
    /// T3's and the user's MCP servers, for a session that replaces this one.
    mcp_servers: Value,
    /// The thread's other folders the agent was given (`extraRoots`), when it takes any.
    extra_directories: Vec<String>,
    active: Mutex<Option<Arc<ActiveTurn>>>,
    /// The thread's record while no turn runs, for updates the agent sends then. Held while a
    /// turn settles or opens, so those updates wait for its records.
    idle_thread: tokio::sync::Mutex<Option<IdleThread>>,
    /// What the agent replayed of its thread as the session loaded, for the first turn.
    replayed: Mutex<Map<String, Value>>,
    /// The `provider-session` record as last committed.
    payload: Mutex<Value>,
    /// Bumped by every turn start, so an idle stop knows the session stayed idle.
    turns: AtomicU64,
    /// When the session last ran a turn or its agent last said something.
    last_activity: Mutex<tokio::time::Instant>,
    /// Whether the agent can open its sessions again; one that cannot may idle for longer.
    can_reopen: bool,
    flavor: acp_flavor::Flavor,
    /// `configOptions`, `models` and `modes` as the agent last reported them.
    config: Arc<Mutex<acp_flavor::ConfigState>>,
    /// The instruction state and runtime notes the agent last took (`promptInstructionStates`,
    /// `promptRuntimeInstructions`).
    delivered: Mutex<(Option<instructions::AcpInstructionState>, Option<String>)>,
    /// How often the conversation lost those notes to a compaction.
    compactions: AtomicU64,
    app_notes: Mutex<app_context::Ledger>,
    /// The MCP credential this agent holds while it runs.
    _mcp_lease: Option<mcp::McpLease>,
    mcp_over_acp: Option<Arc<mcp_bridge::McpOverAcp>>,
    /// Commands Devin runs through T3.
    terminals: Option<Arc<acp_terminals::ClientTerminals>>,
    /// What an Antigravity session holds beside the protocol.
    agy: Option<Arc<antigravity::live::Live>>,
    /// The agent advertises `session/close`, so stopping closes the session first.
    can_close: bool,
    /// Kiro names each prompt (`forkFromTurn.nativeTurnId`).
    prompt_ids: bool,
    /// fx takes a second prompt as a steer of the running one (`steersWithPrompt`).
    steers_with_prompt: bool,
    /// Kiro compacts through a request of its own (`compactSession`).
    compacts: bool,
    /// Whether the session's last list of commands has `compact`; `None` before the first list.
    compact_command: tokio::sync::watch::Sender<Option<bool>>,
    /// What the agent does while no run is open.
    wake: Mutex<acp_wake::Wake>,
    /// Settled turns whose subagents still run (`carryoverSubagents`).
    carried: Mutex<Vec<AcpTurn>>,
    /// The sessions an ACP v2 agent runs under this one.
    children: Mutex<acp_children::Children>,
    /// The last turn left subagents running, whether or not they ended since.
    left_subagents: AtomicBool,
    /// Prompts whose run ended before the agent answered them (`pendingWirePrompts`).
    held_prompts: Mutex<HashSet<i64>>,
    /// What T3 numbers and tracks across the session's turns.
    work: Arc<Mutex<acp_updates::SessionWork>>,
    /// `acpSupportsImagePrompts`: the agent negotiated `promptCapabilities.image`.
    image_prompts: bool,
    /// `acceptsHttpMcpServers`: the agent advertised HTTP MCP servers.
    accepts_http_mcp: bool,
    /// The user's HTTP servers last said to be skipped (`noticedSkippedMcpServers`).
    skipped_mcp_notice: Mutex<String>,
    /// The agent process exited and its `launch` phase was recorded.
    gone: AtomicBool,
}

impl Session {
    fn idle_timeout(&self) -> Duration {
        if self.can_reopen {
            IDLE_TIMEOUT
        } else {
            idle::NO_RESUME_TIMEOUT
        }
    }

    /// `startFreshSession` on the running agent: a new native session takes the thread over.
    async fn start_over(&self, cwd: &str) -> Result<String, ProviderError> {
        let params = self.flavor.session_params(
            json!({"cwd": cwd}),
            self.mcp_servers.clone(),
            &self.extra_directories,
        );
        let result = self.client.request("session/new", params).await?;
        let native_id = str_field(&result, "sessionId")
            .ok_or_else(|| failed("session/new returned no sessionId"))?
            .to_owned();
        *lock(&self.native_id) = native_id.clone();
        // The fresh session starts on the agent's defaults; the next turn sets it up.
        *lock(&self.delivered) = (None, None);
        *self.configured.lock().await = None;
        *self.idle_thread.lock().await = None;
        Ok(native_id)
    }

    fn native_id(&self) -> String {
        lock(&self.native_id).clone()
    }

    /// Stops the agent: `session/close` first when it advertises it, then its process group.
    async fn close(&self) {
        if self.can_close {
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                self.client
                    .request("session/close", json!({"sessionId": self.native_id()})),
            )
            .await;
        }
        self.end().await;
    }

    async fn end(&self) {
        self.client.kill().await;
        if let Some(terminals) = &self.terminals {
            terminals.dispose_all().await;
        }
    }

    /// Stop on an ACP v2 agent: only a closed session confirms that its own subagents stopped too.
    async fn confirm_close(&self) -> Result<(), ProviderError> {
        let close = self
            .client
            .request("session/close", json!({"sessionId": self.native_id()}));
        match tokio::time::timeout(STOP_CONFIRM_TIMEOUT, close).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(_)) => Err(failed(
                "The agent refused to close its session; background work may still run",
            )),
            Err(_) => Err(self.unresponsive()),
        }
    }

    /// `cancelBehavior: "wait-for-prompt"`.
    fn confirms_cancel(&self) -> bool {
        self.agy.is_some() || self.flavor.kind == acp_flavor::FlavorKind::Fx
    }

    /// Stops the process of an agent that ignored a cancel, after telling who waits for the Stop.
    async fn stop_deaf(&self, answer: StopAnswer) {
        eprintln!("The ACP agent did not finish cancellation. Its process was stopped.");
        let _ = answer.send(Err(self.unresponsive()));
        self.client.shutdown(KILL_GRACE).await;
    }

    fn unresponsive(&self) -> ProviderError {
        ProviderError::Unresponsive(format!(
            "The agent did not stop within {} s.",
            STOP_CONFIRM_TIMEOUT.as_secs()
        ))
    }

    /// `compactViaAdvertisedCommand`: registry agents take `/compact` when they list it.
    async fn lists_compact(&self) -> bool {
        if !self.flavor.kind.is_registry() && self.agy.is_none() {
            return false;
        }
        let mut listed = self.compact_command.subscribe();
        tokio::time::timeout(LISTED_COMMANDS_WAIT, listed.wait_for(Option::is_some))
            .await
            .is_ok_and(|listed| listed.is_ok_and(|listed| *listed == Some(true)))
    }

    /// `sessionHasPendingBackgroundWork`.
    fn works_on(&self) -> bool {
        lock(&self.wake).pending()
            || !lock(&self.held_prompts).is_empty()
            || !lock(&self.carried).is_empty()
            || lock(&self.children).works_under(&self.native_id())
            || self.agy.as_ref().is_some_and(|live| live.works())
    }

    /// `offerContinuationRun`.
    fn offer_run(self: &Arc<Self>, providers: &Providers) {
        let reports = {
            let mut wake = lock(&self.wake);
            if wake.offered || wake.stopped {
                return;
            }
            wake.offered = true;
            std::mem::take(&mut wake.reports)
        };
        let reports: Vec<_> = reports.into_iter().map(|(_, report)| report).collect();
        let notification =
            notification::background_work_notification(&reports).unwrap_or_else(|| {
                json!({"source": {"kind": "background_task"}, "outcome": "updated",
                "summary": "Background activity updated"})
            });
        providers.continuations.offer(continuations::Offer {
            command: continuations::dispatch_command(
                &self.thread_id,
                "Background task completed.",
                notification,
                "provider",
            ),
            work: Some(Arc::new(OfferedRun(Arc::downgrade(self)))),
        });
    }

    /// A question asked while no run is open waits for the run offered for it, unless policy
    /// answers it (`awaitRequestTurn`).
    async fn ask_while_idle(
        self: &Arc<Self>,
        providers: &Providers,
        last: Option<TurnContext>,
        request: Inbound,
    ) {
        if let Inbound::Request { id, method, params } = &request
            && method == "session/request_permission"
            && self.agy.is_none()
            && let Some(last) = last
            && let Err(option) = AcpTurn::new(last).begin_approval(id.clone(), params)
        {
            let _ = self
                .client
                .respond(id.clone(), permission_answer(option))
                .await;
            return;
        }
        lock(&self.wake).buffer.push(request);
        self.offer_run(providers);
    }

    /// What an ACP v2 agent's child sessions do. `None` when the message is not theirs.
    fn child_events(
        self: &Arc<Self>,
        providers: &Providers,
        live: Option<&mut AcpTurn>,
        message: &Inbound,
    ) -> Option<Vec<Event>> {
        let Inbound::Notification { method, params } = message else {
            return None;
        };
        let stopped = {
            let wake = lock(&self.wake);
            if method != "session/update" || wake.ends != Some(acp_wake::EndOfWork::State) {
                return None;
            }
            wake.stopped
        };
        let root = self.native_id();
        let has_turn = live.is_some();
        let mut children = lock(&self.children);
        if stopped {
            return children.owns(&root, params).then(Vec::new);
        }
        let (events, calls) = children.follow(live, &root, params)?;
        drop(children);
        if calls && !has_turn {
            self.offer_run(providers);
        }
        Some(events)
    }

    /// A subagent of a settled turn says something or ends.
    fn carried_events(&self, message: &Inbound) -> Option<Vec<Event>> {
        let Inbound::Notification { method, params } = message else {
            return None;
        };
        let child = str_field(params, "sessionId")?;
        let mut carried = lock(&self.carried);
        let index = carried.iter().position(|turn| turn.runs_session(child))?;
        let turn = &mut carried[index];
        let events = if method == acp_copilot::SUBAGENT_ENDED {
            self.end_subagent(turn, params)
        } else if method == "session/update" {
            let mut events = turn.on_session_update(&self.native_id(), params);
            events.extend(turn.flush_child_text());
            events
        } else {
            return None;
        };
        let events = turn.without_stored_nodes(events);
        if !turn.has_running_subagents() {
            carried.remove(index);
        }
        Some(events)
    }

    fn end_subagent(&self, turn: &mut AcpTurn, params: &Value) -> Vec<Event> {
        let child = str_field(params, "sessionId").unwrap_or_default();
        let status = if params["status"] == "failed" {
            "failed"
        } else {
            "completed"
        };
        let result = str_field(params, "result").map(str::to_owned);
        let Some((events, report)) = turn.finish_subagent(child, status, result) else {
            return Vec::new();
        };
        let mut wake = lock(&self.wake);
        wake.reports.retain(|(id, _)| id != child);
        wake.reports.push((child.to_owned(), report));
        events
    }

    /// What the agent sent while no run was open, and the run it calls for.
    fn idle_message(
        self: &Arc<Self>,
        providers: &Providers,
        idle: &mut IdleThread,
        message: Inbound,
    ) -> Vec<Event> {
        if let Some(events) = self.child_events(providers, None, &message) {
            return events;
        }
        if let Some(events) = self.carried_events(&message) {
            return events;
        }
        let native_id = self.native_id();
        if let Some(live) = &self.agy {
            if lock(&self.wake).stopped {
                // What the agent still says after a Stop is dropped.
            } else if let Some(events) = live.released_update(&message) {
                if let Inbound::Notification { params, .. } = &message
                    && acp_wake::calls_for_run(&params["update"])
                {
                    self.offer_run(providers);
                }
                return events;
            } else {
                lock(&self.wake).keep_end_of_reply(&native_id, &message);
            }
        } else if lock(&self.wake).ends == Some(acp_wake::EndOfWork::Reply) {
            lock(&self.wake).keep_end_of_reply(&native_id, &message);
        }
        if let Some(event) = idle_thread_update(idle, &native_id, &message) {
            return vec![event];
        }
        let calls = lock(&self.wake).keep(&native_id, message);
        if calls {
            self.offer_run(providers);
        }
        Vec::new()
    }

    /// What T3 keeps from an update whether or not a turn runs.
    fn note_update(&self, params: &Value) {
        if params["sessionId"].as_str() != Some(self.native_id().as_str()) {
            return;
        }
        let update = &params["update"];
        match update["sessionUpdate"].as_str() {
            Some("available_commands_update") => {
                let listed = update["availableCommands"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|command| str_field(command, "name"))
                    .any(|name| name.trim().eq_ignore_ascii_case("compact"));
                self.compact_command.send_replace(Some(listed));
            }
            Some("compaction_update")
                if update["status"] == "completed"
                    && let Some(id) = str_field(update, "compactionId")
                    && lock(&self.work).compacted.insert(id.to_owned()) =>
            {
                self.forget_delivered();
            }
            _ => {}
        }
    }

    /// The agent has the notes of this prompt, unless it compacted its conversation since.
    fn note_delivered(&self, parts: AcpPrompt) {
        if self.compactions.load(Ordering::SeqCst) != parts.compactions {
            return;
        }
        let mut delivered = lock(&self.delivered);
        if let Some(state) = parts.state {
            delivered.0 = Some(state);
        }
        if let Some(notes) = parts.notes {
            delivered.1 = Some(notes);
        }
    }

    fn settle_app_notes(&self, offer: Option<app_context::Offer>, is_held: bool) {
        let Some(offer) = offer else {
            return;
        };
        let mut ledger = lock(&self.app_notes);
        if is_held {
            ledger.deliver(offer);
        } else {
            ledger.take_back(offer);
        }
    }

    /// `markSessionCompacted`: the next prompt carries T3's notes again.
    fn forget_delivered(&self) {
        *lock(&self.delivered) = (None, None);
        self.compactions.fetch_add(1, Ordering::SeqCst);
        lock(&self.app_notes).forget();
    }

    /// Answers a `terminal/*` request beside the turn: a wait lasts as long as its command.
    fn serve_terminal(self: &Arc<Self>, id: Value, method: String, params: Value) {
        let session = self.clone();
        let turn = lock(&self.active)
            .as_ref()
            .map(|active| active.provider_turn_id.clone());
        tokio::spawn(async move {
            let answer = match &session.terminals {
                Some(terminals) => terminals.answer(&method, &params, turn.as_deref()).await,
                None => return refuse_method(&session.client, id, &method).await,
            };
            let _ = match answer {
                Ok(result) => session.client.respond(id, result).await,
                Err(message) => session.client.respond_error(id, -32603, &message).await,
            };
        });
    }
}

/// A request T3 has no handler for (`AcpRequestError.methodNotFound`).
async fn refuse_method(client: &AcpClient, id: Value, method: &str) {
    let message = format!("Method not found: {method}");
    let _ = client.respond_error(id, -32601, &message).await;
}

/// `ProviderSessionManager` stops a resumable session after this long without a turn.
pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// `ACP_BUSY_PROMPT_RETRY_INTERVAL`.
const BUSY_PROMPT_RETRY: Duration = Duration::from_secs(1);
/// How long `/compact` waits for a loaded session to list its commands.
const LISTED_COMMANDS_WAIT: Duration = Duration::from_secs(2);
/// What an agent does on its own, which a run was asked for.
struct OfferedRun(Weak<Session>);

#[async_trait::async_trait]
impl continuations::Waiting for OfferedRun {
    async fn dispatch(
        &self,
        dispatch: futures_util::future::BoxFuture<'_, Result<i64, CommitError>>,
    ) -> Option<Result<i64, CommitError>> {
        let session = self.0.upgrade()?;
        let waits = {
            let mut wake = lock(&session.wake);
            // What the agent still says after a Stop is dropped.
            wake.offered &= !wake.stopped;
            wake.offered
        };
        if waits { Some(dispatch.await) } else { None }
    }

    async fn clear(&self) {
        if let Some(session) = self.0.upgrade() {
            lock(&session.wake).offered = false;
        }
    }
}

/// How long an agent has to stop before the user is offered Force stop.
const STOP_CONFIRM_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an agent that must confirm a cancel has for it before its process is stopped
/// (`cancelBehavior: "wait-for-prompt"`).
const CANCEL_TIMEOUT: Duration = Duration::from_secs(15);
const KILL_GRACE: Duration = Duration::from_secs(1);
/// How long a restart waits for the interrupted turn to end.
/// How long a killed agent's turn waits for the force stop to settle its run.
const KILL_SETTLE_TIMEOUT: Duration = Duration::from_secs(10);
const INTERRUPT_CONFIRMATION_TIMEOUT: Duration = Duration::from_secs(2);

struct ActiveTurn {
    provider_turn_id: String,
    inbound: mpsc::UnboundedSender<Inbound>,
    interrupt: mpsc::UnboundedSender<StopAnswer>,
    /// Prompts that join the running one (`steersWithPrompt`).
    steer: mpsc::UnboundedSender<PromptSteer>,
    progress: tokio::sync::watch::Sender<acp_kiro::Progress>,
    pending: Mutex<HashMap<String, PendingRequest>>,
    /// The agent got an answer it waited for.
    answered: tokio::sync::Notify,
    /// Flips once the turn's terminal events are written (`interruptAndAwaitTerminal`).
    ended: tokio::sync::watch::Sender<bool>,
    /// Commands the agent said it waits for, or no longer does (`awaitBackgroundTasks`).
    waits: mpsc::UnboundedSender<BackgroundWait>,
}

struct BackgroundWait {
    awaited: bool,
    /// Whether the turn runs anything such a wait can mean.
    matched: tokio::sync::oneshot::Sender<bool>,
}

/// Hears whether an ACP v2 agent closed its session; dropped when the turn is only cancelled.
type StopAnswer = tokio::sync::oneshot::Sender<Result<(), ProviderError>>;

struct PromptSteer {
    message_id: String,
    blocks: Vec<Value>,
    app_notes: Option<app_context::Offer>,
    sent: tokio::sync::oneshot::Sender<bool>,
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub struct Providers {
    engine: Arc<Engine>,
    sessions: tokio::sync::Mutex<HashMap<String, Arc<Session>>>,
    /// Sessions whose agent exited on its own (`runtimeRestartRequired`): still recorded, and the
    /// next turn launches a new agent inside its start.
    gone: tokio::sync::Mutex<HashMap<String, Arc<Session>>>,
    codex: codex::Sessions,
    claude: claude::Sessions,
    pub(crate) pi: pi::Sessions,
    muse: muse::Sessions,
    cursor: cursor::Sessions,
    opencode: opencode::Sessions,
    /// Keeps CLI starts and CLI updates apart.
    pub(crate) installations: installation_gate::InstallationGate,
    /// Provider status probes for the config's provider list.
    pub status: Arc<status::Status>,
    /// Thread-bound credentials for T3's own MCP server.
    pub mcp: Arc<mcp::McpSessions>,
    /// Set by [`Providers::shutdown`]: the server releases what the killed agents were doing.
    closing: AtomicBool,
    /// The latest predicted next message per thread.
    pub suggestions: Arc<suggestions::PromptSuggestions>,
    /// Sign-in controllers by instance (`ProviderAuthService`).
    pub(crate) auth: auth::AuthControllers,
    /// Run starts an interrupt can still cancel.
    pub(crate) starts: start_cancel::Starts,
    pub(crate) compactions: background_compaction::Compactions,
    /// Wake runs adapters ask for, dispatched by the orchestrator.
    pub(crate) continuations: continuations::Continuations,
    /// Live command output for expanded rows (`orchestration.subscribeCommandOutput`).
    pub command_output: Arc<command_output::CommandOutputHub>,
}

/// The steering message `providerTurnControl.steer` hands an adapter
/// (`ProviderAdapterV2SteerInput`): its text, attachments and the model it asks for.
pub struct SteerMessage {
    pub message_id: String,
    pub provider_thread_id: String,
    pub text: String,
    pub attachments: Vec<Value>,
    pub model_selection: Option<Value>,
}

/// Everything a run start reads, in one snapshot.
#[derive(Clone)]
pub(crate) struct RunStartContext {
    pub thread_id: String,
    pub thread_title: String,
    /// The user renamed the thread, or it is a child thread: its title is the provider's too.
    pub title_pinned: bool,
    pub run: Value,
    pub attempt: Value,
    pub root: Value,
    pub provider_thread: Value,
    pub session_payload: Option<Value>,
    pub cwd: String,
    /// The thread's tracked folders (`runtimePolicy.workspace`).
    pub workspace: ThreadWorkspace,
    /// What the provider reads: the message with its context projected, its sender noted and
    /// any output instructions.
    pub text: String,
    /// The message as typed, for slash-command checks.
    pub raw_text: String,
    pub context_records: Vec<Value>,
    /// The user message's attachments (`message.attachments`).
    pub attachments: Vec<Value>,
    /// The mode the provider runs in: the thread's, or `approval-required` when it lacks that one.
    pub runtime_mode: String,
    pub thread_runtime_mode: String,
    pub interaction_mode: String,
    pub provider_turn_ordinal: i64,
    pub project_id: String,
    /// The project's `responseStreamingMode`.
    pub streaming: streaming::Mode,
    /// A delegated child task's thread.
    pub subagent: bool,
    /// `isDelegatedAppThread`: a subagent, or a thread another agent delegated.
    pub delegated: bool,
    /// The fork transfer this run resolves by forking the source's native conversation.
    pub native_fork: Option<native_fork::NativeFork>,
    /// The worker retries this start if it fails before reaching the provider (`willRetry`).
    pub will_retry: bool,
    /// The run a provider asked for to ingest work its agent started on its own.
    pub provider_continuation: bool,
    /// Continue the turn that was stopped (`manualResume`), whose message the provider has.
    pub resume: bool,
    /// The app started the run for a delegated task that ended (`acpIsAppOwnedWakeTurn`).
    pub app_wake: bool,
    /// The native session was lost: this start opens a fresh one and carries the history.
    pub recover: bool,
}

impl RunStartContext {
    /// A native thread that did not load (`resumeThread`), or one that was not created
    /// (`ensureThread`).
    pub fn load_failure(&self, message: String) -> ProviderError {
        if self.provider_thread["nativeThreadRef"]["nativeId"].is_string() {
            ProviderError::ResumeLost(message)
        } else {
            ProviderError::ThreadLoad(message)
        }
    }

    /// The folder list a multi-folder thread's agent is told.
    pub fn workspace_instructions(&self) -> String {
        instructions::workspace_instructions(&self.cwd, &self.workspace.folders)
    }

    /// `prepareMcpSession` for this run's thread: its credential, reused or issued now (`true`).
    pub async fn prepare_mcp(
        &self,
        providers: &Providers,
        background_wait: bool,
    ) -> Option<(crate::mcp::sessions::McpProviderSessionConfig, bool)> {
        let access = mcp::access(
            &read_settings(&providers.engine.config.settings_path()),
            &self.project_id,
        );
        providers
            .mcp
            .prepare(&crate::mcp::sessions::CredentialRequest {
                thread_id: &self.thread_id,
                provider_instance_id: self.instance_id(),
                browser_tools: access.browser,
                device_tools: access.device,
                background_wait,
                subagent: self.subagent,
            })
            .await
    }

    pub fn instance_id(&self) -> &str {
        str_field(&self.run, "providerInstanceId").unwrap_or_default()
    }

    pub fn model(&self) -> &str {
        str_field(&self.run["modelSelection"], "model").unwrap_or_default()
    }

    /// A model option (`reasoningEffort`, `effort`, `fastMode`…) the selection carries.
    pub fn model_option(&self, id: &str) -> Option<&Value> {
        self.run["modelSelection"]["options"]
            .as_array()?
            .iter()
            .find(|option| option["id"] == id)
            .map(|option| &option["value"])
    }
}

/// The run's start, and the thread's worktree.
fn load_run_start(
    connection: &Connection,
    run_id: &str,
) -> Result<(RunStartContext, Option<String>), ProviderError> {
    let need = |table: &str, column: &str, id: &str| -> Result<Value, ProviderError> {
        read_payload(connection, table, column, id)?
            .ok_or_else(|| failed(format!("{table} {id} was not found")))
    };
    let run = need("orchestration_v2_projection_runs", "run_id", run_id)?;
    let thread_id = str_field(&run, "threadId").unwrap_or_default().to_owned();
    let thread = need(
        "orchestration_v2_projection_threads",
        "thread_id",
        &thread_id,
    )?;
    let attempt = need(
        "orchestration_v2_projection_run_attempts",
        "attempt_id",
        str_field(&run, "activeAttemptId").unwrap_or_default(),
    )?;
    let root = need(
        "orchestration_v2_projection_nodes",
        "node_id",
        str_field(&run, "rootNodeId").unwrap_or_default(),
    )?;
    let provider_thread_id = str_field(&run, "providerThreadId").unwrap_or_default();
    let provider_thread = need(
        "orchestration_v2_projection_provider_threads",
        "provider_thread_id",
        provider_thread_id,
    )?;
    let session_payload = match str_field(&provider_thread, "providerSessionId") {
        Some(id) => read_payload(
            connection,
            "orchestration_v2_projection_provider_sessions",
            "provider_session_id",
            id,
        )?,
        None => None,
    };
    let root_dir = commands::project_root(
        connection,
        str_field(&thread, "projectId").unwrap_or_default(),
    )
    .map_err(|refusal| failed(refusal.0))?;
    let worktree = str_field(&thread, "worktreePath").map(str::to_owned);
    let cwd = worktree.clone().unwrap_or(root_dir);
    let message = connection
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_messages WHERE message_id = ?1",
            [str_field(&run, "userMessageId").unwrap_or_default()],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .and_then(|payload| parse_payload(&payload).ok())
        .unwrap_or(Value::Null);
    // A resume of a run whose message never reached the provider sends that message.
    let mut resume = manual_resume::is_resume(&run, &attempt);
    let mut unsent = None;
    if resume {
        let records = crate::orchestration::handoff_turn::Records::load(connection, &thread_id)?;
        if let Some(source) = manual_resume::unsent_source(&records, &run) {
            unsent = read_payload(
                connection,
                "orchestration_v2_projection_messages",
                "message_id",
                str_field(source, "userMessageId").unwrap_or_default(),
            )?;
            resume = unsent.is_none();
        }
    }
    let content = unsent.as_ref().unwrap_or(&message);
    let raw_text = str_field(content, "text").unwrap_or_default().to_owned();
    let mut attachments = if resume {
        Vec::new()
    } else {
        attachments::of_message(content)
    };
    let own_attachments = attachments.len();
    // A missed run's images ride ahead of this prompt's (`prepareRetryHandoff`).
    if !crate::orchestration::handoff::is_slash_command("user", &raw_text) {
        let records = crate::orchestration::handoff_turn::Records::load(connection, &thread_id)?;
        let mut missed: Vec<Value> =
            crate::orchestration::handoff_turn::missed_attachments(connection, &records, &run)?
                .into_iter()
                .filter(|missed| {
                    !attachments
                        .iter()
                        .any(|current| current["id"] == missed["id"])
                })
                .collect();
        missed.append(&mut attachments);
        attachments = missed;
    }
    let context_records = content["context"]["records"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let text = crate::orchestration::handoff::with_sender_note(
        content,
        &crate::orchestration::composer_context::project_for_provider(&raw_text, &context_records),
    );
    // A turn asked for a result is told its shape and how to hand it back.
    let text = match run.get("outputSchema").filter(|schema| schema.is_object()) {
        Some(schema)
            if !crate::orchestration::output::is_provider_command(&raw_text, own_attachments) =>
        {
            format!(
                "{text}\n\n{}",
                crate::orchestration::output::instructions(schema)
            )
        }
        _ => text,
    };
    let attempt_id = str_field(&attempt, "id").unwrap_or_default();
    let provider_turn_ordinal =
        next_provider_turn_ordinal(connection, &thread_id, provider_thread_id, attempt_id)?;
    let native_fork = native_fork::NativeFork::load(connection, &thread_id, &run)?;
    let start = RunStartContext {
        thread_id,
        thread_title: str_field(&thread, "title").unwrap_or_default().to_owned(),
        title_pinned: thread["titleRenamed"] == true
            || !thread["lineage"]["parentThreadId"].is_null(),
        runtime_mode: str_field(&thread, "runtimeMode")
            .unwrap_or_default()
            .to_owned(),
        thread_runtime_mode: str_field(&thread, "runtimeMode")
            .unwrap_or_default()
            .to_owned(),
        interaction_mode: str_field(&thread, "interactionMode")
            .unwrap_or_default()
            .to_owned(),
        run,
        attempt,
        root,
        provider_thread,
        session_payload,
        cwd,
        workspace: ThreadWorkspace::default(),
        text,
        raw_text,
        context_records,
        attachments,
        provider_turn_ordinal,
        project_id: str_field(&thread, "projectId")
            .unwrap_or_default()
            .to_owned(),
        streaming: streaming::Mode::Paragraph,
        subagent: thread["lineage"]["relationshipToParent"] == "subagent",
        delegated: thread["lineage"]["relationshipToParent"] == "subagent"
            || !thread["delegatedFrom"].is_null(),
        native_fork,
        will_retry: false,
        app_wake: message["createdBy"] == "agent" && message["creationSource"] == "server",
        provider_continuation: message["createdBy"] == "agent"
            && message["creationSource"] == "provider",
        resume,
        recover: false,
    };
    Ok((start, worktree))
}

/// `nextProviderTurnOrdinal`: past the last stored turn, and past every attempt since that started
/// without one being stored.
fn next_provider_turn_ordinal(
    connection: &Connection,
    thread_id: &str,
    provider_thread_id: &str,
    attempt_id: &str,
) -> rusqlite::Result<i64> {
    let last: i64 = connection.query_row(
        "SELECT COALESCE(MAX(ordinal), 0) FROM orchestration_v2_projection_provider_turns
         WHERE provider_thread_id = ?1",
        [provider_thread_id],
        |row| row.get(0),
    )?;
    let mut statement = connection.prepare_cached(
        "SELECT EXISTS (
           SELECT 1 FROM orchestration_v2_projection_provider_turns t
           WHERE t.run_attempt_id = a.attempt_id AND t.provider_thread_id = ?2)
         FROM orchestration_v2_projection_run_attempts a
         JOIN orchestration_v2_projection_runs r ON r.run_id = a.run_id
         WHERE a.thread_id = ?1 AND a.provider_thread_id = ?2 AND a.attempt_id <> ?3
           AND json_extract(a.payload_json, '$.startedAt') IS NOT NULL
         ORDER BY r.ordinal DESC, a.attempt_ordinal DESC",
    )?;
    let mut unstored = 0;
    let mut rows = statement.query(rusqlite::params![thread_id, provider_thread_id, attempt_id])?;
    while let Some(row) = rows.next()? {
        if row.get(0)? {
            break;
        }
        unstored += 1;
    }
    Ok(last + 1 + unstored)
}

/// A run marked running: the snapshots finalization settles.
#[derive(Clone)]
pub(crate) struct Started {
    pub thread_id: String,
    pub run_id: String,
    pub root_node_id: String,
    pub provider_thread_id: String,
    pub instance_id: String,
    pub driver: String,
    pub run: Value,
    pub attempt: Value,
    pub root: Value,
    pub provider_thread: Value,
    pub streaming: streaming::Mode,
}

impl Started {
    /// Tags an event with the run, its root node and the instance.
    pub fn tag(&self, event: Event) -> Event {
        event
            .run(Some(&self.run_id))
            .node(Some(&self.root_node_id))
            .instance(Some(&self.instance_id))
    }
}

/// The run-start events every adapter commits once its native thread exists: the provider thread
/// bound to the native id (`patch` adds what the driver records on it), then the run, attempt and
/// root node marked running.
pub(crate) fn begin_run(
    start: &RunStartContext,
    run_id: &str,
    driver: &str,
    provider_session_id: &str,
    native_thread_id: &str,
    patch: impl FnOnce(&mut Value),
) -> (Started, Vec<Event>) {
    let instance_id = start.instance_id().to_owned();
    let now = now_iso();
    let mut provider_thread = start.provider_thread.clone();
    provider_thread["providerSessionId"] = json!(provider_session_id);
    provider_thread["nativeThreadRef"] =
        json!({"driver": driver, "nativeId": native_thread_id, "strength": "strong"});
    provider_thread["status"] = json!("active");
    if let Some(ordinal) = start.run["ordinal"].as_i64() {
        if provider_thread["firstRunOrdinal"].is_null() {
            provider_thread["firstRunOrdinal"] = json!(ordinal);
        }
        provider_thread["lastRunOrdinal"] = json!(ordinal);
    }
    if provider_thread.get("contextUsage").is_none() {
        provider_thread["contextUsage"] = Value::Null;
    }
    patch(&mut provider_thread);
    provider_thread["updatedAt"] = json!(now);
    let provider_thread = canonical_provider_thread(provider_thread);
    let mut run = start.run.clone();
    run["status"] = json!("running");
    // A restarted attempt keeps when the run first started.
    if run.get("startedAt").is_none_or(Value::is_null) {
        run["startedAt"] = json!(now);
    }
    let mut attempt = start.attempt.clone();
    attempt["nativeThreadId"] = json!(native_thread_id);
    attempt["status"] = json!("running");
    attempt["startedAt"] = json!(now);
    attempt["startedModes"] = json!({"runtimeMode": start.thread_runtime_mode, "interactionMode": start.interaction_mode});
    let attempt = commands::reorder(
        attempt,
        &[
            "id",
            "nativeThreadId",
            "runId",
            "attemptOrdinal",
            "rootNodeId",
            "providerInstanceId",
            "providerThreadId",
            "providerTurnId",
            "reason",
            "status",
            "startedAt",
            "completedAt",
            "startedModes",
        ],
    );
    let mut root = start.root.clone();
    root["status"] = json!("running");
    root["startedAt"] = json!(now);
    let started = Started {
        thread_id: start.thread_id.clone(),
        run_id: run_id.to_owned(),
        root_node_id: str_field(&root, "id").unwrap_or_default().to_owned(),
        provider_thread_id: str_field(&provider_thread, "id")
            .unwrap_or_default()
            .to_owned(),
        instance_id: instance_id.clone(),
        driver: driver.to_owned(),
        run: run.clone(),
        attempt: attempt.clone(),
        root: root.clone(),
        provider_thread: provider_thread.clone(),
        streaming: start.streaming,
    };
    let events = vec![
        Event::new(
            &start.thread_id,
            "provider-thread.updated",
            &now,
            provider_thread,
        )
        .driver(Some(driver))
        .instance(Some(&instance_id)),
        started.tag(Event::new(&start.thread_id, "run.updated", &now, run)),
        started.tag(Event::new(
            &start.thread_id,
            "run-attempt.updated",
            &now,
            attempt,
        )),
        started.tag(Event::new(&start.thread_id, "node.updated", &now, root)),
    ];
    (started, events)
}

/// `provider-session.attached` + `.updated` when a thread first binds to a session, else the
/// session record republished (turn start).
pub(crate) fn session_events(
    thread_id: &str,
    driver: &str,
    instance_id: &str,
    payload: &Value,
    attached: bool,
) -> Vec<Event> {
    let kinds: &[&'static str] = if attached {
        &["provider-session.attached", "provider-session.updated"]
    } else {
        &["provider-session.updated"]
    };
    kinds
        .iter()
        .map(|kind| {
            Event::new(thread_id, kind, &now_iso(), payload.clone())
                .driver(Some(driver))
                .instance(Some(instance_id))
        })
        .collect()
}

/// Replaces the credential markers in `settings` with the stored secrets, for a provider launch.
pub(crate) fn hydrate_settings(
    config: &crate::config::ServerConfig,
    settings: &mut Map<String, Value>,
) {
    let store = crate::secrets::SecretStore::new(config.secrets_dir());
    crate::host::settings_secrets::hydrate(settings, &|name| {
        store
            .get(name)
            .ok()
            .flatten()
            .and_then(|bytes| String::from_utf8(bytes).ok())
    });
    let Some(Value::Object(mut instances)) = settings.remove("providerInstances") else {
        return;
    };
    for instance in instances.values_mut() {
        secret_references::resolve(settings, instance);
        expand_home_paths(instance);
    }
    settings.insert("providerInstances".into(), Value::Object(instances));
}

/// `expandHomePath` for the drivers that take a `~/` binary, and `expandHomeVariable`: a spawned
/// process has no shell to do it.
fn expand_home_paths(instance: &mut Value) {
    let expand = |value: &mut Value| {
        if let Some(path) = value.as_str() {
            *value = json!(codex::expand_home(path));
        }
    };
    if matches!(
        instance["driver"].as_str(),
        Some("claudeAgent" | "codex" | "fx" | "kiro" | "muse" | "opencode")
    ) && let Some(binary) = instance.pointer_mut("/config/binaryPath")
    {
        expand(binary);
    }
    let homes = ["CODEX_HOME", "CLAUDE_CONFIG_DIR", "GROK_HOME"];
    match instance.get_mut("environment") {
        Some(Value::Object(variables)) => {
            for (_, value) in variables
                .iter_mut()
                .filter(|(name, _)| homes.contains(&name.as_str()))
            {
                expand(value);
            }
        }
        Some(Value::Array(variables)) => {
            for variable in variables {
                if variable["name"]
                    .as_str()
                    .is_some_and(|name| homes.contains(&name))
                    && let Some(value) = variable.get_mut("value")
                {
                    expand(value);
                }
            }
        }
        _ => {}
    }
}

/// A provider instance's entry in `settings.json`, with its saved credentials read back.
pub(crate) fn instance_entry(config: &crate::config::ServerConfig, instance_id: &str) -> Value {
    let mut settings = read_settings(&config.settings_path());
    let Some(entry) = settings
        .get_mut("providerInstances")
        .and_then(|instances| instances.get_mut(instance_id))
        .map(Value::take)
    else {
        return Value::Null;
    };
    let mut only = Map::new();
    only.extend(settings.remove_entry("secretProviders"));
    only.insert("providerInstances".into(), json!({ instance_id: entry }));
    hydrate_settings(config, &mut only);
    only["providerInstances"][instance_id].take()
}

/// What finalization restores for an ACP turn: the snapshots the run started from.
fn model_refused(model: &str) -> String {
    format!(
        "The agent did not accept the model \"{model}\". Choose another model for this provider, then retry."
    )
}

struct TurnStart {
    ctx: TurnContext,
    started: Started,
    turn_thread: Value,
    provider_turn: Value,
    /// The agent's own id for the prompt (Kiro's `userMessageId`).
    native_prompt_id: Option<String>,
    /// The run takes what the agent did on its own and sends no prompt.
    waking: bool,
    /// The message to a registry agent that starts with `/compact` (`isCompactCommand`).
    compact_command: Option<String>,
    /// How many updates of the agent's own work the run takes over.
    replays: usize,
    /// The run was offered for such work.
    offered: bool,
}

/// Claude's ACP agent speaks ACP v2 only when told to.
const CLAUDE_ACP_V2: &str = "CLAUDE_AGENT_ACP_EXPERIMENTAL_V2";
const HANDOFF_TOO_LARGE: &str = "handoff_budget_exhausted";
const BACKGROUND_WORK: &str = "The target provider still has background work running. Wait for it to finish or stop it before retrying the handoff.";

/// How long Codex may take to answer `turn/start` and still have its turn interrupted by a detach.
const SHARED_START_TIMEOUT: Duration = Duration::from_secs(120);

impl Providers {
    pub fn new(engine: Arc<Engine>) -> Self {
        let status = status::Status::new(engine.config.clone());
        let command_output = Arc::new(command_output::CommandOutputHub::default());
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let _guard = runtime.enter();
            command_output.release_settled(&engine);
        }
        Self {
            engine,
            sessions: tokio::sync::Mutex::new(HashMap::new()),
            gone: tokio::sync::Mutex::new(HashMap::new()),
            codex: codex::Sessions::default(),
            claude: claude::Sessions::default(),
            pi: pi::Sessions::default(),
            muse: muse::Sessions::default(),
            cursor: cursor::Sessions::default(),
            opencode: opencode::Sessions::default(),
            installations: installation_gate::InstallationGate::default(),
            status,
            mcp: Arc::default(),
            closing: AtomicBool::new(false),
            suggestions: Arc::default(),
            auth: auth::AuthControllers::default(),
            starts: start_cancel::Starts::default(),
            compactions: background_compaction::Compactions::default(),
            continuations: continuations::Continuations::default(),
            command_output,
        }
    }

    /// Checks every instance in the background, like `ProviderRegistry` at startup, and then on
    /// an interval.
    pub(crate) fn start_checks(self: &Arc<Self>) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        auth::warm(self);
        setup::follow_installs(self);
        let _guard = runtime.enter();
        self.status.follow_reports();
        let providers = self.clone();
        runtime.spawn(async move {
            let status = providers.status.clone();
            status.refresh_initial(move || auth::warm(&providers)).await;
            status.check_on_interval().await;
        });
    }

    pub(crate) fn engine(&self) -> &Arc<Engine> {
        &self.engine
    }

    /// The ACP flavor for a provider instance.
    async fn flavor(
        &self,
        driver: &str,
        instance_id: &str,
    ) -> Result<acp_flavor::Flavor, ProviderError> {
        let config = &self.engine.config;
        let mut instance = instance_entry(config, instance_id);
        if driver == "acpRegistry" {
            instance =
                acp_registry_install::launchable(&config.base_dir, &config.caches_dir(), &instance)
                    .await
                    .map_err(|error| failed(str_field(&error, "message").unwrap_or_default()))?;
        }
        acp_flavor::Flavor::for_instance(driver, instance_id, &instance).map_err(failed)
    }

    /// The `provider-turn.start` effect: open or reuse the thread's agent session, mark the run
    /// running, and start the turn. Returns once the prompt is sent; the turn continues alone.
    pub async fn start_turn(
        self: &Arc<Self>,
        run_id: &str,
        will_retry: bool,
    ) -> Result<(), ProviderError> {
        let run_id_owned = run_id.to_owned();
        let (mut start, worktree) = self
            .engine
            .read(move |connection| Ok(load_run_start(connection, &run_id_owned)))
            .await??;
        start.workspace =
            thread_folders::for_thread(&self.engine, &start.project_id, worktree.as_deref()).await;
        start.will_retry = will_retry;
        start.streaming = streaming::Mode::from_settings(
            &read_settings(&self.engine.config.settings_path()),
            &start.project_id,
        );
        let driver = str_field(&start.provider_thread, "driver")
            .unwrap_or("acpRegistry")
            .to_owned();
        let instance_id = str_field(&start.run["modelSelection"], "instanceId").unwrap_or(&driver);
        if !status::supports_runtime_mode(
            &self.engine.config.caches_dir(),
            instance_id,
            &driver,
            &start.runtime_mode,
        ) {
            start.runtime_mode = "approval-required".into();
        }
        if prompt_commands::handle(self, &start, run_id).await? {
            return Ok(());
        }
        // A provider turn keeps the thread's MCP credential alive however long it goes unused.
        self.mcp.touch(&start.thread_id);
        // The baseline lands before the prompt, so the turn's own edits are what it diffs.
        crate::orchestration::checkpoints::capture_run_baseline(&self.engine, run_id).await;
        let (abandoned, ended_turns) = self.end_abandoned_turns(&start).await?;
        if abandoned.is_none() && !ended_turns {
            use background_compaction::Applied;
            match background_compaction::apply(self, &start, run_id).await? {
                Applied::Unused => {}
                Applied::Switched => return Box::pin(self.start_turn(run_id, will_retry)).await,
                Applied::Done => return Ok(()),
            }
        }
        let recovery = start.clone();
        let started = match abandoned {
            Some(reason) => Err(ProviderError::ResumeLost(reason.to_owned())),
            None => self.start_with(&driver, start, run_id).await,
        };
        match started {
            Err(ProviderError::CutTurnSettled) => {
                return Box::pin(self.start_turn(run_id, will_retry)).await;
            }
            Err(ProviderError::ResumeLost(reason)) => {
                eprintln!(
                    "provider: recovering {driver} context in a fresh native session: {reason}"
                );
                self.recover_turn(&driver, recovery, run_id).await
            }
            result => result,
        }?;
        self.stop_disowned_turn(run_id).await;
        Ok(())
    }

    /// Stop either saw the provider turn or already settled the run: a turn stored after such a
    /// Stop is interrupted here.
    async fn stop_disowned_turn(&self, run_id: &str) {
        if !run_settled(&self.engine, run_id).await {
            return;
        }
        let id = run_id.to_owned();
        let turn = self
            .engine
            .read(move |connection| {
                connection
                    .query_row(
                        "SELECT turn.provider_turn_id, turn.provider_thread_id,
                           json_extract(thread.payload_json, '$.providerSessionId')
                         FROM orchestration_v2_projection_provider_turns turn
                         JOIN orchestration_v2_projection_provider_threads thread
                           ON thread.provider_thread_id = turn.provider_thread_id
                         JOIN orchestration_v2_projection_runs run
                           ON turn.run_attempt_id = json_extract(run.payload_json, '$.activeAttemptId')
                         WHERE run.run_id = ?1 AND run.status = 'interrupted'
                           AND turn.status = 'running'",
                        [&id],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, Option<String>>(2)?,
                            ))
                        },
                    )
                    .optional()
            })
            .await;
        if let Ok(Some((turn, thread, Some(session)))) = turn
            && let Err(error) = self.interrupt(&session, &thread, &turn).await
        {
            eprintln!("provider: a turn that started after Stop was not interrupted: {error}");
        }
    }

    /// A failed start or an ignored Stop leaves its provider turn running: it is stopped before
    /// the thread's native conversation is used again. Returns why that conversation has to be
    /// left for a fresh one, if it has to, and whether a turn was stopped.
    async fn end_abandoned_turns(
        &self,
        start: &RunStartContext,
    ) -> Result<(Option<&'static str>, bool), ProviderError> {
        let source = start.clone();
        let model = self.model_context(start);
        let (turns, abandoned) = self
            .engine
            .read(move |connection| {
                let RunStartContext {
                    run,
                    provider_thread,
                    ..
                } = &source;
                let records = crate::orchestration::handoff_turn::Records::load(
                    connection,
                    &source.thread_id,
                )?;
                let abandoned =
                    match records.abandons_native_session(connection, run, provider_thread)? {
                        None if handoffs::outgrows_native_session(
                            connection, &records, &source, model,
                        )? =>
                        {
                            Some(HANDOFF_TOO_LARGE)
                        }
                        abandoned => abandoned,
                    };
                Ok((start_note::abandoned_turns(&records, run), abandoned))
            })
            .await
            .map_err(|error| failed(error.to_string()))?;
        if abandoned.is_some_and(|reason| reason != "uncertain_history_delivery")
            && self.has_background_work(&start.provider_thread).await
        {
            return Err(ProviderError::Known(BACKGROUND_WORK.to_owned()));
        }
        let Some((last, _)) = turns.last() else {
            return Ok((abandoned, false));
        };
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let session_id = text(&start.provider_thread["providerSessionId"]);
        self.cursor.stop_shells(&session_id).await;
        self.interrupt(
            &session_id,
            &text(&start.provider_thread["id"]),
            &text(&last["id"]),
        )
        .await
        .map_err(|error| ProviderError::TurnRecovery(error.to_string()))?;
        let now = now_iso();
        let events = turns
            .into_iter()
            .map(|(mut turn, run_id)| {
                turn["status"] = json!("interrupted");
                turn["completedAt"] = json!(now);
                let node_id = str_field(&turn, "nodeId").map(str::to_owned);
                Event::new(&start.thread_id, "provider-turn.updated", &now, turn)
                    .run(Some(&run_id))
                    .node(node_id.as_deref())
                    .instance(Some(start.instance_id()))
            })
            .collect();
        self.engine
            .write(events, Vec::new())
            .await
            .map_err(|error| failed(error.to_string()))?;
        Ok((abandoned, true))
    }

    /// `hasPendingWork`: a fresh native session would lose what this one still runs.
    async fn has_background_work(&self, provider_thread: &Value) -> bool {
        let session = str_field(provider_thread, "providerSessionId").unwrap_or_default();
        let native = provider_thread["nativeThreadRef"]["nativeId"].as_str();
        if let Some(codex) = self.codex.find(session).await {
            return codex.has_pending_work(native);
        }
        if let Some(works) = self.opencode.works_in(session, native).await {
            return works;
        }
        self.runs_background_work(session).await
    }

    /// `loadProviderThread` after a failed resume: a fresh native session takes over the thread.
    async fn recover_turn(
        self: &Arc<Self>,
        driver: &str,
        mut start: RunStartContext,
        run_id: &str,
    ) -> Result<(), ProviderError> {
        // A retry must not resume or prompt the lost session, even when no fresh one opens.
        if start.provider_thread["status"] != "error" {
            let now = now_iso();
            let mut lost = start.provider_thread.clone();
            lost["status"] = json!("error");
            lost["updatedAt"] = json!(now);
            let event = Event::new(&start.thread_id, "provider-thread.updated", &now, lost)
                .driver(Some(driver))
                .instance(str_field(&start.provider_thread, "providerInstanceId"));
            self.engine
                .write(vec![event], Vec::new())
                .await
                .map_err(|error| failed(error.to_string()))?;
        }
        start.provider_thread["nativeThreadRef"] = Value::Null;
        // Claude counts the attachments of one native conversation.
        if let Some(metadata) = start.provider_thread["nativeMetadata"].as_object_mut() {
            metadata.remove("claudeAttachmentBudget");
            metadata.remove("claudeDeliveredAppContext");
        }
        start.recover = true;
        Box::pin(self.start_with(driver, start, run_id)).await
    }

    /// A scope only answers for the session that launched it, even when the next session shares
    /// another thread's process.
    async fn forget_scope(&self, driver: &str, start: &RunStartContext) {
        let session = str_field(&start.provider_thread, "providerSessionId");
        let is_live = match session {
            Some(session) => self.is_live(session).await,
            None => false,
        };
        if !is_live {
            agent_scope::clear(&start.thread_id).await;
        } else if matches!(driver, "codex" | "opencode" | "cursor") {
            agent_scope::clear_own(&start.thread_id).await;
        }
    }

    async fn start_with(
        self: &Arc<Self>,
        driver: &str,
        start: RunStartContext,
        run_id: &str,
    ) -> Result<(), ProviderError> {
        self.forget_scope(driver, &start).await;
        match driver {
            "codex" => codex_start::start_turn(self, start, run_id).await,
            "claudeAgent" => claude::start_turn(self, start, run_id).await,
            "pi" => pi::start_turn(self, start, run_id).await,
            "muse" => muse::start_turn(self, start, run_id).await,
            "cursor" => cursor::start_turn(self, start, run_id).await,
            "opencode" => opencode::start_turn(self, start, run_id).await,
            _ => self.start_acp_turn(start, run_id, driver).await,
        }
    }

    async fn start_acp_turn(
        self: &Arc<Self>,
        mut start: RunStartContext,
        run_id: &str,
        driver: &str,
    ) -> Result<(), ProviderError> {
        let instance_id = start.instance_id().to_owned();
        let provider_session_id = str_field(&start.provider_thread, "providerSessionId")
            .map(str::to_owned)
            .unwrap_or_else(|| ids::provider_session(&instance_id, &start.thread_id));
        let model = start.model().to_owned();
        let mut events = Vec::new();
        let existing = {
            let sessions = self.sessions.lock().await;
            sessions.get(&provider_session_id).cloned()
        };
        // The agent exited since the last turn: this turn launches its replacement after the run
        // starts (`restartRuntimeAfterTeardownIfRequired`), so a failed launch fails the turn.
        let relaunch = match existing {
            Some(_) => None,
            None => self.gone.lock().await.remove(&provider_session_id),
        };
        if let Some(dead) = &relaunch {
            // The record still names the exit's `launch` phase.
            lock(&dead.payload)["startupPhase"] = json!("launch");
        }
        if let Some(live) = &existing {
            let known = start.provider_thread["nativeThreadRef"]["nativeId"].as_str();
            if start.recover {
                live.start_over(&start.cwd).await?;
            } else if !live.can_reopen
                && let Some(known) = known.filter(|known| *known != live.native_id())
            {
                return Err(ProviderError::ResumeLost(format!(
                    "ACP driver cannot load or resume session {known}"
                )));
            }
        }
        let mut session = match existing.or_else(|| relaunch.clone()) {
            Some(session) => {
                // The live session's own snapshot, not the projection row with its defaults.
                if start.session_payload.is_some() {
                    let payload = lock(&session.payload).clone();
                    events.extend(session_events(
                        &start.thread_id,
                        driver,
                        &instance_id,
                        &payload,
                        false,
                    ));
                }
                session
            }
            None => {
                let (session, payload) = self
                    .open_session(
                        &start,
                        &instance_id,
                        driver,
                        &provider_session_id,
                        &model,
                        false,
                    )
                    .await
                    .map_err(|error| match error {
                        ProviderError::ResumeLost(_) => error,
                        error => open_failure(driver, &provider_session_id, error),
                    })?;
                events.extend(session_events(
                    &start.thread_id,
                    driver,
                    &instance_id,
                    &payload,
                    true,
                ));
                session
            }
        };

        let attached = events
            .iter()
            .position(|event: &Event| event.kind == "provider-session.attached")
            .map(|at| events[at].clone());
        if background_compaction::nothing_to_compact(self, &start, run_id, attached.clone()).await?
        {
            return Ok(());
        }
        // A fork's first run forks the source's session (`loadProviderThread`).
        let mut forked = None;
        if start.provider_thread["nativeThreadRef"]["nativeId"].is_null()
            && let Some(fork) = start.native_fork.clone()
        {
            let failure = if fork.eligible {
                match Box::pin(self.fork_acp_session(&session, &start, &fork)).await {
                    Ok(()) => None,
                    Err(error) => {
                        // `ProviderAdapterForkThreadError` wraps the cause, so the notice names
                        // the thread.
                        let failure = format!(
                            "Failed to fork {driver} provider thread {}.",
                            fork.source_provider_thread["id"]
                                .as_str()
                                .unwrap_or_default()
                        );
                        if start.will_retry {
                            return Err(failed(format!("{failure} {error}")));
                        }
                        eprintln!(
                            "provider: Starting a native fork in a fresh native session: {error}"
                        );
                        Some(failure)
                    }
                }
            } else {
                None
            };
            if fork.eligible && failure.is_none() {
                forked = Some(fork);
            } else {
                self.native_fork_fallback(&mut start, &fork, failure)
                    .await?;
            }
        }

        // ACP agents cannot truncate: a rollback left a fresh session the summary must refill.
        let mut handoffs = match self
            .prepare_handoffs(&start, &session.native_id(), false, false)
            .await
        {
            Ok(handoffs) => handoffs,
            // The session is open whether or not the turn starts.
            Err(error) => {
                self.engine
                    .write(attached.into_iter().collect(), Vec::new())
                    .await
                    .map_err(|error| failed(error.to_string()))?;
                return Err(error);
            }
        };
        // What was known about an earlier session says nothing about the one opened now.
        let is_new = start.provider_thread["nativeThreadRef"]["nativeId"].is_null();
        let (mut started, mut begun) = begin_run(
            &start,
            run_id,
            driver,
            &provider_session_id,
            &session.native_id(),
            |thread| {
                if is_new || thread.get("nativeMetadata").is_none_or(Value::is_null) {
                    thread["nativeMetadata"] = json!({"itemIdentityVersion": 2});
                }
                handoffs.shape_running_thread(&start, thread, true);
            },
        );
        if let Some(fork) = &forked {
            begun.insert(1, fork.consumed_event(&start, &started.provider_thread));
        }
        events.extend(begun);
        handoffs.place_recovery_item(&start, run_id, &mut events);
        // The running transition, then the handoffs pending and delivered inline (one prompt).
        self.engine
            .write(std::mem::take(&mut events), Vec::new())
            .await
            .map_err(|error| failed(error.to_string()))?;
        self.write_each(handoffs.marked(&start, run_id, "pending"))
            .await?;
        // `configureSession` + `validateModelSelection` run inside the started turn, so a model
        // the agent does not take fails the turn.
        let picked = Configured::of(&start);
        if relaunch.is_none() {
            let configured = if session.configured.lock().await.as_ref() == Some(&picked) {
                let state = lock(&session.config);
                if acp_flavor::model_not_offered(&session.flavor, &state, &model) {
                    Err(acp_flavor::ConfigureError::ModelRejected)
                } else {
                    Ok(())
                }
            } else {
                *session.configured.lock().await = None;
                let cwd = lock(&session.payload)["cwd"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                self.configure_acp(
                    &session.flavor,
                    acp_flavor::Configurer {
                        client: &session.client,
                        session_id: &session.native_id(),
                        state: &session.config,
                        cwd: &cwd,
                    },
                    &start,
                    &model,
                )
                .await
            };
            match configured {
                Ok(()) => *session.configured.lock().await = Some(picked),
                Err(error) => {
                    let (message, is_unsent) = match error {
                        acp_flavor::ConfigureError::ModelRejected => (model_refused(&model), true),
                        acp_flavor::ConfigureError::Acp(error) => (
                            START_FAILED.to_owned(),
                            matches!(error, acp::AcpError::Closed),
                        ),
                    };
                    if is_unsent {
                        self.write_each(handoffs.unsent(&start, run_id)).await?;
                    }
                    return record_failed_start(&self.engine, &started, &message).await;
                }
            }
        }
        if let Some(dead) = relaunch {
            match self
                .relaunch_session(
                    &start,
                    &instance_id,
                    driver,
                    &provider_session_id,
                    &model,
                    &dead,
                )
                .await
            {
                Some(replacement) if !replacement.can_reopen && !start.recover => {
                    // The next turn finds the conversation lost and retells it.
                    eprintln!("provider: {driver} cannot load or resume the thread's session");
                    self.write_each(handoffs.unsent(&start, run_id)).await?;
                    let mut events = failed_start_terminal(&self.engine, &started).await;
                    events.push(session_update(&replacement, |_| {}));
                    return self
                        .engine
                        .write(events, checkpoint_effects(&started))
                        .await
                        .map_err(|error| failed(error.to_string()));
                }
                Some(replacement) => {
                    session = replacement;
                    if started.provider_thread["nativeThreadRef"]["nativeId"]
                        != session.native_id().as_str()
                    {
                        self.write_each(handoffs.unsent(&start, run_id)).await?;
                        handoffs = self
                            .recover_lost_session(&mut start, &mut started, &session.native_id())
                            .await?;
                    }
                }
                None => {
                    self.write_each(handoffs.unsent(&start, run_id)).await?;
                    self.fail_relaunched_turn(&started, dead).await;
                    return Ok(());
                }
            }
        }

        if let Some(live) = &session.agy {
            live.serve_folders(&start.cwd, &start.workspace.extra_roots);
        }
        // The prompt resolves before the turn is installed, so a bad attachment cannot strand it.
        let mut text = handoffs.prompt(&start.text);
        if let Some(terminals) = &session.terminals {
            text = acp_devin::skill_text(&text, &self.engine.config.caches_dir(), &instance_id);
            terminals.set_asks(matches!(
                start.runtime_mode.as_str(),
                "approval-required" | "auto-accept-edits"
            ));
        }
        let compact =
            start.attachments.is_empty() && start.raw_text.trim().eq_ignore_ascii_case("/compact");
        if compact && !session.compacts && !session.lists_compact().await {
            // `ProviderCompactionUnsupportedError`.
            let message = "This provider does not support /compact. Start a new thread to continue with a fresh context.";
            self.write_each(handoffs.unsent(&start, run_id)).await?;
            return record_failed_start(&self.engine, &started, message).await;
        }
        self.write_each(handoffs.marked(&start, run_id, "inline"))
            .await?;
        let waking = start.provider_continuation && lock(&session.wake).ends.is_some();
        let prompt = if waking || (compact && session.compacts) {
            None
        } else {
            Some(
                self.acp_prompt(&session, &start, &model, &text)
                    .await
                    .map_err(failed)?,
            )
        };
        let native_turn_id = format!(
            "{}:turn:{}",
            session.native_id(),
            start.provider_turn_ordinal
        );
        let provider_turn_id =
            ids::provider_turn(driver, &ids::native_key(&instance_id, &native_turn_id));
        let turn_started = now_iso();
        let provider_turn = json!({
            "id": provider_turn_id,
            "providerThreadId": started.provider_thread_id,
            "nodeId": started.root_node_id,
            "runAttemptId": started.attempt["id"],
            "nativeTurnRef": {"driver": driver, "nativeId": native_turn_id, "strength": "weak"},
            "ordinal": start.provider_turn_ordinal,
            "status": "running",
            "startedAt": turn_started,
            "completedAt": null,
        });
        let mut turn_thread = started.provider_thread.clone();
        turn_thread["goal"] = Value::Null;
        if session.agy.is_none() || !turn_thread["pendingBackgroundTasks"].is_array() {
            turn_thread["pendingBackgroundTasks"] = json!([]);
        }
        if session.agy.is_some()
            && antigravity::runs_goals(&instance_id)
            && let Some(GoalCommand::Set(objective)) =
                goal_command::parse(&start.raw_text, start.attachments.len())
        {
            // ACP reports no goal state: a native /goal runs as long as the prompt that set it.
            turn_thread["goal"] = json!({"objective": objective, "status": "active"});
        }
        turn_thread["updatedAt"] = json!(turn_started);
        // What the agent sent before it took the settings belongs to no turn.
        session.client.caught_up().await;
        for (field, value) in std::mem::take(&mut *lock(&session.replayed)) {
            if let (Value::Object(known), Value::Object(value)) = (&mut turn_thread[&field], &value)
            {
                known.extend(value.clone());
            } else {
                turn_thread[field] = value;
            }
        }
        let mut idle_thread = session.idle_thread.lock().await;
        if let Some(idle) = idle_thread.take() {
            if !idle.record["contextUsage"].is_null() {
                turn_thread["contextUsage"] = idle.record["contextUsage"].clone();
            }
            for (key, value) in idle.metadata.into_iter().flatten() {
                turn_thread["nativeMetadata"][key] = value;
            }
        }
        let turn_thread = canonical_provider_thread(turn_thread);
        for field in ["contextUsage", "nativeMetadata"] {
            started.provider_thread[field] = turn_thread[field].clone();
        }
        events.push(
            started
                .tag(Event::new(
                    &start.thread_id,
                    "provider-turn.updated",
                    &turn_started,
                    provider_turn.clone(),
                ))
                .driver(Some(driver)),
        );
        events.push(
            started
                .tag(Event::new(
                    &start.thread_id,
                    "provider-thread.updated",
                    &turn_started,
                    turn_thread.clone(),
                ))
                .driver(Some(driver)),
        );
        self.engine
            .write(events, Vec::new())
            .await
            .map_err(|error| failed(error.to_string()))?;

        let app_thread = {
            let thread_id = start.thread_id.clone();
            self.engine
                .read(move |connection| {
                    Ok(crate::orchestration::mutations::load_thread(connection, &thread_id).ok())
                })
                .await
                .ok()
                .flatten()
                .unwrap_or(Value::Null)
        };
        let ctx = TurnContext {
            thread_id: start.thread_id.clone(),
            run_id: run_id.to_owned(),
            root_node_id: started.root_node_id.clone(),
            provider_thread_id: started.provider_thread_id.clone(),
            provider_turn_id: provider_turn_id.clone(),
            provider_session_id,
            instance_id,
            driver: driver.to_owned(),
            native_turn_id,
            native_thread_id: session.native_id(),
            app_thread,
            model_selection: started.run["modelSelection"].clone(),
            runtime_mode: start.runtime_mode.clone(),
            cwd: start.cwd.clone(),
            extra_roots: start.workspace.extra_roots.clone(),
            flavor: session.flavor.kind,
        };
        let (inbound_tx, inbound_rx) = mpsc::unbounded_channel();
        let (interrupt_tx, interrupt_rx) = mpsc::unbounded_channel();
        let (steer_tx, steer_rx) = mpsc::unbounded_channel();
        let (wait_tx, wait_rx) = mpsc::unbounded_channel();
        let active = Arc::new(ActiveTurn {
            provider_turn_id,
            inbound: inbound_tx,
            interrupt: interrupt_tx,
            steer: steer_tx,
            progress: tokio::sync::watch::channel(acp_kiro::Progress::default()).0,
            answered: tokio::sync::Notify::new(),
            pending: Mutex::new(HashMap::new()),
            ended: tokio::sync::watch::channel(false).0,
            waits: wait_tx,
        });
        let (mut replays, mut offered) = (0, false);
        {
            let mut wake = lock(&session.wake);
            wake.stopped = false;
            if waking {
                offered = wake.offered;
                let is_update = |kept: &&Inbound| matches!(kept, Inbound::Notification { .. });
                replays = wake.buffer.iter().filter(is_update).count();
                for message in std::mem::take(&mut wake.buffer) {
                    let _ = active.inbound.send(message);
                }
                let _ = active.inbound.send(Inbound::Notification {
                    method: acp_wake::REPLAYED.to_owned(),
                    params: Value::Null,
                });
                wake.offered = false;
            } else if !start.app_wake && !(wake.offered && !wake.buffer.is_empty()) {
                wake.buffer.clear();
                wake.reports.clear();
                wake.offered = false;
            }
        }
        *lock(&session.active) = Some(active.clone());
        drop(idle_thread);
        let turn = TurnStart {
            ctx,
            started,
            turn_thread,
            provider_turn,
            native_prompt_id: None,
            waking,
            replays,
            offered,
            compact_command: ((session.flavor.kind.is_registry() || session.agy.is_some())
                && start.attachments.is_empty())
            .then(|| start.raw_text.trim())
            .filter(|text| text.split_whitespace().next() == Some("/compact"))
            .map(str::to_owned),
        };
        session.turns.fetch_add(1, Ordering::Relaxed);
        if let Some(live) = session.agy.clone() {
            let inputs = antigravity::turn::Inputs {
                inbound: inbound_rx,
                interrupts: interrupt_rx,
                steers: steer_rx,
                waits: wait_rx,
            };
            let turn =
                antigravity::turn::run(self.clone(), session, live, active, inputs, turn, prompt);
            tokio::spawn(turn);
            return Ok(());
        }
        tokio::spawn(run_turn(
            self.clone(),
            session,
            active,
            inbound_rx,
            interrupt_rx,
            steer_rx,
            turn,
            prompt,
        ));
        Ok(())
    }

    /// `forkThread`: the agent copies the source's session up to the forked turn, and this
    /// thread's agent goes on in the copy.
    async fn fork_acp_session(
        &self,
        session: &Session,
        start: &RunStartContext,
        fork: &native_fork::NativeFork,
    ) -> Result<(), String> {
        let threads = lock(&session.payload)["capabilities"]["threads"].clone();
        if threads["canForkThread"] != true {
            return Err("ACP driver did not negotiate session/fork".into());
        }
        let meta = match acp_flavor::fork_point(
            fork,
            &session.flavor.driver,
            threads["canForkFromTurn"] == true,
        ) {
            acp_flavor::ForkPoint::Head => None,
            acp_flavor::ForkPoint::Prompt(id) => Some(json!({"kiro": {"messageId": id}})),
            acp_flavor::ForkPoint::Unreachable => {
                return Err("ACP session/fork can only fork the current session head".into());
            }
        };
        let source = fork.source_provider_thread["nativeThreadRef"]["nativeId"]
            .as_str()
            .ok_or("The source thread has no ACP session")?;
        let mut params = session.flavor.session_params(
            json!({"sessionId": source, "cwd": start.cwd}),
            session.mcp_servers.clone(),
            &session.extra_directories,
        );
        if let Some(meta) = meta {
            params["_meta"] = meta;
        }
        let forked = session
            .client
            .request("session/fork", params)
            .await
            .map_err(|error| error.to_string())?;
        let id = forked["sessionId"]
            .as_str()
            .ok_or("session/fork returned no sessionId")?;
        *lock(&session.native_id) = id.to_owned();
        session.forget_delivered();
        *session.configured.lock().await = None;
        let driver = &session.flavor.driver;
        let instance_id = start.instance_id();
        let mut forked_from = json!({"providerThreadId": fork.source_provider_thread["id"]});
        if let Some(turn) = &fork.provider_turn_id {
            forked_from["providerTurnId"] = json!(turn);
        }
        let now = now_iso();
        *session.idle_thread.lock().await = Some(IdleThread {
            record: canonical_provider_thread(json!({
                "id": format!(
                    "provider-thread:provider:{}:provider-instance:{}:native-thread:{}",
                    ids::enc(driver),
                    ids::enc(instance_id),
                    ids::enc(id)
                ),
                "driver": driver,
                "providerInstanceId": instance_id,
                "providerSessionId": lock(&session.payload)["id"],
                "appThreadId": start.thread_id,
                "ownerNodeId": null,
                "nativeThreadRef": {"driver": driver, "nativeId": id, "strength": "strong"},
                "nativeConversationHeadRef": null,
                "status": "idle",
                "firstRunOrdinal": null,
                "lastRunOrdinal": null,
                "handoffIds": [],
                "forkedFrom": forked_from,
                "pendingBackgroundTasks": [],
                "contextUsage": null,
                "nativeMetadata": {"itemIdentityVersion": 2},
                "goal": null,
                "createdAt": now,
                "updatedAt": now,
            })),
            metadata: None,
            last: None,
        });
        Ok(())
    }

    /// The replacement agent for a session whose agent exited (`restartAcpRuntime` and the
    /// session's `resume`): `None` when it could not start or reload the session.
    async fn relaunch_session(
        self: &Arc<Self>,
        start: &RunStartContext,
        instance_id: &str,
        driver: &str,
        provider_session_id: &str,
        model: &str,
        dead: &Session,
    ) -> Option<Arc<Session>> {
        if dead.can_reopen {
            let resume = session_update(dead, |payload| payload["startupPhase"] = json!("resume"));
            *lock(&dead.payload) = resume.payload.clone();
            let _ = self.engine.write(vec![resume], Vec::new()).await;
        }
        let opened = self
            .open_session(start, instance_id, driver, provider_session_id, model, true)
            .await;
        // The phase clears whether or not the agent came back.
        let cleared = session_update(dead, |payload| {
            if let Value::Object(payload) = payload {
                payload.remove("startupPhase");
            }
        });
        *lock(&dead.payload) = cleared.payload.clone();
        match opened {
            Ok((session, _)) => {
                *lock(&session.payload) = cleared.payload.clone();
                if session.can_reopen {
                    let _ = self.engine.write(vec![cleared], Vec::new()).await;
                }
                Some(session)
            }
            Err(error) => {
                // The failed turn's settlement carries the cleared phase.
                eprintln!("provider: {driver} agent failed to relaunch: {error}");
                None
            }
        }
    }

    /// `recoverLostNativeSession`: the agent died between turns and its replacement no longer has
    /// the thread's session, so this run goes on in the fresh one with the conversation retold.
    async fn recover_lost_session(
        self: &Arc<Self>,
        start: &mut RunStartContext,
        started: &mut Started,
        native_id: &str,
    ) -> Result<handoffs::Handoffs, ProviderError> {
        start.recover = true;
        start.provider_thread["nativeThreadRef"] = Value::Null;
        let handoffs = self
            .prepare_handoffs(start, native_id, false, false)
            .await?;
        let thread = &mut started.provider_thread;
        thread["nativeMetadata"] = json!({"itemIdentityVersion": 2});
        thread["nativeThreadRef"] = json!(
            {"driver": started.driver, "nativeId": native_id, "strength": "strong"});
        thread["nativeConversationHeadRef"] = Value::Null;
        thread["contextUsage"] = handoffs.context_usage.clone();
        thread["updatedAt"] = json!(now_iso());
        *thread = canonical_provider_thread(thread.take());
        started.attempt["nativeThreadId"] = json!(native_id);
        let mut events = vec![
            started
                .tag(Event::new(
                    &started.thread_id,
                    "provider-thread.updated",
                    &now_iso(),
                    started.provider_thread.clone(),
                ))
                .driver(Some(&started.driver)),
            started
                .tag(Event::new(
                    &started.thread_id,
                    "run-attempt.updated",
                    &now_iso(),
                    started.attempt.clone(),
                ))
                .driver(Some(&started.driver)),
        ];
        if let Some(item) = &handoffs.recovery_item {
            let item = Event::new(
                &started.thread_id,
                "turn-item.updated",
                &now_iso(),
                item.clone(),
            );
            events.insert(0, started.tag(item).driver(Some(&started.driver)));
        }
        self.engine
            .write(events, Vec::new())
            .await
            .map_err(|error| failed(error.to_string()))?;
        self.write_each(handoffs.marked(start, &started.run_id, "pending"))
            .await?;
        Ok(handoffs)
    }

    /// Writes each event on its own, as Node persists handoffs.
    async fn write_each(&self, events: Vec<Event>) -> Result<(), ProviderError> {
        for event in events {
            self.engine
                .write(vec![event], Vec::new())
                .await
                .map_err(|error| failed(error.to_string()))?;
        }
        Ok(())
    }

    /// `startRootRun`'s failed terminal for a turn whose agent could not be relaunched: the run
    /// fails with "The provider could not start this turn", its checkpoint is captured, and the
    /// session it no longer has an agent for is released.
    async fn fail_relaunched_turn(self: &Arc<Self>, started: &Started, dead: Arc<Session>) {
        if self.engine.stopping.load(Ordering::SeqCst) {
            return;
        }
        let mut events = failed_start_terminal(&self.engine, started).await;
        let payload = lock(&dead.payload).clone();
        let driver = str_field(&payload, "driver").map(str::to_owned);
        events.push(
            Event::new(
                &started.thread_id,
                "provider-session.updated",
                &now_iso(),
                payload,
            )
            .driver(driver.as_deref())
            .instance(Some(&started.instance_id)),
        );
        let checkpointed = checkpoint_captured(&self.engine, &started.run_id);
        if let Err(error) = self.engine.write(events, checkpoint_effects(started)).await {
            eprintln!("provider: failed to record the failed relaunch: {error}");
            return;
        }
        // The session is released once the run's checkpoint is in; the capture waits for this
        // start to let go of the thread.
        let providers = self.clone();
        tokio::spawn(async move {
            let _ = tokio::time::timeout(Duration::from_secs(10), checkpointed).await;
            providers.record_stopped(&dead).await;
        });
    }

    /// `resolvePromptParts`: the user's text (with attachment paths) wrapped in T3's instructions
    /// while the agent lacks them, native images when it takes them, and the runtime notes
    /// appended until the agent has this text of them.
    async fn configure_acp(
        &self,
        flavor: &acp_flavor::Flavor,
        configurer: acp_flavor::Configurer<'_>,
        start: &RunStartContext,
        model: &str,
    ) -> Result<(), acp_flavor::ConfigureError> {
        let instance_id = start.instance_id();
        let kiro_default = (flavor.kind == acp_flavor::FlavorKind::Kiro)
            .then(|| self.status.providers())
            .into_iter()
            .flatten()
            .find(|provider| provider["instanceId"] == instance_id)
            .and_then(|provider| {
                let default = provider["models"]
                    .as_array()?
                    .iter()
                    .find(|model| model["slug"] == "default")?;
                default["aliases"][0].as_str().map(str::to_owned)
            })
            .unwrap_or_else(|| "auto".into());
        let antigravity = self
            .status
            .antigravity(instance_id)
            .filter(|_| flavor.kind == acp_flavor::FlavorKind::Antigravity);
        let antigravity_default = match &antigravity {
            Some(instance) => instance.default_model().await,
            None => None,
        };
        let options = start.run["modelSelection"]["options"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let state = configurer.state;
        let configured = configurer
            .configure(
                flavor,
                &acp_flavor::Selection {
                    model,
                    options: &options,
                    runtime_mode: &start.runtime_mode,
                    plan_mode: start.interaction_mode == "plan",
                    may_pick_mode: start.runtime_mode == "full-access" || !start.delegated,
                    kiro_default: &kiro_default,
                    antigravity_default: antigravity_default.as_deref(),
                },
            )
            .await;
        if let Some(instance) = antigravity {
            instance.options_chosen(&lock(state).clone().config_options);
        }
        configured?;
        self.publish_configuration(flavor, instance_id, state);
        Ok(())
    }

    /// `publishLiveConfiguration`: the pickers show what a registry agent's session offers now.
    fn publish_configuration(
        &self,
        flavor: &acp_flavor::Flavor,
        instance_id: &str,
        state: &Mutex<acp_flavor::ConfigState>,
    ) {
        if !flavor.kind.is_registry() {
            return;
        }
        let state = lock(state).clone();
        let instance = instance_entry(&self.engine.config, instance_id);
        self.status.report_session(instance_id, |snapshot, caches| {
            let config = &instance["config"];
            status_acp::apply_configuration(snapshot, instance_id, config, &state, caches);
        });
    }

    fn publish_session_update(&self, session: &Session, params: &Value) {
        let update = &params["update"];
        if params["sessionId"].as_str() != Some(session.native_id().as_str()) {
            return;
        }
        let instance_id = lock(&session.payload)["providerInstanceId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        match update["sessionUpdate"].as_str() {
            Some("available_commands_update") if session.flavor.kind.is_registry() => {
                self.status.report_session(&instance_id, |snapshot, _| {
                    status_acp::apply_commands(snapshot, update);
                });
            }
            Some("config_option_update" | "current_mode_update") => {
                self.publish_configuration(&session.flavor, &instance_id, &session.config);
            }
            _ => {}
        }
    }

    async fn acp_prompt(
        &self,
        session: &Session,
        start: &RunStartContext,
        model: &str,
        user_text: &str,
    ) -> Result<AcpPrompt, String> {
        let dir = self.engine.config.attachments_dir();
        let text = &attachments::text_with_paths(user_text, &start.attachments, &dir);
        // Without image prompts the saved path in the text is how the agent reaches the image.
        let natives = if let Some(live) = &session.agy {
            antigravity::attachment_blocks(&dir, &start.attachments, &live.takes)?
        } else if session.image_prompts {
            attachments::native_images(&dir, &start.attachments)
                .map_err(|error| error.detail(false))?
                .into_iter()
                .map(|image| {
                    json!({"type": "image", "data": image.data, "mimeType": image.mime_type})
                })
                .collect()
        } else {
            Vec::new()
        };
        let mcp = self.mcp.read(&start.thread_id);
        let state = acp_flavor::instruction_state(
            &session.flavor,
            mcp.as_ref(),
            start.interaction_mode == "plan",
        );
        let settings = read_settings(&self.engine.config.settings_path());
        let feedback = settings
            .get("agentFeedback")
            .and_then(|feedback| feedback.get("mode"))
            .and_then(Value::as_str)
            .unwrap_or("off");
        let notes = acp_flavor::runtime_notes(
            &session.flavor,
            model,
            mcp.is_some(),
            feedback,
            &start.workspace_instructions(),
        );
        let app_notes = app_context::of_thread(self, &start.thread_id).await;
        let compactions = session.compactions.load(Ordering::SeqCst);
        let (previous_state, previous_notes) = lock(&session.delivered).clone();
        let slash = user_text.trim_start().starts_with('/');
        let wrapped =
            instructions::acp_prompt_with_instructions(text, &state, previous_state.as_ref());
        let send_notes = !slash && previous_notes.as_deref() != Some(notes.as_str());
        let mut blocks = Vec::new();
        let shown = match &session.agy {
            Some(_) => opencode::trim_message_text(&wrapped),
            None => wrapped.clone(),
        };
        if !shown.is_empty() {
            blocks.push(json!({"type": "text", "text": shown}));
        }
        blocks.extend(natives);
        if blocks.is_empty() {
            return Err("ACP turn requires non-empty text or attachments".into());
        }
        if send_notes {
            blocks.push(json!({"type": "text", "text": notes}));
        }
        let app_notes = {
            let mut ledger = lock(&session.app_notes);
            ledger.begin_turn();
            ledger.offer(app_notes, slash)
        };
        if let Some(offer) = &app_notes {
            blocks.splice(0..0, offer.blocks());
        }
        Ok(AcpPrompt {
            blocks,
            app_notes,
            state: (wrapped != *text).then_some(state),
            notes: send_notes.then_some(notes),
            compactions,
        })
    }

    async fn open_session(
        self: &Arc<Self>,
        start: &RunStartContext,
        instance_id: &str,
        driver: &str,
        provider_session_id: &str,
        model: &str,
        relaunch: bool,
    ) -> Result<(Arc<Session>, Value), ProviderError> {
        let _installed = self.installations.hold(instance_id).await;
        let mut flavor = self.flavor(driver, instance_id).await?;
        let credential = start
            .prepare_mcp(self, false)
            .await
            .map(|(config, _)| config);
        let context = acp_flavor::mcp_context(credential.as_ref(), &flavor);
        let cwd = PathBuf::from(&start.cwd);
        let mut env = flavor.env.clone();
        env.extend(context.process_env.iter().cloned());
        env.extend(claude_acp_env(&flavor, &env));
        // A provider thread that already has a native session resumes it.
        let resume = start.provider_thread["nativeThreadRef"]["nativeId"]
            .as_str()
            .map(str::to_owned);
        let opened = match self.status.antigravity(instance_id) {
            Some(instance) if driver == "antigravity" => {
                let opening = antigravity::live::Opening {
                    cwd: &start.cwd,
                    extra_roots: &start.workspace.extra_roots,
                    attachments: self.engine.config.attachments_dir(),
                    env,
                    context: &context,
                    resume,
                    relaunch,
                };
                antigravity::live::open(instance, &mut flavor, opening).await?
            }
            _ => {
                let reopening = if relaunch {
                    Reopening::Relaunch
                } else {
                    Reopening::Turn
                };
                let open = |env, resume| {
                    open_agent(
                        &start.cwd,
                        &start.workspace.extra_roots,
                        &flavor,
                        &context,
                        env,
                        resume,
                        reopening,
                    )
                };
                match open(env.clone(), resume).await {
                    Err(ProviderError::ResumeLost(reason)) if relaunch => {
                        eprintln!("provider: the replaced {driver} agent did not start: {reason}");
                        open(env, None).await?
                    }
                    opened => opened?,
                }
            }
        };
        let Opened {
            client,
            mut inbound,
            early,
            mut killer,
            initialize,
            setup,
            native_id,
            servers,
            extra_directories,
            env,
            agy,
        } = opened;
        // Its older protocol tells too little of its subagents to show them.
        if flavor.kind == acp_flavor::FlavorKind::Claude && initialize["protocolVersion"] != 2 {
            flavor.kind = acp_flavor::FlavorKind::Generic;
        }
        let config = client.config.clone();
        let mcp_over_acp = match (&context.endpoint, &context.authorization) {
            (Some(endpoint), Some(authorization))
                if initialize["agentCapabilities"]["mcpCapabilities"]["acp"] == true =>
            {
                Some(Arc::new(mcp_bridge::McpOverAcp::new(
                    endpoint,
                    authorization,
                    flavor.tool_exposure,
                )))
            }
            _ => None,
        };
        let mut replay = VecDeque::new();
        while let Ok(message) = inbound.try_recv() {
            replay.push_back(message);
        }
        let replayed = replayed_state(&native_id, replay.iter());
        // MCP over ACP and configuration updates are handled here; the rest goes to whichever
        // turn is running.
        let (routed_tx, routed_rx) = mpsc::unbounded_channel();
        for message in early {
            let _ = routed_tx.send(message);
        }
        {
            let client = client.clone();
            let bridge = mcp_over_acp.clone();
            tokio::spawn(async move {
                while let Some(message) = match replay.pop_front() {
                    Some(message) => Some(message),
                    None => inbound.recv().await,
                } {
                    match &message {
                        Inbound::Notification { method, params } if method == "mcp/message" => {
                            if let Some(bridge) = bridge.clone() {
                                let params = params.clone();
                                tokio::spawn(async move { bridge.notify(&params).await });
                            }
                            continue;
                        }
                        Inbound::Request { id, method, params } if method.starts_with("mcp/") => {
                            let (client, bridge) = (client.clone(), bridge.clone());
                            let (id, method, params) = (id.clone(), method.clone(), params.clone());
                            tokio::spawn(async move {
                                let answer = match &bridge {
                                    Some(bridge) => bridge.handle(&method, &params).await,
                                    None => None,
                                };
                                let _ = match answer {
                                    Some(Ok(result)) => client.respond(id, result).await,
                                    Some(Err(message)) => {
                                        client.respond_error(id, -32603, &message).await
                                    }
                                    None => {
                                        refuse_method(&client, id, &method).await;
                                        Ok(())
                                    }
                                };
                            });
                            continue;
                        }
                        _ => {}
                    }
                    if routed_tx.send(message).is_err() {
                        break;
                    }
                }
            });
        }
        self.configure_acp(
            &flavor,
            acp_flavor::Configurer {
                client: &client,
                session_id: &native_id,
                state: &config,
                cwd: &start.cwd,
            },
            start,
            model,
        )
        .await
        .map_err(|error| match error {
            acp_flavor::ConfigureError::Acp(error) => error.into(),
            acp_flavor::ConfigureError::ModelRejected => ProviderError::Known(model_refused(model)),
        })?;
        let mut capabilities = flavor.capabilities(&initialize, &setup);
        if let Some(live) = &agy {
            capabilities["turns"]["supportsNativeGoals"] = json!(live.instance.has_goals());
        }
        let now = now_iso();
        let payload = json!({
            "id": provider_session_id,
            "driver": driver,
            "providerInstanceId": instance_id,
            "status": "ready",
            "cwd": start.cwd,
            "model": model,
            "capabilities": capabilities,
            "createdAt": now,
            "updatedAt": now,
            "lastError": null,
        });
        killer.0 = None;
        let lease = credential.as_ref().map(|config| self.mcp.hold(config));
        let flavor_kind = flavor.kind;
        let ends = acp_wake::EndOfWork::of(&flavor, &initialize);
        let terminals = (flavor_kind == acp_flavor::FlavorKind::Devin).then(|| {
            Arc::new(acp_terminals::ClientTerminals::new(
                cwd.clone(),
                env.clone(),
            ))
        });
        let session = Arc::new(Session {
            client,
            native_id: Mutex::new(native_id),
            thread_id: start.thread_id.clone(),
            configured: tokio::sync::Mutex::new(Some(Configured::of(start))),
            mcp_servers: servers,
            extra_directories,
            active: Mutex::new(None),
            idle_thread: tokio::sync::Mutex::new(None),
            replayed: Mutex::new(replayed),
            payload: Mutex::new(payload.clone()),
            turns: AtomicU64::new(0),
            last_activity: Mutex::new(tokio::time::Instant::now()),
            can_reopen: can_reopen(&initialize),
            flavor,
            config,
            delivered: Mutex::new((None, None)),
            compactions: AtomicU64::new(0),
            app_notes: Mutex::default(),
            compact_command: tokio::sync::watch::channel(None).0,
            _mcp_lease: lease,
            mcp_over_acp,
            terminals,
            agy,
            can_close: !initialize["agentCapabilities"]["sessionCapabilities"]["close"].is_null(),
            wake: Mutex::new(acp_wake::Wake {
                ends,
                ..Default::default()
            }),
            carried: Mutex::default(),
            children: Mutex::default(),
            left_subagents: AtomicBool::new(false),
            held_prompts: Mutex::default(),
            work: Arc::default(),
            image_prompts: initialize["agentCapabilities"]["promptCapabilities"]["image"] == true,
            accepts_http_mcp: initialize["agentCapabilities"]["mcpCapabilities"]["http"] == true,
            skipped_mcp_notice: Mutex::new(String::new()),
            gone: AtomicBool::new(false),
            steers_with_prompt: flavor_kind == acp_flavor::FlavorKind::Fx
                && acp_flavor::fx_steers(&initialize),
            compacts: flavor_kind == acp_flavor::FlavorKind::Kiro
                && acp_kiro::compacts(&initialize),
            prompt_ids: flavor_kind == acp_flavor::FlavorKind::Kiro
                && initialize["agentCapabilities"]["sessionCapabilities"]["fork"]["_meta"]["kiro"]
                    ["messageId"]
                    == true,
        });
        let routed = Arc::downgrade(&session);
        let providers = Arc::downgrade(self);
        let routed_session_id = provider_session_id.to_owned();
        let mut inbound = routed_rx;
        tokio::spawn(async move {
            let mut frames =
                (flavor_kind == acp_flavor::FlavorKind::Kiro).then(acp_kiro::Frames::default);
            let mut copilot = (flavor_kind == acp_flavor::FlavorKind::Copilot)
                .then(acp_copilot::Routing::default);
            while let Some(message) = inbound.recv().await {
                let message = match message {
                    Inbound::CaughtUp(reached) => {
                        let _ = reached.send(());
                        continue;
                    }
                    message => message,
                };
                let Some(session) = routed.upgrade() else {
                    break;
                };
                let message = match &mut frames {
                    Some(frames) => match frames.pass(message) {
                        Some(message) => message,
                        None => continue,
                    },
                    None => message,
                };
                let root = session.native_id();
                let message = match &session.agy {
                    Some(live) => match live.route(&session.client, &root, message).await {
                        Some(message) => message,
                        None => continue,
                    },
                    None => message,
                };
                let message = match &mut copilot {
                    Some(copilot) => match copilot.route(&root, message) {
                        acp_copilot::Routed::Message(message) => message,
                        acp_copilot::Routed::Compacted => {
                            session.forget_delivered();
                            continue;
                        }
                        acp_copilot::Routed::Nothing => continue,
                    },
                    None => message,
                };
                lock(&session.wake).note(&root, &message);
                let message = match message {
                    Inbound::Response { id, .. } if lock(&session.held_prompts).remove(&id) => {
                        continue;
                    }
                    Inbound::Request { id, method, params } if method.starts_with("terminal/") => {
                        session.serve_terminal(id, method, params);
                        continue;
                    }
                    Inbound::Notification { method, mut params } if method == "session/update" => {
                        if let Some(terminals) = &session.terminals {
                            terminals.fill(&mut params);
                            acp_devin::normalize_update(&mut params);
                        }
                        session.note_update(&params);
                        if let Some(providers) = providers.upgrade() {
                            providers.publish_session_update(&session, &params);
                        }
                        Inbound::Notification { method, params }
                    }
                    message => message,
                };
                // Sent under the lock: a turn that ends reads what it was given last.
                let message = match &*lock(&session.active) {
                    Some(active) => {
                        let _ = active.inbound.send(message);
                        continue;
                    }
                    None => message,
                };
                *lock(&session.last_activity) = tokio::time::Instant::now();
                match message {
                    Inbound::Request { id, method, params }
                        if lock(&session.wake).takes_requests()
                            && matches!(
                                method.as_str(),
                                "session/request_permission" | "elicitation/create"
                            ) =>
                    {
                        let idle = session.idle_thread.lock().await;
                        let request = Inbound::Request { id, method, params };
                        if let Some(active) = lock(&session.active).clone() {
                            let _ = active.inbound.send(request);
                            continue;
                        }
                        let last = idle.as_ref().and_then(|idle| idle.last.clone());
                        if let Some(providers) = providers.upgrade() {
                            session.ask_while_idle(&providers, last, request).await;
                        }
                    }
                    Inbound::Request { id, method, .. } => match method.as_str() {
                        "session/request_permission" => {
                            let cancelled = json!({"outcome": {"outcome": "cancelled"}});
                            let _ = session.client.respond(id, cancelled).await;
                        }
                        "elicitation/create" => {
                            let _ = session
                                .client
                                .respond(id, json!({"action": "cancel"}))
                                .await;
                        }
                        _ => refuse_method(&session.client, id, &method).await,
                    },
                    message => {
                        let mut idle = session.idle_thread.lock().await;
                        // A turn may have opened while this waited.
                        if let Some(active) = lock(&session.active).clone() {
                            let _ = active.inbound.send(message);
                            continue;
                        }
                        let (Some(idle), Some(providers)) = (idle.as_mut(), providers.upgrade())
                        else {
                            continue;
                        };
                        let events = session.idle_message(&providers, idle, message);
                        if !events.is_empty()
                            && let Err(error) = providers.engine.write(events, Vec::new()).await
                        {
                            eprintln!("provider: failed to record an idle agent's update: {error}");
                        }
                    }
                }
            }
            // The agent exited on its own (`handleRuntimeTermination`): the session stays
            // recorded, marked for a new agent at the next turn, which starts a new one.
            if let Some(providers) = providers.upgrade() {
                let mut sessions = providers.sessions.lock().await;
                let exited = sessions
                    .get(&routed_session_id)
                    .filter(|live| Weak::ptr_eq(&Arc::downgrade(live), &routed))
                    .cloned();
                if let Some(session) = exited {
                    sessions.remove(&routed_session_id);
                    drop(sessions);
                    providers
                        .gone
                        .lock()
                        .await
                        .insert(routed_session_id.clone(), session.clone());
                    if let Some(bridge) = &session.mcp_over_acp {
                        bridge.dispose().await;
                    }
                    if let Some(live) = &session.agy {
                        live.note_exit();
                    }
                    // An Antigravity turn writes the exit itself, once it has ended.
                    let by_turn = session.agy.is_some() && lock(&session.active).is_some();
                    if !by_turn && !session.gone.swap(true, Ordering::SeqCst) {
                        let mut events = vec![launch_phase(&session)];
                        let root = session.native_id();
                        events.extend(lock(&session.children).fail(None, &root));
                        if let Some(live) = &session.agy {
                            events.extend(live.end_work("failed"));
                            let mut idle = session.idle_thread.lock().await;
                            events.extend(idle.as_mut().and_then(antigravity::live::forget_tasks));
                            *lock(&session.wake) = acp_wake::Wake {
                                ends: Some(acp_wake::EndOfWork::Settled),
                                ..Default::default()
                            };
                        }
                        if let Err(error) = providers.engine.write(events, Vec::new()).await {
                            eprintln!("provider: failed to record the agent's exit: {error}");
                        }
                    }
                }
            }
        });
        self.sessions
            .lock()
            .await
            .insert(provider_session_id.to_owned(), session.clone());
        Ok((session, payload))
    }

    /// The `runtime-request.respond` effect: deliver the answer the user recorded.
    pub async fn respond(
        &self,
        provider_session_id: &str,
        request_id: &str,
        decision: Option<&str>,
        feedback: Option<&str>,
        answers: Option<&Map<String, Value>>,
    ) -> Result<(), ProviderError> {
        if self
            .codex
            .respond(
                &self.mcp.approvals,
                provider_session_id,
                request_id,
                decision,
                answers,
            )
            .await?
            || self
                .claude
                .respond(
                    self,
                    provider_session_id,
                    request_id,
                    decision,
                    feedback,
                    answers,
                )
                .await?
            || self
                .pi
                .respond(provider_session_id, request_id, decision, answers)
                .await?
            || self
                .muse
                .respond(provider_session_id, request_id, decision, answers)
                .await?
            || self
                .opencode
                .respond(provider_session_id, request_id, decision, answers)
                .await?
        {
            return Ok(());
        }
        let session = self
            .sessions
            .lock()
            .await
            .get(provider_session_id)
            .cloned()
            .ok_or_else(|| {
                failed(format!(
                    "Provider session {provider_session_id} is not live."
                ))
            })?;
        let active = lock(&session.active)
            .clone()
            .ok_or_else(|| failed("No turn is waiting for this answer."))?;
        let pending = lock(&active.pending)
            .remove(request_id)
            .ok_or_else(|| failed(format!("Runtime request {request_id} is not pending.")))?;
        if let (
            Some(terminals),
            acp_adapter::PendingKind::Approval { execute: true, .. },
            Some(answer @ ("accept" | "acceptForSession")),
        ) = (&session.terminals, &pending.kind, decision)
        {
            terminals.grant(&active.provider_turn_id, answer == "acceptForSession");
        }
        let result = acp_adapter::answer_result(&pending, decision, answers);
        session
            .client
            .respond(pending.transport_id.clone(), result)
            .await?;
        active.answered.notify_one();
        Ok(())
    }

    /// The `provider-turn.interrupt` effect.
    pub async fn interrupt(
        &self,
        provider_session_id: &str,
        provider_thread_id: &str,
        provider_turn_id: &str,
    ) -> Result<(), ProviderError> {
        if self
            .codex
            .interrupt(
                &self.engine,
                provider_session_id,
                provider_thread_id,
                provider_turn_id,
            )
            .await
            || self
                .claude
                .interrupt(&self.engine, provider_session_id, provider_turn_id)
                .await
            || self
                .pi
                .interrupt(provider_session_id, provider_turn_id)
                .await
            || self
                .muse
                .interrupt(provider_session_id, provider_turn_id)
                .await
            || self
                .cursor
                .interrupt(provider_session_id, provider_turn_id)
                .await
        {
            return Ok(());
        }
        if let Some(result) = self
            .opencode
            .interrupt(provider_session_id, provider_turn_id)
            .await
        {
            return result;
        }
        let Some(session) = self.sessions.lock().await.get(provider_session_id).cloned() else {
            return Ok(());
        };
        let active = lock(&session.active).clone();
        if let Some(active) = active {
            if active.provider_turn_id != provider_turn_id {
                return Ok(());
            }
            let (answer, answered) = tokio::sync::oneshot::channel();
            let _ = active.interrupt.send(answer);
            let limit = if session.confirms_cancel() {
                CANCEL_TIMEOUT + KILL_GRACE
            } else {
                STOP_CONFIRM_TIMEOUT
            };
            return match tokio::time::timeout(limit, answered).await {
                Ok(Ok(stopped)) => stopped,
                Ok(Err(_)) => Ok(()),
                Err(_) => Err(session.unresponsive()),
            };
        }
        let follows_state = lock(&session.wake).ends == Some(acp_wake::EndOfWork::State);
        if follows_state {
            session.confirm_close().await?;
        }
        if let Some(live) = &session.agy {
            if !session.works_on() {
                return Ok(());
            }
            self.retire(provider_session_id, &session).await;
            session.end().await;
            let mut events = vec![launch_phase(&session)];
            events.extend(live.end_work("interrupted"));
            *lock(&session.wake) = acp_wake::Wake {
                ends: Some(acp_wake::EndOfWork::Settled),
                stopped: true,
                ..Default::default()
            };
            lock(&session.held_prompts).clear();
            return self
                .engine
                .write(events, Vec::new())
                .await
                .map(drop)
                .map_err(|error| failed(error.to_string()));
        }
        // Work that outlived its turn runs in the agent, so Stop retires it; the next turn
        // launches a new one.
        self.retire(provider_session_id, &session).await;
        if follows_state {
            session.end().await;
        } else {
            session.close().await;
        }
        Ok(())
    }

    /// `requireRuntimeRestart`: the next turn launches a new agent. Answers whether that is news.
    async fn retire(&self, provider_session_id: &str, session: &Arc<Session>) -> bool {
        self.sessions.lock().await.remove(provider_session_id);
        self.gone
            .lock()
            .await
            .insert(provider_session_id.to_owned(), session.clone());
        !session.gone.swap(true, Ordering::SeqCst)
    }

    /// The Stop button's interrupt: waits for the turn to end, and fails as unresponsive when the
    /// agent goes on.
    pub async fn stop_turn(
        &self,
        provider_session_id: &str,
        provider_thread_id: &str,
        provider_turn_id: &str,
    ) -> Result<(), ProviderError> {
        let deadline = tokio::time::Instant::now() + STOP_CONFIRM_TIMEOUT;
        self.cursor.stop_shells(provider_session_id).await;
        self.interrupt(provider_session_id, provider_thread_id, provider_turn_id)
            .await?;
        if !self
            .live_session_ids()
            .await
            .iter()
            .any(|id| id == provider_session_id)
        {
            return Ok(());
        }
        let deadline = deadline.max(tokio::time::Instant::now() + INTERRUPT_CONFIRMATION_TIMEOUT);
        self.await_turn_settled(provider_turn_id, None, deadline)
            .await
            .map_err(ProviderError::Unresponsive)
    }

    /// A run's start gave up (`settleStartFailure`): a session whose thread never loaded is
    /// released, as `ProviderSessionManager` releases it with the failed run.
    pub async fn release_failed_start(&self, thread_id: &str) {
        if let Some(event) = self.cursor.release_thread(thread_id).await
            && let Err(error) = self.engine.write(vec![event], Vec::new()).await
        {
            eprintln!("provider: failed to record the released session: {error}");
        }
    }

    /// The `provider-turn.steer` effect: steers the running turn in place.
    pub async fn steer(
        &self,
        provider_session_id: &str,
        provider_turn_id: &str,
        message: &SteerMessage,
    ) -> Result<(), String> {
        if let Some(result) = self
            .codex
            .steer(self, provider_session_id, provider_turn_id, message)
            .await
        {
            return result;
        }
        if let Some(result) = self
            .opencode
            .steer(provider_session_id, provider_turn_id, message)
            .await
        {
            return result;
        }
        if let Some(result) = self
            .claude
            .steer(self, provider_session_id, provider_turn_id, message)
            .await
        {
            return result;
        }
        let attachments_dir = self.engine.config.attachments_dir();
        let acp = self.sessions.lock().await.get(provider_session_id).cloned();
        if let Some(session) = acp {
            return self
                .steer_acp(&session, provider_turn_id, message, &attachments_dir)
                .await;
        }
        if let Some(result) = self
            .pi
            .steer(
                provider_session_id,
                provider_turn_id,
                message,
                &attachments_dir,
            )
            .await
        {
            return result;
        }
        if let Some(result) = self
            .muse
            .steer(
                provider_session_id,
                provider_turn_id,
                message,
                &attachments_dir,
            )
            .await
        {
            return result;
        }
        // The live run already has the runtime instructions from startTurn.
        let text = attachments::text_with_paths(
            &message.text,
            &message.attachments,
            &self.engine.config.attachments_dir(),
        );
        match self
            .cursor
            .steer(provider_session_id, provider_turn_id, text)
            .await
        {
            Some(result) => result,
            None => Err(format!(
                "Provider session {provider_session_id} cannot steer turn {provider_turn_id} in place."
            )),
        }
    }

    /// The ACP adapter's `steerTurn`.
    async fn steer_acp(
        &self,
        session: &Session,
        provider_turn_id: &str,
        message: &SteerMessage,
        attachments_dir: &std::path::Path,
    ) -> Result<(), String> {
        let inactive =
            || format!("Provider turn {provider_turn_id} is not active and cannot be steered.");
        let active = lock(&session.active)
            .clone()
            .filter(|active| active.provider_turn_id == provider_turn_id)
            .ok_or_else(inactive)?;
        let text =
            attachments::text_with_paths(&message.text, &message.attachments, attachments_dir);
        let notes = app_context::of_thread(self, &session.thread_id).await;
        let is_command = message.text.trim_start().starts_with('/');
        if session.flavor.kind == acp_flavor::FlavorKind::Kiro && message.attachments.is_empty() {
            let offer = lock(&session.app_notes).offer(notes, is_command);
            let text = match &offer {
                Some(offer) => offer.before_text(&text),
                None => text,
            };
            let read = acp_kiro::steer(
                &session.client,
                &session.native_id(),
                &text,
                active.progress.subscribe(),
                provider_turn_id,
            )
            .await;
            // A steer still unread may yet be dropped, so its notes go out again.
            let is_held = matches!(read, Ok(true)) && !active.progress.borrow().stopped;
            session.settle_app_notes(offer, is_held);
            return read.map(|_| ());
        }
        if !session.steers_with_prompt && !session.agy.as_ref().is_some_and(|live| live.steers) {
            return Err(format!(
                "Provider session cannot steer turn {provider_turn_id} in place."
            ));
        }
        let mut blocks = vec![json!({"type": "text", "text": text})];
        if let Some(live) = &session.agy {
            blocks.extend(antigravity::attachment_blocks(
                attachments_dir,
                &message.attachments,
                &live.takes,
            )?);
        } else if session.image_prompts {
            let images = attachments::native_images(attachments_dir, &message.attachments)
                .map_err(|error| error.detail(false))?;
            blocks.extend(images.into_iter().map(
                |image| json!({"type": "image", "data": image.data, "mimeType": image.mime_type}),
            ));
        }
        let app_notes = lock(&session.app_notes).offer(notes, is_command);
        if let Some(offer) = &app_notes {
            blocks.splice(0..0, offer.blocks());
        }
        let (sent, taken) = tokio::sync::oneshot::channel();
        let _ = active.steer.send(PromptSteer {
            message_id: message.message_id.clone(),
            blocks,
            app_notes,
            sent,
        });
        match taken.await {
            Ok(true) => Ok(()),
            _ => Err(inactive()),
        }
    }

    /// Live sessions (the ones `providerSessions.get` finds).
    pub async fn live_session_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.sessions.lock().await.keys().cloned().collect();
        ids.extend(self.codex.live_ids().await);
        ids.extend(self.claude.live_ids().await);
        ids.extend(self.cursor.live_ids().await);
        ids.extend(self.opencode.live_ids().await);
        ids.extend(self.pi.live_ids().await);
        ids.extend(self.muse.live_ids().await);
        ids
    }

    /// The sessions a command on this thread is decided against.
    pub async fn live_sessions(&self, thread_id: &str) -> LiveSessions {
        LiveSessions {
            ids: self.live_session_ids().await,
            busy: self.busy_session_ids(thread_id).await,
        }
    }

    /// Sessions that run background work for this thread, which a release would end
    /// (`sessionHasBackgroundWork`). An ACP session has some while its prompt is on the wire.
    pub async fn busy_session_ids(&self, thread_id: &str) -> Vec<String> {
        let mut busy: Vec<String> = self
            .sessions
            .lock()
            .await
            .iter()
            .filter(|(_, session)| lock(&session.active).is_some() || session.works_on())
            .map(|(id, _)| id.clone())
            .collect();
        busy.extend(self.claude.busy_ids(thread_id).await);
        busy.extend(self.opencode.busy_ids(thread_id).await);
        busy.extend(self.cursor.busy_ids().await);
        busy.extend(self.muse.busy_ids().await);
        busy.extend(self.pi.busy_ids().await);
        busy.extend(self.codex.busy_ids(&self.engine, thread_id).await);
        busy
    }

    /// `hasPendingBackgroundWork` of a session that serves one thread.
    pub async fn runs_background_work(&self, provider_session_id: &str) -> bool {
        self.claude.has_background_work(provider_session_id).await
            || self
                .sessions
                .lock()
                .await
                .get(provider_session_id)
                .is_some_and(|session| lock(&session.active).is_some() || session.works_on())
            || self.runs_other_work(provider_session_id).await
    }

    async fn runs_other_work(&self, provider_session_id: &str) -> bool {
        let id = provider_session_id.to_owned();
        self.cursor.busy_ids().await.contains(&id)
            || self.muse.busy_ids().await.contains(&id)
            || self.pi.busy_ids().await.contains(&id)
    }

    /// `providerTurnControl.interruptAndAwaitTerminal`: cancels the turn and returns once its
    /// terminal events are written.
    pub async fn interrupt_and_await(
        &self,
        provider_session_id: &str,
        provider_thread_id: &str,
        provider_turn_id: &str,
        attempt_id: &str,
    ) -> Result<(), String> {
        let session = self.sessions.lock().await.get(provider_session_id).cloned();
        let Some(session) = session else {
            if !self
                .live_session_ids()
                .await
                .iter()
                .any(|id| id == provider_session_id)
            {
                return Ok(());
            }
            self.interrupt(provider_session_id, provider_thread_id, provider_turn_id)
                .await
                .map_err(|error| error.to_string())?;
            let deadline = tokio::time::Instant::now() + INTERRUPT_CONFIRMATION_TIMEOUT;
            return self
                .await_turn_settled(provider_turn_id, Some(attempt_id), deadline)
                .await;
        };
        let Some(active) = lock(&session.active).clone() else {
            return Ok(());
        };
        if active.provider_turn_id != provider_turn_id {
            return Ok(());
        }
        let mut ended = active.ended.subscribe();
        let _ = active.interrupt.send(tokio::sync::oneshot::channel().0);
        let _ = ended.wait_for(|ended| *ended).await;
        Ok(())
    }

    /// `awaitSettled`: neither the provider turn nor its attempt runs any more.
    async fn await_turn_settled(
        &self,
        provider_turn_id: &str,
        attempt_id: Option<&str>,
        deadline: tokio::time::Instant,
    ) -> Result<(), String> {
        loop {
            let turn_id = provider_turn_id.to_owned();
            let attempt = attempt_id.unwrap_or_default().to_owned();
            let settled = self
                .engine
                .read(move |connection| {
                    let running = |table, key, id: &str| {
                        read_payload(connection, table, key, id).map(|row| {
                            row.is_some_and(|row| str_field(&row, "status") == Some("running"))
                        })
                    };
                    Ok(!running(
                        "orchestration_v2_projection_provider_turns",
                        "provider_turn_id",
                        &turn_id,
                    )? && !running(
                        "orchestration_v2_projection_run_attempts",
                        "attempt_id",
                        &attempt,
                    )?)
                })
                .await
                .map_err(|error| error.to_string())?;
            if settled {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!(
                    "Provider turn {provider_turn_id} did not terminalize before restart."
                ));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Force stop's `agentScope.kill`: the agent processes serving only `thread_id` among
    /// `provider_session_ids` are killed at once. Pi and Muse notice their process's end before
    /// the run settles; the others are released afterwards ([`Self::release`]). Codex's shared
    /// app-server is never killed for one thread. Whether any process was killed.
    pub async fn kill_thread(&self, thread_id: &str, provider_session_ids: &[String]) -> bool {
        let pi = self.pi.expect_kill(provider_session_ids).await;
        self.muse.expect_kill(provider_session_ids, true).await;
        // Without a scope of its own the agent only ends with the session's release.
        let killed = agent_scope::kill(thread_id).await;
        for session in pi {
            session.after_kill(killed).await;
        }
        if !killed {
            self.muse.expect_kill(provider_session_ids, false).await;
            return false;
        }
        for id in provider_session_ids {
            self.muse.detach(id).await;
        }
        true
    }

    /// `providerSessions.isLive`.
    /// `ThreadManagementService.awaitBackgroundTasks`: marks which of the thread's background
    /// tasks its agent waits on. `Ok` carries `{matched, unmatched}`; `Err` the failure reason
    /// (`ThreadManagementBackgroundWaitError`) and, for an unmatched wait, whether an id was listed.
    pub async fn await_background_tasks(
        &self,
        thread_id: &str,
        task_ids: &[String],
        awaited: bool,
        needs_user_action: bool,
    ) -> Result<Value, (&'static str, Option<&'static str>)> {
        let id = thread_id.to_owned();
        let session = self
            .engine
            .read(move |connection| -> rusqlite::Result<Option<String>> {
                let Some(thread) = read_payload(
                    connection,
                    "orchestration_v2_projection_threads",
                    "thread_id",
                    &id,
                )?
                else {
                    return Ok(None);
                };
                let Some(active) = str_field(&thread, "activeProviderThreadId") else {
                    return Ok(None);
                };
                let provider_thread = read_payload(
                    connection,
                    "orchestration_v2_projection_provider_threads",
                    "provider_thread_id",
                    active,
                )?;
                Ok(provider_thread
                    .filter(|candidate| {
                        thread["deletedAt"].is_null()
                            && str_field(candidate, "appThreadId") == Some(id.as_str())
                    })
                    .and_then(|candidate| {
                        str_field(&candidate, "providerSessionId").map(str::to_owned)
                    }))
            })
            .await
            .map_err(|_| ("unavailable", None))?
            .ok_or(("unavailable", None))?;
        let needs_user_action = awaited && needs_user_action;
        let answer = match self
            .claude
            .await_background_tasks(&session, task_ids.to_vec(), awaited, needs_user_action)
            .await
        {
            Some(answer) => answer,
            None if let Some(matched) = self
                .opencode
                .await_background_tasks(&session, thread_id, task_ids, awaited, needs_user_action)
                .await =>
            {
                let (tx, answer) = tokio::sync::oneshot::channel();
                let _ = tx.send((matched, None));
                answer
            }
            None if let Some(matched) = self
                .cursor
                .await_background_tasks(self, &session, task_ids, awaited, needs_user_action)
                .await =>
            {
                let (tx, answer) = tokio::sync::oneshot::channel();
                let _ = tx.send((matched, None));
                answer
            }
            None if let Some(matched) = self.antigravity_wait(&session, awaited).await => {
                let (tx, answer) = tokio::sync::oneshot::channel();
                let matched = if matched {
                    task_ids.to_vec()
                } else {
                    Vec::new()
                };
                let _ = tx.send((matched, None));
                answer
            }
            // Other live sessions have no wait this port can mark.
            None if self.is_live(&session).await => return Err(("unsupported", None)),
            None => return Err(("unavailable", None)),
        };
        let (matched, unmatched_kind) = tokio::time::timeout(Duration::from_secs(15), answer)
            .await
            .map_err(|_| ("failed", None))?
            .map_err(|_| ("failed", None))?;
        if awaited && matched.is_empty() {
            return Err(("unmatched", unmatched_kind));
        }
        let unmatched: Vec<&String> = task_ids.iter().filter(|id| !matched.contains(id)).collect();
        Ok(json!({"matched": matched, "unmatched": unmatched}))
    }

    /// Whether an Antigravity turn runs a command such a wait can mean; `None` for others.
    async fn antigravity_wait(&self, provider_session_id: &str, awaited: bool) -> Option<bool> {
        let session = self
            .sessions
            .lock()
            .await
            .get(provider_session_id)
            .cloned()?;
        session.agy.as_ref()?;
        let Some(active) = lock(&session.active).clone() else {
            return Some(false);
        };
        let (matched, answer) = tokio::sync::oneshot::channel();
        let _ = active.waits.send(BackgroundWait { awaited, matched });
        Some(answer.await.unwrap_or(false))
    }

    /// `ProviderTurnControlService.applyThreadTitle`: best effort, for the thread's active provider
    /// thread's live session.
    pub async fn apply_thread_title(&self, thread_id: &str, title: &str) {
        let id = thread_id.to_owned();
        let target = self
            .engine
            .read(
                move |connection| -> rusqlite::Result<Option<(String, String)>> {
                    let Some(thread) = read_payload(
                        connection,
                        "orchestration_v2_projection_threads",
                        "thread_id",
                        &id,
                    )?
                    else {
                        return Ok(None);
                    };
                    let Some(active) = str_field(&thread, "activeProviderThreadId") else {
                        return Ok(None);
                    };
                    let provider_thread = read_payload(
                        connection,
                        "orchestration_v2_projection_provider_threads",
                        "provider_thread_id",
                        active,
                    )?;
                    Ok(provider_thread.and_then(|candidate| {
                        Some((
                            str_field(&candidate, "providerSessionId")?.to_owned(),
                            str_field(&candidate["nativeThreadRef"], "nativeId")?.to_owned(),
                        ))
                    }))
                },
            )
            .await
            .ok()
            .flatten();
        if let Some((session, native)) = target {
            if let Some(codex) = self.codex.find(&session).await {
                codex.apply_thread_name(&native, title).await;
            }
            self.claude
                .apply_thread_title(&session, &native, title)
                .await;
        }
    }

    /// `applyModelSelection`: the running turn takes what its agent can change at once. A turn
    /// that ended meanwhile leaves the selection to the next one.
    pub async fn apply_model_selection(
        &self,
        thread_id: &str,
        provider_thread_id: &str,
        provider_session_id: &str,
        selection: &Value,
    ) {
        let id = thread_id.to_owned();
        let running = self
            .engine
            .read(move |connection| {
                crate::orchestration::mutations::switchable_turn(connection, &id)
            })
            .await
            .ok()
            .flatten();
        if running.is_none_or(|(thread, session)| {
            thread != provider_thread_id || session != provider_session_id
        }) {
            return;
        }
        if let Some(codex) = self.codex.find(provider_session_id).await {
            codex.apply_service_tier(thread_id, selection).await;
        }
        self.claude
            .apply_live_selection(provider_session_id, selection)
            .await;
    }

    pub async fn is_live(&self, provider_session_id: &str) -> bool {
        let live = self.live_session_ids().await;
        live.iter().any(|id| id == provider_session_id)
    }

    /// `stopTask`: `None` when no live Claude session has this id.
    pub async fn stop_workflow(
        &self,
        provider_session_id: &str,
        task_id: &str,
    ) -> Option<Result<(), ProviderError>> {
        self.claude
            .stop_workflow(provider_session_id, task_id)
            .await
    }

    /// Stops a session that ran no turn since `generation`.
    async fn stop_idle(&self, session: &Arc<Session>, generation: u64) {
        let mut pin = idle::Pin::default();
        loop {
            let last_activity = *lock(&session.last_activity);
            tokio::time::sleep_until(last_activity + session.idle_timeout()).await;
            if session.turns.load(Ordering::Relaxed) != generation
                || lock(&session.active).is_some()
            {
                return;
            }
            let last_activity = *lock(&session.last_activity);
            if last_activity.elapsed() < session.idle_timeout() {
                continue;
            }
            // Closing the session would kill a dev server it started, and Antigravity's work.
            let is_working = session.works_on();
            let ends_with_session = (is_working && session.agy.is_some())
                || has_agent_server_for_threads(vec![session.thread_id.clone()]).await;
            if !(is_working || ends_with_session) || !pin.holds(last_activity, ends_with_session) {
                break;
            }
            tokio::time::sleep(session.idle_timeout()).await;
        }
        if session.turns.load(Ordering::Relaxed) != generation || lock(&session.active).is_some() {
            return;
        }
        let payload = lock(&session.payload).clone();
        let Some(id) = str_field(&payload, "id").map(str::to_owned) else {
            return;
        };
        let mut sessions = self.sessions.lock().await;
        if !sessions
            .get(&id)
            .is_some_and(|live| Arc::ptr_eq(live, session))
        {
            drop(sessions);
            // A session whose agent exited is still released when it idles out.
            let mut gone = self.gone.lock().await;
            if gone.get(&id).is_some_and(|dead| Arc::ptr_eq(dead, session)) {
                gone.remove(&id);
                drop(gone);
                self.record_stopped(session).await;
            }
            return;
        }
        sessions.remove(&id);
        drop(sessions);
        session.close().await;
        self.record_stopped(session).await;
    }

    /// The session record marked stopped.
    async fn record_stopped(&self, session: &Session) {
        if let Some(bridge) = &session.mcp_over_acp {
            bridge.dispose().await;
        }
        let event = session_update(session, |payload| payload["status"] = json!("stopped"));
        if let Err(error) = self.engine.write(vec![event], Vec::new()).await {
            eprintln!("provider: failed to record the idle stop: {error}");
        }
    }

    /// A session that serves other threads stays open, so what the detached thread still runs in
    /// it is interrupted first.
    async fn end_shared_turns(&self, thread_id: &str, provider_session_id: &str) {
        if !self
            .codex
            .live_ids()
            .await
            .contains(&provider_session_id.to_owned())
            && !self
                .opencode
                .live_ids()
                .await
                .contains(&provider_session_id.to_owned())
        {
            return;
        }
        // A start returns before Codex names its turn; Node's detach waits for that start.
        let deadline = tokio::time::Instant::now() + SHARED_START_TIMEOUT;
        while tokio::time::Instant::now() < deadline {
            let id = thread_id.to_owned();
            let starting = self
                .engine
                .read(move |connection| {
                    connection.query_row(
                        "SELECT EXISTS (
                           SELECT 1 FROM orchestration_v2_projection_runs run
                           WHERE run.thread_id = ?1 AND run.status = 'running' AND NOT EXISTS (
                             SELECT 1 FROM orchestration_v2_projection_provider_turns turn
                             WHERE turn.run_attempt_id = json_extract(run.payload_json, '$.activeAttemptId')))",
                        [&id],
                        |row| row.get::<_, bool>(0),
                    )
                })
                .await
                .unwrap_or(false);
            if !starting {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let keys = (thread_id.to_owned(), provider_session_id.to_owned());
        let turns = self
            .engine
            .read(move |connection| {
                connection
                    .prepare(
                        "SELECT turn.provider_thread_id, turn.provider_turn_id
                         FROM orchestration_v2_projection_provider_turns turn
                         JOIN orchestration_v2_projection_provider_threads thread
                           ON thread.provider_thread_id = turn.provider_thread_id
                         WHERE turn.thread_id = ?1 AND turn.status = 'running'
                           AND json_extract(thread.payload_json, '$.providerSessionId') = ?2",
                    )?
                    .query_map([&keys.0, &keys.1], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .await
            .unwrap_or_default();
        for (provider_thread_id, turn_id) in turns {
            if let Err(error) = self
                .stop_turn(provider_session_id, &provider_thread_id, &turn_id)
                .await
            {
                eprintln!("provider: a detached thread's turn was not interrupted: {error}");
            }
        }
    }

    /// The `provider-session.detach` effect. A Claude or ACP session serves one thread, so
    /// detaching releases its process; a thread detached from Codex's shared app-server is
    /// unloaded from it. Nothing is recorded for the detached thread. Archiving or deleting the
    /// thread also revokes its MCP credential (`revokeMcpCredential`).
    pub async fn detach(&self, thread_id: &str, provider_session_id: &str, revoke_mcp: bool) {
        self.end_shared_turns(thread_id, provider_session_id).await;
        let released_at = now_iso();
        let threads = vec![thread_id.to_owned()];
        let released = released_work(&self.engine, threads, provider_session_id, false).await;
        if !self
            .codex
            .detach(&self.engine, provider_session_id, thread_id, revoke_mcp)
            .await
            && !self.claude.detach(provider_session_id).await
            && !self.pi.detach(provider_session_id).await
            && !self.muse.detach(provider_session_id).await
            && !self.cursor.detach(provider_session_id).await
            && !self.opencode.detach(provider_session_id, thread_id).await
        {
            let session = self.sessions.lock().await.remove(provider_session_id);
            let dead = self.gone.lock().await.remove(provider_session_id);
            if let Some(dead) = dead {
                self.record_stopped(&dead).await;
            }
            if let Some(session) = session {
                session.close().await;
            }
        }
        end_released(&self.engine, released, released_at).await;
        if revoke_mcp {
            self.mcp.clear(thread_id, None);
        }
    }

    /// Whether a force stop has this session to release: it is open, or its agent exited without
    /// the session being released.
    pub async fn holds_session(&self, provider_session_id: &str) -> bool {
        self.is_live(provider_session_id).await
            || self.gone.lock().await.contains_key(provider_session_id)
    }

    /// Whether the dead agent's own end settles its turn (`Pi`, `Muse`): the others are
    /// released before they tell it.
    pub async fn reports_kill(&self, provider_session_id: &str) -> bool {
        let id = provider_session_id.to_owned();
        self.pi.live_ids().await.contains(&id) || self.muse.live_ids().await.contains(&id)
    }

    /// `releaseUnlessBusy` for a force stop (`manual_shutdown`): the session goes away whole, with
    /// its process, and is recorded stopped on every thread it served.
    pub async fn release(&self, provider_session_id: &str) {
        let id = provider_session_id;
        let session = self.sessions.lock().await.remove(id);
        let dead = self.gone.lock().await.remove(id);
        let is_acp = session.is_some() || dead.is_some();
        for session in session.into_iter().chain(dead) {
            let released_at = now_iso();
            let threads = vec![session.thread_id.clone()];
            let released = released_work(&self.engine, threads, id, false).await;
            session.close().await;
            self.record_stopped(&session).await;
            end_released(&self.engine, released, released_at).await;
        }
        if is_acp {
            return;
        }
        if self.codex.release(id).await
            || self.claude.detach(id).await
            || self.pi.detach(id).await
            || self.muse.detach(id).await
            || self.cursor.detach(id).await
            || self.opencode.release(id).await
        {
            self.record_released(vec![id.to_owned()]).await;
        }
    }

    /// Codex must close a thread before another account's app-server resumes it; other providers
    /// let go when their process ends.
    pub async fn release_for_handoff(
        &self,
        provider_session_id: &str,
        provider_thread: &Value,
        thread_id: &str,
    ) -> Result<(), String> {
        self.codex
            .release_for_handoff(
                &self.engine,
                provider_session_id,
                provider_thread,
                thread_id,
            )
            .await
    }

    /// A person stops the command an agent runs under this name (`watchAgentCommandStops`).
    pub async fn note_command_stop(&self, command: &str) {
        self.codex.note_command_stop(command).await;
    }

    /// The signal never reached that command.
    pub async fn abandon_command_stop(&self, command: &str) {
        self.codex.abandon_command_stop(command).await;
    }

    /// `releaseUnlessBusy` for a sign-in that must reopen the session (`manual_shutdown`): its
    /// process stops, the stop is recorded and the credential it held is revoked, so the next
    /// message reopens it with the new routes.
    pub async fn release_for_reopen(&self, thread_id: &str, provider_session_id: &str) {
        let session = self.sessions.lock().await.remove(provider_session_id);
        let Some(session) = session else {
            self.detach(thread_id, provider_session_id, false).await;
            return;
        };
        session.close().await;
        self.record_stopped(&session).await;
        self.mcp.clear(thread_id, None);
    }

    /// `providerSessionManager.closeInstance`: every ACP session of the instance stops (manual
    /// shutdown) before its agent's configuration or sign-in changes.
    pub(crate) async fn close_instance_sessions(&self, instance_id: &str) {
        let belongs = |session: &Arc<Session>| {
            lock(&session.payload)["providerInstanceId"].as_str() == Some(instance_id)
        };
        let live: Vec<Arc<Session>> = {
            let mut sessions = self.sessions.lock().await;
            let ids: Vec<String> = sessions
                .iter()
                .filter(|(_, session)| belongs(session))
                .map(|(id, _)| id.clone())
                .collect();
            ids.iter().filter_map(|id| sessions.remove(id)).collect()
        };
        let dead: Vec<Arc<Session>> = {
            let mut gone = self.gone.lock().await;
            let ids: Vec<String> = gone
                .iter()
                .filter(|(_, session)| belongs(session))
                .map(|(id, _)| id.clone())
                .collect();
            ids.iter().filter_map(|id| gone.remove(id)).collect()
        };
        for session in live {
            session.close().await;
            self.record_stopped(&session).await;
        }
        for session in dead {
            self.record_stopped(&session).await;
        }
        let mut released = self.codex.release_instance(instance_id).await;
        released.extend(self.claude.release_instance(instance_id).await);
        released.extend(self.pi.release_instance(instance_id).await);
        released.extend(self.muse.release_instance(instance_id).await);
        released.extend(self.cursor.release_instance(instance_id).await);
        released.extend(self.opencode.release_instance(instance_id).await);
        self.record_released(released).await;
    }

    /// The release records of sessions that are gone already.
    async fn record_released(&self, released: Vec<String>) {
        if released.is_empty() {
            return;
        }
        let events = match self
            .engine
            .read(move |connection| {
                crate::orchestration::worker::manual_release_events(connection, &released)
            })
            .await
        {
            Ok(events) => events,
            Err(error) => {
                eprintln!("provider: failed to read the released sessions: {error}");
                return;
            }
        };
        // One commit per thread: each is published to that thread's subscribers.
        let mut batch: Vec<Event> = Vec::new();
        for event in events {
            if batch
                .last()
                .is_some_and(|last| last.thread_id != event.thread_id)
                && let Err(error) = self
                    .engine
                    .write(std::mem::take(&mut batch), Vec::new())
                    .await
            {
                eprintln!("provider: failed to record the released sessions: {error}");
            }
            batch.push(event);
        }
        if let Err(error) = self.engine.write(batch, Vec::new()).await {
            eprintln!("provider: failed to record the released sessions: {error}");
        }
    }

    /// Stops every agent process (server shutdown).
    pub async fn shutdown(&self) {
        // The stopped sessions are recorded by `Orchestrator::shutdown` (`shutdown_session_events`).
        self.closing.store(true, Ordering::SeqCst);
        self.compactions.shutdown(self).await;
        let sessions: Vec<Arc<Session>> = self
            .sessions
            .lock()
            .await
            .drain()
            .map(|(_, session)| session)
            .collect();
        self.gone.lock().await.clear();
        // Each runtime's scope closes like an idle stop: `session/close` when advertised, then
        // the process group.
        futures_util::future::join_all(sessions.iter().map(|session| async move {
            if let Some(bridge) = &session.mcp_over_acp {
                bridge.dispose().await;
            }
            session.close().await;
        }))
        .await;
        self.codex.shutdown().await;
        self.status.managed.shutdown().await;
        self.claude.shutdown().await;
        self.pi.shutdown().await;
        self.muse.shutdown().await;
        self.cursor.shutdown().await;
        self.opencode.shutdown().await;
    }
}

/// `ProviderCommitBatch.coalesce`: an earlier snapshot is dropped when a later one of the same
/// entity follows with no first appearance of another entity in between.
fn coalesce(events: Vec<Event>) -> Vec<Event> {
    let keys: Vec<String> = events
        .iter()
        .enumerate()
        .map(|(index, event)| match event.kind {
            "node.updated" | "message.updated" | "turn-item.updated" | "plan.updated" => {
                event.entity_key().unwrap_or_else(|| format!("#{index}"))
            }
            _ => format!("#{index}"),
        })
        .collect();
    let mut first_seen: HashMap<&str, usize> = HashMap::new();
    for (index, key) in keys.iter().enumerate() {
        first_seen.entry(key.as_str()).or_insert(index);
    }
    let mut survivor: Vec<usize> = (0..events.len()).collect();
    let mut next_of_key: HashMap<&str, usize> = HashMap::new();
    for index in (0..events.len()).rev() {
        let key = keys[index].as_str();
        let next = next_of_key.insert(key, index);
        let Some(next) = next else { continue };
        let replaced = (index + 1..next).all(|between| first_seen[keys[between].as_str()] <= index);
        if replaced {
            survivor[index] = survivor[next];
        }
    }
    events
        .into_iter()
        .enumerate()
        .filter(|(index, _)| survivor[*index] == *index)
        .map(|(_, event)| event)
        .collect()
}

enum Batch {
    Write(Vec<Event>, Vec<Effect>),
    /// Answered once everything queued before it is committed.
    Flush(tokio::sync::oneshot::Sender<()>),
    /// A held snapshot's first sighting reserves its item's position, so text that streams
    /// before a tool call stays ahead of it (`reservedHeldTurnItemIds`).
    Reserve {
        thread_id: String,
        item_id: String,
        run_id: Option<String>,
    },
}

struct GateState {
    engine: Arc<Engine>,
    run_id: String,
    filter: streaming::Filter,
    placed: HashSet<String>,
    tx: mpsc::UnboundedSender<Batch>,
}

type Gate = Arc<Mutex<GateState>>;

impl GateState {
    /// Closing the sessions ends their ingestion first, and the shutdown reconcile settles the
    /// runs; a force stop settles its run and releases the session itself.
    fn is_closed(&self) -> bool {
        self.engine.stopping.load(Ordering::SeqCst) || self.engine.is_cut(&self.run_id)
    }
}

/// A streaming assistant or reasoning item, whose snapshots the filter may hold.
fn streamed_item(event: &Event) -> Option<&str> {
    let held = event.kind == "turn-item.updated"
        && matches!(
            str_field(&event.payload, "type"),
            Some("assistant_message" | "reasoning")
        )
        && event.payload["streaming"] == true;
    held.then(|| str_field(&event.payload, "id")).flatten()
}

/// `ProviderEventIngestor`'s `steer.updated`: the steered message's timeline item follows the
/// provider reading it. One read at prompt start moves after what the turn already wrote.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn steer_item_update(
    engine: &Engine,
    thread_id: &str,
    run_id: &str,
    message_id: &str,
    status: &str,
    at_prompt_start: bool,
    driver: &str,
    instance_id: &str,
) -> Option<Event> {
    let item_id = ids::user_turn_item(message_id);
    let mut item = engine
        .read(move |connection| {
            read_payload(
                connection,
                "orchestration_v2_projection_turn_items",
                "turn_item_id",
                &item_id,
            )
        })
        .await
        .ok()
        .flatten()?;
    let kind = str_field(&item, "type").unwrap_or_default().to_owned();
    let current = str_field(&item, "status").unwrap_or_default();
    if !matches!(kind.as_str(), "user_message" | "notification")
        || str_field(&item, "runId") != Some(run_id)
        || current == status
        || !matches!(current, "pending" | "completed")
    {
        return None;
    }
    let now = now_iso();
    item["status"] = json!(status);
    item["completedAt"] = if status == "pending" {
        Value::Null
    } else {
        json!(now)
    };
    item["updatedAt"] = json!(now);
    let node_id = str_field(&item, "nodeId").map(str::to_owned);
    let event = Event::new(thread_id, "turn-item.updated", &now, item)
        .run(Some(run_id))
        .node(node_id.as_deref())
        .driver(Some(driver))
        .instance(Some(instance_id));
    Some(
        if status == "completed" && at_prompt_start && kind == "user_message" {
            event.move_to_end()
        } else {
            event
        },
    )
}

/// A turn's commit queue: events pass the run's assistant streaming filter and go out in
/// order, coalescing what queued while the previous write ran.
pub(crate) struct Writer {
    /// The filter and the sender share a lock so filtered events and idle flushes stay ordered.
    gate: Gate,
    epoch: tokio::time::Instant,
    wake: Arc<tokio::sync::Notify>,
    flusher: tokio::task::JoinHandle<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Writer {
    pub fn new(engine: Arc<Engine>, started: &Started) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let gate = Arc::new(Mutex::new(GateState {
            engine: engine.clone(),
            run_id: started.run_id.clone(),
            filter: streaming::Filter::new(started.streaming),
            placed: HashSet::new(),
            tx,
        }));
        let epoch = tokio::time::Instant::now();
        let wake = Arc::new(tokio::sync::Notify::new());
        Self {
            flusher: tokio::spawn(idle_flushes(gate.clone(), epoch, wake.clone())),
            gate,
            epoch,
            wake,
            task: tokio::spawn(write_loop(engine, rx)),
        }
    }

    pub fn emit(&self, events: Vec<Event>) {
        if !events.is_empty() {
            send(&self.gate, self.epoch, &self.wake, events, Vec::new());
        }
    }

    /// Waits until everything emitted so far is committed.
    pub async fn flush(&self) {
        let _ = self.committed().await;
    }

    /// Answers once everything emitted so far is committed.
    fn committed(&self) -> tokio::sync::oneshot::Receiver<()> {
        let (done, committed) = tokio::sync::oneshot::channel();
        let _ = lock(&self.gate).tx.send(Batch::Flush(done));
        committed
    }

    /// Queues the last batch and waits until everything is committed. Settling the run closes
    /// its messages, so held snapshots are not flushed after it.
    pub async fn finish(self, events: Vec<Event>, effects: Vec<Effect>) {
        let Self {
            gate,
            epoch,
            wake,
            flusher,
            task,
        } = self;
        flusher.abort();
        let _ = flusher.await;
        send(&gate, epoch, &wake, events, effects);
        drop(gate);
        let _ = task.await;
    }
}

fn send(
    gate: &Gate,
    epoch: tokio::time::Instant,
    wake: &tokio::sync::Notify,
    events: Vec<Event>,
    effects: Vec<Effect>,
) {
    let now = epoch.elapsed().as_secs_f64() * 1000.0;
    let mut gate = lock(gate);
    let gate = &mut *gate;
    if gate.is_closed() {
        return;
    }
    let due = gate.filter.next_idle_flush_at();
    let mut delivered = Vec::new();
    for event in events {
        let item = streamed_item(&event)
            .filter(|id| !gate.placed.contains(*id))
            .map(|id| {
                (
                    id.to_owned(),
                    event.thread_id.clone(),
                    str_field(&event.payload, "runId").map(str::to_owned),
                )
            });
        match gate.filter.filter(event, now) {
            Some(event) => {
                if let Some((item_id, ..)) = item {
                    gate.placed.insert(item_id);
                }
                delivered.push(event);
            }
            None => {
                let Some((item_id, thread_id, run_id)) = item else {
                    continue;
                };
                if !delivered.is_empty() {
                    let _ = gate
                        .tx
                        .send(Batch::Write(std::mem::take(&mut delivered), Vec::new()));
                }
                gate.placed.insert(item_id.clone());
                let _ = gate.tx.send(Batch::Reserve {
                    thread_id,
                    item_id,
                    run_id,
                });
            }
        }
    }
    if !delivered.is_empty() || !effects.is_empty() {
        let _ = gate.tx.send(Batch::Write(delivered, effects));
    }
    if gate.filter.next_idle_flush_at() != due {
        wake.notify_one();
    }
}

/// Writes held snapshots whose message idled (`takeIdleFlushes`).
async fn idle_flushes(gate: Gate, epoch: tokio::time::Instant, wake: Arc<tokio::sync::Notify>) {
    loop {
        let due = lock(&gate).filter.next_idle_flush_at();
        let Some(due) = due else {
            wake.notified().await;
            continue;
        };
        let at = epoch + Duration::from_secs_f64(due.max(0.0) / 1000.0);
        tokio::select! {
            () = tokio::time::sleep_until(at) => {
                let now = epoch.elapsed().as_secs_f64() * 1000.0;
                let mut gate = lock(&gate);
                let events = gate.filter.take_idle_flushes(now);
                if !events.is_empty() && !gate.is_closed() {
                    let _ = gate.tx.send(Batch::Write(events, Vec::new()));
                }
            }
            () = wake.notified() => {}
        }
    }
}

async fn write_loop(engine: Arc<Engine>, mut rx: mpsc::UnboundedReceiver<Batch>) {
    async fn commit(engine: &Engine, events: &mut Vec<Event>, effects: &mut Vec<Effect>) {
        let (events, effects) = (std::mem::take(events), std::mem::take(effects));
        if let Err(error) = engine.write(coalesce(events), effects).await {
            eprintln!("provider: failed to commit turn events: {error}");
        }
    }
    while let Some(first) = rx.recv().await {
        let mut batches = vec![first];
        while let Ok(more) = rx.try_recv() {
            batches.push(more);
        }
        let (mut events, mut effects) = (Vec::new(), Vec::new());
        for batch in batches {
            match batch {
                Batch::Write(more_events, more_effects) => {
                    events.extend(more_events);
                    effects.extend(more_effects);
                }
                Batch::Reserve {
                    thread_id,
                    item_id,
                    run_id,
                } => {
                    commit(&engine, &mut events, &mut effects).await;
                    let reserved = engine
                        .write_raw(move |connection| {
                            crate::orchestration::sink::allocate_position(
                                connection,
                                &thread_id,
                                &item_id,
                                run_id.as_deref(),
                                None,
                                false,
                                false,
                            )
                            .map(|_| ((), None))
                        })
                        .await;
                    if let Err(error) = reserved {
                        eprintln!("provider: failed to reserve a turn item position: {error}");
                    }
                }
                Batch::Flush(done) => {
                    commit(&engine, &mut events, &mut effects).await;
                    let _ = done.send(());
                }
            }
        }
        commit(&engine, &mut events, &mut effects).await;
    }
}

/// The session record's key order (`OrchestrationV2ProviderSession`).
pub(crate) fn canonical_session(value: Value) -> Value {
    commands::reorder(
        value,
        &[
            "id",
            "driver",
            "providerInstanceId",
            "status",
            "cwd",
            "model",
            "capabilities",
            "startupPhase",
            "startupPhaseThreadId",
            "createdAt",
            "updatedAt",
            "lastError",
        ],
    )
}

fn settled_status(status: Option<&str>) -> bool {
    matches!(
        status,
        Some("interrupted" | "cancelled" | "completed" | "failed")
    )
}

/// Resolves once a command settles the run while its provider turn is still starting: Stop
/// found no provider turn and settled the run itself (Node also cancels the start effect), so
/// the turn must stop. Subscribes before reading, so a commit in between is not missed. A run a
/// force stop cut never resolves: its session is released instead.
pub(crate) fn settled_by_command(
    engine: &Arc<Engine>,
    run_id: &str,
) -> impl Future<Output = ()> + Send + 'static {
    let mut commits = engine.subscribe();
    let engine = engine.clone();
    let run_id = run_id.to_owned();
    async move {
        let mut settled = run_settled(&engine, &run_id).await;
        while !settled {
            settled = match commits.recv().await {
                Ok(published) => match &*published {
                    Published::Thread { events, .. } => events.iter().any(|stored| {
                        stored.event.kind == "run.updated"
                            && str_field(&stored.event.payload, "id") == Some(run_id.as_str())
                            && settled_status(str_field(&stored.event.payload, "status"))
                    }),
                    _ => false,
                },
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    run_settled(&engine, &run_id).await
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
        }
        if !settled || engine.is_cut(&run_id) {
            std::future::pending::<()>().await;
        }
    }
}

/// `startRootRun`'s failed terminal when the adapter's `startTurn` failed after the run started:
/// the attempt fails, "The provider could not start this turn" is recorded under a provider turn
/// named for the attempt, and the run, its root node and the provider thread settle.
pub(crate) async fn failed_start_terminal(engine: &Engine, started: &Started) -> Vec<Event> {
    failed_start_terminal_with(engine, started, START_FAILED).await
}

const START_FAILED: &str = "The provider could not start this turn. Retry the turn; if it keeps failing, check the provider setup and server logs.";

/// [`failed_start_terminal`] with the failure's own message.
pub(crate) async fn failed_start_terminal_with(
    engine: &Engine,
    started: &Started,
    message: &str,
) -> Vec<Event> {
    failure_terminal(engine, started, "provider_error", message, Vec::new()).await
}

/// Writes [`failed_start_terminal_with`], unless this server is what ended the start: its
/// shutdown reconcile keeps the prompt the provider never accepted.
pub(crate) async fn record_failed_start(
    engine: &Engine,
    started: &Started,
    message: &str,
) -> Result<(), ProviderError> {
    if engine.stopping.load(Ordering::SeqCst) || run_settled(engine, &started.run_id).await {
        return Ok(());
    }
    let events = failed_start_terminal_with(engine, started, message).await;
    engine
        .write(events, checkpoint_effects(started))
        .await
        .map_err(|error| failed(error.to_string()))
}

/// The failed terminal of a run whose provider process is gone, with the work it left open.
pub(crate) async fn lost_terminal(engine: &Engine, started: &Started, message: &str) -> Vec<Event> {
    let run = started.run.clone();
    let open = engine
        .read(move |connection| Ok(lost_runtime::run_events(connection, &run, &now_iso())))
        .await;
    let open = match open {
        Ok(Ok(events)) => events,
        Ok(Err(refusal)) => {
            eprintln!("provider: lost work not read: {}", refusal.0);
            Vec::new()
        }
        Err(error) => {
            eprintln!("provider: lost work not read: {error}");
            Vec::new()
        }
    };
    failure_terminal(engine, started, "unknown", message, open).await
}

async fn failure_terminal(
    engine: &Engine,
    started: &Started,
    class: &str,
    message: &str,
    open: Vec<Event>,
) -> Vec<Event> {
    let attempt_id = str_field(&started.attempt, "id").unwrap_or_default();
    let failed_turn_id = ids::provider_turn(&started.driver, &format!("failed:{attempt_id}"));
    let now = now_iso();
    let item = started.tag(Event::new(
        &started.thread_id,
        "turn-item.updated",
        &now,
        json!({
            "id": ids::provider_turn_item(
                &started.driver,
                &format!("terminal-failure:{failed_turn_id}"),
            ),
            "threadId": started.thread_id,
            "runId": started.run_id,
            "nodeId": started.root_node_id,
            "providerThreadId": started.provider_thread_id,
            "providerTurnId": failed_turn_id,
            "nativeItemRef": null,
            "parentItemId": null,
            "ordinal": 0,
            "status": "failed",
            "title": "Provider error",
            "startedAt": now,
            "completedAt": now,
            "updatedAt": now,
            "type": "error",
            "failure": {"class": class, "code": null, "message": message,
                "retryable": null},
        }),
    ));
    let after_attempt = open.len() + 1;
    let mut events = finalize(engine, started, "failed", open).await;
    events.insert(after_attempt, item);
    events
}

/// The background work of a session's threads, read as the session goes away.
pub(crate) async fn released_work(
    engine: &Engine,
    thread_ids: Vec<String>,
    provider_session_id: &str,
    exited: bool,
) -> Vec<Released> {
    let session = provider_session_id.to_owned();
    let released = engine
        .read(move |connection| {
            Ok(lost_runtime::released(
                connection,
                &thread_ids,
                &session,
                exited,
            ))
        })
        .await;
    match released {
        Ok(Ok(released)) => released,
        Ok(Err(refusal)) => {
            eprintln!("provider: released work not read: {}", refusal.0);
            Vec::new()
        }
        Err(error) => {
            eprintln!("provider: released work not read: {error}");
            Vec::new()
        }
    }
}

/// The records of a session whose process died: its settled runs' open work ends, then
/// `session` tells its threads, and its requests expire with it.
pub(crate) async fn record_exit(
    engine: &Engine,
    session: Vec<Event>,
    thread_ids: Vec<String>,
    provider_session_id: &str,
    driver: &'static str,
) {
    let (threads, id) = (thread_ids.clone(), provider_session_id.to_owned());
    let settled = engine.write_decided(move |connection| {
        let events = lost_runtime::settled_run_events(connection, &threads, &id, &now_iso())?;
        Ok((events, Vec::new()))
    });
    if let Err(error) = settled.await {
        eprintln!("provider: lost work not ended: {error:?}");
    }
    if let Err(error) = codex::write_by_thread(engine, session).await {
        eprintln!("provider: failed to record a session's exit: {error}");
    }
    let id = provider_session_id.to_owned();
    let expired = engine.write_decided(move |connection| {
        let now = now_iso();
        let mut events = Vec::new();
        for thread in &thread_ids {
            events.extend(
                released_request_events(
                    connection,
                    thread,
                    &id,
                    Some(driver),
                    &now,
                    Release::Failed,
                )
                .map_err(|error| Refusal(error.to_string()))?,
            );
        }
        Ok((events, Vec::new()))
    });
    if let Err(error) = expired.await {
        eprintln!("provider: lost requests not expired: {error:?}");
    }
}

/// Ends what each released thread still shows as running.
pub(crate) async fn end_released(engine: &Engine, released: Vec<Released>, released_at: String) {
    for thread in released {
        let at = released_at.clone();
        let write = engine.write_decided(move |connection| {
            lost_runtime::released_events(connection, &thread, &at)
        });
        if let Err(error) = write.await {
            eprintln!("provider: released work not ended: {error:?}");
        }
    }
}

/// Resolves once the run records its settled checkpoint. Subscribes before it is awaited, so a
/// commit in between is not missed.
pub(crate) fn checkpoint_captured(
    engine: &Arc<Engine>,
    run_id: &str,
) -> impl Future<Output = ()> + Send + 'static {
    let mut commits = engine.subscribe();
    let run_id = run_id.to_owned();
    async move {
        loop {
            match commits.recv().await {
                Ok(published) => {
                    let Published::Thread { events, .. } = &*published else {
                        continue;
                    };
                    if events.iter().any(|stored| {
                        stored.event.kind == "run.updated"
                            && str_field(&stored.event.payload, "id") == Some(run_id.as_str())
                            && !stored.event.payload["checkpointId"].is_null()
                    }) {
                        return;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
        }
    }
}

/// Whether a command already settled the run (Stop before the provider turn started).
pub(crate) async fn run_settled(engine: &Engine, run_id: &str) -> bool {
    let run_id = run_id.to_owned();
    engine
        .read(move |connection| {
            read_payload(
                connection,
                "orchestration_v2_projection_runs",
                "run_id",
                &run_id,
            )
        })
        .await
        .ok()
        .flatten()
        .is_some_and(|run| settled_status(str_field(&run, "status")))
}

/// `delegatedTaskWillWake`: a delegated task still runs whose result will wake this thread.
pub(crate) async fn task_will_wake(engine: &Engine, thread_id: &str) -> bool {
    let thread_id = thread_id.to_owned();
    engine
        .read(move |connection| {
            connection.query_row(
                "SELECT EXISTS (
                   SELECT 1 FROM orchestration_v2_projection_subagents task
                   JOIN orchestration_v2_projection_threads thread
                     ON thread.thread_id = task.thread_id
                   JOIN orchestration_v2_projection_runs run ON run.run_id = task.run_id
                   WHERE task.thread_id = ?1 AND task.origin = 'app_owned'
                     AND task.status IN ('pending', 'running', 'waiting')
                     AND thread.archived_at IS NULL AND thread.deleted_at IS NULL
                     AND COALESCE(json_extract(run.payload_json,
                       '$.delegatedCompletion.disposition'), 'open') = 'open'
                     AND COALESCE(json_extract(task.payload_json,
                       '$.completionDelivery.state'), '')
                       NOT IN ('acknowledged', 'delivered', 'disposed'))",
                [thread_id],
                |row| row.get(0),
            )
        })
        .await
        .unwrap_or(false)
}

/// The checkpoint the run's root scope captures once it settles.
pub(crate) fn checkpoint_effects(started: &Started) -> Vec<Effect> {
    started.root["checkpointScopeId"]
        .as_str()
        .map(|scope| checkpoint_capture_effect(&started.thread_id, &started.run_id, scope))
        .into_iter()
        .collect()
}

/// `usage_update` and `session_info_update` (`publishProviderThreadState`): the provider thread
/// republished with the session's context usage and native metadata. Later snapshots of the
/// thread (the turn's close, the run's idle) carry them too.
fn thread_state_update(
    start: &mut TurnStart,
    native_id: &str,
    prompt_ids: bool,
    message: &Inbound,
) -> Option<Event> {
    let metadata = start.turn_thread["nativeMetadata"].as_object();
    let (field, value) = reported_thread_state(native_id, metadata, message)?;
    if let Inbound::Notification { params, .. } = message {
        let kiro = &params["update"]["_meta"]["kiro"];
        if prompt_ids
            && kiro["kind"] == "user_message_id_assigned"
            && let Some(id) = kiro["userMessageId"].as_str()
        {
            start.native_prompt_id = Some(id.to_owned());
        }
    }
    let now = now_iso();
    for thread in [&mut start.turn_thread, &mut start.started.provider_thread] {
        thread[field] = value.clone();
    }
    start.turn_thread["updatedAt"] = json!(now);
    let started = &start.started;
    Some(
        started
            .tag(Event::new(
                &started.thread_id,
                "provider-thread.updated",
                &now,
                start.turn_thread.clone(),
            ))
            .driver(Some(&started.driver)),
    )
}

/// [`thread_state_update`] while no turn runs: no run owns the record.
fn idle_thread_update(idle: &mut IdleThread, native_id: &str, message: &Inbound) -> Option<Event> {
    let (field, value) = reported_thread_state(native_id, idle.metadata.as_ref(), message)?;
    if field == "nativeMetadata" {
        idle.metadata = value.as_object().cloned();
    }
    let now = now_iso();
    idle.record[field] = value;
    idle.record["updatedAt"] = json!(now);
    let text = |key: &str| str_field(&idle.record, key);
    Some(
        Event::new(
            text("appThreadId")?,
            "provider-thread.updated",
            &now,
            idle.record.clone(),
        )
        .driver(text("driver"))
        .instance(text("providerInstanceId")),
    )
}

/// What the history a loading agent replays says of its thread: the first turn shows it.
fn replayed_state<'a>(
    native_id: &str,
    messages: impl Iterator<Item = &'a Inbound>,
) -> Map<String, Value> {
    let mut state = Map::new();
    for message in messages {
        let metadata = state.get("nativeMetadata").and_then(Value::as_object);
        if let Some((field, value)) = reported_thread_state(native_id, metadata, message) {
            state.insert(field.to_owned(), value);
        }
    }
    state
}

/// The provider thread field a session update changes, and its new value.
fn reported_thread_state(
    native_id: &str,
    metadata: Option<&Map<String, Value>>,
    message: &Inbound,
) -> Option<(&'static str, Value)> {
    let Inbound::Notification { method, params } = message else {
        return None;
    };
    let update = &params["update"];
    let kind = update["sessionUpdate"].as_str()?;
    if method != "session/update"
        || !matches!(kind, "usage_update" | "session_info_update")
        || params["sessionId"].as_str() != Some(native_id)
    {
        return None;
    }
    // An update the schema does not allow never reaches Node's adapter.
    if kind == "usage_update" && !(update["used"].is_u64() && update["size"].is_u64()) {
        return None;
    }
    Some(if kind == "usage_update" {
        let mut usage = Map::new();
        usage.insert("usedTokens".into(), update["used"].clone());
        if update["size"].as_f64().is_some_and(|size| size > 0.0) {
            usage.insert("maxTokens".into(), update["size"].clone());
        }
        let currency: Option<String> = update["cost"]["currency"]
            .as_str()
            .map(|c| c.trim().chars().take(32).collect());
        if let Some(currency) = currency.filter(|c| !c.is_empty()) {
            usage.insert(
                "cost".into(),
                json!({"amount": update["cost"]["amount"], "currency": currency}),
            );
        }
        ("contextUsage", Value::Object(usage))
    } else {
        let mut metadata = metadata.cloned().unwrap_or_default();
        for (key, limit) in [("title", 1024), ("updatedAt", 128)] {
            match &update[key] {
                Value::Null if update.get(key).is_some() => {
                    metadata.insert(key.into(), Value::Null);
                }
                Value::String(text) => {
                    let text: String = text.trim().chars().take(limit).collect();
                    if !text.is_empty() {
                        metadata.insert(key.into(), json!(text));
                    }
                }
                _ => {}
            }
        }
        ("nativeMetadata", Value::Object(metadata))
    })
}

/// A session setup request, sent again after `authenticate` when the agent wants a sign-in first
/// (`authenticateAfterRequired`).
async fn signed_in_request(
    client: &AcpClient,
    flavor: &acp_flavor::Flavor,
    initialize: &Value,
    method: &str,
    params: Value,
) -> Result<Value, acp::AcpError> {
    let required = match client.request(method, params.clone()).await {
        Err(error @ acp::AcpError::Rpc { code: -32000, .. }) => error,
        result => return result,
    };
    let configured = flavor.auth_method_id.as_deref();
    let advertised = initialize["authMethods"].as_array();
    // The protocol schema knows only terminal methods apart: every other kind reads as the agent's.
    let by_agent = |auth: &&Value| auth["type"] != "terminal";
    let picked = match (advertised, configured) {
        (Some(all), Some(id)) => all.iter().find(|auth| auth["id"] == id),
        (Some(all), None) => all.iter().find(by_agent),
        (None, _) => None,
    };
    let refused = |message: String| acp::AcpError::Rpc {
        code: 0,
        message,
        data: Value::Null,
    };
    if let (Some(id), Some(_), None) = (configured, advertised, picked) {
        return Err(refused(format!(
            "ACP agent did not advertise configured authentication method \"{id}\""
        )));
    }
    if let Some(auth) = picked.filter(|auth| !by_agent(auth)) {
        return Err(refused(format!(
            "ACP authentication method {} requires terminal authentication, which cannot run inside a headless provider session",
            auth["id"]
        )));
    }
    let Some(method_id) = picked.and_then(|auth| str_field(auth, "id")).or(configured) else {
        return Err(required);
    };
    client
        .request("authenticate", json!({"methodId": method_id}))
        .await?;
    client.request(method, params).await
}

/// The second protocol of `claude-acp`, which tells of its subagents, unless the user set it.
fn claude_acp_env(
    flavor: &acp_flavor::Flavor,
    env: &[(String, String)],
) -> Option<(String, String)> {
    let is_open = flavor.kind == acp_flavor::FlavorKind::Claude
        && !env.iter().any(|(name, _)| name == CLAUDE_ACP_V2)
        && std::env::var_os(CLAUDE_ACP_V2).is_none();
    is_open.then(|| (CLAUDE_ACP_V2.to_owned(), "1".to_owned()))
}

/// Launches an ACP agent and opens the thread's session: its own, or a new one.
/// What an agent opens the thread's own session for.
#[derive(Clone, Copy, PartialEq)]
enum Reopening {
    /// A turn, which fails when the session no longer loads.
    Turn,
    /// Its history, which a new agent is asked for once more when the first cannot load it.
    History,
    /// A replacement of an agent that died.
    Relaunch,
}

async fn open_agent(
    cwd: &str,
    extra_roots: &[String],
    flavor: &acp_flavor::Flavor,
    context: &acp_flavor::McpContext,
    env: Vec<(String, String)>,
    resume: Option<String>,
    reopening: Reopening,
) -> Result<Opened, ProviderError> {
    let folder = PathBuf::from(cwd);
    let spawn = async || {
        AcpClient::spawn_with(&acp::Spawn {
            command: &flavor.command,
            args: &flavor.args,
            cwd: &folder,
            env: env.clone(),
            env_remove: Vec::new(),
            clean_env: false,
            watch: None,
            jsonrpc_member: true,
            log_label: "acp agent",
            agent: Some(Agent {
                thread_id: agent_scope::thread_in(&env),
                ..Agent::named("acp")
            }),
        })
        .await
    };
    // A replacement that cannot take the thread's session over goes on in a fresh one.
    let may_lose = reopening == Reopening::Relaunch && resume.is_some();
    // What an agent that dies or wants a sign-in while its session opens fails it with.
    let opened = async |client: &AcpClient, result: Result<Value, acp::AcpError>| match result {
        Ok(value) => Ok(value),
        Err(acp::AcpError::Closed) if may_lose => Err(ProviderError::ResumeLost(format!(
            "the {}",
            client.exit_reason().await
        ))),
        Err(acp::AcpError::Closed) => Err(ProviderError::Known(format!(
            "The provider session could not be opened: the {}",
            client.exit_reason().await
        ))),
        Err(acp::AcpError::Rpc { code: -32000, .. }) => {
            Err(ProviderError::Known(failure::SIGN_IN.to_owned()))
        }
        Err(error) => Err(error.into()),
    };
    let (mut client, mut inbound) = spawn().await?;
    let mut killer = KillOnDrop(Some(client.clone()));
    let answer = client
        .request("initialize", flavor.initialize_params())
        .await;
    let mut initialize = opened(&client, answer).await?;
    let mut servers = context.session_servers(&initialize);
    let extra_directories = |initialize: &Value| {
        if initialize["agentCapabilities"]["sessionCapabilities"]["additionalDirectories"].is_null()
        {
            Vec::new()
        } else {
            extra_roots.to_vec()
        }
    };
    let reopen_method = |initialize: &Value| {
        let can_load = initialize["agentCapabilities"]["loadSession"] == true;
        if !can_load && !initialize["agentCapabilities"]["sessionCapabilities"]["resume"].is_null()
        {
            "session/resume"
        } else {
            "session/load"
        }
    };
    // Node fails every later message of such a thread; the conversation can be retold instead.
    if resume.is_some() && reopening == Reopening::Turn && !can_reopen(&initialize) {
        return Err(ProviderError::ResumeLost(
            "ACP agent does not advertise session/load or session/resume support".into(),
        ));
    }
    let resumed = match resume.as_ref().filter(|_| reopening != Reopening::Relaunch) {
        Some(native_id) => {
            let method = reopen_method(&initialize);
            let params = flavor.session_params(
                json!({"sessionId": native_id, "cwd": cwd}),
                servers.clone(),
                &extra_directories(&initialize),
            );
            Some(
                signed_in_request(&client, flavor, &initialize, method, params)
                    .await
                    .map(|result| (native_id.clone(), result)),
            )
        }
        None => None,
    };
    if reopening == Reopening::History && matches!(resumed, Some(Err(acp::AcpError::Closed))) {
        opened(&client, Err(acp::AcpError::Closed)).await?;
    }
    let (native_id, setup) = match resumed {
        Some(Ok(resumed)) => resumed,
        resumed => {
            // A native session that no longer loads leaves this agent behind: a new agent
            // starts a new session, and a turn on the lost one fails with the load error.
            let load_failure = match resumed {
                Some(Err(error)) => {
                    if let Some(old) = killer.0.take() {
                        old.kill().await;
                    }
                    (client, inbound) = spawn().await?;
                    killer.0 = Some(client.clone());
                    let answer = client
                        .request("initialize", flavor.initialize_params())
                        .await;
                    initialize = opened(&client, answer).await?;
                    servers = context.session_servers(&initialize);
                    Some(error)
                }
                _ => None,
            };
            let params = flavor.session_params(
                json!({"cwd": cwd}),
                servers.clone(),
                &extra_directories(&initialize),
            );
            let answer =
                signed_in_request(&client, flavor, &initialize, "session/new", params).await;
            let result = opened(&client, answer).await?;
            let native_id = str_field(&result, "sessionId")
                .ok_or_else(|| failed("session/new returned no sessionId"))?
                .to_owned();
            let old = resume.filter(|old| *old != native_id);
            match (old, load_failure) {
                (Some(_), Some(error)) if reopening == Reopening::Turn => {
                    return Err(ProviderError::ResumeLost(error.to_string()));
                }
                (Some(_), None) if !can_reopen(&initialize) => (native_id, result),
                (Some(_), Some(_)) if reopen_method(&initialize) != "session/load" => {
                    return Err(failed("ACP driver does not support session/load snapshots"));
                }
                // A replacement agent starts a session, then activates the thread's own
                // (`restartAcpRuntime`, then `activateSession`; `readThreadSnapshot`).
                (Some(old), _) => {
                    let loaded = client
                        .request(
                            reopen_method(&initialize),
                            flavor.session_params(
                                json!({"sessionId": old, "cwd": cwd}),
                                servers.clone(),
                                &extra_directories(&initialize),
                            ),
                        )
                        .await;
                    let loaded = match loaded {
                        Err(error @ acp::AcpError::Rpc { .. }) if may_lose => {
                            eprintln!("provider: the agent no longer has session {old}: {error}");
                            None
                        }
                        loaded if may_lose => Some(opened(&client, loaded).await?),
                        loaded => Some(loaded?),
                    };
                    if let Some(loaded) = loaded {
                        let mut setup = result;
                        if let (Value::Object(setup), Value::Object(loaded)) = (&mut setup, loaded)
                        {
                            setup.extend(loaded);
                        }
                        (old, setup)
                    } else {
                        let params = flavor.session_params(
                            json!({"cwd": cwd}),
                            servers.clone(),
                            &extra_directories(&initialize),
                        );
                        let answer =
                            signed_in_request(&client, flavor, &initialize, "session/new", params)
                                .await;
                        let fresh = opened(&client, answer).await?;
                        let id = str_field(&fresh, "sessionId")
                            .ok_or_else(|| failed("session/new returned no sessionId"))?
                            .to_owned();
                        (id, fresh)
                    }
                }
                (None, _) => (native_id, result),
            }
        }
    };
    Ok(Opened {
        client,
        inbound,
        early: Vec::new(),
        killer,
        extra_directories: extra_directories(&initialize),
        initialize,
        setup,
        native_id,
        servers,
        env,
        agy: None,
    })
}

fn can_reopen(initialize: &Value) -> bool {
    let agent = &initialize["agentCapabilities"];
    agent["loadSession"] == true || !agent["sessionCapabilities"]["resume"].is_null()
}

/// An agent with an open session, before T3 configures it.
struct Opened {
    client: Arc<AcpClient>,
    inbound: mpsc::UnboundedReceiver<Inbound>,
    /// What was read from `inbound` while the session opened.
    early: Vec<Inbound>,
    /// A session that fails to open takes its agent down with it.
    killer: KillOnDrop,
    initialize: Value,
    setup: Value,
    native_id: String,
    servers: Value,
    extra_directories: Vec<String>,
    env: Vec<(String, String)>,
    agy: Option<Arc<antigravity::live::Live>>,
}

/// Kills an agent whose session setup failed (disarmed once the session is live).
struct KillOnDrop(Option<Arc<AcpClient>>);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(client) = self.0.take() {
            tokio::spawn(async move { client.kill().await });
        }
    }
}

/// `reportRuntimeGone`: the agent exited, so the next turn launches a new one.
fn launch_phase(session: &Session) -> Event {
    session_update(session, |payload| payload["startupPhase"] = json!("launch"))
}

/// The session record as last committed, changed by `change`, as a `provider-session.updated`.
fn session_update(session: &Session, change: impl FnOnce(&mut Value)) -> Event {
    let mut payload = lock(&session.payload).clone();
    let now = now_iso();
    change(&mut payload);
    payload["updatedAt"] = json!(now);
    let payload = canonical_session(payload);
    let driver = str_field(&payload, "driver").map(str::to_owned);
    let instance = str_field(&payload, "providerInstanceId").map(str::to_owned);
    Event::new(
        &session.thread_id,
        "provider-session.updated",
        &now,
        payload,
    )
    .driver(driver.as_deref())
    .instance(instance.as_deref())
}

/// A turn's `session/prompt` content and what it delivers once the agent takes it.
struct AcpPrompt {
    blocks: Vec<Value>,
    app_notes: Option<app_context::Offer>,
    state: Option<instructions::AcpInstructionState>,
    notes: Option<String>,
    /// `Session::compactions` when it was built.
    compactions: u64,
}

/// `emitSkippedMcpServersNotice`: an agent that does not accept HTTP leaves the user's unbridged
/// HTTP servers out; said once per native session, and again when the skipped set changes.
fn skipped_mcp_servers_notice(
    providers: &Providers,
    session: &Session,
    turn: &AcpTurn,
) -> Option<Event> {
    if session.accepts_http_mcp {
        return None;
    }
    let names: Vec<String> = providers
        .mcp
        .read(&session.thread_id)
        .map(|config| {
            config
                .tools
                .servers
                .iter()
                .filter(|server| {
                    server["transport"]["type"] == "http"
                        && !acp_flavor::gateway_routed(server, &config.endpoint)
                })
                .filter_map(|server| server["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let key = names.join("\n");
    {
        let mut noticed = lock(&session.skipped_mcp_notice);
        if *noticed == key {
            return None;
        }
        noticed.clone_from(&key);
    }
    if names.is_empty() {
        return None;
    }
    Some(turn.notice(
        "warning",
        &format!("MCP servers skipped: {}", names.join(", ")),
        Some("This agent does not accept MCP servers that connect over HTTP, so T3 Code left them out of this session. Local command servers and signed-in servers routed through the Labs MCP gateway still work."),
    ))
}

fn used_tokens(thread: &Value) -> Option<Value> {
    let used = &thread["contextUsage"]["usedTokens"];
    (!used.is_null()).then(|| used.clone())
}

/// Whether the agent kept the prompt it answered with `result`.
fn takes_notes(result: &Value) -> bool {
    !matches!(
        result["stopReason"].as_str(),
        Some("cancelled" | "refusal" | "error")
    )
}

fn forget_usage(start: &mut TurnStart) {
    start.turn_thread["contextUsage"] = Value::Null;
    start.started.provider_thread["contextUsage"] = Value::Null;
}

#[allow(clippy::too_many_arguments)]
async fn run_turn(
    providers: Arc<Providers>,
    session: Arc<Session>,
    active: Arc<ActiveTurn>,
    mut inbound: mpsc::UnboundedReceiver<Inbound>,
    mut interrupts: mpsc::UnboundedReceiver<StopAnswer>,
    mut steers: mpsc::UnboundedReceiver<PromptSteer>,
    mut start: TurnStart,
    mut prompt_parts: Option<AcpPrompt>,
) {
    let engine = providers.engine.clone();
    let writer = Writer::new(engine.clone(), &start.started);
    let emit = |events: Vec<Event>| writer.emit(events);
    let mut turn = AcpTurn::new(start.ctx.clone()).with_session(session.work.clone());
    let carries_subagents =
        session.left_subagents.swap(false, Ordering::SeqCst) || !lock(&session.carried).is_empty();
    turn.context_used = used_tokens(&start.turn_thread);
    turn.outgoing = prompt_parts.as_ref().map(|parts| json!(parts.blocks));
    let client = session.client.clone();
    let native_id = session.native_id();
    if let Some(notice) = skipped_mcp_servers_notice(&providers, &session, &turn) {
        emit(vec![notice]);
    }
    if lock(&session.wake).ends == Some(acp_wake::EndOfWork::State) {
        emit(lock(&session.children).attach(&mut turn, &native_id));
    }
    let kimi = (session.flavor.agent == "kimi-code")
        .then(|| {
            let entry = instance_entry(&engine.config, &start.started.instance_id);
            let home = cursor::instance_env_value(&entry, "KIMI_CODE_HOME");
            acp_kimi::Watch::start(home, &native_id)
        })
        .flatten();
    let compaction = acp_kiro::compact(&client, &native_id);
    tokio::pin!(compaction);
    let compacting = prompt_parts.is_none() && !start.waking;
    let ends = lock(&session.wake).ends;
    // Copilot said it works on this turn, so its next idle ends it.
    let mut accepted = false;
    let mut replayed = false;
    let mut quiet_at: Option<tokio::time::Instant> = None;
    let quiet_ends = ends.filter(|ends| ends.is_quiet());
    // Nothing replayed: the reply the run was asked for is still to come.
    let mut reply_open = true;
    let mut resend_at: Option<tokio::time::Instant> = None;
    // Its answer arrives on `inbound` after every update the agent sent before it.
    let mut prompt = match &prompt_parts {
        Some(parts) => {
            let params = json!({"sessionId": native_id, "prompt": parts.blocks});
            client
                .request_in_order("session/prompt", params)
                .await
                .map(Some)
        }
        None => Ok(None),
    };
    let sent_at = tokio::time::Instant::now();
    // The app notes in the prompt that settles the turn, and in those a steer took over from.
    let mut app_notes = prompt_parts
        .as_mut()
        .and_then(|parts| parts.app_notes.take());
    let mut older_notes: HashMap<i64, app_context::Offer> = HashMap::new();
    // The steer now on the wire, sent again as a plain prompt if the turn ended before it.
    let mut steering: Option<Vec<Value>> = None;
    let mut cancel_at: Option<tokio::time::Instant> = None;
    // Until when a stopped prompt may still end by itself, and who waits for it.
    let mut cancelled: Option<(tokio::time::Instant, StopAnswer)> = None;
    let mut flush_at: Option<tokio::time::Instant> = None;
    let mut child_flush_at: Option<tokio::time::Instant> = None;
    let due = async |at: Option<tokio::time::Instant>| match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    };
    // Stop that found no provider turn settles the run itself; the turn then stops at once.
    let stopped = settled_by_command(&engine, &start.started.run_id);
    tokio::pin!(stopped);
    let mut settled_by_stop = false;
    let outcome = loop {
        let prompt_id = match &prompt {
            Ok(id) => *id,
            Err(_) => break Err(acp::AcpError::Closed),
        };
        tokio::select! {
            result = &mut compaction, if compacting => break result,
            message = inbound.recv() => match message {
                Some(Inbound::Response { id, result }) if Some(id) == prompt_id => {
                    // The turn ended before it took the steer, so it starts the next prompt.
                    if matches!(result, Err(acp::AcpError::Rpc { code: -32600, .. }))
                        && !turn.interrupted
                        && let Some(blocks) = steering.take()
                    {
                        let params = json!({"sessionId": native_id, "prompt": blocks});
                        prompt = client.request_in_order("session/prompt", params).await.map(Some);
                        continue;
                    }
                    // The agent still ends its last turn (`isAgentBusyPromptError`).
                    if !turn.interrupted
                        && steering.is_none()
                        && matches!(&result, Err(acp::AcpError::Rpc { message, .. })
                            if message.starts_with("Agent is already processing"))
                    {
                        prompt = Ok(None);
                        resend_at = Some(tokio::time::Instant::now() + BUSY_PROMPT_RETRY);
                        continue;
                    }
                    break result;
                }
                Some(Inbound::Response { id, result }) if older_notes.contains_key(&id) => {
                    let is_held = !turn.interrupted && result.as_ref().is_ok_and(takes_notes);
                    session.settle_app_notes(older_notes.remove(&id), is_held);
                }
                Some(Inbound::Exited) | None => break Err(acp::AcpError::Closed),
                Some(Inbound::Notification { method, .. }) if method == acp_wake::REPLAYED => {
                    replayed = true;
                    let wake = lock(&session.wake);
                    match (ends, wake.working) {
                        (Some(ends), _) if ends.is_quiet() => {
                            quiet_at = Some(tokio::time::Instant::now() + ends.silence(reply_open));
                        }
                        (Some(acp_wake::EndOfWork::State), Some(false))
                            if lock(&active.pending).is_empty() =>
                        {
                            break Ok(acp_v2::end_of(&wake.idle));
                        }
                        (Some(acp_wake::EndOfWork::State), _) | (_, Some(true)) => accepted = true,
                        _ => break Ok(json!({"stopReason": "end_turn"})),
                    }
                }
                Some(Inbound::Notification { method, params })
                    if method == acp_copilot::FOREGROUND =>
                {
                    if params["working"] == true {
                        accepted = true;
                    } else if accepted && !turn.interrupted {
                        // Copilot answers the prompt only once the shells it left running end.
                        lock(&session.held_prompts).extend(prompt_id);
                        break Ok(json!({"stopReason": "end_turn"}));
                    }
                }
                Some(message) => {
                    note_progress(&active, &native_id, &message);
                    let idle = (start.waking && replayed)
                        .then(|| acp_wake::idle_state(&native_id, &message))
                        .flatten();
                    reply_open = acp_wake::reply_open(&native_id, &message).unwrap_or(reply_open);
                    if replayed && let Some(ends) = quiet_ends {
                        quiet_at = Some(tokio::time::Instant::now() + ends.silence(reply_open));
                    }
                    if cancel_at.is_some() && active.progress.borrow().started {
                        cancel_at = Some(tokio::time::Instant::now());
                    }
                    if let Some(event) = thread_state_update(&mut start, &native_id, session.prompt_ids, &message) {
                        emit(vec![event]);
                        turn.context_used = used_tokens(&start.turn_thread);
                    } else {
                        handle_inbound(&providers, &mut turn, &active, &session, &native_id, message, &emit).await;
                        if std::mem::take(&mut turn.compacted) {
                            forget_usage(&mut start);
                        }
                    }
                    if let Some(idle) = idle
                        && lock(&active.pending).is_empty()
                    {
                        break Ok(acp_v2::end_of(&idle));
                    }
                }
            },
            // Its own work ended while it waited for this answer.
            () = active.answered.notified(), if start.waking && replayed => {
                let wake = lock(&session.wake);
                if ends == Some(acp_wake::EndOfWork::State)
                    && wake.working == Some(false)
                    && lock(&active.pending).is_empty()
                {
                    break Ok(acp_v2::end_of(&wake.idle));
                }
                // The agent goes on with its reply once the question is answered.
                if ends == Some(acp_wake::EndOfWork::Reply) {
                    reply_open = true;
                    quiet_at = Some(tokio::time::Instant::now() + acp_wake::EndOfWork::Reply.silence(true));
                }
            }
            Some(steer) = steers.recv() => {
                if turn.interrupted {
                    session.settle_app_notes(steer.app_notes, false);
                    let _ = steer.sent.send(false);
                    continue;
                }
                let before = std::mem::replace(&mut app_notes, steer.app_notes);
                match (prompt_id, before) {
                    (Some(id), Some(before)) => {
                        older_notes.insert(id, before);
                    }
                    (_, before) => session.settle_app_notes(before, false),
                }
                prompt = client
                    .request_in_order(
                        "session/prompt",
                        json!({
                            "_meta": {"fx": {"steer": true}},
                            "sessionId": native_id,
                            "prompt": steer.blocks,
                        }),
                    )
                    .await
                    .map(Some);
                steering = Some(steer.blocks);
                let _ = steer.sent.send(prompt.is_ok());
            }
            () = due(cancel_at) => {
                cancel_at = None;
                let _ = client.notify("session/cancel", json!({"sessionId": native_id})).await;
            }
            Some(answer) = interrupts.recv() => {
                let mut answer = Some(answer);
                // Cancelling leaves an ACP v2 agent's own subagents alive; closing its session
                // confirms that all of it stopped. A refused close leaves the turn running.
                let closes = ends == Some(acp_wake::EndOfWork::State)
                    && !superseded(&engine, &start.started).await;
                if closes {
                    let closed = session.confirm_close().await;
                    let refused = closed.is_err();
                    if let Some(answer) = answer.take() {
                        let _ = answer.send(closed);
                    }
                    if refused {
                        continue;
                    }
                    while let Ok(message) = inbound.try_recv() {
                        if matches!(message, Inbound::Notification { .. }) {
                            handle_inbound(&providers, &mut turn, &active, &session, &native_id, message, &emit).await;
                        }
                    }
                    let id = str_field(&lock(&session.payload), "id").unwrap_or_default().to_owned();
                    if providers.retire(&id, &session).await {
                        emit(vec![launch_phase(&session)]);
                    }
                    emit(lock(&session.children).stop());
                }
                turn.interrupted = true;
                active.progress.send_modify(|progress| progress.stopped = true);
                if closes {
                    // The closed session has no prompt left to cancel.
                } else if session.flavor.kind == acp_flavor::FlavorKind::Kiro
                    && !active.progress.borrow().started
                {
                    cancel_at = Some(sent_at + acp_kiro::START_HOLD);
                } else {
                    let _ = client.notify("session/cancel", json!({"sessionId": native_id})).await;
                }
                let pending: Vec<PendingRequest> = lock(&active.pending).drain().map(|(_, p)| p).collect();
                for request in pending {
                    let _ = client
                        .respond(request.transport_id.clone(), acp_adapter::cancelled_result(&request))
                        .await;
                    emit(turn.cancel_events(&request));
                }
                if closes {
                    client.kill().await;
                }
                if closes
                    || resend_at.is_some()
                    || (start.waking && ends != Some(acp_wake::EndOfWork::State))
                {
                    break Ok(json!({"stopReason": "cancelled"}));
                }
                if session.confirms_cancel()
                    && let Some(answer) = answer
                {
                    let at = cancelled.take().map_or_else(
                        || tokio::time::Instant::now() + CANCEL_TIMEOUT,
                        |(at, _)| at,
                    );
                    cancelled = Some((at, answer));
                }
            }
            () = due(cancelled.as_ref().map(|(at, _)| *at)) => {
                if let Some((_, answer)) = cancelled.take() {
                    let id = str_field(&lock(&session.payload), "id").unwrap_or_default().to_owned();
                    providers.retire(&id, &session).await;
                    session.stop_deaf(answer).await;
                    break Ok(json!({"stopReason": "cancelled"}));
                }
            }
            () = due(resend_at) => {
                resend_at = None;
                if let Some(parts) = &prompt_parts {
                    let params = json!({"sessionId": native_id, "prompt": parts.blocks});
                    prompt = client.request_in_order("session/prompt", params).await.map(Some);
                }
            }
            () = due(quiet_at), if ends != Some(acp_wake::EndOfWork::Reply)
                || lock(&active.pending).is_empty() => break Ok(json!({"stopReason": "end_turn"})),
            () = &mut stopped, if !settled_by_stop => {
                settled_by_stop = true;
                let _ = active.interrupt.send(tokio::sync::oneshot::channel().0);
            }
            () = due(flush_at) => {
                flush_at = None;
                let events = turn.flush_text();
                emit(turn.without_stored_nodes(events));
            }
            () = due(child_flush_at) => {
                child_flush_at = None;
                emit(turn.flush_child_text());
            }
        }
        if child_flush_at.is_none() && turn.has_dirty_child_text() {
            child_flush_at = Some(
                tokio::time::Instant::now()
                    + Duration::from_millis(acp_subagents::CHILD_TEXT_FLUSH_INTERVAL_MS),
            );
        }
        if flush_at.is_none() && turn.has_dirty_text() {
            flush_at = Some(
                tokio::time::Instant::now()
                    + Duration::from_millis(acp_adapter::TEXT_FLUSH_INTERVAL_MS),
            );
        }
    };
    active
        .progress
        .send_modify(|progress| progress.settled = true);
    // Updates the agent wrote right behind its answer still belong to the turn (Node handles
    // notifications already read before the prompt's settle resumes).
    if outcome.is_ok() {
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        while let Ok(message) = inbound.try_recv() {
            if let Inbound::Response { id, .. } = &message {
                lock(&session.held_prompts).remove(id);
                continue;
            }
            if matches!(message, Inbound::Exited) {
                continue;
            }
            if let Some(event) =
                thread_state_update(&mut start, &native_id, session.prompt_ids, &message)
            {
                emit(vec![event]);
            } else {
                handle_inbound(
                    &providers, &mut turn, &active, &session, &native_id, message, &emit,
                )
                .await;
                if std::mem::take(&mut turn.compacted) {
                    forget_usage(&mut start);
                }
            }
        }
    }
    let kind = session.flavor.kind;
    if kind == acp_flavor::FlavorKind::Copilot
        && !turn.interrupted
        && outcome.as_ref().is_err_and(acp_copilot::lost_session)
    {
        // The next turn starts a new process and loads the session there.
        client.kill().await;
    }
    let exit_reason = match &outcome {
        Err(acp::AcpError::Closed) if !turn.interrupted => client.exit_reason().await,
        _ => String::new(),
    };
    let mut failure = match &outcome {
        _ if turn.interrupted => None,
        Ok(result) if result["stopReason"] == "end_turn" => {
            let hidden = match kimi {
                Some(kimi) => kimi.failure().await,
                None => None,
            };
            if hidden.is_some() {
                // The next turn starts a new process and loads the session there.
                client.kill().await;
            }
            hidden
        }
        Ok(result) => acp_adapter::stop_reason_failure(kind, result),
        Err(error) => Some(acp_adapter::prompt_failure(kind, error, &exit_reason)),
    };
    // Mistral Vibe's own code for a rate limit.
    if session.flavor.agent == "mistral-vibe"
        && matches!(outcome, Err(acp::AcpError::Rpc { code: -31001, .. }))
        && let Some(failure) = &mut failure
    {
        failure["class"] = json!("usage_limit");
    }
    let status = match &outcome {
        _ if turn.interrupted => "interrupted",
        _ if failure.is_some() => "failed",
        Ok(result) if result["stopReason"] == "cancelled" => "cancelled",
        _ => "completed",
    };
    // A turn the shutdown's kill ended reports nothing: the release and the shutdown reconcile
    // settle it (`server_shutdown`).
    if outcome.is_err() && providers.closing.load(Ordering::SeqCst) {
        *lock(&session.active) = None;
        writer.finish(Vec::new(), Vec::new()).await;
        return;
    }
    // The agent process is gone: its open tools fail and its
    // unanswered questions and approvals are cancelled (`clearTerminatedBackgroundWork`).
    let gone = matches!(outcome, Err(acp::AcpError::Closed)) && !turn.interrupted;
    let mut events = Vec::new();
    let mut failed_children = Vec::new();
    if gone {
        if !session.gone.swap(true, Ordering::SeqCst) {
            emit(vec![launch_phase(&session)]);
        }
        failed_children = lock(&session.children).fail(Some(&mut turn), &native_id);
        events.extend(turn.fail_open_tools());
        events.extend(turn.end_open_subagents("failed"));
        for mut carried in std::mem::take(&mut *lock(&session.carried)) {
            events.extend(carried.end_open_subagents("failed"));
        }
        let pending: Vec<PendingRequest> = lock(&active.pending).drain().map(|(_, p)| p).collect();
        for request in pending {
            events.extend(turn.cancel_events(&request));
        }
    } else if matches!(outcome, Err(acp::AcpError::Rpc { .. })) && !turn.interrupted {
        events.extend(turn.fail_unstarted_tools());
    } else if outcome.is_ok() && ends == Some(acp_wake::EndOfWork::State) && failure.is_some() {
        events.extend(turn.fail_open_tools());
    }
    match status {
        "completed" => events.extend(turn.complete_open_tools()),
        "interrupted" | "cancelled" => events.extend(turn.interrupt_open_tools()),
        _ => {}
    }
    // The user's Stop also ends the subagents; a steering restart leaves them running.
    if turn.interrupted
        && (carries_subagents || turn.has_running_subagents())
        && !superseded(&engine, &start.started).await
    {
        events.extend(turn.end_open_subagents("interrupted"));
        for mut carried in std::mem::take(&mut *lock(&session.carried)) {
            events.extend(carried.end_open_subagents("interrupted"));
        }
    }
    events.extend(turn.close_all_text());
    if status == "completed" {
        events.extend(turn.mark_final_replies());
    }
    events.extend(turn.flush_child_text());
    if status != "failed" {
        events.extend(turn.end_retry(status));
    }
    if std::mem::take(&mut turn.compacted) {
        forget_usage(&mut start);
        session.forget_delivered();
    }
    if status == "completed" && (compacting || start.compact_command.is_some()) {
        session.forget_delivered();
    }
    let bare = start
        .compact_command
        .as_deref()
        .is_some_and(|text| text.eq_ignore_ascii_case("/compact"));
    if status == "completed" && (compacting || bare) && !turn.reported_compaction() {
        forget_usage(&mut start);
        events.push(turn.compaction_item(&start.provider_turn["startedAt"]));
    }
    let events = turn.without_stored_nodes(events);
    let mut events = [failed_children, events].concat();
    events.extend(agent_mode_changes(&engine, &session, &start.started).await);
    let has_subagents = carries_subagents || turn.has_subagents();
    // Cancelled, refused or failed prompts may have been dropped: their notes go out again.
    let took_notes = outcome.as_ref().is_ok_and(takes_notes);
    session.settle_app_notes(app_notes, took_notes && !turn.interrupted);
    let mut usage = acp_usage::Usage::default();
    if session.flavor.agent == "glm-acp-agent"
        && let Ok(result) = &outcome
    {
        usage.add(&result["usage"]);
    }
    let ending = Ending {
        status,
        failure,
        events,
        model: None,
        usage: usage.report(status == "completed", has_subagents, None, false),
        settled_by_stop,
    };
    if took_notes && let Some(parts) = prompt_parts {
        session.note_delivered(parts);
    }
    conclude(
        &providers,
        &session,
        &active,
        &mut inbound,
        writer,
        start,
        turn,
        ending,
    )
    .await;
}

/// How a turn ended, for [`conclude`].
struct Ending {
    status: &'static str,
    failure: Option<Value>,
    /// What the turn still writes before its terminal events.
    events: Vec<Event>,
    /// The model that answered, when the agent tells.
    model: Option<String>,
    usage: Value,
    settled_by_stop: bool,
}

/// Settles a turn: its terminal events, its run and what the agent goes on with.
#[allow(clippy::too_many_arguments)]
async fn conclude(
    providers: &Arc<Providers>,
    session: &Arc<Session>,
    active: &ActiveTurn,
    inbound: &mut mpsc::UnboundedReceiver<Inbound>,
    writer: Writer,
    mut start: TurnStart,
    turn: AcpTurn,
    ending: Ending,
) {
    let engine = providers.engine.clone();
    let Ending {
        status,
        failure,
        mut events,
        model,
        usage,
        settled_by_stop,
    } = ending;
    // The adapter's terminal provider-turn update.
    let completed_at = now_iso();
    let mut provider_turn = start.provider_turn.clone();
    provider_turn["status"] = json!(status);
    // `forkFromTurn.nativeTurnId`: the agent named this prompt, so the turn is known by that id.
    if let Some(prompt_id) = start.native_prompt_id.take() {
        provider_turn["nativeTurnRef"] =
            json!({"driver": start.started.driver, "nativeId": prompt_id, "strength": "strong"});
    }
    provider_turn["completedAt"] = json!(completed_at);
    if let Some(model) = model {
        provider_turn["model"] = json!(model);
    }
    provider_turn["turnTokenUsage"] = usage;
    let mut turn_thread = start.turn_thread.clone();
    turn_thread["updatedAt"] = json!(completed_at);
    let started = &start.started;
    let mut terminal = vec![
        started
            .tag(Event::new(
                &started.thread_id,
                "provider-turn.updated",
                &completed_at,
                provider_turn,
            ))
            .driver(Some(&started.driver)),
        started
            .tag(Event::new(
                &started.thread_id,
                "provider-thread.updated",
                &completed_at,
                turn_thread,
            ))
            .driver(Some(&started.driver)),
    ];
    if let Some(failure) = failure {
        terminal.push(turn.failure_item(failure));
    }
    let mut idle_thread = session.idle_thread.lock().await;
    *lock(&session.active) = None;
    let mut record = start.turn_thread.clone();
    if record["status"] != "error" {
        record["status"] = json!("idle");
    }
    let metadata = record["nativeMetadata"].as_object().cloned();
    let mut idle = IdleThread {
        record,
        metadata,
        last: Some(turn.ctx.clone()),
    };
    lock(&session.wake).stopped = turn.interrupted;
    let leaves_subagents =
        turn.has_running_subagents() || lock(&session.children).works_under(&session.native_id());
    session
        .left_subagents
        .store(leaves_subagents, Ordering::SeqCst);
    if let Some(live) = &session.agy {
        live.keep(turn, status == "completed");
    } else if lock(&session.wake).ends == Some(acp_wake::EndOfWork::State) {
        lock(&session.children).keep(turn, status == "completed");
    } else if status == "completed" && turn.has_running_subagents() {
        lock(&session.carried).push(turn);
    }
    let mut late = Vec::new();
    while let Ok(message) = inbound.try_recv() {
        if let Inbound::Response { id, .. } = &message {
            lock(&session.held_prompts).remove(id);
        }
        late.extend(session.idle_message(providers, &mut idle, message));
    }
    *idle_thread = Some(idle);
    if superseded(&engine, started).await {
        // The run moved to another attempt (a steering restart): only this turn ends.
        events.extend(terminal.into_iter().take(1));
        writer.finish(events, Vec::new()).await;
    } else if settled_by_stop || run_settled(&engine, &started.run_id).await {
        // The command that stopped the run already settled it and captured its checkpoint; the
        // ended turn leaves its provider thread idle (`finalProviderThreadStatus`).
        events.extend(terminal.into_iter().map(|mut event| {
            if event.kind == "provider-thread.updated" && event.payload["status"] == "active" {
                event.payload["status"] = json!("idle");
            }
            event
        }));
        writer.finish(events, Vec::new()).await;
    } else {
        events.extend(finalize(&engine, started, status, terminal).await);
        writer.finish(events, checkpoint_effects(started)).await;
    }
    if !late.is_empty()
        && let Err(error) = engine.write(late, Vec::new()).await
    {
        eprintln!("provider: failed to record an idle agent's update: {error}");
    }
    drop(idle_thread);
    let _ = active.ended.send(true);
    let generation = session.turns.load(Ordering::Relaxed);
    *lock(&session.last_activity) = tokio::time::Instant::now();
    let (providers, session) = (providers.clone(), session.clone());
    tokio::spawn(async move {
        providers.stop_idle(&session, generation).await;
    });
}

/// The thread's own picks follow a mode the agent changed during the turn, such as leaving plan
/// mode (`reportAgentModeChanges`).
async fn agent_mode_changes(
    engine: &Engine,
    session: &Session,
    started: &Started,
) -> Option<Event> {
    let mut configured = session.configured.lock().await;
    let selection = &mut configured.as_mut()?.model_selection;
    let changes = lock(&session.config).mode_changes(selection["options"].as_array()?);
    if changes.is_empty() {
        return None;
    }
    let follow = |options: &mut Value| {
        let mut followed = false;
        for option in options.as_array_mut().into_iter().flatten() {
            for (id, from, to) in &changes {
                if option["id"] == id.as_str() && option["value"] == from.as_str() {
                    option["value"] = json!(to);
                    followed = true;
                    break;
                }
            }
        }
        followed
    };
    follow(&mut selection["options"]);
    let thread_id = started.thread_id.clone();
    let mut thread = engine
        .read(move |connection| {
            read_payload(
                connection,
                "orchestration_v2_projection_threads",
                "thread_id",
                &thread_id,
            )
        })
        .await
        .ok()
        .flatten()?;
    if thread["modelSelection"]["instanceId"] != selection["instanceId"]
        || !follow(&mut thread["modelSelection"]["options"])
    {
        return None;
    }
    let now = now_iso();
    thread["updatedAt"] = json!(now);
    Some(
        started
            .tag(Event::new(
                &started.thread_id,
                "thread.model-selection-updated",
                &now,
                canonical_thread(thread),
            ))
            .driver(Some(&started.driver)),
    )
}

/// `markPromptStarted` and `steerInjection`: what a prompt's updates tell a waiting Stop or steer.
fn note_progress(active: &ActiveTurn, native_id: &str, message: &Inbound) {
    let Inbound::Notification { method, params } = message else {
        return;
    };
    if method != "session/update" || params["sessionId"].as_str() != Some(native_id) {
        return;
    }
    let update = &params["update"];
    let started = acp_kiro::starts_prompt(update);
    let steer = acp_kiro::injected_steer(update);
    if steer.is_none() && (!started || active.progress.borrow().started) {
        return;
    }
    active.progress.send_modify(|progress| {
        progress.started |= started;
        progress.injected.extend(steer.map(str::to_owned));
    });
}

/// The answer that selects an option, or none of them.
fn permission_answer(option: Option<String>) -> Value {
    match option {
        Some(option_id) => json!({"outcome": {"outcome": "selected", "optionId": option_id}}),
        None => json!({"outcome": {"outcome": "cancelled"}}),
    }
}

async fn handle_inbound(
    providers: &Providers,
    turn: &mut AcpTurn,
    active: &ActiveTurn,
    session: &Arc<Session>,
    native_id: &str,
    message: Inbound,
    emit: &impl Fn(Vec<Event>),
) {
    let client = &session.client;
    let child = match &message {
        Inbound::Notification { params, .. } => str_field(params, "sessionId").map(str::to_owned),
        _ => None,
    };
    let child = child.as_deref();
    if let Some(events) = session.child_events(providers, Some(turn), &message) {
        return emit(events);
    }
    if child.is_some_and(|child| child != native_id && !turn.runs_session(child))
        && let Some(events) = session.carried_events(&message)
    {
        return emit(events);
    }
    match message {
        Inbound::Notification { method, params } => {
            if method == "_session/retrying"
                && session.flavor.agent == "mistral-vibe"
                && child == Some(native_id)
                && let Some(detail) = str_field(&params, "detail")
            {
                let class = match str_field(&params, "category") {
                    Some("rate_limited") => "usage_limit",
                    Some("server_error" | "timed_out" | "connection") => "transport_error",
                    Some("unknown") => "provider_error",
                    _ => return,
                };
                emit(turn.on_retry(detail, class));
            } else if method == acp_copilot::SUBAGENT_ENDED {
                let events = session.end_subagent(turn, &params);
                emit(turn.without_stored_nodes(events));
            }
            if method == "session/update" {
                let events = turn.on_session_update(native_id, &params);
                emit(turn.without_stored_nodes(events));
                if turn.has_subagents()
                    && lock(&session.wake).ends == Some(acp_wake::EndOfWork::State)
                    && matches!(
                        str_field(&params["update"], "sessionUpdate"),
                        Some("tool_call" | "tool_call_update")
                    )
                {
                    emit(lock(&session.children).attach(turn, native_id));
                }
            }
        }
        Inbound::Request { id, method, params } => match method.as_str() {
            "session/request_permission" => match turn.begin_approval(id.clone(), &params) {
                Ok((pending, events)) => {
                    let request_id = str_field(&pending.request, "id")
                        .unwrap_or_default()
                        .to_owned();
                    lock(&active.pending).insert(request_id, pending);
                    emit(events);
                }
                Err(option) => {
                    let _ = client.respond(id, permission_answer(option)).await;
                }
            },
            // T3 answers for its own MCP tools, unless every action needs an approval.
            "elicitation/create"
                if params["mode"] == "form"
                    && (params["_meta"]["codex_approval_kind"] == "mcp_tool_call"
                        || id
                            .as_str()
                            .is_some_and(|id| id.starts_with("mcp_tool_call_approval_")))
                    && turn.ctx.runtime_mode != "approval-required" =>
            {
                let _ = client
                    .respond(id, json!({"action": "accept", "content": {}}))
                    .await;
            }
            "elicitation/create" => {
                match turn.begin_question(id.clone(), &params, &session.flavor.agent) {
                    Some((pending, events)) => {
                        let request_id = str_field(&pending.request, "id")
                            .unwrap_or_default()
                            .to_owned();
                        lock(&active.pending).insert(request_id, pending);
                        emit(events);
                    }
                    None => {
                        let _ = client.respond(id, json!({"action": "decline"})).await;
                    }
                }
            }
            _ => refuse_method(client, id, &method).await,
        },
        Inbound::Response { .. } | Inbound::Exited | Inbound::CaughtUp(_) => {}
    }
}

/// What a turn whose run moved to another attempt still writes: the provider thread belongs to
/// the new attempt.
pub(crate) fn superseded_events(events: Vec<Event>) -> Vec<Event> {
    let mut events = events;
    events.retain(|event| event.kind != "provider-thread.updated");
    events
}

/// Whether the run moved on to another attempt (a steering restart).
pub(crate) async fn superseded(engine: &Engine, started: &Started) -> bool {
    let run_id = started.run_id.clone();
    let attempt_id = str_field(&started.attempt, "id")
        .unwrap_or_default()
        .to_owned();
    engine
        .read(move |connection| {
            read_payload(
                connection,
                "orchestration_v2_projection_runs",
                "run_id",
                &run_id,
            )
        })
        .await
        .ok()
        .flatten()
        .is_some_and(|run| str_field(&run, "activeAttemptId") != Some(attempt_id.as_str()))
}

/// A turn whose agent the system killed for memory fails with that instead of the lost connection.
/// The turn's own failure comes last; a row the adapter wrote before it keeps what it says.
async fn tell_out_of_memory(thread_id: &str, events: &mut [Event]) {
    let is_failure = |event: &Event| {
        event.kind == "turn-item.updated"
            && event.payload["type"] == "error"
            && event.payload["status"] == "failed"
    };
    if let Some(event) = events.iter_mut().rfind(|event| is_failure(event))
        && agent_scope::oom_killed(thread_id).await
    {
        event.payload["failure"]["message"] = json!("Killed: out of memory.");
        event.payload["failure"]["code"] = json!("oom_kill");
    }
}

/// `RunExecutionService.finalizeRun` after the adapter's own terminal events (`terminal`): the
/// attempt, the interrupt result, the run and root node settle and the provider thread idles.
pub(crate) async fn finalize(
    engine: &Engine,
    started: &Started,
    status: &str,
    terminal: Vec<Event>,
) -> Vec<Event> {
    finalize_with_reason(engine, started, status, terminal, None).await
}

/// `finalize`, for a provider that says why it stopped the turn. A person's Stop has its own
/// reason, which wins.
pub(crate) async fn finalize_with_reason(
    engine: &Engine,
    started: &Started,
    status: &str,
    terminal: Vec<Event>,
    provider_reason: Option<String>,
) -> Vec<Event> {
    let mut events = terminal;
    if status == "failed" {
        tell_out_of_memory(&started.thread_id, &mut events).await;
    }
    let run_status = status;
    let settled_at = now_iso();
    let settle = |mut value: Value| {
        value["status"] = json!(run_status);
        value["completedAt"] = json!(settled_at);
        value
    };
    events.push(started.tag(Event::new(
        &started.thread_id,
        "run-attempt.updated",
        &settled_at,
        settle(started.attempt.clone()),
    )));
    if run_status == "interrupted" {
        let run_id = started.run_id.clone();
        let reason = engine
            .read(move |connection| {
                read_payload(
                    connection,
                    "orchestration_v2_projection_turn_items",
                    "turn_item_id",
                    &ids::run_signal_item(&run_id, "interrupt-request"),
                )
                .map(|item| item.and_then(|item| str_field(&item, "message").map(str::to_owned)))
            })
            .await
            .ok()
            .flatten()
            .or(provider_reason);
        events.push(started.tag(Event::new(
            &started.thread_id,
            "turn-item.updated",
            &settled_at,
            json!({
                "id": ids::run_signal_item(&started.run_id, "interrupt-result"),
                "threadId": started.thread_id,
                "runId": started.run_id,
                "nodeId": started.root_node_id,
                "providerThreadId": started.provider_thread_id,
                "providerTurnId": null,
                "nativeItemRef": null,
                "parentItemId": ids::run_signal_item(&started.run_id, "interrupt-request"),
                "ordinal": 0,
                "status": "interrupted",
                "title": "Interrupted",
                "startedAt": settled_at,
                "completedAt": settled_at,
                "updatedAt": settled_at,
                "type": "run_interrupt_result",
                "message": reason.unwrap_or_else(|| "Stopped by the provider".to_owned()),
            }),
        )));
    }
    let mut run = settle(started.run.clone());
    if let Value::Object(run) = &mut run {
        run.remove("delegatedCompletion");
    }
    events.push(started.tag(Event::new(
        &started.thread_id,
        "run.updated",
        &settled_at,
        run,
    )));
    let mut root = settle(started.root.clone());
    root["checkpointScopeId"] = or_null(&started.root, "checkpointScopeId");
    events.push(started.tag(Event::new(
        &started.thread_id,
        "node.updated",
        &settled_at,
        root,
    )));
    let mut idle = started.provider_thread.clone();
    // `finalProviderThreadStatus`: a turn whose agent broke leaves its thread in error.
    if idle["status"] != "error" {
        idle["status"] = json!("idle");
    }
    idle["updatedAt"] = json!(settled_at);
    events.push(
        Event::new(
            &started.thread_id,
            "provider-thread.updated",
            &settled_at,
            idle,
        )
        .instance(Some(&started.instance_id)),
    );
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str) -> Event {
        Event::new(
            "t",
            "node.updated",
            "2026-01-01T00:00:00.000Z",
            json!({"id": id}),
        )
    }

    #[test]
    fn coalesce_keeps_first_appearances_in_order() {
        // a1 b1 a2: b first appears between a1 and a2, so a1 survives.
        let kept = coalesce(vec![node("a"), node("b"), node("a")]);
        assert_eq!(kept.len(), 3);
        // a1 a2 b1: a1 is superseded by a2.
        let kept = coalesce(vec![node("a"), node("a"), node("b")]);
        assert_eq!(kept.len(), 2);
        // a1 b1 a2 b2: b1 then a2 — a1 kept (b first appears after it), b1 replaced by b2.
        let kept = coalesce(vec![node("a"), node("b"), node("a"), node("b")]);
        assert_eq!(kept.len(), 3);
    }

    #[test]
    fn shared_sessions_follow_the_driver() {
        assert_eq!(
            session_id_for("codex", "codex", "t1"),
            "provider-session:provider-instance:codex:shared"
        );
        assert!(
            session_id_for("claudeAgent", "claudeAgent", "t1")
                .starts_with("provider-session:provider-instance:claudeAgent:thread:t1:")
        );
    }
}
