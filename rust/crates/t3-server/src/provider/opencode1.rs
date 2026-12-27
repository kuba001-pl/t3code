//! OpenCode 1.x (`packages/provider-opencode/src/server/adapter.ts`): one `opencode serve`
//! process and one provider session per thread, driven over HTTP and its event stream.
//! `opencode1_state.rs` turns events into records; this module orders them, makes the requests
//! between the steps, and runs a thread's turns.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use futures_util::future::BoxFuture;
use futures_util::{FutureExt as _, StreamExt as _};
use reqwest::Method;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use super::continuations::{Offer, Waiting};
use super::cursor_adapter::failure;
use super::opencode::{
    agent_feedback, command_of, host_cwd, instance, load_key, trim_message_text,
};
use super::opencode_adapter::{self as adapter, Ctx, DRIVER, native_ref};
use super::opencode_runs::RunOutput;
use super::opencode1_server::{self as server, CallError, Client, Connection};
use super::opencode1_state::{
    self as state, Begin, Idle, Signal, State, Wake, permission_rules, question_answers, same_rules,
};
use super::{
    ProviderError, Providers, RunStartContext, START_FAILED, begin_run, canonical_session, failed,
    instructions, lock, record_failed_start, run_settled, session_events,
};
use crate::host::local_servers::has_agent_server_for_threads;
use crate::orchestration::engine::CommitError;
use crate::orchestration::ids;
use crate::orchestration::sink::{Event, read_payload};
use crate::time::{now_iso, now_ms};

const STOP_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const DESCENDANTS_TIMEOUT: Duration = Duration::from_secs(15);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
const STATUS_RETRY: Duration = Duration::from_millis(250);
const REQUEST_ROUTE_RETRIES: u32 = 5;
const STREAM_GONE: &str =
    "OpenCode event stream has ended; reconnect the provider session before starting another turn.";

/// What a turn needs of a model's catalog entry.
#[derive(Clone, Default)]
pub(super) struct CatalogModel {
    pub(super) window: Option<i64>,
    pub(super) limit: Option<super::opencode1_compaction::Limit>,
    pub(super) variants: HashSet<String>,
}

/// `readOpenCodeCatalogModel`; `None` when the catalog could not be read, `Some(None)` when it
/// does not list the model.
pub(super) async fn read_catalog_model(
    client: &Client,
    provider: &str,
    id: &str,
) -> Option<Option<CatalogModel>> {
    let list = tokio::time::timeout(REQUEST_TIMEOUT, client.get("/provider"))
        .await
        .ok()?
        .ok()?;
    // Only what this model needs is kept: the list can hold several megabytes.
    let entry = list["all"]
        .as_array()?
        .iter()
        .find(|entry| entry["id"] == provider)
        .and_then(|entry| entry["models"].get(id));
    Some(entry.map(|entry| {
        CatalogModel {
            window: entry["limit"]["input"]
                .as_i64()
                .or_else(|| entry["limit"]["context"].as_i64()),
            limit: super::opencode1_compaction::Limit::of(entry),
            variants: entry["variants"]
                .as_object()
                .map(|variants| variants.keys().cloned().collect())
                .unwrap_or_default(),
        }
    }))
}

pub struct Session {
    me: Weak<Self>,
    pub(super) providers: Weak<Providers>,
    instance_id: String,
    id: String,
    thread_id: String,
    cwd: String,
    connection: Connection,
    pub(super) client: Client,
    /// T3's own instructions, fixed when its MCP server was added.
    system_prompt: Option<String>,
    pub(super) state: Mutex<State>,
    /// Orders events with turn installation, so a held wake replays before later events.
    events: tokio::sync::Mutex<()>,
    /// A turn's installation and Stop take turns.
    lifecycle: tokio::sync::Mutex<()>,
    /// Models read from the catalog; `None` for one it does not list.
    pub(super) models: Mutex<HashMap<String, Option<CatalogModel>>>,
    /// OpenCode's `compaction` config once read, and the output cap its server runs with.
    pub(super) compaction_config: Mutex<Option<Value>>,
    pub(super) output_token_max: i64,
    /// The last message id's millisecond and its place in it.
    clock: Mutex<(i64, i64)>,
    /// `/command` requests still open, which answer only when their generation ends.
    commands: Mutex<Vec<Signal>>,
    /// Message ids whose arrival admits a `/command`.
    receipts: Mutex<HashMap<String, Signal>>,
    loaded_key: Mutex<Option<String>>,
    /// The folder list and grants of the turn the session last ran (`runtimePolicy.workspace`).
    workspace: Mutex<(String, Vec<String>)>,
    own_thread_id: Mutex<Option<String>>,
    lease: Mutex<Option<super::mcp::McpLease>>,
    turns: AtomicU64,
    /// When the session last ran a turn or OpenCode last reported something of it.
    last_activity: Mutex<tokio::time::Instant>,
    tasks: Mutex<Vec<tokio::task::AbortHandle>>,
}

#[derive(Default)]
pub struct Sessions {
    by_id: tokio::sync::Mutex<HashMap<String, Arc<Session>>>,
    /// Opening takes a process start, so only openings of the same session wait for each other.
    opening: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

pub(super) fn session_path(session_id: &str, rest: &str) -> String {
    format!("/session/{session_id}{rest}")
}

fn protocol(detail: impl std::fmt::Display) -> String {
    format!("{DRIVER} provider protocol error: {detail}")
}

/// The session id of a 1.x thread. A thread last run by OpenCode 2 names that generation's shared
/// session, which cannot serve it.
fn session_id_of(provider_thread: &Value, instance_id: &str, thread_id: &str) -> String {
    provider_thread["providerSessionId"]
        .as_str()
        .filter(|id| !id.ends_with(":shared"))
        .map_or_else(
            || ids::provider_session(instance_id, thread_id),
            str::to_owned,
        )
}

pub(super) fn selection_option<'a>(selection: &'a Value, id: &str) -> Option<&'a str> {
    selection["options"]
        .as_array()?
        .iter()
        .find(|option| option["id"] == id)?["value"]
        .as_str()
        .filter(|value| !value.trim().is_empty())
}

/// Runs a request until it answers or `abort` fires.
async fn abortable<T>(abort: &Signal, request: impl Future<Output = T>) -> Option<T> {
    tokio::select! {
        biased;
        () = abort.wait() => None,
        answer = request => Some(answer),
    }
}

impl Sessions {
    pub(super) async fn get(&self, provider_session_id: &str) -> Option<Arc<Session>> {
        self.by_id.lock().await.get(provider_session_id).cloned()
    }

    pub async fn live_ids(&self) -> Vec<String> {
        self.by_id.lock().await.keys().cloned().collect()
    }

    /// `hasPendingBackgroundWork`; `None` when there is no such session.
    pub async fn has_background_work(&self, provider_session_id: &str) -> Option<bool> {
        let session = self.by_id.lock().await.get(provider_session_id).cloned()?;
        let works = lock(&session.state).has_background_work();
        Some(works)
    }

    pub async fn is_live(&self, provider_session_id: &str) -> bool {
        self.by_id.lock().await.contains_key(provider_session_id)
    }

    /// `openSession`; whether it was opened now.
    async fn open(
        &self,
        providers: &Arc<Providers>,
        launch: &super::opencode_server::Launch,
        opening: &RunStartContext,
        id: &str,
    ) -> Result<(Arc<Session>, bool), ProviderError> {
        let gate = lock(&self.opening)
            .entry(id.to_owned())
            .or_default()
            .clone();
        let _gate = gate.lock().await;
        if let Some(live) = self.get(id).await {
            return Ok((live, false));
        }
        let _installed = providers.installations.hold(opening.instance_id()).await;
        let session = Session::open(providers, launch, opening, id)
            .await
            .map_err(|error| super::open_failure(DRIVER, id, error))?;
        self.by_id
            .lock()
            .await
            .insert(id.to_owned(), session.clone());
        Ok((session, true))
    }

    pub async fn interrupt(
        &self,
        provider_session_id: &str,
        provider_turn_id: &str,
    ) -> Option<Result<(), ProviderError>> {
        let session = self.get(provider_session_id).await?;
        Some(session.interrupt_turn(provider_turn_id).await)
    }

    pub async fn steer(
        &self,
        provider_session_id: &str,
        provider_turn_id: &str,
        message: &super::SteerMessage,
    ) -> Option<Result<(), String>> {
        let session = self.get(provider_session_id).await?;
        Some(session.steer_turn(provider_turn_id, message).await)
    }

    /// `respondToRuntimeRequest`; `None` when the session is not a live 1.x one.
    pub async fn respond(
        &self,
        provider_session_id: &str,
        request_id: &str,
        decision: Option<&str>,
        answers: Option<&Map<String, Value>>,
    ) -> Option<Result<(), String>> {
        let session = self.get(provider_session_id).await?;
        Some(session.respond(request_id, decision, answers).await)
    }

    pub async fn detach(&self, provider_session_id: &str) -> bool {
        let Some(session) = self.by_id.lock().await.remove(provider_session_id) else {
            return false;
        };
        session.close().await;
        true
    }

    pub async fn release_instance(&self, instance_id: &str) -> Vec<String> {
        let taken: Vec<Arc<Session>> = {
            let mut sessions = self.by_id.lock().await;
            sessions
                .extract_if(|_, session| session.instance_id == instance_id)
                .map(|(_, session)| session)
                .collect()
        };
        futures_util::future::join_all(taken.iter().map(|session| session.close())).await;
        server::close_helper(Some(instance_id)).await;
        taken.iter().map(|session| session.id.clone()).collect()
    }

    pub async fn shutdown(&self) {
        let sessions: Vec<Arc<Session>> = self
            .by_id
            .lock()
            .await
            .drain()
            .map(|(_, session)| session)
            .collect();
        futures_util::future::join_all(sessions.iter().map(|session| session.close())).await;
        server::close_helper(None).await;
    }
}

