//! Pi agent events mapped to T3 domain events (`packages/provider-pi/src/server/adapter.ts`:
//! `emitStreamItem`, `emitToolItem`, `emitCompaction`, `emitProviderRetry`,
//! `handleExtensionUiRequest`, `emitExtensionError`, `finalizeTurn`). Pure state: the session
//! driver in `pi.rs` does the I/O.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use crate::orchestration::ids;
use crate::orchestration::sink::Event;
use crate::time::now_iso;

pub const DRIVER: &str = "pi";
/// `STREAM_FLUSH_MS`.
pub const STREAM_FLUSH_MS: u64 = 50;
/// Pi's file-changing tools (`PI_FILE_CHANGE_TOOLS`).
const FILE_CHANGE_TOOLS: &[&str] = &["edit", "write"];

pub fn native_ref(native_id: &str, strength: &str) -> Value {
    json!({"driver": DRIVER, "nativeId": native_id, "strength": strength})
}

fn record_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn non_negative(value: &Value, key: &str) -> Option<i64> {
    let number = value.get(key)?.as_f64()?;
    number.is_finite().then(|| number.trunc().max(0.0) as i64)
}

/// `contentText`: the text blocks of a Pi content array.
pub fn content_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|block| block["type"] == "text")
            .filter_map(|block| block["text"].as_str())
            .collect(),
        _ => String::new(),
    }
}

/// `makeProviderFailure` for the classes Pi reports.
pub fn failure(message: &str, class: &str, retryable: Option<bool>) -> Value {
    json!({"class": class, "message": message, "code": null, "retryable": retryable})
}

