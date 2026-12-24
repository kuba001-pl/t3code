//! Antigravity's own session records: which children a subagent tool call launched. An answer needs
//! proof, so a record that cannot be read or told apart from another counts as none.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::Value;

use super::launches::{self, Launch};
use super::{Batch, Request};

// Field numbers from the runtime's trajectory protos (exa.cortex_pb).
const STEP_METADATA: u64 = 5;
const METADATA_TOOL_CALL: u64 = 4;
const STEP_PLANNER_RESPONSE: u64 = 20;
const PLANNER_TOOL_CALLS: u64 = 7;
const STEP_INVOKE_SUBAGENT: u64 = 143;
const INVOKE_SPECS: u64 = 9;
const INVOKE_RESULTS: u64 = 10;
const INVOKE_STEP_TYPE: i64 = 127;

const MAX_STEP_BYTES: u64 = 1024 * 1024;
const MAX_INVOKE_ROWS: i64 = 200;
const MAX_SCAN_BYTES: i64 = 8 * 1024 * 1024;
const MAX_CHILDREN: usize = 16;
const MAX_MESSAGE_FILES: usize = 8_192;
const MAX_DETACHED_CHILDREN: usize = 1_024;

pub(crate) struct Child {
    pub conversation_id: String,
    pub log_uri: Option<String>,
}

pub(crate) struct Record {
    tool_call_id: Option<String>,
    pub launches: Vec<Launch>,
    pub children: Vec<Child>,
}

pub(crate) fn is_native_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// `antigravityManagedPath`: the literal path below the profile, if no part of it is a link. A link
/// could point at another child's transcript.
pub(crate) fn managed_path(profile: &Path, segments: &[&str], file: bool) -> Option<PathBuf> {
    let mut current = profile.to_owned();
    for (index, segment) in segments.iter().enumerate() {
        current.push(segment);
        let entry = std::fs::symlink_metadata(&current).ok()?;
        let expected = if file && index == segments.len() - 1 {
            entry.is_file()
        } else {
            entry.is_dir()
        };
        if !expected {
            return None;
        }
    }
    (std::fs::canonicalize(&current).ok()? == current).then_some(current)
}

pub(super) fn find(profile: &Path, request: &Request) -> rusqlite::Result<Option<Record>> {
    if let Some(record) = detached(profile, request) {
        return Ok(Some(record));
    }
    let database = format!("{}.db", request.root_session_id);
    let Some(path) = managed_path(
        profile,
        &["antigravity-acp", "conversations", &database],
        true,
    ) else {
        return Ok(None);
    };
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    in_session(&connection, request)
}

/// `resolveAntigravityInvokeRecord`: [`find`], or the child the call itself named.
pub(crate) fn resolve(
    profile: &Path,
    request: &Request,
    child: Option<&str>,
) -> rusqlite::Result<Option<Record>> {
    let Some(child) = child.filter(|id| is_native_id(id)) else {
        return find(profile, request);
    };
    Ok(Some(detached(profile, request).unwrap_or_else(|| Record {
        tool_call_id: Some(request.native_task_id.clone()),
        launches: vec![Launch {
            role: request.launch.title.clone().unwrap_or_default(),
            prompt: request.launch.prompt.clone(),
        }],
        children: vec![Child {
            conversation_id: child.to_owned(),
            log_uri: None,
        }],
    })))
}

/// The children agy 1.5 recorded beside the session; `None` when they cannot be listed.
pub(crate) fn detached_ids(profile: &Path, root: &str) -> Option<Vec<String>> {
    let directory = managed_path(
        profile,
        &[
            "antigravity-acp",
            "brain",
            root,
            ".system_generated",
            "subagents",
        ],
        false,
    )?;
    let mut ids: Vec<String> = std::fs::read_dir(&directory)
        .ok()?
        .filter_map(|entry| {
            let name = entry.ok()?.file_name().into_string().ok()?;
            let id = name.strip_suffix(".json")?;
            is_native_id(id).then(|| id.to_owned())
        })
        .collect();
    ids.sort();
    (ids.len() <= MAX_DETACHED_CHILDREN).then_some(ids)
}

