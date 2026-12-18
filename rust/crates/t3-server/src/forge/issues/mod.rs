//! `issues.*` (`apps/server/src/issue/IssueService.ts`): issues across every project's trackers,
//! a git host's own (GitHub) and the standalone ones bound in Settings (Linear, Jira). References
//! outside a project's own scopes may be read, but every write passes `require_writable`.

mod adf;
mod azure;
mod forgejo;
mod github;
mod gitlab;
mod jira;
mod linear;
mod linear_docs;
mod linked;
mod templates;
pub mod tracker;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use tokio::sync::OnceCell;

use self::tracker::{Api, Kind, ListInput, Target, TrackerError, UpdateInput};
use crate::SharedState;
use crate::auth::Session;
use crate::rpc::Reply;
use crate::workspace::wire::{die, fail, require, success};

const DEFAULT_LIST_LIMIT: u64 = 50;
const SCOPE_CONCURRENCY: usize = 4;
const DETAIL_CACHE_TTL: Duration = Duration::from_secs(30);
const DETAIL_CACHE_CAPACITY: usize = 512;

type IssueResult<T = Value> = Result<T, Value>;

fn operation_error(operation: &str, detail: &str) -> Value {
    json!({"_tag": "IssueOperationError", "operation": operation, "detail": detail})
}

fn unsupported_tracker() -> Value {
    json!({"_tag": "IssueUnavailableError", "reason": "tracker-unsupported"})
}

fn read_only(operation: &str) -> Value {
    json!({
        "_tag": "IssueOperationError",
        "operation": operation,
        "reason": "read-only",
        "detail": "This issue belongs to a repository outside the selected project and cannot be changed from here.",
    })
}

fn unsupported(operation: &str, what: &str) -> Value {
    operation_error(operation, &format!("This tracker does not support {what}."))
}

fn not_found_error(operation: &str, detail: &str) -> Value {
    json!({"_tag": "IssueOperationError", "operation": operation, "reason": "not-found", "detail": detail})
}

// ----- projects -----

#[derive(Debug, Clone)]
struct Shell {
    id: String,
    title: String,
    workspace_root: String,
}

/// `SupportedProject`: one project's tracker binding with the account that serves it.
#[derive(Clone)]
pub(crate) struct Project {
    shell: Shell,
    tracker: String,
    host: String,
    scope: String,
    account_id: Option<String>,
    api: Api,
    writable: bool,
}

impl Project {
    fn target(&self, key: &str) -> Target {
        Target {
            cwd: self.shell.workspace_root.clone(),
            host: self.host.clone(),
            scope: self.scope.clone(),
            key: key.to_owned(),
        }
    }

    fn capabilities(&self) -> Value {
        self.api.kind.capabilities()
    }

    fn capability(&self, name: &str) -> bool {
        self.capabilities()[name] == true
    }
}

struct Candidate {
    tracker: String,
    host: String,
    scope: String,
    account_id: Option<String>,
}

#[derive(Default)]
struct Filter<'a> {
    project_id: Option<&'a str>,
    exclude: &'a [String],
    host: Option<&'a str>,
    authority: Option<&'a str>,
}

struct Projects {
    supported: Vec<Project>,
    /// Hosts no tracker here serves: `(host, tracker, project ids)`.
    unimplemented: Vec<(String, String, Vec<String>)>,
}

/// `projectChangeRequestHost`: the canonical key's host, lower case.
fn key_host(canonical_key: Option<&str>) -> Option<String> {
    canonical_key
        .and_then(|k| k.split('/').next())
        .map(|h| h.trim().to_lowercase())
        .filter(|h| !h.is_empty())
}

fn http_url(value: Option<&str>) -> Option<url::Url> {
    let url = url::Url::parse(value?).ok()?;
    matches!(url.scheme(), "http" | "https").then_some(url)
}

/// `URL.host`: the hostname with a non-default port.
fn authority_of(url: &url::Url) -> String {
    let host = url.host_str().unwrap_or_default().to_lowercase();
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    }
}

/// `issueScope`, or `repositorySelector` where the host does not override it.
fn issue_scope(identity: &Value) -> Option<String> {
    if identity["provider"] == "azure-devops" {
        return azure::issue_scope(identity);
    }
    if let Some(display) = identity["displayName"].as_str().filter(|d| !d.is_empty()) {
        return Some(display.to_owned());
    }
    match (identity["owner"].as_str(), identity["name"].as_str()) {
        (Some(owner), Some(name)) if !owner.is_empty() && !name.is_empty() => {
            Some(format!("{owner}/{name}"))
        }
        _ => None,
    }
}

/// `sourceControlDefinitions.issueBindings`: the primary repository, then the fork `origin`
/// names when it is on the same server.
fn issue_bindings(identity: Option<&Value>) -> Vec<Candidate> {
    let Some(identity) = identity else {
        return Vec::new();
    };
    let Some(tracker) = identity["provider"].as_str().filter(|p| *p != "unknown") else {
        return Vec::new();
    };
    let Some(scope) = issue_scope(identity) else {
        return Vec::new();
    };
    let host = key_host(identity["canonicalKey"].as_str()).unwrap_or_else(|| tracker.to_owned());
    let primary = Candidate {
        tracker: tracker.to_owned(),
        host: host.clone(),
        scope: scope.clone(),
        account_id: None,
    };
    let origin = &identity["origin"];
    if !origin.is_object() {
        return vec![primary];
    }
    let origin_url = http_url(origin["remoteUrl"].as_str());
    let primary_url = http_url(identity["locator"]["remoteUrl"].as_str())
        .or_else(|| http_url(identity["webUrl"].as_str()));
    let same_host =
        key_host(origin["canonicalKey"].as_str()) == key_host(identity["canonicalKey"].as_str());
    let url_differs = origin_url.as_ref().is_some_and(|o| match &primary_url {
        None => authority_of(o) != host,
        Some(p) => o.origin() != p.origin(),
    });
    if !same_host || url_differs {
        return vec![primary];
    }
    let canonical = origin["canonicalKey"].as_str().unwrap_or_default();
    let display = origin["displayName"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| canonical.split('/').skip(1).collect::<Vec<_>>().join("/"));
    let origin_scope = issue_scope(&json!({"displayName": display}));
    match origin_scope {
        Some(origin_scope) if origin_scope.to_lowercase() != scope.to_lowercase() => vec![
            primary,
            Candidate {
                tracker: tracker.to_owned(),
                host,
                scope: origin_scope,
                account_id: None,
            },
        ],
        _ => vec![primary],
    }
}

async fn shells(state: &SharedState, project_id: Option<&str>) -> Vec<Shell> {
    let ids = project_id.map(|id| vec![id.to_owned()]);
    crate::forge::pull_requests::project_rows(state, ids.as_deref())
        .await
        .into_iter()
        .map(|row| Shell {
            id: row.project_id,
            title: row.title,
            workspace_root: row.workspace_root,
        })
        .collect()
}

fn api_for(
    state: &SharedState,
    settings: &Value,
    kind: Kind,
    account: Option<String>,
    interactive: bool,
) -> Api {
    Api {
        kind,
        state: state.clone(),
        settings: settings.clone(),
        account,
        interactive,
    }
}

