//! Threads of T3 Code before 0.1 (`legacy/LegacyV1ThreadImporter.ts`): the database an upgrade
//! starts from holds them in the tables of that version, and this makes threads of today of them.
//!
//! [`import_threads`] runs before anything is served and makes the threads, each with the
//! messages its row in the list shows. [`Transcripts`] adds the others while the server serves,
//! and at once for a thread that is read or sent into. What is done is recorded per thread in
//! `orchestration_v2_legacy_imports`, in either server's words: one can go on after the other.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};

use rusqlite::{Connection, Row, params};
use serde_json::{Value, json};

use super::engine::{Engine, Refusal};
use super::shell::thread_pull_requests;
use super::sink::{self, Event};
use super::thread::ThreadReadError;
use crate::host::settings_migration::decode_model_selection;
use crate::mcp::tools::pull_requests::link_key;
use crate::persistence::Db;
use crate::time::{format_iso, now_iso, parse_date};

const PREFIX: &str = "migration:v1";
/// Messages in one transaction, which a send waits for.
const BATCH: usize = 50;

const THREAD_COLUMNS: &str = "thread.thread_id, thread.project_id, thread.title,
    thread.model_selection_json, thread.runtime_mode, thread.interaction_mode, thread.branch,
    thread.worktree_path, thread.created_at, thread.updated_at, thread.archived_at,
    thread.settled_override, thread.settled_at, thread.unsettled_at, thread.snoozed_until,
    thread.snoozed_at, thread.pinned_at, thread.auto_settle_disabled_at, thread.pin_order_key,
    (SELECT json_group_array(json_object('host', pr.host, 'repository', pr.repository,
         'number', pr.number, 'url', pr.url, 'source', pr.source, 'linkedAt', pr.linked_at,
         'snapshot', json(pr.snapshot_json), 'stack', json(pr.stack_json)))
       FROM projection_thread_pull_requests pr WHERE pr.thread_id = thread.thread_id)
      AS pull_requests_json,
    thread.linked_pull_request_json, thread.branch_pull_request_json, thread.active_order_key,
    thread.deleted_at";
const NOT_IMPORTED: &str = "NOT EXISTS (
    SELECT 1 FROM orchestration_events AS event INDEXED BY orchestration_events_v2_created_threads_idx
    WHERE event.application_event_version = 2 AND event.aggregate_kind = 'thread'
      AND event.stream_id = thread.thread_id AND event.event_type = 'thread.created')";
/// Fields that a thread of an early import can lack.
const LATER_FIELDS: [&str; 10] = [
    "pinnedAt",
    "autoSettleDisabledAt",
    "pinOrderKey",
    "snoozedUntil",
    "snoozedAt",
    "unsettledAt",
    "linkedPullRequest",
    "pullRequests",
    "branchPullRequest",
    "activeOrderKey",
];

fn text(row: &Row<'_>, column: &str) -> rusqlite::Result<Option<String>> {
    row.get(column)
}

fn parsed(json: Option<String>) -> Value {
    json.and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default()
}

