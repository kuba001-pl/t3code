//! Claude session forks (the Agent SDK's `forkSession`, `getSessionMessages` and T3's
//! `resolveCopiedCursor`): a fork is a copy of the source session's transcript under a new
//! session id, every entry given a new uuid and a `forkedFrom` pointing back at its original.
//! The next query resumes the copy.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::orchestration::ids;

/// `lIe`: transcript entry types that are part of the conversation.
const CONVERSATION_TYPES: [&str; 5] = ["user", "assistant", "attachment", "system", "progress"];
/// `Cn`: how much of a transcript's head and tail a title is read from.
const TITLE_WINDOW: usize = 65536;
/// `ZH`: fields a fork resets on every copied entry (all but `isSidechain` leave the entry).
const RESET_FIELDS: [&str; 8] = [
    "teamName",
    "agentName",
    "sessionKind",
    "slug",
    "sourceToolAssistantUUID",
    "summarizedTurnPromptUuids",
    "droppedPromptUuids",
    "turnAttributionKey",
];

/// `CLAUDE_CONFIG_DIR`, else `~/.claude`, of the instance's process environment.
pub fn config_dir(env: &[(String, String)]) -> Option<PathBuf> {
    env.iter()
        .rev()
        .find(|(name, _)| name == "CLAUDE_CONFIG_DIR")
        .map(|(_, value)| PathBuf::from(value))
        .or_else(|| {
            std::env::var("CLAUDE_CONFIG_DIR")
                .ok()
                .map(|dir| dir.trim().to_owned())
                .filter(|dir| !dir.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".claude")))
}

/// `locateClaudeTranscript`: the newest `<session>.jsonl` under any project directory.
pub fn locate(config_dir: &Path, session_id: &str) -> Option<PathBuf> {
    let projects = config_dir.join("projects");
    let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in std::fs::read_dir(&projects).ok()?.flatten() {
        let candidate = entry.path().join(format!("{session_id}.jsonl"));
        let Ok(meta) = std::fs::metadata(&candidate) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
        if newest.as_ref().is_none_or(|(time, _)| mtime > *time) {
            newest = Some((mtime, candidate));
        }
    }
    newest.map(|(_, path)| path)
}

/// `claudeTranscriptState` is `empty`: Claude stored the session, but not one message of it, so
/// it will not resume it.
pub fn transcript_is_empty(config_dir: &Path, session_id: &str) -> bool {
    let Ok(projects) = std::fs::read_dir(config_dir.join("projects")) else {
        return false;
    };
    let mut found = false;
    for project in projects.flatten() {
        let path = project.path().join(format!("{session_id}.jsonl"));
        if !path.exists() {
            continue;
        }
        let Ok(file) = std::fs::File::open(&path) else {
            return false;
        };
        for line in std::io::BufRead::lines(std::io::BufReader::new(file)) {
            let Ok(line) = line else { return false };
            if serde_json::from_str::<Value>(line.trim())
                .is_ok_and(|entry| entry["type"] == "user" || entry["type"] == "assistant")
            {
                return false;
            }
        }
        found = true;
    }
    found
}

pub(super) fn parse_lines(text: &str) -> Vec<Value> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .collect()
}

