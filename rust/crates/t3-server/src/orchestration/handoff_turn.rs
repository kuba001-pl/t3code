//! The context a provider turn start hands over (`ProviderTurnStartService.start`): the ready
//! handoffs aimed at the run, and the recovery summary a fresh native session needs after a
//! rollback swapped in an empty one (`nativeSessionMissesKeptTurns`, `prepareRecoveryHandoff`).

use std::collections::HashSet;

use rusqlite::{Connection, params};
use serde_json::{Value, json};

use super::handoff::{self, ProviderHandoff};
use super::sink::{Event, allocate_run_start_position};
use super::{ids, parse_payload, str_field};

/// The turn items a handoff can carry (`HANDOFF_HISTORY_ITEM_TYPES`).
pub const HISTORY_TYPES: &str = "('user_message','assistant_message','command_execution','error','run_interrupt_result','file_change','proposed_plan')";

pub(crate) fn payloads(
    connection: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> rusqlite::Result<Vec<Value>> {
    let mut statement = connection.prepare(sql)?;
    let rows = statement.query_map(params, |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        if let Ok(value) = parse_payload(&row?) {
            out.push(value);
        }
    }
    Ok(out)
}

/// The records a turn start reads (`getTurnStartContext`).
pub struct Records {
    pub runs: Vec<Value>,
    pub attempts: Vec<Value>,
    pub provider_turns: Vec<Value>,
    pub handoffs: Vec<Value>,
    pub provider_thread_ids: Vec<String>,
    /// Fresh-context runs a schedule sent (`isScheduledFreshRun`): side conversations that do not
    /// move the context boundary.
    scheduled_fresh_runs: HashSet<String>,
    /// Handoff target runs whose prompt was a native slash command (`isSlashCommandMessage`),
    /// which defers the history to the next turn.
    slash_command_runs: HashSet<String>,
}

impl Records {
    pub fn load(connection: &Connection, thread_id: &str) -> rusqlite::Result<Self> {
        let mut records = Self::load_rows(connection, thread_id)?;
        for run in &records.runs {
            let Some(run_id) = str_field(run, "id") else {
                continue;
            };
            if run["freshContext"] == json!(true)
                && scheduled_task_id(connection, thread_id, run)?.is_some()
            {
                records.scheduled_fresh_runs.insert(run_id.to_owned());
            }
            let targeted = records
                .handoffs
                .iter()
                .any(|handoff| str_field(handoff, "targetRunId") == Some(run_id));
            let message = match str_field(run, "userMessageId") {
                Some(message_id) if targeted => super::sink::read_payload(
                    connection,
                    "orchestration_v2_projection_messages",
                    "message_id",
                    message_id,
                )?,
                _ => None,
            };
            if message.is_some_and(|message| {
                handoff::is_slash_command(
                    str_field(&message, "role").unwrap_or_default(),
                    str_field(&message, "text").unwrap_or_default(),
                )
            }) {
                records.slash_command_runs.insert(run_id.to_owned());
            }
        }
        Ok(records)
    }

    fn load_rows(connection: &Connection, thread_id: &str) -> rusqlite::Result<Self> {
        Ok(Self {
            runs: payloads(
                connection,
                "SELECT payload_json FROM orchestration_v2_projection_runs WHERE thread_id = ?1
                 ORDER BY ordinal",
                [thread_id],
            )?,
            attempts: payloads(
                connection,
                "SELECT payload_json FROM orchestration_v2_projection_run_attempts
                 WHERE thread_id = ?1 ORDER BY rowid",
                [thread_id],
            )?,
            provider_turns: payloads(
                connection,
                "SELECT payload_json FROM orchestration_v2_projection_provider_turns
                 WHERE thread_id = ?1 ORDER BY ordinal",
                [thread_id],
            )?,
            handoffs: payloads(
                connection,
                "SELECT payload_json FROM orchestration_v2_projection_context_handoffs
                 WHERE thread_id = ?1 ORDER BY rowid",
                [thread_id],
            )?,
            provider_thread_ids: {
                let mut statement = connection.prepare(
                    "SELECT provider_thread_id FROM orchestration_v2_projection_provider_threads
                     WHERE thread_id = ?1",
                )?;
                statement
                    .query_map([thread_id], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<_>>()?
            },
            scheduled_fresh_runs: HashSet::new(),
            slash_command_runs: HashSet::new(),
        })
    }

    fn run(&self, id: &str) -> Option<&Value> {
        self.runs
            .iter()
            .find(|run| str_field(run, "id") == Some(id))
    }

    fn ordinal_of(&self, run_id: &str) -> i64 {
        self.run(run_id)
            .and_then(|run| run["ordinal"].as_i64())
            .unwrap_or(0)
    }

    /// Attempts whose provider turn reached the provider (`isDeliveredProviderTurn`).
    pub fn accepted_attempt_ids(&self) -> HashSet<&str> {
        self.provider_turns
            .iter()
            .filter(|turn| turn["promptDropped"] != json!(true))
            .filter_map(|turn| str_field(turn, "runAttemptId"))
            .collect()
    }

    /// Whether a prompt reached the native conversation `native` before (`nativeThreadHasTurns`).
    /// Attempts from before native ids were recorded count while no newer one was accepted.
    pub fn has_native_turns(&self, provider_thread: &Value, native: &str) -> bool {
        let accepted_ids = self.accepted_attempt_ids();
        let accepted: Vec<Option<&str>> = self
            .attempts
            .iter()
            .filter(|attempt| {
                attempt["providerThreadId"] == provider_thread["id"]
                    && str_field(attempt, "id").is_some_and(|id| accepted_ids.contains(id))
            })
            .map(|attempt| str_field(attempt, "nativeThreadId"))
            .collect();
        accepted.contains(&Some(native))
            || (!accepted.is_empty()
                && accepted.iter().all(Option::is_none)
                && native_id(provider_thread) == Some(native))
    }

    /// The runs and provider turns of the stops before `ordinal` whose request the provider may not
    /// have kept, the latest first. Each counts only if the provider dropped the one after it, since
    /// a session carries a stopped request into its next turn.
    pub fn cut_turns(&self, ordinal: i64, provider_thread: &Value) -> Vec<(&Value, &Value)> {
        std::iter::successors(self.cut_turn(ordinal, provider_thread), |(run, _)| {
            self.cut_turn(run["ordinal"].as_i64()?, provider_thread)
        })
        .collect()
    }

    /// `unsettledStoppedProviderTurn`: the latest stop before `ordinal` when no adapter said
    /// whether the provider kept its request.
    fn cut_turn(&self, ordinal: i64, provider_thread: &Value) -> Option<(&Value, &Value)> {
        let stopped = |record: &Value| {
            matches!(
                str_field(record, "status"),
                Some("cancelled" | "interrupted")
            )
        };
        let earlier = self.runs.iter().rev().filter(|run| {
            run["ordinal"].as_i64() < Some(ordinal)
                && run["providerThreadId"] == provider_thread["id"]
                && !run["startedAt"].is_null()
        });
        let (run, turn) = earlier
            .filter(|run| !run["activeAttemptId"].is_null())
            .find_map(|run| {
                let turn = self.provider_turns.iter().rev().find(|turn| {
                    turn["runAttemptId"] == run["activeAttemptId"]
                        && turn["providerThreadId"] == provider_thread["id"]
                })?;
                (turn["promptDropped"] != json!(true)).then_some((run, turn))
            })?;
        let native = &provider_thread["nativeThreadRef"]["nativeId"];
        let elsewhere = turn
            .get("nativeThreadRef")
            .is_some_and(|thread| thread["nativeId"] != *native);
        let known = turn["nativeTurnRef"]["nativeId"].is_string();
        (stopped(run) && stopped(turn) && known && !elsewhere).then_some((run, turn))
    }

    /// Why the run must leave its native session for a fresh one, though a resume would succeed:
    /// history may have reached it twice, or Codex refuses every turn over the history it kept.
    pub fn abandons_native_session(
        &self,
        connection: &Connection,
        run: &Value,
        provider_thread: &Value,
    ) -> rusqlite::Result<Option<&'static str>> {
        let native = &provider_thread["nativeThreadRef"]["nativeId"];
        if !native.is_string() {
            return Ok(None);
        }
        let delivered_to = |handoff: &&Value| {
            handoff["toProviderThreadId"] == provider_thread["id"]
                && handoff["delivery"]["nativeThreadId"] == *native
        };
        if (self.handoffs.iter().filter(delivered_to))
            .any(|handoff| handoff["delivery"]["status"] == "pending")
        {
            return Ok(Some("uncertain_history_delivery"));
        }
        if provider_thread["driver"] != "codex" {
            return Ok(None);
        }
        let accepted = self.accepted_attempt_ids();
        let previous = self.runs.iter().rev().find(|source| {
            source["providerThreadId"] == provider_thread["id"]
                && source["ordinal"].as_i64() < run["ordinal"].as_i64()
                && str_field(source, "activeAttemptId").is_some_and(|id| accepted.contains(id))
        });
        let Some(previous) = previous.filter(|previous| {
            matches!(
                str_field(previous, "status"),
                Some("failed" | "interrupted" | "cancelled")
            )
        }) else {
            return Ok(None);
        };
        let Some(attempt) = self
            .attempts
            .iter()
            .find(|attempt| attempt["id"] == previous["activeAttemptId"])
        else {
            return Ok(None);
        };
        let replaced = match attempt.get("nativeThreadId") {
            Some(used) => used != native,
            None => self.handoffs.iter().filter(delivered_to).any(|handoff| {
                handoff["strategy"] == "full_thread_summary"
                    && handoff["coveredRunOrdinals"]["to"].as_i64() >= previous["ordinal"].as_i64()
            }),
        };
        if replaced {
            return Ok(None);
        }
        let errors = payloads(
            connection,
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE run_id = ?1 AND type = 'error'",
            [str_field(previous, "id").unwrap_or_default()],
        )?;
        let refused = errors.iter().any(|item| {
            item["nodeId"] == previous["rootNodeId"]
                && item["failure"]["code"] == "invalid_encrypted_content"
        });
        Ok(refused.then_some("rejected_native_history"))
    }

    /// `contextBoundaryOrdinal`: the latest started fresh-context run.
    pub fn context_boundary(&self) -> i64 {
        self.runs
            .iter()
            .filter(|run| {
                run["freshContext"] == json!(true)
                    && str_field(run, "status") != Some("queued")
                    && !(str_field(run, "status") == Some("cancelled")
                        && run["startedAt"].is_null()
                        && run.get("restartContinuationOfRunId").is_none())
                    && str_field(run, "id").is_none_or(|id| !self.scheduled_fresh_runs.contains(id))
            })
            .filter_map(|run| run["ordinal"].as_i64())
            .max()
            .unwrap_or(0)
    }
}

/// `scheduledRunTaskId`: the schedule that sent the run's first prompt (a steering restart
/// replaces `userMessageId`, the run's earliest prompt keeps its origin).
fn scheduled_task_id(
    connection: &Connection,
    thread_id: &str,
    run: &Value,
) -> rusqlite::Result<Option<String>> {
    let run_id = str_field(run, "id").unwrap_or_default();
    let prompts = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_turn_items
         WHERE thread_id = ?1 AND type = 'user_message'
           AND (run_id = ?2 OR json_extract(payload_json, '$.messageId') = ?3)
         ORDER BY ordinal ASC, turn_item_id ASC",
        params![thread_id, run_id, str_field(run, "userMessageId")],
    )?;
    let prompt = prompts
        .iter()
        .find(|item| str_field(item, "runId") == Some(run_id))
        .or_else(|| prompts.first());
    Ok(prompt
        .and_then(|item| str_field(item, "scheduledTaskId"))
        .map(str::to_owned))
}

