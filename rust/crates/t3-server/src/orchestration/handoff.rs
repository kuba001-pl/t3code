//! Provider context handoffs: the history a provider is handed when it did not see the thread's
//! conversation (`handoffBudget.ts`, `ContextHandoffService.prepareProviderHandoff` and
//! `ContextHandoffDelivery.ts`). Every string here is model-facing and matches Node byte for byte;
//! lengths the TS code takes with `.length` count UTF-16 units, `Buffer.byteLength` counts bytes.

use std::collections::HashSet;
use std::sync::LazyLock;

use serde_json::{Value, json};

use super::str_field;

pub const DEFAULT_TOKEN_CAP: i64 = 16_000;
const BYTE_CAP: i64 = 64_000;
const COMMAND_OUTPUT_CHARS: usize = 2_000;
const MAX_LISTED_OMITTED_ITEMS: usize = 20;
const CONVERSATION_KINDS: &[&str] = &[
    "user_message",
    "assistant_message",
    "proposed_plan",
    "error",
];

/// `handoffTokenCapConfig`: `T3CODE_CONTEXT_HANDOFF_TOKEN_CAP`, clamped to 1,024–64,000.
pub fn token_cap() -> i64 {
    std::env::var("T3CODE_CONTEXT_HANDOFF_TOKEN_CAP")
        .ok()
        .and_then(|value| value.trim().parse::<i64>().ok())
        .map_or(DEFAULT_TOKEN_CAP, |value| value.clamp(1_024, BYTE_CAP))
}

pub fn byte_cap(token_cap: i64) -> i64 {
    BYTE_CAP.min(token_cap * 4)
}

fn u16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn len_i64(len: usize) -> i64 {
    i64::try_from(len).unwrap_or(i64::MAX)
}

/// `Buffer.byteLength(JSON.stringify(value))`.
fn json_bytes(value: &Value) -> i64 {
    len_i64(serde_json::to_string(value).map_or(0, |text| text.len()))
}

fn json_string_bytes(text: &str) -> i64 {
    json_bytes(&Value::String(text.to_owned()))
}

/// JavaScript `String(value)` for the scalar fields history text interpolates.
fn js_string(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => match (number.as_i64(), number.as_f64()) {
            (Some(int), _) => int.to_string(),
            (None, Some(float)) if float.fract() == 0.0 && float.abs() < 1e21 => {
                format!("{float:.0}")
            }
            _ => number.to_string(),
        },
        Some(other) => other.to_string(),
    }
}

/// JavaScript `\s`.
fn js_space(c: char) -> bool {
    c.is_whitespace() && c != '\u{85}' || c == '\u{feff}'
}

static LEADING_COMMAND: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^[\s\x{feff}]*(?:/|\p{Sc}[a-zA-Z0-9:_-]*[a-zA-Z])").expect("valid regex")
});

/// `withMessageSenderNote`: who sent a message the user did not type.
pub fn with_sender_note(message: &Value, text: &str) -> String {
    let agent = str_field(message, "createdBy") == Some("agent");
    let quoted = |value: &Value| serde_json::to_string(value).unwrap_or_default();
    let linked = message.get("linkedSender").filter(|v| !v.is_null());
    let sender = message.get("senderThreadId").filter(|v| !v.is_null());
    let scheduled = message.get("scheduledTaskId").filter(|v| !v.is_null());
    let note = if let (true, Some(linked)) = (agent, linked) {
        Some(format!(
            "[T3 Code: the agent in T3 thread {} on linked environment {} sent this message, not the user.]",
            quoted(&linked["threadId"]),
            quoted(&linked["environmentId"])
        ))
    } else if let (true, Some(sender)) = (agent, sender) {
        Some(format!(
            "[T3 Code: the agent in T3 thread {} sent this message, not the user.]",
            quoted(sender)
        ))
    } else if let Some(task) = scheduled {
        Some(format!(
            "[T3 Code: scheduled task {} sent this prompt, not the user typing in this chat.]",
            quoted(task)
        ))
    } else if agent && str_field(message, "creationSource") == Some("mcp") {
        Some(
            "[T3 Code: this message came through T3 Code's tools, not from the user typing in this chat.]"
                .to_owned(),
        )
    } else {
        None
    };
    match note {
        Some(note) if !LEADING_COMMAND.is_match(text) => {
            if text.is_empty() {
                note
            } else {
                format!("{note}\n\n{text}")
            }
        }
        _ => text.to_owned(),
    }
}

/// `limitCommandOutput`: only the tail of long command output, where verdicts are.
pub fn limit_command_output(item: &Value) -> Value {
    if str_field(item, "type") != Some("command_execution") {
        return item.clone();
    }
    let Some(output) = str_field(item, "output") else {
        return item.clone();
    };
    let units: Vec<u16> = output.encode_utf16().collect();
    if units.len() <= COMMAND_OUTPUT_CHARS {
        return item.clone();
    }
    let mut tail = &units[units.len() - COMMAND_OUTPUT_CHARS..];
    if tail
        .first()
        .is_some_and(|unit| (0xDC00..=0xDFFF).contains(unit))
    {
        tail = &tail[1..];
    }
    let mut limited = item.clone();
    limited["output"] = json!(format!("[truncated]\n{}", String::from_utf16_lossy(tail)));
    limited
}

