//! What Antigravity's ACP dialect adds to the shared adapter (`AntigravityProtocol.ts`): bounded
//! tool payloads, its native command and edit fields, questions sent as permission requests, and
//! its checklist and file reads reported only as tool calls.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use super::super::acp_permission::{self, Card};
use super::super::acp_tools::{self, ToolState};
use super::edit;

pub(super) const TEXT_LIMIT: usize = 8_000;
pub(super) const TRUNCATED: &str = "[Earlier output truncated]\n\n";
const COMMAND_TRUNCATED: &str = "\n\n[Command truncated]";
const QUESTION_LABEL_LIMIT: usize = 512;
const WARNING_TEXT_LIMIT: usize = 512;
const MAX_IMAGES: usize = 8;
const MAX_IMAGE_BASE64: usize = 13_981_016;

const COMMAND_INPUT_KEYS: [&str; 4] = ["CommandLine", "command_line", "commandLine", "command"];
const COMMAND_OUTPUT_KEYS: [&str; 2] = ["commandLine", "command_line"];
const OUTPUT_KEYS: [&str; 5] = [
    "aggregatedOutput",
    "combinedOutput",
    "combined_output",
    "output",
    "text",
];

fn js_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The first `units` UTF-16 units, without half a character at the cut.
fn head(text: &str, units: usize) -> &str {
    let mut left = units;
    let end = text
        .char_indices()
        .find(|(_, c)| match left.checked_sub(c.len_utf16()) {
            Some(rest) => {
                left = rest;
                false
            }
            None => true,
        })
        .map_or(text.len(), |(at, _)| at);
    &text[..end]
}

fn tail(text: &str, units: usize) -> &str {
    let mut left = units;
    let start = text
        .char_indices()
        .rev()
        .find(|(_, c)| match left.checked_sub(c.len_utf16()) {
            Some(rest) => {
                left = rest;
                false
            }
            None => true,
        })
        .map_or(0, |(at, c)| at + c.len_utf8());
    &text[start..]
}

/// Keeps the tail of long tool text, as every bounded tool payload does.
pub(crate) fn bound_text(text: &str, limit: usize) -> String {
    if js_len(text) <= limit {
        text.to_owned()
    } else {
        format!("{TRUNCATED}{}", tail(text, limit))
    }
}

/// [`bound_text`] for command output, which later updates may send already cut.
fn bound_output(text: &str, limit: usize) -> String {
    let length = js_len(text);
    if length <= limit + js_len(TRUNCATED) && text.starts_with(TRUNCATED) {
        return text.to_owned();
    }
    bound_text(text, limit)
}

/// A command line's program and target are at its start, so it keeps its head.
fn bound_command(text: &str, limit: usize) -> String {
    let length = js_len(text);
    if length <= limit
        || (length <= limit + js_len(COMMAND_TRUNCATED) && text.ends_with(COMMAND_TRUNCATED))
    {
        return text.to_owned();
    }
    format!("{}{COMMAND_TRUNCATED}", head(text, limit))
}

/// Shortens a question or label with dots.
fn bound_label(text: &str, limit: usize) -> String {
    if js_len(text) <= limit {
        text.to_owned()
    } else {
        format!("{}...", head(text, limit - 3))
    }
}

struct Budget {
    nodes: i64,
    text: usize,
    images: usize,
}

fn is_kept_image(value: &Value) -> bool {
    value.as_str().is_some_and(|data| {
        let body = data.trim_end_matches('=');
        !data.is_empty()
            && data.len() <= MAX_IMAGE_BASE64
            && data.len().is_multiple_of(4)
            && data.len() - body.len() <= 2
            && !body.is_empty()
            && body
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/'))
    })
}

/// `sanitizeToolValue`: `None` leaves the value out.
fn sanitize(
    value: &Value,
    budget: &mut Budget,
    depth: usize,
    field: Option<&str>,
) -> Option<Value> {
    if depth > 12 || budget.nodes <= 0 {
        budget.nodes -= i64::from(depth <= 12);
        return None;
    }
    budget.nodes -= 1;
    match value {
        Value::String(text) => {
            let inline_image = text
                .get(..11)
                .is_some_and(|start| start.eq_ignore_ascii_case("data:image/"));
            if inline_image || budget.text == 0 {
                return None;
            }
            let limit = TEXT_LIMIT.min(budget.text);
            let bounded = match field {
                Some(field) if COMMAND_INPUT_KEYS.contains(&field) => bound_command(text, limit),
                Some(field) if OUTPUT_KEYS.contains(&field) => bound_output(text, limit),
                _ => bound_text(text, limit),
            };
            budget.text = budget.text.saturating_sub(js_len(&bounded));
            Some(json!(bounded))
        }
        Value::Array(items) => {
            let mut kept = Vec::new();
            for item in items {
                if budget.nodes <= 0 {
                    break;
                }
                kept.extend(sanitize(item, budget, depth + 1, None));
            }
            Some(Value::Array(kept))
        }
        Value::Object(fields) => {
            let mut kept = Map::new();
            let is_image = value["type"] == "image";
            let image_mime = value["mimeType"]
                .as_str()
                .is_some_and(|mime| mime.starts_with("image/"));
            for (key, entry) in fields {
                if budget.nodes <= 0 {
                    break;
                }
                // Screenshot tools return their result as image bytes; keep them outside the
                // text budget.
                if is_image && key == "data" && budget.images > 0 && is_kept_image(entry) {
                    budget.images -= 1;
                    kept.insert(key.clone(), entry.clone());
                    continue;
                }
                let repeats_output = matches!(key.as_str(), "formatted_output" | "formattedOutput")
                    && (fields.get("combinedOutput") == Some(entry)
                        || fields.get("combined_output") == Some(entry));
                if (is_image && matches!(key.as_str(), "data" | "blob"))
                    || (key == "blob" && image_mime)
                    || repeats_output
                {
                    continue;
                }
                if let Some(entry) = sanitize(entry, budget, depth + 1, Some(key)) {
                    kept.insert(key.clone(), entry);
                }
            }
            Some(Value::Object(kept))
        }
        other => Some(other.clone()),
    }
}

