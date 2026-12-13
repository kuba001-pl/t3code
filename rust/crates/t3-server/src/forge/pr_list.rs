//! `pullRequests.list` (`PullRequestService.list` / `listUncached` over the GitHub provider's
//! `listChangeRequestsAcross` and `listChangeRequests`).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use serde_json::{Map, Value, json};

use super::github::listing::{self, ChangeRequest, Cursor, Filters, ListRequest};
use super::github::{self, GitHubError};
use super::pull_requests::{ListProject, workspace_projects};
use crate::SharedState;

const DEFAULT_REPOSITORY_LIST_LIMIT: u64 = 99;
const REPOSITORY_SEARCH_CHUNK: usize = 100;
const FILTERED_LIST_READS: u32 = 5;
const LIST_CACHE_TTL_MS: i64 = 30_000;
const LIST_CACHE_CAPACITY: usize = 64;
const VIEWER_CACHE_TTL_MS: i64 = 10 * 60 * 1000;

pub const GITHUB_REQUIREMENT_MISSING: &str = "No GitHub credential on the server. Set GH_TOKEN, or install the GitHub CLI (https://cli.github.com/) and run `gh auth login`.";
pub const GITHUB_REQUIREMENT_UNAUTHENTICATED: &str = "GitHub has no working credential for this host. Run `gh auth login`, or check the account and hosts in Settings → Source control & issues.";

pub const GITLAB_REQUIREMENT_MISSING: &str = "GitLab CLI (`glab`) is required to browse change requests on this host. Install it from https://gitlab.com/gitlab-org/cli and reload.";
pub const GITLAB_REQUIREMENT_UNAUTHENTICATED: &str =
    "GitLab CLI is not authenticated. Run `glab auth login` and retry.";

pub const GITLAB_ACTIONS: [&str; 10] = [
    "merge",
    "ready",
    "draft",
    "close",
    "reopen",
    "update-branch",
    "enable-auto-merge",
    "disable-auto-merge",
    "revert",
    "delete-branch",
];

/// `capabilities.actions` of a provider kind.
pub fn actions_of(kind: &str) -> &'static [&'static str] {
    match kind {
        "github" => &GITHUB_ACTIONS,
        "gitlab" => &GITLAB_ACTIONS,
        _ => &[],
    }
}

pub const GITHUB_ACTIONS: [&str; 11] = [
    "merge",
    "ready",
    "draft",
    "close",
    "reopen",
    "delete-branch",
    "update-branch",
    "enable-auto-merge",
    "disable-auto-merge",
    "revert",
    "approve-workflows",
];

/// `listingsEpoch`: bumped when every listing must be read again.
static LISTINGS_EPOCH: AtomicU64 = AtomicU64::new(0);

pub fn bump_listings() {
    LISTINGS_EPOCH.fetch_add(1, Ordering::SeqCst);
    list_cache().lock().expect("list cache").clear();
}

fn list_cache() -> &'static Mutex<HashMap<String, (i64, Value)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (i64, Value)>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn viewers() -> &'static Mutex<HashMap<String, (i64, String)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (i64, String)>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

pub fn forget_viewers() {
    viewers().lock().expect("viewers").clear();
}

/// A provider failure as the service sees it (`PullRequestProviderError`).
#[derive(Debug, Clone)]
pub struct ProviderError {
    pub provider: String,
    pub operation: String,
    pub reason: &'static str,
    pub detail: String,
    pub access_hint: Option<String>,
    pub retry_at: Option<i64>,
    /// `Schema.Defect` of the host error behind this one.
    pub cause: Option<Value>,
}

impl ProviderError {
    pub fn github(operation: &str, error: &GitHubError) -> Self {
        Self {
            provider: "github".into(),
            operation: operation.to_owned(),
            reason: error.reason(),
            detail: error.message(),
            access_hint: error.access_hint(),
            retry_at: error.retry_at(),
            cause: Some(error.defect()),
        }
    }

    pub fn unusable(&self) -> bool {
        matches!(self.reason, "missing-tool" | "unauthenticated")
    }

    /// `Schema.Defect` of the provider error as a cause.
    pub fn defect(&self) -> Value {
        let mut defect = json!({
            "message": format!("{} failed in {}: {}", self.provider, self.operation, self.detail),
            "name": "PullRequestProviderError",
        });
        if let Some(cause) = &self.cause {
            defect["cause"] = cause.clone();
        }
        defect
    }

