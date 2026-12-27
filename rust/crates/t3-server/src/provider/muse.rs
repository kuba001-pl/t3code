//! Muse Code sessions over `muse serve` (MSP), driven the way `packages/provider-muse`'s adapter
//! drives them: one host per thread holding one native session, `session/start` or
//! `session/resume` to bind it, `turn/start` with T3's runtime notes, and `item/*`, `turn/*`
//! and `session/*` notifications mapped in `muse_adapter.rs`. The CLI is the user's own install
//! and login.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};

use super::acp::{AcpClient, Inbound};
use super::mcp::McpLease;
use super::muse_adapter::{self, DRIVER, MuseContext, MuseTurn, native_ref};
use super::muse_protocol;
use super::muse_rpc::{self, MuseHost, RequestError};
use super::{
    ProviderError, Providers, RunStartContext, Started, SteerMessage, Writer, begin_run,
    canonical_session, checkpoint_effects, failed, failed_start_terminal, finalize, lock,
    run_settled, session_events,
};
use crate::agent_scope::Agent;
use crate::host::local_servers::has_agent_server_for_threads;
use crate::orchestration::sink::Event;
use crate::orchestration::{ids, str_field};
use crate::time::now_iso;

/// The adapter's `requestTimeoutMs` default.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Effect's own message for a deadline that passed.
const TIMED_OUT: &str = "Operation timed out after '30s'";

const HOST_CLOSED: &str = "Muse connection closed unexpectedly";
const NO_SESSION_MCP: &str = "Update Muse Code to a version that supports session MCP servers";

/// Node gives a Stop this long, and names the wait it cut off by the runtime's own words.
const INTERRUPT_TIMEOUT: Duration = Duration::from_secs(10);
const INTERRUPT_TIMED_OUT: &str = "All fibers interrupted without error";

/// How soon a refused turn leaves no rows of its own.
const REFUSED_AT_ONCE: Duration = Duration::from_millis(5);
/// `MUSE_DEFAULT_MODEL`: the catalog's default model.
pub(super) const DEFAULT_MODEL: &str = "default";

/// `MuseProviderCapabilitiesV2`.
pub fn capabilities() -> Value {
    json!({
        "runtimePolicy": {"enforcement": "native"},
        "sessions": {"supportsMultipleProviderThreadsPerSession": false,
            "supportsModelSwitchInSession": true, "supportsProviderSwitchingViaHandoff": true,
            "supportsRuntimeModeSwitchInSession": false, "pendingRequestsSurviveRestart": false},
        "threads": {"canCreateEmptyThread": true, "canReadThreadSnapshot": true,
            "canRollbackThread": false, "canForkThread": false, "canForkFromTurn": false,
            "canForkFromSubagentThread": false, "exposesNativeThreadId": true},
        "turns": {"exposesNativeTurnId": true, "emitsTurnStarted": true, "emitsTurnCompleted": true,
            "supportsInterrupt": true, "supportsNativeResume": false, "supportsActiveSteering": true,
            "supportsSteeringByInterruptRestart": false, "supportsQueuedMessages": true,
            "terminalStatusQuality": "strong"},
        "streaming": {"streamsAssistantText": true, "streamsReasoning": true,
            "streamsToolOutput": true, "streamsPlanText": false, "emitsMessageCompleted": true},
        "tools": {"exposesToolItemIds": true, "emitsToolStarted": true, "emitsToolCompleted": true,
            "emitsToolOutput": true, "supportsMcpTools": true, "supportsDynamicToolCallbacks": false},
        "approvals": {"supportsCommandApproval": true, "supportsFileReadApproval": true,
            "supportsFileChangeApproval": true, "supportsApplyPatchApproval": false,
            "approvalsHaveNativeRequestIds": true, "approvalCallbacksAreLiveOnly": true,
            "approvalsCanOriginateFromSubagents": true},
        "planning": {"emitsPlanUpdated": true, "emitsTodoList": true, "emitsProposedPlan": false,
            "supportsStructuredQuestions": true, "planDeltasHaveItemIds": false},
        "subagents": {"supportsSubagents": true, "exposesSubagentThreadIds": false,
            "emitsSubagentLifecycle": true, "canWaitForSubagents": false,
            "canCloseSubagents": false, "canForkSubagentThread": false},
        "context": {"acceptsSystemContext": false, "acceptsDeveloperContext": false,
            "acceptsSyntheticUserContext": true, "canGenerateSummaries": false,
            "canConsumeHandoffSummaries": true, "supportsDeltaHandoff": true,
            "supportsFullThreadHandoff": true, "maxRecommendedHandoffChars": null},
        "checkpointing": {"appCanCheckpointFilesystem": true, "supportsNestedCheckpointScopes": false,
            "providerCanRollbackConversation": false, "providerRollbackReturnsSnapshot": false,
            "providerCanReadConversationSnapshot": true},
        "identity": {"nativeThreadIds": "strong", "nativeTurnIds": "strong",
            "nativeItemIds": "strong", "nativeRequestIds": "strong"},
    })
}

enum Command {
    /// A request went unanswered, which fails the host.
    Fail(String),
    Interrupt,
    Respond {
        request_id: String,
        decision: Option<String>,
        answers: Option<Map<String, Value>>,
        reply: oneshot::Sender<Result<(), String>>,
    },
}

enum Interrupted {
    Already,
    /// The turn ended with its host.
    Ended(Vec<Event>),
    /// Muse must end the turn by then.
    By(tokio::time::Instant),
}

struct ActiveTurn {
    provider_turn_id: String,
    native_id: String,
    compact: bool,
    commands: mpsc::UnboundedSender<Command>,
}

/// The native session a host serves.
#[derive(Default)]
struct Binding {
    native_id: String,
    registered: bool,
    has_t3_mcp: bool,
    has_browser_tools: bool,
}

pub struct MuseSession {
    client: Mutex<Arc<AcpClient>>,
    /// Its host failed while no turn ran, so the next turn starts another (`relaunchable`).
    broken: AtomicBool,
    binding: Mutex<Binding>,
    inbound: tokio::sync::Mutex<mpsc::UnboundedReceiver<Inbound>>,
    /// What `initialize` granted.
    grants: Mutex<Vec<String>>,
    thread_id: String,
    instance_id: String,
    status: Arc<super::status::Status>,
    payload: Mutex<Value>,
    /// The session record as it was opened: every run starts by telling that one again.
    opened: Value,
    runtime_mode: String,
    workspace_root: String,
    active: Mutex<Option<Arc<ActiveTurn>>>,
    /// Answers to a workflow child's approvals while no turn runs.
    idle_commands: Mutex<Option<mpsc::UnboundedSender<Command>>>,
    /// The last turn, parked with what it left running for the next one to take over.
    parked: Mutex<Option<MuseTurn>>,
    /// A turn is about to start: the idle listener parks and lets go of `inbound`.
    wanted: tokio::sync::watch::Sender<bool>,
    /// `hasPendingBackgroundWork`: idle release waits for it.
    busy: AtomicBool,
    turns: AtomicU64,
    mcp: Mutex<Option<McpLease>>,
    gone: AtomicBool,
    closing: AtomicBool,
    /// A force stop kills the host; the turn's end waits until it settled the run.
    killed: AtomicBool,
}

#[derive(Default)]
pub struct Sessions {
    by_session: tokio::sync::Mutex<std::collections::HashMap<String, Arc<MuseSession>>>,
}

impl Sessions {
    /// The sessions with a running child or a held turn (`hasPendingBackgroundWork`).
    pub async fn busy_ids(&self) -> Vec<String> {
        self.by_session
            .lock()
            .await
            .iter()
            .filter(|(_, session)| session.busy.load(Ordering::SeqCst))
            .map(|(id, _)| id.clone())
            .collect()
    }