pub(super) fn sanitized(value: &Value) -> Option<Value> {
    let mut budget = Budget {
        nodes: 512,
        text: 64_000,
        images: MAX_IMAGES,
    };
    sanitize(value, &mut budget, 0, None)
}

fn is_tool_update(update: &Value) -> bool {
    matches!(
        update["sessionUpdate"].as_str(),
        Some("tool_call" | "tool_call_update")
    )
}

fn first_text<'a>(
    record: Option<&'a Value>,
    keys: &[&'static str],
) -> Option<(&'static str, &'a str)> {
    let record = record?;
    keys.iter().find_map(|key| {
        record[*key]
            .as_str()
            .filter(|text| !text.trim().is_empty())
            .map(|text| (*key, text))
    })
}

/// agy adds its own `toolSummary` to MCP call arguments. T3 records its MCP results under the
/// arguments it received, so the summary is dropped before the shared adapter matches them.
/// Untitled updates cannot be identified and lose it too; titled calls of others keep it.
fn without_tool_summary(update: &Value) -> Value {
    let input = &update["rawInput"];
    if !input.is_object() {
        return input.clone();
    }
    if update["title"].is_string() {
        let mut call = json!({"toolCallId": update["toolCallId"], "title": update["title"], "rawInput": input});
        if update["_meta"].is_object() {
            call["_meta"] = update["_meta"].clone();
        }
        let is_t3 = acp_tools::parse(&call, None)
            .and_then(|call| acp_tools::mcp_call(&call))
            .is_some_and(|call| {
                acp_tools::t3_tool_id(&format!("{}.{}", call.server, call.tool)).is_some()
            });
        if !is_t3 {
            return input.clone();
        }
    }
    fn strip(record: &mut Value) {
        let Some(fields) = record.as_object_mut() else {
            return;
        };
        fields.shift_remove("toolSummary");
        if fields.get("name").is_some_and(Value::is_string)
            && let Some(Value::Object(arguments)) = fields.get_mut("arguments")
        {
            arguments.shift_remove("toolSummary");
        }
    }
    let mut input = input.clone();
    strip(&mut input);
    if let Some(arguments) = input.get_mut("Arguments") {
        strip(arguments);
    }
    input
}

fn is_content_block(block: &Value) -> bool {
    match block["type"].as_str() {
        Some("text") => block["text"].is_string(),
        Some("image" | "audio") => block["data"].is_string() && block["mimeType"].is_string(),
        Some("resource_link") => block["uri"].is_string() && block["name"].is_string(),
        Some("resource") => {
            let resource = &block["resource"];
            resource["uri"].is_string()
                && (resource["text"].is_string() || resource["blob"].is_string())
        }
        _ => false,
    }
}

/// A content entry the shared adapter can read, with only the fields the protocol names.
fn known_content(entry: &Value) -> Option<Value> {
    let (known, fields): (bool, &[&str]) = match entry["type"].as_str()? {
        "content" => (
            is_content_block(&entry["content"]),
            &["type", "content", "_meta"],
        ),
        "diff" => (
            entry["path"].is_string()
                && entry["newText"].is_string()
                && (entry["oldText"].is_null() || entry["oldText"].is_string()),
            &["type", "path", "oldText", "newText", "_meta"],
        ),
        "terminal" => (
            entry["terminalId"].is_string(),
            &["type", "terminalId", "_meta"],
        ),
        _ => (false, &[]),
    };
    known.then(|| {
        fields
            .iter()
            .filter_map(|field| Some(((*field).to_owned(), entry.get(*field)?.clone())))
            .collect()
    })
}

/// `normalizeAntigravitySessionUpdate`: a tool update within the size limits.
pub(crate) fn normalize_update(update: &mut Value) {
    if !is_tool_update(update) {
        return;
    }
    let mut next = update.clone();
    if let Some(title) = update["title"].as_str() {
        next["title"] = json!(bound_text(title, TEXT_LIMIT));
    }
    if let Some(sent) = update.get("rawInput") {
        let mut bounded = sanitized(&without_tool_summary(update)).unwrap_or(Value::Null);
        if sent.is_object() && bounded.is_object() {
            // The path the agent sent, or none when it is too long to keep.
            for key in ["path", "filePath", "file_path"] {
                let Some(path) = sent.get(key).filter(|path| !path.is_null()) else {
                    continue;
                };
                if bounded.get(key) != Some(path) {
                    let kept = path.as_str().filter(|path| js_len(path) <= TEXT_LIMIT);
                    bounded[key] = json!(kept.unwrap_or_default());
                }
            }
            // An in-flight command stays whole until its approval card has shown it.
            if !matches!(update["status"].as_str(), Some("completed" | "failed"))
                && let Some((_, command)) = first_text(Some(sent), &COMMAND_INPUT_KEYS)
                && let Some(key) = COMMAND_INPUT_KEYS
                    .iter()
                    .find(|key| sent[**key].as_str() == Some(command))
            {
                bounded[*key] = json!(command);
            }
        }
        next["rawInput"] = bounded;
    }
    if let Some(output) = update.get("rawOutput") {
        match sanitized(output) {
            Some(output) => next["rawOutput"] = output,
            None => {
                next.as_object_mut()
                    .map(|fields| fields.shift_remove("rawOutput"));
            }
        }
    }
    if let Some(content) = update.get("content") {
        let mut budget = Budget {
            nodes: 512,
            text: 32_000,
            images: MAX_IMAGES,
        };
        let mut kept = Vec::new();
        for entry in content.as_array().into_iter().flatten() {
            let known =
                sanitize(entry, &mut budget, 0, None).and_then(|entry| known_content(&entry));
            let paths =
                |content: Vec<&Value>| acp_permission::changed_paths(&json!({"content": content}));
            let same = paths(vec![entry]) == paths(known.iter().collect());
            kept.extend(known);
            // The size limits may drop an entry or cut its path; what is left is not the whole
            // change.
            if !same {
                kept.push(json!({"type": "_t3_unknown", "originalType": "unread", "raw": null}));
            }
        }
        next["content"] = Value::Array(kept);
    }
    if let Some(meta) = update.get("_meta") {
        next["_meta"] = sanitized(meta)
            .filter(Value::is_object)
            .unwrap_or(Value::Null);
    }
    *update = next;
}