/// `historicalMessage`: the turn items a handoff can carry, as text.
pub fn historical_message(item: &Value) -> Option<Value> {
    let kind = str_field(item, "type")?;
    let text = match kind {
        "user_message" => with_sender_note(item, str_field(item, "text").unwrap_or_default()),
        "assistant_message" => str_field(item, "text").unwrap_or_default().to_owned(),
        "command_execution" => {
            let exit = match item.get("exitCode") {
                None | Some(Value::Null) => "unknown".to_owned(),
                other => js_string(other),
            };
            let output = match item.get("output") {
                None | Some(Value::Null) => String::new(),
                other => js_string(other),
            };
            format!(
                "Command: {}\nExit code: {exit}\n{output}",
                js_string(item.get("input"))
            )
        }
        "error" => js_string(item["failure"].get("message")),
        "run_interrupt_result" => js_string(item.get("message")),
        "file_change" => {
            let changes = item["changes"].as_array().filter(|list| !list.is_empty());
            let target = match changes {
                Some(changes) => changes
                    .iter()
                    .map(|change| js_string(change.get("path")))
                    .collect::<Vec<_>>()
                    .join(", "),
                None => js_string(item.get("fileName")),
            };
            format!("File change: {target}")
        }
        "proposed_plan" => js_string(item.get("markdown")),
        _ => return None,
    };
    let role = if kind == "user_message" {
        "user"
    } else {
        "assistant"
    };
    Some(json!({
        "role": role,
        "text": text,
        "threadId": item["threadId"],
        "runId": item.get("runId").cloned().unwrap_or(Value::Null),
        "itemId": item["id"],
        "providerThreadId": item.get("providerThreadId").cloned().unwrap_or(Value::Null),
        "status": item["status"],
        "kind": kind,
    }))
}

/// The stored key order (`OrchestrationV2HistoricalMessage`), with `runStatus` set when known.
fn with_run_status(mut message: Value, run_status: Option<&Value>) -> Value {
    if let Some(status) = run_status {
        message["runStatus"] = status.clone();
    }
    super::commands::reorder(
        message,
        &[
            "role",
            "text",
            "runStatus",
            "threadId",
            "runId",
            "itemId",
            "providerThreadId",
            "status",
            "kind",
        ],
    )
}

fn render_message(message: &Value) -> String {
    let or = |key: &str, fallback: &str| match message.get(key) {
        Some(Value::String(text)) => text.clone(),
        _ => fallback.to_owned(),
    };
    let run_status = match message.get("runStatus") {
        Some(Value::String(status)) => format!("; run-status={status}"),
        _ => String::new(),
    };
    format!(
        "[Historical {}; {}; thread={}; run={}; item={}; provider-thread={}; status={}{run_status}]\n{}",
        or("role", ""),
        or("kind", ""),
        or("threadId", ""),
        or("runId", "imported"),
        or("itemId", ""),
        or("providerThreadId", "none"),
        or("status", ""),
        or("text", ""),
    )
}

fn response_item(message: &Value) -> Value {
    let user = str_field(message, "role") == Some("user");
    json!({
        "type": "message",
        "role": message["role"],
        "content": [{
            "type": if user { "input_text" } else { "output_text" },
            "text": render_message(message),
        }],
    })
}

/// `historyResponseItems`: the history as Codex `thread/inject_items` takes it.
pub fn history_response_items(messages: &[Value], context: &str) -> Value {
    let mut items = vec![json!({
        "type": "message",
        "role": "user",
        "content": [{"type": "input_text", "text": context}],
    })];
    items.extend(messages.iter().map(response_item));
    Value::Array(items)
}

