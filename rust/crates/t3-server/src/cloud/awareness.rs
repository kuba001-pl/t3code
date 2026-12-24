//! Publishing what the agents do to the relay, for notifications and Live Activities
//! (`relay/AgentAwarenessRelay.ts`, `packages/shared/src/agentAwareness.ts`).

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};
use uuid::Uuid;

use super::config::{self, PUBLISH_AGENT_ACTIVITY, RELAY_ISSUER, RELAY_URL};
use super::jwt::{self, normalize_issuer};
use super::relay::{self, RelayError};
use crate::mcp::tools::threads::{background_holds_completion, is_snoozed, uri_component};
use crate::orchestration::engine::Published;
use crate::orchestration::shell::{self, Location};
use crate::{SharedState, time};

/// The relay calls an activity stale ten minutes after a push, so a long run is pushed again.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(4 * 60);
const RETRY_DELAYS_S: [u64; 5] = [1, 2, 4, 8, 16];
/// Nothing else queues a thread when the network returns, so the last state is tried until it lands.
const STEADY_RETRY: Duration = Duration::from_secs(60);
/// A run can end moments before its continuation starts, and each end is an alert.
const CONFIRMATION: Duration = Duration::from_secs(5);
const START_DELAY: Duration = Duration::from_secs(1);
const CATCH_UP_RETRY: Duration = Duration::from_secs(5);
const UNLINKED_RETRY_MAX: Duration = Duration::from_secs(60);
const CLEARED: &str = "null";

/// What a subagent or a side chat waits on the user for.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Wait {
    /// Stable for one wait, so that each alerts once.
    request_id: String,
    updated_at: String,
    /// Only the user can answer it; anything else is an approval.
    for_input: bool,
}

/// A child thread's open wait and the listed thread that shows it.
struct ChildWait {
    top_level: String,
    request_id: String,
}

struct Alert {
    key: String,
    updated_at: String,
}

struct Retry {
    attempts: usize,
    /// The timer that may still queue the thread; an older one finds another number here.
    timer: u64,
}

#[derive(Default)]
struct State {
    queued: HashSet<String>,
    retries: HashMap<String, Retry>,
    timers: u64,
    /// The relay, issuer and credential the maps below were published to.
    connection: Option<Connection>,
    /// A credential the relay will not accept again; linking stores another.
    rejected_credential: Option<String>,
    paused_until_ms: i64,
    paused: HashSet<String>,
    published: HashMap<String, String>,
    /// Working threads; true once a heartbeat owes one another push.
    heartbeats: HashMap<String, bool>,
    /// The time each wait was published with. Android keys alerts by phase and time.
    waits: HashMap<String, Alert>,
    child_alerts: HashMap<String, Alert>,
    child_waits: HashMap<String, ChildWait>,
    confirm_at_ms: HashMap<String, i64>,
    /// Threads whose confirmation holds a completion, which alerts even if they settle meanwhile.
    held_completions: HashSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Connection {
    url: String,
    issuer: String,
    credential: String,
}

impl State {
    fn reset_connection(&mut self) {
        self.connection = None;
        self.confirm_at_ms.clear();
        self.held_completions.clear();
        self.heartbeats.clear();
        self.waits.clear();
        self.published.clear();
    }

    fn has_live_state(&self, thread_id: &str) -> bool {
        self.published
            .get(thread_id)
            .is_some_and(|identity| identity != CLEARED)
    }

    fn forget_confirmation(&mut self, thread_id: &str) {
        self.confirm_at_ms.remove(thread_id);
        self.held_completions.remove(thread_id);
    }
}

pub struct Awareness {
    catch_up: Notify,
    state: Mutex<State>,
    queue: mpsc::UnboundedSender<String>,
    /// Taken by the one worker.
    receiver: Mutex<Option<mpsc::UnboundedReceiver<String>>>,
    started_at_ms: i64,
}

impl Default for Awareness {
    fn default() -> Self {
        let (queue, receiver) = mpsc::unbounded_channel();
        Self {
            catch_up: Notify::new(),
            state: Mutex::default(),
            queue,
            receiver: Mutex::new(Some(receiver)),
            started_at_ms: time::now_ms(),
        }
    }
}

/// Why a publish did not happen.
#[derive(Debug)]
enum PublishError {
    Relay(RelayError),
    Local(String),
}

impl From<rusqlite::Error> for PublishError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Local(error.to_string())
    }
}

impl From<std::io::Error> for PublishError {
    fn from(error: std::io::Error) -> Self {
        Self::Local(error.to_string())
    }
}

impl Awareness {
    /// Publishes every thread at work again, as after a link or a changed preference.
    pub fn request_catch_up(&self) {
        self.catch_up.notify_one();
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("agent activity state")
    }

