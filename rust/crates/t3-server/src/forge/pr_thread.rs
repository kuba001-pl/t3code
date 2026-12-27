//! `git.preparePullRequestThread` (`GitManager.preparePullRequestThread` with the git core and
//! GitHub provider steps it uses): check a pull request out in this checkout (`local`) or in a
//! worktree of its own (`worktree`), reusing a worktree that already has its branch.
#![allow(clippy::result_large_err)]

use std::collections::HashSet;
use std::path::Path;

use serde_json::{Value, json};

use crate::SharedState;
use crate::forge::git_pull_requests::{
    context_host, merge_request_project, provider_error, resolved_pull_request,
};
use crate::forge::github::{self, pulls, repository};
use crate::forge::gitlab;
use crate::forge::kinds;
use crate::vcs::driver::{self, GitCommandError, Opts, trim_ascii};
use crate::vcs::worktree::resolve_commit;

const OPERATION: &str = "preparePullRequestThread";

/// The change request as `getChangeRequest` returned it, with the head remote info.
struct Pr {
    number: u64,
    url: String,
    head_branch: String,
    state: String,
    head_sha: Option<String>,
    cross: Option<bool>,
    head_nwo: Option<String>,
    head_owner: Option<String>,
    resolved: Value,
}

impl Pr {
    fn from_record(record: &Value) -> Self {
        let text = |key: &str| record[key].as_str().map(str::to_owned);
        Self {
            number: record["number"].as_u64().unwrap_or_default(),
            url: text("url").unwrap_or_default(),
            head_branch: text("headRefName").unwrap_or_default(),
            state: text("state").unwrap_or_else(|| "open".into()),
            head_sha: text("headSha"),
            cross: record["isCrossRepository"].as_bool(),
            head_nwo: text("headRepositoryNameWithOwner")
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            head_owner: text("headRepositoryOwnerLogin"),
            resolved: resolved_pull_request(record),
        }
    }

    fn is_cross(&self) -> bool {
        self.cross == Some(true)
    }
}

/// `GitManagerError`.
fn manager_error(cwd: &str, detail: &str, cause: Option<Value>) -> Value {
    let mut error = json!({
        "_tag": "GitManagerError",
        "operation": OPERATION,
        "cwd": cwd,
        "detail": detail,
    });
    if let Some(cause) = cause {
        error["cause"] = cause;
    }
    error
}

