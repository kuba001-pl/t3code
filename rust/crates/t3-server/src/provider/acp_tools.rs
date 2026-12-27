//! ACP tool calls: the state the agent's updates merge into and the turn item they become.
//!
//! Ports the tool half of `provider-acp`'s `runtimeModel.ts`, `buildAcpStandardToolTurnItem` and
//! `toolActivity.ts`'s presentation.

use std::fmt::Write as _;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use super::acp_permission::{ChangedPaths, changed_paths, merge_paths};
use super::claude_tools::viewed_image;
use super::cursor_adapter::{read_tool_label, search_tool_label};

const CONTENT_MAX_CHARS: usize = 8_000;
const TRUNCATION_MARKER: &str = "[Earlier output truncated]\n\n";
/// `TOOL_UPDATE_PERSIST_EVERY` and `TOOL_CALL_UPDATE_COALESCE_LIMIT`.
const SHOW_EVERY: usize = 10;
const RAW_OUTPUT_TEXT_FIELDS: [&str; 4] = ["content", "stdout", "stderr", "output"];

/// `AcpToolCallState`.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolState {
    pub id: String,
    pub kind: Option<String>,
    /// The presented title, e.g. "Ran command"; `data.title` keeps the agent's own.
    pub title: Option<String>,
    /// `pending`, `inProgress`, `completed` or `failed`.
    pub status: Option<&'static str>,
    pub command: Option<String>,
    pub detail: Option<String>,
    /// Antigravity's command as sent, for its approval card, until the call ends.
    pub approval_command: Option<String>,
    pub data: Map<String, Value>,
    /// Every path the call was seen changing; `None` when some could not be read.
    pub changed_paths: ChangedPaths,
}

fn js_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn trimmed(value: Option<&Value>) -> Option<String> {
    value?
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn non_empty_record(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value?.as_object().filter(|record| !record.is_empty())
}

/// `normalizeCommandValue`.
fn command_value(value: Option<&Value>) -> Option<String> {
    if let Some(text) = trimmed(value) {
        return Some(text);
    }
    let parts: Vec<&str> = value?
        .as_array()?
        .iter()
        .filter_map(|part| part.as_str().map(str::trim).filter(|part| !part.is_empty()))
        .collect();
    (!parts.is_empty()).then(|| parts.join(" "))
}

fn command_in_title(title: Option<&str>) -> Option<String> {
    static QUOTED: LazyLock<Regex> = LazyLock::new(|| Regex::new("`([^`]+)`").expect("regex"));
    let command = QUOTED.captures(title?)?[1].trim().to_owned();
    (!command.is_empty()).then_some(command)
}

fn input_command(raw_input: Option<&Value>) -> Option<String> {
    let input = raw_input?.as_object()?;
    if let Some(command) = command_value(input.get("command")) {
        return Some(command);
    }
    let executable = trimmed(input.get("executable"))?;
    Some(match command_value(input.get("args")) {
        Some(args) => format!("{executable} {args}"),
        None => executable,
    })
}

/// `retainedToolCallOutputTail`.
fn retained_tail(text: &str) -> Option<String> {
    let length = js_len(text);
    if length <= CONTENT_MAX_CHARS
        || (text.starts_with(TRUNCATION_MARKER)
            && length <= CONTENT_MAX_CHARS + TRUNCATION_MARKER.len())
    {
        return None;
    }
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut start = units.len() - CONTENT_MAX_CHARS;
    while units
        .get(start)
        .is_some_and(|unit| (0xDC00..=0xDFFF).contains(unit))
    {
        start += 1;
    }
    Some(String::from_utf16_lossy(&units[start..]))
}

fn bound_text(text: &str) -> String {
    retained_tail(text).map_or_else(
        || text.to_owned(),
        |tail| format!("{TRUNCATION_MARKER}{tail}"),
    )
}

fn content_text(entry: &Value) -> Option<&str> {
    (entry["type"] == "content" && entry["content"]["type"] == "text")
        .then(|| entry["content"]["text"].as_str())
        .flatten()
}

fn text_entry(text: &str) -> Value {
    json!({"type": "content", "content": {"type": "text", "text": text}})
}

/// `extractTextContentFromToolCallContent`: the joined text and the bounded entries.
fn bounded_content(content: &[Value]) -> (Option<String>, Vec<Value>) {
    let chunks: Vec<&str> = content
        .iter()
        .filter_map(|entry| content_text(entry).map(str::trim))
        .filter(|text| !text.is_empty())
        .collect();
    let bounded_each = || {
        content
            .iter()
            .map(|entry| match content_text(entry) {
                Some(text) if js_len(text) > CONTENT_MAX_CHARS => {
                    let short = text.trim();
                    text_entry(&bound_text(if short.is_empty() { text } else { short }))
                }
                _ => entry.clone(),
            })
            .collect()
    };
    if chunks.is_empty() {
        return (None, bounded_each());
    }
    let joined = chunks.join("\n");
    let Some(tail) = retained_tail(&joined) else {
        return (Some(joined), bounded_each());
    };
    let total = js_len(&joined);
    let tail_start = total.saturating_sub(js_len(&tail));
    let (mut offset, mut seen, mut marked) = (0, false, false);
    let mut kept = Vec::new();
    for entry in content {
        let Some(text) = content_text(entry) else {
            kept.push(entry.clone());
            continue;
        };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        if seen {
            offset += 1;
        }
        seen = true;
        let units: Vec<u16> = text.encode_utf16().collect();
        let (start, end) = (offset, offset + units.len());
        offset = end;
        let from = start.max(tail_start);
        if end <= from {
            continue;
        }
        let mut piece = String::from_utf16_lossy(&units[from - start..]);
        if !marked {
            piece.insert_str(0, TRUNCATION_MARKER);
            marked = true;
        }
        kept.push(text_entry(&piece));
    }
    (Some(format!("{TRUNCATION_MARKER}{tail}")), kept)
}

/// `sanitizeAcpToolCallContent`: what a stored entry keeps. Images and files are named, not kept.
fn shown_content(entry: &Value) -> Value {
    match entry["type"].as_str() {
        Some("content") => text_entry(&display_text(&entry["content"]).unwrap_or_default()),
        Some("diff") => {
            let fields = if entry.get("changes").is_some() {
                &["type", "changes", "patch"][..]
            } else {
                &["type", "path", "oldText", "newText"][..]
            };
            let kept = fields
                .iter()
                .filter_map(|field| Some(((*field).to_owned(), entry.get(*field)?.clone())));
            Value::Object(kept.collect())
        }
        Some("terminal") => json!({"type": "terminal", "terminalId": entry["terminalId"]}),
        _ => json!({"type": "_t3_unknown", "originalType": entry["originalType"], "raw": null}),
    }
}

fn bound_raw_output(raw_output: &Value) -> Value {
    let mut bounded = raw_output.clone();
    if let Value::Object(record) = &mut bounded {
        for field in RAW_OUTPUT_TEXT_FIELDS {
            if let Some(Value::String(text)) = record.get_mut(field)
                && js_len(text) > CONTENT_MAX_CHARS
            {
                *text = bound_text(text);
            }
        }
    }
    bounded
}

/// `locationsFromToolCallInput`.
fn locations(call: &Value) -> Option<Vec<Value>> {
    if let Some(given) = call.get("locations")
        && (given.is_null() || given.as_array().is_some_and(Vec::is_empty))
    {
        return Some(Vec::new());
    }
    let mut found: Vec<Value> = Vec::new();
    let mut add = |location: Value| {
        let path = location["path"].as_str().unwrap_or_default();
        if !path.trim().is_empty() && !found.iter().any(|known| known["path"] == path) {
            found.push(location);
        }
    };
    for location in call["locations"].as_array().into_iter().flatten() {
        add(location.clone());
    }
    for entry in call["content"].as_array().into_iter().flatten() {
        if entry["type"] == "diff" {
            add(json!({"path": entry["path"]}));
        }
    }
    for source in ["rawInput", "rawOutput"] {
        for key in ["path", "filePath", "file_path"] {
            add(json!({"path": call[source][key]}));
        }
    }
    (!found.is_empty()).then_some(found)
}

fn normalized_status(status: &Value) -> Option<&'static str> {
    match status.as_str()? {
        "pending" => Some("pending"),
        "in_progress" | "inProgress" => Some("inProgress"),
        "completed" => Some("completed"),
        "failed" | "cancelled" => Some("failed"),
        _ => None,
    }
}