async fn list_projects(state: &SharedState, filter: Filter<'_>, interactive: bool) -> Projects {
    let all = shells(state, filter.project_id).await;
    let shells: Vec<Shell> = all
        .into_iter()
        .filter(|p| !filter.exclude.contains(&p.id))
        .collect();
    let mut projects = Projects {
        supported: Vec::new(),
        unimplemented: Vec::new(),
    };
    if shells.is_empty() {
        return projects;
    }
    let bound = crate::forge::issue_trackers::bindings(state, filter.project_id).await;
    let settings = crate::forge::settings(state);
    let host = filter.host.map(|h| h.trim().to_lowercase());
    for shell in shells {
        let identity = crate::forge::identity::resolve(&shell.workspace_root).await;
        let mut candidates = Vec::new();
        if let Some((_, tracker, account_id, scope, additional)) = bound
            .iter()
            .find(|(project_id, ..)| *project_id == shell.id)
            && let Some(standalone_host) = Kind::of(tracker).and_then(Kind::standalone_host)
        {
            let extra: Vec<String> = serde_json::from_str(additional).unwrap_or_default();
            for scope in std::iter::once(scope.clone()).chain(extra) {
                candidates.push(Candidate {
                    tracker: tracker.clone(),
                    host: standalone_host.to_owned(),
                    scope,
                    account_id: account_id.clone(),
                });
            }
        }
        candidates.extend(issue_bindings(identity.as_ref()));
        for candidate in candidates {
            if let Some(host) = &host
                && candidate.host != *host
                && Some(candidate.host.as_str()) != filter.authority
            {
                continue;
            }
            let Some(kind) = Kind::of(&candidate.tracker) else {
                match projects
                    .unimplemented
                    .iter_mut()
                    .find(|(h, ..)| *h == candidate.host)
                {
                    Some(entry) => {
                        if !entry.2.contains(&shell.id) {
                            entry.2.push(shell.id.clone());
                        }
                    }
                    None => projects.unimplemented.push((
                        candidate.host.clone(),
                        candidate.tracker.clone(),
                        vec![shell.id.clone()],
                    )),
                }
                continue;
            };
            projects.supported.push(Project {
                shell: shell.clone(),
                api: api_for(
                    state,
                    &settings,
                    kind,
                    candidate.account_id.clone(),
                    interactive,
                ),
                tracker: candidate.tracker,
                host: candidate.host,
                scope: candidate.scope,
                account_id: candidate.account_id,
                writable: true,
            });
        }
    }
    projects
}

/// `IssueScopeRef`, decoded.
#[derive(Debug, Clone)]
pub(crate) struct ScopeRef {
    pub project_id: String,
    pub tracker: String,
    pub host: Option<String>,
    pub scope: String,
}

/// `requireStandaloneProject`: a project with no binding for a standalone tracker still serves
/// its references with the environment's first account.
async fn require_standalone_project(
    state: &SharedState,
    reference: &ScopeRef,
    kind: Kind,
    interactive: bool,
) -> IssueResult<Project> {
    let standalone_host = kind.standalone_host().unwrap_or_default();
    if let Some(host) = &reference.host
        && host.trim().to_lowercase() != standalone_host
    {
        return Err(unsupported_tracker());
    }
    let Some(shell) = shells(state, Some(&reference.project_id))
        .await
        .into_iter()
        .next()
    else {
        return Err(unsupported_tracker());
    };
    let settings = crate::forge::settings(state);
    Ok(Project {
        shell,
        api: api_for(state, &settings, kind, None, interactive),
        tracker: reference.tracker.clone(),
        host: standalone_host.to_owned(),
        scope: reference.scope.trim().to_owned(),
        account_id: None,
        writable: true,
    })
}

/// `requireProject`: the project serving a reference, writable only for one of its own scopes.
async fn require_project(
    state: &SharedState,
    reference: &ScopeRef,
    interactive: bool,
) -> IssueResult<Project> {
    let projects = list_projects(
        state,
        Filter {
            project_id: Some(&reference.project_id),
            ..Filter::default()
        },
        interactive,
    )
    .await;
    let host = reference.host.as_ref().map(|h| h.trim().to_lowercase());
    let on_tracker: Vec<&Project> = projects
        .supported
        .iter()
        .filter(|p| p.tracker == reference.tracker)
        .collect();
    if on_tracker.is_empty()
        && let Some(kind) = Kind::of(&reference.tracker).filter(|k| k.is_standalone())
    {
        return require_standalone_project(state, reference, kind, interactive).await;
    }
    let on_host: Vec<&Project> = on_tracker
        .into_iter()
        .filter(|p| host.as_ref().is_none_or(|h| p.host == *h))
        .collect();
    let scope = reference.scope.trim();
    let own = on_host
        .iter()
        .find(|p| p.scope.to_lowercase() == scope.to_lowercase());
    let Some(served) = own.or(on_host.first()) else {
        return Err(unsupported_tracker());
    };
    let mut served = (*served).clone();
    served.scope = scope.to_owned();
    served.writable = own.is_some();
    Ok(served)
}

async fn require_writable(
    state: &SharedState,
    reference: &ScopeRef,
    operation: &str,
) -> IssueResult<Project> {
    let project = require_project(state, reference, true).await?;
    if project.writable {
        Ok(project)
    } else {
        Err(read_only(operation))
    }
}

// ----- the detail cache -----

struct Cached {
    at: Instant,
    detail: Value,
}

fn detail_cache() -> &'static Mutex<Vec<(String, Cached)>> {
    static CACHE: OnceLock<Mutex<Vec<(String, Cached)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

fn detail_cache_key(project: &Project, key: &str) -> String {
    [
        project.tracker.as_str(),
        project.host.as_str(),
        project.account_id.as_deref().unwrap_or_default(),
        project.scope.as_str(),
        key,
    ]
    .map(str::to_lowercase)
    .join(" ")
}

fn invalidate_detail(project: &Project, key: &str) {
    let wanted = detail_cache_key(project, key);
    detail_cache()
        .lock()
        .expect("cache")
        .retain(|(k, _)| *k != wanted);
}

fn cached_detail(key: &str) -> Option<Value> {
    let mut cache = detail_cache().lock().expect("cache");
    cache.retain(|(_, c)| c.at.elapsed() < DETAIL_CACHE_TTL);
    cache
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, c)| c.detail.clone())
}

fn store_detail(key: String, detail: &Value) {
    let mut cache = detail_cache().lock().expect("cache");
    cache.retain(|(k, _)| *k != key);
    if cache.len() >= DETAIL_CACHE_CAPACITY {
        cache.remove(0);
    }
    cache.push((
        key,
        Cached {
            at: Instant::now(),
            detail: detail.clone(),
        },
    ));
}

// ----- operations -----

/// `IssueListEntry`'s fields in schema order, which is the order Effect encodes them in.
const ENTRY_FIELDS: [&str; 17] = [
    "tracker",
    "host",
    "scope",
    "key",
    "displayKey",
    "title",
    "url",
    "author",
    "state",
    "createdAt",
    "updatedAt",
    "closedAt",
    "assignees",
    "labels",
    "commentCount",
    "projectId",
    "projectTitle",
];

/// `IssueDetail`'s fields after the entry's, in schema order.
const DETAIL_FIELDS: [&str; 13] = [
    "writable",
    "capabilities",
    "viewerPermissions",
    "states",
    "viewer",
    "body",
    "reactions",
    "comments",
    "commentAudiences",
    "commentsCursor",
    "commentsUnavailable",
    "events",
    "linkedPullRequests",
];

