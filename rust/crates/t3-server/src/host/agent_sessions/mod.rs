//! `agentSessions.scan` and `agentSessions.import`: the projects a user already worked on in
//! Claude Code, Codex or Pi, and the last thirty days of a project's sessions as threads
//! (`AgentSessionScanner.ts`, `AgentSessionImporter.ts`).
//!
//! An imported thread is settled history without runs. Its next turn resumes the agent's own
//! session.

mod git;
mod json;
mod scanner;
mod transcript;

use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use tokio::runtime::Handle;

pub use self::scanner::Cache;
use self::scanner::{Outcome, Scanner, Worktree, comparable};
use self::transcript::{Source, Thread};
use crate::SharedState;
use crate::orchestration::engine::CommitError;
use crate::orchestration::ids;
use crate::orchestration::mutations::{DELETED_THREAD_TITLE, purge_deleted_thread};
use crate::orchestration::sink::Event;
use crate::rpc::Reply;
use crate::time::now_iso;
use crate::workspace::wire::{die, fail, non_blank, success, tagged_defect};

const PREFIX: &str = "agent-session-import:v2";

fn scan_error(operation: &str, cause: &rusqlite::Error) -> Reply {
    fail(json!({
        "_tag": "AgentSessionScanError",
        "operation": operation,
        "cause": tagged_defect("SqlError", cause.to_string(), None),
    }))
}

pub async fn dispatch(state: &SharedState, tag: &str, payload: &Value) -> Reply {
    let state = state.clone();
    let payload = payload.clone();
    let scan = tag == "agentSessions.scan";
    // Reads many files, so it stays off the async threads.
    tokio::task::spawn_blocking(move || {
        if scan {
            return run_scan(&state);
        }
        import(&state, &payload).unwrap_or_else(|reply| reply)
    })
    .await
    .unwrap_or_else(|error| die(error.to_string()))
}

fn run_scan(state: &SharedState) -> Reply {
    let read = Handle::current().block_on(state.orchestrator.engine.read(|connection| {
        let runtimes = runtimes(connection)?;
        let mut statement = connection.prepare(
            "SELECT project_id, workspace_root FROM projection_projects
             WHERE deleted_at IS NULL ORDER BY created_at ASC, project_id ASC",
        )?;
        let projects = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<(String, String)>>>()?;
        Ok((runtimes, projects))
    }));
    match read {
        Ok((runtimes, projects)) => {
            let payloads = runtimes.into_iter().map(|(_, payload)| payload).collect();
            success(scanner(state, payloads).scan(&projects))
        }
        Err(error) => scan_error("read-projects", &error),
    }
}

fn scanner(state: &SharedState, runtimes: Vec<Value>) -> Scanner<'_> {
    Scanner::new(
        &state.config,
        crate::workspace::known::default_worktrees_dir(state),
        state.host.settings.get_hydrated(),
        runtimes,
        &state.host.agent_sessions,
    )
}

/// Each thread's `{cwd, importedTranscripts}`.
fn runtimes(connection: &Connection) -> rusqlite::Result<Vec<(String, Value)>> {
    let mut statement = connection.prepare(
        "SELECT thread_id, runtime_payload_json FROM provider_session_runtime
         WHERE runtime_payload_json IS NOT NULL ORDER BY last_seen_at ASC, thread_id ASC",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (thread, payload) = row?;
        if let Ok(payload @ Value::Object(_)) = serde_json::from_str(&payload) {
            out.push((thread, payload));
        }
    }
    Ok(out)
}

fn thread_row(connection: &Connection, id: &str) -> rusqlite::Result<Option<Value>> {
    let text = connection
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
            [id],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    Ok(text.and_then(|text| serde_json::from_str(&text).ok()))
}

/// Why a session gave no thread.
enum Missed {
    /// Counted as skipped.
    Skipped,
    /// Nothing to import, such as a session another thread already runs.
    Quiet,
}

impl<E: std::fmt::Display> From<E> for Missed {
    fn from(error: E) -> Self {
        eprintln!("agent sessions: could not import a session: {error}");
        Self::Skipped
    }
}

