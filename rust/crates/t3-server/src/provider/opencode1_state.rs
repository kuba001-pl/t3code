//! OpenCode 1.x session state (`packages/provider-opencode/src/server/adapter.ts`): the threads of
//! one provider session, their turns, the subagents they launched, and the events each step
//! publishes. It does no I/O: `opencode1.rs` holds the lock for one step at a time and makes the
//! requests between them.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::watch;

use super::cursor_adapter::failure;
use super::opencode_adapter::{self as adapter, Ctx, DRIVER, OcTurn, Pending, native_ref};
use super::opencode_runs::RunOutput;
use super::{Engine, Started};
use crate::orchestration::commands::canonical_provider_thread;
use crate::orchestration::ids;
use crate::orchestration::sink::Event;
use crate::time::{format_iso, now_iso};

/// Something that happens once.
#[derive(Clone)]
pub(super) struct Signal(Arc<watch::Sender<bool>>);

impl Signal {
    pub fn new() -> Self {
        Self(Arc::new(watch::Sender::new(false)))
    }

    pub fn fire(&self) {
        self.0.send_replace(true);
    }

    pub fn fired(&self) -> bool {
        *self.0.borrow()
    }

    pub async fn wait(&self) {
        let _ = self.0.subscribe().wait_for(|fired| *fired).await;
    }

    pub fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

fn rule(permission: &str, pattern: &str, action: &str) -> Value {
    json!({"permission": permission, "pattern": pattern, "action": action})
}

const RESTRICTED: [&str; 7] = [
    "bash",
    "edit",
    "webfetch",
    "websearch",
    "codesearch",
    "external_directory",
    "doom_loop",
];

/// `openCodePermissionRules`. OpenCode has no OS sandbox, so the rules carry the whole policy; the
/// last matching rule wins.
pub(super) fn permission_rules(
    runtime_mode: &str,
    extra_roots: &[String],
    disabled_skills: &[String],
) -> Vec<Value> {
    let mut rules = if runtime_mode == "full-access" {
        // Task children copy only external_directory and deny rules before their first tool call.
        vec![
            rule("*", "*", "allow"),
            rule("external_directory", "*", "allow"),
        ]
    } else {
        // Children first inherit only denies, so those lead and the overrides follow.
        let mut rules = Vec::new();
        for action in ["deny", "ask"] {
            rules.push(rule("*", "*", action));
            rules.extend(RESTRICTED.map(|permission| rule(permission, "*", action)));
        }
        rules.extend(
            [
                "question",
                "read",
                "glob",
                "grep",
                "lsp",
                "todowrite",
                "task",
                "skill",
            ]
            .map(|permission| rule(permission, "*", "allow")),
        );
        rules.push(rule("read", "*.env", "ask"));
        rules.push(rule("read", "*.env.*", "ask"));
        rules.push(rule("read", "*.env.example", "allow"));
        if runtime_mode == "auto-accept-edits" {
            rules.push(rule("edit", "*", "allow"));
        }
        // The thread's other folders count as workspace; `edit` still decides whether writes ask.
        rules.extend(
            super::opencode::granted_folders(extra_roots)
                .map(|folder| rule("external_directory", &folder, "allow")),
        );
        rules
    };
    rules.extend(
        disabled_skills
            .iter()
            .map(|name| rule("skill", name, "deny")),
    );
    rules
}

/// `OPENCODE_CHILD_RULES_MARKER`: parts the parent rules T3 wrote into a child from its own.
fn child_rules_marker() -> Value {
    rule("t3code/child-rules", "*", "ask")
}

/// `OPENCODE_POLICY_DENIES`: what a child T3 wrote before the marker existed got from its parent.
fn policy_denies() -> Vec<Value> {
    let mut rules = vec![rule("*", "*", "deny")];
    rules.extend(RESTRICTED.map(|permission| rule(permission, "*", "deny")));
    rules.push(rule("read", "*.env", "deny"));
    rules.push(rule("read", "*.env.*", "deny"));
    rules
}

fn same_rule(left: &Value, right: &Value) -> bool {
    ["permission", "pattern", "action"]
        .iter()
        .all(|key| left[*key] == right[*key])
}

pub(super) fn same_rules(left: &[Value], right: &[Value]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(left, right)| same_rule(left, right))
}

/// `openCodeChildPermissionRules`: the parent's policy, then only the child's own denies, since
/// anything else could widen it.
fn child_rules(parent: &[Value], child: &[Value], previous_parent: &[Value]) -> Vec<Value> {
    let marker = child_rules_marker();
    let marked = child.iter().rposition(|entry| same_rule(entry, &marker));
    let inherited: Vec<&Value> = parent
        .iter()
        .filter(|entry| entry["permission"] == "external_directory" || entry["action"] == "deny")
        .chain(previous_parent.iter().filter(|_| marked.is_none()))
        .collect();
    let own = child[marked.map_or(0, |at| at + 1)..]
        .iter()
        .filter(|entry| {
            entry["action"] == "deny" && !inherited.iter().any(|known| same_rule(known, entry))
        });
    parent
        .iter()
        .chain(std::iter::once(&marker))
        .chain(own)
        .cloned()
        .collect()
}

fn text_of(record: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        record[*key]
            .as_str()
            .filter(|text| !text.trim().is_empty())
            .map(str::to_owned)
    })
}

/// `dateTimeFromEpoch`.
fn epoch(value: &Value) -> Option<String> {
    value.as_f64().map(|ms| format_iso(ms as i64))
}

fn count(value: &Value) -> i64 {
    value.as_f64().unwrap_or(0.0) as i64
}

/// `openCodeErrorMessage`.
fn error_message(error: &Value) -> String {
    if !error.is_object() {
        return "OpenCode session failed without an error payload.".to_owned();
    }
    let data = &error["data"];
    adapter::readable_error(
        text_of(data, &["message"]).as_deref(),
        data["statusCode"].as_i64(),
        text_of(data, &["responseBody"]).as_deref(),
    )
    .unwrap_or_else(|| error["name"].as_str().unwrap_or_default().to_owned())
}

/// `toolStatus`.
fn tool_status(part: &Value) -> &'static str {
    let state = &part["state"];
    let tool = part["tool"].as_str().unwrap_or_default();
    match state["status"].as_str() {
        Some("running") => "running",
        Some("completed") if adapter::command_failed(tool, &state["metadata"]) => "failed",
        Some("completed") => "completed",
        // Stop marks in-flight tools this way; OpenCode's own UI shows them as cancelled.
        Some("error")
            if state["metadata"]["interrupted"] == true
                || state["error"] == "Tool execution aborted"
                || (tool == "task" && state["error"] == "Task cancelled") =>
        {
            "interrupted"
        }
        Some("error") => "failed",
        _ => "pending",
    }
}

fn tool_output(part: &Value) -> Option<&str> {
    let state = &part["state"];
    match state["status"].as_str() {
        Some("completed") => state["output"].as_str(),
        Some("error") => state["error"].as_str(),
        _ => None,
    }
}

fn tool_title(part: &Value) -> Option<&str> {
    let state = &part["state"];
    matches!(state["status"].as_str(), Some("running" | "completed"))
        .then(|| state["title"].as_str())
        .flatten()
}

fn tool_times(part: &Value, now: &str) -> (String, Option<String>) {
    let state = &part["state"];
    let ended = matches!(state["status"].as_str(), Some("completed" | "error"));
    (
        epoch(&state["time"]["start"]).unwrap_or_else(|| now.to_owned()),
        ended.then(|| epoch(&state["time"]["end"]).unwrap_or_else(|| now.to_owned())),
    )
}

/// `toolModel`.
fn tool_model(part: &Value) -> Option<String> {
    let model = &part["state"]["metadata"]["model"];
    let provider = text_of(model, &["providerID", "providerId"])?;
    let id = text_of(model, &["modelID", "modelId", "id"])?;
    Some(format!("{provider}/{id}"))
}

/// `openCodeQuestionId`.
fn question_id(index: usize, question: &Value) -> String {
    let mut slug = String::new();
    let header = question["header"].as_str().unwrap_or_default();
    for character in header.trim().to_lowercase().chars() {
        if character.is_ascii_lowercase()
            || character.is_ascii_digit()
            || matches!(character, '_' | '-')
        {
            slug.push(character);
        } else if !slug.ends_with('\u{0}') {
            slug.push('\u{0}');
        }
    }
    if slug.is_empty() {
        format!("question-{index}")
    } else {
        format!("question-{index}-{}", slug.replace('\u{0}', "-"))
    }
}

/// `requestQuestions`.
fn request_questions(request: &Value) -> Vec<Value> {
    let trimmed = |value: &Value| {
        value
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    request["questions"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(index, question)| {
            let header = trimmed(&question["header"]);
            let fallback = || format!("Question {}", index + 1);
            let options: Vec<Value> = question["options"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|option| {
                    let label = trimmed(&option["label"]).unwrap_or_else(|| "Option".to_owned());
                    let description =
                        trimmed(&option["description"]).unwrap_or_else(|| label.clone());
                    json!({"label": label, "description": description})
                })
                .collect();
            let mut shown = json!({
                "id": question_id(index, question),
                "header": header.clone().unwrap_or_else(fallback),
                "question": trimmed(&question["question"]).or(header).unwrap_or_else(fallback),
                "options": options,
            });
            if let Some(multiple) = question["multiple"].as_bool() {
                shown["multiSelect"] = json!(multiple);
            }
            if let Some(custom) = question["custom"].as_bool() {
                shown["allowCustomAnswer"] = json!(custom);
            }
            shown
        })
        .collect()
}

/// `toOpenCodeQuestionAnswers`.
pub(super) fn question_answers(
    request: &Value,
    answers: &serde_json::Map<String, Value>,
) -> Vec<Value> {
    request["questions"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(index, question)| {
            let named = |key: &str| answers.get(key).filter(|answer| !answer.is_null());
            let raw = named(&question_id(index, question))
                .or_else(|| named(question["header"].as_str()?))
                .or_else(|| named(question["question"].as_str()?));
            match raw {
                Some(Value::Array(values)) => {
                    json!(values.iter().filter(|v| v.is_string()).collect::<Vec<_>>())
                }
                Some(Value::String(text)) if !text.trim().is_empty() => json!([text]),
                _ => json!([]),
            }
        })
        .collect()
}

/// `idAllocator.derive.subagentThread`.
fn child_thread_id(session_id: &str) -> String {
    let legacy = format!(
        "thread:provider:{DRIVER}:native-thread:{}",
        ids::enc(session_id)
    );
    let digest: String = Sha256::digest(legacy.as_bytes())
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("thread:subagent:{digest}")
}

/// `sessionWorkEventSessionId`: the session whose work an event is part of.
pub(super) fn work_session(event: &Value) -> Option<&str> {
    let properties = &event["properties"];
    match event["type"].as_str()? {
        "message.part.updated" => properties["part"]["sessionID"].as_str(),
        "message.updated" | "message.part.delta" | "todo.updated" | "session.compacted"
        | "session.status" | "session.idle" | "session.error" | "permission.asked"
        | "question.asked" => properties["sessionID"].as_str(),
        _ => None,
    }
}

fn is_user_message(event: &Value) -> bool {
    event["type"] == "message.updated" && event["properties"]["info"]["role"] == "user"
}

/// `OpenCodeStepUsage`: input, output, reasoning, cache read, cache write.
type Tokens = [i64; 5];

fn tokens_of(part: &Value) -> Tokens {
    let tokens = &part["tokens"];
    [
        count(&tokens["input"]),
        count(&tokens["output"]),
        count(&tokens["reasoning"]),
        count(&tokens["cache"]["read"]),
        count(&tokens["cache"]["write"]),
    ]
}

#[derive(Clone, Copy, PartialEq)]
enum Ownership {
    Owned,
    Other,
    Unknown,
}

/// `OpenCodeTurnTokenUsageAccumulator`.
#[derive(Default)]
struct Usage {
    parts: HashSet<String>,
    prompts: HashSet<String>,
    owners: HashMap<String, Ownership>,
    unresolved: HashMap<String, Vec<(String, Tokens)>>,
    total: Tokens,
    subagents: bool,
    missed: bool,
    last_step: Option<Tokens>,
}

impl Usage {
    /// False when the step was counted before.
    fn add(&mut self, id: &str, tokens: Tokens) -> bool {
        if !self.parts.insert(id.to_owned()) {
            return false;
        }
        for (total, step) in self.total.iter_mut().zip(tokens) {
            *total += step;
        }
        self.last_step = Some(tokens);
        true
    }

    /// The step of an assistant message counts once its parent is known to be this turn's prompt;
    /// true when that settled a step.
    fn assistant(&mut self, message: &Value) -> bool {
        let id = message["id"].as_str().unwrap_or_default();
        let parent = message["parentID"].as_str().filter(|id| !id.is_empty());
        let ownership = match (self.owners.get(id), parent) {
            (Some(known), _) if *known != Ownership::Unknown => *known,
            (_, None) => Ownership::Unknown,
            (_, Some(parent)) if self.prompts.contains(parent) => Ownership::Owned,
            _ => Ownership::Other,
        };
        self.owners.insert(id.to_owned(), ownership);
        if ownership == Ownership::Unknown {
            return false;
        }
        let steps = self.unresolved.remove(id);
        let settled = ownership == Ownership::Owned && steps.is_some();
        for (part, tokens) in steps.into_iter().flatten().filter(|_| settled) {
            self.add(&part, tokens);
        }
        settled
    }

    /// True when the step counts and was not seen before.
    fn step(&mut self, part: &Value, message_known: bool) -> bool {
        let id = part["id"].as_str().unwrap_or_default();
        let message = part["messageID"].as_str().unwrap_or_default();
        match self.owners.get(message) {
            Some(Ownership::Owned) => return self.add(id, tokens_of(part)),
            Some(Ownership::Other) => {}
            None if message_known => {}
            _ => {
                let steps = self.unresolved.entry(message.to_owned()).or_default();
                steps.retain(|(known, _)| known != id);
                steps.push((id.to_owned(), tokens_of(part)));
            }
        }
        false
    }

    fn turn_usage(&self, status: &str) -> Value {
        let mut usage = json!({"usageScope": "main_agent", "usageStatus": "unavailable"});
        if !self.parts.is_empty() {
            let [input, output, reasoning, read, write] = self.total;
            let complete = status == "completed" && !self.missed && self.unresolved.is_empty();
            usage["usageStatus"] = json!(if complete { "complete" } else { "partial" });
            usage["inputTokens"] = json!(input + read + write);
            usage["cachedInputTokens"] = json!(read);
            usage["cacheCreationTokens"] = json!(write);
            usage["outputTokens"] = json!(output + reasoning);
            usage["reasoningTokens"] = json!(reasoning);
        }
        usage["hasSubagents"] = json!(self.subagents);
        usage
    }

    /// `openCodeContextUsage`: the last step's prompt and output are what the next one starts from.
    fn context(&self, window: Option<i64>, at: &str) -> Option<Value> {
        let [input, output, reasoning, read, write] = self.last_step?;
        let input = input + read + write;
        Some(json!({
            "usedTokens": input + output,
            "maxTokens": window,
            "inputTokens": input,
            "cachedInputTokens": read,
            "outputTokens": output,
            "reasoningOutputTokens": reasoning,
            "updatedAt": at,
        }))
    }
}

/// A text or reasoning part, whose deltas arrive separately.
struct Part {
    id: String,
    message_id: String,
    reasoning: bool,
    /// Ignored or synthetic text is OpenCode's own.
    hidden: bool,
    text: String,
    started_at: Option<String>,
    ended_at: Option<String>,
}

/// What the event stream says about a prompt on its way.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Heard {
    Accepted,
    AssistantCompleted,
    Idle,
    UserMessage,
}

