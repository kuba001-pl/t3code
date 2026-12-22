//! Routes the pull request reads of one pull request (`ws.ts` `pullRequests.*` handlers wrapped
//! in `withPullRequestViewer`) to their services.

use serde_json::{Value, json};

use super::pr_details as details;
use super::pr_reads::{Ref, verify_account};
use crate::SharedState;
use crate::auth::Session;
use crate::rpc::Reply;
use crate::workspace::wire::{die, fail, require, success};

const READ: &str = "orchestration:read";
const OPERATE: &str = "orchestration:operate";
const WRITE: &str = "source-control:write";

fn reply(result: Result<Value, Value>) -> Reply {
    match result {
        Ok(value) => success(value),
        Err(error) => fail(error),
    }
}

fn required_str<'a>(payload: &'a Value, key: &str) -> Result<&'a str, Reply> {
    let value = crate::forge::non_blank_string(payload, key)?;
    Ok(value.trim())
}

fn optional_query(payload: &Value) -> Result<Option<String>, Reply> {
    match &payload["query"] {
        Value::Null => Ok(None),
        Value::String(q) if !q.trim().is_empty() && q.trim().chars().count() <= 100 => {
            Ok(Some(q.trim().to_owned()))
        }
        Value::String(q) if q.trim().is_empty() => Err(die(
            "Expected a non-blank string\n  at [\"query\"]".to_owned(),
        )),
        _ => Err(die(
            "Expected a string at most 100 character(s) long\n  at [\"query\"]".to_owned(),
        )),
    }
}

/// `PullRequestDiffFileContentsInput` past the pull request reference.
fn diff_file_input(payload: &Value) -> Result<(), Reply> {
    const CHANGE_TYPES: [&str; 5] = ["change", "rename-pure", "rename-changed", "new", "deleted"];
    match &payload["commit"] {
        Value::Null => {}
        Value::String(commit) if !commit.trim().is_empty() => {}
        _ => {
            return Err(die(
                "Expected a non-blank string\n  at [\"commit\"]".to_owned()
            ));
        }
    }
    match &payload["changeType"] {
        Value::Null => return Err(die("Missing key\n  at [\"changeType\"]".to_owned())),
        Value::String(kind) if CHANGE_TYPES.contains(&kind.as_str()) => {}
        _ => {
            return Err(die(
                "Expected \"change\" | \"rename-pure\" | \"rename-changed\" | \"new\" | \"deleted\"\n  at [\"changeType\"]"
                    .to_owned(),
            ));
        }
    }
    for key in ["oldPath", "newPath"] {
        match &payload[key] {
            Value::Null => return Err(die(format!("Missing key\n  at [\"{key}\"]"))),
            Value::String(path) if !path.is_empty() => {}
            _ => {
                return Err(die(format!(
                    "Expected a value with a length of at least 1\n  at [\"{key}\"]"
                )));
            }
        }
    }
    Ok(())
}

/// `pullRequestsReviewGuide`: the stored guide and the current head (`PullRequestReviewGuideService.get`).
pub(crate) async fn review_guide(state: &SharedState, reference: &Ref) -> Result<Value, Value> {
    let key = guide_key(state, reference).await?;
    let (guide, detail) = tokio::join!(
        stored_guide(state, &key),
        super::pr_detail::detail(state, reference)
    );
    let guide = guide?;
    let detail = detail?;
    let run_key = format!("{}/{}#{}", key.host, key.repository, key.number);
    let run = guide_runs()
        .lock()
        .expect("guide runs")
        .get(&run_key)
        .cloned()
        .unwrap_or(Value::Null);
    Ok(json!({
        "guide": guide,
        "run": run,
        "currentHeadSha": detail["headSha"].as_str(),
    }))
}

async fn guide_key(state: &SharedState, reference: &Ref) -> Result<super::pr_linked::Key, Value> {
    let identity = super::pr_linked::project_identity(state, &reference.project_id).await;
    let key = identity.as_ref().and_then(|identity| {
        super::pr_linked::sync_key(
            reference.host.as_deref(),
            &reference.repository,
            reference.number,
            identity.as_ref(),
        )
    });
    key.ok_or_else(|| {
        details::operation_error(
            "reviewGuide",
            "Could not identify this pull request's host.",
        )
    })
}

