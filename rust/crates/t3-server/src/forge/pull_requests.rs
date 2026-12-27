//! The `pullRequests.*` methods that need no listing reads (`PullRequestService`): the refresh
//! streams readers resubscribe on, invalidation, reported states, linked threads and the routing
//! identity of a host's signed-in account.

use std::sync::{Mutex, OnceLock};

use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::SharedState;
use crate::auth::Session;
use crate::forge::github::{self, repository};
use crate::rpc::Reply;
use crate::workspace::wire::{fail, require, success};

const READ: &str = "orchestration:read";

struct RefreshHub {
    sequence: u64,
    latest: Option<Value>,
    stream_id: String,
    events: broadcast::Sender<Value>,
}

fn hub() -> &'static Mutex<RefreshHub> {
    static HUB: OnceLock<Mutex<RefreshHub>> = OnceLock::new();
    HUB.get_or_init(|| {
        Mutex::new(RefreshHub {
            sequence: 0,
            latest: None,
            stream_id: uuid::Uuid::new_v4().to_string(),
            events: broadcast::channel(64).0,
        })
    })
}

/// `emitRefresh`.
pub fn emit_refresh(scope: Option<Value>, reason: Option<&str>) {
    crate::orchestration::settle_lookup::pause_quiet_reads();
    let mut hub = hub().lock().expect("refresh hub");
    hub.sequence += 1;
    let mut event = json!({"revision": hub.sequence, "streamId": hub.stream_id});
    if let Some(scope) = scope {
        event["scope"] = scope;
    }
    if let Some(reason) = reason {
        event["reason"] = json!(reason);
    }
    hub.latest = Some(event.clone());
    let _ = hub.events.send(event);
}

/// `subscribeRefreshEvents` (scoped) or `subscribeRefreshes` (revisions only): the latest event,
/// then each newer one; a gap collapses to a bare revision so readers refetch everything.
fn subscribe_refreshes(scoped: bool) -> Reply {
    let (mut events, initial, stream_id) = {
        let hub = hub().lock().expect("refresh hub");
        (
            hub.events.subscribe(),
            hub.latest.clone(),
            hub.stream_id.clone(),
        )
    };
    let shape = move |event: Value| {
        if scoped {
            event
        } else {
            event["revision"].clone()
        }
    };
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    tokio::spawn(async move {
        let mut last = initial
            .as_ref()
            .and_then(|e| e["revision"].as_u64())
            .unwrap_or(0);
        if let Some(initial) = initial
            && tx.send(vec![shape(initial)]).await.is_err()
        {
            return;
        }
        loop {
            let event = match events.recv().await {
                Ok(event) => event,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return,
            };
            let revision = event["revision"].as_u64().unwrap_or(0);
            if revision <= last {
                continue;
            }
            let missed = revision > last + 1;
            last = revision;
            let event = if missed {
                json!({"revision": revision, "streamId": stream_id})
            } else {
                event
            };
            if tx.send(vec![shape(event)]).await.is_err() {
                return;
            }
        }
    });
    Reply::Feed(rx)
}

/// A project row the pull request reads place (`OrchestrationProjectShell` essentials).
#[derive(Debug, Clone)]
pub struct ProjectRow {
    pub project_id: String,
    pub title: String,
    pub workspace_root: String,
    pub tracked_folders: Vec<String>,
}

/// Live projects in `ProjectStore.list` order, optionally only some ids.
pub async fn project_rows(state: &SharedState, ids: Option<&[String]>) -> Vec<ProjectRow> {
    let rows = state
        .read(|conn| {
            let mut statement = conn.prepare(
                "SELECT project_id, title, workspace_root, tracked_folders_json FROM projection_projects
                 WHERE deleted_at IS NULL ORDER BY created_at ASC, project_id ASC",
            )?;
            let rows = statement
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get(1)?, row.get(2)?, row.get::<_, String>(3)?))
                })?
                .collect::<rusqlite::Result<Vec<(String, String, String, String)>>>()?;
            Ok(rows)
        })
        .await
        .unwrap_or_default();
    rows.into_iter()
        .filter(|(id, ..)| ids.is_none_or(|ids| ids.contains(id)))
        .map(|(project_id, title, workspace_root, tracked)| ProjectRow {
            project_id,
            title,
            workspace_root,
            tracked_folders: serde_json::from_str::<Value>(&tracked)
                .ok()
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default()
                .iter()
                .filter_map(|f| f["path"].as_str().map(str::to_owned))
                .collect(),
        })
        .collect()
}

