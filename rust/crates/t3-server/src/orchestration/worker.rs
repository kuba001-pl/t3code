//! The effect worker (`apps/server/src/orchestration-v2/EffectWorker.ts`, `EffectOutbox.ts`):
//! claims outbox rows one thread lane at a time, runs them, and records the outcome.

use std::sync::Arc;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use super::engine::{OwnedCommand, Plan, Refusal, require};
use super::runtime::Orchestrator;
use super::sink::Event;
use super::{ids, parse_payload, str_field};
use crate::time::now_iso;

/// Effects tied to a live provider process; after a restart they are retired, not replayed.
const PROCESS_BOUND: &[&str] = &[
    "provider-session.apply-model-selection",
    "provider-session.apply-thread-title",
    "provider-turn.start",
    "provider-turn.interrupt",
    "provider-turn.steer",
    "provider-turn.restart",
    "runtime-request.respond",
];

const LEASE_MS: i64 = 60_000;

struct Claimed {
    effect_id: String,
    command_id: String,
    thread_id: String,
    effect_type: String,
    payload: Value,
}

/// Claims the next runnable effect. A thread's effects run one at a time, oldest first.
fn claim(connection: &Connection, owner: &str) -> rusqlite::Result<Option<Claimed>> {
    let now = now_iso();
    let lease = crate::time::format_iso(crate::time::now_ms() + LEASE_MS);
    connection
        .query_row(
            "UPDATE orchestration_v2_effect_outbox
             SET status = 'running', attempt_count = attempt_count + 1, lease_owner = ?1,
               lease_expires_at = ?2, updated_at = ?3
             WHERE effect_id = (
               SELECT e.effect_id FROM orchestration_v2_effect_outbox e
               WHERE e.status = 'pending' AND e.available_at <= ?3
                 AND NOT EXISTS (
                   SELECT 1 FROM orchestration_v2_effect_outbox o
                   WHERE o.thread_id = e.thread_id
                     AND (o.status = 'running' OR (o.status = 'pending' AND o.rowid < e.rowid)))
               ORDER BY e.available_at, e.created_at, e.effect_id LIMIT 1)
             RETURNING effect_id, command_id, thread_id, effect_type, payload_json",
            params![owner, lease, now],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            },
        )
        .optional()?
        .map(|(effect_id, command_id, thread_id, effect_type, payload)| {
            Ok(Claimed {
                effect_id,
                command_id,
                thread_id,
                effect_type,
                payload: parse_payload(&payload)?,
            })
        })
        .transpose()
}

fn settle(connection: &Connection, effect_id: &str, error: Option<&str>) -> rusqlite::Result<()> {
    let now = now_iso();
    connection.execute(
        "UPDATE orchestration_v2_effect_outbox
         SET status = ?2, updated_at = ?3, completed_at = ?3, lease_owner = NULL,
           lease_expires_at = NULL, last_error = ?4
         WHERE effect_id = ?1",
        params![
            effect_id,
            if error.is_some() {
                "failed"
            } else {
                "succeeded"
            },
            now,
            error
        ],
    )?;
    Ok(())
}

/// `reconcileAfterProcessLoss`: effects bound to the old process are retired; replay-safe ones
/// that were mid-run go back to pending.
pub fn recover(connection: &Connection) -> rusqlite::Result<()> {
    let now = now_iso();
    let bound = PROCESS_BOUND
        .iter()
        .map(|t| format!("'{t}'"))
        .collect::<Vec<_>>()
        .join(", ");
    connection.execute(
        &format!(
            "UPDATE orchestration_v2_effect_outbox
             SET status = 'cancelled', updated_at = ?1, completed_at = ?1, lease_owner = NULL,
               lease_expires_at = NULL, last_error = 'Retired after the server restarted.'
             WHERE status IN ('pending', 'running') AND effect_type IN ({bound})"
        ),
        [&now],
    )?;
    connection.execute(
        "UPDATE orchestration_v2_effect_outbox
         SET status = 'pending', updated_at = ?1, lease_owner = NULL, lease_expires_at = NULL
         WHERE status = 'running'",
        [&now],
    )?;
    Ok(())
}

