//! Pi agent events mapped to T3 domain events (`packages/provider-pi/src/server/adapter.ts`:
//! `emitStreamItem`, `emitToolItem`, `emitCompaction`, `emitProviderRetry`, `emitExtensionError`,
//! `finalizeTurn`). Pure state: the session's pump in `pi_pump.rs` does the I/O.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use super::failure::Failure;
use super::pi_dialogs::FILE_CHANGE_TOOLS;
use super::pi_subagents::OpenTasks;
use crate::orchestration::ids;
use crate::orchestration::sink::Event;
use crate::time::now_iso;

pub const DRIVER: &str = "pi";
/// `STREAM_FLUSH_MS`.
pub const STREAM_FLUSH_MS: u64 = 50;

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
    Failure {
        class: Some(class),
        message: Some(message),
        retryable,
        ..Failure::default()
    }
    .build()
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

pub struct PiTurn {
    pub ctx: PiContext,
    /// The adapter's running provider turn (`ActivePiTurn.providerTurn`).
    pub provider_turn: Value,
    next_item_ordinal: i64,
    message_ordinal: i64,
    items: HashMap<String, StreamItem>,
    item_order: Vec<String>,
    /// In call order.
    tool_args: Vec<(String, Value)>,
    tool_started: HashMap<String, String>,
    /// How much of each shell call's output was streamed.
    streamed_bytes: HashMap<String, usize>,
    pub(super) open_tasks: OpenTasks,
    pub interrupted: bool,
    pub native_aborted: bool,
    /// The turn ended: its run takes no more nodes, so a late notice stands alone.
    pub settled: bool,
    /// The last compaction was cancelled.
    pub compaction_cancelled: bool,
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
            tool_args: Vec::new(),
            tool_started: HashMap::new(),
            streamed_bytes: HashMap::new(),
            open_tasks: OpenTasks::default(),
            interrupted: false,
            native_aborted: false,
            settled: false,
            compaction_cancelled: false,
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

    pub fn was_interrupted(&self) -> bool {
        self.interrupted || self.native_aborted
    }

    pub fn compacting(&self) -> bool {
        self.compaction.is_some()
    }