/// A repository a project's checkout puts on a pull request host (`SupportedProject`).
#[derive(Debug, Clone)]
pub struct ListProject {
    pub cursor_key: String,
    pub project_id: String,
    pub title: String,
    pub workspace_root: String,
    pub kind: String,
    pub host: String,
    pub repository: String,
}

/// `readWorkspaceProjects`: what the pull request reads can serve.
pub struct WorkspaceProjects {
    pub supported: Vec<ListProject>,
    /// Hosts no provider here serves: `(host, kind, project count)`.
    pub unimplemented: Vec<(String, String, u64)>,
}

/// `changeRequestHost` with a provider's own spelling (GitHub names its API host for SSH aliases).
fn host_of(identity: &Value, kind: &str) -> Option<String> {
    let remote_url = identity["locator"]["remoteUrl"].as_str().unwrap_or("");
    if kind == "github"
        && let Some(host) = repository::api_host_for_remote(remote_url)
    {
        return Some(host);
    }
    identity["canonicalKey"]
        .as_str()
        .and_then(|k| k.split('/').next())
        .map(|h| h.trim().to_lowercase())
        .filter(|h| !h.is_empty())
}

/// `repositorySelector`: the display path, else `owner/name`.
fn selector_of(identity: &Value) -> Option<String> {
    if let Some(display) = identity["displayName"].as_str() {
        return Some(display.to_owned());
    }
    match (identity["owner"].as_str(), identity["name"].as_str()) {
        (Some(owner), Some(name)) => Some(format!("{owner}/{name}")),
        _ => None,
    }
}

pub async fn workspace_projects(
    state: &SharedState,
    project_id: Option<&str>,
    project_ids: Option<&[String]>,
    host_filter: Option<&str>,
) -> WorkspaceProjects {
    let only: Option<Vec<String>> = match project_id {
        Some(id) => Some(vec![id.to_owned()]),
        None => project_ids.map(<[String]>::to_vec),
    };
    let rows = project_rows(state, only.as_deref()).await;
    let mut expanded: Vec<(ProjectRow, String, Value)> = Vec::new();
    for row in rows {
        if let Some(identity) = super::identity::resolve(&row.workspace_root).await {
            expanded.push((row.clone(), row.workspace_root.clone(), identity));
        }
        for folder in &row.tracked_folders {
            if let Some(identity) = super::identity::resolve(folder).await {
                expanded.push((row.clone(), folder.clone(), identity));
            }
        }
    }
    let host_filter = host_filter.map(str::to_lowercase);
    let mut supported = Vec::new();
    let mut unimplemented: Vec<(String, String, u64)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (row, root, identity) in expanded {
        let Some(kind) = identity["provider"].as_str().map(str::to_owned) else {
            continue;
        };
        let Some(repository) = selector_of(&identity) else {
            continue;
        };
        let Some(host) = host_of(&identity, &kind) else {
            continue;
        };
        if host_filter.as_ref().is_some_and(|h| *h != host) {
            continue;
        }
        let key = format!("{host} {}", repository.to_lowercase());
        if !seen.insert(key.clone()) {
            continue;
        }
        if !matches!(kind.as_str(), "github" | "gitlab") {
            match unimplemented.iter_mut().find(|(h, ..)| *h == host) {
                Some(entry) => entry.2 += 1,
                None => unimplemented.push((host, kind, 1)),
            }
            continue;
        }
        supported.push(ListProject {
            cursor_key: key,
            project_id: row.project_id,
            title: row.title,
            workspace_root: root,
            kind,
            host,
            repository,
        });
    }
    WorkspaceProjects {
        supported,
        unimplemented,
    }
}

/// The project's own repository on its host (`requireProject` without a named repository).
pub async fn supported_project(state: &SharedState, project_id: &str) -> Option<ListProject> {
    workspace_projects(state, Some(project_id), None, None)
        .await
        .supported
        .into_iter()
        .next()
}

async fn supported_projects_on(state: &SharedState, host: &str) -> Vec<ListProject> {
    workspace_projects(state, None, None, Some(host))
        .await
        .supported
}

fn refresh_reference(reference: &Value) -> Value {
    let mut out = json!({
        "projectId": reference["projectId"],
        "repository": reference["repository"],
        "number": reference["number"],
    });
    if let Some(host) = reference.get("host").filter(|h| h.is_string()) {
        out["host"] = host.clone();
    }
    out
}

