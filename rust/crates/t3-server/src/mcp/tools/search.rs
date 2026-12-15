//! `tool_search` (`toolkits/toolSearch`, `McpToolExposure.search`): finds tools a deferring
//! session has not listed. In `deferred` mode the found tools are listed to the session from
//! then on; in `deferred-proxy` mode they come back with their schemas for `tool_call`.

use serde_json::{Value, json};

use super::super::{Caller, ToolOutput, ToolResult, catalog};
use crate::SharedState;

const MAX_RESULTS: usize = 10;
/// Antigravity caps inline tool results near 10 KB.
const MAX_PROXY_SCHEMA_BYTES: usize = 8_000;

fn score(name: &str, description: &str, terms: &[String]) -> u32 {
    let name = name.to_lowercase();
    let description = description.to_lowercase();
    terms
        .iter()
        .map(|term| {
            if *term == name {
                100
            } else if name.contains(term.as_str()) {
                3
            } else if description.contains(term.as_str()) {
                1
            } else {
                0
            }
        })
        .sum()
}

/// `String.prototype.slice(0, n)` on UTF-16 code units, keeping whole characters.
fn slice_utf16(text: &str, units: usize) -> &str {
    let mut used = 0;
    for (index, character) in text.char_indices() {
        used += character.len_utf16();
        if used > units {
            return &text[..index];
        }
    }
    text
}

pub fn search(state: &SharedState, caller: &Caller, query: &str) -> ToolResult {
    let Some(thread) = &caller.thread else {
        return Err(super::failure(
            "capability_denied",
            "tool_search needs a T3 thread credential.",
        ));
    };
    let mode = caller.exposure.as_deref();
    let mut terms: Vec<String> = query
        .to_lowercase()
        .split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'))
        .filter(|term| !term.is_empty())
        .map(str::to_owned)
        .collect();
    if mode == Some("deferred-proxy")
        && terms
            .iter()
            .any(|term| matches!(term.as_str(), "remind" | "reminder" | "reminders"))
    {
        terms.push("schedule_task".into());
    }
    let mut found: Vec<(&catalog::CatalogTool, u32)> = catalog::CATALOG
        .iter()
        .filter(|tool| tool.name != "tool_search" && tool.name != "tool_call")
        .filter(|tool| tool.enabled_when.admits(caller))
        .map(|tool| {
            let description = tool.tool["description"].as_str().unwrap_or_default();
            (tool, score(&tool.name, description, &terms))
        })
        .filter(|(_, score)| *score > 0)
        .collect();
    // A stable sort, like `Array.prototype.sort`.
    found.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    found.truncate(MAX_RESULTS);
    let description = |tool: &catalog::CatalogTool| {
        tool.tool["description"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    if mode == Some("deferred-proxy") {
        let bytes = |results: &[Value]| json!({"tools": results}).to_string().len();
        let mut results: Vec<Value> = Vec::new();
        for (tool, _) in &found {
            let mut with_schema = json!({"name": tool.name, "description": description(tool)});
            if let Some(schema) = tool.tool.get("inputSchema") {
                with_schema["inputSchema"] = schema.clone();
            }
            results.push(with_schema);
            if bytes(&results) <= MAX_PROXY_SCHEMA_BYTES {
                continue;
            }
            results.pop();
            results.push(json!({"name": tool.name, "description": description(tool)}));
            if bytes(&results) <= MAX_PROXY_SCHEMA_BYTES {
                continue;
            }
            results.pop();
            if results.is_empty() {
                results.push(json!({
                    "name": tool.name,
                    "description": format!(
                        "{} (Truncated: exceeds response budget.)",
                        slice_utf16(&description(tool), 200)
                    ),
                }));
            }
            break;
        }
        return Ok(ToolOutput::Json(json!({"tools": results})));
    }
    let names: Vec<String> = found.iter().map(|(tool, _)| tool.name.clone()).collect();
    if !names.is_empty() {
        state.mcp.load_tools(&thread.provider_session_id, &names);
    }
    let tools: Vec<Value> = found
        .iter()
        .map(|(tool, _)| json!({"name": tool.name, "description": description(tool)}))
        .collect();
    Ok(ToolOutput::Json(json!({"tools": tools})))
}