    fn requirement(&self) -> Option<&'static str> {
        match (self.provider.as_str(), self.reason) {
            ("github", "missing-tool") => Some(GITHUB_REQUIREMENT_MISSING),
            ("github", "unauthenticated") => Some(GITHUB_REQUIREMENT_UNAUTHENTICATED),
            ("gitlab", "missing-tool") => Some(GITLAB_REQUIREMENT_MISSING),
            ("gitlab", "unauthenticated") => Some(GITLAB_REQUIREMENT_UNAUTHENTICATED),
            _ => None,
        }
    }

    /// `providerDetail`.
    pub fn provider_detail(&self) -> String {
        self.requirement()
            .map_or_else(|| self.detail.clone(), str::to_owned)
    }

    /// `toPullRequestError(operation)`.
    pub fn to_pull_request_error(&self, operation: &str) -> Value {
        if self.unusable() {
            let mut error = json!({
                "_tag": "PullRequestUnavailableError",
                "reason": if self.reason == "missing-tool" { "cli-missing" } else { "cli-unauthenticated" },
                "provider": self.provider,
            });
            if let Some(requirement) = self.requirement() {
                error["requirement"] = json!(requirement);
            }
            error["cause"] = self.defect();
            return error;
        }
        let mut error = json!({
            "_tag": "PullRequestOperationError",
            "operation": operation,
            "detail": self.detail,
        });
        if self.reason == "not-found" {
            error["reason"] = json!("not-found");
        }
        error["cause"] = self.defect();
        error
    }
}

type ViewerResult = Result<String, Box<ProviderError>>;

/// The signed-in login on a host, held ten minutes once read.
pub async fn viewer_of(settings: &Value, host: &str) -> Result<String, Box<ProviderError>> {
    let now = crate::time::now_ms();
    if let Some((at, viewer)) = viewers().lock().expect("viewers").get(host).cloned()
        && now - at <= VIEWER_CACHE_TTL_MS
    {
        return Ok(viewer);
    }
    let user = github::rest_get(settings, host, "getRoutingIdentity", "user", false)
        .await
        .map_err(|error| Box::new(ProviderError::github("getViewer", &error)))?;
    let login = user["login"]
        .as_str()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .ok_or_else(|| {
            Box::new(ProviderError {
                provider: "github".into(),
                operation: "getViewer".into(),
                reason: "failed",
                detail: "GitHub did not name the signed-in account.".into(),
                access_hint: None,
                retry_at: None,
                cause: None,
            })
        })?
        .to_owned();
    viewers()
        .lock()
        .expect("viewers")
        .insert(host.to_owned(), (crate::time::now_ms(), login.clone()));
    Ok(login)
}

/// `GitLabPullRequestCli.getViewerUsername`: `glab api user`.
async fn gitlab_viewer(host: &str, cwd: &str) -> Result<String, Box<ProviderError>> {
    let error = |reason: &'static str, detail: &str| {
        Box::new(ProviderError {
            provider: "gitlab".into(),
            operation: "getViewer".into(),
            reason,
            detail: detail.to_owned(),
            access_hint: None,
            retry_at: None,
            cause: None,
        })
    };
    let output = tokio::process::Command::new("glab")
        .args(["api", "user", "--hostname", host])
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await;
    let Ok(output) = output else {
        return Err(error(
            "missing-tool",
            "GitLab CLI (`glab`) is required but not available on PATH.",
        ));
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
        let authentication = [
            "401",
            "unauthorized",
            "not logged in",
            "authentication",
            "glab auth login",
        ]
        .iter()
        .any(|needle| stderr.contains(needle));
        return Err(if authentication {
            error("unauthenticated", GITLAB_REQUIREMENT_UNAUTHENTICATED)
        } else {
            error("failed", "GitLab CLI command failed.")
        });
    }
    serde_json::from_slice::<Value>(&output.stdout)
        .ok()
        .and_then(|user| {
            user["username"]
                .as_str()
                .map(str::trim)
                .filter(|u| !u.is_empty())
                .map(str::to_owned)
        })
        .ok_or_else(|| error("failed", "GitLab did not name the signed-in account."))
}

