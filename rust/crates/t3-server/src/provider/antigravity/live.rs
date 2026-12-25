//! What an Antigravity session holds across its turns: its launch, the updates agy sends that need
//! mending, and the commands and subagents that outlive a turn.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::super::acp::{AcpClient, AcpError, Inbound};
use super::super::acp_adapter::AcpTurn;
use super::super::acp_flavor::{Flavor, McpContext};
use super::super::{
    IdleThread, KillOnDrop, Opened, ProviderError, Session, canonical_provider_thread, failure,
    lock,
};
use super::agent::{Held, Launch, Launched, StartError};
use super::card::Seen;
use super::protocol::{self, ReadRepair, StepPlans};
use super::runtime::Instance;
use super::{client_files, steers};
use crate::orchestration::sink::Event;
use crate::orchestration::str_field;
use crate::time::{now_iso, now_ms};

pub(in super::super) struct Live {
    pub(in super::super) instance: Arc<Instance>,
    pub(super) held: Held,
    cwd: PathBuf,
    attachments: PathBuf,
    /// The last turn's folders, which agy may read through T3; the first is its own.
    readable: Mutex<Vec<PathBuf>>,
    pub(super) started_at: i64,
    /// `promptCapabilities`.
    pub(in super::super) takes: Value,
    /// agy reads a prompt sent mid-turn as a steer.
    pub(in super::super) steers: bool,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    reads: ReadRepair,
    plans: StepPlans,
    /// The profile's own MCP servers were waited for.
    mcp_checked: bool,
    /// The session was resumed and has had no prompt since.
    resumed: bool,
    /// Settled turns with commands, timers or subagents that agy goes on with.
    owners: Vec<AcpTurn>,
    /// Released commands a turn waited for when it settled (`detachedAwaitedToolIds`).
    awaited: Vec<String>,
    exited: bool,
}

/// `toolStatus` of a call that goes on.
fn goes_on(turn: &AcpTurn, id: &str) -> bool {
    turn.tool(id)
        .is_some_and(|tool| matches!(tool.item_status(false), "pending" | "running"))
}

fn folders(cwd: &str, extra_roots: &[String]) -> Vec<PathBuf> {
    let extra = extra_roots.iter().map(PathBuf::from);
    std::iter::once(PathBuf::from(cwd)).chain(extra).collect()
}

fn has_released(turn: &AcpTurn) -> bool {
    turn.released.iter().any(|id| goes_on(turn, id))
}

fn tool_call(params: &Value) -> Option<&str> {
    let update = &params["update"];
    matches!(
        update["sessionUpdate"].as_str(),
        Some("tool_call" | "tool_call_update")
    )
    .then(|| str_field(update, "toolCallId"))
    .flatten()
}

impl Live {
    /// Mends an update before anything reads it, and answers what agy asks its client for; `None`
    /// for a message nothing else needs.
    pub(in super::super) async fn route(
        &self,
        client: &AcpClient,
        root: &str,
        message: Inbound,
    ) -> Option<Inbound> {
        match message {
            Inbound::Request { id, method, params } if method == "fs/read_text_file" => {
                let mut roots = lock(&self.readable).clone();
                let cwd = roots.first().cloned();
                roots.push(self.attachments.clone());
                let path = str_field(&params, "path").unwrap_or_default().to_owned();
                let read = move || client_files::read(cwd.as_deref(), &roots, &params);
                let answer = tokio::task::spawn_blocking(read)
                    .await
                    .unwrap_or_else(|_| Err((-32603, format!("Could not read '{path}'."))));
                let served = answer.is_ok();
                let _ = match answer {
                    Ok(content) => client.respond(id, content).await,
                    Err((code, message)) => client.respond_error(id, code, &message).await,
                };
                let (session, call) = lock(&self.state).reads.attempted(&path, served)?;
                Some(Inbound::Notification {
                    method: "session/update".into(),
                    params: json!({"sessionId": session, "update": {
                        "sessionUpdate": "tool_call_update", "toolCallId": call,
                        "status": "completed"}}),
                })
            }
            Inbound::Notification { method, mut params } if method == "session/update" => {
                let session = str_field(&params, "sessionId")
                    .unwrap_or_default()
                    .to_owned();
                let update = &mut params["update"];
                {
                    let mut state = lock(&self.state);
                    state.reads.repair(&session, update);
                    if !state.plans.admit(&session, update) {
                        return None;
                    }
                }
                protocol::normalize_update(update);
                match update["sessionUpdate"].as_str() {
                    Some("config_option_update") if session == root => {
                        let options = update["configOptions"].as_array();
                        let options = options.map(Vec::as_slice).unwrap_or_default();
                        self.instance.models_changed(options, Seen::Chosen);
                    }
                    Some("available_commands_update") => {
                        let cwd = self.cwd.to_string_lossy();
                        self.instance
                            .commands_changed(&update["availableCommands"], Some(&cwd));
                    }
                    _ => {}
                }
                Some(Inbound::Notification { method, params })
            }
            message => Some(message),
        }
    }

