//! The change request a branch's status names (`GitManager.lookupStatusPr`): its head context,
//! the host's newest change request with that head, and the caches that keep status reads from
//! asking the host each time.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Value, json};

use super::driver::{self, Opts};
use super::pr_step::{Forge, HeadContext, branch_head_context, find_open_pr, matches_head};
use super::status::RemoteDetails;
use crate::forge::github::pulls::ListState;

const PR_LOOKUP_CACHE_TTL: Duration = Duration::from_secs(60);
const PR_LOOKUP_NO_OPEN_PR_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const PR_LOOKUP_FAILURE_BASE_TTL: Duration = Duration::from_secs(20);
const PR_LOOKUP_FAILURE_MAX_TTL: Duration = Duration::from_secs(15 * 60);
const PR_LOOKUP_CACHE_CAPACITY: usize = 2_048;

#[derive(Clone)]
struct Lookup {
    latest: Option<Value>,
    head: HeadContext,
}

#[derive(Clone)]
struct LastKnown {
    pr: Value,
    head_sha: Option<String>,
    upstream_ref: Option<String>,
    head_branch: String,
    remote_name: Option<String>,
    head_remote_url_key: Option<String>,
}

#[derive(Default)]
struct Caches {
    epochs: HashMap<String, u64>,
    /// `prLookupCache`: a success or a failure, until it expires.
    lookups: HashMap<String, (Instant, Result<Lookup, String>)>,
    failure_streaks: HashMap<String, u32>,
    last_known: HashMap<String, LastKnown>,
}

fn caches() -> &'static Mutex<Caches> {
    static CACHES: OnceLock<Mutex<Caches>> = OnceLock::new();
    CACHES.get_or_init(Default::default)
}

fn lock() -> std::sync::MutexGuard<'static, Caches> {
    caches()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `bumpPrLookupEpoch`: the next status read asks the host again.
pub fn bump_epoch(cwd: &str) {
    *lock().epochs.entry(cwd.to_owned()).or_insert(0) += 1;
}

/// Bounded like Node's insertion-ordered maps: a full map sheds an entry before growing.
fn bounded_insert<V>(map: &mut HashMap<String, V>, key: String, value: V) {
    if !map.contains_key(&key)
        && map.len() >= PR_LOOKUP_CACHE_CAPACITY
        && let Some(oldest) = map.keys().next().cloned()
    {
        map.remove(&oldest);
    }
    map.insert(key, value);
}

/// `prLookupFailureTtl`: throttled lookups fail fast, so failures back off per branch.
fn failure_ttl(streak: u32) -> Duration {
    let exponent = streak.saturating_sub(1).min(16);
    (PR_LOOKUP_FAILURE_BASE_TTL * 2u32.pow(exponent)).min(PR_LOOKUP_FAILURE_MAX_TTL)
}

/// `isPullRequestWorktreeLocalBranchName`: both names a fork pull request's branch gets.
fn is_pull_request_worktree_branch(branch: &str) -> bool {
    static NAME: OnceLock<Regex> = OnceLock::new();
    NAME.get_or_init(|| Regex::new(r"^t3code[/-]pr-\d+[/-]").expect("valid"))
        .is_match(branch)
}

fn lines(output: &str) -> Vec<String> {
    output
        .split('\n')
        .map(|l| l.trim_matches(|c: char| c.is_ascii_whitespace()).to_owned())
        .filter(|l| !l.is_empty())
        .collect()
}

