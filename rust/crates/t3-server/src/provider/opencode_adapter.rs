//! OpenCode 2 session events mapped to T3 domain events (`packages/provider-opencode/src/server/
//! v2/adapter.ts`: `onTurnEvent`, `emitText`, `emitTool`, `emitTodo`, `showRequest`,
//! `finishTurn`; `toolItems.ts`: `openCodeToolTurnItem`). Pure state: `opencode.rs` does the I/O.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use super::acp_adapter::with_plan_step_durations;
use super::cursor_adapter::{failure, read_tool_label, search_tool_label, stable_json};
use crate::orchestration::ids;
use crate::orchestration::sink::Event;
use crate::time::now_iso;

pub const DRIVER: &str = "opencode";
pub const DECLINED: &str = "The user declined this request.";
pub const DISMISSED: &str = "The user dismissed this question. Continue without an answer.";
const SEARCH_PREVIEW_MAX_CHARS: usize = 8_000;

pub fn native_ref(native_id: &str, strength: &str) -> Value {
    json!({"driver": DRIVER, "nativeId": native_id, "strength": strength})
}

/// `OpenCodeProviderCapabilitiesV2`: OpenCode 1.x serves one thread per session.
pub fn capabilities_v1() -> Value {
    let mut value = capabilities(false);
    for (group, key, supported) in [
        (
            "sessions",
            "supportsMultipleProviderThreadsPerSession",
            false,
        ),
        ("sessions", "supportsRuntimeModeSwitchInSession", false),
        ("threads", "canForkFromSubagentThread", true),
        ("streaming", "streamsToolOutput", true),
        ("tools", "supportsMcpTools", true),
        ("subagents", "canForkSubagentThread", true),
        ("context", "canGenerateSummaries", true),
    ] {
        value[group][key] = json!(supported);
    }
    if let Some(tools) = value["tools"].as_object_mut() {
        tools.shift_remove("supportsBackgroundWait");
    }
    if let Some(turns) = value["turns"].as_object_mut() {
        turns.shift_remove("supportsNativeGoals");
    }
    value
}

/// Native goals came with OpenCode 2.2.5.
pub fn has_native_goals(version: &str) -> bool {
    semver_at_least(version, (2, 2, 5))
}

pub(super) fn semver_at_least(version: &str, minimum: (u64, u64, u64)) -> bool {
    let mut parts = version
        .trim_start_matches('v')
        .split(['.', '-', '+'])
        .map(|part| part.parse::<u64>().unwrap_or(0));
    let found = (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    );
    found >= minimum
}

/// `OpenCode2ProviderCapabilities` with `supportsNativeGoals` for the server's version.
pub fn capabilities(native_goals: bool) -> Value {
    json!({
        "sessions": {"supportsMultipleProviderThreadsPerSession": true, "supportsModelSwitchInSession": true,
            "supportsProviderSwitchingViaHandoff": true, "supportsRuntimeModeSwitchInSession": true,
            "pendingRequestsSurviveRestart": false},
        "threads": {"canCreateEmptyThread": true, "canReadThreadSnapshot": true, "canRollbackThread": true,
            "canForkThread": true, "canForkFromTurn": true, "canForkFromSubagentThread": false,
            "exposesNativeThreadId": true},
        "turns": {"exposesNativeTurnId": false, "emitsTurnStarted": true, "emitsTurnCompleted": true,
            "supportsInterrupt": true, "supportsNativeResume": true, "supportsActiveSteering": true,
            "supportsSteeringByInterruptRestart": true, "supportsQueuedMessages": true,
            "terminalStatusQuality": "strong", "supportsNativeGoals": native_goals},
        "streaming": {"streamsAssistantText": true, "streamsReasoning": true, "streamsToolOutput": false,
            "streamsPlanText": false, "emitsMessageCompleted": true},
        "tools": {"exposesToolItemIds": true, "emitsToolStarted": true, "emitsToolCompleted": true,
            "emitsToolOutput": true, "supportsMcpTools": false, "supportsDynamicToolCallbacks": false,
            "supportsBackgroundWait": true},
        "approvals": {"supportsCommandApproval": true, "supportsFileReadApproval": true,
            "supportsFileChangeApproval": true, "supportsApplyPatchApproval": true,
            "approvalsHaveNativeRequestIds": true, "approvalCallbacksAreLiveOnly": true,
            "approvalsCanOriginateFromSubagents": true},
        "planning": {"emitsPlanUpdated": true, "emitsTodoList": true, "emitsProposedPlan": false,
            "supportsStructuredQuestions": true, "planDeltasHaveItemIds": false},
        "subagents": {"supportsSubagents": true, "exposesSubagentThreadIds": true,
            "emitsSubagentLifecycle": true, "canWaitForSubagents": true, "canCloseSubagents": false,
            "canForkSubagentThread": false},
        "context": {"acceptsSystemContext": false, "acceptsDeveloperContext": false,
            "acceptsSyntheticUserContext": true, "canGenerateSummaries": false,
            "canConsumeHandoffSummaries": true, "supportsDeltaHandoff": true,
            "supportsFullThreadHandoff": true, "maxRecommendedHandoffChars": null},
        "checkpointing": {"appCanCheckpointFilesystem": true, "supportsNestedCheckpointScopes": true,
            "providerCanRollbackConversation": true, "providerRollbackReturnsSnapshot": true,
            "providerCanReadConversationSnapshot": true},
        "identity": {"nativeThreadIds": "strong", "nativeTurnIds": "weak", "nativeItemIds": "strong",
            "nativeRequestIds": "strong"},
        "runtimePolicy": {"enforcement": "native"},
    })
}

/// `readableProviderErrorMessage`.
pub fn readable_error(
    message: Option<&str>,
    status: Option<i64>,
    body: Option<&str>,
) -> Option<String> {
    let text = message.map(str::trim).unwrap_or_default();
    if !text.is_empty() && text.to_lowercase() != "<none>" {
        return Some(text.to_owned());
    }
    let title = body.and_then(|body| {
        regex::Regex::new(r"(?i)<title[^>]*>([^<]*)</title>")
            .ok()?
            .captures(body)
            .map(|captures| captures[1].split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|title| !title.is_empty())
    });
    if let Some(title) = title {
        return Some(match status {
            Some(status) => format!("{title} (HTTP {status})."),
            None => title,
        });
    }
    if let Some(status) = status {
        return Some(format!(
            "The model provider failed the request (HTTP {status})."
        ));
    }
    (!text.is_empty()).then(|| {
        "The model provider failed the request and did not include an error message.".to_owned()
    })
}

/// `claudeUsageLimit`: OpenCode's claude-agent reports a spent Claude plan in Claude's own words.
fn claude_usage_limit(message: &str) -> Option<Option<String>> {
    let limit = regex::Regex::new(r"^You've hit your [^\n·]*\blimit\b").ok()?;
    if !limit.is_match(message) {
        return None;
    }
    let reset = regex::Regex::new(r"\bResets at (\d{4}-\d\d-\d\dT[\d:.]+Z)\.?\s*$").ok()?;
    Some(
        reset
            .captures(message)
            .map(|captures| captures[1].to_owned()),
    )
}

/// `isUsageLimit`.
fn is_usage_limit(error: &Value) -> bool {
    let kind = error["type"].as_str().unwrap_or_default();
    (kind == "provider.quota" && error["status"].as_i64() != Some(402))
        || kind == "provider.rate-limit"
        || claude_usage_limit(error["message"].as_str().unwrap_or_default()).is_some()
}

/// `makeProviderFailure` for an OpenCode error.
pub fn error_failure(error: &Value, retryable: Option<bool>) -> Value {
    let message = readable_error(
        error["message"].as_str(),
        error["status"].as_i64(),
        error["response"]["body"].as_str(),
    );
    let class = if is_usage_limit(error) {
        "usage_limit"
    } else {
        "provider_error"
    };
    let mut value = failure(
        message.as_deref().unwrap_or_default(),
        class,
        error["type"].as_str().map(str::to_owned),
    );
    if let Some(retryable) = retryable {
        value["retryable"] = json!(retryable);
    }
    // Only a failed execution reports the reset; a retry's failure never carries it.
    if retryable.is_none()
        && class == "usage_limit"
        && let Some(Some(reset)) = claude_usage_limit(error["message"].as_str().unwrap_or_default())
        && let Some(ms) = crate::time::parse_iso(&reset)
    {
        value["resetAt"] = json!(crate::time::format_iso(ms));
    }
    value
}

