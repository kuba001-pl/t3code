//! Where a resumed Claude session picks up (`claudeResumeSessionAt`), read from its transcript the
//! way the Agent SDK's `getSessionMessages` does.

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

/// How the rows begin that Claude writes for a request or call that was cut off.
const CUT_OFF: [&str; 10] = [
    "[Request interrupted by user]",
    "[Request interrupted: the session ended before this agent finished. Nobody asked it to stop.]",
    "[Agent call interrupted: the process running this conversation stopped before this agent finished, so it returned no result. Nobody asked it to stop.]",
    "[Request interrupted by user for tool use]",
    "[Tool call did not complete: the turn was ended to deliver the message that follows. Nothing refused it; re-run it if still needed.]",
    "[Tool call interrupted: the session ended before this call's result was recorded, so its outcome is unknown. Check whether it took effect before relying on it or running it again.]",
    "[Tool call result not in this copy: this session was copied from another session before that session recorded this call's result. The call may have finished there, may still be running there, or may never have run. Check whether it took effect before relying on it or running it again.]",
    "The user doesn't want to take this action right now. STOP what you are doing and wait for the user to tell you how to proceed.",
    "[Tool call skipped: the turn was stopped before this call ran, by the check whose denial is on another call in this batch. Nothing refused this call and it had no effects; re-run it if still needed.]",
    "[Tool call skipped: the turn ended to deliver the message that follows before this call ran. Nothing refused it; re-run it if still needed.]",
];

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
    let mut known: HashSet<&str> = chain
        .iter()
        .chain(&trailing)
        .map(|entry| uuid(entry))
        .collect();
    chain
        .into_iter()
        .zip(read)
        .chain(trailing.into_iter().map(|entry| (entry, true)))
        .filter_map(|(entry, read)| {
            let message = message(entry, read)?;
            // A steer that is also there as a message of its own counts once.
            (message.uuid == uuid(entry) || known.insert(message.uuid)).then_some(message)
        })
        .collect()
}

/// Whether the entry is one of the rows Claude writes for a call or request that was cut off.
fn is_stop(entry: &Value) -> bool {
    if entry["type"] != "user" {
        return false;
    }
    let cut = |text: &str| CUT_OFF.iter().any(|start| text.starts_with(start));
    match &entry["message"]["content"] {
        Value::String(text) => cut(text),
        Value::Array(blocks) => {
            !blocks.is_empty()
                && blocks.iter().all(|block| {
                    let text = match block["type"].as_str() {
                        Some("text") => &block["text"],
                        Some("tool_result") if block["is_error"] == true => &block["content"],
                        _ => return false,
                    };
                    text.as_str().is_some_and(cut)
                })
        }
        _ => false,
    }
}

/// Hidden rows that somebody else wrote to the agent are messages all the same.
fn is_shown_meta(entry: &Value) -> bool {
    matches!(
        entry["origin"]["kind"].as_str(),
        Some("channel" | "observer" | "observer-activity" | "slack-ping" | "voice-call" | "peer")
    )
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
            || (attachment["isMeta"] == true && !is_shown_meta(attachment))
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
    if entry["isMeta"] == true && !is_shown_meta(entry) {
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
    let known: HashSet<&str> = chain.iter().map(|entry| uuid(entry)).collect();
    let by_uuid: HashMap<&str, &Value> =
        entries.iter().map(|entry| (uuid(entry), *entry)).collect();
    let parent = |entry: &Value| named(entry, "parentUuid").and_then(|id| by_uuid.get(id).copied());
    let is_message = |entry: &Value| matches!(entry["type"].as_str(), Some("user" | "assistant"));
    // What leads to a message outside the conversation belongs to that branch.
    let mut aside = HashSet::new();
    for entry in by_uuid.values().filter(|entry| {
        is_message(entry)
            && entry["isSidechain"] != true
            && named(entry, "teamName").is_none()
            && !known.contains(uuid(entry))
    }) {
        let mut above = parent(entry);
        while let Some(entry) =
            above.filter(|entry| !known.contains(uuid(entry)) && aside.insert(uuid(entry)))
        {
            above = parent(entry);
        }
    }
    let mut found = Vec::new();
    let mut next = vec![*leaf];
    let mut seen = HashSet::new();
    while let Some(entry) = next.pop() {
        if !std::ptr::eq(entry, *leaf) {
            if known.contains(uuid(entry)) || !seen.insert(uuid(entry)) {
                continue;
            }
            if entry["type"] == "attachment"
                && entry["attachment"]["type"] == "queued_command"
                && !aside.contains(uuid(entry))
            {
                found.push(entry);
            }
        }
        let mut children: Vec<&Value> = entries
            .iter()
            .filter(|child| child["parentUuid"] == entry["uuid"] && !is_message(child))
            .copied()
            .collect();
        children.sort_by_key(|child| child["timestamp"].as_str().unwrap_or_default());
        next.extend(children.into_iter().rev());
    }
    found
}

/// The results in a transcript by the row of a call they answer.
struct Results<'a> {
    of_row: HashMap<&'a str, Vec<&'a Value>>,
    /// The row with each call; `None` when two replies use one id.
    owners: HashMap<&'a str, Option<&'a Value>>,
}

