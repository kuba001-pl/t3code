//! `PullRequestService.detail` and `checks` over GitHub (`GitHubPullRequestApi.getPullRequestDetail`,
//! `GitHubPullRequestProvider.readChecks`, `toPullRequestCore`): one `PullRequestCore` read, its
//! check contexts past the first hundred, and workflow runs awaiting approval or still running.
//!
//! Gaps: ETag revalidation of the polled workflow-run read (`revalidatedRestRead`) and the
//! last-good detail served while a read fails (`lastGoodDetail.serveHeld`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use serde_json::{Map, Value, json};

use super::github::documents as docs;
use super::github::listing::{self, nodes_of, trimmed};
use super::github::{self, GitHubError};
use super::pr_details::{
    ViewerAccess, actor, can_write, github_project, next_cursor, owner_name, viewer_permissions,
};
use super::pr_reads::{Ref, github_failure};
use super::pull_requests::ListProject;
use crate::SharedState;

const DETAIL_TTL_MS: i64 = 60_000;
const MERGED_DETAIL_TTL_MS: i64 = 10 * 60_000;
const CHECKS_TTL_MS: i64 = 15_000;
const CHECK_CONTEXT_PAGES: usize = 10;
const WORKFLOW_APPROVAL_LIMIT: usize = 1_000;
const UNSET_TIMESTAMP: &str = "0001-01-01T00:00:00Z";
const STILL_RUNNING: &str = "9999-12-31T23:59:59Z";
const IMMEDIATELY_MERGEABLE: [&str; 3] = ["CLEAN", "HAS_HOOKS", "UNSTABLE"];

/// `GitHubPullRequestProvider` `CAPABILITIES`.
pub fn capabilities() -> Value {
    json!({
        "diff": true,
        "comment": true,
        "actions": ["merge", "ready", "draft", "close", "reopen", "delete-branch", "update-branch", "enable-auto-merge", "disable-auto-merge", "revert", "approve-workflows"],
        "mergeMethods": ["merge", "squash", "rebase"],
        "deleteBranch": true,
        "updateMethods": ["merge", "rebase"],
        "search": true,
        "reactions": true,
        "viewedFiles": "host",
        "review": {"inlineComment": true, "rangeComment": true, "reply": true, "resolve": true, "verdicts": ["comment", "approve", "request-changes"]},
        "reviewers": {"request": true, "listCandidates": true, "searchCandidates": true},
        "edit": {"changeRequest": true, "comment": true, "maintainerEdits": true},
        "stacks": true,
        "stackActions": true,
        "stackAutoMerge": true,
        "labels": true,
        "mentions": true,
        "referenceSigils": ["#"],
        "checksAlwaysReport": true,
        "withheldFileDiff": true,
    })
}

type Held = HashMap<String, (i64, Value)>;

fn details() -> &'static Mutex<Held> {
    static CACHE: OnceLock<Mutex<Held>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn checks_cache() -> &'static Mutex<Held> {
    static CACHE: OnceLock<Mutex<Held>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Drops held details and checks (a mutation or an explicit refresh).
pub fn forget(key: Option<&str>) {
    for cache in [details(), checks_cache()] {
        let mut cache = cache.lock().expect("detail cache");
        match key {
            Some(key) => {
                cache.remove(key);
            }
            None => cache.clear(),
        }
    }
}

/// `toCanWrite` of a field under a parent that may be missing: a missing parent grants nothing.
fn can_write_under(parent: &Value, key: &str) -> bool {
    parent.is_object() && can_write(&parent[key])
}

fn real_timestamp(value: &Value) -> Option<String> {
    trimmed(value).filter(|at| at != UNSET_TIMESTAMP)
}

fn json_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "undefined".into(),
        other => other.to_string(),
    }
}

