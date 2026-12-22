//! Cursor Agent SDK interaction updates mapped to T3 domain events
//! (`packages/provider-cursor/src/server/adapter.ts`: `handleInteractionUpdate`,
//! `emitAssistant`, `emitReasoning`, `emitToolArtifacts`, `emitPlanArtifacts`,
//! `emitTodoArtifacts`, `finalizeTurn`). Pure state: the session driver in `cursor.rs` does the
//! I/O.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use crate::orchestration::ids;
use crate::orchestration::sink::Event;
use crate::time::now_iso;

pub const DRIVER: &str = "cursor";
/// Cursor results can omit output; retain more streamed fallback than the persisted tail.
const MAX_STREAMED_OUTPUT_CHARS: usize = 256 * 1024;
/// After a turn ends, a retryable stream error can make Cursor's SDK resume from an older
/// checkpoint inside the same run; when those resumes save nothing, it ends with either error
/// even though the answer was already delivered.
const POST_TURN_RETRY_ERRORS: [&str; 2] = [
    "Agent turn stopped after repeated resume attempts made no progress",
    "Connection failed repeatedly",
];

pub fn native_ref(native_id: &str, strength: &str) -> Value {
    json!({"driver": DRIVER, "nativeId": native_id, "strength": strength})
}

/// `makeProviderFailure` with a message and class.
pub fn failure(message: &str, class: &str, code: Option<String>) -> Value {
    let message = if message.is_empty() {
        "Provider turn failed."
    } else {
        message
    };
    let message: String = message.chars().take(4_096).collect();
    json!({"class": class, "message": message,
        "code": code.map(|code| code.chars().take(128).collect::<String>()).filter(|code| !code.is_empty()),
        "retryable": null})
}

fn trimmed(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// `formatReadToolLabel`.
pub(crate) fn read_tool_label(path: &str) -> String {
    let path = path.trim();
    if path.is_empty() {
        "Read file".to_owned()
    } else {
        format!("Read {path}")
    }
}

fn first_input_string(record: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| trimmed(&record[*key]))
}

/// `formatSearchToolLabel({ input, pattern })`.
pub(crate) fn search_tool_label(input: &Value, pattern: Option<&str>) -> Option<String> {
    let mut data = json!({"input": input});
    if let Some(pattern) = pattern {
        data["pattern"] = json!(pattern);
    }
    let record = if input.as_object().is_some_and(|input| !input.is_empty()) {
        input
    } else {
        &data
    };
    let query = first_input_string(
        record,
        &["pattern", "query", "searchTerm", "regex", "grep", "needle"],
    );
    let glob = first_input_string(
        record,
        &[
            "glob",
            "globPattern",
            "glob_pattern",
            "include",
            "filePattern",
            "file_pattern",
        ],
    );
    let target = first_input_string(
        record,
        &[
            "path",
            "target_directory",
            "targetDirectory",
            "directory",
            "cwd",
            "root",
        ],
    )
    .and_then(|path| {
        path.split(['/', '\\'])
            .rfind(|part| !part.is_empty() && *part != ".")
            .map(str::to_owned)
    });
    match (query, glob, target) {
        (Some(query), _, Some(target)) => Some(format!("Searched {query} in {target}")),
        (None, Some(glob), Some(target)) => Some(format!("Searched files {glob} in {target}")),
        (_, Some(glob), None) => Some(format!("Searched files {glob}")),
        (Some(query), None, None) => Some(format!("Searched {query}")),
        (None, None, Some(target)) => Some(format!("Searched in {target}")),
        (None, None, None) => None,
    }
}

/// `stableJson`: `JSON.stringify(value, null, 2)`.
pub(crate) fn stable_json(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

pub(super) fn tool_type(tool_call: &Value) -> &str {
    tool_call["type"].as_str().unwrap_or_default()
}

pub(super) fn result_status(tool_call: &Value) -> Option<&str> {
    tool_call["result"]["status"].as_str()
}

/// `cursorToolFailed`.
pub(super) fn tool_failed(tool_call: &Value) -> bool {
    match result_status(tool_call) {
        Some("error") => true,
        // The SDK reports a shell command that exits non-zero as a success.
        Some("success") if tool_type(tool_call) == "shell" => {
            tool_call["result"]["value"]["exitCode"].as_f64() != Some(0.0)
        }
        Some("success") if tool_type(tool_call) == "mcp" => {
            tool_call["result"]["value"]["isError"] == true
        }
        _ => false,
    }
}

/// `cursorToolOutput`.
fn tool_output(tool_call: &Value) -> Option<Value> {
    let result = tool_call.get("result").filter(|result| !result.is_null())?;
    if tool_type(tool_call) == "mcp" && result["status"] == "success" {
        let mut value = result["value"].clone();
        let content: Vec<Value> = result["value"]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|part| {
                let mut parts = Vec::new();
                if let Some(text) = part.get("text").filter(|text| !text.is_null()) {
                    parts.push(json!({"type": "text", "text": text["text"]}));
                }
                if let Some(image) = part.get("image").filter(|image| !image.is_null()) {
                    parts.push(
                        json!({"type": "image", "mimeType": image["mimeType"], "data": image["data"]}),
                    );
                }
                parts
            })
            .collect();
        value["content"] = Value::Array(content);
        return Some(value);
    }
    let output = if result["status"] == "success" {
        result.get("value")
    } else {
        result.get("error")
    };
    output.cloned()
}