/// `piMessageTokenUsage`: Pi counts cache reads and writes apart from uncached input.
fn message_usage(usage: &Value) -> Map<String, Value> {
    let mut out = Map::new();
    let cached = non_negative(usage, "cacheRead");
    if let Some(input) = non_negative(usage, "input") {
        let total = input + cached.unwrap_or(0) + non_negative(usage, "cacheWrite").unwrap_or(0);
        out.insert("inputTokens".into(), json!(total));
    }
    if let Some(cached) = cached {
        out.insert("cachedInputTokens".into(), json!(cached));
    }
    if let Some(output) = non_negative(usage, "output") {
        out.insert("outputTokens".into(), json!(output));
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StreamKind {
    Assistant,
    Reasoning,
}

pub struct StreamItem {
    native_item_id: String,
    kind: StreamKind,
    text: String,
    completed: bool,
    published: bool,
    started_at: String,
    /// When its pending 50 ms flush is due (`scheduleStreamFlush`).
    pub flush_due: Option<tokio::time::Instant>,
}

struct Compaction {
    native_item_id: String,
    started_at: String,
}

struct Retry {
    retry: Value,
    failure: Value,
    started_at: String,
}

/// What a turn needs to name and attribute its events.
#[derive(Clone)]
pub struct PiContext {
    pub thread_id: String,
    pub run_id: String,
    pub root_node_id: String,
    pub provider_thread_id: String,
    pub provider_session_id: String,
    pub instance_id: String,
    pub provider_turn_ordinal: i64,
}

/// A pending extension dialog (`PendingPiPrompt`).
#[derive(Clone)]
pub struct PendingPrompt {
    pub native_request_id: String,
    pub method: String,
    pub approval_key: String,
    pub request: Value,
    pub node: Value,
    pub turn_item: Value,
    pub expires_at: Option<tokio::time::Instant>,
}

pub struct PiTurn {
    pub ctx: PiContext,
    /// The adapter's running provider turn (`ActivePiTurn.providerTurn`).
    pub provider_turn: Value,
    next_item_ordinal: i64,
    message_ordinal: i64,
    items: HashMap<String, StreamItem>,
    item_order: Vec<String>,
    tool_args: HashMap<String, Value>,
    tool_started: HashMap<String, String>,
    pub interrupted: bool,
    pub native_aborted: bool,
    pub saw_activity: bool,
    pub settle_when_idle: bool,
    pub command_only: bool,
    pub failure: Option<Value>,
    last_message_usage: Map<String, Value>,
    last_live_used: Option<i64>,
    pub latest_compaction_after: Option<i64>,
    pub reported_model: Option<String>,
    compaction: Option<Compaction>,
    retry: Option<Retry>,
    pub context_window: Option<i64>,
    /// Steers Pi queued in send order; it reads them at a step boundary (`unreadSteers`).
    pub unread_steers: std::collections::VecDeque<String>,
}

impl PiTurn {
    pub fn new(ctx: PiContext, provider_turn: Value, context_window: Option<i64>) -> Self {
        Self {
            next_item_ordinal: ctx.provider_turn_ordinal * 100 + 1,
            ctx,
            provider_turn,
            message_ordinal: 0,
            items: HashMap::new(),
            item_order: Vec::new(),
            tool_args: HashMap::new(),
            tool_started: HashMap::new(),
            interrupted: false,
            native_aborted: false,
            saw_activity: false,
            settle_when_idle: false,
            command_only: false,
            failure: None,
            last_message_usage: Map::new(),
            last_live_used: None,
            latest_compaction_after: None,
            reported_model: None,
            compaction: None,
            retry: None,
            context_window,
            unread_steers: std::collections::VecDeque::new(),
        }
    }

    pub fn provider_turn_id(&self) -> &str {
        self.provider_turn["id"].as_str().unwrap_or_default()
    }

    pub fn compacting(&self) -> bool {
        self.compaction.is_some()
    }

    fn event(&self, kind: &'static str, node_id: Option<&str>, payload: Value) -> Event {
        Event::new(&self.ctx.thread_id, kind, &now_iso(), payload)
            .run(Some(&self.ctx.run_id))
            .node(node_id)
            .driver(Some(DRIVER))
            .instance(Some(&self.ctx.instance_id))
    }

    fn turn_event(&self, payload: Value) -> Event {
        self.event(
            "provider-turn.updated",
            Some(&self.ctx.root_node_id),
            payload,
        )
    }

    /// A new item consumes the next ordinal (`itemOrdinal`); later ids that name the ordinal
    /// (notices, compaction) read it before.
    fn take_ordinal(&mut self) {
        self.next_item_ordinal += 1;
    }

    fn base_item(&self, native_item_id: &str, started_at: &str, updated_at: &str) -> Value {
        json!({
            "id": ids::provider_turn_item(DRIVER, native_item_id),
            "threadId": self.ctx.thread_id,
            "runId": self.ctx.run_id,
            "nodeId": ids::provider_node(DRIVER, native_item_id),
            "providerThreadId": self.ctx.provider_thread_id,
            "providerTurnId": self.provider_turn_id(),
            "nativeItemRef": native_ref(native_item_id, "strong"),
            "parentItemId": null,
            "ordinal": 0,
            "startedAt": started_at,
            "updatedAt": updated_at,
        })
    }

    fn item_node(
        &self,
        native_item_id: &str,
        kind: &str,
        status: &str,
        started_at: &str,
        completed_at: Option<&str>,
    ) -> Event {
        let node_id = ids::provider_node(DRIVER, native_item_id);
        self.event(
            "node.updated",
            Some(&node_id),
            json!({
                "id": node_id,
                "threadId": self.ctx.thread_id,
                "runId": self.ctx.run_id,
                "parentNodeId": self.ctx.root_node_id,
                "rootNodeId": self.ctx.root_node_id,
                "kind": kind,
                "status": status,
                "countsForRun": false,
                "providerThreadId": self.ctx.provider_thread_id,
                "providerTurnId": self.provider_turn_id(),
                "nativeItemRef": native_ref(native_item_id, "strong"),
                "runtimeRequestId": null,
                "checkpointScopeId": null,
                "startedAt": started_at,
                "completedAt": completed_at,
            }),
        )
    }

    fn item_event(&self, item: Value) -> Event {
        let node = item["nodeId"].as_str().map(str::to_owned);
        self.event("turn-item.updated", node.as_deref(), item)
    }

    /// `reportLiveUsage`: Pi attaches the message's cumulative usage to each streaming update.
    pub fn live_usage(&mut self, usage: &Value) -> Vec<Event> {
        let used = non_negative(usage, "totalTokens");
        if used.is_some_and(|used| used > 0) {
            self.last_message_usage = message_usage(usage);
        }
        let (Some(used), Some(window)) = (used, self.context_window) else {
            return Vec::new();
        };
        if used == 0 || Some(used) == self.last_live_used || window == 0 {
            return Vec::new();
        }
        self.last_live_used = Some(used);
        let mut turn = self.provider_turn.clone();
        turn["tokenUsage"] = self.token_usage(used, window);
        vec![self.turn_event(turn)]
    }

    fn token_usage(&self, used: i64, window: i64) -> Value {
        let mut usage = Map::new();
        usage.insert("usedTokens".into(), json!(used));
        usage.insert("maxTokens".into(), json!(window));
        usage.extend(self.last_message_usage.clone());
        usage.insert("updatedAt".into(), json!(now_iso()));
        Value::Object(usage)
    }

    /// `tokenUsageFromStats`: session totals with the last message's breakdown.
    pub fn usage_from_stats(&self, stats: &Value) -> Option<Value> {
        let context = &stats["contextUsage"];
        let window = non_negative(context, "contextWindow")?;
        let used = non_negative(context, "tokens").or(self.latest_compaction_after)?;
        (window != 0).then(|| self.token_usage(used, window))
    }

    pub fn message_started(&mut self, role: Option<&str>) {
        if role == Some("assistant") {
            self.saw_activity = true;
            self.message_ordinal += 1;
        }
    }

    fn stream_id(&self, content_index: i64) -> String {
        format!(
            "{}:m{}:c{content_index}",
            self.provider_turn_id(),
            self.message_ordinal
        )
    }

    fn stream_item(&mut self, kind: StreamKind, content_index: i64) -> String {
        let id = self.stream_id(content_index);
        if !self.items.contains_key(&id) {
            self.take_ordinal();
            self.items.insert(
                id.clone(),
                StreamItem {
                    native_item_id: id.clone(),
                    kind,
                    text: String::new(),
                    completed: false,
                    published: false,
                    started_at: now_iso(),
                    flush_due: None,
                },
            );
            self.item_order.push(id.clone());
        }
        id
    }

    /// `message_update`'s `assistantMessageEvent`.
    pub fn on_message_update(&mut self, delta: &Value) -> Vec<Event> {
        let delta_type = record_str(delta, "type").unwrap_or_default();
        let index = delta["contentIndex"].as_f64().map_or(0, |n| n as i64);
        let kind = if delta_type.starts_with("text_") {
            StreamKind::Assistant
        } else {
            StreamKind::Reasoning
        };
        match delta_type {
            "text_start" | "thinking_start" => {
                // A reconnecting provider starts the block again; its earlier text is abandoned.
                let id = self.stream_id(index);
                if let Some(item) = self.items.get_mut(&id)
                    && !item.completed
                {
                    item.text.clear();
                }
                Vec::new()
            }
            "text_delta" | "thinking_delta" => {
                let id = self.stream_item(kind, index);
                let item = self.items.get_mut(&id).expect("just created");
                item.text
                    .push_str(record_str(delta, "delta").unwrap_or_default());
                if item.flush_due.is_none() && !item.completed {
                    item.flush_due = Some(
                        tokio::time::Instant::now()
                            + std::time::Duration::from_millis(STREAM_FLUSH_MS),
                    );
                }
                Vec::new()
            }
            "text_end" | "thinking_end" => {
                let id = self.stream_item(kind, index);
                let text = record_str(delta, "content")
                    .or_else(|| record_str(delta, "thinking"))
                    .map(str::to_owned);
                self.complete_item(&id, text)
            }
            _ => Vec::new(),
        }
    }

    pub fn next_flush(&self) -> Option<tokio::time::Instant> {
        self.items.values().filter_map(|item| item.flush_due).min()
    }

    /// Fires the 50 ms flushes that are due: a streaming snapshot of each still-open block.
    pub fn flush_due(&mut self) -> Vec<Event> {
        let now = tokio::time::Instant::now();
        let mut events = Vec::new();
        for id in self.item_order.clone() {
            let Some(item) = self.items.get_mut(&id) else {
                continue;
            };
            if item.flush_due.is_none_or(|due| due > now) {
                continue;
            }
            item.flush_due = None;
            // Empty and blank parts arrive on tool-use steps; publishing one leaves an empty message.
            if item.completed || item.text.trim().is_empty() {
                continue;
            }
            events.extend(self.publish(&id, true));
        }
        events
    }

    fn complete_item(&mut self, id: &str, text: Option<String>) -> Vec<Event> {
        let Some(item) = self.items.get_mut(id) else {
            return Vec::new();
        };
        if item.completed {
            return Vec::new();
        }
        item.completed = true;
        item.flush_due = None;
        if let Some(text) = text.filter(|text| !text.is_empty()) {
            item.text = text;
        }
        // A block that was shown and then started again empty still replaces what it showed.
        if item.text.trim().is_empty() && !item.published {
            return Vec::new();
        }
        self.publish(id, false)
    }

    /// `completeOpenStreamItems`.
    pub fn complete_open_items(&mut self) -> Vec<Event> {
        let mut events = Vec::new();
        for id in self.item_order.clone() {
            events.extend(self.complete_item(&id, None));
        }
        events
    }

    fn publish(&mut self, id: &str, streaming: bool) -> Vec<Event> {
        let Some(item) = self.items.get_mut(id) else {
            return Vec::new();
        };
        item.published = true;
        let (native, kind, text, started) = (
            item.native_item_id.clone(),
            item.kind,
            item.text.clone(),
            item.started_at.clone(),
        );
        let now = now_iso();
        let status = if streaming { "running" } else { "completed" };
        let completed_at = (!streaming).then_some(now.as_str());
        let node_kind = match kind {
            StreamKind::Assistant => "assistant_message",
            StreamKind::Reasoning => "reasoning",
        };
        let mut events = vec![self.item_node(&native, node_kind, status, &started, completed_at)];
        let mut item = self.base_item(&native, &started, &now);
        item["status"] = json!(status);
        item["title"] = Value::Null;
        item["completedAt"] = json!(completed_at);
        item["type"] = json!(node_kind);
        if kind == StreamKind::Assistant {
            let message_id = ids::provider_message(DRIVER, &native);
            item["messageId"] = json!(message_id);
            item["text"] = json!(text);
            item["streaming"] = json!(streaming);
            events.push(self.item_event(item));
            let node_id = ids::provider_node(DRIVER, &native);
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
                    "createdAt": started,
                    "updatedAt": now,
                }),
            ));
        } else {
            item["text"] = json!(text);
            item["streaming"] = json!(streaming);
            events.push(self.item_event(item));
        }
        events
    }

    /// `message_end` for an assistant message: open blocks close, the model and errors land.
    pub fn on_assistant_end(&mut self, message: &Value) -> Vec<Event> {
        let events = self.complete_open_items();
        if let (Some(provider), Some(model)) = (
            record_str(message, "provider"),
            record_str(message, "model"),
        ) && !provider.is_empty()
            && !model.is_empty()
        {
            self.reported_model = Some(format!("{provider}/{model}"));
        }
        if record_str(message, "stopReason") == Some("error") && self.failure.is_none() {
            self.failure = Some(failure(
                record_str(message, "errorMessage").unwrap_or("Pi reported a model error."),
                "provider_error",
                None,
            ));
        }
        events
    }

    /// `emitToolItem`.
    pub fn on_tool(&mut self, event: &Value, phase: &str) -> Vec<Event> {
        let Some(call_id) = record_str(event, "toolCallId").map(str::to_owned) else {
            return Vec::new();
        };
        let tool_name = record_str(event, "toolName").unwrap_or("tool").to_owned();
        // Live shell output is a transient delta in Node, never stored.
        if phase == "update" && matches!(tool_name.as_str(), "bash" | "powershell") {
            return Vec::new();
        }
        if phase == "start" {
            self.tool_args
                .insert(call_id.clone(), event["args"].clone());
        }
        let args = if event.get("args").is_some_and(|args| !args.is_null()) {
            event["args"].clone()
        } else {
            self.tool_args.get(&call_id).cloned().unwrap_or(Value::Null)
        };
        let now = now_iso();
        let fresh = !self.tool_started.contains_key(&call_id);
        let started = self
            .tool_started
            .entry(call_id.clone())
            .or_insert_with(|| now.clone())
            .clone();
        if fresh {
            self.take_ordinal();
        }
        let completed = phase == "end";
        let is_error = event["isError"] == true;
        let result = if completed {
            &event["result"]
        } else {
            &event["partialResult"]
        };
        let output_text = content_text(&result["content"]);
        let status = match (completed, is_error) {
            (false, _) => "running",
            (true, false) => "completed",
            (true, true) if self.interrupted => "interrupted",
            (true, true) => "failed",
        };
        let parent = record_str(event, "parentToolCallId");
        let completed_at = completed.then_some(now.as_str());
        let mut node = self.item_node(&call_id, "tool_call", status, &started, completed_at);
        let mut item = self.base_item(&call_id, &started, &now);
        if let Some(parent) = parent {
            node.payload["parentNodeId"] = json!(ids::provider_node(DRIVER, parent));
            item["parentItemId"] = json!(ids::provider_turn_item(DRIVER, parent));
        }
        item["status"] = json!(status);
        item["completedAt"] = json!(completed_at);
        let mut events = vec![node];
        if matches!(tool_name.as_str(), "bash" | "powershell") {
            let exit_code = result["structuredContent"]["exit_code"]
                .as_i64()
                .or_else(|| result["details"]["exitCode"].as_i64());
            item["title"] = json!(tool_name);
            item["type"] = json!("command_execution");
            item["input"] = json!(record_str(&args, "command").unwrap_or_default());
            if !output_text.is_empty() {
                item["output"] = json!(output_text);
            }
            if let Some(code) = exit_code {
                item["exitCode"] = json!(code);
            }
            events.push(self.item_event(item));
            return events;
        }
        if FILE_CHANGE_TOOLS.contains(&tool_name.as_str())
            && let Some(file) = record_str(&args, "path").or_else(|| record_str(&args, "file_path"))
        {
            let diff = record_str(&result["details"], "patch")
                .map(str::to_owned)
                .or_else(|| {
                    (is_error && !output_text.trim().is_empty()).then(|| output_text.clone())
                });
            item["title"] = json!(tool_name);
            item["type"] = json!("file_change");
            item["fileName"] = json!(file);
            if let Some(diff) = diff {
                item["diffStr"] = json!(diff);
            }
            if tool_name == "write"
                && let Some(content) = record_str(&args, "content")
            {
                item["newStr"] = json!(content);
            }
            events.push(self.item_event(item));
            return events;
        }
        item["title"] = json!(tool_name);
        item["type"] = json!("dynamic_tool");
        if let Value::Object(presentation) =
            super::claude_adapter::mcp_tool_presentation(Some(&tool_name), &Value::Null)
        {
            for (key, value) in presentation {
                item[key.as_str()] = value;
            }
        }
        item["toolName"] = json!(tool_name);
        item["input"] = if args.is_null() { json!({}) } else { args };
        if let Some(output) = tool_output(result, &tool_name) {
            item["output"] = output;
        }
        events.push(self.item_event(item));
        events
    }

    fn compaction_events(&self, status: &str, details: Map<String, Value>) -> Vec<Event> {
        let Some(compaction) = &self.compaction else {
            return Vec::new();
        };
        self.compaction_item(compaction, status, details)
    }

    fn compaction_item(
        &self,
        compaction: &Compaction,
        status: &str,
        details: Map<String, Value>,
    ) -> Vec<Event> {
        let now = now_iso();
        let completed_at = (status != "running").then_some(now.as_str());
        let native = &compaction.native_item_id;
        let node = self.item_node(
            native,
            "system",
            status,
            &compaction.started_at,
            completed_at,
        );
        let mut item = self.base_item(native, &compaction.started_at, &now);
        item["status"] = json!(status);
        item["title"] = json!(match status {
            "running" => "Compacting context...",
            "completed" => "Context compacted",
            "failed" => "Context compaction failed",
            _ => "Context compaction stopped",
        });
        item["completedAt"] = json!(completed_at);
        item["type"] = json!("compaction");
        item["driver"] = json!(DRIVER);
        for (key, value) in details {
            item[key.as_str()] = value;
        }
        vec![node, self.item_event(item)]
    }

    pub fn on_compaction_start(&mut self) -> Vec<Event> {
        let mut events = self.compaction_events("cancelled", Map::new());
        let native = format!(
            "compaction:{}:{}",
            self.provider_turn_id(),
            self.next_item_ordinal
        );
        self.take_ordinal();
        self.compaction = Some(Compaction {
            native_item_id: native,
            started_at: now_iso(),
        });
        events.extend(self.compaction_events("running", Map::new()));
        events
    }

    pub fn on_compaction_end(&mut self, event: &Value) -> Vec<Event> {
        let compaction = self.compaction.take().unwrap_or_else(|| {
            let native = format!(
                "compaction:{}:{}",
                self.provider_turn_id(),
                self.next_item_ordinal
            );
            Compaction {
                native_item_id: native,
                started_at: now_iso(),
            }
        });
        let result = &event["result"];
        if result.is_null() {
            if event["aborted"] == true {
                return self.compaction_item(&compaction, "cancelled", Map::new());
            }
            let message =
                record_str(event, "errorMessage").unwrap_or("Pi context compaction failed.");
            let mut details = Map::new();
            details.insert(
                "summary".into(),
                json!(message.chars().take(1000).collect::<String>()),
            );
            return self.compaction_item(&compaction, "failed", details);
        }
        if event["willRetry"] == true {
            self.failure = None;
        }
        self.latest_compaction_after = non_negative(result, "estimatedTokensAfter");
        let mut details = Map::new();
        if let Some(summary) = record_str(result, "summary") {
            details.insert("summary".into(), json!(summary));
        }
        if let Some(before) = non_negative(result, "tokensBefore") {
            details.insert("beforeTokenCount".into(), json!(before));
        }
        if let Some(after) = non_negative(result, "estimatedTokensAfter") {
            details.insert("afterTokenCount".into(), json!(after));
        }
        self.compaction_item(&compaction, "completed", details)
    }

    fn retry_item(&self, retry: &Retry, status: &str, failure_override: Option<&Value>) -> Event {
        let now = now_iso();
        let failure = failure_override.unwrap_or(&retry.failure);
        let title = match status {
            "completed" => "Provider recovered",
            "failed" if failure["class"] == "usage_limit" => "Usage limit reached",
            "failed" => "Provider error",
            "interrupted" | "cancelled" => "Provider retry stopped",
            _ => "Provider retry",
        };
        let failure_id = format!("terminal-failure:{}", self.provider_turn_id());
        self.event(
            "turn-item.updated",
            Some(&self.ctx.root_node_id),
            json!({
                "id": ids::provider_turn_item(DRIVER, &failure_id),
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
                "startedAt": retry.started_at,
                "completedAt": if status == "running" { Value::Null } else { json!(now) },
                "updatedAt": now,
                "type": "error",
                "failure": failure,
                "retry": retry.retry,
            }),
        )
    }

    /// Streamed output after a retry means the provider recovered.
    pub fn recover_retry(&mut self) -> Vec<Event> {
        match self.retry.take() {
            Some(retry) => vec![self.retry_item(&retry, "completed", None)],
            None => Vec::new(),
        }
    }

    pub fn on_retry_start(&mut self, event: &Value) -> Vec<Event> {
        let attempt = non_negative(event, "attempt").unwrap_or(1).max(1);
        let max = non_negative(event, "maxAttempts")
            .unwrap_or(attempt)
            .max(attempt);
        let delay = non_negative(event, "delayMs").unwrap_or(0);
        if self.retry.is_none() {
            self.take_ordinal();
        }
        let started_at = self
            .retry
            .as_ref()
            .map_or_else(now_iso, |retry| retry.started_at.clone());
        let retry = Retry {
            retry: json!({"attempt": attempt, "maxAttempts": max, "retryDelayMs": delay}),
            failure: failure(
                record_str(event, "errorMessage").unwrap_or("Pi provider request failed."),
                "provider_error",
                Some(true),
            ),
            started_at,
        };
        let event = self.retry_item(&retry, "running", None);
        self.retry = Some(retry);
        vec![event]
    }

    pub fn on_retry_end(&mut self, event: &Value) -> Vec<Event> {
        if event["success"] == true {
            self.failure = None;
            let Some(mut retry) = self.retry.take() else {
                return Vec::new();
            };
            if let Some(attempt) = non_negative(event, "attempt") {
                retry.retry["attempt"] = json!(attempt.max(1));
            }
            return vec![self.retry_item(&retry, "completed", None)];
        }
        let failure = failure(
            record_str(event, "finalError").unwrap_or("Pi auto-retry failed."),
            "provider_error",
            Some(false),
        );
        let attempt = non_negative(event, "attempt").unwrap_or(1).max(1);
        if self.retry.is_none() {
            self.take_ordinal();
        }
        let current = self.retry.take();
        let retry = Retry {
            retry: json!({
                "attempt": attempt,
                "maxAttempts": current.as_ref().map_or(json!(attempt), |r| r.retry["maxAttempts"].clone()),
                "retryDelayMs": current.as_ref().map_or(Value::Null, |r| r.retry["retryDelayMs"].clone()),
            }),
            failure: failure.clone(),
            started_at: current.map_or_else(now_iso, |r| r.started_at),
        };
        self.failure = Some(failure);
        let event = self.retry_item(&retry, "failed", None);
        self.retry = Some(retry);
        vec![event]
    }

    /// `emitSystemNotice` inside the turn.
    pub fn notice(&mut self, prefix: &str, message: &str, level: Option<&str>) -> Vec<Event> {
        // Stop's queue notice is one per turn; extension notices are numbered.
        let native = if prefix == "queue-cleared" {
            format!("{prefix}:{}", self.provider_turn_id())
        } else {
            format!(
                "{prefix}:{}:{}",
                self.provider_turn_id(),
                self.next_item_ordinal
            )
        };
        self.take_ordinal();
        let now = now_iso();
        let node = self.item_node(&native, "system", "completed", &now, Some(&now));
        let mut item = self.base_item(&native, &now, &now);
        item["status"] = json!("completed");
        item["completedAt"] = json!(now);
        item["title"] = json!(message);
        item["type"] = json!("system_notice");
        item["message"] = json!(message);
        if let Some(level) = level {
            item["level"] = json!(level);
        }
        vec![node, self.item_event(item)]
    }

    /// `emitExtensionError`.
    pub fn extension_error(&mut self, event: &Value) -> Vec<Event> {
        let native = format!(
            "extension-error:{}:{}",
            self.provider_turn_id(),
            self.next_item_ordinal
        );
        self.take_ordinal();
        let name = extension_display_name(record_str(event, "extensionPath"));
        let mut message = match record_str(event, "event") {
            Some(during) => format!("{name} failed during {during}."),
            None => format!("{name} failed."),
        };
        if let Some(detail) = record_str(event, "error")
            .map(str::trim)
            .filter(|d| !d.is_empty())
        {
            message.push_str("\n\n");
            message.extend(detail.chars().take(2000));
        }
        let now = now_iso();
        let node = self.item_node(&native, "system", "failed", &now, Some(&now));
        let mut item = self.base_item(&native, &now, &now);
        item["status"] = json!("failed");
        item["title"] = json!(name);
        item["completedAt"] = json!(now);
        item["type"] = json!("error");
        item["failure"] = failure(&message, "provider_error", Some(false));
        vec![node, self.item_event(item)]
    }

    /// `handleExtensionUiRequest` for a dialog: the runtime request, its node and item.
    pub fn begin_prompt(&mut self, event: &Value) -> (PendingPrompt, Vec<Event>) {
        let method = record_str(event, "method").unwrap_or_default().to_owned();
        let native_id = record_str(event, "id").unwrap_or_default().to_owned();
        let title_raw = record_str(event, "title").unwrap_or_default();
        let approval_key = format!(
            "{}:{title_raw}{}",
            title_raw.encode_utf16().count(),
            record_str(event, "message").unwrap_or_default()
        );
        let now = now_iso();
        let expires_at = event["timeout"]
            .as_f64()
            .filter(|t| *t != 0.0)
            .map(|timeout| {
                tokio::time::Instant::now()
                    + std::time::Duration::from_millis(timeout.max(0.0) as u64)
            });
        let request_id = ids::runtime_request(DRIVER, self.provider_turn_id(), &native_id);
        let node_id = ids::approval_node(&request_id);
        let confirm = method == "confirm";
        let title = record_str(event, "title").unwrap_or(&method).to_owned();
        let request = json!({
            "id": request_id,
            "nodeId": node_id,
            "providerTurnId": self.provider_turn_id(),
            "nativeRequestRef": native_ref(&native_id, "strong"),
            "kind": if confirm { "command" } else { "user_input" },
            "status": "pending",
            "responseCapability": {"type": "live", "providerSessionId": self.ctx.provider_session_id},
            "createdAt": now,
            "resolvedAt": null,
        });
        let node = json!({
            "id": node_id,
            "threadId": self.ctx.thread_id,
            "runId": self.ctx.run_id,
            "parentNodeId": self.ctx.root_node_id,
            "rootNodeId": self.ctx.root_node_id,
            "kind": if confirm { "approval_request" } else { "user_input_request" },
            "status": "waiting",
            "countsForRun": false,
            "providerThreadId": self.ctx.provider_thread_id,
            "providerTurnId": self.provider_turn_id(),
            "nativeItemRef": native_ref(&native_id, "strong"),
            "runtimeRequestId": request_id,
            "checkpointScopeId": null,
            "startedAt": now,
            "completedAt": null,
        });
        self.take_ordinal();
        let mut item = json!({
            "id": ids::approval_turn_item(&request_id),
            "threadId": self.ctx.thread_id,
            "runId": self.ctx.run_id,
            "nodeId": node_id,
            "providerThreadId": self.ctx.provider_thread_id,
            "providerTurnId": self.provider_turn_id(),
            "nativeItemRef": native_ref(&native_id, "strong"),
            "parentItemId": null,
            "ordinal": 0,
            "status": "waiting",
            "title": title,
            "startedAt": now,
            "completedAt": null,
            "updatedAt": now,
        });
        if confirm {
            item["type"] = json!("approval_request");
            item["requestId"] = json!(request_id);
            item["requestKind"] = json!(approval_kind(&title));
            item["prompt"] = json!(record_str(event, "message").unwrap_or(&title));
        } else {
            item["type"] = json!("user_input_request");
            item["requestId"] = json!(request_id);
            item["questions"] = json!([question(&native_id, &method, &title, event)]);
        }
        let events = vec![
            self.event("runtime-request.updated", Some(&node_id), request.clone()),
            self.event("node.updated", Some(&node_id), node.clone()),
            self.event("turn-item.updated", Some(&node_id), item.clone()),
        ];
        (
            PendingPrompt {
                native_request_id: native_id,
                method,
                approval_key,
                request,
                node,
                turn_item: item,
                expires_at,
            },
            events,
        )
    }

    /// `cancelPrompt`'s events.
    pub fn cancel_prompt(&self, pending: &PendingPrompt) -> Vec<Event> {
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

    /// The adapter's half of `finalizeTurn`: open work settles and the provider turn ends with
    /// its tree refs and usage. Returns the terminal status and the events.
    pub fn finish(
        &mut self,
        tree: Option<&TreeRefs>,
        stats_usage: Option<Value>,
        native_thread_ref: &Value,
    ) -> (&'static str, Vec<Event>) {
        let interrupted = self.interrupted || self.native_aborted;
        let mut events = self.complete_open_items();
        if self.compaction.is_some() {
            let status = if interrupted {
                "cancelled"
            } else if self.failure.is_none() {
                "completed"
            } else {
                "failed"
            };
            events.extend(self.compaction_events(status, Map::new()));
            self.compaction = None;
        }
        if let Some(retry) = &self.retry {
            if interrupted {
                events.push(self.retry_item(retry, "interrupted", None));
                self.retry = None;
            } else if self.failure.is_none() {
                events.push(self.retry_item(retry, "completed", None));
                self.retry = None;
            }
        }
        let failure = if interrupted {
            None
        } else {
            self.failure.clone()
        };
        let status = if interrupted {
            "interrupted"
        } else if failure.is_some() {
            "failed"
        } else {
            "completed"
        };
        let mut turn = self.provider_turn.clone();
        if let Some(tree) = tree
            && let Some(native_turn) = &tree.native_turn_ref
        {
            turn["nativeTurnRef"] = native_turn.clone();
        }
        if !native_thread_ref.is_null() {
            turn["nativeThreadRef"] = native_thread_ref.clone();
        }
        turn["status"] = json!(status);
        turn["completedAt"] = json!(now_iso());
        if let Some(usage) = stats_usage {
            turn["tokenUsage"] = usage;
        }
        if let Some(model) = &self.reported_model {
            turn["model"] = json!(model);
        }
        events.push(self.turn_event(turn));
        if let Some(failure) = failure {
            match &self.retry {
                Some(retry) => events.push(self.retry_item(retry, "failed", Some(&failure))),
                None => {
                    let failure_id = format!("terminal-failure:{}", self.provider_turn_id());
                    let now = now_iso();
                    let title = if failure["class"] == "usage_limit" {
                        "Usage limit reached"
                    } else {
                        "Provider error"
                    };
                    let mut item = self.base_item(&failure_id, &now, &now);
                    item["nodeId"] = json!(self.ctx.root_node_id);
                    item["nativeItemRef"] = Value::Null;
                    item["status"] = json!("failed");
                    item["title"] = json!(title);
                    item["completedAt"] = json!(now);
                    item["type"] = json!("error");
                    item["failure"] = failure;
                    events.push(self.item_event(item));
                }
            }
        }
        (status, events)
    }
}