fn forget_reads() {
    super::pr_reads::forget_previews();
    super::pr_reads::forget_stats();
    super::pr_reads::forget_stacks(None);
    super::pr_detail::forget(None);
    super::pr_activity::forget(None);
}

/// `refreshProjectState`: after a turn, a push or an action that can move several pull requests at
/// once. It is unscoped, as T3's is while its workspace index is not fresh; this server keeps no
/// index. A push can open or move one, while a plain turn leaves the lists to their age.
pub fn refresh_project_state(pushed: bool) {
    if pushed {
        super::pr_list::bump_listings();
    }
    super::pr_reads::invalidate_all();
    forget_reads();
    super::pr_checks::forget_diffs(None);
    emit_refresh(None, Some(if pushed { "turn-pushed" } else { "turn" }));
}

/// `invalidate` with `notifyReaders`.
async fn invalidate(state: &SharedState, payload: &Value) {
    let reference = payload.get("reference").filter(|r| r.is_object());
    if payload["filesViewedOnly"] == json!(true) {
        return;
    }
    let Some(reference) = reference else {
        super::pr_list::bump_listings();
        super::pr_list::forget_viewers();
        forget_reads();
        emit_refresh(None, Some("invalidate"));
        return;
    };
    invalidate_reference(state, reference, "invalidate").await;
}

/// `PullRequestService.invalidate({ reference })` for one reference.
pub(crate) async fn invalidate_ref(state: &SharedState, reference: &super::pr_reads::Ref) {
    let mut payload = json!({
        "projectId": reference.project_id,
        "repository": reference.repository,
        "number": reference.number,
    });
    if let Some(host) = &reference.host {
        payload["host"] = json!(host);
    }
    invalidate_reference(state, &payload, "invalidate").await;
}

/// `invalidateRefAndEmit(ref, "mutation", { bumpListings: true })` after a write that may have
/// reached the host.
pub async fn refresh_after_mutation(state: &SharedState, reference: &Value) {
    super::pr_list::bump_listings();
    invalidate_reference(state, reference, "mutation").await;
}

