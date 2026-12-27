//! `PullRequestWatchReactor`: reads every watched pull request from its host, records what each
//! watch has seen (`thread.pull-request-watch.sync`) and wakes the thread with news, ending the
//! watch when the pull request merges or closes, its thread settles or moves, or reads keep
//! failing. Reads happen on a two-minute sweep, when a watch starts, when the thread's agent
//! merges or closes a pull request itself, and when GitHub reports a change (`github::events`).

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use futures_util::future::join_all;
use serde_json::{Map, Value, json};

use super::pr_reads::{Ref, ref_key};
use super::pr_watch_eval::{self as eval, Wake};
use super::shell_commands::{self, Named};
use crate::SharedState;
use crate::orchestration::engine::Published;

const SWEEP_MS: u64 = 2 * 60_000;
const READ_FAILURE_LIMIT: u32 = 8;
const GROUP_READS: usize = 4;
const QUIET_REREAD_MS: i64 = 10 * 60_000;
const FINGERPRINT_REREAD_MS: i64 = 30 * 60_000;

#[derive(Clone)]
struct Target {
    thread: Value,
    link: Value,
    watch: Value,
}

impl Target {
    fn thread_id(&self) -> &str {
        self.thread["id"].as_str().unwrap_or_default()
    }

    fn number(&self) -> u64 {
        self.link["number"].as_u64().unwrap_or_default()
    }

    fn url(&self) -> &str {
        self.link["url"].as_str().unwrap_or_default()
    }
}

struct Group {
    key: String,
    targets: Vec<Target>,
    fingerprint: String,
}

#[derive(Clone)]
struct LastRead {
    at: i64,
    fingerprint: String,
    in_flight: bool,
    remarks_complete: bool,
    watches: HashSet<String>,
    status: Option<String>,
    remarks: Option<String>,
}

struct Fingerprint {
    status: String,
    remarks: String,
}

enum Fp {
    Unknown,
    Paused,
    Known(Fingerprint),
}

impl Fp {
    fn known(&self) -> Option<&Fingerprint> {
        match self {
            Fp::Known(fingerprint) => Some(fingerprint),
            _ => None,
        }
    }
}

#[derive(Clone)]
struct Tail {
    count: u64,
    comments: Vec<Value>,
}

struct Tails {
    fetched_at: i64,
    visible_through: i64,
    tails: HashMap<String, Tail>,
}

/// A wake a pass holds back so each thread gets one for everything the pass found.
struct HeldWake {
    group_key: String,
    target: Target,
    next: Option<Value>,
    ended_watch: Option<Value>,
    wake: Wake,
    includes_remarks: Option<bool>,
    ends: bool,
}

#[derive(Default)]
struct Held {
    lives: HashSet<String>,
    read_failures: HashMap<String, u32>,
    last_reads: HashMap<String, LastRead>,
    thread_tails: HashMap<String, Tails>,
    /// Each thread's merge and close commands, by item, with the pull requests each names.
    agent_ends: HashMap<String, HashMap<String, Named>>,
}

fn held() -> &'static Mutex<Held> {
    static HELD: OnceLock<Mutex<Held>> = OnceLock::new();
    HELD.get_or_init(Default::default)
}

/// A pass reads watches and records new ones, so passes must not overlap.
fn passes() -> &'static tokio::sync::Mutex<()> {
    static PASSES: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    PASSES.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn link_key(link: &Value) -> String {
    super::pr_sync::link_key(link)
}

fn watch_key(target: &Target) -> String {
    format!(
        "{} {}",
        target.thread_id(),
        target.watch["startedAt"].as_str().unwrap_or_default()
    )
}

fn life_key_of(thread_id: &str, link: &Value, watch: &Value) -> String {
    format!(
        "{thread_id} {} {}",
        link_key(link),
        watch["startedAt"].as_str().unwrap_or_default()
    )
}

fn life_key(target: &Target) -> String {
    life_key_of(target.thread_id(), &target.link, &target.watch)
}

fn js_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn snapshot_fingerprint(target: &Target) -> String {
    let snapshot = &target.link["snapshot"];
    if snapshot.is_null() {
        return String::new();
    }
    [
        "state",
        "updatedAt",
        "checksState",
        "mergeability",
        "rebaseRequired",
        "reviewDecision",
        "isDraft",
    ]
    .iter()
    .map(|key| js_text(&snapshot[*key]))
    .collect::<Vec<_>>()
    .join(" ")
}