    /// Queues a thread unless it waits already; its latest state is read once its turn comes.
    fn enqueue(&self, thread_id: &str) {
        if self.state().queued.insert(thread_id.to_owned()) {
            let _ = self.queue.send(thread_id.to_owned());
        }
    }

    fn publish(&self, thread_id: &str) {
        self.state().retries.remove(thread_id);
        self.enqueue(thread_id);
    }
}

pub fn start(state: &SharedState) {
    let awareness = &state.connect.awareness;
    let Some(mut receiver) = awareness.receiver.lock().expect("agent activity").take() else {
        return;
    };
    let secrets = &state.connect.secrets;
    let connected = connection(state).ok().flatten();
    let enabled = is_enabled(state).unwrap_or(false);
    match &connected {
        None => eprintln!(
            "agent activity publishing standby; waiting for T3 Connect link reconciliation"
        ),
        Some(_) if !enabled => {
            eprintln!("agent activity publishing disabled by T3 Connect configuration");
        }
        Some(_) => eprintln!(
            "agent activity publishing enabled {}",
            secrets.text(RELAY_URL).ok().flatten().unwrap_or_default()
        ),
    }
    let worker = state.clone();
    tokio::spawn(async move {
        while let Some(thread_id) = receiver.recv().await {
            worker.connect.awareness.state().queued.remove(&thread_id);
            process(&worker, &thread_id).await;
        }
    });
    let announce = connected.is_none() || !enabled;
    let catching_up = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(START_DELAY).await;
        catch_up(&catching_up, announce).await;
    });
    let sweeping = state.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(HEARTBEAT_INTERVAL).await;
            sweep(&sweeping.connect.awareness);
        }
    });
    let mut published = state.orchestrator.engine.subscribe();
    let following = state.clone();
    tokio::spawn(async move {
        loop {
            match published.recv().await {
                Ok(message) => {
                    if let Published::Thread { thread_id, events } = message.as_ref()
                        && events
                            .iter()
                            .any(|stored| concerns(stored.event.kind, &stored.event.payload))
                    {
                        following.connect.awareness.publish(thread_id);
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    following.connect.awareness.request_catch_up();
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
        }
    });
}

/// Working threads need a fresh time. Waiting ones are only read again, as a renamed project sends
/// no thread event.
fn sweep(awareness: &Awareness) {
    let threads: Vec<String> = {
        let mut state = awareness.state();
        state.heartbeats.values_mut().for_each(|due| *due = true);
        let working = state.heartbeats.keys();
        working.chain(state.waits.keys()).cloned().collect()
    };
    for thread_id in &threads {
        awareness.publish(thread_id);
    }
}

/// `shouldPublishAgentAwarenessEvent`.
fn concerns(kind: &str, payload: &Value) -> bool {
    match kind {
        "thread.created" => payload["historyOrigin"] != "v1_import",
        "thread.archived"
        | "thread.unarchived"
        | "thread.deleted"
        | "thread.metadata-updated"
        | "thread.pull-request-link-updated"
        | "thread.pull-request-synced"
        | "thread.issue-synced"
        | "thread.settled"
        | "thread.model-selection-updated"
        | "thread.provider-switched"
        | "run.created"
        | "run.updated"
        | "runtime-request.updated"
        | "subagent.updated"
        | "provider-thread.updated" => true,
        "turn-item.updated" => match payload["type"].as_str() {
            Some("command_execution" | "dynamic_tool" | "subagent") => !matches!(
                payload["status"].as_str(),
                Some("pending" | "running" | "waiting")
            ),
            // They can start or end a wait that only the user can end.
            Some("secret_request" | "link_request" | "user_message") => true,
            _ => false,
        },
        _ => false,
    }
}

fn connection(state: &SharedState) -> std::io::Result<Option<Connection>> {
    let secrets = &state.connect.secrets;
    let filled = |name: &str| {
        let text = secrets.text(name)?;
        Ok::<_, std::io::Error>(text.filter(|text| !text.is_empty()))
    };
    let (url, issuer) = (filled(RELAY_URL)?, secrets.text(RELAY_ISSUER)?);
    let credential = filled(config::ENVIRONMENT_CREDENTIAL)?;
    Ok(url.zip(credential).map(|(url, credential)| Connection {
        issuer: issuer.unwrap_or_else(|| url.clone()),
        url,
        credential,
    }))
}

fn is_enabled(state: &SharedState) -> std::io::Result<bool> {
    let enabled = state.connect.secrets.text(PUBLISH_AGENT_ACTIVITY)?;
    Ok(enabled.as_deref() == Some("true"))
}

/// Publishes the threads at work once there is a link that publishes, and on every later request.
async fn catch_up(state: &SharedState, mut announce: bool) {
    let awareness = &state.connect.awareness;
    let mut unlinked_retry = CATCH_UP_RETRY;
    loop {
        let connected = connection(state).ok().flatten();
        // `t3 connect publish` can turn it on from another process, so a linked one asks often.
        let delay = match &connected {
            None => {
                let delay = unlinked_retry;
                unlinked_retry = (unlinked_retry * 2).min(UNLINKED_RETRY_MAX);
                delay
            }
            Some(_) if !is_enabled(state).unwrap_or(false) => CATCH_UP_RETRY,
            Some(connection) => {
                if let Ok(threads) = active_threads(state).await {
                    if !threads.is_empty() {
                        eprintln!(
                            "publishing active agent activity snapshot: {}",
                            threads.len()
                        );
                    }
                    for thread_id in &threads {
                        awareness.publish(thread_id);
                    }
                    if std::mem::take(&mut announce) {
                        eprintln!(
                            "agent activity publishing enabled after link reconciliation {}",
                            connection.url
                        );
                    }
                    unlinked_retry = CATCH_UP_RETRY;
                    awareness.catch_up.notified().await;
                    continue;
                }
                CATCH_UP_RETRY
            }
        };
        let _ = tokio::time::timeout(delay, awareness.catch_up.notified()).await;
    }
}

/// `resolveAgentAwarenessRelayActiveThreadIds`: the threads worth a publish, children last.
async fn active_threads(state: &SharedState) -> rusqlite::Result<Vec<String>> {
    let environment = state.environment_id.clone();
    let started_at_ms = state.connect.awareness.started_at_ms;
    state
        .read(move |connection| {
            let shells = shell::read_thread_shells(connection, Location::Active)?;
            let titles: HashMap<String, String> = connection
                .prepare_cached(
                    "SELECT project_id, title FROM projection_projects WHERE deleted_at IS NULL",
                )?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            let wanted = |shell: &&Value| {
                if user_wait(shell).is_some() {
                    return true;
                }
                let title = shell["projectId"].as_str().and_then(|id| titles.get(id));
                let activity = title.and_then(|title| activity(&environment, title, shell, None));
                activity.is_some_and(|activity| {
                    !is_terminal(&activity) || ended_since(shell, started_at_ms)
                })
            };
            let (children, listed): (Vec<_>, Vec<_>) = shells
                .iter()
                .filter(wanted)
                .partition(|shell| is_child(shell));
            Ok(listed
                .into_iter()
                .chain(children)
                .filter_map(|shell| shell["id"].as_str().map(str::to_owned))
                .collect())
        })
        .await
}

fn is_child(shell: &Value) -> bool {
    shell["lineage"]["relationshipToParent"] == "subagent" || shell["lineage"]["sideChat"] == true
}

/// `isListedThreadLineage`.
fn is_listed(shell: &Value) -> bool {
    !is_child(shell) && shell["lineage"]["workflowStep"] != true
}

/// `subagentUserWait`: a child's questions go to its coordinator, except those only the user can
/// answer and the approvals. A side chat only has waits that outlive its run.
fn user_wait(shell: &Value) -> Option<Wait> {
    let subagent = shell["lineage"]["relationshipToParent"] == "subagent"
        && shell["creationSource"] != "provider";
    if !subagent && shell["lineage"]["sideChat"] != true {
        return None;
    }
    let wait = |request_id: String, for_input| Wait {
        request_id,
        updated_at: shell["updatedAt"].as_str().unwrap_or_default().to_owned(),
        for_input,
    };
    let request = &shell["pendingRuntimeRequest"];
    let kind = request["kind"].as_str();
    if subagent
        && let Some(id) = request["id"].as_str()
        && kind != Some("auth_refresh")
        && (kind != Some("user_input") || request["userOnly"] == true)
        && !shell["activityRunStatus"].is_null()
    {
        return Some(wait(id.to_owned(), kind == Some("user_input")));
    }
    // The newest mark wins, ties by task id, so the order of the tasks never changes the wait.
    let (at, task) = shell["pendingBackgroundTasks"]
        .as_array()?
        .iter()
        .filter(|task| task["needsUserAction"] == true)
        .map(|task| {
            let at = task["needsUserActionAt"].as_str().unwrap_or_default();
            (at, task["taskId"].as_str().unwrap_or_default())
        })
        .max()?;
    Some(wait(
        if at.is_empty() {
            format!("background:{task}")
        } else {
            format!("background:{task}@{at}")
        },
        true,
    ))
}

/// `resolveThreadAwarenessPhaseV2`.
fn phase(shell: &Value, child: Option<&Wait>) -> Option<&'static str> {
    match shell["pendingRuntimeRequest"]["kind"].as_str() {
        Some("user_input") => return Some("waiting_for_input"),
        None | Some("auth_refresh") => {}
        Some(_) => return Some("waiting_for_approval"),
    }
    let tasks = shell["pendingBackgroundTasks"].as_array();
    let any = |test: fn(&Value) -> bool| tasks.is_some_and(|tasks| tasks.iter().any(test));
    if any(|task| task["needsUserAction"] == true) {
        return Some("waiting_for_input");
    }
    // A delegated child can go on after its parent's turn, so its request comes first.
    if let Some(child) = child {
        return Some(if child.for_input {
            "waiting_for_input"
        } else {
            "waiting_for_approval"
        });
    }
    match run_status(shell) {
        "preparing" | "starting" => Some("starting"),
        "running" | "waiting" => Some("running"),
        "completed" => {
            // A monitor wakes the agent once per line; its run is done when the monitor is.
            let monitored = shell["latestRunBackgroundWake"] == true
                && any(|task| {
                    task["kind"] == "monitor"
                        && !task["taskId"]
                            .as_str()
                            .is_some_and(|id| id.starts_with("pull-request-watch:"))
                });
            let holds = background_holds_completion(&shell["pendingBackgroundTasks"]);
            Some(if holds || monitored {
                "running"
            } else {
                "completed"
            })
        }
        "failed" => Some("failed"),
        _ => None,
    }
}

fn run_status(shell: &Value) -> &str {
    shell["activityRunStatus"]
        .as_str()
        .or(shell["status"].as_str())
        .unwrap_or_default()
}

/// `projectThreadAwarenessV2` with `sanitizeRelayAgentActivityState`: what the relay learns of a
/// thread. A failure's own text never leaves this machine.
fn activity(
    environment: &str,
    project_title: &str,
    shell: &Value,
    child: Option<&Wait>,
) -> Option<Value> {
    if !is_listed(shell) {
        return None;
    }
    let phase = phase(shell, child)?;
    let done = matches!(phase, "completed" | "failed");
    let hidden = phase == "completed" && shell["latestRunStopRequested"] == true
        // The outcome of a linked environment's task reaches the user through its parent.
        || done && !shell["delegatedFrom"].is_null()
        || shell["settledOverride"] == "settled"
            && (done || phase == "running" && run_status(shell) == "completed")
            && !background_holds_completion(&shell["pendingBackgroundTasks"]);
    if hidden {
        return None;
    }
    let thread_id = shell["id"].as_str()?;
    let updated_at = shell["updatedAt"].as_str().unwrap_or_default();
    // ISO times of one length sort as text.
    let updated_at = child.map_or(updated_at, |child| updated_at.max(&child.updated_at));
    let mut state = json!({
        "environmentId": environment,
        "threadId": thread_id,
        "projectTitle": project_title,
        "threadTitle": shell["title"],
        "phase": phase,
        "headline": match phase {
            "starting" => "Starting agent",
            "running" => "Agent is working",
            "waiting_for_approval" => "Approval needed",
            "waiting_for_input" => "Waiting for input",
            "completed" => "Agent finished",
            _ => "Agent failed",
        },
        "modelTitle": shell["modelSelection"]["model"],
        "updatedAt": updated_at,
        "deepLink": format!(
            "/threads/{}/{}",
            uri_component(environment),
            uri_component(thread_id)
        ),
    });
    match phase {
        "completed" => state["detail"] = json!("Review the completed task."),
        "failed" => state["detail"] = json!("The agent run failed."),
        _ => {}
    }
    Some(state)
}

/// The proof signs the state as it was built; the body carries it in the order of the wire schema.
fn in_wire_order(activity: &Value) -> Value {
    let mut fields: Vec<_> = activity.as_object().into_iter().flatten().collect();
    if let Some(at) = fields.iter().position(|(key, _)| *key == "detail") {
        let detail = fields.remove(at);
        let after = fields.iter().position(|(key, _)| *key == "headline");
        fields.insert(after.map_or(at, |headline| headline + 1), detail);
    }
    let ordered = fields
        .into_iter()
        .map(|(key, value)| (key.clone(), value.clone()));
    Value::Object(ordered.collect())
}

fn is_terminal(activity: &Value) -> bool {
    activity["phase"] == "completed" || activity["phase"] == "failed"
}

fn is_working(activity: &Value) -> bool {
    activity["phase"] == "starting" || activity["phase"] == "running"
}

fn completed_at_ms(shell: &Value) -> Option<i64> {
    shell["latestRunCompletedAt"]
        .as_str()
        .and_then(time::parse_iso)
}

fn ended_since(shell: &Value, since_ms: i64) -> bool {
    completed_at_ms(shell).is_some_and(|at| at > since_ms)
}

/// `snoozedCompletion`: judged as of the completion, so one handled after the wake stays silent too.
fn is_snoozed_completion(shell: &Value, activity: &Value) -> bool {
    let Some(completed_at) = completed_at_ms(shell).filter(|_| activity["phase"] == "completed")
    else {
        return false;
    };
    let snoozed_at = shell["snoozedAt"].as_str().and_then(time::parse_iso);
    snoozed_at.is_none_or(|at| completed_at >= at) && is_snoozed(shell, completed_at)
}

/// `agentAwarenessPublishIdentity`: all of an activity but its time. A child's next request reads
/// like its last one and is still another wait.
fn identity(activity: Option<&Value>, child: Option<&Wait>) -> String {
    let Some(activity) = activity else {
        return CLEARED.to_owned();
    };
    let mut meaning = activity.clone();
    if let Some(meaning) = meaning.as_object_mut() {
        meaning.shift_remove("updatedAt");
    }
    match child {
        None => meaning.to_string(),
        Some(child) => json!([meaning, child.request_id]).to_string(),
    }
}

/// The identity of a wait, which a renamed project does not change.
fn wait_identity(activity: &Value, child: Option<&Wait>) -> String {
    let mut activity = activity.clone();
    activity["projectTitle"] = json!("");
    identity(Some(&activity), child)
}

/// `resolveAgentAwarenessRelayPublishSnapshot`.
#[derive(Default)]
struct Snapshot {
    activity: Option<Value>,
    /// The child request behind the wait, when the thread does not wait itself.
    child: Option<Wait>,
}

fn snapshot(environment: &str, title: &str, shell: &Value, child: Option<Wait>) -> Snapshot {
    let shown = activity(environment, title, shell, child.as_ref());
    let own = activity(environment, title, shell, None);
    let phase_of = |activity: &Option<Value>| activity.as_ref().map(|it| it["phase"].clone());
    let drives_wait = child.is_some() && phase_of(&shown) != phase_of(&own);
    Snapshot {
        activity: shown.filter(|activity| !is_snoozed_completion(shell, activity)),
        child: child.filter(|_| drives_wait),
    }
}

async fn process(state: &SharedState, thread_id: &str) {
    let awareness = &state.connect.awareness;
    {
        let mut shared = awareness.state();
        let timer = shared.timers + 1;
        if let Some(retry) = shared.retries.get_mut(thread_id) {
            retry.timer = timer;
        }
        shared.timers = timer;
        if time::now_ms() < shared.paused_until_ms {
            shared.paused.insert(thread_id.to_owned());
            shared.retries.remove(thread_id);
            return;
        }
    }
    let error = match publish_thread(state, thread_id).await {
        Ok(()) => {
            awareness.state().retries.remove(thread_id);
            return;
        }
        Err(error) => error,
    };
    if let PublishError::Relay(error) = &error {
        let tag = error.tag.as_deref();
        if tag == Some("RelayAuthInvalidError") && error.details["reason"] == "not_authorized" {
            let mut shared = awareness.state();
            if let Some(connection) = &shared.connection {
                shared.rejected_credential = Some(connection.credential.clone());
                shared.retries.clear();
                eprintln!(
                    "T3 Connect rejected this environment's link; agent activity publishing \
                     stops until it is linked again"
                );
                return;
            }
        }
        if tag == Some("RelayAgentActivityPublishRateLimitedError") {
            let seconds = error.details["retryAfterSeconds"].as_f64().unwrap_or(1.0);
            pause(state, thread_id, seconds);
            return;
        }
    }
    let message = match &error {
        PublishError::Relay(error) => &error.message,
        PublishError::Local(error) => error,
    };
    eprintln!("agent activity publish failed: {thread_id} {message}");
    schedule_retry(state, thread_id);
}

/// The relay counts the publishes of an environment, so a refusal pauses every thread. Those that
/// change meanwhile publish their last state when it ends.
fn pause(state: &SharedState, thread_id: &str, seconds: f64) {
    {
        let mut shared = state.connect.awareness.state();
        shared.paused.insert(thread_id.to_owned());
        shared.retries.remove(thread_id);
        let now = time::now_ms();
        if now < shared.paused_until_ms {
            return;
        }
        shared.paused_until_ms = now + (seconds * 1000.0) as i64;
    }
    eprintln!("T3 Connect is rate limiting agent activity; pausing publishes for {seconds} s");
    let state = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs_f64(seconds)).await;
        let awareness = &state.connect.awareness;
        let paused = std::mem::take(&mut awareness.state().paused);
        for thread_id in &paused {
            awareness.publish(thread_id);
        }
    });
}

