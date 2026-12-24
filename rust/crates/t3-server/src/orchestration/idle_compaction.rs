//! `IdleCompactionService` / `idleCompactionWindow`: sends `/compact` to an idle Claude thread
//! shortly before its prompt cache expires, or right away when its scheduled task fires again
//! after expiry. Timers live in memory, so a restart skips compactions still waiting.

use std::collections::HashMap;
use std::time::Duration;

use rusqlite::Connection;
use serde_json::{Map, Value, json};
use tokio::sync::broadcast::error::RecvError;

use super::delegation::payloads;
use super::engine::{Published, Refusal};
use super::mutations::{is_active_run, load_thread, runs};
use super::sink::Event;
use super::sink::read_payload;
use super::{date_ms, str_field};
use crate::SharedState;
use crate::host::settings_patch::resolve_idle_compaction;
use crate::time::{now_iso, now_ms};

/// `COMPACTION_SUGGESTION_MIN_TOKENS`: below it a cold re-read is cheap, so compacting mostly
/// loses context.
const MIN_CONTEXT_TOKENS: f64 = 200_000.0;

/// Enough for the session to resume and send the compaction while the cache is still warm.
const LEAD_MS: i64 = 2 * 60_000;

const TEXT: &str = "/compact";

const BEFORE_EXPIRY: &str = "beforeCacheExpires";

fn sql(error: rusqlite::Error) -> Refusal {
    Refusal(error.to_string())
}

pub fn start(state: &SharedState) {
    let state = state.clone();
    let mut published = state.orchestrator.engine.subscribe();
    tokio::spawn(async move {
        // Keyed by thread: a newer completed run replaces the waiting timer.
        let mut timers: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
        loop {
            let commit = match published.recv().await {
                Ok(commit) => commit,
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return,
            };
            let Published::Thread { events, .. } = &*commit else {
                continue;
            };
            for stored in events {
                let event = &stored.event;
                if event.kind != "run.updated" || event.payload["status"] != "completed" {
                    continue;
                }
                timers.retain(|_, timer| !timer.is_finished());
                let run = event.payload.clone();
                let (state, thread_id) = (state.clone(), event.thread_id.clone());
                let timer = tokio::spawn(async move {
                    if let Err(error) = compact_when_due(&state, &thread_id, run).await {
                        eprintln!("idle compaction skipped: thread={thread_id} {error}");
                    }
                });
                if let Some(replaced) = timers.insert(event.thread_id.clone(), timer) {
                    replaced.abort();
                }
            }
        }
    });
}

fn is_claude(settings: &Map<String, Value>, instance_id: &str) -> bool {
    settings
        .get("providerInstances")
        .and_then(|instances| instances.get(instance_id))
        .map_or(instance_id == "claudeAgent", |instance| {
            instance["driver"] == "claudeAgent"
        })
}

/// The mode for the thread's selected instance; `None` when that is off or cannot run.
fn mode(settings: &Map<String, Value>, thread: &Value) -> Option<Value> {
    let instance_id = str_field(thread, "providerInstanceId")?;
    let mode = resolve_idle_compaction(settings, instance_id);
    let enabled = crate::server_config::project_instance_enabled(
        settings,
        str_field(thread, "projectId"),
        instance_id,
    );
    (mode != "off" && enabled).then_some(mode)
}

/// When the scheduled task that sent this run fires again in the same session.
async fn next_scheduled_run(
    state: &SharedState,
    thread_id: &str,
    message_id: &str,
) -> Result<Option<i64>, String> {
    let id = message_id.to_owned();
    let message = state.orchestrator.engine.read(move |connection| {
        read_payload(
            connection,
            "orchestration_v2_projection_messages",
            "message_id",
            &id,
        )
    });
    let message = message.await.map_err(|error| error.to_string())?;
    let Some(task_id) = message
        .as_ref()
        .filter(|message| message["threadId"] == thread_id)
        .and_then(|message| str_field(message, "scheduledTaskId"))
    else {
        return Ok(None);
    };
    let task = crate::scheduled_tasks::find_settled(state, task_id)
        .await
        .map_err(|error| error.message)?;
    Ok(task
        .filter(|task| {
            task["enabled"] == true
                && task["threadId"] == thread_id
                && crate::scheduled_tasks::thread_mode(task) == "continue"
        })
        .and_then(|task| date_ms(&task, "nextRunAt")))
}

