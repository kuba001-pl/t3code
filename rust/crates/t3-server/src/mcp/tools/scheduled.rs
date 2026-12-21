//! `schedule_task`, `list_scheduled_tasks`, `delete_scheduled_task` (`OrchestratorMcpService`
//! `scheduleTask` / `updateScheduledTask` / `listScheduledTasks` / `deleteScheduledTask`) and
//! `run_scheduled_task_now` (the thread toolkit's handler).

use serde_json::{Map, Value, json};
use unicode_segmentation::UnicodeSegmentation as _;

use super::access::{self, Context};
use super::modes::{first_line_title, resolve_interaction_mode, resolve_runtime_mode};
use super::{failure, ok};
use crate::SharedState;
use crate::mcp::{Caller, ToolResult};
use crate::orchestration::str_field;
use crate::scheduled_tasks::{self as tasks, thread_mode};

fn invalid(message: &str) -> Value {
    failure("invalid_request", message)
}

/// `scheduledTaskSummary`.
fn summary(task: &Value, with_prompt: bool, may_run: bool) -> Value {
    let mut out = Map::new();
    out.insert("scheduledTaskId".into(), task["id"].clone());
    out.insert("title".into(), task["title"].clone());
    if with_prompt {
        out.insert("prompt".into(), task["prompt"].clone());
    }
    out.insert("enabled".into(), task["enabled"].clone());
    out.insert("projectId".into(), task["projectId"].clone());
    out.insert("boundThreadId".into(), task["threadId"].clone());
    out.insert(
        "freshSession".into(),
        json!(thread_mode(task) == "fresh_session"),
    );
    out.insert("schedule".into(), task["schedule"].clone());
    out.insert("nextRunAt".into(), task["nextRunAt"].clone());
    out.insert("lastRunStatus".into(), task["lastRunStatus"].clone());
    let blocked = task.get("blockedByPolicy").filter(|b| b.is_string());
    if may_run
        && blocked.is_none()
        && let Some(url) = task["webhook"]["url"].as_str()
    {
        out.insert("webhookUrl".into(), json!(url));
    }
    if let Some(webhook) = task.get("webhook").filter(|w| w.is_object()) {
        out.insert(
            "webhookSignature".into(),
            json!(if webhook["hasSecret"] == true {
                "set"
            } else {
                "none"
            }),
        );
    }
    if let Some(blocked) = blocked {
        out.insert("blockedByPolicy".into(), blocked.clone());
    }
    Value::Object(out)
}

/// `promptTitle`: the prompt's first line, cut to 80 UTF-16 units between graphemes.
fn prompt_title(prompt: &str) -> String {
    let line = prompt
        .split(['\r', '\n', '\u{2028}', '\u{2029}'])
        .next()
        .unwrap_or_default()
        .trim();
    if line.encode_utf16().count() <= 80 {
        return line.to_owned();
    }
    let mut title = String::new();
    let mut units = 0;
    for grapheme in line.graphemes(true) {
        let length = grapheme.encode_utf16().count();
        if units + length > 80 {
            break;
        }
        units += length;
        title.push_str(grapheme);
    }
    title
}

/// The OpenCode form: a schedule sent as JSON text.
fn schedule_arg(args: &Value) -> Option<Value> {
    match args.get("schedule") {
        Some(Value::String(text)) => serde_json::from_str(text).ok(),
        Some(value) if !value.is_null() => Some(value.clone()),
        _ => None,
    }
}

async fn service_caller(state: &SharedState, caller: &Caller) -> Result<Context, Value> {
    access::require_orchestration(caller)?;
    access::load_caller(state, caller).await
}

/// `assertLiveCallerForOtherProject`.
fn live_for_other_project(
    caller: &Caller,
    context: &Context,
    project_id: &str,
) -> Result<(), Value> {
    match &context.shell {
        Some(shell) if shell["projectId"] != project_id => {
            access::assert_live_caller(caller, context)
        }
        _ => Ok(()),
    }
}

fn unavailable_list(error: &tasks::TaskError, what: &str) -> Value {
    failure("orchestration_error", &format!("{what}: {}", error.message))
}

/// `scheduledTaskRunModes`: the task's own modes, and its bound thread's.
async fn run_modes(state: &SharedState, task: &Value) -> Result<Vec<(String, String)>, Value> {
    let mut modes = vec![(
        str_field(task, "runtimeMode")
            .unwrap_or_default()
            .to_owned(),
        str_field(task, "interactionMode")
            .unwrap_or_default()
            .to_owned(),
    )];
    if let Some(thread) = str_field(task, "threadId")
        && let Some(shell) = access::shell(state, thread).await?
    {
        modes.push((
            str_field(&shell, "runtimeMode")
                .unwrap_or_default()
                .to_owned(),
            str_field(&shell, "interactionMode")
                .unwrap_or_default()
                .to_owned(),
        ));
    }
    Ok(modes)
}

