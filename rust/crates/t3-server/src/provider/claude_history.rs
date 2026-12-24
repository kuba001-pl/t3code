//! Where a resumed Claude session picks up (`claudeResumeSessionAt`), read from its transcript the
//! way the Agent SDK's `getSessionMessages` does.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::Value;

use super::claude_fork::{conversation_chain, locate, parse_lines};

/// Claude Code's own resume prompt. An empty one leaves the request ending on the cut reply, which
/// models without prefill reject; Claude Code then turns tool search off for the session.
pub(super) const RESUME_PROMPT: &str = "Continue from where you left off.";

const STOPPED: &str = "[Request interrupted by user]";
const STOPPED_TOOL: &str = "[Request interrupted by user for tool use]";
const REFUSED_TOOL: &str = "The user doesn't want to proceed with this tool use.";

/// How Claude has to be launched to continue a turn the user stopped.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct ResumePoint {
    /// `--resume-session-at`: the last message before the stop's own rows.
    pub at: Option<String>,
    /// The history ends on the placeholder of a failed request: the CLI would run it again by
    /// itself, then the resume prompt as a second turn.
    pub ends_on_failed_request: bool,
}

struct Message<'a> {
    kind: &'a str,
    uuid: &'a str,
    content: &'a Value,
    model: Option<&'a str>,
    /// A steer taken mid-turn, stored only as an attachment.
    queued: bool,
}

/// `pinned`: the message a rewound conversation resumes at.
pub(super) fn resume_point(
    config_dir: Option<&Path>,
    session_id: &str,
    pinned: Option<&str>,
) -> ResumePoint {
    let text = config_dir
        .and_then(|dir| locate(dir, session_id))
        .and_then(|path| std::fs::read_to_string(path).ok())
        .unwrap_or_default();
    point_in(&parse_lines(&text), pinned)
}

fn point_in(entries: &[Value], pinned: Option<&str>) -> ResumePoint {
    let mut messages = session_messages(entries);
    if let Some(pinned) = pinned {
        let kept = messages
            .iter()
            .position(|message| message.uuid == pinned)
            .map_or(0, |at| at + 1);
        messages.truncate(kept);
    }
    let ends_on_failed_request = messages
        .last()
        .is_some_and(|message| message.kind == "assistant" && message.model == Some("<synthetic>"));
    let mut end = before_trailing_aborts(&messages);
    let at = if end == messages.len() {
        None
    } else {
        // The CLI cannot resume at a steer.
        while end > 0 && messages[end - 1].queued {
            end -= 1;
        }
        end.checked_sub(1).map(|last| messages[last].uuid)
    };
    ResumePoint {
        at: at.or(pinned).map(str::to_owned),
        ends_on_failed_request,
    }
}

/// `claudeMessagesBeforeTrailingAborts`.
fn before_trailing_aborts(messages: &[Message]) -> usize {
    let mut end = messages.len();
    let mut tool_stopped = false;
    while let Some(message) = end.checked_sub(1).map(|last| &messages[last]) {
        if message.kind != "user" {
            break;
        }
        let texts: Vec<Option<&str>> = match message.content {
            Value::String(text) => vec![Some(text)],
            Value::Array(blocks) => blocks
                .iter()
                .map(|block| block["text"].as_str().filter(|_| block["type"] == "text"))
                .collect(),
            _ => break,
        };
        if texts.is_empty() {
            break;
        }
        if texts
            .iter()
            .all(|text| matches!(text, Some(STOPPED | STOPPED_TOOL)))
        {
            tool_stopped |= texts.contains(&Some(STOPPED_TOOL));
            end -= 1;
            continue;
        }
        let refused = message.content.as_array().is_some_and(|blocks| {
            blocks.iter().all(|block| {
                block["type"] == "tool_result"
                    && block["is_error"] == true
                    && block["content"]
                        .as_str()
                        .is_some_and(|text| text.starts_with(REFUSED_TOOL))
            })
        });
        if !(tool_stopped && refused) {
            break;
        }
        end -= 1;
    }
    end
}

fn named<'a>(entry: &'a Value, key: &str) -> Option<&'a str> {
    entry[key].as_str().filter(|value| !value.is_empty())
}

fn block_ids<'a>(entry: &'a Value, kind: &'static str, key: &'static str) -> Vec<&'a str> {
    entry["message"]["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block["type"] == kind)
        .filter_map(|block| block[key].as_str())
        .collect()
}

fn is_tool_result(entry: &Value) -> bool {
    entry["type"] == "user"
        && named(entry, "parentUuid").is_some()
        && !block_ids(entry, "tool_result", "tool_use_id").is_empty()
}