/// The object's fields in the order `fields` names them, then any others as they were.
fn in_schema_order<'a>(value: Value, fields: impl IntoIterator<Item = &'a str>) -> Value {
    let Value::Object(mut map) = value else {
        return value;
    };
    let mut ordered = Map::new();
    for field in fields {
        if let Some(v) = map.remove(field) {
            ordered.insert(field.to_owned(), v);
        }
    }
    ordered.extend(map);
    Value::Object(ordered)
}

fn to_entry(project: &Project, item: &Value) -> Value {
    let mut entry = item.clone();
    entry["tracker"] = json!(project.tracker);
    entry["host"] = json!(project.host);
    entry["scope"] = json!(project.scope);
    entry["projectId"] = json!(project.shell.id);
    entry["projectTitle"] = json!(project.shell.title);
    in_schema_order(entry, ENTRY_FIELDS)
}

fn to_detail(project: &Project, issue: &Value) -> Value {
    let mut detail = to_entry(project, issue);
    detail["writable"] = json!(project.writable);
    detail["capabilities"] = project.capabilities();
    in_schema_order(detail, ENTRY_FIELDS.into_iter().chain(DETAIL_FIELDS))
}

fn mapped(operation: &'static str) -> impl Fn(TrackerError) -> Value {
    move |error| error.to_issue_error(operation)
}

struct ListRequest {
    state: String,
    involvement: String,
    project_id: Option<String>,
    exclude: Vec<String>,
    host: Option<String>,
    limit: u64,
    cursors: Option<Map<String, Value>>,
    query: Option<String>,
    labels: Vec<String>,
    assignee: Option<String>,
    sort: String,
    refresh: bool,
}

/// `listCursorKey`.
fn list_cursor_key(project: &Project) -> String {
    let scope = project.scope.to_lowercase();
    match &project.account_id {
        None => format!("{} {scope}", project.host),
        Some(account) => format!("{} {account}/{scope}", project.host),
    }
}

fn viewer_key(project: &Project) -> String {
    match &project.account_id {
        None => project.host.clone(),
        Some(account) => format!("{} {account}", project.host),
    }
}

/// JS `Date.parse` for the ISO times trackers send; unreadable sorts last.
fn sort_time(value: &Value) -> f64 {
    value
        .as_str()
        .and_then(crate::time::parse_iso)
        .map_or(f64::NEG_INFINITY, |ms| ms as f64)
}

async fn list(state: &SharedState, input: ListRequest) -> IssueResult {
    let projects = list_projects(
        state,
        Filter {
            project_id: input.project_id.as_deref(),
            exclude: &input.exclude,
            ..Filter::default()
        },
        false,
    )
    .await;
    let supported = projects.supported;
    let host = input.host.as_ref().map(|h| h.trim().to_lowercase());
    let mut scopes: Vec<(String, Project)> = Vec::new();
    for project in &supported {
        if host.as_ref().is_some_and(|h| project.host != *h) {
            continue;
        }
        let key = list_cursor_key(project);
        if !scopes.iter().any(|(k, _)| *k == key) {
            scopes.push((key, project.clone()));
        }
    }

    let mut trackers: Vec<(String, Value)> = Vec::new();
    let mut counted = HashSet::new();
    for project in &supported {
        if !counted.insert(format!("{} {}", project.host, project.shell.id)) {
            continue;
        }
        match trackers.iter_mut().find(|(h, _)| *h == project.host) {
            Some((_, summary)) => {
                summary["projectCount"] = json!(summary["projectCount"].as_u64().unwrap_or(0) + 1);
            }
            None => trackers.push((
                project.host.clone(),
                json!({
                    "tracker": project.tracker,
                    "host": project.host,
                    "projectCount": 1,
                    "capabilities": project.capabilities(),
                    "configured": true,
                    "detail": null,
                }),
            )),
        }
    }
    let mut host_accounts: Vec<(String, Vec<String>)> = Vec::new();
    for (_, project) in &scopes {
        let account = viewer_key(project);
        match host_accounts.iter_mut().find(|(h, _)| *h == project.host) {
            Some((_, accounts)) => {
                if !accounts.contains(&account) {
                    accounts.push(account);
                }
            }
            None => host_accounts.push((project.host.clone(), vec![account])),
        }
    }

    type ViewerCell = Arc<OnceCell<Result<String, TrackerError>>>;
    let viewer_cells: HashMap<String, ViewerCell> = scopes
        .iter()
        .map(|(_, p)| (viewer_key(p), Arc::new(OnceCell::new())))
        .collect();
    let viewer_order: Mutex<Vec<String>> = Mutex::default();
    let limit = input.limit;
    let reads = scopes
        .iter()
        .map(|(key, project)| {
            let continuing = input.cursors.as_ref();
            let cell = viewer_cells.get(&viewer_key(project)).cloned();
            let input = &input;
            let viewer_order = &viewer_order;
            async move {
                if let Some(continuing) = continuing
                    && !continuing.contains_key(key)
                {
                    return None;
                }
                let cursor = continuing.and_then(|c| c[key].as_str()).map(str::to_owned);
                let target = project.target("");
                let viewer = if input.involvement == "all" {
                    Ok(None)
                } else {
                    let cell = cell.expect("viewer cell");
                    cell.get_or_init(|| async {
                        let viewer = project.api.get_viewer(&target).await;
                        // Node fills `viewers` as each read lands, so that is its order too.
                        if viewer.is_ok() {
                            viewer_order
                                .lock()
                                .expect("viewer order")
                                .push(viewer_key(project));
                        }
                        viewer
                    })
                    .await
                    .clone()
                    .map(Some)
                };
                let page = match viewer {
                    Err(error) => Err(error),
                    Ok(viewer) => {
                        let list_input = ListInput {
                            involvement: input.involvement.clone(),
                            viewer,
                            state: input.state.clone(),
                            limit,
                            query: input.query.clone(),
                            labels: input.labels.clone(),
                            assignee: input.assignee.clone(),
                            sort: input.sort.clone(),
                            cursor: cursor.clone(),
                            refresh: input.refresh,
                        };
                        project.api.list_issues(&target, &list_input).await
                    }
                };
                Some((key.clone(), project.clone(), cursor, page))
            }
        })
        .collect::<Vec<_>>();
    use futures_util::StreamExt;
    // Node records each scope as its read lands, which orders cursors, viewers and ties.
    let results: Vec<_> = futures_util::stream::iter(reads)
        .buffer_unordered(SCOPE_CONCURRENCY)
        .collect()
        .await;

    let mut entries: Vec<Value> = Vec::new();
    let mut errors: Vec<Value> = Vec::new();
    let mut next_cursors = Map::new();
    let mut unusable: HashMap<String, String> = HashMap::new();
    let mut usable: HashSet<String> = HashSet::new();
    for (key, project, cursor, page) in results.into_iter().flatten() {
        match page {
            Err(failure) => {
                if let Some(cursor) = cursor {
                    next_cursors.insert(key, json!(cursor));
                }
                if failure.unusable() {
                    unusable.insert(viewer_key(&project), failure.wire_detail());
                } else {
                    usable.insert(project.host.clone());
                }
                let forked = supported.iter().any(|other| {
                    other.shell.id == project.shell.id && other.scope != project.scope
                });
                errors.push(json!({
                    "projectId": project.shell.id,
                    "projectTitle": if forked { format!("{} ({})", project.shell.title, project.scope) } else { project.shell.title.clone() },
                    "message": failure.wire_detail(),
                }));
            }
            Ok(page) => {
                usable.insert(project.host.clone());
                for item in page["items"].as_array().into_iter().flatten() {
                    entries.push(to_entry(&project, item));
                }
                if let Some(next) = page["nextCursor"].as_str() {
                    next_cursors.insert(key, json!(next));
                }
            }
        }
    }
    let viewers: Map<String, Value> = viewer_order
        .into_inner()
        .expect("viewer order")
        .into_iter()
        .filter_map(|key| match viewer_cells.get(&key).and_then(|c| c.get()) {
            Some(Ok(viewer)) => Some((key, json!(viewer))),
            _ => None,
        })
        .collect();
    for (host, accounts) in &host_accounts {
        let details: Vec<Option<&String>> = accounts.iter().map(|a| unusable.get(a)).collect();
        let Some((_, summary)) = trackers.iter_mut().find(|(h, _)| h == host) else {
            continue;
        };
        if usable.contains(host) || details.contains(&None) {
            continue;
        }
        summary["configured"] = json!(false);
        summary["detail"] = details
            .first()
            .copied()
            .flatten()
            .map_or(Value::Null, |d| json!(d));
    }
    for (host, tracker, project_ids) in projects.unimplemented {
        let summary = json!({
            "tracker": tracker,
            "host": host,
            "projectCount": project_ids.len(),
            "capabilities": null,
            "configured": false,
            "detail": "Issues cannot be browsed for this host yet.",
        });
        match trackers.iter_mut().find(|(h, _)| *h == host) {
            Some(entry) => entry.1 = summary,
            None => trackers.push((host, summary)),
        }
    }
    let field = if input.sort == "created" {
        "createdAt"
    } else {
        "updatedAt"
    };
    entries.sort_by(|a, b| {
        let (at, bt) = (sort_time(&a[field]), sort_time(&b[field]));
        if at != bt {
            return bt.partial_cmp(&at).unwrap_or(std::cmp::Ordering::Equal);
        }
        let (a, b) = (
            a[field].as_str().unwrap_or_default(),
            b[field].as_str().unwrap_or_default(),
        );
        b.cmp(a)
    });
    Ok(json!({
        "viewers": viewers,
        "trackers": trackers.into_iter().map(|(_, t)| t).collect::<Vec<_>>(),
        "entries": entries,
        "errors": errors,
        "nextCursors": next_cursors,
        "scopes": scopes.iter().map(|(_, p)| json!({
            "projectId": p.shell.id,
            "tracker": p.tracker,
            "host": p.host,
            "scope": p.scope,
        })).collect::<Vec<_>>(),
    }))
}