fn cursor_pattern() -> &'static regex::Regex {
    static PATTERN: OnceLock<regex::Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        regex::Regex::new(r"^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d{1,9})?(?:Z|[+-]\d{2}:\d{2}))\|(\d{1,9})\|(\d{1,9}(?:,\d{1,9})*)?(?:\|([\w.:~+-]{1,128}))?$").expect("cursor pattern")
    })
}

/// `parseListCursor`.
pub fn parse_cursor(raw: &str) -> Option<Cursor> {
    let captures = cursor_pattern().captures(raw)?;
    Some(Cursor {
        updated_before: captures[1].to_owned(),
        delivered: captures[2].parse().ok()?,
        seen_at: captures
            .get(3)
            .map(|m| {
                m.as_str()
                    .split(',')
                    .filter_map(|n| n.parse().ok())
                    .collect()
            })
            .unwrap_or_default(),
        resume_after: captures.get(4).map(|m| m.as_str().to_owned()),
    })
}

/// `listCursorAt`.
fn cursor_at(
    previous: Option<&Cursor>,
    boundary: &str,
    fetched: &[ChangeRequest],
    delivered_count: u64,
) -> String {
    let mut seen: Vec<u64> = Vec::new();
    if let Some(previous) = previous.filter(|p| p.updated_before == boundary) {
        for n in &previous.seen_at {
            if !seen.contains(n) {
                seen.push(*n);
            }
        }
    }
    for item in fetched.iter().filter(|i| i.updated_at == boundary) {
        if !seen.contains(&item.number) {
            seen.push(item.number);
        }
    }
    format!(
        "{boundary}|{}|{}",
        previous.map_or(0, |p| p.delivered) + delivered_count,
        seen.iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(",")
    )
}

/// `nextListCursor`.
fn next_cursor(
    previous: Option<&Cursor>,
    fetched: &[ChangeRequest],
    delivered_count: u64,
) -> Option<String> {
    let oldest = fetched.iter().reduce(|left, right| {
        if right.updated_at < left.updated_at {
            right
        } else {
            left
        }
    })?;
    Some(cursor_at(
        previous,
        &oldest.updated_at,
        fetched,
        delivered_count,
    ))
}

/// The list input after decoding (`PullRequestListInput`).
pub struct ListInput {
    pub state: String,
    pub involvement: Option<String>,
    pub filters: Option<Value>,
    pub project_id: Option<String>,
    pub project_ids: Option<Vec<String>>,
    pub host: Option<String>,
    pub limit: Option<u64>,
    pub query: Option<String>,
    pub cursors: Option<Map<String, Value>>,
}

struct Batch {
    key: String,
    entries: Vec<Value>,
    errors: Vec<Value>,
    truncated: bool,
    next_cursor: Option<String>,
}

fn to_entry(project: &ListProject, item: &ChangeRequest, viewer: &str, observed_at: i64) -> Value {
    let viewer = viewer.to_lowercase();
    let mut entry = Map::new();
    if let Some(stack) = &item.stack {
        entry.insert("stack".into(), stack.clone());
    }
    entry.insert("provider".into(), json!("github"));
    entry.insert("host".into(), json!(project.host));
    entry.insert("projectId".into(), json!(project.project_id));
    entry.insert("projectTitle".into(), json!(project.title));
    entry.insert("repository".into(), json!(project.repository));
    entry.insert("number".into(), json!(item.number));
    entry.insert("title".into(), json!(item.title));
    entry.insert("url".into(), json!(item.url));
    entry.insert("author".into(), item.author.clone());
    entry.insert("headBranch".into(), json!(item.head_branch));
    entry.insert("baseBranch".into(), json!(item.base_branch));
    entry.insert("state".into(), json!(item.state));
    entry.insert("isDraft".into(), json!(item.is_draft));
    entry.insert("mergeability".into(), json!(item.mergeability));
    entry.insert("additions".into(), json!(item.additions));
    entry.insert("deletions".into(), json!(item.deletions));
    entry.insert("createdAt".into(), json!(item.created_at));
    entry.insert("updatedAt".into(), json!(item.updated_at));
    entry.insert("observedAt".into(), json!(observed_at));
    if let Some(checks) = item.checks_state {
        entry.insert("checksState".into(), json!(checks));
    }
    let author = item.author["login"].as_str().map(str::to_lowercase);
    entry.insert(
        "viewerReviewRequested".into(),
        json!(
            author.as_deref() != Some(viewer.as_str())
                && item
                    .review_request_logins
                    .iter()
                    .any(|l| l.to_lowercase() == viewer)
        ),
    );
    entry.insert("labels".into(), json!(item.labels));
    if let Some(decision) = item.review_decision {
        entry.insert("reviewDecision".into(), json!(decision));
    }
    Value::Object(entry)
}