/// `collectToolFilePaths(data)[0]`.
fn primary_path(value: &Value, depth: usize) -> Option<String> {
    if depth > 4 {
        return None;
    }
    if let Some(items) = value.as_array() {
        return items.iter().find_map(|item| primary_path(item, depth + 1));
    }
    let record = value.as_object()?;
    [
        "path",
        "filePath",
        "file_path",
        "relativePath",
        "filename",
        "fileName",
        "newPath",
        "oldPath",
    ]
    .iter()
    .find_map(|key| {
        record
            .get(*key)?
            .as_str()
            .filter(|path| !path.trim().is_empty())
            .map(str::to_owned)
    })
    .or_else(|| {
        [
            "locations",
            "item",
            "input",
            "result",
            "rawInput",
            "data",
            "changes",
        ]
        .iter()
        .find_map(|key| primary_path(record.get(*key)?, depth + 1))
    })
}

/// `isEquivalent` of two labels.
fn equivalent(left: &str, right: &str) -> bool {
    let normalize = |text: &str| {
        let mut words: Vec<&str> = text.split_whitespace().collect();
        if words.len() > 1
            && words.last().is_some_and(|last| {
                ["complete", "completed", "started"]
                    .iter()
                    .any(|word| last.eq_ignore_ascii_case(word))
            })
        {
            words.pop();
        }
        words.join(" ").to_lowercase()
    };
    normalize(left) == normalize(right)
}

/// `stripTrailingExitCode`.
fn without_exit_code(text: &str) -> Option<String> {
    static EXIT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\s*<exited with exit code \d+>\s*$").expect("regex"));
    let text = EXIT.replace(text.trim(), "").trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// `deriveToolActivityPresentation`: the summary and detail of one update's fields.
fn presentation(
    kind: Option<&str>,
    title: Option<&str>,
    detail: Option<&str>,
    data: &Map<String, Value>,
) -> (String, Option<String>) {
    let record = Value::Object(data.clone());
    match kind {
        Some("execute") => (
            "Ran command".into(),
            command_value(data.get("command"))
                .or_else(|| input_command(data.get("rawInput")))
                .or_else(|| command_in_title(title)),
        ),
        Some("read") => (
            primary_path(&record, 0)
                .map_or_else(|| "Read file".into(), |path| read_tool_label(&path)),
            None,
        ),
        Some("edit" | "delete" | "move" | "write") => {
            ("Changed files".into(), primary_path(&record, 0))
        }
        Some("search" | "fetch") => {
            let input = data.get("rawInput").filter(|i| i.is_object());
            (
                input
                    .and_then(|input| search_tool_label(input, None))
                    .unwrap_or_else(|| "Searched files".into()),
                None,
            )
        }
        _ => {
            let summary = title.unwrap_or("Tool").to_owned();
            let detail = detail
                .and_then(without_exit_code)
                .filter(|detail| !equivalent(detail, &summary));
            (summary, detail)
        }
    }
}

/// `makeToolCallState` of a `tool_call`, `tool_call_update` or permission's `toolCall`.
pub fn parse(call: &Value, fallback_status: Option<&'static str>) -> Option<ToolState> {
    let id = trimmed(call.get("toolCallId"))?;
    let title = trimmed(call.get("title"));
    let kind = trimmed(call.get("kind"));
    let raw_input = call.get("rawInput");
    let command = input_command(raw_input).or_else(|| {
        (kind.as_deref() == Some("execute"))
            .then(|| command_in_title(title.as_deref()))
            .flatten()
    });
    let (text, content) = call["content"].as_array().map_or((None, None), |content| {
        let (text, content) = bounded_content(content);
        (text, Some(content))
    });
    let mut data = Map::new();
    data.insert("toolCallId".into(), json!(id));
    for (key, field) in [
        ("name", "name"),
        ("title", "title"),
        ("kind", "kind"),
        ("status", "status"),
        ("content", "content"),
        ("rawInput", "rawInput"),
        ("meta", "_meta"),
    ] {
        if call.get(field).is_some_and(Value::is_null) {
            data.insert(key.into(), Value::Null);
        }
    }
    if let Some(name) = call.get("name").filter(|name| !name.is_null()) {
        data.insert("name".into(), name.clone());
    }
    for (key, value) in [("kind", &kind), ("title", &title), ("command", &command)] {
        if let Some(value) = value {
            data.insert(key.into(), json!(value));
        }
    }
    if let Some(raw_input) = raw_input {
        data.insert("rawInput".into(), raw_input.clone());
    }
    if let Some(meta) = call.get("_meta").filter(|meta| meta.is_object()) {
        data.insert("meta".into(), meta.clone());
    }
    if let Some(raw_output) = call.get("rawOutput") {
        data.insert("rawOutput".into(), bound_raw_output(raw_output));
    }
    if let Some(content) = content {
        let content = content.iter().map(shown_content).collect();
        data.insert("content".into(), Value::Array(content));
    }
    if let Some(locations) = locations(call) {
        data.insert("locations".into(), Value::Array(locations));
    }
    let own_title = title.as_deref().filter(|title| {
        !title.eq_ignore_ascii_case("terminal") && !title.eq_ignore_ascii_case("tool call")
    });
    let detail = command.as_deref().or(own_title).or(text.as_deref());
    let (shown_title, shown_detail) =
        if title.is_some() || kind.is_some() || command.is_some() || text.is_some() {
            let (summary, detail) = presentation(kind.as_deref(), title.as_deref(), detail, &data);
            // A titleless update omits an unchanged title; the fallback must not replace it.
            let named = title.is_some() || summary != "Tool";
            (named.then_some(summary), detail)
        } else {
            (None, None)
        };
    Some(ToolState {
        id,
        kind,
        title: shown_title,
        status: normalized_status(&call["status"]).or(fallback_status),
        command,
        detail: shown_detail,
        approval_command: None,
        data,
        changed_paths: changed_paths(call),
    })
}

/// `mergeToolCallState`.
pub fn merge(previous: Option<&ToolState>, next: ToolState) -> ToolState {
    let cleared = |key: &str| next.data.get(key).is_some_and(Value::is_null);
    let keep = |key: &str, value: Option<String>, before: Option<&String>| {
        if cleared(key) {
            value
        } else {
            value.or_else(|| before.cloned())
        }
    };
    let kind = keep(
        "kind",
        next.kind.clone(),
        previous.and_then(|p| p.kind.as_ref()),
    );
    let title = keep(
        "title",
        next.title.clone(),
        previous.and_then(|p| p.title.as_ref()),
    );
    let status = if cleared("status") {
        next.status
    } else {
        next.status.or(previous.and_then(|p| p.status))
    };
    let mut data = previous.map(|p| p.data.clone()).unwrap_or_default();
    for (key, value) in &next.data {
        data.insert(key.clone(), value.clone());
    }
    data.retain(|_, value| !value.is_null());
    if let Some(previous) = previous
        && !cleared("rawInput")
    {
        // An empty rawInput keeps the previous one: agents often resend an empty object.
        let input = non_empty_record(next.data.get("rawInput"))
            .or_else(|| non_empty_record(previous.data.get("rawInput")));
        match input {
            Some(input) => data.insert("rawInput".into(), Value::Object(input.clone())),
            None => data.shift_remove("rawInput"),
        };
    }
    ToolState {
        id: next.id,
        kind,
        title,
        status,
        command: next
            .command
            .or_else(|| previous.and_then(|p| p.command.clone())),
        detail: next
            .detail
            .or_else(|| previous.and_then(|p| p.detail.clone())),
        approval_command: match next.data.get("rawInput") {
            Some(input) if !input.as_object().is_some_and(Map::is_empty) => next.approval_command,
            _ => next
                .approval_command
                .or_else(|| previous.and_then(|p| p.approval_command.clone())),
        },
        data,
        changed_paths: match previous {
            Some(previous) => merge_paths(previous.changed_paths.clone(), next.changed_paths),
            None => next.changed_paths,
        },
    }
}

impl ToolState {
    /// `toolStatus` with `stoppedToolStatus`: what an agent fails after Stop was interrupted.
    pub fn item_status(&self, stopped: bool) -> &'static str {
        match self.status {
            Some("completed") => "completed",
            Some("failed") if stopped => "interrupted",
            Some("failed") => "failed",
            Some("pending") => "pending",
            Some("requiresAction") => "waiting",
            _ => "running",
        }
    }

    /// `setToolOutputText`.
    #[must_use]
    pub fn with_output(mut self, text: String) -> Self {
        let output = json!({"type": "Text", "text": text});
        self.data.insert("rawOutput".into(), output);
        self
    }

    /// `appendToolOutputText`.
    #[must_use]
    pub fn with_more_output(self, text: &str) -> Self {
        if text.is_empty() {
            return self;
        }
        let output = self.data.get("rawOutput").unwrap_or(&Value::Null);
        let shown = output
            .as_str()
            .or_else(|| output["text"].as_str())
            .map(str::to_owned)
            .or_else(|| text_from(output))
            .unwrap_or_default();
        self.with_output(format!("{shown}{text}"))
    }

    /// `appendToolContentText`: extends the last text entry.
    #[must_use]
    pub fn with_more_content(mut self, text: &str) -> Self {
        let mut content = match self.data.get("content") {
            Some(Value::Array(content)) => content.clone(),
            _ => Vec::new(),
        };
        match content.last_mut() {
            Some(last) if content_text(last).is_some() => {
                let joined = format!("{}{text}", content_text(last).unwrap_or_default());
                last["content"]["text"] = json!(joined);
            }
            _ => content.push(text_entry(text)),
        }
        self.data.insert("content".into(), Value::Array(content));
        self
    }

    pub fn ended(&self) -> bool {
        matches!(self.status, Some("completed" | "failed"))
    }

    fn content_texts(&self) -> Vec<&str> {
        self.data
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|entry| content_text(entry).unwrap_or_default())
            .collect()
    }

    /// `toolCallVisibleOutputChanged`.
    fn output_changed(&self, next: &Self) -> bool {
        self.detail != next.detail
            || self.data.get("locations") != next.data.get("locations")
            || self.content_texts() != next.content_texts()
            || self.data.get("rawOutput") != next.data.get("rawOutput")
    }

    /// `resolvedPathInfo`: the path, and whether it is only a search query.
    fn path_info(&self) -> Option<(String, bool)> {
        let located = self
            .data
            .get("locations")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find_map(|location| location["path"].as_str().filter(|p| !p.trim().is_empty()));
        if let Some(path) = located {
            return Some((path.to_owned(), false));
        }
        let input = self.data.get("rawInput")?;
        for key in ["path", "filePath", "file_path", "url"] {
            if let Some(path) = input[key].as_str().filter(|p| !p.trim().is_empty()) {
                return Some((path.to_owned(), false));
            }
        }
        ["query", "pattern"]
            .iter()
            .find_map(|key| trimmed(input.get(*key)))
            .map(|path| (path, true))
    }

    pub fn path(&self) -> Option<String> {
        self.path_info().map(|(path, _)| path.trim().to_owned())
    }
}