    /// A turn's folders replace those of the turn before it.
    pub(in super::super) fn serve_folders(&self, cwd: &str, extra_roots: &[String]) {
        *lock(&self.readable) = folders(cwd, extra_roots);
    }

    pub(super) fn prompt_starts(&self) {
        lock(&self.state).reads.reset();
    }

    pub(super) fn take_resumed(&self) -> bool {
        std::mem::take(&mut lock(&self.state).resumed)
    }

    pub(super) fn waits_for_mcp(&self) -> Option<&Path> {
        let log = self.held.log_file.as_deref()?;
        (!lock(&self.state).mcp_checked).then_some(log)
    }

    pub(super) fn mcp_checked(&self) {
        lock(&self.state).mcp_checked = true;
    }

    /// Gives a new turn the idle subagents of the turns before it.
    pub(super) fn adopt(&self, turn: &mut AcpTurn) {
        let mut state = lock(&self.state);
        let mut idle = indexmap::IndexMap::new();
        for owner in &mut state.owners {
            idle.extend(owner.take_idle_children());
        }
        state.owners.retain(has_released);
        turn.follow_children(self.instance.profile.clone(), idle);
    }

    /// Keeps a settled turn whose work goes on.
    pub(in super::super) fn keep(&self, mut turn: AcpTurn, completed: bool) {
        if !completed {
            turn.released.clear();
        }
        if has_released(&turn) || turn.has_subagents() || turn.has_idle_children() {
            lock(&self.state).owners.push(turn);
        }
    }

    /// An update of a command an earlier turn released (`projectDetachedUnawaitedTool`).
    pub(in super::super) fn released_update(&self, message: &Inbound) -> Option<Vec<Event>> {
        let Inbound::Notification { method, params } = message else {
            return None;
        };
        let call = tool_call(params).filter(|_| method == "session/update")?;
        let mut state = lock(&self.state);
        let state = &mut *state;
        let owner = state
            .owners
            .iter_mut()
            .rev()
            .find(|owner| owner.released.contains(call))?;
        let root = owner.ctx.native_thread_id.clone();
        if str_field(params, "sessionId") != Some(root.as_str()) {
            return None;
        }
        let events = owner.on_session_update(&root, params);
        let events = owner.without_stored_nodes(events);
        if !goes_on(owner, call) {
            state.awaited.retain(|id| id != call);
        }
        Some(events)
    }

    /// The turn goes on without these commands, but T3 still waits for their end.
    pub(super) fn await_released(&self, calls: &[String]) {
        let mut state = lock(&self.state);
        for call in calls {
            if !state.awaited.contains(call) {
                state.awaited.push(call.clone());
            }
        }
    }

    pub(super) fn has_released(&self) -> bool {
        lock(&self.state).owners.iter().any(has_released)
    }

    /// `pendingDetachedAwaitedTasks`.
    pub(super) fn awaited_tasks(&self, turn: &AcpTurn) -> Vec<Value> {
        let state = lock(&self.state);
        let task = |owner: &AcpTurn, id: &str| {
            let tool = owner.tool(id).filter(|_| goes_on(owner, id))?;
            let text = |text: &Option<String>| {
                let text = text.as_deref().map(str::trim)?;
                (!text.is_empty()).then(|| text.to_owned())
            };
            let mut task = json!({"taskId": id, "kind": "command"});
            if let Some(description) = text(&tool.command).or_else(|| text(&tool.title)) {
                task["description"] = json!(description);
            }
            task["awaited"] = json!(true);
            Some(task)
        };
        let own: Vec<(&String, Value)> = state
            .awaited
            .iter()
            .filter_map(|id| Some((id, task(turn, id)?)))
            .collect();
        let earlier = state
            .awaited
            .iter()
            .filter(|id| own.iter().all(|(own, _)| own != id))
            .filter_map(|id| {
                let mut owners = state.owners.iter().rev();
                task(owners.find(|owner| owner.released.contains(id))?, id)
            });
        let earlier: Vec<Value> = earlier.collect();
        own.into_iter()
            .map(|(_, task)| task)
            .chain(earlier)
            .collect()
    }