fn schedule_retry(state: &SharedState, thread_id: &str) {
    let (delay, timer) = {
        let mut shared = state.connect.awareness.state();
        shared.timers += 1;
        let timer = shared.timers;
        let attempts = shared
            .retries
            .get(thread_id)
            .map_or(0, |retry| retry.attempts);
        let retry = Retry {
            attempts: attempts + 1,
            timer,
        };
        shared.retries.insert(thread_id.to_owned(), retry);
        if attempts == RETRY_DELAYS_S.len() {
            eprintln!(
                "agent activity publish retry budget exhausted; retrying every minute: {thread_id}"
            );
        }
        let delay = RETRY_DELAYS_S.get(attempts).copied();
        (delay.map_or(STEADY_RETRY, Duration::from_secs), timer)
    };
    let (state, thread_id) = (state.clone(), thread_id.to_owned());
    tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        let awareness = &state.connect.awareness;
        let due = awareness
            .state()
            .retries
            .get(&thread_id)
            .is_some_and(|retry| retry.timer == timer);
        if due {
            awareness.enqueue(&thread_id);
        }
    });
}

fn schedule_confirmation(state: &SharedState, thread_id: &str) {
    let (state, thread_id) = (state.clone(), thread_id.to_owned());
    tokio::spawn(async move {
        tokio::time::sleep(CONFIRMATION).await;
        state.connect.awareness.enqueue(&thread_id);
    });
}

