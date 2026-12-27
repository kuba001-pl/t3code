//! `t3_thread_read` (`OrchestratorMcpService.readThread`): a thread's detail, its recent runs and a
//! page of its visible timeline, cut to fit what an agent's MCP client shows inline.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use super::access::{self, thread_not_found, unavailable};
use super::threads::{
    background_work, is_native_subagent, is_snoozed, pull_requests, service_caller, settled,
    thread_status, uri_component,
};
use super::{failure, ok};
use crate::SharedState;
use crate::mcp::{Caller, ToolResult};
use crate::orchestration::shell::read_thread_shell;
use crate::orchestration::str_field;
use crate::orchestration::thread::{ThreadReadError, read_thread_projection};

const DEFAULT_THREAD_READ_LIMIT: u64 = 10;
const DEFAULT_THREAD_RUN_LIMIT: usize = 1;
const DEFAULT_THREAD_ITEM_MAX_CHARS: usize = 500;
const THREAD_READ_TRUNCATED_NOTE: &str = "Some items are cut off (`textTruncated`). For the rest, raise `maxCharsPerItem`, or read again with that `itemId` and `textOffset=nextTextOffset`.";
/// Claude Code saves MCP results over ~25k tokens to a file instead of showing them.
const THREAD_READ_RESULT_MAX_BYTES: usize = 30_000;
const DELEGATED_TASK_PREFIX: &str = "thread:delegated-task:";
const WITHHELD: &str = "[withheld]";

static WEBHOOK_URL_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(/(?:v1/hooks/[0-9a-f]{16}|api/hooks)/[^/\s"'\\]+/)[A-Za-z0-9_-]+"#)
        .expect("webhook url pattern")
});

/// `withoutWebhookUrlToken`.
pub fn without_webhook_url_token(text: &str) -> String {
    WEBHOOK_URL_TOKEN
        .replace_all(text, format!("${{1}}{WITHHELD}"))
        .into_owned()
}

/// `readableDelegatedTaskId`: a copied id with raw colons names the stored encoded id.
fn readable_delegated_task_id(thread_id: &str) -> Option<String> {
    let rest = thread_id.strip_prefix(DELEGATED_TASK_PREFIX)?;
    if !rest.contains(':') || rest.contains('%') {
        return None;
    }
    let encoded = uri_component(rest);
    (encoded != rest).then(|| format!("{DELEGATED_TASK_PREFIX}{encoded}"))
}