/// The agent never completes a subagent's `client_view_file` call, then fails every open call with
/// the next unrelated step error. A read T3 served is reported as completed instead.
#[derive(Default)]
pub(crate) struct ReadRepair {
    open: Vec<(String, OpenRead)>,
    /// The agent runs a client tool in a background task, so its request can come before the call.
    early: Vec<(String, bool)>,
}

struct OpenRead {
    path: String,
    session_id: String,
    served: Option<bool>,
}

impl ReadRepair {
    /// Earlier turns' rows are already settled, and their unanswered reads must not take credit.
    pub(crate) fn reset(&mut self) {
        self.open.clear();
        self.early.clear();
    }

    /// Each read request answers the oldest open read of its path, in order. The session and call
    /// a served read completes.
    pub(crate) fn attempted(&mut self, path: &str, served: bool) -> Option<(String, String)> {
        let waiting = self
            .open
            .iter_mut()
            .find(|(_, read)| read.path == path && read.served.is_none());
        let Some((call, read)) = waiting else {
            self.early.push((path.to_owned(), served));
            return None;
        };
        read.served = Some(served);
        served.then(|| (read.session_id.clone(), call.clone()))
    }

    pub(crate) fn repair(&mut self, session_id: &str, update: &mut Value) {
        if !is_tool_update(update) {
            return;
        }
        let call = update["toolCallId"].as_str().unwrap_or_default().to_owned();
        let path = matches!(
            update["title"].as_str(),
            Some("Running client_view_file" | "Run client_view_file?")
        )
        .then(|| {
            update["locations"][0]["path"]
                .as_str()
                .or_else(|| update["rawInput"]["absolute_path"].as_str())
        })
        .flatten()
        .filter(|path| !path.is_empty());
        let at = |open: &[(String, OpenRead)]| open.iter().position(|(id, _)| *id == call);
        if let Some(path) = path
            && at(&self.open).is_none()
        {
            let early = self.early.iter().position(|(known, _)| known == path);
            let read = OpenRead {
                path: path.to_owned(),
                session_id: session_id.to_owned(),
                served: early.map(|early| self.early.remove(early).1),
            };
            self.open.push((call.clone(), read));
        }
        let read = at(&self.open);
        let served = read.is_some_and(|read| self.open[read].1.served == Some(true));
        match update["status"].as_str() {
            Some("pending" | "in_progress") if served => update["status"] = json!("completed"),
            Some(status @ ("completed" | "failed")) => {
                let failed = status == "failed";
                if let Some(read) = read {
                    self.open.remove(read);
                }
                if failed && served {
                    update["status"] = json!("completed");
                    // The failure was another step's.
                    if let Some(fields) = update.as_object_mut() {
                        fields.shift_remove("rawOutput");
                    }
                }
            }
            _ => {}
        }
    }
}

/// agy reports its `update_steps` checklist only as tool calls. Each call carrying steps becomes a
/// plan update; its other updates name it by id only and are dropped.
#[derive(Default)]
pub(crate) struct StepPlans(HashSet<(String, String)>);

impl StepPlans {
    /// Whether the update is kept.
    pub(crate) fn admit(&mut self, session_id: &str, update: &mut Value) -> bool {
        if !is_tool_update(update) {
            return true;
        }
        let call = update["toolCallId"].as_str().unwrap_or_default();
        let key = (session_id.to_owned(), call.to_owned());
        if update["title"] == "Run update_steps"
            && (update["kind"].is_null() || update["kind"] == "other")
        {
            self.0.insert(key.clone());
        }
        if !self.0.contains(&key) {
            return true;
        }
        if matches!(update["status"].as_str(), Some("completed" | "failed")) {
            self.0.remove(&key);
        }
        let Some(steps) = update["rawInput"]["steps"].as_array() else {
            return false;
        };
        let entries: Vec<Value> = steps
            .iter()
            .filter(|step| step["title"].is_string())
            .map(|step| {
                let status = match step["status"].as_str() {
                    Some("done") => "completed",
                    Some(status) => status,
                    None => "pending",
                };
                json!({"content": step["title"], "priority": "medium", "status": status})
            })
            .collect();
        *update = json!({"sessionUpdate": "plan", "entries": entries});
        true
    }
}

fn is_truncated_head_of(candidate: &str, full: &str) -> bool {
    candidate
        .strip_suffix(COMMAND_TRUNCATED)
        .is_some_and(|head| !head.is_empty() && full.starts_with(head))
}

fn is_empty_record(value: &Value) -> bool {
    value.as_object().is_some_and(Map::is_empty)
}

/// An image a tool made, as a path the clients can load.
fn image_path(value: Option<&Value>) -> Option<String> {
    const IMAGES: [&str; 14] = [
        ".avif", ".bmp", ".gif", ".ico", ".heic", ".heif", ".jfif", ".jpeg", ".jpg", ".png",
        ".svg", ".tif", ".tiff", ".webp",
    ];
    let path = value?
        .as_str()
        .filter(|path| js_len(path) <= TEXT_LIMIT)?
        .trim();
    let lower = path.to_lowercase();
    if !IMAGES.iter().any(|extension| lower.ends_with(extension)) {
        return None;
    }
    if lower.starts_with("file://") {
        let url = reqwest::Url::parse(path).ok()?;
        if url
            .host_str()
            .is_some_and(|host| !host.is_empty() && host != "localhost")
        {
            return None;
        }
        return url
            .to_file_path()
            .ok()
            .map(|path| path.display().to_string());
    }
    let scheme = path.split_once(':').is_some_and(|(scheme, rest)| {
        let drive = scheme.len() == 1 && rest.starts_with(['/', '\\']);
        !drive
            && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
    });
    (!scheme).then(|| path.to_owned())
}

