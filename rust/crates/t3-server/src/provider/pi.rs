//! Pi sessions over `pi --mode rpc`, driven the way `packages/provider-pi`'s adapter drives them:
//! one Pi process per thread holding one native session file, `get_state` / `get_entries` to bind
//! the thread, `set_model` / `set_thinking_level` per turn and `prompt` with steer streaming. What
//! Pi sends is handled by the session's pump (`pi_pump.rs`). T3's Pi extension carries the MCP server and the runtime
//! policy's approval dialogs. The CLI is the user's own install and login.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};

use super::mcp::McpLease;
use super::pi_adapter::{self, DRIVER, PiContext, PiTurn, TreeRefs, native_ref};
use super::pi_launch::{self, RpcLaunch};
use super::pi_pump::{Control, Input, Install, Pump};
use super::pi_rpc::PiClient;
use super::{
    ProviderError, Providers, RunStartContext, START_FAILED, SteerMessage, begin_run,
    canonical_session, failed, lock, record_failed_start, run_settled, session_events,
};
use crate::agent_scope::{self, Agent};
use crate::host::local_servers::has_agent_server_for_threads;
use crate::orchestration::engine::CommitError;
use crate::orchestration::sink::Event;
use crate::orchestration::{ids, str_field};
use crate::time::now_iso;

pub(super) const PROCESS_EXITED: &str = "Pi process exited unexpectedly.";

/// `PI_REQUEST_TIMEOUT_MS`.
pub(super) const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// `PI_SESSION_TIMEOUT_MS`: lifecycle requests wait on extension hooks.
pub(super) const LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Probes and bookkeeping that must not hold a turn's end.
pub(super) const SHORT_TIMEOUT: Duration = Duration::from_secs(2);
/// `PI_IDLE_CACHE_WARMING_MS`: Pi stays up while its prompt cache is warm.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const KILL_TOLD_TIMEOUT: Duration = Duration::from_secs(5);
/// `PI_INHERIT_MODEL_SLUG`: the model Pi itself defaults to.
const INHERIT_MODEL: &str = "default";
pub(super) const THINKING_LEVELS: &[&str] =
    &["off", "minimal", "low", "medium", "high", "xhigh", "max"];
/// `PI_STANDARD_SERVICE_TIER`.
const STANDARD_SERVICE_TIER: &str = "default";
const SERVICE_TIER_COMMAND: &str = "t3-service-tier";
const MAX_EXTENSION_STATUSES: usize = 32;
const MAX_EXTENSION_STATUS_KEY_LENGTH: usize = 256;
const MAX_EXTENSION_STATUS_TEXT_LENGTH: usize = 4096;

/// `PiProviderCapabilitiesV2`.
pub fn capabilities() -> Value {
    json!({
        "approvals": {"approvalCallbacksAreLiveOnly": true, "approvalsCanOriginateFromSubagents": false,
            "approvalsHaveNativeRequestIds": true, "supportsApplyPatchApproval": false,
            "supportsCommandApproval": true, "supportsFileChangeApproval": true,
            "supportsFileReadApproval": false},
        "checkpointing": {"appCanCheckpointFilesystem": true, "providerCanReadConversationSnapshot": true,
            "providerCanRollbackConversation": true, "providerRollbackReturnsSnapshot": true,
            "supportsNestedCheckpointScopes": false},
        "context": {"acceptsDeveloperContext": false, "acceptsSyntheticUserContext": true,
            "acceptsSystemContext": false, "canConsumeHandoffSummaries": true,
            "canGenerateSummaries": false, "maxRecommendedHandoffChars": null,
            "supportsDeltaHandoff": true, "supportsFullThreadHandoff": true},
        "identity": {"nativeItemIds": "strong", "nativeRequestIds": "strong",
            "nativeThreadIds": "strong", "nativeTurnIds": "weak"},
        "planning": {"emitsPlanUpdated": false, "emitsProposedPlan": false, "emitsTodoList": false,
            "planDeltasHaveItemIds": false, "supportsStructuredQuestions": true},
        "runtimePolicy": {"enforcement": "client-boundary"},
        "sessions": {"pendingRequestsSurviveRestart": false, "supportsModelSwitchInSession": true,
            "supportsMultipleProviderThreadsPerSession": false,
            "supportsProviderSwitchingViaHandoff": true, "supportsRuntimeModeSwitchInSession": false},
        "streaming": {"emitsMessageCompleted": true, "streamsAssistantText": true,
            "streamsPlanText": false, "streamsReasoning": true, "streamsToolOutput": true},
        "subagents": {"canCloseSubagents": false, "canForkSubagentThread": false,
            "canWaitForSubagents": false, "emitsSubagentLifecycle": true,
            "exposesSubagentThreadIds": false, "supportsSubagents": true},
        "threads": {"canCreateEmptyThread": true, "canForkFromSubagentThread": false,
            "canForkFromTurn": true, "canForkThread": true, "canReadThreadSnapshot": true,
            "canRollbackThread": true, "exposesNativeThreadId": true},
        "tools": {"emitsToolCompleted": true, "emitsToolOutput": true, "emitsToolStarted": true,
            "exposesToolItemIds": true, "supportsDynamicToolCallbacks": false,
            "supportsMcpTools": true},
        "turns": {"emitsTurnCompleted": true, "emitsTurnStarted": true, "exposesNativeTurnId": false,
            "supportsActiveSteering": true, "supportsInterrupt": true, "supportsNativeResume": false,
            "supportsQueuedMessages": true, "supportsSteeringByInterruptRestart": false,
            "terminalStatusQuality": "strong"},
    })
}

/// What the session last told Pi, and Pi's own defaults (`applySelection`'s state).
#[derive(Default)]
struct Selection {
    applied_model: Option<String>,
    applied_thinking: Option<String>,
    applied_session_name: Option<String>,
    baseline_model: Option<(String, String)>,
    baseline_thinking: Option<String>,
    discovered: Option<Vec<Value>>,
    windows: HashMap<String, i64>,
    context_window: Option<i64>,
    service_tier_may_be_set: bool,
}

impl Selection {
    /// `rememberModelContextWindow`.
    fn remember(&mut self, model: &Value) -> Option<i64> {
        let provider = str_field(model, "provider")?;
        let id = str_field(model, "id")?;
        let window = model["contextWindow"]
            .as_f64()
            .map(|n| n.trunc() as i64)
            .filter(|n| *n > 0)?;
        self.windows.insert(format!("{provider}/{id}"), window);
        Some(window)
    }