/// `cursorToolOutputText`.
fn tool_output_text(tool_call: &Value) -> String {
    let success = result_status(tool_call) == Some("success");
    if tool_type(tool_call) == "shell" && success {
        let value = &tool_call["result"]["value"];
        return [value["stdout"].as_str(), value["stderr"].as_str()]
            .into_iter()
            .flatten()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
    }
    if tool_type(tool_call) == "mcp" && success {
        return tool_call["result"]["value"]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|part| part["text"]["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
    }
    match tool_output(tool_call) {
        None => String::new(),
        Some(Value::String(text)) => text,
        Some(output) => stable_json(&output),
    }
}

/// `cursorToolName`.
fn tool_name(tool_call: &Value) -> String {
    if tool_type(tool_call) != "mcp" {
        return tool_type(tool_call).to_owned();
    }
    let provider = tool_call["args"]["providerIdentifier"]
        .as_str()
        .unwrap_or("mcp");
    let tool = tool_call["args"]["toolName"].as_str().unwrap_or("unknown");
    format!("mcp__{provider}__{tool}")
}

/// `cursorToolFileName`.
fn tool_file_name(tool_call: &Value) -> String {
    match tool_type(tool_call) {
        "write" | "delete" | "read" | "edit" | "ls" => tool_call["args"]["path"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        "generateImage" => tool_call["args"]["filePath"]
            .as_str()
            .unwrap_or("generated-image")
            .to_owned(),
        _ => tool_name(tool_call),
    }
}

/// `cursorToolSearchPattern`.
fn tool_search_pattern(tool_call: &Value) -> Option<String> {
    let args = &tool_call["args"];
    match tool_type(tool_call) {
        "glob" => args["globPattern"].as_str().map(str::to_owned),
        "grep" => args["pattern"].as_str().map(str::to_owned),
        "semSearch" => args["query"].as_str().map(str::to_owned),
        "ls" => args["path"].as_str().map(str::to_owned),
        "readLints" => Some(
            args["paths"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", "),
        ),
        _ => None,
    }
}

fn join_path(base: &str, name: &str) -> String {
    let joined = if base.is_empty() {
        name.to_owned()
    } else {
        format!("{}/{}", base.trim_end_matches('/'), name)
    };
    normalize_path(&joined)
}

/// Node's `path.join` normalization for POSIX paths.
fn normalize_path(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|last| *last != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            part => parts.push(part),
        }
    }
    let joined = parts.join("/");
    match (absolute, joined.is_empty()) {
        (true, _) => format!("/{joined}"),
        (false, true) => ".".to_owned(),
        (false, false) => joined,
    }
}

fn ls_results(node: &Value, out: &mut Vec<Value>) {
    let base = node["absPath"].as_str().unwrap_or_default();
    for file in node["childrenFiles"].as_array().into_iter().flatten() {
        if let Some(name) = file["name"].as_str() {
            out.push(json!({"fileName": join_path(base, name)}));
        }
    }
    for child in node["childrenDirs"].as_array().into_iter().flatten() {
        ls_results(child, out);
    }
}

/// `cursorToolSearchResults`.
fn tool_search_results(tool_call: &Value) -> Vec<Value> {
    if result_status(tool_call) != Some("success") {
        return Vec::new();
    }
    let value = &tool_call["result"]["value"];
    match tool_type(tool_call) {
        "glob" => value["files"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|file| json!({"fileName": file}))
            .collect(),
        "grep" => value["workspaceResults"]
            .as_object()
            .into_iter()
            .flat_map(|results| results.values())
            .flat_map(|result| match result["type"].as_str() {
                Some("files") => result["output"]["files"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|file| json!({"fileName": file}))
                    .collect::<Vec<_>>(),
                Some("count") => result["output"]["counts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|entry| {
                        let count = entry["count"].as_f64().unwrap_or_default();
                        let noun = if count == 1.0 { "match" } else { "matches" };
                        json!({"fileName": entry["file"],
                            "preview": format!("{} {noun}", number(&entry["count"]))})
                    })
                    .collect(),
                _ => result["output"]["matches"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|entry| {
                        let mut found = json!({"fileName": entry["file"]});
                        if let Some(line) = entry.get("lineNumber").filter(|line| !line.is_null()) {
                            found["line"] = line.clone();
                        }
                        if let Some(line) = entry.get("line") {
                            found["preview"] = line.clone();
                        }
                        found
                    })
                    .collect(),
            })
            .collect(),
        "ls" => {
            let mut out = Vec::new();
            ls_results(&value["directoryTreeRoot"], &mut out);
            out
        }
        "readLints" => value["fileDiagnostics"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|file| {
                file["diagnostics"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|diagnostic| {
                        let start = &diagnostic["range"]["start"];
                        let mut found = json!({"fileName": file["path"]});
                        let line = start["line"].as_i64().filter(|line| *line >= 0);
                        if let Some(line) = line {
                            found["line"] = json!(line + 1);
                            if let Some(character) =
                                start["character"].as_i64().filter(|value| *value >= 0)
                            {
                                found["column"] = json!(character + 1);
                            }
                        }
                        if let Some(message) = diagnostic.get("message") {
                            found["preview"] = message.clone();
                        }
                        found
                    })
                    .collect::<Vec<_>>()
            })
            .collect(),
        "semSearch" => {
            let mut found = json!({"fileName": "semantic-search"});
            if let Some(results) = value.get("results") {
                found["preview"] = results.clone();
            }
            vec![found]
        }
        _ => Vec::new(),
    }
}

/// A JSON number as JavaScript prints it.
pub fn number(value: &Value) -> String {
    match value.as_f64() {
        Some(number) if number.fract() == 0.0 && number.abs() < 1e15 => (number as i64).to_string(),
        Some(number) => number.to_string(),
        None => value.to_string(),
    }
}

/// `cursorTodoSteps`.
fn todo_steps(tool_call: &Value) -> Vec<Value> {
    let todos = if result_status(tool_call) == Some("success") {
        &tool_call["result"]["value"]["todos"]
    } else {
        &tool_call["args"]["todos"]
    };
    todos
        .as_array()
        .into_iter()
        .flatten()
        .filter(|todo| {
            todo["status"] != "cancelled"
                && todo["content"]
                    .as_str()
                    .is_some_and(|content| !content.trim().is_empty())
        })
        .enumerate()
        .map(|(index, todo)| {
            let status = match todo["status"].as_str() {
                Some("inProgress") => "running",
                Some("completed") => "completed",
                _ => "pending",
            };
            json!({"id": format!("todo-{}", index + 1), "text": todo["content"], "status": status})
        })
        .collect()
}

/// `CursorTransportFailure`: an assistant message that is only a transport error dump.
#[derive(Default, Clone)]
pub struct TransportFailure {
    disqualified: bool,
    failure: Option<String>,
    line: String,
}

const TRANSPORT_SERVER_ERROR: &str =
    "Something went wrong communicating with the server. Please try again.";

fn is_transport_error(text: &str) -> bool {
    let Some(rest) = text.strip_prefix("Error: ") else {
        return false;
    };
    if let Some(detail) = rest.strip_prefix("RetriableError: ") {
        return !detail.is_empty() && !detail.starts_with("[internal]");
    }
    if let Some(detail) = rest.strip_prefix("ConnectError: [") {
        return ["unavailable]", "aborted]", "deadline_exceeded]"]
            .iter()
            .any(|kind| detail.starts_with(kind));
    }
    false
}