/// `decodeNativeToolFields`: none of the native fields counts when one has another type.
fn native_fields(value: Option<&Value>) -> &Value {
    const TEXT: [&str; 12] = [
        "command",
        "CommandLine",
        "command_line",
        "commandLine",
        "cwd",
        "Cwd",
        "WorkingDirectory",
        "working_dir",
        "workingDir",
        "combinedOutput",
        "combined_output",
        "imagePath",
    ];
    let Some(value) = value.filter(|value| value.is_object()) else {
        return &Value::Null;
    };
    let fits = TEXT
        .iter()
        .all(|key| value.get(*key).is_none_or(Value::is_string))
        && ["exitCode", "exit_code"].iter().all(|key| {
            value
                .get(*key)
                .is_none_or(|code| code.as_f64().is_some_and(|code| code.fract() == 0.0))
        });
    if fits { value } else { &Value::Null }
}

/// `normalizeAntigravityToolCall`.
pub(crate) fn normalize_tool(tool: &mut ToolState) {
    let raw_input = tool.data.get("rawInput").cloned();
    let raw_output = tool.data.get("rawOutput").cloned();
    let input = native_fields(raw_input.as_ref());
    let output = native_fields(raw_output.as_ref());
    let raw_command = first_text(raw_input.as_ref(), &COMMAND_INPUT_KEYS)
        .or_else(|| first_text(raw_output.as_ref(), &COMMAND_OUTPUT_KEYS))
        .map(|(_, command)| command.to_owned());
    let command = raw_command
        .clone()
        .or_else(|| {
            tool.command
                .clone()
                .filter(|command| !command.trim().is_empty())
        })
        .map(|command| bound_command(command.trim(), TEXT_LIMIT));
    let cwd = [
        &input["Cwd"],
        &input["WorkingDirectory"],
        &input["working_dir"],
        &input["workingDir"],
        &input["cwd"],
        &output["workingDir"],
        &output["working_dir"],
    ]
    .into_iter()
    .find_map(Value::as_str)
    .map(str::trim)
    .filter(|cwd| !cwd.is_empty())
    .map(|cwd| bound_text(cwd, TEXT_LIMIT));
    let shown_output = output["combinedOutput"]
        .as_str()
        .or_else(|| output["combined_output"].as_str())
        .map(|text| bound_output(text, TEXT_LIMIT));
    let exit_code = [&output["exitCode"], &output["exit_code"]]
        .into_iter()
        .find_map(Value::as_i64);
    let image = image_path(output.get("imagePath"));
    let mut data = match sanitized(&Value::Object(tool.data.clone())) {
        Some(Value::Object(data)) => data,
        _ => Map::new(),
    };
    let kind = tool
        .kind
        .clone()
        .or_else(|| command.as_ref().map(|_| "execute".to_owned()));
    for (key, value) in [
        ("kind", &kind),
        ("command", &command),
        ("cwd", &cwd),
        ("imagePath", &image),
    ] {
        if let Some(value) = value {
            data.insert(key.into(), json!(value));
        }
    }
    if kind.as_deref() == Some("edit") {
        let failed = tool.status == Some("failed");
        // A failed edit changed nothing, and an omitted marker (possibly merged from an earlier
        // frame) would hide its error text.
        let mut content: Vec<Value> = match data.get("content") {
            Some(Value::Array(content)) => content.clone(),
            _ => Vec::new(),
        };
        content.retain(|entry| !failed || entry["patch"]["format"] != "omitted");
        // Full-access edits report only a path; without a hunk the checkpoint diff is the review.
        if content.iter().any(|entry| entry["type"] == "diff") {
            content = edit::with_patches(content, &data, tool.status == Some("pending"));
        } else if !failed {
            content.push(json!({"type": "diff", "patch": {"format": "omitted"}}));
        }
        data.insert("content".into(), Value::Array(content));
    }
    if kind.as_deref() == Some("execute") {
        let mut item = match data.get("item") {
            Some(Value::Object(item)) => item.clone(),
            _ => Map::new(),
        };
        for (key, value) in [
            ("command", command.as_ref().map(|value| json!(value))),
            ("cwd", cwd.as_ref().map(|value| json!(value))),
            ("aggregatedOutput", shown_output.map(|value| json!(value))),
            ("exitCode", exit_code.map(|value| json!(value))),
        ] {
            if let Some(value) = value {
                item.insert(key.into(), value);
            }
        }
        data.insert("item".into(), Value::Object(item));
        // agy reports run_command as completed even when the shell exits non-zero.
        if tool.status == Some("completed") && exit_code.is_some_and(|code| code != 0) {
            tool.status = Some("failed");
        }
    }
    let before = tool.approval_command.take();
    if !tool.ended() {
        let given = raw_input
            .as_ref()
            .is_some_and(|input| !is_empty_record(input));
        tool.approval_command = match (raw_command, before) {
            (Some(raw), Some(before)) if is_truncated_head_of(&raw, &before) => Some(before),
            (Some(raw), _) => Some(raw),
            (None, _) if given => None,
            (None, before) => before,
        };
    }
    tool.kind = kind;
    if let Some(title) = &tool.title {
        tool.title = Some(bound_text(title, TEXT_LIMIT));
    }
    tool.detail = command.clone().or_else(|| {
        tool.detail
            .as_ref()
            .map(|detail| bound_text(detail, TEXT_LIMIT))
    });
    if command.is_some() {
        tool.command = command;
    }
    tool.data = data;
    present_swarm(tool);
}

const SCHEDULES: [&str; 2] = ["Run schedule", "Running schedule"];