/// `findRemoteTrackingRemote`: which remote has a tracking ref named like the branch.
async fn find_remote_tracking_remote(
    cwd: &str,
    branch: &str,
    preferred: Option<&str>,
) -> Option<String> {
    if branch.is_empty() {
        return None;
    }
    let remotes = driver::list_remote_names(cwd, &[]).await;
    if remotes.is_empty() {
        return None;
    }
    let mut args = vec!["for-each-ref".to_owned(), "--format=%(refname)".to_owned()];
    args.extend(remotes.iter().map(|r| format!("refs/remotes/{r}/{branch}")));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let refs = driver::exec(
        "GitManager.findRemoteTrackingRemote.refs",
        cwd,
        &args,
        Opts {
            timeout_ms: Some(5_000),
            ..Opts::default()
        },
    )
    .await
    .ok()?;
    let refs = lines(&refs.stdout);
    let matching: Vec<&String> = remotes
        .iter()
        .filter(|r| refs.contains(&format!("refs/remotes/{r}/{branch}")))
        .collect();
    if let Some(preferred) = preferred
        && matching.iter().any(|r| *r == preferred)
    {
        return Some(preferred.to_owned());
    }
    if matching.iter().any(|r| *r == "origin") {
        return Some("origin".into());
    }
    matching.first().map(|r| (*r).clone())
}

/// `findPublishedBranchRemote`: the one remote whose tracking ref is, or leads to, the branch.
async fn find_published_branch_remote(cwd: &str, branch: &str) -> Option<String> {
    let local_ref = format!("refs/heads/{branch}");
    let remotes = driver::list_remote_names(cwd, &[]).await;
    if remotes.is_empty() {
        return None;
    }
    let mut args = vec![
        "for-each-ref".to_owned(),
        "--format=%(refname)%00%(objectname)".to_owned(),
        local_ref.clone(),
    ];
    args.extend(remotes.iter().map(|r| format!("refs/remotes/{r}/{branch}")));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let refs = driver::exec(
        "GitManager.findPublishedBranchRemote",
        cwd,
        &args,
        Opts {
            timeout_ms: Some(5_000),
            ..Opts::default()
        },
    )
    .await
    .ok()?;
    let oids: HashMap<String, String> = lines(&refs.stdout)
        .into_iter()
        .filter_map(|l| {
            let (name, oid) = l.split_once('\0')?;
            (!oid.contains('\0')).then(|| (name.to_owned(), oid.to_owned()))
        })
        .collect();
    let local_oid = oids.get(&local_ref).filter(|o| !o.is_empty())?.clone();
    let remote_refs: Vec<(String, String)> = remotes
        .iter()
        .filter_map(|r| {
            let oid = oids.get(&format!("refs/remotes/{r}/{branch}"))?;
            (!oid.is_empty()).then(|| (r.clone(), oid.clone()))
        })
        .collect();
    let exact: Vec<&(String, String)> = remote_refs
        .iter()
        .filter(|(_, o)| *o == local_oid)
        .collect();
    if exact.len() > 1 {
        return None;
    }
    let remote = match exact.first() {
        Some((name, _)) => name.clone(),
        None => {
            let probes = remote_refs.iter().map(|(name, oid)| {
                let local_oid = &local_oid;
                async move {
                    let result = driver::exec(
                        "GitManager.findPublishedBranchRemote.ancestor",
                        cwd,
                        &["merge-base", "--is-ancestor", oid, local_oid],
                        Opts {
                            allow_non_zero_exit: true,
                            timeout_ms: Some(5_000),
                            ..Opts::default()
                        },
                    )
                    .await;
                    // Exit 1 means non-ancestor; other failures reject inference altogether.
                    match result {
                        Ok(r) if r.exit_code == 0 => Ok(Some(name.clone())),
                        Ok(r) if r.exit_code == 1 => Ok(None),
                        _ => Err(()),
                    }
                }
            });
            let answers: Result<Vec<Option<String>>, ()> = futures_util::future::join_all(probes)
                .await
                .into_iter()
                .collect();
            let matches: Vec<String> = answers.ok()?.into_iter().flatten().collect();
            if matches.len() != 1 {
                return None;
            }
            matches.into_iter().next()?
        }
    };
    driver::exec(
        "GitManager.readRemoteUrl",
        cwd,
        &["config", "--get-all", &format!("remote.{remote}.url")],
        Opts::lenient(),
    )
    .await
    .ok()
    .and_then(|r| lines(&r.stdout).into_iter().next())
    .map(|_| remote)
}