/// `toCheckContexts` + `toCheckEntries` + `dedupeChecks`: checks of one commit, newest per name.
pub fn to_checks(contexts: &[&Value]) -> Vec<Value> {
    let is_pr_event =
        |event: &Value| matches!(event.as_str(), Some("pull_request" | "pull_request_target"));
    let run_of = |check: &Value| -> Value { check["checkSuite"]["workflowRun"].clone() };
    let lineage = |run: &Value| {
        format!(
            "{} {}",
            json_text(&run["workflow"]["id"]),
            json_text(&run["event"])
        )
    };
    let mut newest: HashMap<String, i64> = HashMap::new();
    let mut note = |key: String, number: i64| {
        let entry = newest.entry(key).or_insert(i64::MIN);
        if number > *entry {
            *entry = number;
        }
    };
    for check in contexts {
        let run = run_of(check);
        if run.is_null() || !is_pr_event(&run["event"]) {
            continue;
        }
        let number = run["runNumber"].as_i64().unwrap_or_default();
        note(lineage(&run), number);
        note(
            format!(
                "{} {}",
                lineage(&run),
                trimmed(&check["name"]).unwrap_or_default()
            ),
            number,
        );
    }
    let mut entries: Vec<(Value, Option<String>, Option<String>)> = Vec::new();
    for check in contexts {
        let Some(name) = trimmed(&check["name"]).or_else(|| trimmed(&check["context"])) else {
            continue;
        };
        let status = listing::check_status(check);
        let run = run_of(check);
        if status == "cancelled" && !run.is_null() {
            let replaced_by = if check["isRequired"] == json!(true) {
                format!("{} {name}", lineage(&run))
            } else {
                lineage(&run)
            };
            let number = run["runNumber"].as_i64().unwrap_or_default();
            if number < *newest.get(&replaced_by).unwrap_or(&number) {
                continue;
            }
        }
        let mut out = json!({
            "name": name,
            "status": status,
            "description": trimmed(&check["description"]),
            "url": trimmed(&check["detailsUrl"]).or_else(|| trimmed(&check["targetUrl"])),
        });
        if let Some(required) = check["isRequired"].as_bool() {
            out["required"] = json!(required);
        }
        let workflow_name = if check["__typename"] == "CheckRun" {
            trimmed(&run["workflow"]["name"])
        } else {
            trimmed(&check["workflowName"])
        };
        let at = if status == "pending" {
            Some(STILL_RUNNING.to_owned())
        } else {
            real_timestamp(&check["completedAt"]).or_else(|| real_timestamp(&check["startedAt"]))
        };
        entries.push((out, workflow_name, at));
    }
    dedupe_checks(entries)
}

fn timestamp_parts(value: &str) -> Option<(i64, String)> {
    let millis = crate::time::parse_iso(value)?;
    let fraction = value
        .split_once('.')
        .map(|(_, rest)| rest.chars().take_while(char::is_ascii_digit).collect())
        .unwrap_or_default();
    Some((millis.div_euclid(1000), fraction))
}

/// `isAtLeastAsNew`.
fn at_least_as_new(candidate: Option<&str>, kept: Option<&str>) -> bool {
    let (Some(candidate), Some(kept)) = (candidate, kept) else {
        return candidate.is_some() || kept.is_none();
    };
    match (timestamp_parts(candidate), timestamp_parts(kept)) {
        (Some((ct, cf)), Some((kt, kf))) => {
            if ct != kt {
                return ct > kt;
            }
            let precision = cf.len().max(kf.len());
            format!("{cf:0<precision$}") >= format!("{kf:0<precision$}")
        }
        _ => candidate >= kept,
    }
}

type Entry = (Value, Option<String>, Option<String>);

/// `dedupeChecks` + `sortChecks`.
fn dedupe_checks(entries: Vec<Entry>) -> Vec<Value> {
    let mut kept: Vec<(String, Entry)> = Vec::new();
    for entry in entries {
        let key = json!([entry.1.clone().unwrap_or_default(), entry.0["name"]]).to_string();
        match kept.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => {
                // A Map keeps the first insertion's position.
                if at_least_as_new(entry.2.as_deref(), slot.1.2.as_deref()) {
                    slot.1 = entry;
                }
            }
            None => kept.push((key, entry)),
        }
    }
    let mut counts: HashMap<String, usize> = HashMap::new();
    for (_, (check, ..)) in &kept {
        *counts
            .entry(check["name"].as_str().unwrap_or_default().to_owned())
            .or_default() += 1;
    }
    let mut checks: Vec<Value> = kept
        .into_iter()
        .map(|(_, (mut check, workflow, _))| {
            let workflow = workflow.unwrap_or_default();
            let name = check["name"].as_str().unwrap_or_default().to_owned();
            if !workflow.is_empty() && counts.get(&name).copied().unwrap_or(0) > 1 {
                check["name"] = json!(format!("{workflow} / {name}"));
            }
            check
        })
        .collect();
    let failing = |c: &Value| matches!(c["status"].as_str(), Some("failure" | "cancelled"));
    checks.sort_by_key(|c| !failing(c));
    checks
}

fn merge_method(value: &Value) -> Option<&'static str> {
    match value.as_str().map(|s| s.trim().to_uppercase()).as_deref() {
        Some("MERGE") => Some("merge"),
        Some("SQUASH") => Some("squash"),
        Some("REBASE") => Some("rebase"),
        _ => None,
    }
}

