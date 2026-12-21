//! The generic ACP adapter's mapping from ACP session updates to T3 domain events
//! (`packages/provider-acp/src/server/adapter.ts`: `appendText`/`writeTextSegment`, `emitTool`
//! with `buildAcpStandardToolTurnItem`, `emitPlan`, `beginApprovalRequest`,
//! `beginUserInputRequest`), plus the ingestor's plan step timing
//! (`ProviderEventIngestor.withPlanStepDurations`).
//!
//! Ported for what ACP agents send in practice: text and thought chunks, standard tool kinds
//! (read, search, execute, edit/delete/move, fetch, other), todo plans, permission requests and
//! form elicitations. MCP tool presentation, subagents, steering and compaction are not ported.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use super::acp::AcpError;
use super::acp_flavor::FlavorKind;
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
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextKind {
    Assistant,
    Reasoning,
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
}

#[derive(Default)]
struct Tool {
    data: Map<String, Value>,
    started_at: Option<String>,
}

struct PlanState {
    id: String,
    started_at: String,
    native_item_id: String,
    latest: Option<Value>,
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
    Approval {
        options: Vec<Value>,
    },
    Question {
        fields: Vec<(String, Vec<String>)>,
        required: Vec<String>,
    },
}

pub struct AcpTurn {
    pub ctx: TurnContext,
    current: HashMap<TextKind, Segment>,
    next_segment: HashMap<TextKind, usize>,
    /// Named segments already closed, reopened when their message continues.
    closed_named: HashMap<(TextKind, String), Segment>,
    tools: HashMap<String, Tool>,
    plans: HashMap<String, PlanState>,
    /// `nextElicitationOrdinal`: one counter per session, shared by its turns.
    elicitations: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    pub interrupted: bool,
}

/// One flush of a dirty text segment is due.
pub const TEXT_FLUSH_INTERVAL_MS: u64 = 50;

impl AcpTurn {
    pub fn new(ctx: TurnContext) -> Self {
        Self {
            ctx,
            current: HashMap::new(),
            next_segment: HashMap::new(),
            closed_named: HashMap::new(),
            tools: HashMap::new(),
            plans: HashMap::new(),
            elicitations: std::sync::Arc::default(),
            interrupted: false,
        }
    }

    /// Shares the session's elicitation counter: an ACP session's form ids keep counting
    /// across its turns.
    #[must_use]
    pub fn with_elicitations(
        mut self,
        counter: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
        self.elicitations = counter;
        self
    }

    fn key(&self, native_item_id: &str) -> String {
        ids::native_key(&self.ctx.instance_id, native_item_id)
    }

    fn event(&self, kind: &'static str, node_id: Option<&str>, payload: Value) -> Event {
        Event::new(&self.ctx.thread_id, kind, &now_iso(), payload)
            .run(Some(&self.ctx.run_id))
            .node(node_id)
            .driver(Some(&self.ctx.driver))
            .instance(Some(&self.ctx.instance_id))
    }

    fn native_ref(&self, native_id: &str, strength: &str) -> Value {
        json!({"driver": self.ctx.driver, "nativeId": native_id, "strength": strength})
    }

    pub fn has_dirty_text(&self) -> bool {
        self.current.values().any(|segment| segment.dirty)
    }

    /// Routes one `session/update` notification.
    pub fn on_update(&mut self, update: &Value) -> Vec<Event> {
        let kind = update["sessionUpdate"].as_str().unwrap_or_default();
        match kind {
            "agent_message_chunk" | "agent_thought_chunk" => {
                let content = &update["content"];
                match (content["type"].as_str(), content["text"].as_str()) {
                    (Some("text"), Some(text)) => self.append_text(
                        if kind == "agent_message_chunk" {
                            TextKind::Assistant
                        } else {
                            TextKind::Reasoning
                        },
                        text,
                        update["messageId"].as_str().filter(|id| !id.is_empty()),
                    ),
                    _ => Vec::new(),
                }
            }
            "tool_call" | "tool_call_update" => self.on_tool(update),
            "plan" => self.on_plan(update),
            _ => Vec::new(),
        }
    }