fn read_error(project: &ListProject, error: &ProviderError) -> Value {
    let mut out = json!({
        "projectId": project.project_id,
        "projectTitle": project.title,
        "message": match &error.access_hint {
            None => format!("{} could not be read.", project.repository),
            Some(hint) => format!("{} could not be read. {hint}", project.repository),
        },
    });
    if error.reason != "failed" {
        out["reason"] = json!(error.reason);
    }
    out
}

struct Context<'a> {
    settings: &'a Value,
    input: &'a ListInput,
    filters: Option<Filters>,
    involvement: String,
    limit: u64,
    continuation: Option<HashMap<String, Cursor>>,
    viewers: &'a HashMap<String, String>,
}

impl Context<'_> {
    fn cursor_of(&self, project: &ListProject) -> Option<&Cursor> {
        self.continuation.as_ref()?.get(&project.cursor_key)
    }

    fn request(&self, host: &str) -> ListRequest {
        ListRequest {
            host: host.to_owned(),
            state: self.input.state.clone(),
            involvement: self.involvement.clone(),
            viewer: self.viewers[host].clone(),
            limit: self.limit,
            query: self.input.query.clone(),
            filters: self.filters.clone(),
        }
    }

    /// `readSlice`.
    async fn read_slice(&self, project: &ListProject, cursor: Option<&Cursor>) -> Batch {
        let request = self.request(&project.host);
        let viewer = request.viewer.clone();
        let key = project.cursor_key.clone();
        match listing::list_pull_requests(self.settings, &request, &project.repository, cursor)
            .await
        {
            Ok(page) => {
                let observed_at = crate::time::now_ms();
                let items: Vec<ChangeRequest> = match cursor {
                    None => page.items.clone(),
                    Some(c) => page
                        .items
                        .iter()
                        .filter(|i| {
                            i.updated_at != c.updated_before || !c.seen_at.contains(&i.number)
                        })
                        .cloned()
                        .collect(),
                };
                Batch {
                    entries: items
                        .iter()
                        .filter(|i| i.matches_filters(self.filters.as_ref(), &viewer))
                        .map(|i| to_entry(project, i, &viewer, observed_at))
                        .collect(),
                    errors: Vec::new(),
                    truncated: page.truncated,
                    next_cursor: if page.continues && page.truncated {
                        next_cursor(cursor, &page.items, items.len() as u64)
                    } else {
                        None
                    },
                    key,
                }
            }
            Err(error) => {
                let error = ProviderError::github("listChangeRequests", &error);
                Batch {
                    entries: Vec::new(),
                    errors: vec![read_error(project, &error)],
                    truncated: cursor.is_some(),
                    next_cursor: cursor.and_then(|_| {
                        self.input
                            .cursors
                            .as_ref()
                            .and_then(|c| c.get(&key))
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    }),
                    key,
                }
            }
        }
    }

    /// `readRepository`: filtered slices keep reading, a bounded number of times.
    async fn read_repository(&self, project: &ListProject) -> Batch {
        let mut batch = self.read_slice(project, self.cursor_of(project)).await;
        let mut reads = 1;
        loop {
            let cursor = batch.next_cursor.as_deref().and_then(parse_cursor);
            let Some(cursor) = cursor else { break };
            if self.input.filters.is_none()
                || !batch.errors.is_empty()
                || batch.entries.len() as u64 >= self.limit
                || reads >= FILTERED_LIST_READS
            {
                break;
            }
            let next = self.read_slice(project, Some(&cursor)).await;
            if !next.errors.is_empty() {
                break;
            }
            let mut entries = std::mem::take(&mut batch.entries);
            entries.extend(next.entries);
            batch = Batch { entries, ..next };
            reads += 1;
        }
        batch
    }

    async fn separately(&self, chunk: &[&ListProject]) -> Vec<Batch> {
        futures_util::future::join_all(chunk.iter().map(|p| self.read_repository(p))).await
    }

    /// `readTogether`: one search for a chunk of repositories on a host.
    async fn read_together(&self, chunk: &[&ListProject]) -> Vec<Batch> {
        let first = chunk[0];
        if first.kind != "github" {
            // Only GitHub listings are ported; a signed-in glab reads as an unreadable repository.
            return chunk
                .iter()
                .map(|project| Batch {
                    key: project.cursor_key.clone(),
                    entries: Vec::new(),
                    errors: vec![json!({
                        "projectId": project.project_id,
                        "projectTitle": project.title,
                        "message": format!("{} could not be read.", project.repository),
                    })],
                    truncated: false,
                    next_cursor: None,
                })
                .collect();
        }
        let request = self.request(&first.host);
        let viewer = request.viewer.clone();
        let cursor = self.cursor_of(first);
        let seen: Vec<(String, u64)> = chunk
            .iter()
            .flat_map(|p| {
                self.cursor_of(p)
                    .map(|c| c.seen_at.clone())
                    .unwrap_or_default()
                    .into_iter()
                    .map(|n| (p.repository.clone(), n))
            })
            .collect();
        let repositories: Vec<String> = chunk.iter().map(|p| p.repository.clone()).collect();
        let Ok(page) = listing::list_across(
            self.settings,
            &request,
            &repositories,
            cursor.map(|c| (c.updated_before.as_str(), seen.as_slice())),
        )
        .await
        else {
            return self.separately(chunk).await;
        };
        let observed_at = crate::time::now_ms();
        let mut rows: HashMap<String, Vec<ChangeRequest>> = HashMap::new();
        for item in &page.items {
            rows.entry(
                item.repository
                    .as_deref()
                    .unwrap_or("")
                    .trim()
                    .to_lowercase(),
            )
            .or_default()
            .push(item.clone());
        }
        let unresolved: HashSet<String> = page
            .unresolved
            .iter()
            .map(|r| r.trim().to_lowercase())
            .collect();
        let boundary = page
            .items
            .iter()
            .map(|i| i.updated_at.as_str())
            .reduce(|oldest, at| if at < oldest { at } else { oldest })
            .map(str::to_owned);
        let mut out = Vec::new();
        for project in chunk {
            let key = project.repository.trim().to_lowercase();
            let fetched = rows.get(&key).cloned().unwrap_or_default();
            if fetched.is_empty() && unresolved.contains(&key) {
                out.push(self.read_repository(project).await);
                continue;
            }
            let here = self.cursor_of(project);
            let items: Vec<&ChangeRequest> = fetched
                .iter()
                .filter(|i| {
                    here.is_none_or(|c| {
                        i.updated_at != c.updated_before || !c.seen_at.contains(&i.number)
                    })
                })
                .collect();
            out.push(Batch {
                key: project.cursor_key.clone(),
                entries: items
                    .iter()
                    .filter(|i| i.matches_filters(self.filters.as_ref(), &viewer))
                    .map(|i| to_entry(project, i, &viewer, observed_at))
                    .collect(),
                errors: Vec::new(),
                truncated: page.truncated,
                next_cursor: match (&boundary, page.truncated) {
                    (Some(boundary), true) => {
                        Some(cursor_at(here, boundary, &fetched, items.len() as u64))
                    }
                    _ => None,
                },
            });
        }
        out
    }
}

