//! The orchestration service the RPC layer calls: launch a thread, dispatch a command, mutate
//! projects. Commands on one thread are serialized; their effects run on the worker.

use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use t3_protocol::commands::{Command, ThreadLaunch};

use super::commands;
use super::engine::{CommitError, Engine, OwnedCommand, Published, Refusal};
use super::thread::read_thread_snapshot;
use super::{ids, parse_payload, str_field, worker};
use crate::config::ServerConfig;
use crate::persistence::Db;
use crate::provider::Providers;
use crate::server_config::read_settings;
use crate::time::now_iso;

pub struct Orchestrator {
    pub engine: Arc<Engine>,
    pub providers: Arc<Providers>,
}

pub struct Launched {
    pub thread_id: String,
    pub projection: Value,
    pub resumed: bool,
    pub sequence: i64,
}

impl Orchestrator {
    pub fn new(db: Arc<Db>, config: ServerConfig) -> Arc<Self> {
        let engine = Arc::new(Engine::new(db, config));
        Arc::new(Self {
            providers: Arc::new(Providers::new(engine.clone())),
            engine,
        })
    }

    /// Retires work the previous process left mid-flight, then starts the effect worker.
    pub async fn start(self: &Arc<Self>) -> rusqlite::Result<()> {
        self.engine
            .write_raw(|connection| Ok((worker::recover(connection)?, None)))
            .await?;
        let orphaned = self.engine.read(worker::orphaned_run_events).await?;
        let mut by_thread: Vec<(String, Vec<super::sink::Event>)> = Vec::new();
        for event in orphaned {
            match by_thread.iter_mut().find(|(id, _)| *id == event.thread_id) {
                Some((_, events)) => events.push(event),
                None => by_thread.push((event.thread_id.clone(), vec![event])),
            }
        }
        for (thread_id, events) in by_thread {
            if let Err(error) = self.engine.write(events, Vec::new()).await {
                eprintln!("recovery of thread {thread_id} failed: {error}");
            }
        }
        tokio::spawn(worker::run(self.clone()));
        Ok(())
    }

    pub async fn shutdown(&self) {
        self.providers.shutdown().await;
    }

    fn settings(&self) -> Map<String, Value> {
        read_settings(&self.engine.config.settings_path())
    }

    /// `orchestration.launchThread`: commit the thread with its first run, answer with the
    /// projection, then prepare the workspace and release the run in the background.
    pub async fn launch(self: &Arc<Self>, launch: ThreadLaunch) -> Result<Launched, CommitError> {
        let thread_id = launch.thread_id.clone().unwrap_or_else(ids::uuid);
        let lock = self.engine.thread_lock(&thread_id);
        let guard = lock.clone().lock_owned().await;
        let message_id = launch
            .initial_message
            .as_ref()
            .and_then(|message| message.message_id.clone())
            .unwrap_or_else(ids::uuid);
        let settings = self.settings();
        let decided_thread = thread_id.clone();
        let launch_input = launch.clone();
        let created = self
            .engine
            .command(
                OwnedCommand {
                    command_id: launch.command_id.clone(),
                    command_type: "thread.create".into(),
                    thread_id: thread_id.clone(),
                },
                move |connection| {
                    commands::decide_launch(
                        connection,
                        &launch_input,
                        &decided_thread,
                        &message_id,
                        &settings,
                    )
                },
            )
            .await?;
        let resumed = self
            .engine
            .read({
                let command_id = launch.command_id.clone();
                move |connection| {
                    // A replayed launch already moved past its workspace step.
                    connection
                        .query_row(
                            "SELECT 1 FROM orchestration_command_receipts WHERE command_id = ?1",
                            [format!("{command_id}:workspace")],
                            |_| Ok(()),
                        )
                        .optional()
                        .map(|row| row.is_some())
                }
            })
            .await
            .map_err(CommitError::from)?;
        let read_id = thread_id.clone();
        let projection = self
            .engine
            .read(move |connection| {
                Ok(read_thread_snapshot(connection, &read_id).map(|s| s.projection))
            })
            .await
            .map_err(CommitError::from)?
            .map_err(|error| CommitError::Storage(error.to_string()))?;
        let orchestrator = self.clone();
        let release_thread = thread_id.clone();
        let command_id = launch.command_id.clone();
        tokio::spawn(async move {
            let _guard = guard;
            if let Err(error) = orchestrator
                .prepare_and_release(&release_thread, &command_id)
                .await
            {
                eprintln!("launch {command_id}: {error}");
            }
        });
        Ok(Launched {
            thread_id,
            projection,
            resumed,
            sequence: created,
        })
    }