/// A JS template literal's rendering of a field: absent is `undefined`.
fn js(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

/// `a ?? b` over JSON fields.
fn coalesce<'a>(first: Option<&'a Value>, second: Option<&'a Value>) -> Option<&'a Value> {
    first.filter(|v| !v.is_null()).or(second)
}

/// `[...].filter((line) => line !== undefined).join("\n")`: null joins as an empty line.
fn join_lines(lines: &[Option<String>]) -> String {
    lines
        .iter()
        .flatten()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n")
}

fn line(value: Option<&Value>) -> Option<String> {
    value.map(|v| match v {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    })
}

/// An object of the fields that are present, as `JSON.stringify` drops undefined ones.
fn present(fields: &[(&str, Option<&Value>)]) -> Value {
    let mut out = Map::new();
    for (key, value) in fields {
        if let Some(value) = value {
            out.insert((*key).to_owned(), (*value).clone());
        }
    }
    Value::Object(out)
}

/// `withoutWebhookSigningSecret`.
fn without_webhook_signing_secret(input: Option<&Value>) -> Option<Value> {
    let input = input?;
    if input["schedule"]["signature"]["secret"].is_string() {
        let mut copy = input.clone();
        copy["schedule"]["signature"]["secret"] = json!(WITHHELD);
        return Some(copy);
    }
    Some(input.clone())
}

/// `turnItemText`.
fn turn_item_text(item: &Value) -> Option<String> {
    let get = |key: &str| item.get(key);
    let text = |key: &str| line(get(key));
    Some(match str_field(item, "type").unwrap_or_default() {
        "notification" => join_lines(&[text("summary"), text("detail")]),
        "user_message" | "assistant_message" | "reasoning" => text("text").unwrap_or_default(),
        "proposed_plan" => text("markdown").unwrap_or_default(),
        "todo_list" => {
            let mut lines = vec![text("explanation")];
            for step in item["steps"].as_array().into_iter().flatten() {
                lines.push(Some(format!(
                    "[{}] {}",
                    js(step.get("status")),
                    js(step.get("text"))
                )));
            }
            join_lines(&lines)
        }
        "user_input_request" => match get("questionAnswer") {
            None => get("questions").map(Value::to_string)?,
            Some(answer) => {
                let mut by_question = Map::new();
                if let Some(entries) = answer["attachmentsByQuestionId"].as_object() {
                    for (question, attachments) in entries {
                        let Some(list) = attachments.as_array().filter(|l| !l.is_empty()) else {
                            continue;
                        };
                        let picked: Vec<Value> = list
                            .iter()
                            .map(|a| {
                                present(&[
                                    ("type", a.get("type")),
                                    ("id", a.get("id")),
                                    ("name", a.get("name")),
                                    ("mimeType", a.get("mimeType")),
                                    ("sizeBytes", a.get("sizeBytes")),
                                ])
                            })
                            .collect();
                        by_question.insert(question.clone(), Value::Array(picked));
                    }
                }
                let by_question = Value::Object(by_question);
                let mut out = Map::new();
                if let Some(answers) = answer.get("answers") {
                    out.insert("answers".into(), answers.clone());
                }
                if by_question.as_object().is_some_and(|m| !m.is_empty()) {
                    out.insert("attachmentsByQuestionId".into(), by_question);
                }
                if let Some(questions) = get("questions") {
                    out.insert("questions".into(), questions.clone());
                }
                Value::Object(out).to_string()
            }
        },
        "file_change" => {
            let counts = if get("additions").is_none() && get("deletions").is_none() {
                None
            } else {
                let count = |key: &str| match get(key) {
                    None | Some(Value::Null) => "0".to_owned(),
                    Some(v) => js(Some(v)),
                };
                Some(format!("+{} -{}", count("additions"), count("deletions")))
            };
            join_lines(&[
                text("fileName"),
                counts,
                line(coalesce(get("diffStr"), get("newStr"))),
            ])
        }
        "command_execution" => {
            join_lines(&[Some(format!("$ {}", js(get("input")))), text("output")])
        }
        "file_search" => {
            present(&[("pattern", get("pattern")), ("results", get("results"))]).to_string()
        }
        "web_search" => {
            present(&[("patterns", get("patterns")), ("results", get("results"))]).to_string()
        }
        "approval_request" => join_lines(&[
            line(coalesce(get("prompt"), get("requestKind"))),
            text("reason"),
        ]),
        "checkpoint" => get("files").map(Value::to_string)?,
        "run_interrupt_request" | "run_interrupt_result" | "system_notice" => {
            text("message").unwrap_or_default()
        }
        "error" => line(item["failure"].get("message")).unwrap_or_default(),
        "compaction" => js(Some(get("summary").filter(|v| !v.is_null())?)),
        "handoff" => match get("summary").filter(|v| !v.is_null()) {
            Some(summary) => js(Some(summary)),
            None => format!(
                "{} handoff to {}",
                js(get("strategy")),
                js(get("toProviderInstanceId"))
            ),
        },
        "fork" => format!("Forked to thread {}.", js(get("targetThreadId"))),
        "thread_created" => format!(
            "Created thread {} with {} ({}).",
            js(get("targetThreadId")),
            js(get("targetProviderInstanceId")),
            js(get("targetModel"))
        ),
        "secret_request" => format!(
            "Asked the user for {}: {}.",
            js(get("label")),
            js(get("secretStatus"))
        ),
        "feedback_request" => format!(
            "Asked the user to approve a {} report about {} for the T3 team: {}.",
            js(item["preview"].get("kind")),
            js(item["preview"].get("subject")),
            js(get("feedbackStatus"))
        ),
        "handoff_request" => format!(
            "Asked the user to move this thread{}: {}",
            get("label").map_or(String::new(), |l| format!(" to {}", js(Some(l)))),
            match get("failure") {
                None => format!("{}.", js(get("handoffStatus"))),
                Some(failure) => format!(
                    "{}, but the move failed: {}",
                    js(get("handoffStatus")),
                    js(Some(failure))
                ),
            }
        ),
        "link_request" => {
            if get("linkStatus") == Some(&json!("linked")) {
                format!(
                    "Linked {} ({}).",
                    js(coalesce(
                        coalesce(get("linkedLabel"), get("url")),
                        Some(&json!("an environment"))
                    )),
                    js(get("linkedAccess"))
                )
            } else {
                format!(
                    "Asked the user to link {}: {}.",
                    js(coalesce(get("url"), Some(&json!("an environment")))),
                    js(get("linkStatus"))
                )
            }
        }
        "subagent" => js(coalesce(
            coalesce(get("result"), get("progress")),
            get("prompt"),
        )),
        "dynamic_tool" => {
            let input = without_webhook_signing_secret(get("input"));
            present(&[
                ("toolName", get("toolName")),
                ("input", input.as_ref()),
                ("output", get("output")),
            ])
            .to_string()
        }
        _ => return None,
    })
}

/// `textPageEnd`: a cut inside a surrogate pair would leave half an emoji on each page.
fn text_page_end(text: Option<&[u16]>, offset: usize, max_chars: usize) -> usize {
    let end = offset + max_chars;
    let Some(text) = text else { return end };
    if end >= text.len() {
        return end;
    }
    let last = text[end - 1];
    if !(0xd800..=0xdbff).contains(&last) {
        return end;
    }
    if end - 1 > offset { end - 1 } else { end + 1 }
}

fn text_page_start(text: Option<&[u16]>, offset: usize) -> usize {
    let Some(text) = text else { return offset };
    if offset == 0 || offset >= text.len() {
        return offset;
    }
    let code = text[offset];
    let prev = text[offset - 1];
    if (0xdc00..=0xdfff).contains(&code) && (0xd800..=0xdbff).contains(&prev) {
        offset - 1
    } else {
        offset
    }
}

fn utf16_slice(text: &[u16], start: usize, end: usize) -> String {
    let start = start.min(text.len());
    let end = end.clamp(start, text.len());
    String::from_utf16_lossy(&text[start..end])
}

/// `idleCompactionOf` is set: T3 sent this `/compact` itself.
fn idle_compaction(message: &Value) -> bool {
    let is_command = message["role"] == "user"
        && message["text"]
            .as_str()
            .is_some_and(|t| t.trim().to_lowercase() == "/compact")
        && message["attachments"].as_array().is_none_or(Vec::is_empty);
    if !is_command {
        return false;
    }
    if let Some(kind) = message.get("idleCompaction") {
        return !kind.is_null();
    }
    message["createdBy"] == "agent" && message["creationSource"] == "server"
}

struct ItemInput<'a> {
    row: &'a Value,
    max_chars: usize,
    text_offset: Option<usize>,
    message: Option<&'a Value>,
}