    async fn get(&self, provider_session_id: &str) -> Option<Arc<MuseSession>> {
        self.by_session
            .lock()
            .await
            .get(provider_session_id)
            .cloned()
    }

    pub async fn respond(
        &self,
        provider_session_id: &str,
        request_id: &str,
        decision: Option<&str>,
        answers: Option<&Map<String, Value>>,
    ) -> Result<bool, ProviderError> {
        let Some(session) = self.get(provider_session_id).await else {
            return Ok(false);
        };
        let commands = lock(&session.active)
            .as_ref()
            .map(|active| active.commands.clone())
            .or_else(|| lock(&session.idle_commands).clone())
            .ok_or_else(|| failed("This Muse request is no longer pending"))?;
        let (reply, answered) = oneshot::channel();
        commands
            .send(Command::Respond {
                request_id: request_id.to_owned(),
                decision: decision.map(str::to_owned),
                answers: answers.cloned(),
                reply,
            })
            .map_err(|_| failed("This Muse request is no longer pending"))?;
        answered
            .await
            .map_err(|_| failed("This Muse request is no longer pending"))?
            .map_err(failed)?;
        Ok(true)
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

    /// `steerTurn`: `turn/steer` adds the message to the running Muse turn. `None` when the
    /// session is not Muse's.
    pub async fn steer(
        &self,
        provider_session_id: &str,
        provider_turn_id: &str,
        message: &SteerMessage,
        attachments_dir: &std::path::Path,
    ) -> Option<Result<(), String>> {
        let session = self.get(provider_session_id).await?;
        let Some(active) = lock(&session.active)
            .clone()
            .filter(|active| active.provider_turn_id == provider_turn_id && !active.compact)
        else {
            return Some(Err("This Muse turn cannot be steered".to_owned()));
        };
        let parts = match prompt_parts(attachments_dir, &message.text, &message.attachments) {
            Ok(parts) => parts,
            Err(error) => return Some(Err(error)),
        };
        let params = json!({"expectedTurnId": active.native_id, "input": parts});
        Some(match session.request("turn/steer", params, None).await {
            Ok(result) if result["turnId"] == active.native_id.as_str() => Ok(()),
            Ok(_) => Err("Muse steering targeted a different turn".to_owned()),
            Err(error) => Err(error.message),
        })
    }

    pub async fn shutdown(&self) {
        let sessions: Vec<Arc<MuseSession>> = self
            .by_session
            .lock()
            .await
            .drain()
            .map(|(_, session)| session)
            .collect();
        futures_util::future::join_all(sessions.iter().map(|session| session.close())).await;
    }

    /// A force stop kills these sessions' hosts next (`true`), or found nothing to kill.
    pub async fn expect_kill(&self, provider_session_ids: &[String], expected: bool) {
        let sessions = self.by_session.lock().await;
        for session in provider_session_ids
            .iter()
            .filter_map(|id| sessions.get(id))
        {
            session.killed.store(expected, Ordering::SeqCst);
        }
    }

    pub async fn detach(&self, provider_session_id: &str) -> bool {
        let Some(session) = self.by_session.lock().await.remove(provider_session_id) else {
            return false;
        };
        session.close().await;
        true
    }

    /// `closeInstance`: the instance's Muse hosts stop; their ids, for the release records.
    pub async fn release_instance(&self, instance_id: &str) -> Vec<String> {
        let taken: Vec<(String, Arc<MuseSession>)> = {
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
}

impl MuseSession {
    fn client(&self) -> Arc<AcpClient> {
        lock(&self.client).clone()
    }

    fn native_id(&self) -> String {
        lock(&self.binding).native_id.clone()
    }

    async fn close(&self) {
        self.closing.store(true, Ordering::SeqCst);
        self.gone.store(true, Ordering::SeqCst);
        self.client().shutdown(Duration::from_secs(10)).await;
        lock(&self.mcp).take();
    }

    /// `updateSession` / `reportStartupPhase`: the record with `patch` applied.
    fn update(&self, patch: impl FnOnce(&mut Value)) -> Event {
        let now = now_iso();
        let payload = {
            let mut payload = lock(&self.payload);
            patch(&mut payload);
            payload["updatedAt"] = json!(now);
            payload.clone()
        };
        Event::new(
            &self.thread_id,
            "provider-session.updated",
            &now,
            canonical_session(payload),
        )
        .driver(Some(DRIVER))
        .instance(Some(&self.instance_id))
    }

    fn status_event(&self, status: &str, last_error: Option<&str>) -> Event {
        let last_error = last_error.map(|message| {
            muse_adapter::failure(message, "unknown", None, None)["message"].clone()
        });
        self.update(|payload| {
            payload["status"] = json!(status);
            payload["lastError"] = last_error.unwrap_or(Value::Null);
        })
    }

    /// The adapter's `request`: a command (with a fresh `commandId`) or a plain request.
    async fn request(
        &self,
        method: &str,
        params: Value,
        command_id: Option<&str>,
    ) -> Result<Value, RequestError> {
        let minted;
        let command_id = match command_id {
            Some(id) => id,
            None => {
                minted = muse_rpc::mint();
                &minted
            }
        };
        let params = muse_rpc::params(Some(&self.native_id()), params, Some(command_id));
        let client = self.client();
        let answer = async {
            // `Connection.command`'s own retries, which the adapter leaves on for a turn's start.
            let mut attempt = 1;
            loop {
                let closed_before = client.exited();
                let failure = match client.request(method, params.clone()).await {
                    Ok(result) => return Ok(result),
                    Err(error) => muse_rpc::failure(method, &error, closed_before),
                };
                if method != "turn/start" || !failure.retryable || attempt == 3 {
                    return Err(failure);
                }
                tokio::time::sleep(Duration::from_millis(25 << attempt)).await;
                attempt += 1;
            }
        };
        match tokio::time::timeout(REQUEST_TIMEOUT, answer).await {
            Ok(answer) => answer,
            Err(_) => {
                let listener = lock(&self.active)
                    .as_ref()
                    .map(|active| active.commands.clone())
                    .or_else(|| lock(&self.idle_commands).clone());
                if let Some(listener) = listener {
                    let _ = listener.send(Command::Fail(TIMED_OUT.to_owned()));
                }
                let message = format!("Muse {method} timed out; its host was closed");
                Err(RequestError {
                    timed_out: true,
                    ..RequestError::from(message)
                })
            }
        }
    }
}

/// The instance's settings entry.
fn instance(providers: &Providers, instance_id: &str) -> Value {
    super::instance_entry(&providers.engine().config, instance_id)
}

/// The instance's model catalog: the models its last status probe found.
fn catalog(providers: &Providers, instance_id: &str) -> Vec<Value> {
    super::status::cached_snapshot(&providers.engine().config.caches_dir(), instance_id)
        .and_then(|snapshot| snapshot["models"].as_array().cloned())
        .unwrap_or_default()
}

/// `resolveModel`: `default` is the catalog's default model.
pub(super) fn resolve_model(model: &str, catalog: &[Value]) -> Option<String> {
    if model != DEFAULT_MODEL {
        return Some(model.to_owned());
    }
    catalog
        .iter()
        .find(|entry| entry["isDefault"] == true && entry["isCustom"] != true)
        .and_then(|entry| str_field(entry, "slug").map(str::to_owned))
}

/// `selectionEffort`: the selected reasoning effort the model offers, else its default.
fn selection_effort(start: &RunStartContext, catalog: &[Value]) -> Option<String> {
    let model = resolve_model(start.model(), catalog)?;
    let selected = start.model_option("reasoningEffort");
    effort_for(&model, catalog, selected.and_then(Value::as_str))
}

/// `resolveMuseReasoningEffort`.
pub(super) fn effort_for(model: &str, catalog: &[Value], selected: Option<&str>) -> Option<String> {
    let fallback;
    let capabilities = match catalog.iter().find(|entry| entry["slug"] == model) {
        Some(entry) => &entry["capabilities"],
        None => {
            fallback = super::status_muse::model_capabilities(None);
            &fallback
        }
    };
    let descriptor = capabilities["optionDescriptors"]
        .as_array()?
        .iter()
        .find(|descriptor| descriptor["id"] == "reasoningEffort")?;
    if descriptor["type"] != "select" {
        return None;
    }
    let options = descriptor["options"].as_array()?;
    let selected =
        selected.filter(|selected| options.iter().any(|option| option["id"] == *selected));
    let current = selected.map(str::to_owned).or_else(|| {
        str_field(descriptor, "currentValue")
            .map(str::to_owned)
            .or_else(|| {
                options
                    .iter()
                    .find(|option| option["isDefault"] == true)
                    .and_then(|option| str_field(option, "id").map(str::to_owned))
            })
    })?;
    options
        .iter()
        .any(|option| option["id"] == current.as_str())
        .then_some(current)
}

/// `launchHost`: a `muse serve` of its own for the thread.
async fn launch_host(
    providers: &Providers,
    start: &RunStartContext,
    cwd: &str,
) -> Result<MuseHost, String> {
    let instance = instance(providers, start.instance_id());
    let mut env = muse_rpc::environment(&instance);
    env.push(("T3CODE_THREAD_ID".into(), start.thread_id.clone()));
    MuseHost::start(
        &muse_rpc::binary(&instance["config"]),
        &muse_rpc::session_args(&start.runtime_mode),
        &PathBuf::from(cwd),
        &env,
        false,
        Some(Agent {
            thread_id: Some(&start.thread_id),
            ..Agent::named("muse")
        }),
    )
    .await
}

/// `museCanonicalPath`.
fn canonical(path: &str) -> String {
    std::fs::canonicalize(path)
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| path.to_owned())
}

/// Opens Muse for this thread and tells the thread; [`register`] binds its native session.
async fn open_session(
    providers: &Arc<Providers>,
    start: &RunStartContext,
    provider_session_id: &str,
) -> Result<Arc<MuseSession>, ProviderError> {
    let instance_id = start.instance_id().to_owned();
    // Native realpath also corrects filesystem case, which Muse validates.
    let cwd = canonical(&start.cwd);
    let _installed = providers.installations.hold(&instance_id).await;
    let host = launch_host(providers, start, &cwd).await.map_err(|error| {
        let error = failed(format!("Muse SDK start failed: {error}"));
        super::open_failure(DRIVER, provider_session_id, error)
    })?;
    let now = now_iso();
    let payload = json!({
        "id": provider_session_id,
        "driver": DRIVER,
        "providerInstanceId": instance_id,
        "status": "ready",
        "cwd": cwd,
        "model": start.model(),
        "capabilities": capabilities(),
        "createdAt": now,
        "updatedAt": now,
        "lastError": null,
    });
    let session = Arc::new(MuseSession {
        client: Mutex::new(host.client),
        broken: AtomicBool::new(false),
        binding: Mutex::default(),
        inbound: tokio::sync::Mutex::new(host.inbound),
        grants: Mutex::new(host.granted),
        thread_id: start.thread_id.clone(),
        instance_id: instance_id.clone(),
        status: providers.status.clone(),
        payload: Mutex::new(payload.clone()),
        opened: canonical_session(payload),
        runtime_mode: start.runtime_mode.clone(),
        workspace_root: cwd,
        active: Mutex::new(None),
        idle_commands: Mutex::new(None),
        parked: Mutex::new(None),
        wanted: tokio::sync::watch::channel(false).0,
        busy: AtomicBool::new(false),
        turns: AtomicU64::new(0),
        mcp: Mutex::new(None),
        gone: AtomicBool::new(false),
        closing: AtomicBool::new(false),
        killed: AtomicBool::new(false),
    });
    providers
        .muse
        .by_session
        .lock()
        .await
        .insert(provider_session_id.to_owned(), session.clone());
    let mut attached = session_events(
        &start.thread_id,
        DRIVER,
        &instance_id,
        &session.opened,
        true,
    );
    attached.truncate(1);
    record(providers, attached).await;
    Ok(session)
}

/// `register`: binds the session's host to the thread's native session, on a new host when the
/// last one failed between turns; the answer tells whether it did.
async fn register(
    providers: &Arc<Providers>,
    session: &MuseSession,
    start: &RunStartContext,
    provider_session_id: &str,
) -> Result<bool, ProviderError> {
    let refused = |error: String| {
        eprintln!("provider: muse session failed to load its thread: {error}");
        start.load_failure(super::open_failure_text(DRIVER, provider_session_id))
    };
    // A host that just died is still being recorded by its listener.
    for _ in 0..100 {
        if !session.client().exited() || session.broken.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let relaunched = session.broken.load(Ordering::SeqCst);
    if relaunched {
        eprintln!("provider: relaunching the Muse host after a failure");
        let host = launch_host(providers, start, &session.workspace_root)
            .await
            .map_err(|error| refused(format!("Muse SDK start failed: {error}")))?;
        *session.inbound.lock().await = host.inbound;
        *lock(&session.grants) = host.granted;
        *lock(&session.client) = host.client;
        *lock(&session.binding) = Binding::default();
        session.broken.store(false, Ordering::SeqCst);
        record(providers, vec![session.status_event("ready", None)]).await;
    }
    let requested = start.provider_thread["nativeThreadRef"]["nativeId"].as_str();
    {
        let mut binding = lock(&session.binding);
        if binding.registered {
            return if requested.is_none_or(|id| id == binding.native_id) {
                Ok(false)
            } else {
                Err(refused(
                    "Open a new host to attach another Muse session".into(),
                ))
            };
        }
        binding.native_id = requested.map_or_else(muse_rpc::mint, str::to_owned);
    }
    let error = match bind(providers, session, start, requested.is_some()).await {
        Ok(()) => {
            lock(&session.binding).registered = true;
            return Ok(relaunched);
        }
        Err(error) => error,
    };
    // A host that only lacks the session can still serve a fresh one.
    if !error.missing_session {
        session.broken.store(true, Ordering::SeqCst);
        record(
            providers,
            vec![session.status_event("error", Some(&error.message))],
        )
        .await;
        session.client().shutdown(Duration::from_secs(10)).await;
    }
    if error.message == NO_SESSION_MCP {
        return Err(start.load_failure(format!("muse provider protocol error: {NO_SESSION_MCP}.")));
    }
    Err(refused(error.message))
}

async fn bind(
    providers: &Arc<Providers>,
    session: &MuseSession,
    start: &RunStartContext,
    resumes: bool,
) -> Result<(), RequestError> {
    let prepared = start.prepare_mcp(providers, false).await;
    if prepared.is_some() && !lock(&session.grants).iter().any(|cap| cap == "sessionMcp") {
        return Err(NO_SESSION_MCP.to_owned().into());
    }
    let lease = prepared
        .as_ref()
        .map(|(credential, _)| providers.mcp.hold(credential));
    *lock(&session.mcp) = lease;
    // Muse's required default fails runs if T3 tools are unreachable; make them optional.
    let config = prepared.as_ref().map(|(credential, _)| {
        json!({"mcpServers": {"t3-code": {"transport": "streamableHttp", "mode": "optional",
            "url": credential.endpoint,
            "headers": {"Authorization": credential.authorization_header}}}})
    });
    let permission_profile = muse_rpc::permission_profile(&start.runtime_mode);
    let approval_mode = muse_rpc::approval_mode(&start.runtime_mode);
    let result = if resumes {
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
        record(providers, vec![phase(Some("resume"))]).await;
        let mut params = json!({"excludeItems": true});
        if let Some(config) = config {
            params["config"] = config;
        }
        params["permissionProfile"] = json!(permission_profile);
        let resumed = session.request("session/resume", params, None).await;
        record(providers, vec![phase(None)]).await;
        resumed?
    } else {
        let mut params = json!({"workspaceRoot": session.workspace_root});
        if let Some(config) = config {
            params["config"] = config;
        }
        let catalog = catalog(providers, start.instance_id());
        if let Some(model) = resolve_model(start.model(), &catalog) {
            params["modelId"] = json!(model);
        }
        params["providerId"] = json!("meta");
        params["approvalMode"] = json!(approval_mode);
        params["permissionProfile"] = json!(permission_profile);
        session.request("session/start", params, None).await?
    };
    if result["session"]["sessionId"] != session.native_id().as_str() {
        return Err("Muse returned a different session identity"
            .to_owned()
            .into());
    }
    if result["history"]["noneReason"] == "projectionUnavailable" {
        return Err(
            "Muse cannot stream this session because its live view is unavailable"
                .to_owned()
                .into(),
        );
    }
    if resumes {
        session
            .request(
                "session/setApprovalMode",
                json!({"mode": approval_mode}),
                None,
            )
            .await?;
    }
    let mut binding = lock(&session.binding);
    binding.has_t3_mcp = prepared.is_some();
    binding.has_browser_tools = prepared
        .as_ref()
        .is_some_and(|(credential, _)| credential.capabilities.iter().any(|c| c == "preview"));
    lock(&session.payload)["model"] =
        json!(str_field(&result["session"], "modelId").unwrap_or(start.model()));
    Ok(())
}

/// The `provider-turn.start` effect for a Muse run.
pub(crate) async fn start_turn(
    providers: &Arc<Providers>,
    start: RunStartContext,
    run_id: &str,
) -> Result<(), ProviderError> {
    if start.interaction_mode == "plan" {
        return Err(failed("Muse Code does not support dedicated Plan mode"));
    }
    let instance_id = start.instance_id().to_owned();
    let provider_session_id = str_field(&start.provider_thread, "providerSessionId")
        .map(str::to_owned)
        .unwrap_or_else(|| ids::provider_session(&instance_id, &start.thread_id));
    let live = providers
        .muse
        .get(&provider_session_id)
        .await
        .filter(|session| !session.gone.load(Ordering::SeqCst));
    if let Some(live) = &live
        && live.runtime_mode != start.runtime_mode
    {
        return Err(failed("Runtime policy changes require a fresh Muse host"));
    }
    let session = match live {
        Some(session) => session,
        None => open_session(providers, &start, &provider_session_id).await?,
    };
    let generation = session.turns.fetch_add(1, Ordering::SeqCst) + 1;
    if super::background_compaction::nothing_to_compact(providers, &start, run_id, None).await? {
        schedule_idle_stop(providers.clone(), session, provider_session_id, generation);
        return Ok(());
    }
    let relaunched = register(providers, &session, &start, &provider_session_id).await?;
    let native_session_id = session.native_id();
    let handoffs = providers
        .prepare_handoffs(&start, &native_session_id, true, false)
        .await?;
    let mut events = session_events(
        &start.thread_id,
        DRIVER,
        &instance_id,
        &session.opened,
        false,
    );
    let (started, begun) = begin_run(
        &start,
        run_id,
        DRIVER,
        &provider_session_id,
        &native_session_id,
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
    if run_settled(providers.engine(), run_id).await {
        schedule_idle_stop(providers.clone(), session, provider_session_id, generation);
        return Ok(());
    }
    let catalog = catalog(providers, &instance_id);
    let continuation = start.provider_continuation;
    let compact = !continuation && start.text.trim().to_lowercase() == "/compact";
    let effort = selection_effort(&start, &catalog).filter(|_| !continuation);
    let target_model = resolve_model(start.model(), &catalog).filter(|_| !continuation);
    let mut opening = Vec::new();
    if let Some(model) = &target_model
        && lock(&session.payload)["model"] != model.as_str()
    {
        session
            .request(
                "session/setModel",
                json!({"model": {"modelId": model, "providerId": "meta"}}),
                None,
            )
            .await
            .map_err(|error| failed(error.message))?;
        lock(&session.payload)["model"] = json!(model);
    }
    let app_thread = {
        let thread_id = start.thread_id.clone();
        providers
            .engine()
            .read(move |connection| {
                Ok(crate::orchestration::mutations::load_thread(connection, &thread_id).ok())
            })
            .await
            .ok()
            .flatten()
            .unwrap_or(Value::Null)
    };
    session.wanted.send_replace(true);
    let mut inbound = session.inbound.lock().await;
    session.wanted.send_replace(false);
    let mut previous = lock(&session.parked).take();
    if previous.is_none() {
        // Notifications Muse sent before its first turn belong to no run.
        while inbound.try_recv().is_ok() {}
    }
    drop(inbound);
    // Compaction cannot join a running wake, so the wake stays held for its continuation.
    let held = previous
        .as_mut()
        .filter(|_| !compact)
        .and_then(|turn| turn.shared.take_wake());
    let native_id = held
        .as_ref()
        .filter(|_| continuation)
        .map_or_else(muse_rpc::mint, |wake| wake.native_id.clone());
    let attempt_id = str_field(&started.attempt, "id")
        .unwrap_or_default()
        .to_owned();
    let mut native_turn_ref = native_ref(&native_id);
    if compact {
        native_turn_ref["strength"] = json!("weak");
    }
    let provider_turn = json!({
        "id": ids::provider_turn(DRIVER, &format!("{instance_id}:{native_session_id}:{native_id}")),
        "providerThreadId": started.provider_thread_id,
        "nodeId": started.root_node_id,
        "runAttemptId": attempt_id,
        "nativeTurnRef": native_turn_ref,
        "ordinal": start.provider_turn_ordinal,
        "status": "running",
        "startedAt": now_iso(),
        "completedAt": null,
    });
    let ctx = MuseContext {
        thread_id: start.thread_id.clone(),
        run_id: run_id.to_owned(),
        root_node_id: started.root_node_id.clone(),
        provider_thread_id: started.provider_thread_id.clone(),
        provider_session_id: provider_session_id.clone(),
        instance_id: instance_id.clone(),
        app_thread,
        model_selection: started.run["modelSelection"].clone(),
    };
    let mut turn = MuseTurn::new(
        ctx,
        native_id.clone(),
        provider_turn,
        started.provider_thread.clone(),
        compact,
    );
    if let Some(previous) = previous {
        turn.follow(previous);
    }
    if let Some(wake) = held.as_ref().filter(|_| !continuation) {
        turn.joined.insert(wake.native_id.clone());
    }
    let run_ordinal = started.run["ordinal"].clone();
    let first = match &turn.shared.thread["firstRunOrdinal"] {
        Value::Null => run_ordinal.clone(),
        first => first.clone(),
    };
    let running = session.status_event("running", None);
    if relaunched {
        let mut thread = started.provider_thread.clone();
        thread["status"] = json!("idle");
        let event = Event::new(
            &start.thread_id,
            "provider-thread.updated",
            &now_iso(),
            thread,
        );
        record(providers, vec![started.tag(event).driver(Some(DRIVER))]).await;
    }
    opening.push(turn.turn_event());
    opening.push(turn.update_thread(json!({"status": "active",
        "firstRunOrdinal": first, "lastRunOrdinal": run_ordinal})));
    let (commands_tx, commands_rx) = mpsc::unbounded_channel();
    let active = Arc::new(ActiveTurn {
        provider_turn_id: turn.provider_turn_id().to_owned(),
        native_id: native_id.clone(),
        compact,
        commands: commands_tx,
    });
    *lock(&session.active) = Some(active.clone());
    providers
        .engine()
        .write(vec![running], Vec::new())
        .await
        .map_err(|error| failed(error.to_string()))?;
    // A wake's turn already runs in Muse; without one there is nothing left to show.
    let mut opening_end = (continuation && held.is_none()).then_some(("completed", None));
    let admitted = if continuation {
        Ok(())
    } else if compact {
        // The turn's terminal reports a declined compaction; only a broken host fails it.
        let request = session.request("session/compact", json!({}), Some(&native_id));
        match tell_unless_refused(providers, &mut opening, request).await {
            Ok(result) => match str_field(&result, "status") {
                Some("accepted") => Ok(()),
                Some("noop") => Err(str_field(&result, "reason")
                    .unwrap_or("Muse has no context to compact.")
                    .to_owned()),
                status => Err(format!(
                    "Muse returned an unsupported compaction status: {}",
                    status.unwrap_or("undefined")
                )),
            },
            // Only a host that stopped answering fails the compaction command itself.
            Err(error) if error.timed_out => {
                return fail_start(
                    providers,
                    session,
                    turn,
                    &started,
                    &provider_session_id,
                    error,
                )
                .await;
            }
            Err(error) => Err(error.message),
        }
    } else {
        let mut input = vec![
            json!({"type": "text", "text": runtime_notes(providers, &session, &lock(&session.payload).clone(), effort.as_deref(), &start.workspace_instructions())}),
        ];
        match prompt_parts(
            &providers.engine().config.attachments_dir(),
            &handoffs.prompt(&start.text),
            &start.attachments,
        ) {
            Err(error) => Err(error),
            Ok(parts) => {
                input.extend(parts);
                let extra_roots = start
                    .workspace
                    .extra_roots
                    .iter()
                    .map(|root| canonical(root));
                let workspace_roots: Vec<String> = std::iter::once(session.workspace_root.clone())
                    .chain(extra_roots)
                    .collect();
                let shown = handoffs.prompt(&start.text);
                let mut params = json!({
                    "input": input,
                    "displayText": if shown.is_empty() { "Image attachment" } else { shown.as_str() },
                    // Resumed sessions retain old roots; pin edits to the current checkouts.
                    "workspaceRoots": workspace_roots,
                    "ifBusy": "queue",
                });
                if let Some(effort) = &effort {
                    params["reasoningEffort"] = json!(effort);
                }
                let request = session.request("turn/start", params, Some(&native_id));
                match tell_unless_refused(providers, &mut opening, request).await {
                    Ok(result) if result["turnId"] == native_id.as_str() => Ok(()),
                    Ok(_) => {
                        return fail_start(
                            providers,
                            session,
                            turn,
                            &started,
                            &provider_session_id,
                            "Muse admitted the turn under an unexpected identity"
                                .to_owned()
                                .into(),
                        )
                        .await;
                    }
                    Err(error) => {
                        return fail_start(
                            providers,
                            session,
                            turn,
                            &started,
                            &provider_session_id,
                            error,
                        )
                        .await;
                    }
                }
            }
        }
    };
    if admitted.is_ok() {
        opening.extend(handoffs.marked(&start, run_id, "inline"));
    }
    providers
        .engine()
        .write(opening, Vec::new())
        .await
        .map_err(|error| failed(error.to_string()))?;
    if let Err(detail) = admitted {
        opening_end = Some(("failed", Some(detail)));
    }
    tokio::spawn(run_turn(
        providers.clone(),
        session,
        active,
        commands_rx,
        turn,
        started,
        provider_session_id,
        generation,
        opening_end,
        held.map(|wake| wake.events).unwrap_or_default(),
    ));
    Ok(())
}

/// Waits for Muse to admit the turn. Its own rows are told first, unless Muse refuses at once:
/// the run then counts as never delivered, and the next one hands its text over.
async fn tell_unless_refused<T>(
    providers: &Providers,
    opening: &mut Vec<Event>,
    request: impl Future<Output = T>,
) -> T {
    tokio::pin!(request);
    tokio::select! {
        biased;
        answer = &mut request => answer,
        () = tokio::time::sleep(REFUSED_AT_ONCE) => {
            record(providers, std::mem::take(opening)).await;
            request.await
        }
    }
}

/// A turn Muse did not admit (`startTurn` failed after the run started): the run settles with
/// `startRootRun`'s failed terminal and the session keeps the failure as its last error.
async fn fail_start(
    providers: &Arc<Providers>,
    session: Arc<MuseSession>,
    mut turn: MuseTurn,
    started: &Started,
    provider_session_id: &str,
    error: RequestError,
) -> Result<(), ProviderError> {
    *lock(&session.active) = None;
    turn.ended = true;
    let engine = providers.engine();
    if engine.stopping.load(Ordering::SeqCst) {
        return Ok(());
    }
    let dead = session.client().exited() || error.message.ends_with(muse_rpc::HOST_EOF);
    let mut events = failed_start_terminal(engine, started).await;
    if !error.timed_out {
        events.push(session.status_event("ready", Some(&error.message)));
        if dead {
            events.push(session.status_event("error", Some(HOST_CLOSED)));
        }
    }
    engine
        .write(events, checkpoint_effects(started))
        .await
        .map_err(|error| failed(error.to_string()))?;
    if error.timed_out {
        fail_host(
            providers,
            &session,
            provider_session_id,
            &mut turn,
            "failed",
            Some(TIMED_OUT),
            None,
        )
        .await;
        session.close().await;
        return Ok(());
    }
    schedule_idle_stop(
        providers.clone(),
        session.clone(),
        provider_session_id.to_owned(),
        session.turns.load(Ordering::SeqCst),
    );
    if dead {
        // The next turn starts another host for this session.
        *lock(&session.parked) = Some(turn);
        session.broken.store(true, Ordering::SeqCst);
        session.client().shutdown(Duration::from_secs(10)).await;
    } else {
        let providers = providers.clone();
        tokio::spawn(async move { listen_idle(&providers, &session, turn).await });
    }
    Ok(())
}

/// `buildRuntimeInstructions` for Muse, with T3's browser tool notes when the thread has them.
/// The adapter's `prompt`: the text with attachment paths, then each native image.
fn prompt_parts(
    dir: &std::path::Path,
    text: &str,
    attachments: &[Value],
) -> Result<Vec<Value>, String> {
    use super::attachments as files;
    let mut parts = Vec::new();
    let text = files::text_with_paths(text, attachments, dir);
    if !text.is_empty() {
        parts.push(json!({"type": "text", "text": text}));
    }
    for attachment in attachments.iter().filter(|a| files::is_native_image(a)) {
        let path = files::resolve_path(dir, attachment)
            .ok_or_else(|| "Muse image attachment is missing".to_owned())?;
        let bytes = std::fs::read(path).map_err(|_| "Cannot read Muse image".to_owned())?;
        parts.push(json!({
            "type": "image",
            "base64Data": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bytes),
            "mediaType": files::image_mime_from_bytes(&bytes)
                .unwrap_or(str_field(attachment, "mimeType").unwrap_or_default()),
        }));
    }
    if parts.is_empty() {
        return Err("Muse needs text or an image".to_owned());
    }
    Ok(parts)
}

fn runtime_notes(
    providers: &Providers,
    session: &MuseSession,
    payload: &Value,
    effort: Option<&str>,
    workspace: &str,
) -> String {
    let settings = crate::server_config::read_settings(&providers.engine().config.settings_path());
    let feedback = settings
        .get("agentFeedback")
        .and_then(|feedback| feedback.get("mode"))
        .and_then(Value::as_str)
        .filter(|_| lock(&session.binding).has_t3_mcp)
        .unwrap_or("off");
    let mut notes =
        super::instructions::runtime_instructions(&super::instructions::RuntimeInstructions {
            harness: "Muse Code",
            agent_feedback: feedback,
            model: str_field(payload, "model"),
            reasoning_effort: effort,
            pull_request_linking: true,
            workspace,
            ..Default::default()
        });
    if lock(&session.binding).has_browser_tools {
        notes.push('\n');
        notes.push_str(super::instructions::BROWSER_TOOL_INSTRUCTIONS.trim());
        notes.push('\n');
    }
    notes
}

fn schedule_idle_stop(
    providers: Arc<Providers>,
    session: Arc<MuseSession>,
    provider_session_id: String,
    generation: u64,
) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(super::idle::NO_RESUME_TIMEOUT).await;
            if session.turns.load(Ordering::SeqCst) != generation || lock(&session.active).is_some()
            {
                return;
            }
            // Closing the session would kill its children, or a dev server its agent started.
            if !session.busy.load(Ordering::SeqCst)
                && !has_agent_server_for_threads(vec![session.thread_id.clone()]).await
            {
                break;
            }
        }
        {
            let mut sessions = providers.muse.by_session.lock().await;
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
            eprintln!("muse: failed to record the idle stop: {error}");
        }
    });
}