async fn compact_when_due(
    state: &SharedState,
    thread_id: &str,
    mut run: Value,
) -> Result<(), String> {
    let orchestrator = &state.orchestrator;
    let engine = &orchestrator.engine;
    // Loops after the wait or a retarget: the thread may have moved on.
    loop {
        let settings = orchestrator.settings();
        let id = thread_id.to_owned();
        let thread = engine
            .read(move |connection| Ok(load_thread(connection, &id)))
            .await
            .map_err(|error| error.to_string())?
            .map_err(|refusal| refusal.0)?;
        let instance_id = str_field(&thread, "providerInstanceId").unwrap_or_default();
        let Some(first_mode) =
            mode(&settings, &thread).filter(|_| is_claude(&settings, instance_id))
        else {
            return Ok(());
        };
        let message_id = str_field(&run, "userMessageId").unwrap_or_default();
        let next_run = next_scheduled_run(state, thread_id, message_id).await?;
        if first_mode != BEFORE_EXPIRY && next_run.is_none() {
            return Ok(());
        }
        let id = thread_id.to_owned();
        let found = engine
            .read(move |connection| Ok(read_state(connection, &id, now_ms())))
            .await
            .map_err(|error| error.to_string())?
            .map_err(|refusal| refusal.0)?;
        let Some(mode) = mode(&settings, &found.thread)
            .filter(|mode| mode == BEFORE_EXPIRY || next_run.is_some())
        else {
            return Ok(());
        };
        // A late update for an earlier run replaced the latest run's timer, so take it over.
        if let Some(latest) = &found.latest_run
            && latest["status"] == "completed"
            && latest["id"] != run["id"]
        {
            run = latest.clone();
            continue;
        }
        let now = now_ms();
        let Some(end) = found.cache_expires_at else {
            return Ok(());
        };
        // The next scheduled run would miss the cache, so compact while it is warm.
        let compact_now = next_run.is_some_and(|next| next > end);
        if !compact_now && mode != BEFORE_EXPIRY {
            return Ok(());
        }
        // Dispatch treats the run as busy until its turn-end capture commits, and that commit
        // reports the run again, with its checkpoint, before the capture effect settles.
        let captured = found
            .latest_run
            .as_ref()
            .is_some_and(|run| !run["checkpointId"].is_null());
        if compact_now && !captured && found.capturing {
            return Ok(());
        }
        let wait = end - LEAD_MS - now;
        if !compact_now && wait > 0 {
            tokio::time::sleep(Duration::from_millis(wait.unsigned_abs())).await;
            continue;
        }
        let run_id = str_field(&run, "id").unwrap_or_default();
        let command = json!({
            "type": "message.dispatch",
            // One compaction per completed run, even across duplicate events.
            "commandId": format!("server:idle-compact:{thread_id}:{run_id}"),
            "messageId": format!("idle-compact:{thread_id}:{run_id}"),
            "threadId": thread_id,
            "text": TEXT,
            "attachments": [],
            "createdBy": "agent",
            "creationSource": "server",
            "idleCompaction": BEFORE_EXPIRY,
            "dispatchMode": {"type": "start_immediately"},
        });
        // A newer run replaces this timer, which must not cut a dispatch in half.
        let orchestrator = orchestrator.clone();
        return tokio::spawn(async move { orchestrator.dispatch_server_json(command).await })
            .await
            .map_err(|error| error.to_string())?
            .map(|_| ())
            .map_err(|error| error.to_string());
    }
}

struct Idle {
    thread: Value,
    latest_run: Option<Value>,
    /// When the prompt cache of Claude's last request expires; `None` when the thread should not
    /// compact.
    cache_expires_at: Option<i64>,
    capturing: bool,
}

fn read_state(connection: &Connection, thread_id: &str, now: i64) -> Result<Idle, Refusal> {
    let thread = load_thread(connection, thread_id)?;
    let runs = runs(connection, thread_id)?;
    // A removed or steered queued message leaves a cancelled run that never started.
    let latest_run = runs
        .iter()
        .filter(|run| run["status"] != "cancelled" || !run["startedAt"].is_null())
        .max_by_key(|run| run["ordinal"].as_i64())
        .cloned();
    let cache_expires_at = match &latest_run {
        Some(latest) => cache_expiry(connection, &thread, &runs, latest, now)?,
        None => None,
    };
    let capturing = connection
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM orchestration_v2_effect_outbox
             WHERE thread_id = ?1 AND status IN ('pending', 'running')
               AND effect_type = 'checkpoint.capture')",
            [thread_id],
            |row| row.get(0),
        )
        .map_err(sql)?;
    Ok(Idle {
        thread,
        latest_run,
        cache_expires_at,
        capturing,
    })
}

