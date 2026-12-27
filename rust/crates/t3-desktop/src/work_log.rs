//! What a work entry is and how it reads (`client-runtime/src/work-log/presentation.ts`,
//! `session-logic.ts` and `components/chat/TimelineWorkEntryRow.logic.ts` of the web app).

mod ansi;
mod body;
pub mod command;
pub mod detail;
mod glyph;
mod panel;
pub mod replies;
pub mod row;
mod tables;

pub use ansi::Span;
pub use body::revision;
pub use panel::selectable;
pub use row::ring;

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};
use t3_client::store::ThreadDetail;
use t3_client::t3_protocol::common::{RunId, RunStatus, ThreadId};
use t3_client::t3_protocol::thread::{ItemStatus, TurnItem, TurnItemBody};
use tables::Tool;

use crate::i18n::t;
use crate::timeline::display_path;

/// `WorkLogToolLifecycleStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Running,
    Completed,
    Idle,
    Failed,
    Declined,
    Stopped,
}

/// `ToolGroupAction`, without the ones only T3 Code's own tools have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Read,
    Edit,
    Command,
    ThreadCreate,
    Browser,
    Device,
    FileSearch,
    CodeSearch,
    Search,
    Other,
    Update,
}

impl Action {
    fn icon(self) -> &'static str {
        match self {
            Self::Read => "eye",
            Self::Edit => "square-pen",
            Self::Command => "terminal",
            Self::ThreadCreate => "t3-wordmark",
            Self::Browser => "browser",
            Self::Device => "smartphone",
            Self::Search => "globe",
            Self::FileSearch | Self::CodeSearch => "search",
            Self::Other => "wrench",
            Self::Update => "hammer",
        }
    }

    fn clause(self, count: usize) -> String {
        let (one, many) = match self {
            Self::Read => ("Read 1 file", "Read {n} files"),
            Self::Edit => ("Changed 1 file", "Changed {n} files"),
            Self::Command => ("Ran 1 command", "Ran {n} commands"),
            Self::ThreadCreate => ("Created 1 thread", "Created {n} threads"),
            Self::Browser => ("Used browser 1 time", "Used browser {n} times"),
            Self::Device => (
                "Used device controls 1 time",
                "Used device controls {n} times",
            ),
            Self::Search => ("Searched the web 1 time", "Searched the web {n} times"),
            Self::FileSearch => (t("Searched files"), t("Searched files")),
            Self::CodeSearch => ("Searched code 1 time", "Searched code {n} times"),
            Self::Other => ("Used 1 tool", "Used {n} tools"),
            Self::Update => ("Received 1 update", "Received {n} updates"),
        };
        counted(count, one, many)
    }
}

fn counted(count: usize, one: &str, many: &str) -> String {
    crate::i18n::counted_as(count, &count.to_string(), one, many)
}

pub fn kind(item: &TurnItem) -> &str {
    item.body.type_name()
}

/// An item's fields beyond the typed ones.
pub fn fields(item: &TurnItem) -> &Map<String, Value> {
    match &item.body {
        TurnItemBody::UserMessage { extra, .. }
        | TurnItemBody::AssistantMessage { extra, .. }
        | TurnItemBody::Reasoning { extra, .. }
        | TurnItemBody::ProposedPlan { extra, .. }
        | TurnItemBody::UserInputRequest { extra, .. }
        | TurnItemBody::ApprovalRequest { extra, .. }
        | TurnItemBody::CommandExecution { extra, .. }
        | TurnItemBody::Other(extra) => extra,
    }
}

/// A field's trimmed text, when it has any.
pub fn text<'a>(item: &'a TurnItem, name: &str) -> Option<&'a str> {
    trimmed(fields(item).get(name)?)
}