async fn read_shell(state: &SharedState, thread_id: &str) -> rusqlite::Result<Option<Value>> {
    let thread_id = thread_id.to_owned();
    state
        .read(move |connection| shell::read_thread_shell(connection, &thread_id))
        .await
}

fn open_wait(shell: Option<&Value>) -> Option<Wait> {
    user_wait(shell.filter(|shell| shell["archivedAt"].is_null())?)
}

/// The listed thread above a child.
async fn top_level_of(state: &SharedState, child: &Value) -> rusqlite::Result<Option<String>> {
    let id_of = |shell: &Value| shell["id"].as_str().map(str::to_owned);
    let mut seen: HashSet<String> = id_of(child).into_iter().collect();
    let mut current = child.clone();
    while is_child(&current) {
        let parent = current["lineage"]["parentThreadId"]
            .as_str()
            .map(str::to_owned);
        let Some(parent) = parent.filter(|parent| seen.insert(parent.clone())) else {
            return Ok(None);
        };
        match read_shell(state, &parent).await? {
            Some(shell) => current = shell,
            None => return Ok(None),
        }
    }
    Ok(id_of(&current))
}

/// `trackSubagentRequest`: a child publishes nothing itself; its wait shows on the listed thread.
async fn track_child(
    state: &SharedState,
    thread_id: &str,
    shell: Option<&Value>,
) -> rusqlite::Result<()> {
    let awareness = &state.connect.awareness;
    let known = |shared: &State| {
        let known = shared.child_waits.get(thread_id);
        known.map(|child| child.top_level.clone())
    };
    let Some((shell, wait)) = shell.zip(open_wait(shell)) else {
        let previous = awareness.state().child_waits.remove(thread_id);
        if let Some(previous) = previous {
            awareness.publish(&previous.top_level);
        }
        return Ok(());
    };
    let known = known(&awareness.state());
    let top_level = match known {
        Some(top_level) => Some(top_level),
        None => top_level_of(state, shell).await?,
    };
    // An unchanged wait still publishes: after a new link this is what brings it to the relay.
    if let Some(top_level) = top_level {
        let child = ChildWait {
            top_level: top_level.clone(),
            request_id: wait.request_id,
        };
        let mut shared = awareness.state();
        shared.child_waits.insert(thread_id.to_owned(), child);
        drop(shared);
        awareness.publish(&top_level);
    }
    Ok(())
}