/// `readDetachedSubagent`: a detached child's own record.
pub(crate) fn descriptor(profile: &Path, root: &str, child: &str) -> Option<Value> {
    let name = format!("{child}.json");
    let path = managed_path(
        profile,
        &[
            "antigravity-acp",
            "brain",
            root,
            ".system_generated",
            "subagents",
            &name,
        ],
        true,
    )?;
    json_file(&path).filter(|record| {
        record
            .get("conversationId")
            .is_none_or(|own| *own == *child)
    })
}

/// A protobuf message's length-delimited fields; varints and fixed values are skipped.
fn fields(bytes: &[u8]) -> Option<Vec<(u64, &[u8])>> {
    fn varint(bytes: &[u8], offset: &mut usize) -> Option<u64> {
        let mut value = 0_u64;
        for shift in (0..64).step_by(7) {
            let byte = *bytes.get(*offset)?;
            *offset += 1;
            value |= u64::from(byte & 0x7f).checked_shl(shift)?;
            if byte < 0x80 {
                return Some(value);
            }
        }
        None
    }
    let mut found = Vec::new();
    let mut offset = 0;
    while offset < bytes.len() {
        let key = varint(bytes, &mut offset)?;
        match key % 8 {
            0 => {
                varint(bytes, &mut offset)?;
            }
            1 => offset += 8,
            5 => offset += 4,
            2 => {
                let length = usize::try_from(varint(bytes, &mut offset)?).ok()?;
                let end = offset.checked_add(length)?;
                found.push((key / 8, bytes.get(offset..end)?));
                offset = end;
            }
            _ => return None,
        }
    }
    (offset == bytes.len()).then_some(found)
}

pub(crate) fn all(bytes: &[u8], field: u64) -> Option<Vec<&[u8]>> {
    Some(
        fields(bytes)?
            .into_iter()
            .filter(|(number, _)| *number == field)
            .map(|(_, value)| value)
            .collect(),
    )
}

/// `Some(None)` when the message is readable but lacks the field.
fn first(bytes: &[u8], field: u64) -> Option<Option<&[u8]>> {
    Some(all(bytes, field)?.into_iter().next())
}

fn text(bytes: &[u8], field: u64) -> Option<Option<String>> {
    match first(bytes, field)? {
        None => Some(None),
        Some(value) => Some(Some(std::str::from_utf8(value).ok()?.to_owned())),
    }
}