/// `listUncached`.
async fn list_uncached(state: &SharedState, input: &ListInput) -> Result<Value, Value> {
    let settings = crate::forge::settings(state);
    let continuation = match &input.cursors {
        None => None,
        Some(cursors) => {
            let mut decoded = HashMap::new();
            for (key, raw) in cursors {
                let Some(cursor) = raw.as_str().and_then(parse_cursor) else {
                    return Err(json!({
                        "_tag": "PullRequestOperationError",
                        "operation": "list",
                        "detail": "The list could not be carried on from where it left off.",
                    }));
                };
                decoded.insert(key.clone(), cursor);
            }
            Some(decoded)
        }
    };
    let workspace = workspace_projects(
        state,
        input.project_id.as_deref(),
        input.project_ids.as_deref(),
        input.host.as_deref(),
    )
    .await;
    let projects = &workspace.supported;
    let mut project_counts: HashMap<&str, u64> = HashMap::new();
    for p in projects {
        *project_counts.entry(p.host.as_str()).or_default() += 1;
    }
    let mut hosts: Vec<&ListProject> = Vec::new();
    for p in projects {
        if !hosts.iter().any(|h| h.host == p.host) {
            hosts.push(p);
        }
    }
    let viewer_results: Vec<(String, &str, ViewerResult)> =
        futures_util::future::join_all(hosts.iter().map(|first| {
            let settings = &settings;
            async move {
                let viewer = match first.kind.as_str() {
                    "gitlab" => gitlab_viewer(&first.host, &first.workspace_root).await,
                    _ => viewer_of(settings, &first.host).await,
                };
                (first.host.clone(), first.kind.as_str(), viewer)
            }
        }))
        .await;
    let mut viewers: HashMap<String, String> = HashMap::new();
    let mut viewers_json = Map::new();
    for (host, _, result) in &viewer_results {
        if let Ok(viewer) = result {
            viewers.insert(host.clone(), viewer.clone());
            viewers_json.insert(host.clone(), json!(viewer));
        }
    }
    let mut providers: Vec<Value> = viewer_results
        .iter()
        .map(|(host, kind, result)| {
            json!({
                "host": host,
                "kind": kind,
                "searchesOnHost": true,
                "actions": actions_of(kind),
                "projectCount": project_counts.get(host.as_str()).copied().unwrap_or(1),
                "projectIds": Value::Null,
                "configured": result.is_ok(),
                "detail": match result {
                    Ok(_) => Value::Null,
                    Err(error) => json!(error.provider_detail()),
                },
            })
        })
        .collect();
    for (host, kind, count) in &workspace.unimplemented {
        providers.push(json!({
            "host": host,
            "kind": kind,
            "searchesOnHost": false,
            "actions": [],
            "projectCount": count,
            "projectIds": Value::Null,
            "configured": false,
            "detail": "This host cannot be browsed here yet.",
        }));
    }

    let selected: Vec<&ListProject> = projects
        .iter()
        .filter(|p| {
            continuation
                .as_ref()
                .is_none_or(|c| c.contains_key(&p.cursor_key))
        })
        .collect();
    let readable: Vec<&ListProject> = selected
        .iter()
        .copied()
        .filter(|p| viewers.contains_key(&p.host))
        .collect();
    let unreadable: Vec<Value> = selected
        .iter()
        .filter(|p| !viewers.contains_key(&p.host))
        .map(|p| {
            json!({
                "projectId": p.project_id,
                "projectTitle": p.title,
                "message": format!("{} could not be read.", p.repository),
            })
        })
        .collect();
    if readable.is_empty() {
        let list_result = json!({
            "viewers": viewers_json,
            "providers": providers,
            "entries": [],
            "errors": unreadable,
            "truncated": false,
            "nextCursors": {},
        });
        let errors: Vec<&ProviderError> = viewer_results
            .iter()
            .filter(|(host, ..)| selected.iter().any(|p| &p.host == host))
            .filter_map(|(.., r)| r.as_ref().err().map(AsRef::as_ref))
            .collect();
        let blocking = errors
            .iter()
            .find(|e| e.unusable())
            .or_else(|| errors.first());
        if let Some(blocking) = blocking {
            let mut error = blocking.to_pull_request_error("list");
            // Rebuilt from the error's fields, which leave its cause behind.
            error.as_object_mut().expect("object").remove("cause");
            error["listResult"] = list_result;
            return Err(error);
        }
        return Ok(list_result);
    }

    let context = Context {
        settings: &settings,
        input,
        filters: input.filters.as_ref().and_then(Filters::from_value),
        involvement: input.involvement.clone().unwrap_or_else(|| "all".into()),
        limit: input.limit.unwrap_or(DEFAULT_REPOSITORY_LIST_LIMIT),
        continuation,
        viewers: &viewers,
    };
    // Every GitHub repository is searched together with the others on its host and boundary.
    let mut groups: Vec<(String, Vec<&ListProject>)> = Vec::new();
    for project in &readable {
        let key = format!(
            "{}\n{}",
            project.host,
            context
                .cursor_of(project)
                .map_or("", |c| c.updated_before.as_str())
        );
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, group)) => group.push(project),
            None => groups.push((key, vec![project])),
        }
    }
    let mut chunks: Vec<Vec<&ListProject>> = Vec::new();
    for (_, group) in &groups {
        for chunk in group.chunks(REPOSITORY_SEARCH_CHUNK) {
            chunks.push(chunk.to_vec());
        }
    }
    let batches: Vec<Batch> =
        futures_util::future::join_all(chunks.iter().map(|chunk| context.read_together(chunk)))
            .await
            .into_iter()
            .flatten()
            .collect();

    let mut next_cursors = Map::new();
    for project in &selected {
        if !viewers.contains_key(&project.host)
            && let Some(cursor) = input
                .cursors
                .as_ref()
                .and_then(|c| c.get(&project.cursor_key))
        {
            next_cursors.insert(project.cursor_key.clone(), cursor.clone());
        }
    }
    for batch in &batches {
        if let Some(cursor) = &batch.next_cursor {
            next_cursors.insert(batch.key.clone(), json!(cursor));
        }
    }
    let mut entries: Vec<Value> = batches.iter().flat_map(|b| b.entries.clone()).collect();
    entries.sort_by(|left, right| {
        right["updatedAt"]
            .as_str()
            .unwrap_or("")
            .cmp(left["updatedAt"].as_str().unwrap_or(""))
    });
    super::pr_reads::seed_previews(&entries);
    let mut errors = unreadable;
    errors.extend(batches.iter().flat_map(|b| b.errors.clone()));
    let truncated = batches.iter().any(|b| b.truncated) || !next_cursors.is_empty();
    Ok(json!({
        "viewers": viewers_json,
        "providers": providers,
        "entries": entries,
        "errors": errors,
        "truncated": truncated,
        "nextCursors": next_cursors,
    }))
}