fn trimmed(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn title(item: &TurnItem) -> Option<&str> {
    item.base
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
}

pub fn is_reasoning(item: &TurnItem) -> bool {
    matches!(item.body, TurnItemBody::Reasoning { .. })
}

pub fn phase(item: &TurnItem) -> Phase {
    match item.base.status {
        ItemStatus::Pending | ItemStatus::Running | ItemStatus::Waiting => Phase::Running,
        ItemStatus::Completed => Phase::Completed,
        ItemStatus::Idle => Phase::Idle,
        ItemStatus::Failed => Phase::Failed,
        ItemStatus::Cancelled | ItemStatus::Interrupted => {
            if text(item, "toolNonExecutionKind") == Some("declined") {
                Phase::Declined
            } else {
                Phase::Stopped
            }
        }
    }
}

/// `workLogEntryIsToolLike`: a tool call or a thought, not a notice.
pub fn tool_like(item: &TurnItem) -> bool {
    matches!(
        kind(item),
        "command_execution"
            | "file_change"
            | "file_search"
            | "web_search"
            | "dynamic_tool"
            | "subagent"
            | "thread_created"
            | "user_input_request"
            | "approval_request"
            | "reasoning"
    )
}

/// `workEntryDisplayIndicatesToolFailure`.
pub fn failed(item: &TurnItem) -> bool {
    if matches!(phase(item), Phase::Failed | Phase::Declined) {
        return true;
    }
    match &item.body {
        TurnItemBody::Reasoning { .. } => false,
        TurnItemBody::CommandExecution { extra, .. } => {
            if let Some(code) = extra.get("exitCode").filter(|code| !code.is_null()) {
                return code.as_i64() != Some(0);
            }
            extra.get("outputIndicatesFailure") == Some(&Value::Bool(true))
                || text(item, "output").is_some_and(|output| {
                    let end = output.floor_char_boundary(32_768);
                    says_failure(&output[..end])
                })
        }
        TurnItemBody::ApprovalRequest { .. } => text(item, "prompt").is_some_and(says_failure),
        TurnItemBody::Other(extra) => match kind(item) {
            "dynamic_tool" => {
                t3_tool(item).is_some()
                    && extra.get("output").is_some_and(|out| reports_error(out, 0))
            }
            "file_search" => text(item, "pattern").is_some_and(says_failure),
            _ => false,
        },
        _ => false,
    }
}

/// `readResult(…).failed`: an MCP error returned as data.
fn reports_error(value: &Value, depth: u8) -> bool {
    if depth > 4 {
        return false;
    }
    match value {
        Value::String(text) => {
            text.trim_start().starts_with(['{', '['])
                && serde_json::from_str::<Value>(text)
                    .is_ok_and(|value| reports_error(&value, depth + 1))
        }
        Value::Array(blocks) => blocks.iter().any(|block| {
            block
                .get("text")
                .or_else(|| block.get("content")?.get("text"))
                .is_some_and(|text| reports_error(text, depth + 1))
        }),
        Value::Object(record) => {
            let is = |name: &str| record.get(name) == Some(&Value::Bool(true));
            is("isError")
                || is("is_error")
                || record.get("error").is_some_and(|error| !error.is_null())
                || record
                    .get("_tag")
                    .and_then(Value::as_str)
                    .is_some_and(|tag| tag.ends_with("Error") || tag.ends_with("Failure"))
                || record
                    .get("structuredContent")
                    .or_else(|| record.get("content"))
                    .is_some_and(|content| reports_error(content, depth + 1))
        }
        _ => false,
    }
}

static FAILURE: LazyLock<[Regex; 3]> = LazyLock::new(|| {
    [
        r"(?i)enoent|no such|no files found|not found|commandnotfound|not recognized|cannot (?:find path|be found)|exit",
        r"(?i)file not found|no files found|enoent|no such file|commandnotfoundexception|command not found|is not recognized as the name of a cmdlet|a parameter cannot be found that matches parameter name|exit(?:ed)? with exit code\s+[1-9]\d*|exit code\s*[:\s]\s*[1-9]\d*\b",
        r"(?is)cannot find path.*because it does not exist|because it does not exist.*cannot find path|is not recognized.*the term '|the term '.*is not recognized",
    ]
    .map(|pattern| Regex::new(pattern).expect("valid regex"))
});

/// `toolOutputIndicatesFailure` (`packages/shared/src/toolOutput.ts`).
fn says_failure(text: &str) -> bool {
    let [hint, phrase, windows] = &*FAILURE;
    hint.is_match(text) && (phrase.is_match(text) || windows.is_match(text))
}

/// `workEntryIsVisibleInGroup`. `active`: the item's run is live, or failed under it.
pub fn visible(item: &TurnItem, active: bool) -> bool {
    if let TurnItemBody::Reasoning { text, extra, .. } = &item.body {
        return !text.trim().is_empty() || extra.get("textOmitted") == Some(&Value::Bool(true));
    }
    let phase = phase(item);
    (active && phase == Phase::Running)
        || matches!(phase, Phase::Stopped | Phase::Completed)
        || !tool_like(item)
        || failed(item)
}

fn dynamic(item: &TurnItem) -> Option<(&str, &Value)> {
    static NONE: Value = Value::Null;
    (kind(item) == "dynamic_tool").then(|| {
        let input = fields(item).get("input").unwrap_or(&NONE);
        (text(item, "toolName").unwrap_or(""), input)
    })
}

/// `resolveT3McpToolDefinition`: the call's entry when it is one of T3 Code's own tools.
fn t3_tool(item: &TurnItem) -> Option<&'static Tool> {
    let (name, input) = dynamic(item)?;
    let lower = name.to_lowercase();
    let find = |name: &str| tables::TOOLS.iter().find(|tool| tool.name == name);
    let name = if let Some(rest) = lower.strip_prefix("mcp__") {
        let (server, tool) = rest.split_once("__")?;
        let ours = matches!(
            server,
            "t3-code" | "t3_code" | "t3code" | "t3-code-direct" | "t3_code_direct"
        );
        ours.then(|| tool.to_owned())?
    } else {
        [
            "mcp_t3_code_",
            "mcp-t3-code-",
            "t3-code",
            "t3_code",
            "t3code",
        ]
        .iter()
        .find_map(|prefix| lower.strip_prefix(prefix))
        .map_or(lower.as_str(), |rest| {
            rest.trim_start_matches(['.', ':', '/', '_', '-', ' ', '\u{b7}'])
        })
        .to_owned()
    };
    let tool = find(&name)?;
    let field = |name: &str| input.get(name).or_else(|| input.get("args")?.get(name));
    let special = match name.as_str() {
        "pull_request_list" if field("query").and_then(trimmed).is_some() => {
            Some("pull_request_search".to_owned())
        }
        "t3_mcp_server_update" if field("server").is_some_and(Value::is_null) => {
            Some("t3_mcp_server_remove".to_owned())
        }
        _ => field("action").and_then(Value::as_str).and_then(|action| {
            Some(match (name.as_str(), action) {
                ("preview_act", _) => format!("preview_{action}"),
                ("t3_queue" | "t3_pending_request", _) => format!("{name}_{action}"),
                ("t3_thread_transfer", "fork") => "t3_thread_fork".into(),
                ("t3_thread_transfer", "merge_back") => "t3_thread_merge_back".into(),
                ("t3_thread_transfer", "status") => "t3_thread_transfers".into(),
                _ => return None,
            })
        }),
    };
    Some(special.and_then(|name| find(&name)).unwrap_or(tool))
}

/// `resolveT3McpSummaryAction`.
fn t3_summary(tool: &Tool, input: &Value) -> &'static str {
    match tool.name {
        "t3_thread_configure" if input.get("modelSelection").is_none() => "thread-configuration",
        "schedule_task" if input.get("scheduledTaskId").is_some() => "schedule-update",
        _ => tool.summary,
    }
}

/// What T3 Code's tool did, in the tense of `phase`.
fn t3_label(tool: &Tool, item: &TurnItem, phase: Phase) -> String {
    let phase = if failed(item) && phase != Phase::Declined {
        Phase::Failed
    } else {
        phase
    };
    let number = matches!(
        tool.summary,
        "link-pr" | "unlink-pr" | "watch-pr" | "unwatch-pr"
    )
    .then(|| dynamic(item))
    .flatten()
    .and_then(|(_, input)| change_request(input));
    t3_sentence(tool, phase, number)
}

/// One message per tool with a branch per state (`t3ToolSentences.ts`); the web words the tools
/// that have none in English.
fn t3_sentence(tool: &Tool, phase: Phase, number: Option<(&str, u64)>) -> String {
    let status = match phase {
        Phase::Completed => "completed",
        Phase::Failed => "failed",
        Phase::Declined => "declined",
        Phase::Stopped => "stopped",
        Phase::Running | Phase::Idle => "inProgress",
    };
    let mut values = vec![("status", status.to_owned())];
    let mut english = format!("{} {}", tool.running, tool.detail);
    if let Some((change_request, number)) = number {
        english = format!("{} {{changeRequest}} #{{number}}", tool.running);
        values.push(("changeRequest", change_request.to_owned()));
        values.push(("number", number.to_string()));
    }
    crate::i18n::chosen(&english, &values).unwrap_or_else(|| t3_english(tool, phase, number))
}