fn is_commit_sha(value: &str) -> bool {
    (7..=64).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

async fn git(operation: &str, cwd: &str, args: &[&str]) -> Result<String, GitCommandError> {
    driver::exec(operation, cwd, args, Opts::default())
        .await
        .map(|out| out.stdout)
}

async fn git_with(
    operation: &str,
    cwd: &str,
    args: &[&str],
    fallback: &str,
) -> Result<String, GitCommandError> {
    driver::exec(
        operation,
        cwd,
        args,
        Opts {
            fallback_detail: Some(fallback.into()),
            ..Opts::default()
        },
    )
    .await
    .map(|out| out.stdout)
}

fn canonical(path: &str) -> String {
    std::fs::canonicalize(path).map_or_else(|_| path.to_owned(), |p| p.to_string_lossy().into())
}

async fn primary_remote(cwd: &str) -> Result<String, GitCommandError> {
    crate::vcs::worktree::resolve_primary_remote_name(cwd).await
}

/// `fetchRemoteTrackingBranch`.
async fn fetch_remote_tracking_branch(
    cwd: &str,
    remote: &str,
    branch: &str,
) -> Result<(), GitCommandError> {
    let refspec = format!("+refs/heads/{branch}:refs/remotes/{remote}/{branch}");
    let args = ["fetch", "--quiet", "--no-tags", "--", remote, &refspec];
    let result = driver::exec(
        "GitVcsDriver.fetchRemoteTrackingBranch",
        cwd,
        &args,
        Opts {
            timeout_ms: Some(120_000),
            ..Opts::lenient()
        },
    )
    .await?;
    if result.exit_code == 0 {
        return Ok(());
    }
    Err(GitCommandError {
        argument_count: Some(args.len()),
        exit_code: Some(result.exit_code),
        stdout_length: Some(driver::js_len(&result.stdout)),
        stderr_length: Some(driver::js_len(&result.stderr)),
        ..GitCommandError::new(
            "GitVcsDriver.fetchRemoteTrackingBranch",
            "git",
            cwd,
            crate::vcs::refs::fetch_failure_detail(&result.stderr).unwrap_or("Git command failed."),
        )
    })
}

/// `setBranchUpstream`.
async fn set_branch_upstream(
    cwd: &str,
    branch: &str,
    remote: &str,
    remote_branch: &str,
) -> Result<(), GitCommandError> {
    let target = format!("refs/remotes/{remote}/{remote_branch}");
    let args = ["branch", "--set-upstream-to", &target, "--", branch];
    let first = driver::exec(
        "GitVcsDriver.setBranchUpstream",
        cwd,
        &args,
        Opts::lenient(),
    )
    .await?;
    if first.exit_code == 0 {
        return Ok(());
    }
    if first.stderr.lines().any(|line| {
        line.starts_with("fatal: cannot set up tracking information; starting point '")
            && line.ends_with("' is not a branch")
    }) {
        let key = format!("remote.{remote}.fetch");
        let mapping =
            format!("+refs/heads/{remote_branch}*:refs/remotes/{remote}/{remote_branch}*");
        git(
            "GitVcsDriver.setBranchUpstream.addFetchMapping",
            cwd,
            &["config", "--add", &key, &mapping],
        )
        .await?;
    }
    git("GitVcsDriver.setBranchUpstream", cwd, &args)
        .await
        .map(|_| ())
}

/// `createBranchAt`: the branch, tracking its start point when that is a remote branch.
async fn create_branch(
    operation: &str,
    cwd: &str,
    branch: &str,
    start: &str,
) -> Result<(), GitCommandError> {
    let start = if start == "-" { "@{-1}" } else { start };
    git_with(
        operation,
        cwd,
        &["branch", "--no-track", "--", branch, start],
        "git branch create failed",
    )
    .await?;
    let resolved = driver::exec(
        &format!("{operation}.resolveStartPoint"),
        cwd,
        &["rev-parse", "--symbolic-full-name", start],
        Opts::lenient(),
    )
    .await?;
    let start_ref = if resolved.exit_code == 0 {
        trim_ascii(&resolved.stdout).to_owned()
    } else {
        String::new()
    };
    if start_ref.starts_with("refs/remotes/") {
        let upstream = format!("--set-upstream-to={start_ref}");
        let _ = git(
            &format!("{operation}.track"),
            cwd,
            &["branch", &upstream, "--", branch],
        )
        .await;
    }
    Ok(())
}

/// `fetchRemoteBranch`: the remote branch fetched into its tracking ref and a local branch.
async fn fetch_remote_branch(
    cwd: &str,
    remote: &str,
    remote_branch: &str,
    local_branch: &str,
) -> Result<(), GitCommandError> {
    let refspec = format!("+refs/heads/{remote_branch}:refs/remotes/{remote}/{remote_branch}");
    git(
        "GitVcsDriver.fetchRemoteBranch.fetch",
        cwd,
        &["fetch", "--quiet", "--no-tags", "--", remote, &refspec],
    )
    .await?;
    let target = format!("{remote}/{remote_branch}");
    if !driver::branch_exists(cwd, local_branch).await {
        return create_branch(
            "GitVcsDriver.fetchRemoteBranch.materialize",
            cwd,
            local_branch,
            &target,
        )
        .await;
    }
    git(
        "GitVcsDriver.fetchRemoteBranch.materialize",
        cwd,
        &["branch", "--force", "--", local_branch, &target],
    )
    .await
    .map(|_| ())
}

/// `fetchRefIntoBranch`.
async fn fetch_ref_into_branch(
    cwd: &str,
    reference: &str,
    remote: Option<&str>,
    branch: &str,
) -> Result<(), GitCommandError> {
    let remote = match remote {
        Some(remote) => remote.to_owned(),
        None => primary_remote(cwd).await?,
    };
    let refspec = format!("+{reference}:refs/heads/{branch}");
    git_with(
        "GitVcsDriver.fetchRefIntoBranch",
        cwd,
        &["fetch", "--quiet", "--no-tags", "--", &remote, &refspec],
        "git fetch ref into branch failed",
    )
    .await
    .map(|_| ())
}

/// `fetchRefCommit`: the ref lands in FETCH_HEAD, readable while its branch is checked out.
async fn fetch_ref_commit(
    cwd: &str,
    reference: &str,
    remote: Option<&str>,
) -> Result<String, GitCommandError> {
    let remote = match remote {
        Some(remote) => remote.to_owned(),
        None => primary_remote(cwd).await?,
    };
    git_with(
        "GitVcsDriver.fetchRefCommit",
        cwd,
        &["fetch", "--quiet", "--no-tags", "--", &remote, reference],
        "git fetch ref failed",
    )
    .await?;
    resolve_commit(cwd, "FETCH_HEAD").await
}

/// `changeRequestHeadRef`, on the checkout's primary remote.
fn head_ref(pr: &Pr) -> String {
    if merge_request_project(&pr.url).is_some() {
        format!("refs/merge-requests/{}/head", pr.number)
    } else {
        format!("refs/pull/{}/head", pr.number)
    }
}

async fn fetch_head_commit(cwd: &str, pr: &Pr) -> Result<String, GitCommandError> {
    fetch_ref_commit(cwd, &head_ref(pr), None).await
}

/// `refreshCheckedOutBranch`: moves a clean checkout onto `target`, fast-forward or (when its
/// head is still `reset_when`) by reset. `(moved, on_target)`.
async fn refresh_checked_out_branch(
    cwd: &str,
    branch: Option<&str>,
    target: &str,
    reset_when: Option<&str>,
) -> Result<(bool, bool), GitCommandError> {
    let head_ref = || async {
        driver::exec(
            "GitVcsDriver.refreshCheckedOutBranch.headRef",
            cwd,
            &["symbolic-ref", "--quiet", "HEAD"],
            Opts {
                timeout_ms: Some(5_000),
                ..Opts::lenient()
            },
        )
        .await
        .map(|r| (r.exit_code == 0).then(|| r.stdout.trim().to_owned()))
    };
    let head = resolve_commit(cwd, "HEAD").await?;
    if head == target {
        let Some(branch) = branch else {
            return Ok((false, true));
        };
        let branch_ref = format!("refs/heads/{branch}");
        let on_target = head_ref().await?.as_deref() == Some(branch_ref.as_str())
            && resolve_commit(cwd, &branch_ref).await? == target
            && head_ref().await?.as_deref() == Some(branch_ref.as_str());
        return Ok((false, on_target));
    }
    let changes = git(
        "GitVcsDriver.refreshCheckedOutBranch.status",
        cwd,
        &["status", "--porcelain"],
    )
    .await?;
    if !changes.trim().is_empty() {
        return Ok((false, false));
    }
    let is_ancestor = driver::exec(
        "GitVcsDriver.refreshCheckedOutBranch.isAncestor",
        cwd,
        &["merge-base", "--is-ancestor", &head, target],
        Opts::lenient(),
    )
    .await?
    .exit_code
        == 0;
    if !is_ancestor && Some(head.as_str()) != reset_when {
        return Ok((false, false));
    }
    let lock_failed = || {
        GitCommandError::new(
            "GitVcsDriver.refreshCheckedOutBranch.lockIndex",
            "lock index",
            cwd,
            "Git index is locked by another command.",
        )
    };
    let index_rel = git(
        "GitVcsDriver.refreshCheckedOutBranch.indexPath",
        cwd,
        &["rev-parse", "--git-path", "index"],
    )
    .await?;
    let physical = std::fs::canonicalize(cwd).map_err(|_| lock_failed())?;
    let index_path = physical.join(index_rel.trim());
    let lock_path = std::path::PathBuf::from(format!("{}.lock", index_path.display()));
    // Holding index.lock keeps git switch, merge and reset from starting while HEAD moves.
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        let mut lock = options.open(&lock_path).map_err(|_| lock_failed())?;
        let copied = std::fs::File::open(&index_path)
            .and_then(|mut index| std::io::copy(&mut index, &mut lock))
            .and_then(|_| std::fs::metadata(&index_path))
            .and_then(|meta| {
                lock.set_times(
                    std::fs::FileTimes::new()
                        .set_accessed(meta.accessed()?)
                        .set_modified(meta.modified()?),
                )
            });
        if copied.is_err() {
            let _ = std::fs::remove_file(&lock_path);
            return Err(lock_failed());
        }
    }
    let lock_str = lock_path.to_string_lossy().into_owned();
    let result = async {
        let locked_ref = head_ref().await?;
        let locked_head = resolve_commit(cwd, "HEAD").await?;
        if locked_head != head
            || branch.is_some_and(|b| locked_ref.as_deref() != Some(&format!("refs/heads/{b}")))
        {
            return Ok((false, false));
        }
        if !is_ancestor {
            git_with(
                "GitVcsDriver.refreshCheckedOutBranch.keepPrevious",
                cwd,
                &["update-ref", "refs/t3code/pre-refresh", &head],
                "git failed to record the previous checkout commit",
            )
            .await?;
        }
        let checkout = |from: String, to: String| {
            let lock_str = lock_str.clone();
            async move {
                driver::exec(
                    "GitVcsDriver.refreshCheckedOutBranch.move",
                    cwd,
                    &["read-tree", "-m", "-u", &from, &to],
                    Opts {
                        env: vec![("GIT_INDEX_FILE".into(), lock_str)],
                        timeout_ms: Some(u64::MAX / 4),
                        fallback_detail: Some(
                            "git failed to move the checkout onto the pull request head".into(),
                        ),
                        ..Opts::default()
                    },
                )
                .await
            }
        };
        checkout(head.clone(), target.to_owned()).await?;
        let message = format!("refresh: moving to {target}");
        let mut args = vec!["update-ref", "-m", &message];
        match &locked_ref {
            Some(reference) => args.push(reference),
            None => args.extend(["--no-deref", "HEAD"]),
        }
        args.extend([target, head.as_str()]);
        if let Err(error) = git_with(
            "GitVcsDriver.refreshCheckedOutBranch.moveRef",
            cwd,
            &args,
            "git failed to move the branch onto the pull request head",
        )
        .await
        {
            let _ = checkout(target.to_owned(), head.clone()).await;
            return Err(error);
        }
        std::fs::rename(&lock_path, &index_path).map_err(|_| lock_failed())?;
        Ok((true, true))
    }
    .await;
    if lock_path.exists() {
        let _ = std::fs::remove_file(&lock_path);
    }
    result
}

