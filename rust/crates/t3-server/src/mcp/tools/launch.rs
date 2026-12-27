//! `t3_thread_launch` (`toolkits/project/handlers.ts` `launchesThread`): a new top-level thread,
//! within the caller's modes, with the project's defaults for an outside client.

use std::time::Duration;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::access::{self, Context};
use super::modes::{
    first_line_title, model_catalog_switched_by_options, provider_option_descriptors,
    refuse_agent_mode_pick, require_advertised_model, resolve_interaction_mode,
    resolve_runtime_mode, validate_model_options,
};
use super::send::{WaitOptions, run_outcome, wait_for_run};
use super::{failure, ok};
use crate::SharedState;
use crate::host::assets::claim;
use crate::mcp::{Caller, ToolResult};
use crate::orchestration::engine::CommitError;
use crate::orchestration::{attachments, str_field};
use crate::server_config;

/// `NOTICE_WAIT_MS`: how long a completion notice waits for the launched run.
const NOTICE_WAIT: Duration = Duration::from_secs(24 * 60 * 60);
/// `outputRequestProblem`'s size limit.
const MAX_SCHEMA_CHARS: usize = 32_000;

/// `launchCommandId`: a fixed-length id, so a long key fits in the folder name derived from it.
fn launch_command_id(namespace: &str, key: &str) -> String {
    let pair = serde_json::to_string(&json!([namespace, key])).unwrap_or_default();
    let digest = Sha256::digest(pair.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("mcp:launch:{hex}")
}

/// `projectFileThreadEnvMode`: the project's t3.json, else `local`.
fn project_file_thread_env_mode(workspace_root: &str) -> String {
    std::fs::read_to_string(format!("{workspace_root}/t3.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|file| file["defaultThreadEnvMode"].as_str().map(str::to_owned))
        .filter(|mode| matches!(mode.as_str(), "local" | "worktree"))
        .unwrap_or_else(|| "local".into())
}

async fn git(root: &str, args: &[&str]) -> Option<std::process::Output> {
    let output = tokio::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    tokio::time::timeout(Duration::from_secs(5), output)
        .await
        .ok()?
        .ok()
}

/// `defaultWorktreeStrategy`: a branch from the checkout's current branch; a checkout with no
/// commit or a detached HEAD stays shared.
async fn default_worktree_strategy(workspace_root: &str) -> Result<Option<Value>, Value> {
    let unreadable = || {
        failure(
            "orchestration_error",
            "Could not read the project's current branch for the new worktree. No thread was created. Retry, or pass workspaceStrategy.",
        )
    };
    let commit = git(
        workspace_root,
        &["rev-parse", "--verify", "--quiet", "HEAD"],
    )
    .await;
    if let Some(commit) = &commit {
        let stderr = String::from_utf8_lossy(&commit.stderr).to_lowercase();
        let not_repository = stderr.lines().any(|line| {
            line.starts_with("fatal: not a git repository")
                || line.starts_with("fatal: gitfile does not point to a valid repository")
        });
        if commit.status.code() == Some(1) || not_repository {
            return Ok(None);
        }
    }
    if commit.as_ref().and_then(|c| c.status.code()) != Some(0) {
        return Err(unreadable());
    }
    let head = git(
        workspace_root,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
    )
    .await;
    if head.as_ref().and_then(|h| h.status.code()) == Some(1) {
        return Ok(None);
    }
    let branch = head
        .filter(|h| h.status.success())
        .map(|h| String::from_utf8_lossy(&h.stdout).trim().to_owned())
        .unwrap_or_default();
    if branch.is_empty() {
        return Err(unreadable());
    }
    Ok(Some(json!({"type": "worktree", "baseRef": branch})))
}

/// `projectWorktreePath`: one of the project's git worktrees, as Git registered it.
pub(super) async fn project_worktree_path(
    workspace_root: &str,
    worktree_path: &str,
) -> Result<String, Value> {
    let registered = crate::vcs::git::list_worktree_paths(workspace_root)
        .await
        .unwrap_or_default();
    if let Ok(requested) = std::fs::canonicalize(worktree_path) {
        for candidate in registered {
            if std::fs::canonicalize(&candidate).is_ok_and(|real| real == requested) {
                return Ok(candidate);
            }
        }
    }
    Err(failure(
        "invalid_request",
        "worktreePath must be one of the project's git worktrees. t3_worktree_list shows them.",
    ))
}

/// `worktreeCheckHint`.
fn worktree_check_hint(name: &str, branch: Option<&str>, start_from_origin: bool) -> String {
    match name {
        "TaskFolderError" => {
            "Pass `repositories` paths from the project's tracked Git folders.".into()
        }
        "ThreadLaunchRepositoryUnusableError" => {
            r#"Fix the repository's Git configuration, or use workspaceStrategy: {type: "root"}."#
                .into()
        }
        "ThreadLaunchNotRepositoryError" => {
            r#"Use workspaceStrategy: {type: "root"}, or pass the projectId of a Git repository."#
                .into()
        }
        "ThreadLaunchBranchExistsError" => {
            "Pass a branch name that does not exist yet, or omit branch to get a generated name."
                .into()
        }
        "ThreadLaunchBranchConflictError" => {
            let branch = branch.unwrap_or_default();
            let sibling = branch.replace('/', "-");
            format!(
                "Use a name that does not nest under or contain an existing branch{}.",
                if sibling == branch {
                    String::new()
                } else {
                    format!(", such as \"{sibling}\"")
                }
            )
        }
        _ => format!(
            "Pass a branch, tag, or commit that exists there{}",
            if start_from_origin {
                "; no remote of the project has it either."
            } else {
                ", or set startFromOrigin:true if it exists only on a remote."
            }
        ),
    }
}

/// `outputRequestProblem`, without compiling the schema.
fn output_request_problem(schema: &Value, text: &str, attachments: usize) -> Option<String> {
    let trimmed = text.trim().to_lowercase();
    let provider_command = attachments == 0
        && (matches!(trimmed.as_str(), "/compact" | "/logout")
            || trimmed == "/goal"
            || trimmed.starts_with("/goal "));
    if provider_command {
        return Some("A command cannot be asked for a result. Ask for it in a message.".into());
    }
    (serde_json::to_string(schema).map_or(0, |s| s.encode_utf16().count()) > MAX_SCHEMA_CHARS)
        .then(|| format!("The output schema is larger than {MAX_SCHEMA_CHARS} characters."))
}

async fn set_group(
    state: &SharedState,
    command_id: String,
    thread_id: &str,
    group: &Value,
    expected: &Value,
) -> bool {
    state
        .orchestrator
        .dispatch_json(json!({
            "type": "thread.group.set",
            "commandId": command_id,
            "threadId": thread_id,
            "group": group,
            "expectedGroup": expected,
        }))
        .await
        .is_ok()
}

/// Puts a thread just created here in its parent's group. The command id is the thread's, so it
/// joins a launch group once, and never again after the user moves it.
pub(super) async fn group_spawned_thread(state: &SharedState, parent_id: &str, child_id: &str) {
    group_with_parent(state, parent_id, None, async |group| {
        set_group(
            state,
            format!("spawn-group:child:{child_id}"),
            child_id,
            &group,
            &Value::Null,
        )
        .await
    })
    .await;
}

/// `groupSpawnedThread` for a single launch: an ungrouped parent joins a new group first, and
/// leaves it again when the child cannot join. A linked launch cannot tell whether it is a retry,
/// so it passes `once`, a key that lets the parent's command run one time per launched thread.
pub(super) async fn group_with_parent(
    state: &SharedState,
    parent_id: &str,
    once: Option<&str>,
    join_child: impl AsyncFnOnce(Value) -> bool,
) {
    let Ok(Some(parent)) = access::shell(state, parent_id).await else {
        return;
    };
    let current = parent.get("group").filter(|g| !g.is_null()).cloned();
    let made = if current.is_some() {
        None
    } else {
        crate::orchestration::groups::new_group_for(&parent)
    };
    let Some(mut group) = current.clone().or_else(|| made.clone()) else {
        return;
    };
    let mut claimed = false;
    if made.is_some() || once.is_some() {
        let command_id = match once {
            Some(once) => format!("spawn-group:launch:{once}"),
            None => format!("spawn-group:launch:{}", uuid::Uuid::new_v4()),
        };
        if once.is_some() && was_decided(state, &command_id).await {
            return;
        }
        claimed = set_group(
            state,
            command_id,
            parent_id,
            &group,
            &current.clone().unwrap_or(Value::Null),
        )
        .await;
        if !claimed {
            // Another launch or the user changed the parent's group first; the child follows it.
            // An unchanged group was refused for another reason.
            let now = access::shell(state, parent_id)
                .await
                .ok()
                .flatten()
                .and_then(|p| p.get("group").filter(|g| !g.is_null()).cloned());
            match now {
                Some(now) if Some(&now) != current.as_ref() => group = now,
                _ => return,
            }
        }
    }
    let joined = join_child(group).await;
    if !joined
        && claimed
        && let Some(made) = made
    {
        let _ = set_group(
            state,
            format!("spawn-group:undo:{}", uuid::Uuid::new_v4()),
            parent_id,
            &Value::Null,
            &made,
        )
        .await;
    }
}

/// Whether this command already ran or was refused.
async fn was_decided(state: &SharedState, command_id: &str) -> bool {
    let id = command_id.to_owned();
    state
        .read(move |connection| {
            connection.query_row(
                "SELECT EXISTS (SELECT 1 FROM orchestration_command_receipts WHERE command_id = ?1)",
                [id],
                |row| row.get(0),
            )
        })
        .await
        .unwrap_or(false)
}

/// The outcome of a launched run and the work it delegated, once both end.
async fn settled_outcome(state: &SharedState, thread_id: &str, run_id: &str) -> Option<String> {
    let waited = wait_for_run(
        state,
        thread_id,
        Some(run_id),
        &WaitOptions {
            until_output: false,
            until_delegated: true,
            timeout_ms: NOTICE_WAIT.as_millis() as u64,
        },
    )
    .await
    .ok()
    .filter(|waited| !waited.timed_out)?;
    let run = waited.result_run.or(waited.run)?;
    run_outcome(&run).as_str().map(str::to_owned)
}

/// The same for a run in a linked environment, asked for in waits short enough for any route.
async fn settled_there(
    state: &SharedState,
    caller: &Caller,
    environment_id: &str,
    launched: &Value,
) -> Option<String> {
    let arguments = json!({
        "threadId": launched["threadId"], "runId": launched["runId"],
        "timeoutMs": 45_000, "untilDelegatedWorkSettled": true,
    });
    let follow = async {
        loop {
            let waited = crate::peer::forward::forward(
                state,
                caller,
                "t3_thread_wait",
                environment_id,
                arguments.as_object().cloned().unwrap_or_default(),
            )
            .await
            .ok()?;
            if waited["timedOut"] != true {
                let status = waited["resultRun"]["status"].as_str();
                return status.or(waited["status"].as_str()).map(str::to_owned);
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    };
    tokio::time::timeout(NOTICE_WAIT, follow).await.ok()?
}

/// What this environment does after a launch in a linked one (`afterForwarding`): the notice its
/// caller asked for, and the caller's thread group.
pub async fn after_forwarded_launch(
    state: &SharedState,
    caller: &Caller,
    environment_id: &str,
    args: &Map<String, Value>,
    launched: &Value,
) {
    let (Some(thread), Some(child)) = (&caller.thread, str_field(launched, "threadId")) else {
        return;
    };
    if args.get("notifyOnCompletion") == Some(&json!(true)) && !launched["runId"].is_null() {
        let (state, caller) = (state.clone(), caller.clone());
        let (environment_id, launched) = (environment_id.to_owned(), launched.clone());
        tokio::spawn(async move {
            if let Some(status) = settled_there(&state, &caller, &environment_id, &launched).await
                && let Some(thread) = &caller.thread
            {
                let text = |key: &str| str_field(&launched, key).unwrap_or_default().to_owned();
                let notice = Notice {
                    caller_id: thread.thread_id.clone(),
                    thread_id: text("threadId"),
                    run_id: text("runId"),
                    link: str_field(&launched, "link")
                        .unwrap_or(&text("threadId"))
                        .to_owned(),
                };
                notify(&state, notice, Some(&environment_id), &status).await;
            }
        });
    }
    // A task or a workflow step there belongs to its run here, not to a group.
    if !caller.flags.thread_groups
        || args.contains_key("delegatedFrom")
        || args.contains_key("workflowRun")
    {
        return;
    }
    let once = format!("{environment_id}:{child}");
    group_with_parent(state, &thread.thread_id, Some(&once), async |group| {
        // The machine there refuses while its Thread groups is off, and an older one has no such
        // tool.
        let join = json!({"threadId": child, "action": "group", "group": group});
        crate::peer::forward::call(
            state,
            caller,
            "t3_thread_group",
            environment_id,
            join.as_object().cloned().unwrap_or_default(),
        )
        .await
        .is_ok()
    })
    .await;
}

struct Notice {
    caller_id: String,
    thread_id: String,
    run_id: String,
    link: String,
}

/// `notifyWhenLaunchEnds`: one queued message to the caller once the launched run ends. Best
/// effort and detached from the call; stable ids make a retry's second notice a replay.
fn notify_when_launch_ends(state: &SharedState, notice: Notice) {
    let state = state.clone();
    tokio::spawn(async move {
        if let Some(status) = settled_outcome(&state, &notice.thread_id, &notice.run_id).await {
            notify(&state, notice, None, &status).await;
        }
    });
}

async fn notify(state: &SharedState, notice: Notice, environment_id: Option<&str>, status: &str) {
    // An archived or deleted caller is not woken.
    match access::shell(state, &notice.caller_id).await {
        Ok(Some(caller)) if caller["archivedAt"].is_null() => {}
        _ => return,
    }
    let key = format!(
        "{}:{}:{}",
        environment_id.unwrap_or("here"),
        notice.thread_id,
        notice.run_id
    );
    let whereabouts = environment_id
        .map(|id| format!(" environmentId {id}"))
        .unwrap_or_default();
    let outcome = match status {
        "completed" | "failed" => status,
        "cancelled" | "interrupted" => "cancelled",
        _ => "unknown",
    };
    let _ = state
        .orchestrator
        .dispatch_json(json!({
            "type": "message.dispatch",
            "commandId": format!("server:launch-notice:{key}"),
            "threadId": notice.caller_id,
            "messageId": format!("message:launch-notice:{key}"),
            "text": format!(
                "The thread you launched, {}, ended: {status}. Read it with t3_thread_read threadId {}{whereabouts}.",
                notice.link, notice.thread_id
            ),
            "notification": {
                "source": {"kind": "system"},
                "outcome": outcome,
                "summary": format!("Launched thread {status}"),
            },
            "attachments": [],
            "dispatchMode": {"type": "queue_after_active"},
            "createdBy": "agent",
            "creationSource": "server",
        }))
        .await;
}

fn invalid(message: &str) -> Value {
    failure("invalid_request", message)
}

/// `resolveProjectId`.
fn resolve_project_id(context: &Context, project_id: Option<&str>) -> Result<String, Value> {
    match (project_id, &context.shell) {
        (Some(id), _) => Ok(id.to_owned()),
        (None, Some(shell)) => Ok(str_field(shell, "projectId").unwrap_or_default().to_owned()),
        (None, None) => Err(failure(
            "target_required",
            "Pass projectId: this MCP client is not running inside a T3 thread.",
        )),
    }
}

/// `validateSelection`: the caller may not set an agent's own mode, and the model and its
/// options must be ones the provider advertises.
fn validate_selection(
    providers: &[Value],
    limits_runtime: &str,
    caller_selection: Option<&Value>,
    requested: &Value,
) -> Result<Value, Value> {
    let instance = str_field(requested, "instanceId").unwrap_or_default();
    let model = str_field(requested, "model").unwrap_or_default();
    let provider = providers.iter().find(|p| p["instanceId"] == instance);
    let held = caller_selection
        .filter(|s| s["instanceId"] == instance)
        .map(|s| &s["options"]);
    refuse_agent_mode_pick(
        limits_runtime,
        requested.get("options"),
        &provider_option_descriptors(provider),
        held,
    )?;
    let Some(provider) = provider else {
        return Ok(requested.clone());
    };
    let options = requested.get("options").filter(|o| !o.is_null());
    let catalog_model = model_catalog_switched_by_options(provider, model, options);
    if catalog_model.is_none() {
        require_advertised_model(provider, model)?;
    }
    match validate_model_options(provider, model, options, catalog_model)? {
        Some(normalized) if Some(&normalized) != options => {
            let mut selection = requested.clone();
            selection["options"] = normalized;
            Ok(selection)
        }
        _ => Ok(requested.clone()),
    }
}

pub async fn launch(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let text = |key: &str| str_field(args, key);
    // `startsThreads`: a live writing caller, and modes within its limits.
    let context = access::writing_caller(state, caller).await?;
    let runtime_mode =
        resolve_runtime_mode(&context.limits.runtime_mode, text("runtimeMode"), None)?;
    let interaction_mode =
        resolve_interaction_mode(&context.limits.interaction_mode, text("interactionMode"))?;
    let link_origin = access::link_origin(caller, &context);
    let context = access::read_caller(state, caller).await?;
    let caller_shell = context.shell.clone();
    let command_id = match text("clientRequestId") {
        None => access::new_command_id(),
        Some(key) => launch_command_id(&caller.request_namespace(), key),
    };
    let thread_id = command_id.clone();
    let message_id = command_id.clone();
    let message = text("message");
    let has_message = message.is_some_and(|m| !m.trim().is_empty());
    let attachments: Vec<Value> = args["attachments"].as_array().cloned().unwrap_or_default();
    if args["generateTitle"] == true && !has_message && attachments.is_empty() {
        return Err(invalid(
            "Title generation requires a message or attachments. No thread was created.",
        ));
    }
    let output_schema = args.get("outputSchema").filter(|s| !s.is_null());
    if let Some(schema) = output_schema {
        let problem =
            output_request_problem(schema, message.unwrap_or_default(), attachments.len());
        if problem.is_some() || !has_message {
            return Err(invalid(&problem.unwrap_or_else(|| {
                "outputSchema needs a message that asks for the result.".into()
            })));
        }
    }
    if attachments
        .iter()
        .any(|a| !attachments::is_pending_upload(str_field(a, "id").unwrap_or_default()))
    {
        return Err(invalid(
            "A new thread accepts only pending attachment uploads.",
        ));
    }
    let requested_workspace = args
        .get("workspaceStrategy")
        .filter(|s| !s.is_null())
        .cloned();
    let scratch = args["scratch"] == true;
    if scratch && (text("projectId").is_some() || requested_workspace.is_some()) {
        return Err(invalid(
            "scratch:true picks its own project and folder; omit projectId and workspaceStrategy.",
        ));
    }
    let project_id = if scratch {
        let ensured = crate::workspace::projects::ensure_scratch(state)
            .await
            .map_err(|error| {
                let message = error["message"]
                    .as_str()
                    .or_else(|| error["error"]["message"].as_str())
                    .unwrap_or("Failed to create the project for threads without a project.");
                failure("orchestration_error", message)
            })?;
        str_field(&ensured, "projectId")
            .unwrap_or_default()
            .to_owned()
    } else {
        resolve_project_id(&context, text("projectId"))?
    };
    // A retry of an accepted launch replays it with the model it started with, skipping the
    // checks only a new launch needs.
    let launched = match text("clientRequestId") {
        None => None,
        Some(_) => access::shell(state, &thread_id).await?,
    };
    let launched_model = launched
        .as_ref()
        .map(|l| l["modelSelection"].clone())
        .filter(|m| !m.is_null());
    let replaying = launched_model.is_some();
    if let Some(launched) = &launched
        && replaying
        && str_field(launched, "projectId") != Some(project_id.as_str())
    {
        return Err(invalid("A launch retry must use the original project."));
    }
    let existing_worktree = requested_workspace
        .as_ref()
        .is_some_and(|s| s["type"] == "existing_worktree");
    let project = if replaying && !existing_worktree {
        None
    } else {
        Some(
            super::project::project_row(state, &project_id)
                .await?
                .ok_or_else(|| invalid("The project was not found."))?,
        )
    };
    let workspace_root = project
        .as_ref()
        .and_then(|p| str_field(p, "workspaceRoot"))
        .map(str::to_owned);
    let workspace_strategy = match (&workspace_root, requested_workspace) {
        (Some(root), Some(mut strategy)) if strategy["type"] == "existing_worktree" => {
            let path = str_field(&strategy, "worktreePath")
                .unwrap_or_default()
                .to_owned();
            strategy["worktreePath"] = json!(project_worktree_path(root, &path).await?);
            Some(strategy)
        }
        (_, strategy) => strategy,
    };
    let settings = server_config::read_settings(&state.config.settings_path());
    let providers = server_config::read_providers(&state.config.caches_dir(), &settings);
    let requested_selection = args.get("modelSelection").filter(|s| !s.is_null());
    let validated_selection = match requested_selection {
        Some(requested) if !replaying => Some(validate_selection(
            &providers,
            &context.limits.runtime_mode,
            caller_shell.as_ref().map(|s| &s["modelSelection"]),
            requested,
        )?),
        _ => requested_selection.cloned(),
    };
    let project_settings = match (&project, replaying) {
        (Some(project), false) => Some(super::project::resolve_project_settings(
            &settings,
            &project_id,
            project,
        )),
        _ => None,
    };
    // An outside caller that names no workspace follows the new-threads-in-a-worktree default.
    let requested_strategy = match (
        &workspace_strategy,
        &caller_shell,
        &project_settings,
        &workspace_root,
    ) {
        (None, None, Some(project_settings), Some(root)) => {
            let mode = project_settings
                .default_thread_env_mode
                .clone()
                .unwrap_or_else(|| project_file_thread_env_mode(root));
            if mode == "worktree" {
                default_worktree_strategy(root).await?
            } else {
                None
            }
        }
        _ => workspace_strategy,
    };
    let strategy = match (requested_strategy, &project_settings) {
        (Some(mut strategy), Some(project_settings))
            if strategy["type"] == "worktree"
                && strategy.get("startFromOrigin").is_none_or(Value::is_null) =>
        {
            strategy["startFromOrigin"] = json!(project_settings.new_worktrees_start_from_origin);
            Some(strategy)
        }
        (strategy, _) => strategy,
    };
    let project_defaults = if caller_shell.is_none() {
        project_settings.as_ref()
    } else {
        None
    };
    let model_selection = launched_model
        .or(validated_selection)
        .or_else(|| caller_shell.as_ref().map(|s| s["modelSelection"].clone()))
        .or_else(|| {
            project_defaults.map(|defaults| {
                super::fallback_model::new_thread_model(
                    &settings,
                    &project_id,
                    defaults.default_model_selection.clone(),
                    &providers,
                    crate::time::now_ms(),
                )
            })
        })
        .filter(|s| !s.is_null());
    // A base ref that does not exist is refused before a missing model or a refused mode.
    let mut refused = model_selection.is_none().then(|| {
        invalid(
            "Pass modelSelection: the project has no default model. orchestrator_capabilities lists providers and models.",
        )
    });
    let model_selection =
        model_selection.unwrap_or_else(|| json!({"instanceId": "none", "model": "none"}));
    let instance = str_field(&model_selection, "instanceId")
        .unwrap_or_default()
        .to_owned();
    let mut started_runtime_mode = match project_defaults {
        Some(defaults) if text("runtimeMode").is_none() => {
            resolve_runtime_mode(&runtime_mode, Some(&defaults.default_runtime_mode), None)
                .unwrap_or_else(|_| runtime_mode.clone())
        }
        _ => runtime_mode.clone(),
    };
    if !replaying {
        let supported: Vec<Value> = providers
            .iter()
            .find(|p| p["instanceId"] == instance.as_str())
            .and_then(|p| p["supportedRuntimeModes"].as_array())
            .cloned()
            .unwrap_or_default();
        match resolve_runtime_mode(
            &started_runtime_mode,
            text("runtimeMode"),
            Some((&instance, &supported)),
        ) {
            Ok(mode) => started_runtime_mode = mode,
            Err(refusal) => refused = refused.or(Some(refusal)),
        }
    }
    let title = args["title"].as_str().unwrap_or_default();
    let mut launch = Map::new();
    launch.insert("commandId".into(), json!(command_id));
    launch.insert("creationSource".into(), json!("mcp"));
    launch.insert("threadId".into(), json!(thread_id));
    launch.insert("projectId".into(), json!(project_id));
    launch.insert(
        "title".into(),
        json!(first_line_title(Some(title)).unwrap_or_else(|| title.to_owned())),
    );
    if let Some(generate) = args.get("generateTitle").and_then(Value::as_bool) {
        launch.insert("generateTitle".into(), json!(generate));
    }
    if args["generateTitle"] != true {
        launch.insert("titleRenamed".into(), json!(true));
    }
    launch.insert("modelSelection".into(), model_selection);
    launch.insert("runtimeMode".into(), json!(started_runtime_mode));
    launch.insert("interactionMode".into(), json!(interaction_mode));
    if let Some(overrides) = caller_shell
        .as_ref()
        .and_then(|s| s.get("toolOverrides"))
        .filter(|o| !o.is_null())
    {
        launch.insert("toolOverrides".into(), overrides.clone());
    }
    let start_from_origin = strategy
        .as_ref()
        .is_some_and(|s| s["startFromOrigin"] == true);
    let requested_branch = strategy
        .as_ref()
        .and_then(|s| str_field(s, "branch"))
        .map(str::to_owned);
    launch.insert(
        "workspaceStrategy".into(),
        strategy.unwrap_or_else(|| json!({"type": "root"})),
    );
    if has_message || !attachments.is_empty() {
        let mut initial = Map::new();
        initial.insert("messageId".into(), json!(message_id));
        if let Some(shell) = &caller_shell {
            initial.insert("senderThreadId".into(), shell["id"].clone());
        }
        initial.insert("text".into(), json!(message.unwrap_or_default()));
        initial.insert("attachments".into(), json!(attachments));
        if let Some(schema) = output_schema {
            initial.insert("outputSchema".into(), schema.clone());
        }
        launch.insert("initialMessage".into(), Value::Object(initial));
    }
    launch.insert("createdBy".into(), json!("agent"));
    // Only a link's word names a remote parent or the workflow run a thread is a step of.
    if let Some(origin) = link_origin {
        launch.insert("linkOrigin".into(), origin);
        for key in ["delegatedFrom", "workflowRun"] {
            if let Some(from) = args.get(key).filter(|from| !from.is_null()) {
                launch.insert(key.into(), from.clone());
            }
        }
    }
    let mut launch: t3_protocol::commands::ThreadLaunch =
        serde_json::from_value(Value::Object(launch))
            .map_err(|error| invalid(&format!("The launch could not be read: {error}")))?;
    // Reject unresolved base refs and blocked branch names before accepting a launch.
    if !replaying && let Err(refusal) = state.orchestrator.check_worktree_base(&mut launch).await {
        // A project still being cloned fails `resolve-project`, which agents see as unavailable.
        if refusal.name == "OrchestrationDispatchCommandError" {
            return Err(access::unavailable());
        }
        return Err(invalid(&format!(
            "{} No thread was created. {}",
            refusal.message,
            worktree_check_hint(refusal.name, requested_branch.as_deref(), start_from_origin)
        )));
    }
    if let Some(refused) = refused {
        return Err(refused);
    }
    if !replaying
        && !server_config::project_instance_enabled(&settings, Some(&project_id), &instance)
    {
        return Err(invalid(&format!(
            "Provider instance \"{instance}\" is disabled for project {project_id}."
        )));
    }
    let claimed = crate::rpc::claim_launch_attachments(state, &mut launch)
        .await
        .map_err(|error| failure("orchestration_error", &error.0))?;
    let launched = state.orchestrator.launch(launch).await;
    match &launched {
        Ok(_) => {
            let accepted = json!({"type": "message.dispatch", "messageId": message_id});
            claim::settle_accepted(state, &accepted, claimed).await;
        }
        Err(CommitError::Refused(_)) => claim::release(&claimed),
        // The message may have been stored, so its files stay.
        Err(_) => {}
    }
    let result = match launched {
        Ok(result) => result,
        Err(CommitError::Refused(refusal)) if refusal.0.contains("above") => {
            return Err(invalid(&refusal.0));
        }
        Err(_) => return Err(access::unavailable()),
    };
    let thread = &result.projection["thread"];
    let launched_id = str_field(thread, "id").unwrap_or(&thread_id).to_owned();
    let run = result.projection["runs"].as_array().and_then(|runs| {
        runs.iter()
            .find(|r| r["userMessageId"] == message_id.as_str())
    });
    // A retry leaves the thread's group to the user.
    if let Some(shell) = &caller_shell
        && !replaying
        && !result.resumed
        && caller.flags.thread_groups
    {
        group_spawned_thread(
            state,
            str_field(shell, "id").unwrap_or_default(),
            &launched_id,
        )
        .await;
    }
    let link = access::caller_thread_link(state, caller, &launched_id, str_field(thread, "title"));
    if args["notifyOnCompletion"] == true
        && let (Some(shell), Some(run)) = (&caller_shell, run)
    {
        notify_when_launch_ends(
            state,
            Notice {
                caller_id: str_field(shell, "id").unwrap_or_default().to_owned(),
                thread_id: launched_id.clone(),
                run_id: str_field(run, "id").unwrap_or_default().to_owned(),
                link: link.clone(),
            },
        );
    }
    ok(json!({
        "threadId": launched_id,
        "link": link,
        "projectId": thread["projectId"],
        "modelSelection": thread["modelSelection"],
        "runId": run.map_or(Value::Null, |r| r["id"].clone()),
        "status": run.map_or(Value::Null, |r| r["status"].clone()),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_ids_hash_the_caller_and_key() {
        let id = launch_command_id("session", "key");
        assert!(id.starts_with("mcp:launch:"));
        assert_eq!(id.len(), "mcp:launch:".len() + 64);
        assert_ne!(id, launch_command_id("other", "key"));
    }

    #[test]
    fn hints_name_a_sibling_branch() {
        assert_eq!(
            worktree_check_hint("ThreadLaunchBranchConflictError", Some("a/b"), false),
            "Use a name that does not nest under or contain an existing branch, such as \"a-b\"."
        );
    }
}