    fn find_reported(&self, slug: &str) -> Option<(String, String)> {
        find_reported(slug, self.discovered.iter().flatten())
    }

    fn resolve(&self, slug: &str) -> Option<(String, String)> {
        resolve_slug(slug, self.discovered.iter().flatten())
    }
}

/// `resolvePiModelSlug`: the provider and model a slug names, as Pi reported them if it did.
pub(super) fn resolve_slug<'a>(
    slug: &str,
    reported: impl Iterator<Item = &'a Value>,
) -> Option<(String, String)> {
    find_reported(slug, reported).or_else(|| {
        let (provider, model) = slug.split_once('/')?;
        (!provider.is_empty() && !model.is_empty()).then(|| (provider.to_owned(), model.to_owned()))
    })
}

fn find_reported<'a>(
    slug: &str,
    mut reported: impl Iterator<Item = &'a Value>,
) -> Option<(String, String)> {
    reported.find_map(|model| {
        let provider = str_field(model, "provider")?;
        let id = str_field(model, "id")?;
        (format!("{provider}/{id}") == slug).then(|| (provider.to_owned(), id.to_owned()))
    })
}

/// Work Pi started by itself, which a run was asked for.
pub(super) struct OfferedWake(pub std::sync::Weak<PiSession>);

#[async_trait::async_trait]
impl super::continuations::Waiting for OfferedWake {
    async fn dispatch(
        &self,
        dispatch: futures_util::future::BoxFuture<'_, Result<i64, CommitError>>,
    ) -> Option<Result<i64, CommitError>> {
        let (reply, waits) = oneshot::channel();
        let _ = self.0.upgrade()?.control.send(Control::WakeWaits(reply));
        if waits.await == Ok(true) {
            Some(dispatch.await)
        } else {
            None
        }
    }

    async fn clear(&self) {
        if let Some(session) = self.0.upgrade() {
            let _ = session.control.send(Control::RefuseWake);
        }
    }
}

pub struct PiSession {
    pub(super) id: String,
    pub(super) instance_id: String,
    pub(super) client: Arc<PiClient>,
    pub(super) control: mpsc::UnboundedSender<Control>,
    pub(super) thread_id: String,
    pub(super) cwd: String,
    pub(super) compaction: super::pi_compaction::Bridge,
    pub(super) payload: Mutex<Value>,
    selection: tokio::sync::Mutex<Selection>,
    /// The session file Pi has open (`nativeThreadRef`).
    pub(super) native_thread_id: Mutex<String>,
    pub(super) provider_thread_id: Mutex<Option<String>>,
    /// `lastKnownLeaf` and `leafCursorStale`.
    leaf: Mutex<(Option<String>, bool)>,
    /// A rewind moved Pi to another file, so the next turn binds the thread again.
    rebind: AtomicBool,
    /// The provider thread id a native fork registered, which names its turns until the thread
    /// is bound again.
    fork_thread_id: Mutex<Option<String>>,
    turns: AtomicU64,
    pub(super) mcp: Mutex<Option<McpLease>>,
    /// Pi holds the thread's file.
    pub(super) registered: AtomicBool,
    /// A turn runs, or Pi still works for one that ended.
    pub(super) working: AtomicBool,
    /// T3 asked Pi to exit (`stopRequested`).
    pub(super) stop_requested: AtomicBool,
    /// A force stop kills the process, and settles the run once `end_told` flips.
    pub(super) killed: AtomicBool,
    pub(super) end_told: tokio::sync::watch::Sender<bool>,
    pub(super) gone: AtomicBool,
    /// The exit is recorded.
    pub(super) ended: tokio::sync::watch::Sender<bool>,
}

#[derive(Default)]
pub struct Sessions {
    by_session: tokio::sync::Mutex<HashMap<String, Arc<PiSession>>>,
}

