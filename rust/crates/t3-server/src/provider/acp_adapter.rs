//! The generic ACP adapter's mapping from ACP session updates to T3 domain events
//! (`packages/provider-acp/src/server/adapter.ts`: `appendText`/`writeTextSegment`, `emitTool`
//! with `buildAcpStandardToolTurnItem`, `emitPlan`, `beginApprovalRequest`,
//! `beginUserInputRequest`), plus the ingestor's plan step timing
//! (`ProviderEventIngestor.withPlanStepDurations`). Tool calls are in [`super::acp_tools`],
//! permission rules in [`super::acp_permission`].

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};

use regex::Regex;
use serde_json::{Map, Value, json};

use super::acp::AcpError;
use super::acp_devin;
use super::acp_elicitation::Form;
use super::acp_flavor;
use super::acp_flavor::FlavorKind;
use super::acp_permission::{self, Disposition};
use super::acp_subagents::{self, Subagents};
use super::acp_tools::{self, Pace, ToolState};
use super::acp_updates::{COMPACTION_PREFIX, PlanContent, SessionWork};
use super::antigravity;
use super::failure::Failure;
use crate::orchestration::ids;
use crate::orchestration::sink::Event;
use crate::time::now_iso;

/// What a turn needs to know to name and attribute its events.
#[derive(Clone)]
pub struct TurnContext {
    pub thread_id: String,
    pub run_id: String,
    pub root_node_id: String,
    pub provider_thread_id: String,
    pub provider_turn_id: String,
    pub provider_session_id: String,
    pub instance_id: String,
    pub driver: String,
    /// `<sessionId>:turn:<n>`.
    pub native_turn_id: String,
    pub native_thread_id: String,
    pub runtime_mode: String,
    pub cwd: String,
    /// The thread's other folders (`workspace.extraRoots`).
    pub extra_roots: Vec<String>,
    pub flavor: FlavorKind,
    /// The thread as the turn found it, which its subagents' threads start from.
    pub app_thread: Value,
    pub model_selection: Value,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextKind {
    /// A prompt someone else gave the agent.
    User,
    Reasoning,
    Assistant,
}

impl TextKind {
    const ALL: [Self; 3] = [Self::User, Self::Reasoning, Self::Assistant];

    fn label(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Reasoning => "reasoning",
            Self::Assistant => "assistant",
        }
    }
}

#[derive(Clone)]
struct Segment {
    native_item_id: String,
    started_at: String,
    /// The agent's `messageId` for the text, when it names one.
    source_message_id: Option<String>,
    text: String,
    emitted: bool,
    dirty: bool,
    /// The reply is an answer of its own, whatever the agent says after it.
    is_final: bool,
}

#[derive(Default)]
struct Tool {
    state: Option<ToolState>,
    pace: Pace,
    started_at: Option<String>,
    /// fx reported the call's failure as Stop's own cancellation.
    stopped: bool,
}

pub(super) struct PlanState {
    pub id: String,
    pub started_at: String,
    pub native_item_id: String,
    /// The turn that made the plan: later turns of the session go on with it.
    pub origin: TurnContext,
    pub latest: Option<Value>,
}

/// A request the user must answer, kept until the answer arrives or the turn stops.
#[derive(Clone)]
pub struct PendingRequest {
    pub transport_id: Value,
    pub request: Value,
    pub node: Value,
    pub turn_item: Value,
    pub kind: PendingKind,
}

#[derive(Clone)]
pub enum PendingKind {
    /// `execute`: the approval is for running a command.
    Approval { options: Vec<Value>, execute: bool },
    Question {
        form: Form,
        /// Antigravity's own shape of the form.
        asked: Option<antigravity::AskForm>,
    },
    /// A question Antigravity asks as a permission request.
    Choice { params: Value },
}

/// A model request the agent tries again.
struct Retry {
    failure: Value,
    attempt: u32,
    started_at: String,
}

pub struct AcpTurn {
    pub ctx: TurnContext,
    retry: Option<Retry>,
    current: HashMap<TextKind, Segment>,
    next_segment: HashMap<TextKind, usize>,
    /// Named segments already closed, reopened when their message continues.
    closed_named: HashMap<(TextKind, String), Segment>,
    tools: HashMap<String, Tool>,
    /// The tools' ids in the order the agent started them.
    tool_order: Vec<String>,
    /// Commands the agent goes on with after the turn (`unawaitedToolCallIds`).
    pub(super) released: HashSet<String>,
    /// The reply's closed segments since the last tool call (`closingAssistantSegments`).
    closing: Vec<Segment>,
    /// The nodes as last written: an unchanged node is not written again (`isNodeStored`).
    nodes: HashMap<String, Value>,
    /// The turn's rows so far, which number its notices.
    items: HashSet<String>,
    pub(super) plans: HashMap<String, PlanState>,
    pub(super) work: Arc<Mutex<SessionWork>>,
    /// The prompt this turn sent, until the agent echoes it (`outgoingPrompt`).
    pub outgoing: Option<Value>,
    pub(super) echoed: Option<String>,
    /// The tokens the session held as last reported.
    pub context_used: Option<Value>,
    /// The agent compacted the session itself.
    pub compacted: bool,
    pub interrupted: bool,
    pub(super) subagents: Subagents,
}

/// One flush of a dirty text segment is due.
pub const TEXT_FLUSH_INTERVAL_MS: u64 = 50;

impl AcpTurn {
    pub fn new(ctx: TurnContext) -> Self {
        Self {
            ctx,
            retry: None,
            current: HashMap::new(),
            next_segment: HashMap::new(),
            closed_named: HashMap::new(),
            tools: HashMap::new(),
            tool_order: Vec::new(),
            released: HashSet::new(),
            closing: Vec::new(),
            nodes: HashMap::new(),
            items: HashSet::new(),
            plans: HashMap::new(),
            work: Arc::default(),
            outgoing: None,
            echoed: None,
            context_used: None,
            compacted: false,
            interrupted: false,
            subagents: Subagents::default(),
        }
    }

    /// Shares what outlives one turn of the session.
    #[must_use]
    pub fn with_session(mut self, work: Arc<Mutex<SessionWork>>) -> Self {
        self.work = work;
        self
    }

    pub(super) fn key(&self, native_item_id: &str) -> String {
        ids::native_key(&self.ctx.instance_id, native_item_id)
    }

    pub(super) fn event(&self, kind: &'static str, node_id: Option<&str>, payload: Value) -> Event {
        Event::new(&self.ctx.thread_id, kind, &now_iso(), payload)
            .run(Some(&self.ctx.run_id))
            .node(node_id)
            .driver(Some(&self.ctx.driver))
            .instance(Some(&self.ctx.instance_id))
    }

    pub(super) fn native_ref(&self, native_id: &str, strength: &str) -> Value {
        json!({"driver": self.ctx.driver, "nativeId": native_id, "strength": strength})
    }

    pub fn has_dirty_text(&self) -> bool {
        self.current.values().any(|segment| segment.dirty)
    }

