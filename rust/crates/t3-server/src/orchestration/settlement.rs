//! `ThreadSettlementServiceV2`: threads settle by themselves. A delegated child settles once its
//! work is done and its parent holds the result; any other thread settles after the configured
//! days without activity, or when a linked pull request it waited on merged or closed. A full
//! sweep runs at start and every minute; events that can end a thread's work sweep that thread.
//! A settled thread's terminals close and its project's settle script runs.
//! A thread without links settles by its branch's pull request (`settle_lookup`).

use std::collections::BTreeSet;
use std::sync::OnceLock;

use rusqlite::Connection;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::{settle_lookup, settle_scripts, str_field};
use crate::SharedState;
use crate::time::{format_iso, now_ms, parse_iso};

const DAY_MS: i64 = 24 * 60 * 60 * 1_000;
/// `Orchestrator.QUEUED_TURN_START_GRACE_MS`.
pub const QUEUED_TURN_START_GRACE_MS: i64 = 2 * 60 * 1_000;
const LOOKUPS_AT_ONCE: usize = 8;
const DEFAULT_AUTO_SETTLE_AFTER_DAYS: i64 = 7;
const TERMINAL_RUN_STATUSES: [&str; 5] = [
    "completed",
    "interrupted",
    "failed",
    "cancelled",
    "rolled_back",
];

/// One `ProjectionSettlementCandidate`: the thread and the reads the decision needs.
struct Candidate {
    thread: Value,
    status: String,
    latest_run_id: Option<String>,
    latest_run_requested_at: Option<i64>,
    latest_run_started_at: Option<i64>,
    latest_run_completed_at: Option<i64>,
    latest_user_message_at: Option<i64>,
    latest_resuming_message_at: Option<i64>,
    pending_background_tasks: Vec<Value>,
}

const IDLE_COMPACTION: &str = "(
    m.role = 'user'
    AND lower(trim(json_extract(m.payload_json, '$.text'),
      char(9, 10, 11, 12, 13, 32, 160, 5760, 8192, 8193, 8194, 8195,
        8196, 8197, 8198, 8199, 8200, 8201, 8202, 8232, 8233, 8239, 8287, 12288, 65279)
    )) = '/compact'
    AND coalesce(json_array_length(m.payload_json, '$.attachments'), 0) = 0
    AND (
      json_extract(m.payload_json, '$.idleCompaction') IS NOT NULL
      OR (
        json_extract(m.payload_json, '$.createdBy') = 'agent'
        AND json_extract(m.payload_json, '$.creationSource') = 'server'
      )
    )
  )";

fn silent_shell_run(alias: &str) -> String {
    format!(
        "({alias}.status <> 'failed'
        AND EXISTS (
          SELECT 1 FROM orchestration_v2_projection_messages m
          WHERE m.message_id = json_extract({alias}.payload_json, '$.userMessageId')
            AND {IDLE_COMPACTION}
        ) AND NOT EXISTS (
          SELECT 1 FROM orchestration_v2_projection_turn_items compaction
          WHERE compaction.thread_id = {alias}.thread_id AND compaction.run_id = {alias}.run_id
            AND compaction.type = 'compaction' AND compaction.status = 'failed'
        ))"
    )
}