fn trimmed(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn has_text(value: &Value, fields: &[&str]) -> bool {
    fields
        .iter()
        .all(|field| (value[field].as_str()).is_some_and(|text| !text.trim().is_empty()))
}

/// Old rows can hold times that are none; another time is better than no thread.
fn time_or(value: Option<&str>, fallback: &str) -> String {
    value
        .and_then(parse_date)
        .map_or_else(|| fallback.to_owned(), format_iso)
}

/// `ThreadLinkedPullRequest`.
fn linked(json: Option<String>) -> Value {
    let link = parsed(json);
    let number = link["number"].as_u64().filter(|number| *number > 0);
    match number.filter(|_| has_text(&link, &["projectId", "repository", "url"])) {
        Some(number) => {
            let text = |name: &str| link[name].as_str().map(str::trim);
            json!({
                "projectId": text("projectId"),
                "repository": text("repository"),
                "number": number,
                "url": text("url"),
            })
        }
        None => Value::Null,
    }
}

/// The links of the old table; one that is not whole drops them all, as the schema does.
fn pull_requests(json: Option<String>) -> Vec<Value> {
    let Value::Array(links) = parsed(json) else {
        return Vec::new();
    };
    let is_whole = |link: &Value| {
        let named = |value: &Value, fields: &[&str]| value.is_null() || has_text(value, fields);
        has_text(link, &["host", "repository", "url", "linkedAt"])
            && link["number"].as_u64().is_some_and(|number| number > 0)
            && matches!(
                link["source"].as_str(),
                Some("manual" | "created" | "agent" | "stack" | "stack-dismissed")
            )
            && named(
                &link["snapshot"],
                &["state", "title", "headBranch", "baseBranch", "syncedAt"],
            )
            && named(&link["stack"], &["kind", "id", "url", "base"])
    };
    if links.iter().all(is_whole) {
        links
    } else {
        Vec::new()
    }
}

/// `importedThread`.
fn thread(row: &Row<'_>, now: &str) -> rusqlite::Result<Value> {
    let id = text(row, "thread_id")?;
    let updated = text(row, "updated_at")?;
    let created = time_or(
        text(row, "created_at")?.as_deref(),
        &time_or(updated.as_deref(), now),
    );
    let updated = time_or(updated.as_deref(), &created);
    let time = |column: &str| -> rusqlite::Result<Option<String>> {
        Ok(text(row, column)?.map(|value| time_or(Some(&value), &updated)))
    };
    let model = (text(row, "model_selection_json")?)
        .and_then(|json| decode_model_selection(&json))
        .unwrap_or_else(|| json!({"instanceId": "codex", "model": "gpt-6.3-astra"}));
    let title = text(row, "title")?.unwrap_or_default();
    let runtime = text(row, "runtime_mode")?.unwrap_or_default();
    let runtime = match runtime.as_str() {
        mode @ ("approval-required" | "auto-accept-edits" | "auto") => mode,
        _ => "full-access",
    };
    let is_plan = text(row, "interaction_mode")?.as_deref() == Some("plan");
    let settled = text(row, "settled_override")?;
    let settled = settled.filter(|value| matches!(value.as_str(), "settled" | "active"));
    let link = linked(text(row, "linked_pull_request_json")?);
    let mut links = pull_requests(text(row, "pull_requests_json")?);
    if let [old] = &thread_pull_requests(&json!({ "linkedPullRequest": link }))
        .as_array()
        .cloned()
        .unwrap_or_default()[..]
        && !links.iter().any(|link| link_key(link) == link_key(old))
    {
        links.push(old.clone());
    }
    Ok(json!({
        "createdBy": "system",
        "creationSource": "server",
        "id": id,
        "projectId": text(row, "project_id")?,
        "title": if title.trim().is_empty() { "Untitled thread" } else { &title },
        "providerInstanceId": model["instanceId"],
        "modelSelection": model,
        "runtimeMode": runtime,
        "interactionMode": if is_plan { "plan" } else { "default" },
        "branch": trimmed(text(row, "branch")?),
        "worktreePath": trimmed(text(row, "worktree_path")?),
        "linkedPullRequest": link,
        "pullRequests": links,
        "branchPullRequest": linked(text(row, "branch_pull_request_json")?),
        "activeProviderThreadId": null,
        "historyOrigin": "v1_import",
        "lineage": {"parentThreadId": null, "relationshipToParent": null, "rootThreadId": id},
        "forkedFrom": null,
        "createdAt": created,
        "updatedAt": updated,
        "archivedAt": time("archived_at")?,
        "settledOverride": settled,
        "settledAt": time("settled_at")?,
        "unsettledAt": time("unsettled_at")?,
        "snoozedUntil": time("snoozed_until")?,
        "snoozedAt": time("snoozed_at")?,
        "pinnedAt": time("pinned_at")?,
        "autoSettleDisabledAt": time("auto_settle_disabled_at")?,
        "pinOrderKey": trimmed(text(row, "pin_order_key")?),
        "activeOrderKey": trimmed(text(row, "active_order_key")?),
        "lastVisitedAt": null,
        "deletedAt": time("deleted_at")?,
    }))
}

struct Message {
    id: String,
    is_user: bool,
    text: String,
    attachments: Value,
    context: Value,
    was_streaming: bool,
    created: String,
    updated: String,
    ordinal: i64,
}

impl Message {
    fn read(row: &Row<'_>, now: &str) -> rusqlite::Result<Self> {
        let updated = text(row, "updated_at")?;
        let created = time_or(
            text(row, "created_at")?.as_deref(),
            &time_or(updated.as_deref(), now),
        );
        let attachments = parsed(text(row, "attachments_json")?);
        let is_whole = |file: &Value| {
            has_text(file, &["type", "id", "name", "mimeType"]) && file["sizeBytes"].is_u64()
        };
        let context = parsed(text(row, "context_json")?);
        Ok(Self {
            id: row.get("message_id")?,
            is_user: text(row, "role")?.as_deref() == Some("user"),
            text: row.get("text")?,
            attachments: match attachments {
                Value::Array(files) if files.iter().all(is_whole) => files.into(),
                _ => json!([]),
            },
            context: if context["version"] == 1 && context["records"].is_array() {
                context
            } else {
                Value::Null
            },
            was_streaming: row.get::<_, i64>("is_streaming")? == 1,
            updated: time_or(updated.as_deref(), &created),
            created,
            ordinal: row.get("ordinal")?,
        })
    }

    fn turn_item(&self) -> String {
        format!("{PREFIX}:turn-item:{}", self.id)
    }

    /// `messageEvents`.
    fn events(self, thread: &str) -> [Event; 2] {
        let mut message = json!({
            "createdBy": if self.is_user { "user" } else { "agent" },
            "creationSource": "server",
            "id": self.id,
            "threadId": thread,
            "runId": null,
            "nodeId": null,
            "role": if self.is_user { "user" } else { "assistant" },
            "text": self.text,
        });
        let mut item = json!({
            "id": self.turn_item(),
            "threadId": thread,
            "runId": null,
            "nodeId": null,
            "providerThreadId": null,
            "providerTurnId": null,
            "nativeItemRef": null,
            "parentItemId": null,
            "ordinal": self.ordinal,
            "status": if self.was_streaming { "interrupted" } else { "completed" },
            "title": null,
            "startedAt": self.created,
            "completedAt": self.updated,
            "updatedAt": self.updated,
        });
        if self.is_user {
            item["createdBy"] = json!("user");
            item["creationSource"] = json!("server");
            item["type"] = json!("user_message");
            item["messageId"] = json!(self.id);
            item["inputIntent"] = json!("turn_start");
        } else {
            item["type"] = json!("assistant_message");
            item["messageId"] = json!(self.id);
        }
        item["text"] = json!(self.text);
        if !self.context.is_null() {
            message["context"] = self.context.clone();
            item["context"] = self.context;
        }
        if self.is_user {
            item["attachments"] = self.attachments.clone();
        } else {
            item["streaming"] = json!(false);
        }
        message["attachments"] = self.attachments;
        message["streaming"] = json!(false);
        message["createdAt"] = json!(self.created);
        message["updatedAt"] = json!(self.updated);
        [
            event(
                format!("message:{}", self.id),
                thread,
                "message.updated",
                &self.updated,
                message,
            ),
            event(
                format!("turn-item:{}", self.id),
                thread,
                "turn-item.updated",
                &self.updated,
                item,
            ),
        ]
    }
}

fn event(id: String, thread: &str, kind: &'static str, at: &str, payload: Value) -> Event {
    Event {
        id: format!("{PREFIX}:{id}"),
        ..Event::new(thread, kind, at, payload)
    }
}

fn write(connection: &Connection, events: Vec<Event>) -> rusqlite::Result<()> {
    sink::commit(connection, None, events, &[])
        .map(drop)
        .map_err(failed)
}

fn failed(reason: impl std::fmt::Display) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(reason.to_string().into())
}