/// The row of a compaction the agent reports itself.
pub fn compaction_item(item: &mut Value, tool: &ToolState, status: &str, used: Option<&Value>) {
    let text = |key: &str| tool.data.get(key).and_then(text_from);
    item["type"] = json!("compaction");
    let error = (status == "failed")
        .then(|| text("compactionError"))
        .flatten();
    let summary = error
        .filter(|error| !error.is_empty())
        .or_else(|| text("rawOutput"))
        .or_else(|| text("content"));
    if let Some(summary) = summary {
        item["summary"] = json!(summary);
    }
    if let Some(used) = used {
        item["beforeTokenCount"] = used.clone();
    }
}

/// `acpContentBlockDisplayText`.
pub fn display_text(content: &Value) -> Option<String> {
    let short = |value: &Value, maximum: usize| -> String {
        value
            .as_str()
            .unwrap_or_default()
            .trim()
            .chars()
            .take(maximum)
            .collect()
    };
    let uri = |value: &Value| {
        let uri = short(value, 4_096);
        if uri.to_lowercase().starts_with("data:") {
            String::new()
        } else {
            uri
        }
    };
    let labelled = |name: &str, mime: String, uri: String| {
        let mime = if mime.is_empty() {
            mime
        } else {
            format!(" ({mime})")
        };
        let uri = if uri.is_empty() {
            uri
        } else {
            format!(": {uri}")
        };
        format!("[ACP {name}{mime}{uri}]")
    };
    let known_mime = |value: &Value| {
        let mime = short(value, 256);
        if mime.is_empty() {
            "unknown type".into()
        } else {
            mime
        }
    };
    let text =
        |value: &Value| -> Option<String> { Some(value.as_str()?.chars().take(65_536).collect()) };
    match content["type"].as_str()? {
        "text" => text(&content["text"]),
        "resource_link" => {
            let label = [&content["title"], &content["name"]]
                .into_iter()
                .map(|value| short(value, 512))
                .find(|label| !label.is_empty())
                .unwrap_or_else(|| "resource".into());
            let description = short(&content["description"], 2_048);
            let uri = uri(&content["uri"]);
            let mut shown = label;
            if !description.is_empty() {
                shown = format!("{shown}: {description}");
            }
            if !uri.is_empty() {
                shown = format!("{shown}\n{uri}");
            }
            Some(shown)
        }
        "resource" => text(&content["resource"]["text"]).or_else(|| {
            Some(labelled(
                "binary resource",
                short(&content["resource"]["mimeType"], 256),
                uri(&content["resource"]["uri"]),
            ))
        }),
        "image" => Some(labelled(
            "image",
            known_mime(&content["mimeType"]),
            uri(&content["uri"]),
        )),
        "audio" => Some(labelled(
            "audio",
            known_mime(&content["mimeType"]),
            String::new(),
        )),
        kind => {
            let kind = content["originalType"].as_str().unwrap_or(kind);
            Some(format!(
                "[Unsupported ACP content: {}]",
                short(&json!(kind), 128)
            ))
        }
    }
}

/// `shouldPersistToolUpdate`: how many of a call's updates went unshown since the last one.
#[derive(Default)]
pub struct Pace {
    unshown: usize,
}