fn t3_english(tool: &Tool, phase: Phase, number: Option<(&str, u64)>) -> String {
    let verb = match phase {
        Phase::Completed => tool.completed.to_owned(),
        Phase::Failed => format!("Failed to {}", tool.action.to_lowercase()),
        Phase::Declined => format!("Declined to {}", tool.action.to_lowercase()),
        Phase::Stopped => format!("Stopped {}", tool.running.to_lowercase()),
        Phase::Running | Phase::Idle => tool.running.to_owned(),
    };
    match number {
        Some((change_request, number)) => format!("{verb} {change_request} #{number}"),
        None => format!("{verb} {}", tool.detail),
    }
}

/// "PR #12" or "MR #12" from a call's `url` or `number`.
fn change_request(input: &Value) -> Option<(&'static str, u64)> {
    let url = input.get("url").and_then(Value::as_str);
    let of = |url: &str, part: &str| -> Option<u64> {
        let (_, rest) = url.split_once(part)?;
        let end = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        rest[..end].parse().ok()
    };
    if let Some(number) = url.and_then(|url| of(url, "/merge_requests/")) {
        return Some(("MR", number));
    }
    url.and_then(|url| of(url, "/pull/"))
        .or_else(|| input.get("number").and_then(Value::as_u64))
        .filter(|number| *number > 0)
        .map(|number| ("PR", number))
}

/// `toolNameToken` of a plain tool name, for `classifyToolActivity`.
fn token(name: &str) -> Option<String> {
    (!name.is_empty() && !name.contains("__") && !name.contains(['.', '/'])).then(|| {
        name.chars()
            .filter(|c| !matches!(c, '_' | '-') && !c.is_whitespace())
            .collect::<String>()
            .to_lowercase()
    })
}

/// `toolGroupAction`.
pub fn action(item: &TurnItem) -> Action {
    let has_image = text(item, "viewedImagePath").is_some();
    match kind(item) {
        "thread_created" => Action::ThreadCreate,
        "command_execution" => Action::Command,
        "file_change" => Action::Edit,
        "file_search" => {
            let glob = text(item, "pattern").map(|pattern| format!("Searched files {pattern}"));
            match (title(item), glob) {
                (Some(title), Some(glob))
                    if title == glob || title.starts_with(&format!("{glob} in ")) =>
                {
                    Action::FileSearch
                }
                _ => Action::CodeSearch,
            }
        }
        "web_search" => {
            let greps = title(item).is_some_and(|title| {
                title
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .any(|word| word.eq_ignore_ascii_case("grep"))
            });
            if greps {
                Action::CodeSearch
            } else {
                Action::Search
            }
        }
        "dynamic_tool" => {
            match t3_tool(item).map(|tool| tool.icon) {
                Some("browser") => return Action::Browser,
                Some("smartphone") => return Action::Device,
                _ if has_image => return Action::Read,
                _ => {}
            }
            let name = dynamic(item).and_then(|(name, _)| token(name));
            match name.as_deref() {
                Some("find" | "grep" | "glob" | "rg" | "ls") => Action::CodeSearch,
                Some("terminal" | "bash" | "shell") => Action::Command,
                Some("read" | "readfile") => Action::Read,
                _ => Action::Other,
            }
        }
        _ if has_image => Action::Read,
        _ if tool_like(item) => Action::Other,
        _ => Action::Update,
    }
}

const PATH_KEYS: [&str; 8] = [
    "path",
    "filePath",
    "file_path",
    "relativePath",
    "filename",
    "fileName",
    "newPath",
    "oldPath",
];

/// `collectToolFilePaths`.
fn collect_paths(value: &Value, paths: &mut Vec<String>, depth: u8) {
    if depth > 4 || paths.len() >= 8 {
        return;
    }
    if let Value::Array(entries) = value {
        for entry in entries {
            collect_paths(entry, paths, depth + 1);
        }
        return;
    }
    let Value::Object(record) = value else { return };
    for key in PATH_KEYS {
        if let Some(path) = record.get(key).and_then(Value::as_str)
            && !path.trim().is_empty()
            && !paths.iter().any(|known| known == path)
            && paths.len() < 8
        {
            paths.push(path.to_owned());
        }
    }
    for key in [
        "locations",
        "item",
        "input",
        "result",
        "rawInput",
        "data",
        "changes",
    ] {
        if let Some(nested) = record.get(key) {
            collect_paths(nested, paths, depth + 1);
        }
    }
}

/// The files a call read.
pub fn read_paths(item: &TurnItem) -> Vec<String> {
    let mut paths = Vec::new();
    if let Some((_, input)) = dynamic(item) {
        collect_paths(input, &mut paths, 1);
    }
    paths
}

/// The picture a call opened (`viewedImagePathOf`): what the client could draw, by its name.
pub fn viewed_image(item: &TurnItem) -> Option<String> {
    let drawable = |path: &str| {
        let path = path.trim();
        let scheme = path.split_once("://").map(|(scheme, _)| scheme);
        let lower = path.to_lowercase();
        let known = [
            ".avif", ".bmp", ".gif", ".ico", ".heic", ".heif", ".jfif", ".jpeg", ".jpg", ".png",
            ".svg", ".tif", ".tiff", ".webp",
        ];
        (path.len() <= 4096
            && !path.contains(['\r', '\n'])
            && scheme
                .is_none_or(|scheme| scheme.eq_ignore_ascii_case("file") || scheme.contains('/'))
            && known.iter().any(|ending| lower.ends_with(ending)))
        .then(|| path.to_owned())
    };
    if let Some(path) = text(item, "viewedImagePath") {
        return drawable(path);
    }
    match read_paths(item).as_slice() {
        [path] if action(item) == Action::Read => drawable(path),
        _ => None,
    }
}

/// Where the path a call was given leads (`resolveViewedImageAsset`), and the file's name.
pub fn image_file(path: &str, root: &str) -> Option<(String, String)> {
    let full = if path
        .get(..5)
        .is_some_and(|start| start.eq_ignore_ascii_case("file:"))
    {
        let file = url::Url::parse(path).ok()?.to_file_path().ok()?;
        file.to_string_lossy().into_owned()
    } else if path.starts_with('/') || path.as_bytes().get(1) == Some(&b':') {
        path.to_owned()
    } else if path.starts_with("~/") {
        return None;
    } else {
        let relative = path.strip_prefix("./").unwrap_or(path);
        format!("{}/{relative}", root.trim_end_matches('/'))
    };
    let name = full.rsplit(['/', '\\']).next().unwrap_or(&full).to_owned();
    Some((full, name))
}

