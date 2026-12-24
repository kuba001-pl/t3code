//! ACP's less common session updates (`projectSessionUpdate`, `emitPlan`): whole messages,
//! streamed tool output, named plans, the agent's own compaction, notices, and the terminals an
//! agent runs itself.

use std::collections::{HashMap, HashSet};

use base64::Engine;
use serde_json::{Value, json};

use super::acp_adapter::{AcpTurn, PlanState, TextKind, with_plan_step_durations};
use super::acp_tools::{self, ToolState, text_from};
use super::lock;
use crate::orchestration::ids;
use crate::orchestration::sink::Event;
use crate::time::now_iso;

pub const COMPACTION_PREFIX: &str = "acp-compaction:";
/// `MAX_AGENT_TERMINAL_OUTPUT_CHARS`.
const MAX_TERMINAL_CHARS: usize = 320 * 1024;
const MAX_TERMINAL_BYTES: usize = 4 * MAX_TERMINAL_CHARS;
/// Dropped together, so a long output is not moved for every chunk.
const TERMINAL_TRIM_BYTES: usize = 256 * 1024;

/// What a native session keeps between its turns.
#[derive(Default)]
pub struct SessionWork {
    /// `nextElicitationOrdinal`.
    pub elicitations: usize,
    /// The agent may report a finished compaction again (`completedCompactionIds`).
    pub compacted: HashSet<String>,
    plans: HashMap<String, PlanState>,
    terminals: HashMap<String, AgentTerminal>,
    /// The terminals each tool call shows.
    embedded: HashMap<String, Vec<String>>,
}

/// `AcpAgentTerminalState`.
#[derive(Default, Clone)]
struct AgentTerminal {
    command: Option<String>,
    output: Vec<u8>,
    exit: Option<Value>,
}

impl AgentTerminal {
    fn append(&mut self, encoded: &str) {
        let Some(bytes) = decode(encoded) else { return };
        self.output.extend_from_slice(&bytes);
        if self.output.len() > MAX_TERMINAL_BYTES {
            let mut start = self.output.len() - MAX_TERMINAL_BYTES + TERMINAL_TRIM_BYTES;
            while self
                .output
                .get(start)
                .is_some_and(|byte| byte & 0xc0 == 0x80)
            {
                start += 1;
            }
            self.output.drain(..start.min(self.output.len()));
        }
    }

    /// `applyAcpAgentTerminalUpdate`: null clears a field, a missing one keeps it.
    fn apply(&mut self, update: &Value) {
        if update["sessionUpdate"] == "terminal_output_chunk" {
            self.append(update["data"].as_str().unwrap_or_default());
            return;
        }
        if let Some(command) = update.get("command") {
            self.command = command.as_str().map(str::to_owned);
        }
        match update.get("output") {
            Some(Value::Null) => self.output.clear(),
            Some(output) => {
                let encoded = output["data"].as_str().unwrap_or_default();
                if decode(encoded).is_some() {
                    self.output.clear();
                    self.append(encoded);
                }
            }
            None => {}
        }
        if let Some(exit) = update.get("exitStatus") {
            self.exit = Some(exit.clone()).filter(|exit| !exit.is_null());
        }
    }

    /// The end of the output. A character still missing bytes waits for them until the exit.
    fn text(&self) -> String {
        let whole = match std::str::from_utf8(&self.output) {
            Err(error) if error.error_len().is_none() && self.exit.is_none() => error.valid_up_to(),
            _ => self.output.len(),
        };
        let text = String::from_utf8_lossy(&self.output[..whole]);
        let units: Vec<u16> = text.encode_utf16().collect();
        match units.len().checked_sub(MAX_TERMINAL_CHARS) {
            None | Some(0) => text.into_owned(),
            Some(from) => String::from_utf16_lossy(&units[from..]),
        }
    }