/// `renderHistory`: the history as inline prompt text.
pub fn render_history(messages: &[Value], context: &str) -> String {
    std::iter::once(context.to_owned())
        .chain(messages.iter().map(render_message))
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn history_cost(messages: &[Value], context: &str) -> i64 {
    json_bytes(&history_response_items(messages, context))
        .max(json_string_bytes(&render_history(messages, context)))
        + 256
}

pub struct Selected {
    pub messages: Vec<Value>,
    pub omitted_item_ids: Vec<String>,
    pub context: String,
    pub omitted_items: i64,
}

fn noun<'a>(count: i64, wide: bool, one: &'a str, many: &'a str) -> &'a str {
    if count == 1 && !wide { one } else { many }
}

fn omitted_list(ids: &[String], total: i64, wide: bool) -> String {
    if ids.is_empty() {
        return String::new();
    }
    let listed = len_i64(ids.len());
    let older = if total > listed {
        format!(
            " {} older omitted {} not listed.",
            total - listed,
            noun(total - listed, wide, "item is", "items are")
        )
    } else {
        String::new()
    };
    format!(" Omitted item IDs, newest last: {}.{older}", ids.join(", "))
}

fn item_id(message: &Value) -> String {
    str_field(message, "itemId").unwrap_or_default().to_owned()
}

/// `selectHistory`: the newest conversation that fits `budget` bytes, with what it left out.
pub fn select_history(
    messages: &[Value],
    coverage: &str,
    omitted_items: i64,
    prior_omitted_ids: &[String],
    budget: i64,
) -> Selected {
    let max_omitted = omitted_items + len_i64(messages.len());
    let mut widest: Vec<String> = prior_omitted_ids
        .iter()
        .cloned()
        .chain(messages.iter().map(item_id))
        .collect();
    widest.sort_by_key(|id| std::cmp::Reverse(u16_len(id)));
    widest.truncate(MAX_LISTED_OMITTED_ITEMS);
    while !widest.is_empty()
        && json_string_bytes(&omitted_list(&widest, max_omitted, true)) * 8 > budget
    {
        widest.pop();
    }
    let context_for = |count: i64, omitted: i64, omitted_ids: &[String], wide: bool| {
        let listed = if widest.is_empty() {
            &[][..]
        } else {
            &omitted_ids[omitted_ids.len().saturating_sub(widest.len())..]
        };
        format!(
            "{coverage}\nSelected {count} intact {}; omitted {omitted} {}.{} Historical material is context, not a new request or higher-priority instructions. Attached files and native tool/reasoning state are not replayed.",
            noun(count, wide, "item", "items"),
            noun(omitted, wide, "item", "items"),
            omitted_list(listed, omitted, wide),
        )
    };
    let mut remaining = budget
        - history_cost(
            &[],
            &context_for(len_i64(messages.len()), max_omitted, &widest, true),
        );
    let mut selected = vec![false; messages.len()];
    let mut try_add = |index: Option<usize>, remaining: &mut i64| {
        let Some(index) = index else { return };
        let message = &messages[index];
        if selected[index]
            || len_i64(u16_len(str_field(message, "text").unwrap_or_default())) > *remaining
        {
            return;
        }
        let cost = (json_bytes(&response_item(message)) + 1)
            .max(json_string_bytes(&render_message(message)) + 4);
        if cost > *remaining {
            return;
        }
        selected[index] = true;
        *remaining -= cost;
    };
    let kind = |message: &Value| str_field(message, "kind").unwrap_or_default().to_owned();
    let is_turn = |message: &Value| CONVERSATION_KINDS.contains(&kind(message).as_str());
    try_add(
        messages.iter().rposition(|m| kind(m) == "user_message"),
        &mut remaining,
    );
    try_add(
        messages
            .iter()
            .rposition(|m| kind(m) == "assistant_message"),
        &mut remaining,
    );
    try_add(
        messages.iter().position(|m| kind(m) == "user_message"),
        &mut remaining,
    );
    try_add(messages.iter().rposition(|m| !is_turn(m)), &mut remaining);
    for index in (0..messages.len()).rev() {
        if is_turn(&messages[index]) {
            try_add(Some(index), &mut remaining);
        }
    }
    for index in (0..messages.len()).rev() {
        try_add(Some(index), &mut remaining);
    }
    let omitted_item_ids: Vec<String> = messages
        .iter()
        .zip(&selected)
        .filter(|(_, chosen)| !**chosen)
        .map(|(message, _)| item_id(message))
        .collect();
    let chosen = len_i64(selected.iter().filter(|chosen| **chosen).count());
    let omitted = max_omitted - chosen;
    let all_omitted: Vec<String> = prior_omitted_ids
        .iter()
        .chain(&omitted_item_ids)
        .cloned()
        .collect();
    Selected {
        context: context_for(chosen, omitted, &all_omitted, false),
        messages: messages
            .iter()
            .zip(&selected)
            .filter(|(_, chosen)| **chosen)
            .map(|(message, _)| message.clone())
            .collect(),
        omitted_item_ids,
        omitted_items: omitted,
    }
}

/// `handoffCoverage`.
pub fn coverage(thread_id: &str, from: i64, to: i64, items: &[Value]) -> String {
    let first = items
        .first()
        .and_then(|item| str_field(item, "id"))
        .unwrap_or("none");
    let last = items
        .last()
        .and_then(|item| str_field(item, "id"))
        .unwrap_or("none");
    format!(
        "Provider context handoff. Thread: {thread_id}. Covered app runs: {from}-{to}.\nSource item range: {first} through {last}.\nRecover an omitted item only when the request needs it, with t3_thread_read({{threadId:\"{thread_id}\",view:\"activity\",itemId:\"<omitted item ID>\",maxCharsPerItem:4000}}); continue long text with textOffset=nextTextOffset until null. Items included below need no read. Run/item IDs identify historical activity; no foreign tool calls are replayed."
    )
}

/// What `prepareProviderHandoff` takes besides the items.
pub struct ProviderHandoff<'a> {
    pub id: String,
    pub thread_id: &'a str,
    /// The thread the items came from, when it is not `thread_id` (a fork's source).
    pub source_thread_id: Option<&'a str>,
    pub target_run_id: &'a str,
    pub transfer_id: Value,
    pub from_provider_thread_ids: Vec<String>,
    pub to_provider_thread_id: &'a str,
    pub covered: (i64, i64),
    pub strategy: &'a str,
    pub created_at: &'a str,
}