/// Where a prompt stands between its request and the events that prove OpenCode took it.
pub(super) struct Admission {
    pub generation: u64,
    pub pending: bool,
    pub message_id: Option<String>,
    accepted: bool,
    observed: bool,
    idle: bool,
    /// An earlier attempt may have reached OpenCode.
    pub uncertain: bool,
    status_sequence: u64,
    reconciling: Option<u64>,
    pub settled: Signal,
    /// Cancels the request; gone once it was answered.
    pub abort: Option<Signal>,
}

impl Admission {
    fn done(generation: u64) -> Self {
        Self {
            generation,
            pending: false,
            message_id: None,
            accepted: true,
            observed: true,
            idle: false,
            uncertain: false,
            status_sequence: 0,
            reconciling: None,
            settled: Signal::new(),
            abort: None,
        }
    }

    fn sending(generation: u64, message_id: String) -> Self {
        Self {
            pending: true,
            message_id: Some(message_id),
            accepted: false,
            observed: false,
            abort: Some(Signal::new()),
            ..Self::done(generation)
        }
    }

    /// `advanceOpenCodePromptAdmission`: whether an idle seen meanwhile must be checked against
    /// OpenCode's own status.
    fn advance(&mut self, heard: Heard) -> bool {
        if !self.pending {
            return false;
        }
        match heard {
            Heard::AssistantCompleted => {
                (self.accepted, self.observed, self.pending) = (true, true, false);
                return false;
            }
            Heard::Idle => {
                self.idle = true;
                return false;
            }
            Heard::Accepted => self.accepted = true,
            Heard::UserMessage => self.observed = true,
        }
        if !self.accepted || !self.observed {
            return false;
        }
        if !self.idle {
            self.pending = false;
        }
        self.idle
    }
}

/// `ActiveOpenCodeTurn`.
pub(super) struct Turn {
    oc: OcTurn,
    pub root: bool,
    pub session_id: String,
    /// The root turn whose run records this turn's events.
    run: u64,
    app_thread: Value,
    pub selection: Value,
    pub runtime_mode: String,
    pub interaction_mode: String,
    usage: Usage,
    parts: Vec<Part>,
    /// The tool of each call, for the permission that names it.
    tools: HashMap<String, String>,
    mcp_servers: Option<Vec<String>>,
    user_message_id: Option<String>,
    /// The root prompt until its request goes out.
    unsent: Option<String>,
    pub admission: Admission,
    prior_wake_prompts: HashSet<String>,
    /// Fires once the wake this turn waits behind went idle.
    pub prior_wake: Option<Signal>,
    pub interrupted: bool,
    pub finalized: bool,
    /// Its own prompt is still unanswered.
    starting: bool,
    overflow: Option<Value>,
}

impl Turn {
    pub fn model(&self) -> &str {
        self.selection["model"].as_str().unwrap_or_default()
    }
}

/// `OpenCodeSubagentContext`.
struct Subagent {
    item_id: String,
    parent: String,
    turn: u64,
    prompt: String,
    title: Option<String>,
    started_at: String,
    child: Option<String>,
    model: Option<String>,
    result: Option<String>,
    /// A background task call returns at launch; held until its child session stops.
    launch: Option<Value>,
}

/// `OpenCodeWake`: root work OpenCode began with no T3 turn, held until a run takes it.
pub(super) struct Wake {
    pub id: u64,
    pub events: Vec<Value>,
    /// A user message alone can be a late update; only a busy session is work worth a run.
    pub offered: bool,
    cancelling: bool,
    /// Whether it turned out to run.
    pub admission: Arc<watch::Sender<Option<bool>>>,
    pub settled: Signal,
}

/// `OpenCodeThreadState`.
pub(super) struct Thread {
    pub session_id: String,
    pub record: Value,
    app_thread: Value,
    pub active: Option<u64>,
    run: Option<u64>,
    last_status: Option<String>,
    /// Message ids to whether the user wrote them.
    roles: HashMap<String, bool>,
    user_messages: HashSet<String>,
    /// The subagent that runs in this session.
    subagent: Option<usize>,
    /// `None` for a child resumed after a restart, whose next ordinal OpenCode's history tells.
    next_ordinal: Option<i64>,
    next_generation: u64,
    pub wake: Option<Wake>,
    /// `record` has the head of a superseded turn, which was never stored.
    unsaved_head: bool,
    pub permission: Vec<Value>,
    /// Parent rules last written into this child's `permission`.
    inherited: Vec<Value>,
    /// The model the session's last turn ran on.
    pub compaction_model: Option<String>,
}

/// How a turn ends (`finalizeTurn`).
pub(super) struct Ending {
    turn: u64,
    status: &'static str,
    failure: Option<Value>,
    broken: bool,
    /// OpenCode never took the turn's prompt, so its run ends as one that could not start.
    refused: bool,
    /// The run moved to another attempt, which now writes the provider thread.
    pub superseded: bool,
    last_error: Option<String>,
    completed_at: String,
    /// The model whose context window the turn's usage names.
    pub model: String,
    /// Whether the window is worth a catalog read; otherwise only a known one is used.
    pub reads_window: bool,
}

/// What an idle session means for its turn.
pub(super) enum Idle {
    /// The turn's own work has not run yet.
    Held,
    /// No turn ran in it.
    Quiet,
    /// The turn ends; `settles` when what it launched settles with it.
    Ends {
        turn: u64,
        status: &'static str,
        settles: bool,
    },
}

/// A child session a task call named, before its rules are written.
pub(super) struct Attach {
    subagent: usize,
    pub session_id: String,
    pub runtime_mode: String,
}

/// What an event asks of the session besides its state change.
#[derive(Default)]
pub(super) struct Next {
    pub route: bool,
    /// The app thread that needs a run for a wake OpenCode started, its session and that wake.
    pub offer: Option<(String, String, u64)>,
}

#[derive(Default)]
pub(super) struct State {
    thread_id: String,
    pub instance_id: String,
    pub provider_session_id: String,
    pub threads: Vec<Thread>,
    pub turns: HashMap<u64, Turn>,
    pub runs: HashMap<u64, RunOutput>,
    /// The newest run, which records the session's own events.
    pub current: Option<u64>,
    subagents: Vec<Subagent>,
    /// Sessions below a known one, to the session whose thread shows their requests.
    owners: HashMap<String, String>,
    pub busy: HashSet<String>,
    /// Children a background task launched that did not report busy yet.
    unstarted: HashSet<String>,
    /// How sessions with no projected turn ended.
    errors: HashMap<String, &'static str>,
    pub pending: Vec<Pending>,
    settled_requests: HashSet<String>,
    routing: HashSet<String>,
    /// Why no further turn can run (`nativeStreamFailure`).
    pub failure: Option<Value>,
    pub closing: bool,
    connected: bool,
    session: Value,
    next: u64,
    /// Session records go out ahead of the events of the same step, as Node persists them.
    first: Vec<Event>,
    out: Vec<(u64, Event)>,
}

/// What a root turn starts with.
pub(super) struct Begin {
    pub started: Started,
    /// The native thread's own provider thread id, until a run after its fork resumes it.
    pub own_thread_id: Option<String>,
    pub provider_turn: Value,
    pub ctx: Ctx,
    pub app_thread: Value,
    pub selection: Value,
    pub runtime_mode: String,
    pub interaction_mode: String,
    pub continuation: bool,
    pub compaction: bool,
    pub message_id: Option<String>,
}

impl State {
    pub fn new(thread_id: &str, session: Value) -> Self {
        let text = |key: &str| session[key].as_str().unwrap_or_default().to_owned();
        Self {
            thread_id: thread_id.to_owned(),
            instance_id: text("providerInstanceId"),
            provider_session_id: text("id"),
            session,
            ..Self::default()
        }
    }

    pub fn session_record(&self) -> Value {
        self.session.clone()
    }

    pub fn thread(&self, session_id: &str) -> Option<&Thread> {
        self.threads
            .iter()
            .find(|thread| thread.session_id == session_id)
    }

    pub fn thread_mut(&mut self, session_id: &str) -> Option<&mut Thread> {
        self.threads
            .iter_mut()
            .find(|thread| thread.session_id == session_id)
    }

    pub fn active(&self, session_id: &str) -> Option<u64> {
        self.thread(session_id)?.active
    }

    /// `turnIsLive`.
    pub fn is_live(&self, turn: u64) -> bool {
        self.turns.get(&turn).is_some_and(|state| {
            self.active(&state.session_id) == Some(turn) && !state.finalized && !state.interrupted
        })
    }

