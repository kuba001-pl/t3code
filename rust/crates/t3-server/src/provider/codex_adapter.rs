//! The Codex adapter's mapping from `codex app-server` notifications and server requests to T3
//! domain events (`apps/server/src/orchestration-v2/Adapters/CodexAdapterV2.ts`:
//! `buildAgentMessageArtifacts`, the reasoning coalescer, `buildCommandExecutionArtifacts`,
//! `buildFileChangeArtifacts`, `buildWebSearchArtifacts`, `buildDynamicToolArtifacts`, the
//! `turn/plan/updated` todo list, the approval and user-input request handlers, token usage and
//! `finalizeCodexTurn`).
//!
//! `codex_outcome` maps what happens to the turn itself, `codex_items` image work and how tool
//! calls present themselves.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{Map, Value, json};

use super::codex_items::{APP_READ, drop_app, readable_app, tool_fields};
use super::codex_outcome::event_time;
use crate::orchestration::ids;
use crate::orchestration::sink::Event;
use crate::provider::acp_adapter::with_plan_step_durations;
use crate::time::now_iso;

pub const DRIVER: &str = "codex";

/// Text deltas are coalesced into one update per item per interval.
pub const TEXT_FLUSH_INTERVAL_MS: u64 = 50;
/// Proposed-plan deltas coalesce on a slower clock (`CODEX_PLAN_DELTA_FLUSH_INTERVAL_MS`).
pub const PLAN_FLUSH_INTERVAL_MS: u64 = 400;

/// What a turn needs to name and attribute its events.
#[derive(Clone)]
pub struct CodexContext {
    pub thread_id: String,
    pub run_id: String,
    pub root_node_id: String,
    pub provider_thread_id: String,
    pub provider_turn_id: String,
    pub provider_session_id: String,
    pub instance_id: String,
    pub attempt_id: String,
    pub native_turn_id: String,
    pub provider_turn_ordinal: i64,
    pub model: String,
    /// A native subagent's turn on its child thread: no run or attempt of its own; `run_id`
    /// only tags the events with the run that ingests them.
    pub child: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TextKind {
    Assistant,
    Reasoning,
    /// A proposed plan (`item/plan/delta`, the `plan` item).
    Plan,
}

struct Text {
    kind: TextKind,
    /// The native item the text belongs to (a reasoning part shares its item's id).
    native_item_id: String,
    started_at: String,
    text: String,
    dirty: bool,
    completed: bool,
}

/// A request the user must answer, kept until the answer arrives or the turn stops.
#[derive(Clone)]
pub struct Pending {
    pub transport_id: Value,
    pub request: Value,
    pub node: Value,
    pub turn_item: Value,
    pub kind: PendingKind,
    /// The native thread that asked and its runtime mode, which an answer for the session holds in.
    pub asked_in: Option<(String, String)>,
}

#[derive(Clone)]
pub enum PendingKind {
    Approval,
    /// `execCommandApproval` and `applyPatchApproval`.
    LegacyApproval,
    /// `item/permissions/requestApproval`: the permissions Codex asked for.
    Permissions(Value),
    UserInput,
    /// `mcpServer/elicitation/request`: what the server asked.
    Elicitation {
        payload: Value,
        /// T3's own request, whose answer it reads from the thread's MCP session.
        own: bool,
    },
}

/// A token breakdown; `cache_creation` is absent when Codex does not report cache writes.
#[derive(Clone, Copy, Default)]
struct TokenBreakdown {
    input: i64,
    cached: i64,
    cache_creation: Option<i64>,
    output: i64,
    reasoning: i64,
}

impl TokenBreakdown {
    fn of(usage: &Value) -> Self {
        let int = |key: &str| usage[key].as_i64().unwrap_or(0);
        Self {
            input: int("inputTokens"),
            cached: int("cachedInputTokens"),
            cache_creation: usage["cacheWriteInputTokens"].as_i64(),
            output: int("outputTokens"),
            reasoning: int("reasoningOutputTokens"),
        }
    }

    /// `codexTurnTokenUsageDelta`: `total` is thread-wide, `last` covers the newest response.
    fn delta(previous: Option<Self>, current: Self, last: Self) -> Self {
        let Some(previous) = previous.filter(|previous| {
            current.input >= previous.input
                && current.cached >= previous.cached
                && current.output >= previous.output
                && current.reasoning >= previous.reasoning
        }) else {
            return last;
        };
        Self {
            input: current.input - previous.input,
            cached: current.cached - previous.cached,
            cache_creation: match (current.cache_creation, previous.cache_creation) {
                (Some(current), Some(previous)) if current >= previous => Some(current - previous),
                _ => None,
            },
            output: current.output - previous.output,
            reasoning: current.reasoning - previous.reasoning,
        }
    }
}

struct TurnTokens {
    sum: TokenBreakdown,
    observed: bool,
    has_subagents: bool,
}

/// `CodexTurnTokenUsage.ts`, per native thread: the thread-wide total last reported and the live
/// turn's usage.
#[derive(Default)]
pub struct TurnTokenUsageState {
    baseline: Option<TokenBreakdown>,
    active_turn_id: Option<String>,
    by_turn_id: HashMap<String, TurnTokens>,
}

impl TurnTokenUsageState {
    fn turn(&mut self, turn_id: &str) -> &mut TurnTokens {
        self.by_turn_id
            .entry(turn_id.to_owned())
            .or_insert_with(|| TurnTokens {
                sum: TokenBreakdown {
                    cache_creation: Some(0),
                    ..TokenBreakdown::default()
                },
                observed: false,
                has_subagents: false,
            })
    }

    /// `markSubagentUsage`: the turn spawned or heard from a native subagent.
    pub fn mark_subagents(&mut self, turn_id: &str) {
        self.turn(turn_id).has_subagents = true;
    }

    /// `beginTurnTokenUsage`.
    pub fn begin(&mut self, turn_id: &str) {
        if self.active_turn_id.as_deref() != Some(turn_id) {
            self.by_turn_id.clear();
            self.active_turn_id = Some(turn_id.to_owned());
            self.turn(turn_id);
        }
    }

    /// `accumulateCodexTurnTokenUsage`.
    pub fn accumulate(&mut self, turn_id: &str, usage: &Value) {
        let current = TokenBreakdown::of(&usage["total"]);
        if self.active_turn_id.as_deref() != Some(turn_id) {
            // Late updates for a finished turn only move the baseline.
            self.baseline = Some(current);
            return;
        }
        let delta =
            TokenBreakdown::delta(self.baseline, current, TokenBreakdown::of(&usage["last"]));
        self.baseline = Some(current);
        let turn = self.turn(turn_id);
        if delta.input > 0 || delta.cached > 0 || delta.output > 0 || delta.reasoning > 0 {
            turn.observed = true;
        }
        turn.sum.input += delta.input;
        turn.sum.cached += delta.cached;
        turn.sum.output += delta.output;
        turn.sum.reasoning += delta.reasoning;
        turn.sum.cache_creation = match (turn.sum.cache_creation, delta.cache_creation) {
            (Some(sum), Some(delta)) => Some(sum + delta),
            _ => None,
        };
    }

    /// `completeCodexTurnTokenUsage`: the turn's `turnTokenUsage`.
    pub fn complete(&mut self, turn_id: &str, completed: bool, model: Option<&str>) -> Value {
        let usage = self.by_turn_id.remove(turn_id);
        if self.active_turn_id.as_deref() == Some(turn_id) {
            self.active_turn_id = None;
        }
        let has_subagents = usage.as_ref().is_some_and(|usage| usage.has_subagents);
        let mut value = match usage {
            Some(TurnTokens {
                sum,
                observed: true,
                ..
            }) => {
                // Codex counts cache reads and writes inside inputTokens.
                let mut value = json!({
                    "usageScope": "main_agent",
                    "cachedInputTokens": sum.cached.min(sum.input),
                });
                if let Some(creation) = sum.cache_creation {
                    value["cacheCreationTokens"] = json!(creation.min(sum.input));
                }
                value["reasoningTokens"] = json!(sum.reasoning.min(sum.output));
                value["hasSubagents"] = json!(has_subagents);
                value["usageStatus"] = json!(if completed { "complete" } else { "partial" });
                value["inputTokens"] = json!(sum.input);
                value["outputTokens"] = json!(sum.output);
                value
            }
            _ => {
                json!({"usageScope": "main_agent", "hasSubagents": has_subagents, "usageStatus": "unavailable"})
            }
        };
        if let Some(model) = model {
            value["models"] = json!([model]);
        }
        value
    }
}

/// The running tool items by id, in the order they started.
#[derive(Default)]
struct OpenTools(Vec<(String, (Value, Value))>);

impl OpenTools {
    fn insert(&mut self, id: String, tool: (Value, Value)) {
        match self.0.iter_mut().find(|(known, _)| *known == id) {
            Some((_, known)) => *known = tool,
            None => self.0.push((id, tool)),
        }
    }