/// `openCodePermissionRequestKind`.
pub fn permission_kind(action: &str, tool: Option<&str>) -> &'static str {
    let action = action.to_lowercase();
    let tool = tool.unwrap_or_default().to_lowercase();
    let edits = ["edit", "write", "patch", "apply_patch"];
    if edits.contains(&action.as_str()) || edits.contains(&tool.as_str()) {
        return "file-change";
    }
    if ["read", "glob", "grep", "lsp", "external_directory"].contains(&action.as_str())
        || tool == "read"
        || tool.contains("glob")
        || tool.contains("grep")
        || tool.contains("search")
    {
        return "file-read";
    }
    "command"
}

/// `declinedNote`.
pub fn declined_note(action: &str, resources: &[String]) -> String {
    let listed = if resources.is_empty() {
        String::new()
    } else {
        format!(" ({})", resources.join(", "))
    };
    format!(
        "The user declined the {action} request{listed}. Do not retry it; continue without it or ask the user how to proceed."
    )
}

fn text_or(value: &Value, fallback: &str) -> String {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map_or_else(|| fallback.to_owned(), str::to_owned)
}

/// `formQuestions`: the questions, or what the form asks that T3 cannot show.
pub fn form_questions(form: &Value) -> Result<Vec<Value>, String> {
    let mut questions = Vec::new();
    for (index, field) in form["fields"].as_array().into_iter().flatten().enumerate() {
        let kind = field["type"].as_str().unwrap_or_default();
        if kind == "external" {
            return Err("a link to open".to_owned());
        }
        if kind != "string" && kind != "multiselect" {
            return Err(format!("a {kind} value"));
        }
        if field["hidden"] == true {
            return Err("a hidden field".to_owned());
        }
        if field["when"]
            .as_array()
            .is_some_and(|when| !when.is_empty())
        {
            return Err("a field that depends on another".to_owned());
        }
        let header = text_or(&field["title"], &format!("Question {}", index + 1));
        let options: Vec<Value> = field["options"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|option| {
                let label = text_or(&option["label"], &text_or(&option["value"], "Option"));
                json!({"label": label, "description": text_or(&option["description"], &label),
                    "value": option["value"]})
            })
            .collect();
        let mut question = json!({
            "id": field["key"],
            "header": header,
            "question": text_or(&field["description"], &header),
            "options": options,
            "multiSelect": kind == "multiselect",
            "allowCustomAnswer": field["custom"] == true || options.is_empty(),
        });
        if field["required"] == true
            || (kind == "multiselect" && field["minItems"].as_i64().unwrap_or(0) > 0)
        {
            question["required"] = json!(true);
        }
        questions.push(question);
    }
    Ok(questions)
}

/// `formAnswer`.
pub fn form_answer(form: &Value, answers: &Map<String, Value>) -> Value {
    let mut answer = Map::new();
    for field in form["fields"].as_array().into_iter().flatten() {
        let Some(key) = field["key"].as_str() else {
            continue;
        };
        let raw = answers.get(key).cloned().unwrap_or(Value::Null);
        let list = raw.is_array();
        let values: Vec<String> = match &raw {
            Value::Array(values) => values.clone(),
            other => vec![other.clone()],
        }
        .into_iter()
        .filter_map(|value| value.as_str().map(str::to_owned))
        .filter(|value| !value.trim().is_empty())
        .collect();
        if field["type"] == "multiselect" && (list || !values.is_empty()) {
            answer.insert(key.to_owned(), json!(values));
        } else if !values.is_empty() {
            answer.insert(key.to_owned(), json!(values.join(", ")));
        }
    }
    Value::Object(answer)
}

/// `textOf`.
pub fn text_of(content: &Value) -> String {
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|part| part["type"] == "text")
        .filter_map(|part| part["text"].as_str().filter(|text| !text.is_empty()))
        .collect::<Vec<_>>()
        .join("\n")
}

fn record_string(input: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        input[*key]
            .as_str()
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned)
    })
}

fn record_text(input: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| input[*key].as_str().map(str::to_owned))
}

fn record_number(input: &Value, keys: &[&str]) -> Option<Value> {
    keys.iter().find_map(|key| {
        input[*key]
            .as_f64()
            .filter(|n| n.is_finite())
            .map(|_| input[*key].clone())
    })
}

#[derive(PartialEq, Eq)]
enum ToolKind {
    Command,
    FileChange,
    FileSearch,
    WebSearch,
    Dynamic,
}

/// `openCodeToolProjectionKind`.
fn tool_kind(name: &str) -> ToolKind {
    if name.starts_with("mcp__") || super::acp_tools::t3_tool_id(name).is_some() {
        return ToolKind::Dynamic;
    }
    let normalized = name.to_lowercase();
    if normalized == "todowrite" {
        return ToolKind::Dynamic;
    }
    if normalized.contains("bash") || normalized.contains("shell") {
        return ToolKind::Command;
    }
    if normalized.contains("edit") || normalized.contains("write") || normalized.contains("patch") {
        return ToolKind::FileChange;
    }
    if normalized.contains("web") || normalized == "codesearch" || normalized == "code_search" {
        return ToolKind::WebSearch;
    }
    if normalized == "read" {
        return ToolKind::Dynamic;
    }
    if ["glob", "grep", "search", "lsp"]
        .iter()
        .any(|part| normalized.contains(part))
    {
        return ToolKind::FileSearch;
    }
    ToolKind::Dynamic
}

/// `openCodeCommandFailed`.
pub(super) fn command_failed(name: &str, metadata: &Value) -> bool {
    tool_kind(name) == ToolKind::Command
        && record_number(metadata, &["exit", "exitCode"])
            .and_then(|code| code.as_f64())
            .is_some_and(|code| code != 0.0)
}

/// `nativeReadOutput`: OpenCode's read envelope stripped.
fn native_read_output(output: &str) -> String {
    let header =
        regex::Regex::new(r"^<path>[^\r\n]+</path>\r?\n<type>(directory|file)</type>\r?\n")
            .expect("read header");
    let Some(captures) = header.captures(output) else {
        return output.to_owned();
    };
    let body = &output[captures[0].len()..];
    let envelope = if &captures[1] == "directory" {
        regex::Regex::new(r"^<entries>\r?\n([\s\S]*?)\r?\n</entries>(\r?\n|$)")
    } else {
        regex::Regex::new(r"^<content>(?:\r?\n)?([\s\S]*?)\r?\n</content>(\r?\n|$)")
    }
    .expect("read envelope");
    match envelope.captures(body) {
        Some(matched) => {
            let consumed = matched[0].len() - matched.get(2).map_or(0, |m| m.as_str().len());
            format!("{}{}", &matched[1], &body[consumed..])
        }
        None => output.to_owned(),
    }
}

fn search_preview(output: &str) -> String {
    let units: Vec<u16> = output.encode_utf16().collect();
    if units.len() <= SEARCH_PREVIEW_MAX_CHARS {
        return output.to_owned();
    }
    let mut end = SEARCH_PREVIEW_MAX_CHARS;
    if (0xD800..0xDC00).contains(&units[end - 1]) {
        end -= 1;
    }
    String::from_utf16_lossy(&units[..end])
}

/// `openCodeToolOutput`: the text, with the images among the files a tool returned.
pub(super) fn tool_output(output: Option<&str>, files: &[Value]) -> Option<Value> {
    const MAX_IMAGES: usize = 8;
    static IMAGE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^data:(image/(?:gif|jpeg|png|webp));base64,([a-z0-9+/]+={0,2})$")
            .expect("image data url")
    });
    let images = files
        .iter()
        .filter_map(|file| {
            let data = IMAGE.captures(file["url"].as_str().or_else(|| file["uri"].as_str())?)?;
            let mime = file["mime"].as_str()?.to_lowercase();
            (data[1].to_lowercase() == mime)
                .then(|| json!({"type": "image", "mimeType": mime, "data": &data[2]}))
        })
        .take(MAX_IMAGES)
        .collect::<Vec<_>>();
    if images.is_empty() {
        return output.map(|output| json!(output));
    }
    let mut content = Vec::with_capacity(images.len() + 1);
    if let Some(output) = output.filter(|output| !output.is_empty()) {
        content.push(json!({"type": "text", "text": output}));
    }
    content.extend(images);
    Some(json!({"content": content}))
}

