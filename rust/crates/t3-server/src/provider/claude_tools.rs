//! What a Claude tool call shows: its name's class, titles, and the text or value of its result
//! (`buildToolCallArtifacts` and its helpers in `ClaudeAdapterV2.ts`).

use serde_json::{Value, json};

use super::claude_adapter::json_for_tool;
use super::cursor_adapter::{read_tool_label, search_tool_label};
use crate::host::assets::tool_images;

/// `normalizedClaudeToolName`.
pub(crate) fn normalized_name(tool: &str) -> String {
    tool.chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '_' | '-'))
        .flat_map(char::to_lowercase)
        .collect()
}

/// `CLAUDE_KNOWN_TOOL_CLASSIFICATIONS`: item type and approval kind per native tool.
pub fn classify(tool: &str) -> (&'static str, &'static str) {
    match normalized_name(tool).as_str() {
        "bash" => ("command_execution", "command"),
        "edit" | "multiedit" | "notebookedit" | "write" => ("file_change", "file-change"),
        "glob" | "grep" | "ls" | "read" => ("dynamic_tool", "file-read"),
        "webfetch" | "websearch" => ("web_search", "command"),
        _ => ("dynamic_tool", "command"),
    }
}

/// `firstStringInputField`.
pub(crate) fn first_field<'a>(input: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .filter_map(|key| input[*key].as_str())
        .map(str::trim)
        .find(|text| !text.is_empty())
}

/// `commandInputFromClaudeTool`.
pub(crate) fn command_input(tool: &str, input: &Value) -> String {
    first_field(input, &["command", "cmd", "script"]).map_or_else(
        || format!("{tool}: {}", json_for_tool(input)),
        str::to_owned,
    )
}

/// `fileNameFromClaudeTool`.
pub(crate) fn file_name(tool: &str, input: &Value) -> String {
    first_field(
        input,
        &["file_path", "notebook_path", "path", "filename", "fileName"],
    )
    .map_or_else(|| format!("{tool} result"), str::to_owned)
}

fn is_js_repl(tool: &str) -> bool {
    matches!(tool, "js" | "cua_repl.js" | "node_repl.js")
}

/// `dynamicToolSurface`: a script that drives the computer.
pub(crate) fn is_computer_use(tool: &str, input: &Value) -> bool {
    static SKY: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"\bsky\s*\.|["']@oai/sky["']"#).expect("valid regex")
    });
    tool == "cua_repl.js"
        || (is_js_repl(tool)
            && input["code"]
                .as_str()
                .is_some_and(|code| SKY.is_match(code)))
}

/// `dynamicToolTitle`; `retained` is the title the row already has.
pub(crate) fn dynamic_title(tool: &str, input: &Value, retained: Option<&str>) -> Option<String> {
    if is_js_repl(tool) {
        let retained = retained.map(str::trim).filter(|title| {
            !title.is_empty()
                && !title.eq_ignore_ascii_case("js")
                && !title.eq_ignore_ascii_case(tool)
        });
        let title = first_field(input, &["title"]).or(retained);
        return Some(title.map_or_else(
            || {
                if is_computer_use(tool, input) {
                    "Computer use".to_owned()
                } else {
                    "Run JavaScript".to_owned()
                }
            },
            str::to_owned,
        ));
    }
    (tool == "Skill")
        .then(|| first_field(input, &["skill"]))
        .flatten()
        .map(|skill| format!("Skill: {skill}"))
}

/// The path a read tool names, which titles its row.
fn read_path<'a>(tool: &str, input: &'a Value) -> Option<&'a str> {
    (normalized_name(tool) == "read")
        .then(|| first_field(input, &["file_path", "path"]))
        .flatten()
}

/// The item's title, before the MCP presentation's.
pub(crate) fn title(tool: &str, input: &Value) -> Option<String> {
    if let Some(path) = read_path(tool, input) {
        return Some(read_tool_label(path));
    }
    matches!(normalized_name(tool).as_str(), "grep" | "glob" | "ls")
        .then(|| search_tool_label(input, None))
        .flatten()
        .or_else(|| dynamic_title(tool, input, None))
}

const IMAGE_EXTENSIONS: &[&str] = &[
    ".avif", ".bmp", ".gif", ".ico", ".heic", ".heif", ".jfif", ".jpeg", ".jpg", ".png", ".svg",
    ".tif", ".tiff", ".webp",
];