    /// Routes one `session/update` notification.
    pub fn on_update(&mut self, update: &Value) -> Vec<Event> {
        let kind = update["sessionUpdate"].as_str().unwrap_or_default();
        self.remember_terminals(update);
        let recovered = !matches!(
            kind,
            "tool_call_update" | "plan" | "plan_update" | "plan_removed"
        ) && super::acp_wake::has_output(update);
        let mut events = if recovered {
            self.end_retry("completed")
        } else {
            Vec::new()
        };
        events.extend(self.on_known_update(kind, update));
        events
    }

    fn on_known_update(&mut self, kind: &str, update: &Value) -> Vec<Event> {
        match kind {
            "agent_message_chunk" | "agent_thought_chunk" => {
                let kind = if kind == "agent_message_chunk" {
                    TextKind::Assistant
                } else {
                    TextKind::Reasoning
                };
                match acp_tools::display_text(&update["content"]) {
                    Some(text) => self.append_text(
                        kind,
                        &text,
                        update["messageId"].as_str().filter(|id| !id.is_empty()),
                    ),
                    None => Vec::new(),
                }
            }
            "tool_call" | "tool_call_update" => self.on_tool(update),
            "plan" => self.on_plan("legacy", Some(PlanContent::Steps(&update["entries"]))),
            _ => self.on_other_update(kind, update),
        }
    }

    /// `appendText`: a named message continues its own segment; another name closes it.
    fn append_text(&mut self, kind: TextKind, text: &str, message_id: Option<&str>) -> Vec<Event> {
        if text.is_empty() {
            return Vec::new();
        }
        let mut events = Vec::new();
        for other in TextKind::ALL {
            if other != kind {
                events.extend(self.close_text(other));
            }
        }
        if let (Some(segment), Some(id)) = (self.current.get(&kind), message_id)
            && segment
                .source_message_id
                .as_deref()
                .is_some_and(|current| current != id)
        {
            events.extend(self.close_text(kind));
        }
        match self.current.get_mut(&kind) {
            Some(segment) => {
                // Agents may omit the first messageId; the segment keeps its id.
                if segment.source_message_id.is_none() {
                    segment.source_message_id = message_id.map(str::to_owned);
                }
            }
            None => self.open_text(kind, message_id),
        }
        let Some(segment) = self.current.get_mut(&kind) else {
            return events;
        };
        segment.text.push_str(text);
        events.extend(self.publish_text(kind));
        events
    }

    /// `openTextSegment`.
    fn open_text(&mut self, kind: TextKind, message_id: Option<&str>) {
        let closed = message_id.and_then(|id| self.closed_named.get(&(kind, id.to_owned())));
        let segment = match closed {
            Some(closed) => Segment {
                emitted: false,
                dirty: false,
                ..closed.clone()
            },
            None => {
                let index = self.next_segment.entry(kind).or_insert(0);
                let (turn, label) = (&self.ctx.native_turn_id, kind.label());
                let native_item_id = match message_id {
                    Some(id) => format!("{turn}:{label}:message:{id}"),
                    None => format!("{turn}:{label}:{index}"),
                };
                *index += 1;
                Segment {
                    native_item_id,
                    started_at: now_iso(),
                    source_message_id: message_id.map(str::to_owned),
                    text: String::new(),
                    emitted: false,
                    dirty: false,
                    is_final: false,
                }
            }
        };
        self.current.insert(kind, segment);
    }

    /// A segment's first text goes out at once; later text waits for the next flush.
    fn publish_text(&mut self, kind: TextKind) -> Vec<Event> {
        match self.current.get_mut(&kind) {
            Some(segment) if segment.emitted => {
                segment.dirty = true;
                Vec::new()
            }
            _ => self.write_text(kind, false, false),
        }
    }

    /// `replaceText`: the whole text of a named message.
    pub(super) fn replace_text(&mut self, kind: TextKind, text: String, id: &str) -> Vec<Event> {
        let mut events = Vec::new();
        for other in TextKind::ALL {
            if other != kind {
                events.extend(self.close_text(other));
            }
        }
        if self
            .current
            .get(&kind)
            .is_none_or(|segment| segment.source_message_id.as_deref() != Some(id))
        {
            events.extend(self.close_text(kind));
            self.open_text(kind, Some(id));
        }
        if let Some(segment) = self.current.get_mut(&kind) {
            segment.text = text;
        }
        events.extend(self.publish_text(kind));
        events
    }

    /// Emits every dirty segment (`ACP_TEXT_FLUSH_INTERVAL`).
    pub fn flush_text(&mut self) -> Vec<Event> {
        // Stopped text is written once, cut off, when the turn settles.
        if self.interrupted {
            return Vec::new();
        }
        let dirty: Vec<TextKind> = self
            .current
            .iter()
            .filter(|(_, segment)| segment.dirty)
            .map(|(kind, _)| *kind)
            .collect();
        dirty
            .into_iter()
            .flat_map(|kind| self.write_text(kind, false, false))
            .collect()
    }

    fn close_text(&mut self, kind: TextKind) -> Vec<Event> {
        if !self.current.contains_key(&kind) {
            return Vec::new();
        }
        let events = self.write_text(kind, true, false);
        if let Some(segment) = self.current.remove(&kind) {
            if kind == TextKind::Assistant {
                self.closing
                    .retain(|closed| closed.native_item_id != segment.native_item_id);
                self.closing.push(segment.clone());
            }
            if let Some(id) = segment.source_message_id.clone() {
                self.closed_named.insert((kind, id), segment);
            }
        }
        events
    }

    /// Tools an interrupted turn leaves open (`terminalizeOpenRunOwnedItems`).
    pub fn interrupt_open_tools(&mut self) -> Vec<Event> {
        let open: Vec<String> = self
            .tool_order
            .iter()
            .filter(|id| {
                let state = self.tools.get(*id).and_then(|tool| tool.state.as_ref());
                state.is_some_and(|tool| !tool.ended())
            })
            .cloned()
            .collect();
        let mut events = Vec::new();
        for id in open {
            let subagent = self.tools[&id]
                .state
                .as_ref()
                .and_then(|tool| acp_subagents::update_of(self.ctx.flavor, tool));
            // A launch says once more what its subagent does; the subagent itself ends apart.
            events.extend(match subagent {
                Some(update) => self.launch_subagent(update, true),
                None => self.write_tool(&id, "interrupted"),
            });
        }
        events
    }

    fn launch_subagent(
        &mut self,
        update: acp_subagents::SubagentUpdate,
        stopped: bool,
    ) -> Vec<Event> {
        let mut events = Vec::new();
        if self.starts_subagent(&update) {
            events.extend(self.close_text_for_new_tool());
        }
        events.extend(self.emit_subagent(update, stopped));
        events
    }

    /// `terminalizeOpenForegroundTools(context)`: a reply that ended leaves no tool running.
    pub fn complete_open_tools(&mut self) -> Vec<Event> {
        let released = std::mem::take(&mut self.released);
        let events = self.end_open_tools("completed", |tool| !released.contains(&tool.id));
        self.released = released;
        events
    }