async fn stored_guide(state: &SharedState, key: &super::pr_linked::Key) -> Result<Value, Value> {
    let (host, repository, number) = (key.host.clone(), key.repository.clone(), key.number as i64);
    let row = state
        .read(move |conn| {
            let mut statement = conn.prepare(
                "SELECT guide_json FROM pull_request_review_guides
                 WHERE host = ?1 AND repository = ?2 AND number = ?3",
            )?;
            let mut rows = statement.query(rusqlite::params![host, repository, number])?;
            Ok(match rows.next()? {
                Some(row) => Some(row.get::<_, String>(0)?),
                None => None,
            })
        })
        .await
        .map_err(|_| {
            details::operation_error("reviewGuide", "Could not read the stored review guide.")
        })?;
    Ok(row
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or(Value::Null))
}

/// `PullRequestReviewGuideService.generate` up to the run it would start.
pub async fn generate_review_guide(state: &SharedState, reference: &Ref) -> Result<Value, Value> {
    let operation = "generateReviewGuide";
    let settings = crate::forge::settings(state);
    if settings["reviewGuidesEnabled"] != json!(true) {
        return Err(details::operation_error(
            operation,
            "Review guides are off. Turn them on in Settings → Source control & issues.",
        ));
    }
    let key = guide_key(state, reference).await?;
    let identity = super::pr_linked::project_identity(state, &reference.project_id)
        .await
        .flatten();
    let own = identity.as_ref().is_some_and(|identity| {
        identity["canonicalKey"].as_str() == Some(&format!("{}/{}", key.host, key.repository))
    });
    if !own {
        return Err(details::operation_error(
            operation,
            "Guides are written from this project's checkout, and this pull request is in another repository. Write it from a project that is a checkout of that repository.",
        ));
    }
    super::pull_requests::invalidate_ref(state, reference).await;
    let (detail, stored) = tokio::join!(
        super::pr_detail::detail(state, reference),
        stored_guide(state, &key)
    );
    let detail = detail?;
    let Some(head) = detail["headSha"].as_str().map(str::to_owned) else {
        return Err(details::operation_error(
            operation,
            "This host did not report the pull request's head commit.",
        ));
    };
    let stored = stored.unwrap_or(Value::Null);
    let running = json!({"_tag": "Running", "headSha": head, "startedAt": crate::time::now_iso()});
    let run_key = format!("{}/{}#{}", key.host, key.repository, key.number);
    // Claim with the head read again, so a stale click cannot replace a newer head's run.
    let latest = super::pr_detail::detail(state, reference).await?;
    if latest["headSha"].as_str() != Some(head.as_str()) {
        return Err(details::operation_error(
            operation,
            "The pull request changed while the guide was starting. Try again.",
        ));
    }
    {
        let mut runs = guide_runs().lock().expect("guide runs");
        if let Some(existing) = runs
            .get(&run_key)
            .filter(|run| run["_tag"] == "Running" && run["headSha"] == head.as_str())
        {
            return Ok(json!({
                "guide": stored,
                "run": existing,
                "currentHeadSha": head,
                "started": false,
            }));
        }
        runs.insert(run_key.clone(), running.clone());
    }
    let (task_state, task_reference, task_running) =
        (state.clone(), reference.clone(), running.clone());
    tokio::spawn(async move {
        let detail = write_review_guide(&task_state, &task_reference, &detail).await;
        let mut runs = guide_runs().lock().expect("guide runs");
        if runs.get(&run_key) == Some(&task_running) {
            runs.insert(
                run_key,
                json!({
                    "_tag": "Failed",
                    "headSha": task_running["headSha"],
                    "failedAt": crate::time::now_iso(),
                    "detail": detail,
                }),
            );
        }
    });
    Ok(json!({"guide": stored, "run": running, "currentHeadSha": head, "started": true}))
}

/// The runs `PullRequestReviewGuideService` holds, by pull request; finished ones are dropped and
/// failed ones kept.
fn guide_runs() -> &'static std::sync::Mutex<std::collections::HashMap<String, Value>> {
    static RUNS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, Value>>> =
        std::sync::OnceLock::new();
    RUNS.get_or_init(Default::default)
}