/// `viewedImagePreviewPath` of a read tool's path.
pub(crate) fn viewed_image(tool: &str, input: &Value) -> Option<String> {
    let path = read_path(tool, input)?;
    let remote = path.split_once("://").is_some_and(|(scheme, _)| {
        scheme.len() > 1
            && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
            && !scheme.eq_ignore_ascii_case("file")
    });
    let lower = path.to_lowercase();
    (path.encode_utf16().count() <= 4096
        && !path.contains(['\r', '\n'])
        && !remote
        && IMAGE_EXTENSIONS.iter().any(|ext| lower.ends_with(ext)))
    .then(|| path.to_owned())
}

/// `isClaudeToolResultError`.
pub(crate) fn is_result_error(block: &Value) -> bool {
    match block["type"].as_str() {
        Some("tool_result" | "mcp_tool_result") => block["is_error"] == true,
        _ => block["content"]["type"]
            .as_str()
            .is_some_and(|kind| kind.ends_with("_tool_result_error")),
    }
}

/// `toolNameFromClaudeToolResult`: the name of a call only its result announced.
pub(crate) fn name_from_result(block: &Value) -> String {
    match block["type"].as_str() {
        Some("tool_result") | None => "tool",
        Some("mcp_tool_result") => "mcp_tool",
        Some(kind) => kind.strip_suffix("_tool_result").unwrap_or(kind),
    }
    .to_owned()
}

/// `claudeToolNonExecutionKind`: why Claude says a call never ran.
pub(crate) fn non_execution_kind(frame: &Value, tool_use_id: &str) -> Option<String> {
    frame["tool_result_meta"]
        .as_array()?
        .iter()
        .find(|meta| meta["id"] == tool_use_id)?["non_execution_kind"]
        .as_str()
        .map(str::to_owned)
}