impl Pace {
    /// Whether the merged update of a call last seen as `previous` is shown.
    pub fn shows(&mut self, previous: Option<&ToolState>, next: &ToolState) -> bool {
        let shown = next.ended()
            || previous.is_none_or(|before| {
                before.status != next.status
                    || before.title != next.title
                    || before.output_changed(next)
            })
            || self.unshown + 1 >= SHOW_EVERY;
        self.unshown = if shown { 0 } else { self.unshown + 1 };
        shown
    }
}

fn byte_text(value: &Value) -> Option<String> {
    let bytes = value
        .as_array()?
        .iter()
        .map(|byte| byte.as_i64().map(|byte| byte as u8))
        .collect::<Option<Vec<u8>>>()?;
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    (!text.is_empty()).then(|| text.to_owned())
}

/// `textFromUnknown`.
pub fn text_from(value: &Value) -> Option<String> {
    if let Some(text) = value.as_str() {
        return Some(text.to_owned());
    }
    if let Some(text) = byte_text(value) {
        return Some(text);
    }
    match value {
        Value::Array(items) => {
            let parts: Vec<String> = items
                .iter()
                .filter_map(text_from)
                .filter(|text| !text.is_empty())
                .collect();
            (!parts.is_empty()).then(|| parts.join("\n"))
        }
        Value::Object(record) => [
            "output_for_prompt",
            "stdout",
            "stderr",
            "output",
            "combinedOutput",
            "combined_output",
            "content",
            "text",
            "message",
        ]
        .iter()
        .find_map(|key| text_from(record.get(*key)?).filter(|text| !text.is_empty()))
        .or_else(|| {
            ["Result", "result"]
                .iter()
                .find_map(|key| record.get(*key).filter(|result| result.is_object()))
                .and_then(text_from)
        }),
        _ => None,
    }
}

fn exit_code(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    ["exitCode", "exit_code", "code"]
        .iter()
        .find_map(|key| value.get(*key)?.as_i64())
}

fn diffs(content: Option<&Value>) -> Vec<&Value> {
    content
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|entry| entry["type"] == "diff")
        .collect()
}

/// `structuredFileChanges`.
fn file_changes(content: Option<&Value>) -> Vec<Value> {
    diffs(content)
        .into_iter()
        .flat_map(|diff| diff["changes"].as_array().into_iter().flatten())
        .filter_map(|change| {
            let mut out = Map::new();
            out.insert("operation".into(), json!(trimmed(change.get("operation"))?));
            out.insert("path".into(), json!(trimmed(change.get("path"))?));
            for key in ["oldPath", "fileType", "mimeType"] {
                if let Some(value) = trimmed(change.get(key)) {
                    out.insert(key.into(), json!(value));
                }
            }
            Some(Value::Object(out))
        })
        .collect()
}

/// `acpToolCallDiffUnpreviewable`.
fn unpreviewable(content: Option<&Value>) -> bool {
    content
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|entry| {
            matches!(
                entry["patch"]["format"].as_str(),
                Some("omitted" | "snippet")
            )
        })
}

/// `ACP_V1_DIFF_MAX_EDITS`: a longer edit has no preview; the checkpoint diff shows it.
const DIFF_MAX_EDITS: usize = 1_000;

fn unified_patch(path: &str, old_text: Option<&str>, new_text: &str) -> Option<String> {
    let old = old_text.unwrap_or("");
    let diff = similar::TextDiff::from_lines(old, new_text);
    if !old.is_empty() && !new_text.is_empty() {
        let edits = diff
            .iter_all_changes()
            .filter(|change| change.tag() != similar::ChangeTag::Equal)
            .count();
        if edits > DIFF_MAX_EDITS {
            return None;
        }
    }
    let mut patch = String::new();
    for hunk in diff.unified_diff().context_radius(3).iter_hunks() {
        // jsdiff always writes both line counts; `similar` leaves out a count of one.
        let (Some(first), Some(last)) = (hunk.ops().first(), hunk.ops().last()) else {
            continue;
        };
        let range = |start: usize, end: usize| {
            let from = if start == end { start } else { start + 1 };
            format!("{from},{}", end - start)
        };
        let _ = writeln!(
            patch,
            "@@ -{} +{} @@",
            range(first.old_range().start, last.old_range().end),
            range(first.new_range().start, last.new_range().end)
        );
        for change in hunk.iter_changes() {
            let _ = write!(patch, "{}{}", change.tag(), change.value());
            if change.missing_newline() {
                patch.push_str("\n\\ No newline at end of file\n");
            }
        }
    }
    let from = old_text.map_or("/dev/null", |_| path);
    (!patch.is_empty()).then(|| format!("--- {from}\n+++ {path}\n{patch}"))
}

/// `acpToolCallDiffPatch`.
pub fn diff_patch(content: Option<&Value>) -> Option<String> {
    if unpreviewable(content) {
        return None;
    }
    let patches: Vec<(String, Option<&str>)> = diffs(content)
        .into_iter()
        .filter_map(|diff| {
            if let Some(text) = diff["patch"]["text"].as_str() {
                let change = diff["changes"]
                    .as_array()
                    .filter(|changes| changes.len() == 1)
                    .map(|changes| &changes[0]);
                if diff["patch"]["format"] == "git_patch"
                    && text.trim_start().starts_with("@@ ")
                    && let Some(change) = change
                    && let Some(path) = change["path"].as_str()
                {
                    let from = json!(format!("a/{}", change["oldPath"].as_str().unwrap_or(path)));
                    let to = json!(format!("b/{path}"));
                    let side = |gone: &str, name: &Value| {
                        if change["operation"] == gone {
                            "/dev/null".to_owned()
                        } else {
                            name.to_string()
                        }
                    };
                    return Some((
                        format!(
                            "diff --git {from} {to}\n--- {}\n+++ {}\n{}",
                            side("add", &from),
                            side("delete", &to),
                            text.trim_start()
                        ),
                        None,
                    ));
                }
                return Some((text.to_owned(), None));
            }
            let path = diff["path"].as_str()?;
            let patch = unified_patch(path, diff["oldText"].as_str(), diff["newText"].as_str()?)?;
            Some((patch, Some(path)))
        })
        .collect();
    let git = patches
        .iter()
        .any(|(text, _)| text.lines().any(|line| line.starts_with("diff --git ")));
    let sections: Vec<String> = patches
        .into_iter()
        .map(|(text, path)| match path {
            Some(path) if git => format!(
                "diff --git {} {}\n{text}",
                json!(format!("a/{path}")),
                json!(format!("b/{path}"))
            ),
            _ => text,
        })
        .collect();
    (!sections.is_empty()).then(|| sections.join("\n"))
}

/// `trimCitationUrl`: prose ends a URL in punctuation or an unmatched closing bracket.
fn trim_citation_url(raw: &str) -> String {
    let mut url = raw;
    loop {
        let short = url.trim_end_matches(['.', ',', ';', ':']);
        let open = match short.chars().last() {
            Some(')') => Some('('),
            Some(']') => Some('['),
            _ => None,
        };
        let close = short.chars().last().unwrap_or_default();
        if open.is_some_and(|open| short.matches(open).count() < short.matches(close).count()) {
            url = &short[..short.len() - 1];
        } else if short == url {
            return url.to_owned();
        } else {
            url = short;
        }
    }
}