/// `requireScheduledTaskWithinLimits`.
async fn require_within_limits(
    state: &SharedState,
    task: &Value,
    context: &Context,
) -> Result<(), Value> {
    for (runtime, interaction) in run_modes(state, task).await? {
        resolve_runtime_mode(&context.limits.runtime_mode, Some(&runtime), None)?;
        resolve_interaction_mode(&context.limits.interaction_mode, Some(&interaction))?;
    }
    Ok(())
}

/// `loadScheduledTask`: a task the caller may change.
async fn load_task(state: &SharedState, id: &str, context: &Context) -> Result<Value, Value> {
    let list = tasks::list(state)
        .await
        .map_err(|e| unavailable_list(&e, "Could not load scheduled task"))?;
    let Some(task) = list["tasks"]
        .as_array()
        .and_then(|all| all.iter().find(|t| t["id"] == id))
        .cloned()
    else {
        return Err(failure(
            "task_not_found",
            &format!("Scheduled task {id} was not found."),
        ));
    };
    require_within_limits(state, &task, context).await?;
    Ok(task)
}

async fn git_ok(cwd: &str, args: &[&str]) -> bool {
    tokio::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .is_ok_and(|status| status.success())
}

/// `resolveScheduledTaskBaseRef`: the remote's default branch, else main or master.
async fn base_ref(cwd: &str) -> String {
    let conventional = ["main", "master"];
    if let Ok(remote) = crate::vcs::worktree::resolve_primary_remote_name(cwd).await {
        let default = crate::vcs::driver::resolve_default_branch_name(cwd, &remote, &[]).await;
        let branches: Vec<String> = default
            .into_iter()
            .chain(conventional.iter().map(|b| (*b).to_owned()))
            .collect();
        for branch in branches {
            if git_ok(
                cwd,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("refs/remotes/{remote}/{branch}^{{commit}}"),
                ],
            )
            .await
            {
                return format!("{remote}/{branch}");
            }
        }
    }
    for branch in conventional {
        if git_ok(
            cwd,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}^{{commit}}"),
            ],
        )
        .await
        {
            return branch.to_owned();
        }
    }
    "main".into()
}

/// `scheduledTaskWorkspaceStrategy`: a bound task runs in its thread; others in a fresh worktree.
async fn workspace_strategy(
    state: &SharedState,
    bound: bool,
    project_id: &str,
) -> Result<Value, Value> {
    if bound {
        return Ok(json!({"type": "root"}));
    }
    let project = super::project::project_row(state, project_id)
        .await?
        .ok_or_else(|| invalid(&format!("Project {project_id} was not found.")))?;
    let root = str_field(&project, "workspaceRoot")
        .unwrap_or_default()
        .to_owned();
    Ok(json!({"type": "worktree", "baseRef": base_ref(&root).await, "startFromOrigin": true}))
}

fn bind_refusal(context: &Context) -> Value {
    invalid(if context.shell.is_none() {
        "bindToCurrentThread needs an agent running inside a T3 thread."
    } else {
        "bindToCurrentThread binds to this thread, which belongs to a different project."
    })
}

/// `schedule_task`: creates a task, or updates one when `scheduledTaskId` is given.
pub async fn schedule(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    match str_field(args, "scheduledTaskId") {
        None => create(state, caller, args).await,
        Some(id) => update(state, caller, id, args).await,
    }
}

