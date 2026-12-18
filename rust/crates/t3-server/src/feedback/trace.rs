//! `FeedbackTrace.ts`: the outline of a thread's last few started turns (who spoke, which tools
//! ran), with the scrubbed text of the last `turns` of them when asked.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use super::scrub::scrub_text;

const MAX_ENTRIES: usize = 80;
const MAX_TEXT_CHARS: usize = 1_000;
const FEEDBACK_TRACE_MAX_BYTES: usize = 16_000;
const FEEDBACK_TRACE_TURNS: i64 = 5;

pub const ITEM_TYPES: [&str; 8] = [
    "user_message",
    "assistant_message",
    "dynamic_tool",
    "command_execution",
    "file_change",
    "file_search",
    "web_search",
    "subagent",
];

/// Claude and Codex mark other MCP servers' tools; other harnesses name them like built-ins.
const NAMES_BUILT_IN_TOOLS: [&str; 2] = ["claudeAgent", "codex"];

pub fn window(turns: i64) -> usize {
    turns.max(FEEDBACK_TRACE_TURNS).min(MAX_ENTRIES as i64) as usize
}

fn built_in_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && name.len() <= 64
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn tool_name(item: &Value, t3_tools: &[&str], names_built_ins: bool) -> String {
    let kind = item["type"].as_str().unwrap_or_default();
    if kind == "command_execution" {
        return "shell".into();
    }
    if kind != "dynamic_tool" {
        return kind.into();
    }
    let name = item["toolName"].as_str().unwrap_or_default();
    if let Some(t3) = super::resolve_t3_tool_name(name, t3_tools) {
        return t3;
    }
    if names_built_ins
        && item["toolSource"]["kind"] != "integration"
        && !name.to_lowercase().starts_with("mcp")
        && built_in_name(name)
    {
        name.into()
    } else {
        "mcp".into()
    }
}

fn outcome(item: &Value) -> &'static str {
    match item["status"].as_str() {
        Some("failed") => "error",
        Some("completed") => {
            let failed = item["type"] == "command_execution"
                && (item["exitCode"].as_i64().unwrap_or(0) != 0
                    || item["outputIndicatesFailure"] == true);
            if failed { "error" } else { "ok" }
        }
        _ => "unfinished",
    }
}

pub struct TraceInput<'a> {
    pub runs: &'a [Value],
    pub items: &'a [Value],
    pub turns: i64,
    pub with_text: bool,
    pub sensitive: &'a [String],
    pub t3_tools: &'a [&'a str],
    pub driver_of: &'a dyn Fn(&Value) -> String,
    pub submitting_run_id: &'a str,
}

fn trace_value(turns: usize, entries: &[Map<String, Value>], truncated: bool) -> Value {
    let text_turns: HashSet<i64> = entries
        .iter()
        .filter(|entry| entry.contains_key("text"))
        .filter_map(|entry| entry["turn"].as_i64())
        .collect();
    json!({
        "turns": turns,
        "textTurns": text_turns.len(),
        "truncated": truncated,
        "entries": entries,
    })
}

/// `buildFeedbackTrace`.
pub fn build(input: &TraceInput) -> Value {
    let window = window(input.turns);
    let mut started: Vec<&Value> = input
        .runs
        .iter()
        .filter(|run| !run["startedAt"].is_null())
        .collect();
    started.sort_by_key(|run| run["ordinal"].as_i64().unwrap_or_default());
    let runs = &started[started.len().saturating_sub(window)..];
    let first_text_turn = if input.with_text {
        runs.len() as i64 - input.turns + 1
    } else {
        i64::MAX
    };
    let turn_of: HashMap<&str, (i64, &Value)> = runs
        .iter()
        .enumerate()
        .filter_map(|(index, run)| Some((run["id"].as_str()?, (index as i64 + 1, *run))))
        .collect();
    // The `t3_feedback` call making this report is still running; listed, it reads as hung.
    let submitting = |item: &Value| {
        item["runId"] == input.submitting_run_id
            && item["type"] == "dynamic_tool"
            && outcome(item) == "unfinished"
            && super::resolve_t3_tool_name(
                item["toolName"].as_str().unwrap_or_default(),
                input.t3_tools,
            )
            .as_deref()
                == Some("t3_feedback")
    };
    let mut truncated = input.turns > window as i64 && started.len() >= window;
    let mut placed: Vec<(i64, i64, &Value, &Value)> = input
        .items
        .iter()
        .filter(|item| item["parentItemId"].is_null() && !submitting(item))
        .filter_map(|item| {
            let (turn, run) = turn_of.get(item["runId"].as_str()?)?;
            Some((
                *turn,
                item["ordinal"].as_i64().unwrap_or_default(),
                item,
                *run,
            ))
        })
        .collect();
    placed.sort_by_key(|(turn, ordinal, _, _)| (*turn, *ordinal));
    let mut entries: Vec<Map<String, Value>> = Vec::new();
    for (turn, _, item, run) in placed {
        let kind = item["type"].as_str().unwrap_or_default();
        let mut entry = Map::new();
        entry.insert("turn".into(), json!(turn));
        if kind == "user_message" || kind == "assistant_message" {
            let text = item["text"].as_str().unwrap_or_default();
            entry.insert(
                "type".into(),
                json!(if kind == "user_message" {
                    "user"
                } else {
                    "assistant"
                }),
            );
            entry.insert("length".into(), json!(text.chars().count()));
            if turn >= first_text_turn {
                let (scrubbed, cut) = scrub_text(text, input.sensitive, MAX_TEXT_CHARS);
                truncated |= cut;
                entry.insert("text".into(), json!(scrubbed));
            }
        } else {
            let names_built_ins = NAMES_BUILT_IN_TOOLS.contains(&(input.driver_of)(run).as_str());
            entry.insert("type".into(), json!("tool"));
            entry.insert(
                "tool".into(),
                json!(tool_name(item, input.t3_tools, names_built_ins)),
            );
            entry.insert("outcome".into(), json!(outcome(item)));
            let millis = |key: &str| item[key].as_str().and_then(crate::time::parse_iso);
            if let (Some(start), Some(end)) = (millis("startedAt"), millis("completedAt")) {
                entry.insert("durationMs".into(), json!((end - start).max(0)));
            }
        }
        entries.push(entry);
    }
    // Tool calls go first, oldest first, so the messages of every turn stay.
    while entries.len() > MAX_ENTRIES {
        let index = entries
            .iter()
            .position(|entry| entry["type"] == "tool")
            .unwrap_or(0);
        entries.remove(index);
        truncated = true;
    }
    loop {
        let trace = trace_value(runs.len(), &entries, truncated);
        if serde_json::to_string(&trace).map_or(0, |text| text.len()) <= FEEDBACK_TRACE_MAX_BYTES {
            return trace;
        }
        truncated = true;
        match entries.iter().position(|entry| entry.contains_key("text")) {
            None => {
                entries.remove(0);
            }
            Some(index) => {
                entries[index].shift_remove("text");
            }
        }
    }
}