/// The newest open wait below a listed thread. Each is read again, as a change can be missed while
/// nothing is published.
async fn child_wait_of(state: &SharedState, thread_id: &str) -> rusqlite::Result<Option<Wait>> {
    let awareness = &state.connect.awareness;
    let children: Vec<String> = {
        let shared = awareness.state();
        let below = shared.child_waits.iter();
        below
            .filter(|(_, child)| child.top_level == thread_id)
            .map(|(id, _)| id.clone())
            .collect()
    };
    let mut newest: Option<Wait> = None;
    for child in children {
        let shell = read_shell(state, &child).await?;
        let Some(wait) = open_wait(shell.as_ref()) else {
            awareness.state().child_waits.remove(&child);
            continue;
        };
        if let Some(known) = awareness.state().child_waits.get_mut(&child) {
            known.request_id.clone_from(&wait.request_id);
        }
        if newest
            .as_ref()
            .is_none_or(|newest| wait.updated_at > newest.updated_at)
        {
            newest = Some(wait);
        }
    }
    Ok(newest)
}

async fn project_title(state: &SharedState, shell: &Value) -> rusqlite::Result<Option<String>> {
    use rusqlite::OptionalExtension as _;
    let project = shell["projectId"].as_str().unwrap_or_default().to_owned();
    state
        .read(move |connection| {
            connection
                .query_row(
                    "SELECT title FROM projection_projects
                     WHERE project_id = ?1 AND deleted_at IS NULL",
                    [project],
                    |row| row.get(0),
                )
                .optional()
        })
        .await
}