    fn remove(&mut self, id: &str) -> Option<(Value, Value)> {
        let at = self.0.iter().position(|(known, _)| known == id)?;
        Some(self.0.remove(at).1)
    }
}

pub struct CodexTurn {
    pub ctx: CodexContext,
    /// When each native item was first seen (its `startedAt`).
    started: HashMap<String, String>,
    phases: HashMap<String, String>,
    /// File change kinds by item, for the approval prompt.
    file_changes: HashMap<String, BTreeMap<String, Value>>,
    texts: Vec<(String, Text)>,
    pub(super) outcome: super::codex_outcome::Outcome,
    pub(super) images: super::codex_items::ImageWork,
    /// Final answers still open, in the order they started (`finalAnswerItemIdsByTurn`).
    open_answers: Vec<String>,
    completed_answers: HashSet<String>,
    /// Final answers a retry cut off, and whether a later one replaced each.
    retried_answers: Vec<(String, bool)>,
    async_messages: HashSet<String>,
    /// The turn was sent a prompt, and whether Codex recorded it: Codex can answer `turn/start`
    /// before that, so an interrupted turn may have dropped it.
    pub sent_prompt: bool,
    pub(super) prompt_recorded: bool,
    prompt_dropped: bool,
    /// The assistant messages the finished turn reported.
    reported_messages: HashSet<String>,
    /// Finished calls whose MCP App is still being read (`pendingMcpAppCaptures`).
    apps: Vec<(String, Value)>,
    /// The turn has ended; what its background work still reports is written at once.
    pub(super) settled: bool,
    /// The run goes on in a new native turn, so nothing here was cut off.
    pub(super) continues: bool,
    /// Tool items still running, with their last turn item and node.
    open_tools: OpenTools,
    /// The terminal each command runs in, by item id.
    processes: HashMap<String, String>,
    plan: Option<(String, String, Option<Value>)>,
    /// Proposed plan ids by native item (`resolvePlanId`).
    proposed_plans: HashMap<String, String>,
    /// The turn's `turnTokenUsage`, taken from the session's usage state before `finish`.
    pub turn_token_usage: Value,
    pub turn_started_at: String,
    pub interrupted: bool,
    /// The model Codex reported running the turn (`reportedTurnModel`), when it reported one.
    pub executed_model: Option<String>,
}

fn native_ref(native_id: &str) -> Value {
    json!({"driver": DRIVER, "nativeId": native_id, "strength": "strong"})
}

fn node_id(native_id: &str) -> String {
    format!("node:provider:{DRIVER}:native-item:{}", ids::enc(native_id))
}

pub(crate) fn turn_item_id(native_id: &str) -> String {
    format!(
        "turn-item:provider:{DRIVER}:native-item:{}",
        ids::enc(native_id)
    )
}

fn message_id(native_id: &str) -> String {
    format!(
        "message:provider:{DRIVER}:native-item:{}",
        ids::enc(native_id)
    )
}

pub fn provider_turn_id(native_turn_id: &str) -> String {
    format!(
        "provider-turn:provider:{DRIVER}:native-turn:{}",
        ids::enc(native_turn_id)
    )
}

/// Codex's epoch seconds as the ISO time T3 records (`codexTimestamp`).
pub fn codex_timestamp(seconds: Option<i64>) -> String {
    seconds.map_or_else(now_iso, |seconds| {
        crate::time::format_iso(seconds.saturating_mul(1000))
    })
}

/// `codexItemStatus`: the node and turn item status of a native item status.
fn item_status(status: Option<&str>) -> (&'static str, bool) {
    match status {
        Some("completed") => ("completed", true),
        Some("failed") => ("failed", true),
        Some("declined") => ("cancelled", true),
        _ => ("running", false),
    }
}

impl CodexTurn {
    pub fn new(ctx: CodexContext) -> Self {
        Self {
            ctx,
            started: HashMap::new(),
            phases: HashMap::new(),
            file_changes: HashMap::new(),
            texts: Vec::new(),
            outcome: super::codex_outcome::Outcome::default(),
            images: super::codex_items::ImageWork::default(),
            open_answers: Vec::new(),
            completed_answers: HashSet::new(),
            retried_answers: Vec::new(),
            async_messages: HashSet::new(),
            sent_prompt: false,
            prompt_recorded: false,
            prompt_dropped: false,
            reported_messages: HashSet::new(),
            apps: Vec::new(),
            settled: false,
            continues: false,
            open_tools: OpenTools::default(),
            processes: HashMap::new(),
            plan: None,
            proposed_plans: HashMap::new(),
            turn_token_usage: Value::Null,
            turn_started_at: now_iso(),
            interrupted: false,
            executed_model: None,
        }
    }

    /// The `runId` records carry: a child thread's turn belongs to no run.
    pub fn run_json(&self) -> Value {
        if self.ctx.child {
            Value::Null
        } else {
            json!(self.ctx.run_id)
        }
    }

    pub(super) fn event(&self, kind: &'static str, node: Option<&str>, payload: Value) -> Event {
        Event::new(&self.ctx.thread_id, kind, &now_iso(), payload)
            .run(Some(&self.ctx.run_id))
            .node(node)
            .driver(Some(DRIVER))
            .instance(Some(&self.ctx.instance_id))
    }

    /// How many rows took a place in the turn so far (`itemPositions`).
    pub(super) fn positions(&self) -> usize {
        self.started.len()
    }

    pub(super) fn start_position(&mut self, native_id: &str, at: &str) {
        self.started
            .entry(native_id.to_owned())
            .or_insert_with(|| at.to_owned());
    }

    pub(super) fn started_at(&mut self, native_id: &str) -> String {
        self.started
            .entry(native_id.to_owned())
            .or_insert_with(now_iso)
            .clone()
    }

    /// The provider turn record, `running` until [`Self::finish`].
    pub fn provider_turn(&self) -> Value {
        json!({
            "id": self.ctx.provider_turn_id,
            "providerThreadId": self.ctx.provider_thread_id,
            "nodeId": self.ctx.root_node_id,
            "runAttemptId": if self.ctx.child { Value::Null } else { json!(self.ctx.attempt_id) },
            "nativeTurnRef": native_ref(&self.ctx.native_turn_id),
            "ordinal": self.ctx.provider_turn_ordinal,
            "status": "running",
            "startedAt": self.turn_started_at,
            "completedAt": null,
        })
    }

    fn turn_event(&self, payload: Value) -> Event {
        self.event(
            "provider-turn.updated",
            Some(&self.ctx.root_node_id),
            payload,
        )
    }

    /// The running provider turn, once Codex reports it started.
    pub fn started_event(&self) -> Event {
        self.turn_event(self.provider_turn())
    }

