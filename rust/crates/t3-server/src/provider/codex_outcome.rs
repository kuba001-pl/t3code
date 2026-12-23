//! What happens to a Codex turn besides its content: provider retries and the failure they can
//! end in (`makeRootTerminalEvent`), compaction, hook notices and auto-review denials.

use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::Duration;

use jiff::tz::TimeZone;
use regex::Regex;
use serde_json::{Value, json};
use tokio::time::Instant;

use super::codex_adapter::{CodexContext, CodexTurn, DRIVER, turn_item_id};
use super::codex_failure::{
    describe, http_status, info_code, is_usage_limit, message_reset, needs_evidence, reset_at,
    terminal_class,
};
use super::failure::{self, Failure};
use crate::orchestration::sink::Event;
use crate::time::{format_iso, now_iso};

const CAPACITY_MAX_RETRIES: u32 = 5;

/// An error as Codex reported it, and how T3 shows it.
#[derive(Clone)]
struct Reported {
    message: String,
    code: Option<String>,
    details: Option<String>,
    info: Value,
    failure: Value,
}

/// A running retry, with the native turn its row belongs to: a continuation keeps the row on the
/// turn that failed.
#[derive(Clone)]
struct Retry {
    error: Reported,
    retry: Value,
    started_at: String,
    deadline: Instant,
    row: String,
    provider_turn_id: String,
    continued: bool,
}

/// A retry on its way from a failed turn to the one that goes on with its work.
pub(crate) struct OpenRetry(Option<Retry>);

#[derive(Default)]
pub(crate) struct Outcome {
    retry: Option<Retry>,
    latest: Option<Reported>,
    /// Retry episodes that recovered; each later one gets a row of its own.
    recovered: u32,
    /// Compactions still running, with their start.
    compactions: Vec<(String, String)>,
    /// Why a hook stopped the turn.
    pub(crate) hook_stop: Option<String>,
    /// Auto-review's rationale by the command it denied; the declined item arrives after it.
    denials: HashMap<String, String>,
    capacity_attempts: u32,
    late_interrupts: u32,
}

/// `parseCodexRetryProgress`: "Reconnecting... 2/5".
fn progress(message: &str) -> Option<(i64, i64)> {
    static PROGRESS: LazyLock<Regex> = LazyLock::new(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"(?-u:\b)([0-9]+)\s*/\s*([0-9]+)(?-u:\b)").expect("a valid built-in pattern")
    });
    let found = PROGRESS.captures(message)?;
    let (attempt, max) = (found[1].parse().ok()?, found[2].parse().ok()?);
    (attempt >= 1 && max >= 1).then_some((attempt, max))
}

/// A proxy can reject an interrupt after its response ended. Codex reads that error on the next
/// request, after recording the steer.
fn is_late_interrupt(message: &str) -> bool {
    serde_json::from_str::<Value>(message).is_ok_and(|error| {
        error["type"] == "error"
            && error["status"] == 400
            && error["error"]["type"] == "invalid_request_error"
            && error["error"]["message"] == "no active upstream websocket for response.interrupt"
    })
}