    /// `appendText`: a named message continues its own segment; another name closes it.
    fn append_text(&mut self, kind: TextKind, text: &str, message_id: Option<&str>) -> Vec<Event> {
        if text.is_empty() {
            return Vec::new();
        }
        let mut events = Vec::new();
        for other in [TextKind::Reasoning, TextKind::Assistant] {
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
            None => {
                let closed = message_id
                    .and_then(|id| self.closed_named.get(&(kind, id.to_owned())))
                    .cloned();
                let segment = match closed {
                    Some(closed) => Segment {
                        emitted: false,
                        dirty: false,
                        ..closed
                    },
                    None => {
                        let index = self.next_segment.entry(kind).or_insert(0);
                        let label = match kind {
                            TextKind::Assistant => "assistant",
                            TextKind::Reasoning => "reasoning",
                        };
                        let native_item_id = match message_id {
                            Some(id) => format!("{}:{label}:message:{id}", self.ctx.native_turn_id),
                            None => format!("{}:{label}:{index}", self.ctx.native_turn_id),
                        };
                        *index += 1;
                        Segment {
                            native_item_id,
                            started_at: now_iso(),
                            source_message_id: message_id.map(str::to_owned),
                            text: String::new(),
                            emitted: false,
                            dirty: false,
                        }
                    }
                };
                self.current.insert(kind, segment);
            }
        }
        let Some(segment) = self.current.get_mut(&kind) else {
            return events;
        };
        segment.text.push_str(text);
        // A segment's first text goes out at once; later text waits for the next flush.
        if segment.emitted {
            segment.dirty = true;
        } else {
            events.extend(self.write_text(kind, false));
        }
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
            .flat_map(|kind| self.write_text(kind, false))
            .collect()
    }

    fn close_text(&mut self, kind: TextKind) -> Vec<Event> {
        if !self.current.contains_key(&kind) {
            return Vec::new();
        }
        let events = self.write_text(kind, true);
        if let Some(segment) = self.current.remove(&kind)
            && let Some(id) = segment.source_message_id.clone()
        {
            self.closed_named.insert((kind, id), segment);
        }
        events
    }

    /// Tools an interrupted turn leaves open (`stoppedStatus` in `emitTool`).
    pub fn interrupt_open_tools(&mut self) -> Vec<Event> {
        self.end_open_tools(|id| json!({"toolCallId": id, "stopped": true}))
    }

    /// `terminalizeOpenForegroundTools(context, "failed")`: the agent died under its tools.
    pub fn fail_open_tools(&mut self) -> Vec<Event> {
        self.end_open_tools(|id| json!({"toolCallId": id, "status": "failed"}))
    }

    /// `terminalizeOpenForegroundTools(context, "failed", {unstartedOnly})`: an agent that answered
    /// the prompt with an error may still finish the tools it started, never pending ones.
    pub fn fail_unstarted_tools(&mut self) -> Vec<Event> {
        let pending: Vec<String> = self
            .tools
            .iter()
            .filter(|(_, tool)| tool.data.get("status").and_then(Value::as_str) == Some("pending"))
            .map(|(id, _)| id.clone())
            .collect();
        pending
            .into_iter()
            .flat_map(|id| self.on_tool(&json!({"toolCallId": id, "status": "failed"})))
            .collect()
    }

    fn end_open_tools(&mut self, end: impl Fn(&str) -> Value) -> Vec<Event> {
        let open: Vec<String> = self
            .tools
            .iter()
            .filter(|(_, tool)| {
                !matches!(
                    tool.data.get("status").and_then(Value::as_str),
                    Some("completed" | "failed")
                )
            })
            .map(|(id, _)| id.clone())
            .collect();
        open.into_iter()
            .flat_map(|id| self.on_tool(&end(&id)))
            .collect()
    }