    /// `endReleasedTools`: the agent took its commands with it.
    pub(super) fn end_released_tools(&mut self, status: &'static str) -> Vec<Event> {
        let released = std::mem::take(&mut self.released);
        self.end_open_tools(status, |tool| released.contains(&tool.id))
    }

    /// `terminalizeOpenForegroundTools(context, "failed")`: the agent died under its tools.
    pub fn fail_open_tools(&mut self) -> Vec<Event> {
        self.end_open_tools("failed", |_| true)
    }

    /// `terminalizeOpenForegroundTools(context, "failed", {unstartedOnly})`: an agent that answered
    /// the prompt with an error may still finish the tools it started, never pending ones.
    pub fn fail_unstarted_tools(&mut self) -> Vec<Event> {
        self.end_open_tools("failed", |tool| tool.status == Some("pending"))
    }

    fn end_open_tools(
        &mut self,
        status: &'static str,
        ends: impl Fn(&ToolState) -> bool,
    ) -> Vec<Event> {
        let open: Vec<String> = self
            .tool_order
            .iter()
            .filter(|id| {
                self.tools
                    .get(*id)
                    .and_then(|tool| tool.state.as_ref())
                    .is_some_and(|tool| {
                        !tool.ended()
                            && ends(tool)
                            && acp_subagents::update_of(self.ctx.flavor, tool).is_none()
                    })
            })
            .cloned()
            .collect();
        open.into_iter()
            .flat_map(|id| self.write_tool(&id, status))
            .collect()
    }

    pub fn reported_compaction(&self) -> bool {
        self.tools
            .keys()
            .any(|id| id.starts_with(COMPACTION_PREFIX))
    }

    /// The row of a compaction the user asked for with `/compact`.
    pub fn compaction_item(&self, started_at: &Value) -> Event {
        let ctx = &self.ctx;
        let now = now_iso();
        let native_item_id = format!("{}:compaction", ctx.native_turn_id);
        self.event(
            "turn-item.updated",
            Some(&ctx.root_node_id),
            json!({
                "id": ids::provider_turn_item(&ctx.driver, &native_item_id),
                "threadId": ctx.thread_id,
                "runId": ctx.run_id,
                "nodeId": ctx.root_node_id,
                "providerThreadId": ctx.provider_thread_id,
                "providerTurnId": ctx.provider_turn_id,
                "nativeItemRef": self.native_ref(&native_item_id, "weak"),
                "parentItemId": null,
                "ordinal": 0,
                "status": "completed",
                "title": "Context compacted",
                "startedAt": started_at,
                "completedAt": now,
                "updatedAt": now,
                "type": "compaction",
                "driver": ctx.driver,
            }),
        )
    }

    /// `emitNotice`: a `system_notice` row, which leaves an open message streaming.
    pub fn notice(&self, severity: &str, title: &str, description: Option<&str>) -> Event {
        let ctx = &self.ctx;
        let now = now_iso();
        let native_item_id = format!("{}:notice:{}", ctx.native_turn_id, self.items.len());
        self.event(
            "turn-item.updated",
            Some(&ctx.root_node_id),
            json!({
                "id": ids::provider_turn_item(&ctx.driver, &self.key(&native_item_id)),
                "threadId": ctx.thread_id,
                "runId": ctx.run_id,
                "nodeId": ctx.root_node_id,
                "providerThreadId": ctx.provider_thread_id,
                "providerTurnId": ctx.provider_turn_id,
                "nativeItemRef": self.native_ref(&native_item_id, "weak"),
                "parentItemId": null,
                "ordinal": 0,
                "type": "system_notice",
                "status": "completed",
                "level": if matches!(severity, "warning" | "error") { severity } else { "info" },
                "title": title,
                "message": description.map_or_else(
                    || title.to_owned(),
                    |description| format!("{title}\n\n{description}"),
                ),
                "startedAt": now,
                "completedAt": now,
                "updatedAt": now,
            }),
        )
    }

    /// `makeProviderFailureTurnItem`: the failed turn's error row.
    pub fn failure_item(&self, failure: Value) -> Event {
        self.failure_row(failure, "failed", self.retry.as_ref())
    }

    /// `reportProviderRetry`.
    pub fn on_retry(&mut self, message: &str, class: &str) -> Vec<Event> {
        let failure = Failure {
            class: Some(class),
            message: Some(message),
            retryable: Some(true),
            ..Failure::default()
        };
        self.on_failed_attempt(failure.build())
    }

    pub(super) fn on_failed_attempt(&mut self, failure: Value) -> Vec<Event> {
        if self.interrupted {
            return Vec::new();
        }
        let previous = self.retry.take();
        let retry = Retry {
            failure,
            attempt: previous.as_ref().map_or(0, |retry| retry.attempt) + 1,
            started_at: previous.map_or_else(now_iso, |retry| retry.started_at),
        };
        let row = self.failure_row(retry.failure.clone(), "running", Some(&retry));
        self.retry = Some(retry);
        vec![row]
    }

    /// `emitProviderRetry`: the agent got through, or the turn ended.
    pub fn end_retry(&mut self, status: &str) -> Vec<Event> {
        let retry = self.retry.take();
        retry
            .map(|retry| self.failure_row(retry.failure.clone(), status, Some(&retry)))
            .into_iter()
            .collect()
    }

    fn failure_row(&self, failure: Value, status: &str, retry: Option<&Retry>) -> Event {
        let ctx = &self.ctx;
        let now = now_iso();
        let native_item_id = format!("terminal-failure:{}", ctx.provider_turn_id);
        let title = match status {
            "completed" => "Provider recovered",
            "interrupted" | "cancelled" => "Provider retry stopped",
            "running" => "Provider retry",
            _ if failure["class"] == "usage_limit" => "Usage limit reached",
            _ => "Provider error",
        };
        let mut item = json!({
            "id": ids::provider_turn_item(&ctx.driver, &native_item_id),
            "threadId": ctx.thread_id,
            "runId": ctx.run_id,
            "nodeId": ctx.root_node_id,
            "providerThreadId": ctx.provider_thread_id,
            "providerTurnId": ctx.provider_turn_id,
            "nativeItemRef": null,
            "parentItemId": null,
            "ordinal": 0,
            "status": status,
            "title": title,
            "startedAt": retry.map_or(&now, |retry| &retry.started_at),
            "completedAt": (status != "running").then_some(&now),
            "updatedAt": now,
            "type": "error",
            "failure": failure,
        });
        if let Some(retry) = retry {
            item["retry"] =
                json!({"attempt": retry.attempt, "maxAttempts": null, "retryDelayMs": null});
        }
        self.event("turn-item.updated", Some(&ctx.root_node_id), item)
    }

    pub fn close_all_text(&mut self) -> Vec<Event> {
        TextKind::ALL
            .into_iter()
            .flat_map(|kind| self.close_text(kind))
            .collect()
    }