fn is_schedule(tool: &ToolState) -> bool {
    tool.title
        .as_deref()
        .is_some_and(|title| SCHEDULES.contains(&title))
}

/// The agent goes on running a command or a scheduled wake after its prompt ends, and replies by
/// itself when it finishes. A daemon may never finish.
pub(crate) fn outlives_prompt(tool: &ToolState) -> bool {
    is_schedule(tool) || command_outlives_prompt(tool)
}

/// A non-daemon command the agent awaits; unlike a schedule, it reports progress while it runs.
pub(crate) fn command_outlives_prompt(tool: &ToolState) -> bool {
    !is_schedule(tool)
        && tool.kind.as_deref() == Some("execute")
        && tool
            .data
            .get("rawInput")
            .is_none_or(|input| input["IsDaemon"] != true)
}

/// Native questions share the permission method, but their choices are not approvals.
fn is_question(params: &Value) -> bool {
    params["toolCall"]["toolCallId"]
        .as_str()
        .is_some_and(|id| id.starts_with("interaction_"))
}

/// The warning agy sends with a shell or web "always" choice.
fn security_warning(option: &Value) -> Option<String> {
    let warning = &option["_meta"]["agy.security.warning"];
    let fits = |key: &str| warning.get(key).is_none_or(Value::is_string);
    if !warning.is_object() || !fits("title") || !fits("message") {
        return None;
    }
    let text = ["message", "title"]
        .iter()
        .filter_map(|key| warning[*key].as_str())
        .map(str::trim)
        .find(|text| !text.is_empty())?;
    Some(bound_label(text, WARNING_TEXT_LIMIT))
}

/// `antigravityApprovalOptions`.
pub(crate) fn approval_options(options: &[Value]) -> Value {
    let with_kind = |kind: &str| {
        options.iter().find(|option| {
            option["kind"] == kind
                && option["optionId"]
                    .as_str()
                    .is_some_and(|id| !id.trim().is_empty())
        })
    };
    let mut shown = Vec::new();
    if with_kind("allow_once").is_some() {
        shown.push(json!({"decision": "accept", "label": "Allow once"}));
    }
    if let Some(always) = with_kind("allow_always") {
        let mut option = json!({"decision": "acceptForSession", "label": "Allow for this thread"});
        if let Some(warning) = security_warning(always) {
            option["warning"] = json!(warning);
        }
        shown.push(option);
    }
    if with_kind("reject_once").is_some() {
        shown.push(json!({"decision": "decline", "label": "Deny"}));
    }
    shown.push(json!({"decision": "cancel", "label": "Cancel"}));
    Value::Array(shown)
}

fn question_label(option: &Value) -> String {
    let name = option["name"].as_str().unwrap_or_default().trim();
    let label = if name.is_empty() {
        option["optionId"].as_str().unwrap_or_default()
    } else {
        name
    };
    bound_label(label, QUESTION_LABEL_LIMIT)
}

/// `extractAntigravityUserInputQuestion`.
pub(crate) fn question(params: &Value) -> Option<Value> {
    let options = params["options"]
        .as_array()
        .filter(|options| !options.is_empty())?;
    if !is_question(params) {
        return None;
    }
    let mut ids = HashSet::new();
    for option in options {
        let id = option["optionId"]
            .as_str()
            .filter(|id| !id.trim().is_empty())?;
        if !ids.insert(id) {
            return None;
        }
    }
    let title = params["toolCall"]["title"]
        .as_str()
        .unwrap_or_default()
        .trim();
    let title = if title.is_empty() {
        "Choose an option."
    } else {
        title
    };
    let choices: Vec<Value> = options
        .iter()
        .map(|option| {
            let label = question_label(option);
            json!({"value": option["optionId"], "label": label, "description": label})
        })
        .collect();
    Some(json!({
        "id": params["toolCall"]["toolCallId"],
        "header": "Question",
        "question": bound_label(title, TEXT_LIMIT),
        "multiSelect": false,
        "allowCustomAnswer": false,
        "options": choices,
    }))
}

/// `makeAntigravityUserInputResponse`: the choice an answer names, by id or by a label only one
/// choice has.
pub(crate) fn question_answer(params: &Value, answers: &Map<String, Value>) -> Option<Value> {
    question(params)?;
    let answer = answers.get(params["toolCall"]["toolCallId"].as_str()?)?;
    let value = match answer {
        Value::Array(values) if values.len() == 1 => values[0].as_str()?,
        answer => answer.as_str()?,
    };
    let options = params["options"].as_array()?;
    let exact = options.iter().find(|option| option["optionId"] == value);
    let chosen = exact.or_else(|| {
        let mut named = options
            .iter()
            .filter(|option| question_label(option) == value);
        named.next().filter(|_| named.next().is_none())
    })?;
    Some(json!({"outcome": {"outcome": "selected", "optionId": chosen["optionId"]}}))
}

/// `antigravityApprovalPresentation`: the native command or path, whole.
pub(crate) fn approval_card(params: &Value, card: &mut Card, tracked: Option<&ToolState>) {
    let call = &params["toolCall"];
    if params["subject"]["type"] == "command"
        && params["subject"]["command"]
            .as_str()
            .is_some_and(|command| !command.trim().is_empty())
    {
        return;
    }
    let input = call.get("rawInput");
    let requested = first_text(input, &COMMAND_INPUT_KEYS)
        .or_else(|| first_text(call.get("rawOutput"), &COMMAND_OUTPUT_KEYS))
        .map(|(_, command)| command);
    let given = input.is_some_and(|input| !is_empty_record(input));
    let tracked = tracked
        .and_then(|tracked| tracked.approval_command.as_deref())
        .filter(|tracked| match requested {
            Some(requested) => is_truncated_head_of(requested, tracked),
            None => !given,
        });
    if let Some(command) = tracked.or(requested) {
        card.prompt = Some(command.to_owned());
        return;
    }
    if !acp_permission::file_paths(call).is_empty() {
        return;
    }
    let prompt = match call["kind"].as_str() {
        Some("edit" | "delete" | "move") => first_text(
            input,
            &[
                "TargetFile",
                "target_file",
                "AbsolutePath",
                "absolute_path",
                "Path",
            ],
        )
        .map(|(_, path)| path.to_owned()),
        Some("read") => first_text(
            input,
            &[
                "AbsolutePath",
                "absolute_path",
                "Path",
                "File",
                "DirectoryPath",
            ],
        )
        .map(|(_, path)| format!("Read {path}")),
        _ => None,
    };
    if prompt.is_some() {
        card.prompt = prompt;
    }
}