/// `autoMergeFields`.
pub fn auto_merge_fields(raw: &Value, out: &mut Map<String, Value>) {
    if raw.get("autoMergeRequest").is_some() {
        out.insert(
            "autoMergeEnabled".into(),
            json!(!raw["autoMergeRequest"].is_null() || raw["isInMergeQueue"] == json!(true)),
        );
    }
    if let Some(method) = merge_method(&raw["autoMergeRequest"]["mergeMethod"]) {
        out.insert("autoMergeMethod".into(), json!(method));
    }
    if raw["isInMergeQueue"] == json!(true) && raw["mergeQueueEntry"].is_object() {
        let entry = &raw["mergeQueueEntry"];
        let state = match entry["state"].as_str() {
            Some("QUEUED") => "queued",
            Some("AWAITING_CHECKS") => "awaiting-checks",
            Some("MERGEABLE") => "mergeable",
            Some("UNMERGEABLE") => "unmergeable",
            _ => "locked",
        };
        out.insert(
            "mergeQueue".into(),
            json!({"state": state, "position": entry["position"]}),
        );
    }
}

/// `getChangeRequest`'s head: a fresh core read, for writes pinned to a commit.
pub(super) async fn current_head(
    settings: &Value,
    project: &ListProject,
    number: u64,
) -> Result<Option<String>, GitHubError> {
    // T3's GitHub `getChangeRequest` is `readChecks`: the workflow approvals come along.
    let (core, _) = read_checks(settings, project, number).await?;
    Ok(trimmed(&core.pr["headRefOid"]))
}

/// `getChangeRequestChecks`: a fresh read of the pull request's checks, past every cache.
pub(super) async fn fresh_checks(
    settings: &Value,
    project: &ListProject,
    number: u64,
) -> Result<Vec<Value>, GitHubError> {
    let (core, approvals) = read_checks(settings, project, number).await?;
    let detail = to_detail(project, &core, approvals, None, crate::time::now_ms());
    Ok(detail["checks"].as_array().cloned().unwrap_or_default())
}

/// `getViewerPermissions` with `includeUpdateBranch`: the core read's access, with whether the
/// viewer may update the branch now.
pub(super) async fn viewer_permissions_with_branch(
    settings: &Value,
    project: &ListProject,
    number: u64,
) -> Result<Map<String, Value>, GitHubError> {
    let core = read_core(settings, project, number).await?;
    let mut access = core.access.clone();
    access.can_update_branch = Some(core.comparison.as_ref().is_some_and(|(_, can)| *can));
    Ok(viewer_permissions(&access))
}

/// The parts of `GitHubPullRequestCore` the detail reads past its row fields.
struct Core {
    pr: Value,
    checks: Vec<Value>,
    access: ViewerAccess,
    comparison: Option<(Value, bool)>,
    can_edit_maintainer_edits: bool,
}

pub(super) fn is_missing_pull_ref(error: &Value) -> bool {
    error["type"] == "NOT_FOUND"
        && error["path"]
            .as_array()
            .map(|p| p.iter().map(json_text).collect::<Vec<_>>().join("."))
            .as_deref()
            == Some("repository.pullRequest.baseRef.compare")
}

pub(super) fn is_refused_reviewer(error: &Value) -> bool {
    let Some(path) = error["path"].as_array() else {
        return false;
    };
    error["type"] == "FORBIDDEN"
        && path.len() == 6
        && path[0] == "repository"
        && path[1] == "pullRequest"
        && path[2] == "reviewRequests"
        && path[3] == "nodes"
        && path[4].is_u64()
        && path[5] == "requestedReviewer"
}

pub(super) fn refused_reviewers() -> &'static Mutex<HashMap<String, i64>> {
    static CACHE: OnceLock<Mutex<HashMap<String, i64>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

const REFUSED_REVIEWERS_CAPACITY: usize = 512;
const REFUSED_REVIEWERS_TTL_MS: i64 = 10 * 60_000;

/// `readRequestedReviewers`' key: a refusal is the credential's, since another account may see
/// the team.
pub(super) async fn refusal_key(
    settings: &Value,
    host: &str,
    repository: &str,
    number: u64,
) -> Result<String, GitHubError> {
    let host = github::normalize_host(host);
    let held = github::credential(settings, &host).await?;
    Ok(format!(
        "{}\0{host}\0{}\0{number}",
        held.fingerprint,
        repository.to_lowercase()
    ))
}

pub(super) fn refused_recently(key: &str, now: i64) -> bool {
    refused_reviewers()
        .lock()
        .expect("refused reviewers")
        .get(key)
        .is_some_and(|at| now - at < REFUSED_REVIEWERS_TTL_MS)
}