/// Runs the events of one session until it closes.
async fn follow(session: Weak<Session>, mut events: mpsc::UnboundedReceiver<Value>) {
    while let Some(event) = events.recv().await {
        let Some(session) = session.upgrade() else {
            return;
        };
        if let Err(error) = session.handle(&event).await {
            session.stream_ended(&error.to_string()).await;
            return;
        }
    }
    if let Some(session) = session.upgrade() {
        session
            .stream_ended("OpenCode event stream ended unexpectedly.")
            .await;
    }
}

/// Stops a session no turn used since `generation`.
fn schedule_idle_stop(session: &Arc<Session>) {
    let generation = session.turns.load(Ordering::SeqCst);
    *lock(&session.last_activity) = tokio::time::Instant::now();
    let session = Arc::downgrade(session);
    tokio::spawn(async move {
        let mut pin = super::idle::Pin::default();
        let mut wait = super::IDLE_TIMEOUT;
        loop {
            tokio::time::sleep(wait).await;
            let Some(session) = session.upgrade() else {
                return;
            };
            let Some(providers) = session.providers.upgrade() else {
                return;
            };
            let idle = |session: &Session| {
                session.turns.load(Ordering::SeqCst) == generation
                    && !lock(&session.state).any_active()
            };
            if !idle(&session) {
                return;
            }
            let last_activity = *lock(&session.last_activity);
            let quiet = last_activity.elapsed();
            if quiet < super::IDLE_TIMEOUT {
                wait = super::IDLE_TIMEOUT.saturating_sub(quiet);
                continue;
            }
            wait = super::IDLE_TIMEOUT;
            // Closing the session would kill a dev server its agent started.
            let serves = has_agent_server_for_threads(vec![session.thread_id.clone()]).await;
            if (serves || lock(&session.state).has_background_work())
                && pin.holds(last_activity, serves)
            {
                continue;
            }
            {
                let mut sessions = providers.opencode.v1.by_id.lock().await;
                let live = sessions
                    .get(&session.id)
                    .is_some_and(|live| Arc::ptr_eq(live, &session));
                if !live || !idle(&session) {
                    return;
                }
                sessions.remove(&session.id);
            }
            session.close().await;
            session.record_status(&providers, "stopped", None).await;
            return;
        }
    });
}

impl Session {
    async fn open(
        providers: &Arc<Providers>,
        launch: &super::opencode_server::Launch,
        opening: &RunStartContext,
        id: &str,
    ) -> Result<Arc<Self>, ProviderError> {
        if let Some(broken) = providers.status.refuse_broken(opening.instance_id()).await {
            return Err(ProviderError::Known(broken));
        }
        let connection = server::connect(launch, &opening.cwd)
            .await
            .map_err(failed)?;
        if let Some(broken) = super::status_opencode::broken_version(&connection.version) {
            connection.close().await;
            return Err(ProviderError::Known(broken));
        }
        let client = connection.client.clone();
        let output_token_max =
            super::opencode1_compaction::output_token_max(launch, connection.external);
        let instance_id = opening.instance_id().to_owned();
        let mcp = providers.mcp.read(&opening.thread_id);
        let has_mcp = mcp.is_some() && !connection.external;
        let capability = |name: &str| {
            mcp.as_ref()
                .is_some_and(|config| config.capabilities.iter().any(|known| known == name))
        };
        let system_prompt = instructions::orchestration_system_prompt(
            has_mcp,
            capability("device"),
            capability("preview"),
        );
        if let Some(config) = mcp.as_ref().filter(|_| has_mcp) {
            let added = client
                .post(
                    "/mcp",
                    &json!({"name": "t3-code", "config": {
                        "type": "remote",
                        "url": config.endpoint,
                        "headers": {"Authorization": config.authorization_header},
                        "oauth": false,
                    }}),
                )
                .await;
            if let Err(error) = added {
                connection.close().await;
                return Err(failed(error.to_string()));
            }
            // A server T3 starts serves this session alone; an external one shares what is added
            // with every client in the directory, so it gets none.
            for server in &config.tools.servers {
                add_user_mcp(&client, server).await;
            }
        }
        let now = now_iso();
        let record = canonical_session(json!({
            "id": id,
            "driver": DRIVER,
            "providerInstanceId": instance_id,
            "status": "ready",
            "cwd": opening.cwd,
            "model": opening.model(),
            "capabilities": adapter::capabilities_v1(),
            "createdAt": now,
            "updatedAt": now,
            "lastError": null,
        }));
        let (events, answered) = client.events();
        let session = Arc::new_cyclic(|me| Self {
            me: me.clone(),
            providers: Arc::downgrade(providers),
            instance_id,
            id: id.to_owned(),
            thread_id: opening.thread_id.clone(),
            cwd: opening.cwd.clone(),
            connection,
            client,
            system_prompt,
            state: Mutex::new(State::new(&opening.thread_id, record)),
            events: tokio::sync::Mutex::default(),
            lifecycle: tokio::sync::Mutex::default(),
            models: Mutex::default(),
            compaction_config: Mutex::default(),
            output_token_max,
            clock: Mutex::new((-1, 0)),
            commands: Mutex::default(),
            receipts: Mutex::default(),
            loaded_key: Mutex::default(),
            workspace: Mutex::default(),
            own_thread_id: Mutex::default(),
            lease: Mutex::default(),
            turns: AtomicU64::new(0),
            last_activity: Mutex::new(tokio::time::Instant::now()),
            tasks: Mutex::default(),
        });
        session.keep(tokio::spawn(follow(session.me.clone(), events)));
        if let Some(mut exited) = session.connection.exited() {
            let weak = session.me.clone();
            session.keep(tokio::spawn(async move {
                let code = exited
                    .wait_for(Option::is_some)
                    .await
                    .ok()
                    .and_then(|code| *code);
                if let (Some(code), Some(session)) = (code, weak.upgrade()) {
                    session.server_exited(code).await;
                }
            }));
        }
        // Prompts sent before the subscription would miss their first events.
        let _ = answered.await;
        Ok(session)
    }

    fn keep(&self, task: tokio::task::JoinHandle<()>) {
        lock(&self.tasks).push(task.abort_handle());
    }

    async fn close(&self) {
        let roots: Vec<String> = {
            let mut state = lock(&self.state);
            state.closing = true;
            for thread in &mut state.threads {
                thread.wake = None;
            }
            let ids = state.threads.iter().map(|thread| thread.session_id.clone());
            ids.filter(|id| state.root_of(id) == *id).collect()
        };
        for task in lock(&self.tasks).drain(..) {
            task.abort();
        }
        if self.connection.external {
            let stops = roots.iter().map(|root| async move {
                let path = session_path(root, "/abort");
                let abort = self.client.call(Method::POST, &path, None);
                let _ = tokio::time::timeout(CLOSE_TIMEOUT, abort).await;
                let _ = tokio::time::timeout(CLOSE_TIMEOUT, self.abort_descendants(root)).await;
            });
            futures_util::future::join_all(stops).await;
        }
        lock(&self.lease).take();
        self.connection.close().await;
    }

    async fn record_status(&self, providers: &Providers, status: &str, error: Option<&str>) {
        let mut record = lock(&self.state).session_record();
        record["status"] = json!(status);
        record["lastError"] = json!(error);
        record["updatedAt"] = json!(now_iso());
        let events = session_events(&self.thread_id, DRIVER, &self.instance_id, &record, false);
        if let Err(error) = providers.engine().write(events, Vec::new()).await {
            eprintln!("opencode: failed to record the session's end: {error}");
        }
    }

    /// Hands what the last step produced to the commit queues.
    async fn publish(&self) {
        let Some(providers) = self.providers.upgrade() else {
            return;
        };
        let loose = lock(&self.state).flush(providers.engine());
        if loose.is_empty() {
            return;
        }
        *lock(&self.last_activity) = tokio::time::Instant::now();
        if let Err(error) = providers.engine().write(loose, Vec::new()).await {
            eprintln!("opencode: failed to record a session update: {error}");
        }
    }

    async fn handle(self: &Arc<Self>, event: &Value) -> Result<(), CallError> {
        let _permit = self.events.lock().await;
        let done = self.accept(event).await;
        self.publish().await;
        done
    }

    async fn accept(self: &Arc<Self>, event: &Value) -> Result<(), CallError> {
        let next = lock(&self.state).accept(event);
        if let Some((thread, session_id, wake)) = next.offer {
            self.offer(&thread, session_id, wake).await;
        }
        if next.route {
            self.route(event, false).await?;
        }
        Ok(())
    }

    /// `offerWake`: asks for a run that takes the work OpenCode started.
    async fn offer(self: &Arc<Self>, thread_id: &str, session_id: String, wake: u64) {
        self.publish().await;
        let Some(providers) = self.providers.upgrade() else {
            return;
        };
        let message_id = format!(
            "message:thread:{}:ordinal:1:{}",
            ids::enc(thread_id),
            ids::uuid()
        );
        let command = json!({
            "type": "message.dispatch",
            "commandId": format!("provider-continuation:{message_id}"),
            "threadId": thread_id,
            "messageId": message_id,
            "text": "Background task completed.",
            "notification": {"source": {"kind": "background_task"}, "outcome": "updated",
                "summary": "Background activity updated"},
            "attachments": [],
            "dispatchMode": {"type": "queue_after_active"},
            "createdBy": "agent",
            "creationSource": "provider",
        });
        providers.continuations.offer(Offer {
            command,
            work: Some(Arc::new(OfferedWake {
                session: Arc::downgrade(self),
                session_id,
                wake,
            })),
        });
    }

