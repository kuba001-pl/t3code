//! Wire projection of thread snapshots (`apps/server/src/orchestration-v2/WireProjection.ts`):
//! raw tool bodies stay off the wire, checkpoint file lists are capped, handoff summaries are
//! blanked. Clients fetch full bodies through `orchestration.getTurnItem`.
//!
//! String lengths follow JS: `.length` counts UTF-16 code units.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use super::mcp_tools::resolve_t3_tool;
use super::str_field;

const MAX_WIRE_CHECKPOINT_FILES: usize = 200;
const MAX_DETAIL_STRING_BYTES: usize = 32_768;
const MAX_ON_DEMAND_BYTES: usize = 256 * 1024;
const MAX_DYNAMIC_VALUE_BYTES: usize = 16_384;
const TRUNCATION_MARKER: &str = "\n… output truncated for transport";

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `truncateDetail`: keep a UTF-8 prefix within the budget and append the marker.
fn truncate_detail(value: &str, max_bytes: usize) -> String {
    if utf16_len(value) <= max_bytes && value.len() <= max_bytes {
        return value.to_owned();
    }
    let budget = max_bytes - TRUNCATION_MARKER.len();
    // `value.slice(0, budget)` in UTF-16 units; a split surrogate pair encodes as U+FFFD.
    let mut prefix = String::new();
    let mut units = 0;
    for c in value.chars() {
        let width = c.len_utf16();
        if units + width > budget {
            if units < budget {
                prefix.push('\u{FFFD}');
            }
            break;
        }
        units += width;
        prefix.push(c);
    }
    // Cut to `budget` bytes, dropping an incomplete trailing character (streaming decode).
    let mut end = prefix.len().min(budget);
    while !prefix.is_char_boundary(end) {
        end -= 1;
    }
    prefix.truncate(end);
    prefix.push_str(TRUNCATION_MARKER);
    prefix
}

fn truncate_detail_value(value: Option<&Value>) -> Option<Value> {
    value.map(|value| match value.as_str() {
        Some(text) => json!(truncate_detail(text, MAX_DETAIL_STRING_BYTES)),
        None => value.clone(),
    })
}

fn cap_checkpoint_files(value: &Value) -> Value {
    let Some(files) = value.get("files").and_then(Value::as_array) else {
        return value.clone();
    };
    if files.len() <= MAX_WIRE_CHECKPOINT_FILES || value.get("filesTotal").is_some() {
        return value.clone();
    }
    let sum = |key: &str| -> i64 {
        files
            .iter()
            .filter_map(|file| file.get(key).and_then(Value::as_i64))
            .sum()
    };
    let mut capped = value.as_object().cloned().unwrap_or_default();
    capped.insert(
        "files".into(),
        Value::from(files[..MAX_WIRE_CHECKPOINT_FILES].to_vec()),
    );
    capped.insert(
        "filesTotal".into(),
        json!({"count": files.len(), "additions": sum("additions"), "deletions": sum("deletions")}),
    );
    Value::Object(capped)
}

/// Checkpoint records: capped files; an intermediate baseline reads as conversation-only.
pub fn project_rewind_checkpoint(checkpoint: &Value) -> Value {
    let mut capped = cap_checkpoint_files(checkpoint);
    let intermediate_baseline = capped.get("appRunOrdinal").is_some_and(Value::is_null)
        && capped.get("runId").is_some_and(Value::is_null)
        && capped
            .get("ordinalWithinScope")
            .and_then(Value::as_i64)
            .is_some_and(|ordinal| ordinal > 0);
    if intermediate_baseline
        && capped.get("conversationOnly") != Some(&json!(true))
        && let Some(object) = capped.as_object_mut()
    {
        object.insert("conversationOnly".into(), json!(true));
    }
    capped
}

pub fn project_context_handoff(handoff: &Value) -> Value {
    let mut projected = handoff.as_object().cloned().unwrap_or_default();
    projected.remove("history");
    let delivery = projected.remove("delivery");
    projected.insert("summaryText".into(), json!(""));
    if let Some(delivery) = delivery {
        projected.insert(
            "delivery".into(),
            json!({
                "nativeThreadId": delivery.get("nativeThreadId").cloned().unwrap_or(Value::Null),
                "status": delivery.get("status").cloned().unwrap_or(Value::Null),
                "itemIds": [],
            }),
        );
    }
    Value::Object(projected)
}