    /// The user stopped everything: what agy still says of it is dropped.
    pub(super) fn quarantine(&self) {
        let mut state = lock(&self.state);
        state.owners.clear();
        state.awaited.clear();
    }

    /// The agent took its commands and subagents with it (`endReleasedTools`).
    pub(in super::super) fn end_work(&self, status: &'static str) -> Vec<Event> {
        let mut state = lock(&self.state);
        state.awaited.clear();
        let mut events = Vec::new();
        for mut owner in std::mem::take(&mut state.owners) {
            let ended = owner.end_released_tools(status);
            events.extend(owner.without_stored_nodes(ended));
        }
        events
    }

    /// Whether the agent has work that its process must stay up for.
    pub(in super::super) fn works(&self) -> bool {
        let state = lock(&self.state);
        state
            .owners
            .iter()
            .any(|owner| has_released(owner) || owner.awaits_child_reply())
    }

    pub(in super::super) fn note_exit(&self) {
        lock(&self.state).exited = true;
    }

    pub(super) fn has_exited(&self) -> bool {
        lock(&self.state).exited
    }

    fn next_read(&self) -> Option<tokio::time::Instant> {
        let state = lock(&self.state);
        state
            .owners
            .iter()
            .filter_map(AcpTurn::next_child_read)
            .min()
    }

    fn read_children(&self) -> Vec<Event> {
        let mut events = Vec::new();
        for owner in &mut lock(&self.state).owners {
            let (rows, _) = owner.read_children();
            events.extend(owner.without_stored_nodes(rows));
        }
        events
    }
}

/// Reads the last replies of subagents that reported to their parent before they were written.
pub(super) fn read_trailing(
    session: &Arc<Session>,
    engine: Arc<crate::orchestration::engine::Engine>,
) {
    let session = Arc::downgrade(session);
    tokio::spawn(async move {
        loop {
            let next = {
                let Some(session) = session.upgrade() else {
                    return;
                };
                session.agy.as_ref().and_then(|live| live.next_read())
            };
            let Some(next) = next else {
                return;
            };
            tokio::time::sleep_until(next).await;
            let Some(session) = session.upgrade() else {
                return;
            };
            let read = tokio::task::spawn_blocking(move || {
                session.agy.as_ref().map(|live| live.read_children())
            });
            let events = read.await.ok().flatten().unwrap_or_default();
            if !events.is_empty()
                && let Err(error) = engine.write(events, Vec::new()).await
            {
                eprintln!("antigravity: failed to record a subagent's reply: {error}");
            }
        }
    });
}

/// The thread's record without the background tasks a dead agent was to report.
pub(in super::super) fn forget_tasks(idle: &mut IdleThread) -> Option<Event> {
    let tasks = idle.record["pendingBackgroundTasks"].as_array();
    if tasks.is_none_or(Vec::is_empty) {
        return None;
    }
    let now = now_iso();
    idle.record["pendingBackgroundTasks"] = json!([]);
    idle.record["updatedAt"] = json!(now);
    let text = |key: &str| str_field(&idle.record, key);
    let event = Event::new(
        text("appThreadId")?,
        "provider-thread.updated",
        &now,
        canonical_provider_thread(idle.record.clone()),
    );
    Some(
        event
            .driver(text("driver"))
            .instance(text("providerInstanceId")),
    )
}

/// T3's own text for a session that did not start.
async fn describe(client: Option<&AcpClient>, error: StartError) -> ProviderError {
    if error.wants_sign_in() {
        // Only the agent's own request to sign in (`auth_required`) is told as one.
        let asked = matches!(
            error,
            StartError::Acp {
                error: AcpError::Rpc { code: -32000, .. },
                ..
            }
        );
        return ProviderError::SignInRequired(if asked {
            failure::SIGN_IN.to_owned()
        } else {
            String::new()
        });
    }
    match (error, client) {
        (StartError::Setup(error), _) => ProviderError::Known(error.detail),
        (StartError::Exited(_), Some(client)) => ProviderError::Known(format!(
            "The provider session could not be opened: the {}",
            client.exit_reason().await
        )),
        (StartError::Exited(status), None) => {
            ProviderError::Failed(format!("Antigravity exited{status}."))
        }
        (StartError::Acp { error, .. }, _) => error.into(),
    }
}