    async fn prepare_and_release(
        &self,
        thread_id: &str,
        command_id: &str,
    ) -> Result<(), CommitError> {
        let workspace_thread = thread_id.to_owned();
        self.engine
            .command(
                OwnedCommand {
                    command_id: format!("{command_id}:workspace"),
                    command_type: "thread.metadata.update".into(),
                    thread_id: thread_id.to_owned(),
                },
                move |connection| commands::decide_workspace_ready(connection, &workspace_thread),
            )
            .await?;
        let settings = self.settings();
        let release_thread = thread_id.to_owned();
        let release_command = format!("{command_id}:release");
        let release_id = release_command.clone();
        self.engine
            .command(
                OwnedCommand {
                    command_id: release_command,
                    command_type: "prepared-run.release".into(),
                    thread_id: thread_id.to_owned(),
                },
                move |connection| {
                    commands::decide_release(connection, &release_thread, &release_id, &settings)
                },
            )
            .await?;
        Ok(())
    }

    /// `orchestration.dispatchCommand` for the commands this server decides.
    pub async fn dispatch(&self, command: Command) -> Result<i64, CommitError> {
        let (thread_id, command_type) = match &command {
            Command::MessageDispatch(c) => (c.thread_id.clone(), "message.dispatch"),
            Command::RuntimeRequestRespond(c) => (c.thread_id.clone(), "runtime-request.respond"),
            Command::RunInterrupt { thread_id, .. } => (thread_id.clone(), "run.interrupt"),
            Command::ThreadStop { thread_id, .. } => (thread_id.clone(), "thread.stop"),
            Command::ThreadCreate(c) => (c.thread_id.clone(), "thread.create"),
            Command::ThreadUserInputDismiss { thread_id, .. } => {
                (thread_id.clone(), "thread.user-input.dismiss")
            }
            Command::ThreadArchive { thread_id, .. } => (thread_id.clone(), "thread.archive"),
            Command::ThreadVisit { thread_id, .. } => (thread_id.clone(), "thread.visit"),
        };
        let lock = self.engine.thread_lock(&thread_id);
        let _guard = lock.lock().await;
        let owned = OwnedCommand {
            command_id: command.command_id().to_owned(),
            command_type: command_type.to_owned(),
            thread_id,
        };
        match command {
            Command::MessageDispatch(c) => {
                self.engine
                    .command(owned, move |connection| {
                        commands::decide_message_dispatch(connection, &c)
                    })
                    .await
            }
            Command::RuntimeRequestRespond(c) => {
                self.engine
                    .command(owned, move |connection| {
                        commands::decide_respond(connection, &c)
                    })
                    .await
            }
            Command::RunInterrupt {
                command_id,
                thread_id,
                run_id,
                reason,
                ..
            } => {
                self.engine
                    .command(owned, move |connection| {
                        commands::decide_interrupt(
                            connection,
                            &command_id,
                            &thread_id,
                            Some(&run_id),
                            reason.as_deref(),
                        )
                    })
                    .await
            }
            Command::ThreadStop {
                command_id,
                thread_id,
                reason,
            } => {
                self.engine
                    .command(owned, move |connection| {
                        commands::decide_interrupt(
                            connection,
                            &command_id,
                            &thread_id,
                            None,
                            reason.as_deref(),
                        )
                    })
                    .await
            }
            _ => Err(CommitError::Refused(Refusal(format!(
                "{command_type} is not supported by this server yet."
            )))),
        }
    }

    /// `projects.mutate` (`ProjectService.create/update/delete` → `ProjectCommands`).
    pub async fn mutate_project(&self, mutation: Value) -> Result<Value, String> {
        let kind = str_field(&mutation, "type").unwrap_or_default().to_owned();
        let project_id = str_field(&mutation, "projectId")
            .ok_or("projectId is required")?
            .to_owned();
        let command_id = str_field(&mutation, "commandId")
            .ok_or("commandId is required")?
            .to_owned();
        if kind == "project.create" {
            let root = str_field(&mutation, "workspaceRoot")
                .unwrap_or_default()
                .trim()
                .to_owned();
            if root.is_empty() {
                return Err("The workspace root is required.".into());
            }
            let path = std::path::Path::new(&root);
            if !path.is_dir() {
                if mutation["createWorkspaceRootIfMissing"] == json!(true) {
                    std::fs::create_dir_all(path).map_err(|e| e.to_string())?;
                } else {
                    return Err(format!("The project directory does not exist: {root}"));
                }
            }
        }
        let decided = mutation.clone();
        let project = self
            .engine
            .write_raw(move |connection| {
                let outcome =
                    commit_project(connection, &kind, &command_id, &project_id, &decided)?;
                let published = match &outcome {
                    Ok((Some(sequence), _)) => Some(Published::Project {
                        sequence: *sequence,
                        project_id: project_id.clone(),
                    }),
                    _ => None,
                };
                let project = match outcome {
                    Ok(_) => read_project(connection, &project_id)?.map(Ok),
                    Err(message) => Some(Err(message)),
                };
                Ok((project, published))
            })
            .await
            .map_err(|error| error.to_string())?;
        project.unwrap_or_else(|| {
            Err("The accepted project command did not produce a project row.".into())
        })
    }
}