/// `publishThreadUnsafe`.
async fn publish_thread(state: &SharedState, thread_id: &str) -> Result<(), PublishError> {
    let awareness = &state.connect.awareness;
    let connection = if is_enabled(state)? {
        connection(state)?
    } else {
        None
    };
    {
        let mut shared = awareness.state();
        let Some(connection) = &connection else {
            shared.retries.clear();
            shared.reset_connection();
            return Ok(());
        };
        if shared.rejected_credential.as_ref() == Some(&connection.credential) {
            shared.retries.clear();
            return Ok(());
        }
        if shared.connection.as_ref() != Some(connection) {
            shared.reset_connection();
            shared.connection = Some(connection.clone());
        }
    }
    let connection = connection.expect("checked above");
    let shell = read_shell(state, thread_id).await?;
    track_child(state, thread_id, shell.as_ref()).await?;
    let live = awareness.state().has_live_state(thread_id);
    // Subagents and side chats have nothing at the relay to clear.
    if !live && shell.as_ref().is_some_and(|shell| !is_listed(shell)) {
        return Ok(());
    }
    let shell = shell.filter(|shell| shell["archivedAt"].is_null());
    let title = match &shell {
        Some(shell) => project_title(state, shell).await?,
        None => None,
    };
    let child = child_wait_of(state, thread_id).await?;
    let environment = &state.environment_id;
    let present = shell.as_ref().zip(title.as_deref());
    let now = present.map_or_else(Snapshot::default, |(shell, title)| {
        snapshot(environment, title, shell, child)
    });
    let ended = now.activity.as_ref().is_some_and(is_terminal);
    if ended
        && !live
        && !shell
            .as_ref()
            .is_some_and(|shell| ended_since(shell, awareness.started_at_ms))
    {
        return Ok(());
    }
    let publish_identity = identity(now.activity.as_ref(), now.child.as_ref());
    let now_ms = time::now_ms();
    let settled = shell
        .as_ref()
        .is_some_and(|shell| shell["settledOverride"] == "settled");
    let (heartbeat_due, completes_held) = {
        let mut shared = awareness.state();
        let unchanged = shared.published.get(thread_id) == Some(&publish_identity);
        let heartbeat_due = unchanged
            && now.activity.as_ref().is_some_and(is_working)
            && shared.heartbeats.get(thread_id) == Some(&true);
        let held = shared.held_completions.contains(thread_id);
        // A held completion that settled after an earlier clear still has to alert.
        if unchanged && !heartbeat_due && !(now.activity.is_none() && held) {
            shared.forget_confirmation(thread_id);
            return Ok(());
        }
        let completed = now
            .activity
            .as_ref()
            .is_some_and(|activity| activity["phase"] == "completed");
        if now.activity.is_none() || completed {
            if completed {
                shared.held_completions.insert(thread_id.to_owned());
            }
            match shared.confirm_at_ms.get(thread_id) {
                None => {
                    let at = now_ms + CONFIRMATION.as_millis() as i64;
                    shared.confirm_at_ms.insert(thread_id.to_owned(), at);
                    drop(shared);
                    schedule_confirmation(state, thread_id);
                    return Ok(());
                }
                Some(at) if now_ms < *at => return Ok(()),
                Some(_) => {}
            }
        } else {
            shared.forget_confirmation(thread_id);
        }
        let completes_held =
            now.activity.is_none() && shared.held_completions.contains(thread_id) && settled;
        (heartbeat_due, completes_held)
    };
    // Settled during the hold rather than resumed: its completion alerts, then its card is cleared.
    if completes_held && let Some((shell, title)) = present {
        let mut unsettled = shell.clone();
        unsettled["settledOverride"] = Value::Null;
        let completion = snapshot(environment, title, &unsettled, None).activity;
        if let Some(completion) = completion.filter(|activity| activity["phase"] == "completed") {
            send(state, &connection, thread_id, Some(&completion)).await?;
            let mut shared = awareness.state();
            shared.held_completions.remove(thread_id);
            shared.waits.remove(thread_id);
            let at = now_ms + CONFIRMATION.as_millis() as i64;
            shared.confirm_at_ms.insert(thread_id.to_owned(), at);
            let published = identity(Some(&completion), None);
            shared.published.insert(thread_id.to_owned(), published);
            drop(shared);
            schedule_confirmation(state, thread_id);
            return Ok(());
        }
    }
    let Snapshot {
        mut activity,
        child,
    } = now;
    if let Some(activity) = &mut activity {
        let shared = awareness.state();
        let child_alert = child.as_ref().and_then(|child| {
            let alert = shared.child_alerts.get(thread_id);
            alert.filter(|alert| alert.key == child.request_id)
        });
        // An unchanged wait keeps its time, or it would alert again.
        let same_wait = child_alert.or_else(|| {
            let wait = shared.waits.get(thread_id);
            wait.filter(|wait| wait.key == wait_identity(activity, child.as_ref()))
        });
        if let Some(alert) = same_wait {
            activity["updatedAt"] = json!(alert.updated_at);
        }
        if heartbeat_due {
            activity["updatedAt"] = json!(time::now_iso());
        }
    }
    send(state, &connection, thread_id, activity.as_ref()).await?;
    let mut shared = awareness.state();
    let id = thread_id.to_owned();
    shared.forget_confirmation(thread_id);
    shared.heartbeats.remove(thread_id);
    shared.waits.remove(thread_id);
    if let Some(activity) = &activity {
        let updated_at = activity["updatedAt"].as_str().unwrap_or_default();
        let alert = |key: String| Alert {
            key,
            updated_at: updated_at.to_owned(),
        };
        if let Some(child) = &child {
            let alert = alert(child.request_id.clone());
            shared.child_alerts.insert(id.clone(), alert);
        }
        if is_working(activity) {
            shared.heartbeats.insert(id.clone(), false);
        } else if !is_terminal(activity) {
            let alert = alert(wait_identity(activity, child.as_ref()));
            shared.waits.insert(id.clone(), alert);
        }
    }
    shared.published.insert(id, publish_identity);
    Ok(())
}

