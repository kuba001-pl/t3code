//! Subagents an ACP agent runs itself (fx, Kiro): each one gets a child thread with its task, what
//! it says and the tools it uses (`emitSubagent` in provider-acp's adapter.ts).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::LazyLock;

use indexmap::{IndexMap, IndexSet};
use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::acp_adapter::AcpTurn;
use super::acp_flavor::FlavorKind;
use super::acp_tools::{self, Pace, ToolState};
use super::antigravity;
use super::codex_subagents::subagent_child_thread;
use super::notification::Report;
use crate::orchestration::delegation::subagent_thread_title;
use crate::orchestration::ids;
use crate::orchestration::sink::Event;
use crate::time::now_iso;

/// A child's later text is written this often (`ACP_SUBAGENT_TEXT_FLUSH_INTERVAL`).
pub const CHILD_TEXT_FLUSH_INTERVAL_MS: u64 = 400;

/// `AcpAdapterV2SubagentUpdate`.
#[derive(Clone)]
pub struct SubagentUpdate {
    pub(super) task_id: String,
    pub(super) child_session_id: Option<String>,
    pub(super) prompt: String,
    pub(super) title: Option<String>,
    pub(super) model: Option<String>,
    pub(super) status: &'static str,
    pub(super) result: Option<String>,
}

#[derive(Default)]
struct ChildTool {
    session: String,
    state: Option<ToolState>,
    pace: Pace,
    started_at: Option<String>,
    interrupted: bool,
}

/// `ActiveAcpSubagent`.
pub(super) struct Subagent {
    /// The `subagent.updated` payload as last written.
    pub(super) task: Value,
    pub(super) child_thread_id: String,
    pub(super) child_root_node_id: String,
    pub(super) child_session_id: Option<String>,
    /// Text by native message id; the latest one is the child's reply so far.
    pub(super) messages: HashMap<String, String>,
    pub(super) latest_text: String,
    unwritten: IndexSet<String>,
    ordinals: HashMap<String, i64>,
    tools: IndexMap<String, ChildTool>,
    /// Antigravity's own record of what the child does.
    pub(super) follow: antigravity::Follow,
}

/// The turn's subagents.
#[derive(Default)]
pub struct Subagents {
    pub(super) by_task: IndexMap<String, Subagent>,
    pub(super) by_session: HashMap<String, String>,
    /// What sessions said before the call that names them arrived.
    early: HashMap<String, Vec<Value>>,
    /// The profile whose records tell what Antigravity's subagents do.
    pub(super) profile: Option<PathBuf>,
    /// Idle subagents of earlier turns, which may get new work (`idleOutlivingSubagents`).
    pub(super) idle: IndexMap<String, Subagent>,
}

impl Subagents {
    pub fn is_empty(&self) -> bool {
        self.by_task.is_empty()
    }

    /// The turn's own and the idle ones it may take up again.
    pub(super) fn all(&self) -> impl Iterator<Item = &Subagent> {
        self.by_task.values().chain(self.idle.values())
    }

    fn known(&self, update: &SubagentUpdate) -> Option<String> {
        if self.by_task.contains_key(&update.task_id) {
            return Some(update.task_id.clone());
        }
        let session = update.child_session_id.as_ref()?;
        self.by_session.get(session).cloned()
    }
}

pub(super) fn terminal(status: &str) -> bool {
    matches!(
        status,
        "completed" | "failed" | "interrupted" | "cancelled" | "idle"
    )
}