fn import(state: &SharedState, payload: &Value) -> Result<Reply, Reply> {
    let wrong = |expected: &str, key: &str| die(format!("Expected {expected}\n  at [\"{key}\"]"));
    if payload.get("projectId").is_some_and(|id| !id.is_string()) {
        return Err(wrong("string", "projectId"));
    }
    let project_id = non_blank(payload, "projectId")?.trim().to_owned();
    let expected = match payload.get("expectedWorkspaceRoot") {
        None | Some(Value::Null) => None,
        Some(Value::String(_)) => Some(
            non_blank(payload, "expectedWorkspaceRoot")?
                .trim()
                .to_owned(),
        ),
        Some(_) => return Err(wrong("string | null", "expectedWorkspaceRoot")),
    };
    let handle = Handle::current();
    let engine = &state.orchestrator.engine;
    let id = project_id.clone();
    let project = handle
        .block_on(engine.read(move |connection| {
            connection
                .query_row(
                    "SELECT workspace_root FROM projection_projects
                     WHERE project_id = ?1 AND deleted_at IS NULL",
                    [&id],
                    |row| row.get::<_, String>(0),
                )
                .optional()
        }))
        .map_err(|error| scan_error("read-projects", &error))?;
    let refused = |tag: &str| fail(json!({"_tag": tag, "projectId": project_id}));
    let Some(root) = project else {
        return Err(refused("AgentSessionImportProjectNotFoundError"));
    };
    if expected.is_some_and(|expected| comparable(&expected) != comparable(&root)) {
        return Err(refused("AgentSessionImportProjectChangedError"));
    }
    // Imports run in full access, except under an administrator's ceiling.
    let runtime_mode = match super::managed_policy::runtime_mode_ceiling() {
        None => "full-access".to_owned(),
        Some((_, ceiling)) => {
            let settings = state.host.settings.get();
            let mode = crate::mcp::tools::project::resolve_project_settings(
                &settings,
                &project_id,
                &Value::Null,
            )
            .default_runtime_mode;
            if crate::mcp::tools::access::runtime_mode_above(&mode, ceiling) {
                ceiling.to_owned()
            } else {
                mode
            }
        }
    };
    // The thread's project owns its transcripts: a linked worktree's import records the worktree.
    // A deleted thread's transcripts are read again.
    let id = project_id.clone();
    let (runtimes, completed) = handle
        .block_on(engine.read(move |connection| {
            let runtimes = runtimes(connection)?;
            let mut completed = Vec::new();
            for (thread, payload) in &runtimes {
                let imported = payload["importedTranscripts"].as_array();
                let Some(imported) = imported.filter(|list| !list.is_empty()) else {
                    continue;
                };
                if thread_row(connection, thread)?
                    .is_some_and(|row| row["projectId"] == id && row["deletedAt"].is_null())
                {
                    completed.extend(imported.iter().cloned());
                }
            }
            let payloads = runtimes.into_iter().map(|(_, payload)| payload).collect();
            Ok((payloads, completed))
        }))
        .map_err(|error| scan_error("read-projects", &error))?;
    let importer = Importer {
        state,
        handle: &handle,
        project_id: &project_id,
        root: &root,
        runtime_mode: &runtime_mode,
    };
    let scanner = scanner(state, runtimes);
    let mut held: HashSet<String> = HashSet::new();
    let (mut imported, mut skipped) = (0, 0);
    let mut recent = scanner.recent(&root, completed);
    while let Some(outcome) = recent.as_mut().and_then(scanner::Recent::next) {
        let thread_of = |record: &Value| {
            format!(
                "import:{}:{}",
                record["providerInstanceId"].as_str().unwrap_or_default(),
                record["providerSessionId"].as_str().unwrap_or_default()
            )
        };
        match outcome {
            Outcome::Skipped => skipped += 1,
            Outcome::AlreadyImported(record) => {
                held.insert(thread_of(&record));
            }
            Outcome::Duplicate(record) => {
                let thread_id = thread_of(&record);
                if held.contains(&thread_id) {
                    let _ = importer.record_transcript(&thread_id, &record);
                }
            }
            Outcome::Importable {
                source,
                instance,
                thread,
                record,
                worktree,
            } => {
                let session = Session {
                    thread_id: thread_of(&record),
                    source,
                    instance: &instance,
                    thread: &thread,
                    record: &record,
                    worktree: worktree.as_ref(),
                };
                match importer.import(&session) {
                    Ok(new) => {
                        held.insert(session.thread_id);
                        imported += u64::from(new);
                    }
                    Err(Missed::Skipped) => skipped += 1,
                    Err(Missed::Quiet) => {}
                }
            }
        }
    }
    Ok(success(
        json!({"importedCount": imported, "skippedCount": skipped}),
    ))
}