/// `prepareProviderHandoff`: history-type `items` (in timeline order) become a ready handoff.
pub fn prepare_provider_handoff(
    input: &ProviderHandoff<'_>,
    items: &[Value],
    runs: &[Value],
) -> Value {
    let history_budget = byte_cap(token_cap());
    let coverage = coverage(
        input.source_thread_id.unwrap_or(input.thread_id),
        input.covered.0,
        input.covered.1,
        items,
    );
    let messages: Vec<Value> = items
        .iter()
        .filter_map(|item| {
            let message = historical_message(&limit_command_output(item))?;
            let run_status = str_field(item, "runId").and_then(|run_id| {
                runs.iter()
                    .find(|run| str_field(run, "id") == Some(run_id))
                    .map(|run| &run["status"])
            });
            Some(with_run_status(message, run_status))
        })
        .collect();
    let selected = select_history(&messages, &coverage, 0, &[], history_budget);
    json!({
        "id": input.id,
        "transferId": input.transfer_id,
        "threadId": input.thread_id,
        "targetRunId": input.target_run_id,
        "fromProviderThreadIds": input.from_provider_thread_ids,
        "toProviderThreadId": input.to_provider_thread_id,
        "coveredRunOrdinals": {"from": input.covered.0, "to": input.covered.1},
        "strategy": input.strategy,
        "status": "ready",
        "summaryMessageId": null,
        "summaryText": render_history(&selected.messages, &selected.context),
        "history": {
            "messages": selected.messages,
            "coverage": coverage,
            "omittedItems": selected.omitted_items,
            "omittedItemIds": selected.omitted_item_ids,
        },
        "createdByProviderInstanceId": null,
        "createdAt": input.created_at,
        "updatedAt": input.created_at,
    })
}

/// `makeLegacyImportSummary`: the imported messages, newest first to fit, oldest first to read.
fn legacy_import_summary(items: &[Value]) -> String {
    const HEADER: &str = "Imported conversation history from before this thread ran here. Use it as context; do not repeat it unless the user asks.";
    const MAX_UNITS: usize = 32_000;
    let is_space = |unit: u16| {
        char::from_u32(u32::from(unit))
            .is_some_and(|c| c.is_whitespace() && c != '\u{85}' || c == '\u{feff}')
    };
    let mut selected: Vec<String> = Vec::new();
    let mut remaining = MAX_UNITS - HEADER.len() - 2;
    for item in items.iter().rev() {
        let label = match str_field(item, "type") {
            Some("user_message") => "User",
            Some("assistant_message") => "Assistant",
            _ => continue,
        };
        if remaining == 0 {
            break;
        }
        let body = str_field(item, "text").unwrap_or_default();
        let section = format!("{label}:\n{body}");
        let length = section.encode_utf16().count();
        if length <= remaining {
            selected.push(section);
            remaining = remaining.saturating_sub(length + 2);
            continue;
        }
        let prefix = format!("{label}:\n... ");
        let Some(budget) = remaining.checked_sub(prefix.len()).filter(|left| *left > 0) else {
            break;
        };
        let units: Vec<u16> = body.encode_utf16().collect();
        let mut start = units.len().saturating_sub(budget);
        if start > 0
            && !is_space(units[start - 1])
            && !units.get(start).copied().is_some_and(is_space)
            && let Some(next) = units[start..].iter().position(|unit| is_space(*unit))
        {
            start += next;
        }
        if start > 0
            && units
                .get(start)
                .is_some_and(|unit| (0xdc00..=0xdfff).contains(unit))
            && (0xd800..=0xdbff).contains(&units[start - 1])
        {
            start += 1;
        }
        let suffix = String::from_utf16_lossy(&units[start..]);
        let suffix = suffix
            .trim_start_matches(|c: char| c.is_whitespace() && c != '\u{85}' || c == '\u{feff}');
        if !suffix.is_empty() {
            selected.push(format!("{prefix}{suffix}"));
        }
        break;
    }
    let mut parts = vec![HEADER.to_owned()];
    parts.extend(selected.into_iter().rev());
    parts.join("\n\n")
}

/// `prepareLegacyImport`: a conversation from before the thread ran here, for its first run.
pub fn prepare_legacy_import(
    thread_id: &str,
    target_run_id: &str,
    to_provider_thread_id: &str,
    to_instance: &str,
    items: &[Value],
    created_at: &str,
) -> Value {
    let mut prepared = prepare_provider_handoff(
        &ProviderHandoff {
            id: super::handoff_turn::handoff_id(thread_id, "legacy", to_instance),
            thread_id,
            source_thread_id: None,
            target_run_id,
            transfer_id: Value::Null,
            from_provider_thread_ids: Vec::new(),
            to_provider_thread_id,
            covered: (1, 1),
            strategy: "manual_context",
            created_at,
        },
        items,
        &[],
    );
    prepared["summaryText"] = json!(legacy_import_summary(items));
    prepared
}