/// `claudeToolResultEntriesFromMessage`: each result block with its output.
pub(crate) fn result_entries(frame: &Value) -> Vec<(Value, ToolOutput)> {
    let blocks: Vec<&Value> = frame["message"]["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block["tool_use_id"].is_string())
        .collect();
    // The SDK's structured `tool_use_result` belongs to a message's only result.
    let structured = (frame["type"] == "user" && blocks.len() == 1)
        .then(|| &frame["tool_use_result"])
        .filter(|value| !value.is_null());
    blocks
        .into_iter()
        .map(|block| {
            (
                block.clone(),
                ToolOutput::new(structured, &block["content"]),
            )
        })
        .collect()
}

/// `ClaudeNativeToolOutput`: a result block's content and the SDK's structured result beside it.
#[derive(Clone, Default)]
pub(crate) struct ToolOutput {
    structured: Option<Value>,
    content: Option<Value>,
}

impl ToolOutput {
    pub(crate) fn new(structured: Option<&Value>, content: &Value) -> Self {
        Self {
            structured: structured.cloned(),
            content: (!content.is_null()).then(|| content.clone()),
        }
    }

    pub(crate) fn structured(value: Value) -> Self {
        Self {
            structured: Some(value),
            content: None,
        }
    }

    /// `claudeNativeToolOutputValue`: the structured result when there is one, beside the block's
    /// content only when that carries images the structured result lacks.
    pub(crate) fn value(&self) -> Option<Value> {
        let Some(structured) = &self.structured else {
            return self.content.clone();
        };
        if !tool_images::images(structured).is_empty() {
            return Some(structured.clone());
        }
        let empty = match structured {
            Value::Object(map) => map.is_empty(),
            Value::Array(items) => items.is_empty(),
            _ => false,
        };
        if empty {
            return self.content.clone();
        }
        Some(match &self.content {
            Some(content) if !tool_images::images(content).is_empty() => {
                json!({"content": content, "structuredContent": structured})
            }
            _ => structured.clone(),
        })
    }

    /// `claudeNativeToolOutputText`.
    pub(crate) fn text(&self) -> String {
        self.value().as_ref().map(json_for_tool).unwrap_or_default()
    }

    /// `claudeCommandOutputText`.
    pub(crate) fn command_text(&self) -> String {
        if let Some(value) = self.value()
            && (value["stdout"].is_string() || value["stderr"].is_string())
        {
            let stream = |key: &str| {
                value[key]
                    .as_str()
                    .filter(|text| !text.trim().is_empty())
                    .unwrap_or_default()
            };
            let (out, err) = (stream("stdout"), stream("stderr"));
            // Claude trims each stream's trailing newline, so stderr may need one to start its line.
            let join = if !out.is_empty() && !err.is_empty() && !out.ends_with('\n') {
                "\n"
            } else {
                ""
            };
            if !out.is_empty() || !err.is_empty() {
                return format!("{out}{join}{err}");
            }
            return match (&self.structured, &self.content) {
                (Some(_), Some(content)) => super::claude_subagents::result_text(Some(content)),
                _ => String::new(),
            };
        }
        self.text()
    }

    /// `claudeFileChangeText`: the SDK's structured edit as a patch.
    pub(crate) fn file_change_text(&self) -> String {
        self.structured
            .as_ref()
            .and_then(edit_patch)
            .unwrap_or_else(|| self.text())
    }
}

/// A structured edit result's patch, or `None` when the value is not one.
fn edit_patch(result: &Value) -> Option<String> {
    let path = result["filePath"].as_str()?;
    let hunks = result["structuredPatch"].as_array()?;
    let mut body = String::new();
    for hunk in hunks {
        let number = |key: &str| hunk[key].as_i64();
        let (mut old_start, old_lines) = (number("oldStart")?, number("oldLines")?);
        let (mut new_start, new_lines) = (number("newStart")?, number("newLines")?);
        // Unified diffs number an empty side's hunk from the line before it.
        if old_lines == 0 {
            old_start -= 1;
        }
        if new_lines == 0 {
            new_start -= 1;
        }
        body.push_str(&format!(
            "@@ -{old_start},{old_lines} +{new_start},{new_lines} @@\n"
        ));
        for line in hunk["lines"].as_array()? {
            body.push_str(line.as_str()?);
            body.push('\n');
        }
    }
    let quoted = crate::forge::pr_checks::quote_patch_path(path);
    if hunks.is_empty() {
        let content = result["content"].as_str().filter(|text| !text.is_empty());
        let (true, Some(content)) = (result["type"] == "create", content) else {
            return Some(String::new());
        };
        let lines: Vec<&str> = content.split_inclusive('\n').collect();
        body.push_str(&format!("@@ -0,0 +1,{} @@\n", lines.len()));
        for line in lines {
            body.push('+');
            body.push_str(line);
        }
        if !content.ends_with('\n') {
            body.push_str("\n\\ No newline at end of file\n");
        }
        return Some(format!("--- /dev/null\n+++ {quoted}\n{body}"));
    }
    Some(format!("--- {quoted}\n+++ {quoted}\n{body}"))
}

/// The first `units` UTF-16 units of `text`, never half a surrogate pair.
pub(crate) fn utf16_prefix(text: &str, units: usize) -> &str {
    let mut used = 0;
    for (index, character) in text.char_indices() {
        used += character.len_utf16();
        if used > units {
            return &text[..index];
        }
    }
    text
}

/// `summarizeClaudeToolRequest`.
pub(crate) fn summarize_request(tool: &str, input: &Value) -> String {
    let named = first_field(input, &["command", "cmd", "script"])
        .or_else(|| first_field(input, &["file_path", "path", "filename", "fileName"]));
    if let Some(text) = named {
        return format!("{tool}: {}", utf16_prefix(text, 400));
    }
    let serialized = json_for_tool(input);
    if serialized.encode_utf16().count() <= 400 {
        format!("{tool}: {serialized}")
    } else {
        format!("{tool}: {}...", utf16_prefix(&serialized, 397))
    }
}

/// Claude's reason for asking, without the terminal escapes its own renderer may leave.
pub(crate) fn plain_reason(request: &Value) -> String {
    let reason = request["decision_reason"].as_str().unwrap_or_default();
    regex::Regex::new(r"[\x1b\x{9b}](?:\][^\x07\x1b\x{9c}]*(?:\x07|\x1b\\|\x{9c})|[\[\]()#;?]*(?:\d{1,4}(?:[;:]\d{0,4})*)?[\dA-PR-TZcf-nq-uy=><~])")
        .expect("valid regex")
        .replace_all(reason, "")
        .trim()
        .to_owned()
}

/// Claude's removal safety check, which bypass denies without asking: the message to answer with.
pub(crate) fn removal_denial(request: &Value) -> Option<String> {
    let reason = plain_reason(request);
    let removal = regex::Regex::new(r"(?i)^Dangerous rm(?:dir)?\b|\bdangerous removal\b")
        .expect("valid regex")
        .is_match(&reason)
        || reason == "This shell -c script runs rm and could not be checked"
        || reason == "A permission rule denies a command in this shell -c script";
    (removal && request["tool_name"] == "Bash" && !request["matched_ask_rule"].is_object()).then(|| {
        format!("Claude Code's removal safety check denied this command; the user did not reject it. The command did not run. Do not bypass the check by splitting the removal, putting it in a script, or using another tool or shell. If the warning below supplies a safe rewrite, use it and let the same check evaluate it. Otherwise continue the rest of the task without the removal and tell the user what you needed to delete and why. Warning: {reason}")
    })
}
