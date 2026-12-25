//! `pull_request_create` over T3's `GitManager.createPullRequest`: push the thread's branch, or
//! `head` in its own worktree, open its pull request with the agent's title and body, make it a
//! draft when the host opened it as none, add labels, and link it. Below Full access the
//! repository's push hooks run only once the person approves them through the calling client.

use serde_json::{Value, json};

use super::ok;
use super::pull_requests::{
    CHILD_PULL_REQUEST_REPORT_NEXT, Target, dispatch, is_linked, links, project_identity,
    require_thread, resolve_target, text,
};
use crate::SharedState;
use crate::mcp::client_input::{self, Approval};
use crate::mcp::{Caller, ToolResult};
use crate::vcs::driver::{self, Opts};
use crate::vcs::push::{HOOKS, HookPolicy};
use crate::workspace::task_folders::{ProjectCommands, agent_commands};

const LABELS_NOT_ADDED: &str =
    "Its labels could not be added. Add them with pull_request_update, which says why if it fails.";
const PUSH_HOOKS_SKIPPED: &str = "The repository's push hooks were not run, because this client cannot ask a person to approve them.";
const PUSH_HOOKS_DECLINED: &str = "The person declined to run this repository's push hooks. Nothing was pushed and no PR was opened.";
const PUSH_HOOKS_UNCONFIRMED: &str = "T3 Code has no approval from the person for this repository's push hooks. Nothing was pushed and no PR was opened. Call again to ask.";
const PUSH_HOOKS_KEPT_CHANGING: &str =
    "This repository's push hooks kept changing while approval was asked. Nothing was pushed.";
/// Each request is followed by one push, so the last approval is tried too.
const PUSH_HOOKS_MAX_REQUESTS: u64 = 3;
const UNAPPROVED: &str = "GitPushHooksUnapprovedError";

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

fn push_hooks_refused(answer: Approval) -> Value {
    let (local, detail) = if answer == Approval::Declined {
        ("push-hooks-declined", PUSH_HOOKS_DECLINED)
    } else {
        ("push-hooks-unconfirmed", PUSH_HOOKS_UNCONFIRMED)
    };
    json!({"_tag": "PullRequestForgeError", "local": local, "detail": detail})
}

/// `pushHooksRequestOf`: the digest and request count a request's state carries.
fn push_hooks_request_of(state: &str) -> Option<(String, u64)> {
    let (digest, count) = state.rsplit_once(' ')?;
    if digest.is_empty() || count.starts_with('0') || !count.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some((digest.to_owned(), count.parse().ok()?))
}

/// `pushHooksNamed`: hooks kept in the checkout read as the person knows them.
fn push_hooks_named(cwd: &str, hooks: &Value) -> Value {
    let files: Vec<String> = hooks["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|file| match file.strip_prefix(cwd) {
            Some(rest) if rest.starts_with(['/', '\\']) => rest[1..].to_owned(),
            _ => file.to_owned(),
        })
        .collect();
    json!({"branch": hooks["branch"], "files": files, "commands": hooks["commands"]})
}