    pub(super) fn base_node(
        &self,
        native_id: &str,
        id: &str,
        kind: &str,
        status: &str,
        started_at: &str,
        completed_at: &Value,
    ) -> Value {
        json!({
            "id": id,
            "threadId": self.ctx.thread_id,
            "runId": self.run_json(),
            "parentNodeId": self.ctx.root_node_id,
            "rootNodeId": self.ctx.root_node_id,
            "kind": kind,
            "status": status,
            "countsForRun": false,
            "providerThreadId": self.ctx.provider_thread_id,
            "providerTurnId": self.ctx.provider_turn_id,
            "nativeItemRef": native_ref(native_id),
            "runtimeRequestId": null,
            "checkpointScopeId": null,
            "startedAt": started_at,
            "completedAt": completed_at,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn base_item(
        &self,
        native_id: &str,
        id: &str,
        node_id: &str,
        status: &str,
        started_at: &str,
        completed_at: &Value,
        updated_at: &str,
        extra: Value,
    ) -> Value {
        let mut item = json!({
            "id": id,
            "threadId": self.ctx.thread_id,
            "runId": self.run_json(),
            "nodeId": node_id,
            "providerThreadId": self.ctx.provider_thread_id,
            "providerTurnId": self.ctx.provider_turn_id,
            "nativeItemRef": native_ref(native_id),
            "parentItemId": null,
            "ordinal": 0,
            "status": status,
            "title": null,
            "startedAt": started_at,
            "completedAt": completed_at,
            "updatedAt": updated_at,
        });
        if let (Value::Object(item), Value::Object(extra)) = (&mut item, extra) {
            item.extend(extra);
        }
        item
    }

    pub fn has_dirty_text(&self) -> bool {
        self.texts
            .iter()
            .any(|(_, text)| text.dirty && text.kind != TextKind::Plan)
    }

    /// An MCP server's failed startup as a `system_notice` row of this turn.
    pub fn mcp_startup_notice(&mut self, server: &str, message: &str, sign_in: bool) -> Event {
        let native_id = format!("mcp-startup-failed:{}:{server}", self.ctx.provider_turn_id);
        let at = self.started_at(&native_id);
        let node_id = self.ctx.root_node_id.clone();
        let mut extra = json!({"type": "system_notice",
            "title": format!("MCP server {server} failed to start"), "message": message});
        if sign_in {
            extra["mcpSignIn"] = json!({"server": server});
        }
        let mut item = self.base_item(
            &native_id,
            &turn_item_id(&native_id),
            &node_id,
            "completed",
            &at,
            &json!(at),
            &at,
            extra,
        );
        item["nativeItemRef"]["strength"] = json!("weak");
        self.event("turn-item.updated", Some(&node_id), item)
    }

    /// Whether a proposed plan has deltas since its last update.
    pub fn has_dirty_plan(&self) -> bool {
        self.texts
            .iter()
            .any(|(_, text)| text.dirty && text.kind == TextKind::Plan)
    }

    /// Routes one notification for this turn.
    pub fn on_notification(&mut self, method: &str, params: &Value) -> Vec<Event> {
        if let Some(turn_id) = params["turnId"].as_str()
            && turn_id != self.ctx.native_turn_id
        {
            return Vec::new();
        }
        match method {
            "item/started" => self.on_item_started(params),
            "item/completed" => self.on_item_completed(params),
            APP_READ => self.on_app(params),
            "error" => self.on_error(params),
            "hook/completed" => self.on_hook(&params["run"]),
            "item/autoApprovalReview/completed" => {
                self.on_auto_review(params);
                Vec::new()
            }
            "item/agentMessage/delta" => {
                let recovered = self.recover();
                let item_id = params["itemId"].as_str().unwrap_or_default().to_owned();
                self.append(
                    item_id.clone(),
                    TextKind::Assistant,
                    &item_id,
                    params["delta"].as_str().unwrap_or_default(),
                );
                recovered
            }
            "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
                let delta = params["delta"].as_str().unwrap_or_default();
                if delta.is_empty() {
                    return Vec::new();
                }
                let recovered = self.recover();
                let item_id = params["itemId"].as_str().unwrap_or_default();
                let (stream, index) = if method == "item/reasoning/summaryTextDelta" {
                    ("summary", params["summaryIndex"].as_i64().unwrap_or(0))
                } else {
                    ("content", params["contentIndex"].as_i64().unwrap_or(0))
                };
                let key = self.reasoning_key(item_id, stream, index);
                self.append(key, TextKind::Reasoning, item_id, delta);
                recovered
            }
            "item/plan/delta" => {
                let recovered = self.recover();
                let item_id = params["itemId"].as_str().unwrap_or_default().to_owned();
                self.append(
                    item_id.clone(),
                    TextKind::Plan,
                    &item_id,
                    params["delta"].as_str().unwrap_or_default(),
                );
                recovered
            }
            "turn/plan/updated" => {
                let mut events = self.recover();
                events.extend(self.on_plan(params));
                events
            }
            "thread/tokenUsage/updated" => self.on_tokens(&params["tokenUsage"]),
            _ => Vec::new(),
        }
    }

    fn on_item_started(&mut self, params: &Value) -> Vec<Event> {
        let item = &params["item"];
        let id = item["id"].as_str().unwrap_or_default();
        let at = event_time(&params["startedAtMs"]);
        let kind = item["type"].as_str().unwrap_or_default();
        match kind {
            "contextCompaction" => return vec![self.on_compaction(id, "running", &at)],
            "userMessage" => {
                self.prompt_recorded = true;
                return Vec::new();
            }
            "subAgentActivity" => return Vec::new(),
            _ => {}
        }
        let mut events = self.recover();
        if kind != "reasoning" {
            self.start_position(id, &at);
        }
        events.extend(self.on_item(item, false));
        events
    }

    fn on_item_completed(&mut self, params: &Value) -> Vec<Event> {
        let item = &params["item"];
        match item["type"].as_str() {
            Some("contextCompaction") => {
                let id = item["id"].as_str().unwrap_or_default();
                vec![self.on_compaction(id, "completed", &event_time(&params["completedAtMs"]))]
            }
            Some("userMessage") => {
                self.prompt_recorded = true;
                Vec::new()
            }
            _ => self.on_item(item, true),
        }
    }

    /// Final answers still open when Codex retries: its next attempt may write them again.
    pub(super) fn note_retried_answers(&mut self) {
        for id in &self.open_answers {
            if !self
                .retried_answers
                .iter()
                .any(|(retried, _)| retried == id)
            {
                self.retried_answers.push((id.clone(), false));
            }
        }
    }

    /// The reasoning coalescer's part key: `JSON.stringify([turnId, itemId, stream, index])`.
    fn reasoning_key(&self, item_id: &str, stream: &str, index: i64) -> String {
        serde_json::to_string(&json!([self.ctx.native_turn_id, item_id, stream, index]))
            .unwrap_or_default()
    }

    fn append(&mut self, key: String, kind: TextKind, native_item_id: &str, delta: &str) {
        if delta.is_empty() {
            return;
        }
        let started_at = self.started_at(&key);
        match self.texts.iter_mut().find(|(k, _)| *k == key) {
            Some((_, text)) => {
                text.text.push_str(delta);
                text.dirty = true;
            }
            None => self.texts.push((
                key,
                Text {
                    kind,
                    native_item_id: native_item_id.to_owned(),
                    started_at,
                    text: delta.to_owned(),
                    dirty: true,
                    completed: false,
                },
            )),
        }
    }

    /// The process ids of the turn's running commands (`collectTrackedTerminals`).
    pub fn terminals(&self) -> Vec<String> {
        let open = self.open_tools.0.iter();
        open.filter_map(|(id, _)| self.processes.get(id).cloned())
            .collect()
    }

    /// Emits every assistant and reasoning text with deltas since its last update.
    pub fn flush_text(&mut self) -> Vec<Event> {
        self.flush(false)
    }

    /// Emits every proposed plan with deltas since its last update.
    pub fn flush_plans(&mut self) -> Vec<Event> {
        self.flush(true)
    }

    fn flush(&mut self, plans: bool) -> Vec<Event> {
        // Stopped text is written once, cut off, when the turn settles.
        if self.interrupted {
            return Vec::new();
        }
        let dirty: Vec<String> = self
            .texts
            .iter()
            .filter(|(_, text)| {
                text.dirty && !text.completed && (text.kind == TextKind::Plan) == plans
            })
            .map(|(key, _)| key.clone())
            .collect();
        dirty
            .into_iter()
            .flat_map(|key| self.write_text(&key, false, None))
            .collect()
    }

    fn write_text(&mut self, key: &str, completed: bool, final_text: Option<&str>) -> Vec<Event> {
        let Some(index) = self.texts.iter().position(|(k, _)| k == key) else {
            return Vec::new();
        };
        let (kind, native_item_id, started_at, text) = {
            let text = &mut self.texts[index].1;
            if let Some(final_text) = final_text {
                text.text = final_text.to_owned();
            }
            text.dirty = false;
            text.completed = completed;
            (
                text.kind,
                text.native_item_id.clone(),
                text.started_at.clone(),
                text.text.clone(),
            )
        };
        let interrupted = self.interrupted && !completed;
        let ends = completed || interrupted;
        let answer = kind == TextKind::Assistant && self.open_answers.iter().any(|id| id == key);
        if answer {
            // Other vendors' models leave messages untagged; only a tagged answer can repeat one.
            let tagged = self
                .phases
                .get(key)
                .is_some_and(|phase| phase == "final_answer");
            let answered = !self.completed_answers.is_empty();
            let repeats = if ends {
                answered && (text.is_empty() || tagged && self.completed_answers.contains(&text))
            } else {
                tagged && (answered || self.open_answers.first().is_none_or(|first| first != key))
            };
            if repeats {
                return Vec::new();
            }
            if ends {
                self.images.answer = Some((key.to_owned(), text.clone(), interrupted));
                self.completed_answers.insert(text.clone());
            }
        }
        let now = now_iso();
        let status = if interrupted {
            "interrupted"
        } else if completed {
            "completed"
        } else {
            "running"
        };
        let completed_at = if completed || interrupted {
            json!(now)
        } else {
            Value::Null
        };
        let node_id = node_id(key);
        let item_id = turn_item_id(key);
        let streaming = !completed && !interrupted;
        match kind {
            TextKind::Assistant => self.assistant_events(key, &started_at, status, &text),
            TextKind::Plan => {
                let plan_id = self
                    .proposed_plans
                    .entry(native_item_id.clone())
                    .or_insert_with(|| ids::plan(&self.ctx.thread_id, DRIVER, &self.ctx.run_id))
                    .clone();
                let node = self.base_node(
                    &native_item_id,
                    &node_id,
                    "plan",
                    status,
                    &started_at,
                    &completed_at,
                );
                // A finished proposal stays active until Implement consumes it.
                let plan = json!({
                    "id": plan_id,
                    "threadId": self.ctx.thread_id,
                    "runId": self.run_json(),
                    "nodeId": node_id,
                    "kind": "proposed_plan",
                    "status": "active",
                    "markdown": text,
                });
                let item = self.base_item(
                    &native_item_id,
                    &item_id,
                    &node_id,
                    status,
                    &started_at,
                    &completed_at,
                    &now,
                    json!({"type": "proposed_plan", "planId": plan_id, "markdown": text,
                        "streaming": streaming}),
                );
                vec![
                    self.event("node.updated", Some(&node_id), node),
                    self.event("plan.updated", Some(&node_id), plan),
                    self.event("turn-item.updated", Some(&node_id), item),
                ]
            }
            TextKind::Reasoning => {
                let node = self.base_node(
                    &native_item_id,
                    &node_id,
                    "reasoning",
                    status,
                    &started_at,
                    &completed_at,
                );
                let item = self.base_item(
                    &native_item_id,
                    &item_id,
                    &node_id,
                    status,
                    &started_at,
                    &completed_at,
                    &now,
                    json!({"type": "reasoning", "text": text, "streaming": streaming}),
                );
                vec![
                    self.event("node.updated", Some(&node_id), node),
                    self.event("turn-item.updated", Some(&node_id), item),
                ]
            }
        }
    }

    /// `buildAgentMessageArtifacts`: only finished text is a message; the turn item streams.
    fn assistant_events(&self, id: &str, started_at: &str, status: &str, text: &str) -> Vec<Event> {
        let now = now_iso();
        let streaming = status == "running";
        let completed_at = if streaming { Value::Null } else { json!(now) };
        let (node_id, message_id) = (node_id(id), message_id(id));
        let node = self.base_node(
            id,
            &node_id,
            "assistant_message",
            status,
            started_at,
            &completed_at,
        );
        let mut events = vec![self.event("node.updated", Some(&node_id), node)];
        if !matches!(status, "running" | "cancelled") {
            let message = json!({
                "createdBy": "agent",
                "creationSource": "provider",
                "id": message_id,
                "threadId": self.ctx.thread_id,
                "runId": self.run_json(),
                "nodeId": node_id,
                "role": "assistant",
                "text": text,
                "attachments": [],
                "streaming": false,
                "createdAt": started_at,
                "updatedAt": now,
            });
            events.push(self.event("message.updated", Some(&node_id), message));
        }
        let mut extra = Map::new();
        extra.insert("type".into(), json!("assistant_message"));
        if let Some(phase) = self.phases.get(id) {
            extra.insert("phase".into(), json!(phase));
        }
        if self.async_messages.contains(id) {
            extra.insert("delivery".into(), json!("async"));
        }
        extra.insert("messageId".into(), json!(message_id));
        extra.insert("text".into(), json!(text));
        extra.insert("streaming".into(), json!(streaming));
        let item = self.base_item(
            id,
            &turn_item_id(id),
            &node_id,
            status,
            started_at,
            &completed_at,
            &now,
            Value::Object(extra),
        );
        events.push(self.event("turn-item.updated", Some(&node_id), item));
        events
    }

    /// A finished answer in full, over what its row showed before.
    pub(super) fn write_answer(&mut self, id: &str, text: &str, interrupted: bool) -> Vec<Event> {
        let started_at = self.started_at(id);
        let status = if interrupted {
            "interrupted"
        } else {
            "completed"
        };
        self.assistant_events(id, &started_at, status, text)
    }

    fn on_agent_message(&mut self, id: &str, item: &Value, completed: bool) -> Vec<Event> {
        let asynchronous = item["delivery"] == "async";
        if completed
            && asynchronous
            && let Some(questions) = item["questions"].as_array().filter(|list| !list.is_empty())
        {
            self.open_answers.retain(|open| open != id);
            return self.async_questions(id, questions);
        }
        if let Some(phase) = item["phase"].as_str() {
            self.phases.insert(id.to_owned(), phase.to_owned());
        }
        if asynchronous {
            self.async_messages.insert(id.to_owned());
        }
        let answers = item["phase"].is_null() || item["phase"] == "final_answer";
        if answers && !self.open_answers.iter().any(|open| open == id) {
            self.open_answers.push(id.to_owned());
        }
        let started_at = self.started_at(id);
        if !completed {
            if answers {
                self.retried_answers.retain(|(retried, _)| retried != id);
            }
            return Vec::new();
        }
        let text = item["text"].as_str().unwrap_or_default();
        self.open_text(id, TextKind::Assistant, started_at);
        let events = self.write_text(id, true, Some(text));
        self.open_answers.retain(|open| open != id);
        self.retried_answers.retain(|(retried, _)| retried != id);
        if answers && !text.trim().is_empty() {
            for (_, superseded) in &mut self.retried_answers {
                *superseded = true;
            }
        }
        events
    }

    /// Questions Codex asks without waiting: the answer goes back as a message.
    fn async_questions(&mut self, id: &str, questions: &[Value]) -> Vec<Event> {
        let questions: Vec<Value> = questions
            .iter()
            .enumerate()
            .map(|(index, question)| {
                let options: Vec<Value> = question["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|label| json!({"label": label, "description": ""}))
                    .collect();
                json!({"id": index.to_string(), "header": "Question",
                    "question": question["title"], "options": options})
            })
            .collect();
        let (mut request, node, mut item) =
            self.question_card(id, &format!("async:{id}"), &questions);
        request["responseCapability"] = json!({"type": "message"});
        item["responseMode"] = json!("message");
        self.card_events(&request, &node, &item)
    }

    fn open_text(&mut self, key: &str, kind: TextKind, started_at: String) {
        if !self.texts.iter().any(|(open, _)| open == key) {
            self.texts.push((
                key.to_owned(),
                Text {
                    kind,
                    native_item_id: key.to_owned(),
                    started_at,
                    text: String::new(),
                    dirty: false,
                    completed: false,
                },
            ));
        }
    }

    fn on_item(&mut self, item: &Value, completed: bool) -> Vec<Event> {
        let Some(id) = item["id"].as_str().map(str::to_owned) else {
            return Vec::new();
        };
        match item["type"].as_str().unwrap_or_default() {
            "agentMessage" => self.on_agent_message(&id, item, completed),
            "reasoning" => {
                if !completed {
                    return Vec::new();
                }
                let mut events = Vec::new();
                for stream in ["summary", "content"] {
                    let parts = item[stream].as_array().cloned().unwrap_or_default();
                    for (index, part) in parts.iter().enumerate() {
                        let key = self.reasoning_key(&id, stream, index as i64);
                        let final_text = part.as_str().unwrap_or_default();
                        if !self.texts.iter().any(|(k, _)| *k == key) {
                            if final_text.is_empty() {
                                continue;
                            }
                            self.append(key.clone(), TextKind::Reasoning, &id, final_text);
                        }
                        let final_text = Some(final_text).filter(|text| !text.is_empty());
                        events.extend(self.write_text(&key, true, final_text));
                    }
                }
                // Parts that streamed but the completed item no longer lists.
                let leftover: Vec<String> = self
                    .texts
                    .iter()
                    .filter(|(_, text)| text.native_item_id == id && !text.completed)
                    .map(|(key, _)| key.clone())
                    .collect();
                for key in leftover {
                    events.extend(self.write_text(&key, true, None));
                }
                events
            }
            "commandExecution" => {
                if let Some(process) = item["processId"].as_str() {
                    self.processes.insert(id.clone(), process.to_owned());
                }
                let mut output = item["aggregatedOutput"].clone();
                if item["status"] == "declined"
                    && let Some(denial) = self.take_denial(&id)
                    && output.as_str().is_none_or(str::is_empty)
                {
                    output = json!(denial);
                }
                self.tool_item(&id, item, |turn| {
                    let mut extra = Map::new();
                    if item["status"] == "declined" {
                        extra.insert("toolNonExecutionKind".into(), json!("declined"));
                    }
                    extra.insert("type".into(), json!("command_execution"));
                    extra.insert("input".into(), item["command"].clone());
                    if !output.is_null() {
                        extra.insert("output".into(), output);
                    }
                    if !item["exitCode"].is_null() {
                        extra.insert("exitCode".into(), item["exitCode"].clone());
                    }
                    // Matches the continuation offered when it completes after the turn; a
                    // subagent's command wakes no one.
                    if !turn.ctx.child {
                        extra.insert("completionWake".into(), json!("always"));
                    }
                    Some(Value::Object(extra))
                })
            }
            "fileChange" => {
                let changes = item["changes"].as_array().cloned().unwrap_or_default();
                let kinds = self.file_changes.entry(id.clone()).or_default();
                for change in &changes {
                    if let Some(path) = change["path"].as_str() {
                        kinds.insert(path.to_owned(), change["kind"].clone());
                    }
                }
                // Shown once settled; a pending approval lists its paths meanwhile.
                if !completed {
                    return Vec::new();
                }
                self.tool_item(&id, item, |_| {
                    let first = changes.first()?;
                    let mut extra = Map::new();
                    if item["status"] == "declined" {
                        extra.insert("toolNonExecutionKind".into(), json!("declined"));
                    }
                    extra.insert("type".into(), json!("file_change"));
                    extra.insert("fileName".into(), first["path"].clone());
                    let lone_add_or_delete = first["kind"]["type"] != "update"
                        && first["diff"].as_str().is_some_and(|d| !d.is_empty());
                    let diff = if changes.len() > 1 || lone_add_or_delete {
                        file_change_patch(&changes)
                    } else {
                        first["diff"].as_str().unwrap_or_default().to_owned()
                    };
                    extra.insert("diffStr".into(), json!(diff));
                    extra.insert(
                        "changes".into(),
                        Value::Array(
                            changes
                                .iter()
                                .map(|change| {
                                    let kind = &change["kind"];
                                    match kind["move_path"].as_str() {
                                        Some(to) if kind["type"] == "update" => json!({
                                            "operation": kind["type"], "path": to,
                                            "oldPath": change["path"],
                                        }),
                                        _ => json!({"operation": kind["type"], "path": change["path"]}),
                                    }
                                })
                                .collect(),
                        ),
                    );
                    Some(Value::Object(extra))
                })
            }
            "webSearch" => {
                let item = item.clone();
                let status = if completed { "completed" } else { "running" };
                self.tool_item_with_status(&id, status, |_| {
                    let patterns = web_search_patterns(&item);
                    let mut extra = Map::new();
                    extra.insert("type".into(), json!("web_search"));
                    if !patterns.is_empty() {
                        extra.insert("patterns".into(), json!(patterns));
                    }
                    Some(Value::Object(extra))
                })
            }
            "plan" => {
                self.started_at(&id);
                if !completed {
                    return Vec::new();
                }
                let text = item["text"].as_str().unwrap_or_default();
                let started_at = self.started_at(&id);
                self.open_text(&id, TextKind::Plan, started_at);
                self.write_text(&id, true, (!text.is_empty()).then_some(text))
            }
            "mcpToolCall" | "dynamicToolCall" => {
                if completed && readable_app(item).is_some() {
                    self.open_tools.remove(&id);
                    self.apps.push((id, item.clone()));
                    return Vec::new();
                }
                self.dynamic_tool(&id, item)
            }
            "imageGeneration" => self.on_image_job(&id, item, completed),
            "imageView" if completed => {
                let call = json!({"type": "dynamicToolCall", "tool": "view_image",
                    "arguments": {"path": item["path"]}});
                let mut extra = Value::Object(tool_fields(&call, "completed"));
                extra["type"] = json!("dynamic_tool");
                extra["viewedImagePath"] = item["path"].clone();
                self.untracked_tool(&id, "completed", extra)
            }
            _ => Vec::new(),
        }
    }

    fn dynamic_tool(&mut self, id: &str, item: &Value) -> Vec<Event> {
        let (status, _) = item_status(item["status"].as_str());
        let mut extra = Value::Object(tool_fields(item, status));
        extra["type"] = json!("dynamic_tool");
        self.tool_item_with_status(id, status, |_| Some(extra))
    }

    /// A finished call's row with the app it shows; without one it is a plain row. The turn may
    /// have settled the row already, which leaves the app without a use.
    fn on_app(&mut self, params: &Value) -> Vec<Event> {
        let id = &params["itemId"];
        let Some(index) = self.apps.iter().position(|(waiting, _)| id == waiting) else {
            drop_app(params);
            return Vec::new();
        };
        let (id, item) = self.apps.remove(index);
        let mut events = self.dynamic_tool(&id, &item);
        if !params["app"].is_null()
            && let Some(row) = events.last_mut()
        {
            let mut result = item["result"].clone();
            if item["status"] == "failed" {
                result["isError"] = json!(true);
            }
            row.payload["output"] = super::mcp_app::output(params["app"].clone(), result);
        }
        events
    }

    fn tool_item(
        &mut self,
        id: &str,
        item: &Value,
        build: impl FnOnce(&Self) -> Option<Value>,
    ) -> Vec<Event> {
        let (status, _) = item_status(item["status"].as_str());
        self.tool_item_with_status(id, status, build)
    }

    fn tool_item_with_status(
        &mut self,
        id: &str,
        status: &str,
        build: impl FnOnce(&Self) -> Option<Value>,
    ) -> Vec<Event> {
        let Some(extra) = build(self) else {
            return Vec::new();
        };
        let events = self.untracked_tool(id, status, extra);
        if status != "running" {
            self.open_tools.remove(id);
        } else if let [node, item] = events.as_slice() {
            let tool = (node.payload.clone(), item.payload.clone());
            self.open_tools.insert(id.to_owned(), tool);
        }
        events
    }

    /// A tool call's node and row, which the turn's end leaves alone.
    pub(super) fn untracked_tool(&mut self, id: &str, status: &str, extra: Value) -> Vec<Event> {
        let started_at = self.started_at(id);
        let now = now_iso();
        let completed_at = if status == "running" {
            Value::Null
        } else {
            json!(now)
        };
        let node_id = node_id(id);
        let node = self.base_node(
            id,
            &node_id,
            "tool_call",
            status,
            &started_at,
            &completed_at,
        );
        let item = self.base_item(
            id,
            &turn_item_id(id),
            &node_id,
            status,
            &started_at,
            &completed_at,
            &now,
            extra,
        );
        vec![
            self.event("node.updated", Some(&node_id), node),
            self.event("turn-item.updated", Some(&node_id), item),
        ]
    }

    fn on_plan(&mut self, params: &Value) -> Vec<Event> {
        let entries = params["plan"].as_array().cloned().unwrap_or_default();
        let now = now_iso();
        let native_id = format!("turn-plan:{}", self.ctx.native_turn_id);
        self.start_position(&native_id, &now);
        let (plan_id, started_at, previous) = self.plan.take().unwrap_or_else(|| {
            (
                ids::plan(&self.ctx.thread_id, DRIVER, &self.ctx.run_id),
                now.clone(),
                None,
            )
        });
        let steps: Vec<Value> = entries
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let status = match entry["status"].as_str() {
                    Some("completed") => "completed",
                    Some("inProgress") => "running",
                    _ => "pending",
                };
                let text = entry["step"]
                    .as_str()
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map_or_else(|| format!("Step {}", index + 1), str::to_owned);
                json!({"id": format!("step-{}", index + 1), "text": text, "status": status})
            })
            .collect();
        let explanation = params["explanation"]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty());
        let node_id = node_id(&native_id);
        let mut plan = json!({
            "id": plan_id,
            "threadId": self.ctx.thread_id,
            "runId": self.run_json(),
            "nodeId": node_id,
            "status": "active",
            "kind": "todo_list",
            "steps": steps,
        });
        if let Some(explanation) = explanation {
            plan["explanation"] = json!(explanation);
        }
        let stamped = with_plan_step_durations(&plan, previous.as_ref(), &now);
        let mut extra = json!({"type": "todo_list", "planId": plan_id, "steps": plan["steps"]});
        if let Some(explanation) = explanation {
            extra["explanation"] = json!(explanation);
        }
        // Each update is a whole snapshot; nothing later completes the item.
        let completed_at = json!(now);
        let node = self.base_node(
            &native_id,
            &node_id,
            "todo_list",
            "completed",
            &started_at,
            &completed_at,
        );
        let item = self.base_item(
            &native_id,
            &turn_item_id(&native_id),
            &node_id,
            "completed",
            &started_at,
            &completed_at,
            &now,
            extra,
        );
        self.plan = Some((plan_id, started_at, Some(stamped.clone())));
        vec![
            self.event("node.updated", Some(&node_id), node),
            self.event("plan.updated", Some(&node_id), stamped),
            self.event("turn-item.updated", Some(&node_id), item),
        ]
    }