/// `ProviderRuntimeRecoveryService` at startup, reduced to what this server starts: runs the
/// previous process left mid-flight are cancelled with their open work, their pending requests
/// expire, live sessions are recorded as stopped, and each run says why it ended.
pub fn orphaned_run_events(connection: &Connection) -> rusqlite::Result<Vec<Event>> {
    let now = now_iso();
    let payloads = |sql: &str, key: &str| -> rusqlite::Result<Vec<Value>> {
        let mut statement = connection.prepare(sql)?;
        let rows = statement.query_map([key], |row| row.get::<_, String>(0))?;
        rows.map(|text| parse_payload(&text?)).collect()
    };
    let mut events = Vec::new();
    let runs = payloads(
        "SELECT payload_json FROM orchestration_v2_projection_runs
         WHERE status IN ('preparing', 'starting', 'running', 'waiting') AND ?1 = ?1",
        "",
    )?;
    let cancelled = |mut value: Value| {
        value["status"] = json!("cancelled");
        value["completedAt"] = json!(now);
        value
    };
    for run in runs {
        let thread_id = str_field(&run, "threadId").unwrap_or_default().to_owned();
        let run_id = str_field(&run, "id").unwrap_or_default().to_owned();
        let instance = str_field(&run, "providerInstanceId").map(str::to_owned);
        let tag = |event: Event, node: Option<&str>| {
            event
                .run(Some(&run_id))
                .node(node)
                .instance(instance.as_deref())
        };
        for request in payloads(
            "SELECT r.payload_json FROM orchestration_v2_projection_runtime_requests r
             JOIN orchestration_v2_projection_nodes n ON n.node_id = r.node_id
             WHERE n.run_id = ?1 AND r.status = 'pending'",
            &run_id,
        )? {
            let node = str_field(&request, "nodeId").map(str::to_owned);
            let mut request = request;
            request["status"] = json!("expired");
            request["responseCapability"] = json!({"type": "not_resumable",
                "reason": "The server restarted before this runtime request was resolved."});
            request["resolvedAt"] = json!(now);
            events.push(
                Event::new(&thread_id, "runtime-request.updated", &now, request)
                    .node(node.as_deref()),
            );
        }
        let mut stopped_run = cancelled(run.clone());
        stopped_run["queuePosition"] = Value::Null;
        events.push(tag(
            Event::new(&thread_id, "run.updated", &now, stopped_run),
            None,
        ));
        for attempt in payloads(
            "SELECT payload_json FROM orchestration_v2_projection_run_attempts
             WHERE run_id = ?1 AND status IN ('pending', 'running')",
            &run_id,
        )? {
            let root = str_field(&attempt, "rootNodeId").map(str::to_owned);
            events.push(tag(
                Event::new(&thread_id, "run-attempt.updated", &now, cancelled(attempt)),
                root.as_deref(),
            ));
        }
        for node in payloads(
            "SELECT payload_json FROM orchestration_v2_projection_nodes
             WHERE run_id = ?1 AND status IN ('pending', 'running', 'waiting')",
            &run_id,
        )? {
            let id = str_field(&node, "id").map(str::to_owned);
            events.push(tag(
                Event::new(&thread_id, "node.updated", &now, cancelled(node)),
                id.as_deref(),
            ));
        }
        for turn in payloads(
            "SELECT t.payload_json FROM orchestration_v2_projection_provider_turns t
             JOIN orchestration_v2_projection_run_attempts a ON a.attempt_id = t.run_attempt_id
             WHERE a.run_id = ?1 AND t.status IN ('pending', 'running')",
            &run_id,
        )? {
            let node = str_field(&turn, "nodeId").map(str::to_owned);
            events.push(tag(
                Event::new(&thread_id, "provider-turn.updated", &now, cancelled(turn)),
                node.as_deref(),
            ));
        }
        for mut message in payloads(
            "SELECT payload_json FROM orchestration_v2_projection_messages
             WHERE run_id = ?1 AND streaming = 1",
            &run_id,
        )? {
            let node = str_field(&message, "nodeId").map(str::to_owned);
            message["streaming"] = json!(false);
            message["updatedAt"] = json!(now);
            events.push(tag(
                Event::new(&thread_id, "message.updated", &now, message),
                node.as_deref(),
            ));
        }
        for item in payloads(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE run_id = ?1 AND status IN ('pending', 'running', 'waiting')",
            &run_id,
        )? {
            let node = str_field(&item, "nodeId").map(str::to_owned);
            let mut item = cancelled(item);
            item["updatedAt"] = json!(now);
            if item.get("streaming").is_some() {
                item["streaming"] = json!(false);
            }
            events.push(tag(
                Event::new(&thread_id, "turn-item.updated", &now, item),
                node.as_deref(),
            ));
        }
        let root = str_field(&run, "rootNodeId").map(str::to_owned);
        events.push(tag(
            Event::new(
                &thread_id,
                "turn-item.updated",
                &now,
                json!({
                    "id": ids::run_signal_item(&run_id, "server-recovery"),
                    "threadId": thread_id,
                    "runId": run_id,
                    "nodeId": root,
                    "providerThreadId": run["providerThreadId"],
                    "providerTurnId": null,
                    "nativeItemRef": null,
                    "parentItemId": null,
                    "ordinal": 0,
                    "status": "completed",
                    "title": "Server restarted",
                    "startedAt": now,
                    "completedAt": now,
                    "updatedAt": now,
                    "type": "system_notice",
                    "message": "Cancelled because the server restarted before the provider work completed.",
                }),
            ),
            root.as_deref(),
        ));
    }
    for mut session in payloads(
        "SELECT payload_json FROM orchestration_v2_projection_provider_sessions
         WHERE status IN ('ready', 'running') AND ?1 = ?1",
        "",
    )? {
        let thread: Option<String> = connection
            .query_row(
                "SELECT thread_id FROM orchestration_v2_projection_provider_sessions
                 WHERE provider_session_id = ?1",
                [str_field(&session, "id").unwrap_or_default()],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let Some(thread) = thread else { continue };
        let driver = str_field(&session, "driver").map(str::to_owned);
        let instance = str_field(&session, "providerInstanceId").map(str::to_owned);
        session["status"] = json!("stopped");
        session["updatedAt"] = json!(now);
        events.push(
            Event::new(&thread, "provider-session.updated", &now, session)
                .driver(driver.as_deref())
                .instance(instance.as_deref()),
        );
    }
    Ok(events)
}

pub async fn run(orchestrator: Arc<Orchestrator>) {
    let owner = format!("rust-worker:{}", ids::uuid());
    loop {
        loop {
            let owner = owner.clone();
            let claimed = orchestrator
                .engine
                .write_raw(move |connection| Ok((claim(connection, &owner)?, None)))
                .await;
            match claimed {
                Ok(Some(effect)) => {
                    let orchestrator = orchestrator.clone();
                    tokio::spawn(async move { execute(orchestrator, effect).await });
                }
                Ok(None) => break,
                Err(error) => {
                    eprintln!("effect worker: claim failed: {error}");
                    break;
                }
            }
        }
        let _ =
            tokio::time::timeout(Duration::from_secs(1), orchestrator.engine.work.notified()).await;
    }
}

async fn execute(orchestrator: Arc<Orchestrator>, effect: Claimed) {
    let payload = &effect.payload;
    let result: Result<(), String> = match effect.effect_type.as_str() {
        "provider-turn.start" => {
            let run_id = str_field(payload, "runId").unwrap_or_default().to_owned();
            let lock = orchestrator.engine.thread_lock(&effect.thread_id);
            let _guard = lock.lock().await;
            match orchestrator.providers.start_turn(&run_id).await {
                Ok(()) => Ok(()),
                Err(error) => {
                    let message = error.to_string();
                    let opening =
                        matches!(error, crate::provider::ProviderError::SessionOpen { .. });
                    fail_run(&orchestrator, &effect.thread_id, &run_id, &message, opening).await;
                    Err(message)
                }
            }
        }
        // `providerTurnControl.interruptAndAwaitTerminal`, then the run's new attempt starts.
        "provider-turn.restart" => {
            orchestrator
                .providers
                .interrupt_and_await(
                    str_field(payload, "providerSessionId").unwrap_or_default(),
                    str_field(payload, "providerTurnId").unwrap_or_default(),
                )
                .await;
            let run_id = str_field(payload, "runId").unwrap_or_default().to_owned();
            let lock = orchestrator.engine.thread_lock(&effect.thread_id);
            let _guard = lock.lock().await;
            match orchestrator.providers.start_turn(&run_id).await {
                Ok(()) => Ok(()),
                Err(error) => {
                    let message = error.to_string();
                    let opening =
                        matches!(error, crate::provider::ProviderError::SessionOpen { .. });
                    fail_run(&orchestrator, &effect.thread_id, &run_id, &message, opening).await;
                    Err(message)
                }
            }
        }
        "runtime-request.respond" => orchestrator
            .providers
            .respond(
                str_field(payload, "providerSessionId").unwrap_or_default(),
                str_field(payload, "requestId").unwrap_or_default(),
                str_field(payload, "decision"),
                payload.get("answers").and_then(Value::as_object),
            )
            .await
            .map_err(|error| error.to_string()),
        "provider-turn.interrupt" => {
            let interrupted = orchestrator
                .providers
                .interrupt(
                    str_field(payload, "providerSessionId").unwrap_or_default(),
                    str_field(payload, "providerTurnId").unwrap_or_default(),
                )
                .await
                .map_err(|error| error.to_string());
            // `thread.background-work.settle`: nothing is left running beyond the turn.
            let settled = orchestrator
                .engine
                .command(
                    OwnedCommand {
                        command_id: format!("{}:background-work-settled", effect.effect_id),
                        command_type: "thread.background-work.settle".into(),
                        thread_id: effect.thread_id.clone(),
                    },
                    |_| Ok(Plan::default()),
                )
                .await;
            interrupted.and(settled.map(|_| ()).map_err(|error| error.to_string()))
        }
        "checkpoint.capture" => {
            let run_id = str_field(payload, "runId").unwrap_or_default().to_owned();
            let scope_id = str_field(payload, "scopeId").unwrap_or_default().to_owned();
            let thread_id = effect.thread_id.clone();
            let command_id = effect.command_id.clone();
            orchestrator
                .engine
                .command(
                    OwnedCommand {
                        command_id,
                        command_type: "checkpoint.capture".into(),
                        thread_id: thread_id.clone(),
                    },
                    move |connection| {
                        capture_checkpoint(connection, &thread_id, &run_id, &scope_id)
                    },
                )
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        }
        "provider-thread.rollback" => {
            let outcome = execute_rollback(&orchestrator, &effect.thread_id, payload).await;
            // Every failure here gets the generic message (`rollbackFailureClientMessage`).
            let thread_id = effect.thread_id.clone();
            let request_id = effect.command_id.clone();
            if outcome.is_err() {
                let _ = orchestrator
                    .engine
                    .command(
                        OwnedCommand {
                            command_id: format!("{}:rollback-failed", effect.command_id),
                            command_type: "checkpoint.rollback.fail".into(),
                            thread_id: thread_id.clone(),
                        },
                        move |connection| {
                            super::mutations::decide_rollback_fail(
                                connection,
                                &thread_id,
                                &request_id,
                                super::mutations::ROLLBACK_FAILED,
                                &now_iso(),
                            )
                        },
                    )
                    .await;
            }
            outcome
        }
        "thread-title.generate" => {
            execute_title(
                &orchestrator,
                &effect.thread_id,
                &effect.command_id,
                payload,
            )
            .await
        }
        "attachment.cleanup" => {
            let ids: Vec<String> = payload["attachmentIds"]
                .as_array()
                .map(|ids| {
                    ids.iter()
                        .filter_map(|id| id.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            // Another message or answer may share the file, or a stale queued edit may restore it.
            let referenced = if payload["skipReferenced"].as_bool() == Some(true) {
                let thread_id = effect.thread_id.clone();
                orchestrator
                    .engine
                    .read(move |connection| super::attachments::referenced(connection, &thread_id))
                    .await
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let ids: Vec<String> = ids
                .into_iter()
                .filter(|id| !referenced.contains(id))
                .collect();
            let dir = orchestrator.engine.config.attachments_dir();
            tokio::task::spawn_blocking(move || super::attachments::cleanup(&dir, &ids))
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result.map_err(|error| error.to_string()))
        }
        "thread-content.purge" => {
            let thread_id = effect.thread_id.clone();
            orchestrator
                .engine
                .write_raw(move |connection| {
                    super::mutations::purge_deleted_thread(connection, &thread_id, &now_iso())?;
                    Ok(((), None))
                })
                .await
                .map_err(|error| error.to_string())
        }
        "provider-session.detach" => {
            orchestrator
                .providers
                .detach(
                    &effect.thread_id,
                    str_field(payload, "providerSessionId").unwrap_or_default(),
                    payload["revokeMcpCredential"] == true,
                )
                .await;
            Ok(())
        }
        // No terminals, previews, scheduled tasks or session titles exist on this server.
        "delegated-tasks.stop"
        | "terminal.cleanup"
        | "preview.cleanup"
        | "scheduled-tasks.cleanup"
        | "provider-session.apply-thread-title" => Ok(()),
        other => Err(format!("{other} effects are not supported by this server")),
    };
    let effect_id = effect.effect_id.clone();
    let error = result.err();
    let succeeded = error.is_none();
    if let Some(error) = &error {
        eprintln!(
            "effect {} ({}) failed: {error}",
            effect.effect_id, effect.effect_type
        );
    }
    let _ = orchestrator
        .engine
        .write_raw(move |connection| Ok((settle(connection, &effect_id, error.as_deref())?, None)))
        .await;
    if matches!(
        effect.effect_type.as_str(),
        "provider-turn.start" | "provider-turn.restart"
    ) && succeeded
    {
        orchestrator
            .deliver_deferred_steers(&effect.thread_id)
            .await;
    }
    if effect.effect_type == "checkpoint.capture" {
        // The run-end reaction waits for the capture to settle, then starts the next queued run.
        orchestrator.start_next_queued_run(&effect.thread_id).await;
    }
    orchestrator.engine.work.notify_one();
}

/// A run whose provider turn could not start settles as failed.
/// `ThreadTitleRegenerationService.execute`: the request ends with a completion unless another
/// one replaced it. This server has no title model, so a request with something to title fails
/// as Node's does when text generation fails.
async fn execute_title(
    orchestrator: &Arc<Orchestrator>,
    thread_id: &str,
    request_id: &str,
    request: &Value,
) -> Result<(), String> {
    let kind = request["kind"].clone();
    let (owned_thread, owned_request, owned_kind) =
        (thread_id.to_owned(), request_id.to_owned(), kind.clone());
    let gathered = orchestrator
        .engine
        .read(move |connection| {
            super::titles::gather(connection, &owned_thread, &owned_request, &owned_kind)
        })
        .await
        .map_err(|error| error.to_string())?;
    let settings = crate::server_config::read_settings(&orchestrator.engine.config.settings_path());
    let (title, failure) = match gathered {
        super::titles::Gathered::Stale => return Ok(()),
        super::titles::Gathered::Failed(message) => (None, Some(message.to_owned())),
        super::titles::Gathered::Generate(inputs) => {
            let (selection, instructions) =
                super::titles::title_settings(&settings, &inputs.project_id);
            let prompt = super::title_prompt::build_prompt(&super::title_prompt::TitlePrompt {
                linked_context: None,
                message: &inputs.message,
                project_title: Some(&inputs.project_title),
                previous_title: inputs.previous_title.as_deref(),
                fork_source: inputs.fork_source.as_ref(),
                attachments: &inputs.attachments,
                instructions: Some(&instructions),
            });
            // An initial title retries twice, 2 s then 4 s apart, unless the provider refused.
            let attempts = if str_field(&kind, "type") == Some("initial") {
                3
            } else {
                1
            };
            let mut outcome = Err(String::new());
            for attempt in 0..attempts {
                if attempt > 0 {
                    tokio::time::sleep(Duration::from_secs(2 << (attempt - 1))).await;
                }
                outcome = orchestrator
                    .providers
                    .generate_thread_title(crate::provider::text_generation::TitleRequest {
                        cwd: inputs.cwd.clone(),
                        prompt: prompt.clone(),
                        selection: selection.clone(),
                        project_id: inputs.project_id.clone(),
                    })
                    .await
                    .and_then(|(raw, _)| super::title_prompt::generated_title(&raw));
                match &outcome {
                    Err(detail) if super::titles::retryable(detail) => {}
                    _ => break,
                }
            }
            match outcome {
                Ok(title) => {
                    let unchanged = title.trim() == "New thread"
                        || inputs
                            .previous_title
                            .as_deref()
                            .is_some_and(|previous| title.trim() == previous.trim());
                    (if unchanged { None } else { Some(title) }, None)
                }
                Err(detail) => {
                    eprintln!("thread title generation failed for {thread_id}: {detail}");
                    (None, Some(super::titles::failure_message(&detail)))
                }
            }
        }
    };
    let command = super::titles::complete_command(
        thread_id,
        request_id,
        &kind,
        title.as_deref(),
        failure.as_deref(),
    );
    let owned_thread = thread_id.to_owned();
    orchestrator
        .engine
        .command(
            OwnedCommand {
                command_id: format!("{request_id}:title-complete"),
                command_type: "thread.title.regeneration.complete".into(),
                thread_id: thread_id.to_owned(),
            },
            move |connection| {
                super::mutations::decide_thread_mutation(
                    connection,
                    &super::mutations::Cmd::new(&command, &owned_thread),
                    &settings,
                    &now_iso(),
                )
            },
        )
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// `CheckpointRollbackService.execute` (conversation rewind): validate, move the provider
/// conversation, then record the rewind in one write under the thread's lock.
async fn execute_rollback(
    orchestrator: &Arc<Orchestrator>,
    thread_id: &str,
    request: &Value,
) -> Result<(), String> {
    let (owned_thread, owned_request) = (thread_id.to_owned(), request.clone());
    let prepared = orchestrator
        .engine
        .read(move |connection| {
            Ok(super::rollback::prepare(
                connection,
                &owned_thread,
                &owned_request,
            ))
        })
        .await
        .map_err(|error| error.to_string())?
        .map_err(|invalid| format!("rollback refused: {}", invalid.0))?;
    let Some(prepared) = prepared else {
        return Ok(());
    };
    let (owned_thread, session_id) = (
        thread_id.to_owned(),
        str_field(&prepared.provider_thread, "providerSessionId")
            .unwrap_or_default()
            .to_owned(),
    );
    let (session_payload, model, subagent) = orchestrator
        .engine
        .read(move |connection| {
            let session = super::sink::read_payload(
                connection,
                "orchestration_v2_projection_provider_sessions",
                "provider_session_id",
                &session_id,
            )?;
            let thread = super::sink::read_payload(
                connection,
                "orchestration_v2_projection_threads",
                "thread_id",
                &owned_thread,
            )?;
            let model = thread
                .as_ref()
                .and_then(|thread| str_field(&thread["modelSelection"], "model"))
                .unwrap_or_default()
                .to_owned();
            let subagent = thread
                .as_ref()
                .is_some_and(|thread| thread["lineage"]["relationshipToParent"] == "subagent");
            Ok((session, model, subagent))
        })
        .await
        .map_err(|error| error.to_string())?;
    let (opened, snapshot) = orchestrator
        .providers
        .rollback_thread(crate::provider::RollbackTarget {
            thread_id,
            cwd: &prepared.cwd,
            model: &model,
            provider_thread: &prepared.provider_thread,
            session_payload,
            subagent,
            rewind: prepared.rewinds_provider(),
        })
        .await
        .map_err(|error| error.to_string())?;
    orchestrator
        .engine
        .write(opened, Vec::new())
        .await
        .map_err(|error| error.to_string())?;
    let lock = orchestrator.engine.thread_lock(thread_id);
    let _guard = lock.lock().await;
    orchestrator
        .engine
        .write(super::rollback::events(&prepared, &snapshot), Vec::new())
        .await
        .map_err(|error| error.to_string())
}

/// A run whose provider turn could not start settles failed. A session that failed to open
/// (`settleStartFailure`) also gets its error item, written ahead of the run's settle.
async fn fail_run(
    orchestrator: &Orchestrator,
    thread_id: &str,
    run_id: &str,
    reason: &str,
    session_open: bool,
) {
    let run_id = run_id.to_owned();
    let thread = thread_id.to_owned();
    let loaded = orchestrator
        .engine
        .read(move |connection| {
            let run = super::sink::read_payload(
                connection,
                "orchestration_v2_projection_runs",
                "run_id",
                &run_id,
            )?;
            let Some(run) = run else { return Ok(None) };
            let attempt = super::sink::read_payload(
                connection,
                "orchestration_v2_projection_run_attempts",
                "attempt_id",
                str_field(&run, "activeAttemptId").unwrap_or_default(),
            )?;
            let root = super::sink::read_payload(
                connection,
                "orchestration_v2_projection_nodes",
                "node_id",
                str_field(&run, "rootNodeId").unwrap_or_default(),
            )?;
            let max_ordinal: i64 = connection.query_row(
                "SELECT COALESCE(MAX(ordinal), 0) FROM orchestration_v2_projection_turn_items
                 WHERE run_id = ?1",
                [&run_id],
                |row| row.get(0),
            )?;
            Ok(Some((run, attempt, root, max_ordinal)))
        })
        .await;
    let Ok(Some((run, attempt, root, max_ordinal))) = loaded else {
        return;
    };
    let now = now_iso();
    let fail = |mut value: Value| {
        value["status"] = json!("failed");
        value["completedAt"] = json!(now);
        value
    };
    let run_id = str_field(&run, "id").unwrap_or_default().to_owned();
    let node_id = str_field(&run, "rootNodeId").map(str::to_owned);
    let instance = str_field(&run, "providerInstanceId").map(str::to_owned);
    let tag = |event: Event| {
        event
            .run(Some(&run_id))
            .node(node_id.as_deref())
            .instance(instance.as_deref())
    };
    let mut events = Vec::new();
    if session_open {
        events.push(tag(Event::new(
            &thread,
            "turn-item.updated",
            &now,
            json!({
                "id": ids::run_signal_item(&run_id, "provider-session-open-failure"),
                "threadId": thread,
                "runId": run_id,
                "nodeId": node_id,
                "providerThreadId": run["providerThreadId"],
                "providerTurnId": null,
                "nativeItemRef": null,
                "parentItemId": null,
                "ordinal": max_ordinal.max(0) + 1,
                "status": "failed",
                "startedAt": now,
                "completedAt": now,
                "updatedAt": now,
                "type": "error",
                "title": "Provider session failed to open",
                "failure": {"class": "provider_error", "code": null, "message": reason,
                    "retryable": null},
            }),
        )));
        events.push(tag(Event::new(
            &thread,
            "run.updated",
            &now,
            fail(run.clone()),
        )));
        if let Some(attempt) = attempt {
            events.push(tag(Event::new(
                &thread,
                "run-attempt.updated",
                &now,
                fail(attempt),
            )));
        }
    } else {
        if let Some(attempt) = attempt {
            events.push(tag(Event::new(
                &thread,
                "run-attempt.updated",
                &now,
                fail(attempt),
            )));
        }
        events.push(tag(Event::new(&thread, "run.updated", &now, fail(run))));
    }
    if let Some(root) = root {
        events.push(tag(Event::new(&thread, "node.updated", &now, fail(root))));
    }
    let _ = orchestrator.engine.write(events, Vec::new()).await;
}

/// `CheckpointCaptureService` for a workspace that is not a git repository: the scope records
/// its baseline and this run's checkpoint as `missing`, with no files.
fn capture_checkpoint(
    connection: &Connection,
    thread_id: &str,
    run_id: &str,
    scope_id: &str,
) -> Result<Plan, Refusal> {
    let mut run = require(
        connection,
        "orchestration_v2_projection_runs",
        "run_id",
        run_id,
        "Run",
    )?;
    let ordinal = run["ordinal"].as_i64().unwrap_or(1);
    let node_id = str_field(&run, "rootNodeId").unwrap_or_default().to_owned();
    let instance = str_field(&run, "providerInstanceId")
        .unwrap_or_default()
        .to_owned();
    let driver = super::sink::read_payload(
        connection,
        "orchestration_v2_projection_provider_threads",
        "provider_thread_id",
        str_field(&run, "providerThreadId").unwrap_or_default(),
    )
    .map_err(|e| Refusal(e.to_string()))?
    .and_then(|thread| str_field(&thread, "driver").map(str::to_owned))
    .unwrap_or_else(|| instance.clone());
    let now = now_iso();
    let reference = |n: i64| {
        use sha2::Digest;
        let digest = sha2::Sha256::digest(scope_id.as_bytes());
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        use base64::Engine as _;
        let key = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&hex[..32]);
        format!("refs/t3/orchestration-v2/checkpoints/{key}/ordinal/{n}")
    };
    let checkpoint = |n: i64, run: Option<&str>, parent: Option<String>, at: &str| {
        json!({
            "id": ids::checkpoint(scope_id, n),
            "threadId": thread_id,
            "scopeId": scope_id,
            "runId": run,
            "nodeId": node_id,
            "parentCheckpointId": parent,
            "ordinalWithinScope": n,
            "appRunOrdinal": run.map(|_| n),
            "ref": reference(n),
            "status": "missing",
            "files": [],
            "capturedAt": at,
        })
    };
    let requested_at = str_field(&run, "requestedAt").unwrap_or(&now).to_owned();
    let checkpoint_id = ids::checkpoint(scope_id, ordinal);
    let tag = |event: Event, with_run: bool| {
        event
            .run(with_run.then_some(run_id))
            .node(Some(&node_id))
            .instance(Some(&instance))
    };
    let item_key = format!("checkpoint:{checkpoint_id}");
    let events = vec![
        tag(
            Event::new(
                thread_id,
                "checkpoint.captured",
                &now,
                checkpoint(0, None, None, &requested_at),
            ),
            false,
        )
        .driver(Some(&driver)),
        tag(
            Event::new(
                thread_id,
                "checkpoint.captured",
                &now,
                checkpoint(
                    ordinal,
                    Some(run_id),
                    Some(ids::checkpoint(scope_id, ordinal - 1)),
                    &now,
                ),
            ),
            true,
        )
        .driver(Some(&driver)),
        tag(
            Event::new(
                thread_id,
                "turn-item.updated",
                &now,
                json!({
                    "id": format!("turn-item:provider:{driver}:native-item:{}", ids::enc(&item_key)),
                    "threadId": thread_id,
                    "runId": run_id,
                    "nodeId": node_id,
                    "providerThreadId": run["providerThreadId"],
                    "providerTurnId": null,
                    "nativeItemRef": null,
                    "parentItemId": null,
                    "ordinal": 0,
                    "status": "completed",
                    "title": null,
                    "startedAt": now,
                    "completedAt": now,
                    "updatedAt": now,
                    "type": "checkpoint",
                    "checkpointId": checkpoint_id,
                    "scopeId": scope_id,
                    "files": [],
                }),
            ),
            true,
        )
        .driver(Some(&driver)),
        {
            run["checkpointId"] = json!(checkpoint_id);
            tag(Event::new(thread_id, "run.updated", &now, run), true)
        },
    ];
    Ok(Plan {
        events,
        effects: Vec::new(),
    })
}
