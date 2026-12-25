//! OpenCode 2 session state (`packages/provider-opencode/src/server/v2/adapter.ts`): the threads
//! of one provider session, the subagents and background shells they launched, and the wakes
//! OpenCode starts on its own. One lock guards it, as Node's `lock` does: the event router and
//! every control operation take it in turn.

mod jobs;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::oneshot;

use self::jobs::{ImageJob, NO_ROOT};
use super::notification::{Report, background_work_notification};
use super::opencode::{self, OcSession, ThreadState};
use super::opencode_adapter::{self as adapter, Ctx, DRIVER, OcTurn, Pending, ShellTool};
use super::opencode_runs::RunOutput;
use super::opencode_server::location;
use super::{Providers, Started, lock, superseded};
use crate::orchestration::commands::canonical_provider_thread;
use crate::orchestration::ids;
use crate::orchestration::sink::Event;
use crate::time::now_iso;

const SHELL_OUTPUT_MAX: usize = 262_144;
const SHELL_PAGE: usize = 65_536;
const KNOWN_SHELLS: usize = 128;
const LOST_BACKGROUND: &str =
    "T3 Code lost its connection to OpenCode while this subagent ran, so its result is not shown.";

/// `isOrchestrationV2WorkActive`.
fn work_active(status: &str) -> bool {
    matches!(status, "pending" | "running" | "waiting")
}

fn text_field(record: &Value, key: &str) -> Option<String> {
    record[key]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
}

/// `reportOutcome`.
fn report_outcome(state: Option<&str>) -> &'static str {
    match state {
        Some("completed") => "completed",
        Some("error") => "failed",
        Some("cancelled") => "cancelled",
        _ => "unknown",
    }
}