/// `isAntigravityT3McpRequest`: only calls that name T3's server. Before agy 1.5.8 "Running
/// <tool>" names no server, so another MCP server's tool of the same name would pass.
fn is_t3_request(params: &Value) -> bool {
    static T3_TITLE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^Run mcp_t3-code_([A-Za-z0-9_]+)\??$").expect("regex"));
    static PROXIED_TITLE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^MCP Tool ([A-Za-z0-9_]+)\??$").expect("regex"));
    let is_t3_tool = |tool: &str, arguments: &Value| {
        if tool == "tool_call" {
            let target = arguments["name"].as_str().unwrap_or_default().trim();
            return acp_tools::is_t3_tool(target);
        }
        tool == "tool_search" || acp_tools::is_t3_tool(tool)
    };
    let title = params["toolCall"]["title"]
        .as_str()
        .unwrap_or_default()
        .trim();
    let input = &params["toolCall"]["rawInput"];
    if let Some(proxied) = PROXIED_TITLE.captures(title) {
        return input["ServerName"] == "t3-code"
            && input["ToolName"] == proxied[1]
            && is_t3_tool(&proxied[1], &input["Arguments"]);
    }
    !input["CommandLine"].is_string()
        && T3_TITLE
            .captures(title)
            .is_some_and(|named| is_t3_tool(&named[1], input))
}

/// `antigravityPermissionDisposition`: T3 authorizes its own MCP server, so Auto and Auto-accept
/// edits run it unasked. agy's Auto has already reviewed the rest, so the user decides.
pub(crate) fn asks(runtime_mode: &str, params: &Value, allowed: bool) -> bool {
    match runtime_mode {
        "auto" => !is_t3_request(params),
        "auto-accept-edits" => !allowed && !is_t3_request(params),
        _ => !allowed,
    }
}

// --- subagents and swarms

const SUBAGENT_TITLES: [&str; 5] = [
    "Running start_subagent",
    "Run start_subagent?",
    "Running invoke_subagent",
    "Run invoke_subagent?",
    "Run invoke_subagent",
];

#[derive(Debug, PartialEq, Eq)]
struct Swarm {
    tool: &'static str,
    action: Option<String>,
    mcp: bool,
}

fn swarm_tool(name: &str) -> Option<&'static str> {
    ["swarm", "post_message", "read_board", "swarm_wait"]
        .into_iter()
        .find(|tool| *tool == name)
}

/// The swarm tool agy's own title names ("Running swarm", "Run swarm?").
fn titled_swarm_tool(tool: &ToolState) -> Option<&'static str> {
    let title = tool.title.as_deref()?.trim();
    let name = title.strip_prefix("Running ").or_else(|| {
        title
            .strip_prefix("Run ")
            .map(|name| name.strip_suffix('?').unwrap_or(name))
    })?;
    swarm_tool(name)
}

fn is_mcp_call(tool: &ToolState) -> bool {
    tool.data
        .get("meta")
        .is_some_and(|meta| meta["is_mcp_tool_call"] == true)
}

/// `identifyAntigravitySwarmToolCall`.
fn swarm(tool: &ToolState) -> Option<Swarm> {
    let null = Value::Null;
    let meta = &tool.data.get("meta").unwrap_or(&null)["antigravity"]["swarm"];
    let name = meta["tool"]
        .as_str()
        .and_then(swarm_tool)
        .or_else(|| titled_swarm_tool(tool))?;
    let kind = tool.kind.as_deref().unwrap_or("other");
    let fits = match name {
        "read_board" => matches!(kind, "other" | "read"),
        "swarm_wait" => matches!(kind, "other" | "think"),
        _ => kind == "other",
    };
    if !fits {
        return None;
    }
    let action = |value: &Value| value.as_str().map(|action| action.trim().to_owned());
    let input = &tool.data.get("rawInput").unwrap_or(&null)["action"];
    Some(Swarm {
        tool: name,
        action: action(&meta["action"])
            .filter(|action| !action.is_empty())
            .or_else(|| action(input)),
        mcp: is_mcp_call(tool),
    })
}