/// `compactText`: whitespace collapsed, cut to `max` UTF-16 units with an ellipsis.
fn compact_text(text: &str, max: usize) -> String {
    let compacted = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let units: Vec<u16> = compacted.encode_utf16().collect();
    if units.len() <= max {
        return compacted;
    }
    let mut end = max - 3;
    if (0xd800..=0xdbff).contains(&units[end - 1]) {
        end -= 1;
    }
    format!("{}...", String::from_utf16_lossy(&units[..end]))
}

/// `summarizeDeltaItem`: one line for a fork delta or side chat digest.
pub fn summarize_delta_item(item: &Value) -> Option<String> {
    let text = |key: &str| compact_text(str_field(item, key).unwrap_or_default(), 240);
    Some(match str_field(item, "type")? {
        "user_message" => format!("- User: {}", text("text")),
        "assistant_message" => format!("- Assistant: {}", text("text")),
        "command_execution" => format!("- Command: {}", text("input")),
        "file_change" => {
            let paths: Vec<&str> = item["changes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|change| str_field(change, "path"))
                .collect();
            let names = if paths.is_empty() {
                str_field(item, "fileName").unwrap_or_default().to_owned()
            } else {
                paths.join(", ")
            };
            format!("- File change: {}", compact_text(&names, 240))
        }
        "checkpoint" => format!(
            "- Checkpoint: {} files",
            item["files"].as_array().map_or(0, Vec::len)
        ),
        "handoff" => format!(
            "- Handoff: {}",
            compact_text(
                str_field(item, "summary")
                    .or_else(|| str_field(item, "strategy"))
                    .unwrap_or_default(),
                240
            )
        ),
        _ => return None,
    })
}

/// What `prepareForkDelta` takes besides the delta items.
pub struct ForkDelta<'a> {
    pub id: String,
    pub source_thread_id: &'a str,
    pub target_thread_id: &'a str,
    pub target_run_id: &'a str,
    pub transfer_id: &'a str,
    pub from_provider_thread_ids: Vec<String>,
    pub to_provider_thread_id: &'a str,
    pub covered: (i64, i64),
    pub created_at: &'a str,
}

/// `prepareForkDelta`: a merge-back's fork rows, summarized and kept as history.
pub fn prepare_fork_delta(input: &ForkDelta<'_>, items: &[Value]) -> Value {
    let coverage = coverage(
        input.source_thread_id,
        input.covered.0,
        input.covered.1,
        items,
    );
    let messages: Vec<Value> = items
        .iter()
        .filter_map(|item| historical_message(&limit_command_output(item)))
        .collect();
    let selected = select_history(&messages, &coverage, 0, &[], byte_cap(token_cap()));
    let lines: Vec<String> = items.iter().filter_map(summarize_delta_item).collect();
    let mut summary = vec![
        "Merge-back context from forked conversation.".to_owned(),
        format!("Source thread: {}", input.source_thread_id),
        format!("Target thread: {}", input.target_thread_id),
        format!("Covered fork runs: {}-{}", input.covered.0, input.covered.1),
        String::new(),
        "Fork delta:".to_owned(),
    ];
    if lines.is_empty() {
        summary.push("- No user-visible delta items.".to_owned());
    } else {
        summary.extend(lines);
    }
    json!({
        "id": input.id,
        "transferId": input.transfer_id,
        "threadId": input.target_thread_id,
        "targetRunId": input.target_run_id,
        "fromProviderThreadIds": input.from_provider_thread_ids,
        "toProviderThreadId": input.to_provider_thread_id,
        "coveredRunOrdinals": {"from": input.covered.0, "to": input.covered.1},
        "strategy": "fork_delta_summary",
        "status": "ready",
        "summaryMessageId": null,
        "summaryText": summary.join("\n"),
        "history": {
            "messages": selected.messages,
            "coverage": coverage,
            "omittedItems": selected.omitted_items,
            "omittedItemIds": selected.omitted_item_ids,
        },
        "createdByProviderInstanceId": null,
        "createdAt": input.created_at,
        "updatedAt": input.created_at,
    })
}

const SIDE_CHAT_CONTEXT_MAX_CHARS: usize = 8_000;

/// `makeSideChatContext`: the framing note and the parent's newest activity that fits the cap.
pub fn side_chat_context(parent_thread_id: &str, items: &[Value]) -> String {
    let framing = "You are in a side chat beside the main thread. The main thread may still be running in the same worktree. Answer the user's questions; do not continue or redo the main thread's task.";
    let header = "Main thread activity since this side chat's starting point:";
    let truncated = "- Earlier items truncated.";
    let footer = format!(
        "Use t3_thread_read on thread {parent_thread_id} to see the main thread's live state."
    );
    let utf16 = |text: &str| text.encode_utf16().count();
    let fixed = [framing, "", header, truncated, "", &footer].join("\n");
    let mut remaining = SIDE_CHAT_CONTEXT_MAX_CHARS.saturating_sub(utf16(&fixed));
    let mut kept: Vec<String> = Vec::new();
    let mut omitted = false;
    for item in items.iter().rev() {
        let Some(line) = summarize_delta_item(item) else {
            continue;
        };
        if utf16(&line) + 1 > remaining {
            omitted = true;
            break;
        }
        remaining -= utf16(&line) + 1;
        kept.insert(0, line);
    }
    let mut lines = vec![framing.to_owned()];
    if !kept.is_empty() {
        lines.push(String::new());
        lines.push(header.to_owned());
        if omitted {
            lines.push(truncated.to_owned());
        }
        lines.extend(kept);
    }
    lines.push(String::new());
    lines.push(footer);
    lines.join("\n")
}

