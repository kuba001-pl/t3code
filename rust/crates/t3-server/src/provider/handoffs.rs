//! Context handoffs at a provider turn start (`ProviderTurnStartService`): the recovery summary a
//! rolled-back ACP session needs, then delivery of the run's handoffs ahead of the prompt.

use std::sync::Arc;

use serde_json::Value;

use super::{ProviderError, Providers, RunStartContext, failed};
use crate::orchestration::handoff::{self, Delivery, Planned};
use crate::orchestration::handoff_turn::{self as turn, Records};
use crate::orchestration::manual_resume;
use crate::orchestration::sink::Event;
use crate::orchestration::start_note;
use crate::orchestration::str_field;
use crate::time::now_iso;

/// What a turn start hands the provider besides the user's text.
#[derive(Default)]
pub(crate) struct Handoffs {
    /// The "Recovered context" item, shown with the running transition.
    pub recovery_item: Option<Value>,
    pub delivery: Option<Delivery>,
    /// The context usage the running provider thread carries (`contextUsageForHandoff`).
    pub context_usage: Value,
    /// A side chat's framing note, prepended to its first prompt (`sideChatHandoff`).
    pub side_chat: Option<Value>,
    /// What the agent cannot know about its earlier turns (`restartNote`).
    pub note: String,
    /// The native thread the prompt goes to.
    pub native_thread_id: String,
    /// The run resumes a stopped turn and has no message of its own.
    resume: bool,
}

impl Handoffs {
    /// The running provider thread as the turn start writes it: its context usage, and for a
    /// native thread the adapter just created, only the fields the adapter's record has.
    /// `adapter_record`: the driver hands back its own record for a new native thread (Codex,
    /// Claude) rather than the stored row.
    pub fn shape_running_thread(
        &self,
        start: &RunStartContext,
        thread: &mut Value,
        adapter_record: bool,
    ) {
        thread["contextUsage"] = self.context_usage.clone();
        if adapter_record
            && start.provider_thread["nativeThreadRef"].is_null()
            && let Some(fields) = thread.as_object_mut()
        {
            fields.remove("pendingBackgroundTasks");
            fields.remove("goal");
            if fields.get("nativeMetadata").is_some_and(Value::is_null) {
                fields.remove("nativeMetadata");
            }
        }
    }

    /// Inserts the recovery item after the running provider thread, as Node's running write does.
    pub fn place_recovery_item(
        &self,
        start: &RunStartContext,
        run_id: &str,
        events: &mut Vec<Event>,
    ) {
        let Some(item) = &self.recovery_item else {
            return;
        };
        let at = events
            .iter()
            .position(|event| event.kind == "provider-thread.updated")
            .map_or(0, |index| index + 1);
        let event = Event::new(
            &start.thread_id,
            "turn-item.updated",
            str_field(item, "updatedAt").unwrap_or_default(),
            item.clone(),
        )
        .run(Some(run_id))
        .instance(Some(start.instance_id()));
        events.insert(at, event);
    }

    /// The handoffs marked `status` (`pending` before the prompt, `inline` once it is sent). A
    /// side chat's note is recorded only once its prompt is accepted.
    pub fn marked(&self, start: &RunStartContext, run_id: &str, status: &str) -> Vec<Event> {
        let now = now_iso();
        let handoffs = self
            .delivery
            .as_ref()
            .map(|delivery| delivery.marked(status, Some(run_id), &now))
            .unwrap_or_default();
        let mut events = handoff_events(start, run_id, &now, handoffs);
        if status == "inline" {
            events.extend(self.side_chat_told(start, run_id));
        }
        events
    }

    /// The handoffs as they were before a prompt the agent never got (`unsent`).
    pub fn unsent(&self, start: &RunStartContext, run_id: &str) -> Vec<Event> {
        let pending = self
            .delivery
            .as_ref()
            .map(|delivery| delivery.pending.clone())
            .unwrap_or_default();
        handoff_events(start, run_id, &now_iso(), pending)
    }

    /// The side chat's note, once a prompt carried it.
    pub fn side_chat_told(&self, start: &RunStartContext, run_id: &str) -> Vec<Event> {
        let Some(side_chat) = self
            .side_chat
            .as_ref()
            .filter(|_| !self.native_thread_id.is_empty())
        else {
            return Vec::new();
        };
        let now = now_iso();
        let mut record = side_chat.clone();
        record["toProviderThreadId"] = start.provider_thread["id"].clone();
        record["delivery"] = serde_json::json!({
            "nativeThreadId": self.native_thread_id,
            "status": "inline",
            "runId": run_id,
            "itemIds": [],
        });
        record["updatedAt"] = serde_json::json!(now);
        handoff_events(start, run_id, &now, vec![handoff::canonical(record)])
    }