    fn on_tokens(&mut self, usage: &Value) -> Vec<Event> {
        let last = &usage["last"];
        let int = |value: &Value| value.as_i64().unwrap_or(0).max(0);
        let mut turn = self.provider_turn();
        turn["tokenUsage"] = json!({
            "usedTokens": int(&last["totalTokens"]),
            "maxTokens": usage["modelContextWindow"],
            "inputTokens": int(&last["inputTokens"]),
            "cachedInputTokens": int(&last["cachedInputTokens"]),
            "outputTokens": int(&last["outputTokens"]),
            "reasoningOutputTokens": int(&last["reasoningOutputTokens"]),
            "updatedAt": now_iso(),
        });
        vec![self.turn_event(turn)]
    }

    fn request_node(
        &self,
        node_id: &str,
        parent: &str,
        kind: &str,
        native_id: &str,
        request_id: &str,
        now: &str,
    ) -> Value {
        json!({
            "id": node_id,
            "threadId": self.ctx.thread_id,
            "runId": self.run_json(),
            "parentNodeId": parent,
            "rootNodeId": self.ctx.root_node_id,
            "kind": kind,
            "status": "waiting",
            "countsForRun": false,
            "providerThreadId": self.ctx.provider_thread_id,
            "providerTurnId": self.ctx.provider_turn_id,
            "nativeItemRef": native_ref(native_id),
            "runtimeRequestId": request_id,
            "checkpointScopeId": null,
            "startedAt": now,
            "completedAt": null,
        })
    }