impl Sessions {
    /// The sessions with work that outlives its turn (`hasPendingBackgroundWork`).
    pub async fn busy_ids(&self) -> Vec<String> {
        self.by_session
            .lock()
            .await
            .iter()
            .filter(|(_, session)| session.working.load(Ordering::SeqCst))
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub async fn respond(
        &self,
        provider_session_id: &str,
        request_id: &str,
        decision: Option<&str>,
        answers: Option<&Map<String, Value>>,
    ) -> Result<bool, ProviderError> {
        let Some(session) = self
            .by_session
            .lock()
            .await
            .get(provider_session_id)
            .cloned()
        else {
            return Ok(false);
        };
        let (reply, answered) = oneshot::channel();
        let _ = session.control.send(Control::Respond {
            request_id: request_id.to_owned(),
            decision: decision.map(str::to_owned),
            answers: answers.cloned(),
            reply,
        });
        answered
            .await
            .unwrap_or_else(|_| Err(format!("No pending Pi extension request {request_id}")))
            .map_err(failed)?;
        Ok(true)
    }

    /// Returns once a session that had something to stop ended and its exit is recorded.
    pub async fn interrupt(&self, provider_session_id: &str, provider_turn_id: &str) -> bool {
        let Some(session) = self
            .by_session
            .lock()
            .await
            .get(provider_session_id)
            .cloned()
        else {
            return false;
        };
        let (reply, stopping) = oneshot::channel();
        let _ = session.control.send(Control::Stop {
            turn_id: provider_turn_id.to_owned(),
            reply,
        });
        if stopping.await == Ok(true) {
            session.wait_ended().await;
        }
        true
    }

    pub(super) async fn forget(&self, session: &Arc<PiSession>) {
        let mut sessions = self.by_session.lock().await;
        if sessions
            .get(&session.id)
            .is_some_and(|live| Arc::ptr_eq(live, session))
        {
            sessions.remove(&session.id);
        }
    }

    /// The session unless it is ending, which this waits for.
    async fn usable(&self, provider_session_id: &str) -> Option<Arc<PiSession>> {
        let session = self
            .by_session
            .lock()
            .await
            .get(provider_session_id)
            .cloned()?;
        if session.stop_requested.load(Ordering::SeqCst) {
            session.wait_ended().await;
        }
        (!session.gone.load(Ordering::SeqCst)).then_some(session)
    }

    pub(super) async fn of_provider_thread(&self, id: &str) -> Option<Arc<PiSession>> {
        self.by_session
            .lock()
            .await
            .values()
            .find(|session| lock(&session.provider_thread_id).as_deref() == Some(id))
            .cloned()
    }

    /// Sessions whose process is still up (`providerSessions.get`).
    pub async fn live_ids(&self) -> Vec<String> {
        self.by_session
            .lock()
            .await
            .iter()
            .filter(|(_, session)| !session.gone.load(Ordering::SeqCst))
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// `steerTurn`: a `prompt` with `streamingBehavior: "steer"` queues the message into the
    /// running turn; `/compact` runs Pi's compaction instead. `None` when the session is not Pi's.
    pub async fn steer(
        &self,
        provider_session_id: &str,
        provider_turn_id: &str,
        message: &SteerMessage,
        attachments_dir: &Path,
    ) -> Option<Result<(), String>> {
        let session = self
            .by_session
            .lock()
            .await
            .get(provider_session_id)
            .cloned()?;
        let input = match compact_command(&message.text) {
            Some(record) => Input::Compact(record),
            None => {
                let images =
                    match super::attachments::pi_images(attachments_dir, &message.attachments) {
                        Ok(images) => images,
                        Err(error) => return Some(Err(error)),
                    };
                Input::Prompt(prompt_record(
                    &super::attachments::text_with_paths(
                        &message.text,
                        &message.attachments,
                        attachments_dir,
                    ),
                    images,
                ))
            }
        };
        let (reply, sent) = oneshot::channel();
        let _ = session.control.send(Control::Steer {
            turn_id: provider_turn_id.to_owned(),
            message_id: message.message_id.clone(),
            input,
            reply,
        });
        Some(
            sent.await
                .unwrap_or_else(|_| Err(format!("Pi turn {provider_turn_id} is not active"))),
        )
    }

    /// Server shutdown: every Pi exits; the stopped records come from `Orchestrator::shutdown`.
    pub async fn shutdown(&self) {
        let sessions: Vec<Arc<PiSession>> = self
            .by_session
            .lock()
            .await
            .drain()
            .map(|(_, session)| session)
            .collect();
        futures_util::future::join_all(sessions.iter().map(|session| session.close())).await;
    }

    /// `closeInstance`: the instance's Pi processes exit; their ids, for the release records.
    pub async fn release_instance(&self, instance_id: &str) -> Vec<String> {
        let taken: Vec<(String, Arc<PiSession>)> = {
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
        futures_util::future::join_all(taken.iter().map(|(_, session)| session.close())).await;
        taken.into_iter().map(|(id, _)| id).collect()
    }

    /// A force stop is about to kill these sessions' processes.
    pub async fn expect_kill(&self, provider_session_ids: &[String]) -> Vec<Arc<PiSession>> {
        let sessions = self.by_session.lock().await;
        let taken: Vec<_> = provider_session_ids
            .iter()
            .filter_map(|id| sessions.get(id).cloned())
            .collect();
        for session in &taken {
            session.killed.store(true, Ordering::SeqCst);
        }
        taken
    }

    /// `provider-session.detach`: a Pi session serves one thread.
    pub async fn detach(&self, provider_session_id: &str) -> bool {
        let Some(session) = self.by_session.lock().await.remove(provider_session_id) else {
            return false;
        };
        session.close().await;
        true
    }
}

/// How this instance starts Pi.
pub(super) struct LaunchSettings {
    pub binary: String,
    pub launch_args: Vec<String>,
    pub env: Vec<(String, String)>,
}

pub(super) fn launch_settings(
    providers: &Providers,
    instance_id: &str,
) -> Result<LaunchSettings, String> {
    let instance = super::instance_entry(&providers.engine().config, instance_id);
    let config = &instance["config"];
    Ok(LaunchSettings {
        binary: str_field(config, "binaryPath")
            .filter(|path| !path.trim().is_empty())
            .unwrap_or("pi")
            .to_owned(),
        launch_args: pi_launch::resolve_launch_args(
            str_field(config, "launchArgs").unwrap_or_default(),
        )?,
        env: super::acp_flavor::instance_env(&instance),
    })
}

/// `rollbackThread`: opens the session when it is not live, then rewinds it.
pub(super) async fn rollback_thread(
    providers: &Arc<Providers>,
    target: &super::rollback::RollbackTarget<'_>,
    start: RunStartContext,
    provider_session_id: &str,
) -> Result<(Vec<Event>, Value), ProviderError> {
    let session = match providers.pi.usable(provider_session_id).await {
        Some(session) => session,
        None => open_session(providers, &start, provider_session_id, None).await?,
    };
    let mut events = Vec::new();
    if !target.rewind {
        return Ok((events, target.provider_thread.clone()));
    }
    let generation = session.turns.fetch_add(1, Ordering::SeqCst) + 1;
    let (moved, snapshot) = super::pi_history::rollback(providers, &session, target)
        .await
        .map_err(failed)?;
    events.extend(moved);
    session.rebind.store(true, Ordering::SeqCst);
    schedule_idle_stop(providers.clone(), session, generation);
    Ok((events, snapshot))
}

impl PiSession {
    /// Holds the session for a rewind.
    pub(super) async fn begin_rewind(&self) -> Result<(), String> {
        let (reply, held) = oneshot::channel();
        let _ = self.control.send(Control::Rewind(reply));
        held.await
            .unwrap_or_else(|_| Err("Pi transport closed during rollback".into()))
    }

    /// The rewind is over; `moved` when Pi holds another file now.
    pub(super) async fn end_rewind(&self, moved: bool) -> Vec<Event> {
        let (reply, statuses) = oneshot::channel();
        let _ = self.control.send(Control::Rewound { moved, reply });
        statuses.await.unwrap_or_default()
    }

    /// The session now holds another file: what the last one was set up with is gone.
    pub(super) async fn moved_to(&self, file: &str, leaf: Option<String>, leaf_unknown: bool) {
        *lock(&self.native_thread_id) = file.to_owned();
        *lock(&self.leaf) = (leaf, leaf_unknown);
        let mut selection = self.selection.lock().await;
        selection.applied_model = None;
        selection.applied_thinking = None;
        selection.applied_session_name = None;
    }

    /// Extensions announce their statuses again for the new session.
    pub(super) fn replace_statuses(&self, records: &[Value]) -> Vec<Event> {
        let before = lock(&self.payload)["extensionStatuses"].clone();
        lock(&self.payload)["extensionStatuses"] = json!([]);
        for record in records {
            self.extension_status(record);
        }
        if lock(&self.payload)["extensionStatuses"] == before {
            Vec::new()
        } else {
            vec![self.update(|_| {})]
        }
    }

    /// Bounded: a process that outlives its kill must not hold the thread.
    async fn wait_ended(&self) {
        let mut ended = self.ended.subscribe();
        let _ = tokio::time::timeout(Duration::from_secs(10), ended.wait_for(|ended| *ended)).await;
    }

    /// Waits until the killed Pi told its end; its turn goes on once the force stop settled the
    /// run.
    pub(super) async fn after_kill(&self, killed: bool) {
        if !killed {
            self.killed.store(false, Ordering::SeqCst);
            return;
        }
        let mut told = self.end_told.subscribe();
        let _ = tokio::time::timeout(KILL_TOLD_TIMEOUT, told.wait_for(|told| *told)).await;
    }

    pub(super) async fn close(&self) {
        self.stop_requested.store(true, Ordering::SeqCst);
        self.gone.store(true, Ordering::SeqCst);
        self.client.terminate().await;
        lock(&self.mcp).take();
    }

    /// The session record with `patch` applied, as a `provider-session.updated`.
    fn update(&self, patch: impl FnOnce(&mut Value)) -> Event {
        let now = now_iso();
        let payload = {
            let mut payload = lock(&self.payload);
            patch(&mut payload);
            payload["updatedAt"] = json!(now);
            payload.clone()
        };
        let instance = str_field(&payload, "providerInstanceId")
            .unwrap_or_default()
            .to_owned();
        Event::new(
            &self.thread_id,
            "provider-session.updated",
            &now,
            canonical_session(payload),
        )
        .driver(Some(DRIVER))
        .instance(Some(&instance))
    }

    pub(super) fn exit_event(&self, error: &str) -> Event {
        self.update(|payload| {
            payload["status"] = json!("error");
            payload["lastError"] = json!(error);
            payload["extensionStatuses"] = json!([]);
        })
    }

    pub(super) fn status_event(&self, status: &str, last_error: Option<&str>) -> Event {
        self.update(|payload| {
            payload["status"] = json!(status);
            payload["lastError"] = json!(last_error);
            if status == "stopped" {
                payload["extensionStatuses"] = json!([]);
            }
        })
    }

    pub(super) async fn request(&self, record: Value, timeout: Duration) -> Result<Value, String> {
        self.client.request(record, timeout).await
    }

    /// `discoverModels`.
    async fn discover(&self, selection: &mut Selection) {
        if let Ok(data) = self
            .request(json!({"type": "get_available_models"}), REQUEST_TIMEOUT)
            .await
            && let Some(models) = data["models"].as_array()
        {
            for model in models {
                selection.remember(model);
            }
            selection.discovered = Some(models.clone());
        }
    }

    /// `applySelection`: Pi's model, thinking level and service tier for this turn. `true` when
    /// the session's model changed.
    async fn apply_selection(&self, start: &RunStartContext) -> Result<bool, String> {
        let model = start.model();
        let thinking = start.model_option("thinking").and_then(Value::as_str);
        let mut selection = self.selection.lock().await;
        let cached = model != INHERIT_MODEL && selection.applied_model.as_deref() == Some(model);
        let mut drifted = false;
        if cached || (thinking.is_some() && thinking == selection.applied_thinking.as_deref()) {
            let state = self
                .request(json!({"type": "get_state"}), REQUEST_TIMEOUT)
                .await?;
            let reported = |key: &str| {
                str_field(&state["model"], key)
                    .unwrap_or("undefined")
                    .to_owned()
            };
            let pi_model = format!("{}/{}", reported("provider"), reported("id"));
            drifted = cached && selection.applied_model.as_deref() != Some(pi_model.as_str());
            selection.applied_thinking = str_field(&state, "thinkingLevel").map(str::to_owned);
        }
        let mut changed = false;
        if model == INHERIT_MODEL {
            if selection.applied_model.is_some()
                && let Some((provider, model_id)) = selection.baseline_model.clone()
            {
                let restored = self
                    .request(
                        json!({"type": "set_model", "provider": provider, "modelId": model_id}),
                        LIFECYCLE_TIMEOUT,
                    )
                    .await?;
                selection.applied_thinking = None;
                selection.context_window = selection.remember(&restored);
                selection.applied_model = None;
                changed = true;
            }
            if thinking.is_none()
                && let Some(baseline) = selection.baseline_thinking.clone()
                && selection.applied_thinking.as_deref() != Some(baseline.as_str())
            {
                self.request(
                    json!({"type": "set_thinking_level", "level": baseline}),
                    REQUEST_TIMEOUT,
                )
                .await?;
                selection.applied_thinking = Some(baseline);
            }
        } else if drifted || selection.applied_model.as_deref() != Some(model) {
            // Extensions and models.json edits can add providers after the first discovery.
            if selection.find_reported(model).is_none() {
                self.discover(&mut selection).await;
            }
            let (provider, model_id) = selection
                .resolve(model)
                .ok_or_else(|| format!("Pi model '{model}' must use provider/model format"))?;
            let selected = self
                .request(
                    json!({"type": "set_model", "provider": provider, "modelId": model_id}),
                    LIFECYCLE_TIMEOUT,
                )
                .await?;
            // Pi resets thinking to the target model's default on set_model.
            selection.applied_thinking = None;
            selection.context_window = selection.remember(&selected);
            selection.applied_model = Some(model.to_owned());
            changed = true;
        }
        if let Some(thinking) = thinking
            && selection.applied_thinking.as_deref() != Some(thinking)
            && THINKING_LEVELS.contains(&thinking)
        {
            self.request(
                json!({"type": "set_thinking_level", "level": thinking}),
                REQUEST_TIMEOUT,
            )
            .await?;
            selection.applied_thinking = Some(thinking.to_owned());
        }
        let tier = start
            .model_option("serviceTier")
            .and_then(Value::as_str)
            .filter(|tier| *tier != STANDARD_SERVICE_TIER);
        if tier.is_some() || selection.service_tier_may_be_set {
            selection.service_tier_may_be_set = true;
            let message = format!("/{SERVICE_TIER_COMMAND} {}", tier.unwrap_or_default());
            let result = self
                .request(
                    json!({"type": "prompt", "message": message.trim_end()}),
                    REQUEST_TIMEOUT,
                )
                .await?;
            if let Some(disposition) = str_field(&result, "disposition")
                && disposition != "handled"
            {
                return Err("T3 Code's Pi extension did not apply the service tier".into());
            }
            selection.service_tier_may_be_set = tier.is_some();
        }
        Ok(changed)
    }

    /// `captureTurnTreeRefs`.
    pub(super) async fn capture_tree_refs(&self, timeout: Duration) -> Option<TreeRefs> {
        let (previous, stale) = lock(&self.leaf).clone();
        let full = stale || previous.is_none();
        let mut record = json!({"type": "get_entries"});
        if !full && let Some(since) = &previous {
            record["since"] = json!(since);
        }
        let listing = self.request(record, timeout).await.ok();
        let mut refs = listing
            .as_ref()
            .and_then(|listing| pi_adapter::tree_refs(listing, previous.as_deref(), stale));
        if let (Some(listing), Some(previous)) = (listing, &previous)
            && refs.as_ref().is_some_and(|refs| refs.is_rewound)
        {
            // What was read ends at the old leaf; the way back needs the whole tree.
            let tree = if full {
                Some(listing)
            } else {
                let record = json!({"type": "get_entries"});
                self.request(record, timeout).await.ok()
            };
            match (&mut refs, tree) {
                (Some(refs), Some(tree)) => {
                    refs.retained = pi_adapter::retained_turns(&tree, previous);
                }
                _ => refs = None,
            }
        }
        match &refs {
            Some(refs) => *lock(&self.leaf) = (refs.leaf_id.clone(), false),
            None => lock(&self.leaf).1 = true,
        }
        refs
    }

    /// `adoptLiveSessionFile`: extensions can move Pi to another session file.
    pub(super) fn adopt_session_file(&self, state: &Value) {
        if let Some(file) = str_field(state, "sessionFile") {
            *lock(&self.native_thread_id) = resolve(&self.cwd, file);
        }
    }

    /// `updateExtensionStatus`: the extension's footer statuses on the session record.
    pub(super) fn extension_status(&self, event: &Value) -> Option<Event> {
        let key = str_field(event, "statusKey")?;
        if key.trim().is_empty() || key.encode_utf16().count() > MAX_EXTENSION_STATUS_KEY_LENGTH {
            return None;
        }
        let raw = &event["statusText"];
        if !raw.is_null() && !raw.is_string() {
            return None;
        }
        let text: String = raw
            .as_str()
            .map(|text| {
                let stripped = strip_ansi(
                    &text
                        .chars()
                        .take(MAX_EXTENSION_STATUS_TEXT_LENGTH * 4)
                        .collect::<String>(),
                );
                stripped
                    .chars()
                    .map(|c| if c.is_control() { ' ' } else { c })
                    .collect::<String>()
                    .trim()
                    .chars()
                    .take(MAX_EXTENSION_STATUS_TEXT_LENGTH)
                    .collect()
            })
            .unwrap_or_default();
        let statuses: Vec<Value> = lock(&self.payload)["extensionStatuses"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let index = statuses.iter().position(|status| status["key"] == key);
        let unchanged = match index {
            None => text.is_empty() || statuses.len() >= MAX_EXTENSION_STATUSES,
            Some(at) => statuses[at]["text"] == text.as_str(),
        };
        if unchanged {
            return None;
        }
        let next: Vec<Value> = if text.is_empty() {
            statuses.into_iter().filter(|s| s["key"] != key).collect()
        } else if index.is_none() {
            let mut next = statuses;
            next.push(json!({"key": key, "text": text}));
            next
        } else {
            statuses
                .into_iter()
                .map(|s| {
                    if s["key"] == key {
                        json!({"key": key, "text": text})
                    } else {
                        s
                    }
                })
                .collect()
        };
        Some(self.update(|payload| payload["extensionStatuses"] = Value::Array(next)))
    }
}

/// `NodeUtil.stripVTControlCharacters` for the escapes terminals use.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' || c == '\u{9b}' {
            if c == '\u{1b}' && chars.peek() == Some(&']') {
                // OSC: until BEL or ST.
                for next in chars.by_ref() {
                    if next == '\u{7}' || next == '\u{9c}' {
                        break;
                    }
                    if next == '\u{1b}' {
                        chars.next();
                        break;
                    }
                }
                continue;
            }
            if c == '\u{1b}' && chars.peek() == Some(&'[') {
                chars.next();
            }
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// A relative `sessionFile` (a relative `--session-dir`) is relative to Pi's cwd.
pub(super) fn resolve(cwd: &str, file: &str) -> String {
    let path = Path::new(file);
    if path.is_absolute() {
        file.to_owned()
    } else {
        Path::new(cwd).join(path).display().to_string()
    }
}

/// `sessionHeaderNamesCwd`: a session file from another cwd must not be spawned on directly.
pub(super) fn session_header_names_cwd(file: &str, cwd: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(file) else {
        return true;
    };
    let Some(header) = text.lines().next() else {
        return true;
    };
    let Some(session_cwd) = serde_json::from_str::<Value>(header)
        .ok()
        .and_then(|header| str_field(&header, "cwd").map(str::to_owned))
    else {
        return true;
    };
    session_cwd == cwd
        || std::fs::canonicalize(cwd).is_ok_and(|real| Path::new(&session_cwd) == real)
}

/// `parsePiCompactCommand`.
fn compact_command(text: &str) -> Option<Value> {
    let trimmed = text.trim();
    let rest = trimmed.strip_prefix("/compact")?;
    if rest.is_empty() {
        return Some(json!({"type": "compact"}));
    }
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let instructions = rest.trim();
    Some(if instructions.is_empty() {
        json!({"type": "compact"})
    } else {
        json!({"type": "compact", "customInstructions": instructions})
    })
}

fn prompt_record(message: &str, images: Vec<Value>) -> Value {
    let mut record = json!({"type": "prompt", "message": message, "streamingBehavior": "steer"});
    if !images.is_empty() {
        record["images"] = json!(images);
    }
    record
}

/// Opens Pi for this thread, tells the thread and binds its session file (`openSession` +
/// `registerThread`).
async fn open_session(
    providers: &Arc<Providers>,
    start: &RunStartContext,
    provider_session_id: &str,
    fork: Option<&super::native_fork::NativeFork>,
) -> Result<Arc<PiSession>, ProviderError> {
    if start.interaction_mode == "plan" {
        return Err(failed("Pi does not support dedicated Plan mode"));
    }
    let _installed = providers.installations.hold(start.instance_id()).await;
    if let Some(broken) = providers.status.refuse_broken(start.instance_id()).await {
        return Err(ProviderError::Known(broken));
    }
    let settings = launch_settings(providers, start.instance_id()).map_err(failed)?;
    let unopened = |error: String| {
        super::open_failure(DRIVER, provider_session_id, ProviderError::Failed(error))
    };
    // The permission hook rides in the extension even without MCP, or Supervised is unrestricted.
    let extension = pi_launch::materialize_extension(&providers.engine().config.caches_dir())
        .map_err(|error| unopened(format!("Failed to write T3 Code's Pi extension: {error}")))?;
    let extension = extension.display().to_string();
    let mut resume_id = start.provider_thread["nativeThreadRef"]["nativeId"]
        .as_str()
        .map(str::to_owned);
    let initial_session = resume_id
        .clone()
        .filter(|file| session_header_names_cwd(file, &start.cwd));
    let prepared = start.prepare_mcp(providers, false).await;
    let lease = prepared
        .as_ref()
        .map(|(credential, _)| providers.mcp.hold(credential));
    let built = RpcLaunch {
        launch_args: &settings.launch_args,
        mcp: prepared.as_ref().map(|(credential, _)| credential),
        extension_path: Some(&extension),
        session_path: initial_session.as_deref(),
        runtime_mode: Some(&start.runtime_mode),
        ..Default::default()
    }
    .build();
    let mut env = settings.env;
    env.push(("T3CODE_THREAD_ID".into(), start.thread_id.clone()));
    env.extend(built.env);
    let agent = Agent {
        thread_id: Some(&start.thread_id),
        ..Agent::named("pi")
    };
    let launch = agent_scope::wrap(&agent, &settings.binary, &built.args, &env).await;
    let (client, inbound) = PiClient::spawn(
        &launch.command,
        &launch.args,
        &PathBuf::from(&start.cwd),
        &env,
        &built.env_remove,
        launch.unit,
    )
    .map_err(|error| unopened(format!("Failed to start Pi: {error}")))?;
    let now = now_iso();
    let (control, controls) = mpsc::unbounded_channel();
    let session = Arc::new(PiSession {
        id: provider_session_id.to_owned(),
        instance_id: start.instance_id().to_owned(),
        client,
        control,
        thread_id: start.thread_id.clone(),
        cwd: start.cwd.clone(),
        compaction: Default::default(),
        payload: Mutex::new(json!({
            "id": provider_session_id,
            "driver": DRIVER,
            "providerInstanceId": start.instance_id(),
            "status": "ready",
            "cwd": start.cwd,
            "model": start.model(),
            "capabilities": capabilities(),
            "extensionStatuses": [],
            "createdAt": now,
            "updatedAt": now,
            "lastError": null,
        })),
        selection: tokio::sync::Mutex::new(Selection::default()),
        native_thread_id: Mutex::new(String::new()),
        provider_thread_id: Mutex::new(str_field(&start.provider_thread, "id").map(str::to_owned)),
        leaf: Mutex::new((None, false)),
        rebind: AtomicBool::new(false),
        fork_thread_id: Mutex::new(None),
        turns: AtomicU64::new(0),
        mcp: Mutex::new(lease),
        registered: AtomicBool::new(false),
        working: AtomicBool::new(false),
        stop_requested: AtomicBool::new(false),
        killed: AtomicBool::new(false),
        end_told: tokio::sync::watch::Sender::new(false),
        gone: AtomicBool::new(false),
        ended: tokio::sync::watch::Sender::new(false),
    });
    let pump = Pump::new(providers.clone(), session.clone(), inbound, controls);
    tokio::spawn(pump.run());
    // A hook can ask the user while the thread is bound, so the session is known before.
    providers
        .pi
        .by_session
        .lock()
        .await
        .insert(provider_session_id.to_owned(), session.clone());
    let payload = canonical_session(lock(&session.payload).clone());
    let mut attached = session_events(
        &start.thread_id,
        DRIVER,
        start.instance_id(),
        &payload,
        true,
    );
    // A Pi replacing one that could not load the thread serves the session already attached.
    attached.truncate(usize::from(!start.recover));
    providers
        .engine()
        .write(attached, Vec::new())
        .await
        .map_err(|error| failed(error.to_string()))?;
    if let Some(fork) = fork {
        match super::pi_history::fork_session(providers, start.instance_id(), &start.cwd, fork)
            .await
        {
            Ok(file) => resume_id = Some(file),
            Err(error) => {
                providers.pi.forget(&session).await;
                session.close().await;
                return Err(failed(error));
            }
        }
    }
    match register_thread(providers, &session, start, resume_id).await {
        Ok(()) => {
            session.registered.store(true, Ordering::SeqCst);
            Ok(session)
        }
        Err(error) => {
            let died = session.client.exited().await;
            providers.pi.forget(&session).await;
            session.close().await;
            let failure = start.load_failure(error);
            if !matches!(failure, ProviderError::ResumeLost(_)) {
                let mut events = Vec::new();
                if died {
                    events.push(session.status_event("error", Some(PROCESS_EXITED)));
                    events.push(session.status_event("error", Some(super::failure::STREAM_CLOSED)));
                } else {
                    events.push(session.status_event("stopped", None));
                }
                let _ = providers.engine().write(events, Vec::new()).await;
            }
            Err(failure)
        }
    }
}

/// `registerThread` for a fresh process: bind (or switch to) the thread's session file, read
/// Pi's defaults and models, and take the branch's leaf as the first turn boundary.
async fn register_thread(
    providers: &Providers,
    session: &PiSession,
    start: &RunStartContext,
    resume_id: Option<String>,
) -> Result<(), String> {
    session.compaction.forget_point();
    let mut state = if resume_id.is_some() {
        Some(
            session
                .request(json!({"type": "get_state"}), LIFECYCLE_TIMEOUT)
                .await?,
        )
    } else {
        None
    };
    if let Some(resume) = &resume_id {
        let live = state
            .as_ref()
            .and_then(|state| str_field(state, "sessionFile"))
            .map(|file| resolve(&start.cwd, file));
        if live.as_deref() != Some(resolve(&start.cwd, resume).as_str()) {
            let sent =
                super::pi_history::file_in_cwd(providers, start.instance_id(), &start.cwd, resume)
                    .await?;
            {
                let mut selection = session.selection.lock().await;
                selection.applied_model = None;
                selection.applied_thinking = None;
                selection.applied_session_name = None;
                selection.baseline_model = None;
                selection.baseline_thinking = None;
            }
            let engine = providers.engine();
            let phase = |phase: Option<&str>| {
                session.update(|payload| match phase {
                    Some(phase) => payload["startupPhase"] = json!(phase),
                    None => {
                        if let Some(fields) = payload.as_object_mut() {
                            fields.remove("startupPhase");
                        }
                    }
                })
            };
            let _ = engine.write(vec![phase(Some("resume"))], Vec::new()).await;
            let switched = session
                .request(
                    json!({"type": "switch_session", "sessionPath": sent}),
                    LIFECYCLE_TIMEOUT,
                )
                .await;
            let _ = engine.write(vec![phase(None)], Vec::new()).await;
            if switched?["cancelled"] == true {
                return Err("A Pi extension cancelled the session switch".into());
            }
            state = None;
        }
    }
    let state = match state {
        Some(state) => state,
        None => {
            session
                .request(json!({"type": "get_state"}), REQUEST_TIMEOUT)
                .await?
        }
    };
    {
        let mut selection = session.selection.lock().await;
        if selection.discovered.is_none() {
            session.discover(&mut selection).await;
        }
        selection.context_window = selection.remember(&state["model"]);
        // Our own choices never become Pi's defaults.
        if selection.baseline_model.is_none()
            && selection.applied_model.is_none()
            && let (Some(provider), Some(model)) = (
                str_field(&state["model"], "provider"),
                str_field(&state["model"], "id"),
            )
        {
            selection.baseline_model = Some((provider.to_owned(), model.to_owned()));
        }
        if selection.baseline_thinking.is_none() && selection.applied_thinking.is_none() {
            selection.baseline_thinking = str_field(&state, "thinkingLevel").map(str::to_owned);
            selection.applied_thinking = selection.baseline_thinking.clone();
        }
    }
    let file = str_field(&state, "sessionFile")
        .ok_or_else(|| "get_state returned no persisted sessionFile".to_owned())?;
    *lock(&session.native_thread_id) = resolve(&start.cwd, file);
    let baseline = session
        .request(json!({"type": "get_entries"}), REQUEST_TIMEOUT)
        .await
        .ok();
    *lock(&session.leaf) = (
        baseline
            .as_ref()
            .and_then(|entries| str_field(entries, "leafId").map(str::to_owned)),
        baseline.is_none(),
    );
    Ok(())
}

/// The `provider-turn.start` effect for a Pi run.
pub(crate) async fn start_turn(
    providers: &Arc<Providers>,
    mut start: RunStartContext,
    run_id: &str,
) -> Result<(), ProviderError> {
    if start.interaction_mode == "plan" {
        return Err(failed("Pi does not support dedicated Plan mode"));
    }
    if start.recover {
        start.provider_thread["nativeConversationHeadRef"] = Value::Null;
    }
    let instance_id = start.instance_id().to_owned();
    let provider_session_id = str_field(&start.provider_thread, "providerSessionId")
        .map(str::to_owned)
        .unwrap_or_else(|| ids::provider_session(&instance_id, &start.thread_id));
    let live = providers.pi.usable(&provider_session_id).await;
    let mut forked = None;
    let session = match live {
        Some(session) => {
            if session.rebind.swap(false, Ordering::SeqCst) {
                lock(&session.fork_thread_id).take();
                let resume = start.provider_thread["nativeThreadRef"]["nativeId"]
                    .as_str()
                    .map(str::to_owned);
                if let Err(error) = register_thread(providers, &session, &start, resume).await {
                    providers.pi.forget(&session).await;
                    session.close().await;
                    return Err(start.load_failure(error));
                }
            }
            session
        }
        None => {
            let fork = start
                .native_fork
                .clone()
                .filter(|_| start.provider_thread["nativeThreadRef"].is_null());
            let mut opened = None;
            if let Some(fork) = fork {
                let mut failure = None;
                if fork.eligible {
                    match open_session(providers, &start, &provider_session_id, Some(&fork)).await {
                        Ok(session) => opened = Some(session),
                        Err(error) => {
                            let message = format!(
                                "Failed to fork {DRIVER} provider thread {}.",
                                str_field(&fork.source_provider_thread, "id").unwrap_or_default()
                            );
                            if start.will_retry {
                                return Err(failed(format!("{message} {error}")));
                            }
                            eprintln!(
                                "provider: Starting a native fork in a fresh native session: {error}"
                            );
                            failure = Some(message);
                        }
                    }
                }
                if opened.is_some() {
                    forked = Some(fork);
                } else {
                    providers
                        .native_fork_fallback(&mut start, &fork, failure)
                        .await?;
                }
            }
            match opened {
                Some(session) => session,
                None => open_session(providers, &start, &provider_session_id, None).await?,
            }
        }
    };
    let generation = session.turns.fetch_add(1, Ordering::SeqCst) + 1;
    if super::background_compaction::nothing_to_compact(providers, &start, run_id, None).await? {
        schedule_idle_stop(providers.clone(), session, generation);
        return Ok(());
    }
    let native_id = lock(&session.native_thread_id).clone();
    let handoffs = providers
        .prepare_handoffs(&start, &native_id, true, false)
        .await?;
    let payload = canonical_session(lock(&session.payload).clone());
    let mut events = session_events(&start.thread_id, DRIVER, &instance_id, &payload, false);
    let (started, begun) = begin_run(
        &start,
        run_id,
        DRIVER,
        &provider_session_id,
        &native_id,
        |thread| {
            for (key, empty) in [
                ("goal", Value::Null),
                ("nativeMetadata", Value::Null),
                ("pendingBackgroundTasks", json!([])),
            ] {
                if thread.get(key).is_none() {
                    thread[key] = empty;
                }
            }
            handoffs.shape_running_thread(&start, thread, false);
        },
    );
    let mut begun = begun;
    if let Some(fork) = &forked {
        begun.insert(1, fork.consumed_event(&start, &started.provider_thread));
    }
    events.extend(begun);
    handoffs.place_recovery_item(&start, run_id, &mut events);
    providers
        .engine()
        .write(events, Vec::new())
        .await
        .map_err(|error| failed(error.to_string()))?;
    providers
        .engine()
        .write(handoffs.marked(&start, run_id, "pending"), Vec::new())
        .await
        .map_err(|error| failed(error.to_string()))?;
    let continuation = start.provider_continuation;
    let applied = if continuation {
        Ok(false)
    } else {
        session.apply_selection(&start).await
    };
    let model_changed = match applied {
        Ok(changed) => changed,
        Err(error) => {
            eprintln!("provider: pi could not apply the thread's model: {error}");
            record_failed_start(providers.engine(), &started, START_FAILED).await?;
            schedule_idle_stop(providers.clone(), session, generation);
            return Ok(());
        }
    };
    session.sync_compaction(providers, continuation).await;
    let mut opening = Vec::new();
    if model_changed {
        let model = {
            let selection = session.selection.lock().await;
            selection
                .applied_model
                .clone()
                .unwrap_or_else(|| INHERIT_MODEL.to_owned())
        };
        opening.push(session.update(|payload| payload["model"] = json!(model)));
    }
    {
        let mut selection = session.selection.lock().await;
        if selection.applied_session_name.as_deref() != Some(start.thread_title.as_str())
            && session
                .request(
                    json!({"type": "set_session_name", "name": start.thread_title}),
                    REQUEST_TIMEOUT,
                )
                .await
                .is_ok()
        {
            selection.applied_session_name = Some(start.thread_title.clone());
        }
    }
    // Stop arrived while Pi opened and already settled the run: the prompt is dropped.
    if run_settled(providers.engine(), run_id).await {
        if !opening.is_empty() {
            let _ = providers.engine().write(opening, Vec::new()).await;
        }
        schedule_idle_stop(providers.clone(), session, generation);
        return Ok(());
    }
    providers
        .engine()
        .write(handoffs.marked(&start, run_id, "inline"), Vec::new())
        .await
        .map_err(|error| failed(error.to_string()))?;
    // Attachments resolve before the turn is installed, so a failure cannot strand it.
    let attachments_dir = providers.engine().config.attachments_dir();
    let input = if continuation {
        Input::Wake
    } else if let Some(record) = compact_command(&start.text) {
        Input::Compact(record)
    } else {
        Input::Prompt(prompt_record(
            &super::attachments::text_with_paths(
                &handoffs.prompt(&start.text),
                &start.attachments,
                &attachments_dir,
            ),
            super::attachments::pi_images(&attachments_dir, &start.attachments).map_err(failed)?,
        ))
    };
    let attempt_id = str_field(&started.attempt, "id")
        .unwrap_or_default()
        .to_owned();
    if forked.is_some() {
        *lock(&session.fork_thread_id) = Some(ids::provider_thread(DRIVER, &native_id));
    }
    let owner_id = lock(&session.fork_thread_id)
        .clone()
        .unwrap_or_else(|| started.provider_thread_id.clone());
    let synthetic = format!("{owner_id}:attempt:{attempt_id}");
    let provider_turn = json!({
        "id": ids::provider_turn(DRIVER, &synthetic),
        "providerThreadId": started.provider_thread_id,
        "nodeId": started.root_node_id,
        "runAttemptId": attempt_id,
        "nativeTurnRef": native_ref(&synthetic, "weak"),
        "nativeThreadRef": native_ref(&native_id, "strong"),
        "ordinal": start.provider_turn_ordinal,
        "status": "running",
        "startedAt": now_iso(),
        "completedAt": null,
    });
    let ctx = PiContext {
        thread_id: start.thread_id.clone(),
        run_id: run_id.to_owned(),
        root_node_id: started.root_node_id.clone(),
        provider_thread_id: started.provider_thread_id.clone(),
        provider_session_id: provider_session_id.clone(),
        instance_id: instance_id.clone(),
        provider_turn_ordinal: start.provider_turn_ordinal,
    };
    let context_window = session.selection.lock().await.context_window;
    let mut turn = PiTurn::new(ctx, provider_turn.clone(), context_window);
    turn.command_only = match &input {
        Input::Prompt(record) => str_field(record, "message")
            .is_some_and(|message| message.trim_start().starts_with('/')),
        Input::Compact(_) => true,
        Input::Wake => false,
    };
    *lock(&session.provider_thread_id) = Some(started.provider_thread_id.clone());
    let mut thread = started.provider_thread.clone();
    thread["status"] = json!("active");
    thread["updatedAt"] = json!(now_iso());
    opening.push(session.status_event("running", None));
    opening.push(
        started
            .tag(Event::new(
                &start.thread_id,
                "provider-turn.updated",
                &now_iso(),
                provider_turn,
            ))
            .driver(Some(DRIVER)),
    );
    opening.push(
        started
            .tag(Event::new(
                &start.thread_id,
                "provider-thread.updated",
                &now_iso(),
                thread,
            ))
            .driver(Some(DRIVER)),
    );
    let (reply, installed) = oneshot::channel();
    let _ = session.control.send(Control::Start(
        Box::new(Install {
            turn,
            started,
            input,
            opening,
            generation,
        }),
        reply,
    ));
    installed
        .await
        .unwrap_or_else(|_| Err("Cannot start a Pi turn after session closure".into()))
        .map_err(failed)
}

pub(super) fn schedule_idle_stop(
    providers: Arc<Providers>,
    session: Arc<PiSession>,
    generation: u64,
) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(IDLE_TIMEOUT).await;
            if session.turns.load(Ordering::SeqCst) != generation
                || session.gone.load(Ordering::SeqCst)
            {
                return;
            }
            // Closing the session would kill a dev server its agent started.
            if !session.working.load(Ordering::SeqCst)
                && !has_agent_server_for_threads(vec![session.thread_id.clone()]).await
            {
                break;
            }
        }
        providers.pi.forget(&session).await;
        session.close().await;
        let event = session.status_event("stopped", None);
        if let Err(error) = providers.engine().write(vec![event], Vec::new()).await {
            eprintln!("pi: failed to record the idle stop: {error}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_commands_carry_their_instructions() {
        assert_eq!(
            compact_command("/compact"),
            Some(json!({"type": "compact"}))
        );
        assert_eq!(
            compact_command(" /compact keep the plan "),
            Some(json!({"type": "compact", "customInstructions": "keep the plan"}))
        );
        assert_eq!(compact_command("/compacting"), None);
    }

    #[test]
    fn statuses_lose_terminal_escapes() {
        assert_eq!(strip_ansi("\u{1b}[31mred\u{1b}[0m ok"), "red ok");
    }
}