/// `getSessionMessages`: the conversation's own messages, oldest first.
fn session_messages(entries: &[Value]) -> Vec<Message<'_>> {
    let entries: Vec<&Value> = entries
        .iter()
        .filter(|entry| {
            entry["uuid"].is_string()
                && matches!(
                    entry["type"].as_str(),
                    Some("user" | "assistant" | "progress" | "system" | "attachment")
                )
        })
        .collect();
    let chain = conversation_chain(&entries);
    let trailing = trailing_steers(&entries, &chain);
    let chain = with_parallel_calls(&entries, chain);
    // A steer counts once the reply that read it follows, or at the very end.
    let mut read = vec![false; chain.len()];
    let mut next = "";
    for (index, entry) in chain.iter().enumerate().rev() {
        read[index] = next == "reply";
        if entry["type"] == "assistant" || is_tool_result(entry) || is_stop(entry) {
            next = "reply";
        } else if entry["type"] == "user"
            && entry["isMeta"] != true
            && entry["isCompactSummary"] != true
        {
            next = "prompt";
        }
    }
    chain
        .into_iter()
        .zip(read)
        .chain(trailing.into_iter().map(|entry| (entry, true)))
        .filter_map(|(entry, read)| message(entry, read))
        .collect()
}

/// Whether the entry is one of the rows Claude writes for a call or request that was cut off.
fn is_stop(entry: &Value) -> bool {
    if entry["type"] != "user" {
        return false;
    }
    let cut = |text: &str| {
        [
            "[Request interrupted",
            "[Agent call interrupted",
            "[Tool call did not complete",
            "[Tool call interrupted",
            "[Tool call result not in this copy",
        ]
        .iter()
        .any(|start| text.starts_with(start))
    };
    match &entry["message"]["content"] {
        Value::String(text) => cut(text),
        Value::Array(blocks) => {
            !blocks.is_empty()
                && blocks
                    .iter()
                    .all(|block| block["type"] == "text" && block["text"].as_str().is_some_and(cut))
        }
        _ => false,
    }
}

fn message(entry: &Value, read: bool) -> Option<Message<'_>> {
    if entry["isSidechain"] == true || named(entry, "teamName").is_some() {
        return None;
    }
    let attachment = &entry["attachment"];
    let queued = entry["type"] == "attachment";
    if queued {
        let prompt = &attachment["prompt"];
        if !read
            || attachment["type"] != "queued_command"
            || attachment["isMeta"] == true
            || !(prompt.is_string() || prompt.is_array())
        {
            return None;
        }
        return Some(Message {
            kind: "user",
            uuid: named(attachment, "source_uuid").or_else(|| entry["uuid"].as_str())?,
            content: prompt,
            model: None,
            queued,
        });
    }
    let kind = entry["type"]
        .as_str()
        .filter(|kind| matches!(*kind, "user" | "assistant"))?;
    if entry["isMeta"] == true {
        return None;
    }
    Some(Message {
        kind,
        uuid: entry["uuid"].as_str()?,
        content: &entry["message"]["content"],
        model: entry["message"]["model"].as_str(),
        queued,
    })
}