fn native_id(provider_thread: &Value) -> Option<&str> {
    provider_thread["nativeThreadRef"]["nativeId"].as_str()
}

/// `nativeSessionMissesKeptTurns` and `nativeSessionUnprompted` for a provider that cannot
/// truncate: the rollback opened a fresh native session that holds none of the kept turns, and
/// nothing reached it yet, so this turn carries the recovery summary.
pub fn needs_recovery(
    records: &Records,
    provider_thread: &Value,
    run: &Value,
    thread: &Value,
) -> bool {
    let Some(native) = native_id(provider_thread) else {
        return false;
    };
    let provider_thread_id = str_field(provider_thread, "id").unwrap_or_default();
    let accepted_ids = records.accepted_attempt_ids();
    let accepted: Vec<&Value> = records
        .attempts
        .iter()
        .filter(|attempt| str_field(attempt, "id").is_some_and(|id| accepted_ids.contains(id)))
        .collect();
    let run_ordinal = run["ordinal"].as_i64().unwrap_or(0);
    let newest = accepted
        .iter()
        .filter(|attempt| str_field(attempt, "providerThreadId") == Some(provider_thread_id))
        .max_by_key(|attempt| {
            (
                records.ordinal_of(str_field(attempt, "runId").unwrap_or_default()),
                attempt["attemptOrdinal"].as_i64().unwrap_or(0),
            )
        });
    let Some(newest) = newest else {
        return false;
    };
    let keeps_history = (str_field(&thread["forkedFrom"], "type") == Some("run")
        && thread["lineage"]["sideChat"] != json!(true))
        || accepted.iter().any(|attempt| {
            records
                .run(str_field(attempt, "runId").unwrap_or_default())
                .is_some_and(|source| {
                    source["ordinal"].as_i64().unwrap_or(0) < run_ordinal
                        && str_field(source, "status") != Some("rolled_back")
                })
        });
    let newest_rolled_back = records
        .run(str_field(newest, "runId").unwrap_or_default())
        .is_some_and(|source| str_field(source, "status") == Some("rolled_back"));
    let newest_elsewhere = str_field(newest, "nativeThreadId").is_some_and(|id| id != native);
    let settled_here = records.handoffs.iter().any(|handoff| {
        str_field(handoff, "toProviderThreadId") == Some(provider_thread_id)
            && str_field(&handoff["delivery"], "nativeThreadId") == Some(native)
            && str_field(&handoff["delivery"], "status") != Some("pending")
    });
    let misses = keeps_history && (newest_rolled_back || newest_elsewhere) && !settled_here;
    let unprompted = !records
        .attempts
        .iter()
        .any(|attempt| str_field(attempt, "nativeThreadId") == Some(native))
        && !records
            .handoffs
            .iter()
            .any(|handoff| str_field(&handoff["delivery"], "nativeThreadId") == Some(native));
    misses && unprompted
}