/// `PullRequestReviewGuideService.write` as far as this server goes: it reads what the guide is
/// written from and finds the head commit in the project's checkout, but a guide needs a coding
/// agent investigating a checkout, which is not ported, so every run fails. Returns the failure's
/// detail.
async fn write_review_guide(state: &SharedState, reference: &Ref, detail: &Value) -> String {
    let _ = tokio::join!(
        super::pr_activity::activity(state, reference),
        super::pr_reads::stack(state, reference)
    );
    let project = super::pull_requests::project_rows(
        state,
        Some(std::slice::from_ref(&reference.project_id)),
    )
    .await
    .into_iter()
    .next();
    if let Some(project) = project {
        let identity = super::identity::resolve(&project.workspace_root).await;
        let locator = identity.map_or(Value::Null, |identity| identity["locator"].clone());
        let head = detail["headSha"].as_str().unwrap_or_default();
        let run_id = uuid::Uuid::new_v4().to_string();
        if let Err(failure) =
            checkout_head(&project.workspace_root, &locator, detail, head, &run_id).await
        {
            return failure;
        }
    }
    let settings = crate::server_config::read_settings(&state.config.settings_path());
    let providers = crate::server_config::read_providers(&state.config.caches_dir(), &settings);
    let ready = providers.iter().any(|provider| {
        matches!(provider["driver"].as_str(), Some("codex" | "claudeAgent"))
            && provider["enabled"] == true
            && provider["installed"] == true
            && provider["auth"]["status"] != "unauthenticated"
            && provider["status"] != "error"
    });
    if ready {
        "Review guide generation is not supported by this server yet.".to_owned()
    } else {
        "Review guides need a coding agent that can read the checkout. None is ready. Pick Codex or Claude as the review guide model in Settings → Source control & issues.".to_owned()
    }
}

async fn guide_git(
    operation: &str,
    cwd: &str,
    args: &[&str],
    timeout_ms: Option<u64>,
) -> Result<String, String> {
    let opts = crate::vcs::driver::Opts {
        timeout_ms,
        ..Default::default()
    };
    crate::vcs::driver::exec(operation, cwd, args, opts)
        .await
        .map(|out| out.stdout)
        .map_err(|error| error.detail)
}

/// `PullRequestReviewGuideService.checkoutHead` up to finding the head commit. Node then adds a
/// scratch worktree for the agent and removes it after; without an agent that is skipped.
async fn checkout_head(
    root: &str,
    locator: &Value,
    detail: &Value,
    head: &str,
    run_id: &str,
) -> Result<(), String> {
    let names = guide_git(
        "PullRequestReviewGuideService.listRemotes",
        root,
        &["remote"],
        None,
    )
    .await?;
    let locator_name = locator["remoteName"].as_str().unwrap_or_default();
    let locator_url = locator["remoteUrl"].as_str().unwrap_or_default();
    let candidates = std::iter::once(locator_name).chain(
        names
            .split('\n')
            .filter(|name| !name.is_empty() && *name != locator_name),
    );
    let matches = |url: Result<String, String>| {
        url.is_ok_and(|url| {
            super::identity::without_credentials(url.split('\n').next().unwrap_or("").trim())
                == locator_url
        })
    };
    let mut remote = None;
    for name in candidates {
        let config_key = format!("remote.{name}.url");
        let get_url = ["remote", "get-url", "--", name];
        let get_config = ["config", "--get-all", config_key.as_str()];
        let operation = "PullRequestReviewGuideService.remoteUrl";
        let (by_name, by_config) = tokio::join!(
            guide_git(operation, root, &get_url, None),
            guide_git(operation, root, &get_config, None),
        );
        if matches(by_name) || matches(by_config) {
            remote = Some(name.to_owned());
            break;
        }
    }
    let Some(remote) = remote else {
        return Err(
            "This project's checkout no longer has a remote for the pull request's repository."
                .to_owned(),
        );
    };
    let base = detail["baseBranch"].as_str().unwrap_or_default();
    guide_git(
        "PullRequestReviewGuideService.checkBaseBranch",
        root,
        &["check-ref-format", "--branch", base],
        None,
    )
    .await?;
    if base.starts_with('+') || base.contains(':') {
        return Err("The pull request's base branch name is not one git can fetch.".to_owned());
    }
    let base_ref = format!("refs/t3/review-guide/{run_id}/base");
    let found = fetch_base_and_head(root, &remote, detail, head, base, &base_ref).await;
    let _ = guide_git(
        "PullRequestReviewGuideService.dropBaseRef",
        root,
        &["update-ref", "-d", &base_ref],
        None,
    )
    .await;
    found
}