/// `resolveLookupHeadContext`: worktree add can set a branch's base as its upstream, which is not
/// its published head; `false` means no change request can have this head.
async fn lookup_head_context(cwd: &str, details: &Details) -> (HeadContext, bool) {
    let head =
        branch_head_context(cwd, &details.branch, details.upstream_ref.as_deref(), None).await;
    if (details.upstream_ref.is_none() || head.remote_name.is_none())
        && let Some(remote) = find_published_branch_remote(cwd, &details.branch).await
        && Some(&remote) != head.remote_name.as_ref()
    {
        return (
            branch_head_context(cwd, &details.branch, None, Some(&remote)).await,
            true,
        );
    }
    // A fork's default branch can be a head; when that fork is origin it is also where new
    // branches start, so only a branch made for a pull request takes it as its head.
    let tracks_fork_head = head.is_cross_repository
        && (head.remote_name.as_deref() != Some("origin")
            || is_pull_request_worktree_branch(&details.branch));
    if head.head_branch == details.branch || tracks_fork_head {
        return (head, true);
    }
    let upstream_head_is_base = Some(&head.head_branch) == details.default_branch.as_ref()
        || (details.default_branch.is_none()
            && (head.head_branch == "main" || head.head_branch == "master"))
        || Some(&head.head_branch)
            == driver::read_branch_base(cwd, &details.branch)
                .await
                .as_ref();
    if !upstream_head_is_base {
        return (head, true);
    }
    match find_remote_tracking_remote(cwd, &details.branch, head.remote_name.as_deref()).await {
        None => (head, false),
        Some(remote) => (
            branch_head_context(cwd, &details.branch, None, Some(&remote)).await,
            true,
        ),
    }
}

/// `isUnpublishedBranch`: a branch with no configured upstream whose name no remote tracks.
async fn is_unpublished_branch(cwd: &str, head: &HeadContext) -> bool {
    if head.head_branch.is_empty() {
        return false;
    }
    let local = &head.local_branch;
    let (remote_key, merge_key) = (
        format!("branch.{local}.remote"),
        format!("branch.{local}.merge"),
    );
    let (remote, merge) = tokio::join!(
        driver::read_config_value(cwd, &remote_key),
        driver::read_config_value(cwd, &merge_key),
    );
    if remote.as_deref().is_some_and(|r| r != ".") && merge.is_some() {
        return false;
    }
    let tracks_any = async {
        driver::exec(
            "GitManager.isUnpublishedBranch",
            cwd,
            &[
                "for-each-ref",
                "--count=1",
                "--format=%(refname)",
                "refs/remotes",
            ],
            Opts {
                timeout_ms: Some(5_000),
                ..Opts::default()
            },
        )
        .await
        .map(|r| !r.stdout.trim().is_empty())
    };
    let (tracks_any, tracked) = tokio::join!(
        tracks_any,
        find_remote_tracking_remote(cwd, &head.head_branch, None)
    );
    tracks_any.unwrap_or(false) && tracked.is_none()
}

/// `pullRequestUpdatedAtDescOrder`: newest first, undated last, ties in listed order.
fn by_updated_desc(prs: &mut [Value]) {
    let at = |pr: &Value| {
        pr["updatedAt"]
            .as_str()
            .and_then(crate::time::parse_iso)
            .unwrap_or(i64::MIN)
    };
    prs.sort_by_key(|pr| std::cmp::Reverse(at(pr)));
}

