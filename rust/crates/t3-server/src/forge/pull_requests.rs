//! The `pullRequests.*` methods that need no listing reads (`PullRequestService`): the refresh
//! streams readers resubscribe on, invalidation, reported states, linked threads and the routing
//! identity of a host's signed-in account.

use std::sync::{Mutex, OnceLock};

use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::SharedState;
use crate::auth::Session;
use crate::forge::github::{self, repository};
use crate::forge::kinds;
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

/// A project whose checkout a pull request host serves (`SupportedProject`, GitHub only).
pub struct SupportedProject {
    pub project_id: String,
    pub workspace_root: String,
    pub host: String,
    pub repository: String,
}

/// Every live project, by id order.
async fn projects(state: &SharedState) -> Vec<(String, String)> {
    state
        .read(|conn| {
            let mut statement = conn.prepare(
                "SELECT project_id, workspace_root FROM projection_projects
                 WHERE deleted_at IS NULL ORDER BY created_at, project_id",
            )?;
            let rows = statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<(String, String)>>>()?;
            Ok(rows)
        })
        .await
        .unwrap_or_default()
}

/// The GitHub repository a checkout's remotes name, as `RepositoryIdentityResolver` places it.
async fn identity(workspace_root: &str) -> Option<(String, String)> {
    let context = kinds::detect_provider_context(workspace_root).await?;
    if context.provider.kind != "github" {
        return None;
    }
    let host = reqwest::Url::parse(&context.provider.base_url)
        .ok()?
        .host_str()?
        .to_owned();
    let locator = repository::resolve_for_checkout(workspace_root, Some(&host))
        .await
        .ok()?;
    let canonical = locator.repository();
    // `repositoryPathOf`: the remote's own spelling when it names the same repository.
    let display = display_path(&context.remote_url)
        .filter(|path| path.eq_ignore_ascii_case(&canonical))
        .unwrap_or(canonical);
    Some((locator.host.clone(), display))
}

/// `repositoryPathFromRemoteUrl`: the path a remote URL spells, without `.git`.
fn display_path(remote_url: &str) -> Option<String> {
    let trimmed = remote_url.trim();
    let path = match trimmed.split_once("://") {
        Some((_, rest)) => rest.split_once('/')?.1,
        None => trimmed.split_once(':')?.1,
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    (!path.is_empty()).then(|| path.to_owned())
}

pub async fn supported_project(state: &SharedState, project_id: &str) -> Option<SupportedProject> {
    let (project_id, workspace_root) = projects(state)
        .await
        .into_iter()
        .find(|(id, _)| id == project_id)?;
    let (host, repository) = identity(&workspace_root).await?;
    Some(SupportedProject {
        project_id,
        workspace_root,
        host,
        repository,
    })
}

async fn supported_projects_on(state: &SharedState, host: &str) -> Vec<SupportedProject> {
    let mut found = Vec::new();
    for (project_id, workspace_root) in projects(state).await {
        if let Some((project_host, repository)) = identity(&workspace_root).await
            && project_host.eq_ignore_ascii_case(host)
        {
            found.push(SupportedProject {
                project_id,
                workspace_root,
                host: project_host,
                repository,
            });
        }
    }
    found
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

/// `invalidate` with `notifyReaders`.
async fn invalidate(state: &SharedState, payload: &Value) {
    let reference = payload.get("reference").filter(|r| r.is_object());
    if payload["filesViewedOnly"] == json!(true) {
        return;
    }
    let Some(reference) = reference else {
        emit_refresh(None, Some("invalidate"));
        return;
    };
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
            emit_refresh(
                Some(json!({
                    "projectId": project_id,
                    "reference": refresh_reference(&canonical),
                    "repositories": repositories
                        .into_iter()
                        .map(|(host, repository)| json!({"host": host, "repository": repository}))
                        .collect::<Vec<_>>(),
                })),
                Some("invalidate"),
            );
        }
        None => emit_refresh(
            Some(json!({"projectId": project_id, "reference": refresh_reference(reference)})),
            Some("invalidate"),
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
    let user = github::rest_get(&settings, &host, "getRoutingIdentity", "user", true)
        .await
        .map_err(|error| {
            json!({
                "_tag": "PullRequestOperationError",
                "operation": "routeIdentity",
                "detail": error.message(),
            })
        })?;
    let (Some(id), Some(login)) = (user["id"].as_u64(), user["login"].as_str()) else {
        return Err(unsupported());
    };
    Ok(json!({
        "accountId": id.to_string(),
        "viewer": login,
        "host": host,
        "provider": "github",
    }))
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
            | "pullRequests.subscribeLinkedThreadRefreshes"
            | "pullRequests.invalidate"
            | "pullRequests.reportState"
            | "pullRequests.linkedThreads"
            | "pullRequests.routingIdentity"
            | "subscribeProjectClones"
    );
    if !handled {
        return None;
    }
    if let Some(denied) = require(session, &[READ]) {
        return Some(denied);
    }
    Some(match tag {
        "pullRequests.subscribeRefreshes" => subscribe_refreshes(payload["scoped"] == json!(true)),
        // Linked-thread changes come from PR link sync, which this server does not run yet.
        "pullRequests.subscribeLinkedThreadRefreshes" => Reply::Stream(Vec::new()),
        // No clone jobs run on this server yet (`projectClone.*`).
        "subscribeProjectClones" => Reply::Stream(vec![json!([])]),
        "pullRequests.invalidate" => {
            invalidate(state, payload).await;
            success(Value::Null)
        }
        "pullRequests.reportState" => success(Value::Null),
        "pullRequests.linkedThreads" => success(json!({"threads": []})),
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
