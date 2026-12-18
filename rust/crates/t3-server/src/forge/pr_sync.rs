//! `PullRequestSyncReactor`: keeps each linked pull request's snapshot and stack current. A link
//! without a snapshot is read at once; the sweep rereads open ones each minute (quiet ones every
//! five), closed and merged ones slowly, and links the host could not find on the slow cadence.
//! A shell command a run ended links the change requests a host's create command printed,
//! reopens watched checks after a push, and rereads the thread's links after a merge command.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::Notify;

use super::pr_reads::{Ref, ref_key};
use crate::SharedState;
use crate::orchestration::engine::Published;

const SLOW_SYNC_INTERVAL_MS: i64 = 15 * 60 * 1_000;
const QUIET_AFTER_MS: i64 = 30 * 60 * 1_000;
const QUIET_SYNC_INTERVAL_MS: i64 = 5 * 60 * 1_000;
const CLOSED_FINAL_AFTER_MS: i64 = 24 * 60 * 60 * 1_000;
const FAILED_READ_BACKOFF_MS: i64 = 60 * 1_000;

#[derive(Default)]
struct Held {
    last_synced_at: HashMap<String, i64>,
    requested: HashSet<String>,
    pending_requests: HashSet<String>,
    retry_stacks: HashSet<String>,
    failed_reads: HashMap<String, (i64, i64)>,
    missing: HashSet<String>,
    /// Per project and host, until a rate limit's reset.
    paused_until: HashMap<String, i64>,
}

/// What one sweep shares between its groups.
#[derive(Default)]
struct SweepShared {
    /// Stacks the host answered this sweep, by group.
    stacks_read: HashMap<String, Value>,
    /// Stack layers linked this sweep, by thread and layer.
    linked: HashSet<String>,
}

fn held() -> &'static Mutex<Held> {
    static HELD: OnceLock<Mutex<Held>> = OnceLock::new();
    HELD.get_or_init(Default::default)
}

fn wake() -> &'static Notify {
    static WAKE: OnceLock<Notify> = OnceLock::new();
    WAKE.get_or_init(Notify::new)
}

struct Entry {
    thread: Value,
    link: Value,
}