/// `formatSwarmToolPresentation`.
fn swarm_presentation(swarm: &Swarm, input: &Value) -> (&'static str, String) {
    let clean = |key: &str, mark: char| {
        let value = input[key].as_str().unwrap_or_default().trim();
        value.strip_prefix(mark).unwrap_or(value).to_owned()
    };
    let text = |key: &str| input[key].as_str().unwrap_or_default().trim().to_owned();
    let titled = |plain: &str, value: &str, named: String| {
        if value.is_empty() {
            plain.to_owned()
        } else {
            named
        }
    };
    let title = match swarm.tool {
        "swarm" => {
            let name = clean("name", '@');
            match swarm.action.as_deref().map(str::to_lowercase).as_deref() {
                Some("add") => {
                    let tasks = input["tasks"].as_array().map_or(0, Vec::len) as i64;
                    let count = tasks.max(input["n"].as_f64().map_or(0, |n| n.trunc() as i64));
                    match (count > 1, name.is_empty()) {
                        (true, false) => format!("Add {count} swarm workers (@{name}-1..{count})"),
                        (true, true) => format!("Add {count} swarm workers"),
                        (false, _) => titled(
                            "Add swarm worker",
                            &name,
                            format!("Add swarm worker @{name}"),
                        ),
                    }
                }
                Some("kill") => titled(
                    "Stop swarm worker",
                    &name,
                    format!("Stop swarm worker @{name}"),
                ),
                Some("status") => "Check swarm status".into(),
                Some("models") => "List swarm models".into(),
                Some("model") => {
                    let model = text("model");
                    match (name.is_empty(), model.is_empty()) {
                        (false, false) => format!("Switch @{name} model to {model}"),
                        (false, true) => format!("Switch swarm model for @{name}"),
                        (true, false) => format!("Switch swarm model to {model}"),
                        (true, true) => "Switch swarm model".into(),
                    }
                }
                Some("title") => {
                    let title = text("title");
                    titled(
                        "Set swarm title",
                        &title,
                        format!("Set swarm title \"{title}\""),
                    )
                }
                Some("channel") => {
                    let (op, channel) = (text("op"), clean("channel", '#'));
                    match (op.is_empty(), channel.is_empty()) {
                        (false, false) => format!("Swarm channel {op} #{channel}"),
                        (false, true) => format!("Swarm channel {op}"),
                        (true, _) => "Manage swarm channels".into(),
                    }
                }
                Some("join") => {
                    let swarm = text("swarm");
                    titled("Join swarm", &swarm, format!("Join swarm {swarm}"))
                }
                _ => "Run swarm".into(),
            }
        }
        "post_message" => {
            let channel = clean("channel", '#');
            if channel.is_empty() || channel == "main" {
                "Post to swarm board".into()
            } else {
                format!("Post to #{channel}")
            }
        }
        "read_board" if input["status"] == true => "Read swarm status".into(),
        "read_board" => {
            let channel = clean("channel", '#');
            if channel.is_empty() || channel == "main" || channel == "*" {
                "Read swarm board".into()
            } else {
                format!("Read #{channel}")
            }
        }
        _ => return ("think", "Wait for swarm board".into()),
    };
    ("other", title)
}

/// `normalizeAntigravitySwarmToolPresentation`: names a swarm call by what it does; its `meta`
/// keeps telling it apart once the title is gone.
fn present_swarm(tool: &mut ToolState) {
    let Some(swarm) = swarm(tool).filter(|swarm| !swarm.mcp) else {
        return;
    };
    if titled_swarm_tool(tool).is_none() {
        return;
    }
    let null = Value::Null;
    let (kind, title) = swarm_presentation(&swarm, tool.data.get("rawInput").unwrap_or(&null));
    let mut meta = tool
        .data
        .get("meta")
        .filter(|meta| meta.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    if !meta["antigravity"].is_object() {
        meta["antigravity"] = json!({});
    }
    let mut mark = json!({"tool": swarm.tool});
    if let Some(action) = swarm.action {
        mark["action"] = json!(action);
    }
    meta["antigravity"]["swarm"] = mark;
    tool.data.insert("meta".into(), meta);
    tool.kind = Some(kind.into());
    tool.title = Some(bound_text(&title, TEXT_LIMIT));
}

/// `classifyAntigravitySubagentToolCall`: whether the call launches a native subagent or worker.
pub(crate) fn launches_subagent(tool: &ToolState) -> bool {
    if tool.kind.as_deref().is_some_and(|kind| kind != "other") || is_mcp_call(tool) {
        return false;
    }
    match swarm(tool) {
        Some(swarm) => {
            swarm.tool == "swarm"
                && swarm
                    .action
                    .is_some_and(|action| action.eq_ignore_ascii_case("add"))
        }
        None => tool
            .title
            .as_deref()
            .is_some_and(|title| SUBAGENT_TITLES.contains(&title)),
    }
}

/// Coordination tools that can wake, park or kill detached children.
pub(crate) fn may_change_subagents(tool: &ToolState) -> bool {
    if let Some(swarm) = swarm(tool) {
        return !swarm.mcp;
    }
    let titled = tool.title.as_deref().is_some_and(|title| {
        let title = title.trim();
        ["send_message", "manage_subagents"].iter().any(|name| {
            title.strip_prefix("Running ") == Some(name)
                || title
                    .strip_prefix("Run ")
                    .is_some_and(|rest| rest.strip_suffix('?').unwrap_or(rest) == *name)
        })
    });
    titled && !is_mcp_call(tool)
}

/// `antigravitySubagentOutput`.
pub(crate) fn subagent_output(tool: &ToolState) -> Option<String> {
    let output = tool.data.get("rawOutput")?.as_str()?.trim();
    (!output.is_empty()).then(|| bound_text(output, TEXT_LIMIT))
}

pub(crate) fn swarm_child_session(tool: &ToolState) -> Option<String> {
    let id = tool.data.get("rawOutput")?["conversation_id"]
        .as_str()?
        .trim();
    (!id.is_empty()).then(|| id.to_owned())
}

pub(crate) fn swarm_model(tool: &ToolState) -> Option<String> {
    ["rawOutput", "rawInput"].iter().find_map(|key| {
        let model = tool.data.get(*key)?["model"].as_str()?.trim();
        (!model.is_empty()).then(|| model.to_owned())
    })
}

/// What a boundary asks of the turn that runs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Boundary {
    Nothing,
    /// The reply so far is an answer of its own; the steer starts the next one.
    FinishPriorReply,
    /// Wait until the reply in flight ends.
    Defer,
    MarkReplyComplete,
    FinishReply,
    /// The steer's own reply began.
    ReleaseDeferred,
}

/// What a boundary needs to know of the turn.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Steers {
    pub pending: bool,
    /// A reply ended while a steer was waiting.
    pub reply_complete: bool,
}

/// `createAntigravityPromptSteerBoundary`: agy ends each reply with `usage_update`. A prompt sent
/// while a reply is in flight can be handled after it, in a reply of its own.
#[derive(Default)]
pub(crate) struct SteerBoundary {
    reply_open: bool,
    /// The first reply after a steer that ends in text answers it; later tool calls must not fold
    /// it.
    answering: bool,
    ends_in_text: bool,
    /// That answer is final, so it is no longer a reply a new steer follows.
    answered: bool,
}