/// `findLatestPrForHeadContext`: the open change request with this head, else the newest one.
async fn find_latest_pr(
    forge: &Forge,
    cwd: &str,
    head: &HeadContext,
    default_branch: Option<&str>,
) -> Result<Option<Value>, String> {
    let owner_default = match (&head.head_owner, default_branch) {
        (Some(owner), Some(default)) if head.head_branch == default => {
            Some(format!("{owner}:{default}"))
        }
        _ => None,
    };
    let (selectors, limit) = forge.probe(&head.head_selectors, true, owner_default.as_deref());
    let mut parsed: Vec<Value> = Vec::new();
    let mut page_was_full = false;
    for selector in selectors {
        let listed = forge
            .list(cwd, &selector, ListState::All, limit)
            .await
            .map_err(|failure| failure.message)?;
        page_was_full |= listed.len() as u64 >= limit;
        for pr in listed {
            if !matches_head(&pr, head) {
                continue;
            }
            match parsed.iter_mut().find(|p| p["number"] == pr["number"]) {
                Some(existing) => *existing = pr,
                None => parsed.push(pr),
            }
        }
    }
    by_updated_desc(&mut parsed);
    if let Some(open) = parsed.iter().find(|pr| pr["state"] == "open") {
        return Ok(Some(open.clone()));
    }
    // Forks reusing the head name can fill the page before the branch's own open PR.
    if page_was_full {
        let owner = head
            .head_owner
            .as_ref()
            .map(|owner| format!("{owner}:{}", head.head_branch));
        if let Some(open) = find_open_pr(forge, cwd, head, owner.as_deref(), None)
            .await
            .map_err(|failure| failure.message)?
        {
            let mut open = open;
            open["state"] = json!("open");
            return Ok(Some(open));
        }
    }
    Ok(parsed.into_iter().next())
}

/// `toStatusPr`.
fn to_status_pr(pr: &Value) -> Value {
    let mut status = json!({
        "number": pr["number"],
        "title": pr["title"],
        "url": pr["url"],
        "baseRef": pr["baseRefName"],
        "headRef": pr["headRefName"],
        "state": pr["state"],
    });
    if pr["isDraft"] == true {
        status["isDraft"] = json!(true);
    }
    status["updatedAt"] = pr["updatedAt"].clone();
    status
}

struct Details {
    branch: String,
    upstream_ref: Option<String>,
    default_branch: Option<String>,
}

async fn read_lookup(settings: &Value, cwd: &str, details: &Details) -> Result<Lookup, String> {
    let (head, lookup) = lookup_head_context(cwd, details).await;
    if !lookup {
        return Ok(Lookup { latest: None, head });
    }
    if (details.upstream_ref.is_none() || head.remote_name.is_none())
        && is_unpublished_branch(cwd, &head).await
    {
        return Ok(Lookup { latest: None, head });
    }
    let forge = Forge::detect_with(settings.clone(), cwd).await;
    let latest = find_latest_pr(&forge, cwd, &head, details.default_branch.as_deref()).await?;
    Ok(Lookup { latest, head })
}

/// `resolveLastKnownPr`: the remembered answer, while the branch still has the same head.
fn resolve_last_known(last: &LastKnown, current: &HeadContext, upstream_ref: Option<&str>) -> bool {
    if last.head_branch != current.head_branch {
        return false;
    }
    // Config read failures become null; both remote URLs are needed before a mismatch is real.
    if let (Some(last_key), Some(key)) = (&last.head_remote_url_key, &current.head_remote_url_key) {
        return last_key == key;
    }
    if let (Some(_), Some(_), Some(last_remote), Some(remote)) = (
        &last.upstream_ref,
        upstream_ref,
        &last.remote_name,
        &current.remote_name,
    ) {
        return last_remote == remote;
    }
    true
}