impl<'a> Results<'a> {
    fn read(entries: &[&'a Value]) -> Self {
        let mut owners: HashMap<&str, Option<&Value>> = HashMap::new();
        for entry in entries.iter().filter(|entry| reply_id(entry).is_some()) {
            for call in block_ids(entry, "tool_use", "id") {
                let owner = owners.entry(call).or_insert(Some(entry));
                *owner = owner
                    .filter(|known| reply_id(known) == reply_id(entry))
                    .map(|_| *entry);
            }
        }
        let by_uuid: HashMap<&str, &Value> =
            entries.iter().map(|entry| (uuid(entry), *entry)).collect();
        let mut of_row: HashMap<&str, Vec<&Value>> = HashMap::new();
        let results = entries
            .iter()
            .filter(|entry| reply_id(entry).is_none() && is_tool_result(entry));
        for result in results {
            let is_near = |row: &&Value| {
                (row["isSidechain"] == true) == (result["isSidechain"] == true)
                    && row["agentId"] == result["agentId"]
            };
            let named_row = result["sourceToolAssistantUUID"]
                .as_str()
                .and_then(|row| by_uuid.get(row).copied())
                .filter(is_near);
            let rows = result["parentUuid"]
                .as_str()
                .into_iter()
                .chain(named_row.map(uuid))
                .chain(
                    block_ids(result, "tool_result", "tool_use_id")
                        .into_iter()
                        .filter_map(|call| owners.get(call).copied().flatten())
                        .filter(is_near)
                        .map(uuid),
                );
            for row in rows {
                let known = of_row.entry(row).or_default();
                if !known.iter().any(|known| std::ptr::eq(*known, *result)) {
                    known.push(result);
                }
            }
        }
        Self { of_row, owners }
    }
}

fn uuid(entry: &Value) -> &str {
    entry["uuid"].as_str().unwrap_or_default()
}

fn reply_id(entry: &Value) -> Option<&str> {
    entry["message"]["id"]
        .as_str()
        .filter(|_| entry["type"] == "assistant")
}

/// Claude writes the calls of one reply as siblings, so a walk up from the newest message misses
/// all but one of them; they and their results go right after the reply's last known row.
fn with_parallel_calls<'a>(entries: &[&'a Value], chain: Vec<&'a Value>) -> Vec<&'a Value> {
    let mut known: HashSet<&str> = chain.iter().map(|entry| uuid(entry)).collect();
    let answered: HashSet<&str> = chain
        .iter()
        .flat_map(|entry| block_ids(entry, "tool_result", "tool_use_id"))
        .collect();
    let mut replies: HashMap<&str, Vec<&Value>> = HashMap::new();
    for entry in entries {
        if let Some(id) = reply_id(entry) {
            replies.entry(id).or_default().push(entry);
        }
    }
    let last_rows: HashMap<&str, &str> = chain
        .iter()
        .filter_map(|entry| Some((reply_id(entry)?, uuid(entry))))
        .collect();
    let results = Results::read(entries);
    let position: HashMap<&str, usize> = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| (uuid(entry), index))
        .collect();
    let mut placed: HashMap<&str, Vec<&Value>> = HashMap::new();
    let mut done = HashSet::new();
    for id in chain.iter().filter_map(|entry| reply_id(entry)) {
        if !done.insert(id) {
            continue;
        }
        let rows = &replies[id];
        let row_ids: HashSet<&str> = rows.iter().map(|row| uuid(row)).collect();
        let mut calls: Vec<&Value> = rows
            .iter()
            .filter(|row| !known.contains(uuid(row)))
            .copied()
            .collect();
        let mut seen = HashSet::new();
        let (mut found, mut distant): (Vec<&Value>, Vec<&Value>) = rows
            .iter()
            .filter_map(|row| results.of_row.get(uuid(row)))
            .flatten()
            .filter(|result| !known.contains(uuid(result)) && seen.insert(uuid(result)))
            .partition(|result| row_ids.contains(result["parentUuid"].as_str().unwrap_or("")));
        distant.sort_by_key(|result| position.get(uuid(result)));
        let mut now: HashSet<&str> = found
            .iter()
            .flat_map(|result| block_ids(result, "tool_result", "tool_use_id"))
            .collect();
        for result in distant {
            let ids = block_ids(result, "tool_result", "tool_use_id");
            let is_open = |call: &&str| {
                let owner = results.owners.get(call).copied().flatten();
                !answered.contains(call)
                    && !now.contains(call)
                    && owner.is_some_and(|row| row_ids.contains(uuid(row)))
            };
            if ids.iter().any(is_open) {
                now.extend(ids);
                found.push(result);
            }
        }
        let time = |entry: &&'a Value| entry["timestamp"].as_str().unwrap_or_default();
        calls.sort_by_key(time);
        found.sort_by_key(time);
        calls.extend(found);
        known.extend(calls.iter().map(|entry| uuid(entry)));
        placed.insert(last_rows[id], calls);
    }
    let mut whole = Vec::with_capacity(known.len());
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

    /// p20-temp
    #[test]
    #[ignore]
    fn p20_temp_like_the_sdk() {
        let dir = Path::new("/tmp/claude-1000/p20-hist");
        let sdk: serde_json::Map<String, Value> =
            serde_json::from_str(&std::fs::read_to_string(dir.join("sdk.json")).unwrap()).unwrap();
        let mut bad = 0;
        for (id, want) in &sdk {
            let text = std::fs::read_to_string(dir.join("projects/-w").join(format!("{id}.jsonl")))
                .unwrap();
            let entries = parse_lines(&text);
            let got: Vec<Value> = session_messages(&entries)
                .iter()
                .map(|m| json!(format!("{}:{}", m.kind, m.uuid)))
                .collect();
            if want.as_array() != Some(&got) {
                bad += 1;
                if bad <= 12 {
                    println!("{id}\n  sdk  {want}\n  rust {}", json!(got));
                }
            }
        }
        println!("{bad} of {} differ", sdk.len());
        assert_eq!(bad, 0);
    }
}