/// What `projects.mutate` tells the client about refusals other than an invalid or non-empty
/// project (`ws.ts`).
const FAILED: &str = "Failed to mutate project.";

/// Plans and commits one project command; `Ok(None)` replays an earlier receipt.
fn commit_project(
    connection: &Connection,
    kind: &str,
    command_id: &str,
    project_id: &str,
    mutation: &Value,
) -> rusqlite::Result<Result<(Option<i64>, ()), String>> {
    let command_type = match kind {
        "project.create" => "project.create",
        "project.update" => "project.meta.update",
        "project.delete" => "project.delete",
        other => return Ok(Err(format!("Unknown project mutation {other}."))),
    };
    let existing: Option<(String, String, String)> = connection
        .query_row(
            "SELECT aggregate_kind, aggregate_id, status FROM orchestration_command_receipts
             WHERE command_id = ?1",
            [command_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    if let Some((aggregate_kind, aggregate_id, status)) = existing {
        if aggregate_kind != "project" || aggregate_id != project_id {
            return Ok(Err(FAILED.into()));
        }
        return Ok(if status == "accepted" {
            Ok((None, ()))
        } else {
            Err(FAILED.into())
        });
    }
    let row = read_project_row(connection, project_id)?;
    let active = row.as_ref().filter(|row| row["deletedAt"].is_null());
    let now = now_iso();
    let (event_type, payload) = match command_type {
        "project.create" => {
            if row.is_some() {
                return Ok(Err(format!(
                    "Project '{project_id}' already exists and cannot be created twice."
                )));
            }
            let root = str_field(mutation, "workspaceRoot")
                .unwrap_or_default()
                .trim()
                .to_owned();
            let owner: Option<String> = connection
                .query_row(
                    "SELECT project_id FROM projection_projects
                     WHERE workspace_root = ?1 AND deleted_at IS NULL",
                    [&root],
                    |row| row.get(0),
                )
                .optional()?;
            if owner.is_some() {
                return Ok(Err(FAILED.into()));
            }
            let mut payload = json!({
                "projectId": project_id,
                "title": str_field(mutation, "title").unwrap_or_default().trim(),
                "workspaceRoot": root,
                "defaultModelSelection": mutation.get("defaultModelSelection").cloned().unwrap_or(Value::Null),
                "faviconPath": null,
                "projectIcon": null,
                "scripts": mutation.get("scripts").cloned().unwrap_or_else(|| json!([])),
            });
            if let Some(folders) = mutation["trackedFolders"]
                .as_array()
                .filter(|f| !f.is_empty())
            {
                payload["trackedFolders"] = json!(folders);
            }
            payload["createdAt"] = json!(now);
            payload["updatedAt"] = json!(now);
            ("project.created", payload)
        }
        "project.meta.update" => {
            let Some(active) = active else {
                return Ok(Err(FAILED.into()));
            };
            let mut payload = Map::new();
            payload.insert("projectId".into(), json!(project_id));
            for key in [
                "title",
                "workspaceRoot",
                "defaultModelSelection",
                "defaultThreadEnvMode",
                "autoPull",
                "faviconPath",
                "projectIcon",
                "scripts",
                "trackedFolders",
            ] {
                if let Some(value) = mutation.get(key) {
                    if key == "workspaceRoot" && value == &active["workspaceRoot"] {
                        continue;
                    }
                    payload.insert(key.into(), value.clone());
                }
            }
            if let Some(pinned) = mutation["pinned"].as_bool() {
                let at = if pinned {
                    active["pinnedAt"].as_str().unwrap_or(&now).to_owned()
                } else {
                    String::new()
                };
                payload.insert(
                    "pinnedAt".into(),
                    if pinned { json!(at) } else { Value::Null },
                );
            }
            if let Some(archived) = mutation["archived"].as_bool() {
                let at = active["archivedAt"].as_str().unwrap_or(&now).to_owned();
                payload.insert(
                    "archivedAt".into(),
                    if archived { json!(at) } else { Value::Null },
                );
            }
            payload.insert("updatedAt".into(), json!(now));
            ("project.meta-updated", Value::Object(payload))
        }
        _ => {
            if active.is_none() {
                return Ok(Err(FAILED.into()));
            }
            let threads: i64 = connection.query_row(
                "SELECT COUNT(*) FROM orchestration_v2_projection_threads
                 WHERE project_id = ?1 AND deleted_at IS NULL",
                [project_id],
                |row| row.get(0),
            )?;
            if threads > 0 {
                // `ProjectNotEmptyError`; deleting a project's threads with it (`force`) is not
                // ported.
                return Ok(Err(format!("Project {project_id} is not empty.")));
            }
            (
                "project.deleted",
                json!({"projectId": project_id, "deletedAt": now}),
            )
        }
    };
    connection.execute(
        "INSERT INTO orchestration_command_receipts (command_id, aggregate_kind, aggregate_id,
           command_type, accepted_at, result_sequence, status, error)
         VALUES (?1, 'project', ?2, ?3, ?4, 0, 'accepted', NULL)",
        params![command_id, project_id, command_type, now],
    )?;
    let sequence: i64 = connection.query_row(
        "INSERT INTO orchestration_events (event_id, aggregate_kind, stream_id, stream_version,
           event_type, occurred_at, command_id, causation_event_id, correlation_id, actor_kind,
           payload_json, metadata_json, application_event_version)
         VALUES (?1, 'project', ?2,
           COALESCE((SELECT stream_version + 1 FROM orchestration_events
                     WHERE aggregate_kind = 'project' AND stream_id = ?2
                     ORDER BY stream_version DESC LIMIT 1), 0),
           ?3, ?4, ?5, NULL, ?5, 'client', ?6, '{}', 2)
         RETURNING sequence",
        params![
            ids::event(),
            project_id,
            event_type,
            now,
            command_id,
            payload.to_string()
        ],
        |row| row.get(0),
    )?;
    apply_project(connection, event_type, &payload, row)?;
    connection.execute(
        "UPDATE orchestration_command_receipts SET result_sequence = ?2 WHERE command_id = ?1",
        params![command_id, sequence],
    )?;
    Ok(Ok((Some(sequence), ())))
}