async fn create(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    // `startsThreads`, refused for linked callers (none reach this server).
    access::writing_caller(state, caller).await?;
    let (Some(prompt), Some(schedule)) = (str_field(args, "prompt"), schedule_arg(args)) else {
        return Err(invalid(
            "A new scheduled task needs `prompt` and `schedule`.",
        ));
    };
    let context = service_caller(state, caller).await?;
    let project_id = match (str_field(args, "projectId"), &context.shell) {
        (Some(project), _) => project.to_owned(),
        (None, Some(shell)) => str_field(shell, "projectId").unwrap_or_default().to_owned(),
        (None, None) => {
            return Err(failure(
                "target_required",
                "Pass projectId: this MCP client is not running inside a T3 thread.",
            ));
        }
    };
    live_for_other_project(caller, &context, &project_id)?;
    let project = super::project::project_row(state, &project_id)
        .await?
        .ok_or_else(|| invalid(&format!("Project {project_id} was not found.")))?;
    let in_project = context
        .shell
        .as_ref()
        .is_some_and(|shell| shell["projectId"] == project_id.as_str());
    let bind = args["bindToCurrentThread"].as_bool().unwrap_or(in_project);
    if bind && !in_project {
        return Err(bind_refusal(&context));
    }
    let model_selection = match &context.shell {
        Some(shell) => shell["modelSelection"].clone(),
        None => {
            let settings = crate::server_config::read_settings(&state.config.settings_path());
            let resolved =
                super::project::resolve_project_settings(&settings, &project_id, &project);
            if resolved.default_model_selection.is_null() {
                return Err(invalid(&format!(
                    "Project {project_id} has no default model, so this caller cannot pick one for it."
                )));
            }
            resolved.default_model_selection
        }
    };
    let derived = prompt_title(prompt);
    let title = first_line_title(str_field(args, "title")).unwrap_or_else(|| {
        if derived.is_empty() {
            "Scheduled task".into()
        } else {
            derived
        }
    });
    let command_id = str_field(args, "clientRequestId")
        .map(|key| super::delegate::stable_command_id(caller, key, "schedule-task"));
    let thread_id = context
        .shell
        .as_ref()
        .filter(|_| bind)
        .map(|shell| shell["id"].clone())
        .unwrap_or(Value::Null);
    let mut input = Map::new();
    input.insert("title".into(), json!(title));
    input.insert("prompt".into(), json!(prompt));
    input.insert(
        "enabled".into(),
        json!(args["enabled"].as_bool().unwrap_or(true)),
    );
    input.insert("schedule".into(), schedule);
    input.insert("projectId".into(), json!(project_id));
    input.insert("threadId".into(), thread_id);
    input.insert(
        "threadMode".into(),
        json!(if args["freshSession"] == true {
            "fresh_session"
        } else if bind {
            "continue"
        } else {
            "new_thread"
        }),
    );
    input.insert(
        "workspaceStrategy".into(),
        workspace_strategy(state, bind, &project_id).await?,
    );
    input.insert("modelSelection".into(), model_selection);
    input.insert("runtimeMode".into(), json!(context.limits.runtime_mode));
    input.insert(
        "interactionMode".into(),
        json!(context.limits.interaction_mode),
    );
    input.insert("createdBy".into(), json!("agent"));
    input.insert("creationSource".into(), json!("mcp"));
    if let Some(command) = &command_id {
        input.insert("commandId".into(), json!(command));
        let replayed_id = tasks::task_id_for_command(command);
        let list = tasks::list(state)
            .await
            .map_err(|e| unavailable_list(&e, "Could not load scheduled task"))?;
        if let Some(replayed) = list["tasks"]
            .as_array()
            .and_then(|all| all.iter().find(|t| t["id"] == replayed_id.as_str()))
        {
            require_within_limits(state, replayed, &context).await?;
        }
    }
    let task = tasks::upsert(state, &Value::Object(input))
        .await
        .map_err(|e| {
            failure(
                "orchestration_error",
                &format!("Could not schedule task: {}", e.message),
            )
        })?;
    // `summarizeScheduledTask`: only a caller that may start the task's runs gets its URL.
    let may_run = access::refuse_read_only_client(caller).is_ok()
        && access::assert_live_caller(caller, &context).is_ok()
        && require_within_limits(state, &task, &context).await.is_ok();
    ok(summary(&task, true, may_run))
}