fn consume_line(disqualified: &mut bool, failure: &mut Option<String>, line: &str) {
    if *disqualified {
        return;
    }
    let text = line.trim_end();
    if is_transport_error(text) || text == TRANSPORT_SERVER_ERROR {
        *failure = Some(text.to_owned());
    } else if !text.trim().is_empty()
        && !(failure.is_some() && {
            let lead = text.trim_start();
            text.len() != lead.len()
                && lead.starts_with("at")
                && lead[2..].starts_with(char::is_whitespace)
        })
    {
        *disqualified = true;
        *failure = None;
    }
}

impl TransportFailure {
    pub fn push(&mut self, text: &str) {
        for (index, part) in text.split('\n').enumerate() {
            if self.disqualified {
                return;
            }
            if index > 0 {
                let line = std::mem::take(&mut self.line);
                consume_line(&mut self.disqualified, &mut self.failure, &line);
            }
            if self.line.encode_utf16().count() + part.encode_utf16().count() > 4096 {
                self.disqualified = true;
                self.failure = None;
                self.line.clear();
                return;
            }
            self.line.push_str(part);
        }
    }

    pub fn failure(&self) -> Option<String> {
        let (mut disqualified, mut failure) = (self.disqualified, self.failure.clone());
        consume_line(&mut disqualified, &mut failure, &self.line);
        failure
    }
}

pub struct CursorContext {
    pub thread_id: String,
    pub run_id: String,
    pub root_node_id: String,
    pub provider_thread_id: String,
    pub instance_id: String,
    pub provider_session_id: String,
    pub app_thread: Value,
    pub model_selection: Value,
}

/// `CursorProjectionTarget`: the thread a row belongs to, the turn's own or a subagent's.
pub(super) struct Target {
    pub thread_id: String,
    pub run_id: Value,
    pub root_node_id: String,
    pub provider_thread_id: Value,
    pub provider_turn_id: Value,
}

pub(super) struct Segment {
    pub native_item_id: String,
    pub started_at: String,
    pub ordinal: i64,
    pub text: String,
}

#[derive(Default)]
pub(super) struct TextStream {
    pub current: Option<Segment>,
    pub next_segment: u32,
}

pub(super) struct ActiveTool {
    pub call_id: String,
    pub tool_call: Value,
    pub ordinal: i64,
    pub started_at: String,
    pub streamed_output: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Assistant,
    Reasoning,
}

impl Kind {
    pub fn prefix(self) -> &'static str {
        match self {
            Self::Assistant => "assistant",
            Self::Reasoning => "reasoning",
        }
    }
}

/// `ActiveCursorTurn`.
pub struct CursorTurn {
    pub ctx: CursorContext,
    pub native_run_id: String,
    pub agent_id: String,
    pub provider_turn: Value,
    provider_turn_ordinal: i64,
    pub started_at: String,
    item_ordinals: HashMap<String, i64>,
    tools: Vec<ActiveTool>,
    pub(super) subagents: Vec<super::cursor_subagents::Subagent>,
    assistant: TextStream,
    reasoning: TextStream,
    pub assistant_reply: TransportFailure,
    plan_ids: HashMap<String, String>,
    /// The user text this run sent, before runtime instructions; absent for compaction and resume.
    pub prompt: Option<String>,
    pub message: Value,
    pub runtime_instructions: Option<String>,
    pub compacted: bool,
    pub interrupted: bool,
    pub finalized: bool,
    /// The agent's latest turn ended and no new work has started since.
    pub turn_ended: bool,
    /// Set by a successful `summary-completed`: the session forgets what it told the agent.
    pub summary_completed: bool,
    usage: Option<Map<String, Value>>,
    pub thread: Value,
    /// Nodes and todo plans as last written (`isNodeStored`, the stored plan for durations).
    stored_nodes: HashMap<String, Value>,
    stored_plans: HashMap<String, Value>,
}