async fn guide_fetch(root: &str, remote: &str, refspec: &str) -> Result<(), String> {
    guide_git(
        "PullRequestReviewGuideService.fetch",
        root,
        &["fetch", "--quiet", "--no-tags", "--", remote, refspec],
        Some(5 * 60_000),
    )
    .await
    .map(drop)
}

/// `resolveHead`: rev-parse prefers same-named branches and tags over short hashes.
async fn resolve_guide_head(root: &str, sha: &str) -> Result<(), String> {
    let commit = crate::vcs::worktree::resolve_commit(root, sha)
        .await
        .map_err(|error| error.detail)?;
    if commit.starts_with(sha) {
        Ok(())
    } else {
        Err(format!(
            "{sha} names {commit} here, a branch or tag rather than the commit."
        ))
    }
}

async fn fetch_base_and_head(
    root: &str,
    remote: &str,
    detail: &Value,
    head: &str,
    base: &str,
    base_ref: &str,
) -> Result<(), String> {
    guide_fetch(root, remote, &format!("+refs/heads/{base}:{base_ref}")).await?;
    crate::vcs::worktree::resolve_commit(root, base_ref)
        .await
        .map_err(|error| error.detail)?;
    let number = detail["number"].as_u64().unwrap_or_default();
    let sha = head.to_lowercase();
    if !(7..=64).contains(&sha.len()) || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "The host reported a head for #{number} that is not a commit hash."
        ));
    }
    let branch = detail["headBranch"].as_str().unwrap_or_default();
    let branch_ref = format!("refs/heads/{branch}");
    let head_ref = match detail["provider"].as_str() {
        Some("github" | "forgejo" | "tanstack-source") => Some(format!("refs/pull/{number}/head")),
        Some("gitlab") => Some(format!("refs/merge-requests/{number}/head")),
        _ => None,
    };
    let fetch_and_resolve = |refspec: String| {
        let sha = sha.clone();
        async move {
            guide_fetch(root, remote, &refspec).await?;
            resolve_guide_head(root, &sha).await
        }
    };
    let mut failures = Vec::new();
    match resolve_guide_head(root, &sha).await {
        Ok(()) => return Ok(()),
        Err(failure) => failures.push(format!("local objects: {failure}")),
    }
    if sha.len() == 40 || sha.len() == 64 {
        match fetch_and_resolve(sha.clone()).await {
            Ok(()) => return Ok(()),
            Err(failure) => failures.push(format!("the commit: {failure}")),
        }
    }
    let from_branch = async {
        guide_git(
            "PullRequestReviewGuideService.checkHeadBranch",
            root,
            &["check-ref-format", &branch_ref],
            None,
        )
        .await?;
        fetch_and_resolve(branch_ref.clone()).await
    };
    match from_branch.await {
        Ok(()) => return Ok(()),
        Err(failure) => failures.push(format!("branch {branch}: {failure}")),
    }
    if let Some(head_ref) = head_ref {
        match fetch_and_resolve(head_ref.clone()).await {
            Ok(()) => return Ok(()),
            Err(failure) => failures.push(format!("{head_ref}: {failure}")),
        }
    }
    Err(format!(
        "Could not find head {sha} of #{number}. {}",
        failures.join(" ")
    ))
}