async fn invalidate_reference(state: &SharedState, reference: &Value, reason: &str) {
    let project_id = reference["projectId"].as_str().unwrap_or_default();
    match supported_project(state, project_id).await {
        Some(project) => {
            let repository = reference["repository"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_owned();
            let canonical = json!({
                "projectId": project_id,
                "host": project.host,
                "repository": repository,
                "number": reference["number"],
            });
            let mut repositories: Vec<(String, String)> = Vec::new();
            let mut add = |host: &str, repo: &str| {
                let host = host.trim().to_lowercase();
                let repo = repo.trim().to_owned();
                if host.is_empty() || repo.is_empty() {
                    return;
                }
                let key = (host.clone(), repo.to_lowercase());
                if !repositories
                    .iter()
                    .any(|(h, r)| (h.clone(), r.to_lowercase()) == key)
                {
                    repositories.push((host, repo));
                }
            };
            add(&project.host, &project.repository);
            if let Some(host) = reference["host"].as_str() {
                add(host, &repository);
            }
            add(&project.host, &repository);
            if let Some(number) = reference["number"].as_u64() {
                let key =
                    super::pr_reads::ref_key(project_id, Some(&project.host), &repository, number);
                // Bumps the reference's epoch, so held and cached summaries are read again.
                super::pr_reads::invalidate(&key);
                super::pr_activity::forget(Some(&key));
                super::pr_checks::forget_diffs(Some(&key));
            }
            emit_refresh(
                Some(json!({
                    "projectId": project_id,
                    "reference": refresh_reference(&canonical),
                    "repositories": repositories
                        .into_iter()
                        .map(|(host, repository)| json!({"host": host, "repository": repository}))
                        .collect::<Vec<_>>(),
                })),
                Some(reason),
            );
        }
        None => emit_refresh(
            Some(json!({"projectId": project_id, "reference": refresh_reference(reference)})),
            Some(reason),
        ),
    }
}

/// `routingIdentity` for GitHub: the signed-in account behind a project on the host.
async fn routing_identity(state: &SharedState, host: &str) -> Result<Value, Value> {
    let host = host.to_lowercase();
    let unsupported =
        || json!({"_tag": "PullRequestUnavailableError", "reason": "provider-unsupported"});
    if supported_projects_on(state, &host).await.is_empty() {
        return Err(unsupported());
    }
    let settings = crate::forge::settings(state);
    let verified = super::pr_reads::verified_credential(&settings, &host, None)
        .await
        .map_err(|error| {
            super::pr_reads::github_failure("routeIdentity", "routeIdentity", &error)
        })?;
    Ok(json!({
        "accountId": verified.account_id,
        "viewer": verified.credential.account,
        "host": host,
        "provider": "github",
    }))
}

fn list_input(payload: &Value) -> Result<super::pr_list::ListInput, Reply> {
    let state = crate::workspace::wire::str_field(payload, "state")?;
    if !matches!(state, "all" | "open" | "closed" | "merged") {
        return Err(crate::workspace::wire::die(
            "Expected \"all\" | \"open\" | \"closed\" | \"merged\"\n  at [\"state\"]",
        ));
    }
    let strings = |key: &str| -> Option<Vec<String>> {
        payload[key].as_array().map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
    };
    let opt = |key: &str| payload[key].as_str().map(|s| s.trim().to_owned());
    Ok(super::pr_list::ListInput {
        state: state.to_owned(),
        involvement: opt("involvement"),
        filters: payload.get("filters").filter(|f| f.is_object()).cloned(),
        project_id: opt("projectId"),
        project_ids: strings("projectIds"),
        host: opt("host"),
        limit: payload["limit"].as_u64(),
        query: opt("query"),
        cursors: payload["cursors"].as_object().cloned(),
    })
}

pub async fn dispatch(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Option<Reply> {
    let handled = matches!(
        tag,
        "pullRequests.subscribeRefreshes"
            | "pullRequests.invalidate"
            | "pullRequests.reportState"
            | "pullRequests.routingIdentity"
            | "pullRequests.list"
            | "pullRequests.routing"
            | "pullRequests.preview"
            | "pullRequests.summary"
            | "pullRequests.listStats"
            | "pullRequests.stack"
    );
    if !handled {
        return None;
    }
    if let Some(denied) = require(session, &[READ]) {
        return Some(denied);
    }
    Some(match tag {
        "pullRequests.subscribeRefreshes" => subscribe_refreshes(payload["scoped"] == json!(true)),
        "pullRequests.invalidate" => {
            invalidate(state, payload).await;
            success(Value::Null)
        }
        "pullRequests.reportState" => success(Value::Null),
        "pullRequests.routing"
        | "pullRequests.preview"
        | "pullRequests.summary"
        | "pullRequests.stack" => {
            let reference = match super::pr_reads::Ref::from_payload(payload) {
                Ok(reference) => reference,
                Err(reply) => return Some(reply),
            };
            let account = if tag == "pullRequests.routing" {
                Ok(None)
            } else {
                super::pr_reads::verify_account(state, &reference).await
            };
            let read = async {
                match tag {
                    "pullRequests.routing" => super::pr_reads::routing(state, &reference).await,
                    "pullRequests.preview" => super::pr_reads::preview(state, &reference).await,
                    "pullRequests.stack" => super::pr_reads::stack(state, &reference).await,
                    _ => {
                        super::pr_reads::summary_with(
                            state,
                            &reference,
                            super::pr_reads::SummaryOptions {
                                allow_stale: payload["allowStale"] != false,
                                ..Default::default()
                            },
                        )
                        .await
                    }
                }
            };
            let result = match account {
                Ok(account) => github::pinned(account, read).await,
                Err(error) => Err(error),
            };
            match result {
                Ok(value) => success(value),
                Err(error) => fail(error),
            }
        }
        "pullRequests.listStats" => {
            let mut refs = Vec::new();
            for item in payload["refs"].as_array().into_iter().flatten() {
                match super::pr_reads::Ref::from_payload(item) {
                    Ok(reference) => refs.push(reference),
                    Err(reply) => return Some(reply),
                }
            }
            success(super::pr_reads::list_stats(state, &refs).await)
        }
        "pullRequests.list" => match list_input(payload) {
            Ok(input) => match super::pr_list::list(state, input).await {
                Ok(value) => success(value),
                Err(error) => fail(error),
            },
            Err(reply) => reply,
        },
        _ => {
            let host = match crate::forge::non_blank_string(payload, "host") {
                Ok(host) => host.trim(),
                Err(reply) => return Some(reply),
            };
            match routing_identity(state, host).await {
                Ok(value) => success(value),
                Err(error) => fail(error),
            }
        }
    })
}
