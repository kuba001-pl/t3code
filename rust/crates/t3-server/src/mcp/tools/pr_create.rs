//! `pull_request_create` over T3's `GitManager.createPullRequest`: push the thread's branch, or
//! `head` in its own worktree, open its pull request with the agent's title and body, add labels,
//! and link it. This server has no MCP elicitation, so where T3 would ask the person to approve
//! the repository's push hooks it answers as for a client that cannot ask: the push runs with no
//! hooks and the result says so.

use serde_json::{Value, json};

use super::ok;
use super::pull_requests::{
    CHILD_PULL_REQUEST_REPORT_NEXT, Target, dispatch, is_linked, links, project_identity,
    require_thread, resolve_target, text,
};
use crate::SharedState;
use crate::mcp::{Caller, ToolResult};
use crate::vcs::driver::{self, Opts};

const LABELS_NOT_ADDED: &str =
    "Its labels could not be added. Add them with pull_request_update, which says why if it fails.";
const PUSH_HOOKS_SKIPPED: &str = "The repository's push hooks were not run, because this client cannot ask a person to approve them.";
const PUSH_HOOK_NAMES: [&str; 2] = ["pre-push", "reference-transaction"];

fn forge_error(detail: &str) -> Value {
    json!({"_tag": "PullRequestForgeError", "detail": detail})
}

/// A `GitManagerError` from `createPullRequest`, as its message reads.
fn manager_error(detail: &str) -> Value {
    forge_error(&format!(
        "Git manager failed in createPullRequest: {detail}"
    ))
}

async fn git_stdout(cwd: &str, args: &[&str]) -> Option<String> {
    driver::exec("GitManager.createPullRequest", cwd, args, Opts::lenient())
        .await
        .ok()
        .filter(|out| out.exit_code == 0)
        .map(|out| out.stdout)
}

/// `worktreeOfBranch`: where `branch` is checked out in this repository.
async fn worktree_of_branch(cwd: &str, branch: &str) -> Result<String, Value> {
    let ref_name = format!("refs/heads/{branch}");
    let listed = git_stdout(
        cwd,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(worktreepath)%00",
            &ref_name,
        ],
    )
    .await
    .unwrap_or_default();
    let fields: Vec<String> = listed
        .split('\0')
        .map(|field| field.strip_prefix('\n').unwrap_or(field).to_owned())
        .collect();
    let Some(index) = fields
        .iter()
        .enumerate()
        .position(|(at, field)| at % 2 == 0 && *field == ref_name)
    else {
        return Err(manager_error(&format!(
            "This repository has no local branch {branch}. Nothing was pushed."
        )));
    };
    let worktree = fields.get(index + 1).cloned().unwrap_or_default();
    if worktree.is_empty() {
        return Err(manager_error(&format!(
            "{branch} is not checked out in any worktree of this repository. Nothing was pushed. Check it out in a worktree, then try again."
        )));
    }
    let common_dir = |checkout: String| async move {
        let out = git_stdout(&checkout, &["rev-parse", "--git-common-dir"]).await?;
        let base = std::fs::canonicalize(&checkout).ok()?;
        std::fs::canonicalize(base.join(out.trim_end_matches('\n'))).ok()
    };
    let own = common_dir(cwd.to_owned()).await;
    if own.is_none() || own != common_dir(worktree.clone()).await {
        return Err(manager_error(&format!(
            "{worktree}, where Git lists {branch}, is not a worktree of this repository now. Nothing was pushed. Run git worktree repair or prune, then try again."
        )));
    }
    Ok(worktree)
}

/// Whether a push from `cwd` would run a hook: an executable `pre-push` or
/// `reference-transaction`, or a configured hook on either.
async fn has_push_hooks(cwd: &str) -> bool {
    if let Some(dir) = git_stdout(cwd, &["rev-parse", "--git-path", "hooks"]).await {
        let dir = std::path::Path::new(cwd).join(dir.trim_end_matches(['\r', '\n']));
        for name in PUSH_HOOK_NAMES {
            if let Ok(meta) = std::fs::metadata(dir.join(name)) {
                use std::os::unix::fs::PermissionsExt as _;
                if meta.is_file() && meta.permissions().mode() & 0o111 != 0 {
                    return true;
                }
            }
        }
    }
    git_stdout(cwd, &["config", "--get-regexp", r"^hook\..*\.event$"])
        .await
        .is_some_and(|out| {
            out.lines().any(|line| {
                PUSH_HOOK_NAMES
                    .iter()
                    .any(|name| line.ends_with(&format!(" {name}")))
            })
        })
}