/// `getRepositoryCloneUrls` for GitHub: `(url, sshUrl)`.
async fn clone_urls(
    settings: &Value,
    cwd: &str,
    repository: &str,
    host: Option<&str>,
) -> Result<(String, String), Value> {
    let fallback = match host {
        Some(host) => host.to_owned(),
        None => repository::resolve_for_checkout(cwd, None)
            .await
            .map(|l| l.host)
            .unwrap_or_else(|_| "github.com".into()),
    }
    .to_lowercase();
    let locator = repository::parse_repository_selector(repository, &fallback)
        .ok_or_else(|| json!({"detail": "Repositories are named owner/name."}))?;
    let raw = read_repository(settings, &locator)
        .await
        .map_err(|e| json!({"detail": e.message()}))?;
    match (raw["html_url"].as_str(), raw["ssh_url"].as_str()) {
        (Some(url), Some(ssh)) => Ok((url.to_owned(), ssh.to_owned())),
        _ => Err(json!({"detail": "GitHub returned an invalid repository."})),
    }
}

async fn read_repository(
    settings: &Value,
    locator: &repository::Locator,
) -> Result<Value, github::GitHubError> {
    let path = format!(
        "repos/{}/{}",
        crate::forge::remote::encode_uri_component(&locator.owner),
        crate::forge::remote::encode_uri_component(&locator.name)
    );
    github::rest_get(settings, &locator.host, "getRepository", &path, true).await
}

/// Git fetches from a remote's first URL; `config --get` returns the last of several.
async fn read_remote_url(cwd: &str, remote: &str) -> Option<String> {
    let key = format!("remote.{remote}.url");
    driver::exec(
        "GitManager.readRemoteUrl",
        cwd,
        &["config", "--get-all", &key],
        Opts::lenient(),
    )
    .await
    .ok()
    .and_then(|r| {
        r.stdout
            .split('\n')
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    })
}

fn pr_host(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    Some(
        parsed
            .port()
            .map_or(host.to_owned(), |p| format!("{host}:{p}")),
    )
}

/// `ensurePullRequestHeadRemote`.
async fn ensure_head_remote(
    settings: &Value,
    cwd: &str,
    pr: &Pr,
    nwo: &str,
) -> Result<String, Value> {
    let (url, ssh) = if merge_request_project(&pr.url).is_some() {
        let urls = gitlab::merge_requests::repository_clone_urls(cwd, nwo)
            .await
            .map_err(|error| {
                provider_error("gitlab", "getRepositoryCloneUrls", cwd, nwo, &error.into())
            })?;
        let text = |key: &str| urls[key].as_str().unwrap_or_default().to_owned();
        (text("url"), text("sshUrl"))
    } else {
        clone_urls(settings, cwd, nwo, pr_host(&pr.url).as_deref()).await?
    };
    let origin = read_remote_url(cwd, "origin").await;
    let remote_url = if origin
        .as_deref()
        .is_some_and(crate::forge::remote::is_ssh_remote_url)
    {
        ssh
    } else {
        url
    };
    let preferred = pr
        .head_owner
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            nwo.split('/')
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("fork")
        .to_owned();
    crate::forge::repository::ensure_remote(cwd, &preferred, &remote_url)
        .await
        .map_err(|e| e.to_wire())
}

/// `configurePullRequestHeadUpstream`: best-effort, so failures are only logged.
async fn configure_upstream(settings: &Value, cwd: &str, pr: &Pr, local_branch: &str) {
    let result: Result<(), Value> = async {
        let remote = match &pr.head_nwo {
            None if pr.is_cross() => return Ok(()),
            None => primary_remote(cwd).await.map_err(|e| e.to_wire())?,
            Some(nwo) => ensure_head_remote(settings, cwd, pr, nwo).await?,
        };
        fetch_remote_tracking_branch(cwd, &remote, &pr.head_branch)
            .await
            .map_err(|e| e.to_wire())?;
        set_branch_upstream(cwd, local_branch, &remote, &pr.head_branch)
            .await
            .map_err(|e| e.to_wire())
    }
    .await;
    if let Err(error) = result {
        eprintln!(
            "GitManager.configurePullRequestHeadUpstream failed for {local_branch} in {cwd}: {error}"
        );
    }
}