static FAILURE_HINT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)enoent|no such|no files found|not found|commandnotfound|not recognized|cannot (?:find path|be found)|exit").expect("valid regex")
});
static FAILURE_PHRASE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)file not found|no files found|enoent|no such file|commandnotfoundexception|command not found|is not recognized as the name of a cmdlet|a parameter cannot be found that matches parameter name").expect("valid regex")
});
static CANNOT_FIND_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)cannot find path").expect("valid regex"));
static DOES_NOT_EXIST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)because it does not exist").expect("valid regex"));
static IS_NOT_RECOGNIZED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)is not recognized").expect("valid regex"));
static THE_TERM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)the term '").expect("valid regex"));
static EXITED_WITH_CODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)exit(?:ed)? with exit code\s+[1-9]\d*").expect("valid regex")
});
static EXIT_CODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)exit code\s*[:\s]\s*[1-9]\d*\b").expect("valid regex"));

/// `toolOutputIndicatesFailure` (`packages/shared/src/toolOutput.ts`).
fn tool_output_indicates_failure(text: &str) -> bool {
    FAILURE_HINT.is_match(text)
        && (FAILURE_PHRASE.is_match(text)
            || (CANNOT_FIND_PATH.is_match(text) && DOES_NOT_EXIST.is_match(text))
            || (IS_NOT_RECOGNIZED.is_match(text) && THE_TERM.is_match(text))
            || EXITED_WITH_CODE.is_match(text)
            || EXIT_CODE.is_match(text))
}

/// The first / last `n` UTF-16 units of `text`, as JS `slice` would cut them.
fn utf16_slice(text: &str, start: usize, end: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    let end = end.min(units.len());
    String::from_utf16_lossy(&units[start.min(end)..end])
}

pub(crate) fn command_indicates_failure(item: &Value) -> bool {
    if let Some(exit_code) = item.get("exitCode").filter(|code| !code.is_null()) {
        return exit_code.as_i64() != Some(0);
    }
    if item.get("outputIndicatesFailure") == Some(&json!(true)) {
        return true;
    }
    let output = str_field(item, "output").unwrap_or_default();
    let length = utf16_len(output);
    tool_output_indicates_failure(&utf16_slice(output, 0, 32_768))
        || (length > 32_768
            && tool_output_indicates_failure(&utf16_slice(output, length - 32_768, length)))
}

fn has_dynamic_value(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::String(text)) => !js_trim(text).is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(object)) => !object.is_empty(),
        Some(_) => true,
    }
}

fn is_js_space(unit: u16) -> bool {
    matches!(
        unit,
        0x09..=0x0d
            | 0x20
            | 0xa0
            | 0x1680
            | 0x2000..=0x200a
            | 0x2028
            | 0x2029
            | 0x202f
            | 0x205f
            | 0x3000
            | 0xfeff
    )
}

fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| {
        let mut buffer = [0u16; 2];
        c.encode_utf16(&mut buffer).len() == 1 && is_js_space(buffer[0])
    })
}

/// `summarizeDynamicValue`: a value over 16 KiB becomes a one-line summary.
fn summarize_dynamic_value(value: &Value) -> Value {
    let serialized = match value {
        Value::String(text) if utf16_len(text) > MAX_DYNAMIC_VALUE_BYTES => text.clone(),
        _ => {
            let json = value.to_string();
            if json.len() <= MAX_DYNAMIC_VALUE_BYTES {
                return value.clone();
            }
            match value {
                Value::String(text) => text.clone(),
                _ => json,
            }
        }
    };
    let units: Vec<u16> = serialized.encode_utf16().collect();
    let start = units.iter().position(|unit| !is_js_space(*unit));
    let mut first_line: Vec<u16> = if start.is_none() {
        "Large tool output".encode_utf16().collect()
    } else {
        Vec::new()
    };
    let mut pending_space = false;
    for &unit in units.iter().skip(start.unwrap_or(units.len())) {
        if unit == u16::from(b'\n') {
            break;
        }
        if is_js_space(unit) {
            pending_space = true;
            continue;
        }
        if pending_space {
            first_line.push(u16::from(b' '));
        }
        first_line.push(unit);
        pending_space = false;
        if first_line.len() > 160 {
            break;
        }
    }
    let summary = if first_line.len() <= 160 {
        String::from_utf16_lossy(&first_line)
    } else {
        let last = first_line[158];
        let end = if (0xd800..=0xdbff).contains(&last) {
            158
        } else {
            159
        };
        let head = String::from_utf16_lossy(&first_line[..end]);
        format!(
            "{}…",
            head.trim_end_matches(|c: char| {
                let mut buffer = [0u16; 2];
                c.encode_utf16(&mut buffer).len() == 1 && is_js_space(buffer[0])
            })
        )
    };
    json!({"summary": summary, "truncated": true})
}