/// `threadReadTarget`: the thread a `t3_thread_read` call reads, and the title it returned.
pub fn thread_read(item: &TurnItem) -> Option<(ThreadId, Option<String>)> {
    let name = text(item, "toolName")?;
    if kind(item) != "dynamic_tool" || !name.ends_with("t3_thread_read") {
        return None;
    }
    let fields = fields(item);
    let input = fields.get("input").unwrap_or(&Value::Null);
    let args = if input["args"].is_object() {
        &input["args"]
    } else {
        input
    };
    let returned = fields.get("output").and_then(returned_thread);
    let of = |value: &Value| trimmed(value).map(str::to_owned);
    let asked = of(&args["threadId"]);
    let returned_id = returned.as_ref().and_then(|thread| of(&thread["threadId"]));
    let id = asked.or_else(|| returned_id.clone())?;
    let title = returned
        .filter(|_| returned_id.as_ref() == Some(&id))
        .and_then(|thread| of(&thread["title"]));
    Some((ThreadId::from(id), title))
}

/// The `thread` record of a tool's result, however the provider wrapped it.
fn returned_thread(output: &Value) -> Option<Value> {
    fn find(value: &Value, depth: usize) -> Option<Value> {
        if depth > 5 {
            return None;
        }
        match value {
            Value::Object(record) => {
                if let Some(thread) = record.get("thread").filter(|thread| thread.is_object()) {
                    return Some(thread.clone());
                }
                ["structuredContent", "result", "content", "output", "text"]
                    .iter()
                    .find_map(|name| find(record.get(*name)?, depth + 1))
            }
            Value::Array(values) => values.iter().take(8).find_map(|of| find(of, depth + 1)),
            Value::String(text)
                if text.len() < 128 * 1024 && text.trim_start().starts_with('{') =>
            {
                find(&serde_json::from_str(text).ok()?, depth + 1)
            }
            _ => None,
        }
    }
    find(output, 0)
}

/// `threadReadLabel`: what stands before the title, the title and what follows it.
pub fn thread_read_label(item: &TurnItem, title: &str) -> [String; 3] {
    let pieces = match phase(item) {
        _ if failed(item) => crate::tr!("Failed to read thread “{}”", _ = title),
        Phase::Completed => crate::tr!("Read thread “{}”", _ = title),
        Phase::Declined => crate::tr!("Declined to read thread “{}”", _ = title),
        Phase::Stopped => crate::tr!("Stopped reading thread “{}”", _ = title),
        _ => crate::tr!("Reading thread “{}”", _ = title),
    };
    let (before, after) = pieces.split_once(title).unwrap_or((pieces.as_str(), ""));
    [before.to_owned(), title.to_owned(), after.to_owned()]
}

/// `workspacePreparationRetryRunIds`: the run of `item`, when its worktree could not be prepared
/// and may be tried again.
pub fn retryable(item: &TurnItem, detail: &ThreadDetail) -> Option<RunId> {
    let id = item.base.run_id.as_ref()?;
    let run = detail.runs.iter().find(|run| run.id == *id)?;
    let preparation = run.extra.get("workspacePreparation")?;
    let mut own = detail
        .rows
        .iter()
        .map(|row| &row.item)
        .filter(|item| item.base.run_id.as_ref() == Some(id));
    let may = match run.status {
        RunStatus::Failed => own.any(prepares_no_workspace),
        RunStatus::Interrupted => {
            run.started_at.is_none()
                && preparation["type"] == "worktree"
                && own.any(|item| {
                    matches!(&item.body, TurnItemBody::CommandExecution { input, .. }
                        if input == "Preparing workspace")
                        && item.base.status == ItemStatus::Interrupted
                })
        }
        _ => false,
    };
    may.then(|| id.clone())
}

/// An error row about the workspace of its run.
pub fn prepares_no_workspace(item: &TurnItem) -> bool {
    kind(item) == "error"
        && item.base.status == ItemStatus::Failed
        && fields(item)
            .get("failure")
            .is_some_and(|failure| failure["code"] == "workspace_preparation_failed")
}

/// `mcpAppFromToolItem`: the server whose app came with a tool's result.
pub fn app_server(item: &TurnItem) -> Option<String> {
    let name = text(item, "toolName")?;
    let output = fields(item).get("output")?;
    let app = &output["t3McpApp"];
    let (server, tool) = (app["server"].as_str()?, app["tool"].as_str()?);
    let plain = |name: &str| -> String {
        let fits = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
        name.chars()
            .map(|c| if fits(c) { c } else { '_' })
            .collect()
    };
    let own = name == format!("{server}.{tool}")
        || name == format!("mcp__{}__{}", plain(server), plain(tool));
    (own && app["attachmentId"].is_string()).then(|| server.to_owned())
}

/// The files an edit touched.
pub fn changed_files(item: &TurnItem) -> Vec<String> {
    let changes = fields(item).get("changes").and_then(Value::as_array);
    match changes {
        Some(changes) if !changes.is_empty() => changes
            .iter()
            .filter_map(|change| change["path"].as_str().map(str::to_owned))
            .collect(),
        _ => text(item, "fileName")
            .map(str::to_owned)
            .into_iter()
            .collect(),
    }
}

/// `formatSearchToolLabel` over a call's input, or the item itself.
fn search_label(record: &Value) -> Option<String> {
    let first = |keys: &[&str]| keys.iter().find_map(|key| trimmed(record.get(key)?));
    let query = first(&["pattern", "query", "searchTerm", "regex", "grep", "needle"]);
    let glob = first(&[
        "glob",
        "globPattern",
        "glob_pattern",
        "include",
        "filePattern",
        "file_pattern",
    ]);
    let target = first(&[
        "path",
        "target_directory",
        "targetDirectory",
        "directory",
        "cwd",
        "root",
    ])
    .and_then(|path| {
        path.rsplit(['/', '\\'])
            .find(|part| !part.is_empty() && *part != ".")
    });
    Some(match (query, glob, target) {
        (Some(query), _, Some(target)) => tr!("Searched {query} in {target}", query, target),
        (_, Some(glob), Some(target)) => tr!("Searched files {glob} in {target}", glob, target),
        (_, Some(glob), None) => tr!("Searched files {glob}", glob),
        (Some(query), None, None) => tr!("Searched {query}", query),
        (None, None, Some(target)) => tr!("Searched in {target}", target),
        (None, None, None) => return None,
    })
}

fn is_js_repl(name: &str) -> bool {
    matches!(name, "js" | "cua_repl.js" | "node_repl.js")
}

/// `dynamicToolSurface`: JavaScript that drives the computer.
fn drives_computer(item: &TurnItem) -> bool {
    text(item, "toolSurface") == Some("computer")
        || dynamic(item).is_some_and(|(name, input)| {
            let code = input.get("code").and_then(Value::as_str).unwrap_or("");
            name == "cua_repl.js"
                || (is_js_repl(name) && (code.contains("sky.") || code.contains("@oai/sky")))
        })
}