    /// `markClosingAssistantSegments`: a reply the agent went on past without a tool call is
    /// still an answer, except a short progress note before a full one.
    pub fn mark_final_replies(&mut self) -> Vec<Event> {
        let closing = std::mem::take(&mut self.closing);
        let Some((last, earlier)) = closing.split_last() else {
            return Vec::new();
        };
        let length = |text: &str| text.trim().encode_utf16().count();
        let last_length = length(&last.text);
        let mut events = Vec::new();
        for segment in earlier {
            let own_length = length(&segment.text);
            if segment.is_final
                || own_length == 0
                || (own_length < 180
                    && last_length > own_length * 2
                    && looks_like_interim_narration(&segment.text))
            {
                continue;
            }
            self.current.insert(TextKind::Assistant, segment.clone());
            events.extend(self.write_text(TextKind::Assistant, true, true));
            self.current.remove(&TextKind::Assistant);
        }
        events
    }

    /// `lastAssistantReply`: the reply so far, unless it is blank or was called final.
    pub(super) fn last_reply(&self) -> Option<String> {
        self.current
            .get(&TextKind::Assistant)
            .or_else(|| self.closing.last())
            .filter(|segment| !segment.text.trim().is_empty())
            .map(|segment| segment.native_item_id.clone())
    }

    pub(super) fn is_final(&self, reply: &str) -> bool {
        let mut segments = self.closing.iter().chain(self.current.values());
        segments.any(|segment| segment.is_final && segment.native_item_id == reply)
    }

    /// `finalizePreSteerReply`: `reply` answers what was asked before the steer.
    pub(super) fn finish_reply(&mut self, reply: &str) -> Vec<Event> {
        if let Some(open) = self
            .current
            .get_mut(&TextKind::Assistant)
            .filter(|open| open.native_item_id == reply)
        {
            open.is_final = true;
        }
        let mut events = self.close_all_text();
        let closed = self
            .closing
            .iter_mut()
            .find(|closed| closed.native_item_id == reply && !closed.is_final);
        if let Some(closed) = closed {
            closed.is_final = true;
            let segment = closed.clone();
            if let Some(id) = segment.source_message_id.clone() {
                self.closed_named
                    .insert((TextKind::Assistant, id), segment.clone());
            }
            self.current.insert(TextKind::Assistant, segment);
            events.extend(self.write_text(TextKind::Assistant, true, true));
            self.current.remove(&TextKind::Assistant);
        }
        events
    }

    /// Leaves out the nodes stored as they are.
    pub fn without_stored_nodes(&mut self, mut events: Vec<Event>) -> Vec<Event> {
        events.retain(|event| {
            let id = event.payload["id"].as_str().unwrap_or_default().to_owned();
            if event.kind != "node.updated" {
                if event.kind == "turn-item.updated" {
                    self.items.insert(id);
                }
                return true;
            }
            self.nodes.insert(id, event.payload.clone()).as_ref() != Some(&event.payload)
        });
        events
    }

    fn write_text(&mut self, kind: TextKind, completed: bool, final_answer: bool) -> Vec<Event> {
        let ctx = self.ctx.clone();
        let Some(segment) = self.current.get_mut(&kind) else {
            return Vec::new();
        };
        let emits_node = kind != TextKind::User && (completed || !segment.emitted);
        let final_answer = final_answer || segment.is_final;
        segment.emitted = true;
        segment.dirty = false;
        let text = segment.text.clone();
        let native_item_id = segment.native_item_id.clone();
        let started_at = segment.started_at.clone();
        let key = self.key(&native_item_id);
        let node_id = ids::provider_node(&ctx.driver, &key);
        let item_id = ids::provider_turn_item(&ctx.driver, &key);
        let native_ref = self.native_ref(&native_item_id, "weak");
        let now = now_iso();
        let completed_at = if completed { json!(now) } else { Value::Null };
        let status = if completed { "completed" } else { "running" };
        let mut events = Vec::new();
        if emits_node {
            events.push(self.event(
                "node.updated",
                Some(&node_id),
                json!({
                    "id": node_id,
                    "threadId": ctx.thread_id,
                    "runId": ctx.run_id,
                    "parentNodeId": ctx.root_node_id,
                    "rootNodeId": ctx.root_node_id,
                    "kind": if kind == TextKind::Assistant { "assistant_message" } else { "reasoning" },
                    "status": status,
                    "countsForRun": false,
                    "providerThreadId": ctx.provider_thread_id,
                    "providerTurnId": ctx.provider_turn_id,
                    "nativeItemRef": native_ref,
                    "runtimeRequestId": null,
                    "checkpointScopeId": null,
                    "startedAt": started_at,
                    "completedAt": completed_at,
                }),
            ));
        }
        let base = |extra: Value| {
            let mut item = json!({
                "id": item_id,
                "threadId": ctx.thread_id,
                "runId": ctx.run_id,
                "nodeId": node_id,
                "providerThreadId": ctx.provider_thread_id,
                "providerTurnId": ctx.provider_turn_id,
                "nativeItemRef": native_ref,
                "parentItemId": null,
                "ordinal": 0,
                "status": status,
                "title": null,
                "startedAt": started_at,
                "completedAt": completed_at,
                "updatedAt": now,
            });
            if let (Value::Object(item), Value::Object(extra)) = (&mut item, extra) {
                item.extend(extra);
            }
            item
        };
        match kind {
            TextKind::User => {
                let message_id = ids::provider_message(&ctx.driver, &key);
                let root = Some(ctx.root_node_id.as_str());
                events.push(self.event(
                    "message.updated",
                    root,
                    json!({
                        "createdBy": "user",
                        "creationSource": "provider",
                        "id": message_id,
                        "threadId": ctx.thread_id,
                        "runId": ctx.run_id,
                        "nodeId": ctx.root_node_id,
                        "role": "user",
                        "text": text,
                        "attachments": [],
                        "streaming": !completed,
                        "createdAt": started_at,
                        "updatedAt": now,
                    }),
                ));
                let mut item = base(json!({
                    "createdBy": "user",
                    "creationSource": "provider",
                    "type": "user_message",
                    "messageId": message_id,
                    "inputIntent": "turn_start",
                    "text": text,
                    "attachments": [],
                }));
                item["nodeId"] = json!(ctx.root_node_id);
                events.push(self.event("turn-item.updated", root, item));
            }
            TextKind::Assistant => {
                let message_id = ids::provider_message(&ctx.driver, &key);
                events.push(self.event(
                    "message.updated",
                    Some(&node_id),
                    json!({
                        "createdBy": "agent",
                        "creationSource": "provider",
                        "id": message_id,
                        "threadId": ctx.thread_id,
                        "runId": ctx.run_id,
                        "nodeId": node_id,
                        "role": "assistant",
                        "text": text,
                        "attachments": [],
                        "streaming": !completed,
                        "createdAt": started_at,
                        "updatedAt": now,
                    }),
                ));
                let mut extra = json!({"type": "assistant_message"});
                if final_answer {
                    extra["phase"] = json!("final_answer");
                }
                extra["messageId"] = json!(message_id);
                extra["text"] = json!(text);
                extra["streaming"] = json!(!completed);
                events.push(self.event("turn-item.updated", Some(&node_id), base(extra)));
            }
            TextKind::Reasoning => {
                events.push(self.event(
                    "turn-item.updated",
                    Some(&node_id),
                    base(json!({"type": "reasoning", "text": text, "streaming": !completed})),
                ));
            }
        }
        events
    }