/// How a session is opened: anew, or as the thread's own.
pub(in super::super) struct Opening<'a> {
    pub cwd: &'a str,
    pub extra_roots: &'a [String],
    pub attachments: PathBuf,
    pub env: Vec<(String, String)>,
    pub context: &'a McpContext,
    pub resume: Option<String>,
    /// The agent of this session exited or was retired: a new one takes it over.
    pub relaunch: bool,
}

/// Why no session opened, with the agent that said so.
type NotOpened = Box<(Option<Arc<AcpClient>>, StartError)>;

struct Agent {
    launched: Launched,
    killer: KillOnDrop,
    initialize: Value,
    servers: Value,
    extra_directories: Vec<String>,
}

async fn start(
    instance: &Instance,
    flavor: &mut Flavor,
    opening: &Opening<'_>,
) -> Result<Agent, NotOpened> {
    let launch = Launch {
        cwd: Path::new(opening.cwd),
        env: Some(&opening.env),
        logs: true,
    };
    let launched = instance
        .launch(&launch, None)
        .await
        .map_err(|error| Box::new((None, error)))?;
    let killer = KillOnDrop(Some(launched.client.clone()));
    let params = flavor.initialize_params();
    let ready = async {
        let initialize = instance
            .handshake(&launched.client, &launched.held, params)
            .await?;
        instance.authenticate(&launched.client).await?;
        Ok(initialize)
    };
    let initialize = ready
        .await
        .map_err(|error| Box::new((Some(launched.client.clone()), error)))?;
    let capabilities = &initialize["agentCapabilities"];
    let appends = capabilities["_meta"]["antigravity"]["systemPrompt"]["append"] == true;
    flavor.session_meta = appends.then(|| {
        json!({"antigravity": {"systemPrompt": {
            "append": super::super::instructions::PULL_REQUEST_LINKING_INSTRUCTIONS}}})
    });
    // A session's server with the name of a profile's own would be registered twice.
    let mut servers = opening.context.session_servers(&initialize);
    if let Some(servers) = servers.as_array_mut() {
        let own = &launched.held.profile_mcp;
        servers.retain(|server| {
            server["name"]
                .as_str()
                .is_none_or(|name| own.iter().all(|own| own != name))
        });
    }
    let folders = &capabilities["sessionCapabilities"]["additionalDirectories"];
    let extra_directories = if folders.is_null() {
        Vec::new()
    } else {
        opening.extra_roots.to_vec()
    };
    Ok(Agent {
        launched,
        killer,
        initialize,
        servers,
        extra_directories,
    })
}

impl Agent {
    async fn session(
        &self,
        instance: &Instance,
        flavor: &Flavor,
        opening: &Opening<'_>,
        resume: Option<&str>,
    ) -> Result<Value, NotOpened> {
        let (method, params) = match resume {
            Some(id) => (
                "session/resume",
                json!({"sessionId": id, "cwd": opening.cwd}),
            ),
            None => ("session/new", json!({"cwd": opening.cwd})),
        };
        let params = flavor.session_params(params, self.servers.clone(), &self.extra_directories);
        instance
            .session(&self.launched.client, &self.initialize, method, params)
            .await
            .map_err(|error| Box::new((Some(self.launched.client.clone()), error)))
    }
}

fn session_id(setup: &Value) -> Result<String, NotOpened> {
    str_field(setup, "sessionId")
        .map(str::to_owned)
        .ok_or_else(|| {
            let error = StartError::transport("session/new", "session/new returned no sessionId");
            Box::new((None, error))
        })
}

/// The commands sent so far tell whether agy runs goals, which the session's record says.
async fn read_startup(
    live: &Live,
    client: &AcpClient,
    inbound: &mut mpsc::UnboundedReceiver<Inbound>,
) -> Vec<Inbound> {
    let mut early = Vec::new();
    let caught_up = client.caught_up();
    tokio::pin!(caught_up);
    loop {
        let message = tokio::select! {
            () = &mut caught_up => return early,
            message = inbound.recv() => message,
        };
        match message {
            None => return early,
            Some(Inbound::CaughtUp(reached)) => {
                let _ = reached.send(());
            }
            Some(message) => {
                if let Inbound::Notification { params, .. } = &message
                    && params["update"]["sessionUpdate"] == "available_commands_update"
                {
                    let cwd = live.cwd.to_string_lossy();
                    let commands = &params["update"]["availableCommands"];
                    live.instance.commands_changed(commands, Some(&cwd));
                }
                early.push(message);
            }
        }
    }
}