    pub fn any_active(&self) -> bool {
        self.threads.iter().any(|thread| thread.active.is_some())
    }

    /// `hasPendingBackgroundWork`.
    pub fn has_background_work(&self) -> bool {
        !self.busy.is_empty()
            || self
                .threads
                .iter()
                .any(|thread| thread.wake.as_ref().is_some_and(|wake| wake.offered))
    }

    fn id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    /// The session that called the subagent running in this one.
    fn parent(&self, session_id: &str) -> Option<&Subagent> {
        self.subagents.get(self.thread(session_id)?.subagent?)
    }

    pub fn root_of(&self, session_id: &str) -> String {
        let mut current = session_id;
        while let Some(subagent) = self.parent(current) {
            current = &subagent.parent;
        }
        current.to_owned()
    }

    pub fn known_owner(&self, session_id: &str) -> Option<String> {
        self.thread(session_id)
            .map(|thread| thread.session_id.clone())
            .or_else(|| self.owners.get(session_id).cloned())
    }

    /// Hands what this step produced to the commit queue of each event's run; what belongs to no
    /// run is returned.
    pub fn flush(&mut self, engine: &Arc<Engine>) -> Vec<Event> {
        let mut loose = Vec::new();
        let first = std::mem::take(&mut self.first);
        if !first.is_empty() {
            match self.current.and_then(|run| self.runs.get_mut(&run)) {
                Some(run) => run.emit(engine, first),
                None => loose = first,
            }
        }
        let mut batch: Vec<Event> = Vec::new();
        let mut current = None;
        for (run, event) in std::mem::take(&mut self.out) {
            if current != Some(run) {
                self.emit(engine, current, std::mem::take(&mut batch));
                current = Some(run);
            }
            batch.push(event);
        }
        self.emit(engine, current, batch);
        loose
    }

    fn emit(&mut self, engine: &Arc<Engine>, run: Option<u64>, batch: Vec<Event>) {
        if let Some(run) = run.and_then(|run| self.runs.get_mut(&run)) {
            run.emit(engine, batch);
        }
    }

    /// Queues a turn's events, dropping nodes the ingestor already holds.
    fn push(&mut self, turn: u64, events: Vec<Event>) {
        if let Some(turn) = self.turns.get_mut(&turn) {
            let run = turn.run;
            let events = turn.oc.stored(events);
            self.out
                .extend(events.into_iter().map(|event| (run, event)));
        }
    }

    /// `updateProviderSession`.
    pub fn set_session(&mut self, status: &str, last_error: Option<&str>) {
        self.session["status"] = json!(status);
        self.session["lastError"] = json!(last_error);
        self.session["updatedAt"] = json!(now_iso());
        self.first.push(
            Event::new(
                &self.thread_id,
                "provider-session.updated",
                &now_iso(),
                self.session.clone(),
            )
            .driver(Some(DRIVER))
            .instance(Some(&self.instance_id)),
        );
    }

    /// `updateProviderThread`.
    fn touch_thread(&mut self, session_id: &str, change: impl FnOnce(&mut Value)) {
        let Some(thread) = self.thread_mut(session_id) else {
            return;
        };
        change(&mut thread.record);
        thread.record["updatedAt"] = json!(now_iso());
        let Some(run) = thread.run else { return };
        let record = thread.record.clone();
        self.push_thread(run, record);
    }