struct Session<'a> {
    thread_id: String,
    source: Source,
    instance: &'a str,
    thread: &'a Thread,
    record: &'a Value,
    worktree: Option<&'a Worktree>,
}

impl Session<'_> {
    /// Pi resumes by the path of its session file; its session id only names the thread.
    fn native_id(&self) -> &str {
        match self.source {
            Source::Pi => self.record["filePath"].as_str().unwrap_or_default(),
            _ => &self.thread.session_id,
        }
    }

    fn truncated(&self, at: &str) -> Option<Event> {
        let omitted = self.thread.omitted;
        if omitted == 0 {
            return None;
        }
        let id = format!("{PREFIX}:history-truncated:{}", self.thread_id);
        let were = if omitted == 1 {
            "message was"
        } else {
            "messages were"
        };
        let mut item = history_item(&id, &self.thread_id, 0, at);
        item["type"] = json!("system_notice");
        item["message"] = json!(format!(
            "{omitted} earlier {were} not imported. This thread keeps the first user message and the most recent history. The original session transcript is unchanged."
        ));
        Some(event(id, &self.thread_id, "turn-item.updated", at, item))
    }

    /// The run-less events of one message (`importedMessageEvents`).
    fn message(&self, index: usize) -> [Event; 2] {
        let message = &self.thread.messages[index];
        let (thread_id, at) = (&self.thread_id, message.created_at.as_str());
        let suffix = format!("{index:06}");
        let message_id = format!("{thread_id}:{suffix}");
        let item_id = format!("{PREFIX}:turn-item:{thread_id}:{suffix}");
        let user = message.role == transcript::Role::User;
        let mut item = history_item(&item_id, thread_id, index + 1, at);
        if user {
            item["createdBy"] = json!("user");
            item["creationSource"] = json!("server");
            item["type"] = json!("user_message");
            item["messageId"] = json!(message_id);
            item["inputIntent"] = json!("turn_start");
            item["text"] = json!(message.text);
            item["attachments"] = json!([]);
        } else {
            item["type"] = json!("assistant_message");
            item["messageId"] = json!(message_id);
            item["text"] = json!(message.text);
            item["streaming"] = json!(false);
        }
        let row = json!({
            "createdBy": if user { "user" } else { "agent" },
            "creationSource": "server",
            "id": message_id,
            "threadId": thread_id,
            "runId": null,
            "nodeId": null,
            "role": message.role.name(),
            "text": message.text,
            "attachments": [],
            "streaming": false,
            "createdAt": at,
            "updatedAt": at,
        });
        let row_id = format!("{PREFIX}:message:{thread_id}:{suffix}");
        [
            event(row_id, thread_id, "message.updated", at, row),
            event(item_id, thread_id, "turn-item.updated", at, item),
        ]
    }
}

fn event(id: String, thread_id: &str, kind: &'static str, at: &str, payload: Value) -> Event {
    let mut event = Event::new(thread_id, kind, at, payload);
    event.id = id;
    event
}

fn history_item(id: &str, thread_id: &str, ordinal: usize, at: &str) -> Value {
    json!({
        "id": id,
        "threadId": thread_id,
        "runId": null,
        "nodeId": null,
        "providerThreadId": null,
        "providerTurnId": null,
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": ordinal,
        "status": "completed",
        "title": null,
        "startedAt": at,
        "completedAt": at,
        "updatedAt": at,
    })
}

/// Import event ids name a message slot; a later revision of the slot needs its own.
fn renamed(events: Vec<Event>) -> Vec<Event> {
    events
        .into_iter()
        .map(|mut event| {
            event.id = ids::event();
            event
        })
        .collect()
}