    /// The history as Codex `thread/inject_items` takes it.
    pub fn injected_items(&self) -> Option<Value> {
        self.delivery.as_ref().map(|delivery| {
            handoff::history_response_items(&delivery.selected.messages, &delivery.selected.context)
        })
    }

    /// The prompt text: inline history and the notes ahead of the user's message
    /// (`withInlineContext`).
    pub fn prompt(&self, text: &str) -> String {
        self.with_context(text, self.delivery.as_ref().map(Delivery::context))
    }

    /// [`Handoffs::prompt`] for a provider that takes the history natively.
    pub fn framed(&self, text: &str) -> String {
        self.with_context(text, None)
    }

    /// Whether the provider continues its stopped turn by itself. A resume that has to tell the
    /// agent something is an ordinary prompt; `inline`: the prompt carries the history.
    pub fn resumes_natively(&self, start: &RunStartContext, inline: bool) -> bool {
        self.resume
            && start.attachments.is_empty()
            && self
                .context(
                    self.delivery
                        .as_ref()
                        .filter(|_| inline)
                        .map(Delivery::context),
                )
                .is_empty()
    }

    fn with_context(&self, text: &str, history: Option<String>) -> String {
        if handoff::is_slash_command("user", text) {
            return text.to_owned();
        }
        let text = if self.resume && text.is_empty() {
            manual_resume::RESUME_PROMPT
        } else {
            text
        };
        handoff::with_inline_context(&self.context(history), text)
    }

    fn context(&self, history: Option<String>) -> String {
        let side_chat = self
            .side_chat
            .as_ref()
            .and_then(|handoff| str_field(handoff, "summaryText").map(str::to_owned));
        let context: Vec<String> = [history, side_chat, Some(self.note.clone())]
            .into_iter()
            .flatten()
            .filter(|part| !part.is_empty())
            .collect();
        context.join("\n\n")
    }
}

/// The drivers with a resume of their own (`ProviderAdapterV2SessionRuntime.resumeTurn`).
fn resumes_turns(driver: &str) -> bool {
    matches!(driver, "codex" | "claudeAgent" | "cursor" | "opencode")
}

impl Providers {
    pub(super) fn model_context(&self, start: &RunStartContext) -> turn::ModelContext {
        match str_field(&start.provider_thread, "driver") {
            Some("claudeAgent") => turn::ModelContext {
                window: self.claude.model_window(
                    &super::claude_catalog::Scope::of(
                        &self.status.instance_entry(start.instance_id())["config"],
                    ),
                    start.instance_id(),
                    &start.run["modelSelection"],
                ),
                ..Default::default()
            },
            Some("codex") => turn::ModelContext {
                effort_keeps_usage: true,
                ..Default::default()
            },
            _ => turn::ModelContext::default(),
        }
    }

    /// The native turns of earlier stops nobody settled ([`Records::cut_turns`]), the latest first.
    pub(super) async fn cut_turns(
        &self,
        start: &RunStartContext,
    ) -> Result<Vec<String>, ProviderError> {
        let thread_id = start.thread_id.clone();
        let ordinal = start.run["ordinal"].as_i64().unwrap_or_default();
        let provider_thread = start.provider_thread.clone();
        let read = move |connection: &rusqlite::Connection| {
            let records = Records::load(connection, &thread_id)?;
            let cut = records.cut_turns(ordinal, &provider_thread);
            let native = |turn: &Value| {
                turn["nativeTurnRef"]["nativeId"]
                    .as_str()
                    .map(str::to_owned)
            };
            Ok(cut.iter().filter_map(|(_, turn)| native(turn)).collect())
        };
        Ok(self.engine.read(read).await?)
    }