/// `materializePullRequestHeadBranch`, its pull-request-ref fallback included.
async fn materialize_head_branch(
    settings: &Value,
    cwd: &str,
    pr: &Pr,
    local_branch: &str,
) -> Result<(), Value> {
    let primary: Result<(), Value> = async {
        match &pr.head_nwo {
            None => {
                let fetched = fetch_ref_into_branch(cwd, &head_ref(pr), None, local_branch).await;
                let Err(cause) = fetched else {
                    return Ok(());
                };
                if pr.is_cross() || pr.state != "open" {
                    return Err(cause.to_wire());
                }
                let remote = primary_remote(cwd).await.map_err(|e| e.to_wire())?;
                let remote_url = read_remote_url(cwd, &remote).await;
                let same = repository::parse_pull_request_reference(&pr.url);
                let key = match (merge_request_project(&pr.url), same) {
                    (Some((host, project)), _) => Some(format!("{host}/{project}")),
                    (None, repository::Reference::Url(locator, _)) => Some(format!(
                        "{}/{}/{}",
                        locator.host, locator.owner, locator.name
                    )),
                    _ => None,
                };
                let matches = match (&remote_url, &key) {
                    (Some(url), Some(key)) => {
                        crate::forge::identity::repository_key_from_remote(url).to_lowercase()
                            == key.to_lowercase()
                    }
                    _ => false,
                };
                if !matches {
                    return Err(cause.to_wire());
                }
                fetch_remote_branch(cwd, &remote, &pr.head_branch, local_branch)
                    .await
                    .map_err(|e| e.to_wire())
            }
            Some(nwo) => {
                let remote = ensure_head_remote(settings, cwd, pr, nwo).await?;
                fetch_remote_branch(cwd, &remote, &pr.head_branch, local_branch)
                    .await
                    .map_err(|e| e.to_wire())?;
                set_branch_upstream(cwd, local_branch, &remote, &pr.head_branch)
                    .await
                    .map_err(|e| e.to_wire())
            }
        }
    }
    .await;
    let Err(primary) = primary else {
        return Ok(());
    };
    fetch_ref_into_branch(cwd, &head_ref(pr), None, local_branch)
        .await
        .map_err(|fallback| {
            json!({
                "_tag": "GitPullRequestMaterializationError",
                "cwd": cwd,
                "pullRequestNumber": pr.number,
                "headRepository": pr.head_nwo,
                "headBranch": pr.head_branch,
                "localBranch": local_branch,
                "cause": {
                    "name": "AggregateError",
                    "message": format!(
                        "Repository-head and pull-request-ref fetches both failed for pull request #{}.",
                        pr.number
                    ),
                    "cause": primary,
                    "errors": [primary, fallback.to_wire()],
                },
            })
        })
}

/// `materializeSettledPullRequestHead`: a settled request's branch starts at its recorded head.
async fn materialize_settled(
    settings: &Value,
    cwd: &str,
    pr: &Pr,
    head_sha: &str,
    local_branch: &str,
) -> Result<String, Value> {
    let mut head = resolve_commit(cwd, head_sha).await.ok();
    let mut failures = Vec::new();
    if head.is_none() {
        if let Err(error) = fetch_head_commit(cwd, pr).await {
            failures.push(error.to_wire());
        }
        head = resolve_commit(cwd, head_sha).await.ok();
    }
    if head.is_none() {
        let fetched: Result<(), Value> = async {
            if pr.head_nwo.is_none() && pr.is_cross() {
                return Ok(());
            }
            let remote = match &pr.head_nwo {
                None => primary_remote(cwd).await.map_err(|e| e.to_wire())?,
                Some(nwo) => ensure_head_remote(settings, cwd, pr, nwo).await?,
            };
            fetch_remote_tracking_branch(cwd, &remote, &pr.head_branch)
                .await
                .map_err(|e| e.to_wire())
        }
        .await;
        if let Err(error) = fetched {
            failures.push(error);
        }
        head = resolve_commit(cwd, head_sha).await.ok();
    }
    let Some(head) = head else {
        return Err(manager_error(
            cwd,
            &format!(
                "Pull request #{} is no longer open, and the commit it ended on is gone from its host, so it can't be checked out.",
                pr.number
            ),
            Some(json!({"name": "AggregateError", "message": "", "errors": failures})),
        ));
    };
    create_branch("GitVcsDriver.createBranch", cwd, local_branch, &head)
        .await
        .map_err(|e| e.to_wire())?;
    Ok(head)
}

/// `resolvePullRequestWorktreeLocalBranchName`.
fn worktree_branch_name(pr: &Pr, local: &HashSet<String>) -> String {
    if !pr.is_cross() {
        return pr.head_branch.clone();
    }
    let sanitized = crate::vcs::writer::sanitize_branch_fragment(&pr.head_branch)
        .trim()
        .to_owned();
    let suffix = if sanitized.is_empty() {
        "head".to_owned()
    } else {
        sanitized
    };
    let creatable = |name: &str| {
        let segments: Vec<&str> = name.split('/').collect();
        let parent_taken = (1..segments.len()).any(|i| local.contains(&segments[..i].join("/")));
        let child_taken = local.iter().any(|b| b.starts_with(&format!("{name}/")));
        !parent_taken && !child_taken
    };
    let preferred = format!("t3code/pr-{}/{suffix}", pr.number);
    if creatable(&preferred) {
        return preferred;
    }
    let flat = format!("t3code-pr-{}-{}", pr.number, suffix.replace('/', "-"));
    let mut attempt = 1;
    loop {
        let candidate = if attempt == 1 {
            flat.clone()
        } else {
            format!("{flat}-{attempt}")
        };
        if creatable(&candidate) {
            return candidate;
        }
        attempt += 1;
    }
}

/// `findLocalHeadBranch`: the local branch, with the worktree it is checked out in.
async fn find_local_branch(cwd: &str, name: &str) -> Result<Option<Option<String>>, Value> {
    let reference = format!("refs/heads/{name}");
    let listed = git(
        "GitVcsDriver.listRefs",
        cwd,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(worktreepath)",
            &reference,
        ],
    )
    .await
    .map_err(|e| e.to_wire())?;
    Ok(listed.lines().find_map(|line| {
        let (refname, path) = line.split_once('\0')?;
        (refname == reference).then(|| (!path.is_empty()).then(|| path.to_owned()))
    }))
}

/// `pullRequestCheckoutBranchName`.
fn checkout_branch_name(
    head: &str,
    owner: Option<&str>,
    cross: bool,
    default_branch: Option<&str>,
) -> String {
    match (cross, owner, default_branch) {
        (true, Some(owner), Some(default)) if head == default => format!("{owner}/{head}"),
        _ => head.to_owned(),
    }
}

