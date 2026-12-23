//! A fork's first run on the provider (`ProviderTurnStartService.loadProviderThread` with a
//! native fork transfer): the adapter forks the source's native conversation, or, when that
//! cannot happen, the run starts a fresh session carrying the source's history.

use std::collections::HashSet;

use rusqlite::Connection;
use serde_json::{Value, json};

use super::{ProviderError, Providers, RunStartContext, failed};
use crate::orchestration::fork_dispatch::{self, Source};
use crate::orchestration::handoff::{self, ProviderHandoff};
use crate::orchestration::handoff_turn;
use crate::orchestration::sink::Event;
use crate::orchestration::{ids, parse_payload, str_field};
use crate::time::now_iso;

/// What `session.forkThread` takes (`ProviderAdapterV2ForkThreadInput`), plus the transfer.
#[derive(Clone)]
pub(crate) struct NativeFork {
    pub transfer: Value,
    pub source_thread_id: String,
    pub source_run: Value,
    pub source_provider_thread: Value,
    /// The source thread's provider turns, without rolled-back ones.
    pub source_provider_turns: Vec<Value>,
    pub provider_turn_id: Option<String>,
    /// The source run was a `/compact` command (`isCompactionCommandMessage`).
    pub compacted: bool,
    /// The source run finished and nothing later blocks a native fork.
    pub eligible: bool,
}

/// `isCompactionCommandMessage` for the message that started a run.
pub(crate) fn is_compaction_run(connection: &Connection, run: &Value) -> rusqlite::Result<bool> {
    let Some(message_id) = str_field(run, "userMessageId") else {
        return Ok(false);
    };
    let message = crate::orchestration::sink::read_payload(
        connection,
        "orchestration_v2_projection_messages",
        "message_id",
        message_id,
    )?;
    Ok(message.is_some_and(|message| {
        message["role"] == "user"
            && message["attachments"].as_array().is_none_or(Vec::is_empty)
            && str_field(&message, "text")
                .is_some_and(|text| text.trim().to_lowercase() == "/compact")
    }))
}