/// `captureTurnTreeRefs`' result: the turn's user entry and the session's new leaf.
pub struct TreeRefs {
    /// `None` keeps the synthetic ref; `Some(Null)` when the turn left nothing on the branch.
    pub native_turn_ref: Option<Value>,
    pub leaf_id: Option<String>,
}

/// `walkPiBranch` over a `get_entries` listing from `leaf` back to `stop`.
pub fn tree_refs(listing: &Value, stop: Option<&str>, cursor_was_stale: bool) -> Option<TreeRefs> {
    let entries = listing["entries"].as_array()?;
    let leaf = match &listing["leafId"] {
        Value::String(leaf) => Some(leaf.clone()),
        Value::Null => None,
        _ => return None,
    };
    let mut by_id: HashMap<&str, (Option<&str>, bool)> = HashMap::new();
    for entry in entries {
        let id = entry["id"].as_str()?;
        let parent = match &entry["parentId"] {
            Value::String(parent) => Some(parent.as_str()),
            Value::Null => None,
            _ => return None,
        };
        let user = entry["type"] == "message" && entry["message"]["role"] == "user";
        if by_id.insert(id, (parent, user)).is_some() {
            return None;
        }
    }
    let mut visited = std::collections::HashSet::new();
    let mut user_ids = Vec::new();
    let mut current = leaf.as_deref();
    while let Some(id) = current {
        if Some(id) == stop {
            break;
        }
        let Some((parent, user)) = by_id.get(id) else {
            break;
        };
        if !visited.insert(id) {
            return None;
        }
        if *user {
            user_ids.push(id.to_owned());
        }
        current = *parent;
    }
    let native_turn_ref = if cursor_was_stale {
        None
    } else if let Some(first) = user_ids.last() {
        Some(native_ref(first, "strong"))
    } else if visited.is_empty() {
        Some(Value::Null)
    } else {
        None
    };
    Some(TreeRefs {
        native_turn_ref,
        leaf_id: leaf,
    })
}

