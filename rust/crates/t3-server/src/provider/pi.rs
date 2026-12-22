//! Pi sessions over `pi --mode rpc`, driven the way `packages/provider-pi`'s adapter drives them:
//! one Pi process per thread holding one native session file, `get_state` / `get_entries` to bind
//! the thread, `set_model` / `set_thinking_level` per turn, `prompt` with steer streaming, and a
//! settle probe after `agent_settled`. T3's Pi extension carries the MCP server and the runtime
//! policy's approval dialogs. The CLI is the user's own install and login.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use super::mcp::McpLease;
use super::pi_adapter::{self, DRIVER, PendingPrompt, PiContext, PiTurn, TreeRefs, native_ref};
use super::pi_launch::{self, RpcLaunch};
use super::pi_rpc::PiClient;
use super::{
    ProviderError, Providers, RunStartContext, Started, SteerMessage, Writer, begin_run,
    canonical_session, checkpoint_effects, failed, failed_start_terminal, finalize, lock,
    run_settled, session_events, steer_item_update,
};
use crate::host::local_servers::has_agent_server_for_threads;
use crate::orchestration::engine::Engine;
use crate::orchestration::sink::Event;
use crate::orchestration::{ids, str_field};
use crate::time::now_iso;

const PROCESS_EXITED: &str = "Pi process exited unexpectedly.";

/// `PI_REQUEST_TIMEOUT_MS`.
pub(super) const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// `PI_SESSION_TIMEOUT_MS`: lifecycle requests wait on extension hooks.
pub(super) const LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Probes and bookkeeping that must not hold a turn's end.
const SHORT_TIMEOUT: Duration = Duration::from_secs(2);
/// `PI_IDLE_CACHE_WARMING_MS`: Pi stays up while its prompt cache is warm.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const SETTLE_PROBE_MAX_ATTEMPTS: u32 = 3;
const SETTLE_PROBE_RETRY_DELAY: Duration = Duration::from_millis(100);
/// `PI_INHERIT_MODEL_SLUG`: the model Pi itself defaults to.
const INHERIT_MODEL: &str = "default";
const THINKING_LEVELS: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max"];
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
        self.discovered.iter().flatten().find_map(|model| {
            let provider = str_field(model, "provider")?;
            let id = str_field(model, "id")?;
            (format!("{provider}/{id}") == slug).then(|| (provider.to_owned(), id.to_owned()))
        })
    }

    /// `resolvePiModelSlug`.
    fn resolve(&self, slug: &str) -> Option<(String, String)> {
        self.find_reported(slug).or_else(|| {
            let (provider, model) = slug.split_once('/')?;
            (!provider.is_empty() && !model.is_empty())
                .then(|| (provider.to_owned(), model.to_owned()))
        })
    }
}

pub struct PiSession {
    client: Arc<PiClient>,
    inbound: tokio::sync::Mutex<mpsc::UnboundedReceiver<Value>>,
    thread_id: String,
    pub(super) payload: Mutex<Value>,
    selection: tokio::sync::Mutex<Selection>,
    /// The session file Pi has open (`nativeThreadRef`).
    pub(super) native_thread_id: Mutex<String>,
    /// `lastKnownLeaf` and `leafCursorStale`.
    leaf: Mutex<(Option<String>, bool)>,
    /// A rewind moved Pi to another file, so the next turn binds the thread again.
    rebind: AtomicBool,
    /// The provider thread id a native fork registered, which names its turns until the thread
    /// is bound again.
    fork_thread_id: Mutex<Option<String>>,
    pub(super) active: Mutex<Option<Arc<ActiveTurn>>>,
    turns: AtomicU64,
    /// Extension errors reported while no turn ran.
    extension_errors: Mutex<Vec<Value>>,
    /// A turn or a rewind wants the records [`listen_idle`] reads.
    wanted: tokio::sync::Notify,
    next_prompt: AtomicU64,
    /// Dialogs answered "for this session" (`sessionApprovals`).
    approvals: Mutex<HashSet<String>>,
    mcp: Mutex<Option<McpLease>>,
    /// Stop asked Pi to exit (`stopRequested`).
    stop_requested: AtomicBool,
    gone: AtomicBool,
}

pub(super) struct ActiveTurn {
    provider_turn_id: String,
    interrupt: mpsc::UnboundedSender<()>,
    pending: Mutex<HashMap<String, PendingPrompt>>,
    /// Prompts awaiting Pi's response in send order (`pendingPromptResponses`): the request id
    /// and, for a steer, its message id.
    prompts: Mutex<VecDeque<(String, Option<String>)>>,
    /// Compacts awaiting Pi's response, in send order; `true` for a steered `/compact`.
    compacts: Mutex<VecDeque<bool>>,
    probes: mpsc::UnboundedSender<Probe>,
    /// Activity since a probe was sent makes its answer stale (`settleProbeGeneration`).
    probe_generation: AtomicU64,
}

/// An answered settle probe (`t3.settle_probe`); no `state` when Pi did not answer.
struct Probe {
    generation: u64,
    after_activity: bool,
    attempt: u32,
    state: Option<Value>,
}

impl ActiveTurn {
    fn outdate_probes(&self) {
        self.probe_generation.fetch_add(1, Ordering::SeqCst);
    }