    /// Settles the first `count` of [`Self::cut_turns`] as their stop would have: each request is
    /// marked dropped, and the context it was sent inline is taken back, so this turn sends all of
    /// it again.
    pub(super) async fn drop_cut_turns(
        &self,
        start: &RunStartContext,
        count: usize,
    ) -> Result<(), ProviderError> {
        let thread_id = start.thread_id.clone();
        let records = self
            .engine
            .read(move |connection| Records::load(connection, &thread_id))
            .await?;
        let ordinal = start.run["ordinal"].as_i64().unwrap_or_default();
        let mut dropped = records.cut_turns(ordinal, &start.provider_thread);
        dropped.truncate(count);
        let Some((earliest, _)) = dropped.last() else {
            return Ok(());
        };
        let now = now_iso();
        let event = |kind, run: &Value, node: Option<&str>, payload| {
            Event::new(&start.thread_id, kind, &now, payload)
                .run(str_field(run, "id"))
                .node(node)
                .instance(str_field(run, "providerInstanceId"))
        };
        let mut events: Vec<Event> = dropped
            .iter()
            .map(|(run, turn)| {
                let mut settled = (*turn).clone();
                settled["promptDropped"] = Value::Bool(true);
                let node = str_field(turn, "nodeId");
                event("provider-turn.updated", run, node, settled)
            })
            .collect();
        // Its attempt starts before it delivers anything, so later inline deliveries are its own.
        let attempt = records
            .attempts
            .iter()
            .find(|attempt| attempt["id"] == earliest["activeAttemptId"]);
        let started = attempt
            .and_then(|attempt| str_field(attempt, "startedAt"))
            .or(str_field(earliest, "startedAt"))
            .and_then(crate::time::parse_iso);
        for handoff in &records.handoffs {
            let owner = dropped
                .iter()
                .find(|(run, _)| handoff["targetRunId"] == run["id"])
                .map(|(run, _)| *run);
            let updated = str_field(handoff, "updatedAt").and_then(crate::time::parse_iso);
            let delivery = &handoff["delivery"];
            if delivery["status"] != "inline"
                || delivery["nativeThreadId"]
                    != start.provider_thread["nativeThreadRef"]["nativeId"]
                || !(owner.is_some() || started.is_some() && updated >= started)
            {
                continue;
            }
            let mut undelivered = handoff.clone();
            if let Some(fields) = undelivered.as_object_mut() {
                fields.shift_remove("delivery");
            }
            undelivered["updatedAt"] = Value::from(now.clone());
            let run = owner.unwrap_or(earliest);
            events.push(event("context-handoff.updated", run, None, undelivered));
        }
        self.engine
            .write(events, Vec::new())
            .await
            .map(drop)
            .map_err(|error| failed(error.to_string()))
    }

    /// Plans this turn's handoffs to the native thread `native`, writing the recovery records
    /// first when the rollback left a fresh session holding none of the kept turns.
    /// `truncates`: the provider rolls conversations back natively (Codex, Claude).
    pub(crate) async fn prepare_handoffs(
        self: &Arc<Self>,
        start: &RunStartContext,
        native: &str,
        truncates: bool,
        can_inject: bool,
    ) -> Result<Handoffs, ProviderError> {
        // Every driver plans its handoffs right before the running transition: past here an
        // interrupt reaches the provider turn instead of cancelling the start.
        if !self
            .starts
            .commit(str_field(&start.run, "id").unwrap_or_default())
        {
            return Err(ProviderError::StartCancelled);
        }
        let thread_id = start.thread_id.clone();
        let run = start.run.clone();
        let provider_thread = start.provider_thread.clone();
        let text = start.text.clone();
        let recover = start.recover;
        let attachments = start.attachments.clone();
        let resume = start.resume;
        let model = self.model_context(start);
        let native = native.to_owned();
        let native_thread_id = native.clone();
        let (events, recovery_item, planned, context_usage, side_chat, note, carries) = self
            .engine
            .write_raw(move |connection| {
                let records = Records::load(connection, &thread_id)?;
                let thread = crate::orchestration::sink::read_payload(
                    connection,
                    "orchestration_v2_projection_threads",
                    "thread_id",
                    &thread_id,
                )?
                .unwrap_or(Value::Null);
                let run_id = str_field(&run, "id").unwrap_or_default().to_owned();
                let side_chat_thread = thread["lineage"]["sideChat"] == serde_json::json!(true);
                let (side_chats, mut handoffs): (Vec<Value>, Vec<Value>) =
                    turn::pending_for_run(&records, &run, &records.provider_thread_ids)
                        .into_iter()
                        .partition(|handoff| {
                            side_chat_thread && handoff::is_side_chat_context(handoff)
                        });
                // Carried until a provider turn accepts it; a fresh session starts without it.
                let side_chat = side_chats
                    .into_iter()
                    .find(|handoff| handoff.get("delivery").is_none_or(Value::is_null))
                    .filter(|_| run["freshContext"] != serde_json::json!(true));
                let mut events = Vec::new();
                let mut item = None;
                if recover
                    || !truncates && turn::needs_recovery(&records, &provider_thread, &run, &thread)
                {
                    let recovery = turn::prepare_recovery(
                        connection,
                        &records,
                        &run,
                        &provider_thread,
                        &now_iso(),
                    )?;
                    handoffs = turn::with_recovery(handoffs, recovery.handoff, &run_id);
                    events = recovery.events;
                    item = Some(recovery.turn_item);
                }
                // The recovery summary already covers every earlier run in order.
                if item.is_none()
                    && let Some(retry) =
                        turn::retry_handoff(connection, &records, &run, Some(&native), &now_iso())?
                {
                    handoffs.push(retry);
                }
                let provider_thread_id = str_field(&provider_thread, "id").unwrap_or_default();
                let usage =
                    turn::handoff_usage(&records, &run, &provider_thread, Some(&native), model);
                let note = start_note::start_note(connection, &records, &run)?;
                let budget_text = if note.is_empty() {
                    text.clone()
                } else {
                    format!("{note}\n\n{text}")
                };
                let budget = turn::delivery_budget(
                    connection,
                    &records,
                    &run,
                    &provider_thread,
                    Some(&native),
                    &usage,
                    &budget_text,
                    &attachments,
                )?;
                let delivered =
                    turn::delivered_item_ids(&records, provider_thread_id, Some(&native));
                let planned = handoff::plan_delivery(
                    &handoffs,
                    Some(&native),
                    &thread_id,
                    budget,
                    handoff::is_slash_command("user", &text),
                    can_inject,
                    &delivered,
                );
                let carries = !handoffs.is_empty()
                    || !attachments.is_empty()
                    || side_chat.is_some()
                    || !note.is_empty();
                let usage = usage.carried.unwrap_or(Value::Null);
                Ok((
                    (events, item, planned, usage, side_chat, note, carries),
                    None,
                ))
            })
            .await?;
        self.engine
            .write(events, Vec::new())
            .await
            .map_err(|error| failed(error.to_string()))?;
        let driver = str_field(&start.provider_thread, "driver").unwrap_or_default();
        if resume && !carries && !resumes_turns(driver) {
            return Err(ProviderError::ResumeUnsupported);
        }
        let delivery = match planned.map_err(failed)? {
            Planned::Nothing => None,
            Planned::Deliver(delivery) => Some(delivery),
        };
        Ok(Handoffs {
            recovery_item,
            delivery,
            context_usage,
            side_chat,
            note,
            native_thread_id,
            resume,
        })
    }
}