/// `openCodeToolTurnItem` over an item base.
pub(super) fn tool_item(
    mut item: Map<String, Value>,
    name: &str,
    input: &Value,
    output: Option<&str>,
    files: &[Value],
    metadata: &Value,
) -> Value {
    let status_failed = item.get("status") == Some(&json!("failed"));
    match tool_kind(name) {
        ToolKind::Command => {
            item.insert("type".into(), json!("command_execution"));
            item.insert(
                "input".into(),
                json!(
                    record_string(input, &["command", "cmd"]).unwrap_or_else(|| stable_json(input))
                ),
            );
            if let Some(output) = output {
                item.insert("output".into(), json!(output));
            }
            if let Some(code) = record_number(metadata, &["exit", "exitCode"]) {
                item.insert("exitCode".into(), code);
            }
        }
        ToolKind::FileChange => {
            let old = record_text(input, &["oldString", "oldText"]);
            let new = record_text(input, &["newString", "content", "newText"]);
            let diff = record_string(metadata, &["diff", "patch"]).or_else(|| {
                output
                    .filter(|output| status_failed && !output.trim().is_empty())
                    .map(str::to_owned)
            });
            let files: Vec<Value> =
                if name == "apply_patch" {
                    metadata["files"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|file| {
                        let operation = record_string(file, &["type"])?.trim().to_owned();
                        let path = record_string(file, &["filePath"])?.trim().to_owned();
                        Some(match record_string(file, &["movePath"]).map(|p| p.trim().to_owned()) {
                            Some(moved) if !moved.is_empty() => {
                                json!({"operation": operation, "path": moved, "oldPath": path})
                            }
                            _ => json!({"operation": operation, "path": path}),
                        })
                    })
                    .collect()
                } else {
                    Vec::new()
                };
            let lone = files.len() == 1
                && matches!(files[0]["operation"].as_str(), Some("add" | "delete"));
            item.insert("type".into(), json!("file_change"));
            item.insert(
                "fileName".into(),
                json!(
                    record_string(input, &["filePath", "path", "file"])
                        .or_else(|| files
                            .first()
                            .and_then(|f| f["path"].as_str().map(str::to_owned)))
                        .unwrap_or_else(|| name.to_owned())
                ),
            );
            if let Some(old) = old {
                item.insert("oldStr".into(), json!(old));
            }
            if let Some(new) = new {
                item.insert("newStr".into(), json!(new));
            }
            if let Some(diff) = diff {
                item.insert("diffStr".into(), json!(diff));
            }
            if !lone && !files.is_empty() {
                item.insert("changes".into(), json!(files));
            }
        }
        ToolKind::FileSearch => {
            let query = record_string(input, &["pattern", "query"]);
            let path = record_string(input, &["path", "filePath"]);
            let pattern = query.clone().or_else(|| path.clone());
            let root = path
                .clone()
                .or_else(|| pattern.clone())
                .map(|root| root.trim().to_owned());
            let listing = name.to_lowercase().contains("glob");
            let title = if listing && query.is_some() {
                let mut data = json!({"globPattern": query});
                if let Some(path) = &path {
                    data["path"] = json!(path);
                }
                search_tool_label(&data, None)
            } else {
                search_tool_label(input, pattern.as_deref())
            };
            if let Some(title) = title {
                item.insert("title".into(), json!(title));
            }
            item.insert("type".into(), json!("file_search"));
            if let Some(pattern) = &pattern {
                item.insert("pattern".into(), json!(pattern));
            }
            if let (Some(output), Some(root)) = (output.filter(|o| !o.trim().is_empty()), root) {
                // Glob lists paths, and a file name like `rules:12:strict.ts` reads as a match.
                let matches = (!listing)
                    .then(|| super::acp_tools::parse_grep_output(output, &root, false))
                    .flatten();
                let results = matches.map_or_else(
                    || json!([{"fileName": root, "preview": search_preview(output)}]),
                    Value::Array,
                );
                item.insert("results".into(), results);
            }
        }
        ToolKind::WebSearch => {
            let pattern = record_string(input, &["query", "url", "pattern"]);
            let url = record_string(input, &["url"]).map(|url| url.trim().to_owned());
            item.insert("type".into(), json!("web_search"));
            if let Some(pattern) = pattern {
                item.insert("patterns".into(), json!([pattern]));
            }
            if let Some(output) = output.filter(|o| !o.trim().is_empty()) {
                let mut result = json!({"snippet": search_preview(output)});
                if let Some(url) = url {
                    result = json!({"url": url, "snippet": search_preview(output)});
                }
                item.insert("results".into(), json!([result]));
            }
        }
        ToolKind::Dynamic => {
            let read_path = record_string(input, &["filePath", "path", "file"]);
            let cleaned = if name == "read" {
                output.map(native_read_output)
            } else {
                output.map(str::to_owned)
            };
            if name.to_lowercase() == "read"
                && let Some(path) = read_path
            {
                item.insert("title".into(), json!(read_tool_label(&path)));
            }
            item.insert("type".into(), json!("dynamic_tool"));
            item.insert("toolName".into(), json!(name));
            item.insert("input".into(), input.clone());
            if let Some(output) = tool_output(cleaned.as_deref(), files) {
                item.insert("output".into(), output);
            }
        }
    }
    Value::Object(item)
}

pub struct Ctx {
    pub thread_id: String,
    /// The run the turn belongs to; a subagent's turn has none.
    pub run_id: Option<String>,
    /// The run every event is recorded under: the turn's own, or for a subagent the root run's.
    pub event_run_id: String,
    /// Prefixes tool ids, since a model can repeat its parent's ids in a subagent.
    pub scope: String,
    pub root_node_id: String,
    pub provider_thread_id: String,
    pub instance_id: String,
    pub session_id: String,
}

struct Text {
    started_at: String,
    text: String,
    kind: &'static str,
    block: Value,
}

struct Tool {
    name: String,
    input: Value,
    started_at: String,
}

/// The call of a shell that outlived its tool.
#[derive(Clone)]
pub struct ShellTool {
    pub name: String,
    pub input: Value,
    pub started_at: String,
}

impl ShellTool {
    pub fn command(&self) -> String {
        record_string(&self.input, &["command"]).unwrap_or_else(|| "Shell command".to_owned())
    }
}

/// A call that started a background image (`experimental_image_generate`).
pub(super) struct ImageLaunch {
    pub(super) job_id: String,
    pub(super) tool_id: String,
    pub(super) tool: ShellTool,
    pub(super) path: String,
    pub(super) model: String,
    pub(super) output: String,
    pub(super) metadata: Value,
    pub(super) files: Vec<Value>,
}

/// The files among what a tool returned.
fn files_of(content: &Value) -> Vec<Value> {
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|part| part["type"] == "file")
        .cloned()
        .collect()
}

struct Retry {
    retry: Value,
    failure: Value,
    started_at: String,
}

/// A request the turn showed (`PendingRequest`).
#[derive(Clone)]
pub struct Pending {
    /// The OpenCode session that asked, which can be a subagent's.
    pub session_id: String,
    /// The turn that shows the request.
    pub turn: u64,
    pub request: Value,
    pub item: Value,
    pub node: Value,
    pub native_type: &'static str,
    pub native_id: String,
    pub action: String,
    pub resources: Vec<String>,
    pub save: Vec<String>,
    pub form: Value,
    pub answering: bool,
}