/// `list` for a payload the caller already checked (the MCP tools).
pub(crate) async fn list_payload(state: &SharedState, payload: &Value) -> IssueResult {
    let request = list_request(payload)
        .map_err(|_| operation_error("list", "The issue listing request is invalid."))?;
    list(state, request).await
}

pub(crate) async fn detail(
    state: &SharedState,
    reference: &ScopeRef,
    key: &str,
    refresh: bool,
) -> IssueResult {
    let project = require_project(state, reference, false).await?;
    if refresh {
        invalidate_detail(&project, key);
    }
    let cache_key = detail_cache_key(&project, key);
    if let Some(issue) = cached_detail(&cache_key) {
        return Ok(to_detail(&project, &issue));
    }
    let issue = project
        .api
        .get_issue(&project.target(key))
        .await
        .map_err(mapped("detail"))?;
    store_detail(cache_key, &issue);
    Ok(to_detail(&project, &issue))
}

/// `linkMetadata`: `{title, url, displayKey}` for a thread's link.
pub(crate) async fn link_metadata(
    state: &SharedState,
    reference: &ScopeRef,
    key: &str,
) -> IssueResult {
    let project = require_project(state, reference, false).await?;
    project
        .api
        .get_issue_link(&project.target(key))
        .await
        .map_err(mapped("detail"))
}

async fn comments(
    state: &SharedState,
    reference: &ScopeRef,
    key: &str,
    cursor: &str,
) -> IssueResult {
    let project = require_project(state, reference, false).await?;
    project
        .api
        .get_comments(&project.target(key), cursor)
        .await
        .map_err(mapped("comments"))
}

async fn templates(state: &SharedState, reference: &ScopeRef) -> IssueResult {
    let project = require_project(state, reference, false).await?;
    if !project.api.kind.has_templates() || !project.capability("templates") {
        return Err(unsupported("templates", "issue templates"));
    }
    project
        .api
        .list_templates(&project.target(""))
        .await
        .map_err(mapped("templates"))
}

async fn candidates(state: &SharedState, reference: &ScopeRef, query: Option<&str>) -> IssueResult {
    let project = require_project(state, reference, true).await?;
    if !(project.capability("labels") || project.capability("assignees")) {
        return Err(unsupported("candidates", "labels or assignees"));
    }
    let query = query.map(str::trim).filter(|q| !q.is_empty());
    project
        .api
        .list_candidates(&project.target(""), query)
        .await
        .map_err(mapped("candidates"))
}

pub(crate) async fn create(
    state: &SharedState,
    reference: &ScopeRef,
    title: &str,
    body: &str,
    labels: &[String],
    assignees: &[String],
) -> IssueResult {
    let project = require_writable(state, reference, "create").await?;
    if !project.capability("create") {
        return Err(unsupported("create", "filing issues"));
    }
    project
        .api
        .create(&project.target(""), title, body, labels, assignees)
        .await
        .map_err(mapped("create"))
}

pub(crate) async fn comment(
    state: &SharedState,
    reference: &ScopeRef,
    key: &str,
    body: &str,
    audience: Option<&str>,
) -> IssueResult<()> {
    let project = require_writable(state, reference, "comment").await?;
    if body.trim().is_empty() {
        return Err(operation_error("comment", "A comment needs some text."));
    }
    if audience == Some("internal") && !project.capability("internalComments") {
        return Err(unsupported("comment", "internal notes"));
    }
    if !project.capability("comment") {
        return Err(unsupported("comment", "comments"));
    }
    let result = project
        .api
        .comment(&project.target(key), body, audience)
        .await
        .map_err(mapped("comment"));
    invalidate_detail(&project, key);
    result
}

async fn update(
    state: &SharedState,
    reference: &ScopeRef,
    key: &str,
    input: &UpdateInput,
) -> IssueResult<()> {
    let project = require_writable(state, reference, "update").await?;
    let wants_words = input.title.is_some() || input.body.is_some();
    if !wants_words && input.labels.is_none() && input.assignees.is_none() {
        return Err(operation_error("update", "Nothing to change."));
    }
    if wants_words && !project.capability("edit") {
        return Err(unsupported("update", "editing the title or body"));
    }
    if input.labels.is_some() && !project.capability("labels") {
        return Err(unsupported("update", "labels"));
    }
    if input.assignees.is_some() && !project.capability("assignees") {
        return Err(unsupported("update", "assignees"));
    }
    let result = project
        .api
        .update(&project.target(key), input)
        .await
        .map_err(mapped("update"));
    invalidate_detail(&project, key);
    result
}

pub(crate) async fn set_state(
    state: &SharedState,
    reference: &ScopeRef,
    key: &str,
    wanted: &str,
) -> IssueResult<()> {
    let project = require_writable(state, reference, "setState").await?;
    let result = project
        .api
        .set_state(&project.target(key), wanted)
        .await
        .map_err(mapped("setState"));
    invalidate_detail(&project, key);
    result
}