/// `isPendingForRun` for the cases this server produces: handoffs aimed at the run, ones a failed
/// or stopped run on the same provider thread never delivered, and ones a slash command deferred.
pub fn pending_for_run(records: &Records, run: &Value, provider_threads: &[String]) -> Vec<Value> {
    let run_id = str_field(run, "id").unwrap_or_default();
    let provider_thread_id = str_field(run, "providerThreadId");
    records
        .handoffs
        .iter()
        .filter(|handoff| {
            if str_field(handoff, "status") != Some("ready") {
                return false;
            }
            if str_field(handoff, "targetRunId") == Some(run_id) {
                return true;
            }
            if str_field(handoff, "toProviderThreadId") != provider_thread_id {
                return false;
            }
            let Some(source) = records.run(str_field(handoff, "targetRunId").unwrap_or_default())
            else {
                return false;
            };
            let delivered = matches!(
                str_field(&handoff["delivery"], "status"),
                Some("injected" | "inline")
            );
            let from: Vec<&str> = handoff["fromProviderThreadIds"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let retired = delivered
                && !from.is_empty()
                && from
                    .iter()
                    .all(|id| provider_threads.iter().any(|known| known == id));
            match str_field(source, "status") {
                Some("failed" | "interrupted" | "cancelled") => !retired,
                // A slash command turn defers the history to the next turn.
                Some("completed") => {
                    handoff.get("delivery").is_none_or(Value::is_null)
                        && str_field(source, "id")
                            .is_some_and(|id| records.slash_command_runs.contains(id))
                }
                _ => false,
            }
        })
        .cloned()
        .collect()
}

/// History rows of a thread in timeline order (`getTurnStartHistory`), optionally for some runs.
pub fn history(
    connection: &Connection,
    thread_id: &str,
    run_ids: Option<&[String]>,
) -> rusqlite::Result<Vec<Value>> {
    match run_ids {
        None => payloads(
            connection,
            &format!(
                "SELECT payload_json FROM orchestration_v2_projection_turn_items
                 WHERE thread_id = ?1 AND type IN {HISTORY_TYPES}
                 ORDER BY ordinal ASC, turn_item_id ASC"
            ),
            [thread_id],
        ),
        Some([]) => Ok(Vec::new()),
        Some(run_ids) => payloads(
            connection,
            &format!(
                "SELECT payload_json FROM orchestration_v2_projection_turn_items
                 WHERE thread_id = ?1 AND type IN {HISTORY_TYPES}
                   AND run_id IN (SELECT value FROM json_each(?2))
                 ORDER BY ordinal ASC, turn_item_id ASC"
            ),
            params![thread_id, json!(run_ids).to_string()],
        ),
    }
}

/// `getProviderSwitchHistory`: every row of the runs (or of the thread), in timeline order. Rows a handoff cannot
/// carry still bound its coverage range; they carry no message.
pub fn switch_history(
    connection: &Connection,
    thread_id: &str,
    run_ids: Option<&[String]>,
) -> rusqlite::Result<Vec<Value>> {
    let Some(run_ids) = run_ids else {
        return payloads(
            connection,
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE thread_id = ?1 ORDER BY +ordinal ASC, turn_item_id ASC",
            [thread_id],
        );
    };
    if run_ids.is_empty() {
        return Ok(Vec::new());
    }
    payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_turn_items
         WHERE thread_id = ?1 AND run_id IN (SELECT value FROM json_each(?2))
         ORDER BY +ordinal ASC, turn_item_id ASC",
        params![thread_id, json!(run_ids).to_string()],
    )
}