    /// `routeEvent`. `inherited` marks a held event a foreground turn replays: its session's
    /// status is not that turn's, whose own prompt has yet to run. An error ends the stream.
    async fn route(&self, event: &Value, inherited: bool) -> Result<(), CallError> {
        let kind = event["type"].as_str().unwrap_or_default();
        let properties = &event["properties"];
        let session_id = properties["sessionID"].as_str().unwrap_or_default();
        if inherited && matches!(kind, "session.status" | "session.idle" | "session.error") {
            return Ok(());
        }
        match kind {
            "server.connected" => lock(&self.state).on_connected(),
            "message.updated" => {
                let message = &properties["info"];
                if message["role"] == "assistant" {
                    let counted = lock(&self.state).count_assistant_message(session_id, message);
                    if let Some(turn) = counted {
                        self.report_running_usage(turn);
                    }
                    lock(&self.state).on_assistant_message(session_id, message, !inherited);
                } else {
                    self.on_user_message(session_id, message).await?;
                }
            }
            "session.compacted" => lock(&self.state).on_compacted(session_id),
            "message.part.updated" => {
                let part = &properties["part"];
                let turn = lock(&self.state).on_part(part);
                match turn {
                    Some(turn) if part["type"] == "step-finish" => self.report_running_usage(turn),
                    Some(turn) => self.on_tool(turn, part).await?,
                    None => {}
                }
            }
            "message.part.delta" => lock(&self.state).on_delta(properties),
            "todo.updated" => lock(&self.state).on_todos(session_id, &properties["todos"]),
            "permission.asked" => self.ask("permission", properties).await,
            "question.asked" => self.ask("question", properties).await,
            "permission.replied" | "question.replied" | "question.rejected" => {
                let request = properties["requestID"].as_str().unwrap_or_default();
                let status = if kind == "question.rejected" {
                    "cancelled"
                } else {
                    "resolved"
                };
                lock(&self.state).on_request_settled(request, status);
            }
            "session.created" | "session.updated" => {
                lock(&self.state).on_session(&properties["info"], kind == "session.created");
            }
            "session.deleted" => {
                let deleted = properties["info"]["id"].as_str().unwrap_or_default();
                lock(&self.state).on_deleted(deleted);
            }
            "session.status" => match properties["status"]["type"].as_str() {
                Some(status @ ("busy" | "retry")) => {
                    lock(&self.state).on_busy(session_id, status == "retry");
                }
                Some("idle") => {
                    let known = lock(&self.state).thread(session_id).is_some();
                    self.on_idle(session_id, known).await;
                }
                _ => {}
            },
            "session.idle" => self.on_idle(session_id, true).await,
            "session.error" => {
                let ended = lock(&self.state).on_error(properties);
                for (turn, status, failure, broken) in ended {
                    self.finish(turn, status, Some(failure), broken).await;
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn on_idle(&self, session_id: &str, settles_quiet: bool) {
        let idle = lock(&self.state).on_idle(session_id);
        let settles = match idle {
            Idle::Held => false,
            Idle::Quiet => settles_quiet,
            Idle::Ends {
                turn,
                status,
                settles,
            } => {
                self.finish(turn, status, None, false).await;
                settles
            }
        };
        if settles {
            lock(&self.state).settle_launched(session_id, None);
        }
    }

    async fn on_user_message(&self, session_id: &str, message: &Value) -> Result<(), CallError> {
        let id = message["id"].as_str().unwrap_or_default();
        if let Some(receipt) = lock(&self.receipts).get(id) {
            receipt.fire();
        }
        let unplaced = lock(&self.state).needs_position(session_id, id);
        if unplaced {
            self.publish().await;
            let messages = self.messages(session_id).await?;
            let mut users = messages
                .iter()
                .filter(|entry| entry["info"]["role"] == "user");
            let count = users.clone().count();
            let index = users.position(|entry| entry["info"]["id"] == id);
            lock(&self.state).set_position(session_id, index.unwrap_or(count) as i64 + 1);
        }
        let reconcile = lock(&self.state).on_user_message(session_id, message);
        if let Some(turn) = reconcile {
            self.reconcile(turn);
        }
        Ok(())
    }

    async fn on_tool(&self, turn: u64, part: &Value) -> Result<(), CallError> {
        let name = part["tool"].as_str().unwrap_or_default();
        if !name.eq_ignore_ascii_case("task") {
            let unknown = lock(&self.state).needs_mcp_servers(turn, part);
            if unknown {
                self.publish().await;
                let read = tokio::time::timeout(Duration::from_secs(1), self.client.get("/mcp"));
                if let Ok(Ok(Value::Object(servers))) = read.await {
                    let names = servers.into_iter().map(|(name, _)| name).collect();
                    lock(&self.state).set_mcp_servers(turn, names);
                }
            }
            lock(&self.state).on_tool(turn, part);
            return Ok(());
        }
        let attach = lock(&self.state).note_subagent(turn, part);
        if let Some(attach) = attach {
            self.publish().await;
            let path = session_path(&attach.session_id, "");
            let native = self.client.get(&path).await?;
            let parent = self.permission_rules(&attach.runtime_mode);
            let rules = lock(&self.state).child_permission(&attach, part, &native, &parent);
            self.write_rules(&attach.session_id, &rules).await?;
            lock(&self.state).attach_child(attach, part, rules, parent);
        }
        lock(&self.state).emit_subagent(part, None);
        Ok(())
    }

    fn disabled_skills(&self) -> Vec<String> {
        self.providers
            .upgrade()
            .and_then(|providers| providers.mcp.read(&self.thread_id))
            .map(|config| config.tools.disabled_skills)
            .unwrap_or_default()
    }

    fn permission_rules(&self, runtime_mode: &str) -> Vec<Value> {
        let extra_roots = lock(&self.workspace).1.clone();
        permission_rules(runtime_mode, &extra_roots, &self.disabled_skills())
    }

    async fn write_rules(&self, session_id: &str, rules: &[Value]) -> Result<(), CallError> {
        let path = session_path(session_id, "");
        let body = json!({"permission": rules});
        self.client
            .call(Method::PATCH, &path, Some(&body))
            .await
            .map(|_| ())
    }

    /// `applyPermissionRules`.
    async fn apply_rules(&self, session_id: &str, runtime_mode: &str) -> Result<(), CallError> {
        let rules = self.permission_rules(runtime_mode);
        let changes = lock(&self.state).rule_changes(session_id, &rules);
        for (target, wanted) in changes {
            let same = lock(&self.state)
                .thread(&target)
                .is_some_and(|thread| same_rules(&thread.permission, &wanted));
            if !same {
                self.write_rules(&target, &wanted).await?;
            }
            lock(&self.state).rules_written(&target, wanted, &rules);
        }
        Ok(())
    }

    /// `routeRuntimeRequest`: a child's request can come before the task call that names it.
    async fn ask(&self, native_type: &'static str, request: &Value) {
        let id = request["id"].as_str().unwrap_or_default().to_owned();
        if lock(&self.state).is_routing(&id) || self.show(native_type, request).await {
            return;
        }
        if !lock(&self.state).begin_routing(&id) {
            return;
        }
        let (session, request) = (self.me.clone(), request.clone());
        self.keep(tokio::spawn(async move {
            for retry in 0..REQUEST_ROUTE_RETRIES {
                tokio::time::sleep(Duration::from_millis((200 << retry).min(2_000))).await;
                let Some(session) = session.upgrade() else {
                    return;
                };
                if session.show(native_type, &request).await {
                    break;
                }
            }
            if let Some(session) = session.upgrade() {
                lock(&session.state).end_routing(&id);
            }
        }));
    }

    async fn show(&self, native_type: &'static str, request: &Value) -> bool {
        let session_id = request["sessionID"].as_str().unwrap_or_default();
        let mut shown = lock(&self.state).show_request(native_type, request);
        if !shown && self.find_owner(session_id).await {
            shown = lock(&self.state).show_request(native_type, request);
        }
        if shown {
            self.publish().await;
        }
        shown
    }

    /// `resolveSessionOwner` for a session no event placed: whether its parents lead to a known one.
    async fn find_owner(&self, session_id: &str) -> bool {
        if lock(&self.state).known_owner(session_id).is_some() {
            return false;
        }
        let mut hops = Vec::new();
        let mut cursor = session_id.to_owned();
        for _ in 0..5 {
            let Ok(info) = self.client.get(&session_path(&cursor, "")).await else {
                return false;
            };
            let Some(parent) = info["parentID"].as_str().map(str::to_owned) else {
                return false;
            };
            hops.push(cursor);
            let mut state = lock(&self.state);
            if let Some(owner) = state.known_owner(&parent) {
                state.adopt(hops, &owner);
                return true;
            }
            drop(state);
            cursor = parent;
        }
        false
    }

    /// `finalizeTurn`.
    async fn finish(&self, turn: u64, status: &'static str, failure: Option<Value>, broken: bool) {
        let Some(providers) = self.providers.upgrade() else {
            return;
        };
        let ending = lock(&self.state).end_turn(turn, status, failure, broken);
        if let Some(ending) = ending {
            self.end(&providers, ending).await;
        }
    }

    async fn end(&self, providers: &Arc<Providers>, mut ending: state::Ending) {
        self.publish().await;
        let started = lock(&self.state).root_started(&ending);
        if let Some(started) = started {
            ending.superseded = super::superseded(providers.engine(), &started).await;
        }
        // Prompts read the catalog only for variants; a completed turn needs its context window.
        if ending.reads_window {
            self.read_model(&ending.model).await;
        }
        let window = lock(&self.models)
            .get(ending.model.trim())
            .and_then(|model| model.as_ref()?.window);
        let limited = lock(&self.state).finish_turn(providers.engine(), &ending, window);
        self.publish().await;
        if limited {
            let (status, instance_id) = (providers.status.clone(), self.instance_id.clone());
            tokio::spawn(async move { status.refresh_usage(&instance_id).await });
        }
        if let Some(session) = self.me.upgrade()
            && !lock(&self.state).any_active()
        {
            schedule_idle_stop(&session);
        }
    }

    pub(super) async fn read_model(&self, model: &str) -> Option<Option<CatalogModel>> {
        let (provider, id) = server::parse_model(model)?;
        let key = format!("{provider}/{id}");
        if let Some(known) = lock(&self.models).get(&key) {
            return Some(known.clone());
        }
        let entry = read_catalog_model(&self.client, provider, id).await?;
        lock(&self.models).insert(key, entry.clone());
        Some(entry)
    }

    /// The event stream is lost for good.
    async fn stream_ended(&self, detail: &str) {
        let threads: Vec<(String, Option<u64>)> = {
            let mut state = lock(&self.state);
            state.clear_activity();
            if state.closing {
                return;
            }
            state.fail_stream(detail);
            let threads = state.threads.iter();
            threads
                .map(|thread| (thread.session_id.clone(), thread.active))
                .collect()
        };
        self.publish().await;
        for (session_id, turn) in threads {
            if let Some(turn) = turn {
                let failure = failure(detail, "transport_error", None);
                self.finish(turn, "failed", Some(failure), true).await;
            }
            lock(&self.state).settle_launched(&session_id, Some("failed"));
            self.publish().await;
        }
        // The release is the last word on the session, after what its turns said.
        let said: Vec<_> = {
            let state = lock(&self.state);
            state
                .runs
                .values()
                .filter_map(RunOutput::committed)
                .collect()
        };
        futures_util::future::join_all(said).await;
        self.release().await;
    }

    /// `ProviderSessionManager` ends a session whose stream ended; the next turn opens another.
    async fn release(&self) {
        let (Some(providers), Some(session)) = (self.providers.upgrade(), self.me.upgrade()) else {
            return;
        };
        self.record_status(&providers, "error", Some(super::failure::STREAM_CLOSED))
            .await;
        lock(&self.state).closing = true;
        // The next session prepares a credential of its own.
        lock(&self.lease).take();
        {
            let mut sessions = providers.opencode.v1.by_id.lock().await;
            if sessions
                .get(&self.id)
                .is_some_and(|live| Arc::ptr_eq(live, &session))
            {
                sessions.remove(&self.id);
            }
        }
        // Closing aborts the task this runs in.
        tokio::spawn(async move { session.close().await });
    }

    async fn server_exited(&self, code: i32) {
        let detail = format!("OpenCode server exited unexpectedly ({code}).");
        let turns = {
            let mut state = lock(&self.state);
            if state.closing {
                return;
            }
            state.fail_stream(&detail)
        };
        self.publish().await;
        for turn in turns {
            let failure = failure(&detail, "transport_error", None);
            self.finish(turn, "failed", Some(failure), true).await;
        }
    }

    /// `reconcilePromptAdmission`: an idle seen before OpenCode confirmed a prompt may be the last
    /// turn's, so OpenCode's own status decides.
    fn reconcile(&self, turn: u64) {
        let Some(generation) = lock(&self.state).begin_reconcile(turn) else {
            return;
        };
        let session = self.me.clone();
        self.keep(tokio::spawn(async move {
            let Some(session) = session.upgrade() else {
                return;
            };
            session.run_reconcile(turn, generation).await;
            lock(&session.state).end_reconcile(turn, generation);
        }));
    }

    async fn run_reconcile(&self, turn: u64, generation: u64) {
        let Some(session_id) = lock(&self.state)
            .turns
            .get(&turn)
            .map(|turn| turn.session_id.clone())
        else {
            return;
        };
        while lock(&self.state).admits(turn, generation) {
            let sequence = lock(&self.state).status_sequence(turn);
            let read = tokio::time::timeout(REQUEST_TIMEOUT, self.client.get("/session/status"));
            let busy = match read.await {
                Ok(Ok(statuses)) => {
                    let kind = statuses[&session_id]["type"].as_str();
                    Some(!matches!(kind, None | Some("idle")))
                }
                _ => None,
            };
            {
                let mut state = lock(&self.state);
                if !state.admits(turn, generation) {
                    return;
                }
                if state.status_sequence(turn) != sequence {
                    continue;
                }
                if busy.is_some() {
                    state.admission_known(turn);
                }
            }
            match busy {
                Some(false) => {
                    self.finish(turn, "completed", None, false).await;
                    return;
                }
                Some(true) => return,
                None => tokio::time::sleep(STATUS_RETRY).await,
            }
        }
    }

    /// `makeOpenCodeMessageId`: OpenCode orders messages by id, so it sorts by time.
    pub(super) fn message_id(&self) -> String {
        const ALPHABET: &[u8; 62] =
            b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
        let now = now_ms();
        let counter = {
            let mut clock = lock(&self.clock);
            *clock = (now, if clock.0 == now { clock.1 + 1 } else { 1 });
            clock.1
        };
        let time = (now * 0x1000 + counter) & 0xffff_ffff_ffff;
        let mut bytes = [0u8; 28];
        let _ = getrandom::fill(&mut bytes);
        let random: String = bytes
            .iter()
            .map(|byte| ALPHABET[usize::from(*byte) % ALPHABET.len()] as char)
            .collect();
        format!("msg_{time:012x}{random}")
    }

    pub(super) async fn messages(&self, session_id: &str) -> Result<Vec<Value>, CallError> {
        let messages = self
            .client
            .get(&session_path(session_id, "/message"))
            .await?;
        Ok(match messages {
            Value::Array(messages) => messages,
            _ => Vec::new(),
        })
    }

    async fn abort(&self, session_id: &str) -> Result<(), CallError> {
        self.client
            .call(Method::POST, &session_path(session_id, "/abort"), None)
            .await
            .map(|_| ())
    }

    /// `abortDescendants`: every session below `root`, the first failure reported once all were
    /// asked.
    async fn abort_descendants(&self, root: &str) -> Result<(), CallError> {
        let permits = tokio::sync::Semaphore::new(8);
        let visited = Mutex::new(HashSet::from([root.to_owned()]));
        tokio::time::timeout(
            DESCENDANTS_TIMEOUT,
            self.abort_tree(root.to_owned(), false, &permits, &visited),
        )
        .await
        .unwrap_or_else(|_| Err(CallError::timed_out("session.children")))
    }

    fn abort_tree<'a>(
        &'a self,
        session_id: String,
        abort: bool,
        permits: &'a tokio::sync::Semaphore,
        visited: &'a Mutex<HashSet<String>>,
    ) -> BoxFuture<'a, Result<(), CallError>> {
        let found = |result: Result<Value, CallError>| match result {
            Err(error) if error.not_found() => Ok(Value::Null),
            result => result,
        };
        async move {
            let mut outcome = Ok(());
            if abort {
                let _permit = permits.acquire().await;
                let path = session_path(&session_id, "/abort");
                outcome = found(self.client.call(Method::POST, &path, None).await).map(|_| ());
            }
            let children = {
                let _permit = permits.acquire().await;
                found(
                    self.client
                        .get(&session_path(&session_id, "/children"))
                        .await,
                )
            };
            let children = match children {
                Ok(children) => children,
                Err(error) => return outcome.and(Err(error)),
            };
            let fresh: Vec<String> = children
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|child| child["id"].as_str())
                .filter(|child| lock(visited).insert((*child).to_owned()))
                .map(str::to_owned)
                .collect();
            let below = futures_util::stream::iter(fresh)
                .map(|child| self.abort_tree(child, true, permits, visited))
                .buffered(8)
                .collect::<Vec<_>>()
                .await;
            below.into_iter().fold(outcome, Result::and)
        }
        .boxed()
    }

    /// `cleanupSessionWork`: native aborts target the whole session, so all of it is waited for.
    async fn stop_work(
        &self,
        root: &str,
        aborted: impl Future<Output = Result<(), CallError>>,
    ) -> Result<(), CallError> {
        let aborted = aborted.await;
        let descendants = self.abort_descendants(root).await;
        lock(&self.state).interrupt_launched(root);
        self.publish().await;
        aborted.and(descendants)
    }

    async fn abort_root(&self, root: &str) -> Result<(), CallError> {
        tokio::time::timeout(STOP_TIMEOUT, self.abort(root))
            .await
            .unwrap_or_else(|_| Err(CallError::timed_out("session.abort")))
    }

    /// `cancelWake`. The caller holds the lifecycle gate.
    async fn cancel_wake(&self, session_id: &str, wake: u64) -> Result<(), CallError> {
        let Some((offered, mut admission, settled)) =
            lock(&self.state).cancel_wake(session_id, wake)
        else {
            return Ok(());
        };
        // OpenCode publishes a prompt's message before it can be cancelled, and a prompt that asks
        // for no reply never runs, so an undecided wake is aborted anyway.
        let running = offered || {
            let decided = admission.wait_for(Option::is_some);
            tokio::time::timeout(REQUEST_TIMEOUT, decided)
                .await
                .ok()
                .and_then(|decided| decided.ok().and_then(|decided| *decided))
                .unwrap_or(true)
        };
        let root_abort = async {
            if running {
                self.abort_root(session_id).await
            } else {
                Ok(())
            }
        };
        let stopped = self.stop_work(session_id, root_abort).await;
        if stopped.is_err() && !settled.fired() {
            lock(&self.state).fail(failure(
                "OpenCode cancellation failed before native idle; reconnect the provider session.",
                "transport_error",
                None,
            ));
            self.publish().await;
        }
        lock(&self.state).drop_wake(session_id, wake);
        stopped
    }

    fn abort_commands(&self) {
        for command in lock(&self.commands).iter() {
            command.fire();
        }
    }

    /// `interruptTurn`. Without a running turn, Stop ends what still runs in the background.
    async fn interrupt_turn(&self, provider_turn_id: &str) -> Result<(), ProviderError> {
        let Some(root) = lock(&self.state).root_session() else {
            return Ok(());
        };
        let _gate = self.lifecycle.lock().await;
        let (active, asked) = {
            let state = lock(&self.state);
            (state.active(&root), state.root_turn(provider_turn_id))
        };
        if active.is_none() {
            self.abort_commands();
            let wake = lock(&self.state)
                .thread(&root)
                .and_then(|thread| thread.wake.as_ref().map(|wake| wake.id));
            let stopped = match wake {
                Some(wake) => self.cancel_wake(&root, wake).await,
                None => self.stop_work(&root, async { Ok(()) }).await,
            };
            return stopped.map_err(|error| failed(error.to_string()));
        }
        let Some((_, turn)) = asked else {
            return Err(failed(protocol(format!(
                "OpenCode turn {provider_turn_id} is not active"
            ))));
        };
        self.abort_commands();
        let pending = lock(&self.state).interrupt(turn);
        if let Some(settled) = pending {
            let _ = tokio::time::timeout(REQUEST_TIMEOUT, settled.wait()).await;
        }
        let abort = async {
            match self.abort_root(&root).await {
                Err(error) if lock(&self.state).undo_interrupt(turn) => Err(error),
                _ => Ok(()),
            }
        };
        self.stop_work(&root, abort).await.map_err(|error| {
            if error.timed_out {
                ProviderError::Unresponsive(error.to_string())
            } else {
                failed(error.to_string())
            }
        })
    }

    /// `turnPromptOptions` and the prompt around them. OpenCode runs each step with the options of
    /// the latest user message, so a steer repeats them.
    fn prompt_body(&self, turn: u64, message_id: &str, parts: Vec<Value>) -> Option<Value> {
        let providers = self.providers.upgrade()?;
        let (selection, interaction_mode) = {
            let state = lock(&self.state);
            let turn = state.turns.get(&turn)?;
            (turn.selection.clone(), turn.interaction_mode.clone())
        };
        let slug = selection["model"].as_str().unwrap_or_default();
        let (provider, model) = server::parse_model(slug)?;
        let feedback = if self.system_prompt.is_some() {
            agent_feedback(&providers)
        } else {
            "off".to_owned()
        };
        let runtime = instructions::runtime_instructions(&instructions::RuntimeInstructions {
            harness: "OpenCode",
            agent_feedback: &feedback,
            model: Some(slug),
            pull_request_linking: true,
            workspace: &lock(&self.workspace).0.clone(),
            ..Default::default()
        });
        let system = match &self.system_prompt {
            Some(prompt) => format!("{prompt}\n\n{runtime}"),
            None => runtime,
        };
        let agent = selection_option(&selection, "agent")
            .or_else(|| (interaction_mode == "plan").then_some("plan"));
        let mut body = json!({
            "messageID": message_id,
            "model": {"providerID": provider, "modelID": model},
        });
        if let Some(agent) = agent {
            body["agent"] = json!(agent);
        }
        body["system"] = json!(system);
        if let Some(variant) =
            selection_option(&selection, "variant").filter(|variant| *variant != "t3:default")
        {
            body["variant"] = json!(variant);
        }
        body["parts"] = json!(parts);
        Some(body)
    }

    /// `submitPrompt`: sends a prompt, or runs the command it names. `Ok` once OpenCode took it, or
    /// when `abort` fired first.
    async fn submit(
        self: &Arc<Self>,
        turn: u64,
        generation: u64,
        mut body: Value,
        text: &str,
        abort: &Signal,
    ) -> Result<(), CallError> {
        let Some(session_id) = lock(&self.state)
            .turns
            .get(&turn)
            .map(|turn| turn.session_id.clone())
        else {
            return Ok(());
        };
        let message_id = body["messageID"].as_str().unwrap_or_default().to_owned();
        let slug = format!(
            "{}/{}",
            body["model"]["providerID"].as_str().unwrap_or_default(),
            body["model"]["modelID"].as_str().unwrap_or_default()
        );
        // Only a confirmed catalog mismatch can invalidate a saved variant.
        if let Some(variant) = body["variant"].as_str().map(str::to_owned) {
            match abortable(abort, self.read_model(&slug)).await {
                None => return Ok(()),
                Some(Some(Some(model))) if !model.variants.contains(&variant) => {
                    if let Some(body) = body.as_object_mut() {
                        body.shift_remove("variant");
                    }
                }
                Some(_) => {}
            }
        }
        let command = match command_of(text) {
            None => None,
            Some((name, arguments)) => {
                let read = tokio::time::timeout(REQUEST_TIMEOUT, self.client.get("/command"));
                let Some(listed) = abortable(abort, read).await else {
                    return Ok(());
                };
                let known = matches!(&listed, Ok(Ok(Value::Array(commands)))
                    if commands.iter().any(|command| command["name"] == name));
                known.then_some((name, arguments))
            }
        };
        if abort.fired() || !lock(&self.state).sending(turn, &message_id) {
            return Ok(());
        }
        let Some((name, arguments)) = command else {
            let path = session_path(&session_id, "/prompt_async");
            return match abortable(abort, self.client.post(&path, &body)).await {
                Some(answer) => answer.map(|_| ()),
                None => Ok(()),
            };
        };
        let mut request = json!({"messageID": message_id, "command": name,
            "arguments": arguments, "model": slug});
        for key in ["agent", "variant"] {
            if let Some(value) = body.get(key) {
                request[key] = value.clone();
            }
        }
        request["parts"] = body["parts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|part| part["type"] == "file")
            .cloned()
            .collect();
        self.submit_command(turn, generation, session_id, message_id, request, abort)
            .await
    }

    /// OpenCode answers a command only when its generation ends, so its user message admits it and
    /// the events own the outcome from then on.
    async fn submit_command(
        self: &Arc<Self>,
        turn: u64,
        generation: u64,
        session_id: String,
        message_id: String,
        request: Value,
        abort: &Signal,
    ) -> Result<(), CallError> {
        let receipt = Signal::new();
        lock(&self.receipts).insert(message_id.clone(), receipt.clone());
        lock(&self.commands).push(abort.clone());
        let (session, taken, stop) = (self.clone(), receipt.clone(), abort.clone());
        let mut answer = tokio::spawn(async move {
            let path = session_path(&session_id, "/command");
            let answer = abortable(&stop, session.client.post(&path, &request)).await;
            lock(&session.receipts).remove(&message_id);
            lock(&session.commands).retain(|open| !open.same(&stop));
            match answer {
                Some(Err(error)) => {
                    let current = lock(&session.state)
                        .turns
                        .get(&turn)
                        .is_some_and(|turn| turn.admission.generation == generation);
                    if !taken.fired() && !stop.fired() && current {
                        session.fail_turn(turn).await;
                    }
                    Err(error)
                }
                _ => Ok(()),
            }
        });
        let admitted = tokio::time::timeout(REQUEST_TIMEOUT, async {
            tokio::select! {
                answer = &mut answer => answer.unwrap_or(Ok(())),
                () = receipt.wait() => Ok(()),
            }
        });
        if let Ok(answer) = admitted.await {
            return answer;
        }
        abort.fire();
        self.fail_turn(turn).await;
        Err(CallError::timed_out("session.command"))
    }

    /// A request of the turn failed. `makeProviderFailure({ cause })`: none of the client's errors
    /// carry curated text.
    async fn fail_turn(&self, turn: u64) {
        let Some(providers) = self.providers.upgrade() else {
            return;
        };
        let failure = failure("", "provider_error", None);
        let ending = lock(&self.state).end_failed(turn, failure);
        if let Some(ending) = ending {
            // The next start loads the thread again, as after any failed start.
            lock(&self.loaded_key).take();
            self.end(&providers, ending).await;
        }
    }

    /// Sends a root turn's prompt, or its `/compact`.
    async fn run_prompt(self: &Arc<Self>, turn: u64, prompt: Prompt) {
        let (prior, abort, settled, generation) = {
            let state = lock(&self.state);
            let Some(turn) = state.turns.get(&turn) else {
                return;
            };
            let Some(abort) = turn.admission.abort.clone() else {
                return;
            };
            (
                turn.prior_wake.clone(),
                abort,
                turn.admission.settled.clone(),
                turn.admission.generation,
            )
        };
        if let Some(prior) = prior {
            prior.wait().await;
            let mut state = lock(&self.state);
            if let Some(turn) = state.turns.get_mut(&turn) {
                turn.prior_wake = None;
            }
            if !state.is_live(turn) {
                settled.fire();
                return;
            }
        }
        if prompt.compaction {
            self.compact(turn, &prompt, &abort).await;
            settled.fire();
            return;
        }
        let Some(body) = self.prompt_body(turn, &prompt.message_id, prompt.parts) else {
            return;
        };
        let sent = self
            .submit(turn, generation, body, &prompt.text, &abort)
            .await;
        if let Err(error) = &sent
            && !abort.fired()
        {
            eprintln!("opencode: a prompt was not accepted: {error}");
            self.fail_turn(turn).await;
        }
        {
            let mut state = lock(&self.state);
            state.admission_settled(turn, &abort, &settled);
            state.started(turn);
        }
        let reconcile = (sent.is_ok() || abort.fired()) && lock(&self.state).accepted(turn);
        if reconcile {
            self.reconcile(turn);
        }
    }

    async fn compact(&self, turn: u64, prompt: &Prompt, abort: &Signal) {
        let Some((session_id, model)) = lock(&self.state)
            .turns
            .get(&turn)
            .map(|turn| (turn.session_id.clone(), turn.model().to_owned()))
        else {
            return;
        };
        let Some((provider, model)) = server::parse_model(&model) else {
            return;
        };
        let path = session_path(&session_id, "/summarize");
        let body = json!({"providerID": provider, "modelID": model, "auto": false});
        let answer = abortable(abort, self.client.post(&path, &body)).await;
        let done = matches!(answer, Some(Ok(_)));
        if let Some(Err(error)) = answer {
            eprintln!("opencode: compaction {} failed: {error}", prompt.message_id);
        }
        let interrupted = {
            let mut state = lock(&self.state);
            if done {
                state.compacted(turn);
            }
            state.turns.get(&turn).is_some_and(|turn| turn.interrupted)
        };
        if interrupted {
            let cause = (!done).then(|| failure("", "provider_error", None));
            self.finish(turn, "interrupted", cause, false).await;
        } else if done {
            self.finish(turn, "completed", None, false).await;
        } else {
            self.fail_turn(turn).await;
        }
    }

    /// `steerTurn`.
    async fn steer_turn(
        self: &Arc<Self>,
        provider_turn_id: &str,
        message: &super::SteerMessage,
    ) -> Result<(), String> {
        let inactive = || protocol(format!("OpenCode turn {provider_turn_id} is not active"));
        let providers = self.providers.upgrade().ok_or_else(inactive)?;
        let turn = {
            let state = lock(&self.state);
            state
                .root_turn(provider_turn_id)
                .map(|(_, turn)| turn)
                .filter(|turn| state.is_live(*turn))
                .ok_or_else(inactive)?
        };
        let parts = prompt_parts(&providers, &message.text, &message.attachments);
        if parts.is_empty() {
            return Err(protocol("OpenCode steering requires text or an attachment"));
        }
        let message_id = self.message_id();
        loop {
            let pending = {
                let state = lock(&self.state);
                state.turns.get(&turn).and_then(|turn| {
                    let admission = &turn.admission;
                    admission.abort.as_ref().map(|_| admission.settled.clone())
                })
            };
            let Some(pending) = pending else { break };
            pending.wait().await;
            // Another waiting steer may have claimed the admission first.
            let same = lock(&self.state)
                .turns
                .get(&turn)
                .is_none_or(|turn| turn.admission.settled.same(&pending));
            if same {
                break;
            }
        }
        let (generation, abort, settled) = {
            let mut state = lock(&self.state);
            if !state.is_live(turn) {
                return Err(inactive());
            }
            state.begin_steer(turn, &message_id).ok_or_else(inactive)?
        };
        let body = self
            .prompt_body(turn, &message_id, parts)
            .ok_or_else(|| protocol("OpenCode model must use provider/model format"))?;
        let sent = self
            .submit(turn, generation, body, &message.text, &abort)
            .await;
        let mut accepts = true;
        let mut reconcile = false;
        if let Err(error) = &sent {
            let mut state = lock(&self.state);
            accepts = false;
            if state.admits(turn, generation) {
                if error.rejected() && !state.is_uncertain(turn) {
                    reconcile = true;
                } else {
                    // OpenCode may have taken this or an earlier attempt: its output or Stop tells.
                    state.set_uncertain(turn);
                    accepts = true;
                }
            }
        }
        if accepts {
            reconcile = lock(&self.state).accepted(turn);
        }
        lock(&self.state).admission_settled(turn, &abort, &settled);
        if reconcile {
            self.reconcile(turn);
        }
        sent.map_err(|error| error.to_string())
    }

    /// `respondToRuntimeRequest`.
    async fn respond(
        &self,
        request_id: &str,
        decision: Option<&str>,
        answers: Option<&Map<String, Value>>,
    ) -> Result<(), String> {
        let (native_type, native_id, request) = lock(&self.state)
            .pending
            .iter()
            .find(|entry| entry.request["id"] == request_id)
            .map(|entry| {
                (
                    entry.native_type,
                    entry.native_id.clone(),
                    entry.form.clone(),
                )
            })
            .ok_or_else(|| protocol(format!("No pending OpenCode request {request_id}")))?;
        let (path, body) = if native_type == "question" {
            let answers = answers.ok_or_else(|| {
                protocol(format!(
                    "OpenCode question request {request_id} requires answers"
                ))
            })?;
            (
                format!("/question/{native_id}/reply"),
                json!({"answers": question_answers(&request, answers)}),
            )
        } else {
            // OpenCode keeps an "always" reply for every session of the project.
            let reply = match decision {
                Some("accept" | "acceptForSession") => "once",
                Some("acceptAlways") => "always",
                Some(_) => "reject",
                None => {
                    return Err(protocol(format!(
                        "OpenCode approval request {request_id} requires a decision"
                    )));
                }
            };
            (
                format!("/permission/{native_id}/reply"),
                json!({"reply": reply}),
            )
        };
        tokio::time::timeout(REQUEST_TIMEOUT, self.client.post(&path, &body))
            .await
            .unwrap_or_else(|_| Err(CallError::timed_out("request reply")))
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    /// `ensureThread` / `resumeThread`: the thread's OpenCode session, created or reloaded.
    async fn load_thread(&self, start: &RunStartContext) -> Result<String, String> {
        let describe = |error: CallError| error.to_string();
        *lock(&self.workspace) = (
            start.workspace_instructions(),
            start.workspace.extra_roots.clone(),
        );
        let native_id = start.provider_thread["nativeThreadRef"]["nativeId"].as_str();
        let Some(session_id) = native_id else {
            let rules = self.permission_rules(&start.runtime_mode);
            let mut native = self
                .client
                .post("/session", &json!({"permission": rules}))
                .await
                .map_err(describe)?;
            native["permission"] = json!(rules);
            let session_id = native["id"]
                .as_str()
                .ok_or("OpenCode session.create returned no response payload.")?
                .to_owned();
            lock(&self.state).register(&native, start.provider_thread.clone());
            return Ok(session_id);
        };
        if *lock(&self.loaded_key) == Some(load_key(start, session_id)) {
            return Ok(session_id.to_owned());
        }
        lock(&self.own_thread_id).take();
        let native = self
            .client
            .get(&session_path(session_id, ""))
            .await
            .map_err(describe)?;
        // OpenCode runs a session, and publishes its events, in the directory it lives in, so one
        // left behind by a worktree handoff must follow this client.
        if native["directory"] != self.cwd.as_str() {
            let paths = self.client.get("/path").await.map_err(describe)?;
            if native["directory"] != paths["directory"] {
                let body = json!({"sessionID": session_id,
                    "destination": {"directory": paths["directory"]}});
                self.client
                    .post("/experimental/control-plane/move-session", &body)
                    .await
                    .map_err(describe)?;
            }
        }
        lock(&self.state).register(&native, start.provider_thread.clone());
        self.apply_rules(session_id, &start.runtime_mode)
            .await
            .map_err(describe)?;
        Ok(session_id.to_owned())
    }

    /// `forkAtBoundary`. `rewind` holds the messages a rollback already read.
    async fn fork_at(
        &self,
        session_id: &str,
        boundary: Option<&str>,
        rewind: Option<Vec<Value>>,
    ) -> Result<Value, String> {
        let describe = |error: CallError| error.to_string();
        let checks = rewind.is_some();
        let found = match boundary {
            None => None,
            Some(boundary) => {
                let messages = match rewind {
                    Some(messages) => messages,
                    None => self.messages(session_id).await.map_err(describe)?,
                };
                let found = self
                    .find_boundary(session_id, messages, boundary)
                    .await
                    .map_err(describe)?;
                Some(found.ok_or_else(|| {
                    protocol("The OpenCode fork or rewind boundary is no longer available.")
                })?)
            }
        };
        let source = found
            .as_ref()
            .map_or(session_id, |found| found.session_id.as_str());
        let body = boundary.map_or_else(|| json!({}), |id| json!({"messageID": id}));
        let fork = self
            .client
            .post(&session_path(source, "/fork"), &body)
            .await
            .map_err(describe)?;
        // The source may change between the check and the fork.
        if let Some(found) = found
            && (checks || found.session_id != session_id)
        {
            let fork_id = fork["id"].as_str().unwrap_or_default();
            let kept = self.messages(fork_id).await.map_err(describe)?;
            let moved = found.session_id != session_id;
            if kept.len() != found.index
                || (moved
                    && state::fork_content(&kept)
                        != state::fork_content(&found.messages[..found.index]))
            {
                return Err(protocol(
                    "OpenCode did not preserve the requested fork or rewind boundary.",
                ));
            }
        }
        Ok(fork)
    }

    /// `findBoundarySession`: a turn from before a background compaction names a message of the
    /// session the compacted copy was made from, which still holds it.
    async fn find_boundary(
        &self,
        session_id: &str,
        messages: Vec<Value>,
        boundary: &str,
    ) -> Result<Option<Boundary>, CallError> {
        let mut current = (session_id.to_owned(), messages);
        let mut visited = HashSet::new();
        while visited.insert(current.0.clone()) {
            let (session_id, messages) = current;
            let index = messages
                .iter()
                .position(|entry| entry["info"]["id"] == boundary);
            if let Some(index) = index {
                return Ok(Some(Boundary {
                    session_id,
                    messages,
                    index,
                }));
            }
            let Some((source, count, snapshot)) = state::compaction_source(&messages) else {
                return Ok(None);
            };
            let mut prefix = self.messages(&source).await?;
            prefix.truncate(count);
            // Edits to the original history would silently change what a rewind restores.
            if prefix.len() != count || state::snapshot(&prefix) != snapshot {
                return Ok(None);
            }
            current = (source, prefix);
        }
        Ok(None)
    }

    /// `forkThread`: a copy of the source's OpenCode session, up to the forked turn.
    async fn fork_thread(
        &self,
        start: &RunStartContext,
        fork: &super::native_fork::NativeFork,
    ) -> Result<String, String> {
        let source = &fork.source_provider_thread;
        let source_id = source["nativeThreadRef"]["nativeId"]
            .as_str()
            .ok_or_else(|| protocol("Provider thread has no OpenCode session"))?;
        let boundary = match &fork.provider_turn_id {
            None => None,
            Some(turn) => {
                if !fork
                    .source_provider_turns
                    .iter()
                    .any(|known| known["id"] == turn.as_str())
                {
                    return Err(protocol(format!(
                        "OpenCode fork boundary turn {turn} was not found"
                    )));
                }
                state::boundary_after(&fork.source_provider_turns, turn)
            }
        };
        let forked = self.fork_at(source_id, boundary.as_deref(), None).await?;
        let session_id = forked["id"].as_str().unwrap_or_default().to_owned();
        lock(&self.state).register(&forked, start.provider_thread.clone());
        *lock(&self.own_thread_id) = Some(ids::provider_thread(DRIVER, &session_id));
        Ok(session_id)
    }
}

struct Boundary {
    session_id: String,
    messages: Vec<Value>,
    index: usize,
}

/// A root turn's prompt on its way to OpenCode.
struct Prompt {
    message_id: String,
    parts: Vec<Value>,
    text: String,
    compaction: bool,
}

/// One MCP server of the user's settings; one that fails to register does not stop the session.
async fn add_user_mcp(client: &Client, server: &Value) {
    let name = server["name"].as_str().unwrap_or_default();
    let transport = &server["transport"];
    let variables = |value: &Value| crate::host::agent_tools::variable_record(value);
    let config = if transport["type"] == "stdio" {
        let mut command = vec![transport["command"].clone()];
        command.extend(transport["args"].as_array().cloned().unwrap_or_default());
        json!({"type": "local", "command": command, "environment": variables(&transport["env"])})
    } else {
        json!({"type": "remote", "url": transport["url"],
            "headers": variables(&transport["headers"])})
    };
    let body = json!({"name": name, "config": config});
    match client.post("/mcp", &body).await {
        Ok(added) => {
            if let Some(status) = added[name]["status"].as_str()
                && status != "connected"
            {
                eprintln!("opencode: OpenCode did not connect the MCP server {name}: {status}");
            }
        }
        Err(_) => eprintln!("opencode: could not add the MCP server {name}"),
    }
}

/// `resolvePromptParts`.
fn prompt_parts(providers: &Providers, text: &str, attachments: &[Value]) -> Vec<Value> {
    let dir = providers.engine().config.attachments_dir();
    let text = trim_message_text(&super::attachments::text_with_paths(
        text,
        attachments,
        &dir,
    ));
    let mut parts = Vec::new();
    if !text.is_empty() {
        parts.push(json!({"type": "text", "text": text}));
    }
    parts.extend(server::file_parts(&dir, attachments));
    parts
}

/// The `provider-turn.start` effect for an OpenCode 1.x run.
#[allow(clippy::too_many_lines)]
pub(super) async fn start_turn(
    providers: &Arc<Providers>,
    launch: &super::opencode_server::Launch,
    mut start: RunStartContext,
    run_id: &str,
) -> Result<(), ProviderError> {
    let instance_id = start.instance_id().to_owned();
    let provider_session_id = session_id_of(&start.provider_thread, &instance_id, &start.thread_id);
    let engine = providers.engine().clone();
    let credential = start.prepare_mcp(providers, false).await;
    let (session, opened) = providers
        .opencode
        .v1
        .open(providers, launch, &start, &provider_session_id)
        .await?;
    if let Some((credential, _)) = credential {
        lock(&session.lease).get_or_insert_with(|| providers.mcp.hold(&credential));
    }
    session.turns.fetch_add(1, Ordering::SeqCst);
    if opened {
        let record = lock(&session.state).session_record();
        let event = Event::new(
            &start.thread_id,
            "provider-session.attached",
            &now_iso(),
            record,
        )
        .driver(Some(DRIVER))
        .instance(Some(&instance_id));
        engine
            .write(vec![event], Vec::new())
            .await
            .map_err(|error| failed(error.to_string()))?;
    }
    if super::background_compaction::nothing_to_compact(providers, &start, run_id, None).await? {
        schedule_idle_stop(&session);
        return Ok(());
    }
    let mut forked = None;
    let fresh = start.provider_thread["nativeThreadRef"]["nativeId"].is_null();
    if fresh && let Some(fork) = start.native_fork.clone() {
        let mut reason = None;
        if fork.eligible {
            match session.fork_thread(&start, &fork).await {
                Ok(session_id) => forked = Some((fork.clone(), session_id)),
                Err(error) => {
                    let message = format!(
                        "Failed to fork {DRIVER} provider thread {}.",
                        fork.source_provider_thread["id"]
                            .as_str()
                            .unwrap_or_default()
                    );
                    if start.will_retry {
                        return Err(failed(format!("{message} {error}")));
                    }
                    eprintln!(
                        "provider: Starting a native fork in a fresh native session: {error}"
                    );
                    reason = Some(message);
                }
            }
        }
        if forked.is_none() {
            providers
                .native_fork_fallback(&mut start, &fork, reason)
                .await?;
        }
    }
    let session_id = match &forked {
        Some((_, session_id)) => session_id.clone(),
        // Node's runtime error carries its cause as a detail and no message.
        None => session.load_thread(&start).await.map_err(|error| {
            eprintln!("opencode: the session did not load: {error}");
            start.load_failure(String::new())
        })?,
    };
    if fresh {
        start.provider_thread["nativeConversationHeadRef"] = Value::Null;
    }
    *lock(&session.loaded_key) = Some(load_key(&start, &session_id));
    let own_thread_id = lock(&session.own_thread_id).clone();

    let handoffs = providers
        .prepare_handoffs(&start, &session_id, true, false)
        .await?;
    // A start shows the session as it was opened, whatever its last turn left.
    let mut record = lock(&session.state).session_record();
    record["status"] = json!("ready");
    record["lastError"] = Value::Null;
    let mut events = session_events(&start.thread_id, DRIVER, &instance_id, &record, false);
    let (mut started, mut begun) = begin_run(
        &start,
        run_id,
        DRIVER,
        &provider_session_id,
        &session_id,
        |thread| handoffs.shape_running_thread(&start, thread, forked.is_some()),
    );
    if let Some((fork, _)) = &forked {
        begun.insert(1, fork.consumed_event(&start, &started.provider_thread));
    }
    events.extend(begun);
    handoffs.place_recovery_item(&start, run_id, &mut events);
    let write = async |events| {
        engine
            .write(events, Vec::new())
            .await
            .map_err(|error| failed(error.to_string()))
    };
    write(events).await?;
    write(handoffs.marked(&start, run_id, "pending")).await?;
    if run_settled(&engine, run_id).await {
        schedule_idle_stop(&session);
        return Ok(());
    }
    write(handoffs.marked(&start, run_id, "inline")).await?;

    // The adapter's own record carries no context usage; only the run start's write does.
    started.provider_thread["contextUsage"] = Value::Null;
    // OpenCode goes on with the conversation it has when a prompt brings nothing.
    let resumes = handoffs.resumes_natively(&start, true);
    let text = if resumes {
        String::new()
    } else {
        handoffs.prompt(&start.text)
    };
    let begun = session
        .begin_turn(
            &start,
            started.clone(),
            &session_id,
            own_thread_id,
            text,
            resumes,
        )
        .await;
    let (turn, prompt) = match begun {
        Ok(begun) => begun,
        Err(detail) => {
            eprintln!("opencode: a turn could not start: {detail}");
            lock(&session.loaded_key).take();
            if start.provider_continuation {
                session.drop_offered_wake(&session_id).await;
            }
            record_failed_start(&engine, &started, START_FAILED).await?;
            schedule_idle_stop(&session);
            return Ok(());
        }
    };
    watch_for_stop(&session, &engine, run_id, turn);
    if let Some(prompt) = prompt {
        tokio::spawn(async move { session.run_prompt(turn, prompt).await });
    }
    Ok(())
}

/// A wake a run was asked for (`offerWake`).
struct OfferedWake {
    session: Weak<Session>,
    session_id: String,
    wake: u64,
}

#[async_trait::async_trait]
impl Waiting for OfferedWake {
    async fn dispatch(
        &self,
        dispatch: BoxFuture<'_, Result<i64, CommitError>>,
    ) -> Option<Result<i64, CommitError>> {
        let session = self.session.upgrade()?;
        let _permit = session.events.lock().await;
        let current = lock(&session.state).wake_waits(&self.session_id, self.wake);
        if current { Some(dispatch.await) } else { None }
    }

    async fn clear(&self) {
        if let Some(session) = self.session.upgrade() {
            let _gate = session.lifecycle.lock().await;
            session.stop_wake(&self.session_id, self.wake).await;
        }
    }

    fn clears_unstarted(&self) -> bool {
        true
    }
}

impl Session {
    /// A continuation that could not start leaves its work to nobody, so it stops.
    async fn drop_offered_wake(&self, session_id: &str) {
        let _gate = self.lifecycle.lock().await;
        let wake = lock(&self.state)
            .thread(session_id)
            .and_then(|thread| thread.wake.as_ref().map(|wake| wake.id));
        if let Some(wake) = wake {
            self.stop_wake(session_id, wake).await;
        }
    }

    /// `stopWake`, for a caller that holds the lifecycle gate.
    async fn stop_wake(&self, session_id: &str, wake: u64) {
        if let Err(error) = self.cancel_wake(session_id, wake).await {
            eprintln!("opencode: could not stop unclaimed background work: {error}");
        }
    }

    /// `startTurn` up to its prompt, which a continuation does not send.
    async fn begin_turn(
        self: &Arc<Self>,
        start: &RunStartContext,
        started: super::Started,
        session_id: &str,
        own_thread_id: Option<String>,
        text: String,
        resumes: bool,
    ) -> Result<(u64, Option<Prompt>), String> {
        let providers = self.providers.upgrade().ok_or(STREAM_GONE)?;
        let ready = || {
            let state = lock(&self.state);
            if state.closing || state.failure.is_some() {
                return Err(protocol(STREAM_GONE));
            }
            if state.active(session_id).is_some() {
                return Err(protocol(format!(
                    "OpenCode provider thread {} already has an active turn",
                    started.provider_thread_id
                )));
            }
            Ok(())
        };
        ready()?;
        if server::parse_model(start.model()).is_none() {
            return Err(protocol(format!(
                "OpenCode model '{}' must use provider/model format",
                start.model()
            )));
        }
        self.apply_rules(session_id, &start.runtime_mode)
            .await
            .map_err(|error| error.to_string())?;
        self.note_compaction_model(session_id, start.model()).await;
        let continuation = start.provider_continuation;
        let compaction = !continuation && text.trim() == "/compact" && start.attachments.is_empty();
        let parts = if continuation || compaction || resumes {
            Vec::new()
        } else {
            let parts = prompt_parts(&providers, &text, &start.attachments);
            if parts.is_empty() {
                return Err(protocol(
                    "OpenCode turns require text or at least one valid attachment",
                ));
            }
            parts
        };
        let app_thread = {
            let id = start.thread_id.clone();
            providers
                .engine()
                .read(move |connection| {
                    read_payload(
                        connection,
                        "orchestration_v2_projection_threads",
                        "thread_id",
                        &id,
                    )
                })
                .await
                .map_err(|error| error.to_string())?
                .unwrap_or_default()
        };
        let native_turn_id = format!(
            "{session_id}:attempt:{}",
            started.attempt["id"].as_str().unwrap_or_default()
        );
        let provider_turn = json!({
            "id": ids::provider_turn(DRIVER, &native_turn_id),
            "providerThreadId": started.provider_thread_id,
            "nodeId": started.root_node_id,
            "runAttemptId": started.attempt["id"],
            "nativeTurnRef": native_ref(&native_turn_id, "weak"),
            "ordinal": start.provider_turn_ordinal,
            "status": "running",
            "startedAt": now_iso(),
            "completedAt": null,
        });
        let message_id = (!continuation).then(|| self.message_id());
        let begin = Begin {
            ctx: Ctx {
                thread_id: start.thread_id.clone(),
                run_id: Some(started.run_id.clone()),
                event_run_id: started.run_id.clone(),
                scope: String::new(),
                root_node_id: started.root_node_id.clone(),
                provider_thread_id: own_thread_id
                    .clone()
                    .unwrap_or_else(|| started.provider_thread_id.clone()),
                instance_id: self.instance_id.clone(),
                session_id: session_id.to_owned(),
            },
            started: started.clone(),
            own_thread_id,
            provider_turn,
            app_thread,
            selection: start.run["modelSelection"].clone(),
            runtime_mode: start.runtime_mode.clone(),
            interaction_mode: start.interaction_mode.clone(),
            continuation,
            compaction,
            message_id: message_id.clone(),
        };
        let _gate = self.lifecycle.lock().await;
        if !continuation {
            self.await_wake(session_id).await;
        }
        let _permit = self.events.lock().await;
        ready()?;
        let (turn, wake) = lock(&self.state).begin(session_id, begin);
        self.publish().await;
        let nothing_left = continuation && wake.is_none();
        if let Some(wake) = wake {
            self.replay(turn, session_id, wake, continuation).await;
        }
        // Stop or a newer turn took the wake first; nothing is left to run.
        if nothing_left {
            self.finish(turn, "completed", None, false).await;
        }
        self.publish().await;
        let prompt = message_id.map(|message_id| Prompt {
            message_id,
            parts,
            text,
            compaction,
        });
        Ok((turn, prompt))
    }

    /// A prompt that asks for no reply saves a user message and never runs; OpenCode queues ours
    /// behind a loop that did start, so the turn goes ahead either way.
    async fn await_wake(&self, session_id: &str) {
        let undecided = lock(&self.state).thread(session_id).and_then(|thread| {
            let wake = thread.wake.as_ref().filter(|wake| !wake.offered)?;
            Some((wake.id, wake.admission.subscribe()))
        });
        let Some((wake, mut admission)) = undecided else {
            return;
        };
        let decided = admission.wait_for(Option::is_some);
        if tokio::time::timeout(REQUEST_TIMEOUT, decided)
            .await
            .is_err()
        {
            lock(&self.state).drop_wake(session_id, wake);
        }
    }

    /// The held events of a wake, for the turn that takes it. Work held after the turn settles is
    /// a later result and starts its own wake.
    async fn replay(self: &Arc<Self>, turn: u64, session_id: &str, wake: Wake, continuation: bool) {
        for event in &wake.events {
            let running = lock(&self.state).active(session_id) == Some(turn);
            let step = async {
                if running {
                    let inherited = !continuation && state::work_session(event) == Some(session_id);
                    self.route(event, inherited).await
                } else {
                    self.accept(event).await
                }
            };
            let done = tokio::time::timeout(REQUEST_TIMEOUT, step).await;
            self.publish().await;
            if matches!(done, Ok(Ok(()))) {
                continue;
            }
            if lock(&self.state).active(session_id) != Some(turn) {
                return;
            }
            let failure = failure(
                "OpenCode buffered replay failed; reconnect the provider session.",
                "transport_error",
                None,
            );
            {
                let mut state = lock(&self.state);
                state.fail(failure.clone());
                if let Some(turn) = state.turns.get(&turn) {
                    if let Some(abort) = &turn.admission.abort {
                        abort.fire();
                    }
                    turn.admission.settled.fire();
                }
            }
            self.publish().await;
            let _ = self
                .stop_work(session_id, self.abort_root(session_id))
                .await;
            self.finish(turn, "failed", Some(failure), true).await;
            return;
        }
    }
}

/// Stops the turn when a command settles its run first.
fn watch_for_stop(session: &Arc<Session>, engine: &Arc<super::Engine>, run_id: &str, turn: u64) {
    let stopped = super::settled_by_command(engine, run_id);
    let session = Arc::downgrade(session);
    tokio::spawn(async move {
        stopped.await;
        let Some(session) = session.upgrade() else {
            return;
        };
        let stop = lock(&session.state).stop_seen(turn);
        if let Some(provider_turn_id) = stop {
            let _ = session.interrupt_turn(&provider_turn_id).await;
        }
    });
}

/// `rollbackThread`: the provider thread the rewind leaves, on a fork of its session. Without
/// `rewind` the session only opens, for the thread's next turn.
pub(super) async fn rollback_thread(
    providers: &Arc<Providers>,
    launch: &super::opencode_server::Launch,
    target: &super::RollbackTarget<'_>,
    opening: RunStartContext,
) -> Result<(Vec<Event>, Value), ProviderError> {
    let provider_thread = target.provider_thread;
    let instance_id = opening.instance_id().to_owned();
    let id = session_id_of(provider_thread, &instance_id, target.thread_id);
    let (session, opened) = providers
        .opencode
        .v1
        .open(providers, launch, &opening, &id)
        .await?;
    session.turns.fetch_add(1, Ordering::SeqCst);
    schedule_idle_stop(&session);
    let mut events = Vec::new();
    if opened {
        let record = lock(&session.state).session_record();
        events = session_events(target.thread_id, DRIVER, &instance_id, &record, true);
    }
    if !target.rewind {
        return Ok((events, provider_thread.clone()));
    }
    let snapshot = session.roll_back(target).await.map_err(failed)?;
    Ok((events, snapshot))
}

impl Session {
    async fn roll_back(&self, target: &super::RollbackTarget<'_>) -> Result<Value, String> {
        let describe = |error: CallError| error.to_string();
        let provider_thread = target.provider_thread;
        let provider_thread_id = provider_thread["id"].as_str().unwrap_or_default();
        let session_id = provider_thread["nativeThreadRef"]["nativeId"]
            .as_str()
            .ok_or_else(|| {
                protocol(format!(
                    "Provider thread {provider_thread_id} has no OpenCode session"
                ))
            })?;
        if lock(&self.state).active(session_id).is_some() {
            return Err(protocol(format!(
                "Cannot roll back OpenCode thread {provider_thread_id} while a turn is active"
            )));
        }
        let messages = self.messages(session_id).await.map_err(describe)?;
        let target_id = target
            .target_turn
            .map(|turn| turn["id"].as_str().unwrap_or_default());
        let boundary = match target_id {
            Some(turn) => state::boundary_after(target.provider_thread_turns, turn),
            None => messages
                .iter()
                .find(|entry| entry["info"]["role"] == "user")
                .and_then(|entry| entry["info"]["id"].as_str())
                .map(str::to_owned),
        };
        let mut snapshot = provider_thread.clone();
        let mut kept = session_id.to_owned();
        if let Some(boundary) = boundary {
            let fork = self
                .fork_at(session_id, Some(&boundary), Some(messages))
                .await?;
            kept = fork["id"].as_str().unwrap_or_default().to_owned();
            // The fork replaces the session, so it needs the policy's rules too.
            let rules = self.permission_rules(target.runtime_mode);
            self.write_rules(&kept, &rules).await.map_err(describe)?;
            snapshot["nativeThreadRef"] = native_ref(&kept, "strong");
            lock(&self.state).register(&fork, snapshot.clone());
        }
        // The read that fails when the kept session is not there.
        self.client
            .get(&session_path(&kept, ""))
            .await
            .map_err(describe)?;
        self.messages(&kept).await.map_err(describe)?;
        snapshot["providerSessionId"] = json!(self.id);
        snapshot["nativeConversationHeadRef"] = target
            .target_turn
            .map_or(Value::Null, |turn| turn["nativeTurnRef"].clone());
        snapshot["status"] = json!("idle");
        snapshot["updatedAt"] = json!(now_iso());
        Ok(snapshot)
    }
}

/// The launch an instance's settings describe, and whether it runs OpenCode 2.
pub(super) async fn resolve(
    providers: &Providers,
    instance_id: &str,
) -> (super::opencode_server::Launch, bool) {
    let launch = super::status_opencode::launch_of(&instance(providers, instance_id), &host_cwd());
    let v2 = server::runs_v2(instance_id, &launch)
        .await
        .unwrap_or_else(|error| {
            // Node opens an unreadable runtime as 1.x, whose own start reports what is wrong.
            eprintln!("opencode: could not read the OpenCode version: {error}");
            false
        });
    (launch, v2)
}