pub(super) fn link_key(link: &Value) -> String {
    format!(
        "{}/{}#{}",
        link["host"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_lowercase(),
        link["repository"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_lowercase(),
        link["number"].as_u64().unwrap_or_default()
    )
}

pub(super) fn visible(thread: &Value) -> Vec<Value> {
    thread["pullRequests"]
        .as_array()
        .map(|links| {
            links
                .iter()
                .filter(|link| link["source"] != "stack-dismissed")
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

fn unsettled(thread: &Value) -> bool {
    thread["settledOverride"] != "settled" && thread["settledAt"].is_null()
}

fn iso_ms(value: &Value) -> Option<i64> {
    value.as_str().and_then(crate::time::parse_iso)
}

/// `requestSync`: the pull request is read on the next requested sweep.
pub fn request_sync(key: String) {
    held().lock().expect("pr sync").pending_requests.insert(key);
    wake().notify_one();
}

/// `PullRequestSyncReactor.start`.
pub fn start(state: &SharedState) {
    static STARTED: OnceLock<()> = OnceLock::new();
    if STARTED.set(()).is_err() {
        return;
    }
    let mut published = state.orchestrator.engine.subscribe();
    // Reactions run one at a time, so each thread's keep event order.
    let (reactions, mut reacting) = tokio::sync::mpsc::unbounded_channel::<Reaction>();
    let reaction_state = state.clone();
    tokio::spawn(async move {
        while let Some(reaction) = reacting.recv().await {
            react(&reaction_state, reaction).await;
        }
    });
    tokio::spawn(async move {
        // Threads that ran a close command this run, with the commands already read for.
        let mut close_commands: HashMap<String, HashSet<String>> = HashMap::new();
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
                    // An agent can merge or close its pull request with its host's CLI, which
                    // sends no merge notification: reread the thread's unmerged links once the
                    // command ends, and again when the run ends (`merge --auto` returns first).
                    "turn-item.updated" => {
                        let item = &event.payload;
                        if item["type"] != "command_execution" {
                            continue;
                        }
                        let active = matches!(
                            item["status"].as_str(),
                            Some("pending" | "running" | "waiting")
                        );
                        let mut refresh = false;
                        if super::shell_commands::is_close_command(
                            item["input"].as_str().unwrap_or_default(),
                        ) {
                            let ended = close_commands.entry(thread_id.clone()).or_default();
                            if !active
                                && ended.insert(item["id"].as_str().unwrap_or_default().to_owned())
                            {
                                refresh = true;
                            }
                        }
                        if !active {
                            let _ = reactions.send(Reaction {
                                thread_id: thread_id.clone(),
                                item: Some(item.clone()),
                                refresh,
                            });
                        }
                        continue;
                    }
                    // Settled threads are not swept, so their links are read once to settle.
                    "thread.settled" => {
                        let _ = reactions.send(Reaction {
                            thread_id: thread_id.clone(),
                            item: None,
                            refresh: true,
                        });
                        continue;
                    }
                    "run.updated" => {
                        if matches!(
                            event.payload["status"].as_str(),
                            Some(
                                "completed"
                                    | "failed"
                                    | "cancelled"
                                    | "interrupted"
                                    | "rolled_back"
                            )
                        ) && close_commands.remove(thread_id.as_str()).is_some()
                        {
                            let _ = reactions.send(Reaction {
                                thread_id: thread_id.clone(),
                                item: None,
                                refresh: true,
                            });
                        }
                        continue;
                    }
                    _ => {}
                }
                let links = match event.kind {
                    "thread.pull-request-link-updated" => vec![event.payload.clone()],
                    "thread.pull-request-synced" => visible(&event.payload),
                    _ => continue,
                };
                let project_id = event.payload["projectId"].as_str().unwrap_or_default();
                for link in links.iter().filter(|link| link["snapshot"].is_null()) {
                    let key = link_key(link);
                    // A pull request the host could not find waits for the slow cadence.
                    let skip = event.kind == "thread.pull-request-synced"
                        && held()
                            .lock()
                            .expect("pr sync")
                            .missing
                            .contains(&format!("{project_id}\0{key}"));
                    if !skip {
                        request_sync(key);
                    }
                }
            }
        }
    });
    let state = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        loop {
            tokio::select! {
                _ = tick.tick() => sweep(&state, false).await,
                () = wake().notified() => sweep(&state, true).await,
            }
        }
    });
}

struct Reaction {
    thread_id: String,
    item: Option<Value>,
    refresh: bool,
}

async fn react(state: &SharedState, reaction: Reaction) {
    if let Some(item) = &reaction.item {
        link_created_change_requests(state, &reaction.thread_id, item).await;
        reopen_watched_checks(state, &reaction.thread_id, item).await;
    }
    if reaction.refresh {
        refresh_unmerged_links(state, &reaction.thread_id).await;
    }
}

async fn thread_with_pull_requests(state: &SharedState, thread_id: &str) -> Option<Value> {
    threads_with_pull_requests(state)
        .await
        .into_iter()
        .find(|thread| thread["id"] == thread_id)
}

/// `refreshUnmergedLinks`: the thread's open and closed links are read on the next sweep.
async fn refresh_unmerged_links(state: &SharedState, thread_id: &str) {
    let Some(thread) = thread_with_pull_requests(state, thread_id).await else {
        return;
    };
    for link in visible(&thread) {
        if matches!(link["snapshot"]["state"].as_str(), Some("open" | "closed")) {
            request_sync(link_key(&link));
        }
    }
}

/// `linkCreatedChangeRequests`: a change request a shell command opened is linked as
/// `link_pull_request` would link it.
async fn link_created_change_requests(state: &SharedState, thread_id: &str, item: &Value) {
    let created = super::shell_commands::created_by(
        item["input"].as_str().unwrap_or_default(),
        item["output"].as_str().unwrap_or_default(),
    );
    for created in created {
        let command = json!({
            "type": "thread.pull-request.link",
            // Stable per command, so a repeated settlement cannot relink one the user unlinked.
            "commandId": format!(
                "server:pr-created-link:{thread_id}:{}:{}",
                item["id"].as_str().unwrap_or_default(),
                created.key()
            ),
            "threadId": thread_id,
            "host": created.host,
            "repository": created.repository,
            "number": created.number,
            "url": created.url,
            "source": "created",
        });
        let _ = state.orchestrator.dispatch_server_json(command).await;
    }
}