    fn push_thread(&mut self, run: u64, record: Value) {
        let Some(output) = self.runs.get(&run) else {
            return;
        };
        let app_thread_id = record["appThreadId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let event = output
            .started
            .tag(Event::new(
                &app_thread_id,
                "provider-thread.updated",
                &now_iso(),
                canonical_provider_thread(record),
            ))
            .driver(Some(DRIVER));
        self.out.push((run, event));
    }

    /// `registerThread`.
    pub fn register(&mut self, native: &Value, record: Value) {
        let session_id = native["id"].as_str().unwrap_or_default();
        let permission = native["permission"].as_array().cloned();
        if let Some(thread) = self.thread_mut(session_id) {
            thread.record = record;
            if let Some(permission) = permission {
                thread.permission = permission;
            }
            return;
        }
        let subagent = self
            .subagents
            .iter()
            .rposition(|subagent| subagent.child.as_deref() == Some(session_id));
        let inherited = subagent
            .and_then(|at| self.thread(&self.subagents[at].parent))
            .map(|thread| thread.permission.clone())
            .unwrap_or_default();
        self.threads.push(Thread {
            session_id: session_id.to_owned(),
            record,
            app_thread: Value::Null,
            active: None,
            run: None,
            last_status: None,
            roles: HashMap::new(),
            user_messages: HashSet::new(),
            subagent,
            next_ordinal: Some(1),
            next_generation: 1,
            wake: None,
            unsaved_head: false,
            permission: permission.unwrap_or_default(),
            inherited,
            compaction_model: None,
        });
    }

    /// `applyPermissionRules`: the sessions whose rules differ from the policy's, with the rules
    /// each needs. OpenCode copies parent rules into a child only at creation.
    pub fn rule_changes(&self, session_id: &str, rules: &[Value]) -> Vec<(String, Vec<Value>)> {
        let mut changes = Vec::new();
        let mut waiting = vec![session_id.to_owned()];
        while let Some(target) = waiting.pop() {
            if let Some(thread) = self.thread(&target) {
                let wanted = if thread.subagent.is_none() {
                    rules.to_vec()
                } else {
                    child_rules(rules, &thread.permission, &thread.inherited)
                };
                changes.push((target.clone(), wanted));
            }
            waiting.extend(
                self.threads
                    .iter()
                    .filter(|thread| {
                        self.parent(&thread.session_id)
                            .is_some_and(|subagent| subagent.parent == target)
                    })
                    .map(|thread| thread.session_id.clone()),
            );
        }
        changes
    }

    pub fn rules_written(&mut self, session_id: &str, permission: Vec<Value>, parent: &[Value]) {
        if let Some(thread) = self.thread_mut(session_id) {
            thread.permission = permission;
            if thread.subagent.is_some() {
                thread.inherited = parent.to_vec();
            }
        }
    }

    /// Installs a root turn: `startTurn` up to the replay of the wake it takes over.
    pub fn begin(&mut self, session_id: &str, begin: Begin) -> (u64, Option<Wake>) {
        let id = self.id();
        let provider_turn_id = begin.provider_turn["id"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let ordinal = begin.started.run["ordinal"].clone();
        let mut record = begin.started.provider_thread.clone();
        if let Some(own) = &begin.own_thread_id {
            record["id"] = json!(own);
            // A fork's record is the adapter's own, which always names these.
            if record.get("goal").is_none() {
                record["goal"] = Value::Null;
            }
            if record.get("pendingBackgroundTasks").is_none() {
                record["pendingBackgroundTasks"] = json!([]);
            }
            if record.get("nativeMetadata").is_none() {
                record["nativeMetadata"] = Value::Null;
            }
        }
        self.runs
            .insert(id, RunOutput::new(begin.started, provider_turn_id));
        self.current = Some(id);
        let mut wake = None;
        let mut generation = 0;
        if let Some(thread) = self.thread_mut(session_id) {
            wake = thread.wake.take();
            if std::mem::take(&mut thread.unsaved_head) {
                record["nativeConversationHeadRef"] =
                    thread.record["nativeConversationHeadRef"].take();
            }
            thread.record = record;
            thread.app_thread = begin.app_thread.clone();
            thread.active = Some(id);
            thread.run = Some(id);
            generation = thread.next_generation;
            thread.next_generation += 1;
        }
        let mut admission = match (&begin.message_id, begin.compaction) {
            (Some(message), false) => Admission::sending(generation, message.clone()),
            _ => Admission::done(generation),
        };
        admission.observed = false;
        if begin.compaction {
            admission.message_id.clone_from(&begin.message_id);
            admission.abort = Some(Signal::new());
        }
        let mut turn = Turn {
            oc: OcTurn::new(begin.ctx, begin.provider_turn, None),
            root: true,
            session_id: session_id.to_owned(),
            run: id,
            app_thread: begin.app_thread,
            selection: begin.selection,
            runtime_mode: begin.runtime_mode,
            interaction_mode: begin.interaction_mode,
            usage: Usage::default(),
            parts: Vec::new(),
            tools: HashMap::new(),
            mcp_servers: None,
            user_message_id: None,
            unsent: begin.message_id.clone().filter(|_| !begin.compaction),
            admission,
            prior_wake_prompts: HashSet::new(),
            prior_wake: None,
            interrupted: false,
            finalized: false,
            starting: !begin.continuation,
            overflow: None,
        };
        turn.usage.prompts.extend(begin.message_id);
        if !begin.continuation
            && let Some(wake) = &wake
        {
            turn.prior_wake = Some(wake.settled.clone());
            turn.prior_wake_prompts = wake
                .events
                .iter()
                .filter(|event| {
                    is_user_message(event) && event["properties"]["sessionID"] == session_id
                })
                .filter_map(|event| event["properties"]["info"]["id"].as_str())
                .map(str::to_owned)
                .collect();
        }
        let opening = turn.oc.running_event();
        self.turns.insert(id, turn);
        self.push(id, vec![opening]);
        self.touch_thread(session_id, |record| {
            record["status"] = json!("active");
            if record["firstRunOrdinal"].is_null() {
                record["firstRunOrdinal"] = ordinal.clone();
            }
            record["lastRunOrdinal"] = ordinal;
        });
        self.set_session("running", None);
        self.collect();
        (id, wake)
    }

    /// Forgets ended turns and runs nothing reports into any more.
    fn collect(&mut self) {
        let turns: HashSet<u64> = self
            .threads
            .iter()
            .filter_map(|thread| thread.active)
            .chain(
                self.subagents
                    .iter()
                    .filter(|subagent| subagent.launch.is_some())
                    .map(|subagent| subagent.turn),
            )
            .collect();
        self.turns.retain(|id, _| turns.contains(id));
        let runs: HashSet<u64> = self
            .threads
            .iter()
            .filter_map(|thread| thread.run)
            .chain(self.turns.values().map(|turn| turn.run))
            .chain(self.current)
            .collect();
        self.runs.retain(|id, _| runs.contains(id));
    }

    /// `emitProviderTurn`.
    fn emit_provider_turn(
        &mut self,
        id: u64,
        status: &str,
        completed_at: Option<&str>,
        window: Option<i64>,
        dropped: bool,
    ) {
        let Some(turn) = self.turns.get(&id) else {
            return;
        };
        let mut record = turn.oc.provider_turn.clone();
        if let Some(message) = &turn.user_message_id {
            record["nativeTurnRef"] = native_ref(message, "weak");
        }
        record["status"] = json!(status);
        record["completedAt"] = json!(completed_at);
        if dropped {
            record["promptDropped"] = json!(true);
        }
        if let Some(at) = completed_at {
            record["turnTokenUsage"] = turn.usage.turn_usage(status);
            if let Some(context) = turn.usage.context(window, at) {
                record["tokenUsage"] = context;
            }
        }
        let node_id = turn.oc.ctx.root_node_id.clone();
        let event = turn.oc.event("provider-turn.updated", &node_id, record);
        let session_id = turn.session_id.clone();
        self.push(id, vec![event]);
        if let Some(thread) = self.thread_mut(&session_id) {
            thread.last_status = Some(status.to_owned());
        }
    }

    /// `emitTextPart`.
    fn emit_text(&mut self, id: u64, part_id: &str, force: bool) {
        let Some(turn) = self.turns.get_mut(&id) else {
            return;
        };
        let Some(part) = turn.parts.iter().rfind(|part| part.id == part_id) else {
            return;
        };
        if part.hidden || part.text.is_empty() {
            return;
        }
        let now = now_iso();
        let completed = force || part.ended_at.is_some();
        let started_at = part.started_at.clone().unwrap_or_else(|| now.clone());
        let completed_at = completed.then(|| part.ended_at.clone().unwrap_or_else(|| now.clone()));
        let status = if completed { "completed" } else { "running" };
        let kind = if part.reasoning {
            "reasoning"
        } else {
            "assistant_message"
        };
        let node_id = ids::provider_node(DRIVER, part_id);
        let mut events =
            vec![
                turn.oc
                    .node(part_id, kind, status, &started_at, completed_at.as_deref()),
            ];
        let mut item =
            turn.oc
                .item_base(part_id, status, &started_at, completed_at.as_deref(), &now);
        item.insert("type".into(), json!(kind));
        if !part.reasoning {
            let message_id = ids::provider_message(DRIVER, part_id);
            item.insert("messageId".into(), json!(message_id));
            events.push(turn.oc.event(
                "message.updated",
                &node_id,
                json!({
                    "createdBy": "agent",
                    "creationSource": "provider",
                    "id": message_id,
                    "threadId": turn.oc.ctx.thread_id,
                    "runId": turn.oc.ctx.run_id,
                    "nodeId": node_id,
                    "role": "assistant",
                    "text": part.text,
                    "attachments": [],
                    "streaming": !completed,
                    "createdAt": started_at,
                    "updatedAt": now,
                }),
            ));
        }
        item.insert("text".into(), json!(part.text));
        item.insert("streaming".into(), json!(!completed));
        events.push(
            turn.oc
                .event("turn-item.updated", &node_id, Value::Object(item)),
        );
        self.push(id, events);
    }

    /// The servers a tool name can come from, unless this turn asked already.
    pub fn needs_mcp_servers(&self, id: u64, part: &Value) -> bool {
        let name = part["tool"].as_str().unwrap_or_default();
        !is_native_tool(name)
            && name.contains('_')
            && !matches!(name.to_lowercase().as_str(), "task" | "question")
            && self
                .turns
                .get(&id)
                .is_some_and(|turn| turn.mcp_servers.is_none())
    }

    pub fn set_mcp_servers(&mut self, id: u64, names: Vec<String>) {
        if let Some(turn) = self.turns.get_mut(&id) {
            turn.mcp_servers = Some(names);
        }
    }

    /// `emitToolPart`.
    fn emit_tool(&mut self, id: u64, part: &Value) {
        let Some(turn) = self.turns.get_mut(&id) else {
            return;
        };
        let name = part["tool"].as_str().unwrap_or_default();
        let part_id = part["id"].as_str().unwrap_or_default();
        let now = now_iso();
        let status = tool_status(part);
        let (started_at, completed_at) = tool_times(part, &now);
        let state = &part["state"];
        let done = state["status"] == "completed";
        let output = tool_output(part);
        let empty = Vec::new();
        let files = state["attachments"]
            .as_array()
            .filter(|_| done)
            .unwrap_or(&empty);
        let title = tool_title(part);
        let matching: Vec<(&String, String)> = turn
            .mcp_servers
            .iter()
            .flatten()
            .filter(|_| !is_native_tool(name))
            .map(|server| (server, format!("{}_", tool_prefix(server))))
            .filter(|(_, prefix)| name.starts_with(prefix.as_str()))
            .collect();
        let presentation = match matching.as_slice() {
            [(server, prefix)] => super::claude_adapter::mcp_tool_presentation(
                Some(&format!("mcp__{server}__{}", &name[prefix.len()..])),
                &json!({"display_name": title.filter(|title| *title != name)}),
            ),
            _ => Value::Null,
        };
        let is_mcp = !matching.is_empty();
        let mut base =
            turn.oc
                .item_base(part_id, status, &started_at, completed_at.as_deref(), &now);
        base.insert("title".into(), json!(title));
        let item = if is_mcp {
            base.insert("type".into(), json!("dynamic_tool"));
            if let Value::Object(fields) = presentation {
                base.extend(fields);
            }
            base.insert("toolName".into(), json!(name));
            base.insert("input".into(), state["input"].clone());
            if let Some(output) = adapter::tool_output(output, files) {
                base.insert("output".into(), output);
            }
            Value::Object(base)
        } else {
            let metadata = if done {
                &state["metadata"]
            } else {
                &Value::Null
            };
            adapter::tool_item(base, name, &state["input"], output, files, metadata)
        };
        let events = vec![
            turn.oc.node(
                part_id,
                "tool_call",
                status,
                &started_at,
                completed_at.as_deref(),
            ),
            turn.oc.event(
                "turn-item.updated",
                &ids::provider_node(DRIVER, part_id),
                item,
            ),
        ];
        self.push(id, events);
    }

    /// `emitSubagent`, its first half: the call's record, and the child session it newly names.
    pub fn note_subagent(&mut self, id: u64, part: &Value) -> Option<Attach> {
        let turn = self.turns.get_mut(&id)?;
        turn.usage.subagents = true;
        let item_id = part["id"].as_str().unwrap_or_default();
        let known = self
            .subagents
            .iter()
            .position(|subagent| subagent.item_id == item_id);
        let at = known.unwrap_or_else(|| {
            self.subagents.push(Subagent {
                item_id: item_id.to_owned(),
                parent: turn.session_id.clone(),
                turn: id,
                prompt: String::new(),
                title: None,
                started_at: tool_times(part, &now_iso()).0,
                child: None,
                model: None,
                result: None,
                launch: None,
            });
            self.subagents.len() - 1
        });
        let runtime_mode = turn.runtime_mode.clone();
        let subagent = &mut self.subagents[at];
        if let Some(model) = tool_model(part) {
            subagent.model = Some(model);
        }
        let child = text_of(&part["state"]["metadata"], &["sessionId", "sessionID"])
            .filter(|_| subagent.child.is_none())?;
        subagent.child = Some(child.clone());
        let parent = subagent.parent.clone();
        self.owners.insert(child.clone(), parent);
        Some(Attach {
            subagent: at,
            session_id: child,
            runtime_mode,
        })
    }

    /// The rules a newly named child needs, and what it had been given before.
    pub fn child_permission(
        &self,
        attach: &Attach,
        part: &Value,
        native: &Value,
        parent_rules: &[Value],
    ) -> Vec<Value> {
        let own = native["permission"].as_array().cloned().unwrap_or_default();
        let previous = match self.resumed_child(&attach.session_id) {
            Some(thread) => thread.inherited.clone(),
            None if resumes(part, &attach.session_id) => policy_denies(),
            None => Vec::new(),
        };
        child_rules(parent_rules, &own, &previous)
    }

    fn resumed_child(&self, session_id: &str) -> Option<&Thread> {
        self.thread(session_id)
            .filter(|thread| thread.subagent.is_some())
    }

    /// The child's T3 thread, once its rules are written.
    pub fn attach_child(
        &mut self,
        attach: Attach,
        part: &Value,
        permission: Vec<Value>,
        parent_rules: Vec<Value>,
    ) {
        let (id, model, item_id) = {
            let subagent = &self.subagents[attach.subagent];
            (
                subagent.turn,
                subagent.model.clone(),
                subagent.item_id.clone(),
            )
        };
        let Some(turn) = self.turns.get_mut(&id) else {
            return;
        };
        let now = now_iso();
        let input = &part["state"]["input"];
        let prompt = text_of(input, &["prompt"]).unwrap_or_default();
        let title = tool_title(part)
            .map(str::to_owned)
            .or_else(|| text_of(input, &["description"]));
        let run = turn.run;
        let ordinal = turn.oc.ordinal_of(&item_id);
        let node_id = ids::provider_node(DRIVER, &item_id);
        let thread_id = child_thread_id(&attach.session_id);
        let provider_thread_id = ids::provider_thread(DRIVER, &attach.session_id);
        let app_thread = super::codex_subagents::subagent_child_thread(
            &turn.app_thread,
            &thread_id,
            &node_id,
            Some(&provider_thread_id),
            &self.instance_id,
            json!({"instanceId": self.instance_id,
                "model": model.unwrap_or_else(|| turn.model().to_owned())}),
            &crate::orchestration::delegation::subagent_thread_title(
                turn.app_thread["title"].as_str().unwrap_or_default(),
                title.as_deref(),
                &prompt,
                ordinal,
            ),
            &now,
        );
        let record = json!({
            "id": provider_thread_id,
            "driver": DRIVER,
            "providerInstanceId": self.instance_id,
            "providerSessionId": self.provider_session_id,
            "appThreadId": thread_id,
            "ownerNodeId": node_id,
            "nativeThreadRef": native_ref(&attach.session_id, "strong"),
            "nativeConversationHeadRef": null,
            "status": "active",
            "firstRunOrdinal": null,
            "lastRunOrdinal": null,
            "handoffIds": [],
            "forkedFrom": null,
            "nativeMetadata": null,
            "goal": null,
            "pendingBackgroundTasks": [],
            "contextUsage": null,
            "createdAt": now,
            "updatedAt": now,
        });
        // A task call with `task_id` resumes the child, whose earlier turns hold ordinals already.
        let resumed = self
            .threads
            .iter()
            .position(|thread| thread.session_id == attach.session_id && thread.subagent.is_some())
            .map(|at| self.threads.remove(at));
        let next_ordinal = match &resumed {
            Some(thread) => thread.next_ordinal,
            None => (!resumes(part, &attach.session_id)).then_some(1),
        };
        let (roles, user_messages) = resumed
            .map(|thread| (thread.roles, thread.user_messages))
            .unwrap_or_default();
        self.threads
            .retain(|thread| thread.session_id != attach.session_id);
        self.threads.push(Thread {
            session_id: attach.session_id,
            record: record.clone(),
            app_thread: app_thread.clone(),
            active: None,
            run: Some(run),
            last_status: None,
            roles,
            user_messages,
            subagent: Some(attach.subagent),
            next_ordinal,
            next_generation: 1,
            wake: None,
            unsaved_head: false,
            permission,
            inherited: parent_rules,
            compaction_model: None,
        });
        if let Some(output) = self.runs.get(&run) {
            let event = output
                .started
                .tag(Event::new(&thread_id, "thread.created", &now, app_thread))
                .driver(Some(DRIVER));
            self.out.push((run, event));
        }
        self.push_thread(run, record);
    }

    /// `emitSubagent`, its second half. `outcome` settles a launched child.
    pub fn emit_subagent(&mut self, part: &Value, outcome: Option<&'static str>) {
        let item_id = part["id"].as_str().unwrap_or_default();
        let Some(subagent) = self
            .subagents
            .iter_mut()
            .find(|subagent| subagent.item_id == item_id)
        else {
            return;
        };
        let now = now_iso();
        let input = &part["state"]["input"];
        subagent.prompt = text_of(input, &["prompt"]).unwrap_or_default();
        subagent.title = tool_title(part)
            .map(str::to_owned)
            .or_else(|| text_of(input, &["description"]));
        if part["state"]["status"] == "completed"
            && let Some(output) = tool_output(part)
        {
            subagent.result = Some(output.to_owned());
        }
        let launch_status = tool_status(part);
        let running = outcome.is_none()
            && launch_status == "completed"
            && subagent
                .child
                .as_ref()
                .is_some_and(|child| self.busy.contains(child) || self.unstarted.contains(child));
        subagent.launch = running.then(|| part.clone());
        let (status, completed_at) = match outcome {
            _ if running => ("running", None),
            Some(outcome) => (outcome, Some(now.clone())),
            None => (launch_status, tool_times(part, &now).1),
        };
        let Some(turn) = self.turns.get_mut(&subagent.turn) else {
            return;
        };
        let ordinal = turn.oc.ordinal_of(item_id);
        let ctx = &turn.oc.ctx;
        let node_id = ids::provider_node(DRIVER, item_id);
        let native = native_ref(item_id, "strong");
        let child_thread = subagent.child.as_deref().map(child_thread_id);
        let child_provider_thread = subagent
            .child
            .as_deref()
            .map(|child| ids::provider_thread(DRIVER, child));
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
                    "status": status,
                    "countsForRun": false,
                    "providerThreadId": child_provider_thread
                        .as_ref()
                        .unwrap_or(&ctx.provider_thread_id),
                    "providerTurnId": turn.oc.provider_turn_id(),
                    "nativeItemRef": native,
                    "runtimeRequestId": null,
                    "checkpointScopeId": null,
                    "startedAt": subagent.started_at,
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
                    "providerInstanceId": self.instance_id,
                    "providerThreadId": child_provider_thread,
                    "childThreadId": child_thread,
                    "nativeTaskRef": native,
                    "prompt": subagent.prompt,
                    "title": subagent.title,
                    "model": subagent.model,
                    "status": status,
                    "result": subagent.result,
                    "startedAt": subagent.started_at,
                    "completedAt": completed_at,
                    "updatedAt": now,
                }),
            ),
            turn.oc.event(
                "turn-item.updated",
                &node_id,
                json!({
                    "id": ids::provider_turn_item(DRIVER, item_id),
                    "threadId": ctx.thread_id,
                    "runId": ctx.run_id,
                    "nodeId": node_id,
                    "providerThreadId": ctx.provider_thread_id,
                    "providerTurnId": turn.oc.provider_turn_id(),
                    "nativeItemRef": native,
                    "parentItemId": null,
                    "ordinal": ordinal,
                    "status": status,
                    "title": subagent.title,
                    "startedAt": subagent.started_at,
                    "completedAt": completed_at,
                    "updatedAt": now,
                    "type": "subagent",
                    "subagentId": node_id,
                    "origin": "provider_native",
                    "driver": DRIVER,
                    "providerInstanceId": self.instance_id,
                    "childThreadId": child_thread,
                    "prompt": subagent.prompt,
                    "result": subagent.result,
                }),
            ),
        ];
        let turn = subagent.turn;
        self.push(turn, events);
    }

    /// `settleLaunchedSubagents`.
    pub fn settle_launched(&mut self, child: &str, outcome: Option<&'static str>) {
        let last = self
            .thread(child)
            .and_then(|thread| match thread.last_status.as_deref() {
                Some("interrupted") => Some("interrupted"),
                Some("failed") => Some("failed"),
                Some("cancelled") => Some("cancelled"),
                _ => None,
            });
        let error = self.errors.remove(child);
        let outcome = outcome.or(error).or(last).unwrap_or("completed");
        self.settle_launches(outcome, |_, subagent| {
            subagent.child.as_deref() == Some(child)
        });
    }

    /// `interruptLaunchedSubagents`: no idle event settles a launched child that Stop aborts
    /// before it reports busy.
    pub fn interrupt_launched(&mut self, root: &str) {
        self.settle_launches("interrupted", |state, subagent| {
            state.root_of(&subagent.parent) == root
        });
    }

    fn settle_launches(
        &mut self,
        outcome: &'static str,
        matches: impl Fn(&Self, &Subagent) -> bool,
    ) {
        let launches: Vec<Value> = self
            .subagents
            .iter()
            .filter(|subagent| matches(self, subagent))
            .filter_map(|subagent| subagent.launch.clone())
            .collect();
        for launch in launches {
            self.emit_subagent(&launch, Some(outcome));
        }
    }

    /// `emitTodo`.
    fn emit_todo(&mut self, id: u64, todos: &Value) {
        let Some(turn) = self.turns.get_mut(&id) else {
            return;
        };
        let oc = &mut turn.oc;
        let plan_id = oc.plan_id();
        let native_id = format!("{}:todo:{}", turn.session_id, oc.provider_turn_id());
        let steps = adapter::todo_steps(&native_id, todos);
        let done = todos.as_array().is_some_and(|todos| !todos.is_empty())
            && steps.iter().all(|step| step["status"] == "completed");
        let status = if done { "completed" } else { "running" };
        let now = now_iso();
        let completed_at = done.then_some(now.as_str());
        let started_at = oc.provider_turn["startedAt"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let node_id = ids::provider_node(DRIVER, &native_id);
        let mut node = oc.node(&native_id, "todo_list", status, &started_at, completed_at);
        node.payload["nativeItemRef"] = native_ref(&native_id, "weak");
        let mut item = oc.item_base(&native_id, status, &started_at, completed_at, &now);
        for (key, value) in [
            ("nativeItemRef", native_ref(&native_id, "weak")),
            ("title", json!("Todo list")),
            ("type", json!("todo_list")),
            ("planId", json!(plan_id)),
            ("steps", json!(steps)),
        ] {
            item.insert(key.into(), value);
        }
        let plan = json!({"id": plan_id, "threadId": oc.ctx.thread_id, "runId": oc.ctx.run_id,
            "nodeId": node_id, "kind": "todo_list",
            "status": if done { "completed" } else { "active" }, "steps": steps});
        let plan = oc.timed_plan(&plan);
        let events = vec![
            node,
            oc.event("plan.updated", &node_id, plan),
            oc.event("turn-item.updated", &node_id, Value::Object(item)),
        ];
        self.push(id, events);
    }

    /// `topLevelRequestOwner`: the root turn that shows a session's requests, and the node of the
    /// outermost subagent they come through.
    fn request_owner(&self, session_id: &str) -> Option<(u64, Option<String>)> {
        let mut current = self.known_owner(session_id)?;
        let mut node = None;
        while let Some(subagent) = self.parent(&current) {
            node = Some(ids::provider_node(DRIVER, &subagent.item_id));
            current = subagent.parent.clone();
        }
        Some((self.active(&current)?, node))
    }

    /// `routeRuntimeRequest`'s attempt: whether the request needs no further one.
    pub fn show_request(&mut self, native_type: &'static str, request: &Value) -> bool {
        let native_id = request["id"].as_str().unwrap_or_default();
        if self.settled_requests.contains(native_id)
            || self
                .pending
                .iter()
                .any(|entry| entry.native_id == native_id)
        {
            return true;
        }
        let session_id = request["sessionID"].as_str().unwrap_or_default();
        let Some((id, parent_node)) = self.request_owner(session_id) else {
            return false;
        };
        let asker = self.active(session_id);
        let permission = request["permission"].as_str().unwrap_or_default();
        let patterns: Vec<String> = request["patterns"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|pattern| pattern.as_str().map(str::to_owned))
            .collect();
        let body = if native_type == "permission" {
            let tool = request["tool"]["callID"]
                .as_str()
                .and_then(|call| self.turns.get(&asker?)?.tools.get(call));
            json!({
                "type": "approval_request",
                "requestKind": adapter::permission_kind(permission, tool.map(String::as_str)),
                "prompt": if patterns.is_empty() { permission.to_owned() } else { patterns.join("\n") },
            })
        } else {
            json!({"type": "user_input_request", "questions": request_questions(request)})
        };
        let provider_session_id = self.provider_session_id.clone();
        let Some(turn) = self.turns.get_mut(&id) else {
            return false;
        };
        let (mut pending, mut events) = turn.oc.show_request(
            &provider_session_id,
            native_type,
            native_id,
            permission,
            patterns,
            Vec::new(),
            request.clone(),
            body,
        );
        if let Some(parent) = parent_node {
            pending.node["parentNodeId"] = json!(parent);
            events = turn.oc.request_events(&pending);
        }
        pending.turn = id;
        session_id.clone_into(&mut pending.session_id);
        self.pending.push(pending);
        self.push(id, events);
        self.set_session("waiting", None);
        true
    }

    /// Whether a routing retry of this request may start.
    pub fn begin_routing(&mut self, native_id: &str) -> bool {
        self.routing.insert(native_id.to_owned())
    }

    pub fn end_routing(&mut self, native_id: &str) {
        self.routing.remove(native_id);
    }

    pub fn is_routing(&self, native_id: &str) -> bool {
        self.routing.contains(native_id)
    }

    /// `resolveRuntimeRequest`.
    fn settle_request(&mut self, native_id: &str, status: &str) {
        let Some(at) = self
            .pending
            .iter()
            .position(|entry| entry.native_id == native_id)
        else {
            return;
        };
        let pending = self.pending.remove(at);
        if let Some(turn) = self.turns.get(&pending.turn) {
            let events = turn.oc.settle_request(&pending, status);
            self.push(pending.turn, events);
        }
        if self.pending.is_empty() {
            self.set_session("running", None);
        }
    }

    /// `finalizeTurn` up to its catalog read. `None` when the turn ended already.
    pub fn end_turn(
        &mut self,
        id: u64,
        mut status: &'static str,
        mut failed_with: Option<Value>,
        mut broken: bool,
    ) -> Option<Ending> {
        let turn = self.turns.get_mut(&id).filter(|turn| !turn.finalized)?;
        let mut last_error = self.session["lastError"].as_str().map(str::to_owned);
        if let Some(failure) = &self.failure {
            status = "failed";
            failed_with = Some(failure.clone());
            broken = true;
        }
        if status == "completed"
            && let Some(overflow) = turn.overflow.clone()
        {
            status = "failed";
            last_error = overflow["message"].as_str().map(str::to_owned);
            failed_with = Some(overflow);
            broken = false;
        }
        turn.finalized = true;
        if let Some(prior) = &turn.prior_wake {
            prior.fire();
        }
        let completed_at = now_iso();
        let model = turn.model().to_owned();
        let reads_window = status == "completed" && turn.usage.last_step.is_some();
        let parts: Vec<String> = turn.parts.iter().map(|part| part.id.clone()).collect();
        let session_id = turn.session_id.clone();
        for part in parts {
            self.emit_text(id, &part, true);
        }
        let asked: Vec<String> = self
            .pending
            .iter()
            .filter(|entry| entry.turn == id || entry.session_id == session_id)
            .map(|entry| entry.native_id.clone())
            .collect();
        for request in asked {
            self.settle_request(&request, "cancelled");
        }
        Some(Ending {
            turn: id,
            status,
            failure: failed_with,
            broken,
            refused: false,
            superseded: false,
            last_error,
            completed_at,
            model,
            reads_window,
        })
    }

    /// Ends a turn whose request failed.
    pub fn end_failed(&mut self, id: u64, failure: Value) -> Option<Ending> {
        let mut ending = self.end_turn(id, "failed", Some(failure), false)?;
        ending.refused = self.turns.get(&id).is_some_and(|turn| turn.starting);
        Some(ending)
    }

    /// The run a stopped root turn ran for.
    pub fn root_started(&self, ending: &Ending) -> Option<Started> {
        self.turns
            .get(&ending.turn)
            .filter(|turn| turn.root && ending.status == "interrupted")?;
        self.runs.get(&ending.turn).map(|run| run.started.clone())
    }

    /// The rest of `finalizeTurn`. Whether a root turn hit a usage limit.
    pub fn finish_turn(
        &mut self,
        engine: &Arc<Engine>,
        ending: &Ending,
        window: Option<i64>,
    ) -> bool {
        let id = ending.turn;
        let Some(turn) = self.turns.get(&id) else {
            return false;
        };
        let (root, session_id) = (turn.root, turn.session_id.clone());
        let head = turn.user_message_id.clone();
        // OpenCode can save a submitted prompt after acknowledging Stop.
        let dropped = ending.status == "interrupted" && turn.unsent.is_some();
        if !ending.refused {
            self.emit_provider_turn(
                id,
                ending.status,
                Some(&ending.completed_at),
                window,
                dropped,
            );
        }
        if ending.superseded {
            if let Some(thread) = self.thread_mut(&session_id)
                && let Some(head) = head
            {
                thread.record["nativeConversationHeadRef"] = native_ref(&head, "weak");
                thread.unsaved_head = true;
            }
        } else if !ending.refused {
            self.touch_thread(&session_id, |record| {
                record["status"] = json!(if root {
                    "active"
                } else if ending.broken {
                    "error"
                } else {
                    "idle"
                });
                if let Some(head) = head {
                    record["nativeConversationHeadRef"] = native_ref(&head, "weak");
                }
            });
        }
        if let Some(thread) = self.thread_mut(&session_id) {
            thread.active = None;
        }
        if !root {
            self.push_root_node(id, ending.status, Some(&ending.completed_at), &session_id);
            self.collect();
            return false;
        }
        let another = self.threads.iter().any(|thread| {
            thread
                .active
                .and_then(|turn| self.turns.get(&turn))
                .is_some_and(|turn| turn.root)
        });
        let failed = ending.status == "failed";
        self.set_session(
            if another {
                "running"
            } else if failed {
                "error"
            } else {
                "ready"
            },
            ending.last_error.as_deref().filter(|_| failed),
        );
        let mut limited = false;
        if failed {
            let failure = ending.failure.clone().unwrap_or_else(|| {
                failure(
                    ending.last_error.as_deref().unwrap_or_default(),
                    "provider_error",
                    None,
                )
            });
            limited = failure["class"] == "usage_limit";
            if !ending.refused
                && let Some(turn) = self.turns.get_mut(&id)
            {
                let item = turn.oc.failure_item(&failure);
                self.push(id, vec![item]);
            }
        }
        let _ = self.flush(engine);
        let record = self.thread(&session_id).map(|thread| {
            let mut record = canonical_provider_thread(thread.record.clone());
            if ending.broken {
                record["status"] = json!("error");
            }
            record
        });
        if let Some(run) = self.runs.get_mut(&id) {
            if ending.refused {
                run.refuse(engine);
            } else {
                run.settle(engine, ending.status, record);
            }
        }
        self.collect();
        limited
    }

    fn push_root_node(
        &mut self,
        id: u64,
        status: &str,
        completed_at: Option<&str>,
        native_id: &str,
    ) {
        let Some(turn) = self.turns.get(&id) else {
            return;
        };
        let ctx = &turn.oc.ctx;
        let strength = if completed_at.is_some() {
            "strong"
        } else {
            "weak"
        };
        let event = turn.oc.event(
            "node.updated",
            &ctx.root_node_id,
            json!({
                "id": ctx.root_node_id,
                "threadId": ctx.thread_id,
                "runId": null,
                "parentNodeId": null,
                "rootNodeId": ctx.root_node_id,
                "kind": "root_turn",
                "status": status,
                "countsForRun": false,
                "providerThreadId": ctx.provider_thread_id,
                "providerTurnId": turn.oc.provider_turn_id(),
                "nativeItemRef": native_ref(native_id, strength),
                "runtimeRequestId": null,
                "checkpointScopeId": null,
                "startedAt": turn.oc.provider_turn["startedAt"],
                "completedAt": completed_at,
            }),
        );
        self.push(id, vec![event]);
    }

    /// `acceptEvent` for one of a session's own events: a wake holds the work OpenCode starts
    /// with no T3 turn, and that of children no turn claimed yet.
    pub fn accept(&mut self, event: &Value) -> Next {
        let routed = Next {
            route: true,
            offer: None,
        };
        let Some(session_id) = work_session(event) else {
            return routed;
        };
        let Some(owner) = self.known_owner(session_id) else {
            return routed;
        };
        let healthy = !self.closing && self.failure.is_none();
        let id = self.next + 1;
        let Some(at) = self
            .threads
            .iter()
            .position(|thread| thread.session_id == owner)
        else {
            return routed;
        };
        let thread = &mut self.threads[at];
        let is_root = session_id == thread.session_id;
        let kind = event["type"].as_str().unwrap_or_default();
        let properties = &event["properties"];
        let status = (is_root && kind == "session.status")
            .then(|| properties["status"]["type"].as_str())
            .flatten();
        let working = matches!(status, Some("busy" | "retry"));
        let idle = is_root && (status == Some("idle") || kind == "session.idle");
        if let Some(wake) = &mut thread.wake {
            // A later execution held in the same wake is unsettled until its own idle; its user
            // message comes before busy.
            let new_message = is_root
                && is_user_message(event)
                && !wake.events.iter().any(|held| {
                    held["type"] == "message.updated"
                        && held["properties"]["info"]["id"] == properties["info"]["id"]
                });
            if (working || new_message) && wake.settled.fired() {
                wake.settled = Signal::new();
            }
            if wake.cancelling {
                if !is_root {
                    return routed;
                }
                wake.events.push(event.clone());
                // OpenCode stays busy and compacts by itself after an overflow.
                let failed = kind == "session.error"
                    && properties["error"]["name"] != "ContextOverflowError";
                if working {
                    wake.offered = true;
                    wake.admit(true);
                } else if idle || failed {
                    wake.admit(false);
                    wake.settled.fire();
                }
                return Next::default();
            }
            if idle {
                wake.settled.fire();
            }
            if !wake.offered && (idle || (is_root && kind == "session.error")) {
                // Nothing ran, so the held user message was only an update.
                wake.admit(false);
                thread.wake = None;
            } else if wake.offered || is_root {
                wake.events.push(event.clone());
                if wake.offered || !working {
                    return Next::default();
                }
                wake.offered = true;
                wake.admit(true);
                let wake = wake.id;
                return Next {
                    route: false,
                    offer: thread.record["appThreadId"]
                        .as_str()
                        .map(|id| (id.to_owned(), thread.session_id.clone(), wake)),
                };
            }
        }
        if is_root
            && is_user_message(event)
            && thread.subagent.is_none()
            && thread.active.is_none()
            && healthy
            && let Some(message) = properties["info"]["id"].as_str()
            && thread.user_messages.insert(message.to_owned())
        {
            thread.wake = Some(Wake {
                id,
                events: vec![event.clone()],
                offered: false,
                cancelling: false,
                admission: Arc::new(watch::Sender::new(None)),
                settled: Signal::new(),
            });
            self.next = id;
            return Next::default();
        }
        routed
    }

    /// Whether an offered wake still waits for its run (`dispatchIfCurrent`).
    pub fn wake_waits(&self, session_id: &str, wake: u64) -> bool {
        !self.closing
            && self.failure.is_none()
            && self
                .thread(session_id)
                .and_then(|thread| thread.wake.as_ref())
                .is_some_and(|held| held.id == wake && !held.cancelling)
    }

    /// Marks the wake cancelled (`cancelWake`), or `None` when it is gone or nothing can stop it.
    pub fn cancel_wake(
        &mut self,
        session_id: &str,
        wake: u64,
    ) -> Option<(bool, watch::Receiver<Option<bool>>, Signal)> {
        if self.closing || self.failure.is_some() {
            return None;
        }
        let wake = self
            .thread_mut(session_id)?
            .wake
            .as_mut()
            .filter(|held| held.id == wake)?;
        wake.cancelling = true;
        Some((
            wake.offered,
            wake.admission.subscribe(),
            wake.settled.clone(),
        ))
    }

    pub fn drop_wake(&mut self, session_id: &str, wake: u64) {
        if let Some(thread) = self.thread_mut(session_id)
            && thread.wake.as_ref().is_some_and(|held| held.id == wake)
        {
            thread.wake = None;
        }
    }

    /// `server.connected`: a reconnect dropped events, so running turns may have missed steps.
    pub fn on_connected(&mut self) {
        if std::mem::replace(&mut self.connected, true) {
            for thread in &self.threads {
                if let Some(turn) = thread.active.and_then(|id| self.turns.get_mut(&id)) {
                    turn.usage.missed = true;
                }
            }
        }
    }

    /// `handleMessageUpdated` for an assistant message, with `handleAssistantCompleted`.
    /// The turn whose usage the message settled, once its steps are known to be the turn's.
    pub fn count_assistant_message(&mut self, session_id: &str, message: &Value) -> Option<u64> {
        let id = self.thread(session_id)?.active?;
        self.turns
            .get_mut(&id)?
            .usage
            .assistant(message)
            .then_some(id)
    }

    /// The model of a running root turn with usage to report.
    pub fn reportable_model(&self, id: u64) -> Option<String> {
        let turn = self.turns.get(&id)?;
        (turn.root && !turn.finalized && turn.usage.last_step.is_some())
            .then(|| turn.model().to_owned())
    }

    pub fn report_usage(&mut self, id: u64, window: Option<i64>) {
        let Some(turn) = self.turns.get_mut(&id).filter(|turn| !turn.finalized) else {
            return;
        };
        let record = turn.oc.provider_turn.clone();
        if let Some(usage) = turn.usage.context(window, &now_iso()) {
            turn.oc.provider_turn["tokenUsage"] = usage;
        }
        self.emit_provider_turn(id, "running", None, window, false);
        if let Some(turn) = self.turns.get_mut(&id) {
            turn.oc.provider_turn = record;
        }
    }

    /// Work that would land in this session or below it after it was left.
    pub fn is_busy(&self, session_id: &str) -> bool {
        self.thread(session_id)
            .is_some_and(|thread| thread.active.is_some() || thread.wake.is_some())
            || self.busy.iter().chain(&self.unstarted).any(|busy| {
                self.known_owner(busy)
                    .is_some_and(|owner| self.root_of(&owner) == session_id)
            })
    }

    /// Registers a compacted copy in place of the session it was made from, which is returned.
    pub fn move_thread(
        &mut self,
        source: &str,
        native: &Value,
        record: Value,
        message_id: &str,
        model: &str,
    ) -> Option<Thread> {
        let at = self
            .threads
            .iter()
            .position(|thread| thread.session_id == source)?;
        let left = self.threads.remove(at);
        self.register(native, record);
        let copy = native["id"].as_str().unwrap_or_default();
        if let Some(thread) = self.thread_mut(copy) {
            thread.app_thread = left.app_thread.clone();
            // Its event may still be on the way; a known message starts no wake.
            thread.user_messages.insert(message_id.to_owned());
            thread.compaction_model = Some(model.to_owned());
        }
        Some(left)
    }

    /// Puts back the thread a copy took the place of.
    pub fn replace_thread(&mut self, copy: &str, source: Thread) {
        self.threads.retain(|thread| thread.session_id != copy);
        self.threads.push(source);
    }

    pub fn on_assistant_message(&mut self, session_id: &str, message: &Value, admits: bool) {
        let id = message["id"].as_str().unwrap_or_default();
        let Some(thread) = self.thread_mut(session_id) else {
            return;
        };
        thread.roles.insert(id.to_owned(), false);
        let Some(turn_id) = thread.active else { return };
        let Some(turn) = self.turns.get_mut(&turn_id) else {
            return;
        };
        if message["time"]["completed"].is_null() {
            return;
        }
        // Versions may ignore supplied message ids; completed output admits settlement on idle.
        let parent = message["parentID"].as_str().unwrap_or_default();
        if admits && !turn.prior_wake_prompts.contains(parent) {
            turn.admission.advance(Heard::AssistantCompleted);
        }
        let parts: Vec<String> = turn
            .parts
            .iter()
            .filter(|part| part.message_id == id)
            .map(|part| part.id.clone())
            .collect();
        for part in parts {
            self.emit_text(turn_id, &part, true);
        }
    }

    /// Whether this user message opens a child turn whose ordinal only OpenCode's history tells.
    pub fn needs_position(&self, session_id: &str, message_id: &str) -> bool {
        self.thread(session_id).is_some_and(|thread| {
            thread.active.is_none()
                && thread.subagent.is_some()
                && thread.next_ordinal.is_none()
                && !thread.user_messages.contains(message_id)
        })
    }

    pub fn set_position(&mut self, session_id: &str, position: i64) {
        if let Some(thread) = self.thread_mut(session_id) {
            thread.next_ordinal = Some(position);
        }
    }

    /// `handleMessageUpdated` for a user message: the turn whose idle must now be checked.
    pub fn on_user_message(&mut self, session_id: &str, message: &Value) -> Option<u64> {
        let id = message["id"].as_str().unwrap_or_default();
        let thread = self.thread_mut(session_id)?;
        thread.roles.insert(id.to_owned(), true);
        let new = thread.user_messages.insert(id.to_owned());
        let turn_id = match thread.active {
            Some(turn) => turn,
            None if new && thread.subagent.is_some() => self.begin_child(session_id, message)?,
            None => return None,
        };
        let turn = self.turns.get_mut(&turn_id)?;
        if turn
            .admission
            .message_id
            .as_deref()
            .is_some_and(|expected| expected != id)
        {
            return None;
        }
        turn.usage.prompts.insert(id.to_owned());
        let reconcile = turn.admission.advance(Heard::UserMessage);
        if turn.user_message_id.is_none() {
            turn.user_message_id = Some(id.to_owned());
            self.emit_provider_turn(turn_id, "running", None, None, false);
        }
        reconcile.then_some(turn_id)
    }

    /// `createChildTurn`.
    fn begin_child(&mut self, session_id: &str, message: &Value) -> Option<u64> {
        let turn_id = self.id();
        let thread = self.thread_mut(session_id)?;
        let run = thread.run?;
        let ordinal = thread.next_ordinal.unwrap_or(1);
        thread.next_ordinal = Some(ordinal + 1);
        thread.active = Some(turn_id);
        let app_thread = thread.app_thread.clone();
        let provider_thread_id = thread.record["id"].as_str()?.to_owned();
        let message_id = message["id"].as_str().unwrap_or_default();
        let started_at = epoch(&message["time"]["created"]).unwrap_or_else(now_iso);
        let root_node_id = ids::provider_node(DRIVER, &format!("{session_id}:root:{message_id}"));
        let provider_turn = json!({
            "id": ids::provider_turn(DRIVER, message_id),
            "providerThreadId": provider_thread_id,
            "nodeId": root_node_id,
            "runAttemptId": null,
            "nativeTurnRef": native_ref(message_id, "weak"),
            "ordinal": ordinal,
            "status": "running",
            "startedAt": started_at,
            "completedAt": null,
        });
        let runtime_mode = app_thread["runtimeMode"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let mut oc = OcTurn::new(
            Ctx {
                thread_id: app_thread["id"].as_str().unwrap_or_default().to_owned(),
                run_id: None,
                event_run_id: self.runs.get(&run)?.started.run_id.clone(),
                scope: String::new(),
                root_node_id,
                provider_thread_id,
                instance_id: self.instance_id.clone(),
                session_id: session_id.to_owned(),
            },
            provider_turn,
            None,
        );
        oc.start_items_at(1);
        self.turns.insert(
            turn_id,
            Turn {
                oc,
                root: false,
                session_id: session_id.to_owned(),
                run,
                selection: app_thread["modelSelection"].clone(),
                app_thread,
                runtime_mode,
                interaction_mode: String::new(),
                usage: Usage::default(),
                parts: Vec::new(),
                tools: HashMap::new(),
                mcp_servers: None,
                user_message_id: Some(message_id.to_owned()),
                unsent: None,
                admission: Admission::done(0),
                prior_wake_prompts: HashSet::new(),
                prior_wake: None,
                interrupted: false,
                finalized: false,
                starting: false,
                overflow: None,
            },
        );
        self.push_root_node(turn_id, "running", None, message_id);
        self.emit_provider_turn(turn_id, "running", None, None, false);
        Some(turn_id)
    }

    /// `projectChildUserPart`.
    fn emit_child_prompt(&mut self, id: u64, part: &Value) {
        let Some(turn) = self.turns.get_mut(&id) else {
            return;
        };
        let native_id = part["messageID"].as_str().unwrap_or_default();
        let now = now_iso();
        let started_at = turn.oc.provider_turn["startedAt"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let node_id = turn.oc.ctx.root_node_id.clone();
        let message_id = ids::provider_message(DRIVER, native_id);
        let mut item = turn
            .oc
            .item_base(native_id, "completed", &started_at, Some(&now), &now);
        for (key, value) in [
            ("nodeId", json!(node_id)),
            ("createdBy", json!("agent")),
            ("creationSource", json!("provider")),
            ("type", json!("user_message")),
            ("messageId", json!(message_id)),
            ("inputIntent", json!("turn_start")),
            ("text", part["text"].clone()),
            ("attachments", json!([])),
        ] {
            item.insert(key.into(), value);
        }
        let events = vec![
            turn.oc.event(
                "message.updated",
                &node_id,
                json!({
                    "createdBy": "agent",
                    "creationSource": "provider",
                    "id": message_id,
                    "threadId": turn.oc.ctx.thread_id,
                    "runId": null,
                    "nodeId": node_id,
                    "role": "user",
                    "text": part["text"],
                    "attachments": [],
                    "streaming": false,
                    "createdAt": started_at,
                    "updatedAt": now,
                }),
            ),
            turn.oc
                .event("turn-item.updated", &node_id, Value::Object(item)),
        ];
        self.push(id, events);
    }

    /// `emitCompactionItem`.
    pub fn emit_compaction(&mut self, id: u64) {
        let Some(turn) = self.turns.get_mut(&id) else {
            return;
        };
        let native_id = format!("{}:compaction", turn.oc.provider_turn_id());
        if turn.oc.has_ordinal(&native_id) {
            return;
        }
        let now = now_iso();
        let started_at = turn.oc.provider_turn["startedAt"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let node_id = turn.oc.ctx.root_node_id.clone();
        let mut item = turn
            .oc
            .item_base(&native_id, "completed", &started_at, Some(&now), &now);
        for (key, value) in [
            ("nodeId", json!(node_id)),
            ("nativeItemRef", native_ref(&native_id, "weak")),
            ("title", json!("Context compacted")),
            ("type", json!("compaction")),
            ("driver", json!(DRIVER)),
        ] {
            item.insert(key.into(), value);
        }
        let event = turn
            .oc
            .event("turn-item.updated", &node_id, Value::Object(item));
        // The step before the compaction would otherwise settle the turn as its newest usage.
        turn.usage.last_step = None;
        let session_id = turn.session_id.clone();
        self.push(id, vec![event]);
        if self
            .thread(&session_id)
            .is_some_and(|thread| thread.record.get("contextUsage") != Some(&Value::Null))
        {
            self.touch_thread(&session_id, |record| record["contextUsage"] = Value::Null);
        }
    }

    /// `handlePartUpdated`: the turn whose tool part still needs its requests made.
    pub fn on_part(&mut self, part: &Value) -> Option<u64> {
        let session_id = part["sessionID"].as_str()?;
        let thread = self.thread(session_id)?;
        let id = thread.active?;
        let message_id = part["messageID"].as_str().unwrap_or_default();
        let role = thread.roles.get(message_id).copied();
        let turn = self.turns.get_mut(&id).filter(|turn| !turn.finalized)?;
        let kind = part["type"].as_str().unwrap_or_default();
        if kind == "text" && role == Some(true) {
            if !turn.root {
                self.emit_child_prompt(id, part);
            }
            return None;
        }
        match kind {
            "step-finish" => return turn.usage.step(part, role.is_some()).then_some(id),
            "tool" => {
                let call = part["callID"].as_str().unwrap_or_default().to_owned();
                let name = part["tool"].as_str().unwrap_or_default();
                turn.tools.insert(call, name.to_owned());
                return (!name.eq_ignore_ascii_case("question")).then_some(id);
            }
            "text" | "reasoning" => {
                let part_id = part["id"].as_str().unwrap_or_default().to_owned();
                let updated = Part {
                    id: part_id.clone(),
                    message_id: message_id.to_owned(),
                    reasoning: kind == "reasoning",
                    hidden: part["ignored"] == true || part["synthetic"] == true,
                    text: part["text"].as_str().unwrap_or_default().to_owned(),
                    started_at: epoch(&part["time"]["start"]),
                    ended_at: epoch(&part["time"]["end"]),
                };
                match turn.parts.iter_mut().rfind(|known| known.id == part_id) {
                    Some(known) => *known = updated,
                    None => turn.parts.push(updated),
                }
                self.emit_text(id, &part_id, false);
            }
            _ => {}
        }
        None
    }

    /// The tool part, once what it needs is known.
    pub fn on_tool(&mut self, id: u64, part: &Value) {
        self.emit_tool(id, part);
    }

    /// `handlePartDelta`.
    pub fn on_delta(&mut self, properties: &Value) {
        if properties["field"] != "text" {
            return;
        }
        let session_id = properties["sessionID"].as_str().unwrap_or_default();
        let part_id = properties["partID"].as_str().unwrap_or_default();
        let Some(id) = self.active(session_id) else {
            return;
        };
        let Some(part) = self
            .turns
            .get_mut(&id)
            .and_then(|turn| turn.parts.iter_mut().rfind(|part| part.id == part_id))
        else {
            return;
        };
        part.text
            .push_str(properties["delta"].as_str().unwrap_or_default());
        self.emit_text(id, part_id, false);
    }

    /// `session.compacted`.
    pub fn on_compacted(&mut self, session_id: &str) {
        if let Some(id) = self.active(session_id) {
            if let Some(turn) = self.turns.get_mut(&id) {
                turn.overflow = None;
            }
            self.emit_compaction(id);
        }
    }

    pub fn on_todos(&mut self, session_id: &str, todos: &Value) {
        if let Some(id) = self.active(session_id) {
            self.emit_todo(id, todos);
        }
    }

    pub fn on_request_settled(&mut self, native_id: &str, status: &str) {
        // Remembered across routing retries, so a settled request is not shown again.
        if self.settled_requests.len() >= 2_048 {
            self.settled_requests.clear();
        }
        self.settled_requests.insert(native_id.to_owned());
        self.settle_request(native_id, status);
    }

    /// `session.created` and `session.updated`.
    pub fn on_session(&mut self, info: &Value, created: bool) {
        let (Some(id), Some(parent)) = (info["id"].as_str(), info["parentID"].as_str()) else {
            return;
        };
        if created {
            self.unstarted.insert(id.to_owned());
        }
        if self.thread(id).is_none()
            && let Some(owner) = self.known_owner(parent)
        {
            self.owners.insert(id.to_owned(), owner);
        }
    }

    pub fn on_deleted(&mut self, session_id: &str) {
        self.owners.remove(session_id);
        self.busy.remove(session_id);
        self.unstarted.remove(session_id);
        self.settle_launched(session_id, Some("interrupted"));
    }

    /// `session.status` busy or retry.
    pub fn on_busy(&mut self, session_id: &str, retry: bool) {
        self.unstarted.remove(session_id);
        if self.known_owner(session_id).is_some() {
            self.busy.insert(session_id.to_owned());
        }
        if let Some(turn) = self
            .active(session_id)
            .and_then(|id| self.turns.get_mut(&id))
            && turn.admission.pending
        {
            turn.admission.status_sequence += 1;
        }
        if !retry && self.thread(session_id).is_some() {
            self.touch_thread(session_id, |record| record["status"] = json!("active"));
        }
    }

    /// `session.status` idle and `session.idle`.
    pub fn on_idle(&mut self, session_id: &str) -> Idle {
        self.busy.remove(session_id);
        self.unstarted.remove(session_id);
        let Some(id) = self.active(session_id) else {
            return Idle::Quiet;
        };
        let Some(turn) = self.turns.get_mut(&id) else {
            return Idle::Quiet;
        };
        if turn.admission.pending {
            turn.admission.status_sequence += 1;
        }
        if let Some(prior) = &turn.prior_wake {
            if turn.overflow.is_some() {
                return Idle::Ends {
                    turn: id,
                    status: "completed",
                    settles: false,
                };
            }
            prior.fire();
            return Idle::Held;
        }
        if turn.admission.pending {
            turn.admission.advance(Heard::Idle);
            return Idle::Held;
        }
        Idle::Ends {
            turn: id,
            status: if turn.interrupted {
                "interrupted"
            } else {
                "completed"
            },
            settles: true,
        }
    }

    /// `session.error`: the turns it ends, each with its status, failure and whether the thread
    /// broke.
    pub fn on_error(&mut self, properties: &Value) -> Vec<(u64, &'static str, Value, bool)> {
        let error = &properties["error"];
        let session_id = properties["sessionID"].as_str();
        let name = error["name"].as_str();
        let message = error_message(error);
        if name == Some("ContextOverflowError")
            && let Some(turn) = session_id
                .and_then(|id| self.active(id))
                .and_then(|id| self.turns.get_mut(&id))
        {
            // OpenCode compacts by itself; the turn fails only if it goes idle uncompacted.
            turn.overflow = Some(failure(
                &message,
                "provider_error",
                Some("ContextOverflowError".to_owned()),
            ));
            return Vec::new();
        }
        let aborted = name == Some("MessageAbortedError");
        if let Some(session_id) = session_id {
            let outcome = if aborted { "interrupted" } else { "failed" };
            self.errors.insert(session_id.to_owned(), outcome);
        }
        let limited = name == Some("APIError") && error["data"]["statusCode"] == 429;
        let failure = failure(
            &message,
            if limited {
                "usage_limit"
            } else {
                "provider_error"
            },
            name.map(str::to_owned),
        );
        let affected: Vec<&Thread> = self
            .threads
            .iter()
            .filter(|thread| session_id.is_none_or(|id| thread.session_id == id))
            .collect();
        let shown = !aborted
            && (session_id.is_none() || affected.iter().any(|thread| thread.subagent.is_none()));
        let ended = affected
            .iter()
            .filter_map(|thread| thread.active)
            .map(|id| {
                let interrupted = self.turns.get(&id).is_some_and(|turn| turn.interrupted);
                let status = if aborted || interrupted {
                    "interrupted"
                } else {
                    "failed"
                };
                (id, status, failure.clone(), session_id.is_none())
            })
            .collect();
        if shown {
            let text = failure["message"].as_str().map(str::to_owned);
            self.set_session("error", text.as_deref());
        }
        ended
    }

    /// The connection is lost for good: no later turn can run on it.
    pub fn fail_stream(&mut self, detail: &str) -> Vec<u64> {
        self.fail(failure(detail, "transport_error", None));
        for thread in &mut self.threads {
            // No run can take a wake this stream will never finish.
            thread.wake = None;
        }
        self.threads
            .iter()
            .filter_map(|thread| thread.active)
            .collect()
    }

    /// No further turn can run; the turns that do are the caller's to end.
    pub fn fail(&mut self, failure: Value) {
        self.set_session("error", failure["message"].as_str());
        self.failure = Some(failure);
    }

    pub fn clear_activity(&mut self) {
        self.busy.clear();
        self.unstarted.clear();
        self.errors.clear();
    }

    /// `sendIfLive`: whether the prompt may go out now; it counts as sent from here on.
    pub fn sending(&mut self, id: u64, message_id: &str) -> bool {
        if !self.is_live(id) {
            return false;
        }
        if let Some(turn) = self.turns.get_mut(&id)
            && turn.unsent.as_deref() == Some(message_id)
        {
            turn.unsent = None;
        }
        true
    }

    /// `promptAdmissionIsCurrent`.
    pub fn admits(&self, id: u64, generation: u64) -> bool {
        self.is_live(id)
            && self.turns.get(&id).is_some_and(|turn| {
                turn.admission.pending && turn.admission.generation == generation
            })
    }

    /// OpenCode took the prompt; whether an idle seen meanwhile must be checked.
    pub fn accepted(&mut self, id: u64) -> bool {
        self.is_live(id)
            && self
                .turns
                .get_mut(&id)
                .is_some_and(|turn| turn.admission.advance(Heard::Accepted))
    }

    /// The request of a prompt was answered, or gave up.
    pub fn admission_settled(&mut self, id: u64, abort: &Signal, settled: &Signal) {
        settled.fire();
        if let Some(turn) = self.turns.get_mut(&id)
            && turn
                .admission
                .abort
                .as_ref()
                .is_some_and(|current| current.same(abort))
        {
            turn.admission.abort = None;
        }
    }

    /// `steerTurn` claims the turn's admission for its own prompt.
    pub fn begin_steer(&mut self, id: u64, message_id: &str) -> Option<(u64, Signal, Signal)> {
        let session_id = self.turns.get(&id)?.session_id.clone();
        let thread = self.thread_mut(&session_id)?;
        let generation = thread.next_generation;
        thread.next_generation += 1;
        let turn = self.turns.get_mut(&id)?;
        // A retry of a steer that may have reached OpenCode stays uncertain.
        let uncertain = turn.admission.pending && turn.admission.uncertain;
        let sequence = turn.admission.status_sequence;
        let reconciling = turn.admission.reconciling;
        turn.admission = Admission {
            uncertain,
            status_sequence: sequence,
            reconciling,
            ..Admission::sending(generation, message_id.to_owned())
        };
        turn.usage.prompts.insert(message_id.to_owned());
        let abort = turn.admission.abort.clone()?;
        Some((generation, abort, turn.admission.settled.clone()))
    }

    /// Whether an earlier attempt of this prompt may have reached OpenCode.
    pub fn is_uncertain(&self, id: u64) -> bool {
        self.turns
            .get(&id)
            .is_some_and(|turn| turn.admission.uncertain)
    }

    pub fn set_uncertain(&mut self, id: u64) {
        if let Some(turn) = self.turns.get_mut(&id) {
            turn.admission.uncertain = true;
        }
    }

    /// The turn's own prompt was answered: a later failure no longer means it never started.
    pub fn started(&mut self, id: u64) {
        if let Some(turn) = self.turns.get_mut(&id) {
            turn.starting = false;
        }
    }

    /// OpenCode finished a `/compact`.
    pub fn compacted(&mut self, id: u64) {
        let failed = self.failure.is_some();
        let shows = self.turns.get(&id).is_some_and(|turn| {
            !turn.interrupted && !turn.finalized && turn.overflow.is_none() && !failed
        });
        if shows {
            self.emit_compaction(id);
        }
    }

    /// `reconcilePromptAdmission`: the generation to check, unless a check of it runs already.
    pub fn begin_reconcile(&mut self, id: u64) -> Option<u64> {
        let generation = self.turns.get(&id)?.admission.generation;
        if !self.admits(id, generation) {
            return None;
        }
        let admission = &mut self.turns.get_mut(&id)?.admission;
        if admission.reconciling == Some(generation) {
            return None;
        }
        admission.reconciling = Some(generation);
        Some(generation)
    }

    pub fn end_reconcile(&mut self, id: u64, generation: u64) {
        if let Some(turn) = self.turns.get_mut(&id)
            && turn.admission.reconciling == Some(generation)
        {
            turn.admission.reconciling = None;
        }
    }

    pub fn status_sequence(&self, id: u64) -> u64 {
        self.turns
            .get(&id)
            .map_or(0, |turn| turn.admission.status_sequence)
    }

    /// OpenCode's own status settled the question, unless events moved it on meanwhile.
    pub fn admission_known(&mut self, id: u64) {
        if let Some(turn) = self.turns.get_mut(&id) {
            turn.admission.pending = false;
        }
    }

    /// Stop: the turn no longer admits anything. What the interrupt must wait for, if a prompt was
    /// on its way.
    pub fn interrupt(&mut self, id: u64) -> Option<Signal> {
        let session_id = self.turns.get(&id)?.session_id.clone();
        let generation = self.thread_mut(&session_id).map(|thread| {
            let generation = thread.next_generation;
            thread.next_generation += 1;
            generation
        })?;
        let turn = self.turns.get_mut(&id)?;
        turn.interrupted = true;
        let pending = std::mem::replace(&mut turn.admission.pending, false);
        turn.admission.generation = generation;
        if let Some(abort) = &turn.admission.abort {
            abort.fire();
        }
        if let Some(prior) = &turn.prior_wake {
            prior.fire();
        }
        pending.then(|| turn.admission.settled.clone())
    }

    /// OpenCode did not confirm the Stop, so the turn runs on.
    pub fn undo_interrupt(&mut self, id: u64) -> bool {
        self.turns
            .get_mut(&id)
            .filter(|turn| !turn.finalized)
            .map(|turn| turn.interrupted = false)
            .is_some()
    }

    /// The sessions above `session_id`, found by asking OpenCode, belong to `owner`.
    pub fn adopt(&mut self, sessions: Vec<String>, owner: &str) {
        for session in sessions {
            self.owners.insert(session, owner.to_owned());
        }
    }

    /// The thread this session serves.
    pub fn root_session(&self) -> Option<String> {
        self.threads
            .iter()
            .rfind(|thread| thread.subagent.is_none())
            .map(|thread| thread.session_id.clone())
    }

    /// The root turn a command settled before it ended, unless Stop reached it already.
    pub fn stop_seen(&mut self, id: u64) -> Option<String> {
        let run = self.runs.get_mut(&id).filter(|run| !run.settled)?;
        run.stop_seen = true;
        let asked = self.turns.get(&id).is_some_and(|turn| turn.interrupted);
        (!asked).then(|| run.provider_turn_id.clone())
    }

    /// The running root turn a provider turn id names, with its session.
    pub fn root_turn(&self, provider_turn_id: &str) -> Option<(String, u64)> {
        self.threads.iter().find_map(|thread| {
            let id = thread.active?;
            (self.turns.get(&id)?.oc.provider_turn_id() == provider_turn_id)
                .then(|| (thread.session_id.clone(), id))
        })
    }
}

impl Wake {
    fn admit(&self, runs: bool) {
        self.admission.send_if_modified(|admission| {
            let open = admission.is_none();
            if open {
                *admission = Some(runs);
            }
            open
        });
    }
}

fn is_native_tool(name: &str) -> bool {
    matches!(name, "code_search" | "apply_patch")
}

/// How OpenCode spells an MCP server in its tools' names.
fn tool_prefix(server: &str) -> String {
    server
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '-') {
                character
            } else {
                '_'
            }
        })
        .collect()
}