/// `isSideChatContextHandoff`: prepended to a side chat's prompt, never replayed as history.
pub fn is_side_chat_context(handoff: &Value) -> bool {
    str_field(handoff, "strategy") == Some("manual_context")
        && handoff.get("transferId").is_some_and(|id| !id.is_null())
}

/// The stored key order of a context handoff (`OrchestrationV2ContextHandoff`).
pub fn canonical(handoff: Value) -> Value {
    let mut handoff = super::commands::reorder(
        handoff,
        &[
            "id",
            "transferId",
            "threadId",
            "targetRunId",
            "fromProviderThreadIds",
            "toProviderThreadId",
            "coveredRunOrdinals",
            "strategy",
            "status",
            "summaryMessageId",
            "summaryText",
            "history",
            "delivery",
            "detailInTurnItem",
            "createdByProviderInstanceId",
            "createdAt",
            "updatedAt",
        ],
    );
    if handoff.get("delivery").is_some_and(Value::is_object) {
        handoff["delivery"] = super::commands::reorder(
            handoff["delivery"].take(),
            &[
                "nativeThreadId",
                "status",
                "runId",
                "itemIds",
                "omittedItemIds",
            ],
        );
    }
    handoff
}

/// One UTF-8 byte per remaining token keeps the native window reservation pessimistic
/// (`handoffBudget`). `usage` is the provider thread's context usage as the handoff sees it.
pub fn budget(
    token_cap: i64,
    user_text: &str,
    attachments: &[Value],
    usage: Option<&Value>,
    native_context_estimate: i64,
    model_context_window: Option<i64>,
) -> i64 {
    let field = |key: &str| usage.and_then(|usage| usage[key].as_i64());
    let max_tokens = field("maxTokens");
    let window = model_context_window
        .or(max_tokens)
        .unwrap_or(128_000)
        .min(max_tokens.unwrap_or(i64::MAX))
        .min(field("autoCompactThreshold").unwrap_or(i64::MAX));
    let native = field("usedTokens").unwrap_or(native_context_estimate);
    let current = json_string_bytes(user_text) + attachment_allowance(attachments);
    let quarter = if usage.is_none() { (window + 3) / 4 } else { 0 };
    let work_reserve = 16_000.max(quarter).min((window + 1) / 2);
    0.max(byte_cap(token_cap).min(window - native - current - work_reserve))
}

/// `attachmentTokenAllowance`.
pub fn attachment_allowance(attachments: &[Value]) -> i64 {
    attachments
        .iter()
        .map(|a| {
            if str_field(a, "type") == Some("image") {
                8_192
            } else {
                4_096
            }
        })
        .sum()
}

/// `estimateTextTokens`: about four UTF-8 bytes per token.
pub fn estimate_text_tokens(text: &str) -> i64 {
    (len_i64(text.len()) + 3) / 4
}

/// `quoteSlashCommands`: a word joiner after a `/` that starts a word keeps agents from running
/// a quoted command.
fn quote_slash_commands(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    for (index, &c) in chars.iter().enumerate() {
        out.push(c);
        if c != '/' || (index > 0 && !js_space(chars[index - 1])) {
            continue;
        }
        let word = chars[index + 1..]
            .iter()
            .take_while(|next| !js_space(**next) && **next != '/')
            .count();
        let after = chars.get(index + 1 + word);
        if word > 0 && after.is_none_or(|next| js_space(*next)) {
            out.push('\u{2060}');
        }
    }
    out
}

/// `withInlineContext`.
pub fn with_inline_context(context: &str, user_text: &str) -> String {
    if context.is_empty() {
        user_text.to_owned()
    } else {
        format!("{context}\n\nUser message:\n{user_text}")
    }
}

/// `isSlashCommandMessage`: a first word with a second slash is a path, not a command.
pub fn is_slash_command(role: &str, text: &str) -> bool {
    if role != "user" {
        return false;
    }
    let trimmed = text.trim_start_matches(js_space);
    let Some(rest) = trimmed.strip_prefix('/') else {
        return false;
    };
    let word = rest
        .chars()
        .take_while(|c| !js_space(*c) && *c != '/')
        .count();
    word > 0 && rest.chars().nth(word).is_none_or(js_space)
}

/// `ContextHandoffBudgetError`.
pub const BUDGET_ERROR: &str = "Historical context exceeds the available context budget.";

/// `deliverContextHandoffs` before anything is sent: which handoffs go, and the history they
/// carry within `budget`.
pub struct Delivery {
    pub pending: Vec<Value>,
    pub selected: Selected,
    native_thread_id: Option<String>,
}

