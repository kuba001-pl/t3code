//! `t3_worktree_handoff` (`WorktreeMcpService.handoff`): moves the calling thread into a new
//! worktree on a new branch, optionally queueing a prompt that resumes it there.

use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};

use serde_json::{Value, json};

use super::project::{project_row, resolve_project_settings};
use super::{access, ok};
use crate::SharedState;
use crate::mcp::{Caller, ToolResult};
use crate::orchestration::engine::Engine;
use crate::orchestration::str_field;
use crate::vcs::push::{HOOKS, HookPolicy};
use crate::vcs::{refs, worktree as git};
use crate::workspace::task_folder_create::{self, Request, Start, Unwatched};
use crate::workspace::task_folders::{Asker, ProjectCommands};

/// Threads with a handoff underway: two at once would create two worktrees and orphan one.
static IN_FLIGHT: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

fn worktree_failure(code: &str, message: &str) -> Value {
    json!({"_tag": "WorktreeMcpFailure", "code": code, "message": message})
}

fn operation_failed(prefix: &str, error: &impl std::fmt::Display) -> Value {
    worktree_failure("operation_failed", &format!("{prefix}: {error}"))
}

struct GitMessage(String);

impl std::fmt::Display for GitMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn git_message(error: &crate::vcs::driver::GitCommandError) -> GitMessage {
    GitMessage(error.message())
}

/// `loadThread`: the caller's live thread.
async fn load_thread(state: &SharedState, thread_id: &str) -> Result<Value, Value> {
    let not_found = || {
        worktree_failure(
            "thread_not_found",
            &format!("Thread '{thread_id}' was not found."),
        )
    };
    access::shell(state, thread_id)
        .await
        .map_err(|_| {
            worktree_failure(
                "operation_failed",
                &format!(
                    "Unable to read thread {thread_id}: The operation could not be completed."
                ),
            )
        })?
        .ok_or_else(not_found)
}

pub async fn handoff(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    super::worktree::require_thread_caller(caller, "This tool")?;
    access::writing_caller(state, caller).await?;
    super::worktree::require_worktree_capability(caller)?;
    let thread_id = caller
        .thread
        .as_ref()
        .map(|t| t.thread_id.clone())
        .unwrap_or_default();
    if !IN_FLIGHT
        .lock()
        .expect("handoffs")
        .insert(thread_id.clone())
    {
        return Err(worktree_failure(
            "handoff_in_progress",
            &format!("A worktree handoff is already in progress for thread '{thread_id}'."),
        ));
    }
    let result = perform(state, caller, &thread_id, args).await;
    IN_FLIGHT.lock().expect("handoffs").remove(&thread_id);
    result
}