/// Whether a task call continues a child by its id.
fn resumes(part: &Value, session_id: &str) -> bool {
    part["state"]["input"]["task_id"] == session_id
}

/// `openCodeBoundaryAfterProviderTurn`: the first prompt after the kept turn, or `None` at head.
pub(super) fn boundary_after(turns: &[Value], selected: &str) -> Option<String> {
    let ordinal = |turn: &Value| turn["ordinal"].as_i64().unwrap_or_default();
    let selected = ordinal(turns.iter().find(|turn| turn["id"] == selected)?);
    let mut later: Vec<&Value> = turns
        .iter()
        .filter(|turn| ordinal(turn) > selected)
        .collect();
    later.sort_by_key(|turn| ordinal(turn));
    later
        .iter()
        .find_map(|turn| turn["nativeTurnRef"]["nativeId"].as_str())
        .map(str::to_owned)
}

/// The session a background compaction copied these messages from: its id, how many messages it
/// kept, and what they looked like then.
pub(super) fn compaction_source(messages: &[Value]) -> Option<(String, usize, String)> {
    let source = messages
        .iter()
        .flat_map(|entry| entry["parts"].as_array().into_iter().flatten())
        .filter(|part| part["type"] == "text" && part["synthetic"] == true)
        .filter_map(|part| part["metadata"].get(COMPACTED_FROM))
        .next_back()?;
    let count = source["count"].as_u64().filter(|count| *count > 0)?;
    Some((
        source["id"].as_str()?.to_owned(),
        usize::try_from(count).ok()?,
        source["snapshot"].as_str()?.to_owned(),
    ))
}