/// `acpBackendWebSearch`: the query and result URLs of a search the agent's own backend ran.
fn backend_web_search(
    raw_input: Option<&Value>,
    raw_output: Option<&Value>,
    title: Option<&str>,
) -> Option<(Option<String>, Vec<Value>)> {
    static TITLE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)^\s*(?:web search|search the web|(?:run(?:ning)?\s+)?(?:web_search|search_web)\s*$)",
        )
        .expect("regex")
    });
    static URL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"https?://[^\s<>"]+"#).expect("regex"));
    let input = raw_input.unwrap_or(&Value::Null);
    let output = raw_output.unwrap_or(&Value::Null);
    let variant = input["variant"].as_str().unwrap_or_default().to_lowercase();
    let known = [
        "xsearch",
        "websearch",
        "web_search",
        "search_web",
        "web-search",
    ];
    if !known.contains(&variant.as_str())
        && output["action"]["type"] != "search"
        && !TITLE.is_match(title.unwrap_or_default())
    {
        return None;
    }
    let args: Value = output["input"]
        .as_str()
        .and_then(|text| serde_json::from_str(text).ok())
        .filter(Value::is_object)
        .unwrap_or_default();
    let args_text = args
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| match value {
            Value::String(text) => Some(format!("{key}: {text}")),
            Value::Number(number) => Some(format!("{key}: {number}")),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(", ");
    let query = [
        &output["action"]["query"],
        &args["query"],
        &input["query"],
        &input["search_query"],
        &input["q"],
        &json!(args_text),
    ]
    .into_iter()
    .find_map(|value| trimmed(Some(value)));
    let mut urls: Vec<String> = Vec::new();
    let mut add = |url: String| {
        if !urls.contains(&url) {
            urls.push(url);
        }
    };
    for source in output["action"]["sources"].as_array().into_iter().flatten() {
        if let Some(url) = trimmed(source.get("url")) {
            add(url);
        }
    }
    if urls.is_empty()
        && let Some(text) = raw_output.and_then(text_from)
    {
        let mut add = |url: String| {
            if !urls.contains(&url) {
                urls.push(url);
            }
        };
        for url in URL.find_iter(&text) {
            add(trim_citation_url(url.as_str()));
        }
    }
    Some((
        query,
        urls.into_iter().map(|url| json!({"url": url})).collect(),
    ))
}

/// `buildAcpStandardToolTurnItem`: writes the call's own fields into the item.
pub fn standard_item(item: &mut Value, tool: &ToolState, status: &str, cwd: &str) {
    let data = &tool.data;
    let raw_input = data.get("rawInput");
    let input_record = raw_input.filter(|input| input.is_object());
    let raw_output = data.get("rawOutput").or_else(|| data.get("content"));
    let output_text = || raw_output.and_then(text_from);
    let content = data.get("content");
    let changes = file_changes(content);
    let path = changes
        .first()
        .and_then(|change| change["path"].as_str().map(str::to_owned))
        .or_else(|| tool.path());
    let diff_text = || diff_patch(content).or_else(output_text);
    let variant = input_record
        .and_then(|input| trimmed(input.get("variant")))
        .unwrap_or_default()
        .to_lowercase();
    let command = || {
        tool.command
            .clone()
            .or_else(|| input_record.and_then(|input| trimmed(input.get("command"))))
            .or_else(|| raw_output.and_then(|output| trimmed(output.get("command"))))
            .unwrap_or_default()
    };
    let ended = matches!(status, "completed" | "failed");
    let bash_result = raw_output.is_some_and(|output| {
        trimmed(output.get("type")).is_some_and(|kind| kind.eq_ignore_ascii_case("bash"))
            && exit_code(Some(output)).is_some()
    });
    let kind = tool.kind.as_deref();
    if !changes.is_empty() {
        item["type"] = json!("file_change");
        item["fileName"] = changes[0]["path"].clone();
        item["changes"] = Value::Array(changes);
        if let Some(diff) = diff_text() {
            item["diffStr"] = json!(diff);
        }
        return;
    }
    match kind {
        Some("read") => {
            item["title"] = json!(path.as_deref().map_or_else(
                || tool.title.clone().unwrap_or_else(|| "Read file".into()),
                read_tool_label
            ));
            item["type"] = json!("dynamic_tool");
            item["toolName"] = json!("Read");
            if let Some(image) = path
                .as_deref()
                .and_then(|path| viewed_image("Read", &json!({"file_path": path})))
            {
                item["viewedImagePath"] = json!(image);
            }
            let mut input = input_record.cloned().unwrap_or_else(|| json!({}));
            if let Some((path, _)) = tool.path_info()
                && !["path", "filePath", "file_path"]
                    .iter()
                    .any(|key| input[*key] == path.as_str())
            {
                input["path"] = json!(path);
            }
            item["input"] = input;
            if let Some(output) = raw_output {
                item["output"] = output.clone();
            }
        }
        Some("search") => search_item(item, tool, input_record, raw_output, path, cwd),
        Some("edit" | "delete" | "move") => {
            item["type"] = json!("file_change");
            item["fileName"] = json!(
                path.or_else(|| tool.title.clone())
                    .unwrap_or_else(|| "File change".into())
            );
            let diffs = diffs(content);
            if let [diff] = diffs.as_slice()
                && diff["patch"]["format"] == "snippet"
                && let (Some(old), Some(new)) = (diff["oldText"].as_str(), diff["newText"].as_str())
            {
                item["oldStr"] = json!(old);
                item["newStr"] = json!(new);
            } else if !unpreviewable(content)
                && let Some(diff) = diff_text()
            {
                item["diffStr"] = json!(diff);
            }
        }
        Some("fetch") => {
            item["type"] = json!("web_search");
            if let Some(path) = path {
                item["patterns"] = json!([path]);
                let mut result = json!({"url": path});
                if let Some(snippet) = content.and_then(text_from).or_else(output_text) {
                    result["snippet"] = json!(snippet);
                }
                item["results"] = json!([result]);
            }
        }
        _ if kind == Some("execute") || variant == "monitor" || bash_result => {
            item["type"] = json!("command_execution");
            item["input"] = json!(command());
            if let Some(output) = output_text() {
                item["output"] = json!(output);
            }
            if let Some(code) = exit_code(raw_output).filter(|_| ended) {
                item["exitCode"] = json!(code);
            }
            if kind != Some("execute") && variant == "monitor" {
                item["monitor"] = json!(true);
            }
        }
        _ => {
            item["type"] = json!("dynamic_tool");
            item["toolName"] = json!(tool.title.as_deref().or(kind));
            item["input"] = raw_input
                .filter(|input| !input.is_null())
                .cloned()
                .unwrap_or_else(|| json!({}));
            if let Some(output) = raw_output {
                item["output"] = output.clone();
            }
        }
    }
}