/// Whether this turn's handoffs no longer fit beside what the native session holds while the whole
/// conversation fits a fresh one (`handoff_budget_exhausted`).
pub(super) fn outgrows_native_session(
    connection: &rusqlite::Connection,
    records: &Records,
    start: &RunStartContext,
    model: turn::ModelContext,
) -> rusqlite::Result<bool> {
    let (run, provider_thread) = (&start.run, &start.provider_thread);
    let Some(native) = provider_thread["nativeThreadRef"]["nativeId"].as_str() else {
        return Ok(false);
    };
    let run_id = str_field(run, "id").unwrap_or_default();
    let provider_thread_id = str_field(provider_thread, "id").unwrap_or_default();
    let mut handoffs = turn::pending_for_run(records, run, &records.provider_thread_ids);
    handoffs.retain(|handoff| !handoff::is_side_chat_context(handoff));
    let retry = turn::retry_handoff(connection, records, run, Some(native), &now_iso())?;
    if handoffs.is_empty() && retry.is_none() {
        return Ok(false);
    }
    let note = start_note::start_note(connection, records, run)?;
    let text = if note.is_empty() {
        start.text.clone()
    } else {
        format!("{note}\n\n{}", start.text)
    };
    let fits = |handoffs: &[Value], native: Option<&str>, model, defers: bool| {
        let usage = turn::handoff_usage(records, run, provider_thread, native, model);
        let budget = turn::delivery_budget(
            connection,
            records,
            run,
            provider_thread,
            native,
            &usage,
            &text,
            &start.attachments,
        )?;
        let delivered = turn::delivered_item_ids(records, provider_thread_id, native);
        let planned = handoff::plan_delivery(
            handoffs,
            native,
            &start.thread_id,
            budget,
            defers,
            false,
            &delivered,
        );
        Ok::<_, rusqlite::Error>(planned.is_ok())
    };
    let resumed: Vec<Value> = handoffs.iter().cloned().chain(retry).collect();
    let is_command = handoff::is_slash_command("user", &start.text);
    if fits(&resumed, Some(native), model, is_command)? {
        return Ok(false);
    }
    let (recovery, _) =
        turn::recovery_handoff(connection, records, run, provider_thread, &now_iso())?;
    let fresh = turn::with_recovery(handoffs, recovery, run_id);
    fits(&fresh, None, model, false)
}

pub(super) fn handoff_events(
    start: &RunStartContext,
    run_id: &str,
    now: &str,
    handoffs: Vec<Value>,
) -> Vec<Event> {
    handoffs
        .into_iter()
        .map(|handoff| {
            Event::new(&start.thread_id, "context-handoff.updated", now, handoff)
                .run(Some(run_id))
                .instance(Some(start.instance_id()))
        })
        .collect()
}