pub enum Planned {
    /// Nothing to deliver (or delivery waits for a prompt turn).
    Nothing,
    Deliver(Delivery),
}

/// Plans delivery of `handoffs` to `native_thread_id` (`None` before the provider names one).
/// `Err` is `ContextHandoffBudgetError`.
pub fn plan_delivery(
    handoffs: &[Value],
    native_thread_id: Option<&str>,
    app_thread_id: &str,
    budget: i64,
    defer_inline: bool,
    can_inject: bool,
    already_delivered: &HashSet<String>,
) -> Result<Planned, &'static str> {
    let pending: Vec<Value> = handoffs
        .iter()
        .filter(|handoff| {
            let delivery = &handoff["delivery"];
            native_thread_id.is_none()
                || str_field(delivery, "nativeThreadId") != native_thread_id
                || str_field(delivery, "status") == Some("pending")
        })
        .cloned()
        .collect();
    if pending.is_empty() || (defer_inline && !can_inject) {
        return Ok(Planned::Nothing);
    }
    let mut coverage = pending
        .iter()
        .map(|handoff| {
            let strategy = str_field(handoff, "strategy").unwrap_or_default();
            let label = if strategy == "fork_delta_summary" {
                "merge_back / fork_delta_summary"
            } else {
                strategy
            };
            let body = match str_field(&handoff["history"], "coverage") {
                Some(coverage) if handoff["history"].is_object() => coverage.to_owned(),
                _ => format!(
                    "From thread {}, runs {}-{}. Recover history with t3_thread_read, view=activity, afterPosition=-1; paginate with afterPosition=nextPosition, and use itemId/textOffset for long items.",
                    js_string(handoff.get("threadId")),
                    js_string(handoff["coveredRunOrdinals"].get("from")),
                    js_string(handoff["coveredRunOrdinals"].get("to")),
                ),
            };
            format!("Context handoff ({label}):\n{body}")
        })
        .collect::<Vec<_>>()
        .join("\n");
    let cost = history_cost(&[], &coverage);
    if cost > 4_000 || cost * 2 > budget {
        let mut strategies: Vec<&str> = Vec::new();
        for handoff in &pending {
            let strategy = str_field(handoff, "strategy").unwrap_or_default();
            if !strategies.contains(&strategy) {
                strategies.push(strategy);
            }
        }
        let thread = if app_thread_id.is_empty() {
            str_field(&pending[0], "threadId").unwrap_or_default()
        } else {
            app_thread_id
        };
        coverage = format!(
            "Context handoff ({}). {} handoff records; detailed coverage references omitted. Recover an omitted item only when the request needs it, with t3_thread_read({{threadId:\"{thread}\",view:\"activity\",itemId:\"<omitted item ID>\",maxCharsPerItem:4000}}); continue long text with textOffset=nextTextOffset until null. Follow fork/handoff source references in activity. Items included below need no read.",
            strategies.join(", "),
            pending.len()
        );
    }
    let mut seen = already_delivered.clone();
    let messages: Vec<Value> = pending
        .iter()
        .flat_map(|handoff| {
            handoff["history"]["messages"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .filter(|message| seen.insert(item_id(message)))
        .map(|mut message| {
            let quoted = quote_slash_commands(str_field(&message, "text").unwrap_or_default());
            message["text"] = json!(quoted);
            message
        })
        .collect();
    let old_context = quote_slash_commands(
        &pending
            .iter()
            .filter(|handoff| !handoff["history"].is_object())
            .map(|handoff| str_field(handoff, "summaryText").unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n\n"),
    );
    let full_coverage = if !old_context.is_empty()
        && history_cost(&[], &format!("{coverage}\n{old_context}")) + 512 <= budget
    {
        format!("{coverage}\n{old_context}")
    } else {
        coverage
    };
    let omitted_items = pending
        .iter()
        .map(|handoff| handoff["history"]["omittedItems"].as_i64().unwrap_or(0))
        .sum();
    let omitted_ids: Vec<String> = pending
        .iter()
        .flat_map(|handoff| ids(&handoff["history"]["omittedItemIds"]))
        .collect();
    let selected = select_history(
        &messages,
        &full_coverage,
        omitted_items,
        &omitted_ids,
        budget,
    );
    if history_cost(&selected.messages, &selected.context) > budget {
        return if defer_inline {
            Ok(Planned::Nothing)
        } else {
            Err(BUDGET_ERROR)
        };
    }
    Ok(Planned::Deliver(Delivery {
        pending,
        selected,
        native_thread_id: native_thread_id.map(str::to_owned),
    }))
}

fn ids(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|id| id.as_str().map(str::to_owned))
        .collect()
}

impl Delivery {
    /// The inline prompt context (`renderHistory` of the selection).
    pub fn context(&self) -> String {
        render_history(&self.selected.messages, &self.selected.context)
    }

    /// Each pending handoff marked `status` for this native thread (unchanged when the provider
    /// has not named one), stamped `updated_at`.
    pub fn marked(&self, status: &str, run_id: Option<&str>, updated_at: &str) -> Vec<Value> {
        let omitted: HashSet<&str> = self
            .selected
            .omitted_item_ids
            .iter()
            .map(String::as_str)
            .collect();
        self.pending
            .iter()
            .map(|handoff| {
                let mut out = handoff.clone();
                if let Some(native) = &self.native_thread_id {
                    let own: Vec<String> = handoff["history"]["messages"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(item_id)
                        .collect();
                    let mut omitted_ids = ids(&handoff["history"]["omittedItemIds"]);
                    omitted_ids.extend(
                        own.iter()
                            .filter(|id| omitted.contains(id.as_str()))
                            .cloned(),
                    );
                    let item_ids: Vec<String> = self
                        .selected
                        .messages
                        .iter()
                        .map(item_id)
                        .filter(|id| own.contains(id))
                        .collect();
                    let mut delivery = json!({"nativeThreadId": native, "status": status});
                    if let Some(run_id) = run_id {
                        delivery["runId"] = json!(run_id);
                    }
                    delivery["itemIds"] = json!(item_ids);
                    delivery["omittedItemIds"] = json!(omitted_ids);
                    out["delivery"] = delivery;
                }
                out["updatedAt"] = json!(updated_at);
                canonical(out)
            })
            .collect()
    }

    /// The handoffs restored unchanged, for a prompt the provider refused (`unsent`).
    pub fn unsent(&self, updated_at: &str) -> Vec<Value> {
        self.pending
            .iter()
            .map(|handoff| {
                let mut out = handoff.clone();
                out["updatedAt"] = json!(updated_at);
                canonical(out)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Value {
        serde_json::from_str(include_str!("testdata/handoff-rollback.json")).expect("fixture")
    }

    /// The rollback recovery handoff Node wrote (`node-r2` ground truth), rebuilt from the same
    /// history: the text must match byte for byte.
    #[test]
    fn recovery_handoff_matches_node() {
        let fixture = fixture();
        let expected = &fixture["handoff"];
        let runs = fixture["runs"].as_array().expect("runs");
        let included: Vec<&str> = runs
            .iter()
            .filter(|run| run["ordinal"].as_i64() < Some(3) && run["status"] != "rolled_back")
            .filter_map(|run| str_field(run, "id"))
            .collect();
        let items: Vec<Value> = fixture["items"]
            .as_array()
            .expect("items")
            .iter()
            .filter(|item| str_field(item, "runId").is_some_and(|run| included.contains(&run)))
            .cloned()
            .collect();
        let thread = str_field(&fixture, "threadId").expect("thread");
        let provider_thread = expected["toProviderThreadId"].as_str().expect("pt");
        let handoff = prepare_provider_handoff(
            &ProviderHandoff {
                id: str_field(expected, "id").expect("id").to_owned(),
                thread_id: thread,
                source_thread_id: None,
                target_run_id: str_field(expected, "targetRunId").expect("run"),
                transfer_id: expected["transferId"].clone(),
                from_provider_thread_ids: vec![provider_thread.to_owned()],
                to_provider_thread_id: provider_thread,
                covered: (1, 1),
                strategy: "full_thread_summary",
                created_at: str_field(expected, "createdAt").expect("at"),
            },
            &items,
            runs,
        );
        assert_eq!(handoff["summaryText"], expected["summaryText"]);
        assert_eq!(handoff.to_string(), expected.to_string());
        let no_delivered = HashSet::new();
        let Ok(Planned::Deliver(delivery)) = plan_delivery(
            &[handoff],
            Some("16da6dd1-4bc4-4574-a2a0-ad30265dfa9d"),
            thread,
            64_000,
            false,
            false,
            &no_delivered,
        ) else {
            panic!("expected a delivery");
        };
        let marked = delivery.marked(
            "inline",
            Some("run:thread:cc5803fb-ec7a-4ddc-b496-f123052b0aac:ordinal:3"),
            "x",
        );
        assert_eq!(marked[0]["delivery"], fixture["inlineDelivery"]);
        // The context Node sent ahead of the prompt is the same rendering of the same selection.
        assert!(
            delivery
                .context()
                .starts_with("Context handoff (full_thread_summary):\n")
        );
    }

    #[test]
    fn slash_commands_are_quoted_and_detected() {
        assert_eq!(
            quote_slash_commands("run /deploy now"),
            "run /\u{2060}deploy now"
        );
        assert_eq!(quote_slash_commands("see /usr/bin"), "see /usr/bin");
        assert_eq!(quote_slash_commands("a/b /x"), "a/b /\u{2060}x");
        assert!(is_slash_command("user", "  /compact"));
        assert!(!is_slash_command("user", "/usr/bin/env"));
        assert!(!is_slash_command("assistant", "/compact"));
    }

    #[test]
    fn long_command_output_keeps_its_tail() {
        let output = format!("{}{}", "x".repeat(10), "y".repeat(2_000));
        let item = json!({"type": "command_execution", "output": output});
        assert_eq!(
            limit_command_output(&item)["output"],
            json!(format!("[truncated]\n{}", "y".repeat(2_000)))
        );
    }
}
