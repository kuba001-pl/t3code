//! `GitVcsDriver.pushCurrentBranch` and `resolvePushTarget` (`GitVcsDriverCore.ts`): where a
//! branch publishes (its own upstream, a push remote, or a new remote branch), the up-to-date
//! checks, and the upstream recorded after a first push.

use serde_json::{Value, json};

use super::driver::{self, GitCommandError, Opts, trim_ascii};

/// `FETCH_REMOTE_TIMEOUT_MS`.
const FETCH_REMOTE_TIMEOUT_MS: u64 = 5 * 60_000;

/// `isAliasOfUpstreamHead`: differently named upstreams are bases, not publish targets.
fn is_alias_of_upstream_head(branch: &str, upstream_branch: &str, upstream_ref: &str) -> bool {
    branch == upstream_branch
        || (branch.ends_with(&format!("/{upstream_branch}"))
            && upstream_ref.ends_with(&format!("/{branch}")))
}

/// `parseRemoteNames`: longest first.
pub(crate) async fn remote_names(cwd: &str) -> Vec<String> {
    let mut names: Vec<String> =
        driver::stdout("GitVcsDriver.listRemoteNames", cwd, &["remote"], false)
            .await
            .map(|out| {
                out.split('\n')
                    .map(trim_ascii)
                    .filter(|n| !n.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
    names.sort_by_key(|name| std::cmp::Reverse(name.len()));
    names
}

/// `parseRemoteRefWithRemoteNames`.
pub fn parse_remote_ref(reference: &str, remotes: &[String]) -> Option<(String, String)> {
    let trimmed = trim_ascii(reference);
    if trimmed.is_empty() {
        return None;
    }
    for remote in remotes {
        if let Some(branch) = trimmed.strip_prefix(&format!("{remote}/")) {
            if branch.is_empty() {
                return None;
            }
            return Some((remote.clone(), branch.to_owned()));
        }
    }
    None
}

/// `extractBranchNameFromRemoteRef`.
pub fn extract_branch_name_from_remote_ref(reference: &str, remotes: &[String]) -> String {
    let normalized = trim_ascii(reference);
    if normalized.is_empty() {
        return String::new();
    }
    if let Some(rest) = normalized.strip_prefix("refs/remotes/") {
        return extract_branch_name_from_remote_ref(rest, remotes);
    }
    if let Some((_, branch)) = parse_remote_ref(normalized, remotes) {
        return branch;
    }
    match normalized.find('/') {
        Some(index) => normalized[index + 1..].to_owned(),
        None => normalized.to_owned(),
    }
}

/// `resolvePublishBranchName`: only the destination remote's prefix is dropped.
pub fn publish_branch_name(branch: &str, remote: &str) -> String {
    parse_remote_ref(branch, &[remote.to_owned()]).map_or_else(|| branch.to_owned(), |(_, b)| b)
}

/// `readCurrentUpstreamRef`: `origin/main` (or a local branch), without the `refs/` prefix.
pub async fn read_current_upstream_ref(cwd: &str, branch: Option<&str>) -> Option<String> {
    let spec = format!("{}@{{upstream}}", branch.unwrap_or_default());
    let out = driver::stdout(
        "GitVcsDriver.resolveCurrentUpstream",
        cwd,
        &["rev-parse", "--symbolic-full-name", &spec],
        true,
    )
    .await
    .ok()?;
    let trimmed = trim_ascii(&out);
    let stripped = trimmed
        .strip_prefix("refs/remotes/")
        .or_else(|| trimmed.strip_prefix("refs/heads/"))
        .unwrap_or(trimmed);
    (!stripped.is_empty() && stripped != spec).then(|| stripped.to_owned())
}

/// The upstream as `(upstreamRef, remoteName, branchName)` (`resolveCurrentUpstream`).
async fn resolve_current_upstream(
    cwd: &str,
    upstream_ref: &str,
) -> Option<(String, String, String)> {
    let remotes = remote_names(cwd).await;
    if let Some((remote, branch)) = parse_remote_ref(upstream_ref, &remotes) {
        return Some((upstream_ref.to_owned(), remote, branch));
    }
    let index = upstream_ref.find('/')?;
    if index == 0 || index == upstream_ref.len() - 1 {
        return None;
    }
    Some((
        upstream_ref.to_owned(),
        upstream_ref[..index].to_owned(),
        upstream_ref[index + 1..].to_owned(),
    ))
}

/// `resolveConfiguredPushRemoteName`: `branch.<name>.pushRemote`, else `remote.pushDefault`.
pub async fn configured_push_remote(cwd: &str, branch: &str) -> Option<String> {
    let read = |operation: &'static str, key: String| async move {
        driver::stdout(operation, cwd, &["config", "--get", &key], true)
            .await
            .map(|out| trim_ascii(&out).to_owned())
            .unwrap_or_default()
    };
    let branch_remote = read(
        "GitVcsDriver.resolvePushRemoteName.branchPushRemote",
        format!("branch.{branch}.pushRemote"),
    )
    .await;
    if !branch_remote.is_empty() {
        return Some(branch_remote);
    }
    let default = read(
        "GitVcsDriver.resolvePushRemoteName.remotePushDefault",
        "remote.pushDefault".into(),
    )
    .await;
    (!default.is_empty()).then_some(default)
}

/// `resolvePushRemoteName`.
async fn push_remote_name(cwd: &str, branch: &str, fallback: Option<&str>) -> Option<String> {
    if let Some(configured) = configured_push_remote(cwd, branch).await {
        return Some(configured);
    }
    if let Some(fallback) = fallback {
        return Some(fallback.to_owned());
    }
    driver::find_primary_remote_name(cwd).await
}

/// Where a push goes (`resolvePushDestination`).
pub struct Destination {
    pub remote_name: String,
    pub branch_name: String,
    /// False only when HEAD goes to the head of its current upstream.
    pub publishes: bool,
    /// `(remoteName, branchName, upstreamRef)` of the upstream kept as a base or followed.
    pub upstream: Option<(String, String, String)>,
    pub push_remote: Option<String>,
}

pub async fn resolve_push_destination(
    cwd: &str,
    branch: &str,
    has_upstream: bool,
) -> Option<Destination> {
    if !has_upstream {
        // A deleted upstream keeps its config: republish to it when it was this branch's own,
        // otherwise it was the base, so keep that before publishing.
        let mut gone_own: Option<(String, String)> = None;
        let mut gone_base: Option<(String, String, String)> = None;
        let merge = driver::read_config_value(cwd, &format!("branch.{branch}.merge")).await;
        let merge_branch = merge
            .as_deref()
            .and_then(|m| m.strip_prefix("refs/heads/"))
            .map(str::to_owned);
        let configured = driver::read_config_value(cwd, &format!("branch.{branch}.remote")).await;
        if let (Some(merge_branch), Some(remote)) = (&merge_branch, &configured)
            && remote != "."
        {
            let upstream_ref = format!("{remote}/{merge_branch}");
            if is_alias_of_upstream_head(branch, merge_branch, &upstream_ref) {
                gone_own = Some((remote.clone(), merge_branch.clone()));
            } else {
                gone_base = Some((remote.clone(), merge_branch.clone(), upstream_ref));
            }
        }
        let remote_name =
            push_remote_name(cwd, branch, gone_own.as_ref().map(|(r, _)| r.as_str())).await?;
        let branch_name = match &gone_own {
            Some((_, name)) => name.clone(),
            None if configured.as_deref() == Some(".") => branch.to_owned(),
            None => publish_branch_name(branch, &remote_name),
        };
        return Some(Destination {
            remote_name,
            branch_name,
            publishes: true,
            upstream: gone_base,
            push_remote: None,
        });
    }
    if driver::read_config_value(cwd, &format!("branch.{branch}.remote"))
        .await
        .as_deref()
        == Some(".")
    {
        let local = read_current_upstream_ref(cwd, Some(branch)).await?;
        // A local upstream is a base; publish under the full local name.
        let remote_name = push_remote_name(cwd, branch, None).await?;
        return Some(Destination {
            remote_name,
            branch_name: branch.to_owned(),
            publishes: true,
            upstream: Some((".".into(), local.clone(), local)),
            push_remote: None,
        });
    }
    let upstream_ref = read_current_upstream_ref(cwd, Some(branch)).await?;
    let (upstream_ref, upstream_remote, upstream_branch) =
        resolve_current_upstream(cwd, &upstream_ref).await?;
    if is_alias_of_upstream_head(branch, &upstream_branch, &upstream_ref) {
        // A fork workflow pushes to the push remote and keeps the upstream for pulls.
        let push_remote = configured_push_remote(cwd, branch)
            .await
            .filter(|remote| *remote != upstream_remote);
        return Some(Destination {
            remote_name: push_remote
                .clone()
                .unwrap_or_else(|| upstream_remote.clone()),
            branch_name: upstream_branch.clone(),
            publishes: false,
            upstream: Some((upstream_remote, upstream_branch, upstream_ref)),
            push_remote,
        });
    }
    let remote_name = push_remote_name(cwd, branch, None)
        .await
        .unwrap_or_else(|| upstream_remote.clone());
    Some(Destination {
        branch_name: publish_branch_name(branch, &remote_name),
        remote_name,
        publishes: true,
        upstream: Some((upstream_remote, upstream_branch, upstream_ref)),
        push_remote: None,
    })
}

/// `resolvePushTarget`: `(remoteName, branchName, viaPushRemote)`.
pub async fn resolve_push_target(
    cwd: &str,
    branch: &str,
    has_upstream: bool,
) -> Option<(String, String, bool)> {
    resolve_push_destination(cwd, branch, has_upstream)
        .await
        .map(|d| (d.remote_name, d.branch_name, d.push_remote.is_some()))
}

/// `pushesOnlyToFetchUrl`: a fetched ref is evidence of the push destination only when the remote
/// pushes to exactly its one fetch URL.
async fn pushes_only_to_fetch_url(cwd: &str, remote: &str) -> bool {
    let fetch = driver::stdout(
        "GitVcsDriver.pushesOnlyToFetchUrl.fetchUrl",
        cwd,
        &["remote", "get-url", "--", remote],
        false,
    )
    .await;
    let push = driver::stdout(
        "GitVcsDriver.pushesOnlyToFetchUrl.pushUrls",
        cwd,
        &["remote", "get-url", "--push", "--all", "--", remote],
        false,
    )
    .await;
    match (fetch, push) {
        (Ok(fetch), Ok(push)) => {
            fetch.ends_with('\n') && !fetch[..fetch.len() - 1].contains('\n') && push == fetch
        }
        _ => false,
    }
}

async fn remote_ref_contains_head(cwd: &str, remote_ref: &str, head: &str) -> bool {
    driver::exec(
        "GitVcsDriver.pushCurrentBranch.publishContainsHead",
        cwd,
        &[
            "merge-base",
            "--is-ancestor",
            head,
            &format!("refs/remotes/{remote_ref}"),
        ],
        Opts::lenient(),
    )
    .await
    .is_ok_and(|r| r.exit_code == 0)
}

/// `remoteBranchGone`: `ls-remote --exit-code` exits 2 only when the remote has no such branch.
async fn remote_branch_gone(cwd: &str, remote: &str, branch: &str) -> bool {
    let head = format!("refs/heads/{branch}");
    let Ok(result) = driver::exec(
        "GitVcsDriver.pushCurrentBranch.remoteBranchGone",
        cwd,
        &["ls-remote", "--exit-code", "--heads", "--", remote, &head],
        Opts {
            timeout_ms: Some(FETCH_REMOTE_TIMEOUT_MS),
            env: vec![("LANGUAGE".into(), "C".into())],
            ..Opts::lenient()
        },
    )
    .await
    else {
        return false;
    };
    if result.exit_code == 2 {
        return true;
    }
    result.exit_code == 0
        && !result.stdout_truncated
        && !result
            .stdout
            .split('\n')
            .any(|line| line.ends_with(&format!("\t{head}")))
}

/// `fetchRemoteTrackingBranch`: refreshes one remote-tracking ref.
async fn fetch_remote_tracking_branch(cwd: &str, remote: &str, branch: &str) -> bool {
    let refspec = format!("+refs/heads/{branch}:refs/remotes/{remote}/{branch}");
    driver::exec(
        "GitVcsDriver.fetchRemoteTrackingBranch",
        cwd,
        &["fetch", "--quiet", "--no-tags", "--", remote, &refspec],
        Opts {
            timeout_ms: Some(FETCH_REMOTE_TIMEOUT_MS),
            env: vec![("LANGUAGE".into(), "C".into())],
            ..Opts::default()
        },
    )
    .await
    .is_ok()
}

pub(crate) async fn write_config(cwd: &str, key: &str, value: &str) -> Result<(), GitCommandError> {
    driver::exec(
        "GitVcsDriver.writeConfigValue",
        cwd,
        &["config", key, value],
        Opts {
            env: vec![("LANGUAGE".into(), "C".into())],
            ..Opts::default()
        },
    )
    .await
    .map(|_| ())
}

/// `recordPushedUpstream`: `push -u` exits 0 without the upstream when another writer holds the
/// config lock, so the upstream is written separately; false when that fails.
async fn record_pushed_upstream(cwd: &str, branch: &str, remote: &str, publish: &str) -> bool {
    let outcome = async {
        write_config(
            cwd,
            &format!("branch.{branch}.merge"),
            &format!("refs/heads/{publish}"),
        )
        .await?;
        write_config(cwd, &format!("branch.{branch}.remote"), remote).await?;
        let rebase = driver::read_config_value(cwd, "branch.autoSetupRebase").await;
        if matches!(rebase.as_deref(), Some("always" | "remote")) {
            write_config(cwd, &format!("branch.{branch}.rebase"), "true").await?;
        }
        Ok::<_, GitCommandError>(())
    }
    .await;
    if let Err(error) = &outcome {
        eprintln!(
            "pushed, but could not record the branch upstream: {}",
            error.message()
        );
    }
    outcome.is_ok()
}

fn context(cwd: &str, detail: &str) -> GitCommandError {
    GitCommandError {
        argument_count: Some(1),
        ..GitCommandError::new("GitVcsDriver.pushCurrentBranch", "git", cwd, detail)
    }
}

/// `RepositoryHooks` for a push: "none" runs no hook; "approved-push" runs the repository's push
/// hooks only while they are what the digest was taken from (`None`: nothing approved).
#[derive(Clone, Debug)]
pub enum HookPolicy {
    None,
    ApprovedPush(Option<String>),
}

tokio::task_local! {
    /// Set around a push whose repository hooks are limited; unset runs them all.
    pub static HOOKS: HookPolicy;
}

/// The driver's refusal when an approved push's hooks changed before it started.
pub const HOOKS_CHANGED: &str =
    "The repository's push hooks changed before the push started. Nothing was pushed.";

/// `hookLimits` for a push: the hooks directory and the configured hooks turned off, or a
/// refusal whose `cause` is the hooks as they are now.
async fn hook_limits(
    operation: &str,
    cwd: &str,
) -> Result<Option<(String, Vec<String>)>, GitCommandError> {
    let Ok(policy) = HOOKS.try_with(Clone::clone) else {
        return Ok(None);
    };
    let unreadable = |detail: String| GitCommandError::new(operation, "git", cwd, detail);
    let none = |configured: &[super::push_hooks::ConfiguredHook]| {
        Some((
            "/dev/null".to_owned(),
            configured.iter().map(|hook| hook.name.clone()).collect(),
        ))
    };
    match policy {
        HookPolicy::None => {
            let configured = super::push_hooks::read_configured(cwd)
                .await
                .map_err(unreadable)?;
            Ok(none(&configured))
        }
        HookPolicy::ApprovedPush(digest) => {
            let read = super::push_hooks::read(cwd).await.map_err(unreadable)?;
            let Some(run) = read.run else {
                return Ok(none(&read.configured));
            };
            if Some(&run.digest) != digest.as_ref() {
                return Err(GitCommandError {
                    cause: Some(run.unapproved("")),
                    ..GitCommandError::new(operation, "git", cwd, HOOKS_CHANGED)
                });
            }
            let approved: Vec<&String> = run.commands.iter().map(|(name, _)| name).collect();
            let off = read
                .configured
                .iter()
                .filter(|hook| !approved.contains(&&hook.name))
                .map(|hook| hook.name.clone())
                .collect();
            // The approved hooks run from where they were just read again.
            Ok(Some((read.hooks_dir.display().to_string(), off)))
        }
    }
}

/// `hookLimits` for every other command: where hooks are limited, it runs none.
pub(super) async fn without_hooks(
    operation: &str,
    cwd: &str,
    env: &mut Vec<(String, String)>,
) -> Result<Vec<String>, GitCommandError> {
    if HOOKS.try_with(|_| ()).is_err() {
        return Ok(Vec::new());
    }
    let configured = super::push_hooks::read_configured(cwd)
        .await
        .map_err(|detail| GitCommandError::new(operation, "git", cwd, detail))?;
    let off: Vec<String> = configured.into_iter().map(|hook| hook.name).collect();
    super::push_hooks::hooks_off_env(&off, env);
    Ok(vec!["-c".into(), "core.hooksPath=/dev/null".into()])
}

async fn push_git(operation: &str, cwd: &str, args: &[&str]) -> Result<(), GitCommandError> {
    let mut env = vec![("LANGUAGE".to_owned(), "C".to_owned())];
    let mut spawn_args: Vec<String> = Vec::new();
    if let Some((hooks_path, off)) = hook_limits(operation, cwd).await? {
        super::push_hooks::hooks_off_env(&off, &mut env);
        spawn_args.push("-c".into());
        spawn_args.push(format!("core.hooksPath={hooks_path}"));
    }
    spawn_args.extend(args.iter().map(|a| (*a).to_owned()));
    let args: Vec<&str> = spawn_args.iter().map(String::as_str).collect();
    driver::exec(
        operation,
        cwd,
        &args,
        Opts {
            timeout_ms: Some(u64::MAX / 4),
            env,
            hooks_decided: true,
            ..Opts::default()
        },
    )
    .await
    .map(|_| ())
}

/// `pushCurrentBranch(cwd, fallbackBranch, {expectedBranch, remoteName})`.
pub async fn push_current_branch(
    cwd: &str,
    fallback_branch: Option<&str>,
    expected_branch: Option<&str>,
    requested_remote: Option<&str>,
) -> Result<Value, GitCommandError> {
    // Refresh first so the branch, upstream and divergence reads below stay close together.
    let details = super::stacked::status_details(cwd, true).await?;
    if let Some(expected) = expected_branch
        && details.branch.as_deref() != Some(expected)
    {
        return Err(context(
            cwd,
            &format!("{expected} is no longer checked out at {cwd}. Nothing was pushed."),
        ));
    }
    let Some(branch) = details
        .branch
        .clone()
        .or(fallback_branch.map(str::to_owned))
    else {
        return Err(context(cwd, "Cannot push from detached HEAD."));
    };
    // The branch read above is pushed by its own ref, so a checkout that changes meanwhile cannot
    // send another branch's commits.
    let source = match &details.branch {
        Some(name) => format!("refs/heads/{name}"),
        None => "HEAD".into(),
    };
    if let Some(remote) = requested_remote.filter(|r| !r.is_empty()) {
        let publish = publish_branch_name(&branch, remote);
        push_git(
            "GitVcsDriver.pushCurrentBranch.pushWithRequestedRemote",
            cwd,
            &[
                "push",
                "--",
                remote,
                &format!("{source}:refs/heads/{publish}"),
            ],
        )
        .await?;
        return Ok(json!({
            "status": "pushed",
            "branch": branch,
            "upstreamBranch": format!("{remote}/{publish}"),
            "setUpstream": record_pushed_upstream(cwd, &branch, remote, &publish).await,
        }));
    }
    let no_delta = details.ahead == 0 && details.behind == 0;
    let destination = resolve_push_destination(cwd, &branch, details.has_upstream).await;
    if no_delta && details.has_upstream {
        match destination.as_ref().and_then(|d| d.push_remote.clone()) {
            None => {
                // A local upstream and a separate push URL both leave the destination unchecked.
                let up_to_date = match &destination {
                    None => true,
                    Some(d) => {
                        d.upstream
                            .as_ref()
                            .is_none_or(|(remote, _, _)| remote != ".")
                            && pushes_only_to_fetch_url(cwd, &d.remote_name).await
                            && (d.publishes
                                || !remote_branch_gone(cwd, &d.remote_name, &d.branch_name).await)
                    }
                };
                if up_to_date {
                    let mut result = json!({"status": "skipped_up_to_date", "branch": branch});
                    if let Some(upstream) = &details.upstream_ref {
                        result["upstreamBranch"] = json!(upstream);
                    }
                    return Ok(result);
                }
            }
            Some(push_remote) => {
                let branch_name = destination
                    .as_ref()
                    .map(|d| d.branch_name.clone())
                    .unwrap_or_default();
                let push_remote_ref = format!("{push_remote}/{branch_name}");
                // The local ref can be stale when the branch was deleted or rewound elsewhere.
                let has_head = pushes_only_to_fetch_url(cwd, &push_remote).await
                    && fetch_remote_tracking_branch(cwd, &push_remote, &branch_name).await
                    && remote_ref_contains_head(cwd, &push_remote_ref, &source).await;
                if has_head {
                    return Ok(json!({
                        "status": "skipped_up_to_date",
                        "branch": branch,
                        "upstreamBranch": push_remote_ref,
                        "pushRemote": push_remote,
                    }));
                }
            }
        }
    } else if no_delta
        && driver::resolve_base_branch_for_no_upstream(cwd, &branch, false)
            .await
            .is_some()
    {
        let Some(d) = &destination else {
            return Ok(json!({"status": "skipped_up_to_date", "branch": branch}));
        };
        // The configured diff base can contain HEAD while the publish branch is still behind.
        if remote_ref_contains_head(
            cwd,
            &format!("{}/{}", d.remote_name, d.branch_name),
            &source,
        )
        .await
            && pushes_only_to_fetch_url(cwd, &d.remote_name).await
        {
            return Ok(json!({"status": "skipped_up_to_date", "branch": branch}));
        }
    }
    if destination.is_none()
        && (!details.has_upstream
            || driver::read_config_value(cwd, &format!("branch.{branch}.remote"))
                .await
                .as_deref()
                == Some("."))
    {
        return Err(context(
            cwd,
            "Cannot push because no git remote is configured for this repository.",
        ));
    }
    if let Some(d) = destination.as_ref().filter(|d| d.publishes) {
        // Publishing retargets the upstream, so preserve its comparison base first.
        if let Some((upstream_remote, upstream_branch, upstream_ref)) = &d.upstream
            && driver::read_branch_base(cwd, &branch).await.is_none()
        {
            write_config(
                cwd,
                &driver::branch_base_config_key(&branch),
                upstream_branch,
            )
            .await?;
            let merge_base_key = format!("branch.{branch}.t3-merge-base-ref");
            if driver::read_config_value(cwd, &merge_base_key)
                .await
                .is_none_or(|v| v.is_empty())
            {
                let value = if upstream_remote == "." {
                    format!("refs/heads/{upstream_branch}")
                } else {
                    format!("refs/remotes/{upstream_ref}")
                };
                write_config(cwd, &merge_base_key, &value).await?;
            }
        }
        let operation = if d.upstream.is_some() {
            "GitVcsDriver.pushCurrentBranch.pushOwnBranch"
        } else {
            "GitVcsDriver.pushCurrentBranch.pushWithUpstream"
        };
        push_git(
            operation,
            cwd,
            &[
                "push",
                "--",
                &d.remote_name,
                &format!("{source}:refs/heads/{}", d.branch_name),
            ],
        )
        .await?;
        return Ok(json!({
            "status": "pushed",
            "branch": branch,
            "upstreamBranch": format!("{}/{}", d.remote_name, d.branch_name),
            "setUpstream": record_pushed_upstream(cwd, &branch, &d.remote_name, &d.branch_name).await,
        }));
    }
    if let Some(d) = destination.as_ref().filter(|d| d.upstream.is_some()) {
        push_git(
            "GitVcsDriver.pushCurrentBranch.pushUpstream",
            cwd,
            &[
                "push",
                "--",
                &d.remote_name,
                &format!("{source}:refs/heads/{}", d.branch_name),
            ],
        )
        .await?;
        let mut result = json!({"status": "pushed", "branch": branch});
        match &d.push_remote {
            Some(push_remote) => {
                result["upstreamBranch"] = json!(format!("{}/{}", d.remote_name, d.branch_name));
                result["pushRemote"] = json!(push_remote);
            }
            None => {
                result["upstreamBranch"] = json!(d.upstream.as_ref().map(|(_, _, r)| r.clone()));
            }
        }
        result["setUpstream"] = json!(false);
        return Ok(result);
    }
    if let Some(expected) = expected_branch {
        // A plain push sends whatever is checked out now, which may no longer be the expected one.
        return Err(context(
            cwd,
            &format!("Could not resolve where to push {expected}. Nothing was pushed."),
        ));
    }
    push_git("GitVcsDriver.pushCurrentBranch.push", cwd, &["push"]).await?;
    let mut result = json!({"status": "pushed", "branch": branch});
    if let Some(upstream) = &details.upstream_ref {
        result["upstreamBranch"] = json!(upstream);
    }
    result["setUpstream"] = json!(false);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_aliases() {
        assert!(is_alias_of_upstream_head("main", "main", "origin/main"));
        assert!(is_alias_of_upstream_head(
            "alice/fix",
            "fix",
            "origin/alice/fix"
        ));
        assert!(!is_alias_of_upstream_head("feature", "main", "origin/main"));
    }

    #[test]
    fn remote_branch_names() {
        let remotes = vec!["origin".to_owned()];
        assert_eq!(
            extract_branch_name_from_remote_ref("refs/remotes/origin/a/b", &remotes),
            "a/b"
        );
        assert_eq!(extract_branch_name_from_remote_ref("up/x", &remotes), "x");
        assert_eq!(publish_branch_name("origin/fix", "origin"), "fix");
    }
}