async fn react(
    state: &SharedState,
    reference: &ScopeRef,
    key: &str,
    subject_id: Option<&str>,
    content: &str,
    reacted: bool,
) -> IssueResult<()> {
    let project = require_writable(state, reference, "react").await?;
    if !project.capability("reactions") {
        return Err(unsupported("react", "reactions"));
    }
    let result = project
        .api
        .set_reaction(&project.target(key), subject_id, content, reacted)
        .await
        .map_err(mapped("react"));
    invalidate_detail(&project, key);
    result
}

/// `projectScope`: the tracker and container a project's own issues live in.
pub(crate) async fn project_scope(
    state: &SharedState,
    project_id: &str,
    key: Option<&str>,
    scope: Option<&str>,
) -> IssueResult {
    let projects = list_projects(
        state,
        Filter {
            project_id: Some(project_id),
            ..Filter::default()
        },
        false,
    )
    .await;
    let supported = projects.supported;
    if supported.is_empty() {
        return Err(unsupported_tracker());
    }
    let named = scope.map(|s| s.trim().to_lowercase());
    let prefix = key.map(str::to_lowercase);
    let own = match &named {
        None => supported
            .iter()
            .find(|c| {
                prefix
                    .as_ref()
                    .is_some_and(|p| p.starts_with(&format!("{}-", c.scope.to_lowercase())))
            })
            .or(supported.first()),
        Some(named) => supported.iter().find(|c| c.scope.to_lowercase() == *named),
    };
    let Some(own) = own else {
        let mut seen: Vec<&str> = Vec::new();
        for c in &supported {
            if !seen.contains(&c.scope.as_str()) {
                seen.push(&c.scope);
            }
        }
        return Err(not_found_error(
            "scope",
            &format!(
                "This project does not track {}. Use one of: {}.",
                scope.unwrap_or_default().trim(),
                seen.join(", ")
            ),
        ));
    };
    Ok(
        json!({"projectId": project_id, "tracker": own.tracker, "host": own.host, "scope": own.scope}),
    )
}

/// One issue a URL names, as a host or standalone tracker reads it.
struct ParsedLink {
    tracker: String,
    host: String,
    scope: String,
    key: String,
    /// The standalone tracker's workspace, which the issue's canonical URL must name.
    standalone: Option<(Kind, String)>,
    /// Another spelling of `scope` a binding may use (Azure's optional default collection).
    scope_alias: Option<String>,
}

/// GitHub's `parseIssueUrl`: `/<owner>/<repo>/issues/<n>` on a GitHub host, or a vouched one.
fn parse_github_issue_url(url: &url::Url, known: bool) -> Option<ParsedLink> {
    let host = url.host_str()?.to_lowercase();
    let github_host = host == "github.com"
        || host.ends_with(".ghe.com")
        || host.split('.').any(|l| l == "github");
    if !(known || github_host) || !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let mut parts = url.path().split('/');
    parts.next();
    let owner = parts.next().filter(|p| !p.is_empty())?;
    let repo = parts.next().filter(|p| !p.is_empty())?;
    if parts.next()? != "issues" {
        return None;
    }
    let number = parts.next()?;
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let value: f64 = number.parse().ok()?;
    if value <= 0.0 || value > 9_007_199_254_740_991.0 {
        return None;
    }
    Some(ParsedLink {
        tracker: "github".into(),
        host,
        scope: format!("{owner}/{repo}").to_lowercase(),
        key: (value as u64).to_string(),
        standalone: None,
        scope_alias: None,
    })
}

/// `sourceControlDefinitions.parseIssueUrl`: every forge in claim order (GitCafe, TanStack
/// Source, Azure DevOps, GitLab, GitHub, Forgejo), or only `kind`'s, which then trusts the host.
fn parse_forge_issue_url(url: &url::Url, kind: Option<&str>) -> Option<ParsedLink> {
    const CLAIM_ORDER: [&str; 6] = [
        "gitcafe",
        "tanstack-source",
        "azure-devops",
        "gitlab",
        "github",
        "forgejo",
    ];
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let known = kind.is_some();
    let only = kind.map(|kind| [kind]);
    only.as_ref()
        .map_or(&CLAIM_ORDER[..], |only| &only[..])
        .iter()
        .find_map(|kind| match *kind {
            "github" => parse_github_issue_url(url, known),
            "gitcafe" => parse_gitcafe_issue_url(url),
            "tanstack-source" => (url.host_str()?.eq_ignore_ascii_case("source.tanstack.com"))
                .then(|| issue_path(url, "tanstack-source", &TANSTACK_ISSUE_PATH))
                .flatten(),
            "azure-devops" => parse_azure_issue_url(url),
            "gitlab" => issue_path(url, "gitlab", &GITLAB_ISSUE_PATH),
            "forgejo" => (known || is_forgejo_host(url.host_str()?))
                .then(|| issue_path(url, "forgejo", &FORGEJO_ISSUE_PATH))
                .flatten(),
            _ => None,
        })
}

static GITLAB_ISSUE_PATH: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    // `(?!groups/)`, which the regex crate lacks, is checked in `issue_path`.
    regex::Regex::new(r"^/([^/]+(?:/[^/]+)+)/-/(?:issues(?:/incident)?|work_items)/(\d+)(?:/|$)")
        .expect("valid")
});
static FORGEJO_ISSUE_PATH: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"^/([^/]+(?:/[^/]+)+)/issues/(\d+)(?:/|$)").expect("valid")
});
static OWNER_REPO_ISSUE_PATH: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"^/([^/]+/[^/]+)/issues/(\d+)(?:/|$)").expect("valid")
});
static TANSTACK_ISSUE_PATH: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"^/(?:@|%40)?([^/@%]+/[^/]+)/issues/(\d+)(?:/|$)").expect("valid")
});
static AZURE_WORK_ITEM_PATH: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"^/([^/]+/[^/]+)/_workitems/edit/(\d+)(?:/|$)").expect("valid")
});
static AZURE_LEGACY_WORK_ITEM_PATH: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^/([^/]+)/_workitems/edit/(\d+)(?:/|$)").expect("valid")
    });

/// `parseIssuePath`: the route's scope and a positive safe-integer number, on the URL's host.
fn issue_path(url: &url::Url, tracker: &str, route: &regex::Regex) -> Option<ParsedLink> {
    let path = url.path();
    if tracker == "gitlab" && path.starts_with("/groups/") {
        return None;
    }
    let captures = route.captures(path)?;
    let scope = captures.get(1)?.as_str();
    let number: f64 = captures.get(2)?.as_str().parse().ok()?;
    if scope.is_empty() || number <= 0.0 || number > 9_007_199_254_740_991.0 {
        return None;
    }
    Some(ParsedLink {
        tracker: tracker.into(),
        host: url.host_str()?.to_lowercase(),
        scope: scope.to_lowercase(),
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        key: (number as u64).to_string(),
        standalone: None,
        scope_alias: None,
    })
}

/// Forgejo's `isForgejoHost`: Codeberg, or a host named after Forgejo or Gitea.
fn is_forgejo_host(host: &str) -> bool {
    let host = host.to_lowercase();
    host == "codeberg.org"
        || host
            .split('.')
            .any(|label| label == "forgejo" || label == "gitea")
}

/// GitCafe's `parseIssueUrl`: only its own hosts, with a decoded path that has no blanks.
fn parse_gitcafe_issue_url(url: &url::Url) -> Option<ParsedLink> {
    let host = url.host_str()?.to_lowercase();
    if host != "git.cafe" && host != "staging.git.cafe" {
        return None;
    }
    let mut link = issue_path(url, "gitcafe", &OWNER_REPO_ISSUE_PATH)?;
    let segments = link
        .scope
        .split('/')
        .map(crate::forge::remote::decode_uri_component)
        .collect::<Option<Vec<_>>>()?;
    if segments
        .iter()
        .any(|segment| segment.chars().any(|c| c.is_whitespace() || c == '/'))
    {
        return None;
    }
    link.scope = segments.join("/").to_lowercase();
    (!link.scope.is_empty()).then_some(link)
}