/// `resolveCopiedCursor`: the entry that is `cursor`, or the copy a fork made of it, following
/// the sessions this one copied from.
pub fn resolve_copied_cursor(
    config_dir: &Path,
    session_id: &str,
    cursor: &str,
    visited: &HashSet<String>,
) -> Option<String> {
    if visited.contains(session_id) {
        return None;
    }
    let mut seen = visited.clone();
    seen.insert(session_id.to_owned());
    let text = std::fs::read_to_string(locate(config_dir, session_id)?).ok()?;
    let entries = parse_lines(&text);
    let mut sources: Vec<String> = Vec::new();
    let mut copied = None;
    for entry in &entries {
        let uuid = entry["uuid"].as_str();
        if uuid == Some(cursor) {
            return Some(cursor.to_owned());
        }
        if let Some(source) = entry["forkedFrom"]["sessionId"].as_str()
            && !sources.iter().any(|known| known == source)
        {
            sources.push(source.to_owned());
        }
        if copied.is_none() && uuid.is_some() && entry["forkedFrom"]["messageUuid"] == cursor {
            copied = uuid.map(str::to_owned);
        }
    }
    if copied.is_some() {
        return copied;
    }
    for source in sources {
        let Some(source_cursor) = resolve_copied_cursor(config_dir, &source, cursor, &seen) else {
            continue;
        };
        let copy = entries.iter().find(|entry| {
            entry["forkedFrom"]["sessionId"] == source.as_str()
                && entry["forkedFrom"]["messageUuid"] == source_cursor.as_str()
        });
        if let Some(uuid) = copy.and_then(|entry| entry["uuid"].as_str()) {
            return Some(uuid.to_owned());
        }
    }
    None
}

/// `Ld`: the entry an attachment was delivered from.
fn source_uuid(entry: &Value) -> Option<&str> {
    entry["attachment"]["source_uuid"].as_str()
}

/// `hO`.
fn index_of(entries: &[&Value], id: &str) -> Option<usize> {
    entries
        .iter()
        .position(|entry| entry["uuid"] == id)
        .or_else(|| {
            entries
                .iter()
                .position(|entry| source_uuid(entry) == Some(id))
        })
}

/// `Hd` without compaction relinking: the conversation chain from its newest leaf to the root.
pub(super) fn conversation_chain<'a>(entries: &[&'a Value]) -> Vec<&'a Value> {
    let mut by_uuid: HashMap<&str, &Value> = HashMap::new();
    let mut order: HashMap<&str, usize> = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        if let Some(uuid) = entry["uuid"].as_str() {
            by_uuid.insert(uuid, entry);
            order.insert(uuid, index);
        }
    }
    let counts = |entry: &Value| {
        entry["isSidechain"] != true
            && entry["teamName"].as_str().is_none_or(str::is_empty)
            && entry["type"] != "progress"
            && !(entry["type"] == "attachment" && entry["attachment"]["type"] == "fork_briefing")
    };
    let parents: HashSet<&str> = by_uuid
        .values()
        .filter(|entry| counts(entry))
        .filter_map(|entry| entry["parentUuid"].as_str())
        .collect();
    let mut leaves: Vec<&Value> = by_uuid
        .values()
        .copied()
        .filter(|entry| counts(entry) && !parents.contains(entry["uuid"].as_str().unwrap_or("")))
        .collect();
    leaves.sort_by_key(|entry| {
        std::cmp::Reverse(order.get(entry["uuid"].as_str().unwrap_or("")).copied())
    });
    let mut seen: HashSet<&str> = HashSet::new();
    let mut head = None;
    for leaf in leaves {
        let mut walked = Vec::new();
        let mut current = Some(leaf);
        while let Some(entry) = current {
            let uuid = entry["uuid"].as_str().unwrap_or("");
            if seen.contains(uuid) || walked.contains(&uuid) {
                break;
            }
            if entry["type"] == "user" || entry["type"] == "assistant" {
                head = Some(entry);
                break;
            }
            walked.push(uuid);
            current = entry["parentUuid"]
                .as_str()
                .and_then(|parent| by_uuid.get(parent).copied());
        }
        if head.is_some() {
            break;
        }
        seen.extend(walked);
    }
    let Some(head) = head else {
        return Vec::new();
    };
    let mut chain = Vec::new();
    let mut visited: HashSet<&str> = HashSet::new();
    let mut current = by_uuid.get(head["uuid"].as_str().unwrap_or("")).copied();
    while let Some(entry) = current {
        let uuid = entry["uuid"].as_str().unwrap_or("");
        if !visited.insert(uuid) {
            break;
        }
        chain.push(entry);
        current = entry["parentUuid"]
            .as_str()
            .and_then(|parent| by_uuid.get(parent).copied());
    }
    chain.reverse();
    chain
}