impl NativeFork {
    /// `nativeForkTransfer`: the run's pending, unresolved fork transfer.
    pub(crate) fn load(
        connection: &Connection,
        thread_id: &str,
        run: &Value,
    ) -> Result<Option<Self>, ProviderError> {
        let run_id = str_field(run, "id").unwrap_or_default();
        let mut statement = connection.prepare(
            "SELECT payload_json FROM orchestration_v2_projection_context_transfers
             WHERE target_thread_id = ?1 AND type = 'fork' ORDER BY rowid ASC",
        )?;
        let transfers: Vec<Value> = statement
            .query_map([thread_id], |row| row.get::<_, String>(0))?
            .filter_map(|row| row.ok().and_then(|text| parse_payload(&text).ok()))
            .collect();
        let Some(transfer) = transfers.into_iter().find(|transfer| {
            str_field(transfer, "targetRunId") == Some(run_id)
                && str_field(transfer, "status") == Some("pending")
                && transfer["resolution"].is_null()
        }) else {
            return Ok(None);
        };
        let source_thread_id = str_field(&transfer, "sourceThreadId")
            .unwrap_or_default()
            .to_owned();
        let source = Source::load(connection, &source_thread_id).map_err(|r| failed(r.0))?;
        let source_run = str_field(&transfer["sourcePoint"], "runId")
            .and_then(|id| source.run(id))
            .cloned();
        let source_provider_thread = source_run
            .as_ref()
            .and_then(|run| source.provider_thread_for(run))
            .cloned();
        let (Some(source_run), Some(source_provider_thread)) = (source_run, source_provider_thread)
        else {
            return Err(failed(format!(
                "Native fork transfer {} has no source provider execution.",
                str_field(&transfer, "id").unwrap_or_default()
            )));
        };
        let provider_turn_id = source
            .provider_turns
            .iter()
            .filter(|turn| {
                str_field(&source_run, "activeAttemptId").is_some()
                    && turn["runAttemptId"] == source_run["activeAttemptId"]
            })
            .max_by_key(|turn| turn["ordinal"].as_i64().unwrap_or(0))
            .or_else(|| {
                let named = source
                    .attempts
                    .iter()
                    .find(|attempt| attempt["id"] == source_run["activeAttemptId"])
                    .and_then(|attempt| str_field(attempt, "providerTurnId"))?;
                source
                    .provider_turns
                    .iter()
                    .find(|turn| str_field(turn, "id") == Some(named))
            })
            .and_then(|turn| str_field(turn, "id"))
            .map(str::to_owned);
        let source_ordinal = source_run["ordinal"].as_i64().unwrap_or(0);
        // The source may have started a turn after dispatch planned this fork.
        let busy = source.runs.iter().any(|run| {
            run["ordinal"].as_i64().unwrap_or(0) > source_ordinal
                && matches!(
                    str_field(run, "status"),
                    Some("preparing" | "starting" | "running" | "waiting")
                )
        });
        let capabilities = fork_dispatch::driver_capabilities(
            str_field(&source_provider_thread, "driver").unwrap_or_default(),
            str_field(&source_provider_thread, "providerInstanceId").unwrap_or_default(),
        )
        .unwrap_or(Value::Null);
        let boundary = provider_turn_id.as_deref().and_then(|id| {
            source
                .provider_turns
                .iter()
                .find(|turn| str_field(turn, "id") == Some(id))
        });
        let eligible = matches!(
            str_field(&source_run, "status"),
            Some("completed" | "waiting")
        ) && (!busy
            || fork_dispatch::can_fork_busy_source_natively(
                &capabilities,
                boundary.is_some_and(|turn| !turn["nativeTurnRef"].is_null()),
            ));
        // Rolled-back turns are no longer in the source conversation, so they cannot bound a fork.
        let rolled_back: HashSet<&str> = source
            .attempts
            .iter()
            .filter(|attempt| {
                source.runs.iter().any(|run| {
                    run["id"] == attempt["runId"] && str_field(run, "status") == Some("rolled_back")
                })
            })
            .filter_map(|attempt| str_field(attempt, "id"))
            .collect();
        let source_provider_turns = source
            .provider_turns
            .iter()
            .filter(|turn| {
                str_field(turn, "runAttemptId").is_none_or(|id| !rolled_back.contains(id))
            })
            .cloned()
            .collect();
        let compacted = is_compaction_run(connection, &source_run)?;
        Ok(Some(Self {
            transfer,
            source_thread_id,
            source_run,
            source_provider_thread,
            source_provider_turns,
            provider_turn_id,
            compacted,
            eligible,
        }))
    }

    /// The transfer consumed by the fork the run started on.
    pub(crate) fn consumed_event(&self, start: &RunStartContext, running: &Value) -> Event {
        let now = now_iso();
        let mut payload = self.transfer.clone();
        payload["targetProviderInstanceId"] = json!(start.instance_id());
        payload["targetRunId"] = start.run["id"].clone();
        payload["status"] = json!("consumed");
        payload["resolution"] = json!({
            "strategy": "native_fork",
            "providerThreadRef": running["nativeThreadRef"],
        });
        payload["error"] = Value::Null;
        payload["updatedAt"] = json!(now);
        payload["consumedAt"] = json!(now);
        Event::new(&start.thread_id, "context-transfer.updated", &now, payload)
            .run(str_field(&start.run, "id"))
            .driver(str_field(running, "driver"))
            .instance(Some(start.instance_id()))
    }
}