fn not_opened(branch: &str, push: &Value, cause: &str) -> String {
    let pushed = match push["status"].as_str() {
        Some("pushed") => match push["upstreamBranch"].as_str() {
            Some(to) => format!("Pushed {branch} to {to}"),
            None => format!("Pushed {branch}"),
        },
        None => format!("{branch} needed no push"),
        _ => format!("{branch} was already pushed"),
    };
    format!("{pushed}, but could not open the pull request. {cause}")
}

#[allow(clippy::too_many_lines)]
async fn open(
    state: &SharedState,
    cwd: &str,
    args: &Value,
    head: Option<&str>,
) -> Result<Value, Value> {
    let details = crate::vcs::stacked::status_details(cwd, true)
        .await
        .map_err(|e| forge_error(&e.detail))?;
    if let Some(head) = head
        && details.branch.as_deref() != Some(head)
    {
        return Err(manager_error(&format!(
            "{head} is no longer checked out at {cwd}. No pull request was opened. Try again."
        )));
    }
    let needs_push = crate::vcs::pr_step::create_needs_push(cwd, &details).await;
    let mut push = Value::Null;
    if needs_push && let Some(branch) = &details.branch {
        crate::vcs::pr_step::ensure_head_is_not_base(state, cwd, &details, branch)
            .await
            .map_err(|f| forge_error(&f.message))?;
        push = crate::vcs::push::push_current_branch(cwd, Some(branch), head, None)
            .await
            .map_err(|cause| {
                manager_error(&format!("Could not push {branch}: {}", cause.detail))
            })?;
        if push["status"] == "pushed" {
            crate::vcs::pr_step::share_branch_base(state, cwd, branch).await;
        }
        if !details.has_upstream && push["status"] == "pushed" && push["setUpstream"] == false {
            return Err(manager_error(&format!(
                "Pushed {branch} to {}, but could not record it as the branch's upstream. Set the upstream, then try again.",
                push["upstreamBranch"].as_str().unwrap_or_default()
            )));
        }
    }
    let push_remote = match (push["pushRemote"].as_str(), push["upstreamBranch"].as_str()) {
        (Some(remote), Some(upstream)) if !remote.is_empty() && !upstream.is_empty() => {
            Some((remote.to_owned(), upstream.to_owned()))
        }
        _ => None,
    };
    let settings = crate::vcs::writer::WriterSettings {
        selection: Value::Null,
        project_id: None,
        mode: String::new(),
        custom_instructions: String::new(),
        follow_templates: false,
    };
    let opening = crate::vcs::pr_step::Opening {
        base_branch: text(args, "base").map(str::to_owned),
        draft: args["draft"] == true,
        content: Some((
            text(args, "title").unwrap_or_default().trim().to_owned(),
            text(args, "body").unwrap_or_default().to_owned(),
        )),
    };
    let opened = crate::vcs::pr_step::open_from_branch(
        state,
        &settings,
        &crate::vcs::stacked::Progress::silent(),
        cwd,
        None,
        push_remote,
        head,
        &opening,
    )
    .await;
    if push["status"] == "pushed" || opened.as_ref().is_ok_and(|o| o["status"] == "created") {
        crate::vcs::status_pr::bump_epoch(cwd);
    }
    match opened {
        Ok(opened) => Ok(opened),
        Err(failure) => {
            let branch = details.branch.clone().unwrap_or_default();
            if details.branch.is_none() || (push.is_null() && !details.has_upstream) {
                return Err(forge_error(&failure.message));
            }
            let named = push["branch"]
                .as_str()
                .filter(|_| push["status"] == "pushed");
            let push_state = if push.is_null() {
                Value::Null
            } else if push["status"] == "pushed" {
                push.clone()
            } else {
                json!({"status": "already_pushed"})
            };
            Err(forge_error(&not_opened(
                named.unwrap_or(&branch),
                &push_state,
                &failure.message,
            )))
        }
    }
}