    fn status(&self) -> &'static str {
        match &self.exit {
            None => "inProgress",
            Some(exit) if exit["exitCode"] == 0 => "completed",
            Some(_) => "failed",
        }
    }
}

fn decode(encoded: &str) -> Option<Vec<u8>> {
    let encoded = encoded.trim_end_matches('=');
    base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(encoded)
        .ok()
}

/// What a plan update carries.
pub enum PlanContent<'a> {
    Steps(&'a Value),
    Markdown(String),
}

/// The text of a whole message; `None` leaves the message as it is.
pub(super) fn message_text(update: &Value) -> Option<String> {
    let content = update.get("content")?;
    let parts: Vec<String> = content
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(acp_tools::display_text)
        .collect();
    Some(parts.join("\n"))
}

fn bounded(value: &Value, maximum: usize) -> String {
    let text = value.as_str().unwrap_or_default().trim();
    text.chars().take(maximum).collect()
}

fn call(update: Value) -> Option<ToolState> {
    acp_tools::parse(&update, None)
}

impl AcpTurn {
    pub(super) fn on_other_update(&mut self, kind: &str, update: &Value) -> Vec<Event> {
        match kind {
            "agent_message" | "agent_thought" | "user_message" => self.on_message(kind, update),
            "tool_call_content_chunk" => self.on_tool_chunk(update),
            "compaction_update" => self.on_compaction(update),
            "compaction_summary_chunk" => match acp_tools::display_text(&update["content"]) {
                Some(text) => {
                    let id = compaction_id(update);
                    let state = self.tool(&id).cloned().or_else(|| {
                        call(json!({"toolCallId": id, "kind": "think",
                            "title": "Compact context", "status": "in_progress"}))
                    });
                    match state {
                        Some(state) => self.emit_tool(state.with_more_output(&text), update),
                        None => Vec::new(),
                    }
                }
                None => Vec::new(),
            },
            "plan_update" => self.on_named_plan(&update["plan"]),
            "plan_removed" => match update["planId"].as_str().map(str::trim) {
                Some(id) if !id.is_empty() => self.on_plan(id, None),
                _ => Vec::new(),
            },
            "notice" => {
                let title = bounded(&update["title"], 1_024);
                if title.is_empty() {
                    return Vec::new();
                }
                let description = bounded(&update["description"], 4_096);
                let severity = bounded(&update["severity"], 64);
                let description = Some(description.as_str()).filter(|text| !text.is_empty());
                vec![self.notice(&severity, &title, description)]
            }
            "state_update" => self.on_state(update),
            "terminal_update" | "terminal_output_chunk" => self.on_terminal(update),
            super::acp_v2::UNKNOWN => {
                let mut name = bounded(&update["originalSessionUpdate"], 128);
                if name.is_empty() {
                    name = "unknown".into();
                }
                let id = format!("{}:unsupported:{name}", self.ctx.native_turn_id);
                let state = call(
                    json!({"toolCallId": id, "kind": "other", "status": "completed",
                    "title": format!("Unsupported ACP update: {name}")}),
                );
                state.map_or_else(Vec::new, |state| self.emit_tool(state, update))
            }
            _ => Vec::new(),
        }
    }

    fn on_message(&mut self, kind: &str, update: &Value) -> Vec<Event> {
        let id = update["messageId"].as_str().unwrap_or_default();
        if kind == "user_message"
            && let Some(sent) = &self.outgoing
        {
            // The agent's receipt of the prompt names no request, so its text tells it apart.
            if self.echoed.is_none() && update.get("content") == Some(sent) {
                self.echoed = Some(id.to_owned());
            }
            if self.echoed.as_deref() == Some(id) {
                return Vec::new();
            }
        }
        let kind = match kind {
            "user_message" => TextKind::User,
            "agent_message" => TextKind::Assistant,
            _ => TextKind::Reasoning,
        };
        match message_text(update) {
            Some(text) => self.replace_text(kind, text, id),
            None => Vec::new(),
        }
    }

