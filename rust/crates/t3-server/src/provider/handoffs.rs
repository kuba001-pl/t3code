//! Context handoffs at a provider turn start (`ProviderTurnStartService`): the recovery summary a
//! rolled-back ACP session needs, then delivery of the run's handoffs ahead of the prompt.

use std::sync::Arc;

use serde_json::Value;

use super::{ProviderError, Providers, RunStartContext, failed};
use crate::orchestration::handoff::{self, Delivery, Planned};
use crate::orchestration::handoff_turn::{self as turn, Records};
use crate::orchestration::sink::Event;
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

    /// The handoffs marked `status` (`pending` before the prompt, `inline` once it is sent).
    pub fn marked(&self, start: &RunStartContext, run_id: &str, status: &str) -> Vec<Event> {
        let Some(delivery) = &self.delivery else {
            return Vec::new();
        };
        let now = now_iso();
        delivery
            .marked(status, Some(run_id), &now)
            .into_iter()
            .map(|handoff| {
                Event::new(&start.thread_id, "context-handoff.updated", &now, handoff)
                    .run(Some(run_id))
                    .instance(Some(start.instance_id()))
            })
            .collect()
    }

    /// The history as Codex `thread/inject_items` takes it.
    pub fn injected_items(&self) -> Option<Value> {
        self.delivery.as_ref().map(|delivery| {
            handoff::history_response_items(&delivery.selected.messages, &delivery.selected.context)
        })
    }

    /// The prompt text: inline history ahead of the user's message (`withInlineContext`).
    pub fn prompt(&self, text: &str) -> String {
        match &self.delivery {
            Some(delivery) if !handoff::is_slash_command("user", text) => {
                handoff::with_inline_context(&delivery.context(), text)
            }
            _ => text.to_owned(),
        }
    }
}

impl Providers {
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
        let native = native.to_owned();
        let (events, recovery_item, planned, context_usage) = self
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
                let mut handoffs =
                    turn::pending_for_run(&records, &run, &records.provider_thread_ids);
                let mut events = Vec::new();
                let mut item = None;
                if !truncates && turn::needs_recovery(&records, &provider_thread, &run, &thread) {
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
                let usage = turn::handoff_usage(&records, &run, &provider_thread, Some(&native))
                    .0
                    .unwrap_or(Value::Null);
                let budget = turn::delivery_budget(
                    connection,
                    &records,
                    &run,
                    &provider_thread,
                    Some(&native),
                    &text,
                    &[],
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
                Ok(((events, item, planned, usage), None))
            })
            .await?;
        self.engine
            .write(events, Vec::new())
            .await
            .map_err(|error| failed(error.to_string()))?;
        let delivery = match planned.map_err(failed)? {
            Planned::Nothing => None,
            Planned::Deliver(delivery) => Some(delivery),
        };
        Ok(Handoffs {
            recovery_item,
            delivery,
            context_usage,
        })
    }
}