#[allow(clippy::too_many_lines)]
async fn perform(
    state: &SharedState,
    caller: &Caller,
    thread_id: &str,
    args: &Value,
) -> ToolResult {
    let already_in_worktree = |path: &str| {
        worktree_failure(
            "already_in_worktree",
            &format!("Thread '{thread_id}' is already attached to worktree '{path}'."),
        )
    };
    let thread = load_thread(state, thread_id).await?;
    if let Some(path) = str_field(&thread, "worktreePath") {
        return Err(already_in_worktree(path));
    }
    if !thread["archivedAt"].is_null() {
        return Err(worktree_failure(
            "invalid_request",
            &format!("Thread '{thread_id}' is archived and cannot be handed off to a worktree."),
        ));
    }
    let project_id = str_field(&thread, "projectId")
        .unwrap_or_default()
        .to_owned();
    let project = project_row(state, &project_id).await?.ok_or_else(|| {
        worktree_failure(
            "project_not_found",
            &format!("Project '{project_id}' was not found for thread '{thread_id}'."),
        )
    })?;
    let project_cwd = str_field(&project, "workspaceRoot")
        .unwrap_or_default()
        .to_owned();
    let engine = &state.orchestrator.engine;
    let asker = Asker::Agent {
        thread: thread_id.to_owned(),
        owner: thread_id.to_owned(),
    };
    // A project that tracks repositories moves into a task folder: its own folder, which need not
    // be a repository, and a worktree of each tracked one.
    let folder_plan = task_folder_create::plan(engine, &project_id, None)
        .await
        .map_err(|error| {
            operation_failed("Unable to read the project's repositories", &error.detail)
        })?;
    if let Some(plan) = &folder_plan {
        plan.require_some_repository()
            .map_err(|error| worktree_failure("invalid_request", &error.detail))?;
    }
    let project_is_repository = folder_plan
        .as_ref()
        .is_none_or(|plan| plan.project_is_repository);
    let local = crate::vcs::status::local_status(&project_cwd, false)
        .await
        .map_err(|e| operation_failed("Unable to read git status", &git_message(&e)))?;
    if project_is_repository && local["isRepo"] != true {
        return Err(worktree_failure(
            "invalid_request",
            &format!("Project workspace '{project_cwd}' is not a git repository."),
        ));
    }
    let branch = str_field(args, "branch").unwrap_or_default().to_owned();
    let branches = if project_is_repository {
        git::list_local_branch_names(&project_cwd)
            .await
            .map_err(|e| operation_failed("Unable to list branches", &git_message(&e)))?
    } else {
        Vec::new()
    };
    if branches.contains(&branch) {
        let checkout = refs::list_refs(&json!({
            "cwd": project_cwd,
            "query": branch,
            "refKind": "local",
        }))
        .await
        .ok()
        .and_then(|result| {
            result["refs"].as_array().and_then(|refs| {
                refs.iter()
                    .find(|r| str_field(r, "name") == Some(&branch) && r["isRemote"] != true)
                    .and_then(|r| str_field(r, "worktreePath").map(str::to_owned))
            })
        });
        let (at, and_worktree) = match &checkout {
            Some(path) => (
                format!(" and is checked out at '{path}'"),
                " and its worktree",
            ),
            None => (String::new(), ""),
        };
        return Err(worktree_failure(
            "invalid_request",
            &format!(
                "Branch '{branch}' already exists{at}. Choose a different branch name, or delete the existing branch{and_worktree} first."
            ),
        ));
    }
    let base_ref = match str_field(args, "baseRef") {
        Some(base) => base.to_owned(),
        // Each repository starts from its own default branch.
        None if !project_is_repository => "HEAD".to_owned(),
        None => match str_field(&local, "refName") {
            Some(name) => name.to_owned(),
            None => {
                return Err(worktree_failure(
                    "invalid_request",
                    "Could not determine the current branch of the project workspace (detached HEAD?). Pass baseRef explicitly.",
                ));
            }
        },
    };
    let start_from_origin = match args.get("startFromOrigin").and_then(Value::as_bool) {
        Some(start) => start,
        None => {
            let settings = state.host.settings.get();
            resolve_project_settings(&settings, &project_id, &project)
                .new_worktrees_start_from_origin
        }
    };
    let mut worktree_base = base_ref.clone();
    let mut base_ref_name = base_ref.clone();
    let mut started_from_origin = false;
    if start_from_origin && project_is_repository {
        let fetch_failed = |e: crate::vcs::driver::GitCommandError| {
            operation_failed(
                &format!("Unable to fetch the remote base of '{base_ref}'"),
                &git_message(&e),
            )
        };
        let fetching = async {
            match git::resolve_worktree_base_remote(&project_cwd, &base_ref).await? {
                Some(remote) => git::fetch_worktree_base_commit(&project_cwd, &remote).await,
                None => Ok(None),
            }
        };
        let fetched = with_hooks(engine, &asker, fetching)
            .await
            .map_err(fetch_failed)?;
        if let Some(fetched) = fetched {
            worktree_base = fetched.commit_sha;
            base_ref_name = format!("refs/remotes/{}", fetched.remote_ref_name);
            started_from_origin = true;
        }
    }
    let uuid = uuid::Uuid::new_v4();
    let session = caller
        .thread
        .as_ref()
        .map(|t| super::threads::uri_component(&t.provider_session_id))
        .unwrap_or_default();
    let command_id = format!("command:mcp:{session}:worktree-handoff:{uuid}");
    let continuation_message_id = format!("message:mcp:{session}:worktree-continuation:{uuid}");

    let start = Start {
        ref_name: worktree_base,
        base_ref_name,
    };
    let mut left_out = None;
    let made = match &folder_plan {
        None => {
            with_hooks(
                engine,
                &asker,
                single_worktree(state, &project_cwd, start, &branch),
            )
            .await?
        }
        Some(plan) => {
            let request = Request {
                plan,
                branch: &branch,
                project_start: start,
                base_branch: str_field(args, "baseRef"),
                start_from_origin,
                asker: &asker,
                progress: None,
            };
            let created = with_hooks(
                engine,
                &asker,
                task_folder_create::create(engine, request, &Unwatched),
            )
            .await
            .map_err(|error| operation_failed("Unable to create the worktree", &error.detail))?;
            // A layout command is handed the branch name, not the fetched commit.
            started_from_origin = !created.laid_out_by_project
                && (started_from_origin || created.repositories_from_origin);
            left_out = task_folder_create::left_out_detail(&created.left_out);
            Worktree {
                path: created.folder.project_path,
                branch: created.branch,
                task_folder: Some(created.folder.root),
            }
        }
    };
    let (worktree_path, ref_name) = (made.path.clone(), made.branch.clone());

    let bound = bind(
        state,
        thread_id,
        &command_id,
        &continuation_message_id,
        &ref_name,
        &worktree_path,
        args,
    )
    .await;
    if let Err(error) = bound {
        with_hooks(engine, &asker, discard(engine, &asker, &project_cwd, &made)).await;
        return Err(error);
    }
    let continuation = if args.get("continuationPrompt").is_none() {
        json!({"status": "skipped"})
    } else {
        let id = command_id.clone();
        let started = state
            .read(move |connection| {
                let mut statement = connection.prepare(
                    "SELECT payload_json FROM orchestration_v2_events
                     WHERE command_id = ?1 AND event_type = 'run.created'",
                )?;
                let rows = statement.query_map([&id], |row| row.get::<_, String>(0))?;
                let mut started = false;
                for text in rows {
                    let payload: Value = serde_json::from_str(&text?).unwrap_or_default();
                    started |= payload["status"] != "queued";
                }
                Ok(started)
            })
            .await
            .unwrap_or(false);
        json!({"status": "scheduled", "delivery": if started { "started" } else { "queued" }})
    };
    crate::vcs::broadcaster::get().refresh_in_background(&worktree_path);

    let mut setup_script = json!({"status": "skipped"});
    let permission = if args.get("runSetupScript") == Some(&json!(false)) {
        None
    } else {
        Some(asker.now(engine).await)
    };
    if permission == Some(ProjectCommands::Permitted) {
        setup_script = run_setup_script(
            state,
            thread_id,
            &project_id,
            &project,
            &project_cwd,
            &worktree_path,
            asker,
        )
        .await;
    }
    let mut note = if continuation["status"] == "scheduled" {
        "Handoff recorded. Changing the workspace detaches this provider session, so the current turn ends shortly after this call; the queued continuation prompt then starts the next turn inside the worktree with the conversation preserved. The worktree is not removed automatically when the thread is deleted.".to_owned()
    } else {
        "Handoff recorded. Changing the workspace detaches this provider session, so the current turn ends shortly after this call; the conversation continues inside the worktree when the thread receives its next message. Pass continuationPrompt to resume automatically. The worktree is not removed automatically when the thread is deleted.".to_owned()
    };
    if permission == Some(ProjectCommands::AgentBelowFullAccess) {
        note.push_str(
            " Project setup scripts do not run for a handoff from a thread below Full access.",
        );
    }
    if let Some(detail) = left_out {
        note.push(' ');
        note.push_str(&detail);
    }
    ok(json!({
        "worktreePath": worktree_path,
        "branch": ref_name,
        "baseRef": base_ref,
        "startedFromOrigin": started_from_origin,
        "setupScript": setup_script,
        "continuation": continuation,
        "note": note,
    }))
}