pub async fn dispatch(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Option<Reply> {
    let scope = match tag {
        "pullRequests.detail"
        | "pullRequests.checks"
        | "pullRequests.filterOptions"
        | "pullRequests.reviewerCandidates"
        | "pullRequests.labelCandidates"
        | "pullRequests.filesViewed"
        | "pullRequests.changeBreakdown"
        | "pullRequests.threadComments"
        | "pullRequests.linkedThreads"
        | "pullRequests.subscribeLinkedThreadRefreshes"
        | "pullRequests.activity"
        | "pullRequests.diffFileContents"
        | "pullRequests.reviewGuide" => READ,
        "pullRequests.generateReviewGuide" => OPERATE,
        "pullRequests.comment"
        | "pullRequests.runAction"
        | "pullRequests.update"
        | "pullRequests.updateComment"
        | "pullRequests.submitReview"
        | "pullRequests.replyToThread"
        | "pullRequests.setThreadResolution"
        | "pullRequests.setReaction"
        | "pullRequests.requestReviewers"
        | "pullRequests.setLabels"
        | "pullRequests.setFilesViewed" => WRITE,
        _ => return None,
    };
    if let Some(denied) = require(session, &[scope]) {
        return Some(denied);
    }
    if tag == "pullRequests.subscribeLinkedThreadRefreshes" {
        return Some(super::pr_linked::subscribe());
    }
    if tag == "pullRequests.filterOptions" {
        if !matches!(
            payload["kind"].as_str(),
            Some("labels" | "authors" | "references")
        ) {
            return Some(die(
                "Expected \"labels\" | \"authors\" | \"references\"\n  at [\"kind\"]".to_owned(),
            ));
        }
        if let Err(reply) = optional_query(payload) {
            return Some(reply);
        }
        return Some(success(details::filter_options(state, payload).await));
    }
    if tag == "pullRequests.runAction"
        && let Err(defect) = super::pr_actions::check_stack(payload)
    {
        return Some(die(defect));
    }
    let reference = match Ref::from_payload(payload) {
        Ok(reference) => reference,
        Err(reply) => return Some(reply),
    };
    if tag == "pullRequests.runAction"
        && let Err(defect) = super::pr_actions::check_action(payload)
    {
        return Some(die(defect));
    }
    if tag == "pullRequests.linkedThreads" {
        let key = super::pr_linked::resolve_sync_key(
            state,
            &reference.project_id,
            reference.host.as_deref(),
            &reference.repository,
            reference.number,
        )
        .await;
        return Some(match key {
            None => success(json!({"threads": []})),
            Some(key) => reply(super::pr_linked::linked_pull_request_threads(state, key).await),
        });
    }
    let account = match verify_account(state, &reference).await {
        Ok(account) => account,
        Err(error) => return Some(fail(error)),
    };
    let run = on_pull_request(state, scope, tag, &reference, payload);
    Some(super::github::pinned(account, run).await)
}

/// A call about one pull request, under the account it named.
async fn on_pull_request(
    state: &SharedState,
    scope: &str,
    tag: &str,
    reference: &Ref,
    payload: &Value,
) -> Reply {
    if let Some(write) = tag.strip_prefix("pullRequests.")
        && WRITE == scope
    {
        return reply(if write == "runAction" {
            super::pr_actions::dispatch(state, reference, payload).await
        } else {
            super::pr_writes::dispatch(state, write, reference, payload).await
        });
    }
    match tag {
        "pullRequests.detail" => reply(super::pr_detail::detail(state, reference).await),
        "pullRequests.checks" => reply(super::pr_detail::checks(state, reference).await),
        "pullRequests.reviewerCandidates" => match optional_query(payload) {
            Ok(query) => {
                reply(details::reviewer_candidates(state, reference, query.as_deref()).await)
            }
            Err(reply) => reply,
        },
        "pullRequests.labelCandidates" => reply(details::label_candidates(state, reference).await),
        "pullRequests.filesViewed" => reply(details::files_viewed(state, reference).await),
        "pullRequests.changeBreakdown" => reply(details::change_breakdown(state, reference).await),
        "pullRequests.threadComments" => {
            let thread = match required_str(payload, "threadId") {
                Ok(v) => v,
                Err(reply) => return reply,
            };
            let cursor = match required_str(payload, "cursor") {
                Ok(v) => v,
                Err(reply) => return reply,
            };
            reply(details::thread_comments(state, reference, thread, cursor).await)
        }
        "pullRequests.activity" => reply(super::pr_activity::activity(state, reference).await),
        "pullRequests.diffFileContents" => {
            if let Err(reply) = diff_file_input(payload) {
                return reply;
            }
            reply(super::pr_diff::diff_file_contents(state, reference, payload).await)
        }
        "pullRequests.reviewGuide" => reply(review_guide(state, reference).await),
        _ => reply(generate_review_guide(state, reference).await),
    }
}