/// `reopenWatchedChecks`: a push can start new checks, so the thread's watches forget whether
/// checks were running until they read the pull request again.
async fn reopen_watched_checks(state: &SharedState, thread_id: &str, item: &Value) {
    if !super::shell_commands::is_push_command(item["input"].as_str().unwrap_or_default()) {
        return;
    }
    let answered = thread_with_pull_requests(state, thread_id)
        .await
        .is_some_and(|thread| {
            thread["pullRequests"].as_array().is_some_and(|links| {
                links
                    .iter()
                    .any(|link| link["watch"].get("checksPending").is_some())
            })
        });
    if !answered {
        return;
    }
    let command = json!({
        "type": "thread.pull-request-watch.checks-reopen",
        // Stable per command, so a repeated settlement clears an answer read since only once.
        "commandId": format!(
            "server:pr-push-checks:{thread_id}:{}",
            item["id"].as_str().unwrap_or_default()
        ),
        "threadId": thread_id,
    });
    let _ = state.orchestrator.dispatch_server_json(command).await;
}

/// Pauses belong to a project's host.
fn pause_key_of(entry: &Entry) -> String {
    format!(
        "{}\0{}",
        entry.thread["projectId"].as_str().unwrap_or_default(),
        entry.link["host"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_lowercase()
    )
}

pub(super) async fn threads_with_pull_requests(state: &SharedState) -> Vec<Value> {
    state
        .read(|conn| {
            let mut statement = conn.prepare(
                "SELECT payload_json FROM orchestration_v2_projection_threads
                 WHERE deleted_at IS NULL AND archived_at IS NULL
                   AND (CASE WHEN json_valid(payload_json)
                        THEN json_type(payload_json, '$.pullRequests[0]') END) IS NOT NULL
                 ORDER BY updated_at ASC, thread_id ASC",
            )?;
            let rows = statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
        .unwrap_or_default()
        .into_iter()
        .filter_map(|text| serde_json::from_str(&text).ok())
        .collect()
}

fn is_due(held: &Held, key: &str, entries: &[Entry], now: i64) -> bool {
    if held.failed_reads.get(key).is_some_and(|(at, _)| *at > now) {
        return false;
    }
    if held.requested.contains(key) {
        return true;
    }
    let active: Vec<&Entry> = entries.iter().filter(|e| unsettled(&e.thread)).collect();
    if active.is_empty() {
        return false;
    }
    let since = held
        .last_synced_at
        .get(key)
        .map_or(i64::MAX, |last| now - last);
    if held.missing.contains(key) {
        return since >= SLOW_SYNC_INTERVAL_MS;
    }
    if held.retry_stacks.contains(key) || active.iter().any(|e| e.link["snapshot"].is_null()) {
        return true;
    }
    let is_final = |e: &&Entry| {
        let snapshot = &e.link["snapshot"];
        match snapshot["state"].as_str() {
            Some("merged") => !snapshot["mergedAt"].is_null(),
            Some("closed") => {
                iso_ms(&snapshot["closedAt"]).is_some_and(|at| now - at >= CLOSED_FINAL_AFTER_MS)
            }
            _ => false,
        }
    };
    if active.iter().all(is_final) {
        return false;
    }
    let open: Vec<&&Entry> = active
        .iter()
        .filter(|e| e.link["snapshot"]["state"] == "open")
        .collect();
    if !open.is_empty() {
        let quiet = open.iter().all(|e| {
            iso_ms(&e.link["snapshot"]["updatedAt"]).is_some_and(|at| now - at >= QUIET_AFTER_MS)
        });
        return !quiet || since >= QUIET_SYNC_INTERVAL_MS;
    }
    since >= SLOW_SYNC_INTERVAL_MS
}

async fn sweep(state: &SharedState, requested_only: bool) {
    let threads = threads_with_pull_requests(state).await;
    let now = crate::time::now_ms();
    let mut groups: Vec<(String, Vec<Entry>)> = Vec::new();
    for thread in &threads {
        for link in visible(thread) {
            let key = format!(
                "{}\0{}",
                thread["projectId"].as_str().unwrap_or_default(),
                link_key(&link)
            );
            let entry = Entry {
                thread: thread.clone(),
                link,
            };
            match groups.iter_mut().find(|(k, _)| *k == key) {
                Some((_, entries)) => entries.push(entry),
                None => groups.push((key, vec![entry])),
            }
        }
    }
    let due: Vec<usize> = {
        let mut held = held().lock().expect("pr sync");
        let pending = std::mem::take(&mut held.pending_requests);
        for (key, entries) in &groups {
            if pending.contains(&link_key(&entries[0].link)) {
                held.requested.insert(key.clone());
                if let Some(failed) = held.failed_reads.get_mut(key) {
                    failed.0 = now;
                }
            }
        }
        let known: HashSet<&String> = groups.iter().map(|(k, _)| k).collect();
        held.last_synced_at.retain(|k, _| known.contains(k));
        held.retry_stacks.retain(|k| known.contains(k));
        held.failed_reads.retain(|k, _| known.contains(k));
        held.missing.retain(|k| known.contains(k));
        held.requested.retain(|k| known.contains(k));
        held.paused_until.retain(|_, until| *until > now);
        groups
            .iter()
            .enumerate()
            .filter(|(_, (key, entries))| {
                (!requested_only || held.requested.contains(key))
                    && !held
                        .paused_until
                        .get(&pause_key_of(&entries[0]))
                        .is_some_and(|until| *until > now)
                    && is_due(&held, key, entries, now)
            })
            .map(|(i, _)| i)
            .collect()
    };
    let shared = Mutex::new(SweepShared::default());
    let reads = due.iter().map(|i| {
        let (key, entries) = &groups[*i];
        let groups = &groups;
        let shared = &shared;
        async move {
            let pause_key = pause_key_of(&entries[0]);
            {
                // A pause a group set during this sweep applies to the rest at once.
                let held = held().lock().expect("pr sync");
                if held
                    .paused_until
                    .get(&pause_key)
                    .is_some_and(|until| *until > crate::time::now_ms())
                    || !is_due(&held, key, entries, now)
                {
                    return;
                }
            }
            if sync_group(state, key, entries, now, groups, shared)
                .await
                .is_err()
            {
                let host = entries[0].link["host"].as_str().unwrap_or_default();
                let mut held = held().lock().expect("pr sync");
                if let Some(until) =
                    super::github::paused_until(host).filter(|until| *until > crate::time::now_ms())
                {
                    let current = held.paused_until.get(&pause_key).copied().unwrap_or(0);
                    held.paused_until.insert(pause_key, until.max(current));
                    return;
                }
                let backoff = held
                    .failed_reads
                    .get(key)
                    .map_or(FAILED_READ_BACKOFF_MS, |(_, b)| {
                        (b * 2).min(SLOW_SYNC_INTERVAL_MS)
                    });
                held.failed_reads
                    .insert(key.clone(), (now + backoff, backoff));
            }
        }
    });
    futures_util::future::join_all(reads).await;
}

/// `nativeStackKeyOf`: stack ids are unique only within a repository.
fn native_stack_key(link: &Value, stack: &Value) -> String {
    let key = link_key(link);
    let repo = key.rsplit_once('#').map_or(key.as_str(), |(repo, _)| repo);
    format!("{repo}#stack:{}", stack["id"])
}

/// `sameLayerNumbers`.
fn same_layer_numbers(left: &Value, right: &Value) -> bool {
    let numbers = |s: &Value| -> Vec<Value> {
        s["layers"]
            .as_array()
            .map(|layers| layers.iter().map(|l| l["number"].clone()).collect())
            .unwrap_or_default()
    };
    numbers(left) == numbers(right)
}

/// `snapshotFieldsOf`.
fn snapshot_fields(summary: &Value) -> Map<String, Value> {
    let mut fields = Map::new();
    for key in ["state", "title", "headBranch", "baseBranch"] {
        fields.insert(key.into(), summary[key].clone());
    }
    fields.insert(
        "isDraft".into(),
        json!(summary["isDraft"].as_bool().unwrap_or(false)),
    );
    fields.insert("updatedAt".into(), summary["updatedAt"].clone());
    fields.insert("closedAt".into(), summary["closedAt"].clone());
    fields.insert("mergedAt".into(), summary["mergedAt"].clone());
    for key in [
        "author",
        "additions",
        "deletions",
        "changedFiles",
        "reviewDecision",
        "checksState",
        "mergeability",
        "rebaseRequired",
    ] {
        if let Some(value) = summary.get(key) {
            fields.insert(key.into(), value.clone());
        }
    }
    fields
}

/// `withKnownMergeability`: GitHub briefly answers unknown after a base push.
fn with_known_mergeability(
    previous: &Value,
    mut fields: Map<String, Value>,
    provider: &Value,
) -> Map<String, Value> {
    if provider != "github"
        || fields["state"] != "open"
        || fields.get("mergeability") != Some(&json!("unknown"))
        || previous["updatedAt"] != fields["updatedAt"]
    {
        return fields;
    }
    let known = if previous["state"] == "open" {
        previous.get("mergeability").filter(|m| !m.is_null())
    } else {
        None
    };
    if let Some(known) = known.filter(|k| *k != "unknown") {
        fields.insert("mergeability".into(), known.clone());
    }
    fields
}

fn avatar_identity(avatar: &Value) -> Value {
    let Some(text) = avatar.as_str() else {
        return Value::Null;
    };
    match url::Url::parse(text) {
        Ok(mut url)
            if url
                .host_str()
                .is_some_and(|h| h == "ghe.com" || h.ends_with(".ghe.com")) =>
        {
            let kept: Vec<(String, String)> = url
                .query_pairs()
                .filter(|(k, _)| k != "token")
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            if kept.is_empty() {
                url.set_query(None);
            } else {
                url.query_pairs_mut().clear().extend_pairs(kept);
            }
            json!(url.to_string())
        }
        _ => json!(text),
    }
}

/// `snapshotFieldsEqual`.
fn fields_equal(left: &Value, right: &Map<String, Value>) -> bool {
    let r = |key: &str| right.get(key).cloned().unwrap_or(Value::Null);
    let l = |key: &str| left.get(key).cloned().unwrap_or(Value::Null);
    [
        "state",
        "title",
        "headBranch",
        "baseBranch",
        "isDraft",
        "updatedAt",
    ]
    .iter()
    .all(|k| left.get(*k) == right.get(*k))
        && ["closedAt", "mergedAt", "reviewDecision", "checksState"]
            .iter()
            .all(|k| l(k) == r(k))
        && l("author")["login"] == r("author")["login"]
        && avatar_identity(&l("author")["avatarUrl"]) == avatar_identity(&r("author")["avatarUrl"])
        && [
            "additions",
            "deletions",
            "changedFiles",
            "mergeability",
            "rebaseRequired",
        ]
        .iter()
        .all(|k| left.get(*k) == right.get(*k))
}

/// `stacksEqual`.
fn stacks_equal(left: &Value, right: &Value) -> bool {
    if left.is_null() || right.is_null() {
        return left.is_null() && right.is_null();
    }
    let layers = |s: &Value| s["layers"].as_array().cloned().unwrap_or_default();
    let (a, b) = (layers(left), layers(right));
    ["kind", "id", "number", "url", "base"]
        .iter()
        .all(|k| left.get(*k) == right.get(*k))
        && a.len() == b.len()
        && a.iter().zip(&b).all(|(x, y)| {
            x["number"] == y["number"]
                && x["headBranch"] == y["headBranch"]
                && x["state"] == y["state"]
        })
}

/// `hostUrlFor`: the host's address, when it differs from the link's and names the same number.
fn host_url_for(link: &Value, summary: &Value) -> Option<String> {
    let url = summary["url"].as_str()?;
    if Some(url) == link["url"].as_str() {
        return None;
    }
    let number = link["number"].as_u64()?;
    let named = crate::mcp::tools::pull_requests::parse_change_request_url(url)?;
    (named.number == number).then(|| url.to_owned())
}

/// `siblingChangeRequestUrl`: another layer's address in the same shape.
fn sibling_url(url: &str, number: u64, layer: u64) -> Option<String> {
    let parsed = crate::mcp::tools::pull_requests::parse_change_request_url(url)?;
    if parsed.number != number || layer < 1 {
        return None;
    }
    let mut parsed_url = url::Url::parse(url).ok()?;
    let path = parsed_url.path().to_owned();
    let suffix = format!("/{number}");
    let at = path.rfind(&suffix)?;
    let next = format!("{}/{layer}{}", &path[..at], &path[at + suffix.len()..]);
    parsed_url.set_path(&next);
    parsed_url.set_query(None);
    parsed_url.set_fragment(None);
    Some(parsed_url.to_string())
}

async fn sync_group(
    state: &SharedState,
    key: &str,
    entries: &[Entry],
    now: i64,
    groups: &[(String, Vec<Entry>)],
    shared: &Mutex<SweepShared>,
) -> Result<(), Value> {
    let first = &entries[0];
    let reference = Ref {
        project_id: first.thread["projectId"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        host: Some(
            first.link["host"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_lowercase(),
        ),
        repository: first.link["repository"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        number: first.link["number"].as_u64().unwrap_or_default(),
        expected_account_id: None,
    };
    let (refresh_requested, retry) = {
        let held = held().lock().expect("pr sync");
        (
            held.requested.contains(key),
            held.retry_stacks.contains(key),
        )
    };
    let missing_merged_at = entries.iter().any(|e| {
        e.link["snapshot"]["state"] == "merged" && e.link["snapshot"]["mergedAt"].is_null()
    });
    let held_key = ref_key(
        &reference.project_id,
        reference.host.as_deref(),
        &reference.repository,
        reference.number,
    );
    if refresh_requested || missing_merged_at || retry {
        super::pr_reads::invalidate(&held_key);
    }
    let summary = match super::pr_reads::summary_with(
        state,
        &reference,
        super::pr_reads::SummaryOptions {
            recover_transient_failure: false,
            ..Default::default()
        },
    )
    .await
    {
        Ok(summary) => summary,
        Err(error) => {
            if error["reason"] == "not-found" || error["_tag"] == "PullRequestUnavailableError" {
                let mut held = held().lock().expect("pr sync");
                held.missing.insert(key.to_owned());
                held.last_synced_at.insert(key.to_owned(), now);
                held.requested.remove(key);
            }
            return Err(error);
        }
    };
    held().lock().expect("pr sync").missing.remove(key);
    let fields = snapshot_fields(&summary);
    let provider = &summary["provider"];
    let summary_stack = summary.get("stack");
    let needs_stack = refresh_requested
        || retry
        || entries.iter().any(|e| {
            let snapshot = &e.link["snapshot"];
            snapshot.is_null()
                || !fields_equal(
                    snapshot,
                    &with_known_mergeability(snapshot, fields.clone(), provider),
                )
                || summary_stack.is_some_and(|stack| {
                    e.link["stack"]["number"] != stack["number"]
                        && !(e.link["stack"].is_null() && stack.is_null())
                })
        });
    let known_unstacked = summary_stack.is_some_and(Value::is_null)
        && entries.iter().all(|e| e.link["stack"].is_null());
    let invalidated = refresh_requested || missing_merged_at || retry;
    // A sibling can flag this group while its summary read is in flight.
    if !invalidated
        && !known_unstacked
        && held().lock().expect("pr sync").retry_stacks.contains(key)
    {
        super::pr_reads::invalidate(&held_key);
    }
    if needs_stack {
        held().lock().expect("pr sync").retry_stacks.remove(key);
    }
    let fetched: Option<Value> = if !needs_stack {
        None
    } else if known_unstacked {
        Some(Value::Null)
    } else {
        match super::pr_reads::stack(state, &reference).await {
            Ok(stack) if stack.is_null() => Some(Value::Null),
            Ok(stack) => {
                let mut native = json!({"kind": "native"});
                if let (Some(out), Some(fields)) = (native.as_object_mut(), stack.as_object()) {
                    for (k, v) in fields {
                        out.insert(k.clone(), v.clone());
                    }
                }
                Some(native)
            }
            Err(error) => {
                let host = reference.host.as_deref().unwrap_or_default();
                if super::github::paused_until(host).is_some_and(|u| u > crate::time::now_ms()) {
                    held()
                        .lock()
                        .expect("pr sync")
                        .retry_stacks
                        .insert(key.to_owned());
                    return Err(error);
                }
                None
            }
        }
    };
    if needs_stack && fetched.is_none() {
        held()
            .lock()
            .expect("pr sync")
            .retry_stacks
            .insert(key.to_owned());
        return Ok(());
    }
    if let Some(stack) = &fetched {
        shared
            .lock()
            .expect("sweep")
            .stacks_read
            .insert(key.to_owned(), stack.clone());
        // New upper layers leave older members' fields unchanged, so a sibling in the same
        // project whose saved layers differ reads its stack again.
        if !stack.is_null() {
            let fetched_key = native_stack_key(&first.link, stack);
            let project_id = &first.thread["projectId"];
            let read = shared.lock().expect("sweep").stacks_read.clone();
            let mut held = held().lock().expect("pr sync");
            for (sibling_key, sibling_entries) in groups {
                if sibling_key == key || sibling_entries[0].thread["projectId"] != *project_id {
                    continue;
                }
                let stale = sibling_entries.iter().any(|entry| {
                    let saved = read.get(sibling_key).unwrap_or(&entry.link["stack"]);
                    !saved.is_null()
                        && native_stack_key(&entry.link, saved) == fetched_key
                        && !same_layer_numbers(saved, stack)
                });
                if stale {
                    held.retry_stacks.insert(sibling_key.clone());
                }
            }
        }
    }
    {
        let mut held = held().lock().expect("pr sync");
        held.last_synced_at.insert(key.to_owned(), now);
        held.failed_reads.remove(key);
        held.requested.remove(key);
    }
    let synced_at = crate::time::format_iso(crate::time::now_ms());
    for entry in entries {
        if sync_entry(
            state,
            entry,
            &fields,
            fetched.as_ref(),
            &summary,
            &synced_at,
            shared,
        )
        .await
        .is_err()
        {
            held()
                .lock()
                .expect("pr sync")
                .retry_stacks
                .insert(key.to_owned());
        }
    }
    Ok(())
}

async fn sync_entry(
    state: &SharedState,
    entry: &Entry,
    host_fields: &Map<String, Value>,
    fetched: Option<&Value>,
    summary: &Value,
    synced_at: &str,
    shared: &Mutex<SweepShared>,
) -> Result<(), ()> {
    let thread_id = entry.thread["id"].as_str().unwrap_or_default();
    let link = &entry.link;
    let fields =
        with_known_mergeability(&link["snapshot"], host_fields.clone(), &summary["provider"]);
    let next_stack = fetched.cloned().unwrap_or_else(|| link["stack"].clone());
    let url = host_url_for(link, summary);
    let changed = url.is_some()
        || link["snapshot"].is_null()
        || !fields_equal(&link["snapshot"], &fields)
        || !stacks_equal(&link["stack"], &next_stack);
    let host = link["host"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    let number = link["number"].as_u64().unwrap_or_default();
    if unsettled(&entry.thread)
        && let Some(layers) = fetched.and_then(|s| s["layers"].as_array())
    {
        let present: Vec<Value> = entry.thread["pullRequests"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        for layer in layers {
            let Some(layer_number) = layer["number"].as_u64() else {
                continue;
            };
            let layer_key =
                json!({"host": host, "repository": link["repository"], "number": layer_number});
            let dedupe = format!("{thread_id}:{}", link_key(&layer_key));
            if shared.lock().expect("sweep").linked.contains(&dedupe) {
                continue;
            }
            // Tombstones count as present: a dismissed layer is never re-added.
            if present.iter().any(|p| link_key(p) == link_key(&layer_key)) {
                continue;
            }
            let base = url.as_deref().or(link["url"].as_str()).unwrap_or_default();
            let Some(layer_url) = sibling_url(base, number, layer_number) else {
                continue;
            };
            let command = json!({
                "type": "thread.pull-request.link",
                "commandId": format!("server:pr-stack-link:{thread_id}:{}", uuid::Uuid::new_v4()),
                "threadId": thread_id,
                "host": host,
                "repository": link["repository"],
                "number": layer_number,
                "url": layer_url,
                "source": "stack",
            });
            state
                .orchestrator
                .dispatch_json(command)
                .await
                .map_err(drop)?;
            shared.lock().expect("sweep").linked.insert(dedupe);
        }
    }
    if changed {
        let mut snapshot = fields;
        snapshot.insert("syncedAt".into(), json!(synced_at));
        let mut command = json!({
            "type": "thread.pull-request-link.sync",
            "commandId": format!("server:pr-sync:{thread_id}:{}", uuid::Uuid::new_v4()),
            "threadId": thread_id,
            "host": host,
            "repository": link["repository"],
            "number": number,
        });
        if let Some(url) = url {
            command["url"] = json!(url);
        }
        command["snapshot"] = Value::Object(snapshot);
        command["stack"] = next_stack;
        state
            .orchestrator
            .dispatch_json(command)
            .await
            .map_err(drop)?;
    }
    Ok(())
}
