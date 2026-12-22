//! Subagents Cursor runs itself (`task` tool calls): each one gets a child thread with its prompt,
//! what it says and the tools it uses (`emitSubagent`, `handleTaskUpdate` in provider-cursor's
//! adapter.ts).

use std::collections::HashSet;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::codex_subagents::subagent_child_thread;
use super::cursor_adapter::{
    ActiveTool, CursorTurn, DRIVER, Kind, Segment, Target, TextStream, native_ref, result_status,
    tool_failed,
};
use crate::orchestration::delegation::subagent_thread_title;
use crate::orchestration::ids;
use crate::orchestration::sink::Event;
use crate::time::now_iso;

/// `ActiveCursorSubagent`.
pub(super) struct Subagent {
    task: Value,
    tool_call: Value,
    call_id: String,
    child_thread_id: String,
    child_root_node_id: String,
    ordinal: i64,
    next_child_ordinal: i64,
    result_projected: bool,
    /// Nested tools and text Cursor streamed live; the completion transcript fills in the rest.
    live_tools: HashSet<String>,
    streamed_text: String,
    tools: Vec<ActiveTool>,
    assistant: TextStream,
    reasoning: TextStream,
}

impl Subagent {
    fn active(&self) -> bool {
        matches!(
            self.task["status"].as_str(),
            Some("pending" | "running" | "waiting")
        )
    }

    fn target(&self) -> Target {
        Target {
            thread_id: self.child_thread_id.clone(),
            run_id: Value::Null,
            root_node_id: self.child_root_node_id.clone(),
            provider_thread_id: Value::Null,
            provider_turn_id: Value::Null,
        }
    }

    fn next_ordinal(&mut self) -> i64 {
        self.next_child_ordinal += 1;
        self.next_child_ordinal
    }

    fn stream(&mut self, kind: Kind) -> &mut TextStream {
        match kind {
            Kind::Assistant => &mut self.assistant,
            Kind::Reasoning => &mut self.reasoning,
        }
    }

    /// `appendSubagentText`.
    fn append(&mut self, kind: Kind, text: &str) {
        if self.stream(kind).current.is_none() {
            let ordinal = self.next_ordinal();
            let call_id = self.call_id.clone();
            let stream = self.stream(kind);
            stream.next_segment += 1;
            stream.current = Some(Segment {
                native_item_id: format!("{call_id}:{}:{}", kind.prefix(), stream.next_segment),
                started_at: now_iso(),
                ordinal,
                text: String::new(),
            });
        }
        if let Some(segment) = self.stream(kind).current.as_mut() {
            segment.text.push_str(text);
        }
    }

    /// `completeSubagentAssistant` / `completeSubagentReasoning`.
    fn complete(&mut self, turn: &CursorTurn, kind: Kind) -> Vec<Event> {
        let target = self.target();
        match self.stream(kind).current.take() {
            Some(segment) => turn.text_events(&target, kind, &segment, true),
            None => Vec::new(),
        }
    }

    fn emit_open(&mut self, turn: &CursorTurn, kind: Kind) -> Vec<Event> {
        let target = self.target();
        match &self.stream(kind).current {
            Some(segment) => turn.text_events(&target, kind, segment, false),
            None => Vec::new(),
        }
    }
}

/// `idAllocator.derive.subagentThread` for Cursor.
fn subagent_thread_id(native_thread_id: &str) -> String {
    let scope = format!(
        "thread:provider:{DRIVER}:native-thread:{}",
        ids::enc(native_thread_id)
    );
    let digest: String = Sha256::digest(scope.as_bytes())
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("thread:subagent:{digest}")
}