    fn close_text_for_new_tool(&mut self) -> Vec<Event> {
        let mut events = Vec::new();
        for kind in [TextKind::Assistant, TextKind::Reasoning] {
            // Named messages and unclosed code stay open across a tool call.
            let keep = self.current.get(&kind).is_some_and(|segment| {
                segment.source_message_id.is_some() || ends_inside_code(&segment.text)
            });
            if !keep {
                events.extend(self.close_text(kind));
            }
        }
        events.extend(self.close_text(TextKind::User));
        self.closing.clear();
        events
    }

    fn on_tool(&mut self, update: &Value) -> Vec<Event> {
        let fallback = (update["sessionUpdate"] == "tool_call").then_some("pending");
        match acp_tools::parse(update, fallback) {
            Some(next) => self.emit_tool(next, update),
            None => Vec::new(),
        }
    }

    /// The call `id` names, as merged so far.
    pub(super) fn tool(&self, id: &str) -> Option<&ToolState> {
        self.tools.get(id)?.state.as_ref()
    }

    /// The turn's calls, in the order the agent started them.
    pub(super) fn tools(&self) -> impl Iterator<Item = &ToolState> {
        self.tool_order.iter().filter_map(|id| self.tool(id))
    }

    /// `emitTool` of an agent's update.
    pub(super) fn emit_tool(&mut self, next: ToolState, update: &Value) -> Vec<Event> {
        let id = next.id.clone();
        if !self.tools.contains_key(&id) {
            self.tool_order.push(id.clone());
        }
        let tool = self.tools.entry(id.clone()).or_default();
        let mut merged = acp_tools::merge(tool.state.as_ref(), next);
        if self.ctx.flavor == FlavorKind::Devin {
            acp_devin::normalize_tool(&mut merged);
        }
        if self.ctx.flavor == FlavorKind::Antigravity {
            antigravity::normalize_tool(&mut merged);
        }
        let shown = tool.pace.shows(tool.state.as_ref(), &merged);
        // A failure racing Stop needs fx's own cancellation mark before it counts as stopped.
        let open = tool.state.as_ref().is_none_or(|before| !before.ended());
        if self.interrupted && open && merged.status == Some("failed") {
            tool.stopped = self.ctx.flavor != FlavorKind::Fx || acp_flavor::fx_cancelled(update);
        }
        let status = merged.item_status(tool.stopped);
        let subagent = acp_subagents::update_of(self.ctx.flavor, &merged);
        let is_provisional = acp_subagents::is_provisional(self.ctx.flavor, &merged);
        tool.state = Some(merged);
        if is_provisional {
            return Vec::new();
        }
        if let Some(update) = subagent {
            return self.launch_subagent(update, status == "interrupted");
        }
        if shown {
            self.write_tool(&id, status)
        } else {
            Vec::new()
        }
    }

    fn write_tool(&mut self, tool_call_id: &str, status: &'static str) -> Vec<Event> {
        let mut events = Vec::new();
        if self
            .tools
            .get(tool_call_id)
            .is_none_or(|tool| tool.started_at.is_none())
        {
            events.extend(self.close_text_for_new_tool());
        }
        let Some(tool) = self.tools.get_mut(tool_call_id) else {
            return events;
        };
        let Some(state) = tool.state.clone() else {
            return events;
        };
        let now = now_iso();
        let started_at = tool.started_at.get_or_insert_with(|| now.clone()).clone();
        let completed_at = if matches!(status, "completed" | "failed" | "interrupted") {
            json!(now)
        } else {
            Value::Null
        };
        let native_item_id = format!("{}:tool:{tool_call_id}", self.ctx.native_thread_id);
        let key = self.key(&native_item_id);
        let ctx = &self.ctx;
        let node_id = ids::provider_node(&ctx.driver, &key);
        let native_ref = self.native_ref(tool_call_id, "strong");
        events.push(self.event(
            "node.updated",
            Some(&node_id),
            json!({
                "id": node_id,
                "threadId": ctx.thread_id,
                "runId": ctx.run_id,
                "parentNodeId": ctx.root_node_id,
                "rootNodeId": ctx.root_node_id,
                "kind": "tool_call",
                "status": if status == "pending" { "running" } else { status },
                "countsForRun": true,
                "providerThreadId": ctx.provider_thread_id,
                "providerTurnId": ctx.provider_turn_id,
                "nativeItemRef": native_ref,
                "runtimeRequestId": null,
                "checkpointScopeId": null,
                "startedAt": started_at,
                "completedAt": completed_at,
            }),
        ));
        let mut item = json!({
            "id": ids::provider_turn_item(&ctx.driver, &key),
            "threadId": ctx.thread_id,
            "runId": ctx.run_id,
            "nodeId": node_id,
            "providerThreadId": ctx.provider_thread_id,
            "providerTurnId": ctx.provider_turn_id,
            "nativeItemRef": native_ref,
            "parentItemId": null,
            "ordinal": 0,
            "status": status,
            "title": state.title,
            "startedAt": started_at,
            "completedAt": completed_at,
            "updatedAt": now,
        });
        let compaction = tool_call_id.starts_with(COMPACTION_PREFIX);
        match acp_tools::mcp_call(&state) {
            _ if compaction => {
                acp_tools::compaction_item(&mut item, &state, status, self.context_used.as_ref());
                item["driver"] = json!(ctx.driver);
            }
            Some(call) => acp_tools::mcp_item(&mut item, &state, call, status),
            None => acp_tools::standard_item(&mut item, &state, status, &self.ctx.cwd),
        }
        events.push(self.event("turn-item.updated", Some(&node_id), item));
        if compaction && status == "completed" {
            self.context_used = None;
            self.compacted = true;
        }
        events
    }