/// `ProjectionStore.getSettlementCandidates` without its pending background work.
fn candidate_rows(
    connection: &Connection,
    thread_id: Option<&str>,
) -> rusqlite::Result<Vec<Candidate>> {
    let latest_silent = silent_shell_run("latest");
    let later_silent = silent_shell_run("later");
    let only = if thread_id.is_some() {
        " AND t.thread_id = ?1"
    } else {
        ""
    };
    let sql = format!(
        "SELECT t.thread_id, t.payload_json, r.run_id, r.status, r.requested_at,
           json_extract(r.payload_json, '$.startedAt'), r.completed_at,
           (SELECT m.updated_at FROM orchestration_v2_projection_messages m
             WHERE m.thread_id = t.thread_id AND m.role = 'user' AND NOT {IDLE_COMPACTION}
             ORDER BY m.updated_at DESC, m.message_id DESC LIMIT 1),
           (SELECT m.updated_at FROM orchestration_v2_projection_messages m
             WHERE m.thread_id = t.thread_id AND m.role = 'user' AND NOT {IDLE_COMPACTION}
               AND (json_extract(m.payload_json, '$.createdBy') = 'user'
                 OR (json_extract(m.payload_json, '$.createdBy') = 'agent'
                   AND json_extract(m.payload_json, '$.creationSource') = 'mcp'))
             ORDER BY m.updated_at DESC, m.message_id DESC LIMIT 1)
         FROM orchestration_v2_projection_threads t
         LEFT JOIN orchestration_v2_projection_runs r ON r.run_id = (
           SELECT latest.run_id FROM orchestration_v2_projection_runs latest
           WHERE latest.thread_id = t.thread_id AND NOT {latest_silent}
           ORDER BY latest.ordinal DESC, latest.run_id DESC LIMIT 1
         )
         WHERE t.deleted_at IS NULL{only}
           AND json_extract(t.payload_json, '$.archivedAt') IS NULL
           AND json_extract(t.payload_json, '$.settledOverride') IS NULL
           AND json_extract(t.payload_json, '$.pinnedAt') IS NULL
           AND json_extract(t.payload_json, '$.autoSettleDisabledAt') IS NULL
           AND (
             json_extract(t.payload_json, '$.lineage.relationshipToParent') IS NOT 'subagent'
             OR NOT EXISTS (
               SELECT 1 FROM orchestration_v2_projection_threads parent
               WHERE parent.thread_id = json_extract(t.payload_json, '$.lineage.parentThreadId')
                 AND parent.deleted_at IS NULL
                 AND json_extract(parent.payload_json, '$.archivedAt') IS NULL
                 AND json_extract(parent.payload_json, '$.settledOverride') IS NOT 'settled'
             )
             OR (
               (
                 r.status IN ('completed', 'interrupted', 'failed', 'cancelled', 'rolled_back')
                 OR (
                   r.run_id IS NULL
                   AND EXISTS (
                     SELECT 1 FROM orchestration_v2_projection_subagents task
                     WHERE task.child_thread_id = t.thread_id
                   )
                 )
               )
               AND NOT EXISTS (
                 SELECT 1 FROM orchestration_v2_projection_subagents task
                 WHERE task.child_thread_id = t.thread_id
                   AND (
                     task.status NOT IN ('completed', 'failed', 'cancelled', 'interrupted')
                     OR task.completion_delivery_state IN ('pending', 'claimed')
                   )
               )
             )
           )
           AND NOT EXISTS (
             SELECT 1 FROM orchestration_v2_projection_runs active
             WHERE active.thread_id = t.thread_id
               AND active.status IN ('preparing', 'starting', 'running', 'waiting')
           )
           AND NOT EXISTS (
             SELECT 1 FROM orchestration_v2_projection_runtime_requests request
             WHERE request.thread_id = t.thread_id AND request.status = 'pending'
           )
           AND NOT EXISTS (
             SELECT 1 FROM orchestration_v2_projection_turn_items link
             WHERE link.thread_id = t.thread_id
               AND link.type = 'link_request' AND link.status = 'waiting'
               AND NOT EXISTS (
                 SELECT 1 FROM orchestration_v2_projection_runs later
                 WHERE later.thread_id = t.thread_id AND later.status = 'completed'
                   AND later.requested_at > COALESCE(
                     json_extract(link.payload_json, '$.startedAt'), link.updated_at
                   )
                   AND NOT {later_silent}
               )
               AND NOT EXISTS (
                 SELECT 1 FROM orchestration_v2_projection_messages m
                 WHERE m.thread_id = t.thread_id AND m.role = 'user'
                   AND json_extract(m.payload_json, '$.createdBy') = 'user'
                   AND json_extract(m.payload_json, '$.scheduledTaskId') IS NULL
                   AND NOT {IDLE_COMPACTION}
                   AND m.updated_at > COALESCE(
                     json_extract(link.payload_json, '$.startedAt'), link.updated_at
                   )
               )
           )
         ORDER BY t.updated_at ASC, t.thread_id ASC"
    );
    let mut statement = connection.prepare(&sql)?;
    let map = |row: &rusqlite::Row<'_>| -> rusqlite::Result<Candidate> {
        let payload: String = row.get(1)?;
        let at = |index: usize| -> rusqlite::Result<Option<i64>> {
            Ok(row
                .get::<_, Option<String>>(index)?
                .and_then(|text| parse_iso(&text)))
        };
        Ok(Candidate {
            thread: serde_json::from_str(&payload).unwrap_or(Value::Null),
            status: row
                .get::<_, Option<String>>(3)?
                .unwrap_or_else(|| "idle".into()),
            latest_run_id: row.get(2)?,
            latest_run_requested_at: at(4)?,
            latest_run_started_at: at(5)?,
            latest_run_completed_at: at(6)?,
            latest_user_message_at: at(7)?,
            latest_resuming_message_at: at(8)?,
            pending_background_tasks: Vec::new(),
        })
    };
    match thread_id {
        Some(id) => statement.query_map([id], map)?.collect(),
        None => statement.query_map([], map)?.collect(),
    }
}