/// `getPrLookup`: the cached lookup for a key, else a fresh read, cached by its outcome.
async fn cached_read(
    settings: &Value,
    cwd: &str,
    details: &Details,
    cache_key: String,
) -> Result<Lookup, String> {
    let cached = || {
        let caches = lock();
        caches
            .lookups
            .get(&cache_key)
            .filter(|(expires, _)| Instant::now() < *expires)
            .map(|(_, result)| result.clone())
    };
    if let Some(result) = cached() {
        return result;
    }
    // Like the Effect cache it ports, concurrent misses for one key share a single read.
    let key_lock = {
        static IN_FLIGHT: OnceLock<Mutex<HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>> =
            OnceLock::new();
        let mut in_flight = IN_FLIGHT
            .get_or_init(Default::default)
            .lock()
            .expect("pr lookup in flight");
        in_flight.retain(|_, lock| std::sync::Arc::strong_count(lock) > 1);
        in_flight.entry(cache_key.clone()).or_default().clone()
    };
    let _reading = key_lock.lock().await;
    if let Some(result) = cached() {
        return result;
    }
    let read = read_lookup(settings, cwd, details).await;
    if let Some(latest) = read.as_ref().ok().and_then(|found| found.latest.as_ref()) {
        crate::forge::pr_reads::note_lookup_state(latest);
    }
    let mut caches = lock();
    let ttl = match &read {
        Ok(found) => {
            caches.failure_streaks.remove(&cache_key);
            if found
                .latest
                .as_ref()
                .is_some_and(|pr| pr["state"] == "open")
            {
                PR_LOOKUP_CACHE_TTL
            } else {
                PR_LOOKUP_NO_OPEN_PR_CACHE_TTL
            }
        }
        Err(_) => {
            let streak = caches.failure_streaks.get(&cache_key).copied().unwrap_or(0) + 1;
            bounded_insert(&mut caches.failure_streaks, cache_key.clone(), streak);
            failure_ttl(streak)
        }
    };
    bounded_insert(
        &mut caches.lookups,
        cache_key,
        (Instant::now() + ttl, read.clone()),
    );
    read
}

fn cache_key_of(
    cwd: &str,
    branch: &str,
    upstream_ref: Option<&str>,
    default_branch: Option<&str>,
    local_branch_exists: bool,
    remote_name: Option<&str>,
) -> String {
    let epoch = lock().epochs.get(cwd).copied().unwrap_or(0);
    [
        cwd,
        branch,
        upstream_ref.unwrap_or_default(),
        default_branch.unwrap_or_default(),
        if local_branch_exists { "1" } else { "0" },
        if local_branch_exists {
            ""
        } else {
            remote_name.unwrap_or_default()
        },
        &epoch.to_string(),
    ]
    .join("\0")
}

/// `pullRequestRepositoryKey`: the repository a change request URL names.
fn repository_key_of(url: &str) -> Option<String> {
    let parsed = crate::mcp::tools::pull_requests::parse_change_request_url(url)?;
    let authority = parsed.authority.as_deref().unwrap_or(&parsed.host);
    Some(crate::forge::identity::repository_key_from_remote(
        &format!("https://{authority}/{}", parsed.repository),
    ))
}

/// `GitManager.branchPullRequest` (`lookupBranchPullRequest`): the change request a branch's
/// head names, read through the status lookup's cache. `refresh` asks the host again.
pub async fn branch_pull_request(
    settings: &Value,
    cwd: &str,
    branch: &str,
    refresh: bool,
) -> Result<Option<Value>, String> {
    let options = Lookups {
        refresh,
        ..Lookups::default()
    };
    branch_pull_request_with(settings, cwd, branch, options).await
}

#[derive(Clone, Copy, Default)]
pub struct Lookups {
    pub refresh: bool,
    /// Refreshing also asks again after a failure that would otherwise stay cached.
    pub retry_failure: bool,
    /// Also counts a pull request merged inside a fork that is the branch's head repository.
    pub include_head_repository: bool,
}