struct Worktree {
    path: String,
    branch: String,
    /// The root of the task folder it belongs to.
    task_folder: Option<String>,
}

/// `withRepositoryHooksNow`: the repository's hooks are its own code, so below Full access Git
/// starts none of them.
async fn with_hooks<T>(engine: &Engine, asker: &Asker, work: impl Future<Output = T>) -> T {
    if asker.now(engine).await == ProjectCommands::Permitted {
        work.await
    } else {
        HOOKS.scope(HookPolicy::None, work).await
    }
}

async fn single_worktree(
    state: &SharedState,
    cwd: &str,
    start: Start,
    branch: &str,
) -> Result<Worktree, Value> {
    let directory = crate::workspace::known::worktrees_directory(state);
    let submodules = crate::vcs::worktree_submodules(state, cwd).await;
    let request = json!({
        "cwd": cwd,
        "refName": start.ref_name,
        "newRefName": branch,
        "baseRefName": start.base_ref_name,
        "path": null,
    });
    let created = refs::create_worktree_with(&request, &directory, None, submodules.as_deref())
        .await
        .map_err(|e| operation_failed("Unable to create the worktree", &git_message(&e)))?;
    let text = |key: &str| {
        str_field(&created["worktree"], key)
            .unwrap_or_default()
            .to_owned()
    };
    Ok(Worktree {
        path: text("path"),
        branch: text("refName"),
        task_folder: None,
    })
}