    fn runtime_request(
        &self,
        request_id: &str,
        node_id: &str,
        native_id: &str,
        kind: &str,
        now: &str,
    ) -> Value {
        json!({
            "id": request_id,
            "nodeId": node_id,
            "providerTurnId": self.ctx.provider_turn_id,
            "nativeRequestRef": native_ref(native_id),
            "kind": kind,
            "status": "pending",
            "responseCapability": {"type": "live", "providerSessionId": self.ctx.provider_session_id},
            "createdAt": now,
            "resolvedAt": null,
        })
    }

    /// A server request for this turn: an approval or a question becomes pending; anything else
    /// returns `None` and is answered with an error.
    /// `subagent_node` is the subagent whose child turn asked (`approvalOwnerCodexTurn`): the
    /// approval then hangs off that subagent on this, the owning root turn.
    pub fn on_request(
        &mut self,
        transport_id: Value,
        method: &str,
        params: &Value,
        subagent_node: Option<&str>,
    ) -> Option<(Pending, Vec<Event>)> {
        match method {
            "item/commandExecution/requestApproval"
            | "item/fileChange/requestApproval"
            | "item/permissions/requestApproval" => {
                let item_id = params["itemId"].as_str()?.to_owned();
                let (kind, prompt, pending_kind) = match method {
                    "item/commandExecution/requestApproval" => (
                        "command",
                        command_approval_prompt(params),
                        PendingKind::Approval,
                    ),
                    "item/fileChange/requestApproval" => (
                        "file-change",
                        file_change_approval_prompt(params, self.file_changes.get(&item_id)),
                        PendingKind::Approval,
                    ),
                    _ => {
                        let permissions = &params["permissions"];
                        (
                            permissions_request_kind(permissions),
                            permissions_approval_prompt(permissions),
                            PendingKind::Permissions(permissions.clone()),
                        )
                    }
                };
                let mut fields = Map::new();
                if let Some(prompt) = prompt {
                    fields.insert("prompt".into(), json!(prompt));
                }
                if let Some(reason) = params["reason"].as_str().map(str::trim)
                    && !reason.is_empty()
                {
                    fields.insert("reason".into(), json!(reason));
                }
                let native_request = params["approvalId"].as_str().unwrap_or(&item_id);
                Some(self.approval_card(
                    transport_id,
                    &item_id,
                    native_request,
                    kind,
                    fields,
                    subagent_node,
                    pending_kind,
                ))
            }
            "item/tool/requestUserInput" => {
                let item_id = params["itemId"].as_str()?.to_owned();
                let questions = params["questions"].as_array()?;
                let (request, node, item) = self.question_card(&item_id, &item_id, questions);
                let events = self.card_events(&request, &node, &item);
                Some((
                    Pending {
                        transport_id,
                        request,
                        node,
                        turn_item: item,
                        kind: PendingKind::UserInput,
                        asked_in: None,
                    },
                    events,
                ))
            }
            // The approvals of older app-servers name the call and its conversation.
            "execCommandApproval" | "applyPatchApproval" => {
                let call_id = params["callId"].as_str()?.to_owned();
                let (kind, prompt) = if method == "applyPatchApproval" {
                    let changes = params["fileChanges"]
                        .as_object()
                        .into_iter()
                        .flatten()
                        .map(|(path, change)| (path.clone(), change.clone()))
                        .collect();
                    (
                        "file-change",
                        file_change_approval_prompt(params, Some(&changes)),
                    )
                } else {
                    let words = params["command"].as_array().into_iter().flatten();
                    let command: Vec<&str> = words.filter_map(Value::as_str).collect();
                    let asked = json!({"command": command.join(" "), "cwd": params["cwd"]});
                    ("command", command_approval_prompt(&asked))
                };
                let mut fields = Map::new();
                if let Some(prompt) = prompt {
                    fields.insert("prompt".into(), json!(prompt));
                }
                if let Some(reason) = params["reason"].as_str().map(str::trim)
                    && !reason.is_empty()
                {
                    fields.insert("reason".into(), json!(reason));
                }
                let native_request = params["approvalId"].as_str().unwrap_or(&call_id);
                Some(self.approval_card(
                    transport_id,
                    &call_id,
                    native_request,
                    kind,
                    fields,
                    None,
                    PendingKind::LegacyApproval,
                ))
            }
            _ => None,
        }
    }