fn ms(value: &Value, key: &str) -> Option<i64> {
    str_field(value, key).and_then(parse_iso)
}

fn latest(values: &[Option<i64>]) -> Option<i64> {
    values.iter().flatten().copied().max()
}

/// `isDelegatedAppThread`.
fn is_delegated(thread: &Value) -> bool {
    thread["lineage"]["relationshipToParent"] == "subagent"
        || thread.get("delegatedFrom").is_some_and(|d| !d.is_null())
}

fn guest_messages_pending(thread: &Value) -> usize {
    thread["guestShare"]["messages"]
        .as_array()
        .map(|messages| {
            messages
                .iter()
                .filter(|message| message["status"] == "pending")
                .count()
        })
        .unwrap_or(0)
}

/// `threadHasQueuedTurnStart`.
fn has_queued_turn_start(candidate: &Candidate, now: i64) -> bool {
    let Some(message_at) = candidate.latest_user_message_at else {
        return false;
    };
    if candidate.status == "failed" || (now - message_at).abs() > QUEUED_TURN_START_GRACE_MS {
        return false;
    }
    if candidate.latest_run_id.is_none() {
        return true;
    }
    [
        candidate.latest_run_requested_at,
        candidate.latest_run_started_at,
        candidate.latest_run_completed_at,
    ]
    .iter()
    .all(|value| value.is_none_or(|at| at < message_at))
}

/// `isAutoSettlementCandidate` (the store already left out active, waiting and pinned threads).
fn is_candidate(candidate: &Candidate, now: i64) -> bool {
    if guest_messages_pending(&candidate.thread) > 0 {
        return false;
    }
    let holds = candidate.pending_background_tasks.iter().any(|task| {
        task["awaited"] == true
            || matches!(
                str_field(task, "kind"),
                Some("subagent" | "background_task")
            )
    });
    let watches = candidate.pending_background_tasks.iter().any(|task| {
        str_field(task, "taskId").is_some_and(|id| id.starts_with("pull-request-watch:"))
    });
    !holds && !watches && !has_queued_turn_start(candidate, now)
}

/// `ProjectionStore.isSnoozed` for a candidate (no pending request).
fn is_snoozed(candidate: &Candidate, now: i64) -> bool {
    let thread = &candidate.thread;
    let Some(until) = ms(thread, "snoozedUntil") else {
        return false;
    };
    if until <= now || guest_messages_pending(thread) > 0 {
        return false;
    }
    let snoozed_at = ms(thread, "snoozedAt");
    let woke_on_error = candidate.status == "failed"
        && snoozed_at.is_none_or(|at| candidate.latest_run_completed_at.is_some_and(|c| c > at));
    !woke_on_error
}

struct SettleSettings {
    after_days: Option<i64>,
    on_merge: bool,
    keep_pull_requests: bool,
}

/// The auto-settle settings with a project's overrides (`resolveProjectSettings`).
fn settle_settings(settings: &serde_json::Map<String, Value>, project_id: &str) -> SettleSettings {
    let overrides = settings
        .get("projectSettingsOverrides")
        .and_then(|o| o.get(project_id));
    let pick = |key: &str| -> Option<&Value> {
        overrides
            .and_then(|o| o.get(key))
            .or_else(|| settings.get(key))
    };
    SettleSettings {
        after_days: match pick("sidebarAutoSettleAfterDays") {
            None => Some(DEFAULT_AUTO_SETTLE_AFTER_DAYS),
            Some(value) => value.as_i64(),
        },
        on_merge: pick("sidebarAutoSettleOnMerge").is_none_or(|v| v != &json!(false)),
        keep_pull_requests: pick("sidebarAutoSettleKeepPullRequests") == Some(&json!(true)),
    }
}

