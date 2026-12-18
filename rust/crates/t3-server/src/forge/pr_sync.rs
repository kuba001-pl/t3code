//! `PullRequestSyncReactor`: keeps each linked pull request's snapshot and stack current. A link
//! without a snapshot is read at once; the sweep rereads open ones each minute (quiet ones every
//! five), closed and merged ones slowly, and links the host could not find on the slow cadence.
//! Not ported: the shell command detection (a `gh pr create` linking what it printed, a push
//! reopening watched checks, a CLI merge rereading at once) and stack sibling retries.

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
        groups
            .iter()
            .enumerate()
            .filter(|(_, (key, entries))| {
                (!requested_only || held.requested.contains(key))
                    && is_due(&held, key, entries, now)
            })
            .map(|(i, _)| i)
            .collect()
    };
    let reads = due.iter().map(|i| {
        let (key, entries) = &groups[*i];
        async move {
            if sync_group(state, key, entries, now).await.is_err() {
                let mut held = held().lock().expect("pr sync");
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
        super::pr_reads::forget_stacks(Some(&held_key));
    }
    let summary = match super::pr_reads::summary(state, &reference).await {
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
            Err(_) => None,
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
