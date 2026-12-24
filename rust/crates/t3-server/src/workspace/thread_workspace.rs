//! `ThreadWorkspaceService.ts`: moving a thread to another folder or project, and turning a No
//! project thread's folder into a project.

use std::path::Path;

use rusqlite::Connection;
use serde_json::{Map, Value, json};

use super::paths;
use super::projects::{ensure_scratch, folder_for_thread, project_by_root, scratch_root};
use super::wire::{platform_defect, tagged_defect};
use crate::SharedState;
use crate::mcp::tools::project_write::{create_project, is_scratch_project, update_project};
use crate::orchestration::engine::CommitError;
use crate::orchestration::mutations::{self, MoveBlocker};
use crate::orchestration::runtime::{ProjectFailure, read_project_row};
use crate::orchestration::shell::{Location, read_thread_shells};

/// `ThreadWorkspaceError`, as `ws.ts` wraps it.
struct Failure {
    reason: String,
    cause: Option<Value>,
}

impl Failure {
    fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            cause: None,
        }
    }

    fn because(reason: impl Into<String>, cause: Value) -> Self {
        Self {
            reason: reason.into(),
            cause: Some(cause),
        }
    }

    fn to_wire(&self) -> Value {
        json!({
            "_tag": "OrchestrationDispatchCommandError",
            "message": self.reason,
            "cause": tagged_defect("ThreadWorkspaceError", &*self.reason, self.cause.clone()),
        })
    }

    fn project(fallback: &str, project_id: &str, failure: &ProjectFailure) -> Self {
        Self {
            reason: match failure {
                ProjectFailure::Invalid(detail) => detail.clone(),
                _ => fallback.to_owned(),
            },
            cause: failure.cause(project_id),
        }
    }

    /// The orchestrator's own refusals are written for users; other failures are not.
    fn dispatch(
        fallback: &str,
        own_words: bool,
        kind: &str,
        id: &str,
        error: &CommitError,
    ) -> Self {
        let refused = match error {
            CommitError::Refused(refusal) => Some(refusal.0.clone()),
            _ => None,
        };
        Self::because(
            match &refused {
                Some(message) if own_words => message.clone(),
                _ => fallback.to_owned(),
            },
            tagged_defect(
                "OrchestratorDispatchError",
                format!("Failed to dispatch orchestration command {kind} ({id})."),
                refused.map(Value::String),
            ),
        )
    }
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

fn real_path(path: &str) -> String {
    std::fs::canonicalize(path).map_or_else(
        |_| path.to_owned(),
        |real| real.to_string_lossy().into_owned(),
    )
}

async fn read_thread(state: &SharedState, thread_id: &str) -> Option<Value> {
    let id = thread_id.to_owned();
    state
        .read(move |connection| Ok(mutations::load_thread(connection, &id).ok()))
        .await
        .ok()
        .flatten()
}

async fn read_project(state: &SharedState, project_id: &str) -> Option<Value> {
    super::folder_sync::sync(&state.orchestrator.engine, project_id);
    let id = project_id.to_owned();
    state
        .read(move |connection| read_project_row(connection, &id))
        .await
        .ok()
        .flatten()
        .filter(|row| row["deletedAt"].is_null())
}

/// Every undeleted thread's shell, active ones first.
fn all_shells(connection: &Connection) -> rusqlite::Result<Vec<Value>> {
    let mut shells = read_thread_shells(connection, Location::Active)?;
    shells.extend(read_thread_shells(connection, Location::Archive)?);
    Ok(shells)
}

async fn move_blocker(
    state: &SharedState,
    thread_id: &str,
    captures_only: bool,
) -> Result<Option<MoveBlocker>, ()> {
    let id = thread_id.to_owned();
    state
        .read(move |connection| {
            Ok(if captures_only {
                mutations::unsettled_capture(connection, &id)
                    .map(|pending| pending.then_some(MoveBlocker::CheckpointCapture))
            } else {
                mutations::workspace_move_blocker(connection, &id)
            })
        })
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
}