/// `ProjectStore.apply`.
fn apply_project(
    connection: &Connection,
    event_type: &str,
    payload: &Value,
    existing: Option<Value>,
) -> rusqlite::Result<()> {
    let row = match (event_type, existing) {
        ("project.created", _) => json!({
            "projectId": payload["projectId"],
            "title": payload["title"],
            "hasCustomTitle": false,
            "workspaceRoot": payload["workspaceRoot"],
            "defaultModelSelection": payload["defaultModelSelection"],
            "defaultThreadEnvMode": payload.get("defaultThreadEnvMode").cloned().unwrap_or(Value::Null),
            "autoPull": false,
            "faviconPath": payload.get("faviconPath").cloned().unwrap_or(Value::Null),
            "projectIcon": payload.get("projectIcon").cloned().unwrap_or(Value::Null),
            "scripts": payload["scripts"],
            "trackedFolders": payload.get("trackedFolders").cloned().unwrap_or_else(|| json!([])),
            "pinnedAt": null,
            "archivedAt": null,
            "createdAt": payload["createdAt"],
            "updatedAt": payload["updatedAt"],
            "deletedAt": null,
        }),
        (_, None) => return Ok(()),
        ("project.deleted", Some(mut row)) => {
            row["deletedAt"] = payload["deletedAt"].clone();
            row["updatedAt"] = payload["deletedAt"].clone();
            row
        }
        (_, Some(mut row)) => {
            if let Value::Object(fields) = payload {
                for (key, value) in fields {
                    if key == "projectId" {
                        continue;
                    }
                    row[key.as_str()] = value.clone();
                    if key == "title" {
                        row["hasCustomTitle"] = json!(true);
                    }
                }
            }
            row
        }
    };
    let json_text = |key: &str| -> Option<String> {
        match &row[key] {
            Value::Null => None,
            value => Some(value.to_string()),
        }
    };
    let text = |key: &str| row[key].as_str().map(str::to_owned);
    connection.execute(
        "INSERT INTO projection_projects (project_id, title, has_custom_title, workspace_root,
           default_model_selection_json, default_thread_env_mode, auto_pull, favicon_path,
           project_icon_json, scripts_json, tracked_folders_json, pinned_at, archived_at,
           created_at, updated_at, deleted_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
         ON CONFLICT (project_id) DO UPDATE SET
           title = CASE WHEN projection_projects.has_custom_title = 1 AND excluded.has_custom_title = 0
             THEN projection_projects.title ELSE excluded.title END,
           has_custom_title = MAX(projection_projects.has_custom_title, excluded.has_custom_title),
           workspace_root = excluded.workspace_root,
           default_model_selection_json = excluded.default_model_selection_json,
           default_thread_env_mode = excluded.default_thread_env_mode,
           auto_pull = excluded.auto_pull, favicon_path = excluded.favicon_path,
           project_icon_json = excluded.project_icon_json, scripts_json = excluded.scripts_json,
           tracked_folders_json = excluded.tracked_folders_json, pinned_at = excluded.pinned_at,
           archived_at = excluded.archived_at, created_at = excluded.created_at,
           updated_at = excluded.updated_at, deleted_at = excluded.deleted_at",
        params![
            text("projectId"),
            text("title"),
            i64::from(row["hasCustomTitle"] == json!(true)),
            text("workspaceRoot"),
            json_text("defaultModelSelection"),
            text("defaultThreadEnvMode"),
            i64::from(row["autoPull"] == json!(true)),
            text("faviconPath"),
            json_text("projectIcon"),
            row["scripts"].to_string(),
            row["trackedFolders"].to_string(),
            text("pinnedAt"),
            text("archivedAt"),
            text("createdAt"),
            text("updatedAt"),
            text("deletedAt"),
        ],
    )?;
    Ok(())
}