/// The rows an imported thread had before its first run, while no `/clear` cut them off
/// (`legacyImportItems`).
pub fn legacy_import_items(
    connection: &Connection,
    thread: &Value,
    context_boundary: i64,
) -> rusqlite::Result<Vec<Value>> {
    if str_field(thread, "historyOrigin") != Some("v1_import") || context_boundary != 0 {
        return Ok(Vec::new());
    }
    payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_turn_items
         WHERE thread_id = ?1 AND run_id IS NULL
         ORDER BY +ordinal ASC, turn_item_id ASC",
        [str_field(thread, "id").unwrap_or_default()],
    )
}

/// `IdAllocator.contextHandoff`.
pub fn handoff_id(thread_id: &str, from_instance: &str, to_instance: &str) -> String {
    format!(
        "context-handoff:thread:{}:from-provider-instance:{}:to-provider-instance:{}:{}",
        ids::enc(thread_id),
        ids::enc(from_instance),
        ids::enc(to_instance),
        ids::uuid()
    )
}

/// `IdAllocator.contextTransfer`.
pub fn transfer_id(kind: &str, source_thread_id: &str, target_thread_id: &str) -> String {
    format!(
        "context-transfer:type:{}:source-thread:{}:target-thread:{}:{}",
        ids::enc(kind),
        ids::enc(source_thread_id),
        ids::enc(target_thread_id),
        ids::uuid()
    )
}

/// The recovery summary for a run moved to a fresh native session (`recoveryRecords`): the
/// handoff, its transfer, and the "Recovered context" item shown once the run starts. The item's
/// position is reserved at the run's start.
pub struct Recovery {
    pub handoff: Value,
    pub events: Vec<Event>,
    pub turn_item: Value,
}