    /// `buildUserInputRequestArtifacts`: the request, its node and its row.
    fn question_card(
        &mut self,
        item_id: &str,
        native_request: &str,
        questions: &[Value],
    ) -> (Value, Value, Value) {
        let text = |value: &Value, fallback: &str| {
            let text = value
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty());
            json!(text.unwrap_or(fallback))
        };
        let questions: Vec<Value> = questions
            .iter()
            .enumerate()
            .map(|(index, question)| {
                let options: Vec<Value> = question["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                    .map(|(index, option)| {
                        let label = option["label"].as_str().unwrap_or_default();
                        json!({"label": text(&option["label"], &format!("Option {}", index + 1)),
                            "description": text(&option["description"], label)})
                    })
                    .collect();
                json!({"id": text(&question["id"], &format!("question-{}", index + 1)),
                    "header": text(&question["header"], "Question"),
                    "question": text(&question["question"], "Choose an answer."),
                    "options": options})
            })
            .collect();
        let now = now_iso();
        self.start_position(item_id, &now);
        let request_id = ids::runtime_request(DRIVER, &self.ctx.provider_turn_id, native_request);
        let node_id = node_id(item_id);
        let node = self.request_node(
            &node_id,
            &self.ctx.root_node_id,
            "user_input_request",
            item_id,
            &request_id,
            &now,
        );
        let request =
            self.runtime_request(&request_id, &node_id, native_request, "user_input", &now);
        let item = self.base_item(
            item_id,
            &turn_item_id(item_id),
            &node_id,
            "waiting",
            &now,
            &Value::Null,
            &now,
            json!({"type": "user_input_request", "requestId": request_id, "questions": questions}),
        );
        (request, node, item)
    }

    fn card_events(&self, request: &Value, node: &Value, item: &Value) -> Vec<Event> {
        let node_id = node["id"].as_str();
        vec![
            self.event("node.updated", node_id, node.clone()),
            self.event("turn-item.updated", node_id, item.clone()),
            self.event("runtime-request.updated", node_id, request.clone()),
        ]
    }

    /// The card for what an MCP server asks; `own` is the request when T3's own tools ask.
    pub(crate) fn on_elicitation(
        &mut self,
        transport_id: Value,
        payload: &Value,
        subagent_node: Option<&str>,
        own: Option<&crate::mcp::client_input::KeptRequest>,
    ) -> (Pending, Vec<Event>) {
        let native_id = if payload["mode"] == "url" {
            super::str_field(payload, "elicitationId")
                .unwrap_or_default()
                .to_owned()
        } else {
            format!(
                "mcp-elicitation:{}",
                super::str_field(payload, "serverName").unwrap_or_default()
            )
        };
        let (app, options) = super::mcp_elicitation::describe(payload);
        let mut extra = Map::new();
        extra.insert("prompt".into(), payload["message"].clone());
        match own {
            None => {
                extra.insert("appName".into(), json!(app));
            }
            Some(request) => {
                if let Some(hooks) = &request.push_hooks {
                    extra.insert("pushHooks".into(), hooks.clone());
                }
            }
        }
        extra.insert("options".into(), options);
        self.approval_card(
            transport_id,
            &native_id,
            &native_id,
            "mcp-elicitation",
            extra,
            subagent_node,
            PendingKind::Elicitation {
                payload: payload.clone(),
                own: own.is_some(),
            },
        )
    }

    /// `buildApprovalRequestArtifacts`: the request, its node and its row with `fields`.
    #[allow(clippy::too_many_arguments)]
    fn approval_card(
        &mut self,
        transport_id: Value,
        native_id: &str,
        native_request: &str,
        kind: &str,
        fields: Map<String, Value>,
        subagent_node: Option<&str>,
        pending_kind: PendingKind,
    ) -> (Pending, Vec<Event>) {
        let now = now_iso();
        self.start_position(&format!("{native_id}:approval:{native_request}"), &now);
        let request_id = ids::runtime_request(DRIVER, &self.ctx.provider_turn_id, native_request);
        let node_id = ids::approval_node(&request_id);
        let node = self.request_node(
            &node_id,
            &subagent_node.map_or_else(|| self::node_id(native_id), str::to_owned),
            "approval_request",
            native_id,
            &request_id,
            &now,
        );
        let request = self.runtime_request(&request_id, &node_id, native_request, kind, &now);
        let mut extra = Map::new();
        extra.insert("type".into(), json!("approval_request"));
        extra.insert("requestId".into(), json!(request_id));
        extra.insert("requestKind".into(), json!(kind));
        extra.extend(fields);
        let item = self.base_item(
            native_id,
            &ids::approval_turn_item(&request_id),
            &node_id,
            "waiting",
            &now,
            &Value::Null,
            &now,
            Value::Object(extra),
        );
        let events = self.card_events(&request, &node, &item);
        let pending = Pending {
            transport_id,
            request,
            node,
            turn_item: item,
            kind: pending_kind,
            asked_in: None,
        };
        (pending, events)
    }

    /// `cancelPendingRuntimeRequests`: a stopped turn's open questions and approvals.
    pub fn cancel_events(&self, pending: &Pending) -> Vec<Event> {
        let now = now_iso();
        let node_id = pending.node["id"].as_str().map(str::to_owned);
        let mut request = pending.request.clone();
        request["status"] = json!("cancelled");
        request["resolvedAt"] = json!(now);
        let mut node = pending.node.clone();
        node["status"] = json!("cancelled");
        node["completedAt"] = json!(now);
        let mut item = pending.turn_item.clone();
        item["status"] = json!("cancelled");
        item["completedAt"] = json!(now);
        item["updatedAt"] = json!(now);
        vec![
            self.event("runtime-request.updated", node_id.as_deref(), request),
            self.event("node.updated", node_id.as_deref(), node),
            self.event("turn-item.updated", node_id.as_deref(), item),
        ]
    }

    /// What Codex's `turn/completed` says about the messages it recorded.
    pub fn note_end(&mut self, native: &Value) {
        let items = native["items"].as_array().map_or(&[][..], Vec::as_slice);
        self.prompt_dropped = native["status"] == "interrupted"
            && self.sent_prompt
            && !self.prompt_recorded
            && !items.iter().any(|item| item["type"] == "userMessage");
        self.reported_messages = items
            .iter()
            .filter(|item| item["type"] == "agentMessage")
            .filter_map(|item| item["id"].as_str().map(str::to_owned))
            .collect();
    }

    /// Open text ends: finished, or cut off when the turn did not complete.
    fn end_texts(&mut self, completed: bool) -> Vec<Event> {
        let mut events = Vec::new();
        let interrupted = std::mem::replace(&mut self.interrupted, !completed);
        for kind in [TextKind::Assistant, TextKind::Reasoning, TextKind::Plan] {
            let open: Vec<String> = self
                .texts
                .iter()
                .filter(|(_, text)| text.kind == kind && !text.completed)
                .map(|(key, _)| key.clone())
                .collect();
            for key in open {
                // A retry replaced this answer, and Codex no longer lists it.
                let replaced = completed
                    && self.retried_answers.contains(&(key.clone(), true))
                    && !self.reported_messages.contains(&key);
                if replaced {
                    let started_at = self.started_at(&key);
                    events.extend(self.assistant_events(&key, &started_at, "cancelled", ""));
                } else {
                    events.extend(self.write_text(&key, completed, None));
                }
            }
        }
        self.interrupted = interrupted;
        self.texts.clear();
        events
    }

    /// `finalizeCodexTurn`: a retry, open text, compactions and images end, then the provider turn
    /// settles with its token usage, then what a stopped turn leaves running.
    pub fn finish(&mut self, status: &str, completed_at: &str) -> Vec<Event> {
        let completed = status == "completed";
        let mut events = self.end_retry(status);
        events.extend(self.end_texts(completed || self.continues));
        events.extend(self.end_compactions(status, completed_at));
        events.extend(self.show_images());
        if !completed {
            events.extend(self.cancel_images());
        }
        let mut turn = self.provider_turn();
        turn["status"] = json!(status);
        turn["completedAt"] = json!(completed_at);
        if self.prompt_dropped {
            turn["promptDropped"] = json!(true);
        }
        turn["turnTokenUsage"] = std::mem::take(&mut self.turn_token_usage);
        if let Some(model) = &self.executed_model {
            turn["model"] = json!(model);
        }
        events.push(self.turn_event(turn));
        // Open calls end after the turn that ran them (`finalizeCodexTurn`). A finished turn leaves
        // its commands and persistent tools running.
        let now = now_iso();
        let stopped = if completed { "cancelled" } else { status };
        let mut tools = std::mem::take(&mut self.open_tools).0;
        // Commands end first, then searches, then other tools.
        let rank = |item: &Value| match item["type"].as_str() {
            Some("command_execution") => 0,
            Some("web_search") => 1,
            _ => 2,
        };
        tools.sort_by(|(_, (_, left)), (_, (_, right))| {
            (rank(left), left["startedAt"].as_str())
                .cmp(&(rank(right), right["startedAt"].as_str()))
        });
        let mut waiting = std::mem::take(&mut self.apps);
        for (id, (node, item)) in tools {
            if completed && (rank(&item) == 0 || item["input"]["persistent"] == true) {
                self.open_tools.insert(id, (node, item));
                continue;
            }
            if !completed && rank(&item) > 0 {
                events.extend(self.end_apps(&mut waiting));
            }
            events.extend(self.close_tool(node, item, stopped, &now));
        }
        if completed {
            self.apps = waiting;
        } else {
            events.extend(self.end_apps(&mut waiting));
        }
        self.settled = true;
        events
    }

    /// `terminalizeMcpAppCaptures`: calls whose app was not read in time show as plain rows.
    fn end_apps(&mut self, apps: &mut Vec<(String, Value)>) -> Vec<Event> {
        std::mem::take(apps)
            .into_iter()
            .flat_map(|(id, item)| self.dynamic_tool(&id, &item))
            .collect()
    }

    fn close_tool(&self, mut node: Value, mut item: Value, status: &str, now: &str) -> Vec<Event> {
        node["status"] = json!(status);
        node["completedAt"] = json!(now);
        item["status"] = json!(status);
        item["completedAt"] = json!(now);
        item["updatedAt"] = json!(now);
        if let Value::Object(item) = &mut item {
            item.remove("completionWake");
        }
        let node_id = node["id"].as_str().map(str::to_owned);
        vec![
            self.event("node.updated", node_id.as_deref(), node),
            self.event("turn-item.updated", node_id.as_deref(), item),
        ]
    }

    /// `turnHasRetainedBackgroundWork`: a command or persistent tool outlives this turn.
    pub fn has_background_work(&self) -> bool {
        self.images.is_pending()
            || !self.apps.is_empty()
            || self.open_tools.0.iter().any(|(_, (_, item))| {
                item["type"] == "command_execution" || item["input"]["persistent"] == true
            })
    }

    /// A Stop after the turn ended reaches everything it left running.
    pub fn end_background(&mut self) -> Vec<Event> {
        let now = now_iso();
        let mut tools = std::mem::take(&mut self.open_tools).0;
        tools.sort_by(|(_, (_, left)), (_, (_, right))| {
            let rank = |item: &Value| item["type"] != "command_execution";
            (rank(left), left["startedAt"].as_str())
                .cmp(&(rank(right), right["startedAt"].as_str()))
        });
        let mut events: Vec<Event> = tools
            .into_iter()
            .flat_map(|(_, (node, item))| self.close_tool(node, item, "interrupted", &now))
            .collect();
        let mut waiting = std::mem::take(&mut self.apps);
        events.extend(self.end_apps(&mut waiting));
        events.extend(self.cancel_images());
        events
    }

    /// The turn's running commands with the process id Codex gave each, if any.
    pub fn running_commands(&self) -> Vec<(String, Option<String>)> {
        self.open_tools
            .0
            .iter()
            .filter(|(_, (_, item))| item["type"] == "command_execution")
            .map(|(id, _)| (id.clone(), self.processes.get(id).cloned()))
            .collect()
    }

    /// `terminalizeRunningCommandItems` for the commands `ids` names, in start order.
    pub fn close_commands(&mut self, ids: &[String], status: &str) -> Vec<Event> {
        let now = now_iso();
        let mut tools: Vec<(Value, Value)> = ids
            .iter()
            .filter_map(|id| self.open_tools.remove(id))
            .collect();
        tools.sort_by(|(left, _), (right, _)| {
            left["startedAt"].as_str().cmp(&right["startedAt"].as_str())
        });
        tools
            .into_iter()
            .flat_map(|(node, item)| self.close_tool(node, item, status, &now))
            .collect()
    }
}