struct ReadBudget {
    remaining_bytes: usize,
    remaining_nodes: usize,
    exceeded: bool,
}

struct Envelope {
    data: Option<Map<String, Value>>,
    failed: bool,
}

const MAX_ENVELOPE_DEPTH: usize = 4;
const MAX_CONTENT_BLOCKS: usize = 32;
const MAX_METADATA_BYTES: usize = 8_192;
const TERMINAL_OUTPUT_MARKER: &str = "\nCommand output:\n";

fn read_result(value: &Value, budget: &mut ReadBudget, depth: usize) -> Envelope {
    let none = Envelope {
        data: None,
        failed: false,
    };
    if depth > MAX_ENVELOPE_DEPTH || budget.remaining_nodes == 0 {
        budget.exceeded = true;
        return none;
    }
    budget.remaining_nodes -= 1;
    match value {
        Value::String(text) => {
            if utf16_len(text) > budget.remaining_bytes || text.len() > budget.remaining_bytes {
                budget.exceeded = true;
                return none;
            }
            budget.remaining_bytes -= text.len();
            match serde_json::from_str::<Value>(text) {
                Ok(parsed) => read_result(&parsed, budget, depth + 1),
                Err(_) => none,
            }
        }
        Value::Array(blocks) => {
            if blocks.len() > MAX_CONTENT_BLOCKS {
                budget.exceeded = true;
                return none;
            }
            let mut data = None;
            let mut failed = false;
            for block in blocks {
                // `isObject(text) ? (text.text ?? text) : text`
                let text = block.as_object().and_then(|b| b.get("text"));
                let inner = match text {
                    Some(text @ Value::Object(object)) => {
                        object.get("text").filter(|t| !t.is_null()).unwrap_or(text)
                    }
                    Some(other) => other,
                    None => &Value::Null,
                };
                let result = read_result(inner, budget, depth + 1);
                if data.is_none() {
                    data = result.data;
                }
                failed |= result.failed;
                if budget.exceeded {
                    break;
                }
            }
            Envelope { data, failed }
        }
        Value::Object(object) => {
            let failed = object.get("isError") == Some(&json!(true))
                || object.get("is_error") == Some(&json!(true))
                || object.get("_tag") == Some(&json!("OrchestratorMcpFailure"))
                || object.get("error").is_some_and(|e| !e.is_null());
            let terminal = object
                .get("output")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let content = object
                .get("structuredContent")
                .filter(|c| !c.is_null())
                .or_else(|| object.get("content").filter(|c| !c.is_null()))
                .cloned()
                .or_else(|| {
                    terminal
                        .find(TERMINAL_OUTPUT_MARKER)
                        .map(|at| json!(terminal[at + TERMINAL_OUTPUT_MARKER.len()..]))
                });
            match content {
                Some(content) => {
                    let nested = read_result(&content, budget, depth + 1);
                    Envelope {
                        data: nested.data,
                        failed: failed || nested.failed,
                    }
                }
                None => Envelope {
                    data: Some(object.clone()),
                    failed,
                },
            }
        }
        _ => none,
    }
}

fn bounded_id(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?;
    (utf16_len(text) <= 256 && !js_trim(text).is_empty()).then(|| text.to_owned())
}