fn search_item(
    item: &mut Value,
    tool: &ToolState,
    raw_input: Option<&Value>,
    raw_output: Option<&Value>,
    path: Option<String>,
    cwd: &str,
) {
    static BACKEND_TITLE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^\s*(?:run(?:ning)?\s+)?(?:web_search|search_web)\s*$").expect("regex")
    });
    let own_title = trimmed(tool.data.get("title"));
    let title = own_title.as_deref().or(tool.title.as_deref());
    if let Some((query, results)) = backend_web_search(raw_input, raw_output, title) {
        let label = title.unwrap_or("Web search").trim_end();
        let label = label.strip_suffix(':').unwrap_or(label);
        let label = BACKEND_TITLE.replace(label, "Web search");
        item["title"] = json!(
            query
                .as_deref()
                .map_or_else(|| label.to_string(), |query| format!("{label}: {query}"))
        );
        item["type"] = json!("web_search");
        if let Some(query) = query {
            item["patterns"] = json!([query]);
        }
        if !results.is_empty() {
            item["results"] = Value::Array(results);
        }
        return;
    }
    let from_query = tool.path_info().is_some_and(|(_, from_query)| from_query);
    let output = raw_output.and_then(text_from);
    let empty = json!({});
    let input = raw_input.unwrap_or(&empty);
    if let Some(label) = search_tool_label(input, path.as_deref()) {
        item["title"] = json!(label);
    }
    item["type"] = json!("file_search");
    let pattern = ["pattern", "query", "searchTerm", "regex", "grep", "needle"]
        .iter()
        .find_map(|key| trimmed(input.get(*key)))
        .or_else(|| path.clone());
    if let Some(pattern) = pattern {
        item["pattern"] = json!(pattern);
    }
    let Some(path) = path.filter(|_| !(from_query && output.is_none())) else {
        return;
    };
    let one_file = std::path::Path::new(cwd).join(&path).is_file();
    item["results"] = output
        .as_deref()
        .and_then(|output| parse_grep_output(output, &path, one_file))
        .map_or_else(
            || {
                let mut result = json!({"fileName": path});
                if let Some(output) = &output {
                    result["preview"] = json!(output);
                }
                json!([result])
            },
            Value::Array,
        );
}

/// `parseGrepOutput`: one result per matched line, or `None` when any line does not fit.
pub(crate) fn parse_grep_output(
    output: &str,
    root: &str,
    searched_file: bool,
) -> Option<Vec<Value>> {
    macro_rules! regex {
        ($name:ident, $pattern:expr) => {
            static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pattern).expect("regex"));
        };
    }
    regex!(
        SUMMARY,
        r"(?i)^(?:Found \d+ (?:match|file)|No (?:files|matches) found)"
    );
    regex!(NOTE, r"^\(.*\)$");
    regex!(FILE_HEADING, r"^File: (.+)$");
    regex!(NUMBERED, r"^\s*(?:(?:Line |L)(\d+): ?|(\d+):)(.*)$");
    regex!(CONTEXT, r"^\s*\d+-");
    regex!(PATH_LINE, r"^(\S.*?):(\d+):(.*)$");
    regex!(COLON_HEADING, r"^(\S.*):$");
    regex!(INDENTED_LINE, r"^\s+Line \d+:");
    regex!(RIPGREP_LINE, r"^\d+:");
    #[derive(PartialEq, Clone, Copy)]
    enum Ripgrep {
        Heading,
        Inline,
    }
    let lines: Vec<&str> = output
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    let mut matches: Vec<(String, i64, String)> = Vec::new();
    let mut notes: Vec<&str> = Vec::new();
    let mut ripgrep: Option<Ripgrep> = None;
    let root_prefix = format!("{root}:");
    // ripgrep prints no name for the one file it searched, unless `-H` repeats it.
    let mut file: Option<String> = (searched_file
        && lines.iter().all(|line| {
            line.trim().is_empty()
                || (RIPGREP_LINE.is_match(line) && *line != root && !line.starts_with(&root_prefix))
        }))
    .then(|| root.to_owned());
    for (index, line) in lines.iter().enumerate() {
        let short = line.trim();
        if short.is_empty() {
            if ripgrep == Some(Ripgrep::Heading) {
                file = None;
            }
            continue;
        }
        if matches!(short, "--" | "---") || SUMMARY.is_match(short) {
            continue;
        }
        if let Some(heading) = FILE_HEADING.captures(short) {
            file = Some(heading[1].to_owned());
            ripgrep = None;
            continue;
        }
        if let Some(name) = &file {
            if let Some(numbered) = NUMBERED.captures(line) {
                let number = numbered.get(1).or_else(|| numbered.get(2))?.as_str();
                matches.push((name.clone(), number.parse().ok()?, numbered[3].to_owned()));
                continue;
            }
            if CONTEXT.is_match(line) {
                return None;
            }
        }
        let next_line = lines.get(index + 1).copied().unwrap_or_default();
        let colon_heading = COLON_HEADING.captures(line.trim_end());
        let inline = if colon_heading.is_some() && INDENTED_LINE.is_match(next_line) {
            None
        } else {
            PATH_LINE.captures(line)
        };
        if ripgrep != Some(Ripgrep::Inline) && RIPGREP_LINE.is_match(next_line) {
            // Two inline rows can also look like a bare heading and its numbered match.
            if ripgrep.is_none() && PATH_LINE.is_match(next_line) && PATH_LINE.is_match(short) {
                return None;
            }
            file = Some((*line).to_owned());
            ripgrep = Some(Ripgrep::Heading);
            continue;
        }
        if let Some(inline) = inline {
            ripgrep = Some(Ripgrep::Inline);
            matches.push((
                inline[1].to_owned(),
                inline[2].parse().ok()?,
                inline[3].to_owned(),
            ));
            continue;
        }
        if let Some(heading) = colon_heading {
            file = Some(heading[1].to_owned());
            ripgrep = None;
            continue;
        }
        if NOTE.is_match(short) {
            notes.push(short);
            continue;
        }
        if !line.trim_end().contains(char::is_whitespace) {
            file = Some((*line).to_owned());
            ripgrep = None;
            continue;
        }
        return None;
    }
    if matches.is_empty()
        || matches
            .iter()
            .any(|(name, line, _)| *line < 1 || name.trim().is_empty())
    {
        return None;
    }
    let joined = notes.join("\n");
    let mut note = String::new();
    let mut note_length = 0;
    for character in joined.chars() {
        note_length += character.len_utf16();
        if note_length > 500 {
            note_length -= character.len_utf16();
            break;
        }
        note.push(character);
    }
    let mut budget = 8_000 - note_length;
    let mut results: Vec<Value> = matches
        .into_iter()
        .map(|(name, line, text)| {
            let mut result = json!({"fileName": name, "line": line});
            let length = js_len(&text);
            if length <= budget {
                budget -= length;
                result["preview"] = json!(text);
            }
            result
        })
        .collect();
    if !note.is_empty() {
        results.push(json!({"fileName": root, "preview": note}));
    }
    Some(results)
}

/// `T3_MCP_TOOL_NAMES`.
const T3_TOOLS: &str = "link_pull_request link_pull_requests unlink_pull_request unlink_pull_requests \
list_thread_pull_requests watch_pull_request unwatch_pull_request write_pull_request_guides \
read_pull_request_guide list_issues read_issue create_issue comment_on_issue set_issue_state \
link_issue unlink_issue list_thread_issues pull_request_read pull_request_list pull_request_create \
pull_request_update pull_request_respond pull_request_review ci_logs ci_rerun pull_request_merge \
orchestrator_capabilities delegate_task task_status task_cancel schedule_task list_scheduled_tasks \
update_scheduled_task delete_scheduled_task request_secret create_threads t3_thread_start \
t3_thread_list t3_thread_read t3_thread_send t3_thread_wait t3_workflow_stop t3_background_wait \
t3_thread_interrupt t3_worktree_handoff t3_worktree_status preview_status preview_open \
preview_navigate preview_dialog preview_snapshot preview_act preview_click preview_press \
preview_type preview_hover preview_select preview_drag preview_upload preview_scroll preview_resize \
preview_evaluate preview_wait_for preview_set_appearance preview_recording_start \
preview_recording_stop device_list device_open device_screenshot device_close \
run_scheduled_task_now t3_queue t3_pending_request t3_workflow t3_submit_output t3_queue_list \
t3_queue_read t3_queue_edit t3_queue_cancel t3_queue_reorder t3_queue_promote_to_steer \
t3_pending_request_list t3_pending_request_read t3_pending_request_respond t3_thread_configuration \
t3_thread_configure t3_thread_transfer t3_thread_fork t3_thread_merge_back t3_thread_search \
t3_thread_transfers t3_thread_organize t3_thread_update t3_worktree_list t3_preview_list \
t3_preview_close t3_environment_read t3_thread_handoff t3_environment_links t3_environment_link \
t3_environment_unlink t3_environment_preferences_update t3_theme_read t3_theme_set \
t3_mcp_servers_read t3_mcp_server_update t3_thread_launch t3_thread_import t3_project_list \
t3_project_read t3_project_create t3_project_update t3_project_delete t3_project_clone \
t3_attachment_prepare_upload t3_attachment_discard t3_thread_send_attachments html_preview \
html_render send_to_user";