/// The JSON-RPC result answering a pending request with the user's response.
pub fn answer_result(
    pending: &Pending,
    decision: Option<&str>,
    answers: Option<&Map<String, Value>>,
) -> Value {
    match &pending.kind {
        PendingKind::Permissions(permissions) => match decision {
            Some("accept") => json!({"permissions": permissions, "scope": "turn"}),
            Some("acceptForSession") => json!({"permissions": permissions, "scope": "session"}),
            _ => json!({"permissions": {}, "scope": "turn"}),
        },
        PendingKind::Approval => {
            let decision = match decision {
                Some("accept") => "accept",
                Some("acceptForSession" | "acceptAlways") => "acceptForSession",
                Some("decline") => "decline",
                _ => "cancel",
            };
            json!({"decision": decision})
        }
        PendingKind::LegacyApproval => json!({"decision": match decision {
            Some("accept") => json!("approved"),
            Some("acceptForSession" | "acceptAlways") => json!("approved_for_session"),
            Some("decline") => json!({"denied": {"rejection": "User declined the request."}}),
            _ => json!("abort"),
        }}),
        PendingKind::Elicitation { payload, .. } => {
            super::mcp_elicitation::response(payload, decision.unwrap_or("cancel"))
        }
        PendingKind::UserInput => {
            let mut out = Map::new();
            for (id, value) in answers.into_iter().flatten() {
                let list: Vec<Value> = match value {
                    Value::Array(values) => values
                        .iter()
                        .map(|value| json!(super::claude_adapter::json_for_tool(value)))
                        .collect(),
                    Value::Null => Vec::new(),
                    value => vec![json!(super::claude_adapter::json_for_tool(value))],
                };
                out.insert(id.clone(), json!({"answers": list}));
            }
            json!({"answers": out})
        }
    }
}

/// The cancelled answer for a request a stopped turn leaves open.
pub fn cancelled_result(pending: &Pending) -> Value {
    match pending.kind {
        PendingKind::Approval => json!({"decision": "cancel"}),
        PendingKind::LegacyApproval => json!({"decision": "abort"}),
        PendingKind::Permissions(_) => json!({"permissions": {}, "scope": "turn"}),
        PendingKind::UserInput => json!({"answers": {}}),
        PendingKind::Elicitation { .. } => json!({"action": "cancel"}),
    }
}

/// `providerRequestKindFromPermissions`: Codex is replacing the `read`/`write` lists with
/// `entries`, which also carry globs and special paths.
fn permissions_request_kind(permissions: &Value) -> &'static str {
    let file_system = &permissions["fileSystem"];
    let requests = |access: &str| {
        file_system[access]
            .as_array()
            .is_some_and(|paths| !paths.is_empty())
            || file_system["entries"]
                .as_array()
                .is_some_and(|entries| entries.iter().any(|entry| entry["access"] == access))
    };
    if requests("write") {
        "file-change"
    } else if requests("read") {
        "file-read"
    } else {
        "command"
    }
}