/// `dynamicToolTitle`: JavaScript runs and skills name themselves.
fn dynamic_title(item: &TurnItem) -> Option<String> {
    let (name, input) = dynamic(item)?;
    if is_js_repl(name) {
        let own = title(item)
            .filter(|title| !title.eq_ignore_ascii_case("js") && !title.eq_ignore_ascii_case(name));
        return Some(match input.get("title").and_then(trimmed).or(own) {
            Some(title) => title.to_owned(),
            None if drives_computer(item) => t("Computer use").into(),
            None => t("Run JavaScript").into(),
        });
    }
    skill(item).map(|(name, _)| tr!("Skill: {name}", name))
}

/// `claudeSkillInvocation`: a skill's name and arguments.
pub fn skill(item: &TurnItem) -> Option<(&str, Option<&str>)> {
    let (name, input) = dynamic(item)?;
    if name != "Skill" {
        return None;
    }
    let skill = trimmed(input.get("skill")?)?;
    Some((skill, input.get("args").and_then(trimmed)))
}

pub fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Markdown marks a one-line thought drops.
static MARKS: LazyLock<[(Regex, &str); 6]> = LazyLock::new(|| {
    [
        (r"!?\[([^\]]*)\]\([^)]*\)", "$1"),
        (r"(?m)^[ \t]*(?:#{1,6}|[-*+]|\d+\.)[ \t]+", ""),
        (r"\*\*([^\s*][^*]*)\*\*", "$1"),
        (r"`+|~~", ""),
        (r"(^|[^\w*])\*([^\s*][^*\n]*)\*", "$1$2"),
        (r"(^|\W)_([^\s_][^_\n]*)_\b", "$1$2"),
    ]
    .map(|(pattern, with)| (Regex::new(pattern).expect("valid regex"), with))
});

/// A thought as one line of plain text (`sliceThoughtPreviewSource` and the inline preview).
pub fn thought_preview(text: &str) -> String {
    let mut plain = text[..text.floor_char_boundary(8_192)].to_owned();
    for (pattern, with) in &*MARKS {
        plain = pattern.replace_all(&plain, *with).into_owned();
    }
    let mut line = one_line(&plain);
    line.truncate(line.floor_char_boundary(2_048));
    line
}

/// `liveThoughtLine`: a thought's bold heading, else its first sentence.
pub fn live_thought(text: &str) -> String {
    let first = text.trim_start().lines().next().unwrap_or("").trim_end();
    if let Some(heading) = first
        .strip_prefix("**")
        .and_then(|rest| rest.strip_suffix("**"))
        .filter(|heading| !heading.is_empty() && !heading.contains('*'))
    {
        return one_line(heading);
    }
    let line = thought_preview(text);
    let mut chars = line.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let mut end = at + c.len_utf8();
        if matches!(c, '\u{3002}' | '\u{ff01}' | '\u{ff1f}') {
            return line[..end].to_owned();
        }
        if !matches!(c, '.' | '?' | '!') {
            continue;
        }
        if let Some((at, close)) = chars
            .peek()
            .copied()
            .filter(|(_, c)| matches!(c, '"' | '\'' | '\u{201d}' | '\u{2019}' | ')'))
        {
            end = at + close.len_utf8();
        }
        if line[end..].starts_with(char::is_whitespace) {
            return line[..end].to_owned();
        }
    }
    line
}

/// `providerErrorPresentation`: a provider error's row, with its retries.
fn error_label(item: &TurnItem) -> String {
    let failure = fields(item).get("failure");
    let limit = failure.is_some_and(|failure| failure["class"] == "usage_limit");
    let Some(retry) = fields(item).get("retry").filter(|retry| retry.is_object()) else {
        return if limit {
            t("Usage limit reached").into()
        } else {
            title(item).unwrap_or(t("Provider error")).to_owned()
        };
    };
    let attempt = retry["attempt"].as_u64().unwrap_or(0);
    let progress = match retry["maxAttempts"].as_u64() {
        Some(most) => format!("{attempt}/{most}"),
        None => attempt.to_string(),
    };
    match (item.base.status, limit) {
        (ItemStatus::Running, _) => tr!("Retrying provider ({progress})", progress),
        (ItemStatus::Completed, _) => {
            tr!("Provider recovered ({progress} retries)", attempt, progress)
        }
        (ItemStatus::Failed, true) => tr!(
            "Usage limit reached after {progress} retries",
            attempt,
            progress
        ),
        (ItemStatus::Failed, false) => {
            tr!("Provider error after {progress} retries", attempt, progress)
        }
        _ => tr!("Provider retry stopped ({progress})", progress),
    }
}

/// "Tasks 1/3 · Next step".
fn tasks_label(item: &TurnItem) -> String {
    let steps = fields(item).get("steps").and_then(Value::as_array);
    let steps = steps.map_or(&[][..], Vec::as_slice);
    let with = |status: &'static str| steps.iter().filter(move |step| step["status"] == *status);
    let current = with("running")
        .next()
        .or_else(|| with("pending").next())
        .and_then(|step| step["text"].as_str());
    let (done, total) = (with("completed").count(), steps.len());
    match current {
        Some(current) => tr!("Tasks {done}/{total} · {current}", done, total, current),
        None => tr!("Tasks {done}/{total}", done, total),
    }
}