pub(super) fn remember_refusal(key: String, now: i64) {
    let mut held = refused_reviewers().lock().expect("refused reviewers");
    held.retain(|_, at| now - *at < REFUSED_REVIEWERS_TTL_MS);
    if held.len() >= REFUSED_REVIEWERS_CAPACITY
        && let Some(oldest) = held
            .iter()
            .min_by_key(|(_, at)| **at)
            .map(|(k, _)| k.clone())
    {
        held.remove(&oldest);
    }
    held.insert(key, now);
}

async fn core_read(
    settings: &Value,
    host: &str,
    owner: &str,
    name: &str,
    number: u64,
    requested: u64,
) -> (Result<Value, GitHubError>, bool) {
    let refusal = AtomicBool::new(false);
    let github_com = host.eq_ignore_ascii_case("github.com");
    let result = github::graphql_tolerating(
        settings,
        host,
        "getPullRequestDetail",
        docs::PULL_REQUEST_CORE,
        json!({
            "owner": owner,
            "name": name,
            "number": number,
            "headRef": format!("refs/pull/{number}/head"),
            "required": github_com,
            "requestedReviewers": requested,
            "mergeQueue": github_com,
        }),
        true,
        |errors| {
            if requested > 0
                && errors
                    .iter()
                    .all(|e| is_missing_pull_ref(e) || is_refused_reviewer(e))
                && errors.iter().any(is_refused_reviewer)
            {
                refusal.store(true, Ordering::Relaxed);
                return true;
            }
            errors.iter().all(is_missing_pull_ref)
        },
    )
    .await;
    (result, refusal.load(Ordering::Relaxed))
}

fn not_found(host: &str, operation: &str) -> GitHubError {
    GitHubError::NotFound {
        host: github::normalize_host(host),
        operation: operation.to_owned(),
        github_errors: Vec::new(),
        credential: None,
        account: None,
        repository_visible: false,
    }
}

/// `getPullRequestDetail`: the core read, retried without reviewers when GitHub refuses a team
/// the viewer cannot see, then every check context when the first hundred were cut.
async fn read_core(
    settings: &Value,
    project: &ListProject,
    number: u64,
) -> Result<Core, GitHubError> {
    let (owner, name) = owner_name(&project.repository);
    let host = project.host.as_str();
    let refusal_key = refusal_key(settings, host, &project.repository, number).await?;
    let now = crate::time::now_ms();
    let refused = refused_recently(&refusal_key, now);
    let data = if refused {
        core_read(settings, host, &owner, &name, number, 0)
            .await
            .0?
    } else {
        match core_read(settings, host, &owner, &name, number, 100).await {
            (Ok(_), true) => {
                remember_refusal(refusal_key, now);
                core_read(settings, host, &owner, &name, number, 0)
                    .await
                    .0?
            }
            (result, _) => result?,
        }
    };
    let repository = &data["repository"];
    let pr = &repository["pullRequest"];
    if repository.is_null() || pr.is_null() {
        return Err(not_found(host, "getPullRequestDetail"));
    }
    let rollup = nodes_of(&pr["commits"])
        .first()
        .map(|c| c["commit"]["statusCheckRollup"]["contexts"].clone())
        .unwrap_or(Value::Null);
    let mut contexts: Vec<Value> = nodes_of(&rollup).into_iter().cloned().collect();
    if rollup["pageInfo"]["hasNextPage"] == json!(true) {
        let head = pr["headRefOid"].clone();
        let mut after = next_cursor(&rollup["pageInfo"]);
        let mut page = 1;
        while let Some(cursor) = after.clone() {
            if page >= CHECK_CONTEXT_PAGES {
                break;
            }
            let data = github::graphql(
                settings,
                host,
                "getPullRequestDetail",
                docs::PULL_REQUEST_CHECK_CONTEXTS,
                json!({
                    "owner": owner,
                    "name": name,
                    "number": number,
                    "required": host.eq_ignore_ascii_case("github.com"),
                    "after": cursor,
                }),
                true,
            )
            .await?;
            let next_pr = &data["repository"]["pullRequest"];
            if next_pr.is_null() || next_pr["headRefOid"] != head {
                return Err(GitHubError::Other {
                    tag: "GitHubPullRequestReadError",
                    message: "GitHub pull request read failed in getPullRequestDetail.".into(),
                    cause: None,
                });
            }
            let connection = nodes_of(&next_pr["commits"])
                .first()
                .map(|c| c["commit"]["statusCheckRollup"]["contexts"].clone())
                .unwrap_or(Value::Null);
            let next = next_cursor(&connection["pageInfo"]);
            if next.as_deref() == Some(cursor.as_str()) {
                break;
            }
            contexts.extend(nodes_of(&connection).into_iter().cloned());
            after = next;
            page += 1;
        }
    }
    let context_refs: Vec<&Value> = contexts.iter().collect();
    let checks = to_checks(&context_refs);
    let open = pr["state"] == "OPEN";
    let permission = &repository["viewerPermission"];
    let access = ViewerAccess {
        merge_capabilities: json!({
            "merge": repository["mergeCommitAllowed"],
            "squash": repository["squashMergeAllowed"],
            "rebase": repository["rebaseMergeAllowed"],
        }),
        auto_merge_allowed: repository["autoMergeAllowed"] == json!(true),
        can_write: can_write(permission),
        can_delete_branch: Some(
            can_write_under(&pr["headRepository"], "viewerPermission") && !pr["headRef"].is_null(),
        ),
        can_triage: permission
            .as_str()
            .map(|p| p.trim().to_uppercase())
            .as_deref()
            == Some("TRIAGE")
            || can_write(permission),
        can_update: pr["viewerCanUpdate"] != json!(false),
        did_author: pr["viewerDidAuthor"] == json!(true),
        can_update_branch: None,
        can_merge_now: Some(
            pr["mergeStateStatus"]
                .as_str()
                .is_some_and(|s| IMMEDIATELY_MERGEABLE.contains(&s)),
        ),
    };
    let comparison = (open && pr["baseRef"]["compare"].is_object()).then(|| {
        (
            pr["baseRef"]["compare"]["behindBy"].clone(),
            pr["viewerCanUpdateBranch"] == json!(true),
        )
    });
    let can_edit_maintainer_edits = open
        && pr["isCrossRepository"] == json!(true)
        && pr["viewerDidAuthor"] == json!(true)
        && pr["headRepositoryOwner"]["__typename"] == "User"
        && !pr["headRepository"].is_null()
        && !pr["headRef"].is_null();
    Ok(Core {
        pr: pr.clone(),
        checks,
        access,
        comparison,
        can_edit_maintainer_edits,
    })
}