/// `threads.moveWorkspace`.
pub async fn move_workspace(
    state: &SharedState,
    thread_id: &str,
    target: &Value,
) -> Result<Value, Value> {
    // Node locks per thread; moves are rare, so one lock covers them all.
    static MOVES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let (state, thread_id, target) = (state.clone(), thread_id.to_owned(), target.clone());
    // A client that disconnects half-way must not leave the scheduled tasks behind.
    tokio::spawn(async move {
        let _guard = MOVES.lock().await;
        move_locked(&state, &thread_id, &target)
            .await
            .map_err(|failure| failure.to_wire())
    })
    .await
    .unwrap_or_else(|_| Err(Failure::new("Could not change the thread's workspace.").to_wire()))
}

async fn move_locked(
    state: &SharedState,
    thread_id: &str,
    target: &Value,
) -> Result<Value, Failure> {
    let thread = read_thread(state, thread_id)
        .await
        .filter(|thread| thread["deletedAt"].is_null() && thread["archivedAt"].is_null())
        .ok_or_else(|| Failure::new("Thread is unavailable."))?;
    if thread["lineage"]["relationshipToParent"] == "subagent"
        || matches!(
            thread["handoff"]["state"].as_str(),
            Some("pending" | "departing" | "departed")
        )
    {
        return Err(Failure::new("This thread cannot change workspace."));
    }
    let blocker = move_blocker(state, thread_id, false)
        .await
        .map_err(|()| Failure::new("Could not read the thread's activity."))?;
    if let Some(blocker) = blocker {
        return Err(Failure::new(blocker.message()));
    }
    let kind = text(target, "type");
    let project_id = match kind {
        "scratch" => {
            let ensured = ensure_scratch(state).await.map_err(|error| {
                Failure::because("Could not open No project.", error["cause"].clone())
            })?;
            text(&ensured, "projectId").to_owned()
        }
        "project" => text(target, "projectId").to_owned(),
        _ => text(&thread, "projectId").to_owned(),
    };
    let project = read_project(state, &project_id)
        .await
        .filter(|project| project["archivedAt"].is_null())
        .ok_or_else(|| Failure::new("The destination project is unavailable."))?;
    let is_scratch = is_scratch_project(state, &project_id).await;
    let directory = matches!(kind, "directory" | "project-directory")
        .then(|| paths::expand_home(text(target, "path").trim()));
    if directory
        .as_ref()
        .is_some_and(|path| !paths::is_absolute(path))
    {
        return Err(Failure::new(
            "Enter an absolute path on the thread's machine.",
        ));
    }
    let worktree = &thread["worktreePath"];
    let worktree_path = match (kind, directory) {
        ("project-directory", Some(path)) => {
            if is_scratch || !worktree.is_null() {
                return Err(Failure::new(
                    "This thread does not use the project directory.",
                ));
            }
            return repair_project(state, thread_id, &project, &path).await;
        }
        (_, Some(path)) => Some(
            std::fs::canonicalize(&path)
                .map(|real| real.to_string_lossy().into_owned())
                .map_err(|error| {
                    Failure::because(
                        format!("The destination directory is unavailable: {path}"),
                        platform_defect(&error, "realPath", "lstat", &path),
                    )
                })?,
        ),
        _ if is_scratch => {
            let kept = match worktree.as_str() {
                Some(existing) if text(&thread, "projectId") == project_id => {
                    match std::fs::metadata(existing) {
                        Ok(found) => found.is_dir().then(|| existing.to_owned()),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                        Err(error) => {
                            return Err(Failure::because(
                                format!("Could not check the thread's folder: {existing}"),
                                platform_defect(&error, "stat", "stat", existing),
                            ));
                        }
                    }
                }
                _ => None,
            };
            match kept {
                Some(existing) => Some(existing),
                None => Some(
                    folder_for_thread(&state.db, &project_id, thread_id, text(&thread, "title"))
                        .ok()
                        .flatten()
                        .ok_or_else(|| Failure::new("Could not create a No project folder."))?,
                ),
            }
        }
        _ => None,
    };
    let command_id = format!("thread-workspace-move:{}", uuid::Uuid::new_v4());
    let cwd = worktree_path
        .clone()
        .unwrap_or_else(|| text(&project, "workspaceRoot").to_owned());
    state
        .orchestrator
        .dispatch_server_json(json!({
            "type": "thread.workspace.move",
            "commandId": command_id,
            "threadId": thread_id,
            "projectId": project_id,
            "worktreePath": worktree_path,
            "expectedProjectId": thread["projectId"],
            "expectedWorktreePath": thread["worktreePath"],
        }))
        .await
        .map_err(|error| {
            Failure::dispatch(
                "Could not change the thread's workspace.",
                true,
                "thread.workspace.move",
                &command_id,
                &error,
            )
        })?;
    crate::scheduled_tasks::move_thread_tasks(state, vec![thread_id.to_owned()], &project_id)
        .await
        .map_err(|_| {
            Failure::new(
                "The thread moved, but its scheduled tasks could not be updated. Retry the move.",
            )
        })?;
    Ok(json!({"projectId": project_id, "cwd": cwd}))
}

