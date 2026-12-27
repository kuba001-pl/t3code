//! `ThreadPullRequestServiceV2`: finds the pull request a thread's branch opened and records it
//! as the thread's `branchPullRequest`, at boot for recent settled threads, after each run and on
//! thread events, and in a sweep each minute while a client is in the foreground.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use futures_util::future::join_all;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use super::pr_reads::{self, Ref};
use crate::SharedState;
use crate::orchestration::engine::Published;

const BACKFILL_ATTEMPTS: u32 = 5;
const BACKFILL_THREADS: usize = 64;
const RECHECK_MIN_MS: f64 = 30.0 * 60.0 * 1_000.0;
const RECHECK_MAX_MS: f64 = 24.0 * 60.0 * 60.0 * 1_000.0;
const RECHECK_IDLE_DIVISOR: f64 = 12.0;
const RECHECKS_PER_SWEEP: usize = 4;

/// `makeNoPullRequestRechecks`: schedules a sweep's lookups of branches that had no pull request.
#[derive(Default)]
pub(crate) struct Rechecks {
    reads: HashMap<String, (i64, bool)>,
}

impl Rechecks {
    pub(crate) fn record(&mut self, key: &str, now: i64, found: bool) {
        self.reads.insert(key.to_owned(), (now, found));
    }

    pub(crate) fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.reads.retain(|key, _| keep(key));
    }

    pub(crate) fn select(&mut self, now: i64, branches: &[(String, i64)]) -> HashSet<String> {
        let mut selected = HashSet::new();
        let mut due: Vec<(&str, i64, f64)> = Vec::new();
        for (key, activity_at) in branches {
            let read = self.reads.get(key);
            if read.is_some_and(|(_, found)| *found) {
                selected.insert(key.clone());
                continue;
            }
            let delay = ((now - activity_at) as f64 / RECHECK_IDLE_DIVISOR)
                .clamp(RECHECK_MIN_MS, RECHECK_MAX_MS);
            if let Some((read_at, _)) = read
                && ((now - read_at) as f64) < delay
            {
                continue;
            }
            due.push((
                key,
                *activity_at,
                read.map_or(f64::NEG_INFINITY, |(at, _)| *at as f64),
            ));
        }
        due.sort_by(|left, right| {
            if left.2 == right.2 {
                right.1.cmp(&left.1)
            } else {
                left.2.total_cmp(&right.2)
            }
        });
        // Stamped before the lookup, so one that keeps failing cannot hold a place in every sweep.
        for (key, ..) in due.into_iter().take(RECHECKS_PER_SWEEP) {
            selected.insert(key.to_owned());
            self.reads.insert(key.to_owned(), (now, false));
        }
        selected
    }
}

#[derive(Default)]
struct Held {
    pending_backfill: HashMap<String, u32>,
    rechecks: Rechecks,
    /// At most one queued request per thread, so a turn end's events share one lookup.
    queued: HashMap<String, bool>,
}

fn held() -> &'static Mutex<Held> {
    static HELD: OnceLock<Mutex<Held>> = OnceLock::new();
    HELD.get_or_init(Default::default)
}

fn finish_backfill<'a>(ids: impl IntoIterator<Item = &'a str>) {
    let mut held = held().lock().expect("thread prs");
    for id in ids {
        held.pending_backfill.remove(id);
    }
}

fn fail_backfill<'a>(ids: impl IntoIterator<Item = &'a str>) {
    let mut held = held().lock().expect("thread prs");
    for id in ids {
        match held.pending_backfill.get(id).copied() {
            None => {}
            Some(remaining) if remaining <= 1 => {
                held.pending_backfill.remove(id);
            }
            Some(remaining) => {
                held.pending_backfill.insert(id.to_owned(), remaining - 1);
            }
        }
    }
}

struct Request {
    thread_id: Option<String>,
    backfill: bool,
    done: Option<oneshot::Sender<()>>,
}

fn id_of(thread: &Value) -> &str {
    thread["id"].as_str().unwrap_or_default()
}

fn settled(thread: &Value) -> bool {
    thread["settledOverride"] == "settled" || !thread["settledAt"].is_null()
}

