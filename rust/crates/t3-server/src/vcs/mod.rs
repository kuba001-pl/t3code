//! Version control RPCs: `vcs.*`, `subscribeVcsStatus`, `subscribeVcsBranch`
//! (`apps/server/src/vcs`, `apps/server/src/git`; handlers in `apps/server/src/ws.ts`). Scopes
//! follow `RpcAuthorization.ts` and `CLIENT_GUARDED_RPC_SCOPES`.

// Errors carry the whole wire context and are built once per failed request.
#![allow(clippy::result_large_err)]

pub mod binary_format;
pub mod broadcaster;
pub mod checkpoints;
pub mod commit;
pub mod driver;
pub mod git;
pub mod pr_step;
pub mod process;
pub mod push;
pub mod push_hooks;
pub mod refs;
pub mod stacked;
pub mod status;
pub mod status_pr;
pub mod worktree;
pub mod worktree_create;
pub mod worktree_removal;
pub mod writer;

use serde_json::{Value, json};

use crate::SharedState;
use crate::auth::Session;
use crate::forge::pr_thread::assert_checkout_idle;
use crate::rpc::Reply;
use crate::workspace::task_folder_create::{self, RemoveError};
use crate::workspace::task_folders::Asker;
use crate::workspace::wire::{die, fail, non_blank, require, success};

const READ: &str = "orchestration:read";
const SOURCE_CONTROL: &str = "source-control:write";

fn scope(tag: &str) -> Option<&'static str> {
    Some(match tag {
        "subscribeVcsStatus" | "subscribeVcsBranch" | "vcs.refreshBranch" | "vcs.refreshStatus"
        | "vcs.listRefs" => READ,
        "vcs.pull"
        | "vcs.createWorktree"
        | "vcs.removeWorktree"
        | "vcs.createRef"
        | "vcs.switchRef"
        | "vcs.init"
        | "git.runStackedAction" => SOURCE_CONTROL,
        _ => return None,
    })
}