struct Run {
    id: u64,
    name: String,
    url: Option<String>,
    pull_requests: Vec<u64>,
}

fn decode_run(run: &Value) -> Run {
    let id = run["id"].as_u64().unwrap_or_default();
    Run {
        id,
        name: trimmed(&run["name"]).unwrap_or_else(|| format!("Workflow run {id}")),
        url: trimmed(&run["html_url"]),
        pull_requests: run["pull_requests"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| p["number"].as_u64())
            .collect(),
    }
}

fn is_rate_limit(error: &GitHubError) -> bool {
    matches!(
        error,
        GitHubError::RateLimit { .. } | GitHubError::Paused { .. }
    )
}

fn encode(value: &str) -> String {
    crate::forge::remote::encode_uri_component(value)
}

struct Head<'a> {
    number: u64,
    sha: &'a str,
    branch: &'a str,
    owner: &'a str,
    cross_repository: bool,
}

async fn list_heads(
    settings: &Value,
    project: &ListProject,
    branch: &str,
) -> Result<(Vec<Value>, bool), GitHubError> {
    let (owner, name) = owner_name(&project.repository);
    let mut heads: Vec<Value> = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let mut vars = json!({"owner": owner, "name": name, "head": branch});
        if let Some(after) = &after {
            vars["after"] = json!(after);
        }
        let data = github::graphql(
            settings,
            &project.host,
            "listWorkflowRunsRequiringApproval",
            docs::PULL_REQUEST_HEADS,
            vars,
            false,
        )
        .await?;
        let connection = &data["repository"]["pullRequests"];
        heads.extend(nodes_of(connection).into_iter().cloned());
        match next_cursor(&connection["pageInfo"]) {
            Some(cursor) if after.as_deref() == Some(cursor.as_str()) => return Ok((heads, true)),
            Some(_) if heads.len() > WORKFLOW_APPROVAL_LIMIT => return Ok((heads, true)),
            Some(cursor) => after = Some(cursor),
            None => return Ok((heads, false)),
        }
    }
}