/// `fxSubagentOutcome`: fx clips a tool result to 199 bytes, so a long reply arrives as cut JSON.
fn fx_outcome(text: &str) -> Option<(bool, Option<String>)> {
    static CLIPPED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"^\{"ok":(true|false),"result":"((?:[^"\\]|\\.)*)"#).expect("regex")
    });
    static CUT_ESCAPE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\\u[0-9a-fA-F]{0,3}$").expect("regex"));
    if let Ok(whole) = serde_json::from_str::<Value>(text)
        && let Some(ok) = whole["ok"].as_bool()
        && let Some(result) = whole.get("result")
        && (result.is_null() || result.is_string())
    {
        return Some((ok, result.as_str().map(str::to_owned)));
    }
    let clipped = CLIPPED.captures(text)?;
    let fragment = &clipped[2];
    let decode = |fragment: &str| serde_json::from_str::<String>(&format!("\"{fragment}\"")).ok();
    let prefix = decode(fragment).or_else(|| decode(&CUT_ESCAPE.replace(fragment, "")));
    let cut = !text[clipped[0].len()..].starts_with('"');
    Some((
        &clipped[1] == "true",
        prefix.map(|prefix| if cut { format!("{prefix}…") } else { prefix }),
    ))
}

/// The message of fx's tool error envelope.
fn fx_failure(text: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(text).ok()?;
    let error = parsed["error"].as_object()?;
    let optional_text = |value: Option<&Value>| match value {
        None => Some(None),
        Some(Value::String(text)) => Some(Some(text.clone())),
        Some(_) => None,
    };
    let details = match error.get("details") {
        None => None,
        Some(Value::Object(details)) => optional_text(details.get("error"))?,
        Some(_) => return None,
    };
    let message = optional_text(error.get("message"))?;
    let code = optional_text(error.get("code"))?;
    details.or(message).or(code)
}

/// `extractFxSubagentUpdate`: fx streams nothing of a child, only its `subagent` call.
fn fx_update(tool: &ToolState) -> Option<SubagentUpdate> {
    if tool.data.get("name").and_then(Value::as_str) != Some("subagent") {
        return None;
    }
    let read = |request: &Value| {
        let text = |key: &str| request[key].as_str().map(str::to_owned);
        let model = match request.get("model") {
            None => None,
            Some(model) => Some(model.as_str()?.to_owned()),
        };
        match request["action"].as_str()? {
            "run" => Some((text("task")?, None, model)),
            "message" => Some((text("message")?, Some(text("agent")?), model)),
            _ => None,
        }
    };
    let input = tool.data.get("rawInput")?;
    let (prompt, title, model) = read(input).or_else(|| read(&input["request"]))?;
    let text = tool
        .data
        .get("content")
        .and_then(Value::as_array)
        .and_then(|content| {
            content
                .iter()
                .map(|entry| entry["content"]["text"].as_str())
                .collect::<Option<Vec<_>>>()
        })
        .and_then(|texts| texts.first().copied());
    let outcome = text.and_then(fx_outcome);
    let status = match tool.status {
        Some("completed") if outcome.as_ref().is_some_and(|(ok, _)| !ok) => "failed",
        Some("completed") => "completed",
        Some("failed") => "failed",
        _ => "running",
    };
    let result = if status == "running" {
        None
    } else {
        outcome
            .and_then(|(_, result)| result)
            .or_else(|| text.and_then(fx_failure))
            .or_else(|| text.map(str::to_owned))
    };
    Some(SubagentUpdate {
        task_id: tool.id.clone(),
        child_session_id: None,
        prompt,
        title,
        model,
        status,
        result,
    })
}

/// The subagent a Kiro frame belongs to, and whether the frame is the call that started it.
fn kiro_subtask(meta: Option<&Value>) -> Option<(&str, bool)> {
    let kiro = &meta?["kiro"];
    let id = kiro["agentSubtaskId"].as_str()?;
    match kiro.get("kind") {
        None => Some((id, false)),
        Some(kind) => Some((id, kind.as_str()? == "agent-subtask")),
    }
}

/// `extractKiroSubagentUpdate`: the call completes with the subagent's final response.
fn kiro_update(tool: &ToolState) -> Option<SubagentUpdate> {
    let (session, true) = kiro_subtask(tool.data.get("meta"))? else {
        return None;
    };
    let input = tool.data.get("rawInput").and_then(|input| {
        Some((
            input["name"].as_str()?.to_owned(),
            input["prompt"].as_str()?.to_owned(),
        ))
    });
    let (title, prompt) = match input {
        Some((name, prompt)) => (Some(name), prompt),
        None => (
            None,
            tool.title
                .clone()
                .unwrap_or_else(|| "Kiro sub-agent".into()),
        ),
    };
    Some(SubagentUpdate {
        task_id: tool.id.clone(),
        child_session_id: Some(session.to_owned()),
        prompt,
        title,
        model: None,
        status: match tool.status {
            Some("failed") => "failed",
            Some("completed") => "completed",
            _ => "running",
        },
        result: tool
            .data
            .get("rawOutput")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

/// The task of Claude's `Agent` tool, once the agent has written all of it.
struct ClaudeTask {
    prompt: String,
    title: Option<String>,
    model: Option<String>,
    is_background: bool,
}

fn claude_task(input: Option<&Value>) -> Option<ClaudeTask> {
    let input = input?;
    let text = |key: &str| match input.get(key) {
        None => Some(None),
        Some(value) => Some(Some(value.as_str()?.to_owned())),
    };
    Some(ClaudeTask {
        prompt: text("prompt")??,
        title: text("description")?,
        model: text("model")?,
        is_background: match input.get("run_in_background") {
            None => false,
            Some(value) => value.as_bool()?,
        },
    })
}

fn is_claude_agent(tool: &ToolState) -> bool {
    matches!(
        tool.data.get("name").and_then(Value::as_str),
        Some("Agent" | "Task")
    )
}

/// `isClaudeProvisionalSubagentTool`: the call whose task is still being written.
pub(super) fn is_provisional(flavor: FlavorKind, tool: &ToolState) -> bool {
    flavor == FlavorKind::Claude
        && is_claude_agent(tool)
        && !matches!(tool.status, Some("failed" | "completed"))
        && claude_task(tool.data.get("rawInput")).is_none()
}

/// `extractClaudeSubagentUpdate`: a background task's call ends long before the task.
fn claude_update(tool: &ToolState) -> Option<SubagentUpdate> {
    if !is_claude_agent(tool) {
        return None;
    }
    let task = claude_task(tool.data.get("rawInput"))?;
    let is_async = tool
        .data
        .get("meta")
        .is_some_and(|meta| meta["claudeCode"]["toolResponse"]["isAsync"] == true);
    Some(SubagentUpdate {
        task_id: tool.id.clone(),
        child_session_id: None,
        prompt: task.prompt,
        title: task.title,
        model: task.model,
        status: match tool.status {
            Some("failed") => "failed",
            Some("completed") if !task.is_background && !is_async => "completed",
            _ => "running",
        },
        result: None,
    })
}

/// The subagent a tool call runs, for agents that have them.
pub fn update_of(flavor: FlavorKind, tool: &ToolState) -> Option<SubagentUpdate> {
    match flavor {
        FlavorKind::Fx => fx_update(tool),
        FlavorKind::Kiro => kiro_update(tool),
        FlavorKind::Devin => super::acp_devin::subagent_update(tool),
        FlavorKind::Copilot => super::acp_copilot::subagent_update(tool),
        FlavorKind::Antigravity => antigravity::subagent_update(tool),
        FlavorKind::Claude => claude_update(tool),
        FlavorKind::Generic => None,
    }
}

impl AcpTurn {
    /// Routes a `session/update` to the turn or to the subagent whose session it names.
    pub fn on_session_update(&mut self, root_session: &str, params: &Value) -> Vec<Event> {
        let update = &params["update"];
        let mut session = params["sessionId"].as_str().unwrap_or_default();
        // Kiro runs subagents inside the parent's session and marks their frames.
        if self.ctx.flavor == FlavorKind::Kiro
            && let Some((subtask, false)) = kiro_subtask(update.get("_meta"))
        {
            session = subtask;
        }
        if session == root_session {
            return self.on_update(update);
        }
        if matches!(
            self.ctx.flavor,
            FlavorKind::Generic | FlavorKind::Claude | FlavorKind::Antigravity
        ) {
            return Vec::new();
        }
        let Some(task_id) = self.subagents.by_session.get(session).cloned() else {
            if update["sessionUpdate"] == "agent_message_chunk"
                && acp_tools::display_text(&update["content"]).is_some()
            {
                self.subagents
                    .early
                    .entry(session.to_owned())
                    .or_default()
                    .push(update.clone());
            }
            return Vec::new();
        };
        self.on_child_update(&task_id, session, update)
    }

    /// `projectSubagentSessionUpdate`.
    fn on_child_update(&mut self, task_id: &str, session: &str, update: &Value) -> Vec<Event> {
        match update["sessionUpdate"].as_str() {
            Some("agent_message_chunk") => match acp_tools::display_text(&update["content"]) {
                Some(text) => {
                    let message = update["messageId"].as_str().unwrap_or("result");
                    self.child_text(task_id, message, &text)
                }
                None => Vec::new(),
            },
            Some(kind @ ("tool_call" | "tool_call_update")) => {
                let fallback = (kind == "tool_call").then_some("pending");
                let Some(tool) = acp_tools::parse(update, fallback) else {
                    return Vec::new();
                };
                match update_of(self.ctx.flavor, &tool) {
                    None => self.child_tool(task_id, session, tool, None),
                    Some(update)
                        if update.task_id == task_id
                            || update.child_session_id.as_deref() == Some(session) =>
                    {
                        self.emit_subagent(update, false)
                    }
                    Some(_) => Vec::new(),
                }
            }
            _ => Vec::new(),
        }
    }

    /// What a session of its own says of a subagent's work (`projectNativeChildFrame`).
    pub(super) fn on_native_child_update(
        &mut self,
        task_id: &str,
        session: &str,
        update: &Value,
    ) -> Vec<Event> {
        match update["sessionUpdate"].as_str() {
            Some(kind @ ("tool_call" | "tool_call_update")) => {
                let fallback = (kind == "tool_call").then_some("pending");
                let Some(mut tool) = acp_tools::parse(update, fallback) else {
                    return Vec::new();
                };
                if self.ctx.flavor == FlavorKind::Devin {
                    super::acp_devin::normalize_tool(&mut tool);
                }
                self.child_tool(task_id, session, tool, None)
            }
            Some("tool_call_content_chunk") if update["content"]["type"] == "content" => {
                let text = acp_tools::display_text(&update["content"]["content"]);
                let (Some(text), Some(id)) = (
                    text.filter(|text| !text.is_empty()),
                    update["toolCallId"].as_str(),
                ) else {
                    return Vec::new();
                };
                let known = self.subagents.by_task.get(task_id).and_then(|subagent| {
                    let key = subagent.tool_key(task_id, session, id);
                    subagent.tools.get(&key)?.state.clone()
                });
                let new = || acp_tools::parse(&json!({"toolCallId": id}), None);
                match known.or_else(new) {
                    Some(tool) => {
                        self.child_tool(task_id, session, tool.with_more_content(&text), None)
                    }
                    None => Vec::new(),
                }
            }
            Some("agent_message") => {
                let message = update["messageId"].as_str().unwrap_or("result");
                match super::acp_updates::message_text(update) {
                    Some(text) => self.replace_child_text(task_id, message, text),
                    None => Vec::new(),
                }
            }
            _ => self.on_child_update(task_id, session, update),
        }
    }

    pub(super) fn child_event(
        &self,
        thread: &str,
        kind: &'static str,
        node: &str,
        payload: Value,
    ) -> Event {
        Event::new(thread, kind, &now_iso(), payload)
            .run(Some(&self.ctx.run_id))
            .node(Some(node))
            .driver(Some(&self.ctx.driver))
            .instance(Some(&self.ctx.instance_id))
    }

    /// `makeSubagentConversationArtifacts` and its two events.
    fn child_message(
        &self,
        subagent: &Subagent,
        native_id: &str,
        role: &str,
        text: &str,
        ordinal: i64,
    ) -> Vec<Event> {
        self.child_message_at(subagent, native_id, role, text, ordinal, &now_iso())
    }

    pub(super) fn child_message_at(
        &self,
        subagent: &Subagent,
        native_id: &str,
        role: &str,
        text: &str,
        ordinal: i64,
        now: &str,
    ) -> Vec<Event> {
        let key = self.key(native_id);
        let message_id = ids::provider_message(&self.ctx.driver, &key);
        let user = role == "user";
        let mut message = json!({
            "createdBy": "agent",
            "creationSource": "provider",
            "id": message_id,
            "threadId": subagent.child_thread_id,
            "runId": null,
            "nodeId": subagent.child_root_node_id,
            "role": role,
        });
        if user {
            message["senderThreadId"] = json!(self.ctx.thread_id);
        }
        message["text"] = json!(text);
        message["attachments"] = json!([]);
        message["streaming"] = json!(false);
        message["createdAt"] = json!(now);
        message["updatedAt"] = json!(now);
        let mut item = json!({
            "id": ids::provider_turn_item(&self.ctx.driver, &key),
            "threadId": subagent.child_thread_id,
            "runId": null,
            "nodeId": subagent.child_root_node_id,
            "providerThreadId": if user { &Value::Null } else { &subagent.task["providerThreadId"] },
            "providerTurnId": null,
            "nativeItemRef": self.native_ref(native_id, "weak"),
            "parentItemId": null,
            "ordinal": ordinal,
            "status": "completed",
            "title": null,
            "startedAt": now,
            "completedAt": now,
            "updatedAt": now,
            "messageId": message_id,
            "text": text,
        });
        if user {
            item["createdBy"] = json!("agent");
            item["creationSource"] = json!("provider");
            item["type"] = json!("user_message");
            item["senderThreadId"] = json!(self.ctx.thread_id);
            item["inputIntent"] = json!("turn_start");
            item["attachments"] = json!([]);
        } else {
            item["type"] = json!("assistant_message");
            item["streaming"] = json!(false);
        }
        let node = &subagent.child_root_node_id;
        vec![
            self.child_event(&subagent.child_thread_id, "message.updated", node, message),
            self.child_event(&subagent.child_thread_id, "turn-item.updated", node, item),
        ]
    }

    /// `emitSubagentAssistant`: a message's first text goes out at once, later text waits.
    fn child_text(&mut self, task_id: &str, message: &str, text: &str) -> Vec<Event> {
        let native_id = format!("{task_id}:message:{message}");
        let Some(subagent) = self.subagents.by_task.get_mut(task_id) else {
            return Vec::new();
        };
        if text.is_empty() {
            return Vec::new();
        }
        let first = !subagent.messages.contains_key(&native_id);
        let written = subagent.messages.entry(native_id.clone()).or_default();
        written.push_str(text);
        subagent.latest_text.clone_from(written);
        if first {
            self.write_child_text(task_id, &native_id)
        } else {
            subagent.unwritten.insert(native_id);
            Vec::new()
        }
    }

    fn replace_child_text(&mut self, task_id: &str, message: &str, text: String) -> Vec<Event> {
        let native_id = format!("{task_id}:message:{message}");
        let Some(subagent) = self.subagents.by_task.get_mut(task_id) else {
            return Vec::new();
        };
        subagent.latest_text.clone_from(&text);
        subagent.messages.insert(native_id.clone(), text);
        self.write_child_text(task_id, &native_id)
    }

    /// The subagent begins anew: what it said and its result no longer count.
    pub(super) fn restart_subagent(&mut self, task_id: &str) -> Vec<Event> {
        let events = self.flush_child(task_id);
        if let Some(subagent) = self.subagents.by_task.get_mut(task_id) {
            subagent.task["result"] = Value::Null;
            subagent.latest_text.clear();
            subagent.messages.clear();
        }
        events
    }

    fn write_child_text(&mut self, task_id: &str, native_id: &str) -> Vec<Event> {
        let Some(subagent) = self.subagents.by_task.get_mut(task_id) else {
            return Vec::new();
        };
        subagent.unwritten.shift_remove(native_id);
        let ordinal = subagent.ordinal_of(native_id);
        let Some(text) = subagent.messages.get(native_id).cloned() else {
            return Vec::new();
        };
        let subagent = &self.subagents.by_task[task_id];
        self.child_message(subagent, native_id, "assistant", &text, ordinal)
    }

    pub fn has_dirty_child_text(&self) -> bool {
        self.subagents
            .by_task
            .values()
            .any(|subagent| !subagent.unwritten.is_empty())
    }

    /// Writes what every subagent said since its last write.
    pub fn flush_child_text(&mut self) -> Vec<Event> {
        let tasks: Vec<String> = self.subagents.by_task.keys().cloned().collect();
        tasks
            .iter()
            .flat_map(|task| self.flush_child(task))
            .collect()
    }

    fn flush_child(&mut self, task_id: &str) -> Vec<Event> {
        let unwritten: Vec<String> = self
            .subagents
            .by_task
            .get(task_id)
            .map(|subagent| subagent.unwritten.iter().cloned().collect())
            .unwrap_or_default();
        unwritten
            .iter()
            .flat_map(|native_id| self.write_child_text(task_id, native_id))
            .collect()
    }

    /// `projectSubagentTool`.
    fn child_tool(
        &mut self,
        task_id: &str,
        session: &str,
        next: ToolState,
        forced: Option<&'static str>,
    ) -> Vec<Event> {
        let interrupted_turn = self.interrupted;
        let Some(subagent) = self.subagents.by_task.get_mut(task_id) else {
            return Vec::new();
        };
        let key = subagent.tool_key(task_id, session, &next.id);
        let tool = subagent.tools.entry(key.clone()).or_default();
        session.clone_into(&mut tool.session);
        let merged = acp_tools::merge(tool.state.as_ref(), next);
        let mut status = forced.or_else(|| {
            (interrupted_turn && merged.status == Some("failed")).then_some("interrupted")
        });
        if merged.status != Some("failed") {
            tool.interrupted = false;
        }
        tool.interrupted |= status == Some("interrupted");
        if merged.status == Some("failed") && tool.interrupted {
            status = Some("interrupted");
        }
        let previous = tool.state.replace(merged.clone());
        if status.is_none() && !tool.pace.shows(previous.as_ref(), &merged) {
            return Vec::new();
        }
        let status = status.unwrap_or_else(|| merged.item_status(false));
        let now = now_iso();
        let started_at = tool.started_at.get_or_insert_with(|| now.clone()).clone();
        let ordinal = subagent.ordinal_of(&key);
        let title = merged
            .title
            .clone()
            .or_else(|| merged.kind.clone())
            .unwrap_or_else(|| "Tool".into());
        let subagent = &self.subagents.by_task[task_id];
        let mut item = json!({
            "id": ids::provider_turn_item(&self.ctx.driver, &self.key(&key)),
            "threadId": subagent.child_thread_id,
            "runId": null,
            "nodeId": subagent.child_root_node_id,
            "providerThreadId": subagent.task["providerThreadId"],
            "providerTurnId": null,
            "nativeItemRef": self.native_ref(&key, "strong"),
            "parentItemId": null,
            "ordinal": ordinal,
            "status": status,
            "title": title,
            "startedAt": started_at,
            "completedAt": terminal(status).then(|| now.clone()),
            "updatedAt": now,
            "type": "dynamic_tool",
        });
        let field = |key: &str| merged.data.get(key).cloned();
        let mut tool_name = title;
        if let Some(call) = acp_tools::mcp_call(&merged) {
            let output = field("rawOutput").unwrap_or(Value::Null);
            let meta = if output["result"].is_object() {
                &output["result"]["_meta"]
            } else {
                &output["_meta"]
            };
            if let Value::Object(shown) = super::cursor_adapter::mcp_presentation(
                Some(&call.server),
                Some(&call.tool),
                &meta["source"],
            ) {
                for (key, value) in shown {
                    item[key.as_str()] = value;
                }
            }
            tool_name = format!("{}.{}", call.server, call.tool);
        }
        item["toolName"] = json!(tool_name);
        item["input"] = field("rawInput").unwrap_or(Value::Null);
        item["output"] = field("rawOutput")
            .or_else(|| field("content"))
            .unwrap_or(Value::Null);
        vec![self.child_event(
            &subagent.child_thread_id,
            "turn-item.updated",
            &subagent.child_root_node_id,
            item,
        )]
    }

    /// Whether the update starts a subagent, which ends the text before it.
    pub fn starts_subagent(&self, update: &SubagentUpdate) -> bool {
        self.subagents.known(update).is_none()
            && !(update.prompt.is_empty() && update.title.is_none())
    }

    /// `emitSubagent`.
    pub fn emit_subagent(&mut self, mut update: SubagentUpdate, stopped: bool) -> Vec<Event> {
        if stopped && update.status == "failed" {
            update.status = "interrupted";
        }
        let reported_failed = update.status == "failed";
        // fx marks what Stop cancelled itself; another agent's failure during Stop is Stop's.
        if reported_failed && self.interrupted && self.ctx.flavor != FlavorKind::Fx {
            update.status = "interrupted";
        }
        let known = self.subagents.known(&update);
        let task_id = known.clone().unwrap_or_else(|| update.task_id.clone());
        if let Some(existing) = self.subagents.by_task.get(&task_id) {
            let before = existing.task["status"].as_str().unwrap_or_default();
            // An ended subagent neither reopens nor ends the same way twice.
            if terminal(before) && (!terminal(update.status) || before == update.status) {
                return Vec::new();
            }
        } else if !self.starts_subagent(&update) {
            return Vec::new();
        }
        let now = now_iso();
        let mut events = Vec::new();
        if known.is_none() {
            events.extend(self.open_subagent(&task_id, &update, &now));
        }
        let model = update
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty());
        let ended = json!(terminal(update.status).then(|| now.clone()));
        if let Some(subagent) = self.subagents.by_task.get_mut(&task_id) {
            if let Some(model) = model {
                subagent.task["model"] = json!(model);
            }
            subagent.task["status"] = json!(update.status);
            if let Some(result) = &update.result {
                subagent.task["result"] = json!(result);
            }
            subagent.task["completedAt"] = ended;
            subagent.task["updatedAt"] = json!(now);
        }
        if let Some(session) = &update.child_session_id {
            events.extend(self.bind_child_session(&task_id, session, &now));
        }
        events.extend(self.follow_status(&task_id, update.status));
        events.extend(self.flush_child(&task_id));
        let silent = self
            .subagents
            .by_task
            .get(&task_id)
            .is_some_and(|subagent| subagent.latest_text.is_empty());
        // A failed child's result explains the failure; it is not the child's reply.
        if update.status != "running"
            && !reported_failed
            && silent
            && let Some(result) = &update.result
        {
            events.extend(self.child_text(&task_id, "result", result));
        }
        let Some(subagent) = self.subagents.by_task.get_mut(&task_id) else {
            return events;
        };
        let result = update
            .result
            .or_else(|| subagent.task["result"].as_str().map(str::to_owned))
            .or_else(|| (!subagent.latest_text.is_empty()).then(|| subagent.latest_text.clone()));
        subagent.task["result"] = json!(result);
        subagent.task["updatedAt"] = json!(now);
        events.extend(self.subagent_events(&task_id));
        events
    }

    fn open_child_tools(&self, task_id: &str) -> Vec<(String, ToolState)> {
        let tools = self
            .subagents
            .by_task
            .get(task_id)
            .map(|it| it.tools.values());
        tools
            .into_iter()
            .flatten()
            .filter_map(|tool| Some((tool.session.clone(), tool.state.clone()?)))
            .filter(|(_, state)| !state.ended())
            .collect()
    }

    /// `terminalizeSubagentTools`.
    pub(super) fn end_child_tools(&mut self, task_id: &str) -> Vec<Event> {
        let mut events = Vec::new();
        for (session, mut tool) in self.open_child_tools(task_id) {
            tool.status = Some("failed");
            events.extend(self.child_tool(task_id, &session, tool, Some("interrupted")));
        }
        events
    }

    /// Writes the subagent's running tools again.
    pub(super) fn repeat_child_tools(&mut self, task_id: &str) -> Vec<Event> {
        let mut events = Vec::new();
        for (session, tool) in self.open_child_tools(task_id) {
            let status = tool.item_status(false);
            events.extend(self.child_tool(task_id, &session, tool, Some(status)));
        }
        events
    }

    /// `terminalizeOpenSubagents`: the agent died, so its subagents and their tools ended.
    pub fn end_open_subagents(&mut self, status: &'static str) -> Vec<Event> {
        let tasks: Vec<String> = self.subagents.by_task.keys().cloned().collect();
        let mut events = Vec::new();
        for task_id in tasks {
            let subagent = &self.subagents.by_task[&task_id];
            let task = &subagent.task;
            let text = |key: &str| task[key].as_str().map(str::to_owned);
            let update = (task["status"] == "running").then(|| SubagentUpdate {
                task_id: task_id.clone(),
                child_session_id: subagent.child_session_id.clone(),
                prompt: text("prompt").unwrap_or_default(),
                title: text("title"),
                model: text("model"),
                status,
                result: text("result"),
            });
            events.extend(self.end_child_tools(&task_id));
            if let Some(update) = update {
                events.extend(self.emit_subagent(update, false));
            }
        }
        events
    }

    /// Whether `session` is one of the turn's subagents.
    pub fn runs_session(&self, session: &str) -> bool {
        self.subagents.by_session.contains_key(session)
    }

    pub fn has_running_subagents(&self) -> bool {
        let mut subagents = self.subagents.by_task.values();
        subagents.any(|subagent| subagent.task["status"] == "running")
    }

    /// `finishSubagentFromNotice`: the agent says a subagent ended, apart from its tool call.
    pub fn finish_subagent(
        &mut self,
        session: &str,
        status: &'static str,
        result: Option<String>,
    ) -> Option<(Vec<Event>, Report)> {
        let task_id = self.subagents.by_session.get(session)?.clone();
        let subagent = self.subagents.by_task.get(&task_id)?;
        if subagent.task["status"] != "running" {
            return None;
        }
        let text = |key: &str| subagent.task[key].as_str().map(str::to_owned);
        let report = Report {
            kind: "subagent",
            label: text("title").or_else(|| text("prompt")),
            outcome: status,
            child_thread_id: Some(subagent.child_thread_id.clone()),
            exit_code: None,
        };
        let update = SubagentUpdate {
            task_id,
            child_session_id: Some(session.to_owned()),
            prompt: text("prompt").unwrap_or_default(),
            title: text("title"),
            model: text("model"),
            status,
            result,
        };
        Some((self.emit_subagent(update, false), report))
    }

    pub fn has_subagents(&self) -> bool {
        !self.subagents.is_empty()
    }

    /// The child thread and its first message, the task.
    fn open_subagent(&mut self, task_id: &str, update: &SubagentUpdate, now: &str) -> Vec<Event> {
        let ctx = &self.ctx;
        let node_id = ids::provider_node(&ctx.driver, &self.key(task_id));
        let child_root_node_id =
            ids::provider_node(&ctx.driver, &self.key(&format!("{task_id}:child-root")));
        let scope = format!(
            "thread:{}",
            self.native_thread_scope(&format!("{}:task:{task_id}", ctx.native_thread_id))
        );
        let digest = Sha256::digest(scope.as_bytes())
            .iter()
            .take(8)
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let child_thread_id = format!("thread:subagent:{digest}");
        let task = json!({
            "id": node_id,
            "threadId": ctx.thread_id,
            "runId": ctx.run_id,
            "parentNodeId": ctx.root_node_id,
            "origin": "provider_native",
            "createdBy": "agent",
            "driver": ctx.driver,
            "providerInstanceId": ctx.instance_id,
            "providerThreadId": null,
            "childThreadId": child_thread_id,
            "nativeTaskRef": self.native_ref(task_id, "strong"),
            "prompt": update.prompt,
            "title": update.title,
            "model": null,
            "status": update.status,
            "result": null,
            "startedAt": now,
            "completedAt": null,
            "updatedAt": now,
        });
        let mut selection = ctx.model_selection.clone();
        if let Some(model) = update
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
        {
            selection["model"] = json!(model);
        }
        let ordinal = i64::try_from(self.subagents.by_task.len() + 1).unwrap_or(i64::MAX);
        let title = subagent_thread_title(
            ctx.app_thread["title"].as_str().unwrap_or_default(),
            update.title.as_deref(),
            &update.prompt,
            ordinal,
        );
        let child_thread = subagent_child_thread(
            &ctx.app_thread,
            &child_thread_id,
            &node_id,
            None,
            &ctx.instance_id,
            selection,
            &title,
            now,
        );
        let subagent = Subagent {
            task,
            child_thread_id: child_thread_id.clone(),
            child_root_node_id,
            child_session_id: None,
            messages: HashMap::new(),
            latest_text: String::new(),
            unwritten: IndexSet::new(),
            ordinals: HashMap::new(),
            tools: IndexMap::new(),
            follow: antigravity::Follow::default(),
        };
        let mut events = vec![self.child_event(
            &child_thread_id,
            "thread.created",
            &self.ctx.root_node_id,
            child_thread,
        )];
        events.extend(self.child_message(
            &subagent,
            &format!("{task_id}:prompt"),
            "user",
            &update.prompt,
            100,
        ));
        self.subagents.by_task.insert(task_id.to_owned(), subagent);
        events
    }

    fn native_thread_scope(&self, native_thread_id: &str) -> String {
        format!(
            "provider:{}:provider-instance:{}:native-thread:{}",
            ids::enc(&self.ctx.driver),
            ids::enc(&self.ctx.instance_id),
            ids::enc(native_thread_id)
        )
    }

    /// The child's own provider thread, once the agent names its session.
    fn bind_child_session(&mut self, task_id: &str, session: &str, now: &str) -> Vec<Event> {
        let provider_thread_id = format!("provider-thread:{}", self.native_thread_scope(session));
        let Some(subagent) = self
            .subagents
            .by_task
            .get_mut(task_id)
            .filter(|subagent| subagent.child_session_id.is_none())
        else {
            return Vec::new();
        };
        subagent.child_session_id = Some(session.to_owned());
        subagent.task["providerThreadId"] = json!(provider_thread_id);
        let child_thread_id = subagent.child_thread_id.clone();
        self.subagents
            .by_session
            .insert(session.to_owned(), task_id.to_owned());
        let provider_thread = json!({
            "id": provider_thread_id,
            "driver": self.ctx.driver,
            "providerInstanceId": self.ctx.instance_id,
            "providerSessionId": self.ctx.provider_session_id,
            "appThreadId": child_thread_id,
            "ownerNodeId": null,
            "nativeThreadRef": self.native_ref(session, "strong"),
            "nativeConversationHeadRef": null,
            "status": "idle",
            "firstRunOrdinal": null,
            "lastRunOrdinal": null,
            "handoffIds": [],
            "forkedFrom": {
                "providerThreadId": self.ctx.provider_thread_id,
                "providerTurnId": self.ctx.provider_turn_id,
            },
            "pendingBackgroundTasks": [],
            "contextUsage": null,
            "nativeMetadata": {"itemIdentityVersion": 2},
            "goal": null,
            "createdAt": now,
            "updatedAt": now,
        });
        let mut events = vec![self.child_event(
            &child_thread_id,
            "provider-thread.updated",
            &self.ctx.root_node_id,
            provider_thread,
        )];
        for update in self.subagents.early.remove(session).unwrap_or_default() {
            events.extend(self.on_child_update(task_id, session, &update));
        }
        events
    }

    /// The parent's subagent node, record and row, and the child's root node.
    fn subagent_events(&self, task_id: &str) -> Vec<Event> {
        let ctx = &self.ctx;
        let subagent = &self.subagents.by_task[task_id];
        let task = &subagent.task;
        let node_id = task["id"].as_str().unwrap_or_default();
        let native_ref = self.native_ref(task_id, "strong");
        let node = |id: &str, thread: &str, fields: Value| {
            let mut node = json!({"id": id, "threadId": thread});
            if let (Value::Object(node), Value::Object(fields)) = (&mut node, fields) {
                node.extend(fields);
                node.extend(Map::from_iter([
                    ("nativeItemRef".to_owned(), native_ref.clone()),
                    ("runtimeRequestId".to_owned(), Value::Null),
                    ("checkpointScopeId".to_owned(), Value::Null),
                    ("startedAt".to_owned(), task["startedAt"].clone()),
                    ("completedAt".to_owned(), task["completedAt"].clone()),
                ]));
            }
            node
        };
        let root_node = &subagent.child_root_node_id;
        vec![
            self.child_event(
                &ctx.thread_id,
                "node.updated",
                node_id,
                node(
                    node_id,
                    &ctx.thread_id,
                    json!({
                        "runId": ctx.run_id,
                        "parentNodeId": ctx.root_node_id,
                        "rootNodeId": ctx.root_node_id,
                        "kind": "subagent",
                        "status": task["status"],
                        "countsForRun": false,
                        "providerThreadId": ctx.provider_thread_id,
                        "providerTurnId": ctx.provider_turn_id,
                    }),
                ),
            ),
            self.child_event(&ctx.thread_id, "subagent.updated", node_id, task.clone()),
            self.child_event(
                &subagent.child_thread_id,
                "node.updated",
                root_node,
                node(
                    root_node,
                    &subagent.child_thread_id,
                    json!({
                        "runId": null,
                        "parentNodeId": null,
                        "rootNodeId": root_node,
                        "kind": "root_turn",
                        "status": task["status"],
                        "countsForRun": false,
                        "providerThreadId": task["providerThreadId"],
                        "providerTurnId": null,
                    }),
                ),
            ),
            self.child_event(
                &ctx.thread_id,
                "turn-item.updated",
                node_id,
                json!({
                    "id": ids::provider_turn_item(&ctx.driver, &self.key(task_id)),
                    "threadId": ctx.thread_id,
                    "runId": ctx.run_id,
                    "nodeId": node_id,
                    "providerThreadId": ctx.provider_thread_id,
                    "providerTurnId": ctx.provider_turn_id,
                    "nativeItemRef": native_ref,
                    "parentItemId": null,
                    "ordinal": 0,
                    "status": task["status"],
                    "title": task["title"],
                    "startedAt": task["startedAt"],
                    "completedAt": task["completedAt"],
                    "updatedAt": task["updatedAt"],
                    "type": "subagent",
                    "subagentId": node_id,
                    "origin": "provider_native",
                    "driver": ctx.driver,
                    "providerInstanceId": ctx.instance_id,
                    "childThreadId": subagent.child_thread_id,
                    "prompt": task["prompt"],
                    "result": task["result"],
                }),
            ),
        ]
    }
}

impl Subagent {
    fn tool_key(&self, task_id: &str, session: &str, tool: &str) -> String {
        if self.child_session_id.as_deref() == Some(session) {
            format!("{task_id}:tool:{tool}")
        } else {
            format!("{task_id}:session:{session}:tool:{tool}")
        }
    }

    pub(super) fn has_row(&self, native_id: &str) -> bool {
        self.ordinals.contains_key(native_id)
    }

    /// `resolveSubagentChildOrdinal`: the task is 100, what follows counts up.
    pub(super) fn ordinal_of(&mut self, native_id: &str) -> i64 {
        let next = 101 + i64::try_from(self.ordinals.len()).unwrap_or(i64::MAX - 101);
        *self.ordinals.entry(native_id.to_owned()).or_insert(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_fx_clipped_keeps_its_readable_part() {
        assert_eq!(
            fx_outcome(r#"{"ok":true,"result":"done"}"#),
            Some((true, Some("done".into())))
        );
        assert_eq!(
            fx_outcome(r#"{"ok":true,"result":"line\nnext \u00"#),
            Some((true, Some("line\nnext …".into())))
        );
        assert_eq!(fx_outcome("Cancelled"), None);
    }
}