fn has(value: &Value) -> bool {
    !value.is_null()
}

fn iso_ms(value: &Value) -> Option<i64> {
    value.as_str().and_then(crate::time::parse_iso)
}

/// `samePullRequest`.
fn same_pull_request(left: &Value, right: &Value) -> bool {
    if left.is_null() || right.is_null() {
        return left.is_null() && right.is_null();
    }
    left["projectId"] == right["projectId"]
        && left["repository"].as_str().map(str::to_lowercase)
            == right["repository"].as_str().map(str::to_lowercase)
        && left["number"] == right["number"]
        && left["url"] == right["url"]
}

/// `pullRequestPredatesThread`.
fn predates_thread(pull_request: &Value, created_at: &Value) -> bool {
    let terminal_at = match pull_request["state"].as_str() {
        Some("merged") => &pull_request["mergedAt"],
        Some("closed") => &pull_request["closedAt"],
        _ => return false,
    };
    match (iso_ms(terminal_at), iso_ms(created_at)) {
        (Some(terminal), Some(created)) => terminal < created,
        _ => false,
    }
}

/// `pullRequestMatchesProject`.
pub(crate) fn matches_project(pull_request: &Value, identity: Option<&Value>) -> bool {
    use crate::mcp::tools::pull_requests::canonical_repository_key;
    match (
        pull_request["repositoryKey"].as_str(),
        identity.and_then(|i| i["canonicalKey"].as_str()),
    ) {
        (Some(found), Some(project)) => {
            canonical_repository_key(found) == canonical_repository_key(project)
        }
        _ => false,
    }
}

async fn resolve_identity(workspace_root: &str, refresh: bool) -> Option<Value> {
    if refresh {
        super::identity::resolve_fresh(workspace_root).await
    } else {
        super::identity::resolve(workspace_root).await
    }
}

struct Snapshot {
    sequence: i64,
    threads: Vec<Value>,
}