fn read_entries(
    value: Option<&Value>,
    read: impl Fn(&Map<String, Value>) -> Option<Value>,
) -> Option<Value> {
    let entries = value?.as_array()?;
    if entries.len() > 100 {
        return None;
    }
    entries
        .iter()
        .map(|entry| entry.as_object().and_then(&read))
        .collect::<Option<Vec<_>>>()
        .map(Value::from)
}

fn clamp_html_height(height: f64) -> Value {
    json!(height.round().clamp(80.0, 2000.0) as i64)
}

/// `readHtmlRenderReference`.
fn read_html_render(value: Option<&Value>) -> Option<Value> {
    let object = value?.as_object()?;
    let attachment_id = object.get("attachmentId")?.as_str()?;
    let title = object.get("title")?.as_str()?;
    let height = object.get("height")?.as_f64()?;
    if attachment_id.is_empty() || utf16_len(attachment_id) > 256 {
        return None;
    }
    let title = utf16_slice(js_trim(title), 0, 200);
    let mut reference = Map::new();
    reference.insert("attachmentId".into(), json!(attachment_id));
    reference.insert(
        "title".into(),
        json!(if title.is_empty() {
            "HTML".to_owned()
        } else {
            title
        }),
    );
    reference.insert("height".into(), clamp_html_height(height));
    if let Some(Value::Array(entries)) = object.get("heights")
        && !entries.is_empty()
        && entries.len() <= 24
    {
        let mut heights: Vec<(i64, Value)> = entries
            .iter()
            .filter_map(|entry| {
                let pair = entry.as_array().filter(|p| p.len() == 2)?;
                let width = pair[0].as_i64().filter(|w| (1..=10_000).contains(w))?;
                Some((width, clamp_html_height(pair[1].as_f64()?)))
            })
            .collect();
        if heights.len() == entries.len() {
            heights.sort_by_key(|(width, _)| *width);
            reference.insert(
                "heights".into(),
                Value::from(
                    heights
                        .into_iter()
                        .map(|(w, h)| json!([w, h]))
                        .collect::<Vec<_>>(),
                ),
            );
        }
    }
    Some(Value::Object(reference))
}

/// `readMcpAppReference`, keeping `csp`/`permissions` as given (the TS reader also bounds them).
fn read_mcp_app(value: Option<&Value>) -> Option<Value> {
    let object = value?.as_object()?;
    let bounded = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty() && utf16_len(text) <= 256)
    };
    let (attachment_id, server, tool) = (
        bounded("attachmentId")?,
        bounded("server")?,
        bounded("tool")?,
    );
    let resource_uri = object
        .get("resourceUri")
        .and_then(Value::as_str)
        .filter(|uri| utf16_len(uri) <= 4096 && uri.starts_with("ui://"))?;
    let mut reference = Map::new();
    reference.insert("attachmentId".into(), json!(attachment_id));
    reference.insert("server".into(), json!(server));
    reference.insert("tool".into(), json!(tool));
    reference.insert("resourceUri".into(), json!(resource_uri));
    for key in ["csp", "permissions"] {
        if let Some(value) = object.get(key).filter(|v| v.is_object()) {
            reference.insert(key.into(), value.clone());
        }
    }
    if let Some(prefers) = object.get("prefersBorder").filter(|v| v.is_boolean()) {
        reference.insert("prefersBorder".into(), prefers.clone());
    }
    Some(Value::Object(reference))
}