/// `removeCreatedWorktree`.
async fn discard(engine: &Engine, asker: &Asker, project_cwd: &str, made: &Worktree) {
    let removed = match &made.task_folder {
        Some(root) => task_folder_create::discard(engine, root, Some(&made.branch), asker).await,
        None => async {
            refs::remove_worktree(project_cwd, &made.path, true).await?;
            git::delete_local_branch(project_cwd, &made.branch, true).await
        }
        .await
        .map_err(|error| error.message()),
    };
    if let Err(error) = removed {
        eprintln!("could not remove the worktree {}: {error}", made.path);
    }
}

/// `recheckAndBind`: points the thread at the worktree unless a concurrent binding landed.
async fn bind(
    state: &SharedState,
    thread_id: &str,
    command_id: &str,
    continuation_message_id: &str,
    ref_name: &str,
    worktree_path: &str,
    args: &Value,
) -> Result<(), Value> {
    let recheck = load_thread(state, thread_id).await?;
    if let Some(path) = str_field(&recheck, "worktreePath") {
        return Err(worktree_failure(
            "already_in_worktree",
            &format!("Thread '{thread_id}' is already attached to worktree '{path}'."),
        ));
    }
    if !recheck["archivedAt"].is_null() {
        return Err(worktree_failure(
            "invalid_request",
            &format!(
                "Thread '{thread_id}' was archived while the worktree was being created; the handoff was rolled back."
            ),
        ));
    }
    let mut command = json!({
        "type": "thread.metadata.update",
        "commandId": command_id,
        "threadId": thread_id,
        "branch": ref_name,
        "worktreePath": worktree_path,
        "expectedWorktreePath": null,
    });
    if let Some(text) = args.get("continuationPrompt") {
        command["continuation"] = json!({"messageId": continuation_message_id, "text": text});
    }
    state
        .orchestrator
        .dispatch_json(command)
        .await
        .map(|_| ())
        .map_err(|_| {
            worktree_failure(
                "operation_failed",
                &format!(
                    "Unable to re-point the thread at the worktree: Failed to dispatch orchestration command thread.metadata.update ({command_id})."
                ),
            )
        })
}

/// `ProjectSetupScriptRunner.runForThread` for the new worktree, its failure reported.
async fn run_setup_script(
    state: &SharedState,
    thread_id: &str,
    project_id: &str,
    project: &Value,
    project_cwd: &str,
    worktree_path: &str,
    asker: Asker,
) -> Value {
    let owner = thread_id.to_owned();
    let fenced = state
        .read(move |connection| {
            crate::orchestration::setup_script::started_by_fenced_link(connection, &owner)
        })
        .await;
    match fenced {
        Ok(false) => {}
        Ok(true) => return json!({"status": "skipped"}),
        Err(error) => return json!({"status": "failed", "detail": error.to_string()}),
    }
    let settings = state.host.settings.get();
    let scripts = crate::orchestration::setup_script::resolve_scripts(
        &settings,
        project_id,
        &project["scripts"],
    );
    let Some(script) = crate::orchestration::setup_script::setup_script(&scripts) else {
        return json!({"status": "no-script"});
    };
    match crate::orchestration::setup_script::start(
        thread_id,
        project_cwd,
        worktree_path,
        &script,
        None,
        Some(crate::orchestration::setup_script::Gate {
            engine: state.orchestrator.engine.clone(),
            asker,
        }),
    )
    .await
    {
        Ok(started) => json!({
            "status": "started",
            "scriptName": started.name,
            "terminalId": started.terminal_id,
        }),
        Err(detail) => {
            eprintln!(
                "worktree handoff setup script failed for {thread_id} in {worktree_path}: {detail}"
            );
            json!({"status": "failed", "detail": detail})
        }
    }
}