/// `piToolOutput`.
fn tool_output(result: &Value, tool_name: &str) -> Option<Value> {
    let content = match &result["content"] {
        Value::Array(blocks) => blocks.clone(),
        Value::String(text) => vec![json!({"type": "text", "text": text})],
        _ => Vec::new(),
    };
    let content_value = Value::Array(content.clone());
    let mut structured = result
        .get("structuredContent")
        .cloned()
        .unwrap_or(Value::Null);
    let details = &result["details"];
    let is_mcp = tool_name.starts_with("mcp__")
        && details["server"].is_string()
        && details["tool"].is_string()
        && structured["content"].is_array();
    if is_mcp {
        structured = structured
            .get("structuredContent")
            .cloned()
            .unwrap_or(Value::Null);
    }
    if structured.as_str() == Some(content_text(&content_value).as_str()) {
        structured = Value::Null;
    }
    if !is_mcp && structured.is_null() && content.iter().all(|block| block["type"] == "text") {
        let text = content_text(&content_value);
        return (!text.is_empty()).then(|| json!(text));
    }
    let mut output = json!({"content": content});
    if !structured.is_null() {
        output["structuredContent"] = structured;
    }
    Some(output)
}

/// `piExtensionDisplayName`.
fn extension_display_name(path: Option<&str>) -> String {
    let Some(path) = path else {
        return "Pi extension".into();
    };
    let normalized = path.replace('\\', "/");
    let segments: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();
    let file = segments.last().copied().unwrap_or_default();
    let file = match file.rfind('.') {
        Some(dot) if dot + 1 < file.len() => &file[..dot],
        _ => file,
    };
    let name = if file == "index" {
        segments
            .len()
            .checked_sub(2)
            .and_then(|at| segments.get(at))
            .copied()
            .unwrap_or(file)
    } else {
        file
    };
    if name.is_empty() {
        "Pi extension".into()
    } else {
        name.to_owned()
    }
}