impl Providers {
    /// The source's history as a full summary for a fork that could not fork natively: the
    /// handoff, the transfer resolved to it and, when the native fork failed, the notice. The
    /// run then starts a fresh native session (`forceNewNativeThread`).
    pub(crate) async fn native_fork_fallback(
        &self,
        start: &mut RunStartContext,
        fork: &NativeFork,
        failure: Option<String>,
    ) -> Result<(), ProviderError> {
        let thread_id = start.thread_id.clone();
        let run = start.run.clone();
        let provider_thread = start.provider_thread.clone();
        let fork_owned = fork.clone();
        let root_node = start.root["id"].clone();
        let failed_fork = failure.is_some();
        let (handoff, events) = self
            .engine
            .read(move |connection| {
                let fork = fork_owned;
                let source = Source::load(connection, &fork.source_thread_id)
                    .map_err(|refusal| rusqlite::Error::InvalidParameterName(refusal.0))?;
                let thread = crate::orchestration::mutations::load_thread(connection, &thread_id)
                    .map_err(|refusal| rusqlite::Error::InvalidParameterName(refusal.0))?;
                let items =
                    fork_dispatch::fork_history_items(connection, &source, &fork.source_run, &thread)
                        .map_err(|refusal| rusqlite::Error::InvalidParameterName(refusal.0))?;
                let now = now_iso();
                let run_id = str_field(&run, "id").unwrap_or_default();
                let to_instance = str_field(&run, "providerInstanceId").unwrap_or_default();
                let from_instance =
                    str_field(&fork.source_run, "providerInstanceId").unwrap_or_default();
                let handoff = handoff::prepare_provider_handoff(
                    &ProviderHandoff {
                        id: handoff_turn::handoff_id(&thread_id, from_instance, to_instance),
                        thread_id: &thread_id,
                        source_thread_id: None,
                        target_run_id: run_id,
                        transfer_id: fork.transfer["id"].clone(),
                        from_provider_thread_ids: vec![
                            str_field(&fork.source_provider_thread, "id")
                                .unwrap_or_default()
                                .to_owned(),
                        ],
                        to_provider_thread_id: str_field(&provider_thread, "id")
                            .unwrap_or_default(),
                        covered: fork_dispatch::visible_delta_run_ordinals(&source.runs, &items),
                        strategy: "full_thread_summary",
                        created_at: &now,
                    },
                    &items,
                    &source.runs,
                );
                let tag = |event: Event| event.run(Some(run_id)).instance(Some(to_instance));
                let mut transfer = fork.transfer.clone();
                transfer["targetProviderInstanceId"] = json!(to_instance);
                transfer["status"] = json!("resolved_portable");
                transfer["resolution"] =
                    json!({"strategy": "portable_context", "contextHandoffId": handoff["id"]});
                transfer["error"] = Value::Null;
                transfer["updatedAt"] = json!(now);
                let mut events = vec![
                    tag(Event::new(
                        &thread_id,
                        "context-handoff.updated",
                        &now,
                        handoff.clone(),
                    )),
                    tag(Event::new(
                        &thread_id,
                        "context-transfer.updated",
                        &now,
                        transfer,
                    )),
                ];
                if let Some(failure) = &failure {
                    let mut statement = connection.prepare(
                        "SELECT COALESCE(MAX(ordinal), 0) FROM orchestration_v2_projection_turn_items
                         WHERE thread_id = ?1 AND run_id = ?2",
                    )?;
                    let last: i64 =
                        statement.query_row([thread_id.as_str(), run_id], |row| row.get(0))?;
                    events.push(tag(Event::new(
                        &thread_id,
                        "turn-item.updated",
                        &now,
                        json!({
                            "id": ids::run_signal_item(run_id, "native-fork-fallback"),
                            "threadId": thread_id,
                            "runId": run_id,
                            "nodeId": root_node,
                            "providerThreadId": provider_thread["id"],
                            "providerTurnId": null,
                            "nativeItemRef": null,
                            "parentItemId": null,
                            "ordinal": last.max(0) + 1,
                            "status": "completed",
                            "title": "Native fork failed",
                            "startedAt": now,
                            "completedAt": now,
                            "updatedAt": now,
                            "type": "system_notice",
                            "message": format!("Could not fork the source conversation natively ({failure}). Started a fresh session with its history."),
                        }),
                    )));
                }
                Ok((handoff, events))
            })
            .await?;
        self.engine
            .write(events, Vec::new())
            .await
            .map_err(|error| failed(error.to_string()))?;
        let mut handoff_ids = start.provider_thread["handoffIds"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        handoff_ids.push(handoff["id"].clone());
        start.provider_thread["handoffIds"] = json!(handoff_ids);
        start.provider_thread["forkedFrom"] = Value::Null;
        if failed_fork {
            start.provider_thread["nativeThreadRef"] = Value::Null;
        }
        Ok(())
    }
}