impl SteerBoundary {
    pub(crate) fn steer_queued(
        &mut self,
        prior_settled: bool,
        pending: bool,
        has_reply: bool,
    ) -> Boundary {
        if !self.reply_open && !pending && (has_reply || self.answered) {
            self.answering = true;
            return Boundary::FinishPriorReply;
        }
        if self.reply_open || pending || !prior_settled {
            return Boundary::Defer;
        }
        self.answering = true;
        Boundary::Nothing
    }

    fn opens(&mut self, steers: Steers) -> Boundary {
        self.reply_open = true;
        self.answered = false;
        if !steers.reply_complete || !steers.pending {
            return Boundary::Nothing;
        }
        self.answering = true;
        Boundary::ReleaseDeferred
    }

    /// `ingests`: the update adds to the turn's output.
    pub(crate) fn session_update(
        &mut self,
        update: &Value,
        ingests: bool,
        known_call: bool,
        steers: Steers,
    ) -> Boundary {
        let kind = update["sessionUpdate"].as_str().unwrap_or_default();
        if kind == "usage_update" {
            self.reply_open = false;
            let answered = std::mem::take(&mut self.ends_in_text);
            if steers.pending {
                return Boundary::MarkReplyComplete;
            }
            if !self.answering || !answered {
                return Boundary::Nothing;
            }
            self.answering = false;
            self.answered = true;
            return Boundary::FinishReply;
        }
        let is_tool = matches!(kind, "tool_call" | "tool_call_update");
        if !ingests || (is_tool && known_call) {
            return Boundary::Nothing;
        }
        if kind == "agent_message_chunk" {
            self.ends_in_text = true;
        } else if is_tool {
            self.ends_in_text = false;
        }
        self.opens(steers)
    }

    pub(crate) fn permission(&mut self, known_call: bool, steers: Steers) -> Boundary {
        if known_call {
            Boundary::Nothing
        } else {
            self.opens(steers)
        }
    }

    pub(crate) fn user_input(&mut self, steers: Steers) -> Boundary {
        self.opens(steers)
    }

    pub(crate) fn reply_resumed(&mut self) {
        self.reply_open = true;
        self.answered = false;
    }
}

/// `extractAntigravityElicitationForm`: agy's ask_question sends each question as choice `qN` with
/// an "Other" text field `qN_other`, the question in the field's title and the keys in lexical
/// order (q1, q10, q2).
#[derive(Clone, Debug)]
pub(crate) struct AskForm {
    pub questions: Vec<Value>,
    /// The offered values of each multi-select whose typed answers have a field of their own.
    typed: HashMap<String, HashSet<String>>,
}

impl AskForm {
    pub(crate) fn of(params: &Value, questions: &[Value]) -> Option<Self> {
        let properties = params["requestedSchema"]["properties"].as_object()?;
        if params["mode"] != "form" {
            return None;
        }
        let id = |question: &Value| question["id"].as_str().unwrap_or_default().to_owned();
        // The shared parser folds a single choice's `qN_other`; a multi-select's is folded here.
        let typed: HashMap<String, HashSet<String>> = questions
            .iter()
            .filter(|question| question["multiSelect"] == true)
            .filter(|question| {
                properties
                    .get(&format!("{}_other", id(question)))
                    .is_some_and(|field| field["type"] == "string" && field["title"] == "Other")
            })
            .map(|question| {
                let values = question["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|option| {
                        option["value"]
                            .as_str()
                            .or_else(|| option["label"].as_str())
                    })
                    .map(str::to_owned)
                    .collect();
                (id(question), values)
            })
            .collect();
        let mut shown: Vec<Value> = questions
            .iter()
            .filter(|question| {
                id(question)
                    .strip_suffix("_other")
                    .is_none_or(|owner| !typed.contains_key(owner))
            })
            .cloned()
            .collect();
        let number = |question: &Value| {
            let id = id(question);
            let digits = id.strip_prefix('q')?;
            digits
                .bytes()
                .all(|byte| byte.is_ascii_digit())
                .then(|| digits.parse::<u64>().ok())
                .flatten()
        };
        if shown.iter().all(|question| number(question).is_some()) {
            shown.sort_by_key(|question| number(question));
        }
        for (index, question) in shown.iter_mut().enumerate() {
            let id = id(question);
            if typed.contains_key(&id) {
                question["allowCustomAnswer"] = json!(true);
            }
            let Some(field) = properties.get(&id) else {
                continue;
            };
            let described = field.get("description").is_some_and(|description| {
                description
                    .as_str()
                    .is_none_or(|text| !text.trim().is_empty())
            });
            let title = field["title"].as_str().unwrap_or_default().trim();
            if !described && !title.is_empty() {
                question["header"] = json!(format!("Question {}", index + 1));
                question["question"] = json!(title);
            }
        }
        Some(Self {
            questions: shown,
            typed,
        })
    }

    /// Typed text and attachment references, appended to the selection, go to `qN_other`.
    pub(crate) fn prepared(&self, answers: &Map<String, Value>) -> Map<String, Value> {
        let mut prepared = answers.clone();
        for (id, values) in &self.typed {
            let (selected, extra): (Vec<&str>, Vec<&str>) = match answers.get(id) {
                Some(Value::String(text)) => (Vec::new(), vec![text]),
                Some(Value::Array(items)) => items
                    .iter()
                    .filter_map(Value::as_str)
                    .partition(|item| values.contains(*item)),
                _ => continue,
            };
            if extra.is_empty() {
                continue;
            }
            if selected.is_empty() {
                prepared.shift_remove(id);
            } else {
                prepared.insert(id.clone(), json!(selected));
            }
            prepared.insert(format!("{id}_other"), json!(extra.join("\n")));
        }
        prepared
    }
}
