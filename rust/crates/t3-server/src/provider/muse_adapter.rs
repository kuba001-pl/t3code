//! Muse MSP notifications mapped to T3 domain events (`packages/provider-muse/src/server/adapter.ts`:
//! `publishItem`, `emitRetry`, `publishRequest`, `resolvePending`, `finish` and the
//! `handleNotification` cases, with `itemPresentation.ts` and `protocol.ts`). Pure state: the
//! session driver in `muse.rs` does the I/O.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use super::acp_adapter::with_plan_step_durations;
use super::failure::Failure;
use super::muse_subagents::{Shared, child_item_status};
use crate::orchestration::ids;
use crate::orchestration::sink::Event;
use crate::time::now_iso;

pub const DRIVER: &str = "muse";
/// The adapter's 50 ms delta flush.
/// The last instant a JavaScript `Date` holds.
pub const LATEST_DATE_MS: f64 = 8.64e15;
pub const FLUSH_MS: u64 = 50;
const TOOLS_WITH_NATIVE_ROWS: &[&str] = &["write_todos", "request_user_input", "workflow"];
/// Reminder children and other runtime items can start while the model is still retrying.
const MODEL_OUTPUT_KINDS: &[&str] = &["agentMessage", "reasoning", "toolCall"];

pub fn native_ref(native_id: &str) -> Value {
    json!({"driver": DRIVER, "nativeId": native_id, "strength": "strong"})
}

pub(super) fn text_of<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn joined_summary(item: &Value) -> Option<String> {
    item["summary"].as_array().map(|parts| {
        parts
            .iter()
            .map(|part| part.as_str().unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n")
    })
}

/// `makeProviderFailure`.
pub fn failure(message: &str, class: &str, retryable: Option<bool>, code: Option<&str>) -> Value {
    Failure {
        class: Some(class),
        message: Some(message),
        code,
        retryable,
        ..Failure::default()
    }
    .build()
}

/// `formatDuration`.
fn format_duration(ms: i64) -> String {
    if ms < 0 {
        return "0ms".into();
    }
    if ms < 1_000 {
        return format!("{}ms", ms.max(1));
    }
    if ms < 10_000 {
        let tenths = (ms as f64 / 100.0).round() / 10.0;
        return format!("{tenths}s");
    }
    let total = (ms as f64 / 1_000.0).round() as i64;
    if total < 60 {
        return format!("{total}s");
    }
    let (hours, minutes, seconds) = (total / 3_600, (total % 3_600) / 60, total % 60);
    let mut parts = Vec::new();
    if hours > 0 {
        parts.push(format!("{hours}h"));
    }
    if minutes > 0 {
        parts.push(format!("{minutes}m"));
    }
    if seconds > 0 || minutes > 0 {
        parts.push(format!("{seconds}s"));
    }
    parts.join(" ")
}

/// `museItemStatus`.
pub fn item_status(item: &Value) -> &'static str {
    match text_of(item, "status") {
        Some("inProgress") => "running",
        Some("cancelled") => "cancelled",
        Some("completed")
            if !(item["kind"] == "compaction"
                && text_of(item, "outcome").is_some_and(|o| !o.is_empty() && o != "compacted")) =>
        {
            "completed"
        }
        _ => "failed",
    }
}

fn contains_ci(haystack: &str, needles: &[&str]) -> bool {
    let lower = haystack.to_lowercase();
    needles.iter().any(|needle| lower.contains(needle))
}

/// `museToolPresentation`: the type-specific fields of a tool row, with its status and title.
pub fn tool_presentation(item: &Value, status: &str) -> Map<String, Value> {
    let args: Option<Map<String, Value>> = text_of(item, "args")
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|value| value.as_object().cloned());
    let string_arg = |keys: &[&str]| -> Option<String> {
        keys.iter()
            .find_map(|key| args.as_ref()?.get(*key)?.as_str().map(str::to_owned))
    };
    let kind = text_of(item, "kind").unwrap_or_default();
    let tool_name = text_of(item, "tool").unwrap_or(kind).to_owned();
    let non_empty = |key: &str| text_of(item, key).filter(|s| !s.is_empty());
    let title = match kind {
        "subagent" => non_empty("objective")
            .or_else(|| non_empty("role"))
            .unwrap_or("Muse agent")
            .to_owned(),
        "workflow" => non_empty("entryId").unwrap_or("Workflow").to_owned(),
        _ => tool_name.clone(),
    };
    let detail = (status == "failed").then(|| {
        non_empty("failureReason").map_or_else(
            || {
                format!(
                    "Muse reported {}.",
                    text_of(item, "status").unwrap_or_default()
                )
            },
            str::to_owned,
        )
    });
    let text = text_of(item, "visibleOutput")
        .map(str::to_owned)
        .or_else(|| text_of(&item["result"], "summary").map(str::to_owned))
        .or_else(|| text_of(item, "text").map(str::to_owned))
        .or_else(|| joined_summary(item))
        .or_else(|| text_of(item, "finalSummary").map(str::to_owned))
        .or_else(|| text_of(item, "fallbackText").map(str::to_owned))
        .or_else(|| text_of(item, "objective").map(str::to_owned))
        .unwrap_or_default();
    let output = match &detail {
        Some(detail) => [detail.as_str(), text.as_str()]
            .iter()
            .filter(|part| !part.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join("\n"),
        None => text.clone(),
    };
    let mut out = Map::new();
    out.insert("status".into(), json!(status));
    out.insert(
        "title".into(),
        json!(match &detail {
            Some(detail) => format!("{title}: {detail}"),
            None => title,
        }),
    );
    let tool = text_of(item, "tool").unwrap_or_default();
    if kind == "userShell" || contains_ci(tool, &["shell", "bash", "exec_command"]) {
        out.insert("type".into(), json!("command_execution"));
        let input = text_of(item, "commandText")
            .map(str::to_owned)
            .or_else(|| string_arg(&["command", "cmd"]))
            .or_else(|| text_of(item, "args").map(str::to_owned))
            .unwrap_or_default();
        out.insert("input".into(), json!(input));
        out.insert("output".into(), json!(output));
        if let Some(code) = item.get("exitCode").filter(|code| code.is_i64()) {
            out.insert("exitCode".into(), code.clone());
        }
        return out;
    }
    if kind == "toolCall"
        && contains_ci(&tool_name, &["write", "edit", "patch"])
        && let Some(file) = string_arg(&["file_path", "path", "filePath"])
            .map(|file| file.trim().to_owned())
            .filter(|file| !file.is_empty())
    {
        out.insert("type".into(), json!("file_change"));
        out.insert("fileName".into(), json!(file));
        for (key, names) in [
            (
                "oldStr",
                &["old_string", "old_str", "oldStr", "oldText"][..],
            ),
            (
                "newStr",
                &["new_string", "new_str", "newStr", "newText", "content"][..],
            ),
            ("diffStr", &["diff", "patch", "diffStr"][..]),
        ] {
            if let Some(value) = string_arg(names) {
                out.insert(key.into(), json!(value));
            }
        }
        return out;
    }
    if kind == "toolCall" && contains_ci(&tool_name, &["web", "browse", "fetch"]) {
        out.insert("type".into(), json!("web_search"));
        let query = string_arg(&["query", "url", "pattern"])
            .map(|q| q.trim().to_owned())
            .filter(|q| !q.is_empty());
        let page_url = string_arg(&["url"])
            .map(|u| u.trim().to_owned())
            .filter(|u| !u.is_empty());
        let hits = (tool == "web_search" && detail.is_none())
            .then(|| serde_json::from_str::<Value>(&text).ok())
            .flatten()
            .and_then(|parsed| parsed["results"].as_array().cloned())
            .map(|results| {
                results
                    .iter()
                    .map(|hit| {
                        let mut out = Map::new();
                        for key in ["url", "title"] {
                            if let Some(value) =
                                text_of(hit, key).map(str::trim).filter(|v| !v.is_empty())
                            {
                                out.insert(key.into(), json!(value));
                            }
                        }
                        if let Some(snippet) = text_of(hit, "snippet").filter(|s| !s.is_empty()) {
                            out.insert("snippet".into(), json!(snippet));
                        }
                        Value::Object(out)
                    })
                    .collect::<Vec<_>>()
            });
        if let Some(query) = query {
            out.insert("patterns".into(), json!([query]));
        }
        let results = hits.unwrap_or_else(|| {
            if output.is_empty() {
                Vec::new()
            } else {
                let mut hit = Map::new();
                if let Some(url) = &page_url {
                    hit.insert("url".into(), json!(url));
                }
                hit.insert("snippet".into(), json!(output));
                vec![Value::Object(hit)]
            }
        });
        if !results.is_empty() {
            out.insert("results".into(), Value::Array(results));
        }
        return out;
    }
    out.insert("type".into(), json!("dynamic_tool"));
    out.insert("toolName".into(), json!(tool_name));
    out.insert(
        "input".into(),
        args.map_or_else(
            || json!(text_of(item, "args").unwrap_or_default()),
            Value::Object,
        ),
    );
    out.insert("output".into(), json!(output));
    out
}