/// Points a project whose folder went missing at its new place, once nothing in it is working.
async fn repair_project(
    state: &SharedState,
    thread_id: &str,
    project: &Value,
    path: &str,
) -> Result<Value, Failure> {
    let project_id = text(project, "projectId").to_owned();
    let id = project_id.clone();
    let rooted: Vec<Value> = state
        .read(move |connection| {
            Ok(all_shells(connection)?
                .into_iter()
                .filter(|shell| {
                    shell["projectId"] == id.as_str()
                        && shell["worktreePath"].is_null()
                        && shell["lineage"]["relationshipToParent"] != "subagent"
                })
                .collect())
        })
        .await
        .map_err(|_| Failure::new("Could not read the project's threads."))?;
    for candidate in &rooted {
        if candidate["id"] == thread_id {
            continue;
        }
        let title = text(candidate, "title");
        // A capture can still read the project's tracked folders after its thread is archived.
        let blocker = move_blocker(
            state,
            text(candidate, "id"),
            !candidate["archivedAt"].is_null(),
        )
        .await
        .map_err(|()| Failure::new(format!("Could not read \"{title}\".")))?;
        match blocker {
            Some(MoveBlocker::UnfinishedWork) => {
                return Err(Failure::new(format!(
                    "\"{title}\" is still working in this project. Finish or stop it first."
                )));
            }
            Some(MoveBlocker::CheckpointCapture) => {
                return Err(Failure::new(format!(
                    "\"{title}\" is still saving a checkpoint. Try again after it finishes."
                )));
            }
            None => {}
        }
    }
    let mut input = Map::new();
    input.insert(
        "commandId".into(),
        json!(format!("repair-project-directory:{}", uuid::Uuid::new_v4())),
    );
    input.insert("projectId".into(), json!(project_id));
    input.insert("workspaceRoot".into(), json!(path));
    input.insert(
        "expectedMissingWorkspaceRoot".into(),
        project["workspaceRoot"].clone(),
    );
    let repaired = update_project(state, &input).await.map_err(|failure| {
        Failure::project(
            "Could not change the project folder.",
            &project_id,
            &failure,
        )
    })?;
    for candidate in rooted
        .iter()
        .filter(|candidate| candidate["archivedAt"].is_null())
    {
        let detached = state
            .orchestrator
            .dispatch_server_json(json!({
                "type": "thread.workspace.move",
                "commandId": format!("repair-project-directory-session:{}", uuid::Uuid::new_v4()),
                "threadId": candidate["id"],
                "projectId": project_id,
                "worktreePath": null,
                "expectedProjectId": project_id,
                "expectedWorktreePath": null,
            }))
            .await;
        if let Err(error) = detached {
            eprintln!(
                "thread-workspace.repair-session-detach-failed {}: {error}",
                text(candidate, "id")
            );
        }
    }
    Ok(json!({"projectId": project_id, "cwd": repaired["workspaceRoot"]}))
}

/// `projects.createFromThread` (`promote`): the thread's folder becomes a project, and every
/// thread working in it moves along. Running it again finishes a partial move.
pub async fn promote(state: &SharedState, thread_id: &str) -> Result<Value, Value> {
    let (state, thread_id) = (state.clone(), thread_id.to_owned());
    tokio::spawn(async move {
        promote_inner(&state, &thread_id)
            .await
            .map_err(|failure| failure.to_wire())
    })
    .await
    .unwrap_or_else(|_| Err(Failure::new("Could not create the project.").to_wire()))
}