/// Azure DevOps' `parseIssueUrl`: a work item, its project decoded; on a legacy
/// `*.visualstudio.com` host the default collection is optional, so the other spelling is kept.
fn parse_azure_issue_url(url: &url::Url) -> Option<ParsedLink> {
    let legacy = url
        .host_str()?
        .to_lowercase()
        .ends_with(".visualstudio.com");
    let mut link = issue_path(url, "azure-devops", &AZURE_WORK_ITEM_PATH).or_else(|| {
        legacy
            .then(|| issue_path(url, "azure-devops", &AZURE_LEGACY_WORK_ITEM_PATH))
            .flatten()
    })?;
    link.scope = link
        .scope
        .split('/')
        .map(|segment| {
            crate::forge::remote::decode_uri_component(segment).unwrap_or_else(|| segment.into())
        })
        .collect::<Vec<_>>()
        .join("/")
        .to_lowercase();
    if legacy {
        link.scope_alias = match link.scope.strip_prefix("defaultcollection/") {
            Some(project) if !project.contains('/') => Some(project.to_owned()),
            _ if !link.scope.contains('/') => Some(format!("defaultcollection/{}", link.scope)),
            _ => None,
        };
    }
    Some(link)
}

fn parse_standalone_url(url: &url::Url) -> Option<ParsedLink> {
    if let Some(link) = linear::parse_issue_url(url) {
        return Some(ParsedLink {
            tracker: "linear".into(),
            host: linear::HOST.into(),
            scope: link.scope,
            key: link.key,
            standalone: Some((Kind::Linear, link.workspace)),
            scope_alias: None,
        });
    }
    jira::parse_issue_url(url).map(|link| ParsedLink {
        tracker: "jira".into(),
        host: jira::HOST.into(),
        scope: link.scope,
        key: link.key,
        standalone: Some((Kind::Jira, link.workspace)),
        scope_alias: None,
    })
}

fn canonical_workspace(kind: Kind, issue_url: &Value) -> Option<String> {
    let url = url::Url::parse(issue_url.as_str()?).ok()?;
    match kind {
        Kind::Linear => linear::parse_issue_url(&url).map(|l| l.workspace),
        Kind::Jira => jira::parse_issue_url(&url).map(|l| l.workspace),
        Kind::GitHub | Kind::GitLab | Kind::Forgejo | Kind::AzureDevOps => None,
    }
}

/// `resolveUrl`: the project that serves a link, preferring `preferred`; other scopes are read-only.
pub(crate) async fn resolve_url(
    state: &SharedState,
    value: &str,
    preferred: Option<&str>,
) -> IssueResult {
    let url = url::Url::parse(value)
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https"));
    let recognized = url.as_ref().and_then(|u| parse_forge_issue_url(u, None));
    let standalone = match (&recognized, &url) {
        (None, Some(u)) => parse_standalone_url(u),
        _ => None,
    };
    let git_host = match (&recognized, &standalone, &url) {
        (Some(_), ..) => recognized,
        (None, None, Some(u)) => {
            let host = u.host_str().unwrap_or_default().to_lowercase();
            let authority = authority_of(u);
            let projects = list_projects(
                state,
                Filter {
                    host: Some(&host),
                    authority: Some(&authority),
                    ..Filter::default()
                },
                false,
            )
            .await;
            projects
                .supported
                .iter()
                .find_map(|p| parse_forge_issue_url(u, Some(&p.tracker)))
        }
        _ => None,
    };
    let Some((parsed, url)) = git_host.or(standalone).zip(url) else {
        return Err(not_found_error(
            "resolveUrl",
            "This is not a recognised issue URL.",
        ));
    };
    let authority = authority_of(&url);
    let projects = list_projects(
        state,
        Filter {
            host: Some(&parsed.host),
            authority: Some(&authority),
            ..Filter::default()
        },
        false,
    )
    .await;
    let on_host: Vec<Project> = projects
        .supported
        .into_iter()
        .filter(|p| p.tracker == parsed.tracker)
        .collect();
    let on_authority: Vec<Project> = on_host
        .iter()
        .filter(|p| p.host == authority)
        .cloned()
        .collect();
    let on_tracker = if on_authority.is_empty() {
        on_host
    } else {
        on_authority
    };
    let scope = parsed.scope.to_lowercase();
    let prefer_first = |projects: Vec<&Project>| -> Option<Project> {
        projects
            .iter()
            .find(|p| Some(p.shell.id.as_str()) == preferred)
            .or(projects.first())
            .map(|p| (*p).clone())
    };
    let serve = |candidates: Vec<&Project>| -> Option<(Project, Value)> {
        let named = |name: Option<&str>| {
            prefer_first(
                candidates
                    .iter()
                    .copied()
                    .filter(|p| Some(p.scope.to_lowercase().as_str()) == name)
                    .collect(),
            )
        };
        let own = named(Some(&scope)).or_else(|| named(parsed.scope_alias.as_deref()));
        let lender = own.clone().or_else(|| prefer_first(candidates.clone()))?;
        let mut served = lender.clone();
        served.scope = if own.is_none() {
            parsed.scope.clone()
        } else {
            lender.scope.clone()
        };
        served.writable = own.is_some();
        let resolved = json!({
            "projectId": lender.shell.id,
            "tracker": lender.tracker,
            "host": lender.host,
            "scope": served.scope,
            "key": parsed.key,
            "writable": served.writable,
        });
        Some((served, resolved))
    };
    let Some((kind, workspace)) = parsed.standalone.clone() else {
        return match serve(on_tracker.iter().collect()) {
            Some((_, resolved)) => Ok(resolved),
            None => Err(operation_error(
                "resolveUrl",
                &format!(
                    "No project in T3 Code is on {}. Add any {} project to read its issues.",
                    parsed.host, parsed.host
                ),
            )),
        };
    };
    let not_in_workspace = || {
        not_found_error(
            "resolveUrl",
            "This issue URL does not belong to the connected workspace.",
        )
    };
    let preferred_order = |projects: Vec<&Project>| -> Vec<Project> {
        let mut out: Vec<Project> = projects
            .iter()
            .filter(|p| Some(p.shell.id.as_str()) == preferred)
            .map(|p| (*p).clone())
            .collect();
        out.extend(projects.iter().map(|p| (*p).clone()));
        out
    };
    let exact: Vec<&Project> = on_tracker
        .iter()
        .filter(|p| p.scope.to_lowercase() == scope)
        .collect();
    let mut ordered = preferred_order(exact);
    ordered.extend(preferred_order(on_tracker.iter().collect()));
    let mut accounts: Vec<Option<String>> = Vec::new();
    for project in &ordered {
        if !accounts.contains(&project.account_id) {
            accounts.push(project.account_id.clone());
        }
    }
    if accounts.is_empty() {
        let Some(preferred) = preferred else {
            return Err(unsupported_tracker());
        };
        let reference = ScopeRef {
            project_id: preferred.to_owned(),
            tracker: parsed.tracker.clone(),
            host: None,
            scope: parsed.scope.clone(),
        };
        let served = require_standalone_project(state, &reference, kind, false).await?;
        let mut target = served.target(&parsed.key);
        target.scope = parsed.scope.clone();
        let issue = served
            .api
            .get_issue(&target)
            .await
            .map_err(mapped("resolveUrl"))?;
        if canonical_workspace(kind, &issue["url"]).as_deref() != Some(workspace.as_str()) {
            return Err(not_in_workspace());
        }
        return Ok(json!({
            "projectId": served.shell.id,
            "tracker": served.tracker,
            "host": served.host,
            "scope": served.scope,
            "key": parsed.key,
            "writable": served.writable,
            "issue": to_detail(&served, &issue),
        }));
    }
    let mut failure: Option<Value> = None;
    for account in accounts {
        let Some((served, mut resolved)) = serve(
            on_tracker
                .iter()
                .filter(|p| p.account_id == account)
                .collect(),
        ) else {
            continue;
        };
        let lender_target = Target {
            cwd: served.shell.workspace_root.clone(),
            host: served.host.clone(),
            scope: parsed.scope.clone(),
            key: parsed.key.clone(),
        };
        match served.api.get_issue(&lender_target).await {
            Err(error) => {
                let error = error.to_issue_error("resolveUrl");
                let missed =
                    |e: &Value| e["_tag"] == "IssueOperationError" && e["reason"] == "not-found";
                if failure.as_ref().is_none_or(missed) {
                    failure = Some(error);
                }
            }
            Ok(issue) => {
                if canonical_workspace(kind, &issue["url"]).as_deref() == Some(workspace.as_str()) {
                    resolved["issue"] = to_detail(&served, &issue);
                    return Ok(resolved);
                }
            }
        }
    }
    Err(failure.unwrap_or_else(not_in_workspace))
}