/// Metadata on the compacted copy's tail message naming the session it was copied from; earlier
/// turns' message ids live there, since a fork gives every message a new id.
pub(super) const COMPACTED_FROM: &str = "t3CompactedFrom";

/// `openCodeSnapshot`.
pub(super) fn snapshot(messages: &[Value]) -> String {
    Sha256::digest(json!(messages).to_string().as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// `openCodeForkContent`: a fork gives messages and parts new ids, so only their content and the
/// links between them compare.
pub(super) fn fork_content(messages: &[Value]) -> Value {
    let indices: HashMap<&str, usize> = messages
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| Some((entry["info"]["id"].as_str()?, index)))
        .collect();
    let link = |id: &Value| {
        id.as_str()
            .and_then(|id| indices.get(id))
            .map_or_else(|| id.clone(), |index| json!(index))
    };
    let without = |value: &Value, keys: &[&str]| {
        let mut value = value.clone();
        if let Some(fields) = value.as_object_mut() {
            for key in keys {
                fields.shift_remove(*key);
            }
        }
        value
    };
    messages
        .iter()
        .map(|entry| {
            let mut info = without(&entry["info"], &["id", "sessionID"]);
            if info["role"] == "assistant" {
                info["parentID"] = link(&info["parentID"]);
            }
            let parts: Vec<Value> = entry["parts"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|part| {
                    let mut part = without(part, &["id", "sessionID", "messageID"]);
                    if part["type"] == "compaction" && part.get("tail_start_id").is_some() {
                        part["tail_start_id"] = link(&part["tail_start_id"]);
                    }
                    part
                })
                .collect();
            json!({"info": info, "parts": parts})
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_child_keeps_only_its_own_denies() {
        let parent = permission_rules("approval-required", &[], &[]);
        let own = rule("edit", "secret/*", "deny");
        let widened = rule("bash", "*", "allow");
        let first = child_rules(&parent, &[own.clone(), widened, parent[0].clone()], &[]);
        assert_eq!(first.len(), parent.len() + 2);
        assert_eq!(first.last(), Some(&own));
        // Rewriting it for another policy drops the parent rules written before.
        let open = permission_rules("full-access", &[], &[]);
        assert_eq!(
            child_rules(&open, &first, &parent),
            [&open[..], &[child_rules_marker(), own]].concat()
        );
    }
}