/// `timelineItem`.
fn timeline_item(input: &ItemInput<'_>) -> Value {
    let item = &input.row["item"];
    let text: Option<Vec<u16>> =
        turn_item_text(item).map(|text| without_webhook_url_token(&text).encode_utf16().collect());
    let offset = text_page_start(text.as_deref(), input.text_offset.unwrap_or(0));
    let end = text_page_end(text.as_deref(), offset, input.max_chars);
    let truncated = text.as_ref().is_some_and(|t| t.len() > end);
    let item_type = str_field(item, "type").unwrap_or_default();
    let message_id = matches!(item_type, "user_message" | "assistant_message")
        .then(|| item.get("messageId").cloned().unwrap_or(Value::Null));
    let mut out = Map::new();
    out.insert("position".into(), input.row["position"].clone());
    out.insert("visibility".into(), input.row["visibility"].clone());
    out.insert("sourceThreadId".into(), input.row["sourceThreadId"].clone());
    out.insert("itemId".into(), input.row["sourceItemId"].clone());
    if item_type == "subagent"
        && let Some(id) = item.get("subagentId")
    {
        out.insert("subagentId".into(), id.clone());
    }
    if let Some(run) = item.get("runId") {
        out.insert("runId".into(), run.clone());
    }
    out.insert("messageId".into(), message_id.unwrap_or(Value::Null));
    let message = input.message;
    out.insert(
        "createdBy".into(),
        match message {
            None => Value::Null,
            Some(m) if idle_compaction(m) => json!("system"),
            Some(m) => m.get("createdBy").cloned().unwrap_or(Value::Null),
        },
    );
    out.insert(
        "creationSource".into(),
        message
            .and_then(|m| m.get("creationSource"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    if let Some(sender) = message.and_then(|m| m.get("senderThreadId")) {
        out.insert("senderThreadId".into(), sender.clone());
    }
    out.insert("type".into(), item["type"].clone());
    if let Some(status) = item.get("status") {
        out.insert("status".into(), status.clone());
    }
    if let Some(title) = item.get("title") {
        out.insert("title".into(), title.clone());
    }
    out.insert(
        "text".into(),
        text.as_ref()
            .map_or(Value::Null, |t| json!(utf16_slice(t, offset, end))),
    );
    out.insert("textTruncated".into(), json!(truncated));
    if truncated {
        out.insert("nextTextOffset".into(), json!(end));
    }
    if let Some(updated) = item.get("updatedAt") {
        out.insert("updatedAt".into(), updated.clone());
    }
    Value::Object(out)
}

fn json_bytes(value: &Value) -> usize {
    value.to_string().len()
}

/// The longest length in [low, high] that `fits`, or `low - 1`.
fn longest_fitting(mut low: i64, mut high: i64, fits: impl Fn(i64) -> bool) -> i64 {
    let mut best = low - 1;
    while low <= high {
        let mid = (low + high).div_euclid(2);
        if fits(mid) {
            best = mid;
            low = mid + 1;
        } else {
            high = mid - 1;
        }
    }
    best
}

/// `timelineItemWithin`: the item with its text cut, and an oversized title too, until it fits.
fn timeline_item_within(input: &ItemInput<'_>, max_bytes: usize) -> Value {
    let longest_text = |title: Value| {
        let with_text = |max_chars: i64| {
            let mut item = timeline_item(&ItemInput {
                row: input.row,
                max_chars: max_chars.max(0) as usize,
                text_offset: input.text_offset,
                message: input.message,
            });
            item["title"] = title.clone();
            item
        };
        let chars = longest_fitting(2, input.max_chars as i64 - 1, |n| {
            json_bytes(&with_text(n)) <= max_bytes
        });
        with_text(chars.max(1))
    };
    let item = longest_text(input.row["item"]["title"].clone());
    let Some(title) = item["title"].as_str().map(str::to_owned) else {
        return item;
    };
    if json_bytes(&item) <= max_bytes {
        return item;
    }
    let units: Vec<u16> = title.encode_utf16().collect();
    let cut_title = |chars: i64| {
        if chars <= 0 {
            String::new()
        } else {
            utf16_slice(&units, 0, text_page_end(Some(&units), 0, chars as usize))
        }
    };
    let title_chars = longest_fitting(1, units.len() as i64 - 1, |n| {
        let mut candidate = item.clone();
        candidate["title"] = json!(cut_title(n));
        json_bytes(&candidate) * 2 <= max_bytes
    });
    longest_text(json!(cut_title(title_chars.max(0))))
}

/// `timelineItemsWithinBudget`: the items, from the end the caller pages toward, that fit.
fn items_within_budget(
    envelope: &Value,
    inputs: &[ItemInput<'_>],
    newest_first: bool,
) -> (Vec<Value>, usize) {
    let mut empty = envelope.clone();
    empty["items"] = json!([]);
    let budget = THREAD_READ_RESULT_MAX_BYTES
        .saturating_sub(json_bytes(&empty))
        .max(THREAD_READ_RESULT_MAX_BYTES / 2);
    let mut items: Vec<Value> = Vec::new();
    let mut bytes = 0;
    let order: Vec<&ItemInput<'_>> = if newest_first {
        inputs.iter().rev().collect()
    } else {
        inputs.iter().collect()
    };
    for input in order {
        let item = timeline_item(input);
        bytes += json_bytes(&item) + usize::from(!items.is_empty());
        if bytes <= budget {
            items.push(item);
            continue;
        }
        if items.is_empty() {
            items.push(timeline_item_within(input, budget));
        }
        break;
    }
    if newest_first {
        items.reverse();
        let start = inputs.len() - items.len();
        (items, start)
    } else {
        (items, 0)
    }
}

/// `latestProviderTurnForAttempt(...).model`.
fn executed_model(projection: &Value, run: &Value) -> Option<Value> {
    let attempt = run.get("activeAttemptId").and_then(Value::as_str)?;
    projection["providerTurns"]
        .as_array()?
        .iter()
        .filter(|turn| turn["runAttemptId"] == attempt)
        .fold(None::<&Value>, |latest, turn| match latest {
            Some(l) if l["ordinal"].as_i64() >= turn["ordinal"].as_i64() => Some(l),
            _ => Some(turn),
        })
        .and_then(|turn| turn.get("model"))
        .filter(|m| !m.is_null())
        .cloned()
}

/// `threadRun`.
fn thread_run(projection: &Value, run: &Value) -> Value {
    let mut out = Map::new();
    out.insert("runId".into(), run["id"].clone());
    out.insert("ordinal".into(), run["ordinal"].clone());
    out.insert("status".into(), run["status"].clone());
    out.insert(
        "providerInstanceId".into(),
        run["modelSelection"]["instanceId"].clone(),
    );
    out.insert("model".into(), run["modelSelection"]["model"].clone());
    if let Some(model) = executed_model(projection, run) {
        out.insert("executedModel".into(), model);
    }
    out.insert("requestedAt".into(), run["requestedAt"].clone());
    out.insert("startedAt".into(), run["startedAt"].clone());
    out.insert("completedAt".into(), run["completedAt"].clone());
    Value::Object(out)
}

/// `liveQuestionRequestIds`.
fn live_question_request_ids(projection: &Value) -> Vec<Value> {
    let running: Vec<&Value> = projection["providerTurns"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|turn| turn["status"] == "running")
        .map(|turn| &turn["id"])
        .collect();
    projection["runtimeRequests"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| {
            r["status"] == "pending"
                && r["kind"] == "user_input"
                && r["responseCapability"]["type"] == "live"
                && !r["providerTurnId"].is_null()
                && running.contains(&&r["providerTurnId"])
        })
        .map(|r| r["id"].clone())
        .collect()
}

/// `detailActiveRunId`.
fn detail_active_run_id(shell: &Value, projection: &Value) -> Value {
    if !shell["activeRunId"].is_null() {
        return shell["activeRunId"].clone();
    }
    if shell["activityRunStatus"] != "waiting" {
        return Value::Null;
    }
    if shell["status"] == "waiting" {
        return shell["latestRunId"].clone();
    }
    projection["runs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|run| run["status"] == "waiting")
        .max_by_key(|run| run["ordinal"].as_i64())
        .map_or(Value::Null, |run| run["id"].clone())
}

/// `threadDetail`.
fn thread_detail(
    state: &SharedState,
    caller: &Caller,
    projection: &Value,
    item_count: usize,
    shell: &Value,
    first_page: bool,
) -> Value {
    let thread = &projection["thread"];
    let title = thread["title"].as_str().unwrap_or_default();
    let id = thread["id"].as_str().unwrap_or_default();
    let mut out = Map::new();
    let mut put = |key: &str, value: Value| {
        out.insert(key.to_owned(), value);
    };
    put("threadId", thread["id"].clone());
    put("projectId", thread["projectId"].clone());
    put("title", json!(title));
    put(
        "link",
        json!(access::caller_thread_link(state, caller, id, Some(title))),
    );
    put("createdBy", thread["createdBy"].clone());
    put("creationSource", thread["creationSource"].clone());
    put("status", thread_status(shell));
    put("latestRunId", shell["latestRunId"].clone());
    put("activeRunId", detail_active_run_id(shell, projection));
    put(
        "providerInstanceId",
        thread["modelSelection"]["instanceId"].clone(),
    );
    put("model", thread["modelSelection"]["model"].clone());
    put("runtimeMode", thread["runtimeMode"].clone());
    put("interactionMode", thread["interactionMode"].clone());
    put(
        "linkedPullRequest",
        thread
            .get("linkedPullRequest")
            .cloned()
            .unwrap_or(Value::Null),
    );
    let summary = pull_requests(thread);
    let count = summary["pullRequestCount"].as_u64().unwrap_or(0);
    let open = summary["openPullRequestCount"].as_u64().unwrap_or(0);
    if count > 0 {
        if !first_page || open == 0 {
            put("pullRequestCount", json!(count));
        } else {
            for (key, value) in summary {
                put(&key, value);
            }
        }
    }
    put(
        "titleRegeneration",
        match thread.get("titleRegeneration").filter(|t| !t.is_null()) {
            None => Value::Null,
            Some(regeneration) => json!({
                "requestId": regeneration["requestId"],
                "startedAt": regeneration["startedAt"],
            }),
        },
    );
    if let Some(last) = thread.get("lastTitleRegeneration").filter(|t| !t.is_null()) {
        put("lastTitleRegeneration", last.clone());
    }
    put("branch", thread["branch"].clone());
    put("worktreePath", thread["worktreePath"].clone());
    put(
        "parentThreadId",
        thread["lineage"]["parentThreadId"].clone(),
    );
    put(
        "relationshipToParent",
        thread["lineage"]["relationshipToParent"].clone(),
    );
    if is_native_subagent(thread) {
        put("readOnly", json!(true));
    }
    if let Some(from) = thread.get("delegatedFrom").filter(|d| !d.is_null()) {
        put("delegatedFrom", from.clone());
    }
    put(
        "runCount",
        json!(projection["runs"].as_array().map_or(0, Vec::len)),
    );
    put("itemCount", json!(item_count));
    put(
        "pendingRequestCount",
        json!(
            projection["runtimeRequests"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|r| r["status"] == "pending")
                .count()
        ),
    );
    let questions = live_question_request_ids(projection);
    if !questions.is_empty() {
        put("pendingQuestionRequestIds", Value::Array(questions));
    }
    put(
        "archived",
        json!(thread.get("archivedAt").is_some_and(|a| !a.is_null())),
    );
    let is_settled = settled(thread);
    put("settled", json!(is_settled));
    put(
        "settledAt",
        if is_settled {
            thread["settledAt"].clone()
        } else {
            Value::Null
        },
    );
    let snoozed = is_snoozed(shell, crate::time::now_ms());
    put("snoozed", json!(snoozed));
    put(
        "snoozedUntil",
        if snoozed {
            shell["snoozedUntil"].clone()
        } else {
            Value::Null
        },
    );
    if shell.get("pinnedAt").is_some_and(|p| !p.is_null()) {
        put("pinned", json!(true));
    }
    if caller.flags.thread_groups
        && let Some(group) = shell.get("group").filter(|g| !g.is_null())
    {
        put("group", group.clone());
    }
    let (blocked, tasks) = background_work(shell);
    if blocked == true {
        put("blockedOnThreadWait", json!(true));
    }
    if tasks.as_array().is_some_and(|t| !t.is_empty()) {
        put("pendingBackgroundTasks", tasks);
    }
    put("createdAt", thread["createdAt"].clone());
    put("updatedAt", thread["updatedAt"].clone());
    Value::Object(out)
}

struct TimelinePage<'a> {
    rows: Vec<&'a Value>,
    total_items: usize,
    has_more: bool,
    has_earlier: bool,
}

/// `getTimelinePage` over the thread's visible index.
fn timeline_page<'a>(
    visible: &'a [Value],
    item_id: Option<&str>,
    view: &str,
    after: i64,
    before: Option<i64>,
    limit: usize,
) -> TimelinePage<'a> {
    let position = |row: &Value| row["position"].as_i64().unwrap_or(-1);
    let total_items = visible.len();
    if let Some(item_id) = item_id {
        let matching: Vec<&Value> = visible
            .iter()
            .filter(|row| row["sourceItemId"] == item_id)
            .collect();
        return TimelinePage {
            has_more: matching.len() > limit,
            rows: matching.into_iter().take(limit).collect(),
            total_items,
            has_earlier: false,
        };
    }
    let in_view: Vec<&Value> = visible
        .iter()
        .filter(|row| {
            view == "activity"
                || matches!(
                    str_field(&row["item"], "type"),
                    Some("user_message" | "assistant_message" | "proposed_plan")
                )
        })
        .collect();
    let end = before.unwrap_or(i64::MAX);
    let matching: Vec<&Value> = in_view
        .iter()
        .copied()
        .filter(|row| position(row) > after && position(row) < end)
        .collect();
    let rows: Vec<&Value> = if before.is_none() {
        matching.iter().copied().take(limit).collect()
    } else {
        matching[matching.len().saturating_sub(limit)..].to_vec()
    };
    let page_start = rows.first().map_or(after + 1, |row| position(row));
    TimelinePage {
        has_more: if before.is_none() {
            matching.len() > rows.len()
        } else {
            in_view.last().is_some_and(|row| position(row) >= end)
        },
        has_earlier: in_view
            .first()
            .is_some_and(|row| position(row) < page_start),
        rows,
        total_items,
    }
}

fn read_failure(thread_id: &str, error: impl std::fmt::Display) -> Value {
    failure(
        "orchestration_error",
        &format!("Unable to read thread {thread_id}: {error}"),
    )
}

pub async fn read(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    service_caller(state, caller).await?;
    let requested = str_field(args, "threadId").unwrap_or_default().to_owned();
    let lookup = requested.clone();
    let engine = &state.orchestrator.engine;
    engine
        .ensure_transcript(&requested)
        .await
        .map_err(|_| unavailable())?;
    let found = state
        .read(move |connection| {
            let exact = read_thread_shell(connection, &lookup)?;
            let shell = match (exact, readable_delegated_task_id(&lookup)) {
                (Some(shell), _) => Some(shell),
                (None, Some(candidate)) => read_thread_shell(connection, &candidate)?,
                (None, None) => None,
            };
            let Some(shell) = shell else {
                return Ok(None);
            };
            let id = str_field(&shell, "id").unwrap_or_default().to_owned();
            match read_thread_projection(connection, &id) {
                Ok(projection) => Ok(Some((shell, projection))),
                Err(ThreadReadError::NotFound(_)) => Ok(None),
                Err(ThreadReadError::Sqlite(error)) => Err(error),
            }
        })
        .await
        .map_err(|_| unavailable())?;
    let Some((shell, projection)) = found else {
        return Err(thread_not_found(
            caller,
            &format!("Thread {requested} is no longer available."),
        ));
    };
    let uint = |key: &str| args.get(key).and_then(Value::as_u64);
    let item_id = str_field(args, "itemId");
    let after_position = args.get("afterPosition").and_then(Value::as_i64);
    let before_position = args.get("beforePosition").and_then(Value::as_i64);
    let view = str_field(args, "view").unwrap_or("messages");
    let limit = uint("limit").unwrap_or(DEFAULT_THREAD_READ_LIMIT).min(100) as usize;
    let max_chars =
        uint("maxCharsPerItem").map_or(DEFAULT_THREAD_ITEM_MAX_CHARS, |m| m.min(20_000) as usize);
    let run_limit = uint("runLimit").map(|l| l.min(50) as usize);
    let newest_first = before_position.is_some() || after_position.is_none();
    let empty = Vec::new();
    let visible = projection["visibleTurnItems"].as_array().unwrap_or(&empty);
    let page = timeline_page(
        visible,
        item_id,
        view,
        after_position.unwrap_or(-1),
        if newest_first {
            Some(before_position.unwrap_or(i64::MAX))
        } else {
            None
        },
        limit,
    );
    let thread_id = str_field(&shell, "id").unwrap_or_default().to_owned();
    let mut wanted: HashMap<String, Vec<String>> = HashMap::new();
    for row in &page.rows {
        let item = &row["item"];
        if matches!(
            str_field(item, "type"),
            Some("user_message" | "assistant_message")
        ) && let (Some(source), Some(message)) = (
            str_field(row, "sourceThreadId"),
            str_field(item, "messageId"),
        ) {
            wanted
                .entry(source.to_owned())
                .or_default()
                .push(message.to_owned());
        }
    }
    let messages = state
        .read(move |connection| {
            let mut found: HashMap<(String, String), Value> = HashMap::new();
            let mut statement = connection.prepare(
                "SELECT payload_json FROM orchestration_v2_projection_messages
                 WHERE thread_id = ?1 AND message_id = ?2",
            )?;
            for (thread, ids) in wanted {
                for id in ids {
                    let payload: Option<String> =
                        statement.query_row([&thread, &id], |row| row.get(0)).ok();
                    if let Some(message) = payload.and_then(|p| serde_json::from_str(&p).ok()) {
                        found.insert((thread.clone(), id), message);
                    }
                }
            }
            Ok(found)
        })
        .await
        .map_err(|error| read_failure(&thread_id, error))?;
    let first_page = after_position.is_none()
        && item_id.is_none()
        && before_position.is_none_or(|b| b >= page.total_items as i64);
    let thread = thread_detail(
        state,
        caller,
        &projection,
        page.total_items,
        &shell,
        first_page,
    );
    let effective_run_limit = run_limit.unwrap_or(if first_page {
        DEFAULT_THREAD_RUN_LIMIT
    } else {
        0
    });
    let mut runs: Vec<&Value> = projection["runs"]
        .as_array()
        .into_iter()
        .flatten()
        .collect();
    runs.sort_by_key(|run| std::cmp::Reverse(run["ordinal"].as_i64()));
    let recent_runs: Vec<Value> = runs
        .into_iter()
        .take(effective_run_limit)
        .map(|run| thread_run(&projection, run))
        .collect();
    let mut envelope = json!({
        "thread": thread,
        "recentRuns": recent_runs,
        "nextPosition": null,
        "hasMore": false,
    });
    if page.has_earlier {
        envelope["earlierPosition"] = json!(0);
    }
    envelope["note"] = json!(THREAD_READ_TRUNCATED_NOTE);
    let inputs: Vec<ItemInput<'_>> = page
        .rows
        .iter()
        .map(|row| {
            let key = (
                str_field(row, "sourceThreadId")
                    .unwrap_or_default()
                    .to_owned(),
                str_field(&row["item"], "messageId")
                    .unwrap_or_default()
                    .to_owned(),
            );
            ItemInput {
                row,
                max_chars,
                text_offset: item_id.map(|_| uint("textOffset").unwrap_or(0) as usize),
                message: messages.get(&key),
            }
        })
        .collect();
    let (items, start) = items_within_budget(&envelope, &inputs, newest_first);
    let earlier = if page.has_earlier || start > 0 {
        items.first().map(|item| item["position"].clone())
    } else {
        None
    };
    let next_position = items
        .last()
        .map_or(Value::Null, |item| item["position"].clone());
    let has_more = page.has_more || (!newest_first && items.len() < page.rows.len());
    let truncated = items.iter().any(|item| item["textTruncated"] == true);
    let mut result = Map::new();
    result.insert("thread".into(), envelope["thread"].take());
    result.insert("recentRuns".into(), envelope["recentRuns"].take());
    result.insert("items".into(), Value::Array(items));
    result.insert("nextPosition".into(), next_position);
    result.insert("hasMore".into(), json!(has_more));
    if let Some(earlier) = earlier {
        result.insert("earlierPosition".into(), earlier);
    }
    if truncated {
        result.insert("note".into(), json!(THREAD_READ_TRUNCATED_NOTE));
    }
    ok(Value::Object(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webhook_tokens_are_withheld() {
        assert_eq!(
            without_webhook_url_token("see https://x/api/hooks/abc/SECRET_1 now"),
            "see https://x/api/hooks/abc/[withheld] now"
        );
    }

    #[test]
    fn delegated_ids_with_raw_colons_name_the_encoded_id() {
        assert_eq!(
            readable_delegated_task_id("thread:delegated-task:a:b").as_deref(),
            Some("thread:delegated-task:a%3Ab")
        );
        assert_eq!(readable_delegated_task_id("thread:delegated-task:ab"), None);
    }

    #[test]
    fn pages_never_split_a_surrogate_pair() {
        let text: Vec<u16> = "a😀b".encode_utf16().collect();
        assert_eq!(text_page_end(Some(&text), 0, 2), 1);
        assert_eq!(text_page_start(Some(&text), 2), 1);
    }
}