// ----- RPC -----

fn decode_error(message: String) -> Reply {
    die(message)
}

fn trimmed_field(payload: &Value, key: &str) -> Result<String, Reply> {
    match payload.get(key) {
        None => Err(decode_error(format!("Missing key\n  at [\"{key}\"]"))),
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(text.trim().to_owned()),
        Some(Value::String(_)) => Err(decode_error(format!(
            "Expected a non-blank string\n  at [\"{key}\"]"
        ))),
        Some(other) => Err(decode_error(format!(
            "Expected string, got {other}\n  at [\"{key}\"]"
        ))),
    }
}

fn optional_trimmed(payload: &Value, key: &str) -> Result<Option<String>, Reply> {
    match payload.get(key) {
        None => Ok(None),
        Some(_) => trimmed_field(payload, key).map(Some),
    }
}

fn optional_bool(payload: &Value, key: &str) -> Result<Option<bool>, Reply> {
    match payload.get(key) {
        None => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(other) => Err(decode_error(format!(
            "Expected boolean, got {other}\n  at [\"{key}\"]"
        ))),
    }
}

fn string_list(payload: &Value, key: &str, max: usize) -> Result<Option<Vec<String>>, Reply> {
    match payload.get(key) {
        None => Ok(None),
        Some(Value::Array(items)) => {
            if items.len() > max {
                return Err(decode_error(format!(
                    "Expected an array of at most {max} item(s), got {}\n  at [\"{key}\"]",
                    payload[key]
                )));
            }
            items
                .iter()
                .enumerate()
                .map(|(i, item)| match item.as_str().map(str::trim) {
                    Some(text) if !text.is_empty() => Ok(text.to_owned()),
                    _ => Err(decode_error(format!(
                        "Expected a non-blank string\n  at [\"{key}\"][{i}]"
                    ))),
                })
                .collect::<Result<Vec<_>, _>>()
                .map(Some)
        }
        Some(other) => Err(decode_error(format!(
            "Expected array, got {other}\n  at [\"{key}\"]"
        ))),
    }
}

fn literal(
    payload: &Value,
    key: &str,
    allowed: &[&str],
    required: bool,
) -> Result<Option<String>, Reply> {
    match payload.get(key) {
        None if required => Err(decode_error(format!("Missing key\n  at [\"{key}\"]"))),
        None => Ok(None),
        Some(Value::String(text)) if allowed.contains(&text.as_str()) => Ok(Some(text.clone())),
        Some(other) => Err(decode_error(format!(
            "Expected {}, got {other}\n  at [\"{key}\"]",
            allowed
                .iter()
                .map(|a| format!("\"{a}\""))
                .collect::<Vec<_>>()
                .join(" | ")
        ))),
    }
}

fn scope_ref(payload: &Value) -> Result<ScopeRef, Reply> {
    let project_id = trimmed_field(payload, "projectId")?;
    let tracker = trimmed_field(payload, "tracker")?;
    let mut chars = tracker.chars();
    let valid = tracker.len() <= 64
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !valid {
        return Err(decode_error(format!(
            "Expected a string matching the RegExp ^[a-z][a-z0-9-]*$, got {}\n  at [\"tracker\"]",
            json!(tracker)
        )));
    }
    Ok(ScopeRef {
        project_id,
        tracker,
        host: optional_trimmed(payload, "host")?,
        scope: trimmed_field(payload, "scope")?,
    })
}

fn body_text(
    payload: &Value,
    key: &str,
    required: bool,
    non_empty: bool,
) -> Result<Option<String>, Reply> {
    match payload.get(key) {
        None if required => Err(decode_error(format!("Missing key\n  at [\"{key}\"]"))),
        None => Ok(None),
        Some(Value::String(text)) => {
            if non_empty && text.is_empty() {
                return Err(decode_error(format!(
                    "Expected a value with a length of at least 1, got \"\"\n  at [\"{key}\"]"
                )));
            }
            if text.chars().count() > 65_536 {
                return Err(decode_error(format!(
                    "Expected a value with a length of at most 65536\n  at [\"{key}\"]"
                )));
            }
            Ok(Some(text.clone()))
        }
        Some(other) => Err(decode_error(format!(
            "Expected string, got {other}\n  at [\"{key}\"]"
        ))),
    }
}

fn list_request(payload: &Value) -> Result<ListRequest, Reply> {
    let state = literal(payload, "state", &["all", "open", "closed"], true)?.unwrap_or_default();
    let involvement = literal(
        payload,
        "involvement",
        &["all", "assigned", "authored", "mentioned"],
        false,
    )?;
    let sort = literal(payload, "sort", &["updated", "created"], false)?;
    let limit = match payload.get("limit") {
        None => DEFAULT_LIST_LIMIT,
        Some(value) => match value.as_u64() {
            Some(n) if (1..=200).contains(&n) => n,
            _ => {
                return Err(decode_error(format!(
                    "Expected a value between 1 and 200, got {value}\n  at [\"limit\"]"
                )));
            }
        },
    };
    let cursors = match payload.get("cursors") {
        None => None,
        Some(Value::Object(map)) => Some(map.clone()),
        Some(other) => {
            return Err(decode_error(format!(
                "Expected object, got {other}\n  at [\"cursors\"]"
            )));
        }
    };
    let refresh = optional_bool(payload, "refresh")?.unwrap_or(false);
    Ok(ListRequest {
        refresh,
        state,
        involvement: involvement.unwrap_or_else(|| "all".into()),
        project_id: optional_trimmed(payload, "projectId")?,
        exclude: string_list(payload, "excludeProjectIds", 1000)?.unwrap_or_default(),
        host: optional_trimmed(payload, "host")?,
        limit,
        cursors,
        query: optional_trimmed(payload, "query")?,
        labels: string_list(payload, "labels", 20)?.unwrap_or_default(),
        assignee: optional_trimmed(payload, "assignee")?,
        sort: sort.unwrap_or_else(|| "updated".into()),
    })
}