/// The summary itself and the id of its transfer.
pub fn recovery_handoff(
    connection: &Connection,
    records: &Records,
    run: &Value,
    provider_thread: &Value,
    now: &str,
) -> rusqlite::Result<(Value, String)> {
    let thread_id = str_field(run, "threadId").unwrap_or_default();
    let run_id = str_field(run, "id").unwrap_or_default();
    let run_ordinal = run["ordinal"].as_i64().unwrap_or(0);
    let provider_thread_id = str_field(provider_thread, "id").unwrap_or_default();
    let from_instance = str_field(provider_thread, "providerInstanceId").unwrap_or_default();
    let to_instance = str_field(run, "providerInstanceId").unwrap_or_default();
    let transfer = transfer_id("provider_resume_fallback", thread_id, thread_id);
    let history = history(connection, thread_id, None)?;
    let boundary = records.context_boundary();
    let from = boundary.max(1);
    let included = |source: &Value| {
        let ordinal = source["ordinal"].as_i64().unwrap_or(0);
        ordinal >= boundary
            && ordinal < run_ordinal
            && str_field(source, "status") != Some("rolled_back")
    };
    let to = records
        .runs
        .iter()
        .filter(|source| included(source))
        .filter_map(|source| source["ordinal"].as_i64())
        .fold(from, i64::max);
    let items: Vec<Value> = history
        .into_iter()
        .filter(|item| match str_field(item, "runId") {
            None => boundary == 0,
            Some(item_run) => records.run(item_run).is_some_and(included),
        })
        .collect();
    let handoff = handoff::prepare_provider_handoff(
        &ProviderHandoff {
            id: handoff_id(thread_id, from_instance, to_instance),
            thread_id,
            source_thread_id: None,
            target_run_id: run_id,
            transfer_id: json!(transfer),
            from_provider_thread_ids: vec![provider_thread_id.to_owned()],
            to_provider_thread_id: provider_thread_id,
            covered: (from, to),
            strategy: "full_thread_summary",
            created_at: now,
        },
        &items,
        &records.runs,
    );
    Ok((handoff, transfer))
}

/// `recoveryRecords`: the summary of the whole conversation for a fresh native session.
pub fn prepare_recovery(
    connection: &Connection,
    records: &Records,
    run: &Value,
    provider_thread: &Value,
    now: &str,
) -> rusqlite::Result<Recovery> {
    let (handoff, transfer) = recovery_handoff(connection, records, run, provider_thread, now)?;
    let thread_id = str_field(run, "threadId").unwrap_or_default();
    let run_id = str_field(run, "id").unwrap_or_default();
    let run_ordinal = run["ordinal"].as_i64().unwrap_or(0);
    let provider_thread_id = str_field(provider_thread, "id").unwrap_or_default();
    let from_instance = str_field(provider_thread, "providerInstanceId").unwrap_or_default();
    let to_instance = str_field(run, "providerInstanceId").unwrap_or_default();
    let previous = records.runs.iter().rev().find(|candidate| {
        str_field(candidate, "providerThreadId") == Some(provider_thread_id)
            && candidate["ordinal"].as_i64().unwrap_or(0) < run_ordinal
            && !candidate["startedAt"].is_null()
    });
    let item_id = ids::run_signal_item(run_id, "resume-fallback-handoff");
    let ordinal = allocate_run_start_position(connection, thread_id, &item_id, run_ordinal)?;
    let turn_item = json!({
        "id": item_id,
        "threadId": thread_id,
        "runId": run_id,
        "nodeId": run["rootNodeId"],
        "providerThreadId": provider_thread_id,
        "providerTurnId": null,
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": ordinal,
        "status": "completed",
        "title": "Recovered context",
        "startedAt": now,
        "completedAt": now,
        "updatedAt": now,
        "type": "handoff",
        "contextHandoffId": handoff["id"],
        "fromProviderThreadIds": handoff["fromProviderThreadIds"],
        "toProviderThreadId": handoff["toProviderThreadId"],
        "fromProviderInstanceIds": [from_instance],
        "toProviderInstanceId": to_instance,
        "fromModelSelections": previous.map_or_else(|| json!([]), |run| json!([run["modelSelection"]])),
        "toModel": run["modelSelection"]["model"],
        "strategy": handoff["strategy"],
        "summary": handoff["summaryText"],
    });
    let tag = |event: Event| event.run(Some(run_id)).instance(Some(to_instance));
    let events = vec![
        tag(Event::new(
            thread_id,
            "context-handoff.updated",
            now,
            handoff.clone(),
        )),
        tag(Event::new(
            thread_id,
            "context-transfer.updated",
            now,
            json!({
                "id": transfer,
                "type": "provider_handoff",
                "sourceThreadId": thread_id,
                "targetThreadId": thread_id,
                "sourcePoint": {"threadId": thread_id},
                "basePoint": null,
                "sourceProviderInstanceId": from_instance,
                "targetProviderInstanceId": to_instance,
                "targetRunId": run_id,
                "status": "resolved_portable",
                "resolution": {"strategy": "portable_context", "contextHandoffId": handoff["id"]},
                "createdBy": "system",
                "error": null,
                "createdAt": now,
                "updatedAt": now,
                "consumedAt": null,
            }),
        )),
    ];
    Ok(Recovery {
        handoff,
        events,
        turn_item,
    })
}

/// `withRecoveryHandoff`: the summary goes after handoffs from earlier runs and before this
/// run's own (a provider-switch delta, a merge-back), which are newer history.
pub fn with_recovery(handoffs: Vec<Value>, recovery: Value, run_id: &str) -> Vec<Value> {
    let (own, earlier): (Vec<Value>, Vec<Value>) = handoffs
        .into_iter()
        .partition(|handoff| str_field(handoff, "targetRunId") == Some(run_id));
    earlier
        .into_iter()
        .chain(std::iter::once(recovery))
        .chain(own)
        .collect()
}