fn cache_key(input: &ListInput) -> String {
    let filters = input.filters.as_ref().map(|f| {
        json!([
            f.get("draft"),
            f.get("review"),
            f.get("checks"),
            f.get("author"),
            f.get("labels"),
            f.get("excludedLabels")
        ])
    });
    let mut ids = input.project_ids.clone();
    if let Some(ids) = ids.as_mut() {
        ids.sort();
    }
    let cursors = input.cursors.as_ref().map(|c| {
        let mut pairs: Vec<(&String, &Value)> = c.iter().collect();
        pairs.sort_by(|a, b| a.0.cmp(b.0));
        pairs
            .into_iter()
            .map(|(k, v)| json!([k, v]))
            .collect::<Vec<_>>()
    });
    json!([
        LISTINGS_EPOCH.load(Ordering::SeqCst),
        input.state,
        input.involvement,
        filters,
        input.project_id,
        ids,
        input.host,
        input.limit,
        input.query.as_deref().map(crate::forge::nfc),
        cursors,
    ])
    .to_string()
}

/// `list`: the uncached read behind a 30 second cache of successful answers.
pub async fn list(state: &SharedState, input: ListInput) -> Result<Value, Value> {
    let key = cache_key(&input);
    let now = crate::time::now_ms();
    if let Some((at, value)) = list_cache().lock().expect("list cache").get(&key).cloned()
        && now - at < LIST_CACHE_TTL_MS
    {
        return Ok(value);
    }
    let result = list_uncached(state, &input).await?;
    let keep = result["errors"].as_array().is_none_or(Vec::is_empty) || input.cursors.is_none();
    if keep {
        let mut cache = list_cache().lock().expect("list cache");
        cache.retain(|_, (at, _)| now - *at < LIST_CACHE_TTL_MS);
        if cache.len() >= LIST_CACHE_CAPACITY
            && let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(k, _)| k.clone())
        {
            cache.remove(&oldest);
        }
        cache.insert(key, (crate::time::now_ms(), result.clone()));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_round_trip_like_node() {
        let cursor = parse_cursor("2026-12-12T19:59:05Z|3|11912").unwrap();
        assert_eq!(cursor.delivered, 3);
        assert_eq!(cursor.seen_at, vec![11912]);
        assert!(parse_cursor("2026-12-12T19:59:05Z|3|").is_some());
        assert!(
            parse_cursor("2026-12-12T19:59:05Z|3|1|abc:def")
                .unwrap()
                .resume_after
                .is_some()
        );
        assert!(parse_cursor("nope").is_none());
    }
}