fn host_of(link: &Value) -> String {
    link["host"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_lowercase()
}

fn reference_of(group: &Group) -> Ref {
    let first = &group.targets[0];
    Ref {
        project_id: first.thread["projectId"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        host: Some(host_of(&first.link)),
        repository: first.link["repository"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        number: first.number(),
        expected_account_id: None,
    }
}

/// `pullRequests.invalidate({reference})`: the next read asks the host again.
fn invalidate(reference: &Ref) {
    let key = ref_key(
        &reference.project_id,
        reference.host.as_deref(),
        &reference.repository,
        reference.number,
    );
    super::pr_detail::forget(Some(&key));
    super::pr_activity::forget(Some(&key));
}

fn plan_read(
    group: &Group,
    last: Option<&LastRead>,
    fingerprint: Option<&Fingerprint>,
    now: i64,
) -> (bool, bool) {
    let Some(last) = last.filter(|last| {
        group
            .targets
            .iter()
            .all(|target| last.watches.contains(&watch_key(target)))
    }) else {
        return (true, true);
    };
    let checks_due = group.targets.iter().any(|target| {
        target.watch.get("checksPending").is_none()
            || target.watch["checksAwaitedSince"]
                .as_str()
                .and_then(crate::time::parse_iso)
                .is_some_and(|since| now - since >= eval::NO_CHECKS_MS)
    });
    let Some(fingerprint) = fingerprint else {
        let read = last.in_flight
            || !last.remarks_complete
            || last.fingerprint != group.fingerprint
            || now - last.at >= QUIET_REREAD_MS;
        return (read || checks_due, read);
    };
    let activity = last.remarks.as_deref() != Some(fingerprint.remarks.as_str())
        || !last.remarks_complete
        || now - last.at >= FINGERPRINT_REREAD_MS;
    (
        activity
            || checks_due
            || last.status.as_deref() != Some(fingerprint.status.as_str())
            || last.in_flight,
        activity,
    )
}

fn strs(watch: &Value, key: &str) -> Value {
    watch.get(key).cloned().unwrap_or(json!([]))
}

/// `watchesEqual`.
fn watches_equal(left: &Value, right: &Value) -> bool {
    let same = |key: &str| left.get(key) == right.get(key);
    let or_false = |watch: &Value, key: &str| watch.get(key) == Some(&json!(true));
    same("startedAt")
        && same("headSha")
        && strs(left, "failedChecks") == strs(right, "failedChecks")
        && same("passed")
        && strs(left, "passedChecks") == strs(right, "passedChecks")
        && strs(left, "owedChecks") == strs(right, "owedChecks")
        && strs(left, "awaitingApproval") == strs(right, "awaitingApproval")
        && or_false(left, "approvalAnnounced") == or_false(right, "approvalAnnounced")
        && same("remarksThrough")
        && strs(left, "remarkIds") == strs(right, "remarkIds")
        && same("conflicting")
        && same("rebaseRequired")
        && same("mergeQueueRemovalId")
        && same("wakes")
        && same("awaitingBaseline")
        && same("checksAwaitedSince")
        && same("checksPending")
        && same("until")
}

/// The provider failure reason behind a pull request error (`providerFailureReason`).
fn failure_reason(error: &Value) -> Option<&'static str> {
    if error["_tag"] != "PullRequestOperationError" {
        return None;
    }
    let cause = &error["cause"];
    if cause["name"] != "PullRequestProviderError" {
        return None;
    }
    Some(match cause["cause"]["name"].as_str().unwrap_or_default() {
        "GitHubApiRateLimitError" | "SourceControlRateLimitPausedError" => "rate-limited",
        "GitHubApiNotFoundError" => "not-found",
        "GitHubApiAuthenticationError" | "GitHubNotSignedInError" => "unauthenticated",
        _ => "failed",
    })
}

/// `record`: the orchestrator applies this only while the same watch is on.
async fn record(
    state: &SharedState,
    target: &Target,
    next: Option<&Value>,
    wake: Option<(&Wake, Option<bool>)>,
    ended_watch: Option<&Value>,
) -> Result<(), ()> {
    let uuid = uuid::Uuid::new_v4();
    let thread_id = target.thread_id();
    let mut command = Map::new();
    command.insert("type".into(), json!("thread.pull-request-watch.sync"));
    command.insert(
        "commandId".into(),
        json!(format!("server:pr-watch:{thread_id}:{uuid}")),
    );
    command.insert("threadId".into(), json!(thread_id));
    identity_into(&mut command, target);
    command.insert("watch".into(), next.cloned().unwrap_or(Value::Null));
    pending_before_into(&mut command, target);
    if let Some(ended) = ended_watch {
        command.insert("endedWatch".into(), ended.clone());
    }
    if let Some((wake, includes_remarks)) = wake {
        let mut message = Map::new();
        message.insert("text".into(), json!(wake.text));
        message.insert("notification".into(), wake.notification.clone());
        if let Some(includes) = includes_remarks {
            message.insert("includesRemarks".into(), json!(includes));
        }
        message.insert(
            "messageId".into(),
            json!(format!("message:pr-watch:{uuid}")),
        );
        command.insert("wake".into(), Value::Object(message));
    }
    state
        .orchestrator
        .dispatch_server_json(Value::Object(command))
        .await
        .map(drop)
        .map_err(drop)
}

fn identity_into(command: &mut Map<String, Value>, target: &Target) {
    command.insert("host".into(), json!(host_of(&target.link)));
    command.insert("repository".into(), target.link["repository"].clone());
    command.insert("number".into(), target.link["number"].clone());
    command.insert("startedAt".into(), target.watch["startedAt"].clone());
}

fn pending_before_into(command: &mut Map<String, Value>, target: &Target) {
    if let Some(pending) = target.watch.get("checksPending") {
        command.insert("checksPendingBefore".into(), pending.clone());
    }
}

fn ended(target: &Target) {
    held()
        .lock()
        .expect("pr watch")
        .lives
        .remove(&life_key(target));
}

async fn give_up(state: &SharedState, target: &Target, error: &Value) -> Result<(), ()> {
    let unusable = (error["_tag"] == "PullRequestUnavailableError"
        && error["reason"] != "provider-unsupported")
        .then(|| {
            error["message"]
                .as_str()
                .or_else(|| error["requirement"].as_str())
                .unwrap_or("The host is not set up.")
                .to_owned()
        });
    let number = target.number();
    let url = target.url();
    let wake = Wake {
        text: match &unusable {
            None => format!(
                "T3 Code stopped watching pull request #{number} ({url}) because it failed to read it from the host {READ_FAILURE_LIMIT} times in a row. Check it yourself, and call watch_pull_request only if it is still open."
            ),
            Some(unusable) => format!(
                "T3 Code stopped watching pull request #{number} ({url}) because the T3 Code server cannot use the host: {unusable} Fix that on the server, then call watch_pull_request only if it is still open."
            ),
        },
        notification: json!({
            "source": {"kind": "monitor"},
            "outcome": "failed",
            "summary": format!(
                "#{number}: stopped watching, {}",
                if unusable.is_none() { "could not read it" } else { "host not set up on the server" }
            ),
        }),
    };
    let result = match record(state, target, None, Some((&wake, None)), None).await {
        Ok(()) => Ok(()),
        Err(()) => record(state, target, None, None, None).await,
    };
    ended(target);
    result
}

/// `readRemarks`: every remark, or `None` when a truncated read could have missed some.
async fn read_remarks(
    state: &SharedState,
    key: &str,
    reference: &Ref,
    activity: &Value,
    now: i64,
    reread_ms: i64,
) -> Option<Vec<Value>> {
    let result = read_remarks_inner(state, key, reference, activity, now, reread_ms).await;
    if result.is_none() {
        held().lock().expect("pr watch").thread_tails.remove(key);
    }
    result
}

async fn read_remarks_inner(
    state: &SharedState,
    key: &str,
    reference: &Ref,
    activity: &Value,
    now: i64,
    reread_ms: i64,
) -> Option<Vec<Value>> {
    if activity["commentsTruncated"] == json!(true)
        && activity["reviewThreadsTruncated"] != json!(false)
    {
        return None;
    }
    let comments: Vec<Value> = activity["comments"].as_array().cloned().unwrap_or_default();
    let visible_through = comments
        .iter()
        .filter_map(|c| {
            c["editedAt"]
                .as_str()
                .or_else(|| c["createdAt"].as_str())
                .and_then(crate::time::parse_iso)
        })
        .fold(0, i64::max);
    let paginated: Vec<Value> = activity["reviewThreads"]
        .as_array()
        .map(|threads| {
            threads
                .iter()
                .filter(|t| !t["nextCommentsCursor"].is_null())
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let cached: Option<(i64, HashMap<String, Tail>)> = {
        let held = held().lock().expect("pr watch");
        held.thread_tails.get(key).and_then(|cached| {
            let reuse = now - cached.fetched_at < reread_ms
                && cached.visible_through == visible_through
                && cached.tails.len() == paginated.len()
                && paginated.iter().all(|t| {
                    cached
                        .tails
                        .get(t["id"].as_str().unwrap_or_default())
                        .is_some_and(|tail| tail.count == t["commentCount"].as_u64().unwrap_or(0))
                });
            reuse.then(|| (cached.fetched_at, cached.tails.clone()))
        })
    };
    let mut tails = HashMap::new();
    let mut remarks = comments;
    for thread in &paginated {
        let thread_id = thread["id"].as_str().unwrap_or_default().to_owned();
        let count = thread["commentCount"].as_u64().unwrap_or(0);
        let tail = match cached.as_ref().and_then(|(_, t)| t.get(&thread_id)) {
            Some(tail) => tail.clone(),
            None => {
                let mut found: Vec<(String, Value)> = Vec::new();
                let mut cursors = HashSet::new();
                let mut hidden = 0;
                let mut cursor = thread["nextCommentsCursor"].as_str().map(str::to_owned);
                while let Some(at) = cursor {
                    if !cursors.insert(at.clone()) {
                        return None;
                    }
                    let page =
                        super::pr_details::thread_comments(state, reference, &thread_id, &at)
                            .await
                            .ok()?;
                    for comment in page["comments"].as_array().cloned().unwrap_or_default() {
                        let mut comment = comment;
                        comment["kind"] = json!("review-comment");
                        comment["path"] = thread["path"].clone();
                        comment["reviewState"] = Value::Null;
                        let id = comment["id"].as_str().unwrap_or_default().to_owned();
                        match found.iter_mut().find(|(known, _)| *known == id) {
                            Some(entry) => entry.1 = comment,
                            None => found.push((id, comment)),
                        }
                    }
                    hidden += page["hiddenCount"].as_u64().unwrap_or(0);
                    cursor = page["nextCursor"].as_str().map(str::to_owned);
                }
                let shown = thread["comments"].as_array().map_or(0, Vec::len) as u64;
                if shown + found.len() as u64 + hidden < count {
                    return None;
                }
                Tail {
                    count,
                    comments: found.into_iter().map(|(_, c)| c).collect(),
                }
            }
        };
        remarks.extend(tail.comments.iter().cloned());
        tails.insert(thread_id, tail);
    }
    held().lock().expect("pr watch").thread_tails.insert(
        key.to_owned(),
        Tails {
            fetched_at: cached.as_ref().map_or(now, |(at, _)| *at),
            visible_through,
            tails,
        },
    );
    remarks.sort_by(|a, b| {
        a["createdAt"]
            .as_str()
            .unwrap_or_default()
            .cmp(b["createdAt"].as_str().unwrap_or_default())
    });
    Some(remarks)
}

/// The agent needs no wake for a merge or close it made itself.
fn ended_by_agent(target: &Target) -> bool {
    let held = held().lock().expect("pr watch");
    held.agent_ends
        .get(target.thread_id())
        .is_some_and(|commands| {
            commands.values().any(|named| {
                named
                    .as_ref()
                    .is_none_or(|numbers| numbers.contains(&target.number()))
            })
        })
}

/// `finished`: the pull request merged or closed.
async fn finished(
    state: &SharedState,
    group_key: &str,
    target: &Target,
    detail: &Value,
    out: &mut Vec<HeldWake>,
) -> Result<(), ()> {
    if ended_by_agent(target) {
        let result = record(state, target, None, None, None).await;
        if result.is_ok() {
            ended(target);
        }
        return result;
    }
    out.push(HeldWake {
        group_key: group_key.to_owned(),
        target: target.clone(),
        next: None,
        ended_watch: None,
        wake: eval::end_message(target.number(), target.url(), detail),
        includes_remarks: None,
        ends: true,
    });
    Ok(())
}

/// A merged snapshot ends its watch without waiting on the host.
async fn end_merged_snapshots(state: &SharedState, group: Group, out: &mut Vec<HeldWake>) -> Group {
    let (merged, rest): (Vec<Target>, Vec<Target>) = group
        .targets
        .into_iter()
        .partition(|t| t.link["snapshot"]["state"] == "merged");
    for target in &merged {
        if finished(state, &group.key, target, &target.link["snapshot"], out)
            .await
            .is_err()
        {
            held()
                .lock()
                .expect("pr watch")
                .last_reads
                .remove(&group.key);
        }
    }
    Group {
        key: group.key,
        targets: rest,
        fingerprint: group.fingerprint,
    }
}

/// `endsWithoutRead`.
fn ends_without_read(target: &Target) -> bool {
    let thread = &target.thread;
    thread["handoff"]["state"] == "departed"
        || thread["settledOverride"] == "settled"
        || !thread["settledAt"].is_null()
        || thread["lineage"]["relationshipToParent"] == "subagent"
}

async fn fingerprint_of(state: &SharedState, group: &Group) -> Fp {
    let reference = reference_of(group);
    let Ok(project) = super::pr_reads::require_project(state, &reference).await else {
        return Fp::Unknown;
    };
    if project.kind != "github" {
        return Fp::Unknown;
    }
    let Some((owner, name, number)) =
        super::github::listing::lookup(&project.repository, reference.number)
    else {
        return Fp::Unknown;
    };
    let settings = crate::forge::settings(state);
    let read = super::github::aliased::request(
        &settings,
        &project.host,
        "getPullRequestWatchFingerprint",
        &super::github::aliased::WATCH_FINGERPRINT,
        super::github::aliased::Delay::Window,
        json!({
            "owner": owner,
            "name": name,
            "number": number,
            "mergeQueue": project.host.eq_ignore_ascii_case("github.com"),
        }),
    )
    .await;
    match read {
        Ok(data) => {
            let pr = &data["repository"]["pullRequest"];
            if pr.is_null() {
                Fp::Unknown
            } else {
                Fp::Known(to_fingerprint(pr))
            }
        }
        Err(error) if error.reason() == "rate-limited" => Fp::Paused,
        Err(_) => Fp::Unknown,
    }
}

fn state_counts(counts: &Value) -> String {
    let mut parts: Vec<String> = counts
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter(|c| c["count"].as_i64().unwrap_or(0) > 0)
                .map(|c| {
                    format!(
                        "{}:{}",
                        c["state"].as_str().unwrap_or_default(),
                        c["count"].as_i64().unwrap_or(0)
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    parts.sort();
    parts.join(",")
}

fn newest_edit(connection: &Value) -> String {
    connection["nodes"]
        .as_array()
        .map(|nodes| {
            nodes
                .iter()
                .filter_map(|n| n["lastEditedAt"].as_str())
                .fold(String::new(), |newest, at| {
                    if at > newest.as_str() {
                        at.to_owned()
                    } else {
                        newest
                    }
                })
        })
        .unwrap_or_default()
}

/// `toPullRequestWatchFingerprint`.
fn to_fingerprint(pr: &Value) -> Fingerprint {
    let contexts = &pr["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"];
    Fingerprint {
        status: [
            js_text(&pr["state"]),
            js_text(&pr["mergeable"]),
            js_text(&pr["headRefOid"]),
            state_counts(&contexts["checkRunCountsByState"]),
            state_counts(&contexts["statusContextCountsByState"]),
            pr["mergeQueueRemovals"]["filteredCount"]
                .as_i64()
                .unwrap_or(0)
                .to_string(),
        ]
        .join(" "),
        remarks: [
            pr["comments"]["totalCount"].to_string(),
            newest_edit(&pr["comments"]),
            pr["reviews"]["totalCount"]
                .as_i64()
                .unwrap_or(0)
                .to_string(),
            newest_edit(&pr["reviews"]),
            pr["reviewThreads"]["totalCount"].to_string(),
        ]
        .join(" "),
    }
}

#[allow(clippy::too_many_lines)]
async fn read_group(
    state: &SharedState,
    group: Group,
    fingerprint: Option<&Fingerprint>,
    out: &mut Vec<HeldWake>,
) -> Result<(), ()> {
    let now = crate::time::now_ms();
    let last = held()
        .lock()
        .expect("pr watch")
        .last_reads
        .get(&group.key)
        .cloned();
    let (read_detail, read_activity) = plan_read(&group, last.as_ref(), fingerprint, now);
    if !read_detail {
        return Ok(());
    }
    if last.as_ref().is_none_or(|last| {
        group
            .targets
            .iter()
            .any(|t| !last.watches.contains(&watch_key(t)))
            || fingerprint.is_some_and(|f| last.remarks.as_deref() != Some(f.remarks.as_str()))
    }) {
        held()
            .lock()
            .expect("pr watch")
            .thread_tails
            .remove(&group.key);
    }
    let reference = reference_of(&group);
    if fingerprint.is_some() {
        invalidate(&reference);
    }
    let (detail_read, activity_read) =
        tokio::join!(super::pr_detail::detail(state, &reference), async {
            if read_activity {
                Some(super::pr_activity::activity(state, &reference).await)
            } else {
                None
            }
        });
    let detail = match detail_read {
        Ok(detail) => detail,
        Err(error) => {
            held()
                .lock()
                .expect("pr watch")
                .last_reads
                .remove(&group.key);
            let key = group.key.clone();
            let unended = end_merged_snapshots(state, group, out).await;
            if unended.targets.is_empty() {
                held().lock().expect("pr watch").read_failures.remove(&key);
                return Ok(());
            }
            let reason = failure_reason(&error);
            if reason == Some("rate-limited") {
                return Ok(());
            }
            if reason == Some("failed") {
                held().lock().expect("pr watch").read_failures.remove(&key);
                return Err(());
            }
            let failures = {
                let mut held = held().lock().expect("pr watch");
                let failures = held.read_failures.get(&key).copied().unwrap_or(0) + 1;
                held.read_failures.insert(key.clone(), failures);
                failures
            };
            if failures >= READ_FAILURE_LIMIT {
                let mut landed = true;
                for target in &unended.targets {
                    if give_up(state, target, &error).await.is_err() {
                        held().lock().expect("pr watch").last_reads.remove(&key);
                        landed = false;
                    }
                }
                if landed {
                    held().lock().expect("pr watch").read_failures.remove(&key);
                }
            }
            return Err(());
        }
    };
    held()
        .lock()
        .expect("pr watch")
        .read_failures
        .remove(&group.key);
    if detail["state"] != "open" {
        held()
            .lock()
            .expect("pr watch")
            .last_reads
            .remove(&group.key);
        let mut landed = true;
        for target in &group.targets {
            if finished(state, &group.key, target, &detail, out)
                .await
                .is_err()
            {
                held()
                    .lock()
                    .expect("pr watch")
                    .last_reads
                    .remove(&group.key);
                landed = false;
            }
        }
        return if landed { Ok(()) } else { Err(()) };
    }
    let activity = match activity_read {
        Some(Ok(activity)) => Some(activity),
        Some(Err(_)) => {
            held()
                .lock()
                .expect("pr watch")
                .thread_tails
                .remove(&group.key);
            None
        }
        None => None,
    };
    let remarks = match &activity {
        Some(activity) => {
            read_remarks(
                state,
                &group.key,
                &reference,
                activity,
                now,
                if fingerprint.is_none() {
                    QUIET_REREAD_MS
                } else {
                    FINGERPRINT_REREAD_MS
                },
            )
            .await
        }
        None => None,
    };
    {
        let mut held = held().lock().expect("pr watch");
        let fetched_at = held.thread_tails.get(&group.key).map(|t| t.fetched_at);
        let at = if read_activity || last.is_none() {
            fetched_at.unwrap_or(now)
        } else {
            last.as_ref().map_or(now, |l| l.at)
        };
        let in_flight = detail["mergeability"] == "unknown"
            || detail["checks"]
                .as_array()
                .is_some_and(|checks| checks.iter().any(|c| c["status"] == "pending"));
        let remarks_complete = if read_activity {
            remarks.is_some()
        } else {
            last.as_ref().is_some_and(|l| l.remarks_complete)
        };
        held.last_reads.insert(
            group.key.clone(),
            LastRead {
                at,
                fingerprint: group.fingerprint.clone(),
                in_flight,
                remarks_complete,
                watches: group.targets.iter().map(watch_key).collect(),
                status: fingerprint.map(|f| f.status.clone()),
                remarks: fingerprint.map(|f| f.remarks.clone()),
            },
        );
    }
    let mut landed = true;
    for target in &group.targets {
        let report = eval::evaluate(&target.watch, &detail, remarks.as_deref(), now);
        if !report.changes.is_empty() {
            let wake = eval::message(
                target.number(),
                target.url(),
                detail["baseBranch"].as_str().unwrap_or_default(),
                report.next["headSha"].as_str(),
                &report,
            );
            let includes_remarks = report
                .changes
                .iter()
                .any(|c| matches!(c, eval::Change::Remarks(_)));
            out.push(if report.exhausted {
                HeldWake {
                    group_key: group.key.clone(),
                    target: target.clone(),
                    next: None,
                    ended_watch: Some(report.next),
                    wake,
                    includes_remarks: Some(includes_remarks),
                    ends: true,
                }
            } else {
                HeldWake {
                    group_key: group.key.clone(),
                    target: target.clone(),
                    next: Some(report.next),
                    ended_watch: None,
                    wake,
                    includes_remarks: Some(includes_remarks),
                    ends: false,
                }
            });
        } else if !watches_equal(&report.next, &target.watch)
            && record(state, target, Some(&report.next), None, None)
                .await
                .is_err()
        {
            held()
                .lock()
                .expect("pr watch")
                .last_reads
                .remove(&group.key);
            landed = false;
        }
    }
    if landed { Ok(()) } else { Err(()) }
}

async fn send_one(state: &SharedState, item: &HeldWake) {
    let result = record(
        state,
        &item.target,
        item.next.as_ref(),
        Some((&item.wake, item.includes_remarks)),
        item.ended_watch.as_ref(),
    )
    .await;
    match result {
        Ok(()) if item.ends => ended(&item.target),
        Ok(()) => {}
        Err(()) => {
            held()
                .lock()
                .expect("pr watch")
                .last_reads
                .remove(&item.group_key);
        }
    }
}

async fn send_together(state: &SharedState, items: &[HeldWake]) -> Result<(), ()> {
    let first = &items[0];
    let uuid = uuid::Uuid::new_v4();
    let thread_id = first.target.thread_id();
    let mut command = Map::new();
    command.insert("type".into(), json!("thread.pull-request-watch.sync"));
    command.insert(
        "commandId".into(),
        json!(format!("server:pr-watch:{thread_id}:{uuid}")),
    );
    command.insert("threadId".into(), json!(thread_id));
    identity_into(&mut command, &first.target);
    command.insert("watch".into(), first.next.clone().unwrap_or(Value::Null));
    pending_before_into(&mut command, &first.target);
    if let Some(ended) = &first.ended_watch {
        command.insert("endedWatch".into(), ended.clone());
    }
    let others: Vec<Value> = items[1..]
        .iter()
        .map(|item| {
            let mut other = Map::new();
            identity_into(&mut other, &item.target);
            other.insert("watch".into(), item.next.clone().unwrap_or(Value::Null));
            pending_before_into(&mut other, &item.target);
            if let Some(ended) = &item.ended_watch {
                other.insert("endedWatch".into(), ended.clone());
            }
            if item.includes_remarks == Some(true) {
                other.insert("includesRemarks".into(), json!(true));
            }
            Value::Object(other)
        })
        .collect();
    command.insert("others".into(), Value::Array(others));
    let wakes: Vec<Wake> = items.iter().map(|item| item.wake.clone()).collect();
    let combined = eval::combine(&wakes);
    let mut wake = Map::new();
    wake.insert("text".into(), json!(combined.text));
    wake.insert("notification".into(), combined.notification);
    if first.includes_remarks == Some(true) {
        wake.insert("includesRemarks".into(), json!(true));
    }
    wake.insert(
        "sections".into(),
        json!(
            items
                .iter()
                .map(|item| json!({
                    "text": item.wake.text,
                    "outcome": item.wake.notification["outcome"],
                    "summary": item.wake.notification["summary"],
                }))
                .collect::<Vec<_>>()
        ),
    );
    wake.insert(
        "messageId".into(),
        json!(format!("message:pr-watch:{uuid}")),
    );
    command.insert("wake".into(), Value::Object(wake));
    state
        .orchestrator
        .dispatch_server_json(Value::Object(command))
        .await
        .map_err(drop)?;
    for item in items.iter().filter(|item| item.ends) {
        ended(&item.target);
    }
    Ok(())
}

/// `sendHeld`: one wake per thread for everything the pass found.
async fn send_held(state: &SharedState, held_wakes: Vec<HeldWake>) {
    let mut by_thread: Vec<(String, Vec<HeldWake>)> = Vec::new();
    for item in held_wakes {
        let thread = item.target.thread_id().to_owned();
        match by_thread.iter_mut().find(|(t, _)| *t == thread) {
            Some((_, items)) => items.push(item),
            None => by_thread.push((thread, vec![item])),
        }
    }
    for (_, items) in by_thread {
        if items.len() == 1 {
            send_one(state, &items[0]).await;
        } else if send_together(state, &items).await.is_err() {
            // A watch that ended or moved during the pass fails the whole command; each then
            // goes on its own, as the orchestrator decides for it alone.
            for item in &items {
                send_one(state, item).await;
            }
        }
    }
}

fn visible_watched(thread: &Value) -> Vec<Value> {
    super::pr_sync::visible(thread)
        .into_iter()
        .filter(|link| link.get("watch").is_some_and(|w| !w.is_null()))
        .collect()
}

/// One pass over every watch, or with `changed`, only that pull request's.
/// Gives the pull requests a sweep found watched.
async fn pass(state: &SharedState, changed: Option<&str>) -> HashMap<String, Ref> {
    let _permit = passes().lock().await;
    let threads = super::pr_sync::threads_with_pull_requests(state).await;
    let targets: Vec<Target> = threads
        .iter()
        .flat_map(|thread| {
            visible_watched(thread)
                .into_iter()
                .filter(|link| changed.is_none_or(|key| link_key(link) == key))
                .map(|link| Target {
                    thread: thread.clone(),
                    watch: link["watch"].clone(),
                    link,
                })
                .collect::<Vec<_>>()
        })
        .collect();
    {
        let mut held = held().lock().expect("pr watch");
        if changed.is_none() {
            let present: HashSet<String> = targets.iter().map(life_key).collect();
            held.lives.retain(|key| present.contains(key));
        }
        for target in &targets {
            held.lives.insert(life_key(target));
        }
    }
    let mut ending = Vec::new();
    let mut groups: Vec<Group> = Vec::new();
    for target in targets {
        if ends_without_read(&target) {
            ending.push(target);
            continue;
        }
        if target.thread["handoff"]["state"] == "departing" {
            continue;
        }
        let key = format!(
            "{} {}",
            target.thread["projectId"].as_str().unwrap_or_default(),
            link_key(&target.link)
        );
        match groups.iter_mut().find(|g| g.key == key) {
            Some(group) => group.targets.push(target),
            None => groups.push(Group {
                key,
                targets: vec![target],
                fingerprint: String::new(),
            }),
        }
    }
    for group in &mut groups {
        let mut prints: Vec<String> = group
            .targets
            .iter()
            .map(snapshot_fingerprint)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        prints.sort();
        group.fingerprint = prints.join("\n");
    }
    if changed.is_none() {
        let keys: HashSet<&String> = groups.iter().map(|g| &g.key).collect();
        let mut held = held().lock().expect("pr watch");
        held.read_failures.retain(|k, _| keys.contains(k));
        held.last_reads.retain(|k, _| keys.contains(k));
        held.thread_tails.retain(|k, _| keys.contains(k));
    }
    let watched = groups
        .iter()
        .map(|group| (link_key(&group.targets[0].link), reference_of(group)))
        .collect();
    for target in &ending {
        if record(state, target, None, None, None).await.is_ok() {
            ended(target);
        }
    }
    let reads = std::sync::Arc::new(tokio::sync::Semaphore::new(GROUP_READS));
    let found = join_all(groups.into_iter().map(|group| {
        let reads = reads.clone();
        async move {
            let mut out = Vec::new();
            let reference = reference_of(&group);
            if changed.is_some() {
                invalidate(&reference);
            }
            let fingerprint = fingerprint_of(state, &group).await;
            if changed.is_some()
                && let Some(known) = fingerprint.known()
            {
                let last = held()
                    .lock()
                    .expect("pr watch")
                    .last_reads
                    .get(&group.key)
                    .cloned();
                if last.is_none_or(|last| {
                    last.status.as_deref() != Some(known.status.as_str())
                        || last.remarks.as_deref() != Some(known.remarks.as_str())
                }) {
                    invalidate(&reference);
                }
            }
            if matches!(fingerprint, Fp::Paused) {
                end_merged_snapshots(state, group, &mut out).await;
            } else {
                let _permit = reads.acquire().await;
                let _ = read_group(state, group, fingerprint.known(), &mut out).await;
            }
            out
        }
    }))
    .await;
    send_held(state, found.into_iter().flatten().collect()).await;
    watched
}

/// One feed per pull request, as GitHub keeps one subscription per pull request and account. One
/// that ended starts again here, so a host that refused it is asked again each sweep.
fn follow_changes(
    state: &SharedState,
    watched: HashMap<String, Ref>,
    feeds: &mut HashMap<String, tokio::task::JoinHandle<()>>,
) {
    feeds.retain(|key, feed| {
        let kept = watched.contains_key(key);
        if !kept {
            feed.abort();
        }
        kept && !feed.is_finished()
    });
    for (key, reference) in watched {
        if reference.host.as_deref() != Some("github.com") || feeds.contains_key(&key) {
            continue;
        }
        let (state, watched_key) = (state.clone(), key.clone());
        let feed = tokio::spawn(async move {
            // A review sends an event per comment; those that land during a read make one more.
            let (changed, mut changes) = tokio::sync::mpsc::channel(1);
            let (repository, number) = (reference.repository, reference.number);
            let events = super::github::events::follow(state.clone(), repository, number, changed);
            let reads = async {
                while changes.recv().await.is_some() {
                    pass(&state, Some(&watched_key)).await;
                }
            };
            tokio::join!(events, reads);
        });
        feeds.insert(key, feed);
    }
}

/// `readThreadWatches`: a full read of a thread's watches after its agent merged or closed one.
async fn read_thread_watches(state: &SharedState, thread_id: &str) {
    let threads = super::pr_sync::threads_with_pull_requests(state).await;
    let mut seen = Vec::new();
    for thread in threads.iter().filter(|t| t["id"] == thread_id) {
        for link in visible_watched(thread) {
            let project = thread["projectId"].as_str().unwrap_or_default();
            seen.push((project.to_owned(), link_key(&link)));
        }
    }
    for (project, key) in seen {
        {
            let _permit = passes().lock().await;
            held()
                .lock()
                .expect("pr watch")
                .last_reads
                .remove(&format!("{project} {key}"));
        }
        pass(state, Some(&key)).await;
    }
}

/// `changeRequestsMergedByTool`: the pull requests a `pull_request_merge` call merges; `None`
/// for any other tool or an `auto` merge.
fn merged_by_tool(tool_name: Option<&str>, input: &Value) -> Option<Named> {
    if crate::orchestration::mcp_tools::resolve_t3_tool(tool_name) != Some("pull_request_merge") {
        return None;
    }
    let fields = if input["args"].is_object() {
        &input["args"]
    } else {
        input
    };
    if fields["auto"] == json!(true) {
        return None;
    }
    Some(match fields["number"].as_f64() {
        Some(number)
            if fields["stack"] != json!(true) && number.fract() == 0.0 && number >= 0.0 =>
        {
            Some(std::iter::once(number as u64).collect())
        }
        _ => None,
    })
}

fn is_terminal_run(status: &Value) -> bool {
    matches!(
        status.as_str(),
        Some("completed" | "failed" | "cancelled" | "interrupted" | "rolled_back")
    )
}

/// `PullRequestWatchReactor.start`.
pub fn start(state: &SharedState) {
    static STARTED: OnceLock<()> = OnceLock::new();
    if STARTED.set(()).is_err() {
        return;
    }
    let mut published = state.orchestrator.engine.subscribe();
    // A watch's first read is its baseline, so it reads at once; one event at a time, so a
    // watch reported twice is read once.
    let (synced_tx, mut synced_rx) = tokio::sync::mpsc::unbounded_channel::<(String, Value)>();
    let synced_state = state.clone();
    tokio::spawn(async move {
        while let Some((thread_id, thread)) = synced_rx.recv().await {
            let unread: Vec<String> = {
                let held = held().lock().expect("pr watch");
                let mut keys = Vec::new();
                for link in visible_watched(&thread) {
                    let key = link_key(&link);
                    if !held
                        .lives
                        .contains(&life_key_of(&thread_id, &link, &link["watch"]))
                        && !keys.contains(&key)
                    {
                        keys.push(key);
                    }
                }
                keys
            };
            for key in unread {
                pass(&synced_state, Some(&key)).await;
            }
        }
    });
    let events_state = state.clone();
    tokio::spawn(async move {
        let state = events_state;
        let mut finished_items: HashSet<String> = HashSet::new();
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
                    "thread.pull-request-synced" => {
                        let _ = synced_tx.send((thread_id.clone(), event.payload.clone()));
                    }
                    "run.updated" => {
                        if !is_terminal_run(&event.payload["status"]) {
                            continue;
                        }
                        let mut held = held().lock().expect("pr watch");
                        if let Some(commands) = held.agent_ends.get_mut(thread_id.as_str()) {
                            commands.retain(|id, _| finished_items.contains(id));
                            if commands.is_empty() {
                                held.agent_ends.remove(thread_id.as_str());
                            }
                        }
                    }
                    "turn-item.updated" => {
                        let item = &event.payload;
                        let item_id = item["id"].as_str().unwrap_or_default().to_owned();
                        if finished_items.contains(&item_id) {
                            continue;
                        }
                        let closes = match item["type"].as_str() {
                            Some("command_execution") => {
                                let input = item["input"].as_str().unwrap_or_default();
                                shell_commands::is_close_command(input)
                                    .then(|| shell_commands::closed_by(input))
                            }
                            Some("dynamic_tool") => {
                                merged_by_tool(item["toolName"].as_str(), &item["input"])
                            }
                            _ => None,
                        };
                        let Some(closes) = closes else {
                            let mut held = held().lock().expect("pr watch");
                            if let Some(commands) = held.agent_ends.get_mut(thread_id.as_str())
                                && commands.remove(&item_id).is_some()
                                && commands.is_empty()
                            {
                                held.agent_ends.remove(thread_id.as_str());
                            }
                            continue;
                        };
                        held()
                            .lock()
                            .expect("pr watch")
                            .agent_ends
                            .entry(thread_id.clone())
                            .or_default()
                            .insert(item_id.clone(), closes);
                        let status = item["status"].as_str().unwrap_or_default();
                        if crate::orchestration::delivery::work_active(status) {
                            continue;
                        }
                        finished_items.insert(item_id.clone());
                        let failed = status != "completed"
                            || match item["type"].as_str() {
                                Some("command_execution") => {
                                    crate::orchestration::wire::command_indicates_failure(item)
                                }
                                _ => crate::orchestration::wire::compact_dynamic_tool_output(
                                    item.get("output"),
                                    item["toolName"].as_str(),
                                )
                                .is_some_and(|o| o["isError"] == json!(true)),
                            };
                        let done = {
                            let thread_id = thread_id.clone();
                            let item_id = item_id.clone();
                            move || {
                                let mut held = held().lock().expect("pr watch");
                                if let Some(commands) = held.agent_ends.get_mut(&thread_id) {
                                    commands.remove(&item_id);
                                    if commands.is_empty() {
                                        held.agent_ends.remove(&thread_id);
                                    }
                                }
                            }
                        };
                        if failed {
                            done();
                        }
                        let state = state.clone();
                        let thread_id = thread_id.clone();
                        tokio::spawn(async move {
                            read_thread_watches(&state, &thread_id).await;
                            done();
                        });
                    }
                    _ => {}
                }
            }
        }
    });
    let state = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(SWEEP_MS));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut feeds = HashMap::new();
        loop {
            tick.tick().await;
            let watched = pass(&state, None).await;
            follow_changes(&state, watched, &mut feeds);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints_like_t3() {
        let pr = json!({
            "state": "OPEN", "mergeable": "MERGEABLE", "headRefOid": "abc",
            "comments": {"totalCount": 2, "nodes": [{"lastEditedAt": null}, {"lastEditedAt": "2026-01-02T00:00:00Z"}]},
            "reviews": {"totalCount": 1, "nodes": []},
            "reviewThreads": {"totalCount": 3},
            "commits": {"nodes": [{"commit": {"statusCheckRollup": {"contexts": {
                "checkRunCountsByState": [{"state": "SUCCESS", "count": 2}, {"state": "FAILURE", "count": 0}],
                "statusContextCountsByState": []
            }}}}]},
        });
        let print = to_fingerprint(&pr);
        assert_eq!(print.status, "OPEN MERGEABLE abc SUCCESS:2  0");
        assert_eq!(print.remarks, "2 2026-01-02T00:00:00Z 1  3");
    }

    #[test]
    fn a_merge_tool_names_its_pull_request() {
        assert_eq!(
            merged_by_tool(
                Some("mcp__t3-code__pull_request_merge"),
                &json!({"number": 7})
            ),
            Some(Some(std::iter::once(7).collect()))
        );
        assert_eq!(
            merged_by_tool(
                Some("mcp__t3-code__pull_request_merge"),
                &json!({"number": 7, "auto": true})
            ),
            None
        );
    }
}