/// The end of `idleCompactionWindow`: compacting after it pays a full uncached read.
fn cache_expiry(
    connection: &Connection,
    thread: &Value,
    runs: &[Value],
    latest: &Value,
    now: i64,
) -> Result<Option<i64>, Refusal> {
    let thread_id = str_field(thread, "id").unwrap_or_default();
    let lineage = &thread["lineage"];
    if !thread["deletedAt"].is_null()
        || !thread["archivedAt"].is_null()
        || !thread["settledAt"].is_null()
        || thread["settledOverride"] == "settled"
        || date_ms(thread, "snoozedUntil").is_some_and(|until| until > now)
        || lineage["relationshipToParent"] == "subagent"
        || lineage["sideChat"] == true
        || lineage["workflowStep"] == true
        || latest["status"] != "completed"
        || latest["completedAt"].is_null()
    {
        return Ok(None);
    }
    let message = read_payload(
        connection,
        "orchestration_v2_projection_messages",
        "message_id",
        str_field(latest, "userMessageId").unwrap_or_default(),
    )
    .map_err(sql)?;
    // Never compact a compaction, so one idle spell compacts at most once.
    if message
        .as_ref()
        .and_then(|message| str_field(message, "text"))
        .is_none_or(|text| super::title_prompt::js_trim(text).to_lowercase() == TEXT)
    {
        return Ok(None);
    }
    let asks = connection
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_runtime_requests
             WHERE thread_id = ?1 AND status = 'pending')",
            [thread_id],
            |row| row.get::<_, bool>(0),
        )
        .map_err(sql)?;
    // A pending merge-back belongs to the user's next message.
    if asks || !super::fork_dispatch::pending_merge_backs(connection, thread_id)?.is_empty() {
        return Ok(None);
    }
    let active = str_field(thread, "activeProviderThreadId");
    let provider_threads = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_provider_threads
         WHERE provider_thread_id = ?1",
        active.unwrap_or_default(),
    )?;
    // Background work reports into the next turn; compaction would swallow it. A delegated
    // child's result arrives later as its own message, so it does not count.
    let rolled_back = |item: &Value| {
        runs.iter()
            .any(|run| run["id"] == item["runId"] && run["status"] == "rolled_back")
    };
    let items: Vec<Value> = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_turn_items
         WHERE thread_id = ?1 AND status IN ('pending', 'running', 'waiting')",
        thread_id,
    )?
    .into_iter()
    .filter(|item| item["type"] != "subagent" || item["origin"] != "app_owned")
    .filter(|item| !rolled_back(item))
    .collect();
    let works = !super::shell::derive_pending_background_work(
        str_field(latest, "status"),
        &provider_threads,
        &items,
        active,
        runs.iter().any(is_active_run),
        None,
    )
    .is_empty();
    // The thread's current selection receives the /compact, so it must still be this session.
    let instance = &thread["providerInstanceId"];
    let same_session = provider_threads.first().is_some_and(|provider_thread| {
        provider_thread["driver"] == "claudeAgent"
            && provider_thread["id"] == latest["providerThreadId"]
            && provider_thread["providerInstanceId"] == *instance
            && latest["providerInstanceId"] == *instance
    });
    if works || !same_session {
        return Ok(None);
    }
    let turns = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_provider_turns
         WHERE provider_thread_id = ?1",
        active.unwrap_or_default(),
    )?;
    let usage = turns
        .iter()
        .map(|turn| &turn["tokenUsage"])
        .filter(|usage| !usage.is_null())
        .reduce(|latest, usage| {
            if date_ms(usage, "updatedAt") > date_ms(latest, "updatedAt") {
                usage
            } else {
                latest
            }
        });
    // A request served fully from cache reports no expiry, though it refreshes the cache.
    Ok(usage
        .filter(|usage| usage["usedTokens"].as_f64().unwrap_or(0.0) >= MIN_CONTEXT_TOKENS)
        .and_then(|usage| date_ms(usage, "promptCacheExpiresAt"))
        .filter(|end| now < *end))
}

/// The service checked idleness before its command; a run or a delegated result that landed since
/// makes the thread busy, and that turn refreshes the cache anyway. The event that records it.
pub fn refuse_busy(connection: &Connection, thread_id: &str) -> Result<Option<Event>, Refusal> {
    let thread = load_thread(connection, thread_id)?;
    let mut busy = !thread["archivedAt"].is_null() || !thread["deletedAt"].is_null();
    for run in runs(connection, thread_id)? {
        let completion = &run["delegatedCompletion"];
        let undelivered = || {
            let Some(message_id) = str_field(&completion["delivery"], "messageId")
                .filter(|_| completion["disposition"] == "open")
            else {
                return Ok(false);
            };
            read_payload(
                connection,
                "orchestration_v2_projection_messages",
                "message_id",
                message_id,
            )
            .map(|message| message.is_none_or(|message| message["threadId"] != thread_id))
        };
        busy = busy
            || run["status"] == "queued"
            || is_active_run(&run)
            || undelivered().map_err(sql)?;
    }
    Ok(busy.then(|| {
        Event::new(
            thread_id,
            "thread.metadata-updated",
            &now_iso(),
            super::mutations::canonical_thread(thread),
        )
    }))
}