/// `GitHubSourceControlProvider.checkoutChangeRequest`.
async fn checkout_github(
    settings: &Value,
    cwd: &str,
    reference: &str,
    host: Option<&str>,
) -> Result<(), Value> {
    let git_failure = |cause: Value| {
        json!({
            "_tag": "SourceControlProviderError",
            "provider": "github",
            "operation": "checkoutChangeRequest",
            "cwd": cwd,
            "reference": reference,
            "detail": "The pull request could not be checked out with git.",
            "cause": cause,
        })
    };
    let record = pulls::read_pull_request(settings, cwd, reference, host)
        .await
        .map_err(|f| provider_error("github", "checkoutChangeRequest", cwd, reference, &f))?;
    let base = match repository::parse_pull_request_reference(reference) {
        repository::Reference::Url(locator, _) => locator,
        _ => repository::resolve_for_checkout(cwd, host)
            .await
            .map_err(|detail| {
                json!({
                    "_tag": "SourceControlProviderError",
                    "provider": "github",
                    "operation": "checkoutChangeRequest",
                    "cwd": cwd,
                    "reference": reference,
                    "detail": detail,
                })
            })?,
    };
    let base_nwo = format!("{}/{}", base.owner, base.name).to_lowercase();
    let head_nwo = record["headRepositoryNameWithOwner"]
        .as_str()
        .map(str::to_owned);
    let head_branch = record["headRefName"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let cross = record["isCrossRepository"].as_bool().unwrap_or_else(|| {
        head_nwo
            .as_deref()
            .is_some_and(|n| n.to_lowercase() != base_nwo)
    });
    let head_owner = record["headRepositoryOwnerLogin"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| {
            head_nwo
                .as_deref()
                .and_then(|n| n.split('/').next())
                .map(str::to_owned)
        });
    let remotes = driver::exec(
        "GitHubSourceControlProvider.resolveRepository",
        cwd,
        &["remote", "-v"],
        Opts::lenient(),
    )
    .await
    .map_err(|e| git_failure(e.to_wire()))
    .map(|r| {
        if r.exit_code == 0 {
            r.stdout
        } else {
            String::new()
        }
    })?;
    let remote_for = |nwo: &str| {
        repository::parse_fetch_remotes(&remotes)
            .into_iter()
            .find(|(_, url)| {
                let normalized = crate::forge::remote::normalize_git_remote_url(url);
                let host = repository::api_host_for_remote(url)
                    .unwrap_or_else(|| normalized.split('/').next().unwrap_or_default().into());
                host == base.host
                    && normalized.split('/').skip(1).collect::<Vec<_>>().join("/")
                        == nwo.to_lowercase()
            })
            .map(|(name, _)| name)
    };
    let base_remote = || async {
        match remote_for(&base_nwo) {
            Some(known) => Ok(known),
            None => primary_remote(cwd).await,
        }
    };
    let default_branch = if cross {
        let raw = read_repository(settings, &base)
            .await
            .map_err(|e| git_failure(e.defect()))?;
        raw["default_branch"].as_str().map(str::to_owned)
    } else {
        None
    };
    let local_branch = checkout_branch_name(
        &head_branch,
        head_owner.as_deref(),
        cross,
        default_branch.as_deref(),
    );
    let head_remote = async {
        if !cross {
            return base_remote().await.map_err(|e| e.to_wire());
        }
        let Some(nwo) = &head_nwo else {
            return Err(json!({"detail": "The fork is gone."}));
        };
        if let Some(known) = remote_for(nwo) {
            return Ok(known);
        }
        let (owner, name) = nwo.split_once('/').unwrap_or((nwo, ""));
        let fork = read_repository(
            settings,
            &repository::Locator {
                host: base.host.clone(),
                owner: owner.to_owned(),
                name: name.to_owned(),
            },
        )
        .await
        .map_err(|e| e.defect())?;
        let origin = read_remote_url(cwd, "origin").await;
        let url = if origin
            .as_deref()
            .is_some_and(crate::forge::remote::is_ssh_remote_url)
        {
            fork["ssh_url"].as_str()
        } else {
            fork["html_url"].as_str()
        }
        .unwrap_or_default()
        .to_owned();
        crate::forge::repository::ensure_remote(cwd, head_owner.as_deref().unwrap_or("fork"), &url)
            .await
            .map_err(|e| e.to_wire())
    };
    let exists = crate::vcs::worktree::list_local_branch_names(cwd)
        .await
        .map_err(|e| git_failure(e.to_wire()))?
        .contains(&local_branch);
    let tracked: Result<(String, Option<(String, String)>), Value> = async {
        let remote = head_remote.await?;
        fetch_remote_tracking_branch(cwd, &remote, &head_branch)
            .await
            .map_err(|e| e.to_wire())?;
        Ok((
            format!("refs/remotes/{remote}/{head_branch}"),
            Some((remote, head_branch.clone())),
        ))
    }
    .await;
    let (target, upstream) = match tracked {
        Ok(found) => found,
        Err(_) => {
            let remote = base_remote().await.map_err(|e| git_failure(e.to_wire()))?;
            let pull_ref = format!("refs/pull/{}/head", record["number"]);
            git(
                "GitHubSourceControlProvider.checkoutPullRequest.fetchPullRef",
                cwd,
                &["fetch", "--quiet", "--no-tags", "--", &remote, &pull_ref],
            )
            .await
            .map_err(|e| git_failure(e.to_wire()))?;
            let commit = resolve_commit(cwd, "FETCH_HEAD")
                .await
                .map_err(|e| git_failure(e.to_wire()))?;
            (commit, None)
        }
    };
    async {
        if !exists {
            create_branch("GitVcsDriver.createBranch", cwd, &local_branch, &target).await?;
        }
        crate::vcs::refs::switch_ref(cwd, &local_branch).await?;
        if exists {
            git(
                "GitHubSourceControlProvider.checkoutPullRequest.sync",
                cwd,
                &["merge", "--ff-only", "--quiet", &target],
            )
            .await?;
        }
        if let Some((remote, branch)) = &upstream {
            set_branch_upstream(cwd, &local_branch, remote, branch).await?;
        }
        Ok::<(), GitCommandError>(())
    }
    .await
    .map_err(|e| git_failure(e.to_wire()))
}

/// The input, decoded.
pub struct Input<'a> {
    pub cwd: &'a str,
    pub reference: String,
    pub worktree: bool,
    pub thread_id: Option<&'a str>,
}