pub async fn pull_request_create(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    super::access::writing_caller(state, caller).await?;
    let thread = require_thread(state, caller, None, "PullRequestForgeError").await?;
    let project_id = thread["projectId"].as_str().unwrap_or_default().to_owned();
    let Some(row) =
        crate::forge::pull_requests::project_rows(state, Some(std::slice::from_ref(&project_id)))
            .await
            .into_iter()
            .next()
    else {
        return Err(json!({"_tag": "PullRequestProjectNotFoundError", "repository": ""}));
    };
    let identity = project_identity(state, &thread).await;
    let own = thread["worktreePath"]
        .as_str()
        .map_or_else(|| row.workspace_root.clone(), str::to_owned);
    let head = text(args, "head").map(str::trim).filter(|h| !h.is_empty());
    let cwd = match head {
        Some(head) => worktree_of_branch(&own, head).await?,
        None => own,
    };
    if args["private"] == true {
        return Err(manager_error(
            "GitHub has no private pull requests. Nothing was pushed. Leave out private to open a public one.",
        ));
    }
    let full_access = thread["runtimeMode"] == "full-access";
    let hooks_skipped = !full_access && has_push_hooks(&cwd).await;
    let opened = if full_access {
        open(state, &cwd, args, head).await?
    } else {
        crate::vcs::push::WITHOUT_HOOKS
            .scope(true, open(state, &cwd, args, head))
            .await?
    };
    let Some(url) = opened["url"].as_str() else {
        return Err(forge_error(
            "The host accepted the PR but does not list it yet. Find it with pull_request_list.",
        ));
    };
    let target: Target = resolve_target(&json!({"url": url}), identity.as_ref())?;
    let mut labels_added = None;
    if let Some(labels) = args.get("labels").filter(|l| l.is_array()) {
        let reference = crate::forge::pr_reads::Ref {
            project_id: project_id.clone(),
            host: Some(target.key.host.clone()),
            repository: target.key.repository.clone(),
            number: target.key.number,
            expected_account_id: None,
        };
        let payload = json!({
            "projectId": project_id,
            "host": target.key.host,
            "repository": target.key.repository,
            "number": target.key.number,
            "labels": labels,
            "applied": true,
        });
        labels_added = Some(
            crate::forge::pr_writes::dispatch(state, "setLabels", &reference, &payload)
                .await
                .is_ok(),
        );
    }
    let thread_id = thread["id"].as_str().unwrap_or_default().to_owned();
    let visible: Vec<Value> = links(&thread)
        .into_iter()
        .filter(|link| link["source"] != "stack-dismissed")
        .collect();
    if !is_linked(&visible, &target.key) {
        dispatch(
            state,
            json!({
                "type": "thread.pull-request.link",
                "commandId": super::pull_requests::command_id("mcp-pr-create", &thread_id),
                "threadId": thread_id,
                "host": target.key.host,
                "repository": target.key.repository,
                "number": target.key.number,
                "url": target.url,
                "source": "created",
            }),
            "PullRequestLinkFailedError",
        )
        .await?;
    }
    let mut notes = Vec::new();
    if hooks_skipped {
        notes.push(PUSH_HOOKS_SKIPPED);
    }
    if labels_added == Some(false) {
        notes.push(LABELS_NOT_ADDED);
    }
    let mut out = target.identity();
    out["headBranch"] = opened["headBranch"].clone();
    out["created"] = json!(opened["status"] == "created");
    if !notes.is_empty() {
        out["note"] = json!(notes.join(" "));
    }
    if thread["lineage"]["relationshipToParent"] == "subagent" {
        out["next"] = json!(CHILD_PULL_REQUEST_REPORT_NEXT);
    }
    ok(out)
}