/// `Qt`: the last `"key":"…"` string in `text`.
fn last_string_field(text: &str, key: &str) -> Option<String> {
    let mut best: Option<(usize, String)> = None;
    for pattern in [format!("\"{key}\":\""), format!("\"{key}\": \"")] {
        let mut from = 0;
        while let Some(found) = text[from..].find(&pattern) {
            let at = from + found;
            let start = at + pattern.len();
            let bytes = text.as_bytes();
            let mut end = start;
            while end < bytes.len() {
                match bytes[end] {
                    b'\\' => end += 2,
                    b'"' => break,
                    _ => end += 1,
                }
            }
            if end >= bytes.len() {
                break;
            }
            if best.as_ref().is_none_or(|(position, _)| at > *position) {
                let raw = &text[start..end];
                let value = if raw.contains('\\') {
                    serde_json::from_str::<String>(&format!("\"{raw}\"")).unwrap_or(raw.to_owned())
                } else {
                    raw.to_owned()
                };
                best = Some((at, value));
            }
            from = end + 1;
        }
    }
    best.map(|(_, value)| value)
}

/// `Yi` for the title: the first line of the first plain user prompt, cut to 200 characters.
fn first_prompt(text: &str) -> Option<String> {
    for line in text.lines() {
        if !line.contains("\"type\":\"user\"") && !line.contains("\"type\": \"user\"") {
            continue;
        }
        if line.contains("\"tool_result\"")
            || line.contains("\"isMeta\":true")
            || line.contains("\"isMeta\": true")
            || line.contains("\"isCompactSummary\":true")
            || line.contains("\"isCompactSummary\": true")
        {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if entry["type"] != "user" {
            continue;
        }
        let content = &entry["message"]["content"];
        let texts: Vec<&str> = match content {
            Value::String(text) => vec![text.as_str()],
            Value::Array(blocks) => {
                if blocks.iter().any(|block| block["type"] == "tool_result") {
                    continue;
                }
                blocks
                    .iter()
                    .filter(|block| block["type"] == "text")
                    .filter_map(|block| block["text"].as_str())
                    .collect()
            }
            _ => continue,
        };
        for text in texts {
            let text = text.replace('\n', " ");
            let text = text.trim();
            if text.is_empty() {
                continue;
            }
            let units: Vec<u16> = text.encode_utf16().collect();
            if units.len() > 200 {
                return Some(format!(
                    "{}…",
                    String::from_utf16_lossy(&units[..200]).trim()
                ));
            }
            return Some(text.to_owned());
        }
    }
    None
}

/// The source transcript's title for the fork's `(fork)` name.
fn source_title(text: &str) -> Option<String> {
    let head = &text[..floor_boundary(text, TITLE_WINDOW.min(text.len()))];
    let tail = &text[ceil_boundary(text, text.len().saturating_sub(TITLE_WINDOW))..];
    last_string_field(tail, "customTitle")
        .or_else(|| last_string_field(head, "customTitle"))
        .filter(|title| !title.is_empty())
        .or_else(|| last_string_field(tail, "aiTitle").filter(|title| !title.is_empty()))
        .or_else(|| last_string_field(head, "aiTitle").filter(|title| !title.is_empty()))
        .or_else(|| first_prompt(head))
}

fn floor_boundary(text: &str, mut index: usize) -> usize {
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn ceil_boundary(text: &str, mut index: usize) -> usize {
    while !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

/// What a fork produced: the new session and the last message it inherited
/// (`forkSession` then `getSessionMessages(...).at(-1).uuid`).
pub struct Forked {
    pub session_id: String,
    pub head_message_id: Option<String>,
}

/// `forkSession(sessionId, {upToMessageId, title})`.
pub fn fork_session(
    config_dir: &Path,
    session_id: &str,
    up_to: Option<&str>,
    title: Option<&str>,
) -> Result<Forked, String> {
    if uuid::Uuid::parse_str(session_id).is_err() {
        return Err(format!("Invalid sessionId: {session_id}"));
    }
    let path =
        locate(config_dir, session_id).ok_or_else(|| format!("Session {session_id} not found"))?;
    let text = std::fs::read_to_string(&path).map_err(|error| error.to_string())?;
    let mut transcript: Vec<Value> = Vec::new();
    let mut history_suppressed = false;
    let mut replacements: Vec<Value> = Vec::new();
    let mut relocated: Option<String> = None;
    let mut atis: Option<Value> = None;
    let mut tools_used: Option<Value> = None;
    for entry in parse_lines(&text) {
        let kind = entry["type"].as_str().unwrap_or_default();
        let own = entry["sessionId"] == session_id;
        if CONVERSATION_TYPES.contains(&kind) && entry["uuid"].is_string() {
            transcript.push(entry);
        } else if kind == "history-suppression" {
            history_suppressed = true;
        } else if kind == "atis-latch" && own && entry["atis"].is_string() {
            atis = Some(entry["atis"].clone());
        } else if kind == "tools-used" && own && entry["tools"].is_array() {
            tools_used = Some(json!(
                entry["tools"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|tool| tool.as_str().is_some_and(|tool| !tool.is_empty()))
                    .collect::<Vec<_>>()
            ));
        } else if kind == "content-replacement" && own && entry["replacements"].is_array() {
            replacements.extend(
                entry["replacements"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|replacement| replacement.is_object())
                    .cloned(),
            );
        } else if kind == "relocated"
            && own
            && let Some(cwd) = entry["relocatedCwd"].as_str().filter(|cwd| !cwd.is_empty())
        {
            relocated = Some(cwd.to_owned());
        }
    }
    let mut kept: Vec<&Value> = transcript
        .iter()
        .filter(|entry| entry["isSidechain"] != true)
        .collect();
    if kept.is_empty() {
        return Err(format!("Session {session_id} has no messages to fork"));
    }
    if let Some(up_to) = up_to {
        let chain = conversation_chain(&kept);
        let mut first: HashMap<&str, usize> = HashMap::new();
        for (index, entry) in kept.iter().enumerate() {
            first
                .entry(entry["uuid"].as_str().unwrap_or(""))
                .or_insert(index);
        }
        let last_in_chain = chain
            .iter()
            .filter_map(|entry| first.get(entry["uuid"].as_str().unwrap_or("")).copied())
            .max();
        let mut ordered: Vec<&Value> = chain.clone();
        ordered.extend(
            kept[last_in_chain.map_or(0, |index| index + 1)..]
                .iter()
                .copied(),
        );
        let boundary = match index_of(&ordered, up_to) {
            Some(index) => first
                .get(ordered[index]["uuid"].as_str().unwrap_or(""))
                .copied(),
            None => index_of(&kept, up_to),
        }
        .ok_or_else(|| format!("Message {up_to} not found in session {session_id}"))?;
        kept.truncate(boundary + 1);
    }
    let new_ids: HashMap<String, String> = kept
        .iter()
        .map(|entry| {
            (
                entry["uuid"].as_str().unwrap_or_default().to_owned(),
                ids::uuid(),
            )
        })
        .collect();
    let messages: Vec<&Value> = kept
        .iter()
        .copied()
        .filter(|entry| entry["type"] != "progress")
        .collect();
    if messages.is_empty() {
        return Err(format!("Session {session_id} has no messages to fork"));
    }
    let by_uuid: HashMap<&str, &Value> = kept
        .iter()
        .map(|entry| (entry["uuid"].as_str().unwrap_or_default(), *entry))
        .collect();
    let forked_id = ids::uuid();
    let now = crate::time::now_iso();
    let mut out: Vec<Value> = Vec::new();
    if history_suppressed {
        out.push(
            json!({"type": "history-suppression", "sessionId": forked_id,
            "cause": "fork_inherit", "ts": crate::time::now_iso()}),
        );
    }
    let mut head_message_id = None;
    for (index, entry) in messages.iter().enumerate() {
        let uuid = entry["uuid"].as_str().unwrap_or_default();
        let new_uuid = new_ids[uuid].clone();
        // The new parent skips progress entries, which the fork leaves out.
        let mut parent: Option<String> = None;
        let mut next = entry["parentUuid"].as_str();
        let mut walked: HashSet<&str> = HashSet::new();
        while let Some(id) = next {
            let Some(found) = by_uuid.get(id) else {
                break;
            };
            if found["type"] != "progress" {
                parent = new_ids.get(id).cloned();
                break;
            }
            if !walked.insert(id) {
                parent = new_ids.get(id).cloned();
                break;
            }
            next = found["parentUuid"].as_str();
        }
        let timestamp = if index == messages.len() - 1 {
            json!(now)
        } else {
            entry["timestamp"].clone()
        };
        let Value::Object(source) = entry else {
            continue;
        };
        let mut copy: Map<String, Value> = source.clone();
        if entry["type"] == "system" && entry["subtype"] == "model_refusal_fallback" {
            copy.insert("neutralizedByFork".into(), json!(true));
        }
        if entry["type"] == "attachment"
            && entry["attachment"]["type"] == "deferred_tools_record"
            && let Some(names) = entry["attachment"]["nameOnlyAnnouncements"].as_array()
        {
            let mut attachment = entry["attachment"].clone();
            attachment["nameOnlyAnnouncements"] = json!(
                names
                    .iter()
                    .filter_map(|name| name.as_str().and_then(|name| new_ids.get(name)))
                    .collect::<Vec<_>>()
            );
            copy.insert("attachment".into(), attachment);
        }
        if let Some(delivered) = source_uuid(entry).and_then(|id| new_ids.get(id)) {
            let mut attachment = copy.get("attachment").cloned().unwrap_or_else(|| json!({}));
            attachment["source_uuid"] = json!(delivered);
            copy.insert("attachment".into(), attachment);
        }
        copy.insert("uuid".into(), json!(new_uuid));
        copy.insert("parentUuid".into(), parent.map_or(Value::Null, Value::from));
        match entry.get("logicalParentUuid") {
            None => {}
            Some(Value::Null) => {
                copy.insert("logicalParentUuid".into(), Value::Null);
            }
            Some(logical) => {
                let mapped = logical
                    .as_str()
                    .and_then(|id| new_ids.get(id))
                    .map_or(Value::Null, |id| json!(id));
                copy.insert("logicalParentUuid".into(), mapped);
            }
        }
        copy.insert("sessionId".into(), json!(forked_id));
        copy.insert("timestamp".into(), timestamp);
        copy.insert("isSidechain".into(), json!(false));
        for field in RESET_FIELDS {
            copy.shift_remove(field);
        }
        copy.insert(
            "forkedFrom".into(),
            json!({"sessionId": session_id, "messageUuid": uuid}),
        );
        if entry["type"] == "user" || entry["type"] == "assistant" {
            head_message_id = Some(new_uuid);
        }
        out.push(Value::Object(copy));
    }
    if !replacements.is_empty() {
        out.push(
            json!({"type": "content-replacement", "sessionId": forked_id,
            "replacements": replacements, "uuid": ids::uuid(), "timestamp": now}),
        );
    }
    if let Some(atis) = atis {
        out.push(json!({"type": "atis-latch", "sessionId": forked_id, "atis": atis}));
    }
    if let Some(tools) = tools_used {
        out.push(json!({"type": "tools-used", "sessionId": forked_id, "tools": tools}));
    }
    if let Some(cwd) = relocated {
        out.push(json!({"type": "relocated", "sessionId": forked_id, "relocatedCwd": cwd}));
    }
    let title = title.map_or_else(
        || {
            let source = source_title(&text).unwrap_or_else(|| "Forked session".to_owned());
            format!("{source} (fork)")
        },
        str::to_owned,
    );
    out.push(
        json!({"type": "custom-title", "sessionId": forked_id, "customTitle": title,
        "uuid": ids::uuid(), "timestamp": now}),
    );
    let mut body = String::new();
    for entry in &out {
        body.push_str(&entry.to_string());
        body.push('\n');
    }
    let target = path
        .parent()
        .map(|dir| dir.join(format!("{forked_id}.jsonl")))
        .ok_or("Claude session has no project directory")?;
    write_private(&target, &body).map_err(|error| error.to_string())?;
    Ok(Forked {
        session_id: forked_id,
        head_message_id,
    })
}

/// Writes with mode 0600, as the SDK does.
fn write_private(path: &Path, body: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)?.write_all(body.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = "11111111-1111-4111-8111-111111111111";

    fn entry(kind: &str, uuid: &str, parent: Option<&str>, text: &str) -> Value {
        json!({"parentUuid": parent, "isSidechain": false, "sessionId": SOURCE, "type": kind,
            "message": {"role": kind, "content": text}, "uuid": uuid,
            "timestamp": "2026-01-01T00:00:00.000Z", "slug": "kept-out"})
    }

    /// A fork bounded at the first answer copies that conversation, renumbered and pointing back
    /// at its originals, and the next fork of the copy still finds the original cursor.
    #[test]
    fn fork_copies_the_bounded_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("projects").join("-repo");
        std::fs::create_dir_all(&project).unwrap();
        let lines = [
            entry("user", "u1", None, "first prompt\nsecond line"),
            json!({"type": "progress", "uuid": "p1", "parentUuid": "u1", "sessionId": SOURCE}),
            entry("assistant", "a1", Some("p1"), "first answer"),
            entry("user", "u2", Some("a1"), "later prompt"),
            entry("assistant", "a2", Some("u2"), "later answer"),
        ];
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(project.join(format!("{SOURCE}.jsonl")), text).unwrap();

        let forked = fork_session(dir.path(), SOURCE, Some("a1"), None).unwrap();
        let path = project.join(format!("{}.jsonl", forked.session_id));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let copied = parse_lines(&std::fs::read_to_string(&path).unwrap());
        assert_eq!(copied.len(), 3);
        let (user, assistant, title) = (&copied[0], &copied[1], &copied[2]);
        assert_eq!(
            user["forkedFrom"],
            json!({"sessionId": SOURCE, "messageUuid": "u1"})
        );
        assert_eq!(assistant["forkedFrom"]["messageUuid"], "a1");
        assert_ne!(user["uuid"], "u1");
        assert_eq!(user["parentUuid"], Value::Null);
        // The progress entry is left out, so the answer hangs off the copied prompt.
        assert_eq!(assistant["parentUuid"], user["uuid"]);
        assert_eq!(assistant["sessionId"], json!(forked.session_id));
        assert!(assistant.get("slug").is_none());
        assert_ne!(assistant["timestamp"], "2026-01-01T00:00:00.000Z");
        assert_eq!(user["timestamp"], "2026-01-01T00:00:00.000Z");
        assert_eq!(
            forked.head_message_id.as_deref(),
            assistant["uuid"].as_str()
        );
        assert_eq!(title["type"], "custom-title");
        assert_eq!(title["customTitle"], "first prompt second line (fork)");

        let copy_of_a1 =
            resolve_copied_cursor(dir.path(), &forked.session_id, "a1", &HashSet::new());
        assert_eq!(copy_of_a1.as_deref(), assistant["uuid"].as_str());
        assert!(fork_session(dir.path(), SOURCE, Some("missing"), None).is_err());
    }
}