    /// `session/request_permission`: `None` when policy answers it without asking (reads, or a
    /// full-access thread), with the option to select.
    pub fn begin_approval(
        &mut self,
        transport_id: Value,
        params: &Value,
    ) -> Result<(PendingRequest, Vec<Event>), Option<String>> {
        let tool_call_id = params["toolCall"]["toolCallId"]
            .as_str()
            .unwrap_or_default();
        let tracked = self
            .tools
            .get(tool_call_id)
            .and_then(|tool| tool.state.as_ref());
        let params = &acp_permission::with_tracked_call(params, tracked);
        let call = &params["toolCall"];
        let mut options = params["options"].as_array().cloned().unwrap_or_default();
        if self.ctx.flavor == FlavorKind::Devin {
            options.retain(acp_devin::answerable);
        }
        let kind = if params["subject"]["type"] == "command" {
            Some("execute")
        } else {
            call["kind"].as_str()
        };
        if self.allows(params, tracked, kind, &options) {
            // Allow-always can persist beyond the session.
            return Err(select_option(&options, "allow_once")
                .or_else(|| select_option(&options, "allow_always")));
        }
        let execute = kind == Some("execute");
        let mut events = self.close_all_text();
        let mut card = acp_permission::card(self.ctx.flavor, params);
        if self.ctx.flavor == FlavorKind::Antigravity {
            antigravity::approval_card(params, &mut card, self.tool(tool_call_id));
        }
        let request_kind = card.request_kind;
        let prompt = card.prompt;
        let ctx = self.ctx.clone();
        let request_id = ids::runtime_request(&ctx.driver, &ctx.provider_turn_id, tool_call_id);
        let node_id = ids::approval_node(&request_id);
        let native_ref = self.native_ref(tool_call_id, "weak");
        let now = now_iso();
        let request = json!({
            "id": request_id,
            "nodeId": node_id,
            "providerTurnId": ctx.provider_turn_id,
            "nativeRequestRef": native_ref,
            "kind": request_kind,
            "status": "pending",
            "responseCapability": {"type": "live", "providerSessionId": ctx.provider_session_id},
            "createdAt": now,
            "resolvedAt": null,
        });
        let node = self.request_node(&node_id, "approval_request", &native_ref, &request_id, &now);
        let mut item = json!({
            "id": ids::approval_turn_item(&request_id),
            "threadId": ctx.thread_id,
            "runId": ctx.run_id,
            "nodeId": node_id,
            "providerThreadId": ctx.provider_thread_id,
            "providerTurnId": ctx.provider_turn_id,
            "nativeItemRef": native_ref,
            "parentItemId": null,
            "ordinal": 0,
            "status": "waiting",
            "title": null,
            "startedAt": now,
            "completedAt": null,
            "updatedAt": now,
            "type": "approval_request",
            "requestId": request_id,
            "requestKind": request_kind,
        });
        if let Some(prompt) = prompt {
            item["prompt"] = json!(prompt);
        }
        if let Some(shown) = acp_permission::approval_options(self.ctx.flavor, &options) {
            item["options"] = shown;
        }
        events.push(self.event("node.updated", Some(&node_id), node.clone()));
        events.push(self.event("runtime-request.updated", Some(&node_id), request.clone()));
        events.push(self.event("turn-item.updated", Some(&node_id), item.clone()));
        Ok((
            PendingRequest {
                transport_id,
                request,
                node,
                turn_item: item,
                kind: PendingKind::Approval { options, execute },
            },
            events,
        ))
    }

    /// Whether policy answers a permission request, whose call has what the agent said of it before.
    fn allows(
        &self,
        params: &Value,
        tracked: Option<&ToolState>,
        kind: Option<&str>,
        options: &[Value],
    ) -> bool {
        let paths = acp_permission::changed_paths(&params["toolCall"]);
        let paths = match tracked {
            Some(tracked) => acp_permission::merge_paths(paths, tracked.changed_paths.clone()),
            None => paths,
        };
        let allowed = acp_permission::disposition(
            self.ctx.flavor,
            &self.ctx.runtime_mode,
            (&self.ctx.cwd, &self.ctx.extra_roots),
            kind,
            &paths,
            options,
        ) == Disposition::Allow;
        if self.ctx.flavor == FlavorKind::Antigravity {
            !antigravity::asks(&self.ctx.runtime_mode, params, allowed)
        } else {
            allowed
        }
    }

    /// Whether an Antigravity permission request shows a card: a question, or an approval.
    pub(super) fn needs_answer(&self, params: &Value) -> bool {
        let tracked = self.tool(
            params["toolCall"]["toolCallId"]
                .as_str()
                .unwrap_or_default(),
        );
        let params = acp_permission::with_tracked_call(params, tracked);
        let options = params["options"].as_array().cloned().unwrap_or_default();
        antigravity::question(&params).is_some()
            || !self.allows(
                &params,
                tracked,
                params["toolCall"]["kind"].as_str(),
                &options,
            )
    }

    /// `elicitation/create` in form mode; `None` declines a form that cannot be asked.
    pub fn begin_question(
        &mut self,
        transport_id: Value,
        params: &Value,
        agent: &str,
    ) -> Option<(PendingRequest, Vec<Event>)> {
        let form = Form::of(agent, params)?;
        let asked = (self.ctx.flavor == FlavorKind::Antigravity)
            .then(|| antigravity::AskForm::of(params, &form.questions))
            .flatten();
        let questions = asked
            .as_ref()
            .map_or(&form.questions, |asked| &asked.questions)
            .clone();
        let ordinal = {
            let mut work = super::lock(&self.work);
            work.elicitations += 1;
            work.elicitations - 1
        };
        let native_id = format!("{}:elicitation:{ordinal}", self.ctx.native_turn_id);
        let kind = PendingKind::Question { form, asked };
        Some(self.ask(transport_id, &native_id, &native_id, json!(questions), kind))
    }

    /// `extractPermissionQuestion`: a permission request that is a question, `None` otherwise.
    pub(super) fn begin_choice(
        &mut self,
        transport_id: Value,
        params: &Value,
    ) -> Option<(PendingRequest, Vec<Event>)> {
        let call = params["toolCall"]["toolCallId"]
            .as_str()
            .unwrap_or_default();
        let params = acp_permission::with_tracked_call(params, self.tool(call));
        let question = antigravity::question(&params)?;
        let session = params["sessionId"].as_str().unwrap_or_default();
        let native_item_id = format!("{session}:question:{call}");
        let call = call.to_owned();
        let kind = PendingKind::Choice { params };
        Some(self.ask(
            transport_id,
            &native_item_id,
            &call,
            json!([question]),
            kind,
        ))
    }

    /// `beginUserInputRequest`.
    fn ask(
        &mut self,
        transport_id: Value,
        native_item_id: &str,
        native_request_id: &str,
        questions: Value,
        kind: PendingKind,
    ) -> (PendingRequest, Vec<Event>) {
        let mut events = self.close_all_text();
        let ctx = self.ctx.clone();
        let key = self.key(native_item_id);
        let request_id =
            ids::runtime_request(&ctx.driver, &ctx.provider_turn_id, native_request_id);
        let node_id = ids::provider_node(&ctx.driver, &key);
        let native_ref = self.native_ref(native_item_id, "weak");
        let now = now_iso();
        let request = json!({
            "id": request_id,
            "nodeId": node_id,
            "providerTurnId": ctx.provider_turn_id,
            "nativeRequestRef": self.native_ref(native_request_id, "weak"),
            "kind": "user_input",
            "status": "pending",
            "responseCapability": {"type": "live", "providerSessionId": ctx.provider_session_id},
            "createdAt": now,
            "resolvedAt": null,
        });
        let node = self.request_node(
            &node_id,
            "user_input_request",
            &native_ref,
            &request_id,
            &now,
        );
        let item = json!({
            "id": ids::provider_turn_item(&ctx.driver, &key),
            "threadId": ctx.thread_id,
            "runId": ctx.run_id,
            "nodeId": node_id,
            "providerThreadId": ctx.provider_thread_id,
            "providerTurnId": ctx.provider_turn_id,
            "nativeItemRef": native_ref,
            "parentItemId": null,
            "ordinal": 0,
            "status": "waiting",
            "title": null,
            "startedAt": now,
            "completedAt": null,
            "updatedAt": now,
            "type": "user_input_request",
            "requestId": request_id,
            "questions": questions,
        });
        events.push(self.event("node.updated", Some(&node_id), node.clone()));
        events.push(self.event("runtime-request.updated", Some(&node_id), request.clone()));
        events.push(self.event("turn-item.updated", Some(&node_id), item.clone()));
        (
            PendingRequest {
                transport_id,
                request,
                node,
                turn_item: item,
                kind,
            },
            events,
        )
    }