/// `normalizeCompactToolLabel`, capitalised.
fn heading(text: &str) -> String {
    let trimmed = text.trim();
    let bare = [" completed", " complete"]
        .iter()
        .find_map(|tail| {
            let at = trimmed.len().checked_sub(tail.len())?;
            trimmed
                .get(at..)
                .is_some_and(|end| end.eq_ignore_ascii_case(tail))
                .then(|| trimmed[..at].trim_end())
        })
        .unwrap_or(trimmed);
    let mut chars = crate::i18n::known(bare).unwrap_or(bare).chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// `genericCommandStatusLabel` and the live row's "Running {program}".
fn command_status(phase: Phase, program: Option<&str>) -> String {
    let Some(program) = program else {
        return match phase {
            Phase::Running => t("Running command"),
            Phase::Failed => t("Failed command"),
            Phase::Declined => t("Declined command"),
            Phase::Stopped => t("Stopped command"),
            Phase::Completed | Phase::Idle => t("Ran command"),
        }
        .to_owned();
    };
    match phase {
        Phase::Running => tr!("Running {program}", program),
        Phase::Failed => tr!("Failed {program}", program),
        Phase::Declined => tr!("Declined {program}", program),
        Phase::Stopped => tr!("Stopped {program}", program),
        Phase::Completed | Phase::Idle => tr!("Ran {program}", program),
    }
}

/// `workEntryDisplayLabel`: what an entry says inside an opened group, and alone unless
/// [`lone_label`] names it better.
pub fn label(item: &TurnItem, root: &str) -> String {
    if let Some(tool) = t3_tool(item) {
        return t3_label(tool, item, phase(item));
    }
    let titled = |fallback: &str| heading(title(item).unwrap_or(fallback));
    match &item.body {
        TurnItemBody::Reasoning { text, .. } => {
            let line = thought_preview(text);
            if line.is_empty() {
                title(item).unwrap_or(t("Thinking")).to_owned()
            } else {
                line
            }
        }
        TurnItemBody::CommandExecution { input, .. } => {
            if input.trim().is_empty() {
                match title(item).map(heading) {
                    Some(title)
                        if !matches!(title.as_str(), "Ran command" | "Run command" | "Command") =>
                    {
                        title
                    }
                    _ => command_status(phase(item), None),
                }
            } else {
                command::display(input)
            }
        }
        TurnItemBody::ApprovalRequest { request_kind, .. } => {
            text(item, "prompt").unwrap_or(request_kind).to_owned()
        }
        TurnItemBody::UserInputRequest { .. } => match answered_heading(item) {
            Some(heading) => heading,
            None if fields(item).contains_key("questionAnswer") => titled(t("Answered questions")),
            None => titled(t("Input requested")),
        },
        TurnItemBody::Other(extra) => match kind(item) {
            "file_change" => {
                let files = changed_files(item);
                match files.split_first() {
                    Some((first, [])) => display_path(first, root),
                    Some((first, more)) => {
                        tr!(
                            "{path} +{count} more",
                            path = display_path(first, root),
                            count = more.len()
                        )
                    }
                    None => titled(t("File change")),
                }
            }
            "file_search" => title(item)
                .map(str::to_owned)
                .or_else(|| search_label(&Value::Object(extra.clone())))
                .unwrap_or_else(|| t("Searched files").into()),
            "web_search" => match extra.get("patterns").and_then(Value::as_array) {
                Some(patterns) if !patterns.is_empty() => patterns
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", "),
                _ => titled(t("Web search")),
            },
            "dynamic_tool" => {
                let input = extra.get("input").unwrap_or(&Value::Null);
                let named = match action(item) {
                    Action::CodeSearch | Action::FileSearch | Action::Search => search_label(input),
                    Action::Read => {
                        let paths = read_paths(item);
                        Some(match paths.split_first() {
                            Some((first, [])) => {
                                tr!("Read {path}", path = display_path(first, root))
                            }
                            Some((first, more)) => {
                                tr!(
                                    "Read {path} +{count} more",
                                    path = display_path(first, root),
                                    count = more.len()
                                )
                            }
                            None => t("Read file").into(),
                        })
                    }
                    _ => None,
                };
                named
                    .or_else(|| dynamic_title(item))
                    .unwrap_or_else(|| titled(text(item, "toolName").unwrap_or(t("Tool"))))
            }
            "system_notice" => text(item, "message").unwrap_or("").to_owned(),
            "notification" => titled(text(item, "summary").unwrap_or("notification")),
            "error" => error_label(item),
            "todo_list" => tasks_label(item),
            "thread_created" => t("Created thread").into(),
            other => titled(&other.replace('_', " ")),
        },
        _ => titled(&kind(item).replace('_', " ")),
    }
}

/// A single call's row outside a group (`singleToolCallLabel`, and an edit's summary).
pub fn lone_label(item: &TurnItem, root: &str) -> String {
    if is_reasoning(item) || t3_tool(item).is_some() {
        return match (label(item, root), is_reasoning(item)) {
            (line, true) if line == t("Thinking") => t("Thought").into(),
            (line, _) => line,
        };
    }
    if action(item) == Action::Edit {
        return summarize(&[item]);
    }
    if let Some(title) = dynamic_title(item) {
        return title;
    }
    if kind(item) == "web_search" {
        return title(item).unwrap_or(t("Web search")).to_owned();
    }
    label(item, root)
}

/// `liveWorkEntryLabel`.
pub fn live_label(item: &TurnItem, root: &str, active: bool) -> String {
    let phase = match phase(item) {
        Phase::Running | Phase::Completed if active => Phase::Running,
        phase => phase,
    };
    if let Some(tool) = t3_tool(item) {
        return t3_label(tool, item, phase);
    }
    match &item.body {
        TurnItemBody::Reasoning { text, .. } => {
            let line = thought_preview(text);
            match (line.is_empty(), phase) {
                (false, _) => line,
                (true, Phase::Running) => t("Thinking").into(),
                (true, _) => t("Thought").into(),
            }
        }
        TurnItemBody::CommandExecution { input, .. } => {
            let program = command::program(input);
            command_status(phase, program.as_deref())
        }
        _ => label(item, root),
    }
}

/// `workEntryIconName`.
pub fn icon(item: &TurnItem) -> &'static str {
    match kind(item) {
        "reasoning" => return "brain",
        "notification" => {
            if text(item, "outcome") == Some("failed") {
                return "circle-alert";
            }
            let source = fields(item).get("source").map(|source| &source["kind"]);
            return match source.and_then(Value::as_str) {
                Some("subagent" | "delegated_task") => "bot",
                Some("command") => "terminal",
                Some("monitor") => "eye",
                Some("system") => "t3-wordmark",
                _ => "zap",
            };
        }
        "system_notice" => {
            return if text(item, "level") == Some("info") {
                "zap"
            } else {
                "circle-alert"
            };
        }
        "user_input_request" | "approval_request" => return "message-circle",
        "todo_list" => return "list-todo",
        "error" => return "check",
        _ => {}
    }
    if drives_computer(item) {
        return "browser";
    }
    if text(item, "toolSurface") == Some("browser") {
        return "browser";
    }
    if dynamic(item).is_some_and(|(name, _)| is_js_repl(name)) {
        return "code-xml";
    }
    if let Some(tool) = t3_tool(item) {
        return tool.icon;
    }
    match (action(item), kind(item)) {
        (Action::Other, "subagent") => "bot",
        (Action::Other, "dynamic_tool") => "wrench",
        (Action::Other, _) => "zap",
        (Action::Update, _) => "hammer",
        (action, _) => action.icon(),
    }
}