async fn send(
    state: &SharedState,
    connection: &Connection,
    thread_id: &str,
    activity: Option<&Value>,
) -> Result<(), PublishError> {
    let environment = &state.environment_id;
    let now = time::now_ms().div_euclid(1000);
    let claims = json!({
        "iss": format!("t3-env:{environment}"),
        "aud": normalize_issuer(&connection.issuer),
        "sub": environment,
        "jti": Uuid::new_v4().to_string(),
        "iat": now,
        "exp": now + 5 * 60,
        "environmentId": environment,
        "threadId": thread_id,
        "state": activity,
    });
    let proof = state
        .connect
        .key()?
        .sign(jwt::ACTIVITY_PUBLISH, &claims)
        .ok_or_else(|| PublishError::Local("the environment's key cannot sign".into()))?;
    let phase = activity.map_or("none", |it| it["phase"].as_str().unwrap_or_default());
    eprintln!("publishing agent activity for thread {thread_id}: {phase}");
    let url = format!(
        "{}/v1/environments/{}/threads/{}/agent-activity",
        connection.url,
        uri_component(environment),
        uri_component(thread_id)
    );
    let (delivered, failed) = relay::request(
        &state.connect.http,
        reqwest::Method::POST,
        &url,
        Some(&connection.credential),
        Some(&json!({"state": activity.map(in_wire_order), "proof": proof})),
        relay::TIMEOUT,
        |body| {
            body["ok"].as_bool()?;
            let deliveries = body["deliveries"].as_array()?;
            let failed = deliveries
                .iter()
                .filter(|delivery| delivery["queued"] != true && delivery["ok"] != true);
            Some((deliveries.len(), failed.count()))
        },
    )
    .await
    .map_err(PublishError::Relay)?;
    eprintln!(
        "agent activity publish completed {thread_id}: {delivered} deliveries, {failed} failed"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(status: &str) -> Value {
        json!({
            "id": "thread", "title": "Title", "projectId": "project", "status": status,
            "lineage": {"relationshipToParent": null}, "creationSource": "web",
            "modelSelection": {"model": "opus"}, "updatedAt": "2026-01-01T00:00:00.000Z",
            "pendingRuntimeRequest": null, "pendingBackgroundTasks": [],
            "activityRunStatus": null, "settledOverride": null,
        })
    }

    #[test]
    fn a_child_wait_shows_on_its_parent_and_changes_what_is_published() {
        let parent = shell("completed");
        let wait = |id: &str| Wait {
            request_id: id.into(),
            updated_at: "2026-01-02T00:00:00.000Z".into(),
            for_input: false,
        };
        let first = snapshot("env", "P", &parent, Some(wait("one")));
        let activity = first.activity.as_ref().unwrap();
        assert_eq!(activity["phase"], "waiting_for_approval");
        assert_eq!(activity["updatedAt"], "2026-01-02T00:00:00.000Z");
        let second = snapshot("env", "P", &parent, Some(wait("two")));
        assert_ne!(
            identity(first.activity.as_ref(), first.child.as_ref()),
            identity(second.activity.as_ref(), second.child.as_ref())
        );
    }

    #[test]
    fn a_failure_is_named_but_not_explained() {
        let mut failed = shell("failed");
        failed["lastError"] = json!("token sk-123 was refused");
        let activity = activity("env", "P", &failed, None).unwrap();
        assert_eq!(activity["detail"], "The agent run failed.");
        assert!(!activity.to_string().contains("sk-123"));
        failed["settledOverride"] = json!("settled");
        assert!(super::activity("env", "P", &failed, None).is_none());
    }
}