/// `resolveT3McpToolId`: the T3 tool a provider's tool name refers to.
pub(super) fn t3_tool_id(name: &str) -> Option<&'static str> {
    static TOOLS: LazyLock<Vec<&str>> = LazyLock::new(|| T3_TOOLS.split(' ').collect());
    crate::orchestration::mcp_tools::resolve_t3_tool_among(Some(name), &TOOLS)
}

pub(super) fn is_t3_tool(name: &str) -> bool {
    T3_TOOLS.split(' ').any(|tool| tool == name)
}

fn is_t3_server(name: &str) -> bool {
    static SERVER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^t3[-_ ]?code$").expect("regex"));
    SERVER.is_match(name)
}

/// `AcpMcpToolCallIdentity`.
#[derive(Debug, PartialEq)]
pub struct McpCall {
    pub server: String,
    pub tool: String,
    pub input: Option<Value>,
}

impl McpCall {
    fn new(server: &str, tool: &str, input: Option<Value>) -> Self {
        Self {
            server: server.to_owned(),
            tool: tool.to_owned(),
            input,
        }
    }

    fn t3(tool: &str) -> Self {
        Self::new("t3-code", tool, None)
    }

    /// `unwrapT3ToolCallProxy`: T3's `tool_call` runs the tool its input names.
    fn unwrap_proxy(self, raw_input: Option<&Value>) -> Self {
        if !is_t3_server(&self.server) || self.tool != "tool_call" {
            return self;
        }
        let inner = raw_input.and_then(|input| {
            if input["name"].is_string() {
                Some(input)
            } else {
                Some(&input["arguments"]).filter(|arguments| arguments.is_object())
            }
        });
        let Some(name) = inner
            .and_then(|inner| trimmed(inner.get("name")))
            .filter(|name| !matches!(name.as_str(), "tool_call" | "tool_search"))
        else {
            return self;
        };
        let input = inner
            .map(|inner| inner["arguments"].clone())
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        Self::new("t3-code", &name, Some(input))
    }
}

/// `acpMcpFallbackInput`.
fn fallback_input(text: &str) -> Option<Value> {
    let text = text.trim();
    let bare = text
        .strip_prefix('\'')
        .and_then(|text| text.strip_suffix('\''));
    [Some(text), bare]
        .into_iter()
        .flatten()
        .find_map(|candidate| {
            let parsed: Value = serde_json::from_str(candidate).ok()?;
            let parsed = match parsed {
                Value::String(inner) => serde_json::from_str(&inner).ok()?,
                parsed => parsed,
            };
            parsed.is_object().then_some(parsed)
        })
}

/// `extractMcpToolCallIdentity`: ACP has no typed MCP calls, so agents' own marks tell them.
pub fn mcp_call(tool: &ToolState) -> Option<McpCall> {
    macro_rules! regex {
        ($name:ident, $pattern:expr) => {
            static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pattern).expect("regex"));
        };
    }
    regex!(
        TITLE_CALL,
        r"(?i)^(?:@|mcp[-_]{1,2})?t3[-_ ]?code[-_.:/ ]{1,3}([a-z0-9][a-z0-9_.-]*)(?::.*)?$"
    );
    regex!(COMMAND_CALL, r"(?s)^\s*(mcp__[A-Za-z0-9_.-]+)((?:\s.*)?)$");
    regex!(
        SUFFIX_CALL,
        r"(?i)^([a-z0-9][a-z0-9_.-]*?)(?: \(t3[-_ ]?code MCP Server\)(?::|$)|[-_.]t3[-_ ]?code$)"
    );
    regex!(BARE_CALL, r"^([A-Za-z0-9_]+)(?::\s*\{|$)");
    regex!(RUN_TITLE, r"^Run(?:ning)? ([^\s?]+)\??$");
    regex!(QUALIFIED, r"(?i)^mcp__(.+?)__(.+)$");
    regex!(EDITOR_SERVER, r"^editor_t3_?code_[0-9a-f]{8}$");
    regex!(HELP, r"^\s*(?:--help|-h)\s*$");
    regex!(
        FALLBACK_CALL,
        r#"(?:^|[\s"'=])acp-mcp-call[\s"']+([A-Za-z0-9_.-]+)(?:\s+(.+?))?\s*$"#
    );
    let null = Value::Null;
    let raw_input = tool.data.get("rawInput").filter(|input| input.is_object());
    let input = raw_input.unwrap_or(&null);
    let meta = tool.data.get("meta").unwrap_or(&null);
    let field = |key: &str| trimmed(input.get(key));
    if meta["is_mcp_tool_call"] == true
        && let (Some(server), Some(name)) = (field("server"), field("tool"))
    {
        return Some(McpCall::new(&server, &name, None).unwrap_proxy(raw_input));
    }
    if let (Some(server), Some(name)) = (field("ServerName"), field("ToolName")) {
        let arguments = Some(&input["Arguments"]).filter(|arguments| arguments.is_object());
        return Some(McpCall::new(&server, &name, arguments.cloned()).unwrap_proxy(arguments));
    }
    if let Some(server) = meta["kiro"]["serverName"]
        .as_str()
        .filter(|server| !server.is_empty())
        && let Some(name) = field("tool_id")
            .as_deref()
            .and_then(|id| id.strip_prefix(server)?.strip_prefix("::"))
            .filter(|name| !name.is_empty())
    {
        return Some(McpCall::new(server, name, None));
    }
    let server_id = trimmed(meta.get("serverId")).unwrap_or_default();
    let tool_name = trimmed(meta.get("toolName")).unwrap_or_default();
    if is_t3_server(&server_id) && !tool_name.is_empty() {
        if tool_name == "tool_call"
            || tool_name.ends_with("_tool_call")
            || tool_name.ends_with(".tool_call")
        {
            return Some(McpCall::t3("tool_call").unwrap_proxy(raw_input));
        }
        let known = T3_TOOLS.split(' ').find(|known| {
            tool_name.strip_suffix(known).is_some_and(|before| {
                !before
                    .chars()
                    .last()
                    .is_some_and(|c| c.is_ascii_alphanumeric())
            })
        });
        if let Some(known) = known {
            return Some(McpCall::t3(known));
        }
    }
    let goose = &meta["goose"]["toolCall"];
    let extension = trimmed(goose.get("extensionName")).unwrap_or_default();
    if (!server_id.is_empty() && !is_t3_server(&server_id))
        || (!extension.is_empty() && !is_t3_server(&extension))
    {
        if server_id.is_empty() || tool_name.is_empty() {
            return None;
        }
        let name = [format!("mcp__{server_id}__"), format!("mcp::{server_id}::")]
            .iter()
            .find_map(|prefix| tool_name.strip_prefix(prefix.as_str()))
            .unwrap_or(&tool_name);
        return (!name.is_empty()).then(|| McpCall::new(&server_id, name, None));
    }
    let titled = |text: &str| TITLE_CALL.captures(text).map(|found| found[1].to_owned());
    if let Some(device) = input["path"].as_str().and_then(|p| p.strip_prefix("xd://"))
        && let Some(content) = input["content"].as_str()
        && let Some(name) = titled(device).filter(|name| is_t3_tool(name))
    {
        return Some(McpCall::new("t3-code", &name, fallback_input(content)));
    }
    let command = tool.command.as_deref().unwrap_or_default();
    if let Some(call) = COMMAND_CALL.captures(command)
        && !HELP.is_match(&call[2])
        && let Some(name) = titled(&call[1]).filter(|name| is_t3_tool(name))
    {
        return Some(McpCall::t3(&name));
    }
    let own_title = tool.data.get("title").and_then(Value::as_str);
    let candidates = [
        tool.data.get("name").and_then(Value::as_str),
        meta["toolName"].as_str(),
        meta["claudeCode"]["toolName"].as_str(),
        goose["toolName"].as_str(),
        own_title,
    ];
    for candidate in candidates.into_iter().flatten().map(str::trim) {
        if let Some(found) = QUALIFIED.captures(candidate) {
            if EDITOR_SERVER.is_match(&found[1]) && is_t3_tool(&found[2]) {
                return Some(McpCall::t3(&found[2]));
            }
            if !is_t3_server(&found[1]) {
                return Some(McpCall::new(&found[1], &found[2], None));
            }
        }
        let run = RUN_TITLE.captures(candidate);
        let name = run
            .as_ref()
            .and_then(|found| found.get(1))
            .map_or(candidate, |name| name.as_str());
        let qualified =
            titled(name).or_else(|| SUFFIX_CALL.captures(name).map(|found| found[1].to_owned()));
        if qualified.as_deref() == Some("tool_call") {
            return Some(McpCall::t3("tool_call").unwrap_proxy(raw_input));
        }
        let found = qualified
            .or_else(|| BARE_CALL.captures(name).map(|found| found[1].to_owned()))
            .filter(|name| is_t3_tool(name));
        if let Some(name) = found {
            return Some(McpCall::t3(&name));
        }
    }
    [Some(command), own_title]
        .into_iter()
        .flatten()
        .find_map(|command| {
            let found = FALLBACK_CALL.captures(command)?;
            let input = found.get(2).and_then(|text| fallback_input(text.as_str()));
            let arguments = input.clone();
            Some(McpCall::new("t3-code", &found[1], input).unwrap_proxy(arguments.as_ref()))
        })
}