async fn action_required_runs(
    settings: &Value,
    project: &ListProject,
    head: &Head<'_>,
) -> Result<Vec<Run>, GitHubError> {
    let (owner, name) = owner_name(&project.repository);
    let mut runs = Vec::new();
    let mut page = 1;
    while runs.len() <= WORKFLOW_APPROVAL_LIMIT {
        let path = format!(
            "repos/{owner}/{name}/actions/runs?head_sha={}&branch={}&event=pull_request&status=action_required&per_page=100&page={page}",
            encode(head.sha),
            encode(head.branch)
        );
        let body = github::rest_get(
            settings,
            &project.host,
            "listWorkflowRunsRequiringApproval",
            &path,
            false,
        )
        .await?;
        let listed = body["workflow_runs"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        runs.extend(listed.iter().map(decode_run));
        if listed.len() < 100 {
            break;
        }
        page += 1;
    }
    Ok(runs)
}

/// `listWorkflowRunsRequiringApproval`: approval-gated runs of exactly this pull request's head;
/// `Ok(None)` when GitHub cannot say (a head shared by another pull request, a cut list).
async fn approval_runs(
    settings: &Value,
    project: &ListProject,
    head: &Head<'_>,
) -> Result<Option<Vec<Run>>, GitHubError> {
    let (heads, runs) = tokio::join!(
        list_heads(settings, project, head.branch),
        action_required_runs(settings, project, head)
    );
    let (heads, truncated) = match heads {
        Ok(value) => value,
        Err(error) if is_rate_limit(&error) => return Err(error),
        Err(_) => return Ok(None),
    };
    let runs = match runs {
        Ok(runs) => runs,
        Err(error) if is_rate_limit(&error) => return Err(error),
        Err(_) => return Ok(None),
    };
    let exact: Vec<&Value> = heads
        .iter()
        .filter(|h| {
            h["headRefOid"] == head.sha
                && h["isCrossRepository"] == json!(head.cross_repository)
                && trimmed(&h["headRepositoryOwner"]["login"])
                    .is_some_and(|o| o.eq_ignore_ascii_case(head.owner))
        })
        .collect();
    if truncated
        || heads.len() > WORKFLOW_APPROVAL_LIMIT
        || exact.len() != 1
        || exact[0]["number"].as_u64() != Some(head.number)
        || runs.len() > WORKFLOW_APPROVAL_LIMIT
        || (!head.cross_repository && runs.iter().any(|r| r.pull_requests.is_empty()))
    {
        return Ok(None);
    }
    Ok(Some(
        runs.into_iter()
            .filter(|r| {
                if r.pull_requests.is_empty() {
                    head.cross_repository
                } else {
                    r.pull_requests.contains(&head.number)
                }
            })
            .collect(),
    ))
}

/// `listUnfinishedWorkflowRuns`.
async fn unfinished_runs(
    settings: &Value,
    project: &ListProject,
    head_sha: &str,
) -> Result<Vec<Run>, GitHubError> {
    let (owner, name) = owner_name(&project.repository);
    let path = format!(
        "repos/{owner}/{name}/actions/runs?head_sha={}&per_page=100",
        encode(head_sha)
    );
    let body = github::rest_get(
        settings,
        &project.host,
        "listUnfinishedWorkflowRuns",
        &path,
        false,
    )
    .await?;
    Ok(body["workflow_runs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|run| {
            matches!(
                run["status"].as_str(),
                Some("requested" | "queued" | "pending" | "waiting" | "in_progress")
            )
        })
        .map(decode_run)
        .collect())
}