    /// `scheduleSettleProbe`: ask Pi whether it is idle without holding up its events.
    fn schedule_probe(
        self: &Arc<Self>,
        session: &Arc<PiSession>,
        after_activity: bool,
        attempt: u32,
        delay: Duration,
    ) {
        let generation = self.probe_generation.load(Ordering::SeqCst);
        let (session, probes) = (session.clone(), self.probes.clone());
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let state = session
                .request(json!({"type": "get_state"}), SHORT_TIMEOUT)
                .await
                .ok();
            let _ = probes.send(Probe {
                generation,
                after_activity,
                attempt,
                state,
            });
        });
    }
}

#[derive(Default)]
pub struct Sessions {
    by_session: tokio::sync::Mutex<HashMap<String, Arc<PiSession>>>,
}

impl Sessions {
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
        let active = lock(&session.active)
            .clone()
            .ok_or_else(|| failed(format!("No pending Pi extension request {request_id}")))?;
        let pending = lock(&active.pending)
            .remove(request_id)
            .ok_or_else(|| failed(format!("No pending Pi extension request {request_id}")))?;
        if pending
            .expires_at
            .is_some_and(|at| at <= tokio::time::Instant::now())
        {
            return Err(failed(format!(
                "Pi extension request {request_id} has expired"
            )));
        }
        let mut response = pi_adapter::ui_response(&pending, decision, answers);
        response["type"] = json!("extension_ui_response");
        response["id"] = json!(pending.native_request_id);
        session.client.send(&response).await.map_err(failed)?;
        if pending.method == "confirm" && decision == Some("acceptForSession") {
            lock(&session.approvals).insert(pending.approval_key);
        }
        Ok(true)
    }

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
        if let Some(active) = lock(&session.active).clone()
            && active.provider_turn_id == provider_turn_id
        {
            let _ = active.interrupt.send(());
        }
        true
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
        let Some(active) = lock(&session.active)
            .clone()
            .filter(|active| active.provider_turn_id == provider_turn_id)
        else {
            return Some(Err(format!("Pi turn {provider_turn_id} is not active")));
        };
        let record = match compact_command(&message.text) {
            Some(record) => {
                lock(&active.compacts).push_back(true);
                record
            }
            None => {
                let images =
                    match super::attachments::pi_images(attachments_dir, &message.attachments) {
                        Ok(images) => images,
                        Err(error) => return Some(Err(error)),
                    };
                let text = super::attachments::text_with_paths(
                    &message.text,
                    &message.attachments,
                    attachments_dir,
                );
                let id = format!(
                    "t3-prompt-{}",
                    session.next_prompt.fetch_add(1, Ordering::SeqCst)
                );
                let mut record =
                    json!({"type": "prompt", "message": text, "streamingBehavior": "steer"});
                if !images.is_empty() {
                    record["images"] = json!(images);
                }
                record["id"] = json!(id);
                lock(&active.prompts).push_back((id, Some(message.message_id.clone())));
                record
            }
        };
        let sent = session.client.send(&record).await;
        active.outdate_probes();
        Some(sent)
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
    let live = providers
        .pi
        .by_session
        .lock()
        .await
        .get(provider_session_id)
        .cloned()
        .filter(|session| !session.gone.load(Ordering::SeqCst));
    let mut events = Vec::new();
    let session = match live {
        Some(session) => session,
        None => {
            let session = open_session(providers, &start, provider_session_id, None).await?;
            providers
                .pi
                .by_session
                .lock()
                .await
                .insert(provider_session_id.to_owned(), session.clone());
            let payload = canonical_session(lock(&session.payload).clone());
            events = session_events(
                target.thread_id,
                DRIVER,
                start.instance_id(),
                &payload,
                true,
            );
            session
        }
    };
    if !target.rewind {
        return Ok((events, target.provider_thread.clone()));
    }
    let generation = session.turns.fetch_add(1, Ordering::SeqCst) + 1;
    session.wanted.notify_waiters();
    let (moved, snapshot) = super::pi_history::rollback(providers, &session, target)
        .await
        .map_err(failed)?;
    events.extend(moved);
    session.rebind.store(true, Ordering::SeqCst);
    schedule_idle_stop(
        providers.clone(),
        session,
        provider_session_id.to_owned(),
        generation,
    );
    Ok((events, snapshot))
}