fn trimmed(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

impl CodexTurn {
    fn failure_key(&self) -> String {
        let key = format!("terminal-failure:{}", self.ctx.provider_turn_id);
        match self.outcome.recovered {
            0 => key,
            recovered => format!("{key}:{recovered}"),
        }
    }

    /// A row of the turn itself (`nodeId` is its root).
    fn turn_row(&mut self, native_id: &str, status: &str, at: &str, extra: Value) -> Event {
        let started_at = self.started_at(native_id);
        let node = self.ctx.root_node_id.clone();
        let completed_at = if status == "running" {
            Value::Null
        } else {
            json!(at)
        };
        let item = self.base_item(
            native_id,
            &turn_item_id(native_id),
            &node,
            status,
            &started_at,
            &completed_at,
            at,
            extra,
        );
        self.event("turn-item.updated", Some(&node), item)
    }

    /// `makeProviderRetryTurnItem`.
    fn failure_row(
        &mut self,
        key: &str,
        status: &str,
        failure: &Value,
        retry: Option<&Retry>,
    ) -> Event {
        let mut extra = json!({"type": "error", "title": failure::row_title(status, failure),
            "failure": failure});
        if let Some(retry) = retry {
            extra["retry"] = retry.retry.clone();
        }
        let mut row = self.turn_row(key, status, &now_iso(), extra);
        row.payload["nativeItemRef"] = Value::Null;
        if let Some(retry) = retry {
            row.payload["startedAt"] = json!(retry.started_at);
            row.payload["providerTurnId"] = json!(retry.provider_turn_id);
        }
        row
    }

    fn retry_row(&mut self, retry: &Retry, status: &str) -> Event {
        self.failure_row(
            &retry.row.clone(),
            status,
            &retry.error.failure,
            Some(retry),
        )
    }

    /// Codex's `error` notification: a retry it announces, or the reason the turn is about to fail.
    pub(crate) fn on_error(&mut self, params: &Value) -> Vec<Event> {
        let error = &params["error"];
        let info = error["codexErrorInfo"].clone();
        let code = info_code(&info).map(str::to_owned);
        let message = error["message"].as_str().unwrap_or_default().to_owned();
        let details = trimmed(&error["additionalDetails"]);
        let retries = params["willRetry"] == true;
        let class = if !retries {
            terminal_class(&info, code.as_deref())
        } else if is_usage_limit(code.as_deref(), &info) {
            "usage_limit"
        } else if code
            .as_deref()
            .is_some_and(|code| code.starts_with("http") || code.starts_with("responseStream"))
        {
            "transport_error"
        } else {
            "provider_error"
        };
        let failure = describe(
            Failure {
                class: Some(class),
                message: Some(details.unwrap_or(&message)),
                code: code.as_deref(),
                retryable: retries.then_some(true),
                reset_at: None,
            },
            error,
        );
        let raw_details = details.and(error["additionalDetails"].as_str());
        let reported = Reported {
            details: Some(raw_details.unwrap_or(&message).to_owned()),
            message,
            code,
            info,
            failure,
        };
        if !retries {
            self.outcome.latest = Some(reported);
            return Vec::new();
        }
        self.note_retried_answers();
        let previous = self.outcome.retry.take();
        let counted = progress(&reported.message);
        let attempt = counted.map_or_else(
            || {
                previous
                    .as_ref()
                    .and_then(|retry| retry.retry["attempt"].as_i64())
                    .unwrap_or(0)
                    + 1
            },
            |(attempt, _)| attempt,
        );
        // Codex drops the count once it starts waiting for the network, which has no limit.
        let retry = json!({"attempt": attempt, "maxAttempts": counted.map(|(_, max)| max),
            "retryDelayMs": null});
        let retry = self.next_retry(previous, reported, retry);
        let row = self.retry_row(&retry, "running");
        self.outcome.retry = Some(retry);
        vec![row]
    }

    fn next_retry(&self, previous: Option<Retry>, error: Reported, retry: Value) -> Retry {
        match previous {
            Some(previous) => Retry {
                error,
                retry,
                ..previous
            },
            None => Retry {
                error,
                retry,
                started_at: now_iso(),
                deadline: Instant::now() + failure::RETRY_BUDGET,
                row: self.failure_key(),
                provider_turn_id: self.ctx.provider_turn_id.clone(),
                continued: false,
            },
        }
    }

    /// `completeProviderRetry`: the turn made progress again.
    pub(crate) fn recover(&mut self) -> Vec<Event> {
        let Some(retry) = self.outcome.retry.take() else {
            return Vec::new();
        };
        let row = self.retry_row(&retry, "completed");
        self.outcome.recovered += 1;
        vec![row]
    }

    /// When a retry that stays silent fails the turn.
    pub(crate) fn retry_deadline(&self) -> Option<Instant> {
        self.outcome.retry.as_ref().map(|retry| retry.deadline)
    }

    /// `watchProviderRetry`: the retry ran out of time, so its error is the turn's failure.
    pub(crate) fn fail_stalled_retry(&mut self) {
        if self.outcome.latest.is_none()
            && let Some(retry) = &self.outcome.retry
        {
            let mut error = retry.error.clone();
            error.failure["retryable"] = json!(false);
            if http_status(&error.info) == Some(429) {
                error.failure["class"] = json!("usage_limit");
            }
            error.info = Value::Null;
            self.outcome.latest = Some(error);
        }
    }

    /// `retryTerminalFailure`: a turn the model's capacity, or a late interrupt, failed goes on in
    /// a new native turn after the returned delay.
    pub(crate) fn retry_failed_turn(&mut self, error: &Value) -> Option<(Duration, Event)> {
        let latest = self.outcome.latest.clone();
        let info = &error["codexErrorInfo"];
        let code = if info.is_null() {
            latest.as_ref().and_then(|latest| latest.code.clone())
        } else {
            info_code(info).map(str::to_owned)
        };
        let message = error["message"]
            .as_str()
            .or(latest.as_ref().map(|latest| latest.message.as_str()));
        let (attempts, max) = if code.as_deref() == Some("serverOverloaded") {
            (&mut self.outcome.capacity_attempts, CAPACITY_MAX_RETRIES)
        } else if code.as_deref() == Some("other")
            && self.prompt_recorded
            && message.is_some_and(is_late_interrupt)
        {
            (&mut self.outcome.late_interrupts, 1)
        } else {
            return None;
        };
        let attempt = *attempts + 1;
        let delay = Duration::from_millis((2_000 << (attempt - 1).min(4)).min(30_000));
        let expires = self
            .outcome
            .retry
            .as_ref()
            .is_some_and(|retry| retry.deadline <= Instant::now() + delay);
        if attempt > max || expires {
            return None;
        }
        *attempts = attempt;
        let shown = latest
            .as_ref()
            .and_then(|latest| latest.failure["message"].as_str())
            .or(error["message"].as_str());
        let reported = Reported {
            message: message
                .unwrap_or("Selected model is at capacity.")
                .to_owned(),
            details: None,
            info: Value::Null,
            failure: Failure {
                class: Some("provider_error"),
                message: shown,
                code: code.as_deref(),
                retryable: Some(true),
                reset_at: None,
            }
            .build(),
            code,
        };
        let previous = self.outcome.retry.take();
        let retry = json!({"attempt": attempt, "maxAttempts": max,
            "retryDelayMs": delay.as_millis() as u64});
        let mut retry = self.next_retry(previous, reported, retry);
        retry.continued = true;
        let row = self.retry_row(&retry, "running");
        self.outcome.retry = Some(retry);
        Some((delay, row))
    }

    /// The turn Codex starts to go on with this one's work; an open retry stays open.
    pub(crate) fn retry_as(&mut self, ctx: CodexContext, retry: OpenRetry) -> Self {
        let mut next = Self::new(ctx);
        next.outcome.retry = retry.0;
        next.outcome.capacity_attempts = self.outcome.capacity_attempts;
        next.outcome.late_interrupts = self.outcome.late_interrupts;
        next
    }

    /// Takes the open retry off a turn that ends to be retried.
    pub(crate) fn detach_retry(&mut self) -> OpenRetry {
        OpenRetry(self.outcome.retry.take())
    }

    /// The new turn could not start, so the retry failed with this one.
    pub(crate) fn fail_retry(&mut self, retry: OpenRetry) -> Vec<Event> {
        self.outcome.retry = retry.0;
        self.end_retry("failed")
    }

    /// The retry row of a turn that ends. A failed turn's own row says the same, so only a retry
    /// carried over from an earlier native turn, or a subagent's, is closed for it.
    pub(crate) fn end_retry(&mut self, status: &str) -> Vec<Event> {
        let Some(retry) = &self.outcome.retry else {
            return Vec::new();
        };
        if status == "failed" && !retry.continued && !self.ctx.child {
            return Vec::new();
        }
        let retry = retry.clone();
        let status = if status == "failed" && retry.provider_turn_id != self.ctx.provider_turn_id {
            "interrupted"
        } else {
            status
        };
        vec![self.retry_row(&retry, status)]
    }

    /// `makeRootTerminalEvent`'s failure: Codex's notification says more than the turn's error,
    /// so it wins unless the two disagree.
    pub(crate) fn terminal_failure(
        &self,
        error: &Value,
        failed_at: &str,
        limits: &Value,
        zone: &TimeZone,
    ) -> Value {
        let retry = self.outcome.retry.as_ref();
        let latest = self.outcome.latest.as_ref();
        let previous = latest.or(retry.map(|retry| &retry.error));
        let message = error["message"].as_str();
        let info = &error["codexErrorInfo"];
        let code = info_code(info);
        let class = terminal_class(info, code);
        let classified = code.is_some() && !needs_evidence(info, code);
        let agrees = |previous: &&Reported| {
            message.is_none_or(|message| message == previous.message)
                && code.is_none_or(|code| Some(code) == previous.code.as_deref())
                && (!classified || previous.failure["class"] == class)
        };
        let mut failure = previous.filter(agrees).map_or_else(
            || {
                let failure = Failure {
                    class: Some(class),
                    message,
                    code,
                    ..Failure::default()
                };
                describe(failure, &error["message"])
            },
            |previous| previous.failure.clone(),
        );
        let transport = |failure: &Value| failure["class"] == "transport_error";
        // Codex reports an exhausted stream error as `other` with the same details.
        let silent = needs_evidence(info, failure["code"].as_str())
            && failure["class"] == "provider_error"
            && latest.is_none_or(|latest| {
                transport(&latest.failure) || needs_evidence(&latest.info, latest.code.as_deref())
            });
        let was_transport = retry.is_some_and(|retry| {
            message.is_some()
                && message == retry.error.details.as_deref()
                && terminal_class(&retry.error.info, retry.error.code.as_deref())
                    == "transport_error"
        }) || latest.is_some_and(|latest| {
            transport(&latest.failure) && message == Some(latest.message.as_str())
        });
        if silent && was_transport {
            failure["class"] = json!("transport_error");
        }
        if failure["class"] == "usage_limit" {
            let reset = reset_at(&failure, limits).or_else(|| {
                (!super::codex_failure::is_sharing_cap(&failure))
                    .then(|| {
                        message_reset(
                            failure["message"].as_str().unwrap_or_default(),
                            failed_at,
                            zone,
                        )
                    })
                    .flatten()
            });
            failure["resetAt"] = json!(reset);
        }
        failure
    }

    /// The failed turn's error row (`makeProviderFailureTurnItem`).
    pub(crate) fn failure_item(&mut self, failure: &Value) -> Event {
        let retry = self.outcome.retry.take();
        let key = self.failure_key();
        let mut row = self.failure_row(&key, "failed", failure, retry.as_ref());
        row.payload["providerTurnId"] = json!(self.ctx.provider_turn_id);
        row
    }

    /// `emitCompactionItem`.
    pub(crate) fn on_compaction(&mut self, id: &str, status: &str, at: &str) -> Event {
        let title = match status {
            "running" => "Compacting context",
            "completed" => "Context compacted",
            "failed" => "Context compaction failed",
            _ => "Context compaction stopped",
        };
        self.outcome
            .compactions
            .retain(|(running, _)| running != id);
        if status == "running" {
            self.outcome
                .compactions
                .push((id.to_owned(), at.to_owned()));
        }
        self.start_position(id, at);
        self.turn_row(
            id,
            status,
            at,
            json!({"type": "compaction", "driver": DRIVER, "title": title}),
        )
    }

    /// A failed compaction can end the turn without `item/completed`.
    pub(crate) fn end_compactions(&mut self, status: &str, at: &str) -> Vec<Event> {
        std::mem::take(&mut self.outcome.compactions)
            .into_iter()
            .map(|(id, _)| self.on_compaction(&id, status, at))
            .collect()
    }

    /// `hook/completed`: a warning becomes a row; a stop is kept for the turn's end.
    pub(crate) fn on_hook(&mut self, run: &Value) -> Vec<Event> {
        let entries = |kind: &str| {
            let texts: Vec<&str> = run["entries"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|entry| entry["kind"] == kind)
                .filter_map(|entry| trimmed(&entry["text"]))
                .collect();
            (!texts.is_empty()).then(|| texts.join("\n"))
        };
        let source = run["source"]
            .as_str()
            .map_or_else(String::new, |source| format!(" ({source})"));
        let label = format!(
            "{} hook{source}",
            run["eventName"].as_str().unwrap_or_default()
        );
        let mut events = Vec::new();
        if let Some(warning) = entries("warning") {
            // The run id names the handler, so a hook that fires twice needs a count.
            let native_id = format!(
                "hook-warning:{}:{}:{}",
                self.ctx.provider_turn_id,
                run["id"].as_str().unwrap_or_default(),
                self.positions()
            );
            let at = self.started_at(&native_id);
            let mut row = self.turn_row(
                &native_id,
                "completed",
                &at,
                json!({"type": "system_notice", "title": label, "message": warning}),
            );
            row.payload["nativeItemRef"]["strength"] = json!("weak");
            events.push(row);
        }
        if run["status"] == "stopped"
            && let Some(reason) = entries("stop")
        {
            self.outcome.hook_stop = Some(format!("{label}: {reason}"));
        }
        events
    }

    /// `item/autoApprovalReview/completed`.
    pub(crate) fn on_auto_review(&mut self, params: &Value) {
        if params["review"]["status"] == "denied"
            && let Some(item) = trimmed(&params["targetItemId"])
            && let Some(rationale) = trimmed(&params["review"]["rationale"])
        {
            self.outcome.denials.insert(
                item.to_owned(),
                format!("Auto-review denied this command: {rationale}"),
            );
        }
    }

    /// Why auto-review declined a command, once.
    pub(crate) fn take_denial(&mut self, item_id: &str) -> Option<String> {
        self.outcome.denials.remove(item_id)
    }
}

/// Epoch milliseconds from a notification, else now.
pub(crate) fn event_time(ms: &Value) -> String {
    ms.as_i64().map_or_else(now_iso, format_iso)
}
