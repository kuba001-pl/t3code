//! Threads linked to a pull request or issue (`listLinkedPullRequestThreads`,
//! `listLinkedIssueThreads`) and the refresh revision readers follow
//! (`subscribeLinkedThreadRefreshes`, fed by `makeLinkedThreadsChangeDetector`).
//!
//! Keys are normalized as lower-cased host and repository (`normalizeThreadPullRequestKey`
//! without host aliases, which only Azure DevOps' legacy hosts and GitLab instances need).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{Notify, watch};

use crate::SharedState;
use crate::orchestration::engine::Published;
use crate::rpc::Reply;

/// A thread pull request key (`ThreadPullRequestKey`), normalized.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    pub host: String,
    pub repository: String,
    pub number: u64,
}

impl Key {
    pub fn new(host: &str, repository: &str, number: u64) -> Self {
        Self {
            host: host.trim().to_lowercase(),
            repository: repository.trim().to_lowercase(),
            number,
        }
    }
}

/// The project's repository identity (`OrchestrationProjectShell.repositoryIdentity`), resolved
/// from its checkout; `None` when the project is unknown.
pub async fn project_identity(state: &SharedState, project_id: &str) -> Option<Option<Value>> {
    let row = super::pull_requests::project_rows(state, Some(&[project_id.to_owned()]))
        .await
        .into_iter()
        .next()?;
    Some(super::identity::resolve(&row.workspace_root).await)
}

/// `pullRequestSyncKey` over a project's identity: its host is the canonical key's first part.
pub fn sync_key(
    host: Option<&str>,
    repository: &str,
    number: u64,
    identity: Option<&Value>,
) -> Option<Key> {
    let identity_host = identity
        .and_then(|i| i["canonicalKey"].as_str())
        .and_then(|k| k.split('/').next())
        .filter(|h| !h.is_empty());
    let host = host.or(identity_host)?;
    Some(Key::new(host, repository, number))
}

/// `resolvePullRequestSyncKey`: a reference naming its host and full path needs no project.
pub async fn resolve_sync_key(
    state: &SharedState,
    project_id: &str,
    host: Option<&str>,
    repository: &str,
    number: u64,
) -> Option<Key> {
    if let Some(host) = host
        && repository.contains('/')
    {
        return sync_key(Some(host), repository, number, None);
    }
    let identity = project_identity(state, project_id).await?;
    sync_key(host, repository, number, identity.as_ref())
}