/// What delivery to `native` already settled for this provider thread
/// (`handoffContextForThread`): the item ids it carried.
pub fn delivered_item_ids(
    records: &Records,
    provider_thread_id: &str,
    native: Option<&str>,
) -> HashSet<String> {
    records
        .handoffs
        .iter()
        .filter(|handoff| {
            str_field(handoff, "toProviderThreadId") == Some(provider_thread_id)
                && str_field(&handoff["delivery"], "nativeThreadId") == native
                && str_field(&handoff["delivery"], "status") != Some("pending")
        })
        .flat_map(|handoff| {
            handoff["delivery"]["itemIds"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|id| id.as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The runs `prepareRetryHandoff` retries: earlier runs on this provider thread that never got
/// to the provider (failed or interrupted before a turn was accepted, or cancelled with the
/// prompt dropped).
fn missed_runs<'a>(records: &'a Records, run: &Value) -> Vec<&'a Value> {
    let run_ordinal = run["ordinal"].as_i64().unwrap_or(0);
    let provider_thread_id = str_field(run, "providerThreadId");
    let delivered = records.accepted_attempt_ids();
    let dropped: HashSet<&str> = records
        .provider_turns
        .iter()
        .filter(|turn| turn["promptDropped"] == json!(true))
        .filter_map(|turn| str_field(turn, "runAttemptId"))
        .collect();
    records
        .runs
        .iter()
        .filter(|source| {
            let active = str_field(source, "activeAttemptId").unwrap_or_default();
            source["ordinal"].as_i64().unwrap_or(0) < run_ordinal
                && str_field(source, "providerThreadId") == provider_thread_id
                && match str_field(source, "status") {
                    Some("failed" | "interrupted") => true,
                    Some("cancelled") => dropped.contains(active),
                    _ => false,
                }
                && !delivered.contains(active)
        })
        .collect()
}

fn ids_of(runs: &[&Value]) -> Vec<String> {
    runs.iter()
        .filter_map(|source| str_field(source, "id").map(str::to_owned))
        .collect()
}

/// `prepareRetryHandoff(...).handoffs`: the missed runs' history not yet settled on
/// `loaded_native`, as one `delta_since_target_last_seen` handoff aimed at this run.
pub fn retry_handoff(
    connection: &Connection,
    records: &Records,
    run: &Value,
    loaded_native: Option<&str>,
    now: &str,
) -> rusqlite::Result<Option<Value>> {
    let thread_id = str_field(run, "threadId").unwrap_or_default();
    let provider_thread_id = str_field(run, "providerThreadId").unwrap_or_default();
    let instance = str_field(run, "providerInstanceId").unwrap_or_default();
    let missed = missed_runs(records, run);
    let (Some(first), Some(last)) = (missed.first(), missed.last()) else {
        return Ok(None);
    };
    let covered: HashSet<&str> = records
        .handoffs
        .iter()
        .filter(|handoff| {
            str_field(handoff, "toProviderThreadId") == Some(provider_thread_id)
                && str_field(&handoff["delivery"], "nativeThreadId") == loaded_native
                && str_field(&handoff["delivery"], "status") != Some("pending")
        })
        .flat_map(|handoff| {
            let delivery = &handoff["delivery"];
            delivery["itemIds"]
                .as_array()
                .into_iter()
                .flatten()
                .chain(delivery["omittedItemIds"].as_array().into_iter().flatten())
                .filter_map(Value::as_str)
        })
        .collect();
    let items: Vec<Value> = history(connection, thread_id, Some(&ids_of(&missed)))?
        .into_iter()
        .filter(|item| {
            !covered.contains(str_field(item, "id").unwrap_or_default())
                && handoff::historical_message(item).is_some()
        })
        .collect();
    if items.is_empty() {
        return Ok(None);
    }
    Ok(Some(handoff::prepare_provider_handoff(
        &ProviderHandoff {
            id: handoff_id(thread_id, instance, instance),
            thread_id,
            source_thread_id: None,
            target_run_id: str_field(run, "id").unwrap_or_default(),
            transfer_id: Value::Null,
            from_provider_thread_ids: vec![provider_thread_id.to_owned()],
            to_provider_thread_id: provider_thread_id,
            covered: (
                first["ordinal"].as_i64().unwrap_or(0),
                last["ordinal"].as_i64().unwrap_or(0),
            ),
            strategy: "delta_since_target_last_seen",
            created_at: now,
        },
        &items,
        &records.runs,
    )))
}

/// `prepareRetryHandoff(...).attachments`: history is text only, so a missed run's images ride
/// on prompts until a later run's prompt is accepted. Slash commands and a missed run's own
/// accepted attempt (which predates its unsent input) do not count as that prompt.
pub fn missed_attachments(
    connection: &Connection,
    records: &Records,
    run: &Value,
) -> rusqlite::Result<Vec<Value>> {
    let missed = missed_runs(records, run);
    if missed.is_empty() {
        return Ok(Vec::new());
    }
    let missed_ids = ids_of(&missed);
    let provider_thread_id = str_field(run, "providerThreadId");
    let delivered = records.accepted_attempt_ids();
    let mut last_prompt = 0;
    for attempt in &records.attempts {
        let (Some(attempt_id), Some(run_id)) =
            (str_field(attempt, "id"), str_field(attempt, "runId"))
        else {
            continue;
        };
        if str_field(attempt, "providerThreadId") != provider_thread_id
            || !delivered.contains(attempt_id)
            || missed_ids.iter().any(|id| id == run_id)
        {
            continue;
        }
        let Some(source) = records.run(run_id) else {
            continue;
        };
        let message = match str_field(source, "userMessageId") {
            Some(message_id) => super::sink::read_payload(
                connection,
                "orchestration_v2_projection_messages",
                "message_id",
                message_id,
            )?,
            None => None,
        };
        if message.is_some_and(|message| {
            handoff::is_slash_command(
                str_field(&message, "role").unwrap_or_default(),
                str_field(&message, "text").unwrap_or_default(),
            )
        }) {
            continue;
        }
        last_prompt = last_prompt.max(source["ordinal"].as_i64().unwrap_or(0));
    }
    let thread_id = str_field(run, "threadId").unwrap_or_default();
    Ok(history(connection, thread_id, Some(&missed_ids))?
        .into_iter()
        .filter(|item| {
            str_field(item, "type") == Some("user_message")
                && str_field(item, "runId").is_some_and(|id| records.ordinal_of(id) > last_prompt)
        })
        .flat_map(|item| item["attachments"].as_array().cloned().unwrap_or_default())
        .collect())
}

/// `latestNativeContextUsage`: the newest token report of an accepted turn on this native thread.
fn latest_native_usage<'a>(
    records: &'a Records,
    provider_thread: &Value,
) -> Option<(Value, &'a Value)> {
    let native = native_id(provider_thread)?;
    let provider_thread_id = str_field(provider_thread, "id")?;
    let mut latest: Option<(Value, &Value, &str)> = None;
    for turn in &records.provider_turns {
        let usage = &turn["tokenUsage"];
        let Some(attempt_id) = str_field(turn, "runAttemptId") else {
            continue;
        };
        if str_field(turn, "providerThreadId") != Some(provider_thread_id) || !usage.is_object() {
            continue;
        }
        let Some(attempt) = records
            .attempts
            .iter()
            .find(|attempt| str_field(attempt, "id") == Some(attempt_id))
        else {
            continue;
        };
        if str_field(attempt, "nativeThreadId") != Some(native)
            || str_field(attempt, "providerThreadId") != Some(provider_thread_id)
            || attempt["rootNodeId"] != turn["nodeId"]
        {
            continue;
        }
        let Some(run) = records.run(str_field(attempt, "runId").unwrap_or_default()) else {
            continue;
        };
        let reported = str_field(usage, "updatedAt").unwrap_or_default();
        if str_field(run, "status") == Some("rolled_back")
            || latest.as_ref().is_some_and(|(_, _, at)| *at >= reported)
        {
            continue;
        }
        let mut measured = json!({"usedTokens": usage["usedTokens"]});
        if usage["maxTokens"].as_i64().is_some_and(|max| max > 0) {
            measured["maxTokens"] = usage["maxTokens"].clone();
        }
        latest = Some((measured, &run["modelSelection"], reported));
    }
    latest.map(|(usage, selection, _)| (usage, selection))
}

/// What the session knows about a model's context (`getModelContextWindow`,
/// `canReuseContextUsage`).
#[derive(Clone, Copy, Default)]
pub struct ModelContext {
    /// The window of the model the run starts on.
    pub window: Option<i64>,
    /// Codex: another effort keeps the usage it reported.
    pub effort_keeps_usage: bool,
}

/// What `handoffContextForThread` derives for a turn on `loaded_native`.
pub struct HandoffUsage {
    /// The context usage the running provider thread carries (`contextUsageForHandoff`).
    pub carried: Option<Value>,
    /// `modelContextWindow`.
    window: Option<i64>,
}

fn without_effort(selection: &Value) -> Value {
    let mut selection = selection.clone();
    let mut options = selection["options"].as_array().cloned().unwrap_or_default();
    options.retain(|option| option["id"] != "reasoningEffort");
    selection["options"] = json!(options);
    selection
}

pub fn handoff_usage(
    records: &Records,
    run: &Value,
    provider_thread: &Value,
    loaded_native: Option<&str>,
    model: ModelContext,
) -> HandoffUsage {
    let provider_thread_id = str_field(provider_thread, "id").unwrap_or_default();
    let run_ordinal = run["ordinal"].as_i64().unwrap_or(0);
    let measured = latest_native_usage(records, provider_thread);
    let previous_selection = measured
        .as_ref()
        .map(|(_, selection)| *selection)
        .or_else(|| {
            records
                .runs
                .iter()
                .rev()
                .find(|source| {
                    source["ordinal"].as_i64().unwrap_or(0) < run_ordinal
                        && !source["startedAt"].is_null()
                        && str_field(source, "providerThreadId") == Some(provider_thread_id)
                })
                .map(|source| &source["modelSelection"])
        });
    let target = &run["modelSelection"];
    let same_selection = previous_selection.is_none_or(|selection| {
        selection["instanceId"] == target["instanceId"]
            && selection["model"] == target["model"]
            && selection.get("options").filter(|o| !o.is_null())
                == target.get("options").filter(|o| !o.is_null())
    });
    let reuse_telemetry = same_selection
        || (model.effort_keeps_usage
            && previous_selection.is_some_and(|selection| {
                super::switch::same_selection(&without_effort(selection), &without_effort(target))
            }));
    let same_native = loaded_native == native_id(provider_thread);
    let thread_usage = provider_thread
        .get("contextUsage")
        .filter(|usage| usage.is_object())
        .cloned();
    let previous_usage = match measured {
        Some((measured, _)) => {
            let mut merged = thread_usage.unwrap_or_else(|| json!({}));
            for (key, value) in measured.as_object().into_iter().flatten() {
                merged[key] = value.clone();
            }
            Some(merged)
        }
        None => thread_usage,
    };
    let carried = match &previous_usage {
        Some(usage) if same_native && same_selection => Some(usage.clone()),
        Some(usage) if same_native => {
            let reported = usage["maxTokens"].as_i64().filter(|max| *max > 0);
            let max = model.window.filter(|_| !reuse_telemetry).or(reported);
            let mut kept = json!({"usedTokens": usage["usedTokens"]});
            if let Some(max) = max {
                kept["maxTokens"] = json!(max);
            }
            Some(kept)
        }
        _ => None,
    };
    // The reported window holds when the usage carries over or the selection held.
    let reported = previous_usage
        .filter(|_| carried.is_some() || reuse_telemetry)
        .and_then(|usage| usage["maxTokens"].as_i64());
    HandoffUsage {
        carried,
        window: model.window.or(reported),
    }
}

/// `handoffContextForThread(...).budget`: the usage the turn starts with, else an estimate of
/// what the native session already holds.
#[allow(clippy::too_many_arguments)]
pub fn delivery_budget(
    connection: &Connection,
    records: &Records,
    run: &Value,
    provider_thread: &Value,
    loaded_native: Option<&str>,
    usage: &HandoffUsage,
    user_text: &str,
    attachments: &[Value],
) -> rusqlite::Result<i64> {
    let provider_thread_id = str_field(provider_thread, "id").unwrap_or_default();
    let same_native = loaded_native == native_id(provider_thread);
    let estimate = if usage
        .carried
        .as_ref()
        .is_some_and(|usage| usage["usedTokens"].is_number())
        || !same_native
    {
        0
    } else {
        let accepted_ids = records.accepted_attempt_ids();
        let native_runs: HashSet<&str> = records
            .attempts
            .iter()
            .filter(|attempt| {
                str_field(attempt, "providerThreadId") == Some(provider_thread_id)
                    && str_field(attempt, "id").is_some_and(|id| accepted_ids.contains(id))
                    && str_field(attempt, "nativeThreadId").is_some()
                    && str_field(attempt, "nativeThreadId") == loaded_native
            })
            .filter_map(|attempt| str_field(attempt, "runId"))
            .collect();
        let delivered = delivered_item_ids(records, provider_thread_id, loaded_native);
        let run_id = str_field(run, "id").unwrap_or_default();
        history(
            connection,
            str_field(run, "threadId").unwrap_or_default(),
            None,
        )?
        .iter()
        .filter(|item| {
            let item_run = str_field(item, "runId");
            item_run != Some(run_id)
                && ((str_field(item, "providerThreadId") == Some(provider_thread_id)
                    && item_run.is_some_and(|id| native_runs.contains(id)))
                    || delivered.contains(str_field(item, "id").unwrap_or_default()))
        })
        .map(|item| {
            let natively = str_field(item, "providerThreadId") == Some(provider_thread_id)
                && str_field(item, "runId").is_some_and(|id| native_runs.contains(id));
            let text = handoff::historical_message(item).map_or(0, |message| {
                handoff::estimate_text_tokens(str_field(&message, "text").unwrap_or_default())
            });
            let attachments = if natively && str_field(item, "type") == Some("user_message") {
                handoff::attachment_allowance(
                    item["attachments"]
                        .as_array()
                        .map_or(&[][..], Vec::as_slice),
                )
            } else {
                0
            };
            text + attachments
        })
        .sum()
    };
    Ok(handoff::budget(
        handoff::token_cap(),
        user_text,
        attachments,
        usage.carried.as_ref(),
        estimate,
        usage.window,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn records(runs: Vec<Value>, handoffs: Vec<Value>, slash: &[&str]) -> Records {
        Records {
            runs,
            attempts: Vec::new(),
            provider_turns: Vec::new(),
            handoffs,
            provider_thread_ids: Vec::new(),
            scheduled_fresh_runs: HashSet::new(),
            slash_command_runs: slash.iter().map(|id| (*id).to_owned()).collect(),
        }
    }

    /// A provider switch whose first prompt was a slash command left its handoff undelivered;
    /// the next turn on that provider thread carries it.
    #[test]
    fn a_slash_command_turn_defers_its_handoff() {
        let runs = vec![
            json!({"id": "r2", "ordinal": 2, "status": "completed", "providerThreadId": "pt"}),
            json!({"id": "r3", "ordinal": 3, "status": "starting", "providerThreadId": "pt"}),
        ];
        let handoff = json!({"id": "h", "status": "ready", "targetRunId": "r2",
            "toProviderThreadId": "pt", "fromProviderThreadIds": ["old"]});
        let deferred = records(runs.clone(), vec![handoff.clone()], &["r2"]);
        assert_eq!(
            pending_for_run(&deferred, &runs[1], &[]),
            vec![handoff.clone()]
        );
        let answered = records(runs.clone(), vec![handoff], &[]);
        assert!(pending_for_run(&answered, &runs[1], &[]).is_empty());
    }
}