/// `codexFileSystemPathLabel`.
fn file_system_path_label(path: &Value) -> String {
    match path["type"].as_str() {
        Some("path") => path["path"].as_str().unwrap_or_default().to_owned(),
        Some("glob_pattern") => path["pattern"].as_str().unwrap_or_default().to_owned(),
        _ => {
            let special = &path["value"];
            let joined = |parts: [Option<&str>; 2]| {
                parts
                    .into_iter()
                    .flatten()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join("/")
            };
            match special["kind"].as_str() {
                Some("root") => "/ (entire filesystem)".into(),
                Some("slash_tmp") => "/tmp".into(),
                Some("tmpdir") => "temporary directory".into(),
                Some("minimal") => "minimal system paths".into(),
                Some("project_roots") => {
                    joined([Some("project roots"), special["subpath"].as_str()])
                }
                _ => {
                    let label = joined([special["path"].as_str(), special["subpath"].as_str()]);
                    if label.is_empty() {
                        "unknown path".into()
                    } else {
                        label
                    }
                }
            }
        }
    }
}

/// `codexPermissionsApprovalPrompt`: Codex may list a path both in the legacy lists and in
/// `entries`.
fn permissions_approval_prompt(permissions: &Value) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut add = |line: String| {
        if !lines.contains(&line) {
            lines.push(line);
        }
    };
    let file_system = &permissions["fileSystem"];
    for access in ["read", "write"] {
        for path in file_system[access].as_array().into_iter().flatten() {
            if let Some(path) = path.as_str() {
                add(format!("{access} {path}"));
            }
        }
    }
    for entry in file_system["entries"].as_array().into_iter().flatten() {
        add(format!(
            "{} {}",
            entry["access"].as_str().unwrap_or_default(),
            file_system_path_label(&entry["path"])
        ));
    }
    if permissions["network"]["enabled"] == true {
        add("network".into());
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// `codexCommandApprovalPrompt`.
fn command_approval_prompt(params: &Value) -> Option<String> {
    let mut lines = Vec::new();
    if let Some(command) = params["command"].as_str().filter(|c| !c.trim().is_empty()) {
        lines.push(command.to_owned());
    }
    if let Some(cwd) = params["cwd"].as_str().filter(|c| !c.trim().is_empty()) {
        lines.push(format!("cwd {cwd}"));
    }
    let network = &params["networkApprovalContext"];
    if network.is_object() {
        lines.push(format!(
            "network {} {}",
            network["protocol"].as_str().unwrap_or_default(),
            network["host"].as_str().unwrap_or_default()
        ));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// `codexFileChangeApprovalPrompt`: every changed path, then the write grant.
fn file_change_approval_prompt(
    params: &Value,
    kinds: Option<&BTreeMap<String, Value>>,
) -> Option<String> {
    let mut lines: Vec<String> = kinds
        .into_iter()
        .flatten()
        .map(|(path, kind)| {
            let kind_type = kind["type"].as_str().unwrap_or_default();
            match kind["move_path"].as_str() {
                Some(to) if kind_type == "update" => format!("{kind_type} {path} -> {to}"),
                _ => format!("{kind_type} {path}"),
            }
        })
        .collect();
    if let Some(root) = params["grantRoot"]
        .as_str()
        .map(str::trim)
        .filter(|r| !r.is_empty())
    {
        lines.push(format!("write {root}"));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn web_search_patterns(item: &Value) -> Vec<String> {
    let action = &item["action"];
    let mut patterns: Vec<String> = match action["type"].as_str() {
        Some("search") => {
            let mut list: Vec<String> = action["queries"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|q| q.as_str().map(str::to_owned))
                .collect();
            if list.is_empty()
                && let Some(query) = action["query"].as_str()
            {
                list.push(query.to_owned());
            }
            list
        }
        Some("openPage") => action["url"]
            .as_str()
            .map(str::to_owned)
            .into_iter()
            .collect(),
        Some("findInPage") => [action["pattern"].as_str(), action["url"].as_str()]
            .into_iter()
            .flatten()
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    };
    if patterns.is_empty()
        && let Some(query) = item["query"].as_str()
    {
        patterns.push(query.to_owned());
    }
    patterns.retain(|p| !p.trim().is_empty());
    patterns.dedup();
    patterns
}

/// `quoteGitPatchPath` + always-quoted form.
fn quoted_patch_path(path: &str) -> String {
    let mut out = String::from("\"");
    for ch in path.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// `codexFileChangePatch`: one Git section per file.
fn file_change_patch(changes: &[Value]) -> String {
    changes
        .iter()
        .map(|change| {
            let path = change["path"].as_str().unwrap_or_default();
            let kind = change["kind"]["type"].as_str().unwrap_or("update");
            let new_path = change["kind"]["move_path"]
                .as_str()
                .filter(|_| kind == "update")
                .unwrap_or(path);
            let diff = change["diff"].as_str().unwrap_or_default();
            let git = format!(
                "diff --git {} {}\n",
                quoted_patch_path(&format!("a/{path}")),
                quoted_patch_path(&format!("b/{new_path}"))
            );
            let section = if kind == "update" && diff.starts_with("diff --git ") {
                diff.to_owned()
            } else if kind == "update" && diff.starts_with("--- ") {
                format!("{git}{diff}")
            } else {
                let mut hunks = diff.to_owned();
                if kind != "update" && !diff.is_empty() {
                    let has_final_newline = diff.ends_with('\n');
                    let mut lines: Vec<&str> = diff.split('\n').collect();
                    if has_final_newline {
                        lines.pop();
                    }
                    let added = kind == "add";
                    let range = format!("1,{}", lines.len());
                    let sign = if added { "+" } else { "-" };
                    hunks = format!(
                        "@@ -{} +{} @@\n{}\n{}",
                        if added { "0,0" } else { &range },
                        if added { &range } else { "0,0" },
                        lines
                            .iter()
                            .map(|line| format!("{sign}{line}"))
                            .collect::<Vec<_>>()
                            .join("\n"),
                        if has_final_newline {
                            ""
                        } else {
                            "\\ No newline at end of file\n"
                        }
                    );
                }
                let before = if kind == "add" {
                    "/dev/null".to_owned()
                } else {
                    quoted_patch_path(&format!("a/{path}"))
                };
                let after = if kind == "delete" {
                    "/dev/null".to_owned()
                } else {
                    quoted_patch_path(&format!("b/{new_path}"))
                };
                format!("{git}--- {before}\n+++ {after}\n{hunks}")
            };
            if section.ends_with('\n') {
                section
            } else {
                format!("{section}\n")
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> CodexContext {
        CodexContext {
            thread_id: "t".into(),
            run_id: "run:thread:t:ordinal:1".into(),
            root_node_id: "node:root".into(),
            provider_thread_id: "pt".into(),
            provider_turn_id: provider_turn_id("turn-1"),
            provider_session_id: "provider-session:provider-instance:codex:shared".into(),
            instance_id: "codex".into(),
            attempt_id: "a".into(),
            native_turn_id: "turn-1".into(),
            provider_turn_ordinal: 1,
            model: "gpt-6-luna".into(),
            child: false,
        }
    }

    #[test]
    fn added_file_patch_matches_git() {
        let patch = file_change_patch(&[
            json!({"path": "/w/a.txt", "kind": {"type": "add"}, "diff": "hi\n"}),
        ]);
        assert_eq!(
            patch,
            "diff --git \"a//w/a.txt\" \"b//w/a.txt\"\n--- /dev/null\n+++ \"b//w/a.txt\"\n@@ -0,0 +1,1 @@\n+hi\n"
        );
    }

    #[test]
    fn reasoning_parts_are_keyed_like_the_coalescer() {
        let mut turn = CodexTurn::new(ctx());
        turn.on_notification(
            "item/reasoning/summaryTextDelta",
            &json!({"turnId": "turn-1", "itemId": "rs_1", "delta": "**A**", "summaryIndex": 0}),
        );
        let events = turn.on_notification(
            "item/completed",
            &json!({"turnId": "turn-1", "item": {"type": "reasoning", "id": "rs_1", "summary": ["**A**"], "content": []}}),
        );
        let item = events
            .iter()
            .find(|e| e.kind == "turn-item.updated")
            .unwrap();
        assert_eq!(
            item.payload["id"],
            "turn-item:provider:codex:native-item:%5B%22turn-1%22%2C%22rs_1%22%2C%22summary%22%2C0%5D"
        );
        assert_eq!(item.payload["nativeItemRef"]["nativeId"], "rs_1");
        assert_eq!(item.payload["status"], "completed");
        assert_eq!(item.payload["text"], "**A**");
    }

    #[test]
    fn command_approval_parents_to_its_tool() {
        let mut turn = CodexTurn::new(ctx());
        turn.on_notification(
            "item/started",
            &json!({"turnId": "turn-1", "item": {"type": "commandExecution", "id": "exec-1",
                "command": "/bin/bash -lc 'printf hi > a'", "status": "inProgress",
                "aggregatedOutput": null, "exitCode": null}}),
        );
        let (pending, events) = turn
            .on_request(
                json!(0),
                "item/commandExecution/requestApproval",
                &json!({"turnId": "turn-1", "itemId": "exec-1", "command": "ls", "cwd": "/w"}),
                None,
            )
            .unwrap();
        assert_eq!(events[0].payload["parentNodeId"], node_id("exec-1"));
        assert_eq!(pending.turn_item["prompt"], "ls\ncwd /w");
        assert_eq!(
            answer_result(&pending, Some("accept"), None),
            json!({"decision": "accept"})
        );
    }
}