/// Steers after the last message, which no reply has read yet.
fn trailing_steers<'a>(entries: &[&'a Value], chain: &[&'a Value]) -> Vec<&'a Value> {
    let Some(leaf) = chain.last() else {
        return Vec::new();
    };
    let known: HashSet<&str> = chain
        .iter()
        .filter_map(|entry| entry["uuid"].as_str())
        .collect();
    let mut found = Vec::new();
    let mut next = vec![*leaf];
    let mut seen = HashSet::new();
    while let Some(parent) = next.pop() {
        if parent["type"] == "attachment"
            && parent["attachment"]["type"] == "queued_command"
            && !std::ptr::eq(parent, *leaf)
        {
            found.push(parent);
        }
        let children = entries.iter().rev().filter(|entry| {
            entry["parentUuid"] == parent["uuid"]
                && !matches!(entry["type"].as_str(), Some("user" | "assistant"))
                && entry["uuid"]
                    .as_str()
                    .is_some_and(|uuid| !known.contains(uuid) && seen.insert(uuid))
        });
        next.extend(children.copied().collect::<Vec<_>>());
    }
    found
}

/// Claude writes the calls of one reply as siblings, so a walk up from the newest message misses
/// all but one of them; they and their results go right after the reply's last known row.
fn with_parallel_calls<'a>(entries: &[&'a Value], chain: Vec<&'a Value>) -> Vec<&'a Value> {
    let uuid = |entry: &'a Value| entry["uuid"].as_str().unwrap_or_default();
    let mut known: HashSet<&str> = chain.iter().map(|entry| uuid(entry)).collect();
    let replies = |rows: &[&'a Value]| {
        let mut by_reply: HashMap<&'a str, Vec<&'a Value>> = HashMap::new();
        for entry in rows.iter().filter(|entry| entry["type"] == "assistant") {
            if let Some(id) = entry["message"]["id"].as_str() {
                by_reply.entry(id).or_default().push(entry);
            }
        }
        by_reply
    };
    let (all, shown) = (replies(entries), replies(&chain));
    let mut answered: HashSet<&str> = chain
        .iter()
        .flat_map(|entry| block_ids(entry, "tool_result", "tool_use_id"))
        .collect();
    let mut placed: HashMap<&str, Vec<&Value>> = HashMap::new();
    for entry in &chain {
        let Some(id) = entry["message"]["id"]
            .as_str()
            .filter(|_| entry["type"] == "assistant")
        else {
            continue;
        };
        let (Some(rows), Some(last)) = (all.get(id), shown.get(id).and_then(|rows| rows.last()))
        else {
            continue;
        };
        if placed.contains_key(uuid(last)) {
            continue;
        }
        let row_ids: HashSet<&str> = rows.iter().map(|row| uuid(row)).collect();
        let calls: HashSet<&str> = rows
            .iter()
            .flat_map(|row| block_ids(row, "tool_use", "id"))
            .collect();
        let missing = |entry: &&&'a Value| !known.contains(uuid(entry));
        let mut calls_missed: Vec<&Value> = rows.iter().filter(missing).copied().collect();
        let mut results: Vec<&Value> = Vec::new();
        let candidates: Vec<&Value> = entries
            .iter()
            .filter(missing)
            .filter(|entry| is_tool_result(entry))
            .copied()
            .collect();
        for result in &candidates {
            if named(result, "parentUuid").is_some_and(|parent| row_ids.contains(parent)) {
                answered.extend(block_ids(result, "tool_result", "tool_use_id"));
                results.push(result);
            }
        }
        for result in &candidates {
            let ids = block_ids(result, "tool_result", "tool_use_id");
            if !results.iter().any(|known| std::ptr::eq(*known, *result))
                && ids
                    .iter()
                    .any(|id| calls.contains(id) && !answered.contains(id))
            {
                answered.extend(ids);
                results.push(result);
            }
        }
        let by_time = |a: &&Value, b: &&Value| -> Ordering {
            let at = |entry: &Value| entry["timestamp"].as_str().unwrap_or_default().to_owned();
            at(a).cmp(&at(b))
        };
        calls_missed.sort_by(by_time);
        results.sort_by(by_time);
        calls_missed.extend(results);
        known.extend(calls_missed.iter().map(|entry| uuid(entry)));
        placed.insert(uuid(last), calls_missed);
    }
    let mut whole = Vec::with_capacity(chain.len());
    for entry in chain {
        whole.push(entry);
        whole.extend(placed.remove(uuid(entry)).unwrap_or_default());
    }
    whole
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn transcript(rows: &[(&str, &str, Value)]) -> Vec<Value> {
        let mut parent = Value::Null;
        rows.iter()
            .map(|(uuid, kind, content)| {
                let mut entry = json!({"uuid": uuid, "parentUuid": parent, "type": kind,
                    "message": {"content": content}});
                if *kind == "attachment" {
                    entry["attachment"] = json!({"type": "queued_command", "prompt": content});
                }
                parent = json!(uuid);
                entry
            })
            .collect()
    }

    /// Node's own cases (`ClaudeAdapterV2 native resume history`).
    #[test]
    fn a_resume_starts_before_the_rows_the_stop_wrote() {
        let call = json!([{"type": "tool_use", "id": "pending", "name": "Bash", "input": {}}]);
        let done = json!([{"type": "tool_result", "tool_use_id": "done", "content": "Saved", "is_error": false}]);
        let refused = json!([{"type": "tool_result", "tool_use_id": "pending", "is_error": true,
            "content": "The user doesn't want to proceed with this tool use. STOP"}]);
        let stop = json!([{"type": "text", "text": STOPPED}]);
        let at = |rows: &[(&str, &str, Value)]| point_in(&transcript(rows), None).at;
        let prompt = ("prompt", "user", json!("Run the task"));
        assert_eq!(
            at(&[
                prompt.clone(),
                ("reply", "assistant", json!("Partial response")),
                ("stop", "user", stop.clone()),
            ])
            .as_deref(),
            Some("reply")
        );
        assert_eq!(
            at(&[
                prompt.clone(),
                ("completed", "user", done.clone()),
                ("call", "assistant", call.clone()),
                ("refused", "user", refused.clone()),
                ("stop", "user", json!(STOPPED_TOOL)),
            ])
            .as_deref(),
            Some("call")
        );
        // The user refused the call; nothing was stopped.
        assert_eq!(
            at(&[
                prompt.clone(),
                ("call", "assistant", call.clone()),
                ("refused", "user", refused),
            ]),
            None
        );
        // The CLI cannot resume at a steer, which it stored only as an attachment.
        assert_eq!(
            at(&[
                prompt,
                ("call", "assistant", call),
                ("completed", "user", done),
                ("steer", "attachment", json!("Also tell me what 2+2 is.")),
                ("stop", "user", stop),
            ])
            .as_deref(),
            Some("completed")
        );
    }
}