/// Handles `tag` if it is a VCS method.
pub async fn dispatch(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Option<Reply> {
    let scope = scope(tag)?;
    // `clientRpcRequiredScopes`: a pull request linked to a thread also needs to read it.
    let links_thread = tag == "git.runStackedAction"
        && payload.get("threadId").is_some_and(|t| !t.is_null())
        && matches!(
            payload["action"].as_str(),
            Some("create_pr" | "commit_push_pr")
        );
    let scopes: &[&str] = if links_thread {
        &[scope, READ]
    } else {
        &[scope]
    };
    if let Some(denied) = require(session, scopes) {
        return Some(denied);
    }
    let broadcaster = broadcaster::get();
    broadcaster.set_settings_path(state.config.settings_path());
    Some(match handle(state, session, tag, payload).await {
        Ok(reply) | Err(reply) => reply,
    })
}

fn git_error(error: &driver::GitCommandError) -> Reply {
    fail(error.to_wire())
}

/// A project's layout command is its owner's code: only a session that may already run commands on
/// the host has it run from a worktree request.
fn asker(session: &Session) -> Asker {
    let runs_commands = ["orchestration:operate", "terminal:operate"]
        .iter()
        .any(|scope| require(session, &[scope]).is_none());
    Asker::linked(!runs_commands)
}

async fn handle(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Result<Reply, Reply> {
    let broadcaster = broadcaster::get();
    let cwd = non_blank(payload, "cwd")?;
    Ok(match tag {
        "subscribeVcsStatus" => {
            let include_remote = payload["includeRemote"].as_bool() != Some(false);
            let omit_files = payload["omitWorkingTreeFiles"].as_bool() == Some(true);
            match broadcaster
                .stream_status(cwd, include_remote, omit_files)
                .await
            {
                Ok(rx) => Reply::Feed(rx),
                Err(error) => git_error(&error),
            }
        }
        "subscribeVcsBranch" => match broadcaster.stream_branch(cwd).await {
            Ok(rx) => Reply::Feed(rx),
            Err(error) => git_error(&error),
        },
        "vcs.refreshBranch" => match broadcaster.refresh_branch(cwd).await {
            Ok(()) => success(Value::Null),
            Err(error) => git_error(&error),
        },
        "vcs.refreshStatus" => {
            let local_only = payload["localOnly"].as_bool() == Some(true);
            match broadcaster.refresh_status(cwd, local_only).await {
                Ok(result) if payload["omitResult"].as_bool() == Some(true) => {
                    let mut omitted = json!({"omitted": true});
                    if let Some(digest) = result.get("refsDigest") {
                        omitted["refsDigest"] = digest.clone();
                    }
                    success(omitted)
                }
                Ok(result) => success(result),
                Err(error) => git_error(&error),
            }
        }
        "git.runStackedAction" => {
            let (rx, exit) = stacked::start(state.clone(), payload.clone());
            Reply::FeedThenExit(rx, exit)
        }
        "vcs.listRefs" => match refs::list_refs(payload).await {
            Ok(result) => success(result),
            Err(error) => git_error(&error),
        },
        "vcs.pull" => match refs::pull_current_branch(cwd).await {
            Ok(result) => {
                broadcaster.refresh_in_background(cwd);
                success(result)
            }
            Err(error) => git_error(&error),
        },
        "vcs.createRef" => {
            let ref_name = non_blank(payload, "refName")?;
            let switch = payload["switchRef"].as_bool() == Some(true);
            if switch
                && let Err(error) =
                    assert_checkout_idle(state, "GitWorkflowService.createRef", cwd).await
            {
                return Ok(git_error(&error));
            }
            match refs::create_ref(cwd, ref_name, switch).await {
                Ok(result) => {
                    if switch {
                        broadcaster.refresh_after_checkout(cwd).await;
                    } else {
                        broadcaster.refresh_in_background(cwd);
                    }
                    success(result)
                }
                Err(error) => git_error(&error),
            }
        }
        "vcs.switchRef" => {
            let ref_name = non_blank(payload, "refName")?;
            if let Err(error) =
                assert_checkout_idle(state, "GitWorkflowService.switchRef", cwd).await
            {
                return Ok(git_error(&error));
            }
            match refs::switch_ref(cwd, ref_name).await {
                Ok(result) => {
                    broadcaster.refresh_after_checkout(cwd).await;
                    success(result)
                }
                Err(error) => git_error(&error),
            }
        }
        "vcs.init" => {
            match payload["kind"].as_str() {
                None | Some("git") => {}
                Some(kind) => {
                    let detail = if kind == "unknown" {
                        "A concrete VCS driver kind is required for repository provisioning."
                    } else {
                        "This server provisions Git repositories only."
                    };
                    return Err(fail(json!({
                        "_tag": "VcsUnsupportedOperationError",
                        "operation": "VcsProvisioningService.resolveRequestedKind",
                        "kind": kind,
                        "detail": detail,
                    })));
                }
            }
            let run = process::Run {
                max_output_bytes: Some(64 * 1024),
                ..process::Run::git("GitVcsDriver.initRepository", cwd, &["init"]).timeout(10_000)
            };
            match process::run(run).await {
                Ok(_) => {
                    broadcaster.refresh_in_background(cwd);
                    success(Value::Null)
                }
                Err(error) => fail(error.fields),
            }
        }
        "vcs.createWorktree" => {
            if !payload.get("path").is_some_and(Value::is_null) {
                return Err(die("Expected null, got a path\n  at [\"path\"]"));
            }
            // A project that tracks repositories gets a task folder, as its new worktree threads do.
            let engine = &state.orchestrator.engine;
            match task_folder_create::create_for_project_folder(engine, payload, &asker(session))
                .await
            {
                Ok(None) => {}
                Ok(Some(result)) => {
                    broadcaster.refresh_in_background(cwd);
                    return Ok(success(result));
                }
                Err(error) => {
                    return Ok(git_error(&driver::GitCommandError::new(
                        "TaskFolders.create",
                        "git worktree add",
                        cwd,
                        error.detail,
                    )));
                }
            }
            let directory = crate::workspace::known::worktrees_directory(state);
            let submodules = worktree_submodules(state, cwd).await;
            match refs::create_worktree_with(payload, &directory, None, submodules.as_deref()).await
            {
                Ok(result) => {
                    broadcaster.refresh_in_background(cwd);
                    success(result)
                }
                Err(error) => git_error(&error),
            }
        }
        "vcs.removeWorktree" => {
            let path = non_blank(payload, "path")?;
            let force = payload["force"].as_bool() == Some(true);
            let engine = &state.orchestrator.engine;
            match task_folder_create::remove_worktree(engine, cwd, path, force, &asker(session))
                .await
            {
                Ok(()) => {
                    let removed = path.to_owned();
                    let broadcaster = broadcaster.clone();
                    tokio::spawn(async move {
                        let _ = broadcaster.refresh_local_status(&removed).await;
                    });
                    success(Value::Null)
                }
                Err(RemoveError::Git(error)) => git_error(&error),
                Err(RemoveError::Folder(error)) => git_error(&driver::GitCommandError::new(
                    "TaskFolders.remove",
                    "git worktree remove",
                    cwd,
                    error.detail,
                )),
            }
        }
        _ => die(format!("Unknown request tag: {tag}")),
    })
}

/// `projectSettingsFor(...).worktreeSubmodules`: the project at `cwd` overrides the environment;
/// unset in both, the worktree's `t3.json` decides.
pub(crate) async fn worktree_submodules(state: &SharedState, cwd: &str) -> Option<String> {
    project_submodules(&state.orchestrator.engine, cwd).await
}

pub(crate) async fn project_submodules(
    engine: &crate::orchestration::engine::Engine,
    cwd: &str,
) -> Option<String> {
    use rusqlite::OptionalExtension;
    let settings = crate::server_config::read_settings(&engine.config.settings_path());
    let root = cwd.to_owned();
    let project: Option<String> = engine
        .read(move |connection| {
            connection
                .query_row(
                    "SELECT project_id FROM projection_projects
                     WHERE workspace_root = ?1 AND deleted_at IS NULL LIMIT 1",
                    [root],
                    |row| row.get(0),
                )
                .optional()
        })
        .await
        .ok()
        .flatten();
    project
        .and_then(|project| {
            settings
                .get("projectSettingsOverrides")
                .and_then(|overrides| overrides.get(&project))
                .and_then(|overrides| overrides.get("worktreeSubmodules"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .or_else(|| {
            settings
                .get("worktreeSubmodules")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
}