fn invoke_record(payload: &[u8]) -> Option<Record> {
    let invoke = first(payload, STEP_INVOKE_SUBAGENT)??;
    let children = all(invoke, INVOKE_RESULTS)?
        .into_iter()
        .map(|result| {
            let conversation_id = text(result, 1)?.unwrap_or_default();
            is_native_id(&conversation_id).then_some(())?;
            Some(Child {
                conversation_id,
                log_uri: Some(text(result, 2)?.unwrap_or_default()),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let call = match first(payload, STEP_METADATA)? {
        Some(metadata) => first(metadata, METADATA_TOOL_CALL)?,
        None => None,
    };
    Some(Record {
        tool_call_id: match call {
            Some(call) => text(call, 1)?,
            None => None,
        },
        launches: all(invoke, INVOKE_SPECS)?
            .into_iter()
            .map(|spec| {
                Some(Launch {
                    role: text(spec, 2)?.unwrap_or_default(),
                    prompt: text(spec, 3)?.unwrap_or_default(),
                })
            })
            .collect::<Option<_>>()?,
        children,
    })
}

/// The ids of the subagent calls a planner step made.
fn planned_calls(payload: &[u8]) -> Option<Vec<String>> {
    let Some(planner) = first(payload, STEP_PLANNER_RESPONSE)? else {
        return Some(Vec::new());
    };
    let mut ids = Vec::new();
    for call in all(planner, PLANNER_TOOL_CALLS)? {
        let id = text(call, 1)?;
        if text(call, 2)?.as_deref() == Some("invoke_subagent") {
            ids.extend(id);
        }
    }
    Some(ids)
}

/// `antigravityPlannerStepHasToolCalls`.
pub(crate) fn planner_has_calls(payload: &[u8]) -> Option<bool> {
    let planner = first(payload, STEP_PLANNER_RESPONSE)??;
    Some(!all(planner, PLANNER_TOOL_CALLS)?.is_empty())
}

fn planned_calls_at(connection: &Connection, step: i64) -> rusqlite::Result<Option<Vec<String>>> {
    let payload: Option<Vec<u8>> = connection
        .query_row(
            "SELECT step_payload FROM steps
             WHERE idx = ?1 AND step_format = 0 AND length(step_payload) <= ?2",
            (step, MAX_STEP_BYTES),
            |row| row.get(0),
        )
        .optional()?;
    Ok(payload.and_then(|payload| planned_calls(&payload)))
}

/// How a batch's native task id names its launch.
enum Named {
    /// `<sessionId>:<plannerStep>`: an approved call.
    Step(i64),
    OtherSession,
    /// The random id of a permission prompt.
    Unnamed,
}

fn named(native_task_id: &str, root_session_id: &str) -> Named {
    match native_task_id.rsplit_once(':') {
        Some((session, step))
            if !session.is_empty()
                && !step.is_empty()
                && step.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            match step.parse() {
                Ok(step) if session == root_session_id => Named::Step(step),
                _ => Named::OtherSession,
            }
        }
        _ => Named::Unnamed,
    }
}

fn complete(record: Record) -> Option<Record> {
    (record.launches.len() == record.children.len() && record.children.len() <= MAX_CHILDREN)
        .then_some(record)
}

/// `findInvokeRecord`: an approved call's record carries the id its planner step issued. A
/// permission prompt has only its text, which must match one record nothing else could claim.
fn in_session(connection: &Connection, request: &Request) -> rusqlite::Result<Option<Record>> {
    match named(&request.native_task_id, &request.root_session_id) {
        Named::OtherSession => Ok(None),
        Named::Step(step) => {
            let calls = planned_calls_at(connection, step)?.unwrap_or_default();
            let [call] = calls.as_slice() else {
                return Ok(None);
            };
            by_call(connection, step, call)
        }
        Named::Unnamed => by_text(connection, request),
    }
}

fn by_call(connection: &Connection, step: i64, call: &str) -> rusqlite::Result<Option<Record>> {
    // SQLite returns only in-bound payloads, so an oversized row never reaches this process.
    let mut statement = connection.prepare(
        "SELECT length(step_payload),
           CASE WHEN length(step_payload) <= ?1 THEN step_payload END
         FROM steps WHERE step_type = ?2 AND step_format = 0 AND idx > ?3 ORDER BY idx",
    )?;
    let mut rows = statement.query((MAX_STEP_BYTES, INVOKE_STEP_TYPE, step))?;
    let (mut seen, mut bytes) = (0, 0);
    while let Some(row) = rows.next()? {
        let size = row.get::<_, Option<i64>>(0)?.unwrap_or_default();
        seen += 1;
        bytes += size;
        if seen > MAX_INVOKE_ROWS || size > MAX_STEP_BYTES as i64 || bytes > MAX_SCAN_BYTES {
            return Ok(None);
        }
        let record = row
            .get::<_, Option<Vec<u8>>>(1)?
            .and_then(|payload| invoke_record(&payload));
        if let Some(record) = record.filter(|record| record.tool_call_id.as_deref() == Some(call)) {
            return Ok(complete(record));
        }
    }
    Ok(None)
}

fn by_text(connection: &Connection, request: &Request) -> rusqlite::Result<Option<Record>> {
    if request
        .siblings
        .iter()
        .any(|(_, batch)| *batch == request.launch)
    {
        return Ok(None);
    }
    let (rows, bytes, largest, other): (i64, i64, i64, i64) = connection.query_row(
        "SELECT count(*), coalesce(sum(length(step_payload)), 0),
           coalesce(max(length(step_payload)), 0), coalesce(sum(step_format != 0), 0)
         FROM steps WHERE step_type = ?1",
        [INVOKE_STEP_TYPE],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    if rows > MAX_INVOKE_ROWS
        || bytes > MAX_SCAN_BYTES
        || largest > MAX_STEP_BYTES as i64
        || other > 0
    {
        return Ok(None);
    }
    let mut claimed = HashSet::new();
    for (id, batch) in &request.siblings {
        match named(id, &request.root_session_id) {
            Named::OtherSession => {}
            Named::Unnamed if could_be(batch, &request.launch) => return Ok(None),
            Named::Unnamed => {}
            Named::Step(step) => match planned_calls_at(connection, step)? {
                Some(calls) if !calls.is_empty() => claimed.extend(calls),
                _ => return Ok(None),
            },
        }
    }
    let mut statement =
        connection.prepare("SELECT step_payload FROM steps WHERE step_type = ?1 ORDER BY idx")?;
    let mut rows = statement.query([INVOKE_STEP_TYPE])?;
    let mut matched = None;
    while let Some(row) = rows.next()? {
        let payload: Option<Vec<u8>> = row.get(0)?;
        // An unreadable record could be an identical launch.
        let Some(record) = payload.and_then(|payload| invoke_record(&payload)) else {
            return Ok(None);
        };
        if record
            .tool_call_id
            .as_ref()
            .is_some_and(|id| claimed.contains(id))
            || launches::describe(&record.launches) != request.launch
        {
            continue;
        }
        if matched.is_some() {
            return Ok(None);
        }
        matched = Some(record);
    }
    Ok(matched.and_then(complete))
}

/// Whether a sibling's text is missing, or cut under the same roles, so it cannot be ruled out.
fn could_be(sibling: &Batch, launch: &Batch) -> bool {
    match &sibling.title {
        Some(title) if title == launches::UNNAMED_BATCH || launches::is_cut(title) => true,
        title => launches::is_cut(&sibling.prompt) && (title.is_none() || *title == launch.title),
    }
}

/// One entry of a conversation's inbox.
pub(crate) struct Message {
    pub sender: String,
    pub content: Option<String>,
    tool: Value,
    /// The conversation a notice of the runtime is about.
    pub about: Option<String>,
    pub priority: Option<String>,
    /// Epoch milliseconds.
    pub at: Option<i64>,
}

pub(crate) fn json_file(path: &Path) -> Option<Value> {
    let entry = std::fs::symlink_metadata(path).ok()?;
    if !entry.is_file() || entry.len() > MAX_STEP_BYTES {
        return None;
    }
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// The whole inbox, or none when any of it cannot be read.
pub(crate) fn inbox(profile: &Path, conversation_id: &str) -> Option<Vec<Message>> {
    let Some(directory) = managed_path(
        profile,
        &[
            "antigravity-acp",
            "brain",
            conversation_id,
            ".system_generated",
            "messages",
        ],
        false,
    ) else {
        return Some(Vec::new());
    };
    let mut messages = Vec::new();
    for entry in std::fs::read_dir(directory).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // `read.json` is the runtime's read receipts.
        if !name.ends_with(".json") || name == "read.json" {
            continue;
        }
        if messages.len() == MAX_MESSAGE_FILES {
            return None;
        }
        let message = json_file(&entry.path())?;
        messages.push(Message {
            sender: message.get("sender")?.as_str()?.to_owned(),
            content: message
                .get("content")
                .and_then(Value::as_str)
                .map(str::to_owned),
            tool: message["sourceMetadata"]["tool"].clone(),
            about: message["sourceMetadata"]["conversationId"]
                .as_str()
                .map(str::to_owned),
            priority: message["priority"].as_str().map(str::to_owned),
            at: message["timestamp"]
                .as_str()
                .and_then(crate::time::parse_iso),
        });
    }
    Some(messages)
}

/// The tool call this message says launched its reader.
pub(crate) fn launch_call<'a>(message: &'a Message, root_session_id: &str) -> Option<&'a Value> {
    let call = message.tool.get("toolCall")?;
    let from_root = message.sender == root_session_id
        && message
            .tool
            .get("conversationId")
            .is_none_or(|id| id == root_session_id);
    (from_root && matches!(call["name"].as_str(), Some("invoke_subagent" | "swarm")))
        .then_some(call)
}

/// `Swarm Worker (<name>)` as the `@<name>` its launch uses.
fn swarm_label(role: Option<&str>) -> Option<String> {
    let name = role?
        .trim()
        .strip_prefix("Swarm Worker (")?
        .strip_suffix(')')?;
    (!name.is_empty()).then(|| format!("@{}", name.trim()))
}

/// `findDetachedInvokeRecord`: agy 1.5 records detached children beside the session, and each
/// child's inbox carries the call that launched it.
fn detached(profile: &Path, request: &Request) -> Option<Record> {
    let root = request.root_session_id.as_str();
    let mut found: Vec<(bool, Launch, String)> = Vec::new();
    for id in detached_ids(profile, root)? {
        // An unreadable sibling inbox could also claim this call.
        let messages = inbox(profile, &id)?;
        let Some((message, call)) = messages.iter().find_map(|message| {
            let call = launch_call(message, root)?;
            (call["id"] == request.native_task_id.as_str()).then_some((message, call))
        }) else {
            continue;
        };
        let descriptor = descriptor(profile, root, &id)?;
        let role = descriptor["subagentDescriptor"]["role"].as_str();
        let is_swarm = call["name"] == "swarm";
        let label = swarm_label(role);
        let asked = call["argumentsJson"]
            .as_str()
            .and_then(|text| serde_json::from_str(text).ok())
            .and_then(|input| launches::of_tool_input(&input))
            .unwrap_or_default();
        let launch = match &label {
            Some(label) if is_swarm => asked
                .iter()
                .find(|launch| launch.role.starts_with(label.as_str()))
                .cloned()
                .unwrap_or_else(|| Launch {
                    role: label.clone(),
                    prompt: message
                        .content
                        .clone()
                        .or_else(|| Some(asked.first()?.prompt.clone()))
                        .unwrap_or_default(),
                }),
            _ => asked.into_iter().next().unwrap_or_else(|| Launch {
                role: label.or(role.map(str::to_owned)).unwrap_or_default(),
                prompt: message.content.clone().unwrap_or_default(),
            }),
        };
        found.push((is_swarm, launch, id));
    }
    if found.is_empty() || (found.len() > 1 && !found.iter().all(|(is_swarm, ..)| *is_swarm)) {
        return None;
    }
    found.sort_by(|(_, left, _), (_, right, _)| numeric_order(&left.role, &right.role));
    let (launches, children) = found
        .into_iter()
        .map(|(_, launch, conversation_id)| {
            (
                launch,
                Child {
                    conversation_id,
                    log_uri: None,
                },
            )
        })
        .unzip();
    Some(Record {
        tool_call_id: Some(request.native_task_id.clone()),
        launches,
        children,
    })
}

/// Name order in which worker 2 comes before worker 10.
fn numeric_order(left: &str, right: &str) -> Ordering {
    fn parts(text: &str) -> Vec<(String, u64)> {
        let mut parts = Vec::new();
        let mut rest = text;
        while !rest.is_empty() {
            let digits = rest
                .find(|c: char| c.is_ascii_digit())
                .unwrap_or(rest.len());
            let (word, after) = rest.split_at(digits);
            let end = after
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(after.len());
            parts.push((
                word.to_lowercase(),
                after[..end].parse().unwrap_or_default(),
            ));
            rest = &after[end..];
        }
        parts
    }
    parts(left).cmp(&parts(right))
}