fn read_project_row(connection: &Connection, project_id: &str) -> rusqlite::Result<Option<Value>> {
    connection
        .query_row(
            "SELECT title, has_custom_title, workspace_root, default_model_selection_json,
               default_thread_env_mode, auto_pull, favicon_path, project_icon_json, scripts_json,
               tracked_folders_json, pinned_at, archived_at, created_at, updated_at, deleted_at
             FROM projection_projects WHERE project_id = ?1",
            [project_id],
            |row| {
                let parsed = |index: usize| -> rusqlite::Result<Value> {
                    Ok(match row.get::<_, Option<String>>(index)? {
                        Some(text) => parse_payload(&text)?,
                        None => Value::Null,
                    })
                };
                Ok(json!({
                    "projectId": project_id,
                    "title": row.get::<_, String>(0)?,
                    "hasCustomTitle": row.get::<_, i64>(1)? != 0,
                    "workspaceRoot": row.get::<_, String>(2)?,
                    "defaultModelSelection": parsed(3)?,
                    "defaultThreadEnvMode": row.get::<_, Option<String>>(4)?,
                    "autoPull": row.get::<_, i64>(5)? != 0,
                    "faviconPath": row.get::<_, Option<String>>(6)?,
                    "projectIcon": parsed(7)?,
                    "scripts": parsed(8)?,
                    "trackedFolders": parsed(9)?,
                    "pinnedAt": row.get::<_, Option<String>>(10)?,
                    "archivedAt": row.get::<_, Option<String>>(11)?,
                    "createdAt": row.get::<_, String>(12)?,
                    "updatedAt": row.get::<_, String>(13)?,
                    "deletedAt": row.get::<_, Option<String>>(14)?,
                }))
            },
        )
        .optional()
}

/// `ProjectService.hydrate`: the `Project` a mutation answers with.
fn read_project(connection: &Connection, project_id: &str) -> rusqlite::Result<Option<Value>> {
    Ok(read_project_row(connection, project_id)?.map(|row| {
        json!({
            "id": project_id,
            "title": row["title"],
            "workspaceRoot": row["workspaceRoot"],
            "repositoryIdentity": null,
            "faviconPath": row["faviconPath"],
            "projectIcon": row["projectIcon"],
            "defaultModelSelection": row["defaultModelSelection"],
            "defaultThreadEnvMode": row["defaultThreadEnvMode"],
            "autoPull": row["autoPull"],
            "scripts": row["scripts"],
            "trackedFolders": row["trackedFolders"],
            "pinnedAt": row["pinnedAt"],
            "archivedAt": row["archivedAt"],
            "createdAt": row["createdAt"],
            "updatedAt": row["updatedAt"],
            "deletedAt": row["deletedAt"],
        })
    }))
}