/// `compactDynamicToolOutput`: the few result fields clients render inline.
#[allow(clippy::too_many_lines)]
pub(crate) fn compact_dynamic_tool_output(
    value: Option<&Value>,
    tool_name: Option<&str>,
) -> Option<Value> {
    let reads_thread = resolve_t3_tool(tool_name) == Some("t3_thread_read");
    let mut budget = ReadBudget {
        remaining_bytes: if reads_thread {
            128 * 1024
        } else {
            MAX_DYNAMIC_VALUE_BYTES
        },
        remaining_nodes: 128,
        exceeded: false,
    };
    let result = value.map_or(
        Envelope {
            data: None,
            failed: false,
        },
        |value| read_result(value, &mut budget, 0),
    );
    let mut output = Map::new();
    if result.failed {
        output.insert("isError".into(), json!(true));
    }
    let data = if budget.exceeded { None } else { result.data };
    if let Some(data) = data {
        for key in ["threadId", "messageId", "taskId", "scheduledTaskId"] {
            if let Some(id) = bounded_id(data.get(key)) {
                output.insert(key.into(), json!(id));
            }
        }
        if data.get("status") == Some(&json!("rolled_back")) {
            output.insert("status".into(), json!("rolled_back"));
        }
        for key in ["linkedCount", "unlinkedCount"] {
            if let Some(count) = data.get(key).and_then(Value::as_i64)
                && count.unsigned_abs() < (1u64 << 53)
                && data.get(key).is_some_and(|v| v.is_i64() || v.is_u64())
            {
                output.insert(key.into(), json!(count));
            }
        }
        if let Some(created) = data.get("created").filter(|v| v.is_boolean()) {
            output.insert("created".into(), created.clone());
        }
        if let Some(state) = data
            .get("state")
            .filter(|s| matches!(s.as_str(), Some("open" | "closed" | "merged")))
        {
            output.insert("state".into(), state.clone());
        }
        if let Some(guides) = read_entries(data.get("guides"), |entry| {
            entry
                .get("outcome")
                .filter(|o| matches!(o.as_str(), Some("started" | "running" | "failed")))
                .map(|outcome| json!({"outcome": outcome}))
        }) {
            output.insert("guides".into(), guides);
        }
        if let Some(checks) = read_entries(data.get("checks"), |entry| {
            entry
                .get("rerun")
                .filter(|r| r.is_boolean())
                .map(|rerun| json!({"rerun": rerun}))
        }) {
            output.insert("checks".into(), checks);
        }
        if let Some(message) = data.get("sentMessage").and_then(Value::as_str)
            && !js_trim(message).is_empty()
            && utf16_len(message) <= 4_000
        {
            output.insert("sentMessage".into(), json!(message));
        }
        if let Some(html) = read_html_render(data.get("htmlRender")) {
            output.insert("htmlRender".into(), html);
        }
        if let Some(app) = read_mcp_app(data.get("t3McpApp")) {
            output.insert("t3McpApp".into(), app);
        }
        let thread = data.get("thread").filter(|t| t.is_object());
        if let Some(thread_id) = bounded_id(thread.and_then(|t| t.get("threadId"))) {
            let mut compact = Map::new();
            compact.insert("threadId".into(), json!(thread_id));
            if reads_thread
                && !result.failed
                && let Some(thread) = thread
            {
                let title = thread
                    .get("title")
                    .and_then(Value::as_str)
                    .map(js_trim)
                    .unwrap_or("");
                if !title.is_empty() && utf16_len(title) <= 1024 {
                    compact.insert("title".into(), json!(title));
                }
                if let Some(link) = thread.get("link").and_then(Value::as_str)
                    && utf16_len(link) <= 2048
                {
                    compact.insert("link".into(), json!(link));
                }
            }
            output.insert("thread".into(), Value::Object(compact));
        }
        if let Some(entries) = data.get("threads").and_then(Value::as_array) {
            let mut complete = entries.len() <= 100;
            let mut threads = Vec::new();
            if complete {
                for entry in entries {
                    let Some(entry) = entry.as_object() else {
                        complete = false;
                        break;
                    };
                    let thread_id = bounded_id(entry.get("threadId"));
                    let rolled_back = entry.get("status") == Some(&json!("rolled_back"));
                    if thread_id.is_none() && !rolled_back {
                        complete = false;
                        break;
                    }
                    let mut compact = Map::new();
                    if let Some(id) = thread_id {
                        compact.insert("threadId".into(), json!(id));
                    }
                    if rolled_back {
                        compact.insert("status".into(), json!("rolled_back"));
                    }
                    threads.push(Value::Object(compact));
                }
            }
            if complete {
                output.insert("threads".into(), Value::from(threads));
            } else {
                output.remove("threadId");
                output.remove("status");
            }
        }
    }
    let oversized = |output: &Map<String, Value>| {
        Value::Object(output.clone()).to_string().len() > MAX_METADATA_BYTES
    };
    if oversized(&output) {
        for key in ["threads", "threadId", "status", "guides", "checks"] {
            output.remove(key);
        }
    }
    if output
        .get("t3McpApp")
        .is_some_and(|app| app.get("csp").is_some())
        && oversized(&output)
        && let Some(Value::Object(app)) = output.get_mut("t3McpApp")
    {
        app.remove("csp");
    }
    if oversized(&output) {
        output.remove("t3McpApp");
    }
    if reads_thread && output.contains_key("thread") && oversized(&output) {
        let thread_id = output["thread"]["threadId"].clone();
        output.insert("thread".into(), json!({"threadId": thread_id}));
    }
    (!output.is_empty()).then_some(Value::Object(output))
}