/// `summarizedSteps`: thoughts and approvals don't count beside the steps they belong to.
fn steps<'a>(items: &[&'a TurnItem]) -> Vec<&'a TurnItem> {
    let tools: Vec<_> = items
        .iter()
        .copied()
        .filter(|item| !is_reasoning(item))
        .collect();
    let steps: Vec<_> = tools
        .iter()
        .copied()
        .filter(|item| kind(item) != "approval_request")
        .collect();
    if steps.is_empty() { tools } else { steps }
}

/// The name of the integration a call came through.
fn source(item: &TurnItem) -> Option<(&str, &str, bool)> {
    if t3_tool(item).is_some() {
        return None;
    }
    if drives_computer(item) {
        return Some(("computer-use", "Computer Use", false));
    }
    let source = fields(item).get("toolSource")?;
    Some((
        trimmed(source.get("key")?)?,
        trimmed(source.get("name")?)?,
        source["kind"] == "integration",
    ))
}

fn action_count(action: Action, items: &[&TurnItem]) -> usize {
    let files_of = match action {
        Action::Edit => changed_files,
        Action::Read => read_paths,
        _ => return items.len(),
    };
    let mut files = HashSet::new();
    let mut without = 0;
    for item in items {
        let of = files_of(item);
        if of.is_empty() {
            without += 1;
        }
        files.extend(of);
    }
    files.len() + without
}

/// What T3 actions change something, so they lead a summary (`summaryActionPriority`).
const LEADING: &[&str] = &[
    "delegate",
    "task-cancel",
    "thread-create",
    "thread-send",
    "thread-interrupt",
    "workflow-stop",
    "background-wait",
    "schedule-create",
    "schedule-update",
    "schedule-delete",
    "schedule-run",
    "thread-configure",
    "thread-fork",
    "thread-merge",
    "thread-organize",
    "thread-update",
    "queue-edit",
    "queue-cancel",
    "queue-reorder",
    "queue-steer",
    "question-respond",
    "worktree-handoff",
    "project-create",
    "project-update",
    "project-delete",
    "project-clone",
    "environment-update",
    "theme-set",
    "mcp-server-update",
    "mcp-server-remove",
    "attachment-prepare",
    "attachment-discard",
    "attachment-send",
];

#[derive(Clone, Copy, PartialEq)]
enum Counted {
    Own(&'static str),
    Tool(Action),
}

impl Counted {
    fn priority(self) -> u8 {
        match self {
            Self::Own(action) => u8::from(!LEADING.contains(&action)),
            Self::Tool(Action::Command | Action::Edit | Action::ThreadCreate) => 0,
            Self::Tool(Action::Other | Action::Update) => 2,
            Self::Tool(_) => 1,
        }
    }

    fn clause(self, items: &[&TurnItem]) -> String {
        match self {
            Self::Tool(action) => action.clause(action_count(action, items)),
            Self::Own(action) => {
                let done = items
                    .iter()
                    .filter(|item| phase(item) == Phase::Completed && !failed(item))
                    .count();
                let count = if done > 0 { done } else { items.len() };
                tables::SUMMARIES
                    .iter()
                    .find(|(name, ..)| *name == action)
                    .map_or_else(
                        || Action::Other.clause(count),
                        |(_, one, many)| counted(count, one, many),
                    )
            }
        }
    }
}

/// `summarizeToolGroup`: "Ran 2 commands and read 1 file".
pub fn summarize(items: &[&TurnItem]) -> String {
    let steps = steps(items);
    if steps.is_empty() {
        return match items.len() {
            0 | 1 => t("Thought").into(),
            count => tr!("Thought (×{count})", count),
        };
    }
    let mut groups: Vec<(Counted, Vec<&TurnItem>)> = Vec::new();
    let mut sources: Vec<(&str, &str, bool)> = Vec::new();
    let mut sourced = 0;
    for &item in &steps {
        if let Some(source) = source(item) {
            sourced += 1;
            if !sources.iter().any(|known| known.0 == source.0) {
                sources.push(source);
            }
            continue;
        }
        let by = match (t3_tool(item), dynamic(item)) {
            (Some(tool), Some((_, input))) => Counted::Own(t3_summary(tool, input)),
            _ => Counted::Tool(action(item)),
        };
        match groups.iter_mut().find(|(known, _)| *known == by) {
            Some((_, items)) => items.push(item),
            None => groups.push((by, vec![item])),
        }
    }
    let mut picked: Vec<usize> = (0..groups.len()).collect();
    picked.sort_by_key(|&at| (groups[at].0.priority(), at));
    picked.truncate(2);
    picked.sort_unstable();
    let mut clauses: Vec<String> = Vec::new();
    if !sources.is_empty() {
        let mut names: Vec<String> = Vec::new();
        for (_, name, _) in &sources {
            if !names.iter().any(|known| known == name) {
                names.push((*name).to_owned());
            }
        }
        let count = names.len();
        let names = join(&names);
        clauses.push(if sources.iter().all(|(.., integration)| *integration) {
            tr!("Used {names} integrations", count, names)
        } else {
            tr!("Used {names}", names)
        });
    }
    let mut shown = sourced;
    for at in picked {
        let (by, items) = &groups[at];
        shown += items.len();
        clauses.push(by.clause(items));
    }
    let rest = steps.len() - shown;
    if rest > 0 {
        clauses.push(counted(
            rest,
            "Performed 1 other action",
            "Performed {n} other actions",
        ));
    }
    for clause in clauses.iter_mut().skip(1) {
        // German writes nouns with a capital inside a sentence too.
        if crate::i18n::language() == "de" && !starts_without_noun(clause) {
            continue;
        }
        let mut chars = clause.chars();
        if let Some(first) = chars.next() {
            *clause = first.to_lowercase().chain(chars).collect();
        }
    }
    join(&clauses)
}

/// `lowercaseGermanLead`: the first words of German clauses that are no nouns.
fn starts_without_noun(clause: &str) -> bool {
    const LEADS: &[&str] = &[
        "An",
        "Auf",
        "Nach",
        "Beobachtet",
        "Eingereihte",
        "Geplante",
        "Offene",
        "Verknüpft",
        "Verknüpfte",
        "Versucht",
        "Set",
    ];
    LEADS.contains(&clause.split_whitespace().next().unwrap_or_default())
}

fn join(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [one, two] => tr!("{first} and {second}", first = one, second = two),
        [rest @ .., last] => tr!("{first}, and {last}", first = rest.join(", "), last),
    }
}