    fn request_node(
        &self,
        node_id: &str,
        kind: &str,
        native_ref: &Value,
        request_id: &str,
        now: &str,
    ) -> Value {
        json!({
            "id": node_id,
            "threadId": self.ctx.thread_id,
            "runId": self.ctx.run_id,
            "parentNodeId": self.ctx.root_node_id,
            "rootNodeId": self.ctx.root_node_id,
            "kind": kind,
            "status": "waiting",
            "countsForRun": false,
            "providerThreadId": self.ctx.provider_thread_id,
            "providerTurnId": self.ctx.provider_turn_id,
            "nativeItemRef": native_ref,
            "runtimeRequestId": request_id,
            "checkpointScopeId": null,
            "startedAt": now,
            "completedAt": null,
        })
    }

    /// `cancelPendingRuntimeRequests`: a stopped turn's open questions and approvals.
    pub fn cancel_events(&self, pending: &PendingRequest) -> Vec<Event> {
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
}

/// The JSON-RPC result answering a pending request with the user's response.
pub fn answer_result(
    pending: &PendingRequest,
    decision: Option<&str>,
    answers: Option<&Map<String, Value>>,
) -> Value {
    match &pending.kind {
        PendingKind::Approval { options, .. } => {
            // A card that never offered "this thread" cannot be answered with it.
            let offered = pending.turn_item["options"].as_array();
            let for_session = offered.is_none_or(|offered| {
                offered
                    .iter()
                    .any(|option| option["decision"] == "acceptForSession")
            });
            let option = match decision {
                Some("acceptForSession") if !for_session => select_option(options, "allow_once"),
                Some("accept") => select_option(options, "allow_once"),
                Some("acceptForSession") => select_option(options, "allow_always")
                    .or_else(|| select_option(options, "allow_once")),
                Some("decline") => select_option(options, "reject_once"),
                _ => None,
            };
            match option {
                Some(option_id) => {
                    json!({"outcome": {"outcome": "selected", "optionId": option_id}})
                }
                None => json!({"outcome": {"outcome": "cancelled"}}),
            }
        }
        PendingKind::Question { form, asked } => match (answers, asked) {
            (None, _) => json!({"action": "cancel"}),
            (Some(answers), None) => form.respond(answers),
            (Some(answers), Some(asked)) => form.respond(&asked.prepared(answers)),
        },
        PendingKind::Choice { params } => answers
            .and_then(|answers| antigravity::question_answer(params, answers))
            .unwrap_or_else(|| cancelled_result(pending)),
    }
}

/// The cancelled answer for a request a stopped turn leaves open.
pub fn cancelled_result(pending: &PendingRequest) -> Value {
    match pending.kind {
        PendingKind::Approval { .. } | PendingKind::Choice { .. } => {
            json!({"outcome": {"outcome": "cancelled"}})
        }
        PendingKind::Question { .. } => json!({"action": "cancel"}),
    }
}

fn select_option(options: &[Value], kind: &str) -> Option<String> {
    options
        .iter()
        .find(|option| option["kind"] == kind)
        .and_then(|option| option["optionId"].as_str().map(str::to_owned))
}

/// `acpUnnamedTextEndsInsideCode`: unnamed streaming text inside an open fence or code span keeps
/// streaming across a tool call.
fn ends_inside_code(text: &str) -> bool {
    /// The fence a line opens or closes: its character, length and what follows.
    fn fence(line: &str) -> Option<(char, usize, &str)> {
        let body = line.trim_start_matches(' ');
        let marker = body.chars().next().filter(|c| matches!(c, '`' | '~'))?;
        let rest = body.trim_start_matches(marker);
        let length = body.len() - rest.len();
        (line.len() - body.len() <= 3 && length >= 3).then_some((marker, length, rest))
    }
    let mut open: Option<(char, usize)> = None;
    let mut ticks = 0;
    for line in text.lines() {
        if let Some((marker, length)) = open {
            if fence(line).is_some_and(|(closer, closing, rest)| {
                closer == marker && closing >= length && rest.trim_matches([' ', '\t']).is_empty()
            }) {
                open = None;
                ticks = 0;
            }
            continue;
        }
        if let Some((marker, length, info)) = fence(line)
            && (marker == '~' || !info.contains('`'))
        {
            open = Some((marker, length));
            ticks = 0;
            continue;
        }
        if line.trim().is_empty() {
            ticks = 0;
            continue;
        }
        let mut characters = line.chars().peekable();
        while let Some(character) = characters.next() {
            if ticks == 0 && character == '\\' {
                characters.next();
            } else if character == '`' {
                let mut run = 1;
                while characters.next_if_eq(&'`').is_some() {
                    run += 1;
                }
                if ticks == 0 {
                    ticks = run;
                } else if ticks == run {
                    ticks = 0;
                }
            }
        }
    }
    open.is_some() || ticks > 0
}

/// `looksLikeInterimNarration`: progress notes such as "Let me check" or "I'm running".
pub(crate) fn looks_like_interim_narration(text: &str) -> bool {
    static START: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)^(?:now )?(?:let me|i(?:['’]ll| will| am|['’]m) (?:now |going to )?(?:check|read|look|",
            r"inspect|run|search|edit|update|fix|test|verify|start|open|create|write|build|investigate|",
            r"fetch|pull|push|commit|wait|watch|review|compare|trace|find|grep|scan|query|continue|",
            r"proceed|try|clean|kill|stop)|i(?:['’]m| am) (?:now |still |currently )?(?:checking|",
            r"reading|looking|inspecting|running|searching|editing|updating|fixing|testing|verifying|",
            r"starting|opening|creating|writing|building|investigating|fetching|pulling|pushing|",
            r"committing|waiting|watching|reviewing|comparing|tracing|finding|grepping|scanning|",
            r"querying|continuing|proceeding|trying|cleaning|killing|stopping))(?-u:\b)"
        ))
        .expect("regex")
    });
    static ANSWER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)^(?:now )?let me\s+(?:just |briefly )?(?:take a (?:moment|second) to )?(?:know|",
            r"be (?:clear|honest|direct|upfront|explicit)|summari[sz]e|explain|clarify|recap|answer|",
            r"restate|reiterate)(?-u:\b)"
        ))
        .expect("regex")
    });
    let text = text.trim();
    START.is_match(text) && !ANSWER.is_match(text)
}