/// `findMergedPrInHeadRepository`.
async fn find_merged_in_head_repository(
    settings: &Value,
    cwd: &str,
    head: &HeadContext,
) -> Result<Option<Value>, String> {
    let Some(repository) = head
        .head_repository
        .as_deref()
        .filter(|_| head.is_cross_repository)
    else {
        return Ok(None);
    };
    let mut same_repository = head.clone();
    same_repository.is_cross_repository = false;
    let forge = Forge::detect_with(settings.clone(), cwd).await;
    let mut merged: Vec<Value> = forge
        .list_in(cwd, &head.head_branch, ListState::All, 20, Some(repository))
        .await
        .map_err(|failure| failure.message)?
        .into_iter()
        .filter(|pr| pr["state"] == "merged" && matches_head(pr, &same_repository))
        .collect();
    by_updated_desc(&mut merged);
    Ok(merged.into_iter().next())
}

/// `GitManager.branchPullRequest` with every option.
pub async fn branch_pull_request_with(
    settings: &Value,
    cwd: &str,
    branch: &str,
    options: Lookups,
) -> Result<Option<Value>, String> {
    let failed = |detail: String| format!("Git manager failed in branchPullRequest: {detail}");
    let remotes = driver::list_remote_names(cwd, &[]).await;
    let Some(first_remote) = remotes.first().cloned() else {
        return Ok(None);
    };
    let expected = format!("refs/heads/{branch}");
    let branch_ref = driver::stdout(
        "GitManager.branchPullRequest.branchRef",
        cwd,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(upstream:short)%00%(upstream:remotename)%00%(upstream:remoteref)%00%(objectname)",
            &expected,
        ],
        false,
    )
    .await
    .unwrap_or_default();
    let exact = branch_ref
        .split('\n')
        .find(|line| line.split('\0').next() == Some(expected.as_str()));
    let parts: Vec<&str> = exact.map(|l| l.split('\0').collect()).unwrap_or_default();
    let part = |i: usize| parts.get(i).copied().unwrap_or_default();
    let local_branch_exists = !part(0).is_empty();
    let mut upstream_ref = None;
    let mut remote_name: Option<String> = None;
    if !part(1).is_empty() {
        if part(2).is_empty() || part(3).is_empty() {
            return Err(failed(format!(
                "Saved upstream for {branch} is incomplete."
            )));
        }
        if part(2) != "." {
            remote_name = Some(part(2).to_owned());
            upstream_ref = Some(format!(
                "{}/{}",
                part(2),
                part(3).strip_prefix("refs/heads/").unwrap_or(part(3))
            ));
        }
    } else if !local_branch_exists {
        let tracking = driver::stdout(
            "GitManager.branchPullRequest.remoteTrackingRefs",
            cwd,
            &["for-each-ref", "--format=%(refname)", "refs/remotes"],
            false,
        )
        .await
        .unwrap_or_default();
        let refs: Vec<&str> = tracking.split('\n').map(driver::trim_ascii).collect();
        let matching: Vec<&String> = remotes
            .iter()
            .filter(|r| refs.contains(&format!("refs/remotes/{r}/{branch}").as_str()))
            .collect();
        if matching.len() > 1 {
            return Err(failed(format!(
                "Multiple remotes track {branch}. Its pull request is ambiguous."
            )));
        }
        if let Some(remote) = matching.first() {
            remote_name = Some((*remote).clone());
            upstream_ref = Some(format!("{remote}/{branch}"));
        }
    }
    let default_remote = if remotes.iter().any(|r| r == "origin") {
        "origin".to_owned()
    } else {
        first_remote
    };
    let default_branch = driver::resolve_default_branch_name(cwd, &default_remote, &[]).await;
    let cache_key = cache_key_of(
        cwd,
        branch,
        upstream_ref.as_deref(),
        default_branch.as_deref(),
        local_branch_exists,
        // Only a branch read from its remote-tracking ref is keyed by that remote.
        remote_name.as_deref().filter(|_| !local_branch_exists),
    );
    if options.refresh {
        let mut caches = lock();
        if caches
            .lookups
            .get(&cache_key)
            .is_some_and(|(expires, found)| {
                Instant::now() < *expires && (found.is_ok() || options.retry_failure)
            })
        {
            caches.lookups.remove(&cache_key);
        }
    }
    let details = Details {
        branch: branch.to_owned(),
        upstream_ref,
        default_branch: default_branch.clone(),
    };
    let found = cached_read(settings, cwd, &details, cache_key).await?;
    let latest = match found.latest {
        None if options.include_head_repository => {
            find_merged_in_head_repository(settings, cwd, &found.head).await?
        }
        latest => latest,
    };
    let Some(latest) = latest else {
        return Ok(None);
    };
    let on_default = match &default_branch {
        Some(default) => branch == default,
        None => branch == "main" || branch == "master",
    };
    if on_default && latest["state"] != "open" {
        return Ok(None);
    }
    Ok(Some(to_branch_pull_request(&latest)))
}