    fn on_tool_chunk(&mut self, update: &Value) -> Vec<Event> {
        let content = &update["content"];
        let text = match content["type"].as_str() {
            Some("content") => acp_tools::display_text(&content["content"]),
            Some("diff") if content.get("changes").is_some() => {
                content["patch"]["text"].as_str().map(str::to_owned)
            }
            Some("diff") => content["newText"].as_str().map(str::to_owned),
            _ => None,
        };
        let paths = super::acp_permission::changed_paths(&json!({"content": [content]}));
        let names_paths = paths.as_ref().is_none_or(|paths| !paths.is_empty());
        if text.is_none() && !names_paths {
            return Vec::new();
        }
        let Some(id) = update["toolCallId"].as_str() else {
            return Vec::new();
        };
        let known = self.tool(id).cloned();
        let Some(mut state) =
            known.or_else(|| call(json!({"toolCallId": id, "status": "in_progress"})))
        else {
            return Vec::new();
        };
        if names_paths {
            state.changed_paths =
                super::acp_permission::merge_paths(state.changed_paths.clone(), paths);
        }
        if let Some(text) = text {
            state = if state.data.contains_key("rawOutput") {
                state.with_more_output(&text)
            } else if content["type"] == "content" {
                state.with_more_content(&text)
            } else {
                let shown = state.data.get("content").and_then(text_from);
                state.with_output(format!("{}{text}", shown.unwrap_or_default()))
            };
        }
        self.emit_tool(state, update)
    }

    fn on_compaction(&mut self, update: &Value) -> Vec<Event> {
        let status = match update["status"].as_str() {
            Some("completed") => "completed",
            Some("failed" | "cancelled") => "failed",
            _ => "in_progress",
        };
        let mut row = json!({"toolCallId": compaction_id(update), "title": "Compact context",
            "kind": "think", "status": status});
        if let Some(meta) = update.get("_meta") {
            row["_meta"] = meta.clone();
        }
        if let Some(summary) = update.get("summary") {
            let parts: Vec<String> = summary
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(acp_tools::display_text)
                .filter(|text| !text.is_empty())
                .collect();
            row["rawOutput"] = if parts.is_empty() {
                Value::Null
            } else {
                json!(parts.join("\n"))
            };
        }
        let Some(mut state) = call(row) else {
            return Vec::new();
        };
        if let Some(error) = update.get("error") {
            state.data.insert("compactionError".into(), error.clone());
        }
        self.emit_tool(state, update)
    }

    fn on_state(&mut self, update: &Value) -> Vec<Event> {
        let id = format!("{}:requires-action", self.ctx.native_turn_id);
        let waiting = self.tool(&id).cloned();
        if update["state"] == "requires_action" {
            let state =
                call(json!({"toolCallId": id, "kind": "other", "title": "Action required"}));
            return match state {
                Some(mut state) => {
                    state.status = Some("requiresAction");
                    self.emit_tool(state, update)
                }
                None => Vec::new(),
            };
        }
        match waiting.filter(|state| state.status == Some("requiresAction")) {
            Some(mut state) => {
                state.status = Some("completed");
                self.emit_tool(state, update)
            }
            None => Vec::new(),
        }
    }

    fn on_named_plan(&mut self, plan: &Value) -> Vec<Event> {
        let id = plan["planId"].as_str().unwrap_or_default().trim();
        if id.is_empty() {
            return Vec::new();
        }
        let kind = plan["type"].as_str().unwrap_or_default();
        let content = match kind {
            "items" if plan["entries"].is_array() => PlanContent::Steps(&plan["entries"]),
            "markdown" if plan["content"].is_string() => {
                PlanContent::Markdown(plan["content"].as_str().unwrap_or_default().to_owned())
            }
            "file" if plan["uri"].is_string() => PlanContent::Markdown(format!(
                "Plan file: {}",
                plan["uri"].as_str().unwrap_or_default()
            )),
            _ => PlanContent::Markdown(format!("[Unsupported ACP plan content: {kind}]")),
        };
        self.on_plan(id, Some(content))
    }