/// Launches agy, signs it in and opens the thread's session.
pub(in super::super) async fn open(
    instance: Arc<Instance>,
    flavor: &mut Flavor,
    opening: Opening<'_>,
) -> Result<Opened, ProviderError> {
    let started_at = now_ms();
    let mut lost = None;
    let mut failed_client = None;
    let opened = async {
        let mut agent = start(&instance, flavor, &opening).await?;
        if let Some(id) = opening.resume.as_deref().filter(|_| !opening.relaunch) {
            match agent.session(&instance, flavor, &opening, Some(id)).await {
                Ok(setup) => return Ok((agent, id.to_owned(), setup, true)),
                Err(failure) => {
                    let (client, error) = *failure;
                    // The native session no longer loads: a new agent shows that the provider
                    // works at all, and the run goes on in a fresh session.
                    lost = Some(describe(client.as_deref(), error).await);
                    if let Some(old) = agent.killer.0.take() {
                        old.kill().await;
                    }
                    drop(agent);
                    agent = start(&instance, flavor, &opening).await?;
                }
            }
        }
        let mut setup = agent.session(&instance, flavor, &opening, None).await?;
        let id = session_id(&setup)?;
        match opening.resume.as_deref() {
            Some(old) if opening.relaunch && old != id => {
                let resumed = agent.session(&instance, flavor, &opening, Some(old)).await;
                let resumed = match resumed {
                    Ok(resumed) => resumed,
                    // The run goes on in a fresh session (`recoverLostNativeSession`).
                    Err(failure)
                        if matches!(
                            failure.1,
                            StartError::Exited(_)
                                | StartError::Acp {
                                    error: AcpError::Rpc { .. } | AcpError::Closed,
                                    ..
                                }
                        ) =>
                    {
                        let (client, error) = *failure;
                        let ended = !matches!(
                            &error,
                            StartError::Acp {
                                error: AcpError::Rpc { .. },
                                ..
                            }
                        );
                        let reason = describe(client.as_deref(), error).await;
                        eprintln!("provider: agy no longer has session {old}: {reason}");
                        if ended {
                            agent = start(&instance, flavor, &opening).await?;
                        }
                        let setup = agent.session(&instance, flavor, &opening, None).await?;
                        return Ok((agent, session_id(&setup)?, setup, false));
                    }
                    Err(error) => return Err(error),
                };
                if let (Value::Object(setup), Value::Object(resumed)) = (&mut setup, resumed) {
                    setup.extend(resumed);
                }
                Ok((agent, old.to_owned(), setup, true))
            }
            _ => Ok((agent, id, setup, false)),
        }
    };
    let opened = instance
        .sign_in
        .with_process(async {
            opened.await.map_err(|failure: NotOpened| {
                let (client, error) = *failure;
                failed_client = client;
                error
            })
        })
        .await;
    instance.note_start(&opened);
    let (agent, native_id, setup, resumed) = match opened {
        Ok(opened) => opened,
        Err(error) => return Err(describe(failed_client.as_deref(), error).await),
    };
    if let Some(lost) = lost {
        return Err(ProviderError::ResumeLost(lost.to_string()));
    }
    let seen = if resumed { Seen::Chosen } else { Seen::Fresh };
    instance
        .session_started(&agent.initialize, &setup, Some(opening.cwd), seen)
        .await;
    instance.sign_in.signed_in_elsewhere();
    let Launched {
        client,
        mut inbound,
        held,
    } = agent.launched;
    let live = Live {
        instance,
        held,
        readable: Mutex::new(folders(opening.cwd, opening.extra_roots)),
        attachments: opening.attachments,
        cwd: PathBuf::from(opening.cwd),
        started_at,
        takes: agent.initialize["agentCapabilities"]["promptCapabilities"].clone(),
        steers: steers(&agent.initialize),
        state: Mutex::new(State {
            resumed,
            ..State::default()
        }),
    };
    let early = read_startup(&live, &client, &mut inbound).await;
    Ok(Opened {
        killer: agent.killer,
        client,
        inbound,
        early,
        initialize: agent.initialize,
        setup,
        native_id,
        servers: agent.servers,
        extra_directories: agent.extra_directories,
        env: opening.env,
        agy: Some(Arc::new(live)),
    })
}