/// A `GitBranchPullRequest`.
fn to_branch_pull_request(latest: &Value) -> Value {
    let mut pr = to_status_pr(latest);
    pr["closedAt"] = latest.get("closedAt").cloned().unwrap_or(Value::Null);
    pr["mergedAt"] = latest.get("mergedAt").cloned().unwrap_or(Value::Null);
    pr["headSha"] = latest.get("headSha").cloned().unwrap_or(Value::Null);
    pr["repositoryKey"] = latest["url"]
        .as_str()
        .and_then(repository_key_of)
        .map_or(Value::Null, Value::String);
    pr
}

/// `GitManager.commitPullRequest`: the change request whose head ref on the primary remote is
/// this commit.
pub async fn commit_pull_request(
    settings: &Value,
    cwd: &str,
    commit: &str,
) -> Result<Option<Value>, CommitLookupError> {
    let forge = Forge::detect_with(settings.clone(), cwd).await;
    // The only host this server reads single change requests from here.
    if forge.kind != "github" {
        return Ok(None);
    }
    let remote = super::worktree::resolve_primary_remote_name(cwd)
        .await
        .map_err(|error| CommitLookupError::Git(Box::new(error)))?;
    // Git cannot ask a remote for the refs at a commit, so the listing is read line by line.
    let (lines, mut received) = tokio::sync::mpsc::unbounded_channel::<String>();
    let find = async {
        let mut number = None;
        while let Some(line) = received.recv().await {
            let found = line
                .trim()
                .split_once('\t')
                .filter(|(object, _)| *object == commit)
                .and_then(|(_, name)| name.strip_prefix("refs/pull/")?.strip_suffix("/head"))
                .and_then(|digits| {
                    digits
                        .parse::<u64>()
                        .ok()
                        .filter(|n| n.to_string() == digits)
                });
            number = number.or(found);
        }
        number
    };
    let list = async {
        driver::exec(
            "GitManager.commitPullRequest.remoteRefs",
            cwd,
            &["ls-remote", "--refs", "--", &remote],
            Opts {
                timeout_ms: Some(20_000),
                max_output_bytes: Some(64 * 1024),
                append_truncation_marker: true,
                stdout_lines: Some(lines),
                ..Opts::default()
            },
        )
        .await
    };
    let (listed, number) = tokio::join!(list, find);
    listed.map_err(|error| CommitLookupError::Git(Box::new(error)))?;
    let Some(number) = number else {
        return Ok(None);
    };
    forge
        .read(cwd, &number.to_string())
        .await
        .map(|found| Some(to_branch_pull_request(&found)))
        .map_err(|failure| CommitLookupError::Provider(failure.message))
}

#[derive(Debug)]
pub enum CommitLookupError {
    Git(Box<driver::GitCommandError>),
    Provider(String),
}