impl Target {
    pub fn node(
        &self,
        node_id: &str,
        kind: &str,
        native: &Value,
        status: &str,
        started_at: &str,
        completed_at: Option<&str>,
    ) -> Value {
        json!({
            "id": node_id,
            "threadId": self.thread_id,
            "runId": self.run_id,
            "parentNodeId": self.root_node_id,
            "rootNodeId": self.root_node_id,
            "kind": kind,
            "status": status,
            "countsForRun": false,
            "providerThreadId": self.provider_thread_id,
            "providerTurnId": self.provider_turn_id,
            "nativeItemRef": native,
            "runtimeRequestId": null,
            "checkpointScopeId": null,
            "startedAt": started_at,
            "completedAt": completed_at,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn item(
        &self,
        turn_item_id: &str,
        node_id: &str,
        native: &Value,
        ordinal: i64,
        status: &str,
        started_at: &str,
        completed_at: Option<&str>,
        now: &str,
    ) -> Map<String, Value> {
        let mut item = Map::new();
        item.insert("id".into(), json!(turn_item_id));
        item.insert("threadId".into(), json!(self.thread_id));
        item.insert("runId".into(), self.run_id.clone());
        item.insert("nodeId".into(), json!(node_id));
        item.insert("providerThreadId".into(), self.provider_thread_id.clone());
        item.insert("providerTurnId".into(), self.provider_turn_id.clone());
        item.insert("nativeItemRef".into(), native.clone());
        item.insert("parentItemId".into(), Value::Null);
        item.insert("ordinal".into(), json!(ordinal));
        item.insert("status".into(), json!(status));
        item.insert("title".into(), Value::Null);
        item.insert("startedAt".into(), json!(started_at));
        item.insert("completedAt".into(), json!(completed_at));
        item.insert("updatedAt".into(), json!(now));
        item
    }
}

impl CursorTurn {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        ctx: CursorContext,
        native_run_id: String,
        agent_id: String,
        attempt_id: &str,
        provider_turn_ordinal: i64,
        thread: Value,
        prompt: Option<String>,
        message: Value,
        runtime_instructions: Option<String>,
        compacted: bool,
    ) -> Self {
        let started_at = now_iso();
        let provider_turn = json!({
            "id": ids::provider_turn(DRIVER, &native_run_id),
            "providerThreadId": ctx.provider_thread_id,
            "nodeId": ctx.root_node_id,
            "runAttemptId": attempt_id,
            "nativeTurnRef": native_ref(&native_run_id, "strong"),
            "ordinal": provider_turn_ordinal,
            "status": "running",
            "startedAt": started_at,
            "completedAt": null,
        });
        Self {
            ctx,
            native_run_id,
            agent_id,
            provider_turn,
            provider_turn_ordinal,
            started_at,
            item_ordinals: HashMap::new(),
            tools: Vec::new(),
            subagents: Vec::new(),
            assistant: TextStream::default(),
            reasoning: TextStream::default(),
            assistant_reply: TransportFailure::default(),
            plan_ids: HashMap::new(),
            prompt,
            message,
            runtime_instructions,
            compacted,
            interrupted: false,
            finalized: false,
            turn_ended: false,
            summary_completed: false,
            usage: None,
            thread,
            stored_nodes: HashMap::new(),
            stored_plans: HashMap::new(),
        }
    }

    /// What the ingestor commits of the adapter's events: a node identical to the stored one is
    /// dropped (adapters resend unchanged nodes with each delta), and a todo plan's steps gain
    /// their durations against the stored plan.
    fn stored(&mut self, events: Vec<Event>) -> Vec<Event> {
        events
            .into_iter()
            .filter_map(|mut event| {
                match event.kind {
                    "node.updated" => {
                        let id = str_id(&event.payload);
                        if self.stored_nodes.get(&id) == Some(&event.payload) {
                            return None;
                        }
                        self.stored_nodes.insert(id, event.payload.clone());
                    }
                    "plan.updated" if event.payload["kind"] == "todo_list" => {
                        let id = str_id(&event.payload);
                        let payload = super::acp_adapter::with_plan_step_durations(
                            &event.payload,
                            self.stored_plans.get(&id),
                            &now_iso(),
                        );
                        self.stored_plans.insert(id, payload.clone());
                        event.payload = payload;
                    }
                    _ => {}
                }
                Some(event)
            })
            .collect()
    }

    pub fn provider_turn_id(&self) -> &str {
        self.provider_turn["id"].as_str().unwrap_or_default()
    }

    pub(super) fn event(&self, kind: &'static str, node_id: &str, payload: Value) -> Event {
        self.thread_scoped(&self.ctx.thread_id, kind, node_id, payload)
    }

    /// An event of this run on another thread: a subagent's.
    pub(super) fn thread_scoped(
        &self,
        thread_id: &str,
        kind: &'static str,
        node_id: &str,
        payload: Value,
    ) -> Event {
        Event::new(thread_id, kind, &now_iso(), payload)
            .run(Some(&self.ctx.run_id))
            .node(Some(node_id))
            .driver(Some(DRIVER))
            .instance(Some(&self.ctx.instance_id))
    }

    /// `resolveItemOrdinal`.
    pub(super) fn ordinal(&mut self, native_item_id: &str) -> i64 {
        if let Some(existing) = self.item_ordinals.get(native_item_id) {
            return *existing;
        }
        let ordinal = self.provider_turn_ordinal * 100 + self.item_ordinals.len() as i64 + 1;
        self.item_ordinals
            .insert(native_item_id.to_owned(), ordinal);
        ordinal
    }

    /// The provider turn in its running form (`providerTurnPayload` while running).
    pub fn running_turn_event(&self) -> Event {
        self.event(
            "provider-turn.updated",
            &self.ctx.root_node_id.clone(),
            self.provider_turn.clone(),
        )
    }

    /// `emitProviderThread` with the turn's provider thread.
    pub fn thread_event(&mut self, patch: Value, pending_background_tasks: Value) -> Event {
        if let (Value::Object(thread), Value::Object(patch)) = (&mut self.thread, patch) {
            thread.extend(patch);
            thread.insert("updatedAt".into(), json!(now_iso()));
            thread.entry("goal").or_insert(Value::Null);
            thread.insert("pendingBackgroundTasks".into(), pending_background_tasks);
        }
        self.event(
            "provider-thread.updated",
            &self.ctx.root_node_id.clone(),
            self.thread.clone(),
        )
    }

    pub(super) fn parent_target(&self) -> Target {
        Target {
            thread_id: self.ctx.thread_id.clone(),
            run_id: json!(self.ctx.run_id),
            root_node_id: self.ctx.root_node_id.clone(),
            provider_thread_id: json!(self.ctx.provider_thread_id),
            provider_turn_id: json!(self.provider_turn_id()),
        }
    }

    /// `emitNotice`: a warning row in the turn.
    pub fn notice(&mut self, text: &str) -> Vec<Event> {
        let native_item_id = format!("notice:{}:{}", self.native_run_id, self.item_ordinals.len());
        let now = now_iso();
        let ordinal = self.ordinal(&native_item_id);
        let mut item = self.parent_target().item(
            &ids::provider_turn_item(DRIVER, &native_item_id),
            &self.ctx.root_node_id,
            &native_ref(&native_item_id, "weak"),
            ordinal,
            "completed",
            &now,
            Some(&now),
            &now,
        );
        item.insert("type".into(), json!("system_notice"));
        item.insert("level".into(), json!("warning"));
        item.insert("message".into(), json!(text));
        vec![self.event(
            "turn-item.updated",
            &self.ctx.root_node_id.clone(),
            Value::Object(item),
        )]
    }

    /// `emitAssistant` / `emitReasoning` for the stream's open segment.
    fn emit_text(&self, kind: Kind, completed: bool) -> Vec<Event> {
        let stream = match kind {
            Kind::Assistant => &self.assistant,
            Kind::Reasoning => &self.reasoning,
        };
        match &stream.current {
            Some(segment) => self.text_events(&self.parent_target(), kind, segment, completed),
            None => Vec::new(),
        }
    }

    pub(super) fn text_events(
        &self,
        target: &Target,
        kind: Kind,
        segment: &Segment,
        completed: bool,
    ) -> Vec<Event> {
        if segment.text.is_empty() {
            return Vec::new();
        }
        let now = now_iso();
        let node_id = ids::provider_node(DRIVER, &segment.native_item_id);
        let item_id = ids::provider_turn_item(DRIVER, &segment.native_item_id);
        let native = native_ref(&segment.native_item_id, "weak");
        let status = if completed { "completed" } else { "running" };
        let completed_at = completed.then_some(now.as_str());
        let node = target.node(
            &node_id,
            if kind == Kind::Assistant {
                "assistant_message"
            } else {
                "reasoning"
            },
            &native,
            status,
            &segment.started_at,
            completed_at,
        );
        let mut item = target.item(
            &item_id,
            &node_id,
            &native,
            segment.ordinal,
            status,
            &segment.started_at,
            completed_at,
            &now,
        );
        let mut events =
            vec![self.thread_scoped(&target.thread_id, "node.updated", &node_id, node)];
        match kind {
            Kind::Assistant => {
                let message_id = ids::provider_message(DRIVER, &segment.native_item_id);
                events.push(self.thread_scoped(
                    &target.thread_id,
                    "message.updated",
                    &node_id,
                    json!({
                        "createdBy": "agent",
                        "creationSource": "provider",
                        "id": message_id,
                        "threadId": target.thread_id,
                        "runId": target.run_id,
                        "nodeId": node_id,
                        "role": "assistant",
                        "text": segment.text,
                        "attachments": [],
                        "streaming": !completed,
                        "createdAt": segment.started_at,
                        "updatedAt": now,
                    }),
                ));
                item.insert("type".into(), json!("assistant_message"));
                item.insert("messageId".into(), json!(message_id));
            }
            Kind::Reasoning => {
                item.insert("type".into(), json!("reasoning"));
            }
        }
        item.insert("text".into(), json!(segment.text));
        item.insert("streaming".into(), json!(!completed));
        events.push(self.thread_scoped(
            &target.thread_id,
            "turn-item.updated",
            &node_id,
            Value::Object(item),
        ));
        events
    }

    /// `appendTextSegment`.
    fn append(&mut self, kind: Kind, text: &str) {
        let needs_segment = match kind {
            Kind::Assistant => self.assistant.current.is_none(),
            Kind::Reasoning => self.reasoning.current.is_none(),
        };
        if needs_segment {
            let prefix = kind.prefix();
            let stream = match kind {
                Kind::Assistant => &mut self.assistant,
                Kind::Reasoning => &mut self.reasoning,
            };
            stream.next_segment += 1;
            let native_item_id = format!("{prefix}:{}:{}", self.native_run_id, stream.next_segment);
            let ordinal = self.ordinal(&native_item_id);
            let stream = match kind {
                Kind::Assistant => &mut self.assistant,
                Kind::Reasoning => &mut self.reasoning,
            };
            stream.current = Some(Segment {
                native_item_id,
                started_at: now_iso(),
                ordinal,
                text: String::new(),
            });
        }
        let stream = match kind {
            Kind::Assistant => &mut self.assistant,
            Kind::Reasoning => &mut self.reasoning,
        };
        if let Some(segment) = stream.current.as_mut() {
            segment.text.push_str(text);
        }
    }

    fn complete(&mut self, kind: Kind) -> Vec<Event> {
        let events = self.emit_text(kind, true);
        match kind {
            Kind::Assistant => self.assistant.current = None,
            Kind::Reasoning => self.reasoning.current = None,
        }
        events
    }

    /// Whether an assistant segment was ever started (`assistant.nextSegment === 0`).
    pub fn has_assistant_text(&self) -> bool {
        self.assistant.next_segment > 0
    }

    /// The run's final result used as the answer when no text streamed.
    pub fn append_result_text(&mut self, text: &str) {
        self.assistant_reply.push(text);
        self.append(Kind::Assistant, text);
    }

    /// `emitToolArtifacts`.
    pub(super) fn tool_events(
        &self,
        target: &Target,
        active: &ActiveTool,
        completed: bool,
        unfinished: Option<&str>,
    ) -> Vec<Event> {
        let tool_call = &active.tool_call;
        let now = now_iso();
        let failed = completed && tool_failed(tool_call);
        let status = if !completed {
            "running"
        } else {
            unfinished.unwrap_or(if failed { "failed" } else { "completed" })
        };
        let node_id = ids::provider_node(DRIVER, &active.call_id);
        let item_id = ids::provider_turn_item(DRIVER, &active.call_id);
        let native = native_ref(&active.call_id, "strong");
        let completed_at = completed.then_some(now.as_str());
        let node = target.node(
            &node_id,
            "tool_call",
            &native,
            status,
            &active.started_at,
            completed_at,
        );
        let mut item = target.item(
            &item_id,
            &node_id,
            &native,
            active.ordinal,
            status,
            &active.started_at,
            completed_at,
            &now,
        );
        let mut output_text = tool_output_text(tool_call);
        if output_text.is_empty() {
            output_text = streamed_tail(&active.streamed_output);
        }
        let success = result_status(tool_call) == Some("success");
        let error = result_status(tool_call) == Some("error");
        let args = &tool_call["args"];
        match tool_type(tool_call) {
            "shell" => {
                item.insert("type".into(), json!("command_execution"));
                item.insert("input".into(), args["command"].clone());
                if !output_text.is_empty() {
                    item.insert("output".into(), json!(output_text));
                }
                if success {
                    item.insert(
                        "exitCode".into(),
                        tool_call["result"]["value"]["exitCode"].clone(),
                    );
                }
            }
            kind @ ("write" | "delete" | "edit" | "generateImage") => {
                item.insert("type".into(), json!("file_change"));
                item.insert("fileName".into(), json!(tool_file_name(tool_call)));
                let value = &tool_call["result"]["value"];
                if kind == "edit" && success {
                    if let Some(added) = value.get("linesAdded").filter(|v| !v.is_null()) {
                        item.insert("additions".into(), added.clone());
                    }
                    if let Some(removed) = value.get("linesRemoved").filter(|v| !v.is_null()) {
                        item.insert("deletions".into(), removed.clone());
                    }
                }
                if kind == "edit"
                    && success
                    && value.get("diffString").is_some_and(|v| !v.is_null())
                {
                    item.insert("diffStr".into(), value["diffString"].clone());
                } else if error && !output_text.trim().is_empty() {
                    item.insert("diffStr".into(), json!(output_text));
                }
                if kind == "write" {
                    item.insert("newStr".into(), args["fileText"].clone());
                }
            }
            "read" => {
                item.insert(
                    "title".into(),
                    json!(read_tool_label(args["path"].as_str().unwrap_or_default())),
                );
                item.insert("type".into(), json!("dynamic_tool"));
                item.insert("toolName".into(), json!("Read"));
                item.insert("input".into(), args.clone());
                if let Some(output) = tool_output(tool_call) {
                    item.insert("output".into(), output);
                }
            }
            kind @ ("glob" | "grep" | "ls" | "readLints" | "semSearch") => {
                let pattern = tool_search_pattern(tool_call);
                let search_path = match kind {
                    "grep" => args["path"].as_str().map(str::to_owned),
                    "glob" => args["targetDirectory"].as_str().map(str::to_owned),
                    "semSearch" => args["targetDirectories"].as_array().map(|dirs| {
                        dirs.iter()
                            .map(|dir| dir.as_str().map_or_else(|| dir.to_string(), str::to_owned))
                            .collect::<Vec<_>>()
                            .join(", ")
                    }),
                    _ => pattern.clone(),
                };
                let results = if error && !output_text.trim().is_empty() {
                    let file = search_path
                        .as_deref()
                        .map(str::trim)
                        .filter(|path| !path.is_empty())
                        .unwrap_or(".");
                    vec![json!({"fileName": file, "preview": output_text})]
                } else {
                    tool_search_results(tool_call)
                };
                item.insert(
                    "title".into(),
                    json!(search_tool_label(args, pattern.as_deref())),
                );
                item.insert("type".into(), json!("file_search"));
                if let Some(pattern) = pattern {
                    item.insert("pattern".into(), json!(pattern));
                }
                if !results.is_empty() {
                    item.insert("results".into(), Value::Array(results));
                }
            }
            kind => {
                item.insert("type".into(), json!("dynamic_tool"));
                if kind == "mcp" {
                    let presentation = mcp_presentation(
                        args["providerIdentifier"].as_str(),
                        args["toolName"].as_str(),
                        &Value::Null,
                    );
                    if let Value::Object(presentation) = presentation {
                        item.extend(presentation);
                    }
                }
                item.insert("toolName".into(), json!(tool_name(tool_call)));
                item.insert(
                    "input".into(),
                    if kind == "mcp" {
                        args.get("args")
                            .filter(|v| !v.is_null())
                            .cloned()
                            .unwrap_or_else(|| json!({}))
                    } else {
                        args.clone()
                    },
                );
                if let Some(output) = tool_output(tool_call) {
                    item.insert("output".into(), output);
                }
            }
        }
        vec![
            self.thread_scoped(&target.thread_id, "node.updated", &node_id, node),
            self.thread_scoped(
                &target.thread_id,
                "turn-item.updated",
                &node_id,
                Value::Object(item),
            ),
        ]
    }

    fn own_tool_events(
        &self,
        index: usize,
        completed: bool,
        unfinished: Option<&str>,
    ) -> Vec<Event> {
        self.tool_events(
            &self.parent_target(),
            &self.tools[index],
            completed,
            unfinished,
        )
    }

    /// `ensureToolStarted`.
    fn ensure_tool(&mut self, call_id: &str, tool_call: &Value) -> (usize, Vec<Event>) {
        if let Some(index) = self.tools.iter().position(|tool| tool.call_id == call_id) {
            self.tools[index].tool_call = tool_call.clone();
            return (index, Vec::new());
        }
        let ordinal = self.ordinal(call_id);
        self.tools.push(ActiveTool {
            call_id: call_id.to_owned(),
            tool_call: tool_call.clone(),
            ordinal,
            started_at: now_iso(),
            streamed_output: String::new(),
        });
        let index = self.tools.len() - 1;
        (index, self.own_tool_events(index, false, None))
    }

    fn plan_id(&mut self, native_item_id: &str) -> String {
        self.plan_ids
            .entry(native_item_id.to_owned())
            .or_insert_with(|| ids::plan(&self.ctx.thread_id, DRIVER, &self.ctx.run_id))
            .clone()
    }

    /// `emitPlanArtifacts` / `emitTodoArtifacts`.
    fn plan_events(
        &mut self,
        call_id: &str,
        tool_call: &Value,
        completed: bool,
        todo: bool,
    ) -> Vec<Event> {
        let failed = completed && tool_failed(tool_call);
        let native_item_id = format!("{}:{call_id}", if todo { "todos" } else { "plan" });
        let now = now_iso();
        let plan_id = self.plan_id(&native_item_id);
        let ordinal = self.ordinal(&native_item_id);
        let node_id = ids::provider_node(DRIVER, &native_item_id);
        let item_id = ids::provider_turn_item(DRIVER, &native_item_id);
        let status = if failed {
            "failed"
        } else if completed {
            "completed"
        } else {
            "running"
        };
        let native = native_ref(call_id, "strong");
        let completed_at = completed.then_some(now.as_str());
        let started_at = self.started_at.clone();
        let target = self.parent_target();
        let node = target.node(
            &node_id,
            if todo { "todo_list" } else { "plan" },
            &native,
            status,
            &started_at,
            completed_at,
        );
        let plan_status = if completed { "active" } else { "draft" };
        let mut item = target.item(
            &item_id,
            &node_id,
            &native,
            ordinal,
            status,
            &started_at,
            completed_at,
            &now,
        );
        let plan = if todo {
            let steps = todo_steps(tool_call);
            item.insert("type".into(), json!("todo_list"));
            item.insert("planId".into(), json!(plan_id));
            item.insert("steps".into(), json!(steps));
            json!({"id": plan_id, "threadId": self.ctx.thread_id, "runId": self.ctx.run_id,
                "nodeId": node_id, "kind": "todo_list", "status": plan_status, "steps": steps})
        } else {
            let markdown = tool_call["args"]["plan"].clone();
            item.insert("type".into(), json!("proposed_plan"));
            item.insert("planId".into(), json!(plan_id));
            item.insert("markdown".into(), markdown.clone());
            item.insert("streaming".into(), json!(!completed));
            json!({"id": plan_id, "threadId": self.ctx.thread_id, "runId": self.ctx.run_id,
                "nodeId": node_id, "kind": "proposed_plan", "status": plan_status, "markdown": markdown})
        };
        vec![
            self.event("node.updated", &node_id, node),
            self.event("plan.updated", &node_id, plan),
            self.event("turn-item.updated", &node_id, Value::Object(item)),
        ]
    }

    /// `handleToolUpdate`.
    fn on_tool(&mut self, update: &Value) -> Vec<Event> {
        let kind = update["type"].as_str().unwrap_or_default();
        let completed = kind == "tool-call-completed";
        let call_id = update["callId"].as_str().unwrap_or_default().to_owned();
        let tool_call = &update["toolCall"];
        match tool_type(tool_call) {
            "createPlan" => self.plan_events(&call_id, tool_call, completed, false),
            "updateTodos" => self.plan_events(&call_id, tool_call, completed, true),
            "task" if kind == "partial-tool-call" => Vec::new(),
            "task" => self.subagent_events(&call_id, tool_call, completed, None),
            _ => {
                let (index, mut events) = self.ensure_tool(&call_id, tool_call);
                if kind != "tool-call-started" {
                    events.extend(self.own_tool_events(index, completed, None));
                }
                if completed {
                    self.tools.remove(index);
                }
                events
            }
        }
    }

    /// `handleInteractionUpdate`.
    pub fn on_update(&mut self, update: &Value) -> Vec<Event> {
        let events = self.on_update_raw(update);
        self.stored(events)
    }

    fn on_update_raw(&mut self, update: &Value) -> Vec<Event> {
        if self.finalized {
            return Vec::new();
        }
        let kind = update["type"].as_str().unwrap_or_default();
        if kind == "turn-ended" {
            self.turn_ended = true;
            if let Some(usage) = update["usage"].as_object() {
                self.add_usage(usage);
            }
        } else if matches!(
            kind,
            "step-started"
                | "user-message-appended"
                | "text-delta"
                | "thinking-delta"
                | "partial-tool-call"
                | "tool-call-started"
                | "tool-call-delta"
        ) {
            self.turn_ended = false;
        }
        match kind {
            "text-delta" => {
                let text = update["text"].as_str().unwrap_or_default();
                // Classify each assistant message on its own.
                if self.assistant.current.is_none() {
                    self.assistant_reply = TransportFailure::default();
                }
                self.assistant_reply.push(text);
                let mut events = self.complete(Kind::Reasoning);
                self.append(Kind::Assistant, text);
                events.extend(self.emit_text(Kind::Assistant, false));
                events
            }
            "thinking-delta" => {
                let text = update["text"].as_str().unwrap_or_default();
                let mut events = self.complete(Kind::Assistant);
                self.append(Kind::Reasoning, text);
                events.extend(self.emit_text(Kind::Reasoning, false));
                events
            }
            "thinking-completed" => self.complete(Kind::Reasoning),
            "tool-call-started" | "partial-tool-call" | "tool-call-completed" => {
                let mut events = self.complete(Kind::Assistant);
                events.extend(self.complete(Kind::Reasoning));
                events.extend(self.on_tool(update));
                events
            }
            "tool-call-delta" => self.on_task_update(update),
            "step-completed" | "turn-ended" => {
                let mut events = self.complete(Kind::Assistant);
                events.extend(self.complete(Kind::Reasoning));
                events
            }
            "summary-completed" => {
                if update["failed"] != true {
                    self.compacted = true;
                    self.summary_completed = true;
                }
                Vec::new()
            }
            "shell-tool-call-delta" | "shell-output-delta" => {
                let tool_call_id = if kind == "shell-tool-call-delta" {
                    update["callId"].as_str()
                } else {
                    update["event"]["toolCallId"].as_str()
                };
                let index = match tool_call_id {
                    Some(id) => self.tools.iter().position(|tool| tool.call_id == id),
                    None => self
                        .tools
                        .iter()
                        .rposition(|tool| tool_type(&tool.tool_call) == "shell"),
                };
                let Some(index) =
                    index.filter(|index| tool_type(&self.tools[*index].tool_call) == "shell")
                else {
                    return Vec::new();
                };
                let chunk = if kind == "shell-tool-call-delta" {
                    update["content"].as_str().unwrap_or_default().to_owned()
                } else {
                    let event = &update["event"];
                    if event["case"] == "stdout" || event["case"] == "stderr" {
                        event["value"]["data"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned()
                    } else {
                        String::new()
                    }
                };
                if chunk.is_empty() {
                    return Vec::new();
                }
                let tool = &mut self.tools[index];
                tool.streamed_output.push_str(&chunk);
                if tool.streamed_output.encode_utf16().count() > 2 * MAX_STREAMED_OUTPUT_CHARS {
                    tool.streamed_output = streamed_tail(&tool.streamed_output);
                }
                // Live command output deltas are not persisted.
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// `addCursorTurnUsage`.
    fn add_usage(&mut self, usage: &Map<String, Value>) {
        let field = |map: &Map<String, Value>, key: &str| {
            map.get(key).and_then(Value::as_f64).unwrap_or(0.0)
        };
        let Some(total) = &self.usage else {
            self.usage = Some(usage.clone());
            return;
        };
        let mut next = Map::new();
        for key in [
            "inputTokens",
            "outputTokens",
            "cacheReadTokens",
            "cacheWriteTokens",
        ] {
            next.insert(
                key.into(),
                json!(js_sum(field(total, key), field(usage, key))),
            );
        }
        if total.get("reasoningTokens").is_some() || usage.get("reasoningTokens").is_some() {
            next.insert(
                "reasoningTokens".into(),
                json!(js_sum(
                    field(total, "reasoningTokens"),
                    field(usage, "reasoningTokens")
                )),
            );
        }
        self.usage = Some(next);
    }

    /// Whether the run's error is a resume after the turn already ended.
    pub fn resume_failure_after_turn_ended(&self, result: &Value) -> bool {
        self.turn_ended
            && result["status"] == "error"
            && result["error"]["message"]
                .as_str()
                .is_some_and(|message| POST_TURN_RETRY_ERRORS.contains(&message))
    }

    /// `terminalStatus`.
    pub fn terminal_status(&self, result: &Value) -> &'static str {
        if self.interrupted {
            return "interrupted";
        }
        match result["status"].as_str() {
            Some("finished") => "completed",
            Some("cancelled") => "cancelled",
            _ if self.resume_failure_after_turn_ended(result) => "completed",
            _ => "failed",
        }
    }

    /// The adapter's half of `finalizeTurn`: open tools and text settle, the provider turn ends
    /// with its usage and the provider thread is republished; a failure adds its error item.
    pub fn finish(
        &mut self,
        status: &str,
        failure: Option<Value>,
        context_usage: Option<(i64, i64)>,
        prompt_dropped: bool,
        run_ordinal: &Value,
        pending_background_tasks: Value,
    ) -> Vec<Event> {
        let events = self.finish_raw(
            status,
            failure,
            context_usage,
            prompt_dropped,
            run_ordinal,
            pending_background_tasks,
        );
        self.stored(events)
    }

    fn finish_raw(
        &mut self,
        status: &str,
        failure: Option<Value>,
        context_usage: Option<(i64, i64)>,
        prompt_dropped: bool,
        run_ordinal: &Value,
        pending_background_tasks: Value,
    ) -> Vec<Event> {
        if self.finalized {
            return Vec::new();
        }
        self.finalized = true;
        let completed_at = now_iso();
        let unfinished = if status == "completed" {
            "interrupted"
        } else {
            status
        };
        let mut events = Vec::new();
        for index in 0..self.tools.len() {
            events.extend(self.own_tool_events(index, true, Some(unfinished)));
        }
        self.tools.clear();
        events.extend(self.end_open_subagents(status));
        events.extend(self.complete(Kind::Reasoning));
        events.extend(self.complete(Kind::Assistant));
        let mut turn = self.provider_turn.clone();
        turn["status"] = json!(status);
        turn["completedAt"] = json!(completed_at);
        if let Some((used, max)) = context_usage {
            turn["tokenUsage"] =
                json!({"usedTokens": used, "maxTokens": max, "updatedAt": completed_at});
        }
        if prompt_dropped {
            turn["promptDropped"] = json!(true);
        }
        if let Some(usage) = &self.usage {
            let mut token_usage = json!({
                "usageScope": "main_agent",
                "usageStatus": if status == "completed" { "complete" } else { "partial" },
                "inputTokens": usage.get("inputTokens"),
                "cachedInputTokens": usage.get("cacheReadTokens"),
                "cacheCreationTokens": usage.get("cacheWriteTokens"),
                "outputTokens": usage.get("outputTokens"),
            });
            if let Some(reasoning) = usage.get("reasoningTokens") {
                token_usage["reasoningTokens"] = reasoning.clone();
            }
            token_usage["hasSubagents"] = json!(self.has_subagents());
            turn["turnTokenUsage"] = token_usage;
        }
        self.provider_turn = turn.clone();
        events.push(self.event(
            "provider-turn.updated",
            &self.ctx.root_node_id.clone(),
            turn,
        ));
        let first = match &self.thread["firstRunOrdinal"] {
            Value::Null => run_ordinal.clone(),
            first => first.clone(),
        };
        events.push(self.thread_event(
            json!({"providerSessionId": self.ctx.provider_session_id, "status": "active",
                "firstRunOrdinal": first, "lastRunOrdinal": run_ordinal}),
            pending_background_tasks,
        ));
        if status == "failed" {
            let failure = failure.unwrap_or_else(|| failure_value("", "provider_error"));
            let native_item_id = format!("terminal-failure:{}", self.provider_turn_id());
            let ordinal = self.ordinal(&native_item_id);
            let title = if failure["class"] == "usage_limit" {
                "Usage limit reached"
            } else {
                "Provider error"
            };
            let item = json!({
                "id": ids::provider_turn_item(DRIVER, &native_item_id),
                "threadId": self.ctx.thread_id,
                "runId": self.ctx.run_id,
                "nodeId": self.ctx.root_node_id,
                "providerThreadId": self.ctx.provider_thread_id,
                "providerTurnId": self.provider_turn_id(),
                "nativeItemRef": null,
                "parentItemId": null,
                "ordinal": ordinal,
                "status": "failed",
                "title": title,
                "startedAt": completed_at,
                "completedAt": completed_at,
                "updatedAt": completed_at,
                "type": "error",
                "failure": failure,
            });
            events.push(self.event("turn-item.updated", &self.ctx.root_node_id.clone(), item));
        }
        events
    }
}

fn failure_value(message: &str, class: &str) -> Value {
    failure(message, class, None)
}

fn str_id(payload: &Value) -> String {
    payload["id"].as_str().unwrap_or_default().to_owned()
}

/// Integer token counts add as integers.
fn js_sum(a: f64, b: f64) -> Value {
    let sum = a + b;
    if sum.fract() == 0.0 && sum.abs() < 9.0e15 {
        json!(sum as i64)
    } else {
        json!(sum)
    }
}

/// `streamedOutputTail`.
fn streamed_tail(output: &str) -> String {
    let units: Vec<u16> = output.encode_utf16().collect();
    if units.len() <= MAX_STREAMED_OUTPUT_CHARS {
        return output.to_owned();
    }
    let mut start = units.len() - MAX_STREAMED_OUTPUT_CHARS;
    if (0xDC00..=0xDFFF).contains(&units[start]) {
        start += 1;
    }
    String::from_utf16_lossy(&units[start..])
}

/// `mcpToolPresentation({ serverName, toolName, source })`.
pub(crate) fn mcp_presentation(server: Option<&str>, tool: Option<&str>, source: &Value) -> Value {
    let mut meta = json!({});
    if let Some(server) = server {
        meta["server_display_name"] = json!(server);
    }
    if source.is_object() {
        if source["name"].is_string() {
            meta["server_display_name"] = source["name"].clone();
        }
        meta["icon_url"] = source["logoUrl"].clone();
    }
    match (server, tool) {
        (Some(server), Some(tool)) => {
            if source["name"].is_null() {
                meta["server_display_name"] = Value::Null;
            }
            super::claude_adapter::mcp_tool_presentation(
                Some(&format!("mcp__{server}__{tool}")),
                &meta,
            )
        }
        (_, tool) => super::claude_adapter::mcp_tool_presentation(tool, &meta),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_dumps_are_failures_and_prose_is_not() {
        let mut reply = TransportFailure::default();
        reply.push("Error: ConnectError: [unavailable] upstream\n    at foo (bar.js:1)");
        assert_eq!(
            reply.failure().as_deref(),
            Some("Error: ConnectError: [unavailable] upstream")
        );
        let mut prose = TransportFailure::default();
        prose.push("The run hit Error: ConnectError: [unavailable] earlier.");
        assert_eq!(prose.failure(), None);
    }

    #[test]
    fn search_labels_follow_tool_activity() {
        assert_eq!(
            search_tool_label(&json!({"pattern": "foo", "path": "/a/src/"}), Some("foo"))
                .as_deref(),
            Some("Searched foo in src")
        );
        assert_eq!(
            search_tool_label(&json!({"globPattern": "*.rs"}), Some("*.rs")).as_deref(),
            Some("Searched files *.rs")
        );
    }

    #[test]
    fn paths_join_like_node() {
        assert_eq!(join_path("/a/b/", "c"), "/a/b/c");
        assert_eq!(join_path("", "c"), "c");
        assert_eq!(join_path("/a/./b/..", "c"), "/a/c");
    }
}