/// `ActiveTurn`.
pub struct OcTurn {
    pub ctx: Ctx,
    pub provider_turn: Value,
    ordinals: HashMap<String, i64>,
    next_ordinal: i64,
    texts: Vec<(String, Text)>,
    tools: Vec<(String, Tool)>,
    /// Images that began since the session last took them over.
    pub(super) image_launches: Vec<ImageLaunch>,
    usage: [i64; 5],
    steps: i64,
    started_steps: i64,
    models: Vec<String>,
    last_step: Option<Value>,
    retry: Option<Retry>,
    pub interrupted: bool,
    /// Set until the prompt request goes out (`unsent`).
    pub unsent: bool,
    pub window: Option<i64>,
    stored_nodes: HashMap<String, Value>,
    todo_plan_id: Option<String>,
    /// The plan as last stored, which times the next one's steps.
    todo_plan: Option<Value>,
    todo_started: Option<String>,
    /// The last assistant text this turn completed.
    pub answer: Option<String>,
    /// The completed text no tool has followed yet: its block, text and start.
    closing: Option<(Value, String, String)>,
    compaction: Option<(String, String)>,
    compactions: i64,
    pub used_subagents: bool,
    /// A reconnect dropped events, so steps may have ended unseen.
    pub missed_events: bool,
}

/// The plan steps of OpenCode's todos. Plan steps have no cancelled status, and a cancelled todo
/// is not outstanding work, so it is dropped.
pub(super) fn todo_steps(native_id: &str, todos: &Value) -> Vec<Value> {
    todos
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter(|(_, todo)| todo["status"] != "cancelled")
        .map(|(index, todo)| {
            let text = todo["content"].as_str().unwrap_or_default().trim();
            json!({
                "id": format!("{native_id}:{}", index + 1),
                "text": if text.is_empty() { format!("Todo {}", index + 1) } else { text.to_owned() },
                "status": match todo["status"].as_str() {
                    Some("completed") => "completed",
                    Some("in_progress") => "running",
                    _ => "pending",
                },
            })
        })
        .collect()
}

impl OcTurn {
    pub fn new(ctx: Ctx, provider_turn: Value, window: Option<i64>) -> Self {
        let ordinal = provider_turn["ordinal"].as_i64().unwrap_or(1);
        Self {
            ctx,
            provider_turn,
            ordinals: HashMap::new(),
            next_ordinal: ordinal * 100 + 1,
            texts: Vec::new(),
            tools: Vec::new(),
            image_launches: Vec::new(),
            usage: [0; 5],
            steps: 0,
            started_steps: 0,
            models: Vec::new(),
            last_step: None,
            retry: None,
            interrupted: false,
            unsent: true,
            window,
            stored_nodes: HashMap::new(),
            todo_plan_id: None,
            todo_plan: None,
            todo_started: None,
            answer: None,
            closing: None,
            compaction: None,
            compactions: 0,
            used_subagents: false,
            missed_events: false,
        }
    }