fn steps(tool_call: &Value) -> Vec<Value> {
    if result_status(tool_call) != Some("success") {
        return Vec::new();
    }
    tool_call["result"]["value"]["conversationSteps"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// `assistantTextsFromConversationSteps` and the result's suffix, blank parts dropped.
fn result_parts(tool_call: &Value) -> Vec<String> {
    let mut parts: Vec<String> = steps(tool_call)
        .iter()
        .filter_map(|step| {
            let message = if step["type"] == "assistantMessage" {
                &step["message"]
            } else {
                &step["assistantMessage"]
            };
            message["text"].as_str().map(str::to_owned)
        })
        .collect();
    if result_status(tool_call) == Some("success")
        && let Some(suffix) = tool_call["result"]["value"]["resultSuffix"].as_str()
    {
        parts.push(suffix.to_owned());
    }
    parts.retain(|part| !part.trim().is_empty());
    parts
}

/// `toolCallsFromConversationSteps`: call ids and the tools as live updates carry them.
fn saved_tools(tool_call: &Value) -> Vec<(String, Value)> {
    steps(tool_call)
        .iter()
        .filter_map(|step| {
            if step["type"] == "toolCall" {
                let message = &step["message"];
                let kind = message["type"].as_str()?;
                let call_id = step["callId"]
                    .as_str()
                    .map_or_else(|| format!("nested-{kind}"), str::to_owned);
                return Some((call_id, message.clone()));
            }
            nested_tool(step["toolCall"].as_object()?)
        })
        .collect()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn count(value: &Value) -> Value {
    if value.is_number() {
        value.clone()
    } else {
        json!(0)
    }
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

/// `nestedToolResult`.
fn nested_result(raw: &Value, success: impl FnOnce(&Value) -> Value) -> Value {
    if !raw.is_object() {
        return Value::Null;
    }
    if raw["success"].is_object() {
        return json!({"status": "success", "value": success(&raw["success"])});
    }
    let error = ["error", "permissionDenied"]
        .iter()
        .map(|key| &raw[*key])
        .find(|error| !error.is_null())
        .unwrap_or(raw);
    json!({"status": "error", "error": error})
}

/// `nestedGrepWorkspaceResults`.
fn grep_workspaces(success: &Value) -> Value {
    let mut out = Map::new();
    for (workspace, result) in success["workspaceResults"]
        .as_object()
        .into_iter()
        .flatten()
    {
        let content = &result["content"];
        let matches: Vec<Value> = list(&content["matches"])
            .iter()
            .flat_map(|file_match| {
                let file = text(&file_match["file"]);
                list(&file_match["matches"]).iter().filter_map(move |line| {
                    let content = line["content"].as_str()?;
                    if file.is_empty() {
                        return None;
                    }
                    let mut found = json!({"file": file, "line": content});
                    if line["lineNumber"].is_number() {
                        found["lineNumber"] = line["lineNumber"].clone();
                    }
                    Some(found)
                })
            })
            .collect();
        let total = if content["totalMatchedLines"].is_number() {
            content["totalMatchedLines"].clone()
        } else {
            json!(matches.len())
        };
        out.insert(
            workspace.clone(),
            json!({"type": "content", "output": {"matches": matches, "totalMatches": total}}),
        );
    }
    Value::Object(out)
}

/// `nestedLsDirectory`.
fn ls_directory(node: &Value) -> Value {
    let counts: Map<String, Value> = node["fullSubtreeExtensionCounts"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, count)| count.is_number())
        .map(|(key, count)| (key.clone(), count.clone()))
        .collect();
    json!({
        "absPath": text(&node["absPath"]),
        "childrenDirs": list(&node["childrenDirs"]).iter().map(ls_directory).collect::<Vec<_>>(),
        "childrenFiles": list(&node["childrenFiles"])
            .iter()
            .filter_map(|file| file["name"].as_str())
            .map(|name| json!({"name": name}))
            .collect::<Vec<_>>(),
        "childrenWereProcessed": node["childrenWereProcessed"] == true,
        "fullSubtreeExtensionCounts": counts,
        "numFiles": count(&node["numFiles"]),
    })
}

type IsValid = fn(&Value) -> bool;

/// `nestedToolCallFromEnvelope`: a saved step names its tool by key (`readToolCall`).
fn nested_tool(envelope: &Map<String, Value>) -> Option<(String, Value)> {
    let (wrapper, call) = envelope.iter().find(|(key, _)| key.ends_with("ToolCall"))?;
    if !call.is_object() {
        return None;
    }
    let call_id = envelope
        .get("toolCallId")
        .and_then(Value::as_str)
        .map_or_else(|| format!("nested-{wrapper}"), str::to_owned);
    let empty = json!({});
    let args = if call["args"].is_object() {
        &call["args"]
    } else {
        &empty
    };
    let raw = &call["result"];
    let keep = |keys: &[(&str, IsValid)]| {
        let mut kept = Map::new();
        for (key, valid) in keys {
            if valid(&args[*key]) {
                kept.insert((*key).to_owned(), args[*key].clone());
            }
        }
        kept
    };
    let (kind, args, result) = match wrapper.as_str() {
        "readToolCall" => (
            "read",
            json!({"path": args["path"]
                .as_str()
                .or_else(|| raw["success"]["path"].as_str())
                .unwrap_or("<unknown path>")}),
            nested_result(raw, |value| {
                json!({"content": text(&value["content"]), "totalLines": count(&value["totalLines"]),
                    "fileSize": count(&value["fileSize"])})
            }),
        ),
        "globToolCall" => {
            let mut glob = keep(&[("targetDirectory", Value::is_string)]);
            glob.insert(
                "globPattern".into(),
                json!(args["globPattern"].as_str().unwrap_or("**/*")),
            );
            (
                "glob",
                Value::Object(glob),
                nested_result(raw, |value| {
                    json!({
                        "files": list(&value["files"])
                            .iter()
                            .filter(|file| file.is_string())
                            .collect::<Vec<_>>(),
                        "totalFiles": count(&value["totalFiles"]),
                        "clientTruncated": false,
                        "ripgrepTruncated": false,
                    })
                }),
            )
        }
        "grepToolCall" => {
            let mut grep = keep(&[
                ("path", Value::is_string),
                ("glob", Value::is_string),
                ("outputMode", Value::is_string),
                ("caseInsensitive", Value::is_boolean),
                ("offset", Value::is_number),
                ("multiline", Value::is_boolean),
            ]);
            grep.insert("pattern".into(), json!(text(&args["pattern"])));
            (
                "grep",
                Value::Object(grep),
                nested_result(
                    raw,
                    |value| json!({"workspaceResults": grep_workspaces(value)}),
                ),
            )
        }
        "shellToolCall" => (
            "shell",
            json!({"command": args["command"]
                .as_str()
                .or_else(|| raw["permissionDenied"]["command"].as_str())
                .unwrap_or("<unknown command>")}),
            nested_result(raw, |value| {
                json!({"stdout": text(&value["stdout"]), "stderr": text(&value["stderr"]),
                    "exitCode": count(&value["exitCode"]), "signal": text(&value["signal"]),
                    "executionTime": count(&value["executionTime"])})
            }),
        ),
        "lsToolCall" => (
            "ls",
            json!({"path": text(&args["path"])}),
            nested_result(
                raw,
                |value| json!({"directoryTreeRoot": ls_directory(&value["directoryTreeRoot"])}),
            ),
        ),
        "readLintsToolCall" => (
            "readLints",
            json!({"paths": list(&args["paths"])
                .iter()
                .filter(|path| path.is_string())
                .collect::<Vec<_>>()}),
            nested_result(raw, |value| {
                let files: Vec<Value> = list(&value["fileDiagnostics"])
                    .iter()
                    .map(|file| {
                        let diagnostics: Vec<Value> = list(&file["diagnostics"])
                            .iter()
                            .filter(|diagnostic| diagnostic.is_object())
                            .map(|diagnostic| {
                                let mut diagnostic = diagnostic.clone();
                                diagnostic["message"] = json!(text(&diagnostic["message"]));
                                diagnostic
                            })
                            .collect();
                        json!({"path": text(&file["path"]), "diagnostics": diagnostics})
                    })
                    .collect();
                json!({"fileDiagnostics": files, "totalFiles": count(&value["totalFiles"]),
                    "totalDiagnostics": count(&value["totalDiagnostics"])})
            }),
        ),
        "mcpToolCall" => (
            "mcp",
            args.clone(),
            nested_result(raw, |value| {
                json!({
                    "content": list(&value["content"])
                        .iter()
                        .filter(|part| part.is_object())
                        .collect::<Vec<_>>(),
                    "isError": value["isError"] == true,
                })
            }),
        ),
        other => (
            other.strip_suffix("ToolCall").unwrap_or(other),
            args.clone(),
            nested_result(raw, Value::clone),
        ),
    };
    let mut tool = json!({"type": kind, "args": args});
    if !result.is_null() {
        tool["result"] = result;
    }
    Some((call_id, tool))
}

impl CursorTurn {
    pub(super) fn has_subagents(&self) -> bool {
        !self.subagents.is_empty()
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
        let now = now_iso();
        let message_id = ids::provider_message(DRIVER, native_id);
        let thread = &subagent.child_thread_id;
        let node = &subagent.child_root_node_id;
        let mut message = json!({
            "createdBy": "agent",
            "creationSource": "provider",
            "id": message_id,
            "threadId": thread,
            "runId": null,
            "nodeId": node,
            "role": role,
            "text": text,
            "attachments": [],
            "streaming": false,
            "createdAt": now,
            "updatedAt": now,
        });
        let mut item = json!({
            "id": ids::provider_turn_item(DRIVER, native_id),
            "threadId": thread,
            "runId": null,
            "nodeId": node,
            "providerThreadId": null,
            "providerTurnId": null,
            "nativeItemRef": native_ref(native_id, "weak"),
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
        if role == "user" {
            message["senderThreadId"] = json!(self.ctx.thread_id);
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
        vec![
            self.thread_scoped(thread, "message.updated", node, message),
            self.thread_scoped(thread, "turn-item.updated", node, item),
        ]
    }

    /// `emitSubagent`.
    pub(super) fn subagent_events(
        &mut self,
        call_id: &str,
        tool_call: &Value,
        completed: bool,
        status: Option<&str>,
    ) -> Vec<Event> {
        let known = self.subagents.iter().position(|s| s.call_id == call_id);
        if known.is_some_and(|index| !self.subagents[index].active()) && !completed {
            return Vec::new();
        }
        let now = now_iso();
        let args = &tool_call["args"];
        let status = status.unwrap_or(match (completed, completed && tool_failed(tool_call)) {
            (false, _) => "running",
            (_, true) => "failed",
            _ => "completed",
        });
        let mut events = Vec::new();
        let index = known.unwrap_or_else(|| {
            let ordinal = self.ordinal(call_id);
            let (subagent, opening) = self.open_subagent(call_id, tool_call, ordinal, &now);
            self.subagents.push(subagent);
            events = opening;
            self.subagents.len() - 1
        });
        let mut subagent = self.subagents.remove(index);
        subagent.tool_call = tool_call.clone();
        let parts = result_parts(tool_call);
        let task = &mut subagent.task;
        if let Some(model) = args["model"]
            .as_str()
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            task["model"] = json!(model);
        }
        task["status"] = json!(status);
        if !parts.is_empty() {
            task["result"] = json!(parts.join("\n"));
        }
        task["completedAt"] = match (completed, &task["completedAt"]) {
            (false, _) => Value::Null,
            (true, Value::Null) => json!(now),
            (true, at) => at.clone(),
        };
        task["updatedAt"] = json!(now);
        events.extend(self.task_events(&subagent, &now));
        if completed && !subagent.result_projected {
            events.extend(self.project_result(&mut subagent, tool_call, status, &parts, &now));
        }
        self.subagents.insert(index, subagent);
        events
    }

    fn open_subagent(
        &self,
        call_id: &str,
        tool_call: &Value,
        ordinal: i64,
        now: &str,
    ) -> (Subagent, Vec<Event>) {
        let args = &tool_call["args"];
        let prompt = text(&args["prompt"]);
        let node_id = ids::provider_node(DRIVER, call_id);
        let child_thread_id = subagent_thread_id(&format!("{}:task:{call_id}", self.native_run_id));
        let task = json!({
            "id": node_id,
            "threadId": self.ctx.thread_id,
            "runId": self.ctx.run_id,
            "parentNodeId": self.ctx.root_node_id,
            "origin": "provider_native",
            "createdBy": "agent",
            "driver": DRIVER,
            "providerInstanceId": self.ctx.instance_id,
            "providerThreadId": null,
            "childThreadId": child_thread_id,
            "nativeTaskRef": native_ref(call_id, "strong"),
            "prompt": args["prompt"],
            "title": args["description"],
            "model": null,
            "status": "running",
            "result": null,
            "startedAt": now,
            "completedAt": null,
            "updatedAt": now,
        });
        let title = subagent_thread_title(
            text(&self.ctx.app_thread["title"]),
            args["description"].as_str(),
            prompt,
            i64::try_from(self.subagents.len() + 1).unwrap_or(i64::MAX),
        );
        let child_thread = subagent_child_thread(
            &self.ctx.app_thread,
            &child_thread_id,
            &node_id,
            None,
            &self.ctx.instance_id,
            self.ctx.model_selection.clone(),
            &title,
            now,
        );
        let subagent = Subagent {
            task,
            tool_call: tool_call.clone(),
            call_id: call_id.to_owned(),
            child_root_node_id: ids::provider_node(DRIVER, &format!("{call_id}:child-root")),
            child_thread_id,
            ordinal,
            next_child_ordinal: 100,
            result_projected: false,
            live_tools: HashSet::new(),
            streamed_text: String::new(),
            tools: Vec::new(),
            assistant: TextStream::default(),
            reasoning: TextStream::default(),
        };
        let mut events = vec![self.thread_scoped(
            &subagent.child_thread_id,
            "thread.created",
            &self.ctx.root_node_id,
            child_thread,
        )];
        events.extend(self.child_message(
            &subagent,
            &format!("{call_id}:prompt"),
            "user",
            prompt,
            100,
        ));
        (subagent, events)
    }

    /// The parent's subagent node, record and row, and the child's root node.
    fn task_events(&self, subagent: &Subagent, now: &str) -> Vec<Event> {
        let task = &subagent.task;
        let node_id = text(&task["id"]);
        let root = &subagent.child_root_node_id;
        let started_at = text(&task["startedAt"]);
        let completed_at = task["completedAt"].as_str();
        let status = text(&task["status"]);
        let native = &task["nativeTaskRef"];
        let parent = self.parent_target();
        let mut child_root =
            subagent
                .target()
                .node(root, "root_turn", native, status, started_at, completed_at);
        child_root["parentNodeId"] = Value::Null;
        let mut item = parent.item(
            &ids::provider_turn_item(DRIVER, &subagent.call_id),
            node_id,
            native,
            subagent.ordinal,
            status,
            started_at,
            completed_at,
            now,
        );
        item.insert("type".into(), json!("subagent"));
        item.insert("subagentId".into(), json!(node_id));
        for key in [
            "title",
            "origin",
            "driver",
            "providerInstanceId",
            "childThreadId",
            "prompt",
            "result",
        ] {
            item.insert(key.into(), task[key].clone());
        }
        vec![
            self.event(
                "node.updated",
                node_id,
                parent.node(
                    node_id,
                    "subagent",
                    native,
                    status,
                    started_at,
                    completed_at,
                ),
            ),
            self.thread_scoped(&subagent.child_thread_id, "node.updated", root, child_root),
            self.event("subagent.updated", node_id, task.clone()),
            self.event("turn-item.updated", node_id, Value::Object(item)),
        ]
    }

    /// What the ended subagent said and did that Cursor did not stream live.
    fn project_result(
        &self,
        subagent: &mut Subagent,
        tool_call: &Value,
        status: &str,
        parts: &[String],
        now: &str,
    ) -> Vec<Event> {
        let mut events = subagent.complete(self, Kind::Reasoning);
        events.extend(subagent.complete(self, Kind::Assistant));
        // A tool with neither a live completion nor a saved step has an unknown outcome.
        let unfinished = if matches!(status, "interrupted" | "failed" | "cancelled") {
            status
        } else {
            "interrupted"
        };
        let target = subagent.target();
        let saved = saved_tools(tool_call);
        let child_id = |id: &str| format!("{}:child-tool:{id}", subagent.call_id);
        let mut open = std::mem::take(&mut subagent.tools);
        for tool in &mut open {
            let step = saved.iter().find(|(id, _)| child_id(id) == tool.call_id);
            if let Some((_, tool_call)) = step {
                tool.tool_call = tool_call.clone();
            }
            events.extend(self.tool_events(
                &target,
                tool,
                true,
                step.is_none().then_some(unfinished),
            ));
        }
        for (index, (id, tool_call)) in saved.into_iter().enumerate() {
            if subagent.live_tools.contains(&id) {
                continue;
            }
            let id = if id.is_empty() {
                (index + 1).to_string()
            } else {
                id
            };
            let tool = ActiveTool {
                call_id: format!("{}:child-tool:{id}", subagent.call_id),
                tool_call,
                ordinal: subagent.next_ordinal(),
                started_at: subagent.task["startedAt"]
                    .as_str()
                    .unwrap_or(now)
                    .to_owned(),
                streamed_output: String::new(),
            };
            events.extend(self.tool_events(&target, &tool, true, None));
        }
        let unstreamed = parts
            .iter()
            .filter(|part| !subagent.streamed_text.contains(part.trim()))
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        if !unstreamed.is_empty() {
            let ordinal = subagent.next_ordinal();
            events.extend(self.child_message(
                subagent,
                &format!("{}:result", subagent.call_id),
                "assistant",
                &unstreamed,
                ordinal,
            ));
        }
        subagent.result_projected = true;
        events
    }

    /// `handleTaskUpdate`: what a running subagent streams.
    pub(super) fn on_task_update(&mut self, update: &Value) -> Vec<Event> {
        let call_id = text(&update["callId"]);
        let Some(index) = self
            .subagents
            .iter()
            .position(|subagent| subagent.call_id == call_id && subagent.active())
        else {
            return Vec::new();
        };
        let mut subagent = self.subagents.remove(index);
        let events = self.task_update_events(&mut subagent, &update["taskUpdate"]);
        self.subagents.insert(index, subagent);
        events
    }

    fn task_update_events(&self, subagent: &mut Subagent, update: &Value) -> Vec<Event> {
        let kind = text(&update["type"]);
        match kind {
            "text-delta" => {
                let delta = text(&update["text"]);
                subagent.streamed_text.push_str(delta);
                let mut events = subagent.complete(self, Kind::Reasoning);
                subagent.append(Kind::Assistant, delta);
                events.extend(subagent.emit_open(self, Kind::Assistant));
                events
            }
            "thinking-delta" => {
                let mut events = subagent.complete(self, Kind::Assistant);
                subagent.append(Kind::Reasoning, text(&update["text"]));
                events.extend(subagent.emit_open(self, Kind::Reasoning));
                events
            }
            "thinking-completed" => subagent.complete(self, Kind::Reasoning),
            "step-completed" => {
                let mut events = subagent.complete(self, Kind::Assistant);
                events.extend(subagent.complete(self, Kind::Reasoning));
                events
            }
            "tool-call-started" | "partial-tool-call" | "tool-call-completed" => {
                let nested = text(&update["callId"]);
                subagent.live_tools.insert(nested.to_owned());
                let mut events = subagent.complete(self, Kind::Assistant);
                events.extend(subagent.complete(self, Kind::Reasoning));
                let target = subagent.target();
                let call_id = format!("{}:child-tool:{nested}", subagent.call_id);
                let completed = kind == "tool-call-completed";
                let index = match subagent.tools.iter().position(|t| t.call_id == call_id) {
                    Some(index) => index,
                    None => {
                        let tool = ActiveTool {
                            call_id,
                            tool_call: update["toolCall"].clone(),
                            ordinal: subagent.next_ordinal(),
                            started_at: now_iso(),
                            streamed_output: String::new(),
                        };
                        events.extend(self.tool_events(&target, &tool, false, None));
                        subagent.tools.push(tool);
                        subagent.tools.len() - 1
                    }
                };
                subagent.tools[index].tool_call = update["toolCall"].clone();
                if kind != "tool-call-started" {
                    events.extend(self.tool_events(
                        &target,
                        &subagent.tools[index],
                        completed,
                        None,
                    ));
                }
                if completed {
                    subagent.tools.remove(index);
                }
                events
            }
            _ => Vec::new(),
        }
    }

    /// The turn ended first: a subagent that still runs goes idle, or ends as the turn did.
    pub(super) fn end_open_subagents(&mut self, status: &str) -> Vec<Event> {
        let status = if status == "completed" {
            "idle"
        } else {
            status
        };
        let open: Vec<(String, Value)> = self
            .subagents
            .iter()
            .filter(|subagent| subagent.active())
            .map(|subagent| (subagent.call_id.clone(), subagent.tool_call.clone()))
            .collect();
        open.iter()
            .flat_map(|(call_id, tool_call)| {
                self.subagent_events(call_id, tool_call, true, Some(status))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_step_reads_like_a_live_tool() {
        let steps = json!({"type": "task", "result": {"status": "success", "value": {
            "conversationSteps": [
                {"toolCall": {"toolCallId": "tool_1", "shellToolCall": {
                    "args": {}, "result": {"permissionDenied": {"command": "ls"}}}}},
                {"toolCall": {"grepToolCall": {"args": {"pattern": "a", "path": 3}, "result":
                    {"success": {"workspaceResults": {"/w": {"content": {"matches": [
                        {"file": "a.ts", "matches": [{"content": "a", "lineNumber": 2}, {}]}]}}}}}}}},
                {"assistantMessage": {"text": " "}},
                {"assistantMessage": {"text": "found it"}},
            ],
        }}});
        assert_eq!(
            saved_tools(&steps),
            vec![
                (
                    "tool_1".to_owned(),
                    json!({"type": "shell", "args": {"command": "ls"},
                        "result": {"status": "error", "error": {"command": "ls"}}})
                ),
                (
                    "nested-grepToolCall".to_owned(),
                    json!({"type": "grep", "args": {"pattern": "a"}, "result": {"status": "success",
                        "value": {"workspaceResults": {"/w": {"type": "content", "output": {
                            "matches": [{"file": "a.ts", "line": "a", "lineNumber": 2}],
                            "totalMatches": 1}}}}}})
                ),
            ]
        );
        assert_eq!(result_parts(&steps), vec!["found it".to_owned()]);
    }
}