/// `acpMcpToolCallOutput`.
fn mcp_output(raw_output: &Value) -> Value {
    let Some(record) = raw_output
        .as_object()
        .filter(|record| record.contains_key("result") || record.contains_key("error"))
    else {
        return raw_output.clone();
    };
    let result = record
        .get("result")
        .filter(|result| result.is_object())
        .map(mcp_result_output);
    match raw_output["error"]["message"].as_str() {
        None => result.unwrap_or_else(|| raw_output.clone()),
        Some(error) => match result {
            Some(result) => json!({"error": error, "result": result}),
            None => json!({"error": error}),
        },
    }
}

/// `mcpToolResultOutput`: the structured result wins, beside a content list that has images.
pub(crate) fn mcp_result_output(result: &Value) -> Value {
    let content = result.get("content").cloned().unwrap_or_default();
    let structured = result.get("structuredContent").filter(|value| match value {
        Value::Null => false,
        Value::Object(record) => !record.is_empty(),
        Value::Array(items) => !items.is_empty(),
        _ => true,
    });
    match structured {
        Some(structured) if !crate::host::assets::tool_images::images(&content).is_empty() => {
            json!({"content": content, "structuredContent": structured})
        }
        Some(structured) => structured.clone(),
        None => content,
    }
}

/// The turn item of an MCP call. A failed T3 call keeps its error flag.
pub fn mcp_item(item: &mut Value, tool: &ToolState, call: McpCall, status: &str) {
    let null = Value::Null;
    let raw_input = tool.data.get("rawInput").filter(|input| input.is_object());
    let raw_output = tool
        .data
        .get("rawOutput")
        .or_else(|| tool.data.get("content"));
    let input = call
        .input
        .or_else(|| {
            raw_input
                .map(|input| &input["arguments"])
                .filter(|arguments| arguments.is_object())
                .cloned()
        })
        .or_else(|| raw_input.cloned())
        .unwrap_or_else(|| json!({}));
    let mut output = raw_output.map(mcp_output);
    let result = raw_output.map_or(&null, |output| &output["result"]);
    let flagged = |value: &Value| value["isError"] == true;
    if status == "completed"
        && is_t3_server(&call.server)
        && flagged(result)
        && !output.as_ref().is_some_and(flagged)
    {
        output = Some(result.clone());
    }
    item["title"] = Value::Null;
    let meta = if result.is_object() {
        &result["_meta"]
    } else {
        raw_output.map_or(&null, |output| &output["_meta"])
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
    item["type"] = json!("dynamic_tool");
    item["toolName"] = json!(format!("{}.{}", call.server, call.tool));
    item["input"] = input;
    if let Some(output) = output {
        item["output"] = output;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(call: Value) -> ToolState {
        parse(&call, Some("pending")).expect("state")
    }

    #[test]
    fn updates_merge_as_the_agent_sends_them() {
        let first = state(json!({"toolCallId": "a", "title": "Write File",
            "rawInput": {"path": "/r/a.txt", "content": "x"}}));
        assert_eq!(first.title.as_deref(), Some("Write File"));
        let next = parse(
            &json!({"toolCallId": "a", "kind": "edit", "status": "completed", "rawInput": {}}),
            None,
        )
        .expect("state");
        let merged = merge(Some(&first), next);
        assert_eq!(merged.title.as_deref(), Some("Changed files"));
        assert_eq!(merged.data["rawInput"]["path"], "/r/a.txt");
        assert_eq!(merged.item_status(true), "completed");
    }

    #[test]
    fn grep_output_becomes_one_result_per_line() {
        assert_eq!(
            parse_grep_output("src/a.rs:3:fn a() {\nsrc/b.rs:9:fn b() {", "src", false),
            Some(vec![
                json!({"fileName": "src/a.rs", "line": 3, "preview": "fn a() {"}),
                json!({"fileName": "src/b.rs", "line": 9, "preview": "fn b() {"}),
            ])
        );
        assert_eq!(
            parse_grep_output("src/a.rs\n3:fn a() {", "src", false),
            Some(vec![
                json!({"fileName": "src/a.rs", "line": 3, "preview": "fn a() {"})
            ])
        );
        assert_eq!(parse_grep_output("nothing to see here", "src", false), None);
    }

    #[test]
    fn mcp_calls_are_told_from_the_agents_marks() {
        let kiro = state(json!({"toolCallId": "a", "title": "@t3-code/task_status",
            "rawInput": {"tool_id": "t3-code::task_status", "arguments": {"taskId": "1"}},
            "_meta": {"kiro": {"serverName": "t3-code"}}}));
        assert_eq!(mcp_call(&kiro), Some(McpCall::t3("task_status")));
        let proxied = state(
            json!({"toolCallId": "a", "title": "mcp__t3-code__tool_call",
            "rawInput": {"name": "t3_queue", "arguments": {"action": "list"}}}),
        );
        assert_eq!(
            mcp_call(&proxied),
            Some(McpCall::new(
                "t3-code",
                "t3_queue",
                Some(json!({"action": "list"}))
            ))
        );
        let shell = state(json!({"toolCallId": "a", "kind": "execute", "title": "`ls -la`"}));
        assert_eq!(mcp_call(&shell), None);
    }
}