/// `pushHooksQuestion`: the push, the hooks named, and the start of the approval's key.
fn push_hooks_question(named: &Value, digest: &str) -> String {
    let list = |one: &str, many: &str, items: &[String]| match items {
        [] => None,
        [item] => Some(format!("{one} {item}")),
        [rest @ .., last] => Some(format!("{many} {} and {last}", rest.join(", "))),
    };
    let files: Vec<String> = named["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    // A command is quoted whole on one line, so it cannot read as part of the question.
    let commands: Vec<String> = named["commands"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|hook| {
            format!(
                "{} ({})",
                hook["name"].as_str().unwrap_or_default(),
                Value::String(hook["command"].as_str().unwrap_or_default().to_owned())
            )
        })
        .collect();
    let named_hooks: Vec<String> = [
        list("hook file", "hook files", &files),
        list("configured hook", "configured hooks", &commands),
    ]
    .into_iter()
    .flatten()
    .collect();
    let key: String = digest.chars().take(8).collect();
    format!(
        "Push {} and run this repository's {} (contents {key})?",
        named["branch"].as_str().unwrap_or_default(),
        named_hooks.join(" and its ")
    )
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
    hooks: Option<HookPolicy>,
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
        if let Some(HookPolicy::ApprovedPush(digest)) = &hooks {
            let read = crate::vcs::push_hooks::read(cwd).await.map_err(|_| {
                manager_error("Could not read the repository's push hooks. Nothing was pushed.")
            })?;
            if let Some(run) = read.run.filter(|run| Some(&run.digest) != digest.as_ref()) {
                return Err(run.unapproved(branch));
            }
        }
        let pushing = crate::vcs::push::push_current_branch(cwd, Some(branch), head, None);
        let pushed = match hooks {
            Some(policy) => HOOKS.scope(policy, pushing).await,
            None => pushing.await,
        };
        push = pushed.map_err(|cause| match cause.cause {
            Some(mut unapproved) if unapproved["_tag"] == UNAPPROVED => {
                unapproved["branch"] = json!(branch);
                unapproved
            }
            _ => manager_error(&format!("Could not push {branch}: {}", cause.detail)),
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
        thread_id: None,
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

/// An unapproved push where none can be asked about fails as any other (`createFailure`).
fn unapproved_failure(error: Value) -> Value {
    if error["_tag"] == UNAPPROVED {
        return forge_error("The repository's push hooks are not approved.");
    }
    error
}

/// `createOnceApproved`: pushes once the person approved the hooks it would run, asking again
/// when they change while asked.
async fn create_once_approved(
    state: &SharedState,
    caller: &Caller,
    cwd: &str,
    args: &Value,
    head: Option<&str>,
    hooks_skipped: &mut bool,
) -> Result<Value, Value> {
    // A client asked by the last call's answer is back with the reply. It is read before any
    // push: a decline pushes nothing, whatever the hooks are by now.
    let reply = client_input::answered(state, caller, "push-hooks");
    if let Some((_, answer)) = &reply
        && *answer != Approval::Accepted
    {
        return Err(push_hooks_refused(*answer));
    }
    let approved = reply.and_then(|(state, _)| push_hooks_request_of(&state));
    let mut requests = approved.as_ref().map_or(0, |(_, n)| *n);
    let mut approved_digest = approved.map(|(digest, _)| digest);
    loop {
        let policy = HookPolicy::ApprovedPush(approved_digest.clone());
        let outcome = match Box::pin(open(state, cwd, args, head, Some(policy))).await {
            Err(error) if error["_tag"] == UNAPPROVED => error,
            done => return done,
        };
        if requests >= PUSH_HOOKS_MAX_REQUESTS {
            return Err(json!({
                "_tag": "PullRequestForgeError",
                "local": "push-hooks-changing",
                "detail": PUSH_HOOKS_KEPT_CHANGING,
            }));
        }
        let digest = outcome["digest"].as_str().unwrap_or_default().to_owned();
        let named = push_hooks_named(cwd, &outcome);
        let answer = client_input::ask_approval(
            state,
            caller,
            "push-hooks",
            &format!("{digest} {}", requests + 1),
            &push_hooks_question(&named, &digest),
            Some(named),
        )
        .await;
        match answer {
            Approval::Accepted => {
                approved_digest = Some(digest);
                requests += 1;
            }
            Approval::Unavailable => {
                *hooks_skipped = true;
                return Box::pin(open(state, cwd, args, head, Some(HookPolicy::None)))
                    .await
                    .map_err(unapproved_failure);
            }
            // Never read: the question is this call's answer.
            Approval::Asked => return Err(forge_error("Waiting for approval.")),
            refused => return Err(push_hooks_refused(refused)),
        }
    }
}

/// `pullRequestCwd`: a multi-repository project's folder is usually not a repository itself, so
/// the PR opens from the one repository the thread works in there.
async fn pull_request_cwd(
    state: &SharedState,
    thread: &Value,
    workspace_root: &str,
    has_identity: bool,
) -> Result<String, Value> {
    let own = thread["worktreePath"]
        .as_str()
        .map_or_else(|| workspace_root.to_owned(), str::to_owned);
    // A repository with no remote also has no identity; its PR must not go to a nested one.
    if has_identity || std::path::Path::new(&own).join(".git").exists() {
        return Ok(own);
    }
    let repositories: Vec<(String, String)> = match thread["worktreePath"].as_str() {
        Some(worktree) => {
            let found = crate::workspace::projects::task_folder(state, worktree)
                .await
                .map_err(|error| {
                    json!({
                        "_tag": "PullRequestForgeError",
                        "local": "project-unreadable",
                        "detail": error["detail"].as_str().unwrap_or("Could not read task folders."),
                    })
                })?;
            found["taskFolder"]["repositories"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|repository| {
                    (
                        repository["name"].as_str().unwrap_or_default().to_owned(),
                        repository["worktreePath"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                    )
                })
                .collect()
        }
        None => {
            let project_id = thread["projectId"].as_str().unwrap_or_default().to_owned();
            let tracked: Vec<Value> = state
                .read(move |conn| {
                    conn.query_row(
                        "SELECT tracked_folders_json FROM projection_projects WHERE project_id = ?1",
                        [&project_id],
                        |row| row.get::<_, String>(0),
                    )
                })
                .await
                .ok()
                .and_then(|text| serde_json::from_str::<Vec<Value>>(&text).ok())
                .unwrap_or_default();
            crate::workspace::projects::merge_folders(
                crate::workspace::projects::discover_folders(workspace_root),
                &tracked,
            )
            .into_iter()
            .filter_map(|folder| {
                let path = folder["path"].as_str()?.to_owned();
                std::path::Path::new(&path)
                    .join(".git")
                    .exists()
                    .then(|| (folder["name"].as_str().unwrap_or_default().to_owned(), path))
            })
            .collect()
        }
    };
    match repositories.as_slice() {
        [] => Ok(own),
        [(_, path)] => Ok(path.clone()),
        several => Err(json!({
            "_tag": "PullRequestForgeError",
            "local": "several-repositories",
            "detail": format!(
                "This project's folder is not a repository and holds several ({}), so pull_request_create cannot tell which one to open a PR from.",
                several.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>().join(", ")
            ),
        })),
    }
}

/// `draftOpened`: makes the pull request a draft, and answers why when it is not one.
async fn draft_opened(
    state: &SharedState,
    project_id: &str,
    opened: &Value,
    target: &Target,
) -> Option<String> {
    let reference = crate::forge::pr_reads::Ref {
        project_id: project_id.to_owned(),
        host: Some(target.key.host.clone()),
        repository: target.key.repository.clone(),
        number: target.key.number,
        expected_account_id: None,
    };
    let is_draft = if opened["status"] == "opened_existing" {
        match crate::forge::pr_reads::summary_with(
            state,
            &reference,
            crate::forge::pr_reads::SummaryOptions {
                allow_stale: false,
                ..Default::default()
            },
        )
        .await
        {
            Ok(summary) => summary["isDraft"] == true,
            Err(error) => return Some(error["detail"].as_str().unwrap_or_default().to_owned()),
        }
    } else {
        false
    };
    if is_draft {
        return None;
    }
    let payload = json!({
        "projectId": project_id,
        "host": target.key.host,
        "repository": target.key.repository,
        "number": target.key.number,
        "action": "draft",
    });
    crate::forge::pr_actions::dispatch(state, &reference, &payload)
        .await
        .err()
        .map(|error| error["detail"].as_str().unwrap_or_default().to_owned())
}

pub async fn pull_request_create(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    super::access::capability_writer(state, caller).await?;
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
    let own = pull_request_cwd(state, &thread, &row.workspace_root, identity.is_some()).await?;
    let head = text(args, "head").map(str::trim).filter(|h| !h.is_empty());
    let cwd = match head {
        Some(head) => worktree_of_branch(&own, head).await?,
        None => own,
    };
    if args["private"] == true {
        // Only TanStack Source keeps private change requests, and this server has no driver for it.
        let kind = crate::vcs::pr_step::Forge::detect(state, &cwd).await.kind;
        let (label, plural) = match kind {
            "github" => ("GitHub", "pull requests"),
            "gitlab" => ("GitLab", "merge requests"),
            "azure-devops" => ("Azure DevOps", "pull requests"),
            "bitbucket" => ("Bitbucket", "pull requests"),
            "forgejo" => ("Forgejo", "pull requests"),
            "gitcafe" => ("GitCafe", "pull requests"),
            "cursor-origin" => ("Cursor Origin", "pull requests"),
            "tanstack-source" => ("TanStack Source", "pull requests"),
            _ => ("source control", "change requests"),
        };
        return Err(manager_error(&format!(
            "{label} has no private {plural}. Nothing was pushed. Leave out private to open a public one."
        )));
    }
    // Below Full access the agent's own commands wait for a person, so the hooks do too.
    let full_access = agent_commands(&thread["linkOrigin"], &thread) == ProjectCommands::Permitted;
    let mut hooks_skipped = false;
    let opened = if full_access {
        open(state, &cwd, args, head, None)
            .await
            .map_err(unapproved_failure)?
    } else {
        create_once_approved(state, caller, &cwd, args, head, &mut hooks_skipped).await?
    };
    let Some(url) = opened["url"].as_str() else {
        let not_drafted = if args["draft"] == true && opened["status"] != "created" {
            " It was not made a draft."
        } else {
            ""
        };
        return Err(forge_error(&format!(
            "The host accepted the PR but does not list it yet. Find it with pull_request_list.{not_drafted}"
        )));
    };
    let target: Target = resolve_target(&json!({"url": url}), identity.as_ref())?;
    // A host that opens drafts did so when it was created; one it reopened is converted here.
    let opened_as_draft = opened["status"] == "created";
    let not_drafted = if args["draft"] == true && !opened_as_draft {
        draft_opened(state, &project_id, &opened, &target).await
    } else {
        None
    };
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
    let not_drafted = not_drafted.map(|why| {
        format!("It is open, and was not made a draft: {why} Say so, and leave it open.")
    });
    if let Some(why) = &not_drafted {
        notes.push(why);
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