/// `museApprovalDecision`.
pub fn approval_decision(decision: &str, scope: &str) -> Option<&'static str> {
    match decision {
        "approved" => Some("accept"),
        "approvedForSession" => Some("acceptForSession"),
        "approvedPolicyAmendment" => match scope {
            "session" => Some("acceptForSession"),
            "localPersistent" => Some("acceptAlways"),
            _ => None,
        },
        "denied" | "deniedPolicyAmendment" => Some("decline"),
        "abort" => Some("cancel"),
        _ => None,
    }
}

/// `museApprovalChoices`: the best-ranked choice for each decision, in first-seen order. Shell
/// approvals offer abort instead of denied; decline falls back to abort.
pub fn approval_choices(approval: &Value) -> Vec<(&'static str, Value)> {
    let rank = |choice: &Value| {
        let base = match text_of(choice, "scope") {
            Some("once") => 0,
            Some("session") => 2,
            _ => 4,
        };
        base + i32::from(
            text_of(choice, "decision").is_some_and(|d| d.ends_with("PolicyAmendment")),
        )
    };
    let mut choices: Vec<(&'static str, Value)> = Vec::new();
    for choice in approval["availableChoices"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let Some(decision) = approval_decision(
            text_of(choice, "decision").unwrap_or_default(),
            text_of(choice, "scope").unwrap_or_default(),
        ) else {
            continue;
        };
        match choices.iter_mut().find(|(known, _)| *known == decision) {
            Some(entry) if rank(choice) < rank(&entry.1) => entry.1 = choice.clone(),
            Some(_) => {}
            None => choices.push((decision, choice.clone())),
        }
    }
    if !choices.iter().any(|(decision, _)| *decision == "decline")
        && let Some((_, abort)) = choices.iter().find(|(decision, _)| *decision == "cancel")
    {
        let abort = abort.clone();
        choices.push(("decline", abort));
    }
    choices
}

/// `museApprovalOptions`.
pub fn approval_options(approval: &Value) -> Vec<Value> {
    let choices = approval_choices(approval);
    let decline = choices
        .iter()
        .find(|(decision, _)| *decision == "decline")
        .map(|(_, choice)| choice["choiceId"].clone());
    choices
        .iter()
        .filter(|(decision, choice)| {
            *decision != "cancel" || Some(&choice["choiceId"]) != decline.as_ref()
        })
        .map(|(decision, choice)| json!({"decision": decision, "label": choice["label"]}))
        .collect()
}

/// What a turn needs to name and attribute its events.
#[derive(Clone)]
pub struct MuseContext {
    pub thread_id: String,
    pub run_id: String,
    pub root_node_id: String,
    pub provider_thread_id: String,
    pub provider_session_id: String,
    pub instance_id: String,
    /// The app thread's record, for the child threads of native subagents.
    pub app_thread: Value,
    pub model_selection: Value,
}

struct RetryRow {
    method: String,
    native_id: String,
    retry: Value,
    cause: String,
    code: Option<String>,
    running: bool,
}

/// A live approval or question (`PendingRequest`).
pub struct PendingRequest {
    pub question: bool,
    /// Asked by a workflow child: no run owns it, and it outlives the turn.
    pub child: bool,
    /// T3 answers for the user until that fails.
    pub shown: bool,
    pub native: Value,
    pub request: Value,
    pub node: Value,
    pub item: Value,
    pub response: Option<Value>,
}

impl PendingRequest {
    pub fn native_id(&self) -> &str {
        self.request["nativeRequestRef"]["nativeId"]
            .as_str()
            .unwrap_or_default()
    }

    pub fn id(&self) -> &str {
        self.request["id"].as_str().unwrap_or_default()
    }
}

/// How a turn ended, for the session driver.
pub struct Finished {
    pub status: &'static str,
    pub detail: Option<String>,
}

pub struct MuseTurn {
    pub ctx: MuseContext,
    pub native_id: String,
    pub provider_turn: Value,
    pub shared: Shared,
    /// No longer the active turn; its children may still report.
    pub ended: bool,
    pub joined: HashSet<String>,
    items: HashMap<String, Value>,
    item_order: Vec<String>,
    started: HashMap<String, String>,
    dirty: Vec<String>,
    settled_requests: HashSet<String>,
    retries: Vec<RetryRow>,
    todo_plan_id: Option<String>,
    /// The plan as last stored, which times the next one's steps.
    todo_plan: Option<Value>,
    pub flush_at: Option<tokio::time::Instant>,
    pub interrupt_requested: bool,
    pub compact: bool,
    pub finished: Option<Finished>,
    pub failure_rows: Vec<Event>,
    /// The nodes as last written: an unchanged node is not written again (`isNodeStored`).
    stored_nodes: HashMap<String, Value>,
}

impl MuseTurn {
    pub fn new(
        ctx: MuseContext,
        native_id: String,
        provider_turn: Value,
        thread: Value,
        compact: bool,
    ) -> Self {
        Self {
            ctx,
            native_id,
            provider_turn,
            shared: Shared::new(thread),
            ended: false,
            joined: HashSet::new(),
            items: HashMap::new(),
            item_order: Vec::new(),
            started: HashMap::new(),
            dirty: Vec::new(),
            settled_requests: HashSet::new(),
            retries: Vec::new(),
            todo_plan_id: None,
            todo_plan: None,
            flush_at: None,
            interrupt_requested: false,
            compact,
            finished: None,
            failure_rows: Vec::new(),
            stored_nodes: HashMap::new(),
        }
    }

    pub fn provider_turn_id(&self) -> &str {
        self.provider_turn["id"].as_str().unwrap_or_default()
    }

    pub fn owns(&self, turn_id: &str) -> bool {
        turn_id == self.native_id || self.joined.contains(turn_id)
    }

    pub(super) fn event(&self, kind: &'static str, node_id: Option<&str>, payload: Value) -> Event {
        Event::new(&self.ctx.thread_id, kind, &now_iso(), payload)
            .run(Some(&self.ctx.run_id))
            .node(node_id)
            .driver(Some(DRIVER))
            .instance(Some(&self.ctx.instance_id))
    }

    /// `node.updated`, unless the node is stored as it is.
    pub(super) fn node_event(&mut self, node: Value) -> Option<Event> {
        let id = text_of(&node, "id")?.to_owned();
        if self.stored_nodes.get(&id) == Some(&node) {
            return None;
        }
        self.stored_nodes.insert(id.clone(), node.clone());
        Some(self.event("node.updated", Some(&id), node))
    }

    pub fn turn_event(&self) -> Event {
        self.event(
            "provider-turn.updated",
            Some(&self.ctx.root_node_id),
            self.provider_turn.clone(),
        )
    }

    /// `updateThread`.
    pub fn update_thread(&mut self, patch: Value) -> Event {
        if let (Value::Object(thread), Value::Object(patch)) = (&mut self.shared.thread, patch) {
            thread.extend(patch);
            thread.insert("updatedAt".into(), json!(now_iso()));
        }
        let (run_id, root_node_id) = match self.shared.publisher() {
            Some((run_id, root_node_id)) => (run_id, root_node_id),
            None => (&self.ctx.run_id, &self.ctx.root_node_id),
        };
        Event::new(
            &self.ctx.thread_id,
            "provider-thread.updated",
            &now_iso(),
            self.shared.thread.clone(),
        )
        .run(Some(run_id))
        .node(Some(root_node_id))
        .driver(Some(DRIVER))
        .instance(Some(&self.ctx.instance_id))
    }

    fn identity(&self, native_id: &str) -> String {
        format!(
            "{}:{}:{}:{native_id}",
            self.ctx.instance_id, self.ctx.provider_thread_id, self.native_id
        )
    }

    /// `baseItem`.
    pub(super) fn base_item(&mut self, native_id: &str, time: &str) -> Map<String, Value> {
        let started = self
            .started
            .entry(native_id.to_owned())
            .or_insert_with(|| time.to_owned())
            .clone();
        let identity = self.identity(native_id);
        let mut base = Map::new();
        base.insert(
            "id".into(),
            json!(ids::provider_turn_item(DRIVER, &identity)),
        );
        base.insert(
            "nodeId".into(),
            json!(ids::provider_node(DRIVER, &identity)),
        );
        base.insert("threadId".into(), json!(self.ctx.thread_id));
        base.insert("runId".into(), json!(self.ctx.run_id));
        base.insert(
            "providerThreadId".into(),
            json!(self.ctx.provider_thread_id),
        );
        base.insert("providerTurnId".into(), json!(self.provider_turn_id()));
        base.insert("nativeItemRef".into(), native_ref(native_id));
        base.insert("parentItemId".into(), Value::Null);
        base.insert("ordinal".into(), json!(0));
        base.insert("startedAt".into(), json!(started));
        base.insert("updatedAt".into(), json!(time));
        base
    }

    /// `publishItem`.
    pub fn publish_item(&mut self, item: &Value, terminal: Option<&str>) -> Vec<Event> {
        let kind = text_of(item, "kind").unwrap_or_default();
        // Muse's skill-reminder child runs on every model step; it is housekeeping, not work.
        if kind == "userMessage" || kind == "reminderChild" {
            return Vec::new();
        }
        if kind == "toolCall"
            && text_of(item, "tool").is_some_and(|tool| TOOLS_WITH_NATIVE_ROWS.contains(&tool))
            && item["status"] != "failed"
        {
            return Vec::new();
        }
        let time = now_iso();
        let status = terminal.unwrap_or_else(|| child_item_status(item));
        let mut events = Vec::new();
        if matches!(kind, "subagent" | "workflow") {
            events.extend(self.track_child(item, status));
        }
        if kind == "subagent" {
            events.extend(self.publish_subagent(item, status, &time));
            return events;
        }
        let streaming = status == "running";
        let native_id = text_of(item, "itemId").unwrap_or_default().to_owned();
        let mut base = self.base_item(&native_id, &time);
        base.insert("status".into(), json!(status));
        base.insert(
            "completedAt".into(),
            if streaming { Value::Null } else { json!(time) },
        );
        base.insert(
            "title".into(),
            text_of(item, "tool").map_or(Value::Null, |tool| json!(tool)),
        );
        let text = text_of(item, "text")
            .map(str::to_owned)
            .or_else(|| joined_summary(item))
            .or_else(|| text_of(item, "fallbackText").map(str::to_owned))
            .unwrap_or_default();
        let node_id = base["nodeId"].as_str().unwrap_or_default().to_owned();
        let mut turn_item = base.clone();
        match kind {
            "agentMessage" => {
                let message_id = ids::provider_message(DRIVER, &self.identity(&native_id));
                events.push(self.event(
                    "message.updated",
                    Some(&node_id),
                    json!({
                        "id": message_id,
                        "threadId": self.ctx.thread_id,
                        "runId": self.ctx.run_id,
                        "nodeId": node_id,
                        "role": "assistant",
                        "text": text,
                        "attachments": [],
                        "streaming": streaming,
                        "createdBy": "agent",
                        "creationSource": "provider",
                        "createdAt": base["startedAt"],
                        "updatedAt": time,
                    }),
                ));
                turn_item.insert("type".into(), json!("assistant_message"));
                turn_item.insert("messageId".into(), json!(message_id));
                turn_item.insert("text".into(), json!(text));
                turn_item.insert("streaming".into(), json!(streaming));
            }
            "reasoning" => {
                turn_item.insert("type".into(), json!("reasoning"));
                turn_item.insert("text".into(), json!(text));
                turn_item.insert("streaming".into(), json!(streaming));
            }
            "compaction" => {
                turn_item.insert("type".into(), json!("compaction"));
                turn_item.insert("driver".into(), json!(DRIVER));
                let summary = if text.is_empty() {
                    item.get("reason").cloned().unwrap_or(Value::Null)
                } else {
                    json!(text)
                };
                if !summary.is_null() {
                    turn_item.insert("summary".into(), summary);
                }
            }
            _ => turn_item.extend(tool_presentation(item, status)),
        }
        let node_kind = match kind {
            "agentMessage" => "assistant_message",
            "reasoning" => "reasoning",
            _ => "tool_call",
        };
        let node = json!({
            "id": node_id,
            "threadId": self.ctx.thread_id,
            "runId": self.ctx.run_id,
            "parentNodeId": self.ctx.root_node_id,
            "rootNodeId": self.ctx.root_node_id,
            "kind": node_kind,
            "status": status,
            "countsForRun": false,
            "providerThreadId": self.ctx.provider_thread_id,
            "providerTurnId": self.provider_turn_id(),
            "nativeItemRef": base["nativeItemRef"],
            "runtimeRequestId": null,
            "checkpointScopeId": null,
            "startedAt": base["startedAt"],
            "completedAt": base["completedAt"],
        });
        events.extend(self.node_event(node));
        events.push(self.event(
            "turn-item.updated",
            Some(&node_id),
            Value::Object(turn_item),
        ));
        if kind == "workflow" {
            events.extend(self.publish_workflow_agents(item, &base, status));
        }
        events
    }

    fn retry_event(&mut self, index: usize, status: &str) -> Event {
        let time = now_iso();
        let native_id = self.retries[index].native_id.clone();
        let base = self.base_item(&native_id, &time);
        let row = &self.retries[index];
        let delay = row.retry["retryDelayMs"].as_i64().unwrap_or(0);
        // Clients show only the failure message, so a waiting row carries its delay.
        let message = if status == "running" {
            format!("{}. Retrying in {}.", row.cause, format_duration(delay))
        } else {
            row.cause.clone()
        };
        let title = match status {
            "completed" => "Provider recovered",
            "interrupted" | "cancelled" => "Provider retry stopped",
            _ => "Provider retry",
        };
        let item = json!({
            "id": base["id"],
            "threadId": self.ctx.thread_id,
            "runId": self.ctx.run_id,
            "nodeId": self.ctx.root_node_id,
            "providerThreadId": self.ctx.provider_thread_id,
            "providerTurnId": self.provider_turn_id(),
            "nativeItemRef": null,
            "parentItemId": null,
            "ordinal": 0,
            "status": status,
            "title": title,
            "startedAt": base["startedAt"],
            "completedAt": if status == "running" { Value::Null } else { json!(time) },
            "updatedAt": time,
            "type": "error",
            "failure": failure(&message, "provider_error", Some(true), row.code.as_deref()),
            "retry": row.retry,
        });
        self.event("turn-item.updated", Some(&self.ctx.root_node_id), item)
    }

    /// `settleRetries`: model output or the turn's end closes open retry rows.
    fn settle_retries(&mut self, status: &str) -> Vec<Event> {
        let mut events = Vec::new();
        for index in 0..self.retries.len() {
            if !self.retries[index].running {
                continue;
            }
            self.retries[index].running = false;
            events.push(self.retry_event(index, status));
        }
        events
    }

    /// `item/started`, `item/updated` and `item/completed`. A finished compaction ends a
    /// compaction turn: its status and detail come back.
    pub fn on_item(
        &mut self,
        method: &str,
        item: &Value,
    ) -> (Vec<Event>, Option<(&'static str, Option<String>)>) {
        let kind = text_of(item, "kind").unwrap_or_default();
        if let Some(turn_id) = text_of(item, "turnId").filter(|id| !id.is_empty())
            && !self.owns(turn_id)
            && !(self.compact && kind == "compaction")
        {
            return (Vec::new(), None);
        }
        let item_id = text_of(item, "itemId").unwrap_or_default().to_owned();
        let revision = item["revision"].as_i64().unwrap_or(0);
        if self
            .items
            .get(&item_id)
            .is_some_and(|previous| previous["revision"].as_i64().unwrap_or(0) >= revision)
        {
            return (Vec::new(), None);
        }
        let mut events = Vec::new();
        if method == "item/started" && MODEL_OUTPUT_KINDS.contains(&kind) {
            events.extend(self.settle_retries("completed"));
        }
        if !self.items.contains_key(&item_id) {
            self.item_order.push(item_id.clone());
        }
        self.items.insert(item_id.clone(), item.clone());
        self.dirty.retain(|id| id != &item_id);
        events.extend(self.publish_item(item, None));
        let ended =
            (self.compact && kind == "compaction" && item["status"] != "inProgress").then(|| {
                let outcome = text_of(item, "outcome").unwrap_or_default();
                let status = if item["status"] == "completed"
                    && (outcome.is_empty() || outcome == "compacted")
                {
                    "completed"
                } else if item["status"] == "cancelled" {
                    "cancelled"
                } else {
                    "failed"
                };
                let detail = text_of(item, "failureReason")
                    .or_else(|| text_of(item, "reason"))
                    .map(str::to_owned);
                (status, detail)
            });
        (events, ended)
    }

    /// `item/delta`: the text accumulates and a 50 ms flush publishes it.
    pub fn on_delta(&mut self, params: &Value) {
        let Some(item_id) = text_of(params, "itemId") else {
            return;
        };
        let Some(previous) = self.items.get(item_id) else {
            return;
        };
        if previous["status"] != "inProgress" {
            return;
        }
        let delta = text_of(params, "delta").unwrap_or_default();
        let field = text_of(params, "field").unwrap_or("text");
        let mut item = previous.clone();
        if field == "text" {
            item["text"] = json!(format!(
                "{}{delta}",
                text_of(previous, "text").unwrap_or_default()
            ));
        } else if field == "output" || field == "visibleOutput" {
            item["visibleOutput"] = json!(format!(
                "{}{delta}",
                text_of(previous, "visibleOutput").unwrap_or_default()
            ));
        } else if let Some(index) = field
            .strip_prefix("summary.")
            .and_then(|index| index.parse::<usize>().ok())
            .filter(|index| *index < 100)
        {
            let mut summary: Vec<Value> =
                previous["summary"].as_array().cloned().unwrap_or_default();
            while summary.len() <= index {
                summary.push(Value::Null);
            }
            summary[index] = json!(format!(
                "{}{delta}",
                summary[index].as_str().unwrap_or_default()
            ));
            item["summary"] = Value::Array(summary);
        } else {
            return;
        }
        self.items.insert(item_id.to_owned(), item);
        if !self.dirty.iter().any(|id| id == item_id) {
            self.dirty.push(item_id.to_owned());
        }
        if self.flush_at.is_none() {
            self.flush_at =
                Some(tokio::time::Instant::now() + std::time::Duration::from_millis(FLUSH_MS));
        }
    }

    pub fn flush(&mut self) -> Vec<Event> {
        self.flush_at = None;
        let mut events = Vec::new();
        for id in std::mem::take(&mut self.dirty) {
            if let Some(item) = self.items.get(&id).cloned() {
                events.extend(self.publish_item(&item, None));
            }
        }
        events
    }

    /// `session/contextUsage`.
    pub fn on_context_usage(&mut self, params: &Value) -> Vec<Event> {
        let Some(used) = params["usedTokens"].as_i64() else {
            return Vec::new();
        };
        let mut usage = self.provider_turn["tokenUsage"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        usage.insert("usedTokens".into(), json!(used));
        match params["windowTokens"]
            .as_i64()
            .filter(|window| *window > 0)
            .map(|window| json!(window))
            .or_else(|| usage.get("maxTokens").cloned())
        {
            Some(max) => {
                usage.insert("maxTokens".into(), max);
            }
            None => {
                usage.remove("maxTokens");
            }
        }
        // The thread's snapshot schema has no `updatedAt`; the turn's keeps it.
        let mut snapshot = usage.clone();
        snapshot.remove("updatedAt");
        let thread = self.update_thread(json!({"contextUsage": snapshot}));
        usage.insert("updatedAt".into(), json!(now_iso()));
        let usage = Value::Object(usage);
        self.provider_turn["tokenUsage"] = usage;
        vec![thread, self.turn_event()]
    }

    /// `session/tokenUsage`: the turn's running total.
    pub fn on_token_usage(&mut self, params: &Value) -> Vec<Event> {
        let usage = &params["usage"];
        let int = |value: &Value, key: &str| value[key].as_i64().unwrap_or(0);
        let mut events = self.settle_retries("completed");
        let cached = usage["cacheReadTokens"]
            .as_i64()
            .unwrap_or_else(|| int(usage, "cachedTokens"));
        if let Some(context) = self.shared.thread["contextUsage"].as_object() {
            let mut token = self.provider_turn["tokenUsage"]
                .as_object()
                .cloned()
                .unwrap_or_default();
            token.insert("usedTokens".into(), context["usedTokens"].clone());
            token.insert("inputTokens".into(), json!(int(usage, "inputTokens")));
            token.insert("outputTokens".into(), json!(int(usage, "outputTokens")));
            token.insert("cachedInputTokens".into(), json!(cached));
            token.insert(
                "reasoningOutputTokens".into(),
                json!(int(usage, "reasoningTokens")),
            );
            token.insert("updatedAt".into(), json!(now_iso()));
            self.provider_turn["tokenUsage"] = Value::Object(token);
        }
        let previous = self.provider_turn["turnTokenUsage"].clone();
        let sum = |key: &str, add: i64| previous[key].as_i64().unwrap_or(0) + add;
        let mut turn_usage = Map::new();
        turn_usage.insert("usageScope".into(), json!("main_agent"));
        turn_usage.insert("usageStatus".into(), json!("partial"));
        turn_usage.insert("hasSubagents".into(), json!(self.has_subagents()));
        turn_usage.insert(
            "inputTokens".into(),
            json!(sum("inputTokens", int(params, "promptTokens"))),
        );
        turn_usage.insert(
            "outputTokens".into(),
            json!(sum("outputTokens", int(usage, "outputTokens"))),
        );
        turn_usage.insert(
            "cachedInputTokens".into(),
            json!(sum("cachedInputTokens", cached)),
        );
        if usage.get("cacheWriteTokens").is_some() || previous.get("cacheCreationTokens").is_some()
        {
            turn_usage.insert(
                "cacheCreationTokens".into(),
                json!(sum("cacheCreationTokens", int(usage, "cacheWriteTokens"))),
            );
        }
        turn_usage.insert(
            "reasoningTokens".into(),
            json!(sum("reasoningTokens", int(usage, "reasoningTokens"))),
        );
        self.provider_turn["turnTokenUsage"] = Value::Object(turn_usage);
        events.push(self.turn_event());
        events
    }

    fn has_subagents(&self) -> bool {
        self.items.values().any(|item| item["kind"] == "subagent")
    }

    /// `session/todoListChanged`: the turn's todo list as one plan and row.
    pub fn on_todo(&mut self, params: &Value) -> Vec<Event> {
        let steps: Vec<Value> = params["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| {
                text_of(item, "text").is_some_and(|text| !text.trim().is_empty())
                    && item["status"] != "cancelled"
            })
            .enumerate()
            .map(|(index, item)| {
                json!({
                    "id": format!("{}:todo:{index}", self.native_id),
                    "text": text_of(item, "text").unwrap_or_default().trim(),
                    "status": match text_of(item, "status") {
                        Some("completed") => "completed",
                        Some("inProgress") => "running",
                        _ => "pending",
                    },
                })
            })
            .collect();
        let time = now_iso();
        let base = self.base_item("todo", &time);
        let plan_id = self
            .todo_plan_id
            .get_or_insert_with(|| ids::plan(&self.ctx.thread_id, DRIVER, &self.ctx.run_id))
            .clone();
        let node_id = base["nodeId"].as_str().unwrap_or_default().to_owned();
        let all_done = steps.iter().all(|step| step["status"] == "completed");
        let plan = with_plan_step_durations(
            &json!({
                "id": plan_id,
                "threadId": self.ctx.thread_id,
                "runId": self.ctx.run_id,
                "nodeId": node_id,
                "kind": "todo_list",
                "status": if all_done { "completed" } else { "active" },
                "steps": steps,
            }),
            self.todo_plan.as_ref(),
            &time,
        );
        self.todo_plan = Some(plan.clone());
        let mut item = base.clone();
        item.insert("nativeItemRef".into(), Value::Null);
        item.insert("type".into(), json!("todo_list"));
        item.insert("status".into(), json!("completed"));
        item.insert("title".into(), Value::Null);
        item.insert("completedAt".into(), json!(time));
        item.insert("planId".into(), json!(plan_id));
        item.insert("steps".into(), json!(steps));
        vec![
            self.event("plan.updated", Some(&node_id), plan),
            self.event(
                "node.updated",
                Some(&node_id),
                json!({
                    "id": node_id,
                    "threadId": self.ctx.thread_id,
                    "runId": self.ctx.run_id,
                    "parentNodeId": self.ctx.root_node_id,
                    "rootNodeId": self.ctx.root_node_id,
                    "kind": "todo_list",
                    "status": "completed",
                    "countsForRun": false,
                    "providerThreadId": self.ctx.provider_thread_id,
                    "providerTurnId": self.provider_turn_id(),
                    "nativeItemRef": null,
                    "runtimeRequestId": null,
                    "checkpointScopeId": null,
                    "startedAt": base["startedAt"],
                    "completedAt": time,
                }),
            ),
            self.event("turn-item.updated", Some(&node_id), Value::Object(item)),
        ]
    }

    /// `turn/retryScheduled` and `turn/modelRetryScheduled`: a chain's first retry opens a row;
    /// its later attempts update that row.
    pub fn on_retry(&mut self, method: &str, params: &Value) -> Vec<Event> {
        let attempt = params["attempt"].as_i64().unwrap_or(1);
        let index = if attempt > 1 {
            self.retries.iter().rposition(|row| row.method == method)
        } else {
            None
        };
        let error_kind = text_of(params, "errorKind").map(str::to_owned);
        let cause = match params["httpStatus"].as_i64() {
            Some(status) => Some(format!("HTTP {status}")),
            None => error_kind.clone(),
        };
        let native_id = index.map_or_else(
            || {
                format!(
                    "retry:{}",
                    text_of(&params["sourceRange"]["first"], "id").unwrap_or_default()
                )
            },
            |index| self.retries[index].native_id.clone(),
        );
        let row = RetryRow {
            method: method.to_owned(),
            native_id,
            // Muse counts the first request as attempt 1; T3 counts retries.
            retry: json!({"attempt": attempt,
                "maxAttempts": (params["maxAttempts"].as_i64().unwrap_or(1) - 1).max(1),
                "retryDelayMs": params["retryDelayMs"].as_f64().unwrap_or(0.0).trunc() as i64}),
            cause: text_of(params, "reason").map_or_else(
                || match &cause {
                    Some(cause) if !cause.is_empty() => format!("Model request failed ({cause})"),
                    _ => "Model request failed".to_owned(),
                },
                str::to_owned,
            ),
            code: error_kind,
            running: true,
        };
        let at = match index {
            Some(index) => {
                self.retries[index] = row;
                index
            }
            None => {
                self.retries.push(row);
                self.retries.len() - 1
            }
        };
        vec![self.retry_event(at, "running")]
    }

    /// `publishRequest`. A workflow child's approval is runless: the turn that started the
    /// workflow may end long before the child asks. Muse does not propagate allow-all to those
    /// children, so with `auto_approve` T3 answers for them.
    pub fn publish_request(
        &mut self,
        question: bool,
        native: &Value,
        child: bool,
        auto_approve: bool,
    ) -> Vec<Event> {
        let native_id = if question {
            text_of(native, "userInputId")
        } else {
            text_of(native, "approvalId")
        }
        .unwrap_or_default()
        .to_owned();
        let key = format!(
            "{}:{native_id}",
            if question { "question" } else { "approval" }
        );
        if !child && self.settled_requests.contains(&key) {
            return Vec::new();
        }
        let previous = self
            .shared
            .pending
            .iter()
            .position(|entry| entry.question == question && entry.native_id() == native_id);
        let time = now_iso();
        let request_id = previous.map_or_else(
            || {
                if child {
                    ids::runless_runtime_request(DRIVER, &native_id)
                } else {
                    ids::runtime_request(DRIVER, self.provider_turn_id(), &native_id)
                }
            },
            |index| self.shared.pending[index].id().to_owned(),
        );
        let created_at = previous.map_or_else(
            || json!(time),
            |index| self.shared.pending[index].request["createdAt"].clone(),
        );
        let node_id = ids::approval_node(&request_id);
        let owned = |value: &str| if child { Value::Null } else { json!(value) };
        let provider_turn_id = owned(self.provider_turn_id());
        let run_id = owned(&self.ctx.run_id);
        let subject = &native["subject"];
        let kind = if question {
            "user_input"
        } else {
            match text_of(subject, "kind") {
                Some("shell") => "command",
                Some("fileAccess") if subject["access"] == "read" => "file-read",
                Some("fileAccess") => "file-change",
                _ => "permission",
            }
        };
        let request = json!({
            "id": request_id,
            "nodeId": node_id,
            "providerTurnId": provider_turn_id,
            "nativeRequestRef": native_ref(&native_id),
            "kind": kind,
            "status": "pending",
            "responseCapability": {"type": "live", "providerSessionId": self.ctx.provider_session_id},
            "createdAt": created_at,
            "resolvedAt": null,
        });
        let node = json!({
            "id": node_id,
            "threadId": self.ctx.thread_id,
            "runId": run_id,
            "parentNodeId": owned(&self.ctx.root_node_id),
            "rootNodeId": if child { &node_id } else { &self.ctx.root_node_id },
            "kind": if question { "user_input_request" } else { "approval_request" },
            "status": "waiting",
            "countsForRun": false,
            "providerThreadId": self.ctx.provider_thread_id,
            "providerTurnId": provider_turn_id,
            "nativeItemRef": native_ref(&native_id),
            "runtimeRequestId": request_id,
            "checkpointScopeId": null,
            "startedAt": created_at,
            "completedAt": null,
        });
        let mut item = self.base_item(&format!("request:{native_id}"), &time);
        item.insert("id".into(), json!(ids::approval_turn_item(&request_id)));
        item.insert("nodeId".into(), json!(node_id));
        item.insert("status".into(), json!("waiting"));
        item.insert("title".into(), Value::Null);
        item.insert("completedAt".into(), Value::Null);
        item.insert("runId".into(), run_id);
        item.insert("providerTurnId".into(), provider_turn_id);
        if child {
            item.insert("nativeItemRef".into(), native_ref(&native_id));
            item.insert("startedAt".into(), created_at.clone());
        }
        if question {
            item.insert("type".into(), json!("user_input_request"));
            item.insert("requestId".into(), json!(request_id));
            let questions: Vec<Value> = native["questions"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|question| {
                    let header = text_of(question, "header").filter(|h| !h.is_empty());
                    let options: Vec<Value> = question["options"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|option| {
                            let label = text_of(option, "label").unwrap_or_default();
                            let description = text_of(option, "description")
                                .filter(|d| !d.is_empty())
                                .unwrap_or(label);
                            json!({"label": label, "description": description})
                        })
                        .collect();
                    json!({
                        "id": question["id"],
                        "header": header.unwrap_or("Question"),
                        "question": question["question"],
                        "options": options,
                        "multiSelect": question["selection"]["mode"] == "multiple",
                        "allowCustomAnswer": true,
                        "required": true,
                    })
                })
                .collect();
            item.insert("questions".into(), json!(questions));
        } else {
            item.insert("type".into(), json!("approval_request"));
            item.insert("requestId".into(), json!(request_id));
            item.insert("requestKind".into(), json!(kind));
            let prompt = ["command", "path", "host", "target"]
                .iter()
                .find_map(|key| text_of(subject, key))
                .or_else(|| text_of(native, "toolName"))
                .unwrap_or("Muse requests permission");
            item.insert("prompt".into(), json!(prompt));
            item.insert("options".into(), json!(approval_options(native)));
        }
        let shown = !auto_approve || previous.is_some_and(|index| self.shared.pending[index].shown);
        let entry = PendingRequest {
            question,
            child,
            shown,
            native: native.clone(),
            request,
            node,
            item: Value::Object(item),
            response: None,
        };
        let events = if shown {
            self.request_events(&entry)
        } else {
            Vec::new()
        };
        if auto_approve {
            self.shared.auto_approve.push(entry.id().to_owned());
        }
        match previous {
            Some(index) => self.shared.pending[index] = entry,
            None => self.shared.pending.push(entry),
        }
        events
    }

    fn request_events(&self, entry: &PendingRequest) -> Vec<Event> {
        let node_id = entry.node["id"].as_str().unwrap_or_default();
        [
            ("runtime-request.updated", &entry.request),
            ("node.updated", &entry.node),
            ("turn-item.updated", &entry.item),
        ]
        .into_iter()
        .map(|(kind, payload)| {
            let event = Event::new(&self.ctx.thread_id, kind, &now_iso(), payload.clone())
                .node(Some(node_id))
                .driver(Some(DRIVER))
                .instance(Some(&self.ctx.instance_id));
            if entry.child {
                event
            } else {
                event.run(Some(&self.ctx.run_id))
            }
        })
        .collect()
    }

    /// A request T3 could not answer for the user is shown to them.
    pub fn show_request(&mut self, request_id: &str) -> Vec<Event> {
        let Some(index) = self
            .shared
            .pending
            .iter()
            .position(|entry| entry.id() == request_id)
        else {
            return Vec::new();
        };
        self.shared.pending[index].shown = true;
        self.request_events(&self.shared.pending[index])
    }

    /// `approval/resolved` and `userInput/settled`.
    pub fn on_request_settled(&mut self, method: &str, params: &Value, child: bool) -> Vec<Event> {
        let question = method == "userInput/settled";
        let id = if question {
            text_of(params, "userInputId")
        } else {
            text_of(params, "approvalId")
        };
        let Some(id) = id else {
            return Vec::new();
        };
        if !child {
            self.settled_requests.insert(format!(
                "{}:{id}",
                if question { "question" } else { "approval" }
            ));
        }
        let Some(index) = self
            .shared
            .pending
            .iter()
            .position(|entry| entry.native_id() == id)
        else {
            return Vec::new();
        };
        if self.shared.pending[index].response.is_none()
            && !question
            && let Some(decision) =
                text_of(params, "decision").and_then(|decision| approval_decision(decision, "once"))
        {
            self.shared.pending[index].response = Some(json!({"decision": decision}));
        }
        self.resolve_pending(index, "resolved")
    }

    /// `resolvePending`.
    pub fn resolve_pending(&mut self, index: usize, status: &str) -> Vec<Event> {
        let mut entry = self.shared.pending.remove(index);
        let time = now_iso();
        if status == "resolved"
            && let Some(Value::Object(response)) = &entry.response
        {
            for (key, value) in response {
                entry.request[key] = value.clone();
            }
        }
        entry.request["status"] = json!(status);
        entry.request["resolvedAt"] = json!(time);
        entry.request["responseCapability"] =
            json!({"type": "not_resumable", "reason": "This Muse request has ended."});
        let settled = if status == "resolved" {
            "completed"
        } else {
            "cancelled"
        };
        entry.node["status"] = json!(settled);
        entry.node["completedAt"] = json!(time);
        entry.item["status"] = json!(settled);
        entry.item["completedAt"] = json!(time);
        entry.item["updatedAt"] = json!(time);
        self.request_events(&entry)
    }

    /// `turn/completed` for this turn's own native id: the terminal status, its detail and quota.
    pub fn on_completed(
        &mut self,
        params: &Value,
    ) -> (&'static str, Option<String>, Option<Value>) {
        if let Some(usage) = params.get("usage").filter(|usage| usage.is_object()) {
            let previous_input = self.provider_turn["turnTokenUsage"]["inputTokens"].clone();
            let mut turn_usage = Map::new();
            turn_usage.insert("usageScope".into(), json!("main_agent"));
            turn_usage.insert("usageStatus".into(), json!("complete"));
            turn_usage.insert("hasSubagents".into(), json!(self.has_subagents()));
            turn_usage.insert(
                "inputTokens".into(),
                if previous_input.is_null() {
                    usage["inputTokens"].clone()
                } else {
                    previous_input
                },
            );
            turn_usage.insert("outputTokens".into(), usage["outputTokens"].clone());
            turn_usage.insert(
                "cachedInputTokens".into(),
                usage
                    .get("cacheReadTokens")
                    .cloned()
                    .unwrap_or_else(|| usage["cachedTokens"].clone()),
            );
            turn_usage.insert("reasoningTokens".into(), usage["reasoningTokens"].clone());
            if let Some(write) = usage.get("cacheWriteTokens") {
                turn_usage.insert("cacheCreationTokens".into(), write.clone());
            }
            self.provider_turn["turnTokenUsage"] = Value::Object(turn_usage);
        }
        let status = match text_of(params, "terminal") {
            Some("completed") => "completed",
            Some("cancelled") if self.interrupt_requested => "interrupted",
            Some("cancelled") => "cancelled",
            _ => "failed",
        };
        let detail = text_of(&params["error"], "message")
            .or_else(|| text_of(params, "reason"))
            .map(str::to_owned);
        (status, detail, params["error"].get("quota").cloned())
    }

    /// `finish`: open items settle and the provider turn ends. A failed turn leaves its error rows
    /// in `failure_rows`, for the run's settlement.
    /// The session record and terminal bookkeeping are the driver's.
    pub fn finish(
        &mut self,
        status: &'static str,
        detail: Option<String>,
        broken: bool,
        quota: Option<&Value>,
    ) -> Vec<Event> {
        if self.finished.is_some() {
            return Vec::new();
        }
        let completed_at = now_iso();
        let mut events = Vec::new();
        for id in self.item_order.clone() {
            let Some(item) = self.items.get(&id).cloned() else {
                continue;
            };
            let in_progress = item["status"] == "inProgress";
            if matches!(text_of(&item, "kind"), Some("subagent" | "workflow"))
                && in_progress
                && status == "completed"
                && !broken
            {
                continue;
            }
            if self.dirty.contains(&id) || in_progress {
                events.extend(self.publish_item(&item, in_progress.then_some(status)));
            }
        }
        self.dirty.clear();
        self.flush_at = None;
        events.extend(self.settle_retries(if status == "completed" {
            "completed"
        } else {
            "interrupted"
        }));
        while let Some(index) = self.shared.pending.iter().position(|entry| !entry.child) {
            events.extend(self.resolve_pending(index, "cancelled"));
        }
        self.provider_turn["status"] = json!(status);
        self.provider_turn["completedAt"] = json!(completed_at);
        events.push(self.turn_event());
        let mut patch = json!({"status": if broken { "error" } else { "idle" }});
        if !self.compact && status == "completed" {
            patch["nativeConversationHeadRef"] = native_ref(&self.native_id);
        }
        events.push(self.update_thread(patch));
        if status == "failed" {
            let message = detail.clone().unwrap_or_else(|| "Muse turn failed.".into());
            let usage_limited = !broken && (quota.is_some() || is_usage_limit_failure(&message));
            let class = if broken {
                "transport_error"
            } else if usage_limited {
                "usage_limit"
            } else {
                "provider_error"
            };
            let failure = Failure {
                class: Some(class),
                message: Some(&message),
                reset_at: usage_limit_reset_at(self.shared.usage.as_ref(), quota, &message),
                ..Failure::default()
            }
            .build();
            let mut base = self.base_item(&format!("failure:{}", self.native_id), &completed_at);
            let node_id = base["nodeId"].as_str().unwrap_or_default().to_owned();
            base.insert("type".into(), json!("error"));
            base.insert("status".into(), json!("failed"));
            base.insert(
                "title".into(),
                if usage_limited {
                    json!("Usage limit reached")
                } else {
                    Value::Null
                },
            );
            base.insert("completedAt".into(), json!(completed_at));
            base.insert("failure".into(), failure.clone());
            let own = self.event("turn-item.updated", Some(&node_id), Value::Object(base));
            let terminal_id = format!("terminal-failure:{}", self.provider_turn_id());
            // Every failed turn gets the server's row too, beside the adapter's own.
            let terminal = self.event(
                "turn-item.updated",
                Some(&self.ctx.root_node_id),
                json!({
                    "id": ids::provider_turn_item(DRIVER, &terminal_id),
                    "threadId": self.ctx.thread_id,
                    "runId": self.ctx.run_id,
                    "nodeId": self.ctx.root_node_id,
                    "providerThreadId": self.ctx.provider_thread_id,
                    "providerTurnId": self.provider_turn_id(),
                    "nativeItemRef": null,
                    "parentItemId": null,
                    "ordinal": 0,
                    "status": "failed",
                    "title": if usage_limited { "Usage limit reached" } else { "Provider error" },
                    "startedAt": completed_at,
                    "completedAt": completed_at,
                    "updatedAt": completed_at,
                    "type": "error",
                    "failure": failure,
                }),
            );
            self.failure_rows = vec![own, terminal];
        }
        self.ended = true;
        self.finished = Some(Finished { status, detail });
        events
    }
}

/// `isMuseUsageLimitFailure`: credential proxies may omit `error.quota` from 429 refusals.
pub fn is_usage_limit_failure(message: &str) -> bool {
    let has_429 = message
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|word| word == "429");
    let lower = message.to_lowercase();
    has_429 && (lower.contains("quota") || lower.contains("usage limit"))
}

static NAMED_RESET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\bresets at (\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2}))",
    )
    .expect("a valid built-in pattern")
});