/// `piApprovalRequestKind`.
fn approval_kind(title: &str) -> &'static str {
    let tool = title
        .strip_prefix("Allow ")
        .and_then(|rest| rest.strip_suffix('?'))
        .filter(|tool| !tool.is_empty() && !tool.contains(char::is_whitespace));
    if tool.is_some_and(|tool| FILE_CHANGE_TOOLS.contains(&tool)) {
        "file-change"
    } else {
        "command"
    }
}

/// `piQuestion`.
fn question(id: &str, method: &str, title: &str, event: &Value) -> Value {
    let options: Vec<Value> = if method == "select" {
        event["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|option| {
                let shown = if option.is_empty() {
                    "Empty value"
                } else {
                    option
                };
                json!({"label": shown, "description": shown, "value": option})
            })
            .collect()
    } else if method == "editor" {
        Vec::new()
    } else {
        vec![json!({"label": "Submit empty value",
            "description": "Send an empty string to the extension.", "value": ""})]
    };
    let detail = [
        record_str(event, "message"),
        record_str(event, "placeholder"),
    ]
    .into_iter()
    .flatten()
    .find(|text| !text.trim().is_empty());
    let question_title = if title.trim().is_empty() {
        "Question"
    } else {
        title
    };
    let mut question = json!({
        "id": id,
        "header": if detail.is_none() { "Question" } else { question_title },
        "question": detail.unwrap_or(question_title),
    });
    if method == "editor" {
        question["initialAnswer"] = json!(record_str(event, "prefill").unwrap_or_default());
    }
    question["options"] = Value::Array(options);
    question
}