fn workflow_run_id(url: &Value) -> Option<u64> {
    let url = url.as_str()?;
    let start = url.find("/actions/runs/")? + "/actions/runs/".len();
    let digits: String = url[start..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    let rest = &url[start + digits.len()..];
    if digits.is_empty() || !(rest.is_empty() || rest.starts_with('/')) {
        return None;
    }
    digits.parse().ok()
}

/// `readChecks`: the core plus runs still to start or awaiting a maintainer.
async fn read_checks(
    settings: &Value,
    project: &ListProject,
    number: u64,
) -> Result<(Core, Option<usize>), GitHubError> {
    let mut core = read_core(settings, project, number).await?;
    let open = listing::to_state(&core.pr) == "open";
    let head_sha = trimmed(&core.pr["headRefOid"]);
    let head_owner = trimmed(&core.pr["headRepositoryOwner"]["login"]);
    let branch = core.pr["headRefName"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let cross_repository = core.pr["isCrossRepository"] == json!(true);
    let approvals = async {
        if !open {
            return Ok((Vec::new(), false));
        }
        let (Some(sha), Some(owner)) = (&head_sha, &head_owner) else {
            return Ok((Vec::new(), true));
        };
        let head = Head {
            number,
            sha,
            branch: &branch,
            owner,
            cross_repository,
        };
        Ok::<_, GitHubError>(match approval_runs(settings, project, &head).await? {
            Some(runs) => (runs, false),
            None => (Vec::new(), true),
        })
    };
    let unfinished = async {
        match (&head_sha, open) {
            (Some(sha), true) => match unfinished_runs(settings, project, sha).await {
                Err(error) if is_rate_limit(&error) => Err(error),
                Err(_) => Ok(Vec::new()),
                ok => ok,
            },
            _ => Ok(Vec::new()),
        }
    };
    let (approvals, unfinished) = tokio::join!(approvals, unfinished);
    let (runs, unavailable) = approvals?;
    let unfinished = unfinished?;
    let running: Vec<u64> = core
        .checks
        .iter()
        .filter(|c| matches!(c["status"].as_str(), Some("pending" | "action-required")))
        .filter_map(|c| workflow_run_id(&c["url"]))
        .collect();
    for run in unfinished.iter().filter(|r| !running.contains(&r.id)) {
        core.checks.push(json!({
            "name": run.name,
            "status": "pending",
            "description": "This workflow run has not finished.",
            "url": run.url,
        }));
    }
    let represented: Vec<u64> = core
        .checks
        .iter()
        .filter(|c| c["status"] == "action-required" && !c["url"].is_null())
        .filter_map(|c| workflow_run_id(&c["url"]))
        .collect();
    for run in runs.iter().filter(|r| !represented.contains(&r.id)) {
        core.checks.push(json!({
            "name": run.name,
            "status": "action-required",
            "description": "A maintainer must approve this workflow before it can run.",
            "url": run.url,
        }));
    }
    if unavailable {
        core.checks.push(json!({
            "name": "Workflow approval status",
            "status": "action-required",
            "description": "GitHub could not determine whether workflows are awaiting approval.",
            "url": null,
            "placeholder": true,
        }));
    }
    Ok((core, (!unavailable).then_some(runs.len())))
}

fn ttl(value: &Value) -> i64 {
    if value["state"] == "merged" {
        MERGED_DETAIL_TTL_MS
    } else {
        DETAIL_TTL_MS
    }
}

fn key_of(project: &ListProject, number: u64) -> String {
    super::pr_reads::ref_key(
        &project.project_id,
        Some(&project.host),
        &project.repository,
        number,
    )
}

/// `detail`: held a minute (ten once merged), and its checks held for `checks`.
pub async fn detail(state: &SharedState, reference: &Ref) -> Result<Value, Value> {
    let project = github_project(state, reference).await?;
    let key = key_of(&project, reference.number);
    let now = crate::time::now_ms();
    if let Some((at, value)) = details().lock().expect("details").get(&key).cloned()
        && now - at < ttl(&value)
    {
        super::pr_reads::note_detail_reading(&key, reference, &value);
        return Ok(value);
    }
    let settings = crate::forge::settings(state);
    let (read, viewer) = tokio::join!(
        read_checks(&settings, &project, reference.number),
        super::pr_list::viewer_of(&settings, &project.host)
    );
    let observed_at = crate::time::now_ms();
    let (core, approvals_required) =
        read.map_err(|e| github_failure("detail", "getChangeRequest", &e))?;
    let value = to_detail(
        &project,
        &core,
        approvals_required,
        viewer.ok(),
        observed_at,
    );
    let mut checks = json!({
        "state": value["state"],
        "checks": value["checks"],
        "observedAt": observed_at,
    });
    if let Some(required) = approvals_required {
        checks["workflowApprovalsRequired"] = json!(required);
    }
    checks_cache()
        .lock()
        .expect("checks")
        .entry(key.clone())
        .or_insert((observed_at, checks));
    super::pr_reads::note_state(&key, &value["state"]);
    super::pr_reads::note_detail_reading(&key, reference, &value);
    details()
        .lock()
        .expect("details")
        .insert(key, (observed_at, value.clone()));
    Ok(value)
}

/// `checks`: the detail's checks while fresh, else a new read.
pub async fn checks(state: &SharedState, reference: &Ref) -> Result<Value, Value> {
    let project = github_project(state, reference).await?;
    let key = key_of(&project, reference.number);
    let now = crate::time::now_ms();
    if let Some((at, value)) = checks_cache().lock().expect("checks").get(&key).cloned()
        && now - at < CHECKS_TTL_MS
    {
        return Ok(value);
    }
    forget(Some(&key));
    detail(state, reference).await.map_err(|mut error| {
        if error["operation"] == "detail" {
            error["operation"] = json!("checks");
        }
        error
    })?;
    Ok(checks_cache()
        .lock()
        .expect("checks")
        .get(&key)
        .map(|(_, v)| v.clone())
        .unwrap_or(Value::Null))
}

fn to_detail(
    project: &ListProject,
    core: &Core,
    approvals_required: Option<usize>,
    viewer: Option<String>,
    observed_at: i64,
) -> Value {
    let pr = &core.pr;
    let mut out = Map::new();
    let mut put = |k: &str, v: Value| {
        out.insert(k.to_owned(), v);
    };
    put("provider", json!("github"));
    put("capabilities", capabilities());
    put("projectId", json!(project.project_id));
    put("projectTitle", json!(project.title));
    put("workspaceRoot", json!(project.workspace_root));
    put("repository", json!(project.repository));
    put("number", pr["number"].clone());
    put("title", pr["title"].clone());
    put("body", json!(pr["body"].as_str().unwrap_or_default()));
    put("url", pr["url"].clone());
    put(
        "author",
        listing::with_avatar(actor(&pr["author"]), &project.host),
    );
    put("state", json!(listing::to_state(pr)));
    put("isDraft", json!(pr["isDraft"].as_bool().unwrap_or(false)));
    put(
        "mergeability",
        json!(listing::to_mergeability(&pr["mergeable"])),
    );
    put("additions", json!(pr["additions"].as_u64().unwrap_or(0)));
    put("deletions", json!(pr["deletions"].as_u64().unwrap_or(0)));
    put(
        "changedFiles",
        json!(pr["changedFiles"].as_u64().unwrap_or(0)),
    );
    put("headBranch", pr["headRefName"].clone());
    put(
        "headRepositoryNameWithOwner",
        json!(trimmed(&pr["headRepository"]["nameWithOwner"])),
    );
    if let Some(sha) = trimmed(&pr["headRefOid"]) {
        put("headSha", json!(sha));
    }
    put("baseBranch", pr["baseRefName"].clone());
    put("createdAt", pr["createdAt"].clone());
    put("updatedAt", pr["updatedAt"].clone());
    put("observedAt", json!(observed_at));
    put("mergedAt", json!(trimmed(&pr["mergedAt"])));
    if let Some(sha) = trimmed(&pr["mergeCommit"]["oid"]) {
        put("mergeCommitSha", json!(sha));
    }
    let merged_by = actor(&pr["mergedBy"]);
    if !merged_by.is_null() {
        put("mergedBy", merged_by);
    }
    put("closedAt", json!(trimmed(&pr["closedAt"])));
    let mut reviewers: Vec<Value> = Vec::new();
    let mut teams: Vec<Value> = Vec::new();
    for request in nodes_of(&pr["reviewRequests"]) {
        let raw = &request["requestedReviewer"];
        if let Some(login) = trimmed(&raw["login"]) {
            reviewers.push(json!({"login": login, "name": null, "avatarUrl": null}));
        }
        if raw.get("combinedSlug").is_some()
            && let Some(login) = trimmed(&raw["combinedSlug"])
        {
            teams.push(json!({"login": login, "name": trimmed(&raw["teamName"]), "avatarUrl": trimmed(&raw["teamAvatarUrl"])}));
        }
    }
    reviewers.extend(teams);
    put("reviewers", json!(reviewers));
    put(
        "labels",
        json!(listing::to_labels(&nodes_of(&pr["labels"]))),
    );
    put("checks", json!(core.checks));
    put("mergeCapabilities", core.access.merge_capabilities.clone());
    let mut access = core.access.clone();
    access.can_update_branch = Some(core.comparison.as_ref().is_some_and(|(_, can)| *can));
    let mut permissions = viewer_permissions(&access);
    permissions.insert(
        "maintainerEdits".into(),
        json!(core.can_edit_maintainer_edits),
    );
    put("viewerPermissions", Value::Object(permissions));
    if let Some(viewer) = viewer.filter(|v| !v.trim().is_empty()) {
        put("viewer", json!(viewer));
    }
    let behind = core.comparison.as_ref().and_then(|(b, _)| b.as_i64());
    put(
        "baseComparison",
        json!(match behind {
            None => "unknown",
            Some(b) if b > 0 => "behind",
            Some(_) => "up-to-date",
        }),
    );
    if let Some(behind) = behind {
        put("behindBy", json!(behind));
    }
    auto_merge_fields(pr, &mut out);
    if let Some(can_modify) = pr.get("maintainerCanModify").filter(|v| !v.is_null()) {
        out.insert("maintainerCanModify".into(), can_modify.clone());
    }
    if let Some(required) = approvals_required {
        out.insert("workflowApprovalsRequired".into(), json!(required));
    }
    if let Some(removal) = nodes_of(&pr["mergeQueueRemovals"]).last()
        && removal.get("id").is_some()
    {
        out.insert(
            "mergeQueueRemoval".into(),
            json!({"id": removal["id"], "removedAt": removal["createdAt"], "reason": trimmed(&removal["reason"])}),
        );
    }
    Value::Object(out)
}