/// The thread's messages as a row each, in their order, with `filter` on them.
fn messages(
    connection: &Connection,
    thread: &str,
    now: &str,
    filter: &str,
) -> rusqlite::Result<Vec<Message>> {
    connection
        .prepare_cached(&format!(
            "SELECT * FROM (
               SELECT message_id, role, text, attachments_json, context_json, is_streaming,
                 created_at, updated_at,
                 ROW_NUMBER() OVER (ORDER BY created_at ASC, message_id ASC) AS ordinal
               FROM projection_thread_messages
               WHERE thread_id = ?1 AND role IN ('user', 'assistant'))
             AS message WHERE {filter} ORDER BY ordinal"
        ))?
        .query_map([thread], |row| Message::read(row, now))?
        .collect()
}

/// Takes the messages' places in their thread and gives the events that make them.
fn place_messages(
    connection: &Connection,
    thread: &str,
    messages: Vec<Message>,
) -> rusqlite::Result<Vec<Event>> {
    let mut place = connection.prepare_cached(
        "INSERT INTO orchestration_v2_turn_item_positions (thread_id, turn_item_id, ordinal)
         VALUES (?1, ?2, ?3) ON CONFLICT(thread_id, turn_item_id) DO NOTHING",
    )?;
    for message in &messages {
        place.execute(params![thread, message.turn_item(), message.ordinal])?;
    }
    Ok(messages
        .into_iter()
        .flat_map(|message| message.events(thread))
        .collect())
}