/// `preparePullRequestThread`, its branch marked with the pull request it holds.
pub async fn prepare(state: &SharedState, input: &Input<'_>) -> Result<Value, Value> {
    let result = prepare_inner(state, input).await;
    if let Ok(result) = &result
        && let (Some(branch), Some(url)) = (
            result["branch"].as_str(),
            result["pullRequest"]["url"].as_str(),
        )
    {
        let key = format!("branch.{branch}.t3-pull-request");
        if let Err(error) = git(
            "GitVcsDriver.writeConfigValue",
            input.cwd,
            &["config", &key, url],
        )
        .await
        {
            eprintln!(
                "GitManager.preparePullRequestThread could not mark {branch}: {}",
                error.message()
            );
        }
    }
    // `Effect.ensuring(invalidateStatus)`: only the handler's success tap refreshes.
    crate::vcs::status_pr::bump_epoch(input.cwd);
    result
}

async fn prepare_inner(state: &SharedState, input: &Input<'_>) -> Result<Value, Value> {
    let settings = crate::forge::settings(state);
    let cwd = input.cwd;
    let reference = input.reference.as_str();
    let context = kinds::detect_provider_context(cwd).await;
    let kind = context.as_ref().map_or("unknown", |c| c.provider.kind);
    let record =
        crate::forge::git_pull_requests::get_change_request(&settings, cwd, reference).await?;
    let host = context.as_ref().and_then(context_host);
    let pr = Pr::from_record(&record);
    let respond = |branch: &str, worktree: Option<&str>, on_head: bool| {
        json!({
            "pullRequest": pr.resolved,
            "branch": branch,
            "worktreePath": worktree,
            "isOnPullRequestHead": on_head,
        })
    };

    if !input.worktree {
        let tracked = git(
            "GitManager.preparePullRequestThread.trackedChanges",
            cwd,
            &["status", "--porcelain", "--untracked-files=no"],
        )
        .await
        .map_err(|e| e.to_wire())?;
        if !tracked.trim().is_empty() {
            return Err(manager_error(
                cwd,
                &format!(
                    "This repository has uncommitted changes. Commit or stash them before checking out pull request #{} here, or check it out in its own folder.",
                    pr.number
                ),
                None,
            ));
        }
        if kind == "gitlab" {
            gitlab::merge_requests::check_out(cwd, reference)
                .await
                .map_err(|error| {
                    provider_error(kind, "checkoutChangeRequest", cwd, reference, &error.into())
                })?;
        } else if kind != "github" {
            return Err(crate::forge::git_pull_requests::unsupported_provider(
                kind,
                "checkoutChangeRequest",
                cwd,
                reference,
            ));
        }
        if kind == "github" {
            checkout_github(&settings, cwd, reference, host.as_deref()).await?;
        }
        let branch = current_branch(cwd).await.unwrap_or(pr.head_branch.clone());
        configure_upstream(&settings, cwd, &pr, &branch).await;
        let on_head = match pr.head_sha.as_deref().filter(|s| is_commit_sha(s)) {
            None => false,
            Some(sha) => match resolve_commit(cwd, sha).await {
                Ok(commit) => refresh_checked_out_branch(cwd, None, &commit, None)
                    .await
                    .is_ok_and(|(_, on_target)| on_target),
                Err(_) => false,
            },
        };
        return Ok(respond(&branch, None, on_head));
    }

    let root = git(
        "GitManager.preparePullRequestThread.worktreeRoot",
        cwd,
        &["rev-parse", "--show-toplevel"],
    )
    .await
    .map_err(|e| e.to_wire())?;
    let root = canonical(root.strip_suffix('\n').unwrap_or(&root));
    let local_branches: HashSet<String> = if pr.is_cross() {
        git(
            "GitManager.preparePullRequestThread.localBranches",
            cwd,
            &["for-each-ref", "--format=%(refname:lstrip=2)", "refs/heads"],
        )
        .await
        .map_err(|e| e.to_wire())?
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
    } else {
        HashSet::new()
    };
    let branch = worktree_branch_name(&pr, &local_branches);
    let settled_head = pr
        .head_sha
        .clone()
        .filter(|sha| pr.state != "open" && is_commit_sha(sha));
    let checked_out_in_root = || {
        manager_error(
            cwd,
            "This PR branch is already checked out in the main repo. Use Local, or switch the main repo off that branch before creating a worktree thread.",
            None,
        )
    };

    let before = find_local_branch(cwd, &branch).await?;
    if let Some(Some(path)) = &before {
        if canonical(path) != root {
            return reuse_worktree(state, &settings, &pr, &branch, path, input).await;
        }
        return Err(checked_out_in_root());
    }
    if before.is_some() {
        let created = create_worktree(state, cwd, &branch).await?;
        let on_head = refresh_new_worktree(&settings, &created, &pr, &branch, settled_head.as_deref())
            .await
            .unwrap_or_else(|error| {
                eprintln!(
                    "GitManager.preparePullRequestThread existing branch refresh failed for {branch}: {error}"
                );
                false
            });
        run_setup_script(state, input, &created).await;
        return Ok(respond(&branch, Some(&created), on_head));
    }

    let settled_commit = match &settled_head {
        Some(sha) => Some(materialize_settled(&settings, cwd, &pr, sha, &branch).await?),
        None => None,
    };
    if settled_commit.is_none() {
        materialize_head_branch(&settings, cwd, &pr, &branch).await?;
    }
    let after = find_local_branch(cwd, &branch).await?;
    if let Some(Some(path)) = &after {
        if canonical(path) != root {
            return reuse_worktree(state, &settings, &pr, &branch, path, input).await;
        }
        return Err(checked_out_in_root());
    }
    let created = create_worktree(state, cwd, &branch).await?;
    configure_upstream(&settings, &created, &pr, &branch).await;
    run_setup_script(state, input, &created).await;
    let on_head = match &settled_commit {
        None => true,
        Some(commit) => resolve_commit(&created, "HEAD")
            .await
            .is_ok_and(|head| &head == commit),
    };
    Ok(respond(&branch, Some(&created), on_head))
}

async fn current_branch(cwd: &str) -> Option<String> {
    driver::exec(
        "GitVcsDriver.statusDetails",
        cwd,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
        Opts::lenient(),
    )
    .await
    .ok()
    .filter(|r| r.exit_code == 0)
    .map(|r| r.stdout.trim().to_owned())
    .filter(|b| !b.is_empty())
}

