//! The worktree reads (`toolkits/worktree/handlers.ts`, `WorktreeMcpService.ts`):
//! `t3_worktree_list` and `t3_worktree_status`.

use serde_json::{Value, json};

use super::project::{project_row, resolve_project_settings};
use super::{access, failure, ok};
use crate::SharedState;
use crate::mcp::{Caller, ToolResult};
use crate::orchestration::str_field;
use crate::server_config;

pub(super) fn require_worktree_capability(caller: &Caller) -> Result<(), Value> {
    if caller.has_capability("worktree") {
        Ok(())
    } else {
        Err(failure(
            "capability_denied",
            "This MCP credential does not grant worktree capabilities.",
        ))
    }
}

/// `requireThreadScope` (McpInvocationContext): a tool that acts as the calling thread.
pub(super) fn require_thread_caller(caller: &Caller, operation: &str) -> Result<String, Value> {
    caller
        .thread
        .as_ref()
        .map(|thread| thread.thread_id.clone())
        .ok_or_else(|| {
            failure(
                "thread_credential_required",
                &format!(
                    "{operation} acts as the calling T3 thread, so it needs an agent running inside T3 Code. This MCP client signed in from outside a thread."
                ),
            )
        })
}

pub async fn list(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    if !caller.has_capability("worktree") {
        return Err(failure(
            "capability_denied",
            "This credential cannot inspect worktrees.",
        ));
    }
    let context = access::read_caller(state, caller).await?;
    let thread_id = access::target_thread(&context, str_field(args, "threadId"))?;
    let thread = access::shell(state, &thread_id)
        .await?
        .ok_or_else(|| access::thread_not_found(caller, "The thread was not found."))?;
    let project_id = str_field(&thread, "projectId").unwrap_or_default();
    let project = project_row(state, project_id)
        .await?
        .ok_or_else(|| failure("invalid_request", "The project was not found."))?;
    // Storage cleanup removes a worktree but keeps its path on the thread.
    let cwd = str_field(&thread, "worktreePath")
        .filter(|path| std::path::Path::new(path).exists())
        .or_else(|| str_field(&project, "workspaceRoot"))
        .unwrap_or_default();
    let mut input = json!({"cwd": cwd});
    for key in [
        "query",
        "cursor",
        "limit",
        "refKind",
        "includeMatchingRemoteRefs",
    ] {
        if let Some(value) = args.get(key) {
            input[key] = value.clone();
        }
    }
    crate::vcs::refs::list_refs(&input)
        .await
        .map_or_else(|_| Err(access::unavailable()), ok)
}

pub async fn status(state: &SharedState, caller: &Caller) -> ToolResult {
    require_thread_caller(caller, "This tool")?;
    require_worktree_capability(caller)?;
    let thread_id = caller
        .thread
        .as_ref()
        .map(|t| t.thread_id.clone())
        .unwrap_or_default();
    let not_found = || {
        failure(
            "thread_not_found",
            &format!("Thread '{thread_id}' was not found."),
        )
    };
    let thread = access::shell(state, &thread_id)
        .await
        .map_err(|_| {
            failure(
                "operation_failed",
                &format!("Unable to read thread {thread_id}."),
            )
        })?
        .ok_or_else(not_found)?;
    let project_id = str_field(&thread, "projectId")
        .unwrap_or_default()
        .to_owned();
    let project = project_row(state, &project_id).await?.ok_or_else(|| {
        failure(
            "project_not_found",
            &format!("Project '{project_id}' was not found for thread '{thread_id}'."),
        )
    })?;
    let settings = server_config::read_settings(&state.config.settings_path());
    let default_start_from_origin =
        resolve_project_settings(&settings, &project_id, &project).new_worktrees_start_from_origin;
    let worktree_path = str_field(&thread, "worktreePath").map(str::to_owned);
    let recorded_branch = thread["branch"].clone();
    // The record follows HEAD only while a client watches it or at turn end; ask Git instead.
    let checked_out = match &worktree_path {
        Some(path) => crate::vcs::driver::current_branch(path)
            .await
            .ok()
            .flatten(),
        None => None,
    };
    if let (Some(path), Some(branch)) = (&worktree_path, &checked_out)
        && recorded_branch.as_str() != Some(branch.as_str())
    {
        // Publishing the branch lets worktree branch sync update every thread on this worktree.
        crate::vcs::broadcaster::get()
            .refresh_after_checkout(path)
            .await;
    }
    ok(json!({
        "attached": worktree_path.is_some(),
        "worktreePath": worktree_path,
        "branch": checked_out.map_or(recorded_branch, Value::from),
        "projectWorkspaceRoot": project["workspaceRoot"],
        "defaultStartFromOrigin": default_start_from_origin,
    }))
}