#[allow(clippy::too_many_arguments)]
async fn run_turn(
    providers: Arc<Providers>,
    session: Arc<MuseSession>,
    _active: Arc<ActiveTurn>,
    mut commands: mpsc::UnboundedReceiver<Command>,
    mut turn: MuseTurn,
    mut started: Started,
    provider_session_id: String,
    generation: u64,
    opening_end: Option<(&'static str, Option<String>)>,
    held: Vec<(String, Value)>,
) {
    let engine = providers.engine().clone();
    let writer = Writer::new(engine.clone(), &started);
    let mut inbound = session.inbound.lock().await;
    let stopped = super::settled_by_command(&engine, &started.run_id);
    tokio::pin!(stopped);
    let mut stop_seen = false;
    let mut interrupt_deadline: Option<tokio::time::Instant> = None;
    // What a turn that broke its host leaves, written once its lost work is known.
    let mut broken: Option<Vec<Event>> = None;
    if let Some((status, detail)) = opening_end {
        writer.emit(turn.finish(status, detail, false, None));
    }
    for (method, params) in held {
        if turn.finished.is_some() {
            break;
        }
        if let Err(detail) = handle(&session, &mut turn, &method, &params, &mut |events| {
            writer.emit(events);
        }) {
            broken = Some(turn.finish("failed", Some(detail), true, None));
        }
    }
    while turn.finished.is_none() {
        let wait = |at: Option<tokio::time::Instant>| async move {
            match at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            message = inbound.recv() => match message {
                Some(Inbound::Notification { method, params }) => {
                    if let Err(detail) = handle(&session, &mut turn, &method, &params, &mut |events| {
                        writer.emit(events);
                    }) {
                        broken = Some(turn.finish("failed", Some(detail), true, None));
                    }
                    answer_for_user(&session, &mut turn, &mut |events| writer.emit(events)).await;
                }
                Some(Inbound::Request { id, method, .. }) => {
                    answer_server(&session, id, &method).await;
                }
                Some(Inbound::Response { .. } | Inbound::CaughtUp(_)) => {}
                Some(Inbound::Exited) | None => {
                    broken = Some(turn.finish("failed", Some(HOST_CLOSED.into()), true, None));
                }
            },
            Some(command) = commands.recv() => match command {
                Command::Fail(detail) => {
                    broken = Some(turn.finish("failed", Some(detail), true, None));
                }
                Command::Interrupt => match interrupt(&session, &mut turn).await {
                    Interrupted::Ended(events) => broken = Some(events),
                    Interrupted::By(deadline) => interrupt_deadline = Some(deadline),
                    Interrupted::Already => {}
                },
                Command::Respond { request_id, decision, answers, reply } => {
                    let _ = reply.send(respond(&session, &mut turn, &request_id,
                        decision.as_deref(), answers.as_ref()).await);
                }
            },
            () = &mut stopped, if !stop_seen => {
                stop_seen = true;
                match interrupt(&session, &mut turn).await {
                    Interrupted::Ended(events) => broken = Some(events),
                    Interrupted::By(deadline) => interrupt_deadline = Some(deadline),
                    Interrupted::Already => {}
                }
            }
            () = wait(turn.flush_at) => writer.emit(turn.flush()),
            () = wait(interrupt_deadline) => {
                broken = Some(turn.finish("failed",
                    Some(INTERRUPT_TIMED_OUT.into()), true, None));
            }
        }
    }
    drop(inbound);
    *lock(&session.active) = None;
    let finished = turn
        .finished
        .take()
        .expect("the loop ends on a finished turn");
    let failure_rows = std::mem::take(&mut turn.failure_rows);
    let is_broken = broken.is_some();
    let mut terminal = Vec::new();
    // A force stop kills the host and settles the run at once; what is left follows it.
    if session.killed.load(Ordering::SeqCst) && !stop_seen {
        stop_seen = tokio::time::timeout(super::KILL_SETTLE_TIMEOUT, &mut stopped)
            .await
            .is_ok();
    }
    let settled = stop_seen || run_settled(&engine, &started.run_id).await;
    if let Some(rows) = broken {
        fail_host(
            &providers,
            &session,
            &provider_session_id,
            &mut turn,
            finished.status,
            finished.detail.as_deref(),
            Some((&writer, rows, settled)),
        )
        .await;
    } else {
        terminal.push(session.status_event("ready", finished.detail.as_deref()));
    }
    terminal.extend(failure_rows);
    started.provider_thread = turn.shared.thread.clone();
    if settled || run_settled(&engine, &started.run_id).await {
        writer.finish(terminal, Vec::new()).await;
    } else {
        terminal = finalize(&engine, &started, finished.status, terminal).await;
        writer.finish(terminal, checkpoint_effects(&started)).await;
    }
    if is_broken {
        session.close().await;
    } else {
        schedule_idle_stop(
            providers.clone(),
            session.clone(),
            provider_session_id.clone(),
            generation,
        );
        listen_idle(&providers, &session, turn).await;
    }
}

/// `failHost` under a turn, or a compaction Stop ended: the host's session is released, with what
/// it still ran.
async fn fail_host(
    providers: &Arc<Providers>,
    session: &Arc<MuseSession>,
    provider_session_id: &str,
    turn: &mut MuseTurn,
    status: &str,
    detail: Option<&str>,
    rows: Option<(&Writer, Vec<Event>, bool)>,
) {
    let engine = providers.engine();
    // A force stop, or the server's own end, released the session, and told so.
    if engine.is_cut(&turn.ctx.run_id) || engine.stopping.load(Ordering::SeqCst) {
        return;
    }
    let stopped = status == "interrupted";
    let threads = vec![session.thread_id.clone()];
    let released_at = now_iso();
    let released =
        super::released_work(engine, threads.clone(), provider_session_id, !stopped).await;
    record(providers, vec![session.status_event("error", detail)]).await;
    let mut last: Option<(&Writer, Vec<Event>)> = None;
    if let Some((writer, mut rows, settled)) = rows {
        // A run a command settled keeps the idle thread that command left; its turn ends last.
        if settled {
            rows.retain(|event| event.kind != "provider-thread.updated");
            let ends = |event: &Event| event.kind == "provider-turn.updated";
            last = Some((writer, rows.extract_if(.., |event| ends(event)).collect()));
        }
        writer.emit(rows);
        writer.flush().await;
    }
    record(
        providers,
        turn.settle_observed(if stopped { "interrupted" } else { "failed" }),
    )
    .await;
    drop_session(providers, session, provider_session_id).await;
    if stopped {
        // The adapter tells its end, then the release that follows.
        for _ in 0..2 {
            record(providers, vec![session.status_event("stopped", None)]).await;
        }
    } else {
        let closed = vec![session.status_event("error", Some(super::failure::DEFAULT_MESSAGE))];
        super::record_exit(engine, closed, threads, provider_session_id, DRIVER).await;
    }
    if let Some((writer, rows)) = last {
        writer.emit(rows);
    }
    super::end_released(engine, released, released_at).await;
}

async fn drop_session(
    providers: &Providers,
    session: &Arc<MuseSession>,
    provider_session_id: &str,
) {
    let mut sessions = providers.muse.by_session.lock().await;
    if sessions
        .get(provider_session_id)
        .is_some_and(|live| Arc::ptr_eq(live, session))
    {
        sessions.remove(provider_session_id);
    }
}

async fn record(providers: &Providers, events: Vec<Event>) {
    if !events.is_empty()
        && let Err(error) = super::codex::write_by_thread(providers.engine(), events).await
    {
        eprintln!("muse: failed to record what a finished turn left running: {error}");
    }
}

/// Muse's children, and turns it starts by itself, keep reporting while no turn runs. Ends when
/// the next turn starts, parking `turn` for it.
async fn listen_idle(providers: &Arc<Providers>, session: &Arc<MuseSession>, mut turn: MuseTurn) {
    let mut wanted = session.wanted.subscribe();
    let (commands_tx, mut commands) = mpsc::unbounded_channel();
    let mut inbound = session.inbound.lock().await;
    *lock(&session.idle_commands) = Some(commands_tx);
    let failure = loop {
        if let Some(offer) = turn.shared.offer.take() {
            providers.continuations.offer(offer);
        }
        session.busy.store(turn.shared.busy(), Ordering::SeqCst);
        tokio::select! {
            biased;
            message = inbound.recv() => match message {
                Some(Inbound::Notification { method, params }) => {
                    let mut events = Vec::new();
                    let handled = handle(session, &mut turn, &method, &params, &mut |more| {
                        events.extend(more);
                    });
                    record_owned(providers, &turn, events).await;
                    if let Err(detail) = handled {
                        break detail;
                    }
                    let mut events = Vec::new();
                    answer_for_user(session, &mut turn, &mut |more| events.extend(more)).await;
                    record(providers, events).await;
                }
                Some(Inbound::Request { id, method, .. }) => {
                    answer_server(session, id, &method).await;
                }
                Some(Inbound::Response { .. } | Inbound::CaughtUp(_)) => {}
                Some(Inbound::Exited) | None => {
                    break HOST_CLOSED.to_owned();
                }
            },
            Some(command) = commands.recv() => match command {
                Command::Fail(detail) => break detail,
                Command::Interrupt => {}
                Command::Respond { request_id, decision, answers, reply } => {
                    let _ = reply.send(respond(session, &mut turn, &request_id,
                        decision.as_deref(), answers.as_ref()).await);
                }
            },
            () = async { let _ = wanted.wait_for(|wanted| *wanted).await; } => {
                *lock(&session.idle_commands) = None;
                *lock(&session.parked) = Some(turn);
                return;
            }
        }
    };
    drop(inbound);
    *lock(&session.idle_commands) = None;
    if session.closing.load(Ordering::SeqCst) {
        return;
    }
    // `failHost` without a turn: the next one starts another host for this session.
    turn.shared.take_wake();
    let mut events = vec![session.status_event("error", Some(&failure))];
    // A run whose work has all ended stopped hearing its provider.
    if turn.shared.busy() {
        events.push(turn.update_thread(json!({"status": "error"})));
    }
    events.extend(turn.settle_observed("failed"));
    record_owned(providers, &turn, events).await;
    session.busy.store(false, Ordering::SeqCst);
    let client = session.client();
    *lock(&session.parked) = Some(turn);
    session.broken.store(true, Ordering::SeqCst);
    client.shutdown(Duration::from_secs(10)).await;
}

/// Records what an ended turn's work reports. Its provider thread update is dropped once a later
/// run took the thread over (`writeIfProviderThreadOwner`).
async fn record_owned(providers: &Providers, turn: &MuseTurn, mut events: Vec<Event>) {
    if events
        .iter()
        .any(|event| event.kind == "provider-thread.updated")
    {
        let id = turn.ctx.provider_thread_id.clone();
        let stored = providers
            .engine()
            .read(move |connection| {
                crate::orchestration::sink::read_payload(
                    connection,
                    "orchestration_v2_projection_provider_threads",
                    "provider_thread_id",
                    &id,
                )
            })
            .await
            .ok()
            .flatten();
        let owned = stored
            .is_some_and(|stored| stored["lastRunOrdinal"] == turn.shared.thread["lastRunOrdinal"]);
        if !owned {
            events.retain(|event| event.kind != "provider-thread.updated");
        }
    }
    record(providers, events).await;
}

async fn answer_server(session: &MuseSession, id: Value, method: &str) {
    let _ = if method == "approval/request" || method == "userInput/request" {
        session.client().respond(id, json!({})).await
    } else {
        session
            .client()
            .respond_error(
                id,
                -32601,
                &format!("Unsupported Muse server request: {method}"),
            )
            .await
    };
}

/// Muse does not propagate allow-all to workflow children, so T3 accepts for the user and asks
/// them only when Muse refuses that.
async fn answer_for_user(
    session: &MuseSession,
    turn: &mut MuseTurn,
    emit: &mut (dyn FnMut(Vec<Event>) + Send),
) {
    for request_id in std::mem::take(&mut turn.shared.auto_approve) {
        if respond(session, turn, &request_id, Some("accept"), None)
            .await
            .is_err()
        {
            let events = turn.show_request(&request_id);
            if !events.is_empty() {
                emit(events);
                emit(vec![session.status_event("waiting", None)]);
            }
        }
    }
}

/// `interruptTurn`: Muse interrupts a joined turn first, then this one; the turn ends when
/// `turn/completed` arrives (a deadline later, the host is failed). A compaction cannot be
/// interrupted: its host closes.
async fn interrupt(session: &MuseSession, turn: &mut MuseTurn) -> Interrupted {
    if turn.interrupt_requested {
        return Interrupted::Already;
    }
    turn.interrupt_requested = true;
    if turn.compact {
        session.client().shutdown(Duration::from_secs(10)).await;
        return Interrupted::Ended(turn.finish("interrupted", None, true, None));
    }
    let deadline = tokio::time::Instant::now() + INTERRUPT_TIMEOUT;
    let asked = async {
        for joined in turn.joined.iter().chain([&turn.native_id]) {
            let params = json!({"turnId": joined});
            if let Err(error) = session.request("turn/interrupt", params, None).await {
                eprintln!("muse: {}", error.message);
            }
        }
    };
    let _ = tokio::time::timeout_at(deadline, asked).await;
    Interrupted::By(deadline)
}

/// `respondToRuntimeRequest`.
async fn respond(
    session: &MuseSession,
    turn: &mut MuseTurn,
    request_id: &str,
    decision: Option<&str>,
    answers: Option<&Map<String, Value>>,
) -> Result<(), String> {
    let index = turn
        .shared
        .pending
        .iter()
        .position(|entry| entry.id() == request_id)
        .ok_or_else(|| "This Muse request is no longer pending".to_owned())?;
    let native = turn.shared.pending[index].native.clone();
    if !turn.shared.pending[index].question {
        let choice = decision.and_then(|decision| {
            muse_adapter::approval_choices(&native)
                .into_iter()
                .find(|(known, _)| *known == decision)
                .map(|(_, choice)| choice)
        });
        let Some(choice) = choice else {
            return Err("Muse did not offer this approval decision".into());
        };
        // Recorded first: Muse can settle the approval before it acknowledges the command.
        turn.shared.pending[index].response = Some(json!({"decision": decision}));
        let result = session
            .request(
                "approval/decide",
                json!({"approvalId": native["approvalId"],
                    "requirementId": native["currentRequirementId"],
                    "choiceId": choice["choiceId"]}),
                None,
            )
            .await;
        if result.is_err()
            && let Some(entry) = turn
                .shared
                .pending
                .iter_mut()
                .find(|entry| entry.id() == request_id)
        {
            entry.response = None;
        }
        return result.map(|_| ()).map_err(String::from);
    }
    let mut out = Vec::new();
    for question in native["questions"].as_array().into_iter().flatten() {
        let raw =
            answers.and_then(|answers| question["id"].as_str().and_then(|id| answers.get(id)));
        let values: Vec<String> = match raw {
            Some(Value::String(value)) => vec![value.clone()],
            Some(Value::Array(values)) => {
                let mut unique: Vec<String> = Vec::new();
                for value in values.iter().filter_map(Value::as_str) {
                    if !unique.iter().any(|known| known == value) {
                        unique.push(value.to_owned());
                    }
                }
                unique
            }
            _ => return Err("Invalid Muse protocol response".into()),
        };
        let labels: Vec<&str> = question["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|option| option["label"].as_str())
            .collect();
        let selected: Vec<&String> = values
            .iter()
            .filter(|value| labels.contains(&value.as_str()))
            .collect();
        let free_text = values
            .iter()
            .filter(|value| !selected.contains(value))
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        if free_text.encode_utf16().count() > 500 || (free_text.is_empty() && selected.is_empty()) {
            return Err("Muse needs a nonempty answer with at most 500 custom characters".into());
        }
        let selection = &question["selection"];
        let single = selection["mode"] == "single";
        let min = selection["minSelections"].as_u64().unwrap_or(0) as usize;
        let max = selection["maxSelections"]
            .as_u64()
            .map_or(usize::MAX, |max| max as usize);
        if (single && selected.len() > 1)
            || (!selected.is_empty() && (selected.len() < min || selected.len() > max))
        {
            return Err("Muse question selection count is invalid".into());
        }
        let mut answer = json!({"questionId": question["id"]});
        if !selected.is_empty() {
            if single {
                answer["selectedLabel"] = json!(selected[0]);
            } else {
                answer["selectedLabels"] = json!(selected);
            }
        }
        if !free_text.is_empty() {
            answer[if selected.is_empty() {
                "freeText"
            } else {
                "note"
            }] = json!(free_text);
        }
        out.push(answer);
    }
    if let Some(answers) = answers {
        turn.shared.pending[index].response = Some(json!({"answers": answers}));
    }
    let result = session
        .request(
            "userInput/answer",
            json!({"userInputId": native["userInputId"], "answers": out}),
            None,
        )
        .await;
    if result.is_err()
        && let Some(entry) = turn
            .shared
            .pending
            .iter_mut()
            .find(|entry| entry.id() == request_id)
    {
        entry.response = None;
    }
    result.map(|_| ()).map_err(String::from)
}

/// `handleNotification`, with the active turn or the one that ended last. An error means the host
/// must be failed.
fn handle(
    session: &MuseSession,
    turn: &mut MuseTurn,
    method: &str,
    params: &Value,
    emit: &mut (dyn FnMut(Vec<Event>) + Send),
) -> Result<(), String> {
    // Account-wide: it carries no session id.
    if method == "usage/changed" {
        match super::status_muse::usage_report(params) {
            Some(report) => {
                turn.shared.usage = Some(params.clone());
                session.status.report_usage(&session.instance_id, report);
            }
            None => eprintln!("provider: skipped an unreadable Muse {method}"),
        }
        return Ok(());
    }
    if params["sessionId"] != session.native_id().as_str() {
        return Ok(());
    }
    if method == "view/gap" {
        return Err("Muse delivery gap requires session recovery".into());
    }
    let unreadable = || {
        if muse_protocol::readable(method, params) {
            return Ok(false);
        }
        if muse_protocol::is_informational(method) {
            eprintln!("provider: skipped an unreadable Muse {method}");
            return Ok(true);
        }
        Err("Invalid Muse protocol response".to_owned())
    };
    if method == "session/contextUsage" {
        if unreadable()? {
            return Ok(());
        }
        if !turn.ended || turn.shared.listening() {
            emit(turn.on_context_usage(params));
        }
        return Ok(());
    }
    let item = matches!(method, "item/started" | "item/updated" | "item/completed")
        .then(|| &params["item"]);
    if item.is_some() {
        unreadable()?;
    }
    if let Some(events) = item.and_then(|item| turn.on_ended_owner_item(item)) {
        emit(events);
        return Ok(());
    }
    // Child approvals use their own run ids and can outlive turns; they bypass turn routing.
    if params.get("subagentOrigin").is_some() && method.starts_with("approval/") {
        unreadable()?;
        on_request(session, turn, method, params, true, emit);
        return Ok(());
    }
    let turn_id = str_field(params, "turnId");
    let held = |turn: &MuseTurn| turn.shared.wake().map(|wake| wake.native_id.clone());
    if method == "turn/started"
        && let Some(turn_id) = turn_id
        && (turn.ended || turn_id != turn.native_id)
        && held(turn).as_deref() != Some(turn_id)
    {
        if turn.ended {
            if turn.shared.wake().is_none() {
                turn.hold_wake(turn_id);
            }
        } else if !turn.compact {
            turn.joined.insert(turn_id.to_owned());
        }
    }
    // Muse compacts the latest run, which can be the held wake; its compaction item ends this turn.
    let compaction =
        !turn.ended && turn.compact && item.is_some_and(|item| item["kind"] == "compaction");
    if !compaction && let Some(wake) = turn.shared.wake_mut() {
        let event_turn = turn_id.or_else(|| item.and_then(|item| str_field(item, "turnId")));
        if event_turn == Some(wake.native_id.as_str()) {
            wake.events.push((method.to_owned(), params.clone()));
            return Ok(());
        }
    }
    if turn.ended {
        return Ok(());
    }
    if let Some(turn_id) = turn_id
        && !turn.owns(turn_id)
        && !turn.compact
    {
        return Ok(());
    }
    if unreadable()? {
        return Ok(());
    }
    match method {
        "item/started" | "item/updated" | "item/completed" => {
            let (events, ended) = turn.on_item(method, &params["item"]);
            emit(events);
            if let Some((status, detail)) = ended {
                emit(turn.finish(status, detail, false, None));
            }
        }
        "item/delta" => turn.on_delta(params),
        "turn/completed" => {
            if turn.compact || turn_id != Some(turn.native_id.as_str()) {
                return Ok(());
            }
            let (status, detail, quota) = turn.on_completed(params);
            emit(turn.finish(status, detail, false, quota.as_ref()));
        }
        "approval/requested"
        | "approval/updated"
        | "approval/resolved"
        | "userInput/requested"
        | "userInput/settled" => on_request(session, turn, method, params, false, emit),
        "session/tokenUsage" => emit(turn.on_token_usage(params)),
        "session/todoListChanged" => emit(turn.on_todo(params)),
        "turn/retryScheduled" | "turn/modelRetryScheduled" => {
            emit(turn.on_retry(method, params));
        }
        _ => {}
    }
    Ok(())
}

/// `handleRequestEvent`.
fn on_request(
    session: &MuseSession,
    turn: &mut MuseTurn,
    method: &str,
    params: &Value,
    child: bool,
    emit: &mut (dyn FnMut(Vec<Event>) + Send),
) {
    if matches!(method, "approval/resolved" | "userInput/settled") {
        emit(turn.on_request_settled(method, params, child));
        if !turn.shared.pending.iter().any(|entry| entry.shown) {
            let status = if turn.ended { "ready" } else { "running" };
            emit(vec![session.status_event(status, None)]);
        }
        return;
    }
    if method == "approval/updated"
        && !turn
            .shared
            .pending
            .iter()
            .any(|entry| !entry.question && entry.native["approvalId"] == params["approvalId"])
    {
        return;
    }
    let auto_approve = child && session.runtime_mode == "full-access";
    let events = turn.publish_request(method == "userInput/requested", params, child, auto_approve);
    if !events.is_empty() {
        emit(events);
        emit(vec![session.status_event("waiting", None)]);
    }
}