/// `listLinkedPullRequestThreads`.
pub async fn linked_pull_request_threads(state: &SharedState, key: Key) -> Result<Value, Value> {
    let number = key.number as i64;
    let rows = state
        .read(move |conn| {
            let mut statement = conn.prepare(
                "SELECT t.thread_id, t.project_id, t.title, t.archived_at,
                   (json_extract(t.payload_json, '$.settledAt') IS NOT NULL
                     OR json_extract(t.payload_json, '$.settledOverride') IS 'settled') AS settled,
                   json_extract(link.value, '$.host'),
                   json_extract(link.value, '$.repository'),
                   json_extract(link.value, '$.number'),
                   t.updated_at AS updated_at
                 FROM orchestration_v2_projection_threads AS t
                 JOIN json_each(t.payload_json, '$.pullRequests') AS link
                 WHERE t.deleted_at IS NULL
                   AND (CASE WHEN json_valid(t.payload_json)
                        THEN json_type(t.payload_json, '$.pullRequests[0]')
                        END) IS NOT NULL
                   AND CASE
                     WHEN json_extract(link.value, '$.number') = ?1
                       AND json_extract(link.value, '$.source') != 'stack-dismissed'
                     THEN json_extract(t.payload_json, '$.lineage.sideChat') IS NOT 1
                     ELSE 0
                   END
                 ORDER BY updated_at DESC, t.thread_id ASC",
            )?;
            let rows = statement
                .query_map([number], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, i64>(7)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
        .map_err(|_| {
            json!({
                "_tag": "PullRequestOperationError",
                "operation": "linkedThreads",
                "detail": "Could not load linked threads.",
            })
        })?;
    let threads: Vec<Value> = rows
        .into_iter()
        .filter(|row| {
            Key::new(
                row.5.as_deref().unwrap_or_default(),
                row.6.as_deref().unwrap_or_default(),
                row.7 as u64,
            ) == key
        })
        .map(|(id, project_id, title, archived_at, settled, ..)| {
            json!({
                "id": id,
                "projectId": project_id,
                "title": title,
                "archivedAt": archived_at,
                "settled": settled == 1,
            })
        })
        .collect();
    Ok(json!({ "threads": threads }))
}

struct Refreshes {
    revision: watch::Sender<u64>,
    reorder: Notify,
}

fn refreshes() -> &'static Refreshes {
    static CELL: OnceLock<Refreshes> = OnceLock::new();
    CELL.get_or_init(|| Refreshes {
        revision: watch::channel(0).0,
        reorder: Notify::new(),
    })
}

/// `notifyLinkedThreadsChanged`.
pub fn notify_changed() {
    refreshes().revision.send_modify(|r| *r += 1);
}

/// `subscribeLinkedThreadRefreshes`: the revision now (once past zero) and every change.
pub fn subscribe() -> Reply {
    let mut revisions = refreshes().revision.subscribe();
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    tokio::spawn(async move {
        loop {
            let revision = *revisions.borrow_and_update();
            if revision > 0 && tx.send(vec![json!(revision)]).await.is_err() {
                return;
            }
            if revisions.changed().await.is_err() {
                return;
            }
        }
    });
    Reply::Feed(rx)
}

fn sorted_keys(payload: &Value) -> Option<Vec<String>> {
    if !payload["deletedAt"].is_null() || payload["lineage"]["sideChat"] == json!(true) {
        return Some(Vec::new());
    }
    let mut keys: Vec<String> = payload["pullRequests"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|link| link["source"] != "stack-dismissed")
        .map(|link| {
            let key = Key::new(
                link["host"].as_str().unwrap_or_default(),
                link["repository"].as_str().unwrap_or_default(),
                link["number"].as_u64().unwrap_or_default(),
            );
            format!("{}/{}#{}", key.host, key.repository, key.number)
        })
        .collect();
    for issue in payload["issues"].as_array().into_iter().flatten() {
        keys.push(format!(
            "issue:{}",
            serde_json::to_string(&[&issue["provider"], &issue["key"], &issue["url"]])
                .unwrap_or_default()
        ));
    }
    keys.sort();
    Some(keys)
}

fn linked_view(payload: &Value) -> Option<String> {
    let keys = sorted_keys(payload)?;
    if keys.is_empty() {
        return None;
    }
    let settled = !payload["settledAt"].is_null() || payload["settledOverride"] == "settled";
    Some(
        json!([
            keys,
            payload["title"],
            payload["projectId"],
            !payload["archivedAt"].is_null(),
            settled
        ])
        .to_string(),
    )
}

fn millis(iso: &str) -> i64 {
    crate::time::parse_iso(iso).unwrap_or_default()
}

/// `makeLinkedThreadsChangeDetector`: `Some(true)` changed, `Some(false)` reordered.
#[derive(Default)]
struct Detector {
    views: HashMap<String, Option<String>>,
    active_at: HashMap<String, i64>,
}

impl Detector {
    fn active(&mut self, thread_id: &str, at: i64) -> bool {
        match self.active_at.get(thread_id) {
            Some(previous) if at > *previous => {
                self.active_at.insert(thread_id.to_owned(), at);
                true
            }
            _ => false,
        }
    }

    fn observe(
        &mut self,
        kind: &str,
        thread_id: &str,
        occurred_at: &str,
        payload: &Value,
    ) -> Option<bool> {
        if !kind.starts_with("thread.") {
            if !self.views.contains_key(thread_id) {
                return Some(false);
            }
            return self.active(thread_id, millis(occurred_at)).then_some(false);
        }
        payload.get("lineage")?;
        let view = linked_view(payload);
        let known = self.views.contains_key(thread_id) || kind == "thread.created";
        let previous = self.views.get(thread_id).cloned().flatten();
        if kind == "thread.deleted" {
            self.views.remove(thread_id);
        } else {
            self.views.insert(thread_id.to_owned(), view.clone());
        }
        if view.is_none() {
            self.active_at.remove(thread_id);
        }
        let updated_at = millis(payload["updatedAt"].as_str().unwrap_or_default());
        if !known || view != previous {
            if view.is_some() {
                self.active_at.insert(thread_id.to_owned(), updated_at);
            }
            return Some(true);
        }
        self.active(thread_id, updated_at).then_some(false)
    }
}

/// Follows committed events for linked-thread changes; reorders refresh readers at most every
/// ten seconds (`ThreadPullRequestServiceV2.start`).
pub fn start(state: &SharedState) {
    static STARTED: OnceLock<()> = OnceLock::new();
    if STARTED.set(()).is_err() {
        return;
    }
    let mut published = state.orchestrator.engine.subscribe();
    let detector = Arc::new(Mutex::new(Detector::default()));
    tokio::spawn(async move {
        loop {
            refreshes().reorder.notified().await;
            notify_changed();
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    });
    tokio::spawn(async move {
        loop {
            let commit = match published.recv().await {
                Ok(commit) => commit,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            };
            let Published::Thread { events, .. } = &*commit else {
                continue;
            };
            for stored in events {
                let event = &stored.event;
                let outcome = detector.lock().expect("detector").observe(
                    event.kind,
                    &event.thread_id,
                    &event.occurred_at,
                    &event.payload,
                );
                match outcome {
                    Some(true) => notify_changed(),
                    Some(false) => refreshes().reorder.notify_one(),
                    None => {}
                }
            }
        }
    });
}