/// `getPullRequestSnapshot`: the threads and the latest thread event sequence, read together.
async fn read_snapshot(
    state: &SharedState,
    thread_id: Option<&str>,
    unsettled_only: bool,
) -> Snapshot {
    let thread_id = thread_id.map(str::to_owned);
    let read = state
        .read(move |conn| {
            let mut sql = String::from(
                "SELECT payload_json FROM orchestration_v2_projection_threads WHERE deleted_at IS NULL",
            );
            sql.push_str(if thread_id.is_some() {
                " AND thread_id = ?1"
            } else {
                " AND archived_at IS NULL"
            });
            if unsettled_only {
                sql.push_str(
                    " AND json_extract(payload_json, '$.settledAt') IS NULL
                      AND json_extract(payload_json, '$.settledOverride') IS NOT 'settled'",
                );
            }
            sql.push_str(" ORDER BY updated_at ASC, thread_id ASC");
            let mut statement = conn.prepare(&sql)?;
            let rows = match &thread_id {
                Some(id) => statement
                    .query_map([id], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
                None => statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
            };
            let sequence: i64 = conn.query_row(
                "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events
                 WHERE application_event_version = 2 AND aggregate_kind = 'thread'",
                [],
                |row| row.get(0),
            )?;
            Ok((rows, sequence))
        })
        .await
        .unwrap_or_default();
    Snapshot {
        sequence: read.1,
        threads: read
            .0
            .into_iter()
            .filter_map(|text| serde_json::from_str::<Value>(&text).ok())
            .map(|mut thread| {
                thread["pullRequests"] = crate::orchestration::shell::thread_pull_requests(&thread);
                thread
            })
            .collect(),
    }
}

struct Project {
    workspace_root: String,
    tracked_folders: Vec<String>,
}

async fn projects(state: &SharedState) -> HashMap<String, Project> {
    super::pull_requests::project_rows(state, None)
        .await
        .into_iter()
        .map(|row| {
            (
                row.project_id,
                Project {
                    workspace_root: row.workspace_root,
                    tracked_folders: row.tracked_folders,
                },
            )
        })
        .collect()
}

struct Plan {
    thread: Value,
    branch_pull_request: Value,
    replacement: Option<Value>,
}

fn summary_ref(linked: &Value) -> Ref {
    Ref {
        project_id: linked["projectId"].as_str().unwrap_or_default().to_owned(),
        host: None,
        repository: linked["repository"].as_str().unwrap_or_default().to_owned(),
        number: linked["number"].as_u64().unwrap_or_default(),
        expected_account_id: None,
    }
}

async fn plan_thread(
    state: &SharedState,
    thread: &Value,
    detected: Option<&Value>,
    detected_reference: &Value,
    drops_historical: bool,
) -> Result<Option<Plan>, Value> {
    let is_historical = detected.is_some_and(|d| {
        predates_thread(d, &thread["createdAt"])
            && !same_pull_request(&thread["branchPullRequest"], detected_reference)
    });
    let mut branch_pull_request = if drops_historical && is_historical {
        Value::Null
    } else {
        detected_reference.clone()
    };
    if branch_pull_request.is_null()
        && has(&thread["branch"])
        && thread["worktreePath"].is_null()
        && has(&thread["branchPullRequest"])
    {
        let previous = pr_reads::summary_with(
            state,
            &summary_ref(&thread["branchPullRequest"]),
            pr_reads::SummaryOptions {
                recover_transient_failure: false,
                ..Default::default()
            },
        )
        .await?;
        if previous["headBranch"] == thread["branch"]
            && matches!(previous["state"].as_str(), Some("merged" | "closed"))
        {
            branch_pull_request = thread["branchPullRequest"].clone();
        }
    }
    let mut replacement = None;
    if thread["pullRequests"].as_array().is_none_or(Vec::is_empty)
        && has(&thread["linkedPullRequest"])
        && detected.is_some_and(|d| d["state"] == "open")
        && has(detected_reference)
        && !same_pull_request(&thread["linkedPullRequest"], detected_reference)
    {
        let linked = pr_reads::summary_with(
            state,
            &summary_ref(&thread["linkedPullRequest"]),
            pr_reads::SummaryOptions {
                recover_transient_failure: false,
                ..Default::default()
            },
        )
        .await?;
        if matches!(linked["state"].as_str(), Some("merged" | "closed")) {
            replacement = Some(detected_reference.clone());
        }
    }
    let current = if thread["branchPullRequest"].is_null() {
        Value::Null
    } else {
        thread["branchPullRequest"].clone()
    };
    if same_pull_request(&current, &branch_pull_request) && replacement.is_none() {
        finish_backfill([id_of(thread)]);
        return Ok(None);
    }
    Ok(Some(Plan {
        thread: thread.clone(),
        branch_pull_request,
        replacement,
    }))
}

#[allow(clippy::too_many_arguments)]
async fn sync_group(
    state: &SharedState,
    key: &str,
    group: &[Value],
    project_id: &str,
    project: Option<&Project>,
    cwd: Option<&str>,
    scheduled: bool,
    selected: bool,
    refresh: bool,
    now: i64,
    snapshot_sequence: i64,
) -> Result<(), String> {
    let first = &group[0];
    let Some(project) = project else {
        finish_backfill(group.iter().map(id_of));
        return Ok(());
    };
    if scheduled && !selected {
        return Ok(());
    }
    let identity = resolve_identity(&project.workspace_root, refresh).await;
    let repository = identity
        .as_ref()
        .and_then(crate::mcp::tools::pr_forge::repository_selector);
    let branch = first["branch"].as_str();
    if branch.is_some() && repository.is_none() {
        finish_backfill(group.iter().map(id_of));
        return Ok(());
    }
    let cwd = cwd.unwrap_or(&project.workspace_root).to_owned();
    let settings = super::settings(state);
    let detected = match branch {
        None => None,
        Some(branch) => {
            crate::vcs::status_pr::branch_pull_request(&settings, &cwd, branch, refresh).await?
        }
    };
    if branch.is_some() {
        held()
            .lock()
            .expect("thread prs")
            .rechecks
            .reads
            .insert(key.to_owned(), (now, detected.is_some()));
    }
    if let Some(found) = &detected
        && !matches_project(found, identity.as_ref())
    {
        finish_backfill(group.iter().map(id_of));
        return Ok(());
    }
    let detected_reference = match (&detected, &repository) {
        (Some(found), Some(repository)) => json!({
            "projectId": project_id,
            "repository": repository,
            "number": found["number"],
            "url": found["url"],
        }),
        _ => Value::Null,
    };
    let any_historical = detected.as_ref().is_some_and(|d| {
        group.iter().any(|thread| {
            predates_thread(d, &thread["createdAt"])
                && !same_pull_request(&thread["branchPullRequest"], &detected_reference)
        })
    });
    let drops_historical = match (&detected, branch) {
        (Some(found), Some(branch)) if any_historical => {
            crate::vcs::driver::read_config_value(&cwd, &format!("branch.{branch}.t3-pull-request"))
                .await
                .as_deref()
                != found["url"].as_str()
        }
        _ => false,
    };
    let mut updates = Vec::new();
    for thread in group {
        match plan_thread(
            state,
            thread,
            detected.as_ref(),
            &detected_reference,
            drops_historical,
        )
        .await
        {
            Ok(Some(plan)) => updates.push(plan),
            Ok(None) => {}
            Err(_) => fail_backfill([id_of(thread)]),
        }
    }
    if updates.is_empty() {
        return Ok(());
    }
    if let (Some(found), Some(branch)) = (&detected, branch) {
        let current = crate::vcs::status_pr::branch_pull_request(&settings, &cwd, branch, false)
            .await
            .ok()
            .flatten();
        let current_identity = resolve_identity(&project.workspace_root, true).await;
        let unchanged = current.as_ref().is_some_and(|current| {
            current["number"] == found["number"]
                && current["url"] == found["url"]
                && current["state"] == found["state"]
                && current["repositoryKey"] == found["repositoryKey"]
                && matches_project(current, current_identity.as_ref())
        });
        if !unchanged {
            fail_backfill(updates.iter().map(|u| id_of(&u.thread)));
            return Ok(());
        }
    }
    for update in updates {
        let thread_id = id_of(&update.thread).to_owned();
        // Discovery yields to network I/O; a deleted project or moved checkout is not written.
        let current = projects(state).await;
        if current
            .get(project_id)
            .is_none_or(|p| p.workspace_root != project.workspace_root)
        {
            fail_backfill([thread_id.as_str()]);
            continue;
        }
        let mut command = json!({
            "type": "thread.pull-request.sync",
            "commandId": format!("server:thread-pull-request:{thread_id}:{}", uuid::Uuid::new_v4()),
            "threadId": thread_id,
            "projectId": project_id,
            "snapshotSequence": snapshot_sequence,
            "expected": {
                "workspaceRoot": project.workspace_root,
                "branch": update.thread["branch"],
                "worktreePath": update.thread["worktreePath"],
                "linkedPullRequest": update.thread["linkedPullRequest"],
                "branchPullRequest": update.thread["branchPullRequest"],
            },
            "branchPullRequest": update.branch_pull_request,
        });
        if let Some(replacement) = update.replacement {
            command["linkedPullRequest"] = replacement;
        }
        match state.orchestrator.dispatch_server_json(command).await {
            Ok(_) => finish_backfill([thread_id.as_str()]),
            Err(_) => fail_backfill([thread_id.as_str()]),
        }
    }
    Ok(())
}

/// `linkRepositoryPullRequests`: an open pull request on a tracked repository the thread changed
/// is linked like one the thread opened. Only a thread's own events ask.
async fn link_repository_pull_requests(
    state: &SharedState,
    thread: &Value,
    project: &Project,
    refresh: bool,
) {
    if project.tracked_folders.is_empty() || !thread["archivedAt"].is_null() {
        return;
    }
    let thread_id = id_of(thread).to_owned();
    let scopes: Vec<String> = state
        .read(move |conn| {
            let mut statement = conn.prepare(
                "SELECT payload_json FROM orchestration_v2_projection_checkpoint_scopes
                 WHERE thread_id = ?1 ORDER BY ordinal_within_parent ASC, scope_id ASC",
            )?;
            let rows = statement
                .query_map([&thread_id], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
        .unwrap_or_default();
    let mut cwds: Vec<String> = Vec::new();
    for scope in scopes
        .iter()
        .filter_map(|text| serde_json::from_str::<Value>(text).ok())
    {
        let Some(repository_path) = scope["repositoryPath"].as_str() else {
            continue;
        };
        if !project.tracked_folders.iter().any(|f| f == repository_path) {
            continue;
        }
        if let Some(cwd) = scope["cwd"].as_str()
            && !cwds.iter().any(|c| c == cwd)
        {
            cwds.push(cwd.to_owned());
        }
    }
    let settings = super::settings(state);
    let links = crate::orchestration::shell::thread_pull_requests(thread);
    for chunk in cwds.chunks(4) {
        join_all(chunk.iter().map(|cwd| {
            let settings = &settings;
            let links = &links;
            async move {
                let Ok(local) = crate::vcs::status::local_status(cwd, false).await else {
                    return;
                };
                let Some(ref_name) = local["refName"].as_str().filter(|_| {
                    local["isRepo"] == true && local["isDefaultRef"] != true
                }) else {
                    return;
                };
                // A worktree thread's repositories are on its branch. A scope recorded before
                // the thread moved still names the shared checkout, whose branch is someone else's.
                if !thread["worktreePath"].is_null() && thread["branch"].as_str() != Some(ref_name) {
                    return;
                }
                let detected = match crate::vcs::status_pr::branch_pull_request(
                    settings, cwd, ref_name, refresh,
                )
                .await
                {
                    Ok(Some(found)) if found["state"] == "open" => found,
                    Ok(_) | Err(_) => return,
                };
                let url = detected["url"].as_str().unwrap_or_default();
                let Some(key) = crate::mcp::tools::pull_requests::parse_change_request_url(url)
                else {
                    return;
                };
                let wanted = super::pr_sync::link_key(
                    &json!({"host": key.host, "repository": key.repository, "number": key.number}),
                );
                // A link the user removed from a stack stays as a tombstone and is not added back.
                if links
                    .as_array()
                    .is_some_and(|links| links.iter().any(|link| super::pr_sync::link_key(link) == wanted))
                {
                    return;
                }
                let thread_id = id_of(thread);
                let command = json!({
                    "type": "thread.pull-request.link",
                    "commandId": format!("server:thread-repository-pull-request:{thread_id}:{}", uuid::Uuid::new_v4()),
                    "threadId": thread_id,
                    "host": key.host,
                    "repository": key.repository,
                    "number": detected["number"],
                    "url": url,
                    "source": "created",
                });
                let _ = state.orchestrator.dispatch_server_json(command).await;
            }
        }))
        .await;
    }
}

/// `synchronize`.
async fn synchronize(state: &SharedState, thread_id: Option<&str>, refresh: bool, backfill: bool) {
    let unsettled_only = thread_id.is_none()
        && !(backfill
            || !held()
                .lock()
                .expect("thread prs")
                .pending_backfill
                .is_empty());
    let snapshot = read_snapshot(state, thread_id, unsettled_only).await;
    let projects = projects(state).await;
    // Subagent children refresh after their own runs; sweeping them costs a lookup each per minute.
    let snapshot_threads: Vec<Value> = snapshot
        .threads
        .into_iter()
        .filter(|thread| {
            thread_id.is_some() || thread["lineage"]["relationshipToParent"] != "subagent"
        })
        .collect();
    let now = crate::time::now_ms();
    if backfill {
        let mut candidates: Vec<&Value> = snapshot_threads
            .iter()
            .filter(|thread| {
                thread["archivedAt"].is_null()
                    && has(&thread["branch"])
                    && settled(thread)
                    && thread["branchPullRequest"].is_null()
            })
            .collect();
        candidates
            .sort_by_key(|thread| std::cmp::Reverse(iso_ms(&thread["updatedAt"]).unwrap_or(0)));
        let mut held = held().lock().expect("thread prs");
        for thread in candidates.into_iter().take(BACKFILL_THREADS) {
            held.pending_backfill
                .insert(id_of(thread).to_owned(), BACKFILL_ATTEMPTS);
        }
    }
    let visible: HashSet<&str> = snapshot_threads
        .iter()
        .filter(|thread| has(&thread["branch"]))
        .map(id_of)
        .collect();
    let pending: HashSet<String> = {
        let mut held = held().lock().expect("thread prs");
        let checked: Vec<String> = match thread_id {
            Some(id) => vec![id.to_owned()],
            None => held.pending_backfill.keys().cloned().collect(),
        };
        for id in checked {
            if !visible.contains(id.as_str()) {
                held.pending_backfill.remove(&id);
            }
        }
        held.pending_backfill.keys().cloned().collect()
    };
    let threads: Vec<&Value> = snapshot_threads
        .iter()
        .filter(|thread| {
            thread["archivedAt"].is_null()
                && (!settled(thread) || thread_id.is_some() || pending.contains(id_of(thread)))
                && (has(&thread["branch"]) || has(&thread["branchPullRequest"]))
        })
        .collect();
    // Threads whose worktree is gone fall back to the project root, so they share its lookup.
    let mut groups: Vec<(String, Vec<Value>, Option<String>)> = Vec::new();
    for thread in &threads {
        let project = thread["projectId"].as_str().and_then(|id| projects.get(id));
        let cwd = match thread["worktreePath"].as_str() {
            Some(worktree)
                if std::path::Path::new(worktree)
                    .join(".git")
                    .try_exists()
                    .unwrap_or(true) =>
            {
                Some(worktree.to_owned())
            }
            _ => project.map(|p| p.workspace_root.clone()),
        };
        let key = serde_json::to_string(&json!([thread["projectId"], cwd, thread["branch"]]))
            .unwrap_or_default();
        match groups.iter_mut().find(|(k, ..)| *k == key) {
            Some((_, members, _)) => members.push((*thread).clone()),
            None => groups.push((key, vec![(*thread).clone()], cwd)),
        }
    }
    // A thread's own events and a backfill read at once; only scheduled sweeps wait.
    let scheduled: HashSet<String> = if thread_id.is_some() {
        HashSet::new()
    } else {
        groups
            .iter()
            .filter(|(_, group, _)| {
                has(&group[0]["branch"])
                    && group.iter().all(|thread| {
                        thread["branchPullRequest"].is_null() && !pending.contains(id_of(thread))
                    })
            })
            .map(|(key, ..)| key.clone())
            .collect()
    };
    let branches: Vec<(String, i64)> = groups
        .iter()
        .filter(|(key, ..)| scheduled.contains(key))
        .map(|(key, group, _)| {
            let activity = group
                .iter()
                .map(|thread| iso_ms(&thread["updatedAt"]).unwrap_or(0))
                .max()
                .unwrap_or(0);
            (key.clone(), activity)
        })
        .collect();
    let selected = held()
        .lock()
        .expect("thread prs")
        .rechecks
        .select(now, &branches);
    join_all(groups.iter().map(|(key, group, cwd)| {
        let project_id = group[0]["projectId"].as_str().unwrap_or_default();
        let selected = &selected;
        let scheduled = &scheduled;
        let projects = &projects;
        async move {
            if sync_group(
                state,
                key,
                group,
                project_id,
                projects.get(project_id),
                cwd.as_deref(),
                scheduled.contains(key),
                selected.contains(key),
                refresh,
                now,
                snapshot.sequence,
            )
            .await
            .is_err()
            {
                fail_backfill(group.iter().map(id_of));
            }
        }
    }))
    .await;
    if let Some(id) = thread_id
        && let Some(requested) = snapshot_threads.iter().find(|t| id_of(t) == id)
        && let Some(project) = requested["projectId"]
            .as_str()
            .and_then(|p| projects.get(p))
    {
        link_repository_pull_requests(state, requested, project, refresh).await;
    }
    if thread_id.is_none() {
        let keys: HashSet<&str> = groups.iter().map(|(key, ..)| key.as_str()).collect();
        held()
            .lock()
            .expect("thread prs")
            .rechecks
            .reads
            .retain(|key, _| keys.contains(key.as_str()));
    }
}

fn enqueue_thread(queue: &mpsc::UnboundedSender<Request>, thread_id: &str, refresh: bool) {
    let mut held = held().lock().expect("thread prs");
    if let Some(queued) = held.queued.get_mut(thread_id) {
        *queued |= refresh;
        return;
    }
    held.queued.insert(thread_id.to_owned(), refresh);
    let _ = queue.send(Request {
        thread_id: Some(thread_id.to_owned()),
        backfill: false,
        done: None,
    });
}

async fn run_sweep(queue: &mpsc::UnboundedSender<Request>, backfill: bool) {
    let (done, finished) = oneshot::channel();
    if queue
        .send(Request {
            thread_id: None,
            backfill,
            done: Some(done),
        })
        .is_ok()
    {
        let _ = finished.await;
    }
}

pub fn start(state: &SharedState) {
    static STARTED: OnceLock<()> = OnceLock::new();
    if STARTED.set(()).is_err() {
        return;
    }
    let (queue, mut requests) = mpsc::unbounded_channel::<Request>();
    let worker_state = state.clone();
    tokio::spawn(async move {
        while let Some(request) = requests.recv().await {
            let refresh = match &request.thread_id {
                Some(id) => held()
                    .lock()
                    .expect("thread prs")
                    .queued
                    .remove(id)
                    .unwrap_or(false),
                None => false,
            };
            synchronize(
                &worker_state,
                request.thread_id.as_deref(),
                refresh,
                request.backfill,
            )
            .await;
            if let Some(done) = request.done {
                let _ = done.send(());
            }
        }
    });
    let mut published = state.orchestrator.engine.subscribe();
    let events_queue = queue.clone();
    let events_state = state.clone();
    tokio::spawn(async move {
        loop {
            let commit = match published.recv().await {
                Ok(commit) => commit,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            };
            let Published::Thread { thread_id, events } = &*commit else {
                continue;
            };
            for stored in events {
                let event = &stored.event;
                match event.kind {
                    "thread.created" | "thread.unarchived" | "thread.metadata-updated" => {
                        enqueue_thread(&events_queue, thread_id, false);
                    }
                    "thread.unsettled" | "checkpoint.captured" => {
                        enqueue_thread(&events_queue, thread_id, true);
                    }
                    "run.updated"
                        if matches!(
                            event.payload["status"].as_str(),
                            Some("completed" | "failed" | "cancelled" | "interrupted")
                        ) =>
                    {
                        enqueue_thread(&events_queue, thread_id, true);
                        // Its checkpoint updates the run once more.
                        if !event.payload["startedAt"].is_null()
                            && event.payload["checkpointId"].is_null()
                        {
                            super::pull_requests::refresh_project_state(false);
                        }
                        let (state, id) = (events_state.clone(), thread_id.clone());
                        tokio::spawn(async move {
                            super::enrichment::refresh_missing(&state, &id).await;
                        });
                    }
                    _ => {}
                }
            }
        }
    });
    let sweep_state = state.clone();
    tokio::spawn(async move {
        run_sweep(&queue, true).await;
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            // The sweep only catches pull requests opened outside a turn, which nobody sees
            // without a client. Thread events still refresh headless work.
            if !crate::host::background::get()
                .should_run_opportunistic_work(&sweep_state.host.settings.get())
            {
                continue;
            }
            run_sweep(&queue, false).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rechecks_pick_the_longest_unread_idle_branches() {
        let mut rechecks = Rechecks::default();
        let now = 10 * 24 * 60 * 60 * 1000;
        let branches: Vec<(String, i64)> = (0..6).map(|i| (format!("b{i}"), now - i)).collect();
        let first = rechecks.select(now, &branches);
        assert_eq!(first.len(), RECHECKS_PER_SWEEP);
        assert!(first.contains("b0") && first.contains("b3"));
        let second = rechecks.select(now + 1, &branches);
        assert_eq!(second, HashSet::from(["b4".to_owned(), "b5".to_owned()]));
        rechecks.reads.insert("b0".into(), (now, true));
        assert!(rechecks.select(now + 2, &branches).contains("b0"));
    }
}