/// `projectTurnItemForWireBase`.
pub fn project_turn_item(item: &Value) -> Value {
    let Some(object) = item.as_object() else {
        return item.clone();
    };
    let mut projected = object.clone();
    match str_field(item, "type") {
        Some("notification") => {
            if item.get("source").and_then(|s| str_field(s, "kind")) != Some("command") {
                return item.clone();
            }
            let detail = truncate_detail_value(item.get("detail"));
            if detail.as_ref() != item.get("detail")
                && let Some(detail) = detail
            {
                projected.insert("detail".into(), detail);
                projected.insert("detailTruncated".into(), json!(true));
            }
        }
        Some("checkpoint") => return cap_checkpoint_files(item),
        Some("handoff") => {
            projected.remove("summary");
        }
        Some("command_execution") => {
            let output = projected.remove("output");
            if command_indicates_failure(item) {
                projected.insert("outputIndicatesFailure".into(), json!(true));
            }
            if output
                .as_ref()
                .and_then(Value::as_str)
                .is_some_and(|text| !js_trim(text).is_empty())
            {
                projected.insert("outputOmitted".into(), json!(true));
            }
        }
        Some("file_change") => {
            let diff = projected.remove("diffStr");
            projected.remove("oldStr");
            projected.remove("newStr");
            if str_field(item, "status") == Some("failed")
                && let Some(diff) = diff.as_ref().and_then(Value::as_str)
                && !js_trim(diff).is_empty()
            {
                projected.insert(
                    "diffStr".into(),
                    json!(truncate_detail(diff, MAX_DETAIL_STRING_BYTES)),
                );
            }
        }
        Some("subagent") => {
            projected.insert(
                "prompt".into(),
                truncate_detail_value(item.get("prompt")).unwrap_or_else(|| json!("")),
            );
            match truncate_detail_value(item.get("progress")) {
                Some(progress) => projected.insert("progress".into(), progress),
                None => projected.remove("progress"),
            };
            let result = match item.get("result") {
                None | Some(Value::Null) => Value::Null,
                Some(result) => truncate_detail_value(Some(result)).unwrap_or(Value::Null),
            };
            projected.insert("result".into(), result);
        }
        Some("dynamic_tool") => {
            let raw_output = projected.remove("output");
            let output =
                compact_dynamic_tool_output(raw_output.as_ref(), str_field(item, "toolName"));
            projected.insert(
                "input".into(),
                summarize_dynamic_value(item.get("input").unwrap_or(&Value::Null)),
            );
            if let Some(output) = output {
                projected.insert("output".into(), output);
            }
            if has_dynamic_value(raw_output.as_ref()) {
                projected.insert("outputOmitted".into(), json!(true));
            }
        }
        _ => return item.clone(),
    }
    Value::Object(projected)
}

fn bound_dynamic_value(value: &Value) -> Value {
    let text = match value.as_str() {
        Some(text) => text.to_owned(),
        None => {
            let text = value.to_string();
            if text.len() <= MAX_ON_DEMAND_BYTES {
                return value.clone();
            }
            text
        }
    };
    json!(truncate_detail(&text, MAX_ON_DEMAND_BYTES))
}

/// `boundToolResult`: without image data, which the image asset route serves; a cut output keeps
/// its images' markers in order.
fn bound_tool_result(output: &Value) -> Value {
    let omitted = crate::host::assets::tool_images::without_data(output);
    let bounded = bound_dynamic_value(&omitted);
    if !bounded.is_string() || omitted.is_string() {
        return bounded;
    }
    let images = crate::host::assets::tool_images::images(&omitted);
    if images.is_empty() {
        return bounded;
    }
    let mut blocks = vec![json!({"type": "text", "text": bounded})];
    blocks.extend(
        images
            .iter()
            .map(|(mime, _)| json!({"type": "image", "mimeType": mime})),
    );
    Value::Array(blocks)
}