/// `createPullRequestWorktree`: a worktree of the existing branch.
async fn create_worktree(state: &SharedState, cwd: &str, branch: &str) -> Result<String, Value> {
    let directory = crate::workspace::known::worktrees_directory(state);
    let submodules = crate::vcs::worktree_submodules(state, cwd).await;
    let created = crate::vcs::refs::create_worktree_with(
        &json!({"cwd": cwd, "refName": branch, "path": null}),
        &directory,
        None,
        submodules.as_deref(),
    )
    .await
    .map_err(|e| e.to_wire())?;
    Ok(created["worktree"]["path"]
        .as_str()
        .unwrap_or_default()
        .to_owned())
}

/// `refreshNewWorktree`: claims the branch's upstream, then moves it onto the head.
async fn refresh_new_worktree(
    settings: &Value,
    cwd: &str,
    pr: &Pr,
    branch: &str,
    settled_head: Option<&str>,
) -> Result<bool, String> {
    let upstream_before = resolve_commit(cwd, "@{upstream}").await.ok();
    configure_upstream(settings, cwd, pr, branch).await;
    let fetched = match fetch_head_commit(cwd, pr).await {
        Ok(commit) if pr.head_sha.as_deref().is_none_or(|sha| sha == commit) => Ok(commit),
        Ok(_) => Err("The fetched ref does not match the pull request head.".to_owned()),
        Err(error) => Err(error.message()),
    };
    let target = match fetched {
        Ok(commit) => Ok(commit),
        Err(_) => match resolve_commit(cwd, "@{upstream}").await {
            Ok(commit) if pr.head_sha.as_deref() == Some(commit.as_str()) => Ok(commit),
            Ok(_) => Err("The configured upstream does not match the pull request head.".into()),
            Err(error) => Err(error.message()),
        },
    };
    let target = match (target, settled_head) {
        (Ok(commit), _) => commit,
        (Err(error), None) => return Err(error),
        (Err(error), Some(sha)) => {
            let recorded = resolve_commit(cwd, sha).await.map_err(|e| e.message())?;
            let head = resolve_commit(cwd, "HEAD").await.map_err(|e| e.message())?;
            if recorded != head {
                return Err(error);
            }
            recorded
        }
    };
    let head = resolve_commit(cwd, "HEAD").await.map_err(|e| e.message())?;
    let lines = |args: &[&str]| {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        async move {
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            driver::exec(
                "GitManager.preparePullRequestThread.publishedHead",
                cwd,
                &refs,
                Opts {
                    timeout_ms: Some(5_000),
                    ..Opts::lenient()
                },
            )
            .await
            .ok()
            .filter(|r| r.exit_code == 0)
            .map(|r| {
                r.stdout
                    .split('\n')
                    .filter(|l| !l.is_empty())
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
        }
    };
    let published = !lines(&["for-each-ref", "--contains", &head, "refs/remotes"])
        .await
        .is_empty()
        || lines(&["log", "--walk-reflogs", "--format=%H", "@{upstream}"])
            .await
            .contains(&head);
    let reset_when = if published {
        Some(head.clone())
    } else {
        upstream_before
    };
    refresh_checked_out_branch(cwd, Some(branch), &target, reset_when.as_deref())
        .await
        .map(|(_, on_target)| on_target)
        .map_err(|e| e.message())
}

/// `reuseExistingWorktree`: advances the branch from inside the worktree that has it.
async fn reuse_worktree(
    state: &SharedState,
    settings: &Value,
    pr: &Pr,
    branch: &str,
    path: &str,
    input: &Input<'_>,
) -> Result<Value, Value> {
    let upstream_before = resolve_commit(path, "@{upstream}").await.ok();
    configure_upstream(settings, path, pr, branch).await;
    let target = match fetch_head_commit(path, pr).await {
        Ok(commit) => Some(commit),
        Err(_) if pr.state != "open" => match pr.head_sha.as_deref().filter(|s| is_commit_sha(s)) {
            Some(sha) => resolve_commit(path, sha).await.ok(),
            None => None,
        },
        Err(_) => {
            let expected = format!("refs/heads/{branch}");
            let line = driver::exec(
                "GitManager.preparePullRequestThread.upstreamRef",
                path,
                &[
                    "for-each-ref",
                    "--format=%(refname)%00%(upstream)%00%(upstream:remotename)%00%(upstream:remoteref)",
                    &expected,
                ],
                Opts {
                    timeout_ms: Some(5_000),
                    ..Opts::default()
                },
            )
            .await
            .ok()
            .and_then(|r| {
                r.stdout
                    .split('\n')
                    .find(|l| l.split('\0').next() == Some(expected.as_str()))
                    .map(str::to_owned)
            });
            let fields: Vec<String> = line
                .map(|l| l.split('\0').map(str::to_owned).collect())
                .unwrap_or_default();
            let field = |i: usize| fields.get(i).map_or("", String::as_str);
            let (upstream, remote, remote_ref) = (field(1), field(2), field(3));
            if upstream.is_empty()
                || remote.is_empty()
                || remote == "."
                || remote_ref != format!("refs/heads/{}", pr.head_branch)
            {
                None
            } else {
                resolve_commit(path, upstream).await.ok()
            }
        }
    };
    let (moved, on_target) = match target {
        Some(target) => {
            refresh_checked_out_branch(path, Some(branch), &target, upstream_before.as_deref())
                .await
                .unwrap_or_else(|error| {
                    eprintln!(
                        "GitManager.preparePullRequestThread reused worktree refresh failed for {branch}: {}",
                        error.message()
                    );
                    (false, false)
                })
        }
        None => (false, false),
    };
    if moved {
        run_setup_script(state, input, path).await;
    }
    Ok(json!({
        "pullRequest": pr.resolved,
        "branch": branch,
        "worktreePath": path,
        "isOnPullRequestHead": on_target,
    }))
}

/// `ProjectSetupScriptRunner.runForThread` for the thread's new worktree; failures are logged.
async fn run_setup_script(state: &SharedState, input: &Input<'_>, worktree: &str) {
    use rusqlite::OptionalExtension;
    let Some(thread_id) = input.thread_id else {
        return;
    };
    let root = input.cwd.to_owned();
    let owner = thread_id.to_owned();
    let project: Option<(String, String)> = state
        .read(move |connection| {
            if crate::orchestration::setup_script::started_by_fenced_link(connection, &owner)? {
                return Ok(None);
            }
            connection
                .query_row(
                    "SELECT project_id, scripts_json FROM projection_projects
                     WHERE workspace_root = ?1 AND deleted_at IS NULL LIMIT 1",
                    [root],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
        })
        .await
        .ok()
        .flatten();
    let Some((project_id, scripts)) = project else {
        return;
    };
    let scripts: Value = serde_json::from_str(&scripts).unwrap_or(Value::Null);
    let settings = state.host.settings.get();
    let resolved =
        crate::orchestration::setup_script::resolve_scripts(&settings, &project_id, &scripts);
    let Some(script) = crate::orchestration::setup_script::setup_script(&resolved) else {
        return;
    };
    if let Err(detail) = crate::orchestration::setup_script::start(
        thread_id, input.cwd, worktree, &script, None, None,
    )
    .await
    {
        eprintln!(
            "GitManager.preparePullRequestThread setup script failed in {worktree}: {detail}"
        );
    }
}

fn same_path(left: &str, right: &str) -> bool {
    canonical(left) == canonical(right)
}

fn strictly_inside(candidate: &str, parent: &str) -> bool {
    let (candidate, parent) = (canonical(candidate), canonical(parent));
    candidate != parent && Path::new(&candidate).starts_with(&parent)
}

/// `assertCheckoutIdle`: switching a shared checkout's branch moves every thread working in it.
pub async fn assert_checkout_idle(
    state: &SharedState,
    operation: &str,
    cwd: &str,
) -> Result<(), GitCommandError> {
    let root = driver::repository_root(cwd).await;
    let mut checkout_paths = vec![cwd.to_owned()];
    if let Some(root) = &root
        && root != cwd
    {
        checkout_paths.push(root.clone());
    }
    // A thread in a task folder records its project folder, beside or above each checkout.
    let mut thread_paths = checkout_paths.clone();
    for path in &checkout_paths {
        if let Ok(Some(folder)) =
            crate::workspace::task_folders::find(&state.orchestrator.engine, path).await
        {
            thread_paths.push(folder.project_path);
        }
    }
    crate::workspace::folder_sync::sync_all(state).await;
    let (projects, threads) = state
        .read(|connection| {
            let projects = crate::orchestration::shell::read_project_shells(connection)?;
            let mut threads = crate::orchestration::shell::read_shell_snapshot(connection, None)?;
            let archived = crate::orchestration::shell::read_archived_shell_snapshot(connection)?;
            let mut all: Vec<Value> = threads["threads"]
                .as_array_mut()
                .map(std::mem::take)
                .unwrap_or_default();
            all.extend(
                archived["archivedThreads"]
                    .as_array()
                    .or_else(|| archived["threads"].as_array())
                    .cloned()
                    .unwrap_or_default(),
            );
            Ok::<_, rusqlite::Error>((projects, all))
        })
        .await
        .unwrap_or_default();
    let matches_checkout = |path: &str| checkout_paths.iter().any(|c| same_path(path, c));
    let mut project_ids = HashSet::new();
    for project in &projects {
        let workspace = project["workspaceRoot"].as_str().unwrap_or_default();
        let mut paths = vec![workspace.to_owned()];
        for folder in project["trackedFolders"].as_array().into_iter().flatten() {
            if let Some(path) = folder["path"].as_str() {
                paths.push(path.to_owned());
            }
        }
        let id = project["id"].as_str().unwrap_or_default().to_owned();
        if paths.iter().any(|p| matches_checkout(p)) {
            project_ids.insert(id);
            continue;
        }
        let Some(root) = &root else { continue };
        if strictly_inside(root, workspace) {
            // The stored folders follow the disk later: a repository just cloned is only there.
            let live = project.clone();
            let folders = tokio::task::spawn_blocking(move || {
                crate::workspace::projects::project_folders(&live)
            })
            .await
            .unwrap_or_default();
            if folders
                .iter()
                .filter_map(|folder| folder["path"].as_str())
                .any(matches_checkout)
            {
                project_ids.insert(id);
                continue;
            }
        }
        for folder in &paths {
            if !strictly_inside(folder, root) {
                continue;
            }
            if driver::repository_root(folder)
                .await
                .is_some_and(|r| same_path(&r, root))
            {
                project_ids.insert(id.clone());
                break;
            }
        }
    }
    let mut titles: Vec<(String, String)> = Vec::new();
    for thread in &threads {
        if thread["activityRunStatus"].is_null() {
            continue;
        }
        let busy = match thread["worktreePath"].as_str() {
            None => project_ids.contains(thread["projectId"].as_str().unwrap_or_default()),
            Some(path) => thread_paths.iter().any(|c| same_path(path, c)),
        };
        let id = thread["id"].as_str().unwrap_or_default().to_owned();
        if busy && !titles.iter().any(|(existing, _)| *existing == id) {
            titles.push((id, thread["title"].as_str().unwrap_or_default().to_owned()));
        }
    }
    if titles.is_empty() {
        return Ok(());
    }
    let quoted: Vec<String> = titles.iter().map(|(_, t)| format!("'{t}'")).collect();
    let names = if quoted.len() <= 2 {
        quoted.join(" and ")
    } else {
        format!("{} and {} more", quoted[..2].join(", "), quoted.len() - 2)
    };
    let (verb, pronoun) = if quoted.len() == 1 {
        ("is", "it")
    } else {
        ("are", "them")
    };
    Err(GitCommandError::new(
        operation,
        "git checkout",
        cwd,
        format!(
            "{names} {verb} still working in this checkout. Wait for {pronoun} to finish, or use a worktree for a separate branch."
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fork(number: u64, head: &str) -> Pr {
        Pr {
            number,
            url: String::new(),
            head_branch: head.into(),
            state: "open".into(),
            head_sha: None,
            cross: Some(true),
            head_nwo: Some("forker/widgets".into()),
            head_owner: Some("forker".into()),
            resolved: Value::Null,
        }
    }

    #[test]
    fn names_fork_branches_like_node() {
        let none = HashSet::new();
        assert_eq!(
            worktree_branch_name(&fork(9, "fix-y"), &none),
            "t3code/pr-9/fix-y"
        );
        let parent: HashSet<String> = ["t3code".to_owned()].into();
        assert_eq!(
            worktree_branch_name(&fork(9, "fix-y"), &parent),
            "t3code-pr-9-fix-y"
        );
        let taken: HashSet<String> =
            ["t3code".to_owned(), "t3code-pr-9-fix-y/old".to_owned()].into();
        assert_eq!(
            worktree_branch_name(&fork(9, "fix-y"), &taken),
            "t3code-pr-9-fix-y-2"
        );
        assert_eq!(
            checkout_branch_name("main", Some("forker"), true, Some("main")),
            "forker/main"
        );
    }
}