const REACTIONS: [&str; 8] = [
    "thumbs-up",
    "thumbs-down",
    "laugh",
    "hooray",
    "confused",
    "heart",
    "rocket",
    "eyes",
];

async fn handle(state: &SharedState, tag: &str, payload: &Value) -> Result<IssueResult, Reply> {
    let unit = |r: IssueResult<()>| r.map(|()| Value::Null);
    Ok(match tag {
        "issues.list" => list(state, list_request(payload)?).await,
        "issues.detail" => {
            let reference = scope_ref(payload)?;
            let key = trimmed_field(payload, "key")?;
            let refresh = optional_bool(payload, "refresh")?.unwrap_or(false);
            detail(state, &reference, &key, refresh).await
        }
        "issues.comments" => {
            let reference = scope_ref(payload)?;
            let key = trimmed_field(payload, "key")?;
            let cursor = trimmed_field(payload, "cursor")?;
            comments(state, &reference, &key, &cursor).await
        }
        "issues.templates" => templates(state, &scope_ref(payload)?).await,
        "issues.candidates" => {
            let reference = scope_ref(payload)?;
            let query = body_text(payload, "query", false, false)?;
            candidates(state, &reference, query.as_deref()).await
        }
        "issues.create" => {
            let reference = scope_ref(payload)?;
            let title = trimmed_field(payload, "title")?;
            let body = body_text(payload, "body", true, false)?.unwrap_or_default();
            let labels = string_list(payload, "labels", 50)?
                .ok_or_else(|| decode_error("Missing key\n  at [\"labels\"]".into()))?;
            let assignees = string_list(payload, "assignees", 25)?
                .ok_or_else(|| decode_error("Missing key\n  at [\"assignees\"]".into()))?;
            create(state, &reference, &title, &body, &labels, &assignees).await
        }
        "issues.comment" => {
            let reference = scope_ref(payload)?;
            let key = trimmed_field(payload, "key")?;
            let body = body_text(payload, "body", true, true)?.unwrap_or_default();
            let audience = literal(payload, "audience", &["internal", "public"], false)?;
            unit(comment(state, &reference, &key, &body, audience.as_deref()).await)
        }
        "issues.update" => {
            let reference = scope_ref(payload)?;
            let key = trimmed_field(payload, "key")?;
            let input = UpdateInput {
                title: optional_trimmed(payload, "title")?,
                body: body_text(payload, "body", false, false)?,
                labels: string_list(payload, "labels", 50)?,
                assignees: string_list(payload, "assignees", 25)?,
            };
            unit(update(state, &reference, &key, &input).await)
        }
        "issues.setState" => {
            let reference = scope_ref(payload)?;
            let key = trimmed_field(payload, "key")?;
            let wanted = trimmed_field(payload, "state")?;
            unit(set_state(state, &reference, &key, &wanted).await)
        }
        "issues.react" => {
            let reference = scope_ref(payload)?;
            let key = trimmed_field(payload, "key")?;
            let subject = optional_trimmed(payload, "subjectId")?;
            let content = literal(payload, "content", &REACTIONS, true)?.unwrap_or_default();
            let reacted = optional_bool(payload, "reacted")?
                .ok_or_else(|| decode_error("Missing key\n  at [\"reacted\"]".into()))?;
            unit(
                react(
                    state,
                    &reference,
                    &key,
                    subject.as_deref(),
                    &content,
                    reacted,
                )
                .await,
            )
        }
        _ => return Err(die(format!("unknown issue method {tag}"))),
    })
}

pub async fn dispatch(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Option<Reply> {
    if tag == "issues.linkedThreads" {
        return linked::dispatch(state, session, tag, payload).await;
    }
    let scope = match tag {
        "issues.list" | "issues.detail" | "issues.comments" | "issues.templates"
        | "issues.candidates" => "orchestration:read",
        "issues.create" | "issues.comment" | "issues.update" | "issues.setState"
        | "issues.react" => "source-control:write",
        _ => return None,
    };
    if let Some(denied) = require(session, &[scope]) {
        return Some(denied);
    }
    Some(match handle(state, tag, payload).await {
        Ok(Ok(value)) => success(value),
        Ok(Err(error)) => fail(error),
        Err(reply) => reply,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binds_a_fork_and_its_upstream_like_node() {
        let identity = json!({
            "provider": "github",
            "canonicalKey": "github.com/upstream/repo",
            "displayName": "upstream/repo",
            "locator": {"remoteUrl": "https://github.com/upstream/repo.git"},
            "origin": {"remoteUrl": "https://github.com/me/repo.git", "canonicalKey": "github.com/me/repo"},
        });
        let bound = issue_bindings(Some(&identity));
        assert_eq!(
            bound.iter().map(|b| b.scope.as_str()).collect::<Vec<_>>(),
            ["upstream/repo", "me/repo"]
        );
        let url = url::Url::parse("https://github.com/Octo/Repo/issues/12#x").unwrap();
        let link = parse_github_issue_url(&url, false).expect("link");
        assert_eq!(
            (link.scope.as_str(), link.key.as_str()),
            ("octo/repo", "12")
        );
    }

    #[test]
    fn forge_issue_urls() {
        let parse = |value: &str, kind: Option<&str>| {
            parse_forge_issue_url(&url::Url::parse(value).unwrap(), kind)
                .map(|l| (l.tracker, l.host, l.scope, l.key, l.scope_alias))
        };
        let link = |tracker: &str, host: &str, scope: &str, key: &str| {
            Some((tracker.into(), host.into(), scope.into(), key.into(), None))
        };
        assert_eq!(
            parse("https://gitlab.com/G/Sub/P/-/issues/incident/07", None),
            link("gitlab", "gitlab.com", "g/sub/p", "7")
        );
        assert_eq!(parse("https://gitlab.com/groups/g/-/issues/7", None), None);
        assert_eq!(
            parse("https://codeberg.org/a/b/issues/3", None),
            link("forgejo", "codeberg.org", "a/b", "3")
        );
        assert_eq!(
            parse("https://git.example.com/a/b/issues/3", None),
            link("github", "git.example.com", "a/b", "3").filter(|_| false)
        );
        assert_eq!(
            parse("https://git.example.com/a/b/issues/3", Some("forgejo")),
            link("forgejo", "git.example.com", "a/b", "3")
        );
        assert_eq!(
            parse(
                "https://dev.azure.com/Org/My%20Proj/_workitems/edit/9",
                None
            ),
            link("azure-devops", "dev.azure.com", "org/my proj", "9")
        );
        assert_eq!(
            parse("https://org.visualstudio.com/Proj/_workitems/edit/9/", None),
            Some((
                "azure-devops".into(),
                "org.visualstudio.com".into(),
                "proj".into(),
                "9".into(),
                Some("defaultcollection/proj".into())
            ))
        );
        assert_eq!(
            parse("https://git.cafe/O/R%20x/issues/2", None),
            None,
            "a blank in a GitCafe path is refused"
        );
        assert_eq!(
            parse("https://git.cafe/O/R/issues/2", None),
            link("gitcafe", "git.cafe", "o/r", "2")
        );
        assert_eq!(
            parse("https://source.tanstack.com/@O/R/issues/5", None),
            link("tanstack-source", "source.tanstack.com", "o/r", "5")
        );
        assert_eq!(parse("https://github.com/a/b/issues/0", None), None);
    }
}