/// `subagentOutput`: the text inside OpenCode's `<subagent …>` wrapper.
fn subagent_output(text: &str) -> String {
    let trimmed = text.trim();
    let inner = trimmed
        .strip_prefix("<subagent")
        .filter(|rest| !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
        .and_then(|rest| rest.split_once('>'))
        .and_then(|(_, rest)| rest.strip_suffix("</subagent>"));
    match inner {
        Some(inner) => {
            let inner = inner.strip_prefix('\n').unwrap_or(inner);
            inner.strip_suffix('\n').unwrap_or(inner).to_owned()
        }
        None => text.to_owned(),
    }
}

pub(super) fn is_execution_end(kind: &str) -> bool {
    matches!(
        kind,
        "session.execution.succeeded"
            | "session.execution.failed"
            | "session.execution.interrupted"
    )
}

/// A successful shell tool whose command still runs.
fn left_running(data: &Value) -> Option<String> {
    let metadata = &data["metadata"];
    text_field(metadata, "shellID").filter(|_| {
        metadata.get("exit").is_none()
            && metadata.get("signal").is_none()
            && metadata["timeout"] != true
    })
}

/// `SubagentCall`.
struct Call {
    tool_id: String,
    native_id: String,
    /// The OpenCode session that made the call.
    owner: String,
    turn: u64,
    ordinal: i64,
    started_at: String,
    prompt: String,
    title: Option<String>,
    agent: Option<String>,
    model: Option<String>,
    background: bool,
    /// The child's turn this call prompted or steered.
    run: Option<i64>,
    /// That turn's last text once it ended.
    answer: Option<String>,
    child: Option<String>,
    status: &'static str,
    result: Option<String>,
    completed_at: Option<String>,
}

struct Subagent {
    call: u64,
    app_thread: Value,
    turns: i64,
    prompt: Option<String>,
    queued: Option<String>,
}

/// A report OpenCode queued for its agent.
struct Delivered {
    inbox_id: String,
    child_id: String,
    report: Report,
    text: String,
}

/// An execution OpenCode started on its own, held until T3 starts a run for it.
struct Wake {
    message_id: String,
    held: super::continuations::Held,
    events: Vec<Value>,
    running: bool,
    after: Option<String>,
    first: Option<String>,
    children: Vec<String>,
    marks: WakeMarks,
}

#[derive(Default, Clone)]
struct WakeMarks {
    awaited: HashSet<String>,
    needs_user_action: HashSet<String>,
    /// Held shell launches whose end report arrived first.
    ended: HashMap<String, (&'static str, Option<i64>)>,
}

/// One OpenCode session: a T3 thread's, or a subagent's.
struct Node {
    session_id: String,
    state: Arc<Mutex<ThreadState>>,
    app_thread_id: String,
    /// The provider thread as last published.
    thread: Value,
    published_background: Option<bool>,
    active: Option<u64>,
    /// The root turn whose run records this session's events.
    root: Option<u64>,
    calls: Vec<u64>,
    subagent: Option<Subagent>,
    wakes: Vec<Wake>,
    reports: Vec<Delivered>,
    stopped_children: HashSet<String>,
    /// Prompts other clients queued while no T3 turn ran: text, and whether it leads the next wake.
    external: Vec<(String, String, bool)>,
    /// Its background work was found again with no run to show it (`sessionScopedBackground`).
    session_scoped: bool,
}

impl Node {
    fn idle(
        session_id: String,
        state: Arc<Mutex<ThreadState>>,
        app_thread_id: String,
        thread: Value,
    ) -> Self {
        Self {
            session_id,
            state,
            app_thread_id,
            thread,
            published_background: None,
            active: None,
            root: None,
            calls: Vec::new(),
            subagent: None,
            wakes: Vec::new(),
            reports: Vec::new(),
            stopped_children: HashSet::new(),
            external: Vec::new(),
            session_scoped: false,
        }
    }
}

struct Turn {
    oc: OcTurn,
    root: u64,
    /// The thread the turn's subagents descend from (`TurnOwner.appThread`).
    app_thread: Value,
    model: String,
    directory: String,
    steers: Vec<String>,
    settled_inbox: HashSet<String>,
    held_end: Option<(String, Option<Value>)>,
    awaiting_start: bool,
    before: Option<Option<String>>,
}

struct Shell {
    owner: String,
    /// The turn that launched it, unless it was found again after a restart.
    turn: Option<u64>,
    tool_id: String,
    tool: ShellTool,
    running: bool,
    awaited: bool,
    needs_user_action: bool,
    stopping: bool,
    published: bool,
    output: String,
    cursor: i64,
}

#[derive(Default)]
pub(super) struct Graph {
    instance_id: String,
    nodes: Vec<Node>,
    turns: HashMap<u64, Turn>,
    calls: HashMap<u64, Call>,
    roots: HashMap<u64, RunOutput>,
    pub(super) pending: Vec<Pending>,
    shells: Vec<(String, Shell)>,
    images: Vec<(String, ImageJob)>,
    /// What OpenCode said of each shell: its status and exit code.
    known_shells: Vec<(String, String, Option<i64>)>,
    /// Child sessions to the T3 thread's session above them.
    owners: HashMap<String, String>,
    /// Child sessions announced before their call named them.
    announced: Vec<(String, Value)>,
    /// Children of dropped wakes to the session that called them.
    strays: HashMap<String, String>,
    pub(super) busy: HashSet<String>,
    command_starts: HashMap<String, oneshot::Sender<()>>,
    /// Sessions clearing a staged revert, which runs like a turn of its own.
    clearing: HashMap<String, oneshot::Sender<()>>,
    next: u64,
    /// Session records go out ahead of the events of the same step, as Node persists them.
    first: Vec<(u64, Event)>,
    out: Vec<(u64, Event)>,
    offers: Vec<(u64, super::continuations::Offer)>,
    replaying: Option<WakeMarks>,
}

/// What a root turn starts with.
pub(super) struct Begin {
    pub(super) started: Started,
    pub(super) own_thread_id: Option<String>,
    pub(super) turn: OcTurn,
    pub(super) app_thread: Value,
    pub(super) model: String,
    pub(super) directory: String,
    pub(super) awaiting_start: bool,
}

/// `(status, failure)` of a turn's end.
type End = (String, Option<Value>);

impl Graph {
    pub(super) fn new(instance_id: &str) -> Self {
        Self {
            instance_id: instance_id.to_owned(),
            ..Self::default()
        }
    }

    fn at(&self, session_id: &str) -> Option<usize> {
        self.nodes
            .iter()
            .position(|node| node.session_id == session_id)
    }

    fn node(&self, session_id: &str) -> Option<&Node> {
        self.at(session_id).map(|index| &self.nodes[index])
    }

    fn node_mut(&mut self, session_id: &str) -> Option<&mut Node> {
        self.at(session_id).map(|index| &mut self.nodes[index])
    }

    fn id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    /// The session above a subagent's.
    fn parent(&self, session_id: &str) -> Option<String> {
        let call = self.node(session_id)?.subagent.as_ref()?.call;
        self.calls.get(&call).map(|call| call.owner.clone())
    }

    /// `rootOf`.
    fn root_of(&self, session_id: &str) -> String {
        let mut current = session_id.to_owned();
        while let Some(above) = self.parent(&current) {
            current = above;
        }
        current
    }

    /// `sessionsOf`: the session and every subagent session below it.
    fn sessions_of(&self, session_id: &str) -> Vec<String> {
        let mut sessions = vec![session_id.to_owned()];
        for node in &self.nodes {
            let mut above = self.parent(&node.session_id);
            while let Some(current) = above {
                if current == session_id {
                    sessions.push(node.session_id.clone());
                    break;
                }
                above = self.parent(&current);
            }
        }
        sessions
    }

    /// `ownerOf`.
    fn owner_of(&self, session_id: &str) -> Option<String> {
        self.owners
            .get(session_id)
            .cloned()
            .or_else(|| self.node(session_id).map(|node| node.session_id.clone()))
    }

    fn running_calls(&self, session_id: &str) -> Vec<u64> {
        self.sessions_of(session_id)
            .iter()
            .filter_map(|session| self.node(session))
            .flat_map(|node| node.calls.iter().copied())
            .collect()
    }

    /// `callsAttachedTo`.
    fn calls_attached_to(&self, child: &str) -> Vec<u64> {
        self.parent(child)
            .and_then(|parent| self.node(&parent))
            .map(|node| {
                node.calls
                    .iter()
                    .copied()
                    .filter(|call| {
                        self.calls
                            .get(call)
                            .is_some_and(|call| call.child.as_deref() == Some(child))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `callsAbove`: the calls from this session up to its thread.
    fn calls_above(&self, session_id: &str) -> Vec<u64> {
        let mut calls = Vec::new();
        let mut current = session_id.to_owned();
        while let Some(call) = self
            .node(&current)
            .and_then(|node| node.subagent.as_ref())
            .map(|subagent| subagent.call)
        {
            calls.push(call);
            let Some(owner) = self.calls.get(&call).map(|call| call.owner.clone()) else {
                break;
            };
            current = owner;
        }
        calls
    }

    /// `requestTurn`: the turn that shows a session's requests.
    fn request_turn(&self, session_id: &str) -> Option<(String, u64)> {
        let state = self.owner_of(session_id)?;
        let background = self
            .calls_above(session_id)
            .into_iter()
            .rev()
            .filter_map(|call| self.calls.get(&call))
            .find(|call| call.background);
        if let Some(call) = background {
            return work_active(call.status).then_some((state, call.turn));
        }
        let active = self.node(&state)?.active?;
        Some((state, active))
    }

    /// `owesWork`.
    fn owes_work(&self, node: &Node) -> bool {
        self.shells
            .iter()
            .any(|(_, shell)| shell.running && shell.owner == node.session_id)
            || self
                .images
                .iter()
                .any(|(_, job)| job.is_running() && job.owner == node.session_id)
            || !node.wakes.is_empty()
            || !node.reports.is_empty()
            || (node.subagent.is_some() && self.busy.contains(&node.session_id))
            || node
                .calls
                .iter()
                .any(|call| self.calls.get(call).is_some_and(|call| call.background))
    }

    /// `hasBackground`.
    pub(super) fn has_background(&self, session_id: &str) -> bool {
        self.sessions_of(session_id)
            .iter()
            .filter_map(|session| self.node(session))
            .any(|node| self.owes_work(node))
    }

    /// Whether a session of this T3 thread runs background work.
    pub(super) fn thread_has_background(&self, thread_id: &str) -> bool {
        self.nodes.iter().any(|node| {
            node.app_thread_id == thread_id
                && node.subagent.is_none()
                && self.has_background(&node.session_id)
        })
    }

    /// `hasPendingBackgroundWork` for the whole provider session.
    pub(super) fn has_any_background(&self) -> bool {
        self.nodes.iter().any(|node| self.owes_work(node))
    }

    fn push(&mut self, root: u64, events: Vec<Event>) {
        self.out
            .extend(events.into_iter().map(|event| (root, event)));
    }

    pub(super) fn mark_unsettled(&self, session_id: &str) {
        if let Some(node) = self.node(session_id) {
            let mut state = lock(&node.state);
            state.unsettled = true;
            state.unsettled_started = self.busy.contains(session_id);
        }
    }

    /// `emitProviderThread`.
    fn emit_thread(&mut self, session_id: &str) {
        let background = self.has_background(session_id);
        let Some(node) = self.node_mut(session_id) else {
            return;
        };
        node.published_background = Some(background);
        let (app_thread_id, thread) = (node.app_thread_id.clone(), node.thread.clone());
        if node.session_scoped {
            let thread = canonical_provider_thread(thread);
            let event = Event::new(
                &app_thread_id,
                "provider-thread.updated",
                &now_iso(),
                thread,
            )
            .driver(Some(DRIVER))
            .instance(Some(&self.instance_id));
            self.push(NO_ROOT, vec![event]);
            return;
        }
        let Some(root) = node.root else {
            return;
        };
        let Some(owner) = self.roots.get(&root) else {
            return;
        };
        let event = owner
            .started
            .tag(Event::new(
                &app_thread_id,
                "provider-thread.updated",
                &now_iso(),
                canonical_provider_thread(thread),
            ))
            .driver(Some(DRIVER));
        self.push(root, vec![event]);
    }

    fn touch_thread(&mut self, session_id: &str, change: impl FnOnce(&mut Value)) {
        if let Some(node) = self.node_mut(session_id) {
            change(&mut node.thread);
            node.thread["updatedAt"] = json!(now_iso());
        }
        self.emit_thread(session_id);
    }

    pub(super) fn show_goal(&mut self, session_id: &str, goal: Value) {
        self.touch_thread(session_id, |thread| thread["goal"] = goal);
    }

    /// `emitSubagent`.
    fn emit_subagent(&mut self, id: u64) {
        let Some(call) = self.calls.get(&id) else {
            return;
        };
        let now = now_iso();
        let child = call.child.as_deref().and_then(|child| self.node(child));
        let child_provider_thread = child.map(|child| child.thread["id"].clone());
        let child_thread = child.map(|child| child.app_thread_id.clone());
        let Some(turn) = self.turns.get(&call.turn) else {
            return;
        };
        let ctx = &turn.oc.ctx;
        let node_id = ids::provider_node(DRIVER, &call.native_id);
        let native = adapter::native_ref(&call.native_id, "strong");
        let completed_at = (!work_active(call.status))
            .then(|| call.completed_at.clone().unwrap_or_else(|| now.clone()));
        let events = vec![
            turn.oc.event(
                "node.updated",
                &node_id,
                json!({
                    "id": node_id,
                    "threadId": ctx.thread_id,
                    "runId": ctx.run_id,
                    "parentNodeId": ctx.root_node_id,
                    "rootNodeId": ctx.root_node_id,
                    "kind": "subagent",
                    "status": call.status,
                    "countsForRun": false,
                    "providerThreadId": child_provider_thread
                        .clone()
                        .unwrap_or_else(|| json!(ctx.provider_thread_id)),
                    "providerTurnId": turn.oc.provider_turn_id(),
                    "nativeItemRef": native,
                    "runtimeRequestId": null,
                    "checkpointScopeId": null,
                    "startedAt": call.started_at,
                    "completedAt": completed_at,
                }),
            ),
            turn.oc.event(
                "subagent.updated",
                &node_id,
                json!({
                    "id": node_id,
                    "threadId": ctx.thread_id,
                    "runId": ctx.run_id,
                    "parentNodeId": ctx.root_node_id,
                    "origin": "provider_native",
                    "createdBy": "agent",
                    "driver": DRIVER,
                    "providerInstanceId": ctx.instance_id,
                    "providerThreadId": child_provider_thread,
                    "childThreadId": child_thread,
                    "nativeTaskRef": native,
                    "prompt": call.prompt,
                    "title": call.title,
                    "model": call.model,
                    "status": call.status,
                    "result": call.result,
                    "startedAt": call.started_at,
                    "completedAt": completed_at,
                    "updatedAt": now,
                }),
            ),
            turn.oc.event(
                "turn-item.updated",
                &node_id,
                json!({
                    "id": ids::provider_turn_item(DRIVER, &call.native_id),
                    "threadId": ctx.thread_id,
                    "runId": ctx.run_id,
                    "nodeId": node_id,
                    "providerThreadId": ctx.provider_thread_id,
                    "providerTurnId": turn.oc.provider_turn_id(),
                    "nativeItemRef": native,
                    "parentItemId": null,
                    "ordinal": call.ordinal,
                    "status": call.status,
                    "title": call.title,
                    "startedAt": call.started_at,
                    "completedAt": completed_at,
                    "updatedAt": now,
                    "type": "subagent",
                    "subagentId": node_id,
                    "origin": "provider_native",
                    "driver": DRIVER,
                    "providerInstanceId": ctx.instance_id,
                    "childThreadId": child_thread,
                    "prompt": call.prompt,
                    "result": call.result,
                }),
            ),
        ];
        let (turn_id, owner) = (call.turn, call.owner.clone());
        self.push_turn(turn_id, events);
        self.sync_ancestors(&owner);
    }

    /// Queues a turn's events, dropping nodes the ingestor already holds.
    fn push_turn(&mut self, turn: u64, events: Vec<Event>) {
        let Some(turn) = self.turns.get_mut(&turn) else {
            return;
        };
        let events = turn.oc.stored(events);
        let root = turn.root;
        self.push(root, events);
    }

    /// `syncRoster`: republishes the provider thread when its background work changed.
    fn sync_roster(&mut self, session_id: &str) {
        let sessions = self.sessions_of(session_id);
        let mut tasks: Vec<Value> = Vec::new();
        for call in self
            .running_calls(session_id)
            .iter()
            .filter_map(|call| self.calls.get(call))
            .filter(|call| call.background)
        {
            let mut task = json!({"taskId": call.native_id, "kind": "subagent"});
            let title = call.title.as_deref().map(str::trim);
            if let Some(title) = title.filter(|title| !title.is_empty()) {
                task["description"] = json!(title);
            }
            if let Some(child) = call.child.as_deref().and_then(|child| self.node(child)) {
                task["childThreadId"] = json!(child.app_thread_id);
            }
            tasks.push(task);
        }
        for (task_id, shell) in &self.shells {
            if !shell.running || !sessions.contains(&shell.owner) {
                continue;
            }
            let mut task =
                json!({"taskId": task_id, "kind": "command", "description": shell.tool.command()});
            if shell.awaited {
                task["awaited"] = json!(true);
            }
            if shell.needs_user_action {
                task["needsUserAction"] = json!(true);
            }
            let above = self
                .node(&shell.owner)
                .and_then(|node| node.subagent.as_ref())
                .and_then(|subagent| self.calls.get(&subagent.call));
            if let Some(call) = above {
                task["parentTaskId"] = json!(call.native_id);
            }
            tasks.push(task);
        }
        for session in &sessions {
            for (id, job) in &self.images {
                if job.is_running() && job.owner == *session {
                    tasks.push(json!({
                        "taskId": id,
                        "kind": "background_task",
                        "description": job.description(),
                    }));
                }
            }
        }
        let background = self.has_background(session_id);
        let Some(node) = self.node(session_id) else {
            return;
        };
        let current = node.thread["pendingBackgroundTasks"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let same = |left: &Value, right: &Value| {
            [
                "taskId",
                "description",
                "awaited",
                "needsUserAction",
                "childThreadId",
            ]
            .iter()
            .all(|key| left[*key] == right[*key])
        };
        if node.published_background == Some(background)
            && current.len() == tasks.len()
            && current
                .iter()
                .zip(&tasks)
                .all(|(left, right)| same(left, right))
        {
            return;
        }
        self.touch_thread(session_id, |thread| {
            thread["pendingBackgroundTasks"] = json!(tasks);
        });
    }

    fn sync_ancestors(&mut self, session_id: &str) {
        let mut current = Some(session_id.to_owned());
        while let Some(session) = current {
            self.sync_roster(&session);
            current = self.parent(&session);
        }
    }

    /// `startCall`.
    fn start_call(&mut self, session_id: &str, turn_id: u64, tool_id: &str) {
        let Some(turn) = self.turns.get_mut(&turn_id) else {
            return;
        };
        let native_id = format!("{}{tool_id}", turn.oc.ctx.scope);
        turn.oc.used_subagents = true;
        let call = Call {
            tool_id: tool_id.to_owned(),
            ordinal: turn.oc.ordinal_of(&native_id),
            native_id,
            owner: session_id.to_owned(),
            turn: turn_id,
            started_at: now_iso(),
            prompt: String::new(),
            title: None,
            agent: None,
            model: None,
            background: false,
            run: None,
            answer: None,
            child: None,
            status: "running",
            result: None,
            completed_at: None,
        };
        let id = self.id();
        self.calls.insert(id, call);
        if let Some(node) = self.node_mut(session_id) {
            node.calls.push(id);
        }
        self.emit_subagent(id);
    }

    fn call_for_tool(&self, session_id: &str, tool_id: &str) -> Option<u64> {
        self.node(session_id)?.calls.iter().copied().find(|call| {
            self.calls
                .get(call)
                .is_some_and(|call| call.tool_id == tool_id)
        })
    }

    /// `attachChild`. Returns the child whose rules must be written, when OpenCode did not
    /// announce it with them.
    fn attach_child(
        &mut self,
        session: &OcSession,
        id: u64,
        child_id: &str,
    ) -> Option<Arc<Mutex<ThreadState>>> {
        if self.calls.get(&id)?.child.is_some() {
            return None;
        }
        let info = self
            .announced
            .iter()
            .position(|(announced, _)| announced == child_id)
            .map(|index| self.announced.remove(index).1);
        let now = now_iso();
        let model = info
            .as_ref()
            .map(|info| info["model"].clone())
            .filter(Value::is_object);
        let call = self.calls.get_mut(&id)?;
        if let Some(model) = &model {
            call.model = Some(opencode::model_slug(model));
        }
        if call.title.is_none() {
            call.title = info
                .as_ref()
                .and_then(|info| info["title"].as_str().map(str::to_owned));
        }
        let (owner, turn_id, ordinal) = (call.owner.clone(), call.turn, call.ordinal);
        let (prompt, title, agent, call_model) = (
            call.prompt.clone(),
            call.title.clone(),
            call.agent.clone(),
            call.model.clone(),
        );
        let node_id = ids::provider_node(DRIVER, &call.native_id);
        let turn = self.turns.get(&turn_id)?;
        let root = turn.root;
        let instance_id = &session.instance_id;
        let thread_id = opencode::child_thread_id(child_id, instance_id);
        let provider_thread_id = opencode::child_provider_thread_id(child_id, instance_id);
        let app_thread = super::codex_subagents::subagent_child_thread(
            &turn.app_thread,
            &thread_id,
            &node_id,
            Some(&provider_thread_id),
            instance_id,
            json!({"instanceId": instance_id,
                "model": call_model.unwrap_or_else(|| turn.model.clone())}),
            &crate::orchestration::delegation::subagent_thread_title(
                turn.app_thread["title"].as_str().unwrap_or_default(),
                title.as_deref(),
                &prompt,
                ordinal,
            ),
            &now,
        );
        let thread = json!({
            "id": provider_thread_id,
            "driver": DRIVER,
            "providerInstanceId": instance_id,
            "providerSessionId": session.provider_session_id,
            "appThreadId": thread_id,
            "ownerNodeId": node_id,
            "nativeThreadRef": adapter::native_ref(child_id, "strong"),
            "nativeConversationHeadRef": null,
            "status": "active",
            "firstRunOrdinal": null,
            "lastRunOrdinal": null,
            "handoffIds": [],
            "forkedFrom": null,
            "pendingBackgroundTasks": [],
            "contextUsage": null,
            "nativeMetadata": null,
            "goal": null,
            "createdAt": now,
            "updatedAt": now,
        });
        let directory = self
            .node(&owner)
            .map(|node| lock(&node.state).directory.clone())
            .unwrap_or_default();
        let state = session.register_child(child_id, &thread_id, &directory);
        {
            let mut state = lock(&state);
            if model.is_some() {
                state.model = model;
            }
            state.directory = directory;
            let announced_agent = info
                .as_ref()
                .and_then(|info| info["agent"].as_str().map(str::to_owned));
            if let Some(agent) = announced_agent.or(agent) {
                state.agent = agent;
            }
            if let Some(rules) = info
                .as_ref()
                .map(|info| &info["permissions"])
                .filter(|rules| rules.is_array())
            {
                state.rules = Some(rules.clone());
            }
        }
        let known_model = lock(&state).model.clone().unwrap_or(Value::Null);
        let thread =
            opencode::with_reported_model(&thread, &known_model, instance_id).unwrap_or(thread);
        let previous = self
            .node(child_id)
            .and_then(|node| node.subagent.as_ref().map(|sub| (node.active, sub.turns)));
        // A call to a running child steers that run; OpenCode reports it once for all its calls.
        if let Some((Some(_), turns)) = previous
            && let Some(call) = self.calls.get_mut(&id)
        {
            call.run = Some(turns);
        }
        let subagent = Subagent {
            call: id,
            app_thread: app_thread.clone(),
            turns: previous.map_or(0, |(_, turns)| turns),
            prompt: Some(prompt),
            queued: None,
        };
        match self.node_mut(child_id) {
            Some(node) => {
                node.thread = thread;
                node.app_thread_id.clone_from(&thread_id);
                node.subagent = Some(subagent);
                node.root = Some(root);
            }
            None => self.nodes.push(Node {
                session_id: child_id.to_owned(),
                state: state.clone(),
                app_thread_id: thread_id.clone(),
                thread,
                published_background: None,
                active: None,
                root: Some(root),
                session_scoped: false,
                calls: Vec::new(),
                subagent: Some(subagent),
                wakes: Vec::new(),
                reports: Vec::new(),
                stopped_children: HashSet::new(),
                external: Vec::new(),
            }),
        }
        let top = self.root_of(&owner);
        self.owners.insert(child_id.to_owned(), top);
        if let Some(call) = self.calls.get_mut(&id) {
            call.child = Some(child_id.to_owned());
        }
        if let Some(owner) = self.roots.get(&root) {
            let event = owner
                .started
                .tag(Event::new(&thread_id, "thread.created", &now, app_thread))
                .driver(Some(DRIVER));
            self.push(root, vec![event]);
        }
        self.emit_thread(child_id);
        self.emit_subagent(id);
        info.is_none().then_some(state)
    }

    /// `settleCall`.
    fn settle_call(
        &mut self,
        session: &OcSession,
        id: u64,
        status: &'static str,
        result: Option<String>,
    ) {
        let Some(call) = self.calls.get_mut(&id) else {
            return;
        };
        if !work_active(call.status) {
            return;
        }
        call.status = status;
        call.completed_at = Some(now_iso());
        if result.is_some() {
            call.result = result;
        }
        let (owner, child) = (call.owner.clone(), call.child.clone());
        if let Some(node) = self.node_mut(&owner) {
            node.calls.retain(|open| *open != id);
        }
        if let Some(child) = child {
            let nested = self
                .node(&child)
                .map(|node| (node.calls.clone(), node.active.is_some()));
            let (nested, running) = nested.unwrap_or_default();
            for inner in nested {
                let background = self.calls.get(&inner).is_some_and(|call| call.background);
                if background && status != "failed" {
                    continue;
                }
                let status = if status == "completed" {
                    "interrupted"
                } else {
                    status
                };
                self.settle_call(session, inner, status, None);
            }
            if running && status != "completed" {
                self.finish_child(session, &child, "interrupted", None);
            }
            self.touch_thread(&child, |thread| thread["status"] = json!("idle"));
        }
        self.emit_subagent(id);
    }

    /// `startChildTurn`.
    fn start_child_turn(&mut self, session: &OcSession, child: &str) {
        let Some(node) = self.node(child) else {
            return;
        };
        let Some(subagent) = node.subagent.as_ref().filter(|_| node.active.is_none()) else {
            return;
        };
        let (call_id, ordinal) = (subagent.call, subagent.turns + 1);
        let app_thread = subagent.app_thread.clone();
        let (prompt, queued) = (subagent.prompt.clone(), subagent.queued.clone());
        let provider_thread_id = node.thread["id"].as_str().unwrap_or_default().to_owned();
        let state = node.state.clone();
        for call in self.calls_attached_to(child) {
            if let Some(call) = self.calls.get_mut(&call) {
                call.run.get_or_insert(ordinal);
            }
        }
        let Some(parent) = self
            .calls
            .get(&call_id)
            .and_then(|call| self.turns.get(&call.turn))
        else {
            return;
        };
        let (root, event_run_id, directory, sender) = (
            parent.root,
            parent.oc.ctx.event_run_id.clone(),
            parent.directory.clone(),
            parent.oc.ctx.thread_id.clone(),
        );
        let started_at = now_iso();
        let native_turn_id = format!("{child}:turn:{ordinal}");
        let root_node_id = ids::provider_node(DRIVER, &format!("{native_turn_id}:root"));
        let provider_turn = json!({
            "id": ids::provider_turn(DRIVER, &native_turn_id),
            "providerThreadId": provider_thread_id,
            "nodeId": root_node_id,
            "runAttemptId": null,
            "nativeTurnRef": adapter::native_ref(&native_turn_id, "weak"),
            "ordinal": ordinal,
            "status": "running",
            "startedAt": started_at,
            "completedAt": null,
        });
        let model = app_thread["modelSelection"]["model"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let thread_id = app_thread["id"].as_str().unwrap_or_default().to_owned();
        let mut oc = OcTurn::new(
            Ctx {
                thread_id: thread_id.clone(),
                run_id: None,
                event_run_id,
                scope: format!("{child}:"),
                root_node_id: root_node_id.clone(),
                provider_thread_id: provider_thread_id.clone(),
                instance_id: session.instance_id.clone(),
                session_id: child.to_owned(),
            },
            provider_turn,
            session.window_of(&directory, &model),
        );
        oc.unsent = false;
        let mut events = vec![oc.event(
            "node.updated",
            &root_node_id,
            child_root_node(&oc, "running", None),
        )];
        events.push(oc.running_event());
        if let Some(prompt) = prompt.filter(|prompt| !prompt.is_empty()) {
            let native_id = format!("{native_turn_id}:prompt");
            let message_id = ids::provider_message(DRIVER, &native_id);
            events.push(oc.event(
                "message.updated",
                &root_node_id,
                json!({
                    "createdBy": "agent",
                    "creationSource": "provider",
                    "id": message_id,
                    "threadId": thread_id,
                    "runId": null,
                    "nodeId": root_node_id,
                    "role": "user",
                    "senderThreadId": sender,
                    "text": prompt,
                    "attachments": [],
                    "streaming": false,
                    "createdAt": started_at,
                    "updatedAt": started_at,
                }),
            ));
            let prompt_ordinal = oc.ordinal_of(&native_id);
            events.push(oc.event(
                "turn-item.updated",
                &root_node_id,
                json!({
                    "id": ids::provider_turn_item(DRIVER, &native_id),
                    "threadId": thread_id,
                    "runId": null,
                    "nodeId": root_node_id,
                    "providerThreadId": provider_thread_id,
                    "providerTurnId": oc.provider_turn_id(),
                    "nativeItemRef": adapter::native_ref(&native_id, "weak"),
                    "parentItemId": null,
                    "ordinal": prompt_ordinal,
                    "status": "completed",
                    "title": null,
                    "startedAt": started_at,
                    "completedAt": started_at,
                    "updatedAt": started_at,
                    "createdBy": "agent",
                    "creationSource": "provider",
                    "senderThreadId": sender,
                    "type": "user_message",
                    "messageId": message_id,
                    "inputIntent": "turn_start",
                    "text": prompt,
                    "attachments": [],
                }),
            ));
        }
        let id = self.id();
        lock(&state).active = Some(oc.provider_turn_id());
        self.turns.insert(
            id,
            Turn {
                oc,
                root,
                app_thread,
                model,
                directory,
                steers: Vec::new(),
                settled_inbox: HashSet::new(),
                held_end: None,
                awaiting_start: false,
                before: queued.map(Some),
            },
        );
        if let Some(node) = self.node_mut(child) {
            node.active = Some(id);
            node.root = Some(root);
            if let Some(subagent) = node.subagent.as_mut() {
                subagent.turns = ordinal;
                subagent.prompt = None;
                subagent.queued = None;
            }
        }
        self.push_turn(id, events);
    }

    /// `finishTurn` up to the thread's own settlement: requests, items and foreground calls end
    /// with the turn.
    fn close_turn(
        &mut self,
        session: &OcSession,
        session_id: &str,
        turn_id: u64,
        status: &str,
        failure: Option<&Value>,
    ) {
        let prompt_dropped =
            status == "interrupted" && self.turns.get(&turn_id).is_some_and(|turn| turn.oc.unsent);
        if let Some(node) = self.node_mut(session_id) {
            node.active = None;
            lock(&node.state).active = None;
        }
        if let Some(turn) = self.turns.get_mut(&turn_id) {
            let steers = std::mem::take(&mut turn.steers);
            if let Some(node) = self.node(session_id) {
                lock(&node.state).stranded_steers.extend(steers);
            }
        }
        let ended: Vec<String> = self
            .pending
            .iter()
            .filter(|entry| {
                let background = self
                    .calls_above(&entry.session_id)
                    .iter()
                    .any(|call| self.calls.get(call).is_some_and(|call| call.background));
                entry.session_id == session_id
                    || (entry.turn == turn_id && !(background && status != "failed"))
            })
            .map(|entry| entry.native_id.clone())
            .collect();
        for native_id in ended {
            self.settle_request(session, &native_id, "cancelled");
        }
        let window = self
            .turns
            .get(&turn_id)
            .and_then(|turn| session.window_of(&turn.directory, &turn.model));
        if let Some(turn) = self.turns.get_mut(&turn_id) {
            if window.is_some() {
                turn.oc.window = window;
            }
            let events = turn.oc.close_items(status);
            self.push_turn(turn_id, events);
        }
        let calls = self
            .node(session_id)
            .map(|node| node.calls.clone())
            .unwrap_or_default();
        for call in calls {
            let Some(open) = self.calls.get(&call) else {
                continue;
            };
            if open.turn != turn_id || (open.background && status != "failed") {
                continue;
            }
            self.settle_call(session, call, terminal(status), None);
        }
        let subagent = self
            .node(session_id)
            .is_some_and(|node| node.subagent.is_some());
        let Some(turn) = self.turns.get_mut(&turn_id) else {
            return;
        };
        let mut events = Vec::new();
        if subagent {
            let root = turn.oc.ctx.root_node_id.clone();
            let node = child_root_node(&turn.oc, status, Some(&now_iso()));
            events.push(turn.oc.event("node.updated", &root, node));
        }
        events.extend(turn.oc.settle(status, failure, prompt_dropped));
        self.push_turn(turn_id, events);
    }

    /// `finishTurn` for a subagent: its turn is runless and its calls own settlement.
    fn finish_child(
        &mut self,
        session: &OcSession,
        session_id: &str,
        status: &str,
        failure: Option<Value>,
    ) {
        let Some(turn_id) = self.node(session_id).and_then(|node| node.active) else {
            return;
        };
        self.close_turn(session, session_id, turn_id, status, failure.as_ref());
        let Some((call, turns)) = self
            .node(session_id)
            .and_then(|node| node.subagent.as_ref())
            .map(|subagent| (subagent.call, subagent.turns))
        else {
            return;
        };
        let answer = self
            .turns
            .get(&turn_id)
            .and_then(|turn| turn.oc.answer.clone());
        for attached in self.calls_attached_to(session_id) {
            if let Some(attached) = self
                .calls
                .get_mut(&attached)
                .filter(|attached| attached.run == Some(turns))
            {
                attached.answer.clone_from(&answer);
            }
        }
        let background = self.calls.get(&call).is_some_and(|call| call.background);
        if !background && status != "completed" {
            self.settle_call(session, call, terminal(status), None);
        }
        if status == "failed" {
            let message = failure
                .as_ref()
                .and_then(|failure| failure["message"].as_str().map(str::to_owned));
            for attached in self.calls_attached_to(session_id) {
                self.settle_call(session, attached, "failed", message.clone());
            }
        }
    }

    /// `finishTurn`.
    pub(super) async fn finish(
        &mut self,
        session: &OcSession,
        session_id: &str,
        status: &str,
        failure: Option<Value>,
        disposition: &str,
    ) {
        let Some(node) = self.node(session_id) else {
            return;
        };
        let Some(turn_id) = node.active else {
            return;
        };
        if node.subagent.is_some() {
            self.finish_child(session, session_id, status, failure);
            return;
        }
        let Some(providers) = session.providers.upgrade() else {
            return;
        };
        let app_thread_id = node.app_thread_id.clone();
        self.close_turn(session, session_id, turn_id, status, failure.as_ref());
        let session_status = session.set_status(&app_thread_id, self.idle_status());
        self.first
            .extend(session_status.into_iter().map(|event| (turn_id, event)));
        let thread_status = json!(if disposition == "broken" {
            "error"
        } else {
            "idle"
        });
        // A restarted run's thread belongs to its new attempt (`writeIfProviderThreadOwner`).
        let restarted = match self.roots.get(&turn_id) {
            Some(root) => superseded(&providers.engine, &root.started).await,
            None => false,
        };
        if restarted {
            if let Some(node) = self.node_mut(session_id) {
                node.thread["status"] = thread_status;
            }
        } else {
            self.touch_thread(session_id, |thread| thread["status"] = thread_status);
        }
        if let Some(failure) = &failure
            && let Some(turn) = self.turns.get_mut(&turn_id)
        {
            let item = turn.oc.failure_item(failure);
            self.push(turn_id, vec![item]);
        }
        if failure
            .as_ref()
            .is_some_and(|failure| failure["class"] == "usage_limit")
        {
            let (status, instance_id) = (providers.status.clone(), session.instance_id.clone());
            tokio::spawn(async move { status.refresh_usage(&instance_id).await });
        }
        self.flush(&providers).await;
        let thread = self
            .node(session_id)
            .map(|node| canonical_provider_thread(node.thread.clone()));
        let Some(root) = self.roots.get_mut(&turn_id) else {
            return;
        };
        root.settle(providers.engine(), status, thread);
        opencode::schedule_idle_release(&providers, session, &app_thread_id, session_id, turn_id);
        self.collect();
    }

    /// Forgets ended turns, calls and roots nothing refers to any more.
    fn collect(&mut self) {
        let calls: HashSet<u64> = self
            .nodes
            .iter()
            .flat_map(|node| {
                node.calls
                    .iter()
                    .copied()
                    .chain(node.subagent.as_ref().map(|subagent| subagent.call))
            })
            .collect();
        self.calls.retain(|id, _| calls.contains(id));
        let turns: HashSet<u64> = self
            .nodes
            .iter()
            .filter_map(|node| node.active)
            .chain(self.calls.values().map(|call| call.turn))
            .chain(self.shells.iter().filter_map(|(_, shell)| shell.turn))
            .chain(
                self.images
                    .iter()
                    .filter(|(_, job)| job.is_open())
                    .map(|(_, job)| job.turn),
            )
            .chain(self.pending.iter().map(|entry| entry.turn))
            .collect();
        self.turns.retain(|id, _| turns.contains(id));
        let roots: HashSet<u64> = self
            .nodes
            .iter()
            .filter_map(|node| node.root)
            .chain(self.turns.values().map(|turn| turn.root))
            .collect();
        let gone: Vec<u64> = self
            .roots
            .keys()
            .copied()
            .filter(|id| !roots.contains(id))
            .collect();
        for id in gone {
            self.roots.remove(&id);
        }
    }

    /// The status a settled turn leaves the session in.
    fn idle_status(&self) -> &'static str {
        if !self.pending.is_empty() {
            return "waiting";
        }
        let running = self
            .nodes
            .iter()
            .any(|node| node.subagent.is_none() && node.active.is_some());
        if running { "running" } else { "ready" }
    }

    /// Hands what this step produced to the commit queue of each event's run.
    pub(super) async fn flush(&mut self, providers: &Arc<Providers>) {
        let _announced: Vec<_> = self
            .offers
            .iter()
            .filter_map(|(_, offer)| offer.command["threadId"].as_str())
            .map(|thread| providers.continuations.announce(thread))
            .collect();
        let mut events = std::mem::take(&mut self.first);
        events.append(&mut self.out);
        let mut batch: Vec<Event> = Vec::new();
        let mut current = None;
        for (root, event) in events {
            if current != Some(root) {
                self.emit_batch(providers, current, std::mem::take(&mut batch))
                    .await;
                current = Some(root);
            }
            batch.push(event);
        }
        self.emit_batch(providers, current, batch).await;
        for (root, offer) in std::mem::take(&mut self.offers) {
            if let Some(root) = self.roots.get(&root) {
                root.flush().await;
            }
            providers.continuations.offer(offer);
        }
    }

    async fn emit_batch(
        &mut self,
        providers: &Arc<Providers>,
        root: Option<u64>,
        batch: Vec<Event>,
    ) {
        if let Some(root) = root.and_then(|root| self.roots.get_mut(&root)) {
            root.emit(providers.engine(), batch);
        } else if root == Some(NO_ROOT)
            && !batch.is_empty()
            && let Err(error) = providers.engine().write(batch, Vec::new()).await
        {
            eprintln!("opencode: could not record recovered work: {error}");
        }
    }

    /// `beginTurn`.
    pub(super) fn begin(
        &mut self,
        session: &OcSession,
        state: &Arc<Mutex<ThreadState>>,
        begin: Begin,
    ) -> u64 {
        let id = self.id();
        let session_id = lock(state).session_id.clone();
        let thread_id = begin.started.thread_id.clone();
        let opening = begin.turn.running_event();
        let provider_turn_id = begin.turn.provider_turn_id();
        lock(state).active = Some(provider_turn_id.clone());
        self.roots
            .insert(id, RunOutput::new(begin.started.clone(), provider_turn_id));
        self.turns.insert(
            id,
            Turn {
                oc: begin.turn,
                root: id,
                app_thread: begin.app_thread,
                model: begin.model,
                directory: begin.directory,
                steers: Vec::new(),
                settled_inbox: HashSet::new(),
                held_end: None,
                awaiting_start: begin.awaiting_start,
                before: None,
            },
        );
        let mut thread = begin.started.provider_thread;
        if let Some(own) = begin.own_thread_id {
            thread["id"] = json!(own);
            thread["pendingBackgroundTasks"] = json!([]);
            thread["goal"] = Value::Null;
        }
        if let Some(goal) = lock(state).goal.shown.clone() {
            thread["goal"] = goal;
        }
        match self.node_mut(&session_id) {
            Some(node) => {
                // What still runs in the background was published with the last snapshot.
                let tasks = node.thread["pendingBackgroundTasks"].clone();
                node.thread = thread;
                if tasks.is_array() {
                    node.thread["pendingBackgroundTasks"] = tasks;
                }
                node.app_thread_id.clone_from(&thread_id);
                node.active = Some(id);
                node.root = Some(id);
                node.session_scoped = false;
            }
            None => self.nodes.push(Node {
                active: Some(id),
                root: Some(id),
                ..Node::idle(session_id.clone(), state.clone(), thread_id.clone(), thread)
            }),
        }
        let status = session.set_status(&thread_id, "running");
        self.first
            .extend(status.into_iter().map(|event| (id, event)));
        self.push(id, vec![opening]);
        self.touch_thread(&session_id, |thread| thread["status"] = json!("active"));
        id
    }

    /// The tasks a thread's session still runs, for the snapshot its next run starts from.
    pub(super) fn background_tasks(&self, session_id: &str) -> Value {
        self.node(session_id)
            .map(|node| node.thread["pendingBackgroundTasks"].clone())
            .filter(Value::is_array)
            .unwrap_or_else(|| json!([]))
    }

    pub(super) fn active_turn(&self, session_id: &str) -> Option<u64> {
        self.node(session_id)?.active
    }

    pub(super) fn turn_mut(&mut self, session_id: &str, turn_id: u64) -> Option<&mut OcTurn> {
        if self.active_turn(session_id) != Some(turn_id) {
            return None;
        }
        self.turns.get_mut(&turn_id).map(|turn| &mut turn.oc)
    }

    /// `sending`: the prompt goes out unless the turn ended or stopped meanwhile.
    pub(super) fn sending(&mut self, session_id: &str, turn_id: u64) -> bool {
        match self.turn_mut(session_id, turn_id) {
            Some(turn) if !turn.interrupted => {
                turn.unsent = false;
                true
            }
            _ => false,
        }
    }

    /// A command's place in history: what preceded it, and the cursor when OpenCode gave one.
    pub(super) fn command_boundary(
        &mut self,
        session_id: &str,
        turn_id: u64,
        before: Option<String>,
        cursor: Option<&str>,
    ) {
        if self.active_turn(session_id) != Some(turn_id) {
            return;
        }
        let Some(turn) = self.turns.get_mut(&turn_id) else {
            return;
        };
        if cursor.is_some() || before.is_none() {
            turn.oc.provider_turn["nativeTurnRef"] = adapter::native_ref(
                &format!("{}{}", opencode::COMMAND_CURSOR, cursor.unwrap_or_default()),
                "weak",
            );
        }
        turn.before = Some(before);
    }

    /// Resolves once the session's next execution starts.
    pub(super) fn watch_start(&mut self, session_id: &str) -> oneshot::Receiver<()> {
        let (tx, rx) = oneshot::channel();
        self.command_starts.insert(session_id.to_owned(), tx);
        rx
    }

    pub(super) fn command_idle(&self, session_id: &str, turn_id: u64) -> bool {
        self.active_turn(session_id) == Some(turn_id) && !self.busy.contains(session_id)
    }

    /// The turn waits on steers or on a command whose outcome is unknown.
    pub(super) fn holds_end(&self, turn_id: u64) -> bool {
        self.turns
            .get(&turn_id)
            .is_some_and(|turn| turn.held_end.is_some())
    }

    /// `forgetRequest`: the session leaves waiting once no request is open.
    pub(super) fn forget_request(
        &mut self,
        session: &OcSession,
        native_id: &str,
    ) -> Option<Pending> {
        let index = self
            .pending
            .iter()
            .position(|entry| entry.native_id == native_id)?;
        let entry = self.pending.remove(index);
        if self.pending.is_empty()
            && session.is_waiting()
            && let Some(turn) = self.turns.get(&entry.turn)
        {
            let (root, thread_id) = (turn.root, turn.oc.ctx.thread_id.clone());
            let status = session.set_status(&thread_id, "running");
            self.first
                .extend(status.into_iter().map(|event| (root, event)));
        }
        Some(entry)
    }

    /// `settleRequest`.
    fn settle_request(&mut self, session: &OcSession, native_id: &str, status: &str) {
        let Some(entry) = self
            .forget_request(session, native_id)
            .filter(|entry| !entry.answering)
        else {
            return;
        };
        if let Some(turn) = self.turns.get(&entry.turn) {
            let events = turn.oc.settle_request(&entry, status);
            self.push_turn(entry.turn, events);
        }
    }

    /// `showRequest`.
    #[allow(clippy::too_many_arguments)]
    fn show(
        &mut self,
        session: &OcSession,
        asking: &str,
        native_type: &'static str,
        native_id: &str,
        action: &str,
        resources: Vec<String>,
        save: Vec<String>,
        form: Value,
        body: Value,
    ) {
        let Some((_, turn_id)) = self.request_turn(asking) else {
            return;
        };
        if self
            .pending
            .iter()
            .any(|entry| entry.native_id == native_id)
        {
            return;
        }
        let Some(turn) = self.turns.get_mut(&turn_id) else {
            return;
        };
        let (mut entry, events) = turn.oc.show_request(
            &session.provider_session_id,
            native_type,
            native_id,
            action,
            resources,
            save,
            form,
            body,
        );
        asking.clone_into(&mut entry.session_id);
        entry.turn = turn_id;
        let (root, thread_id) = (turn.root, turn.oc.ctx.thread_id.clone());
        self.pending.push(entry);
        self.push_turn(turn_id, events);
        let status = session.set_status(&thread_id, "waiting");
        self.first
            .extend(status.into_iter().map(|event| (root, event)));
    }

    /// `onPermissionAsked`.
    fn on_permission(&mut self, session: &OcSession, data: &Value) {
        let asking = data["sessionID"].as_str().unwrap_or_default();
        let action = data["action"].as_str().unwrap_or_default();
        let tool = data["source"]["id"].as_str().and_then(|id| {
            let turn = self.node(asking)?.active?;
            self.turns.get(&turn)?.oc.tool_name(id)
        });
        let strings = |value: &Value| -> Vec<String> {
            value
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        };
        let (resources, save) = (strings(&data["resources"]), strings(&data["save"]));
        let mut options = vec![
            json!({"decision": "cancel", "label": "Cancel"}),
            json!({"decision": "decline", "label": "Decline"}),
        ];
        if !save.is_empty() {
            options.push(json!({"decision": "acceptForSession",
                "label": adapter::session_grant_label(action, &save)}));
        }
        options.push(json!({"decision": "accept", "label": "Approve"}));
        let body = json!({
            "type": "approval_request",
            "requestKind": adapter::permission_kind(action, tool.as_deref()),
            "prompt": if resources.is_empty() { action.to_owned() } else { resources.join("\n") },
            "options": options,
        });
        let native_id = data["id"].as_str().unwrap_or_default();
        self.show(
            session,
            asking,
            "permission",
            native_id,
            action,
            resources,
            save,
            Value::Null,
            body,
        );
    }

    /// `onFormCreated`.
    async fn on_form(&mut self, session: &OcSession, form: &Value) {
        let asking = form["sessionID"].as_str().unwrap_or_default().to_owned();
        let Some((owner, _)) = self.request_turn(&asking) else {
            return;
        };
        let native_id = form["id"].as_str().unwrap_or_default();
        let unsupported = match adapter::form_questions(form) {
            Ok(questions) => {
                let body = json!({"type": "user_input_request", "questions": questions});
                self.show(
                    session,
                    &asking,
                    "form",
                    native_id,
                    "",
                    Vec::new(),
                    Vec::new(),
                    form.clone(),
                    body,
                );
                return;
            }
            Err(unsupported) => unsupported,
        };
        eprintln!("opencode: declined a form T3 Code cannot show ({unsupported})");
        let cancelled = session.cancel_form(&asking, native_id, None).await;
        let asker = if self.node(&asking).is_some() {
            asking
        } else {
            owner
        };
        if !cancelled {
            self.abandon(session, &asker).await;
            return;
        }
        if self
            .node(&asker)
            .is_some_and(|node| node.subagent.is_none())
        {
            self.mark_unsettled(&asker);
        }
        let failure = super::cursor_adapter::failure(
            &format!(
                "OpenCode asked for {unsupported}, which T3 Code can't show. The question was declined."
            ),
            "provider_error",
            None,
        );
        self.finish(session, &asker, "failed", Some(failure), "reusable")
            .await;
    }

    /// `abandonRequest`: OpenCode waits forever on an unanswered request, so its turn ends here
    /// and the run is stopped.
    pub(super) async fn abandon(&mut self, session: &OcSession, session_id: &str) {
        eprintln!("opencode: could not answer a request; ending its turn");
        if self.active_turn(session_id).is_none() {
            return;
        }
        self.mark_unsettled(session_id);
        let failure = super::cursor_adapter::failure(opencode::UNANSWERED, "provider_error", None);
        self.finish(session, session_id, "failed", Some(failure), "reusable")
            .await;
        session
            .interrupt_native(session_id, Duration::from_secs(2))
            .await;
    }

    /// `onAsked`.
    async fn on_asked(&mut self, session: &OcSession, kind: &'static str, request: &Value) {
        let asking = request["sessionID"].as_str().unwrap_or_default().to_owned();
        let native_id = request["id"].as_str().unwrap_or_default();
        if self.strays.contains_key(&asking) {
            session.stop_stale(&asking, kind, native_id).await;
            return;
        }
        let Some(owner) = self.owner_of(&asking) else {
            return;
        };
        let ready = self
            .request_turn(&asking)
            .and_then(|(_, turn)| self.turns.get(&turn))
            .is_some_and(|turn| !turn.awaiting_start);
        if ready {
            if kind == "permission" {
                self.on_permission(session, request);
            } else {
                self.on_form(session, request).await;
            }
            return;
        }
        let unsettled = self
            .node(&owner)
            .is_some_and(|node| lock(&node.state).unsettled);
        let awaiting = self
            .active_turn(&owner)
            .and_then(|turn| self.turns.get(&turn))
            .is_some_and(|turn| turn.awaiting_start);
        if unsettled || awaiting {
            session.stop_stale(&asking, kind, native_id).await;
        }
    }

    fn shell(&self, id: &str) -> Option<&Shell> {
        self.shells
            .iter()
            .find(|(shell, _)| shell == id)
            .map(|(_, shell)| shell)
    }

    fn shell_mut(&mut self, id: &str) -> Option<&mut Shell> {
        self.shells
            .iter_mut()
            .find(|(shell, _)| shell == id)
            .map(|(_, shell)| shell)
    }

    fn forget_shell(&mut self, id: &str) {
        self.shells.retain(|(shell, _)| shell != id);
        self.known_shells.retain(|(shell, ..)| shell != id);
    }

    /// `readShellOutput`.
    async fn read_shell(&mut self, session: &OcSession, id: &str, settled: bool) {
        let Some(shell) = self.shell(id) else {
            return;
        };
        let (cursor, output) = (shell.cursor, shell.output.clone());
        let directory = self
            .node(&shell.owner)
            .map(|node| lock(&node.state).directory.clone())
            .unwrap_or_default();
        if let Some((cursor, output)) =
            fetch_shell_output(session, id, &directory, cursor, output, settled).await
            && let Some(shell) = self.shell_mut(id)
        {
            shell.cursor = cursor;
            shell.output = output;
        }
    }

    /// `emitShell`.
    fn emit_shell(&mut self, id: &str, status: &str, exit: Option<i64>) {
        let Some(shell) = self.shell_mut(id) else {
            return;
        };
        shell.published = true;
        let (turn_id, tool_id, tool, output) = (
            shell.turn,
            shell.tool_id.clone(),
            shell.tool.clone(),
            shell.output.clone(),
        );
        let Some(turn_id) = turn_id else {
            self.emit_loose_shell(id, status, exit);
            return;
        };
        self.emit_detached(turn_id, |turn| {
            turn.emit_shell(&tool_id, &tool, id, status, &output, exit)
        });
    }

    fn emit_detached(&mut self, turn_id: u64, emit: impl FnOnce(&mut OcTurn) -> Vec<Event>) {
        if let Some(turn) = self.turns.get_mut(&turn_id) {
            let events = emit(&mut turn.oc);
            let root = turn.root;
            self.push(root, events);
        }
    }

    /// `stopShell`.
    pub(super) async fn stop_shell(&mut self, session: &OcSession, id: &str) -> bool {
        let Some(owner) = self
            .shell(id)
            .filter(|shell| shell.running)
            .map(|shell| shell.owner.clone())
        else {
            return true;
        };
        self.read_shell(session, id, true).await;
        let directory = self
            .node(&owner)
            .map(|node| lock(&node.state).directory.clone())
            .unwrap_or_default();
        if let Some(shell) = self.shell_mut(id) {
            shell.stopping = true;
        }
        let removed = tokio::time::timeout(
            opencode::INVENTORY_TIMEOUT,
            session.conn().call(
                reqwest::Method::DELETE,
                &format!("/api/shell/{id}"),
                &location(&directory),
                None,
            ),
        )
        .await;
        let removed = matches!(removed, Ok(Ok(_)));
        if let Some(shell) = self.shell_mut(id) {
            shell.stopping = false;
            if removed {
                shell.running = false;
            }
        }
        if !removed {
            return false;
        }
        if let Some(node) = self.node_mut(&owner) {
            node.stopped_children.insert(id.to_owned());
        }
        self.emit_shell(id, "interrupted", None);
        self.forget_shell(id);
        self.sync_ancestors(&owner);
        true
    }

    /// Running shells to poll: id, directory, cursor and output so far.
    pub(super) fn shell_snapshots(&self) -> Vec<(String, String, i64, String)> {
        self.shells
            .iter()
            .filter(|(_, shell)| shell.running)
            .map(|(id, shell)| {
                let directory = self
                    .node(&shell.owner)
                    .map(|node| lock(&node.state).directory.clone())
                    .unwrap_or_default();
                (id.clone(), directory, shell.cursor, shell.output.clone())
            })
            .collect()
    }

    /// A poll's new output, unless something else read past its cursor meanwhile.
    pub(super) fn grow_shell(&mut self, id: &str, from: i64, cursor: i64, output: String) {
        let Some(shell) = self.shell_mut(id) else {
            return;
        };
        if !shell.running || shell.cursor != from || cursor <= shell.cursor {
            return;
        }
        shell.cursor = cursor;
        shell.output = output;
        self.emit_shell(id, "running", None);
    }

    /// `awaitBackgroundTasks`: the task ids this thread is running or about to run.
    pub(super) fn await_tasks(
        &mut self,
        session_id: &str,
        task_ids: &[String],
        awaited: bool,
        needs_user_action: bool,
    ) -> Vec<String> {
        let sessions = self.sessions_of(session_id);
        let mut matched: Vec<String> = Vec::new();
        for id in task_ids {
            let known = match self.shell(id) {
                Some(shell) => shell.running && sessions.contains(&shell.owner),
                None => self.wake_launching(&sessions, id).is_some(),
            };
            if known && !matched.contains(id) {
                matched.push(id.clone());
            }
        }
        for id in &matched {
            if let Some(shell) = self.shell_mut(id) {
                shell.awaited = awaited;
                shell.needs_user_action = needs_user_action;
                let owner = shell.owner.clone();
                self.sync_ancestors(&owner);
                continue;
            }
            let Some((node, wake)) = self.wake_launching(&sessions, id) else {
                continue;
            };
            let marks = &mut self.nodes[node].wakes[wake].marks;
            for (set, on) in [
                (&mut marks.awaited, awaited),
                (&mut marks.needs_user_action, needs_user_action),
            ] {
                if on {
                    set.insert(id.clone());
                } else {
                    set.remove(id);
                }
            }
        }
        matched
    }

    /// `heldLaunch`: the held wake that launched a shell.
    fn held_launch(&self, sessions: &[String], id: &str) -> Option<(usize, usize)> {
        sessions.iter().find_map(|session| {
            let node = self.at(session)?;
            let wake = self.nodes[node].wakes.iter().position(|wake| {
                wake.events.iter().any(|event| {
                    event["type"] == "session.tool.success"
                        && left_running(&event["data"]).as_deref() == Some(id)
                })
            })?;
            Some((node, wake))
        })
    }

    /// `wakeLaunchingShell`.
    fn wake_launching(&self, sessions: &[String], id: &str) -> Option<(usize, usize)> {
        let (node, index) = self.held_launch(sessions, id)?;
        let wake = &self.nodes[node].wakes[index];
        let ended = wake.marks.ended.contains_key(id)
            || self
                .known_shells
                .iter()
                .any(|(shell, status, _)| shell == id && status != "running")
            || wake.events.iter().any(|event| {
                let item = &event["data"]["item"];
                event["type"] == "session.inbox.enqueued"
                    && item["type"] == "synthetic"
                    && item["payload"]["metadata"]["source"] == "shell"
                    && item["payload"]["metadata"]["shellID"] == id
            });
        (!ended).then_some((node, index))
    }

    /// `takeReports`: the queued reports, and whether every one is of work the user stopped.
    async fn take_reports(
        &mut self,
        session: &OcSession,
        session_id: &str,
    ) -> (Vec<Delivered>, bool) {
        let Some(node) = self.node_mut(session_id) else {
            return (Vec::new(), false);
        };
        let delivered = std::mem::take(&mut node.reports);
        let stopped = !delivered.is_empty()
            && delivered
                .iter()
                .all(|entry| node.stopped_children.contains(&entry.child_id));
        for entry in &delivered {
            node.stopped_children.remove(&entry.child_id);
        }
        if stopped {
            self.mark_unsettled(session_id);
            session
                .interrupt_native(session_id, opencode::INTERRUPT_TIMEOUT)
                .await;
        }
        (delivered, stopped)
    }

    /// `onWake`: OpenCode started a turn on its own, so T3 is asked for a run to show it in.
    async fn on_wake(&mut self, session: &OcSession, session_id: &str) {
        let (delivered, stopped) = self.take_reports(session, session_id).await;
        if stopped {
            return;
        }
        let Some(node) = self.node_mut(session_id) else {
            return;
        };
        let leading = node
            .external
            .iter()
            .find(|(_, _, leads)| *leads)
            .map(|(id, ..)| id.clone());
        for prompt in &mut node.external {
            prompt.2 = false;
        }
        let detail = delivered
            .iter()
            .map(|entry| entry.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        let after = delivered.last().map(|entry| entry.inbox_id.clone());
        let first = leading.or_else(|| delivered.first().map(|entry| entry.inbox_id.clone()));
        let reports: Vec<Report> = delivered.into_iter().map(|entry| entry.report).collect();
        let notification = background_work_notification(&reports).unwrap_or_else(|| {
            json!({"source": {"kind": "background_task"}, "outcome": "updated",
                "summary": "Background activity updated"})
        });
        let thread_id = node.app_thread_id.clone();
        let message_id = format!(
            "message:thread:{}:ordinal:0:{}",
            ids::enc(&thread_id),
            ids::uuid()
        );
        node.wakes.push(Wake {
            message_id: message_id.clone(),
            held: super::continuations::Held::default(),
            events: Vec::new(),
            running: true,
            after,
            first,
            children: Vec::new(),
            marks: WakeMarks::default(),
        });
        let text = if detail.is_empty() {
            "Background task completed."
        } else {
            detail.as_str()
        };
        let command = json!({
            "type": "message.dispatch",
            "commandId": format!("provider-continuation:{message_id}"),
            "threadId": thread_id,
            "messageId": message_id,
            "text": text,
            "notification": notification,
            "attachments": [],
            "dispatchMode": {"type": "queue_after_active"},
            "createdBy": "agent",
            "creationSource": "provider",
        });
        let root = node.root.unwrap_or_default();
        if let Some(offer) = node.wakes.last().map(|wake| wake.held.offer(command)) {
            self.offers.push((root, offer));
        }
    }

    /// `onReport`: what OpenCode tells its agent about background work that ended.
    async fn on_report(
        &mut self,
        session: &OcSession,
        session_id: &str,
        inbox_id: &str,
        payload: &Value,
    ) {
        let metadata = &payload["metadata"];
        let text = payload["text"].as_str().unwrap_or_default();
        let outcome = report_outcome(text_field(metadata, "state").as_deref());
        match metadata["source"].as_str() {
            Some("shell") => {
                self.on_shell_report(session, session_id, inbox_id, payload, outcome)
                    .await;
                return;
            }
            Some("subagent") => {}
            _ => {
                if jobs::is_image_report(metadata) {
                    self.image_report(session, session_id, text, metadata).await;
                }
                return;
            }
        }
        let Some(child_id) = text_field(metadata, "childID") else {
            return;
        };
        self.strays.remove(&child_id);
        let Some(node) = self.node(session_id) else {
            return;
        };
        let open: Vec<u64> = node
            .calls
            .iter()
            .copied()
            .filter(|call| {
                self.calls
                    .get(call)
                    .is_some_and(|call| call.child.as_deref() == Some(child_id.as_str()))
            })
            .collect();
        let output = subagent_output(text);
        let run_of = |id: &u64| self.calls.get(id).and_then(|call| call.run);
        let answer_of = |id: &u64| self.calls.get(id).and_then(|call| call.answer.clone());
        let mut started: Vec<(u64, i64)> = open
            .iter()
            .filter_map(|id| run_of(id).map(|run| (*id, run)))
            .collect();
        started.sort_by_key(|(_, run)| *run);
        // The report names only the child, and reports arrive in order. So it belongs to the
        // oldest open run, unless that run ended with a different text: then its own is lost.
        let next = started
            .iter()
            .find(|(id, _)| answer_of(id).is_none_or(|answer| answer == output))
            .copied();
        let written = next
            .filter(|(id, _)| answer_of(id).as_deref() == Some(output.as_str()))
            .map(|(_, run)| run);
        let call = if written.is_none() {
            open.first().copied()
        } else {
            next.map(|(id, _)| id)
        };
        let settled: Vec<u64> = match call.as_ref().and_then(run_of) {
            None => open.iter().copied().take(1).collect(),
            Some(run) => open
                .iter()
                .copied()
                .filter(|id| run_of(id) == Some(run))
                .collect(),
        };
        let lost: Vec<(u64, Option<String>)> = started
            .iter()
            .filter(|(_, run)| written.is_some_and(|written| *run < written))
            .map(|(id, _)| (*id, answer_of(id)))
            .collect();
        let label = call
            .and_then(|id| self.calls.get(&id))
            .and_then(|call| call.title.clone())
            .or_else(|| text_field(metadata, "description"));
        let child_thread_id = call
            .and_then(|id| self.calls.get(&id))
            .and_then(|call| call.child.as_deref())
            .and_then(|child| self.node(child))
            .map(|child| child.app_thread_id.clone());
        let status = if node.stopped_children.contains(&child_id) {
            "interrupted"
        } else {
            match outcome {
                "failed" => "failed",
                "cancelled" => "cancelled",
                _ => "completed",
            }
        };
        if let Some(node) = self.node_mut(session_id) {
            node.reports.push(Delivered {
                inbox_id: inbox_id.to_owned(),
                child_id,
                report: Report {
                    kind: "subagent",
                    label,
                    outcome,
                    child_thread_id,
                    exit_code: None,
                },
                text: text.to_owned(),
            });
        }
        for (id, answer) in lost {
            self.settle_call(session, id, "completed", answer);
        }
        for id in settled {
            self.settle_call(session, id, status, Some(output.clone()));
        }
    }

    async fn on_shell_report(
        &mut self,
        session: &OcSession,
        session_id: &str,
        inbox_id: &str,
        payload: &Value,
        outcome: &'static str,
    ) {
        let id = text_field(&payload["metadata"], "shellID");
        let shell = id.as_deref().and_then(|id| self.shell(id));
        if shell.is_some_and(|shell| shell.owner != session_id) {
            return;
        }
        let known = shell.is_some();
        let running = shell.is_some_and(|shell| shell.running);
        let stopping = shell.is_some_and(|shell| shell.stopping);
        let label = shell
            .map(|shell| shell.tool.command())
            .or_else(|| payload["description"].as_str().map(str::to_owned));
        if let Some(node) = self.node_mut(session_id) {
            node.reports.push(Delivered {
                inbox_id: inbox_id.to_owned(),
                child_id: id.clone().unwrap_or_else(|| inbox_id.to_owned()),
                report: Report {
                    kind: "command",
                    label,
                    outcome,
                    child_thread_id: None,
                    exit_code: None,
                },
                text: payload["text"].as_str().unwrap_or_default().to_owned(),
            });
        }
        let Some(id) = id else {
            return;
        };
        let by_outcome = match outcome {
            "failed" => "failed",
            "cancelled" => "interrupted",
            _ => "completed",
        };
        if !known {
            let told = self
                .known_shells
                .iter()
                .find(|(shell, ..)| *shell == id)
                .cloned();
            let exit = told.as_ref().and_then(|(_, _, exit)| *exit);
            // A known exit outranks the report, which says "completed" for a timeout.
            let status = match told {
                Some((_, status, exit)) if status != "running" => shell_status(&status, exit),
                _ => by_outcome,
            };
            if let Some((node, wake)) = self.held_launch(&self.sessions_of(session_id), &id) {
                self.nodes[node].wakes[wake]
                    .marks
                    .ended
                    .insert(id.clone(), (status, exit));
            }
        }
        if stopping {
            return;
        }
        if running {
            self.read_shell(session, &id, true).await;
            if let Some(shell) = self.shell_mut(&id) {
                shell.running = false;
            }
            self.emit_shell(&id, by_outcome, None);
        }
        self.forget_shell(&id);
    }

    /// `holderOf`: the session whose held wake owns what this one reports.
    fn holder_of(&self, session_id: &str) -> Option<String> {
        if let Some(node) = self.node(session_id) {
            return node
                .wakes
                .last()
                .is_some_and(|wake| wake.running)
                .then(|| session_id.to_owned());
        }
        let parent = self
            .announced
            .iter()
            .find(|(id, _)| id == session_id)
            .and_then(|(_, info)| info["parentID"].as_str())?;
        let holder = self.node(parent)?;
        (holder.active.is_none() && !holder.wakes.is_empty()).then(|| parent.to_owned())
    }

    /// `endExecution`: a pending steer starts another execution that owns this turn.
    pub(super) async fn end_execution(&mut self, session: &OcSession, session_id: &str, end: End) {
        let Some(turn) = self
            .active_turn(session_id)
            .and_then(|turn| self.turns.get_mut(&turn))
        else {
            return;
        };
        if end.0 == "completed"
            && (!turn.steers.is_empty() || Self::waits_for_goal(session, session_id))
        {
            turn.held_end = Some(end);
            return;
        }
        self.finish(session, session_id, &end.0, end.1, "reusable")
            .await;
    }

    /// `endIfSettled`.
    pub(super) async fn end_if_settled(&mut self, session: &OcSession, session_id: &str) {
        if session.goal_holds_turn(session_id) {
            return;
        }
        let end = self
            .active_turn(session_id)
            .and_then(|turn| self.turns.get(&turn))
            .filter(|turn| turn.steers.is_empty())
            .and_then(|turn| turn.held_end.clone());
        if let Some((status, failure)) = end {
            self.finish(session, session_id, &status, failure, "reusable")
                .await;
        }
    }

    /// `handleEvent`, then the roster update the event stream makes after each execution and
    /// inbox change.
    pub(super) async fn handle(&mut self, session: &OcSession, event: Value) {
        let kind = event["type"].as_str().unwrap_or_default().to_owned();
        let session_id = opencode::session_of_event(&event);
        self.handle_event(session, event, &kind, session_id.as_deref())
            .await;
        if kind == "session.execution.started"
            || is_execution_end(&kind)
            || matches!(
                kind.as_str(),
                "session.inbox.enqueued" | "session.inbox.delivered" | "session.inbox.cancelled"
            )
        {
            let known = session_id.filter(|session| self.node(session).is_some());
            if let Some(session_id) = known {
                self.sync_ancestors(&session_id);
            }
        }
    }

    async fn handle_event(
        &mut self,
        session: &OcSession,
        event: Value,
        kind: &str,
        session_id: Option<&str>,
    ) {
        let data = &event["data"];
        match kind {
            "shell.created" => {
                let info = &data["info"];
                let asking = text_field(&info["metadata"], "sessionID");
                if asking.is_some_and(|asking| self.owner_of(&asking).is_some()) {
                    let id = info["id"].as_str().unwrap_or_default().to_owned();
                    let status = info["status"].as_str().unwrap_or("running").to_owned();
                    self.known_shells.retain(|(shell, ..)| *shell != id);
                    self.known_shells.push((id, status, info["exit"].as_i64()));
                    if self.known_shells.len() > KNOWN_SHELLS {
                        self.known_shells.remove(0);
                    }
                }
                return;
            }
            "shell.exited" | "shell.deleted" => {
                self.on_shell_end(session, data, kind == "shell.deleted")
                    .await;
                return;
            }
            _ => {}
        }
        if let Some(id) = session_id.filter(|id| self.clearing.contains_key(*id)) {
            if is_execution_end(kind) {
                if let Some(cleared) = self.clearing.remove(id) {
                    let _ = cleared.send(());
                }
                return;
            }
            if kind == "session.execution.started" {
                return;
            }
        }
        if let Some(id) = session_id {
            if kind == "session.execution.started" {
                if let Some(node) = self.node(id) {
                    let mut state = lock(&node.state);
                    if state.unsettled {
                        // Executions are serial: a second start proves the unsettled run lost its end.
                        if state.unsettled_started {
                            state.unsettled = false;
                        } else {
                            state.unsettled_started = true;
                        }
                    }
                }
                self.busy.insert(id.to_owned());
                if let Some(start) = self.command_starts.remove(id) {
                    let _ = start.send(());
                }
            } else if is_execution_end(kind) {
                self.busy.remove(id);
            }
        }
        if kind == "session.created"
            && let Some(parent) = data["parentID"].as_str()
        {
            let child = data["sessionID"].as_str().unwrap_or_default().to_owned();
            if let Some(caller) = self.strays.get(parent).cloned() {
                self.strays.insert(child, caller);
                return;
            }
            if let Some(owner) = self.owner_of(parent) {
                self.owners.insert(child.clone(), owner);
                self.announced.push((child.clone(), data.clone()));
                if let Some(holder) = self.holder_of(parent)
                    && let Some(wake) = self
                        .node_mut(&holder)
                        .and_then(|node| node.wakes.last_mut())
                {
                    wake.children.push(child);
                }
            }
            return;
        }
        let holder = session_id.and_then(|id| self.holder_of(id));
        if let Some(holder) = holder {
            let ends = session_id == Some(holder.as_str()) && is_execution_end(kind);
            if let Some(wake) = self
                .node_mut(&holder)
                .and_then(|node| node.wakes.last_mut())
            {
                wake.events.push(event);
                if ends {
                    wake.running = false;
                }
            }
            return;
        }
        self.route(session, &event, kind, session_id, false).await;
    }

    async fn on_shell_end(&mut self, session: &OcSession, data: &Value, deleted: bool) {
        let id = data["id"].as_str().unwrap_or_default().to_owned();
        let status = if deleted {
            "killed".to_owned()
        } else {
            data["status"].as_str().unwrap_or("exited").to_owned()
        };
        let exit = data["exit"].as_i64();
        if let Some(known) = self
            .known_shells
            .iter_mut()
            .find(|(shell, ..)| *shell == id)
        {
            known.1.clone_from(&status);
            known.2 = exit;
        }
        let Some(owner) = self
            .shell(&id)
            .filter(|shell| shell.running && !shell.stopping)
            .map(|shell| shell.owner.clone())
        else {
            return;
        };
        if !deleted {
            self.read_shell(session, &id, true).await;
        }
        if let Some(shell) = self.shell_mut(&id) {
            shell.running = false;
        }
        self.emit_shell(&id, shell_status(&status, exit), exit);
        self.forget_shell(&id);
        self.sync_ancestors(&owner);
    }

    /// `route`.
    async fn route(
        &mut self,
        session: &OcSession,
        event: &Value,
        kind: &str,
        session_id: Option<&str>,
        held: bool,
    ) {
        let data = &event["data"];
        if !held
            && is_execution_end(kind)
            && let Some(node) = session_id.and_then(|id| self.node(id))
        {
            let mut state = lock(&node.state);
            if state.unsettled {
                state.unsettled = false;
                return;
            }
        }
        match kind {
            "permission.asked" => {
                self.on_asked(session, "permission", data).await;
                return;
            }
            "form.created" => {
                self.on_asked(session, "form", &data["form"]).await;
                return;
            }
            "permission.replied" | "form.replied" | "form.cancelled" => {
                let native_id = if kind == "permission.replied" {
                    data["requestID"].as_str()
                } else {
                    data["id"].as_str().or_else(|| data["formID"].as_str())
                }
                .unwrap_or_default();
                let answering = self
                    .pending
                    .iter()
                    .find(|entry| entry.native_id == native_id)
                    .is_none_or(|entry| entry.answering);
                if answering {
                    return;
                }
                let answered = kind == "form.replied"
                    || (kind == "permission.replied" && data["reply"] != "reject");
                let status = if answered { "resolved" } else { "cancelled" };
                self.settle_request(session, native_id, status);
                return;
            }
            _ => {}
        }
        let Some(id) = session_id.filter(|id| self.node(id).is_some()) else {
            return;
        };
        if kind == "rpc.opencode.goal.changed" {
            self.on_goal(session, id, data).await;
            return;
        }
        if kind == "session.model.selected" || kind == "session.step.started" {
            self.on_model(
                session,
                id,
                &data["model"],
                kind == "session.model.selected",
            );
        }
        let (subagent, active) = self
            .node(id)
            .map(|node| (node.subagent.is_some(), node.active))
            .unwrap_or_default();
        let inbox_id = data["inboxID"].as_str().unwrap_or_default();
        if kind == "session.inbox.enqueued" {
            if subagent
                && active.is_none()
                && let Some(sub) = self.node_mut(id).and_then(|node| node.subagent.as_mut())
            {
                sub.queued.get_or_insert_with(|| inbox_id.to_owned());
            }
            let item = &data["item"];
            if item["type"] == "synthetic" {
                self.on_report(session, id, inbox_id, &item["payload"])
                    .await;
                return;
            }
            if item["type"] == "user" && (active.is_none() || (held && !subagent)) {
                let text = item["payload"]["text"].as_str().unwrap_or_default();
                if let Some(node) = self.node_mut(id) {
                    if let Some(sub) = node.subagent.as_mut() {
                        sub.prompt.get_or_insert_with(|| text.to_owned());
                    } else if !inbox_id.starts_with("msg_t3_") {
                        // T3's own prompts can be admitted after a failed submit ended their turn.
                        let leads = !held && node.reports.is_empty();
                        node.external
                            .push((inbox_id.to_owned(), text.to_owned(), leads));
                    }
                }
                return;
            }
        }
        if kind == "session.inbox.cancelled" || kind == "session.inbox.delivered" {
            self.on_inbox_settled(session, id, inbox_id, kind == "session.inbox.delivered")
                .await;
            return;
        }
        let started = kind == "session.execution.started";
        let Some(turn_id) = active else {
            if !started {
                return;
            }
            if !subagent {
                self.on_wake(session, id).await;
                return;
            }
            if self.take_reports(session, id).await.1 {
                if let Some(sub) = self.node_mut(id).and_then(|node| node.subagent.as_mut()) {
                    sub.queued = None;
                }
                return;
            }
            self.start_child_turn(session, id);
            return;
        };
        if let Some(turn) = self.turns.get_mut(&turn_id)
            && turn.awaiting_start
        {
            if started {
                turn.awaiting_start = false;
            }
            return;
        }
        self.on_turn_event(session, id, turn_id, event, kind).await;
    }

    fn on_model(&mut self, session: &OcSession, id: &str, model: &Value, selected: bool) {
        let Some(node) = self.node_mut(id) else {
            return;
        };
        if selected {
            lock(&node.state).model = Some(model.clone());
        }
        if let Some(thread) =
            opencode::with_reported_model(&node.thread, model, &session.instance_id)
        {
            node.thread = thread;
            self.touch_thread(id, |_| {});
        }
    }

    async fn on_inbox_settled(
        &mut self,
        session: &OcSession,
        id: &str,
        inbox_id: &str,
        delivered: bool,
    ) {
        let Some(node) = self.node_mut(id) else {
            return;
        };
        let report = node
            .reports
            .iter()
            .position(|entry| entry.inbox_id == inbox_id)
            .map(|index| node.reports.remove(index));
        let external = node
            .external
            .iter()
            .position(|(prompt, ..)| prompt == inbox_id)
            .map(|index| node.external.remove(index));
        let Some(turn_id) = node.active else {
            return;
        };
        let Some(turn) = self.turns.get_mut(&turn_id) else {
            return;
        };
        if let Some(index) = turn.steers.iter().position(|steer| steer == inbox_id) {
            turn.steers.remove(index);
            turn.settled_inbox.insert(inbox_id.to_owned());
            if !delivered {
                self.end_if_settled(session, id).await;
            }
            return;
        }
        if !delivered {
            return;
        }
        let events = if let Some((_, text, _)) = external {
            turn.oc.external_prompt(inbox_id, &text)
        } else if let Some(report) = report {
            let notification = background_work_notification(&[report.report]).unwrap_or(json!({}));
            turn.oc.delivered_report(inbox_id, &notification)
        } else {
            return;
        };
        let root = turn.root;
        self.push(root, events);
    }

    /// `onTurnEvent`.
    async fn on_turn_event(
        &mut self,
        session: &OcSession,
        id: &str,
        turn_id: u64,
        event: &Value,
        kind: &str,
    ) {
        let data = &event["data"];
        let tool_id = data["id"].as_str().unwrap_or_default();
        match kind {
            "session.tool.input.started" if data["name"] == "subagent" => {
                // The turn's own mapping settles a retry and ignores the call.
                self.map_turn_event(turn_id, event);
                self.start_call(id, turn_id, tool_id);
                return;
            }
            "session.tool.called"
            | "session.tool.progress"
            | "session.tool.success"
            | "session.tool.failed" => {
                if let Some(call) = self.call_for_tool(id, tool_id) {
                    self.on_call_event(session, call, data, kind).await;
                    return;
                }
                if kind == "session.tool.progress" {
                    return;
                }
                if kind == "session.tool.success"
                    && let Some(shell_id) = left_running(data)
                    && let Some(tool) = self
                        .turns
                        .get_mut(&turn_id)
                        .and_then(|turn| turn.oc.take_shell_tool(tool_id))
                {
                    self.launch_shell(session, id, turn_id, tool_id, tool, &shell_id)
                        .await;
                    return;
                }
                if kind == "session.tool.success"
                    && let Some(shell_id) = text_field(&data["metadata"], "shellID")
                {
                    self.known_shells.retain(|(shell, ..)| *shell != shell_id);
                }
            }
            "session.step.ended" | "session.step.failed" => {
                if let Some(turn) = self.turns.get_mut(&turn_id) {
                    turn.oc.window = session.window_of(&turn.directory, &turn.model);
                }
            }
            "session.execution.started" => {
                if let Some(turn) = self.turns.get_mut(&turn_id) {
                    turn.held_end = None;
                }
                return;
            }
            "session.execution.succeeded" => {
                let interrupted = self
                    .turns
                    .get(&turn_id)
                    .is_some_and(|turn| turn.oc.interrupted);
                let status = if interrupted {
                    "interrupted"
                } else {
                    "completed"
                };
                self.end_execution(session, id, (status.to_owned(), None))
                    .await;
                return;
            }
            "session.execution.interrupted" => {
                self.end_execution(session, id, ("interrupted".to_owned(), None))
                    .await;
                return;
            }
            "session.execution.failed" => {
                let failure = adapter::error_failure(&data["error"], None);
                self.end_execution(session, id, ("failed".to_owned(), Some(failure)))
                    .await;
                return;
            }
            _ => {}
        }
        self.map_turn_event(turn_id, event);
        self.launch_images(id, turn_id);
        let has_usage = self
            .node(id)
            .is_some_and(|node| !node.thread["contextUsage"].is_null());
        if kind == "session.compaction.ended" && has_usage {
            self.touch_thread(id, |thread| thread["contextUsage"] = Value::Null);
        }
    }

    fn map_turn_event(&mut self, turn_id: u64, event: &Value) {
        if let Some(turn) = self.turns.get_mut(&turn_id) {
            let events = turn.oc.on_event(event);
            let root = turn.root;
            self.push(root, events);
        }
    }

    /// A subagent call's own tool events.
    async fn on_call_event(&mut self, session: &OcSession, id: u64, data: &Value, kind: &str) {
        let child_id = text_field(&data["metadata"], "sessionID");
        match kind {
            "session.tool.called" => {
                let input = &data["input"];
                if let Some(call) = self.calls.get_mut(&id) {
                    if let Some(prompt) = text_field(input, "prompt") {
                        call.prompt = prompt;
                    }
                    if let Some(title) = text_field(input, "description") {
                        call.title = Some(title);
                    }
                    call.agent = text_field(input, "agent");
                    if let Some(model) = text_field(input, "model") {
                        call.model = Some(model);
                    }
                    call.background = input["background"] == true;
                }
                self.emit_subagent(id);
            }
            "session.tool.progress" => {
                if let Some(child) = child_id {
                    self.attach(session, id, &child).await;
                }
            }
            "session.tool.success" => {
                if let Some(child) = child_id {
                    self.attach(session, id, &child).await;
                }
                // Background and joined-background calls return at launch; reports settle them.
                if data["metadata"]["status"] == "running" {
                    let Some(call) = self.calls.get_mut(&id).filter(|call| !call.background) else {
                        return;
                    };
                    call.background = true;
                    self.emit_subagent(id);
                    return;
                }
                let output = subagent_output(&adapter::text_of(&data["content"]));
                self.settle_call(session, id, "completed", Some(output));
            }
            _ => {
                let status = if data["error"]["type"] == "aborted" {
                    "interrupted"
                } else {
                    "failed"
                };
                let message = data["error"]["message"].as_str().map(str::to_owned);
                self.settle_call(session, id, status, message);
            }
        }
    }

    /// Attaches the child and, when OpenCode did not announce its rules, writes them.
    async fn attach(&mut self, session: &OcSession, id: u64, child: &str) {
        if let Some(state) = self.attach_child(session, id, child) {
            let (runtime, interaction) = self.modes_above(child);
            if let Some(top) = session.thread(&self.root_of(child)) {
                let granted = lock(&top).extra_roots.clone();
                lock(&state).extra_roots = granted;
            }
            let written = tokio::time::timeout(
                opencode::REQUEST_REPLY_TIMEOUT,
                session.write_rules(&state, &runtime, &interaction),
            )
            .await;
            if !matches!(written, Ok(Ok(()))) {
                eprintln!("opencode: could not write a subagent's rules");
            }
        }
    }

    /// The runtime and interaction mode of the thread above a session.
    pub(super) fn modes_above(&self, session_id: &str) -> (String, String) {
        let top = self.root_of(session_id);
        let modes = self
            .node(&top)
            .and_then(|node| node.root)
            .and_then(|root| self.roots.get(&root))
            .map(|root| &root.started.attempt["startedModes"]);
        let mode = |key: &str| {
            modes
                .and_then(|modes| modes[key].as_str())
                .unwrap_or_default()
                .to_owned()
        };
        (mode("runtimeMode"), mode("interactionMode"))
    }

    /// The running children of a thread's calls, whose rules follow the thread's.
    pub(super) fn running_children(&self, session_id: &str) -> Vec<Arc<Mutex<ThreadState>>> {
        self.running_calls(session_id)
            .iter()
            .filter_map(|call| self.calls.get(call)?.child.as_deref())
            .filter_map(|child| self.node(child))
            .map(|node| node.state.clone())
            .collect()
    }

    /// The state whose grants and rules an answer changes, and whether it is a subagent's.
    pub(super) fn asker(&self, entry: &Pending) -> Option<(String, Arc<Mutex<ThreadState>>, bool)> {
        let session_id = if self.node(&entry.session_id).is_some() {
            entry.session_id.clone()
        } else {
            self.owner_of(&entry.session_id)?
        };
        let node = self.node(&session_id)?;
        Some((session_id, node.state.clone(), node.subagent.is_some()))
    }

    async fn launch_shell(
        &mut self,
        session: &OcSession,
        id: &str,
        turn_id: u64,
        tool_id: &str,
        tool: ShellTool,
        shell_id: &str,
    ) {
        let marks = self.replaying.clone().unwrap_or_default();
        let told = self
            .known_shells
            .iter()
            .find(|(shell, ..)| shell == shell_id)
            .cloned();
        let ended = marks.ended.get(shell_id).copied();
        let running = ended.is_none()
            && told
                .as_ref()
                .is_none_or(|(_, status, _)| status == "running");
        self.shells.retain(|(shell, _)| shell != shell_id);
        self.shells.push((
            shell_id.to_owned(),
            Shell {
                owner: id.to_owned(),
                turn: Some(turn_id),
                tool_id: tool_id.to_owned(),
                tool,
                running,
                awaited: marks.awaited.contains(shell_id),
                needs_user_action: marks.needs_user_action.contains(shell_id),
                stopping: false,
                published: false,
                output: String::new(),
                cursor: 0,
            },
        ));
        self.read_shell(session, shell_id, !running).await;
        let told_exit = told.as_ref().and_then(|(_, _, exit)| *exit);
        let (status, exit) = match (running, ended, &told) {
            (true, _, _) => ("running", told_exit),
            (false, Some((status, exit)), _) => (status, exit.or(told_exit)),
            (false, None, Some((_, status, exit))) => (shell_status(status, *exit), *exit),
            (false, None, None) => ("failed", None),
        };
        self.emit_shell(shell_id, status, exit);
        if ended.is_some() {
            self.shells.retain(|(shell, _)| shell != shell_id);
        }
        self.sync_ancestors(id);
    }

    /// `replay`: what a held wake recorded, now that a run shows it.
    async fn replay(&mut self, session: &OcSession, wake: Wake) {
        self.replaying = Some(wake.marks);
        for event in wake.events {
            let kind = event["type"].as_str().unwrap_or_default().to_owned();
            let session_id = opencode::session_of_event(&event);
            self.route(session, &event, &kind, session_id.as_deref(), true)
                .await;
        }
        self.replaying = None;
    }

    async fn replay_and_sync(&mut self, session: &OcSession, session_id: &str, wake: Wake) {
        self.replay(session, wake).await;
        for below in self.sessions_of(session_id).iter().rev() {
            self.sync_roster(below);
        }
        self.sync_ancestors(session_id);
    }

    /// `takeRunningWake`: a user's prompt joins the execution OpenCode is running on its own.
    pub(super) async fn take_running_wake(&mut self, session: &OcSession, session_id: &str) {
        let wake = self.node_mut(session_id).and_then(|node| {
            if node.wakes.last().is_some_and(|wake| wake.running) {
                node.wakes.pop()
            } else {
                None
            }
        });
        if let Some(wake) = wake {
            self.replay_and_sync(session, session_id, wake).await;
        }
    }

    /// `runWake`: the continuation run plays the wake it was asked for.
    pub(super) async fn run_wake(
        &mut self,
        session: &OcSession,
        session_id: &str,
        message_id: &str,
    ) {
        let index = self.node(session_id).and_then(|node| {
            node.wakes
                .iter()
                .position(|wake| wake.message_id == message_id)
        });
        let Some(index) = index else {
            self.finish(session, session_id, "completed", None, "reusable")
                .await;
            return;
        };
        let Some(node) = self.node_mut(session_id) else {
            return;
        };
        let earlier: Vec<Wake> = node.wakes.drain(..index).collect();
        let wake = node.wakes.remove(0);
        self.discard_wakes(session_id, earlier);
        if let Some(turn) = self
            .active_turn(session_id)
            .and_then(|turn| self.turns.get_mut(&turn))
        {
            if wake.after.is_some() {
                turn.before = Some(wake.after.clone());
            }
            // Fork and rollback cut where its history begins.
            if let Some(first) = &wake.first {
                turn.oc.provider_turn["nativeTurnRef"] = adapter::native_ref(first, "weak");
            }
        }
        if wake.running
            && let Some(node) = self.node(session_id)
        {
            lock(&node.state).unsettled = false;
        }
        self.replay_and_sync(session, session_id, wake).await;
    }

    /// `discardWakes`: children only a dropped wake knew become strays to stop.
    fn discard_wakes(&mut self, caller: &str, wakes: Vec<Wake>) {
        let mut queue: Vec<String> = wakes.into_iter().flat_map(|wake| wake.children).collect();
        while let Some(child) = queue.pop() {
            let Some(index) = self.announced.iter().position(|(id, _)| *id == child) else {
                continue;
            };
            let (_, info) = self.announced.remove(index);
            self.owners.remove(&child);
            self.strays.insert(child.clone(), caller.to_owned());
            if let Some(parent) = info["parentID"].as_str()
                && let Some(node) = self.node_mut(parent)
            {
                node.stopped_children.insert(child.clone());
            }
            queue.extend(
                self.announced
                    .iter()
                    .filter(|(_, info)| info["parentID"] == child.as_str())
                    .map(|(id, _)| id.clone()),
            );
        }
    }

    pub(super) fn strays_of(&self, session_id: &str) -> Vec<String> {
        self.strays
            .iter()
            .filter(|(_, caller)| self.root_of(caller) == session_id)
            .map(|(child, _)| child.clone())
            .collect()
    }

    pub(super) fn forget_stray(&mut self, child: &str) {
        self.strays.remove(child);
    }

    /// The thread session whose newest root turn is this one, and whether it still runs.
    pub(super) fn thread_of_turn(&self, provider_turn_id: &str) -> Option<(String, Option<u64>)> {
        self.nodes
            .iter()
            .filter(|node| node.subagent.is_none())
            .find_map(|node| {
                let root = node.root?;
                (self.roots.get(&root)?.provider_turn_id == provider_turn_id)
                    .then(|| (node.session_id.clone(), node.active))
            })
    }

    /// A command settled the run while its turn still ran: the turn to stop, unless it already is.
    pub(super) fn stop_seen(&mut self, turn_id: u64) -> Option<String> {
        let root = self.roots.get_mut(&turn_id).filter(|root| !root.settled)?;
        root.stop_seen = true;
        let asked = self
            .turns
            .get(&turn_id)
            .is_some_and(|turn| turn.oc.interrupted);
        (!asked).then(|| root.provider_turn_id.clone())
    }

    /// `stopBackground`, its first half: shells stop, and the sessions to interrupt.
    pub(super) async fn begin_stop(&mut self, session: &OcSession, session_id: &str) -> Stop {
        let sessions = self.sessions_of(session_id);
        let shells: Vec<String> = self
            .shells
            .iter()
            .filter(|(_, shell)| shell.running && sessions.contains(&shell.owner))
            .map(|(id, _)| id.clone())
            .collect();
        for shell in shells {
            self.stop_shell(session, &shell).await;
        }
        let calls: Vec<u64> = self
            .running_calls(session_id)
            .into_iter()
            .filter(|call| self.calls.get(call).is_some_and(|call| call.background))
            .collect();
        // Ended subagent calls can run again to answer their own background reports.
        let follow_ups = sessions
            .iter()
            .filter(|caller| {
                self.busy.contains(*caller)
                    && self
                        .node(caller)
                        .and_then(|node| node.subagent.as_ref())
                        .and_then(|subagent| self.calls.get(&subagent.call))
                        .is_some_and(|call| !work_active(call.status))
            })
            .cloned()
            .collect();
        let mut children: Vec<(u64, Vec<String>)> = Vec::new();
        for id in calls {
            let Some(call) = self.calls.get(&id) else {
                continue;
            };
            let owner = call.owner.clone();
            // Child sessions are announced before call progress names them.
            let below = match &call.child {
                Some(child) => vec![child.clone()],
                None => self
                    .announced
                    .iter()
                    .filter(|(_, info)| info["parentID"] == owner.as_str())
                    .map(|(child, _)| child.clone())
                    .collect(),
            };
            if let Some(node) = self.node_mut(&owner) {
                node.stopped_children.extend(below.iter().cloned());
            }
            children.push((id, below));
        }
        Stop {
            children,
            follow_ups,
        }
    }

    /// `stopBackground`, its second half once the children answered.
    pub(super) async fn finish_stop(
        &mut self,
        session: &OcSession,
        session_id: &str,
        stop: Stop,
        unreached: &HashSet<String>,
    ) {
        for (call, children) in stop.children {
            if children.iter().any(|child| unreached.contains(child)) {
                continue;
            }
            self.settle_call(session, call, "interrupted", None);
        }
        for caller in self.sessions_of(session_id) {
            if let Some(node) = self.node_mut(&caller) {
                let reported: Vec<String> = node
                    .reports
                    .iter()
                    .map(|report| report.child_id.clone())
                    .collect();
                node.stopped_children.extend(reported);
            }
        }
        let wakes = self
            .node_mut(session_id)
            .map(|node| std::mem::take(&mut node.wakes))
            .unwrap_or_default();
        let running = wakes.iter().any(|wake| wake.running);
        self.discard_wakes(session_id, wakes);
        self.sync_ancestors(session_id);
        if running {
            self.mark_unsettled(session_id);
            session
                .interrupt_native(session_id, opencode::INTERRUPT_TIMEOUT)
                .await;
        }
    }

    /// The turn's own Stop, once OpenCode answered whether it interrupted anything.
    pub(super) async fn interrupted(
        &mut self,
        session: &OcSession,
        session_id: &str,
        turn_id: u64,
    ) -> Interrupted {
        if self.active_turn(session_id) != Some(turn_id) {
            return Interrupted::Done;
        }
        let Some(turn) = self.turns.get_mut(&turn_id) else {
            return Interrupted::Done;
        };
        let (held, unsent) = (turn.held_end.is_some(), turn.oc.unsent);
        if !held && !unsent {
            turn.oc.interrupted = false;
            return Interrupted::Idle;
        }
        if held {
            self.mark_unsettled(session_id);
        }
        self.finish(session, session_id, "interrupted", None, "reusable")
            .await;
        if held {
            Interrupted::Retract
        } else {
            Interrupted::Done
        }
    }

    /// `false` when the turn already ended.
    pub(super) fn set_interrupted(
        &mut self,
        session_id: &str,
        turn_id: u64,
        interrupted: bool,
    ) -> bool {
        let turn = self.turn_mut(session_id, turn_id);
        let running = turn.is_some();
        if let Some(turn) = turn {
            turn.interrupted = interrupted;
        }
        running
    }

    /// Accepts a steer into the running turn; `false` when it already reached OpenCode.
    pub(super) fn begin_steer(
        &mut self,
        provider_turn_id: &str,
        message_id: &str,
    ) -> Option<Steer> {
        let (session_id, active) = self.thread_of_turn(provider_turn_id)?;
        let turn = self
            .turns
            .get_mut(&active?)
            .filter(|turn| !turn.oc.interrupted)?;
        let inbox_id = format!("msg_t3_steer_{session_id}:{message_id}");
        let fresh = !turn.settled_inbox.contains(&inbox_id);
        if fresh && !turn.steers.contains(&inbox_id) {
            turn.steers.push(inbox_id.clone());
        }
        let directory = turn.directory.clone();
        if let Some(node) = self.node(&session_id) {
            lock(&node.state)
                .stranded_steers
                .retain(|id| *id != inbox_id);
        }
        Some(Steer {
            session_id,
            turn_id: active?,
            inbox_id,
            directory,
            fresh,
        })
    }

    pub(super) fn steerable(&mut self, steer: &Steer) -> bool {
        self.turn_mut(&steer.session_id, steer.turn_id)
            .is_some_and(|turn| !turn.interrupted)
    }

    /// Takes back a steer that did not go out; `stranded` when OpenCode may still hold it.
    pub(super) async fn drop_steer(&mut self, session: &OcSession, steer: &Steer, stranded: bool) {
        if let Some(turn) = self.turns.get_mut(&steer.turn_id) {
            turn.steers.retain(|id| *id != steer.inbox_id);
            if turn.oc.interrupted && turn.held_end.is_some() {
                turn.held_end = Some(("interrupted".to_owned(), None));
            }
        }
        if let Some(node) = self.node(&steer.session_id) {
            let mut state = lock(&node.state);
            state.stranded_steers.retain(|id| *id != steer.inbox_id);
            if stranded {
                state.stranded_steers.push(steer.inbox_id.clone());
            }
        }
        if self.active_turn(&steer.session_id) == Some(steer.turn_id) {
            self.end_if_settled(session, &steer.session_id).await;
        }
    }

    /// `unloadThread`: forgets an idle thread and its subagents; `false` while it owes work.
    pub(super) fn unload(&mut self, session_id: &str) -> Option<Vec<String>> {
        let Some(node) = self.node(session_id) else {
            return Some(Vec::new());
        };
        if node.active.is_some() || self.has_background(session_id) {
            return None;
        }
        let children: Vec<String> = self
            .owners
            .iter()
            .filter(|(_, owner)| *owner == session_id)
            .map(|(child, _)| child.clone())
            .collect();
        self.owners.retain(|_, owner| owner != session_id);
        self.nodes
            .retain(|node| node.session_id != session_id && !children.contains(&node.session_id));
        self.images
            .retain(|(_, job)| job.owner != session_id && !children.contains(&job.owner));
        self.collect();
        Some(children)
    }

    /// `failAll`: the stream is gone for good, so every turn, call and wake ends with it.
    pub(super) async fn fail_all(&mut self, session: &OcSession, message: &str) {
        let sessions: Vec<String> = self
            .nodes
            .iter()
            .map(|node| node.session_id.clone())
            .collect();
        for id in &sessions {
            let failure = super::cursor_adapter::failure(message, "transport_error", None);
            self.finish(session, id, "failed", Some(failure), "broken")
                .await;
        }
        for id in &sessions {
            for call in self.running_calls(id) {
                self.settle_call(session, call, "failed", None);
            }
            if let Some(node) = self.node_mut(id) {
                node.wakes.clear();
                node.reports.clear();
            }
        }
        self.fail_images(session, message).await;
        for id in &sessions {
            self.sync_ancestors(id);
        }
    }

    /// Whether a lost stream left anything to look up (`reconcile`).
    pub(super) fn needs_reconcile(&self) -> bool {
        !self.busy.is_empty()
            || !self.strays.is_empty()
            || self.nodes.iter().any(|node| {
                node.active.is_some()
                    || lock(&node.state).unsettled
                    || (node.subagent.is_none() && self.has_background(&node.session_id))
            })
    }

    /// `reconcile`, before the histories are read: what OpenCode no longer runs is not busy.
    /// Returns the running sessions, deepest first, with where each turn's history begins.
    pub(super) fn begin_reconcile(&mut self, active: &HashSet<String>) -> Vec<Recover> {
        self.busy.retain(|id| active.contains(id));
        self.strays.retain(|id, _| active.contains(id));
        for node in &self.nodes {
            let mut state = lock(&node.state);
            if state.unsettled && !active.contains(&node.session_id) {
                state.unsettled_started = true;
            }
        }
        let mut running: Vec<(usize, Recover)> = self
            .nodes
            .iter()
            .filter_map(|node| {
                let turn_id = node.active?;
                let turn = self.turns.get(&turn_id)?;
                let prompt = turn.oc.provider_turn["nativeTurnRef"]["nativeId"]
                    .as_str()
                    .filter(|id| id.starts_with("msg_"))
                    .map(str::to_owned);
                let start = match (&turn.before, prompt) {
                    (Some(before), _) => Some(before.clone()),
                    (None, Some(prompt)) => Some(Some(prompt)),
                    (None, None) => None,
                };
                Some((
                    self.calls_above(&node.session_id).len(),
                    Recover {
                        session_id: node.session_id.clone(),
                        turn_id,
                        start,
                    },
                ))
            })
            .collect();
        running.sort_by_key(|(depth, _)| std::cmp::Reverse(*depth));
        for (_, recover) in &running {
            if let Some(turn) = self.turns.get_mut(&recover.turn_id) {
                turn.oc.missed_events = true;
            }
        }
        running.into_iter().map(|(_, recover)| recover).collect()
    }

    /// `backfill`, then the end the turn missed. `history` is newest first; `None` when the
    /// session no longer exists.
    pub(super) async fn recover(
        &mut self,
        session: &OcSession,
        recover: &Recover,
        history: Option<Vec<Value>>,
        active: &HashSet<String>,
    ) {
        let id = recover.session_id.as_str();
        if self.active_turn(id) != Some(recover.turn_id) {
            return;
        }
        let Some(history) = history else {
            self.busy.remove(id);
            self.finish(session, id, "interrupted", None, "broken")
                .await;
            return;
        };
        let outcome = self.backfill(recover, &history);
        self.launch_images(id, recover.turn_id);
        if self.active_turn(id) != Some(recover.turn_id) {
            return;
        }
        let Some(turn) = self.turns.get_mut(&recover.turn_id) else {
            return;
        };
        if active.contains(id) {
            turn.held_end = None;
            return;
        }
        let end = match outcome.as_deref() {
            Some("succeeded") if !turn.oc.interrupted => ("completed".to_owned(), None),
            Some("failed") => (
                "failed".to_owned(),
                Some(super::cursor_adapter::failure(
                    "OpenCode ended the turn with an error while T3 Code was reconnecting.",
                    "provider_error",
                    None,
                )),
            ),
            _ => ("interrupted".to_owned(), None),
        };
        self.end_execution(session, id, end).await;
    }

    fn backfill(&mut self, recover: &Recover, history: &[Value]) -> Option<String> {
        let start = recover.start.as_ref()?;
        let turn = self.turns.get_mut(&recover.turn_id)?;
        // Without this turn's start in history, all retrieved messages are older.
        let found = match start {
            None => true,
            Some(start) => history
                .last()
                .is_some_and(|message| message["id"] == start.as_str()),
        };
        if !found {
            return None;
        }
        let recent = match &turn.before {
            Some(Some(_)) => &history[..history.len().saturating_sub(1)],
            _ => history,
        };
        for message in recent {
            let id = message["id"].as_str().unwrap_or_default();
            if message["type"] == "user" && turn.steers.iter().any(|steer| steer == id) {
                turn.steers.retain(|steer| steer != id);
                turn.settled_inbox.insert(id.to_owned());
            }
        }
        let mut events: Vec<Event> = Vec::new();
        if let Some(assistant) = recent.iter().find(|message| message["type"] == "assistant") {
            events.extend(
                turn.oc
                    .backfill_retry(assistant, crate::time::now_ms() as f64),
            );
        }
        for message in recent
            .iter()
            .rev()
            .filter(|message| message["type"] == "assistant")
        {
            events.extend(turn.oc.backfill_message(message));
        }
        let root = turn.root;
        self.push(root, events);
        recent
            .iter()
            .find(|message| message["type"] == "idle")
            .map(|idle| idle["outcome"].as_str().unwrap_or_default().to_owned())
    }

    /// `reconcile`, once every running turn was looked up: background work OpenCode lost ends.
    pub(super) fn end_lost_background(
        &mut self,
        session: &OcSession,
        active: &HashSet<String>,
        roots: &[String],
    ) {
        for id in roots {
            for call in self.running_calls(id) {
                let alive = self
                    .calls
                    .get(&call)
                    .and_then(|call| call.child.as_ref())
                    .is_some_and(|child| active.contains(child));
                if !alive {
                    self.settle_call(
                        session,
                        call,
                        "interrupted",
                        Some(LOST_BACKGROUND.to_owned()),
                    );
                }
            }
            let sessions = self.sessions_of(id);
            for below in &sessions {
                let wakes = self
                    .node_mut(below)
                    .map(|node| {
                        node.reports.clear();
                        std::mem::take(&mut node.wakes)
                    })
                    .unwrap_or_default();
                self.discard_wakes(below, wakes);
            }
            for below in sessions.iter().rev() {
                self.sync_roster(below);
            }
        }
    }

    /// Thread sessions with background work, for [`Self::end_lost_background`].
    pub(super) fn background_roots(&self) -> Vec<String> {
        self.nodes
            .iter()
            .filter(|node| node.subagent.is_none() && self.has_background(&node.session_id))
            .map(|node| node.session_id.clone())
            .collect()
    }

    /// Resolves once the session's staged revert was cleared.
    pub(super) fn watch_clear(&mut self, session_id: &str) -> oneshot::Receiver<()> {
        let (tx, rx) = oneshot::channel();
        self.clearing.insert(session_id.to_owned(), tx);
        rx
    }

    pub(super) fn forget_clear(&mut self, session_id: &str) {
        self.clearing.remove(session_id);
    }

    /// Whether a session's history can be cut or copied. Background reports can wake a session
    /// into history being cut, so a rollback waits for them too.
    pub(super) fn quiet(&self, session_id: &str, cutting: bool) -> Quiet {
        let Some(node) = self.node(session_id) else {
            return Quiet::Unknown;
        };
        // A stopped turn whose end was lost with the stream stays active here, so OpenCode's own
        // list decides whether it still runs.
        let stopped = node
            .active
            .filter(|turn| self.turns.get(turn).is_some_and(|turn| turn.oc.interrupted));
        let running = node.active.is_some() || self.busy.contains(session_id);
        if (stopped.is_none() && running) || (cutting && self.has_background(session_id)) {
            return Quiet::Busy;
        }
        match stopped {
            Some(turn) => Quiet::Stopped(turn),
            None if lock(&node.state).unsettled => Quiet::Unknown,
            None => Quiet::Yes,
        }
    }

    /// OpenCode reported a stopped run idle: its end may still arrive, and any later start is a
    /// new run's.
    pub(super) fn mark_ended(&self, session_id: &str) {
        if let Some(node) = self.node(session_id) {
            let mut state = lock(&node.state);
            state.unsettled = true;
            state.unsettled_started = true;
        }
    }

    /// The thread's newest root turn, running or not.
    pub(super) fn newest_turn(&self, session_id: &str) -> Option<u64> {
        self.node(session_id)?.root
    }

    pub(super) fn any_active(&self) -> bool {
        self.nodes.iter().any(|node| node.active.is_some())
    }

    /// A gap in the stream may have started a pending prompt unseen, so none may set a later
    /// wake's boundary.
    pub(super) fn forget_leads(&mut self) {
        for node in &mut self.nodes {
            for prompt in &mut node.external {
                prompt.2 = false;
            }
        }
    }

    pub(super) fn is_owned(&self, session_id: &str) -> bool {
        self.owner_of(session_id).is_some()
    }

    /// Requests open in OpenCode after a reconnect are shown; ones it no longer lists settle.
    pub(super) async fn sync_requests(
        &mut self,
        session: &OcSession,
        listed: &HashMap<String, (Vec<Value>, Vec<Value>)>,
        known: &HashSet<String>,
    ) {
        for (permissions, forms) in listed.values() {
            for (kind, requests) in [("permission", permissions), ("form", forms)] {
                for request in requests {
                    let id = request["id"].as_str().unwrap_or_default();
                    if known.contains(id) {
                        continue;
                    }
                    self.on_asked(session, kind, request).await;
                }
            }
        }
        let lost: Vec<String> = self
            .pending
            .iter()
            .filter(|entry| {
                !listed
                    .get(&entry.session_id)
                    .is_some_and(|(permissions, forms)| {
                        permissions
                            .iter()
                            .chain(forms)
                            .any(|request| request["id"] == entry.native_id.as_str())
                    })
            })
            .map(|entry| entry.native_id.clone())
            .collect();
        for native_id in lost {
            self.settle_request(session, &native_id, "cancelled");
        }
    }
}

/// A running turn a reconnect looks up: `start` is the message its history begins after or at,
/// `Some(None)` when it begins the session, and `None` when unknown.
pub(super) struct Recover {
    pub(super) session_id: String,
    pub(super) turn_id: u64,
    pub(super) start: Option<Option<String>>,
}

/// Background work a user's Stop ends: each call with its children, and children answering reports.
pub(super) struct Stop {
    pub(super) children: Vec<(u64, Vec<String>)>,
    pub(super) follow_ups: Vec<String>,
}

/// Whether nothing writes to a session's history.
pub(super) enum Quiet {
    Yes,
    Busy,
    /// Only OpenCode knows.
    Unknown,
    /// A stopped turn whose end never arrived.
    Stopped(u64),
}

/// What a Stop OpenCode had nothing to interrupt for found.
pub(super) enum Interrupted {
    Done,
    /// The turn ended between steers; those OpenCode still holds are taken back.
    Retract,
    /// The turn runs, but OpenCode had nothing to stop.
    Idle,
}

pub(super) struct Steer {
    pub(super) session_id: String,
    pub(super) turn_id: u64,
    pub(super) inbox_id: String,
    pub(super) directory: String,
    /// `false` once OpenCode took this steer.
    pub(super) fresh: bool,
}

fn terminal(status: &str) -> &'static str {
    match status {
        "completed" => "completed",
        "failed" => "failed",
        _ => "interrupted",
    }
}

/// The turn-item status of a shell OpenCode reports ended.
fn shell_status(status: &str, exit: Option<i64>) -> &'static str {
    if status == "killed" {
        "interrupted"
    } else if exit == Some(0) {
        "completed"
    } else {
        "failed"
    }
}

fn child_root_node(oc: &OcTurn, status: &str, completed_at: Option<&str>) -> Value {
    json!({
        "id": oc.ctx.root_node_id,
        "threadId": oc.ctx.thread_id,
        "runId": null,
        "parentNodeId": null,
        "rootNodeId": oc.ctx.root_node_id,
        "kind": "root_turn",
        "status": status,
        "countsForRun": false,
        "providerThreadId": oc.ctx.provider_thread_id,
        "providerTurnId": oc.provider_turn_id(),
        "nativeItemRef": oc.provider_turn["nativeTurnRef"],
        "runtimeRequestId": null,
        "checkpointScopeId": null,
        "startedAt": oc.provider_turn["startedAt"],
        "completedAt": completed_at,
    })
}

/// `fetchShellOutput`: the shell's output past `cursor`, its last 256 KiB kept.
pub(super) async fn fetch_shell_output(
    session: &OcSession,
    id: &str,
    directory: &str,
    mut cursor: i64,
    mut output: String,
    settled: bool,
) -> Option<(i64, String)> {
    let read = async {
        for _ in 0..if settled { 5 } else { 4 } {
            let (from, limit) = (cursor.to_string(), SHELL_PAGE.to_string());
            let page = session
                .conn()
                .get(
                    &format!("/api/shell/{id}/output"),
                    &[
                        ("location[directory]", directory),
                        ("cursor", &from),
                        ("limit", &limit),
                    ],
                )
                .await
                .ok()?;
            let page = page.get("data").cloned().unwrap_or(page);
            output.push_str(page["output"].as_str().unwrap_or_default());
            if output.len() > SHELL_OUTPUT_MAX {
                let mut start = output.len() - SHELL_OUTPUT_MAX;
                while !output.is_char_boundary(start) {
                    start += 1;
                }
                output.drain(..start);
            }
            let previous = cursor;
            cursor = page["cursor"].as_i64().unwrap_or(cursor);
            let size = page["size"].as_i64().unwrap_or(cursor);
            if cursor >= size || cursor <= previous {
                break;
            }
            if settled && size - cursor > SHELL_OUTPUT_MAX as i64 {
                cursor = size - SHELL_OUTPUT_MAX as i64;
                output.clear();
            }
        }
        Some((cursor, output))
    };
    tokio::time::timeout(opencode::INVENTORY_TIMEOUT, read)
        .await
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subagent_output_strips_only_a_whole_wrapper() {
        assert_eq!(
            subagent_output("<subagent id=\"a\">\nDone\n</subagent>\n"),
            "Done"
        );
        assert_eq!(subagent_output("Done"), "Done");
        assert_eq!(
            subagent_output("<subagents>\nx\n</subagent>"),
            "<subagents>\nx\n</subagent>"
        );
    }
}