/// `boundToolOutput`: an MCP app receives its result with its image data unless that is too large
/// to send.
fn bound_tool_output(output: &Value) -> Value {
    match (output.get("result"), read_mcp_app(output.get("t3McpApp"))) {
        (Some(result), Some(app)) => {
            let fits = bound_dynamic_value(result) == *result;
            json!({
                "t3McpApp": app,
                "result": if fits { result.clone() } else { bound_tool_result(result) },
            })
        }
        _ => bound_tool_result(output),
    }
}

/// `projectTurnItemForDetail`: one item in full, for a row the reader opens.
pub fn project_turn_item_detail(item: &Value) -> Value {
    let kind = item["type"].as_str().unwrap_or_default();
    if kind == "handoff" {
        return project_turn_item(item);
    }
    let mut detail = if kind == "file_change" {
        project_turn_item(item)
    } else {
        item.clone()
    };
    let mut cut = |key: &str| {
        if let Some(text) = item.get(key).and_then(Value::as_str) {
            detail[key] = json!(truncate_detail(text, MAX_ON_DEMAND_BYTES));
        }
    };
    match kind {
        "notification" if item["source"]["kind"] == "command" => cut("detail"),
        "command_execution" => ["input", "output"].into_iter().for_each(cut),
        "subagent" => ["prompt", "progress", "result"].into_iter().for_each(cut),
        "file_change" => {
            cut("diffStr");
            if item["diffStr"]
                .as_str()
                .is_none_or(|diff| js_trim(diff).is_empty())
            {
                cut("oldStr");
                cut("newStr");
            }
        }
        "dynamic_tool" => {
            if let Some(input) = item.get("input") {
                detail["input"] = bound_dynamic_value(input);
            }
            if let Some(output) = item.get("output") {
                detail["output"] = bound_tool_output(output);
            }
        }
        _ => {}
    }
    detail
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_keeps_a_utf8_prefix_within_budget() {
        let long = "é".repeat(20_000);
        let truncated = truncate_detail(&long, MAX_DETAIL_STRING_BYTES);
        assert!(truncated.len() <= MAX_DETAIL_STRING_BYTES);
        assert!(truncated.ends_with(TRUNCATION_MARKER));
        assert_eq!(truncate_detail("short", MAX_DETAIL_STRING_BYTES), "short");
    }

    #[test]
    fn command_output_is_omitted_with_a_failure_flag() {
        let item = json!({"type":"command_execution","input":"ls","output":"ls: no such file or directory: x\n","status":"completed"});
        let projected = project_turn_item(&item);
        assert_eq!(projected.get("output"), None);
        assert_eq!(projected["outputOmitted"], true);
        assert_eq!(projected["outputIndicatesFailure"], true);
        let ok = project_turn_item(
            &json!({"type":"command_execution","input":"ls","exitCode":0,"output":"exit"}),
        );
        assert_eq!(ok.get("outputIndicatesFailure"), None);
    }

    #[test]
    fn dynamic_tool_output_keeps_whitelisted_ids() {
        let item = json!({"type":"dynamic_tool","toolName":"t3-code.request_secret","input":{"a":1},
            "output":{"content":[{"type":"text","text":"{\"threadId\":\"thread:1\",\"secret\":\"x\"}"}]}});
        let projected = project_turn_item(&item);
        assert_eq!(projected["output"], json!({"threadId":"thread:1"}));
        assert_eq!(projected["outputOmitted"], true);
        assert_eq!(projected["input"], json!({"a":1}));
    }

    #[test]
    fn large_dynamic_input_becomes_a_summary() {
        let input = json!({"text": "word ".repeat(5000)});
        let summary = summarize_dynamic_value(&input);
        assert_eq!(summary["truncated"], true);
        assert!(summary["summary"].as_str().unwrap().ends_with('…'));
    }
}