/// `toolGroupSummaryKind` as the icon it shows.
pub fn summary_icon(items: &[&TurnItem]) -> &'static str {
    let steps = steps(items);
    let Some(first) = steps.first() else {
        return "brain";
    };
    let every = |test: &dyn Fn(&TurnItem) -> bool| steps.iter().all(|item| test(item));
    if every(&|item| t3_tool(item).is_some_and(|tool| tool.icon == "git-pull-request")) {
        return "git-pull-request";
    }
    if let Some(surface) = steps.iter().rev().find_map(|item| {
        (drives_computer(item) || text(item, "toolSurface") == Some("browser")).then(|| icon(item))
    }) {
        return surface;
    }
    let by = action(first);
    if !every(&|item| action(item) == by) {
        return "hammer";
    }
    if by != Action::Other {
        return by.icon();
    }
    let of = kind(first);
    if !every(&|item| kind(item) == of) {
        return if every(&|item| !matches!(kind(item), "dynamic_tool" | "subagent")) {
            "zap"
        } else {
            "hammer"
        };
    }
    match of {
        "dynamic_tool" => "hammer",
        "subagent" => "bot",
        _ => "zap",
    }
}

/// `getQuestionTextPreview`: an answered request's questions on one line.
fn answered_heading(item: &TurnItem) -> Option<String> {
    let texts = fields(item)
        .get("questionAnswer")?
        .get("questionTextById")?
        .as_object()?;
    let line = texts
        .values()
        .filter_map(Value::as_str)
        .map(one_line)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    (!line.is_empty()).then_some(line)
}

/// `(question, answer)` pairs of an answered request (`getQuestionAnswerHistory`).
pub fn answers(item: &TurnItem) -> Vec<(String, String, String)> {
    let TurnItemBody::UserInputRequest {
        questions, extra, ..
    } = &item.body
    else {
        return Vec::new();
    };
    let answer = extra.get("questionAnswer");
    let answers = answer.and_then(|answer| answer["answers"].as_object());
    questions
        .iter()
        .map(|question| {
            let text = answers
                .and_then(|answers| answers.get(&question.id))
                .map(answer_text)
                .unwrap_or_default();
            (question.id.clone(), question.question.clone(), text)
        })
        .collect()
}

fn answer_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(values) => values
            .iter()
            .map(answer_text)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join(", "),
        Value::Object(record) => record.get("answers").map(answer_text).unwrap_or_default(),
        _ => String::new(),
    }
}

/// `getQuestionAnswerPreview`.
pub fn answer_preview(item: &TurnItem) -> Option<String> {
    let line = answers(item)
        .into_iter()
        .map(|(_, _, answer)| one_line(&answer))
        .filter(|answer| !answer.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    (!line.is_empty()).then_some(line)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn item(kind: &str, status: &str, more: Value) -> TurnItem {
        let mut item = json!({
            "id": "turn-item:1", "threadId": "thread:1", "runId": "run:1", "nodeId": null,
            "providerThreadId": null, "providerTurnId": null, "nativeItemRef": null,
            "parentItemId": null, "ordinal": 1, "status": status, "title": null,
            "startedAt": null, "completedAt": null, "updatedAt": "2026-12-12T13:00:00.000Z",
            "type": kind,
        });
        for (name, value) in more.as_object().expect("fields") {
            item[name] = value.clone();
        }
        serde_json::from_value(item).expect("item")
    }

    fn command(input: &str) -> TurnItem {
        item(
            "command_execution",
            "completed",
            json!({"input": input, "exitCode": 0}),
        )
    }

    fn tool(name: &str, status: &str, input: Value) -> TurnItem {
        item(
            "dynamic_tool",
            status,
            json!({"toolName": name, "input": input}),
        )
    }

    /// The expected lines are the ones the web's `summarizeToolGroup` gives.
    #[test]
    fn a_group_counts_files_once_and_leads_with_what_changed_something() {
        let read = tool("Read", "completed", json!({"file_path": "/w/a.ts"}));
        let edit = item("file_change", "completed", json!({"fileName": "a.ts"}));
        let search = item("web_search", "completed", json!({"patterns": ["x"]}));
        let (ls, thought) = (
            command("ls"),
            item(
                "reasoning",
                "completed",
                json!({"text": "hm", "streaming": false}),
            ),
        );
        assert_eq!(
            summarize(&[&read, &read, &ls]),
            "Read 1 file and ran 1 command"
        );
        assert_eq!(
            summarize(&[&search, &read, &ls, &ls, &edit, &thought]),
            "Ran 2 commands, changed 1 file, and performed 2 other actions"
        );
        assert_eq!(summarize(&[&thought, &thought]), "Thought (×2)");
        assert_eq!(summary_icon(&[&ls, &thought]), "terminal");
        assert_eq!(summary_icon(&[&ls, &read]), "hammer");
    }

    /// The translated messages are found by one state's English, so the others must agree too.
    #[test]
    fn each_tool_finds_its_own_sentence() {
        for tool in tables::TOOLS {
            for phase in [
                Phase::Running,
                Phase::Completed,
                Phase::Failed,
                Phase::Declined,
                Phase::Stopped,
            ] {
                assert_eq!(
                    t3_sentence(tool, phase, None),
                    t3_english(tool, phase, None)
                );
            }
        }
    }

    #[test]
    fn t3_tools_read_as_sentences() {
        let link = json!({"url": "https://github.com/o/r/pull/12"});
        let linked = tool("mcp__t3-code__link_pull_request", "completed", link.clone());
        assert_eq!(label(&linked, ""), "Linked PR #12");
        assert_eq!(icon(&linked), "git-pull-request");
        let mut refused = linked.clone();
        if let TurnItemBody::Other(fields) = &mut refused.body {
            fields.insert(
                "output".into(),
                json!([{"type": "text", "text": "{\"isError\":true}"}]),
            );
        }
        assert_eq!(label(&refused, ""), "Failed to link PR #12");
        let other = tool("mcp__github__link_pull_request", "completed", link);
        assert_eq!(action(&other), Action::Other);
    }

    #[test]
    fn a_thought_shows_its_heading_or_first_sentence() {
        assert_eq!(
            live_thought("**Planning the fix**\n\nFirst"),
            "Planning the fix"
        );
        assert_eq!(
            live_thought("Look at `a.rs` v1.2 first. Then"),
            "Look at a.rs v1.2 first."
        );
        assert_eq!(live_thought("no end yet"), "no end yet");
    }

    #[test]
    fn a_command_fails_by_its_exit_code_before_its_text() {
        let quiet = item(
            "command_execution",
            "completed",
            json!({"input": "x", "exitCode": 0, "output": "command not found"}),
        );
        assert!(!failed(&quiet));
        let loud = item(
            "command_execution",
            "completed",
            json!({"input": "x", "output": "zsh: command not found: x"}),
        );
        assert!(failed(&loud));
    }
}