    pub fn provider_turn_id(&self) -> String {
        self.provider_turn["id"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    pub fn event(&self, kind: &'static str, node_id: &str, payload: Value) -> Event {
        Event::new(&self.ctx.thread_id, kind, &now_iso(), payload)
            .run(Some(&self.ctx.event_run_id))
            .node(Some(node_id))
            .driver(Some(DRIVER))
            .instance(Some(&self.ctx.instance_id))
    }

    /// The ingestor drops a node identical to the stored one.
    pub fn stored(&mut self, events: Vec<Event>) -> Vec<Event> {
        events
            .into_iter()
            .filter(|event| {
                if event.kind != "node.updated" {
                    return true;
                }
                let id = event.payload["id"].as_str().unwrap_or_default().to_owned();
                if self.stored_nodes.get(&id) == Some(&event.payload) {
                    return false;
                }
                self.stored_nodes.insert(id, event.payload.clone());
                true
            })
            .collect()
    }

    /// A child turn's items count from 1, not from its place in a thread's runs.
    pub fn start_items_at(&mut self, ordinal: i64) {
        self.next_ordinal = ordinal;
    }

    pub fn has_ordinal(&self, native_id: &str) -> bool {
        self.ordinals.contains_key(native_id)
    }

    /// `ordinalOf`.
    pub fn ordinal_of(&mut self, native_id: &str) -> i64 {
        if let Some(known) = self.ordinals.get(native_id) {
            return *known;
        }
        let next = self.next_ordinal;
        self.next_ordinal += 1;
        self.ordinals.insert(native_id.to_owned(), next);
        next
    }

    pub fn running_event(&self) -> Event {
        self.event(
            "provider-turn.updated",
            &self.ctx.root_node_id,
            self.provider_turn.clone(),
        )
    }

    pub fn node(
        &self,
        native_id: &str,
        kind: &str,
        status: &str,
        started_at: &str,
        completed_at: Option<&str>,
    ) -> Event {
        let id = ids::provider_node(DRIVER, native_id);
        self.event(
            "node.updated",
            &id.clone(),
            json!({
                "id": id,
                "threadId": self.ctx.thread_id,
                "runId": self.ctx.run_id,
                "parentNodeId": self.ctx.root_node_id,
                "rootNodeId": self.ctx.root_node_id,
                "kind": kind,
                "status": status,
                "countsForRun": false,
                "providerThreadId": self.ctx.provider_thread_id,
                "providerTurnId": self.provider_turn_id(),
                "nativeItemRef": native_ref(native_id, "strong"),
                "runtimeRequestId": null,
                "checkpointScopeId": null,
                "startedAt": started_at,
                "completedAt": completed_at,
            }),
        )
    }

    /// `itemBase`.
    pub(super) fn item_base(
        &mut self,
        native_id: &str,
        status: &str,
        started_at: &str,
        completed_at: Option<&str>,
        updated_at: &str,
    ) -> Map<String, Value> {
        let ordinal = self.ordinal_of(native_id);
        let mut item = Map::new();
        item.insert(
            "id".into(),
            json!(ids::provider_turn_item(DRIVER, native_id)),
        );
        item.insert("threadId".into(), json!(self.ctx.thread_id));
        item.insert("runId".into(), json!(self.ctx.run_id));
        item.insert(
            "nodeId".into(),
            json!(ids::provider_node(DRIVER, native_id)),
        );
        item.insert(
            "providerThreadId".into(),
            json!(self.ctx.provider_thread_id),
        );
        item.insert("providerTurnId".into(), json!(self.provider_turn_id()));
        item.insert("nativeItemRef".into(), native_ref(native_id, "strong"));
        item.insert("parentItemId".into(), Value::Null);
        item.insert("ordinal".into(), json!(ordinal));
        item.insert("status".into(), json!(status));
        item.insert("title".into(), Value::Null);
        item.insert("startedAt".into(), json!(started_at));
        item.insert("completedAt".into(), json!(completed_at));
        item.insert("updatedAt".into(), json!(updated_at));
        item
    }

    /// `emitText`.
    fn emit_text(
        &mut self,
        data: &Value,
        kind: &'static str,
        delta: Option<&str>,
        full: Option<&str>,
        completed: bool,
        phase: Option<&str>,
    ) -> Vec<Event> {
        let native_id = format!(
            "{}:{kind}:{}",
            data["assistantMessageID"].as_str().unwrap_or_default(),
            super::cursor_adapter::number(&data["ordinal"])
        );
        let now = now_iso();
        let position = self.texts.iter().position(|(id, _)| *id == native_id);
        let mut entry = match position {
            Some(index) => self.texts.remove(index).1,
            None => Text {
                started_at: now.clone(),
                text: String::new(),
                kind,
                block: data.clone(),
            },
        };
        if let Some(delta) = delta {
            entry.text.push_str(delta);
        } else if let Some(full) = full {
            entry.text = full.to_owned();
        }
        let text = entry.text.clone();
        let started_at = entry.started_at.clone();
        if !completed {
            match position {
                Some(index) => self.texts.insert(index, (native_id.clone(), entry)),
                None => self.texts.push((native_id.clone(), entry)),
            }
        }
        if text.is_empty() {
            return Vec::new();
        }
        if completed && kind == "text" {
            self.answer = Some(text.clone());
            self.closing = Some((data.clone(), text.clone(), started_at.clone()));
        }
        let status = if completed { "completed" } else { "running" };
        let completed_at = completed.then(|| now.clone());
        let node_kind = if kind == "text" {
            "assistant_message"
        } else {
            "reasoning"
        };
        let mut events = vec![self.node(
            &native_id,
            node_kind,
            status,
            &started_at,
            completed_at.as_deref(),
        )];
        let mut item = self.item_base(
            &native_id,
            status,
            &started_at,
            completed_at.as_deref(),
            &now,
        );
        let node_id = ids::provider_node(DRIVER, &native_id);
        if kind == "reasoning" {
            item.insert("type".into(), json!("reasoning"));
            item.insert("text".into(), json!(text));
            item.insert("streaming".into(), json!(!completed));
            events.push(self.event("turn-item.updated", &node_id, Value::Object(item)));
            return events;
        }
        let message_id = ids::provider_message(DRIVER, &native_id);
        events.push(self.event(
            "message.updated",
            &node_id,
            json!({
                "createdBy": "agent",
                "creationSource": "provider",
                "id": message_id,
                "threadId": self.ctx.thread_id,
                "runId": self.ctx.run_id,
                "nodeId": node_id,
                "role": "assistant",
                "text": text,
                "attachments": [],
                "streaming": !completed,
                "createdAt": started_at,
                "updatedAt": now,
            }),
        ));
        item.insert("type".into(), json!("assistant_message"));
        item.insert("messageId".into(), json!(message_id));
        item.insert("text".into(), json!(text));
        item.insert("streaming".into(), json!(!completed));
        if let Some(phase) = phase {
            item.insert("phase".into(), json!(phase));
        }
        events.push(self.event("turn-item.updated", &node_id, Value::Object(item)));
        events
    }

    fn tool_index(&self, id: &str) -> Option<usize> {
        self.tools.iter().position(|(tool, _)| tool == id)
    }

    pub fn plan_id(&mut self) -> String {
        self.todo_plan_id
            .get_or_insert_with(|| {
                let run = self.ctx.run_id.as_deref().unwrap_or_default();
                ids::plan(&self.ctx.thread_id, DRIVER, run)
            })
            .clone()
    }

    pub fn timed_plan(&mut self, plan: &Value) -> Value {
        let timed = with_plan_step_durations(plan, self.todo_plan.as_ref(), &now_iso());
        self.todo_plan = Some(timed.clone());
        timed
    }

    /// `emitTodo`.
    fn emit_todo(&mut self, todos: &Value) -> Vec<Event> {
        let plan_id = self.plan_id();
        let native_id = format!("{}:todo:{}", self.ctx.session_id, self.provider_turn_id());
        let now = now_iso();
        let started_at = self.todo_started.get_or_insert_with(|| now.clone()).clone();
        let steps = todo_steps(&native_id, todos);
        let mut item = self.item_base(&native_id, "completed", &started_at, Some(&now), &now);
        let node_id = ids::provider_node(DRIVER, &native_id);
        let mut events = vec![self.node(
            &native_id,
            "todo_list",
            "completed",
            &started_at,
            Some(&now),
        )];
        let all_done = steps.iter().all(|step| step["status"] == "completed");
        let plan = self.timed_plan(
            &json!({"id": plan_id, "threadId": self.ctx.thread_id, "runId": self.ctx.run_id,
                "nodeId": node_id, "kind": "todo_list",
                "status": if all_done { "completed" } else { "active" }, "steps": steps}),
        );
        events.push(self.event("plan.updated", &node_id, plan));
        item.insert("type".into(), json!("todo_list"));
        item.insert("title".into(), json!("Todo list"));
        item.insert("planId".into(), json!(plan_id));
        item.insert("steps".into(), json!(steps));
        events.push(self.event("turn-item.updated", &node_id, Value::Object(item)));
        events
    }

    /// `emitTool`.
    fn emit_tool(
        &mut self,
        id: &str,
        status: &str,
        output: Option<&str>,
        files: &[Value],
        metadata: &Value,
        native_task: Option<&str>,
    ) -> Vec<Event> {
        let Some(index) = self.tool_index(id) else {
            return Vec::new();
        };
        let name = self.tools[index].1.name.clone();
        if name == "todowrite" {
            if status == "running" {
                return Vec::new();
            }
            if status == "completed" && metadata["todos"].is_array() {
                return self.emit_todo(&metadata["todos"].clone());
            }
        }
        let now = now_iso();
        let started_at = self.tools[index].1.started_at.clone();
        let completed_at = (status != "running").then(|| now.clone());
        let settled = if status == "completed" && command_failed(&name, metadata) {
            "failed"
        } else {
            status
        };
        let native_id = format!("{}{id}", self.ctx.scope);
        let mut events = vec![self.node(
            &native_id,
            "tool_call",
            settled,
            &started_at,
            completed_at.as_deref(),
        )];
        let input = self.tools[index].1.input.clone();
        let mut base = self.item_base(
            &native_id,
            settled,
            &started_at,
            completed_at.as_deref(),
            &now,
        );
        if let Some(task) = native_task {
            base.insert("nativeItemRef".into(), native_ref(task, "strong"));
        }
        let completed_metadata = if status == "completed" || native_task.is_some() {
            metadata
        } else {
            &Value::Null
        };
        let item = tool_item(base, &name, &input, output, files, completed_metadata);
        events.push(self.event(
            "turn-item.updated",
            &ids::provider_node(DRIVER, &native_id),
            item,
        ));
        events
    }

    /// `emitShell` for a shell its tool left running: the tool's row under the shell's id.
    pub fn emit_shell(
        &mut self,
        tool_id: &str,
        tool: &ShellTool,
        shell_id: &str,
        status: &str,
        output: &str,
        exit: Option<i64>,
    ) -> Vec<Event> {
        let mut metadata = json!({"shellID": shell_id});
        if let Some(exit) = exit {
            metadata["exit"] = json!(exit);
        }
        self.emit_detached(
            tool_id,
            tool,
            status,
            Some(output),
            &[],
            &metadata,
            Some(shell_id),
        )
    }

    /// The item of a call whose work outlives it.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_detached(
        &mut self,
        tool_id: &str,
        tool: &ShellTool,
        status: &str,
        output: Option<&str>,
        files: &[Value],
        metadata: &Value,
        native_task: Option<&str>,
    ) -> Vec<Event> {
        self.tools.push((
            tool_id.to_owned(),
            Tool {
                name: tool.name.clone(),
                input: tool.input.clone(),
                started_at: tool.started_at.clone(),
            },
        ));
        let events = self.emit_tool(tool_id, status, output, files, metadata, native_task);
        self.tools.retain(|(id, _)| id != tool_id);
        self.stored(events)
    }

    /// Ends a call: its item, or the start of a background image.
    fn complete_tool(&mut self, id: &str, content: &Value, metadata: &Value) -> Vec<Event> {
        let output = text_of(content);
        let files = files_of(content);
        let job = self
            .tool_index(id)
            .filter(|index| self.tools[*index].1.name == "experimental_image_generate")
            .and_then(|index| {
                let text = |key: &str| metadata[key].as_str().map(str::to_owned);
                Some((index, text("jobID")?, text("path")?, text("model")?))
            });
        let Some((index, job_id, path, model)) = job else {
            let events = self.emit_tool(id, "completed", Some(&output), &files, metadata, None);
            self.tools.retain(|(tool, _)| tool != id);
            return events;
        };
        let tool = self.tools.remove(index).1;
        self.image_launches.push(ImageLaunch {
            job_id,
            tool_id: id.to_owned(),
            tool: ShellTool {
                name: tool.name,
                input: tool.input,
                started_at: tool.started_at,
            },
            path,
            model,
            output,
            metadata: metadata.clone(),
            files,
        });
        Vec::new()
    }

    /// The call of a tool still open, for the shell it leaves running.
    pub fn take_shell_tool(&mut self, id: &str) -> Option<ShellTool> {
        let index = self
            .tool_index(id)
            .filter(|index| self.tools[*index].1.name == "shell")?;
        let tool = self.tools.remove(index).1;
        Some(ShellTool {
            name: tool.name,
            input: tool.input,
            started_at: tool.started_at,
        })
    }

    /// `emitDeliveredReport`: the text a report follows is marked final so the reply cannot fold
    /// it away, then the report shows as a notification.
    pub fn delivered_report(&mut self, inbox_id: &str, notification: &Value) -> Vec<Event> {
        let mut events = Vec::new();
        if let Some((block, text, started_at)) = self.closing.take() {
            let native_id = format!(
                "{}:text:{}",
                block["assistantMessageID"].as_str().unwrap_or_default(),
                super::cursor_adapter::number(&block["ordinal"])
            );
            self.texts.push((
                native_id,
                Text {
                    started_at,
                    text: text.clone(),
                    kind: "text",
                    block: block.clone(),
                },
            ));
            events.extend(self.emit_text(
                &block,
                "text",
                None,
                Some(&text),
                true,
                Some("final_answer"),
            ));
            self.closing = None;
        }
        let now = now_iso();
        let mut item = self.item_base(inbox_id, "completed", &now, Some(&now), &now);
        item.insert("nodeId".into(), json!(self.ctx.root_node_id));
        item.insert("type".into(), json!("notification"));
        if let Value::Object(fields) = notification {
            item.extend(fields.clone());
        }
        let root = self.ctx.root_node_id.clone();
        events.push(self.event("turn-item.updated", &root, Value::Object(item)));
        self.stored(events)
    }

    /// `emitExternalPrompt`: a prompt another OpenCode client sent into this turn.
    pub fn external_prompt(&mut self, inbox_id: &str, text: &str) -> Vec<Event> {
        let now = now_iso();
        let root = self.ctx.root_node_id.clone();
        let message_id = ids::provider_message(DRIVER, inbox_id);
        let mut item = self.item_base(inbox_id, "completed", &now, Some(&now), &now);
        for (key, value) in [
            ("nodeId", json!(root)),
            ("createdBy", json!("user")),
            ("creationSource", json!("provider")),
            ("type", json!("user_message")),
            ("messageId", json!(message_id)),
            ("inputIntent", json!("turn_start")),
            ("text", json!(text)),
            ("attachments", json!([])),
        ] {
            item.insert(key.into(), value);
        }
        vec![
            self.event(
                "message.updated",
                &root,
                json!({
                    "createdBy": "user",
                    "creationSource": "provider",
                    "id": message_id,
                    "threadId": self.ctx.thread_id,
                    "runId": self.ctx.run_id,
                    "nodeId": root,
                    "role": "user",
                    "text": text,
                    "attachments": [],
                    "streaming": false,
                    "createdAt": now,
                    "updatedAt": now,
                }),
            ),
            self.event("turn-item.updated", &root, Value::Object(item)),
        ]
    }

    /// `emitCompaction`.
    pub fn compaction_item(&mut self, status: &str, summary: Option<&str>) -> Vec<Event> {
        let Some((native_id, started_at)) = self.compaction.clone() else {
            return Vec::new();
        };
        let now = now_iso();
        let completed_at = (status != "running").then_some(now.as_str());
        let mut item = self.item_base(&native_id, status, &started_at, completed_at, &now);
        let root = self.ctx.root_node_id.clone();
        item.insert("nodeId".into(), json!(root));
        item.insert("type".into(), json!("compaction"));
        item.insert("driver".into(), json!(DRIVER));
        item.insert(
            "title".into(),
            json!(match status {
                "running" => "Compacting context",
                "completed" => "Context compacted",
                "failed" => "Compaction failed",
                _ => "Compaction interrupted",
            }),
        );
        if let Some(summary) = summary.filter(|summary| !summary.is_empty()) {
            item.insert("summary".into(), json!(summary));
        }
        if status == "completed" {
            // The step before it would otherwise settle the turn as its newest usage.
            self.last_step = None;
        }
        if status != "running" {
            self.compaction = None;
        }
        vec![self.event("turn-item.updated", &root, Value::Object(item))]
    }

    /// OpenCode sends nothing when a retry goes through; the provider's first output marks it.
    pub fn recovered(&mut self, kind: &str) -> Vec<Event> {
        if self.retry.is_none()
            || !matches!(
                kind,
                "session.text.started" | "session.reasoning.started" | "session.tool.input.started"
            )
        {
            return Vec::new();
        }
        let events = self.retry_item("completed", None);
        self.retry = None;
        events
    }

    fn retry_item(&mut self, status: &str, failure: Option<&Value>) -> Vec<Event> {
        let Some(retry) = &self.retry else {
            return Vec::new();
        };
        let (retry_value, base_failure, started_at) = (
            retry.retry.clone(),
            retry.failure.clone(),
            retry.started_at.clone(),
        );
        let failure = failure.cloned().unwrap_or(base_failure);
        let native = format!("terminal-failure:{}", self.provider_turn_id());
        let ordinal = self.ordinal_of(&native);
        let title = match status {
            "completed" => "Provider recovered",
            "failed" if failure["class"] == "usage_limit" => "Usage limit reached",
            "failed" => "Provider error",
            "interrupted" | "cancelled" => "Provider retry stopped",
            _ => "Provider retry",
        };
        let now = now_iso();
        vec![self.event(
            "turn-item.updated",
            &self.ctx.root_node_id,
            json!({
                "id": ids::provider_turn_item(DRIVER, &native),
                "threadId": self.ctx.thread_id,
                "runId": self.ctx.run_id,
                "nodeId": self.ctx.root_node_id,
                "providerThreadId": self.ctx.provider_thread_id,
                "providerTurnId": self.provider_turn_id(),
                "nativeItemRef": null,
                "parentItemId": null,
                "ordinal": ordinal,
                "status": status,
                "title": title,
                "startedAt": started_at,
                "completedAt": if status == "running" { Value::Null } else { json!(now) },
                "updatedAt": now,
                "type": "error",
                "failure": failure,
                "retry": retry_value,
            }),
        )]
    }

    fn step_usage(&self, tokens: &Value, at: &str) -> Value {
        let n = |value: &Value| value.as_i64().unwrap_or(0);
        let input = n(&tokens["input"]);
        let read = n(&tokens["cache"]["read"]);
        let write = n(&tokens["cache"]["write"]);
        let output = n(&tokens["output"]);
        json!({
            "usedTokens": input + read + write + output,
            "maxTokens": self.window,
            "inputTokens": input + read + write,
            "cachedInputTokens": read,
            "outputTokens": output,
            "reasoningOutputTokens": n(&tokens["reasoning"]),
            "updatedAt": at,
        })
    }

    /// `onTurnEvent` for everything but the execution's end.
    pub fn on_event(&mut self, event: &Value) -> Vec<Event> {
        let kind = event["type"].as_str().unwrap_or_default();
        let data = &event["data"];
        let mut events = self.recovered(kind);
        match kind {
            "session.text.started"
            | "session.reasoning.started"
            | "session.text.delta"
            | "session.reasoning.delta"
            | "session.text.ended"
            | "session.reasoning.ended" => {
                let text_kind = if kind.starts_with("session.text.") {
                    "text"
                } else {
                    "reasoning"
                };
                let completed = data.get("text").is_some();
                events.extend(self.emit_text(
                    data,
                    text_kind,
                    data["delta"].as_str(),
                    data["text"].as_str(),
                    completed,
                    None,
                ));
            }
            "session.tool.input.started" => {
                self.closing = None;
                let name = data["name"].as_str().unwrap_or_default();
                if name == "question" || name == "subagent" {
                    return self.stored(events);
                }
                let id = data["id"].as_str().unwrap_or_default().to_owned();
                self.tools.push((
                    id.clone(),
                    Tool {
                        name: name.to_owned(),
                        input: json!({}),
                        started_at: now_iso(),
                    },
                ));
                events.extend(self.emit_tool(&id, "running", None, &[], &Value::Null, None));
            }
            "session.tool.called" => {
                let id = data["id"].as_str().unwrap_or_default().to_owned();
                if let Some(index) = self.tool_index(&id) {
                    self.tools[index].1.input = data["input"].clone();
                }
                events.extend(self.emit_tool(&id, "running", None, &[], &Value::Null, None));
            }
            "session.tool.success" => {
                let id = data["id"].as_str().unwrap_or_default().to_owned();
                events.extend(self.complete_tool(&id, &data["content"], &data["metadata"]));
            }
            "session.tool.failed" => {
                let id = data["id"].as_str().unwrap_or_default().to_owned();
                let status = if data["error"]["type"] == "aborted" {
                    "interrupted"
                } else {
                    "failed"
                };
                let message = data["error"]["message"].as_str().map(str::to_owned);
                events.extend(self.emit_tool(
                    &id,
                    status,
                    message.as_deref(),
                    &[],
                    &data["metadata"],
                    None,
                ));
                if let Some(index) = self.tool_index(&id) {
                    self.tools.remove(index);
                }
            }
            "session.compaction.started" => {
                let native_id = format!(
                    "{}:compaction:{}",
                    self.provider_turn_id(),
                    self.compactions
                );
                self.compactions += 1;
                self.compaction = Some((native_id, now_iso()));
                events.extend(self.compaction_item("running", None));
            }
            "session.compaction.ended" => {
                events.extend(self.compaction_item("completed", data["text"].as_str()));
            }
            "session.compaction.failed" => events.extend(self.compaction_item("failed", None)),
            "session.step.started" => {
                self.started_steps += 1;
                let model = format!(
                    "{}/{}",
                    data["model"]["providerID"].as_str().unwrap_or_default(),
                    data["model"]["id"].as_str().unwrap_or_default()
                );
                if !self.models.contains(&model) {
                    self.models.push(model);
                }
            }
            "session.step.ended" | "session.step.failed" => {
                let tokens = &data["tokens"];
                if tokens.is_object() {
                    let n = |value: &Value| value.as_i64().unwrap_or(0);
                    let (input, read, write) = (
                        n(&tokens["input"]),
                        n(&tokens["cache"]["read"]),
                        n(&tokens["cache"]["write"]),
                    );
                    let (output, reasoning) = (n(&tokens["output"]), n(&tokens["reasoning"]));
                    self.steps += 1;
                    self.last_step = Some(tokens.clone());
                    self.usage[0] += input + read + write;
                    self.usage[1] += read;
                    self.usage[2] += write;
                    self.usage[3] += output + reasoning;
                    self.usage[4] += reasoning;
                    let mut turn = self.provider_turn.clone();
                    turn["tokenUsage"] = self.step_usage(tokens, &now_iso());
                    events.push(self.event("provider-turn.updated", &self.ctx.root_node_id, turn));
                }
            }
            "session.retry.scheduled" => {
                let delay =
                    data["at"].as_f64().unwrap_or(0.0) - event["created"].as_f64().unwrap_or(0.0);
                let attempt = data["attempt"].as_i64().unwrap_or(1);
                let started_at = self
                    .retry
                    .as_ref()
                    .map_or_else(now_iso, |retry| retry.started_at.clone());
                self.retry = Some(Retry {
                    retry: json!({"attempt": (attempt - 1).max(1), "maxAttempts": null,
                        "retryDelayMs": delay.trunc().max(0.0) as i64}),
                    failure: error_failure(&data["error"], Some(true)),
                    started_at,
                });
                events.extend(self.retry_item("running", None));
            }
            _ => {}
        }
        self.stored(events)
    }

    /// `backfill`'s retry: the newest assistant message says whether one is pending or went through.
    pub fn backfill_retry(&mut self, assistant: &Value, now_ms: f64) -> Vec<Event> {
        let retry = &assistant["retry"];
        if retry.is_object() {
            let attempt = retry["attempt"].as_i64().unwrap_or(1);
            let delay = retry["at"].as_f64().unwrap_or(now_ms) - now_ms;
            let started_at = self
                .retry
                .as_ref()
                .map_or_else(now_iso, |retry| retry.started_at.clone());
            self.retry = Some(Retry {
                retry: json!({"attempt": (attempt - 1).max(1), "maxAttempts": null,
                    "retryDelayMs": delay.trunc().max(0.0) as i64}),
                failure: error_failure(&retry["error"], Some(true)),
                started_at,
            });
            return self.retry_item("running", None);
        }
        let answered = assistant["error"].is_null()
            && assistant["content"]
                .as_array()
                .is_some_and(|content| !content.is_empty());
        if self.retry.is_none() || !answered {
            return Vec::new();
        }
        let events = self.retry_item("completed", None);
        self.retry = None;
        events
    }

    /// `backfill` for one assistant message of the history a reconnect reads.
    pub fn backfill_message(&mut self, message: &Value) -> Vec<Event> {
        let mut events = Vec::new();
        let content = message["content"].as_array().cloned().unwrap_or_default();
        let (mut texts, mut reasonings) = (0, 0);
        for (index, part) in content.iter().enumerate() {
            let kind = match part["type"].as_str() {
                Some("text") => "text",
                Some("reasoning") => "reasoning",
                Some("tool") => {
                    events.extend(self.backfill_tool(part));
                    continue;
                }
                _ => continue,
            };
            let count = if kind == "text" {
                &mut texts
            } else {
                &mut reasonings
            };
            let block = json!({"assistantMessageID": message["id"], "ordinal": *count});
            *count += 1;
            let saved = part["text"].as_str().unwrap_or_default();
            // OpenCode saves a block's text only when the block ends, so the last block of a
            // response still streaming stays open and keeps the text that already arrived.
            let open = message["time"]["streamed"].is_null() && index + 1 == content.len();
            let native_id = format!(
                "{}:{kind}:{}",
                message["id"].as_str().unwrap_or_default(),
                super::cursor_adapter::number(&block["ordinal"])
            );
            let arrived = self
                .texts
                .iter()
                .find(|(id, _)| *id == native_id)
                .map(|(_, text)| text.text.clone())
                .unwrap_or_default();
            let text = if open && !saved.starts_with(arrived.as_str()) {
                arrived
            } else {
                saved.to_owned()
            };
            events.extend(self.emit_text(&block, kind, None, Some(&text), !open, None));
        }
        self.stored(events)
    }

    fn backfill_tool(&mut self, part: &Value) -> Vec<Event> {
        self.closing = None;
        let id = part["id"].as_str().unwrap_or_default().to_owned();
        if self.tool_index(&id).is_none() {
            self.tools.push((
                id.clone(),
                Tool {
                    name: part["name"].as_str().unwrap_or_default().to_owned(),
                    input: json!({}),
                    started_at: now_iso(),
                },
            ));
        }
        let state = &part["state"];
        if state["input"].is_object()
            && let Some(index) = self.tool_index(&id)
        {
            self.tools[index].1.input = state["input"].clone();
        }
        let message = match state["status"].as_str() {
            Some("completed") => {
                return self.complete_tool(&id, &state["content"], &state["metadata"]);
            }
            Some("error") => state["error"]["message"].as_str(),
            _ => return self.emit_tool(&id, "running", None, &[], &Value::Null, None),
        };
        let events = self.emit_tool(&id, "failed", message, &[], &state["metadata"], None);
        self.tools.retain(|(tool, _)| *tool != id);
        events
    }

    /// `turnTokenUsage`.
    fn turn_token_usage(&self, status: &str) -> Value {
        let models =
            (!self.models.is_empty() && !self.missed_events && self.steps <= self.started_steps)
                .then(|| json!(self.models));
        let mut usage = Map::new();
        if self.steps == 0 {
            usage.insert("usageScope".into(), json!("main_agent"));
            usage.insert("usageStatus".into(), json!("unavailable"));
            usage.insert("hasSubagents".into(), json!(self.used_subagents));
            if let Some(models) = models {
                usage.insert("models".into(), models);
            }
            return Value::Object(usage);
        }
        if let Some(models) = models {
            usage.insert("models".into(), models);
        }
        usage.insert("usageScope".into(), json!("main_agent"));
        let complete =
            status == "completed" && !self.missed_events && self.steps >= self.started_steps;
        usage.insert(
            "usageStatus".into(),
            json!(if complete { "complete" } else { "partial" }),
        );
        usage.insert("inputTokens".into(), json!(self.usage[0]));
        usage.insert("cachedInputTokens".into(), json!(self.usage[1]));
        usage.insert("cacheCreationTokens".into(), json!(self.usage[2]));
        usage.insert("outputTokens".into(), json!(self.usage[3]));
        usage.insert("reasoningTokens".into(), json!(self.usage[4]));
        usage.insert("hasSubagents".into(), json!(self.used_subagents));
        Value::Object(usage)
    }

    /// `finishTurn`: open texts and tools close with the turn.
    pub fn close_items(&mut self, status: &str) -> Vec<Event> {
        let mut events = Vec::new();
        for (_, text) in std::mem::take(&mut self.texts) {
            let (block, kind, full) = (text.block.clone(), text.kind, text.text.clone());
            self.texts.push((
                format!(
                    "{}:{kind}:{}",
                    block["assistantMessageID"].as_str().unwrap_or_default(),
                    super::cursor_adapter::number(&block["ordinal"])
                ),
                text,
            ));
            events.extend(self.emit_text(&block, kind, None, Some(&full), true, None));
        }
        let tool_status = if status == "completed" {
            "completed"
        } else {
            "interrupted"
        };
        let ids: Vec<String> = self.tools.iter().map(|(id, _)| id.clone()).collect();
        for id in ids {
            events.extend(self.emit_tool(&id, tool_status, None, &[], &Value::Null, None));
        }
        self.tools.clear();
        self.stored(events)
    }

    /// `finishTurn`: the compaction and retry rows settle and the provider turn reaches its
    /// terminal status.
    pub fn settle(
        &mut self,
        status: &str,
        failure: Option<&Value>,
        prompt_dropped: bool,
    ) -> Vec<Event> {
        let last_step = self.last_step.clone();
        let mut events = self.compaction_item(
            if status == "failed" {
                "failed"
            } else {
                "interrupted"
            },
            None,
        );
        events.extend(self.retry_item(status, failure));
        let completed_at = now_iso();
        let mut turn = self.provider_turn.clone();
        turn["status"] = json!(status);
        turn["completedAt"] = json!(completed_at);
        if prompt_dropped {
            turn["promptDropped"] = json!(true);
        }
        turn["turnTokenUsage"] = self.turn_token_usage(status);
        if let Some(step) = last_step {
            turn["tokenUsage"] = self.step_usage(&step, &completed_at);
        }
        self.provider_turn = turn.clone();
        events.push(self.event("provider-turn.updated", &self.ctx.root_node_id, turn));
        events
    }

    /// The failure row the orchestrator writes for a failed turn (`makeProviderFailureTurnItem`).
    pub fn failure_item(&mut self, failure: &Value) -> Event {
        let native = format!("terminal-failure:{}", self.provider_turn_id());
        let ordinal = self.ordinal_of(&native);
        let now = now_iso();
        let mut item = json!({
            "id": ids::provider_turn_item(DRIVER, &native),
            "threadId": self.ctx.thread_id,
            "runId": self.ctx.run_id,
            "nodeId": self.ctx.root_node_id,
            "providerThreadId": self.ctx.provider_thread_id,
            "providerTurnId": self.provider_turn_id(),
            "nativeItemRef": null,
            "parentItemId": null,
            "ordinal": ordinal,
            "status": "failed",
            "title": if failure["class"] == "usage_limit" { "Usage limit reached" } else { "Provider error" },
            "startedAt": now,
            "completedAt": now,
            "updatedAt": now,
            "type": "error",
            "failure": failure,
        });
        if let Some(retry) = &self.retry {
            item["retry"] = retry.retry.clone();
            item["startedAt"] = json!(retry.started_at);
        }
        self.event("turn-item.updated", &self.ctx.root_node_id, item)
    }

    /// The tool a permission names (`turn.tools.get(source.id)?.name`).
    pub fn tool_name(&self, id: &str) -> Option<String> {
        self.tool_index(id)
            .map(|index| self.tools[index].1.name.clone())
    }

    /// `showRequest`: the pending entry and the events that publish it.
    #[allow(clippy::too_many_arguments)]
    pub fn show_request(
        &mut self,
        provider_session_id: &str,
        native_type: &'static str,
        native_id: &str,
        action: &str,
        resources: Vec<String>,
        save: Vec<String>,
        form: Value,
        body: Value,
    ) -> (Pending, Vec<Event>) {
        let now = now_iso();
        let request_id = ids::runtime_request(DRIVER, &self.provider_turn_id(), native_id);
        let node_id = ids::approval_node(&request_id);
        let approval = body["type"] == "approval_request";
        let request = json!({
            "id": request_id,
            "nodeId": node_id,
            "providerTurnId": self.provider_turn_id(),
            "nativeRequestRef": native_ref(native_id, "strong"),
            "kind": if approval { body["requestKind"].clone() } else { json!("user_input") },
            "status": "pending",
            "responseCapability": {"type": "live", "providerSessionId": provider_session_id},
            "createdAt": now,
            "resolvedAt": null,
        });
        let node = json!({
            "id": node_id,
            "threadId": self.ctx.thread_id,
            "runId": self.ctx.run_id,
            "parentNodeId": self.ctx.root_node_id,
            "rootNodeId": self.ctx.root_node_id,
            "kind": body["type"],
            "status": "waiting",
            "countsForRun": false,
            "providerThreadId": self.ctx.provider_thread_id,
            "providerTurnId": self.provider_turn_id(),
            "nativeItemRef": native_ref(native_id, "strong"),
            "runtimeRequestId": request_id,
            "checkpointScopeId": null,
            "startedAt": now,
            "completedAt": null,
        });
        let ordinal = self.ordinal_of(native_id);
        let mut item = json!({
            "id": ids::approval_turn_item(&request_id),
            "threadId": self.ctx.thread_id,
            "runId": self.ctx.run_id,
            "nodeId": node_id,
            "providerThreadId": self.ctx.provider_thread_id,
            "providerTurnId": self.provider_turn_id(),
            "nativeItemRef": native_ref(native_id, "strong"),
            "parentItemId": null,
            "ordinal": ordinal,
            "status": "waiting",
            "startedAt": now,
            "completedAt": null,
            "updatedAt": now,
        });
        if approval {
            item["title"] = if native_type == "permission" {
                json!(action)
            } else {
                Value::Null
            };
            item["type"] = json!("approval_request");
            item["requestId"] = json!(request_id);
            item["requestKind"] = body["requestKind"].clone();
            item["prompt"] = body["prompt"].clone();
            if let Some(options) = body.get("options") {
                item["options"] = options.clone();
            }
        } else {
            item["title"] = json!("User input");
            item["type"] = json!("user_input_request");
            item["requestId"] = json!(request_id);
            item["questions"] = body["questions"].clone();
        }
        let pending = Pending {
            session_id: String::new(),
            turn: 0,
            request,
            item,
            node,
            native_type,
            native_id: native_id.to_owned(),
            action: action.to_owned(),
            resources,
            save,
            form,
            answering: false,
        };
        let events = self.request_events(&pending);
        (pending, events)
    }

    pub fn request_events(&self, pending: &Pending) -> Vec<Event> {
        let node_id = pending.node["id"].as_str().unwrap_or_default();
        vec![
            self.event("node.updated", node_id, pending.node.clone()),
            self.event("turn-item.updated", node_id, pending.item.clone()),
            self.event("runtime-request.updated", node_id, pending.request.clone()),
        ]
    }

    /// `settleRequest` for a request OpenCode settled without T3's answer.
    pub fn settle_request(&self, pending: &Pending, status: &str) -> Vec<Event> {
        let now = now_iso();
        let item_status = if status == "resolved" {
            "completed"
        } else {
            "cancelled"
        };
        let node_id = pending.node["id"].as_str().unwrap_or_default().to_owned();
        let mut request = pending.request.clone();
        request["status"] = json!(status);
        request["resolvedAt"] = json!(now);
        let mut node = pending.node.clone();
        node["status"] = json!(item_status);
        node["completedAt"] = json!(now);
        let mut item = pending.item.clone();
        item["status"] = json!(item_status);
        item["completedAt"] = json!(now);
        item["updatedAt"] = json!(now);
        vec![
            self.event("runtime-request.updated", &node_id, request),
            self.event("node.updated", &node_id, node),
            self.event("turn-item.updated", &node_id, item),
        ]
    }
}

/// `sessionGrantLabel`.
pub fn session_grant_label(action: &str, save: &[String]) -> String {
    if save.iter().all(|pattern| pattern == "*") {
        format!("Allow every {action} request this session")
    } else {
        format!("Allow {} this session", save.join(", "))
    }
}