/// `lookupStatusPr`: the status's `pr` and the head commit it was read at.
pub async fn lookup(
    settings: &Value,
    cwd: &str,
    details: &RemoteDetails,
) -> (Value, Option<String>) {
    let Some(branch) = details
        .branch
        .clone()
        .filter(|_| details.has_primary_remote)
    else {
        return (Value::Null, None);
    };
    let lookup_details = Details {
        branch: branch.clone(),
        upstream_ref: details.upstream_ref.clone(),
        default_branch: details.default_branch.clone(),
    };
    // Upstream changes must not orphan the same branch's fallback value.
    let branch_key = format!("{cwd}\0{branch}");
    let cache_key = cache_key_of(
        cwd,
        &branch,
        details.upstream_ref.as_deref(),
        details.default_branch.as_deref(),
        true,
        None,
    );
    let result = cached_read(settings, cwd, &lookup_details, cache_key).await;
    match result {
        Ok(found) => {
            // Merged/closed matches are usually reverse-merge history, not the thread's PR.
            let latest = found
                .latest
                .as_ref()
                .filter(|pr| !details.is_default_branch || pr["state"] == "open");
            let pr = latest.map_or(Value::Null, to_status_pr);
            let head_sha = latest.and_then(|pr| pr["headSha"].as_str().map(str::to_owned));
            bounded_insert(
                &mut lock().last_known,
                branch_key,
                LastKnown {
                    pr: pr.clone(),
                    head_sha: head_sha.clone(),
                    upstream_ref: details.upstream_ref.clone(),
                    head_branch: found.head.head_branch,
                    remote_name: found.head.remote_name,
                    head_remote_url_key: found.head.head_remote_url_key,
                },
            );
            (pr, head_sha)
        }
        Err(_) => {
            let last = lock().last_known.get(&branch_key).cloned();
            let Some(last) = last.filter(|l| !l.pr.is_null()) else {
                return (Value::Null, None);
            };
            let (head, _) = lookup_head_context(cwd, &lookup_details).await;
            if resolve_last_known(&last, &head, details.upstream_ref.as_deref()) {
                (last.pr, last.head_sha)
            } else {
                (Value::Null, None)
            }
        }
    }
}

/// `readRemoteStatus` after the lookup: the `pr`, and counts a merged change request settled.
pub async fn apply(settings: &Value, cwd: &str, details: &RemoteDetails, value: &mut Value) {
    let (pr, head_sha) = lookup(settings, cwd, details).await;
    // Squash and rebase merges land new commits, so HEAD never becomes reachable from the base.
    let mut shipped = false;
    if pr["state"] == "merged"
        && let Some(head_sha) = head_sha
    {
        let default_branch = match &details.default_branch {
            Some(branch) => Some(branch.clone()),
            None => driver::resolve_primary_default_branch_name(cwd).await,
        };
        let base = pr["baseRef"].as_str().unwrap_or_default();
        let merged_into_default = match &default_branch {
            None => base == "main" || base == "master",
            Some(default) => base == default,
        };
        if merged_into_default {
            shipped = driver::exec(
                "GitVcsDriver.resolveCommit",
                cwd,
                &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
                Opts::lenient(),
            )
            .await
            .ok()
            .filter(|r| r.exit_code == 0)
            .is_some_and(|r| r.stdout.trim() == head_sha);
        }
    }
    if shipped {
        if value["hasUpstream"] != true {
            value["aheadCount"] = json!(0);
        }
        value["aheadOfDefaultCount"] = json!(0);
    }
    value["pr"] = pr;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backs_off_failures_like_node() {
        assert_eq!(failure_ttl(1), Duration::from_secs(20));
        assert_eq!(failure_ttl(3), Duration::from_secs(80));
        assert_eq!(failure_ttl(30), PR_LOOKUP_FAILURE_MAX_TTL);
        assert!(is_pull_request_worktree_branch("t3code/pr-12/fix"));
        assert!(!is_pull_request_worktree_branch("feature/pr-12"));
    }
}
