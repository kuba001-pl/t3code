//! `orchestration.getNativeChildWork` (`NativeChildWorkQuery.ts`): what the children of an
//! Antigravity subagent did, from Antigravity's own records. Other providers stream real child
//! threads and answer with none.

pub(crate) mod launches;
pub(crate) mod records;
pub(crate) mod transcript;

use std::path::Path;

use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::engine::Refusal;
use super::str_field;

/// A batch as T3 stored it: its subagent's title and prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Batch {
    pub title: Option<String>,
    pub prompt: String,
}

/// Which records to look for.
pub(crate) struct Request {
    pub root_session_id: String,
    pub native_task_id: String,
    pub launch: Batch,
    /// The thread's other batches from the same agent session, by native task id.
    pub siblings: Vec<(String, Batch)>,
}

pub enum ReadError {
    NotFound,
    Database(String),
}

impl From<rusqlite::Error> for ReadError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error.to_string())
    }
}

impl From<Refusal> for ReadError {
    fn from(refusal: Refusal) -> Self {
        Self::Database(refusal.0)
    }
}

fn payload(connection: &Connection, sql: &str, id: &str) -> rusqlite::Result<Option<Value>> {
    let text: Option<String> = connection
        .query_row(sql, [id], |row| row.get(0))
        .optional()?;
    Ok(text.and_then(|text| serde_json::from_str(&text).ok()))
}

fn batch(subagent: &Value) -> Batch {
    Batch {
        title: str_field(subagent, "title").map(str::to_owned),
        prompt: str_field(subagent, "prompt").unwrap_or_default().to_owned(),
    }
}

fn is_native_antigravity(subagent: &Value) -> bool {
    subagent["driver"] == "antigravity" && subagent["origin"] == "provider_native"
}

/// The Antigravity session a run spoke to, and the instance it belongs to. A rollback moves the
/// provider thread to a fresh session; a batch's records stay where its attempt ran.
fn session_of(
    connection: &Connection,
    run_id: &str,
) -> rusqlite::Result<(Option<String>, Option<String>)> {
    let run = payload(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_runs WHERE run_id = ?1",
        run_id,
    )?
    .unwrap_or_default();
    let provider_thread = match str_field(&run, "providerThreadId") {
        Some(id) => payload(
            connection,
            "SELECT payload_json FROM orchestration_v2_projection_provider_threads
             WHERE provider_thread_id = ?1",
            id,
        )?,
        None => None,
    }
    .unwrap_or_default();
    let attempt = match str_field(&run, "activeAttemptId") {
        Some(id) => payload(
            connection,
            "SELECT payload_json FROM orchestration_v2_projection_run_attempts
             WHERE attempt_id = ?1",
            id,
        )?,
        None => None,
    }
    .unwrap_or_default();
    let session = str_field(&attempt, "nativeThreadId")
        .or_else(|| str_field(&provider_thread["nativeThreadRef"], "nativeId"));
    Ok((
        session.map(str::to_owned),
        str_field(&provider_thread, "providerInstanceId").map(str::to_owned),
    ))
}

/// The profile T3 gives an Antigravity instance, below the state directory.
pub(crate) fn profile_dir(state_dir: &Path, instance_id: &str) -> std::path::PathBuf {
    let digest = Sha256::digest(instance_id.as_bytes());
    let key: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    state_dir.join("providers").join("antigravity").join(key)
}

/// The records to look for, and the instance whose profile holds them.
fn request(
    connection: &Connection,
    thread_id: &str,
) -> Result<Option<(String, Request)>, ReadError> {
    let thread = payload(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
        thread_id,
    )?
    .ok_or(ReadError::NotFound)?;
    let (Some(parent_id), Some(node_id)) = (
        str_field(&thread["lineage"], "parentThreadId"),
        str_field(&thread["forkedFrom"], "nodeId"),
    ) else {
        return Ok(None);
    };
    if thread["lineage"]["relationshipToParent"] != "subagent"
        || thread["creationSource"] != "provider"
        || thread["forkedFrom"]["type"] != "node"
    {
        return Ok(None);
    }
    let subagents = super::delegation::subagents(connection, parent_id)?;
    let Some(subagent) = subagents.iter().find(|subagent| {
        str_field(subagent, "id") == Some(node_id)
            && str_field(subagent, "childThreadId") == Some(thread_id)
    }) else {
        return Ok(None);
    };
    let instance = str_field(subagent, "providerInstanceId");
    let (true, Some(run_id), Some(native_task_id), Some(instance_id)) = (
        is_native_antigravity(subagent),
        str_field(subagent, "runId"),
        str_field(&subagent["nativeTaskRef"], "nativeId").filter(|id| !id.is_empty()),
        instance,
    ) else {
        return Ok(None);
    };
    let (Some(root_session_id), run_instance) = session_of(connection, run_id)? else {
        return Ok(None);
    };
    if run_instance.as_deref() != instance || root_session_id.is_empty() {
        return Ok(None);
    }
    let mut siblings = Vec::new();
    for other in &subagents {
        if str_field(other, "id") == Some(node_id)
            || !is_native_antigravity(other)
            || str_field(other, "providerInstanceId") != instance
        {
            continue;
        }
        let (Some(id), Some(run)) = (
            str_field(&other["nativeTaskRef"], "nativeId").filter(|id| !id.is_empty()),
            str_field(other, "runId"),
        ) else {
            continue;
        };
        if session_of(connection, run)?.0.as_deref() == Some(root_session_id.as_str()) {
            siblings.push((id.to_owned(), batch(other)));
        }
    }
    let request = Request {
        root_session_id,
        native_task_id: native_task_id.to_owned(),
        launch: batch(subagent),
        siblings,
    };
    Ok(Some((instance_id.to_owned(), request)))
}

pub fn read(
    connection: &Connection,
    state_dir: &Path,
    thread_id: &str,
) -> Result<Value, ReadError> {
    let children = match request(connection, thread_id)? {
        Some((instance_id, request)) => {
            children(&profile_dir(state_dir, &instance_id), &request)?
        }
        None => Vec::new(),
    };
    Ok(json!({"children": children}))
}

/// `readAntigravityChildWork`: nothing unless the records prove which children were launched.
fn children(profile: &Path, request: &Request) -> rusqlite::Result<Vec<Value>> {
    if !records::is_native_id(&request.root_session_id) {
        return Ok(Vec::new());
    }
    let Ok(profile) = std::fs::canonicalize(profile) else {
        return Ok(Vec::new());
    };
    let Some(record) = records::find(&profile, request)? else {
        return Ok(Vec::new());
    };
    let cap = transcript::byte_cap(record.children.len());
    Ok(record
        .children
        .iter()
        .enumerate()
        .map(|(index, child)| {
            let launch = record.launches.get(index);
            let prompt = launch.map_or("", |launch| launch.prompt.as_str());
            let read = transcript::read(&profile, child, prompt, cap);
            json!({
                "conversationId": child.conversation_id,
                "role": launch.map_or("", |launch| launch.role.as_str()),
                "prompt": prompt,
                "truncated": read.as_ref().is_some_and(|read| read.truncated),
                "steps": read.map(|read| read.steps),
            })
        })
        .collect())
}