/// `withPlanStepDurations`: running and pending steps carry when their timing started;
/// completed steps carry how long they ran.
pub fn with_plan_step_durations(
    plan: &Value,
    previous: Option<&Value>,
    occurred_at: &str,
) -> Value {
    if !plan["steps"].is_array() {
        return plan.clone();
    }
    let occurred_ms = crate::time::parse_iso(occurred_at).unwrap_or_default();
    let previous_steps: Vec<Value> = previous
        .and_then(|p| p["steps"].as_array().cloned())
        .unwrap_or_default();
    let prior_of = |step: &Value| {
        previous_steps
            .iter()
            .find(|prior| prior["id"] == step["id"] && prior["text"] == step["text"])
            .cloned()
    };
    let steps = plan["steps"].as_array().cloned().unwrap_or_default();
    let has_new_completion = steps.iter().any(|step| {
        step["status"] == "completed" && prior_of(step).is_none_or(|p| p["status"] != "completed")
    });
    let mut fallback_consumed = false;
    let stamped: Vec<Value> = steps
        .iter()
        .map(|step| {
            let prior = prior_of(step);
            let mut base =
                json!({"id": step["id"], "text": step["text"], "status": step["status"]});
            match step["status"].as_str() {
                Some("completed") => {
                    if let Some(prior) = prior.as_ref().filter(|p| p["status"] == "completed") {
                        if let Some(duration) = prior.get("durationMs") {
                            base["durationMs"] = duration.clone();
                        }
                        return base;
                    }
                    let anchor = if prior.as_ref().is_some_and(|p| p["status"] == "running")
                        || !fallback_consumed
                    {
                        prior
                            .as_ref()
                            .and_then(|p| p["durationAnchorAt"].as_str().map(str::to_owned))
                    } else {
                        Some(occurred_at.to_owned())
                    };
                    fallback_consumed = true;
                    let anchor_ms = anchor
                        .as_deref()
                        .and_then(crate::time::parse_iso)
                        .unwrap_or(occurred_ms);
                    let duration = (occurred_ms - anchor_ms).max(0);
                    if duration > 0 {
                        base["durationMs"] = json!(duration);
                    }
                }
                Some("running") => {
                    let anchor = prior
                        .as_ref()
                        .filter(|p| p["status"] == "running")
                        .and_then(|p| p["durationAnchorAt"].as_str().map(str::to_owned))
                        .unwrap_or_else(|| occurred_at.to_owned());
                    base["durationAnchorAt"] = json!(anchor);
                }
                _ => {
                    let anchor = if has_new_completion
                        || prior.as_ref().is_none_or(|p| p["status"] != "pending")
                    {
                        occurred_at.to_owned()
                    } else {
                        prior
                            .as_ref()
                            .and_then(|p| p["durationAnchorAt"].as_str().map(str::to_owned))
                            .unwrap_or_else(|| occurred_at.to_owned())
                    };
                    base["durationAnchorAt"] = json!(anchor);
                }
            }
            base
        })
        .collect();
    let mut plan = plan.clone();
    plan["steps"] = Value::Array(stamped);
    plan
}

/// `makeProviderFailure({message, code, class: "provider_error"})`.
fn provider_failure(message: &str, code: Option<String>) -> Value {
    Failure {
        class: Some("provider_error"),
        message: Some(message),
        code: code.as_deref(),
        ..Failure::default()
    }
    .build()
}

/// A prompt that failed without an answer (`flavor.promptFailure` or `makeProviderFailure` over
/// its cause): the agent process is gone, or it answered with a JSON-RPC error.
pub fn prompt_failure(kind: FlavorKind, error: &AcpError, exit_reason: &str) -> Value {
    match error {
        AcpError::Rpc { code, message, .. } => request_failure(kind, *code, message),
        AcpError::SignInRequired => provider_failure(&error.to_string(), None),
        AcpError::Closed | AcpError::Spawn(_) => {
            provider_failure(&format!("The {exit_reason}"), None)
        }
    }
}

/// An `AcpRequestError`: Kiro and registry agents show the agent's text; other agents show
/// T3's own text, the sign-in hint for ACP's reserved `auth_required` (-32000).
fn request_failure(kind: FlavorKind, code: i64, message: &str) -> Value {
    match kind {
        FlavorKind::Kiro
        | FlavorKind::Generic
        | FlavorKind::Claude
        | FlavorKind::Devin
        | FlavorKind::Copilot => provider_failure(message, Some(code.to_string())),
        FlavorKind::Fx | FlavorKind::Antigravity if code == -32000 => {
            provider_failure(super::failure::SIGN_IN, None)
        }
        FlavorKind::Fx | FlavorKind::Antigravity => provider_failure("", None),
    }
}

/// `acpUnfinishedStopMessage`.
pub fn unfinished_message(stop_reason: Option<&str>) -> Option<&'static str> {
    match stop_reason? {
        "refusal" => Some(
            "The agent refused this request. The agent's next turn won't include this message or its reply.",
        ),
        "max_tokens" => Some("The agent stopped because its reply reached the output token limit."),
        "max_turn_requests" => {
            Some("The agent stopped because it reached its request limit for this turn.")
        }
        _ => None,
    }
}

/// `stopReasonFailure`: the failure a prompt's answer reports, if it ended the turn unfinished.
pub fn stop_reason_failure(kind: FlavorKind, result: &Value) -> Option<Value> {
    let message = match result["stopReason"].as_str() {
        Some("error") => {
            let error = &result["error"];
            let code = error["code"].as_i64();
            let message = error["message"].as_str();
            return Some(match kind {
                FlavorKind::Kiro
                | FlavorKind::Generic
                | FlavorKind::Claude
                | FlavorKind::Devin
                | FlavorKind::Copilot => request_failure(
                    kind,
                    code.unwrap_or(-32603),
                    message.unwrap_or("Provider turn failed."),
                ),
                FlavorKind::Fx | FlavorKind::Antigravity => provider_failure(
                    message.unwrap_or_default(),
                    code.map(|code| code.to_string()),
                ),
            });
        }
        reason => unfinished_message(reason)?,
    };
    Some(provider_failure(
        message,
        result["stopReason"].as_str().map(str::to_owned),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_matches_jsdiff_headers() {
        let content = json!([{"type": "diff", "path": "/w/a.ts",
            "oldText": "a\nb\nc\n", "newText": "a\nb\nc\n\nd\n"}]);
        let patch = acp_tools::diff_patch(Some(&content)).unwrap();
        assert_eq!(
            patch,
            "--- /w/a.ts\n+++ /w/a.ts\n@@ -1,3 +1,5 @@\n a\n b\n c\n+\n+d\n"
        );
    }

    #[test]
    fn plan_steps_time_their_completion() {
        let first = with_plan_step_durations(
            &json!({"steps": [{"id": "s1", "text": "A", "status": "running"},
                {"id": "s2", "text": "B", "status": "pending"}]}),
            None,
            "2026-01-01T00:00:00.000Z",
        );
        assert_eq!(
            first["steps"][0]["durationAnchorAt"],
            "2026-01-01T00:00:00.000Z"
        );
        let second = with_plan_step_durations(
            &json!({"steps": [{"id": "s1", "text": "A", "status": "completed"},
                {"id": "s2", "text": "B", "status": "running"}]}),
            Some(&first),
            "2026-01-01T00:00:00.739Z",
        );
        assert_eq!(second["steps"][0]["durationMs"], 739);
        assert_eq!(
            second["steps"][1]["durationAnchorAt"],
            "2026-01-01T00:00:00.739Z"
        );
    }
}