struct Importer<'a> {
    state: &'a SharedState,
    handle: &'a Handle,
    project_id: &'a str,
    root: &'a str,
    runtime_mode: &'a str,
}

impl Importer<'_> {
    fn read<T: Send + 'static>(
        &self,
        read: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> rusqlite::Result<T> {
        self.handle
            .block_on(self.state.orchestrator.engine.read(read))
    }

    /// Whether the session gave a new thread; `false` when an existing one took its changes.
    fn import(&self, session: &Session<'_>) -> Result<bool, Missed> {
        static SESSION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(
                "(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$",
            )
            .expect("session id")
        });
        let thread_id = session.thread_id.clone();
        if session.source == Source::Claude && !SESSION.is_match(&session.thread.session_id) {
            eprintln!(
                "agent sessions: {} cannot be resumed",
                session.thread.session_id
            );
            return Err(Missed::Skipped);
        }
        let id = thread_id.clone();
        let existing = self.read(move |connection| thread_row(connection, &id))?;
        let engine = &self.state.orchestrator.engine;
        let Some(existing) = existing else {
            let written = self.write_new(self.creation(session), session)?;
            return self.finish(written, session);
        };
        if existing["projectId"] != self.project_id || existing["historyOrigin"] != "v1_import" {
            eprintln!("agent sessions: {thread_id} moved or holds other activity");
            return Err(Missed::Skipped);
        }
        let lock = engine.thread_lock(&thread_id);
        let guard = self.handle.block_on(lock.lock());
        if existing["deletedAt"].is_null() {
            self.catch_up(session, &existing)?;
            drop(guard);
            self.save_runtime(session)?;
            self.record_transcript(&thread_id, session.record)?;
            return Ok(false);
        }
        // A deleted thread comes back as its transcript alone: its purge ends first, then the
        // thread is created again in the tombstone.
        let id = thread_id.clone();
        self.handle.block_on(engine.write_raw(move |connection| {
            purge_deleted_thread(connection, &id, &now_iso())?;
            Ok(((), None))
        }))?;
        let id = thread_id;
        let kept = self.read(move |connection| thread_row(connection, &id))?;
        // The purge leaves a thread that a live fork still shows or that teardown still reads.
        let purged = kept.is_some_and(|kept| {
            !kept["deletedAt"].is_null() && kept["title"] == DELETED_THREAD_TITLE
        });
        if !purged {
            return Err(Missed::Skipped);
        }
        let written = self.write_new(renamed(self.creation(session)), session)?;
        drop(guard);
        self.finish(written, session)
    }

    fn finish(&self, written: bool, session: &Session<'_>) -> Result<bool, Missed> {
        if !written {
            return Err(Missed::Quiet);
        }
        self.save_runtime(session)?;
        self.record_transcript(&session.thread_id, session.record)?;
        Ok(true)
    }

    /// A transcript can grow after its import. A thread without runs holds only imported
    /// history, so it takes the changed messages.
    fn catch_up(&self, session: &Session<'_>, existing: &Value) -> Result<(), Missed> {
        let id = session.thread_id.clone();
        let (stored, runs) = self.read(move |connection| {
            let mut statement = connection.prepare(
                "WITH shown AS (
                   SELECT json_extract(payload_json, '$.messageId') AS message_id,
                          MIN(json_extract(payload_json, '$.ordinal')) AS ordinal
                   FROM orchestration_v2_projection_turn_items
                   WHERE thread_id = ?1
                     AND json_extract(payload_json, '$.type') IN ('user_message', 'assistant_message')
                   GROUP BY 1)
                 SELECT json_extract(message.payload_json, '$.role'),
                        json_extract(message.payload_json, '$.text')
                 FROM orchestration_v2_projection_messages AS message
                 LEFT JOIN shown ON shown.message_id = message.message_id
                 WHERE message.thread_id = ?1
                 ORDER BY shown.ordinal IS NULL, shown.ordinal, message.created_at, message.message_id",
            )?;
            let stored = statement
                .query_map([&id], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<(String, String)>>>()?;
            let runs = connection.query_row(
                "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_runs WHERE thread_id = ?1)",
                [&id],
                |row| row.get::<_, bool>(0),
            )?;
            Ok((stored, runs))
        })?;
        let messages = &session.thread.messages;
        let same = |index: usize| {
            stored.get(index).is_some_and(|(role, text)| {
                role == messages[index].role.name() && *text == messages[index].text
            })
        };
        let changed: Vec<usize> = (0..messages.len()).filter(|index| !same(*index)).collect();
        if changed.is_empty() && stored.len() == messages.len() {
            return Ok(());
        }
        if runs {
            // Turns run here shift positions, so only a message the thread lacks counts.
            let mut left: HashMap<(&str, &str), usize> = HashMap::new();
            for (role, text) in &stored {
                *left.entry((role, text)).or_default() += 1;
            }
            let holds_all = messages.iter().all(|message| {
                match left.get_mut(&(message.role.name(), message.text.as_str())) {
                    Some(count) if *count > 0 => {
                        *count -= 1;
                        true
                    }
                    _ => false,
                }
            });
            return Err(if holds_all {
                Missed::Quiet
            } else {
                Missed::Skipped
            });
        }
        if stored.len() > messages.len() {
            return Err(Missed::Skipped);
        }
        let created = existing["createdAt"].as_str().unwrap_or_default();
        let mut events: Vec<Event> = session.truncated(created).into_iter().collect();
        events.extend(changed.into_iter().flat_map(|index| session.message(index)));
        self.handle.block_on(
            self.state
                .orchestrator
                .engine
                .write(renamed(events), Vec::new()),
        )?;
        Ok(())
    }

    /// The events that make a settled thread of a session.
    fn creation(&self, session: &Session<'_>) -> Vec<Event> {
        let (thread, thread_id) = (session.thread, &session.thread_id);
        let (created, updated) = (thread.created_at.as_str(), thread.updated_at.as_str());
        let driver = session.source.driver();
        let native_id = session.native_id();
        let provider_thread = format!(
            "provider-thread:provider:{driver}:provider-instance:{}:native-thread:{}",
            ids::enc(session.instance),
            ids::enc(native_id)
        );
        let model = thread.model.as_deref().unwrap_or(match session.source {
            Source::Claude => "claude-opus-5-5",
            Source::Codex => "gpt-6.3-astra",
            Source::Pi => "default",
        });
        let title = match transcript::js_trim(&thread.title) {
            "" => "Untitled thread",
            _ => &thread.title,
        };
        let row = json!({
            "createdBy": "system",
            "creationSource": "server",
            "id": thread_id,
            "projectId": self.project_id,
            "title": title,
            "providerInstanceId": session.instance,
            "modelSelection": {"instanceId": session.instance, "model": model},
            "runtimeMode": self.runtime_mode,
            "interactionMode": "default",
            "branch": session.worktree.and_then(|worktree| worktree.branch.as_ref()),
            "worktreePath": session.worktree.map(|worktree| &worktree.path),
            "linkedPullRequest": null,
            "branchPullRequest": null,
            "activeProviderThreadId": provider_thread,
            "historyOrigin": "v1_import",
            "lineage": {
                "parentThreadId": null,
                "relationshipToParent": null,
                "rootThreadId": thread_id,
            },
            "forkedFrom": null,
            "createdAt": created,
            "updatedAt": updated,
            "archivedAt": null,
            "settledOverride": "settled",
            "settledAt": updated,
            "unsettledAt": null,
            "snoozedUntil": null,
            "snoozedAt": null,
            "pinnedAt": null,
            "pinOrderKey": null,
            "activeOrderKey": null,
            "lastVisitedAt": null,
            "deletedAt": null,
        });
        let native = json!({
            "id": provider_thread,
            "driver": driver,
            "providerInstanceId": session.instance,
            "providerSessionId": null,
            "appThreadId": thread_id,
            "ownerNodeId": null,
            "nativeThreadRef": {"driver": driver, "nativeId": native_id, "strength": "strong"},
            "nativeConversationHeadRef": null,
            "status": "idle",
            "firstRunOrdinal": null,
            "lastRunOrdinal": null,
            "handoffIds": [],
            "forkedFrom": null,
            "pendingBackgroundTasks": [],
            "createdAt": created,
            "updatedAt": updated,
        });
        let created_id = format!("{PREFIX}:thread:{thread_id}:created");
        let instance = Some(session.instance);
        let mut events =
            vec![event(created_id, thread_id, "thread.created", created, row).instance(instance)];
        events.extend(session.truncated(created));
        events.extend((0..thread.messages.len()).flat_map(|index| session.message(index)));
        let native_event = format!("{PREFIX}:provider-thread:{provider_thread}");
        events.push(
            event(
                native_event,
                thread_id,
                "provider-thread.updated",
                updated,
                native,
            )
            .driver(Some(driver))
            .instance(instance),
        );
        events
    }

    /// Writes a new thread, unless another one already runs the agent's session.
    fn write_new(&self, events: Vec<Event>, session: &Session<'_>) -> Result<bool, CommitError> {
        let owner = [
            session.source.driver().to_owned(),
            session.instance.to_owned(),
            session.thread_id.clone(),
            session.native_id().to_owned(),
        ];
        let free = move |connection: &Connection| {
            connection.query_row(
                "SELECT NOT EXISTS (
                   SELECT 1 FROM orchestration_v2_projection_provider_threads
                   WHERE driver = ?1 AND provider_instance_id = ?2 AND thread_id IS NOT ?3
                     AND json_extract(payload_json, '$.nativeThreadRef.nativeId') = ?4)",
                rusqlite::params_from_iter(owner),
                |row| row.get(0),
            )
        };
        self.handle
            .block_on(self.state.orchestrator.engine.write_if(free, events))
    }

    /// The runtime row a later scan reads the import from; one already there stays.
    fn save_runtime(&self, session: &Session<'_>) -> rusqlite::Result<()> {
        let cursor = match session.source {
            Source::Claude => {
                json!({"threadId": session.thread_id, "resume": session.thread.session_id})
            }
            _ => json!({"threadId": session.native_id()}),
        };
        let cwd = session
            .worktree
            .map_or(self.root, |worktree| &worktree.path);
        let row = [
            session.thread_id.clone(),
            session.source.driver().to_owned(),
            session.instance.to_owned(),
            self.runtime_mode.to_owned(),
            session.thread.updated_at.clone(),
            cursor.to_string(),
            json!({"cwd": cwd}).to_string(),
        ];
        self.write(move |connection| {
            connection.execute(
                "INSERT INTO provider_session_runtime (thread_id, provider_name,
                   provider_instance_id, adapter_key, runtime_mode, status, last_seen_at,
                   resume_cursor_json, runtime_payload_json)
                 VALUES (?1, ?2, ?3, ?2, ?4, 'stopped', ?5, ?6, ?7)
                 ON CONFLICT (thread_id) DO NOTHING",
                rusqlite::params_from_iter(row),
            )
        })
    }

    /// `recordImportedTranscript`: one record per file of an instance.
    fn record_transcript(&self, thread_id: &str, record: &Value) -> rusqlite::Result<()> {
        let (thread_id, record) = (thread_id.to_owned(), record.clone());
        self.write(move |connection| {
            let stored = connection
                .query_row(
                    "SELECT runtime_payload_json FROM provider_session_runtime WHERE thread_id = ?1",
                    [&thread_id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?;
            let Some(stored) = stored else {
                return Ok(0);
            };
            let mut payload = stored
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({}));
            let mut imported = match payload["importedTranscripts"].take() {
                Value::Array(list) => list,
                _ => Vec::new(),
            };
            imported.retain(|other| {
                other.is_object()
                    && (other["providerInstanceId"] != record["providerInstanceId"]
                        || other["filePath"] != record["filePath"])
            });
            imported.push(record);
            payload["importedTranscripts"] = json!(imported);
            connection.execute(
                "UPDATE provider_session_runtime SET runtime_payload_json = ?2 WHERE thread_id = ?1",
                params![thread_id, payload.to_string()],
            )
        })
    }

    fn write(
        &self,
        write: impl FnOnce(&Connection) -> rusqlite::Result<usize> + Send + 'static,
    ) -> rusqlite::Result<()> {
        let engine = &self.state.orchestrator.engine;
        self.handle
            .block_on(engine.write_raw(move |connection| Ok((write(connection)?, None))))
            .map(|_| ())
    }
}