    /// `makeProviderFailureTurnItem`: the failed turn's error row.
    /// `emitNotice` at the turn's start: a `system_notice` item.
    pub fn notice(&self, severity: &str, title: &str, description: &str) -> Event {
        let ctx = &self.ctx;
        let now = now_iso();
        let native_item_id = format!("{}:notice:0", ctx.native_turn_id);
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
                "message": format!("{title}\n\n{description}"),
                "startedAt": now,
                "completedAt": now,
                "updatedAt": now,
            }),
        )
    }

    pub fn failure_item(&self, failure: Value) -> Event {
        let ctx = &self.ctx;
        let now = now_iso();
        let native_item_id = format!("terminal-failure:{}", ctx.provider_turn_id);
        let title = if failure["class"] == "usage_limit" {
            "Usage limit reached"
        } else {
            "Provider error"
        };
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
                "nativeItemRef": null,
                "parentItemId": null,
                "ordinal": 0,
                "status": "failed",
                "title": title,
                "startedAt": now,
                "completedAt": now,
                "updatedAt": now,
                "type": "error",
                "failure": failure,
            }),
        )
    }

    pub fn close_all_text(&mut self) -> Vec<Event> {
        let mut events = self.close_text(TextKind::Reasoning);
        events.extend(self.close_text(TextKind::Assistant));
        events
    }

    fn write_text(&mut self, kind: TextKind, completed: bool) -> Vec<Event> {
        let ctx = self.ctx.clone();
        let Some(segment) = self.current.get_mut(&kind) else {
            return Vec::new();
        };
        let emits_node = completed || !segment.emitted;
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
                events.push(self.event(
                    "turn-item.updated",
                    Some(&node_id),
                    base(json!({
                        "type": "assistant_message",
                        "messageId": message_id,
                        "text": text,
                        "streaming": !completed,
                    })),
                ));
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
        events
    }

    fn on_tool(&mut self, update: &Value) -> Vec<Event> {
        let Some(tool_call_id) = update["toolCallId"].as_str().map(str::to_owned) else {
            return Vec::new();
        };
        let mut events = Vec::new();
        let is_new = !self.tools.contains_key(&tool_call_id);
        if is_new {
            events.extend(self.close_text_for_new_tool());
        }
        let tool = self.tools.entry(tool_call_id.clone()).or_default();
        if let Value::Object(update) = update {
            for (key, value) in update {
                if matches!(key.as_str(), "sessionUpdate" | "toolCallId" | "stopped")
                    || value.is_null()
                {
                    continue;
                }
                tool.data.insert(key.clone(), value.clone());
            }
        }
        let now = now_iso();
        let started_at = tool.started_at.get_or_insert_with(|| now.clone()).clone();
        let data = Value::Object(tool.data.clone());
        // A tool still open when Stop ends the turn shows as interrupted.
        let status = if update["stopped"] == json!(true) {
            "interrupted"
        } else {
            tool_status(data["status"].as_str())
        };
        let completed_at = if matches!(status, "completed" | "failed" | "interrupted") {
            json!(now)
        } else {
            Value::Null
        };
        let native_item_id = format!("{}:tool:{tool_call_id}", self.ctx.native_thread_id);
        let key = self.key(&native_item_id);
        let ctx = &self.ctx;
        let node_id = ids::provider_node(&ctx.driver, &key);
        let native_ref = self.native_ref(&tool_call_id, "strong");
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
            "title": tool_title(&data).map_or(Value::Null, Value::String),
            "startedAt": started_at,
            "completedAt": completed_at,
            "updatedAt": now,
        });
        standard_tool_item(&mut item, &data, status);
        events.push(self.event("turn-item.updated", Some(&node_id), item));
        events
    }

    fn on_plan(&mut self, update: &Value) -> Vec<Event> {
        let mut events = self.close_all_text();
        let native_plan_id = "legacy";
        let now = now_iso();
        if !self.plans.contains_key(native_plan_id) {
            let native_item_id = format!(
                "{}:plan:{}",
                self.ctx.native_turn_id,
                ids::enc(native_plan_id)
            );
            self.plans.insert(
                native_plan_id.to_owned(),
                PlanState {
                    id: ids::plan(&self.ctx.thread_id, &self.ctx.driver, &self.ctx.run_id),
                    started_at: now.clone(),
                    native_item_id,
                    latest: None,
                },
            );
        }
        let entries = update["entries"].as_array().cloned().unwrap_or_default();
        let steps: Vec<Value> = entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry["status"] != "cancelled")
            .map(|(index, entry)| {
                let text = entry["content"]
                    .as_str()
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map_or_else(|| format!("Step {}", index + 1), str::to_owned);
                let status = match entry["status"].as_str() {
                    Some("in_progress") => "running",
                    Some("completed") => "completed",
                    _ => "pending",
                };
                json!({"id": format!("acp-step-{}", index + 1), "text": text, "status": status})
            })
            .collect();
        let completed = !entries.is_empty() && steps.iter().all(|s| s["status"] == "completed");
        let ctx = self.ctx.clone();
        let Some(state) = self.plans.get_mut(native_plan_id) else {
            return events;
        };
        let key = ids::native_key(&ctx.instance_id, &state.native_item_id);
        let node_id = ids::provider_node(&ctx.driver, &key);
        let native_ref =
            json!({"driver": ctx.driver, "nativeId": state.native_item_id, "strength": "weak"});
        let plan = json!({
            "id": state.id,
            "threadId": ctx.thread_id,
            "runId": ctx.run_id,
            "nodeId": node_id,
            "status": if completed { "completed" } else { "active" },
            "kind": "todo_list",
            "steps": steps,
        });
        let stamped = with_plan_step_durations(&plan, state.latest.as_ref(), &now);
        state.latest = Some(stamped.clone());
        let completed_at = if completed { json!(now) } else { Value::Null };
        let status = if completed { "completed" } else { "running" };
        let started_at = state.started_at.clone();
        let plan_id = state.id.clone();
        events.push(self.event(
            "node.updated",
            Some(&node_id),
            json!({
                "id": node_id,
                "threadId": ctx.thread_id,
                "runId": ctx.run_id,
                "parentNodeId": ctx.root_node_id,
                "rootNodeId": ctx.root_node_id,
                "kind": "todo_list",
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
        events.push(self.event("plan.updated", Some(&node_id), stamped));
        events.push(self.event(
            "turn-item.updated",
            Some(&node_id),
            json!({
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
                "title": null,
                "startedAt": started_at,
                "completedAt": completed_at,
                "updatedAt": now,
                "type": "todo_list",
                "planId": plan_id,
                "steps": plan["steps"],
            }),
        ));
        events
    }

    /// `session/request_permission`: `None` when policy answers it without asking (reads, or a
    /// full-access thread), with the option to select.
    pub fn begin_approval(
        &mut self,
        transport_id: Value,
        params: &Value,
    ) -> Result<(PendingRequest, Vec<Event>), Option<String>> {
        let tool_call = &params["toolCall"];
        let tool_call_id = tool_call["toolCallId"].as_str().unwrap_or_default();
        let mut merged = self
            .tools
            .get(tool_call_id)
            .map(|tool| tool.data.clone())
            .unwrap_or_default();
        if let Value::Object(fields) = tool_call {
            for (key, value) in fields {
                if !value.is_null() {
                    merged.insert(key.clone(), value.clone());
                }
            }
        }
        let merged = Value::Object(merged);
        let options = params["options"].as_array().cloned().unwrap_or_default();
        let kind = merged["kind"].as_str().unwrap_or("other");
        // `acpPermissionDisposition`: reads never ask; full access selects allow-once.
        if matches!(kind, "read" | "search") || self.ctx.runtime_mode == "full-access" {
            return Err(select_option(&options, "allow_once"));
        }
        let mut events = self.close_all_text();
        let request_kind = match kind {
            "execute" => "command",
            "read" | "search" | "fetch" => "file-read",
            "edit" | "delete" | "move" => "file-change",
            _ => "command",
        };
        let prompt = match kind {
            "execute" => tool_command(&merged),
            "edit" | "delete" | "move" | "read" | "fetch" => tool_path(&merged),
            _ => None,
        }
        .or_else(|| merged["title"].as_str().map(str::to_owned));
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
        events.push(self.event("node.updated", Some(&node_id), node.clone()));
        events.push(self.event("runtime-request.updated", Some(&node_id), request.clone()));
        events.push(self.event("turn-item.updated", Some(&node_id), item.clone()));
        Ok((
            PendingRequest {
                transport_id,
                request,
                node,
                turn_item: item,
                kind: PendingKind::Approval { options },
            },
            events,
        ))
    }

    /// `elicitation/create` in form mode; `None` declines a form that cannot be asked.
    pub fn begin_question(
        &mut self,
        transport_id: Value,
        params: &Value,
    ) -> Option<(PendingRequest, Vec<Event>)> {
        let schema = &params["requestedSchema"];
        let message = params["message"].as_str().unwrap_or_default();
        let required: Vec<String> = schema["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|id| id.as_str().map(str::to_owned))
            .collect();
        let mut questions = Vec::new();
        let mut fields = Vec::new();
        for (id, property) in schema["properties"].as_object()? {
            let header = non_empty(&property["title"])
                .unwrap_or_else(|| format!("Question {}", questions.len() + 1));
            let question =
                non_empty(&property["description"]).unwrap_or_else(|| message.to_owned());
            let values: Vec<String> = property["enum"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect();
            let mut entry = json!({"id": id, "header": header, "question": question});
            entry["options"] = Value::Array(
                values
                    .iter()
                    .map(|v| json!({"label": v.trim(), "description": v.trim(), "value": v}))
                    .collect(),
            );
            if !values.is_empty() {
                entry["allowCustomAnswer"] = json!(false);
            }
            if !required.contains(id) {
                entry["required"] = json!(false);
            }
            questions.push(entry);
            fields.push((id.clone(), values));
        }
        let mut events = self.close_all_text();
        let ctx = self.ctx.clone();
        let ordinal = self
            .elicitations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let native_item_id = format!("{}:elicitation:{ordinal}", ctx.native_turn_id);
        let key = self.key(&native_item_id);
        let request_id = ids::runtime_request(&ctx.driver, &ctx.provider_turn_id, &native_item_id);
        let node_id = ids::provider_node(&ctx.driver, &key);
        let native_ref = self.native_ref(&native_item_id, "weak");
        let now = now_iso();
        let request = json!({
            "id": request_id,
            "nodeId": node_id,
            "providerTurnId": ctx.provider_turn_id,
            "nativeRequestRef": native_ref,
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
        Some((
            PendingRequest {
                transport_id,
                request,
                node,
                turn_item: item,
                kind: PendingKind::Question { fields, required },
            },
            events,
        ))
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
        PendingKind::Approval { options } => {
            let option = match decision {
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
        PendingKind::Question { fields, required } => {
            let Some(answers) = answers else {
                return json!({"action": "cancel"});
            };
            let mut content = Map::new();
            for (id, values) in fields {
                let answer = answers.get(id).and_then(Value::as_str);
                match answer {
                    Some(answer) if values.is_empty() || values.iter().any(|v| v == answer) => {
                        content.insert(id.clone(), json!(answer));
                    }
                    _ if required.contains(id) => return json!({"action": "decline"}),
                    _ => {}
                }
            }
            json!({"action": "accept", "content": content})
        }
    }
}

/// The cancelled answer for a request a stopped turn leaves open.
pub fn cancelled_result(pending: &PendingRequest) -> Value {
    match pending.kind {
        PendingKind::Approval { .. } => json!({"outcome": {"outcome": "cancelled"}}),
        PendingKind::Question { .. } => json!({"action": "cancel"}),
    }
}

fn select_option(options: &[Value], kind: &str) -> Option<String> {
    options
        .iter()
        .find(|option| option["kind"] == kind)
        .and_then(|option| option["optionId"].as_str().map(str::to_owned))
}

fn non_empty(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
}

fn tool_status(status: Option<&str>) -> &'static str {
    match status {
        Some("completed") => "completed",
        Some("failed") => "failed",
        Some("pending") => "pending",
        Some("requiresAction") => "waiting",
        _ => "running",
    }
}

fn tool_path(data: &Value) -> Option<String> {
    for location in data["locations"].as_array().into_iter().flatten() {
        if let Some(path) = location["path"].as_str().filter(|p| !p.trim().is_empty()) {
            return Some(path.trim().to_owned());
        }
    }
    for key in ["path", "filePath", "file_path", "url"] {
        if let Some(path) = data["rawInput"][key]
            .as_str()
            .filter(|p| !p.trim().is_empty())
        {
            return Some(path.trim().to_owned());
        }
    }
    for entry in data["content"].as_array().into_iter().flatten() {
        if entry["type"] == "diff"
            && let Some(path) = entry["path"].as_str()
        {
            return Some(path.to_owned());
        }
    }
    None
}

fn tool_command(data: &Value) -> Option<String> {
    data["rawInput"]["command"]
        .as_str()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(str::to_owned)
}

/// `deriveToolActivityPresentation(...).summary`, the title ACP tool state carries.
fn tool_title(data: &Value) -> Option<String> {
    let title = data["title"]
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty());
    Some(match data["kind"].as_str() {
        Some("execute") => "Ran command".to_owned(),
        Some("read") => match tool_path(data) {
            Some(path) => format!("Read {path}"),
            None => "Read file".to_owned(),
        },
        Some("edit" | "delete" | "move") => "Changed files".to_owned(),
        Some("search") => "Searched files".to_owned(),
        _ => return title.map(str::to_owned),
    })
}

/// `textFromUnknown`.
fn text_from(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Array(items) => {
            let parts: Vec<String> = items
                .iter()
                .filter_map(text_from)
                .filter(|t| !t.is_empty())
                .collect();
            (!parts.is_empty()).then(|| parts.join("\n"))
        }
        Value::Object(record) => {
            for key in [
                "output_for_prompt",
                "stdout",
                "stderr",
                "output",
                "combinedOutput",
                "combined_output",
                "content",
                "text",
                "message",
            ] {
                if let Some(text) = record
                    .get(key)
                    .and_then(text_from)
                    .filter(|t| !t.is_empty())
                {
                    return Some(text);
                }
            }
            record
                .get("Result")
                .or_else(|| record.get("result"))
                .filter(|v| v.is_object())
                .and_then(text_from)
        }
        _ => None,
    }
}

/// `acpToolCallDiffPatch` for `{type: "diff", path, oldText?, newText}` content.
fn diff_patch(content: &Value) -> Option<String> {
    let patches: Vec<String> = content
        .as_array()?
        .iter()
        .filter(|entry| entry["type"] == "diff")
        .filter_map(|diff| {
            let path = diff["path"].as_str()?;
            let new_text = diff["newText"].as_str()?;
            let old_text = diff["oldText"].as_str();
            let old_path = if old_text.is_some() {
                path
            } else {
                "/dev/null"
            };
            let unified = similar::TextDiff::from_lines(old_text.unwrap_or(""), new_text)
                .unified_diff()
                .context_radius(3)
                .header(old_path, path)
                .to_string();
            (!unified.is_empty()).then_some(unified)
        })
        .collect();
    (!patches.is_empty()).then(|| patches.join("\n"))
}

fn standard_tool_item(item: &mut Value, data: &Value, status: &str) {
    let raw_input = data.get("rawInput").cloned();
    let raw_output = data
        .get("rawOutput")
        .or_else(|| data.get("content"))
        .cloned();
    let path = tool_path(data);
    let exit_code = (matches!(status, "completed" | "failed"))
        .then(|| {
            raw_output.as_ref().and_then(|output| {
                ["exitCode", "exit_code", "code"]
                    .iter()
                    .find_map(|key| output.get(*key).and_then(Value::as_i64))
            })
        })
        .flatten();
    match data["kind"].as_str() {
        Some("read") => {
            if let Some(path) = &path {
                item["title"] = json!(format!("Read {path}"));
            }
            item["type"] = json!("dynamic_tool");
            item["toolName"] = json!("Read");
            item["input"] = raw_input.unwrap_or_else(|| json!({}));
            if let Some(output) = raw_output {
                item["output"] = output;
            }
        }
        Some("execute") => {
            item["type"] = json!("command_execution");
            item["input"] = json!(tool_command(data).unwrap_or_default());
            if let Some(output) = raw_output.as_ref().and_then(text_from) {
                item["output"] = json!(output);
            }
            if let Some(exit_code) = exit_code {
                item["exitCode"] = json!(exit_code);
            }
        }
        Some("edit" | "delete" | "move") => {
            item["type"] = json!("file_change");
            item["fileName"] = json!(
                path.or_else(|| data["title"].as_str().map(str::to_owned))
                    .unwrap_or_else(|| "File change".into())
            );
            if let Some(diff) =
                diff_patch(&data["content"]).or_else(|| raw_output.as_ref().and_then(text_from))
            {
                item["diffStr"] = json!(diff);
            }
        }
        _ => {
            item["type"] = json!("dynamic_tool");
            item["toolName"] = data
                .get("title")
                .or_else(|| data.get("kind"))
                .cloned()
                .unwrap_or(Value::Null);
            item["input"] = raw_input.unwrap_or_else(|| json!({}));
            if let Some(output) = data.get("rawOutput") {
                item["output"] = output.clone();
            }
        }
    }
}

/// Unnamed streaming text that ends inside an open code fence keeps streaming across a tool.
fn ends_inside_code(text: &str) -> bool {
    text.lines()
        .filter(|line| {
            let trimmed = line.trim_start();
            trimmed.starts_with("```") || trimmed.starts_with("~~~")
        })
        .count()
        % 2
        == 1
}

/// `withPlanStepDurations`: running and pending steps carry when their timing started;
/// completed steps carry how long they ran.
pub fn with_plan_step_durations(
    plan: &Value,
    previous: Option<&Value>,
    occurred_at: &str,
) -> Value {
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
    let message = if message.trim().is_empty() {
        "Provider turn failed."
    } else {
        message.trim()
    };
    json!({
        "class": "provider_error",
        "message": message.chars().take(4_096).collect::<String>(),
        "code": code.map(|code| code.chars().take(128).collect::<String>()).filter(|code| !code.is_empty()),
        "retryable": null,
    })
}

/// A prompt that failed without an answer (`flavor.promptFailure` or `makeProviderFailure` over
/// its cause): the agent process is gone, or it answered with a JSON-RPC error.
pub fn prompt_failure(kind: FlavorKind, error: &AcpError, exit_status: &str) -> Value {
    match error {
        AcpError::Rpc { code, message, .. } => request_failure(kind, *code, message),
        AcpError::Closed | AcpError::Spawn(_) => provider_failure(
            &format!(
                "The provider process exited{exit_status}. Check the server logs for the provider's output, then retry the turn."
            ),
            None,
        ),
    }
}

/// An `AcpRequestError`: Kiro and registry agents show the agent's text; other agents show
/// T3's own text, the sign-in hint for ACP's reserved `auth_required` (-32000).
fn request_failure(kind: FlavorKind, code: i64, message: &str) -> Value {
    match kind {
        FlavorKind::Kiro | FlavorKind::Generic => provider_failure(message, Some(code.to_string())),
        FlavorKind::Fx if code == -32000 => provider_failure(
            "The provider needs you to sign in. Sign in from its provider settings or with its own CLI or app, then retry the turn.",
            None,
        ),
        FlavorKind::Fx => provider_failure("", None),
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
                FlavorKind::Kiro | FlavorKind::Generic => request_failure(
                    kind,
                    code.unwrap_or(-32603),
                    message.unwrap_or("Provider turn failed."),
                ),
                FlavorKind::Fx => provider_failure(
                    message.unwrap_or_default(),
                    code.map(|code| code.to_string()),
                ),
            });
        }
        Some("refusal") => {
            "The agent refused this request. The agent's next turn won't include this message or its reply."
        }
        Some("max_tokens") => "The agent stopped because its reply reached the output token limit.",
        Some("max_turn_requests") => {
            "The agent stopped because it reached its request limit for this turn."
        }
        _ => return None,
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
        let patch = diff_patch(&json!([{"type": "diff", "path": "/w/a.ts",
            "oldText": "a\nb\nc\n", "newText": "a\nb\nc\n\nd\n"}]))
        .unwrap();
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