    /// Remembers which terminals a tool call shows (`rememberEmbeddedTerminals`).
    pub(super) fn remember_terminals(&mut self, update: &Value) {
        if !matches!(
            update["sessionUpdate"].as_str(),
            Some("tool_call" | "tool_call_update")
        ) {
            return;
        }
        let terminals: Vec<String> = update["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|entry| entry["type"] == "terminal")
            .filter_map(|entry| entry["terminalId"].as_str().map(str::to_owned))
            .collect();
        if let Some(id) = update["toolCallId"].as_str()
            && !terminals.is_empty()
        {
            lock(&self.work).embedded.insert(id.to_owned(), terminals);
        }
    }

    /// `projectAgentTerminalUpdate`.
    fn on_terminal(&mut self, update: &Value) -> Vec<Event> {
        let Some(id) = update["terminalId"].as_str() else {
            return Vec::new();
        };
        let (terminal, shown_by) = {
            let mut work = lock(&self.work);
            let terminal = work.terminals.entry(id.to_owned()).or_default();
            terminal.apply(update);
            let terminal = terminal.clone();
            let shown_by: Vec<String> = work
                .embedded
                .iter()
                .filter(|(_, terminals)| terminals.iter().any(|shown| shown == id))
                .map(|(call, _)| call.clone())
                .collect();
            (terminal, shown_by)
        };
        let linked = !shown_by.is_empty();
        let calls = if linked {
            shown_by
        } else {
            vec![format!("acp-agent-terminal:{id}")]
        };
        let output = terminal.text();
        let mut events = Vec::new();
        for id in calls {
            let known = self.tool(&id).cloned();
            // A tool call the agent reports owns its status.
            let own_status = known.as_ref().and_then(|state| state.status);
            let seeded = known.or_else(|| {
                let title = terminal.command.as_deref().unwrap_or("Terminal");
                let mut state = call(json!({"toolCallId": id, "kind": "execute"}))?;
                state.title = Some(title.to_owned());
                Some(state)
            });
            let Some(mut state) = seeded else { continue };
            state.status = own_status.filter(|_| linked).or(Some(terminal.status()));
            if terminal.command.is_some() {
                state.command.clone_from(&terminal.command);
            }
            events.extend(self.emit_tool(state.with_output(output.clone()), update));
        }
        events
    }

    /// `emitPlan`: the unnamed plan ends with its turn, a named one is the session's. No content
    /// removes the plan.
    pub(super) fn on_plan(&mut self, id: &str, content: Option<PlanContent<'_>>) -> Vec<Event> {
        let mut events = self.close_all_text();
        let named = id != "legacy";
        let known = if named {
            lock(&self.work).plans.remove(id)
        } else {
            self.plans.remove(id)
        };
        if known.is_none() && content.is_none() {
            return events;
        }
        let now = now_iso();
        let mut state = known.unwrap_or_else(|| PlanState {
            id: ids::plan(&self.ctx.thread_id, &self.ctx.driver, &self.ctx.run_id),
            started_at: now.clone(),
            native_item_id: format!("{}:plan:{}", self.ctx.native_turn_id, ids::enc(id)),
            origin: self.ctx.clone(),
            latest: None,
        });
        events.extend(self.plan_events(&mut state, content, &now));
        if named {
            lock(&self.work).plans.insert(id.to_owned(), state);
        } else {
            self.plans.insert(id.to_owned(), state);
        }
        events
    }

    fn plan_events(
        &self,
        state: &mut PlanState,
        content: Option<PlanContent<'_>>,
        now: &str,
    ) -> Vec<Event> {
        let ctx = &state.origin;
        let key = ids::native_key(&ctx.instance_id, &state.native_item_id);
        let node_id = ids::provider_node(&ctx.driver, &key);
        let native_ref =
            json!({"driver": ctx.driver, "nativeId": state.native_item_id, "strength": "weak"});
        let base = |status: &str| {
            json!({
                "id": state.id,
                "threadId": ctx.thread_id,
                "runId": ctx.run_id,
                "nodeId": node_id,
                "status": status,
            })
        };
        let plan = match content {
            None => {
                let mut plan = state.latest.clone().unwrap_or_default();
                plan["status"] = json!("superseded");
                plan
            }
            Some(PlanContent::Markdown(markdown)) => {
                let mut plan = base("active");
                plan["kind"] = json!("proposed_plan");
                plan["markdown"] = json!(markdown);
                plan
            }
            Some(PlanContent::Steps(entries)) => {
                let steps = plan_steps(entries);
                let done = entries
                    .as_array()
                    .is_some_and(|entries| !entries.is_empty())
                    && steps.iter().all(|step| step["status"] == "completed");
                let mut plan = base(if done { "completed" } else { "active" });
                plan["kind"] = json!("todo_list");
                plan["steps"] = json!(steps);
                plan
            }
        };
        let steps = plan["steps"].clone();
        let plan = if plan["kind"] == "todo_list" {
            with_plan_step_durations(&plan, state.latest.as_ref(), now)
        } else {
            plan
        };
        state.latest = Some(plan.clone());
        let ended = matches!(plan["status"].as_str(), Some("completed" | "superseded"));
        let completed_at = if ended { json!(now) } else { Value::Null };
        let status = if ended { "completed" } else { "running" };
        let todo = plan["kind"] == "todo_list";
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
            "title": null,
            "startedAt": state.started_at,
            "completedAt": completed_at,
            "updatedAt": now,
            "type": if todo { "todo_list" } else { "proposed_plan" },
            "planId": state.id,
        });
        if todo {
            item["steps"] = steps;
        } else {
            item["markdown"] = plan["markdown"].clone();
            item["streaming"] = json!(!ended);
        }
        // A plan the agent named keeps to the run that opened it.
        let event = |kind, payload| {
            self.event(kind, Some(&node_id), payload)
                .run(Some(&ctx.run_id))
        };
        vec![
            event(
                "node.updated",
                json!({
                    "id": node_id,
                    "threadId": ctx.thread_id,
                    "runId": ctx.run_id,
                    "parentNodeId": ctx.root_node_id,
                    "rootNodeId": ctx.root_node_id,
                    "kind": if todo { "todo_list" } else { "plan" },
                    "status": status,
                    "countsForRun": false,
                    "providerThreadId": ctx.provider_thread_id,
                    "providerTurnId": ctx.provider_turn_id,
                    "nativeItemRef": native_ref,
                    "runtimeRequestId": null,
                    "checkpointScopeId": null,
                    "startedAt": state.started_at,
                    "completedAt": completed_at,
                }),
            ),
            event("plan.updated", plan),
            event("turn-item.updated", item),
        ]
    }
}

fn compaction_id(update: &Value) -> String {
    let id = update["compactionId"].as_str().unwrap_or_default();
    format!("{COMPACTION_PREFIX}{id}")
}

/// Plan steps have no cancelled status, and a cancelled entry is not outstanding work.
fn plan_steps(entries: &Value) -> Vec<Value> {
    entries
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter(|(_, entry)| entry["status"] != "cancelled")
        .filter_map(|(index, entry)| {
            let text = match entry["content"].as_str()?.trim() {
                "" => format!("Step {}", index + 1),
                text => text.to_owned(),
            };
            let status = match entry["status"].as_str() {
                Some("in_progress") => "running",
                Some("completed") => "completed",
                _ => "pending",
            };
            Some(json!({"id": format!("acp-step-{}", index + 1), "text": text, "status": status}))
        })
        .collect()
}