impl PiSession {
    /// The session now holds another file: what the last one was set up with is gone.
    pub(super) async fn moved_to(
        &self,
        file: &str,
        leaf: Option<String>,
        leaf_unknown: bool,
    ) -> Vec<Event> {
        *lock(&self.native_thread_id) = file.to_owned();
        *lock(&self.leaf) = (leaf, leaf_unknown);
        {
            let mut selection = self.selection.lock().await;
            selection.applied_model = None;
            selection.applied_thinking = None;
            selection.applied_session_name = None;
        }
        // Extensions announce their statuses again for the new session.
        let before = lock(&self.payload)["extensionStatuses"].clone();
        lock(&self.payload)["extensionStatuses"] = json!([]);
        let mut inbound = self.inbound.lock().await;
        while let Ok(record) = inbound.try_recv() {
            if record["type"] == "extension_ui_request" && record["method"] == "setStatus" {
                self.extension_status(&record);
            }
        }
        if lock(&self.payload)["extensionStatuses"] == before {
            Vec::new()
        } else {
            vec![self.update(|_| {})]
        }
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

    fn status_event(&self, status: &str, last_error: Option<&str>) -> Event {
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
    async fn capture_tree_refs(&self, timeout: Duration) -> Option<TreeRefs> {
        let (previous, stale) = lock(&self.leaf).clone();
        let full = stale || previous.is_none();
        let mut record = json!({"type": "get_entries"});
        if !full && let Some(since) = &previous {
            record["since"] = json!(since);
        }
        let listing = self.request(record, timeout).await.ok();
        let refs = listing
            .as_ref()
            .and_then(|listing| pi_adapter::tree_refs(listing, previous.as_deref(), stale));
        match &refs {
            Some(refs) => *lock(&self.leaf) = (refs.leaf_id.clone(), false),
            None => lock(&self.leaf).1 = true,
        }
        refs
    }

    /// `adoptLiveSessionFile`: extensions can move Pi to another session file.
    fn adopt_session_file(&self, state: &Value, cwd: &str) {
        if let Some(file) = str_field(state, "sessionFile") {
            *lock(&self.native_thread_id) = resolve(cwd, file);
        }
    }

    /// `updateExtensionStatus`: the extension's footer statuses on the session record.
    fn extension_status(&self, event: &Value) -> Option<Event> {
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

/// Opens Pi for this thread and binds its session file (`openSession` + `registerThread`).
async fn open_session(
    providers: &Arc<Providers>,
    start: &RunStartContext,
    provider_session_id: &str,
    fork: Option<&super::native_fork::NativeFork>,
) -> Result<Arc<PiSession>, ProviderError> {
    if start.interaction_mode == "plan" {
        return Err(failed("Pi does not support dedicated Plan mode"));
    }
    if let Some(broken) = providers.status.refuse_broken(start.instance_id()).await {
        return Err(ProviderError::Known(broken));
    }
    let settings = launch_settings(providers, start.instance_id()).map_err(failed)?;
    // The permission hook rides in the extension even without MCP, or Supervised is unrestricted.
    let extension = pi_launch::materialize_extension(&providers.engine().config.caches_dir())
        .map_err(|error| failed(format!("Failed to write T3 Code's Pi extension: {error}")))?;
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
    let (client, inbound) = PiClient::spawn(
        &settings.binary,
        &built.args,
        &PathBuf::from(&start.cwd),
        &env,
        &built.env_remove,
    )
    .map_err(|error| failed(format!("Failed to start Pi: {error}")))?;
    let now = now_iso();
    let session = Arc::new(PiSession {
        client,
        inbound: tokio::sync::Mutex::new(inbound),
        thread_id: start.thread_id.clone(),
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
        leaf: Mutex::new((None, false)),
        rebind: AtomicBool::new(false),
        fork_thread_id: Mutex::new(None),
        active: Mutex::new(None),
        turns: AtomicU64::new(0),
        extension_errors: Mutex::new(Vec::new()),
        wanted: tokio::sync::Notify::new(),
        next_prompt: AtomicU64::new(0),
        approvals: Mutex::new(HashSet::new()),
        mcp: Mutex::new(lease),
        stop_requested: AtomicBool::new(false),
        gone: AtomicBool::new(false),
    });
    if let Some(fork) = fork {
        match super::pi_history::fork_session(providers, start.instance_id(), &start.cwd, fork)
            .await
        {
            Ok(file) => resume_id = Some(file),
            Err(error) => {
                session.close().await;
                return Err(failed(error));
            }
        }
    }
    match register_thread(providers, &session, start, resume_id).await {
        Ok(()) => Ok(session),
        Err(error) => {
            let died = session.client.exited().await;
            session.close().await;
            let payload = canonical_session(lock(&session.payload).clone());
            let mut events = session_events(
                &start.thread_id,
                DRIVER,
                start.instance_id(),
                &payload,
                true,
            );
            events.truncate(1);
            if died {
                events.push(session.status_event("error", Some(PROCESS_EXITED)));
                events.push(session.status_event("error", Some(super::failure::STREAM_CLOSED)));
            } else {
                events.push(session.status_event("stopped", None));
            }
            let _ = providers.engine().write(events, Vec::new()).await;
            Err(start.load_failure(error))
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
    let instance_id = start.instance_id().to_owned();
    let provider_session_id = str_field(&start.provider_thread, "providerSessionId")
        .map(str::to_owned)
        .unwrap_or_else(|| ids::provider_session(&instance_id, &start.thread_id));
    let live = providers
        .pi
        .by_session
        .lock()
        .await
        .get(&provider_session_id)
        .cloned()
        .filter(|session| !session.gone.load(Ordering::SeqCst));
    let attached = live.is_none();
    let mut forked = None;
    let session = match live {
        Some(session) => {
            if session.rebind.swap(false, Ordering::SeqCst) {
                lock(&session.fork_thread_id).take();
                let resume = start.provider_thread["nativeThreadRef"]["nativeId"]
                    .as_str()
                    .map(str::to_owned);
                register_thread(providers, &session, &start, resume)
                    .await
                    .map_err(|error| start.load_failure(error))?;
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
            let session = match opened {
                Some(session) => session,
                None => open_session(providers, &start, &provider_session_id, None).await?,
            };
            providers
                .pi
                .by_session
                .lock()
                .await
                .insert(provider_session_id.clone(), session.clone());
            session
        }
    };
    let generation = session.turns.fetch_add(1, Ordering::SeqCst) + 1;
    session.wanted.notify_waiters();
    let native_id = lock(&session.native_thread_id).clone();
    let handoffs = providers
        .prepare_handoffs(&start, &native_id, true, false)
        .await?;
    // A live session's record is republished at turn start.
    let payload = canonical_session(lock(&session.payload).clone());
    let mut events = session_events(&start.thread_id, DRIVER, &instance_id, &payload, attached);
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
    let model_changed = match session.apply_selection(&start).await {
        Ok(changed) => changed,
        Err(error) => {
            eprintln!("provider: pi could not apply the thread's model: {error}");
            let mut events = failed_start_terminal(providers.engine(), &started).await;
            if session.client.exited().await {
                session.close().await;
                events.push(session.status_event("stopped", None));
            }
            providers
                .engine()
                .write(events, checkpoint_effects(&started))
                .await
                .map_err(|error| failed(error.to_string()))?;
            schedule_idle_stop(providers.clone(), session, provider_session_id, generation);
            return Ok(());
        }
    };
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
        schedule_idle_stop(providers.clone(), session, provider_session_id, generation);
        return Ok(());
    }
    providers
        .engine()
        .write(handoffs.marked(&start, run_id, "inline"), Vec::new())
        .await
        .map_err(|error| failed(error.to_string()))?;
    let compact = compact_command(&start.text);
    // Attachments resolve before the turn is installed, so a failure cannot strand it.
    let attachments_dir = providers.engine().config.attachments_dir();
    let prompt = super::attachments::text_with_paths(
        &handoffs.prompt(&start.text),
        &start.attachments,
        &attachments_dir,
    );
    let images = if compact.is_none() {
        super::attachments::pi_images(&attachments_dir, &start.attachments).map_err(failed)?
    } else {
        Vec::new()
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
    turn.command_only = compact.is_some() || prompt.trim_start().starts_with('/');
    let (interrupt_tx, interrupt_rx) = mpsc::unbounded_channel();
    let (probe_tx, probe_rx) = mpsc::unbounded_channel();
    let active = Arc::new(ActiveTurn {
        provider_turn_id: turn.provider_turn_id().to_owned(),
        interrupt: interrupt_tx,
        pending: Mutex::new(HashMap::new()),
        prompts: Mutex::new(VecDeque::new()),
        compacts: Mutex::new(VecDeque::from_iter(compact.as_ref().map(|_| false))),
        probes: probe_tx,
        probe_generation: AtomicU64::new(0),
    });
    *lock(&session.active) = Some(active.clone());
    // Records Pi sent while no turn ran belong to no run.
    {
        let mut inbound = session.inbound.lock().await;
        while inbound.try_recv().is_ok() {}
    }
    let sent = match &compact {
        Some(record) => session.client.send(record).await,
        None => {
            let id = format!(
                "t3-prompt-{}",
                session.next_prompt.fetch_add(1, Ordering::SeqCst)
            );
            let mut record = json!({"type": "prompt", "message": prompt,
                "streamingBehavior": "steer"});
            if !images.is_empty() {
                record["images"] = json!(images);
            }
            record["id"] = json!(id);
            lock(&active.prompts).push_back((id, None));
            session.client.send(&record).await
        }
    };
    if let Err(error) = sent {
        *lock(&session.active) = None;
        return Err(failed(error));
    }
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
    providers
        .engine()
        .write(opening, Vec::new())
        .await
        .map_err(|error| failed(error.to_string()))?;
    tokio::spawn(run_turn(
        providers.clone(),
        session,
        active,
        interrupt_rx,
        probe_rx,
        turn,
        started,
        start.cwd.clone(),
        provider_session_id,
        generation,
    ));
    Ok(())
}

fn schedule_idle_stop(
    providers: Arc<Providers>,
    session: Arc<PiSession>,
    provider_session_id: String,
    generation: u64,
) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(IDLE_TIMEOUT).await;
            if session.turns.load(Ordering::SeqCst) != generation || lock(&session.active).is_some()
            {
                return;
            }
            // Closing the session would kill a dev server its agent started.
            if !has_agent_server_for_threads(vec![session.thread_id.clone()]).await {
                break;
            }
        }
        {
            let mut sessions = providers.pi.by_session.lock().await;
            if !sessions
                .get(&provider_session_id)
                .is_some_and(|live| Arc::ptr_eq(live, &session))
            {
                return;
            }
            sessions.remove(&provider_session_id);
        }
        session.close().await;
        let event = session.status_event("stopped", None);
        if let Err(error) = providers.engine().write(vec![event], Vec::new()).await {
            eprintln!("pi: failed to record the idle stop: {error}");
        }
    });
}

/// What one Pi record means for the turn loop.
enum Flow {
    Continue,
    /// Pi is idle: the turn ends.
    Settle,
}

#[allow(clippy::too_many_arguments)]
async fn run_turn(
    providers: Arc<Providers>,
    session: Arc<PiSession>,
    active: Arc<ActiveTurn>,
    mut interrupts: mpsc::UnboundedReceiver<()>,
    mut probes: mpsc::UnboundedReceiver<Probe>,
    mut turn: PiTurn,
    mut started: Started,
    cwd: String,
    provider_session_id: String,
    generation: u64,
) {
    let engine = providers.engine().clone();
    let writer = Writer::new(engine.clone(), started.streaming);
    let mut inbound = session.inbound.lock().await;
    let stopped = super::settled_by_command(&engine, &started.run_id);
    tokio::pin!(stopped);
    for record in std::mem::take(&mut *lock(&session.extension_errors)) {
        writer.emit(turn.extension_error(&record));
    }
    let mut stop_seen = false;
    // Refs captured before Stop terminated Pi (`stopTreeRefs`).
    let mut stop_refs: Option<Option<TreeRefs>> = None;
    let exited = loop {
        let flush_at = turn.next_flush();
        let expire_at = lock(&active.pending)
            .values()
            .filter_map(|pending| pending.expires_at)
            .min();
        let wait = |at: Option<tokio::time::Instant>| async move {
            match at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            Some(()) = interrupts.recv() => {
                if let Some(refs) =
                    interrupt(&session, &active, &mut turn, &writer, &cwd).await
                {
                    stop_refs = Some(refs);
                }
            }
            () = &mut stopped, if !stop_seen => {
                stop_seen = true;
                let _ = active.interrupt.send(());
            }
            () = wait(flush_at) => writer.emit(turn.flush_due()),
            () = wait(expire_at) => {
                let now = tokio::time::Instant::now();
                let expired: Vec<PendingPrompt> = {
                    let mut pending = lock(&active.pending);
                    let ids: Vec<String> = pending
                        .iter()
                        .filter(|(_, p)| p.expires_at.is_some_and(|at| at <= now))
                        .map(|(id, _)| id.clone())
                        .collect();
                    ids.iter().filter_map(|id| pending.remove(id)).collect()
                };
                for prompt in expired {
                    let _ = session.client.send(&json!({"type": "extension_ui_response",
                        "id": prompt.native_request_id, "cancelled": true})).await;
                    writer.emit(turn.cancel_prompt(&prompt));
                }
            }
            record = inbound.recv() => {
                let Some(record) = record else { break true };
                let flow = handle(&engine, &session, &active, &mut turn, &writer, &record, &cwd).await;
                if matches!(flow, Flow::Settle) {
                    break false;
                }
            }
            // Behind the records Pi sent before it answered.
            Some(probe) = probes.recv() => {
                if matches!(on_probe(&session, &active, &mut turn, probe, &cwd).await, Flow::Settle) {
                    break false;
                }
            }
        }
    };
    drop(inbound);
    *lock(&session.active) = None;
    let mut terminal = Vec::new();
    let open: Vec<PendingPrompt> = lock(&active.pending).drain().map(|(_, p)| p).collect();
    for pending in open {
        let _ = session
            .client
            .send(&json!({"type": "extension_ui_response",
                "id": pending.native_request_id, "cancelled": true}))
            .await;
        terminal.extend(turn.cancel_prompt(&pending));
    }
    // Stop clears Pi's queue, so an unread steer was dropped; otherwise Pi read it before settling.
    if !turn.unread_steers.is_empty() {
        writer.emit(std::mem::take(&mut terminal));
        let status = if turn.interrupted || turn.native_aborted {
            "cancelled"
        } else {
            "completed"
        };
        for message_id in std::mem::take(&mut turn.unread_steers) {
            writer.flush().await;
            if let Some(event) = steer_status(&engine, &turn, &message_id, status, false).await {
                writer.emit(vec![event]);
            }
        }
    }
    let stop_requested = session.stop_requested.load(Ordering::SeqCst);
    let (tree, usage) = if exited {
        if !turn.interrupted {
            turn.failure = Some(pi_adapter::failure(PROCESS_EXITED, "transport_error", None));
        }
        (stop_refs.flatten(), None)
    } else {
        let tree = match stop_refs {
            Some(refs) => refs,
            None => session.capture_tree_refs(REQUEST_TIMEOUT).await,
        };
        let usage = session
            .request(json!({"type": "get_session_stats"}), SHORT_TIMEOUT)
            .await
            .ok()
            .and_then(|stats| turn.usage_from_stats(&stats));
        (tree, usage)
    };
    let native_id = lock(&session.native_thread_id).clone();
    let (status, finished) = turn.finish(tree.as_ref(), usage, &native_ref(&native_id, "strong"));
    let at = finished
        .iter()
        .position(|event| event.kind == "provider-turn.updated")
        .unwrap_or(finished.len());
    let mut finished = finished;
    let session_event = if exited {
        session.gone.store(true, Ordering::SeqCst);
        if stop_requested {
            session.status_event("stopped", None)
        } else {
            let message = if turn.interrupted {
                "Pi process was stopped."
            } else {
                PROCESS_EXITED
            };
            session.update(|payload| {
                payload["status"] = json!("error");
                payload["lastError"] = json!(message);
                payload["extensionStatuses"] = json!([]);
            })
        }
    } else {
        let failure = (status == "failed").then(|| turn.failure.clone()).flatten();
        match failure {
            Some(failure) => session.status_event("error", failure["message"].as_str()),
            None => session.status_event("ready", None),
        }
    };
    // A turn Stop ended as Pi exited leaves the session ready, then stopped twice: the adapter's
    // exit handler reports it, and the release of a session whose events ended records it again.
    if exited && turn.interrupted && !stop_requested {
        finished.insert(at, session.status_event("ready", None));
        finished.insert(at + 1, session.status_event("stopped", None));
        let stopped_at = finished
            .iter()
            .position(|event| event.kind == "provider-turn.updated")
            .map_or(finished.len(), |at| at + 1);
        finished.insert(stopped_at, session.status_event("stopped", None));
    } else {
        finished.insert(at, session_event);
    }
    // The failure's row follows the idle thread.
    let failure_row =
        finished.pop_if(|event| status == "failed" && event.payload["type"] == "error");
    terminal.extend(finished);
    started.provider_thread["providerSessionId"] = json!(provider_session_id);
    started.provider_thread["nativeThreadRef"] = native_ref(&native_id, "strong");
    if let Some(tree) = &tree {
        started.provider_thread["nativeConversationHeadRef"] = tree
            .leaf_id
            .as_ref()
            .map_or(Value::Null, |leaf| native_ref(leaf, "strong"));
    }
    let mut idle = started.provider_thread.clone();
    idle["status"] = json!("idle");
    idle["updatedAt"] = json!(now_iso());
    terminal.push(
        started
            .tag(Event::new(
                &started.thread_id,
                "provider-thread.updated",
                &now_iso(),
                idle,
            ))
            .driver(Some(DRIVER)),
    );
    terminal.extend(failure_row);
    if stop_seen || run_settled(&engine, &started.run_id).await {
        writer.finish(terminal, Vec::new()).await;
    } else {
        let settled = finalize(&engine, &started, status, terminal).await;
        writer.finish(settled, checkpoint_effects(&started)).await;
    }
    if exited {
        lock(&session.mcp).take();
        let mut sessions = providers.pi.by_session.lock().await;
        if sessions
            .get(&provider_session_id)
            .is_some_and(|live| Arc::ptr_eq(live, &session))
        {
            sessions.remove(&provider_session_id);
        }
    } else {
        schedule_idle_stop(
            providers.clone(),
            session.clone(),
            provider_session_id.clone(),
            generation,
        );
        listen_idle(&providers, &session, turn, &provider_session_id, generation).await;
    }
}

/// Extensions keep reporting after the turn settled: their notices land on that turn, and a Pi
/// that exits while idle ends the session.
async fn listen_idle(
    providers: &Arc<Providers>,
    session: &Arc<PiSession>,
    mut turn: PiTurn,
    provider_session_id: &str,
    generation: u64,
) {
    let engine = providers.engine();
    turn.settled = true;
    let mut inbound = session.inbound.lock().await;
    loop {
        let wanted = session.wanted.notified();
        tokio::pin!(wanted);
        wanted.as_mut().enable();
        let superseded = session.turns.load(Ordering::SeqCst) != generation;
        let record = if superseded {
            match inbound.try_recv() {
                Ok(record) => Some(record),
                Err(_) => return,
            }
        } else {
            tokio::select! {
                record = inbound.recv() => record,
                () = &mut wanted => continue,
            }
        };
        let Some(record) = record else { break };
        let events = match record["type"].as_str() {
            Some("extension_ui_request") if record["method"] == "setStatus" => {
                session.extension_status(&record).into_iter().collect()
            }
            // Reported on the next turn (`outOfTurnExtensionErrors`).
            Some("extension_error") => {
                lock(&session.extension_errors).push(record);
                continue;
            }
            _ => extension_output(&mut turn, &record),
        };
        if !events.is_empty()
            && let Err(error) = engine.write(events, Vec::new()).await
        {
            eprintln!("pi: failed to record late extension output: {error}");
        }
    }
    drop(inbound);
    if session.stop_requested.load(Ordering::SeqCst) {
        return;
    }
    session.gone.store(true, Ordering::SeqCst);
    lock(&session.mcp).take();
    {
        let mut sessions = providers.pi.by_session.lock().await;
        if sessions
            .get(provider_session_id)
            .is_some_and(|live| Arc::ptr_eq(live, session))
        {
            sessions.remove(provider_session_id);
        }
    }
    // Once by the adapter's exit handler, once by the release that follows it.
    for _ in 0..2 {
        let _ = engine
            .write(vec![session.status_event("stopped", None)], Vec::new())
            .await;
    }
}

/// A notice an extension shows: `notify`, or a displayed `pi.sendMessage` record.
fn extension_output(turn: &mut PiTurn, record: &Value) -> Vec<Event> {
    match record["type"].as_str() {
        Some("extension_ui_request") if record["method"] == "notify" => {
            let message = str_field(record, "message").unwrap_or_default();
            if message.is_empty() {
                return Vec::new();
            }
            let level = str_field(record, "notifyType")
                .filter(|level| matches!(*level, "warning" | "error"))
                .unwrap_or("info");
            turn.notice("notify", message, Some(level))
        }
        Some("message_end")
            if record["message"]["role"] == "custom" && record["message"]["display"] == true =>
        {
            let text = pi_adapter::content_text(&record["message"]["content"]);
            if text.is_empty() {
                Vec::new()
            } else {
                turn.notice("custom", &text, Some("info"))
            }
        }
        _ => Vec::new(),
    }
}

/// Stop (`interruptTurn`): Pi aborts the run, or exits when it is compacting or settling.
/// Returns the refs captured before Pi was terminated.
async fn interrupt(
    session: &PiSession,
    active: &ActiveTurn,
    turn: &mut PiTurn,
    writer: &Writer,
    cwd: &str,
) -> Option<Option<TreeRefs>> {
    if turn.interrupted {
        return None;
    }
    turn.interrupted = true;
    if turn.settle_when_idle || turn.compacting() || !lock(&active.compacts).is_empty() {
        session.stop_requested.store(true, Ordering::SeqCst);
        active.outdate_probes();
        if let Ok(state) = session
            .request(json!({"type": "get_state"}), SHORT_TIMEOUT)
            .await
        {
            session.adopt_session_file(&state, cwd);
        }
        let refs = session.capture_tree_refs(SHORT_TIMEOUT).await;
        session.client.terminate().await;
        return Some(refs);
    }
    // Abort leaves queued steers for the next prompt, so Stop clears them first.
    if let Ok(data) = session
        .request(json!({"type": "clear_queue"}), SHORT_TIMEOUT)
        .await
    {
        let cleared: Vec<String> = ["steering", "followUp"]
            .iter()
            .flat_map(|key| {
                data[*key]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .collect();
        if !cleared.is_empty() {
            let count = cleared.len();
            let mut parts = vec![format!(
                "Stop cleared {count} queued {} Pi had not read:",
                if count == 1 { "message" } else { "messages" }
            )];
            parts.extend(cleared.into_iter().filter(|text| !text.is_empty()));
            let message: String = parts.join("\n\n").chars().take(2000).collect();
            writer.emit(turn.notice("queue-cleared", &message, None));
        }
    }
    // An abort that fails because Pi exited still stopped the turn: Node's exit handler sees the
    // interrupt while the abort is in flight.
    if let Err(error) = session
        .request(json!({"type": "abort"}), REQUEST_TIMEOUT)
        .await
        && !pi_exited(&error)
    {
        turn.interrupted = false;
    }
    None
}

/// A request that failed because the Pi process is gone.
fn pi_exited(error: &str) -> bool {
    error.ends_with("the process exited.") || error.starts_with("Pi RPC write failed: Broken pipe")
}

/// `t3.settle_probe`: Pi is idle when it is neither streaming, compacting nor holding queued
/// messages. A failed probe after activity is retried, then Pi is stopped.
async fn on_probe(
    session: &Arc<PiSession>,
    active: &Arc<ActiveTurn>,
    turn: &mut PiTurn,
    probe: Probe,
    cwd: &str,
) -> Flow {
    if probe.generation != active.probe_generation.load(Ordering::SeqCst)
        || (!probe.after_activity && turn.saw_activity)
        || turn.compacting()
    {
        return Flow::Continue;
    }
    if !lock(&active.compacts).is_empty() || !lock(&active.prompts).is_empty() {
        turn.settle_when_idle = true;
        return Flow::Continue;
    }
    let Some(state) = probe.state else {
        if !probe.after_activity {
            return Flow::Settle;
        }
        if probe.attempt < SETTLE_PROBE_MAX_ATTEMPTS {
            active.schedule_probe(session, true, probe.attempt + 1, SETTLE_PROBE_RETRY_DELAY);
        } else {
            session.stop_requested.store(true, Ordering::SeqCst);
            session.client.terminate().await;
        }
        return Flow::Continue;
    };
    let idle = state["isStreaming"] != true
        && state["isCompacting"] != true
        && state["pendingMessageCount"].as_f64().unwrap_or(0.0) == 0.0;
    if !idle {
        return Flow::Continue;
    }
    session.adopt_session_file(&state, cwd);
    Flow::Settle
}

/// `handleSessionEvent` for a record that arrived during the turn.
/// `emitSteerStatus`, ingested once what the turn emitted before it is committed.
async fn steer_status(
    engine: &Engine,
    turn: &PiTurn,
    message_id: &str,
    status: &str,
    at_prompt_start: bool,
) -> Option<Event> {
    steer_item_update(
        engine,
        &turn.ctx.thread_id,
        &turn.ctx.run_id,
        message_id,
        status,
        at_prompt_start,
        DRIVER,
        &turn.ctx.instance_id,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn handle(
    engine: &Engine,
    session: &Arc<PiSession>,
    active: &Arc<ActiveTurn>,
    turn: &mut PiTurn,
    writer: &Writer,
    record: &Value,
    cwd: &str,
) -> Flow {
    match record["type"].as_str().unwrap_or_default() {
        "agent_start" => {
            turn.saw_activity = true;
            turn.native_aborted = false;
            active.outdate_probes();
        }
        "message_start" => {
            let role = str_field(&record["message"], "role");
            turn.message_started(role);
            if role == Some("user")
                && let Some(message_id) = turn.unread_steers.pop_front()
            {
                writer.flush().await;
                if let Some(event) =
                    steer_status(engine, turn, &message_id, "completed", true).await
                {
                    writer.emit(vec![event]);
                }
            }
        }
        "message_update" => {
            turn.saw_activity = true;
            // Pi sends auto_retry_end only after the message ends; streamed output is recovery.
            writer.emit(turn.recover_retry());
            writer.emit(turn.live_usage(&record["usage"]));
            writer.emit(turn.on_message_update(&record["assistantMessageEvent"]));
        }
        "message_end" => {
            let message = &record["message"];
            match str_field(message, "role") {
                Some("custom") => writer.emit(extension_output(turn, record)),
                Some("assistant") => writer.emit(turn.on_assistant_end(message)),
                _ => {}
            }
        }
        "tool_execution_start" => {
            turn.saw_activity = true;
            writer.emit(turn.on_tool(record, "start"));
        }
        "tool_execution_update" => writer.emit(turn.on_tool(record, "update")),
        "tool_execution_end" => writer.emit(turn.on_tool(record, "end")),
        "compaction_start" => {
            active.outdate_probes();
            writer.emit(turn.on_compaction_start());
        }
        "compaction_end" => {
            writer.emit(turn.on_compaction_end(record));
            if turn.settle_when_idle || !turn.saw_activity {
                active.schedule_probe(session, turn.settle_when_idle, 1, Duration::ZERO);
            }
        }
        "auto_retry_start" => writer.emit(turn.on_retry_start(record)),
        "auto_retry_end" => writer.emit(turn.on_retry_end(record)),
        "extension_error" => writer.emit(turn.extension_error(record)),
        "extension_ui_request" => {
            let method = str_field(record, "method").unwrap_or_default();
            match method {
                "notify" => writer.emit(extension_output(turn, record)),
                "setStatus" => {
                    if let Some(event) = session.extension_status(record) {
                        writer.emit(vec![event]);
                    }
                }
                "select" | "confirm" | "input" | "editor" => {
                    let Some(native_id) = str_field(record, "id") else {
                        return Flow::Continue;
                    };
                    let title = str_field(record, "title").unwrap_or_default();
                    let key = format!(
                        "{}:{title}{}",
                        title.encode_utf16().count(),
                        str_field(record, "message").unwrap_or_default()
                    );
                    if method == "confirm" && lock(&session.approvals).contains(&key) {
                        let _ = session
                            .client
                            .send(&json!({"type": "extension_ui_response",
                                "id": native_id, "confirmed": true}))
                            .await;
                        return Flow::Continue;
                    }
                    let (pending, events) = turn.begin_prompt(record);
                    let request_id = str_field(&pending.request, "id")
                        .unwrap_or_default()
                        .to_owned();
                    lock(&active.pending).insert(request_id, pending);
                    writer.emit(events);
                }
                _ => {}
            }
        }
        "agent_settled" => {
            if turn.interrupted {
                if let Ok(state) = session
                    .request(json!({"type": "get_state"}), SHORT_TIMEOUT)
                    .await
                {
                    session.adopt_session_file(&state, cwd);
                }
                return Flow::Settle;
            }
            turn.native_aborted = record["aborted"] == true;
            turn.settle_when_idle = true;
            active.outdate_probes();
            active.schedule_probe(session, true, 1, Duration::ZERO);
        }
        "response" => {
            let command = str_field(record, "command").unwrap_or_default();
            let steered_compact =
                command == "compact" && lock(&active.compacts).pop_front() == Some(true);
            // Pi omits the id on some responses; those answer the oldest prompt.
            let steer = (command == "prompt")
                .then(|| {
                    let mut prompts = lock(&active.prompts);
                    let at = match str_field(record, "id") {
                        Some(id) => prompts.iter().position(|(sent, _)| sent == id)?,
                        None => 0,
                    };
                    prompts.remove(at)?.1
                })
                .flatten();
            if steer.is_some() || (steered_compact && record["success"] == false) {
                if record["success"] == false {
                    // A rejected steer refuses only that message; its target turn keeps running.
                    eprintln!(
                        "provider: Pi rejected a steer{}.",
                        if steered_compact {
                            " compact"
                        } else {
                            " message"
                        }
                    );
                } else if let Some(message_id) =
                    steer.filter(|_| str_field(&record["data"], "disposition") == Some("queued"))
                {
                    turn.unread_steers.push_back(message_id.clone());
                    writer.flush().await;
                    if let Some(event) =
                        steer_status(engine, turn, &message_id, "pending", false).await
                    {
                        writer.emit(vec![event]);
                    }
                }
                if !(steered_compact && turn.compacting())
                    && (steered_compact || lock(&active.prompts).is_empty())
                    && (turn.settle_when_idle || (turn.command_only && !turn.saw_activity))
                {
                    active.schedule_probe(session, turn.settle_when_idle, 1, Duration::ZERO);
                }
                return Flow::Continue;
            }
            if record["success"] == false {
                if command == "compact" && turn.compacting() {
                    return Flow::Continue;
                }
                // Pi fails a cancelled compact too; that is a stop, not a turn failure.
                if command == "compact" && turn.compaction_cancelled {
                    if !turn.saw_activity {
                        active.schedule_probe(session, false, 1, Duration::ZERO);
                    }
                    return Flow::Continue;
                }
                turn.failure = Some(pi_adapter::failure(
                    str_field(record, "error").unwrap_or(if command == "compact" {
                        "Pi compact failed."
                    } else {
                        "Pi rejected the prompt."
                    }),
                    "provider_error",
                    None,
                ));
                return Flow::Settle;
            }
            if record["success"] != true {
                return Flow::Continue;
            }
            if command == "prompt" && str_field(&record["data"], "disposition") == Some("handled") {
                turn.command_only = true;
            }
            // Consumed input may emit no agent_settled; probe idle behind earlier events.
            if (turn.settle_when_idle || (turn.command_only && !turn.saw_activity))
                && (command == "compact" || lock(&active.prompts).is_empty())
            {
                active.schedule_probe(session, turn.settle_when_idle, 1, Duration::ZERO);
            }
        }
        _ => {}
    }
    Flow::Continue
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