    pub(super) fn event(&self, kind: &'static str, node_id: Option<&str>, payload: Value) -> Event {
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

    pub(super) fn base_item(
        &self,
        native_item_id: &str,
        started_at: &str,
        updated_at: &str,
    ) -> Value {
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

    pub(super) fn item_event(&self, item: Value) -> Event {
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

    /// When an item first showed; a new one consumes an ordinal.
    pub(super) fn item_started(&mut self, native_id: &str, now: &str) -> String {
        if let Some(started) = self.tool_started.get(native_id) {
            return started.clone();
        }
        self.take_ordinal();
        self.tool_started
            .insert(native_id.to_owned(), now.to_owned());
        now.to_owned()
    }

    /// The arguments of every call the turn started, for the ask-user extension's dialogs.
    pub fn tool_args(&self) -> impl Iterator<Item = &Value> {
        self.tool_args.iter().map(|(_, args)| args)
    }

    pub(super) fn ended_tool_status(&self, event: &Value) -> &'static str {
        match event["isError"] == true {
            false => "completed",
            true if self.interrupted => "interrupted",
            true => "failed",
        }
    }

    /// `emitCommandOutputDelta`: what a shell call printed since its last update, which resends
    /// the whole tail.
    pub fn live_output(&mut self, call_id: &str, result: &Value) -> Option<(String, String)> {
        let tail = content_text(&result["content"]);
        let total = result["details"]["truncation"]["totalBytes"]
            .as_f64()
            .map_or(tail.len(), |total| total as usize);
        let before = self
            .streamed_bytes
            .insert(call_id.to_owned(), total)
            .unwrap_or(0);
        let mut start = tail.len().saturating_sub(total.checked_sub(before)?);
        while !tail.is_char_boundary(start) {
            start += 1;
        }
        let chunk = &tail[start..];
        (total > before && !chunk.is_empty())
            .then(|| (ids::provider_turn_item(DRIVER, call_id), chunk.to_owned()))
    }

    /// `emitToolItem`.
    pub fn on_tool(&mut self, event: &Value, phase: &str) -> Vec<Event> {
        let Some(call_id) = record_str(event, "toolCallId").map(str::to_owned) else {
            return Vec::new();
        };
        let tool_name = record_str(event, "toolName").unwrap_or("tool").to_owned();
        if phase == "start" {
            let args = event["args"].clone();
            match self.tool_args.iter_mut().find(|(id, _)| *id == call_id) {
                Some((_, known)) => *known = args,
                None => self.tool_args.push((call_id.clone(), args)),
            }
        }
        let args = if event.get("args").is_some_and(|args| !args.is_null()) {
            event["args"].clone()
        } else {
            self.tool_args
                .iter()
                .find(|(id, _)| *id == call_id)
                .map_or(Value::Null, |(_, args)| args.clone())
        };
        let now = now_iso();
        // `isNodeStored`: a call's node stays as it is until the call ends.
        let node_stored = phase == "update" && self.tool_started.contains_key(&call_id);
        let started = self.item_started(&call_id, &now);
        let completed = phase == "end";
        let is_error = event["isError"] == true;
        let result = if completed {
            &event["result"]
        } else {
            &event["partialResult"]
        };
        let output_text = content_text(&result["content"]);
        let status = if completed {
            self.ended_tool_status(event)
        } else {
            "running"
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
        let mut events = if node_stored { Vec::new() } else { vec![node] };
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
        let viewed = (tool_name == "read")
            .then(|| record_str(&args, "path").or_else(|| record_str(&args, "file_path")))
            .flatten()
            // Pi strips an @ only at the start of the argument as given.
            .map(|path| path.strip_prefix('@').unwrap_or(path).trim())
            .and_then(|path| super::claude_tools::viewed_image("read", &json!({"path": path})));
        item["toolName"] = json!(tool_name);
        item["input"] = if args.is_null() { json!({}) } else { args };
        if let Some(output) = tool_output(result, &tool_name) {
            item["output"] = output;
        }
        if let Some(path) = viewed {
            item["viewedImagePath"] = json!(path);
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
        self.compaction_cancelled = event["aborted"] == true;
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
        let mut item = self.base_item(&native, &now, &now);
        item["status"] = json!("completed");
        item["completedAt"] = json!(now);
        item["title"] = json!(message);
        item["type"] = json!("system_notice");
        item["message"] = json!(message);
        if let Some(level) = level {
            item["level"] = json!(level);
        }
        if self.settled {
            item["nodeId"] = Value::Null;
            return vec![self.item_event(item)];
        }
        let node = self.item_node(&native, "system", "completed", &now, Some(&now));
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

    /// The first half of `finalizeTurn`: what the turn still shows as going on ends.
    pub fn close_open_work(&mut self) -> Vec<Event> {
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
        events
    }

    /// The second half: the provider turn ends with its tree refs and usage. Returns the terminal
    /// status and the events.
    pub fn finish(
        &mut self,
        tree: Option<&TreeRefs>,
        stats_usage: Option<Value>,
        native_thread_ref: &Value,
    ) -> (&'static str, Vec<Event>) {
        let interrupted = self.interrupted || self.native_aborted;
        let mut events = Vec::new();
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
    /// The leaf before is not on the way back from this one.
    pub is_rewound: bool,
    /// The prompts still on the branch after an extension went back (`retainedNativeTurnIds`).
    pub retained: Option<HashSet<String>>,
}

/// The prompts still on Pi's branch when it left `old_leaf` behind in the same tree. Only a whole
/// walk to the root proves them, and only a tree that still has the old leaf that Pi went back
/// instead of taking another session.
pub fn retained_turns(listing: &Value, old_leaf: &str) -> Option<HashSet<String>> {
    let listing = super::pi_history::Listing::of(listing)?;
    if !listing.has(old_leaf) {
        return None;
    }
    let walk = listing.walk(listing.leaf.as_deref(), None)?;
    walk.reached_stop
        .then(|| walk.user_ids.into_iter().collect())
}

/// `walkPiBranch` over a `get_entries` listing from `leaf` back to `stop`.
pub fn tree_refs(listing: &Value, stop: Option<&str>, cursor_was_stale: bool) -> Option<TreeRefs> {
    let listing = super::pi_history::Listing::of(listing)?;
    let walk = listing.walk(listing.leaf.as_deref(), stop)?;
    let native_turn_ref = if cursor_was_stale {
        None
    } else if let Some(first) = walk.user_ids.last() {
        Some(native_ref(first, "strong"))
    } else if walk.entry_count == 0 {
        Some(Value::Null)
    } else {
        None
    };
    Some(TreeRefs {
        native_turn_ref,
        leaf_id: listing.leaf,
        is_rewound: stop.is_some() && !walk.reached_stop,
        retained: None,
    })
}

/// `readToolOutputImage` of a block with inline data.
fn output_image(block: &Value) -> Option<(String, Option<&str>)> {
    if block["type"] != "image" {
        return None;
    }
    let source = &block["source"];
    let (mime, data) = match source.is_object() {
        true if source["type"] != "base64" => return None,
        true => (&source["media_type"], &source["data"]),
        false => (&block["mimeType"], &block["data"]),
    };
    let mime = mime.as_str()?.to_lowercase();
    super::attachments::is_supported_image(&mime).then(|| (mime, data.as_str()))
}

/// Pi's own `read` repeats the image and its note as structured output.
fn mirrors_image(structured: &Value, content: &[Value]) -> bool {
    let Some(fields) = structured.as_object() else {
        return false;
    };
    let note = content
        .iter()
        .find(|block| block["type"] == "text")
        .and_then(|block| block["text"].as_str())
        .unwrap_or_default();
    output_image(structured).is_some_and(|image| {
        fields
            .keys()
            .all(|key| matches!(key.as_str(), "type" | "data" | "mimeType" | "note"))
            && structured["note"] == note
            && content
                .iter()
                .any(|block| output_image(block).as_ref() == Some(&image))
    })
}

/// `isBoundedStructuredToolValue`.
fn is_bounded(value: &Value) -> bool {
    fn visit(value: &Value, depth: usize, nodes: &mut usize, bytes: &mut usize) -> bool {
        let spend = |bytes: &mut usize, spent: usize| match bytes.checked_sub(spent) {
            Some(left) => {
                *bytes = left;
                true
            }
            None => false,
        };
        if depth > 32 || *nodes == 0 {
            return false;
        }
        *nodes -= 1;
        match value {
            Value::Array(items) => {
                spend(bytes, 2 + items.len())
                    && items
                        .iter()
                        .all(|item| visit(item, depth + 1, nodes, bytes))
            }
            Value::Object(fields) => {
                spend(bytes, 2)
                    && fields.iter().all(|(key, field)| {
                        spend(bytes, json!(key).to_string().len() + 2)
                            && visit(field, depth + 1, nodes, bytes)
                    })
            }
            Value::String(text) if text.len() > *bytes => false,
            other => spend(bytes, other.to_string().len()),
        }
    }
    visit(value, 0, &mut 4096, &mut (64 * 1024))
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
    if structured.as_str() == Some(content_text(&content_value).as_str())
        || (tool_name == "read" && mirrors_image(&structured, &content))
    {
        structured = Value::Null;
    }
    if !is_bounded(&structured) {
        let mut content = content;
        content.push(json!({"type": "text", "text":
            "Structured output omitted because it exceeds the stored result limit."}));
        return Some(json!({"content": content}));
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
        assert!(!refs.is_rewound);
    }

    #[test]
    fn an_extension_that_goes_back_leaves_only_the_prompts_before() {
        let user = |id: &str, parent: Option<&str>| {
            json!({"id": id, "parentId": parent, "type": "message", "message": {"role": "user"}})
        };
        let mut listing = json!({"entries": [
            user("a", None), user("b", Some("a")), user("c", Some("a")),
        ], "leafId": "c"});
        assert!(tree_refs(&listing, Some("b"), false).unwrap().is_rewound);
        let kept = retained_turns(&listing, "b").unwrap();
        assert_eq!(kept, HashSet::from(["a".to_owned(), "c".to_owned()]));
        assert_eq!(retained_turns(&listing, "of another session"), None);
        listing["entries"][0]["parentId"] = json!("lost");
        assert_eq!(retained_turns(&listing, "b"), None);
    }

    #[test]
    fn extension_names_come_from_the_file_or_its_folder() {
        assert_eq!(extension_display_name(Some("/x/foo.ts")), "foo");
        assert_eq!(extension_display_name(Some("/x/bar/index.ts")), "bar");
        assert_eq!(extension_display_name(None), "Pi extension");
    }
}