async fn update(state: &SharedState, caller: &Caller, id: &str, args: &Value) -> ToolResult {
    // `writes`: an orchestrating, live caller.
    access::refuse_read_only_client(caller)?;
    let context = access::read_caller(state, caller).await?;
    access::assert_live_caller(caller, &context)?;
    let existing = load_task(state, id, &context).await?;
    let project_id = str_field(&existing, "projectId")
        .unwrap_or_default()
        .to_owned();
    live_for_other_project(caller, &context, &project_id)?;
    let in_project = context
        .shell
        .as_ref()
        .is_some_and(|shell| shell["projectId"] == project_id.as_str());
    let bind = args["bindToCurrentThread"].as_bool();
    let fresh = args["freshSession"].as_bool();
    if bind == Some(true) && !in_project {
        return Err(bind_refusal(&context));
    }
    if bind == Some(false) && fresh == Some(true) && !existing["threadId"].is_null() {
        return Err(invalid(
            "To move this task to a new thread with fresh sessions, first unbind it with bindToCurrentThread: false, then set freshSession: true in a second call.",
        ));
    }
    let thread_id = match bind {
        None => existing["threadId"].clone(),
        Some(true) => context
            .shell
            .as_ref()
            .map_or(Value::Null, |shell| shell["id"].clone()),
        Some(false) => Value::Null,
    };
    let workspace = if thread_id.is_null() == existing["threadId"].is_null() {
        existing["workspaceStrategy"].clone()
    } else {
        workspace_strategy(state, !thread_id.is_null(), &project_id).await?
    };
    let stored_mode = thread_mode(&existing);
    let mode = if fresh.is_none() && bind.is_none() {
        stored_mode.to_owned()
    } else if fresh.unwrap_or(bind != Some(false) && stored_mode == "fresh_session") {
        "fresh_session".into()
    } else if thread_id.is_null() && (bind == Some(false) || stored_mode == "new_thread") {
        "new_thread".into()
    } else {
        "continue".into()
    };
    let mut input = Map::new();
    input.insert("id".into(), existing["id"].clone());
    input.insert("requireExisting".into(), json!(true));
    input.insert(
        "title".into(),
        first_line_title(str_field(args, "title"))
            .map_or_else(|| existing["title"].clone(), |t| json!(t)),
    );
    input.insert(
        "prompt".into(),
        args.get("prompt")
            .filter(|p| p.is_string())
            .cloned()
            .unwrap_or_else(|| existing["prompt"].clone()),
    );
    input.insert(
        "enabled".into(),
        args.get("enabled")
            .filter(|e| e.is_boolean())
            .cloned()
            .unwrap_or_else(|| existing["enabled"].clone()),
    );
    input.insert(
        "schedule".into(),
        schedule_arg(args).unwrap_or_else(|| existing["schedule"].clone()),
    );
    input.insert("projectId".into(), json!(project_id));
    input.insert("threadId".into(), thread_id);
    input.insert("threadMode".into(), json!(mode));
    input.insert("workspaceStrategy".into(), workspace);
    for key in [
        "modelSelection",
        "runtimeMode",
        "interactionMode",
        "createdBy",
        "creationSource",
    ] {
        input.insert(key.into(), existing[key].clone());
    }
    let task = tasks::upsert(state, &Value::Object(input))
        .await
        .map_err(|e| {
            failure(
                "orchestration_error",
                &format!("Could not update scheduled task: {}", e.message),
            )
        })?;
    ok(summary(&task, true, false))
}

/// `list_scheduled_tasks`.
pub async fn list(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let context = service_caller(state, caller).await?;
    let project_id = str_field(args, "projectId").map(str::to_owned).or_else(|| {
        context
            .shell
            .as_ref()
            .and_then(|s| str_field(s, "projectId").map(str::to_owned))
    });
    let id = str_field(args, "scheduledTaskId");
    let list = tasks::list(state)
        .await
        .map_err(|e| unavailable_list(&e, "Could not list scheduled tasks"))?;
    let rows: Vec<Value> = list["tasks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|task| {
            project_id
                .as_deref()
                .is_none_or(|project| task["projectId"] == project)
                && id.is_none_or(|id| task["id"] == id)
        })
        .map(|task| summary(task, id.is_some(), false))
        .collect();
    ok(json!({"tasks": rows}))
}

/// `delete_scheduled_task`.
pub async fn delete(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    access::refuse_read_only_client(caller)?;
    let context = access::read_caller(state, caller).await?;
    access::assert_live_caller(caller, &context)?;
    let id = str_field(args, "scheduledTaskId").unwrap_or_default();
    let existing = load_task(state, id, &context).await?;
    live_for_other_project(
        caller,
        &context,
        str_field(&existing, "projectId").unwrap_or_default(),
    )?;
    tasks::delete(state, id).await.map_err(|e| {
        failure(
            "orchestration_error",
            &format!("Could not delete scheduled task: {}", e.message),
        )
    })?;
    ok(json!({"scheduledTaskId": existing["id"], "deleted": true}))
}

/// `run_scheduled_task_now` (`writesEnvironment`).
pub async fn run_now(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    super::writes::environment_writer(state, caller).await?;
    let id = str_field(args, "taskId").unwrap_or_default();
    let list = tasks::list(state)
        .await
        .map_err(|_| access::unavailable())?;
    if !list["tasks"]
        .as_array()
        .is_some_and(|all| all.iter().any(|t| t["id"] == id))
    {
        return Err(invalid("The scheduled task was not found."));
    }
    let report = tasks::run_now(state, id)
        .await
        .map_err(|e| failure("orchestration_error", &e.message))?;
    let mut out = Map::new();
    out.insert("taskId".into(), report.task["id"].clone());
    out.insert("threadId".into(), json!(report.thread_id));
    if let Some(thread) = &report.thread_id {
        out.insert(
            "link".into(),
            json!(access::caller_thread_link(state, caller, thread, None)),
        );
    }
    for key in ["lastRunStatus", "lastRunError", "runCount", "nextRunAt"] {
        out.insert(key.into(), report.task[key].clone());
    }
    ok(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_titles_take_the_first_line() {
        assert_eq!(prompt_title("  Check CI \nthen more"), "Check CI");
        assert_eq!(prompt_title(&"a".repeat(90)).len(), 80);
    }
}