/// Threads imported before a field existed get it from the old row.
fn repair(db: &Db, now: &str) -> rusqlite::Result<usize> {
    let missing = LATER_FIELDS
        .iter()
        .filter(|field| **field != "autoSettleDisabledAt")
        .map(|field| format!("json_type(projection.payload_json, '$.{field}') IS NULL"))
        .collect::<Vec<_>>()
        .join(" OR ");
    let threads: Vec<(Value, String)> = db.read(|connection| {
        connection
            .prepare(&format!(
                "SELECT {THREAD_COLUMNS}, projection.payload_json
                 FROM orchestration_v2_legacy_imports AS legacy_import
                 INNER JOIN projection_threads AS thread
                   ON thread.thread_id = legacy_import.thread_id
                 INNER JOIN orchestration_v2_projection_threads AS projection
                   ON projection.thread_id = legacy_import.thread_id
                 WHERE json_valid(projection.payload_json) AND ({missing})
                 ORDER BY thread.created_at ASC, thread.thread_id ASC"
            ))?
            .query_map([], |row| Ok((thread(row, now)?, row.get("payload_json")?)))?
            .collect()
    })?;
    let mut repaired = 0;
    for (old, current) in threads {
        let mut current = parsed(Some(current));
        let Some(id) = current["id"].as_str().map(str::to_owned) else {
            continue;
        };
        let has_links = current.get("pullRequests").is_some();
        let was_unlinked = current.get("linkedPullRequest") == Some(&Value::Null);
        for field in LATER_FIELDS {
            if current.get(field).is_none() {
                current[field] = old[field].clone();
            }
        }
        if !has_links {
            current["pullRequests"] = if was_unlinked {
                json!([])
            } else if old["pullRequests"] == json!([]) {
                let link = &current["linkedPullRequest"];
                thread_pull_requests(&json!({ "linkedPullRequest": link }))
            } else {
                old["pullRequests"].clone()
            };
        }
        let event = event(
            format!("thread:{id}:metadata-repair:{}", uuid::Uuid::new_v4()),
            &id,
            "thread.metadata-updated",
            now,
            current.clone(),
        );
        let event = event.instance(current["providerInstanceId"].as_str());
        db.write(|connection| write(connection, vec![event]))?;
        repaired += 1;
    }
    Ok(repaired)
}

/// Makes the threads, each with its last messages, which the list of threads shows.
fn import_shells(db: &Db, now: &str) -> rusqlite::Result<usize> {
    let threads: Vec<(Value, String)> = db.read(|connection| {
        connection
            .prepare(&format!(
                "SELECT {THREAD_COLUMNS} FROM projection_threads AS thread WHERE {NOT_IMPORTED}
                 ORDER BY thread.created_at ASC, thread.thread_id ASC"
            ))?
            .query_map([], |row| Ok((thread(row, now)?, row.get("updated_at")?)))?
            .collect()
    })?;
    let count = threads.len();
    for (thread, source_updated_at) in threads {
        let id = thread["id"].as_str().unwrap_or_default();
        let instance = thread["providerInstanceId"].as_str();
        let part = |name: &str, kind, at: &str| {
            let at = thread[at].as_str().unwrap_or_default();
            event(format!("thread:{id}:{name}"), id, kind, at, thread.clone()).instance(instance)
        };
        let created = part("created", "thread.created", "createdAt");
        let shell = part("shell", "thread.metadata-updated", "updatedAt");
        db.write(|connection| {
            let last = "ordinal = (SELECT COUNT(*) FROM projection_thread_messages
                 WHERE thread_id = ?1 AND role IN ('user', 'assistant'))";
            let mut previews = messages(connection, id, now, last)?;
            if previews.first().is_some_and(|message| !message.is_user) {
                let last_user = "message_id = (SELECT message_id FROM projection_thread_messages
                     WHERE thread_id = ?1 AND role = 'user'
                     ORDER BY created_at DESC, message_id DESC LIMIT 1)";
                previews.splice(0..0, messages(connection, id, now, last_user)?);
            }
            let previewed = previews.len() as i64;
            write(connection, vec![created])?;
            let previews = place_messages(connection, id, previews)?;
            write(connection, previews)?;
            write(connection, vec![shell])?;
            connection.execute(
                "INSERT INTO orchestration_v2_legacy_imports (thread_id, source_updated_at,
                   shell_imported_at, transcript_imported_at, imported_message_count, last_error)
                 VALUES (?1, ?2, ?3, NULL, ?4, NULL) ON CONFLICT(thread_id) DO NOTHING",
                params![id, source_updated_at, now, previewed],
            )?;
            Ok(())
        })?;
    }
    Ok(count)
}