/// `piUiResponse`: the fields of an `extension_ui_response`.
pub fn ui_response(
    pending: &PendingPrompt,
    decision: Option<&str>,
    answers: Option<&Map<String, Value>>,
) -> Value {
    if pending.method == "confirm" {
        return match decision {
            Some("accept" | "acceptForSession") => json!({"confirmed": true}),
            Some("decline") => json!({"confirmed": false}),
            _ => json!({"cancelled": true}),
        };
    }
    match answers
        .and_then(|answers| answers.get(&pending.native_request_id))
        .and_then(Value::as_str)
    {
        Some(answer) => json!({"value": answer}),
        None => json!({"cancelled": true}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_walk_finds_the_turns_user_entry() {
        let listing = json!({"entries": [
            {"id": "a", "parentId": "root", "type": "model_change"},
            {"id": "u", "parentId": "a", "type": "message", "message": {"role": "user"}},
            {"id": "r", "parentId": "u", "type": "message", "message": {"role": "assistant"}},
        ], "leafId": "r"});
        let refs = tree_refs(&listing, Some("root"), false).unwrap();
        assert_eq!(refs.native_turn_ref, Some(native_ref("u", "strong")));
        assert_eq!(refs.leaf_id.as_deref(), Some("r"));
    }

    #[test]
    fn extension_names_come_from_the_file_or_its_folder() {
        assert_eq!(extension_display_name(Some("/x/foo.ts")), "foo");
        assert_eq!(extension_display_name(Some("/x/bar/index.ts")), "bar");
        assert_eq!(extension_display_name(None), "Pi extension");
        assert_eq!(approval_kind("Allow edit?"), "file-change");
        assert_eq!(approval_kind("Allow bash?"), "command");
    }
}