fn auto_settlement_configured(settings: &serde_json::Map<String, Value>) -> bool {
    let global = settle_settings(settings, "");
    if global.on_merge || global.after_days.is_some() {
        return true;
    }
    settings
        .get("projectSettingsOverrides")
        .and_then(Value::as_object)
        .is_some_and(|entries| {
            entries.values().any(|entry| {
                entry["sidebarAutoSettleOnMerge"] == true
                    || entry
                        .get("sidebarAutoSettleAfterDays")
                        .is_some_and(|d| !d.is_null())
            })
        })
}

/// Visible pull request links that record an outcome this thread waited on.
fn settlement_links(thread: &Value) -> Vec<&Value> {
    let terminal_at = |link: &Value| -> f64 {
        let snapshot = &link["snapshot"];
        let key = if snapshot["state"] == "merged" {
            "mergedAt"
        } else {
            "closedAt"
        };
        ms(snapshot, key).map_or(f64::NEG_INFINITY, |at| at as f64)
    };
    thread["pullRequests"]
        .as_array()
        .map(|links| {
            links
                .iter()
                .filter(|link| link["source"] != "stack-dismissed")
                .filter(|link| {
                    let snapshot = &link["snapshot"];
                    if snapshot.is_null() || snapshot["state"] == "open" {
                        return true;
                    }
                    ms(link, "linkedAt").is_none_or(|linked| terminal_at(link) >= linked as f64)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn activity_at(candidate: &Candidate) -> i64 {
    latest(&[
        candidate.latest_user_message_at,
        candidate.latest_run_requested_at,
        candidate.latest_run_started_at,
        candidate.latest_run_completed_at,
    ])
    .or_else(|| ms(&candidate.thread, "createdAt"))
    .unwrap_or_default()
}

/// `resolveAutoSettlementAt`. `found` is what a host lookup gave, for a thread without links.
fn auto_settlement_at(
    candidate: &Candidate,
    now: i64,
    settings: &SettleSettings,
    found: Option<&Value>,
) -> Option<i64> {
    let thread = &candidate.thread;
    let links = settlement_links(thread);
    if links.iter().any(|link| link["snapshot"].is_null()) {
        return None;
    }
    let has_open_link = links.iter().any(|link| link["snapshot"]["state"] == "open");
    let terminal_at = |link: &Value| {
        let snapshot = &link["snapshot"];
        let key = if snapshot["state"] == "merged" {
            "mergedAt"
        } else {
            "closedAt"
        };
        ms(snapshot, key)
    };
    let pull_request = if has_open_link {
        None
    } else {
        links
            .iter()
            .copied()
            .reduce(|current, candidate| {
                if terminal_at(candidate).unwrap_or(i64::MIN)
                    > terminal_at(current).unwrap_or(i64::MIN)
                {
                    candidate
                } else {
                    current
                }
            })
            .map(|link| &link["snapshot"])
            .or(found)
    };
    if !is_candidate(candidate, now) {
        return None;
    }
    let activity_at = activity_at(candidate);
    if let Some(snapshot) = pull_request {
        let state = str_field(snapshot, "state");
        let settles = (state == Some("closed") || (state == Some("merged") && settings.on_merge))
            && {
                let key = if state == Some("merged") {
                    "mergedAt"
                } else {
                    "closedAt"
                };
                let anchor = latest(&[
                    ms(thread, "createdAt"),
                    candidate.latest_resuming_message_at,
                ]);
                match (ms(snapshot, key), anchor) {
                    (Some(at), Some(anchor)) => at >= anchor,
                    _ => false,
                }
            };
        if settles {
            return Some(activity_at);
        }
    }
    if is_snoozed(candidate, now) {
        return None;
    }
    let has_pull_request = has_open_link
        || pull_request.is_some()
        || thread
            .get("linkedPullRequest")
            .is_some_and(|p| !p.is_null())
        || thread
            .get("branchPullRequest")
            .is_some_and(|p| !p.is_null());
    if settings.keep_pull_requests && has_pull_request {
        return None;
    }
    let days = settings.after_days?;
    let timer_wake = ms(thread, "snoozedUntil").filter(|until| *until <= now);
    let inactivity_at = latest(&[
        Some(activity_at),
        ms(thread, "lastSnoozeWakeAt"),
        timer_wake,
    ])
    .unwrap_or(activity_at);
    (inactivity_at < now - days * DAY_MS).then_some(inactivity_at)
}

async fn dispatch_settle(state: &SharedState, thread: &Value, settled_at: Option<i64>) {
    let Some(thread_id) = str_field(thread, "id") else {
        return;
    };
    if crate::terminal::manager::get()
        .has_active_subprocess(thread_id)
        .await
    {
        return;
    }
    let mut command = json!({
        "type": "thread.auto-settle",
        "commandId": format!("server:auto-settle:{thread_id}:{}", uuid::Uuid::new_v4()),
        "threadId": thread_id,
        "snapshotAt": thread["updatedAt"],
    });
    if let Some(at) = settled_at {
        command["settledAt"] = json!(format_iso(at));
    }
    // A thread that changed since the read refuses; a later sweep decides again.
    let _ = state.orchestrator.dispatch_json(command).await;
}

/// `sweep`: settle every candidate (or the one thread) that is done.
async fn sweep(
    state: &SharedState,
    thread_id: Option<String>,
    merge: Option<&settle_lookup::Merge>,
) {
    // A merge and a thread's own events look every branch up at once.
    let is_scheduled = thread_id.is_none() && merge.is_none();
    let settings =
        crate::server_config::read_settings(&state.orchestrator.engine.config.settings_path());
    let enabled = auto_settlement_configured(&settings);
    let Ok(mut candidates) = state
        .read(move |connection| candidate_rows(connection, thread_id.as_deref()))
        .await
    else {
        return;
    };
    for candidate in &mut candidates {
        let id = str_field(&candidate.thread, "id")
            .unwrap_or_default()
            .to_owned();
        if let Ok(Some(shell)) = crate::mcp::tools::access::shell(state, &id).await {
            candidate.pending_background_tasks = shell["pendingBackgroundTasks"]
                .as_array()
                .cloned()
                .unwrap_or_default();
        }
    }
    let now = now_ms();
    let mut open = Vec::new();
    for candidate in candidates {
        let delegated = is_delegated(&candidate.thread);
        if !(enabled || delegated) || !is_candidate(&candidate, now) {
            continue;
        }
        if delegated {
            if !is_snoozed(&candidate, now) {
                dispatch_settle(state, &candidate.thread, None).await;
            }
            continue;
        }
        let project = str_field(&candidate.thread, "projectId").unwrap_or_default();
        let resolved = settle_settings(&settings, project);
        let settled_at = auto_settlement_at(&candidate, now_ms(), &resolved, None);
        let needs_lookup = settle_lookup::needs_one(&candidate.thread);
        // An open pull request that is not linked keeps its thread too.
        let is_deferred = resolved.keep_pull_requests
            && !candidate.thread["branch"].is_null()
            && settle_lookup::has_no_links(&candidate.thread);
        match settled_at {
            Some(at) if !is_deferred => {
                dispatch_settle(state, &candidate.thread, Some(at)).await;
            }
            _ if needs_lookup => open.push((candidate, resolved, settled_at)),
            _ => {}
        }
    }
    if open.is_empty() {
        return;
    }
    let linked = settle_lookup::linked_keys(state).await;
    let threads: Vec<(&Value, i64)> = open
        .iter()
        .map(|(candidate, _, _)| (&candidate.thread, activity_at(candidate)))
        .collect();
    let due = is_scheduled.then(|| settle_lookup::due_branches(&threads));
    for some in open.chunks(LOOKUPS_AT_ONCE) {
        let settle = some.iter().map(|(candidate, resolved, by_age)| {
            let lookup = settle_lookup::Lookup {
                linked: &linked,
                due: due.as_ref(),
                merge,
                is_deferred: by_age.is_some(),
            };
            settle_by_lookup(state, candidate, resolved, *by_age, lookup)
        });
        futures_util::future::join_all(settle).await;
    }
}

/// Settles a thread by its branch's pull request, or by its age when none is open. `by_age` is
/// when it settled, should nothing keep it.
async fn settle_by_lookup(
    state: &SharedState,
    candidate: &Candidate,
    settings: &SettleSettings,
    by_age: Option<i64>,
    lookup: settle_lookup::Lookup<'_>,
) {
    let would_settle =
        |found: &Value| auto_settlement_at(candidate, now_ms(), settings, Some(found)).is_some();
    let found = settle_lookup::find(state, &candidate.thread, lookup, would_settle).await;
    let settled_at = match &found {
        Err(()) => by_age,
        Ok(Some(found)) if by_age.is_none() || found["state"] == "open" => {
            auto_settlement_at(candidate, now_ms(), settings, Some(found))
        }
        Ok(_) => by_age,
    };
    if let Some(at) = settled_at {
        dispatch_settle(state, &candidate.thread, Some(at)).await;
    }
}

/// `processEvent`: which committed events can let a thread settle.
fn sweep_for(kind: &str, payload: &Value) -> Option<bool> {
    let active =
        |status: &Value| matches!(status.as_str(), Some("pending" | "running" | "waiting"));
    match kind {
        "thread.settled" | "thread.archived" | "thread.deleted" => Some(true),
        "thread.pull-request-link-updated"
        | "thread.pull-request-synced"
        | "thread.issue-synced"
        | "provider-session.detached"
        | "run.background-work-cancelled" => Some(false),
        "subagent.updated" => (!active(&payload["status"])).then_some(false),
        "provider-thread.updated" => {
            let holds = payload["pendingBackgroundTasks"]
                .as_array()
                .is_some_and(|tasks| {
                    tasks.iter().any(|task| {
                        task["awaited"] == true
                            || matches!(
                                str_field(task, "kind"),
                                Some("subagent" | "background_task")
                            )
                    })
                });
            (!holds).then_some(false)
        }
        "turn-item.updated" => (matches!(
            str_field(payload, "type"),
            Some("command_execution" | "dynamic_tool" | "subagent")
        ) && !active(&payload["status"]))
        .then_some(false),
        "provider-session.updated" => {
            (!matches!(str_field(payload, "status"), Some("starting" | "running"))).then_some(false)
        }
        "run.updated" => str_field(payload, "status")
            .is_some_and(|status| TERMINAL_RUN_STATUSES.contains(&status))
            .then_some(false),
        _ => None,
    }
}

/// Whether the agent merged or closed a pull request with its host's CLI.
fn ends_by_shell(kind: &str, item: &Value) -> bool {
    kind == "turn-item.updated"
        && item["type"] == "command_execution"
        && item["status"] == "completed"
        && crate::forge::shell_commands::is_close_command(
            item["input"].as_str().unwrap_or_default(),
        )
}

enum Request {
    Full,
    Thread(String),
    Merged(settle_lookup::Merge),
}

static REQUESTS: OnceLock<mpsc::UnboundedSender<Request>> = OnceLock::new();

/// After a merge here: threads without a link settle through their branch's lookup.
pub(crate) fn sweep_after_merge(merge: settle_lookup::Merge) {
    settle_lookup::pause_quiet_reads();
    if let Some(requests) = REQUESTS.get() {
        let _ = requests.send(Request::Merged(merge));
    }
}

/// `autoSettlementSettingsKey`.
fn settings_key(settings: &serde_json::Map<String, Value>) -> Vec<Value> {
    let keys = [
        "sidebarAutoSettleOnMerge",
        "sidebarAutoSettleAfterDays",
        "sidebarAutoSettleKeepPullRequests",
    ];
    let of = |entry: &serde_json::Map<String, Value>| json!(keys.map(|key| entry.get(key)));
    let mut key = vec![of(settings)];
    if let Some(projects) = settings
        .get("projectSettingsOverrides")
        .and_then(Value::as_object)
    {
        let set = projects.iter().filter_map(|(id, entry)| {
            let entry = entry.as_object()?;
            keys.iter()
                .any(|key| entry.contains_key(*key))
                .then(|| json!([id, of(entry)]))
        });
        key.extend(set);
    }
    key
}

/// Starts the sweeps: a full one now and every minute, and one per thread whose events may have
/// ended its work. Sweeps run one at a time; queued requests coalesce.
pub fn start(state: &SharedState) {
    let (sender, mut receiver) = mpsc::unbounded_channel::<Request>();
    let worker_state = state.clone();
    tokio::spawn(async move {
        while let Some(first) = receiver.recv().await {
            let mut full = false;
            let mut threads = BTreeSet::new();
            let mut merges = Vec::new();
            let mut next = Some(first);
            while let Some(request) = next {
                match request {
                    Request::Full => full = true,
                    Request::Thread(thread) => {
                        threads.insert(thread);
                    }
                    Request::Merged(merge) => merges.push(merge),
                }
                next = receiver.try_recv().ok();
            }
            for merge in &merges {
                sweep(&worker_state, None, Some(merge)).await;
            }
            if full {
                sweep(&worker_state, None, None).await;
            } else if merges.is_empty() {
                for thread in threads {
                    sweep(&worker_state, Some(thread), None).await;
                }
            }
        }
    });
    let _ = REQUESTS.set(sender.clone());
    let ticker = sender.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
        loop {
            tick.tick().await;
            if ticker.send(Request::Full).is_err() {
                return;
            }
        }
    });
    let requests = sender.clone();
    let mut changes = state.host.settings.subscribe();
    let mut last = settings_key(&crate::server_config::read_settings(
        &state.orchestrator.engine.config.settings_path(),
    ));
    let changed = state.clone();
    tokio::spawn(async move {
        use tokio::sync::broadcast::error::RecvError;
        while !matches!(changes.recv().await, Err(RecvError::Closed)) {
            let key = settings_key(&crate::server_config::read_settings(
                &changed.orchestrator.engine.config.settings_path(),
            ));
            if key != last {
                last = key;
                if requests.send(Request::Full).is_err() {
                    return;
                }
            }
        }
    });
    let (settled, mut to_clean) = mpsc::unbounded_channel::<Option<String>>();
    let cleaned = state.clone();
    tokio::spawn(async move {
        // Settlements whose script had not started before the last stop.
        settle_scripts::run_queued(&cleaned).await;
        while let Some(thread) = to_clean.recv().await {
            match thread {
                Some(thread) => settle_scripts::clean_up(&cleaned, &thread).await,
                None => settle_scripts::run_queued(&cleaned).await,
            }
        }
    });
    let mut published = state.orchestrator.engine.subscribe();
    tokio::spawn(async move {
        loop {
            match published.recv().await {
                Ok(message) => {
                    if let super::engine::Published::Thread { thread_id, events } = message.as_ref()
                    {
                        let mut full = false;
                        let mut one = false;
                        for stored in events {
                            if ends_by_shell(stored.event.kind, &stored.event.payload) {
                                settle_lookup::note_shell_close(thread_id);
                            }
                            if stored.event.kind == "thread.settled" {
                                let _ = settled.send(Some(thread_id.clone()));
                            }
                            match sweep_for(stored.event.kind, &stored.event.payload) {
                                Some(true) => full = true,
                                Some(false) => one = true,
                                None => {}
                            }
                        }
                        let request = if full {
                            Some(Request::Full)
                        } else {
                            one.then(|| Request::Thread(thread_id.clone()))
                        };
                        if let Some(request) = request
                            && sender.send(request).is_err()
                        {
                            return;
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    let _ = settled.send(None);
                    if sender.send(Request::Full).is_err() {
                        return;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(thread: Value) -> Candidate {
        Candidate {
            thread,
            status: "completed".into(),
            latest_run_id: Some("run".into()),
            latest_run_requested_at: Some(0),
            latest_run_started_at: Some(0),
            latest_run_completed_at: Some(1_000),
            latest_user_message_at: Some(0),
            latest_resuming_message_at: Some(0),
            pending_background_tasks: Vec::new(),
        }
    }

    #[test]
    fn settles_after_the_configured_days_unless_snoozed_or_holding_work() {
        let settings = SettleSettings {
            after_days: Some(7),
            on_merge: true,
            keep_pull_requests: false,
        };
        let now = 8 * DAY_MS;
        let thread = json!({"createdAt": format_iso(0), "pullRequests": []});
        assert_eq!(
            auto_settlement_at(&candidate(thread.clone()), now, &settings, None),
            Some(1_000)
        );
        assert_eq!(
            auto_settlement_at(&candidate(thread.clone()), 3 * DAY_MS, &settings, None),
            None
        );
        let mut snoozed = thread.clone();
        snoozed["snoozedUntil"] = json!(format_iso(9 * DAY_MS));
        assert_eq!(
            auto_settlement_at(&candidate(snoozed), now, &settings, None),
            None
        );
        let mut busy = candidate(thread);
        busy.pending_background_tasks = vec![json!({"taskId": "t", "kind": "subagent"})];
        assert_eq!(auto_settlement_at(&busy, now, &settings, None), None);
    }

    #[test]
    fn a_merged_link_settles_at_the_last_activity() {
        let settings = SettleSettings {
            after_days: None,
            on_merge: true,
            keep_pull_requests: false,
        };
        let thread = json!({
            "createdAt": format_iso(0),
            "pullRequests": [{"linkedAt": format_iso(10), "snapshot": {"state": "merged", "mergedAt": format_iso(500)}}],
        });
        assert_eq!(
            auto_settlement_at(&candidate(thread), 2_000, &settings, None),
            Some(1_000)
        );
    }
}