/// Makes the threads that are not imported yet, and says how many threads were not done with
/// their messages before.
pub fn import_threads(db: &Db) -> rusqlite::Result<usize> {
    let (missing, pending): (bool, usize) = db.read(|connection| {
        connection.query_row(
            &format!(
                "SELECT EXISTS (SELECT 1 FROM projection_threads AS thread WHERE {NOT_IMPORTED}),
                   (SELECT COUNT(*) FROM (
                     SELECT thread_id FROM projection_threads AS thread WHERE {NOT_IMPORTED}
                     UNION SELECT thread_id FROM orchestration_v2_legacy_imports
                       WHERE transcript_imported_at IS NULL))"
            ),
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
    })?;
    if missing {
        // The desktop app gives the server time for as long as this is the last such line.
        println!("Upgrading database");
    }
    let now = now_iso();
    let threads = repair(db, &now)? + import_shells(db, &now)?;
    if threads > 0 {
        println!("Imported legacy v1 thread shells threads={threads}");
    }
    if missing {
        println!("Migrations ran successfully");
    }
    Ok(pending)
}

/// The threads whose older messages are not imported yet, each with the lock its import holds.
/// No thread is added later, so any other thread costs a reader nothing.
#[derive(Default)]
pub struct Transcripts(Mutex<Option<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>);

impl Transcripts {
    fn lock_of(&self, thread: &str) -> Option<Option<Arc<tokio::sync::Mutex<()>>>> {
        let pending = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        pending.as_ref().map(|pending| pending.get(thread).cloned())
    }

    /// The pending threads in the order they are imported.
    async fn load(&self, engine: &Engine) -> rusqlite::Result<Vec<String>> {
        let threads: Vec<String> = engine
            .read(|connection| {
                connection
                    .prepare(
                        "SELECT thread_id FROM orchestration_v2_legacy_imports
                         WHERE transcript_imported_at IS NULL
                         ORDER BY shell_imported_at ASC, thread_id ASC",
                    )?
                    .query_map([], |row| row.get(0))?
                    .collect()
            })
            .await?;
        let mut pending = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        pending.get_or_insert_with(|| {
            let locks = threads.iter().map(|id| (id.clone(), Arc::default()));
            locks.collect()
        });
        Ok(threads)
    }

    fn is_done(&self, thread: &str) {
        let mut pending = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(pending) = pending.as_mut() {
            pending.remove(thread);
        }
    }
}

/// `existingThreadIdsForCommand`: the threads a command needs whole. Creating one needs none, and
/// a visit only changes what was read.
pub fn threads_of_command(command: &Value) -> Vec<String> {
    let ids: &[&str] = match command["type"].as_str().unwrap_or_default() {
        "thread.create" | "thread.visit" | "thread.mark-unread" => &[],
        "thread.fork" => &["sourceThreadId"],
        "thread.merge_back" => &["sourceThreadId", "targetThreadId"],
        "thread.created.record" => &["parentThreadId", "targetThreadId"],
        kind if kind.starts_with("delegated_task.") => &["parentThreadId"],
        _ => &["threadId"],
    };
    ids.iter()
        .filter_map(|key| command[key].as_str().map(str::to_owned))
        .collect()
}

impl Engine {
    /// `ensureTranscript`: whoever reads or changes a thread's messages waits here until all of
    /// them are there.
    pub async fn ensure_transcript(&self, thread: &str) -> rusqlite::Result<()> {
        if self.transcripts.lock_of(thread).is_none() {
            self.transcripts.load(self).await?;
        }
        match self.transcripts.lock_of(thread).flatten() {
            Some(lock) => self.import_transcript(thread, lock).await.map(drop),
            None => Ok(()),
        }
    }

    /// Adds the messages that are not there yet, and says how many; `None` when somebody else did.
    async fn import_transcript(
        &self,
        thread: &str,
        lock: Arc<tokio::sync::Mutex<()>>,
    ) -> rusqlite::Result<Option<usize>> {
        let _importing = lock.lock().await;
        let id = thread.to_owned();
        let now = now_iso();
        let read_at = now.clone();
        let missing = self
            .read(move |connection| {
                if !is_pending(connection, &id)? {
                    return Ok(None);
                }
                let known = format!(
                    "NOT EXISTS (SELECT 1 FROM orchestration_events
                       WHERE event_id = '{PREFIX}:message:' || message.message_id)"
                );
                messages(connection, &id, &read_at, &known).map(Some)
            })
            .await?;
        let Some(missing) = missing else {
            self.transcripts.is_done(thread);
            return Ok(None);
        };
        let count = missing.len();
        let mut missing = missing.into_iter().peekable();
        while missing.peek().is_some() {
            if self.stopping.load(Ordering::SeqCst) {
                return Err(failed("The server is stopping."));
            }
            let batch: Vec<Message> = missing.by_ref().take(BATCH).collect();
            let id = thread.to_owned();
            self.write_decided(move |connection| {
                let refused = |error: rusqlite::Error| Refusal(error.to_string());
                // A thread purged meanwhile gets nothing back.
                if !is_pending(connection, &id).map_err(refused)? {
                    return Ok((Vec::new(), Vec::new()));
                }
                let events = place_messages(connection, &id, batch).map_err(refused)?;
                Ok((events, Vec::new()))
            })
            .await
            .map_err(failed)?;
        }
        let id = thread.to_owned();
        self.write_raw(move |connection| {
            connection.execute(
                "UPDATE orchestration_v2_legacy_imports
                 SET transcript_imported_at = ?2, last_error = NULL,
                   imported_message_count = (SELECT COUNT(*) FROM projection_thread_messages
                     WHERE thread_id = ?1 AND role IN ('user', 'assistant'))
                 WHERE thread_id = ?1",
                [&id, &now_iso()],
            )?;
            Ok(((), None))
        })
        .await?;
        self.transcripts.is_done(thread);
        Ok(Some(count))
    }

    /// `importPendingTranscripts`: one thread after another. One whose messages fail keeps the
    /// error and is tried again when it is opened, or at the next start. Says whether it got to
    /// the end before the server stopped.
    pub async fn import_transcripts(&self) -> bool {
        let pending = match self.transcripts.load(self).await {
            Ok(pending) => pending,
            Err(error) => {
                eprintln!("Legacy v1 transcript background import stopped: {error}");
                return true;
            }
        };
        let (mut threads, mut count) = (0, 0);
        for thread in pending {
            let Some(lock) = self.transcripts.lock_of(&thread).flatten() else {
                continue;
            };
            match self.import_transcript(&thread, lock).await {
                Ok(Some(added)) => {
                    threads += 1;
                    count += added;
                }
                Ok(None) => {}
                Err(_) if self.stopping.load(Ordering::SeqCst) => return false,
                Err(error) => {
                    eprintln!(
                        "Failed to hydrate migrated v1 thread transcript thread={thread}: {error}"
                    );
                    let marked = self.write_raw(move |connection| {
                        connection.execute(
                            "UPDATE orchestration_v2_legacy_imports
                             SET last_error = 'Transcript hydration failed; retry on next open.'
                             WHERE thread_id = ?1",
                            [thread],
                        )?;
                        Ok(((), None))
                    });
                    let _ = marked.await;
                }
            }
        }
        if threads > 0 {
            println!("Hydrated legacy v1 thread transcripts threads={threads} messages={count}");
        }
        true
    }

    /// Reads one thread, with all its messages.
    pub async fn read_thread<T: Send + 'static>(
        &self,
        thread: &str,
        read: impl FnOnce(&Connection) -> Result<T, ThreadReadError> + Send + 'static,
    ) -> Result<T, ThreadReadError> {
        self.ensure_transcript(thread).await?;
        self.read(move |connection| Ok(read(connection))).await?
    }
}

fn is_pending(connection: &Connection, thread: &str) -> rusqlite::Result<bool> {
    connection
        .prepare_cached(
            "SELECT 1 FROM orchestration_v2_legacy_imports
             WHERE thread_id = ?1 AND transcript_imported_at IS NULL",
        )?
        .exists([thread])
}