async fn promote_inner(state: &SharedState, thread_id: &str) -> Result<Value, Failure> {
    let thread = read_thread(state, thread_id)
        .await
        .filter(|thread| thread["deletedAt"].is_null())
        .ok_or_else(|| Failure::new("Thread not found."))?;
    let project_id = text(&thread, "projectId").to_owned();
    let project = read_project(state, &project_id).await;
    let folder = thread["worktreePath"].as_str().map_or_else(
        || {
            project
                .as_ref()
                .map(|project| text(project, "workspaceRoot").to_owned())
        },
        |path| Some(path.to_owned()),
    );
    let root = scratch_root(&state.db);
    let is_scratch = root.is_some() && is_scratch_project(state, &project_id).await;
    // A thread already rooted at its folder is a partial earlier promotion; finish it.
    let already = !is_scratch
        && project
            .as_ref()
            .is_some_and(|project| project["workspaceRoot"].as_str() == folder.as_deref());
    let folder = folder
        .zip(root)
        .filter(|(folder, root)| {
            real_path(&paths::dirname(folder)) == real_path(root) && (is_scratch || already)
        })
        .map(|(folder, _)| folder)
        .ok_or_else(|| {
            Failure::new("Only a No project thread with its own folder can become a project.")
        })?;
    let shared = folder.clone();
    let in_folder: Vec<Value> = state
        .read(move |connection| {
            Ok(all_shells(connection)?
                .into_iter()
                .filter(|shell| shell["worktreePath"] == shared.as_str())
                .collect())
        })
        .await
        .map_err(|_| Failure::new("Could not read the threads in this folder."))?;
    let mut moving: Vec<(String, String)> = Vec::new();
    if is_scratch {
        moving.push((thread_id.to_owned(), text(&thread, "title").to_owned()));
    }
    for candidate in &in_folder {
        let id = text(candidate, "id");
        if !moving.iter().any(|(known, _)| known == id)
            && is_scratch_project(state, text(candidate, "projectId")).await
        {
            moving.push((id.to_owned(), text(candidate, "title").to_owned()));
        }
    }
    for (id, title) in &moving {
        let read = id.clone();
        let unfinished = state
            .read(move |connection| Ok(mutations::unfinished_work(connection, &read)))
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or_else(|| Failure::new(format!("Could not read \"{title}\".")))?;
        if unfinished {
            return Err(Failure::new(format!(
                "\"{title}\" is still working. Finish or stop it first."
            )));
        }
    }
    let project_id = bootstrap(state, text(&thread, "title"), &folder).await?;
    crate::scheduled_tasks::move_thread_tasks(
        state,
        moving.iter().map(|(id, _)| id.clone()).collect(),
        &project_id,
    )
    .await
    .map_err(|_| Failure::new("Could not move the thread's scheduled tasks."))?;
    for (id, title) in &moving {
        let command_id = format!("scratch-promotion:{}", uuid::Uuid::new_v4());
        state
            .orchestrator
            .dispatch_server_json(json!({
                "type": "thread.project.adopt-folder",
                "commandId": command_id,
                "threadId": id,
                "projectId": project_id,
            }))
            .await
            .map_err(|error| {
                Failure::dispatch(
                    &format!("Could not move \"{title}\". Try again."),
                    false,
                    "thread.project.adopt-folder",
                    &command_id,
                    &error,
                )
            })?;
    }
    Ok(json!({"projectId": project_id}))
}

/// `ProjectService.bootstrap`: the project that already owns the folder, or a new one.
async fn bootstrap(state: &SharedState, title: &str, folder: &str) -> Result<String, Failure> {
    let root = if Path::new(folder).is_absolute() {
        paths::resolve(&[folder])
    } else {
        folder.to_owned()
    };
    if let Some(existing) = project_by_root(state, &root).await {
        return Ok(existing);
    }
    let id = uuid::Uuid::new_v4().to_string();
    let mut input = Map::new();
    input.insert(
        "commandId".into(),
        json!(format!("scratch-promotion-project:{id}")),
    );
    input.insert("projectId".into(), json!(id));
    input.insert("title".into(), json!(title));
    input.insert("workspaceRoot".into(), json!(folder));
    match create_project(state, &input).await {
        Ok(_) => Ok(id),
        Err(ProjectFailure::Conflict { owner, .. }) => Ok(owner),
        Err(failure) => Err(Failure {
            reason: "Could not create the project.".into(),
            cause: failure.cause(&id),
        }),
    }
}