/// `museUsageLimitResetAt`: when every exhausted window has reset, the latest future time that the
/// quota, the refusal's own words or the last usage report name.
fn usage_limit_reset_at(
    usage: Option<&Value>,
    quota: Option<&Value>,
    message: &str,
) -> Option<String> {
    let exhausted = |window: &Value| {
        window["resetsAtMs"].as_f64().filter(|_| {
            window["usedPercent"]
                .as_f64()
                .is_some_and(|used| used >= 100.0)
        })
    };
    let named = NAMED_RESET
        .captures(message)
        .and_then(|found| crate::time::parse_iso(&found[1]));
    [
        usage.and_then(|usage| exhausted(&usage["window"])),
        usage.and_then(|usage| exhausted(&usage["weekly"])),
        quota.and_then(|quota| quota["resetsAtMs"].as_f64()),
        named.map(|ms| ms as f64),
    ]
    .into_iter()
    .flatten()
    .filter(|ms| *ms > crate::time::now_ms() as f64 && *ms <= LATEST_DATE_MS)
    .reduce(f64::max)
    .map(|ms| crate::time::format_iso(ms as i64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_tools_present_as_commands() {
        let item = json!({"itemId": "i", "kind": "toolCall", "tool": "exec_command",
            "args": "{\"cmd\":\"ls\"}", "status": "completed", "visibleOutput": "a\nb", "exitCode": 0});
        let shown = tool_presentation(&item, "completed");
        assert_eq!(shown["type"], "command_execution");
        assert_eq!(shown["input"], "ls");
        assert_eq!(shown["output"], "a\nb");
        assert_eq!(shown["exitCode"], 0);
    }

    #[test]
    fn decline_falls_back_to_abort() {
        let approval = json!({"availableChoices": [
            {"choiceId": "a", "label": "Allow", "decision": "approved", "scope": "once"},
            {"choiceId": "x", "label": "Abort", "decision": "abort", "scope": "once"}]});
        assert_eq!(
            approval_options(&approval),
            vec![
                json!({"decision": "accept", "label": "Allow"}),
                json!({"decision": "decline", "label": "Abort"})
            ]
        );
    }

    #[test]
    fn durations_read_like_the_client() {
        assert_eq!(format_duration(250), "250ms");
        assert_eq!(format_duration(2_500), "2.5s");
        assert_eq!(format_duration(65_000), "1m 5s");
    }
}
