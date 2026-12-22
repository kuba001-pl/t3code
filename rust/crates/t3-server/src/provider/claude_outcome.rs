//! How a Claude turn goes wrong or pauses: API retries, usage limits, compaction, notices, and
//! what a result says about the turn (`terminalStatusFromResult`, `providerFailureFromResult`).

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use super::claude_adapter::{ClaudeTurn, native_ref, turn_item_id};
use super::failure::{self, Failure};
use crate::orchestration::sink::Event;
use crate::time::{format_iso, now_iso, now_ms};

const CONTEXT_WINDOW_FULL: &str = "Claude stopped: the prompt exceeds the model's context window. Run /compact or start a new thread.";
const USAGE_LIMITED: &str =
    "Claude usage limit reached. Send the message again once the limit resets.";
const MAX_LIMIT_WAIT_MS: i64 = 30 * 24 * 60 * 60 * 1000;

#[derive(Clone)]
struct Retry {
    retry: Value,
    failure: Value,
    started_at: String,
}

/// The limit a blocked reply names: its type when the reply carries one, and its reset.
type AssistantLimit = (Option<String>, Option<String>);

#[derive(Default)]
pub(crate) struct Outcome {
    /// The prompt is `/compact`, so the turn is the compaction itself.
    pub(crate) compact_command: bool,
    /// `claudeSignedOutMessage` for this turn's configuration.
    pub(crate) signed_out: String,
    /// The model `seven_day_overage_included` limits.
    pub(crate) overage_model: Option<String>,
    retry: Option<Retry>,
    /// When a silent retry fails the turn (`PROVIDER_RETRY_BUDGET_MS`).
    retry_deadline: Option<tokio::time::Instant>,
    /// When an unanswered request fails the turn (`unansweredRequestWatch`).
    request_deadline: Option<tokio::time::Instant>,
    /// The retry's error once its budget ran out: the stop that follows is a failure.
    pub(crate) budget_failure: Option<Value>,
    compaction: Option<Value>,
    /// The last compaction failed, with the CLI's reason.
    compaction_failure: Option<Option<String>>,
    /// The context size a compaction left, until the next measured usage.
    pub(crate) compaction_tokens: Option<i64>,
    notices: HashSet<String>,
    /// Rejected limit types and when each resets (`rejectedRateLimitTypes`, `rateLimitResetTimes`).
    limits: Vec<(String, Option<String>)>,
    announced: HashSet<String>,
    assistant_limit: Option<AssistantLimit>,
    auth_failure: bool,
    /// Assistant text reached the thread, so a result's text only repeats it.
    pub(crate) emitted: bool,
    /// Result text shown when the turn emitted no reply of its own: its item id and text.
    fallback: Option<(String, String)>,
    earlier_fallback: String,
}

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn join_text(earlier: &str, text: &str) -> String {
    if earlier.is_empty() || text.is_empty() {
        format!("{earlier}{text}")
    } else {
        format!("{earlier}\n\n{text}")
    }
}

/// `claudeUsageLimitResetAt`.
pub(super) fn reset_time(resets_at: &Value) -> Option<String> {
    let ms = resets_at.as_f64()? * 1000.0;
    (ms > 0.0 && ms < 8.64e15).then(|| format_iso(ms as i64))
}

fn overage_allowed(info: &Value) -> bool {
    matches!(
        info["overageStatus"].as_str(),
        Some("allowed" | "allowed_warning")
    ) || info["isUsingOverage"] == true
        || info["overageInUse"] == true
}

/// `describeClaudeUsageLimit`.
fn describe_limit(info: &Value, overage: Option<&str>, now: i64) -> String {
    let named = overage.map(|model| format!("7-day {model} "));
    let label = match info["rateLimitType"].as_str() {
        Some("five_hour") => "5-hour ",
        Some("seven_day") => "7-day ",
        Some("seven_day_opus") => "7-day Opus ",
        Some("seven_day_sonnet") => "7-day Sonnet ",
        Some("seven_day_overage_included") => named.as_deref().unwrap_or("7-day model "),
        Some("overage") => "overage ",
        _ => "",
    };
    let wait = info["resetsAt"]
        .as_f64()
        .map(|at| (at * 1000.0) as i64 - now)
        .filter(|wait| *wait > 0 && *wait <= MAX_LIMIT_WAIT_MS)
        .map(|wait| {
            let minutes = (wait + 59_999) / 60_000;
            match (minutes / 60, minutes % 60) {
                (0, minutes) => format!(" in {minutes}m"),
                (hours, 0) => format!(" in {hours}h"),
                (hours, minutes) => format!(" in {hours}h {minutes}m"),
            }
        })
        .unwrap_or_default();
    format!("Claude usage limit reached. This turn is paused until the {label}limit resets{wait}.")
}

/// `terminalResultError`.
fn terminal_error(reason: &Value, hint: Option<&str>) -> Option<String> {
    let hinted = |default: &str| hint.unwrap_or(default).to_owned();
    let text = match reason.as_str()? {
        "api_error" => return Some(hinted("Claude gave up after repeated API errors.")),
        "malformed_tool_use_exhausted" => "Claude gave up after repeated malformed tool calls.",
        "budget_exhausted" => "Claude stopped: the turn's token budget was exhausted.",
        "structured_output_retry_exhausted" => {
            "Claude could not produce the requested structured output."
        }
        "tool_deferred_unavailable" => {
            "Claude could not resume a deferred tool call: the tool is no longer available."
        }
        "turn_setup_failed" => "Claude could not start the turn.",
        // A blocking limit also means a full context; only rate-limit evidence sets the hint.
        "blocking_limit" => return Some(hinted(CONTEXT_WINDOW_FULL)),
        "rapid_refill_breaker" => {
            "Claude stopped: the context refilled too quickly after compaction."
        }
        "prompt_too_long" => CONTEXT_WINDOW_FULL,
        "image_error" => "Claude stopped: an image in the conversation could not be processed.",
        "model_error" => "Claude stopped: the model returned an error.",
        _ => return None,
    };
    Some(text.to_owned())
}

fn error_lines(result: &Value) -> impl Iterator<Item = &str> {
    result["errors"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

/// `terminalStatusFromResult`.
fn terminal_status(result: &Value, hint: Option<&str>) -> &'static str {
    // An abort reason overrides a success envelope.
    if matches!(
        result["terminal_reason"].as_str(),
        Some("aborted_tools" | "aborted_streaming")
    ) {
        return "interrupted";
    }
    if result["subtype"] == "success" {
        let failed = result["api_error_status"] == 529
            || result["api_error_status"] == 429
            || terminal_error(&result["terminal_reason"], hint).is_some()
            || (result["is_error"] == true && hint.is_some());
        return if failed { "failed" } else { "completed" };
    }
    let text = error_lines(result)
        .collect::<Vec<_>>()
        .join("\n")
        .to_lowercase();
    if text.contains("interrupt") {
        "interrupted"
    } else if text.contains("cancel") {
        "cancelled"
    } else {
        "failed"
    }
}

const RESET_AFTER: &str = r"\(reset after (?:(\d+)h ?)?(?:(\d+)m ?)?(?:(\d+)s)?\)";
static GATEWAY_COOLDOWN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(&format!(r#"^API Error: 503 \[[^\]\r\n]+\] \[429\]: \{{"type":"error","error":\{{"type":"rate_limit_error",[^\r\n]*\}} {RESET_AFTER}"#)).ok()
});
static PROXY_COOLDOWN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(&format!(r"^API Error: Request rejected \(429\) · All credentials for model [^\s()]+ are cooling down(?: via provider [^\s()]+)? {RESET_AFTER}")).ok()
});
static PROXY_LAST_ERROR: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(&format!(r"(?s)^API Error: Request rejected \(429\) · All credentials for model [^\s()]+ are cooling down(?: via provider [^\s()]+)? \(last error: .*\) {RESET_AFTER}$")).ok()
});
static ANY_COOLDOWN: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(RESET_AFTER).ok());

/// `gatewayCooldownResetAt`.
fn cooldown_reset(pattern: &Option<Regex>, text: &str) -> Option<String> {
    let found = pattern.as_ref()?.captures(text)?;
    let part = |at: usize| -> i64 {
        found
            .get(at)
            .and_then(|digits| digits.as_str().parse().ok())
            .unwrap_or(0)
    };
    let seconds = part(1) * 3_600 + part(2) * 60 + part(3);
    let at = now_ms().saturating_add(seconds.saturating_mul(1_000));
    (seconds > 0 && (at as f64) < 8.64e15).then(|| format_iso(at))
}

/// `providerFailureFromResult`.
fn result_failure(result: &Value, hint: Option<&str>, usage_limited: bool) -> Option<Value> {
    let success = result["subtype"] == "success";
    let is_error = result["is_error"] == true;
    let status = result["api_error_status"].as_f64();
    let is_status = |code: f64| success && status == Some(code);
    let text = result["result"].as_str().unwrap_or_default();
    let api_error = result["terminal_reason"] == "api_error";
    if hint.is_none()
        && is_error
        && api_error
        && is_status(503.0)
        && let Some(reset_at) = cooldown_reset(&GATEWAY_COOLDOWN, text)
    {
        return Some(
            Failure {
                class: Some("usage_limit"),
                message: Some("Claude API rate limit reached. Try again later."),
                code: Some("api_error_429"),
                retryable: Some(true),
                reset_at: Some(reset_at),
            }
            .build(),
        );
    }
    let class = Some(if is_status(429.0) || usage_limited {
        "usage_limit"
    } else {
        "provider_error"
    });
    // Claude's own telemetry lines are not for people.
    let listed = (!success || is_error)
        .then(|| error_lines(result).find(|line| !line.starts_with("[ede_diagnostic]")))
        .flatten()
        .map(str::to_owned);
    let api_message = (success && api_error && text.trim().starts_with("API Error:")).then(|| {
        let shown = Failure {
            message: Some(text),
            ..Failure::default()
        }
        .build();
        super::claude_tools::utf16_prefix(shown["message"].as_str().unwrap_or_default(), 500)
            .to_owned()
    });
    let structured = if is_status(529.0) {
        Some("Claude API is overloaded (529). Try again shortly.".to_owned())
    } else if is_status(429.0) {
        Some("Claude API rate limit reached. Try again later.".to_owned())
    } else {
        terminal_error(&result["terminal_reason"], hint.or(api_message.as_deref()))
    };
    if !success {
        let joined = error_lines(result).collect::<Vec<_>>().join("\n");
        let message = listed.or(structured).unwrap_or(joined);
        return Some(
            Failure {
                class,
                message: Some(&message),
                code: result["subtype"].as_str(),
                ..Failure::default()
            }
            .build(),
        );
    }
    if !is_error && structured.is_none() {
        return None;
    }
    // API-key sessions get no reset time, so a gateway's 429 names it only in its text.
    let reset_at = (is_status(429.0) && text.starts_with("API Error:"))
        .then(|| {
            if text.starts_with("API Error: Request rejected (429) · All credentials for model ") {
                cooldown_reset(&PROXY_COOLDOWN, text)
                    .or_else(|| cooldown_reset(&PROXY_LAST_ERROR, text))
            } else {
                cooldown_reset(&ANY_COOLDOWN, text)
            }
        })
        .flatten();
    let message = listed
        .or(structured)
        .or_else(|| hint.map(str::to_owned))
        .unwrap_or_else(|| text.to_owned());
    let code = match status {
        Some(status) => format!("api_error_{status}"),
        None => result["terminal_reason"]
            .as_str()
            .unwrap_or("sdk_result_error")
            .to_owned(),
    };
    Some(
        Failure {
            class,
            message: Some(&message),
            code: Some(&code),
            retryable: (is_status(429.0) || is_status(529.0)).then_some(true),
            reset_at,
        }
        .build(),
    )
}

/// `claudeSignedOutMessage`.
pub(crate) fn signed_out_message(config_dir: Option<&str>, cwd: &str) -> String {
    let configuration = config_dir
        .map(|dir| {
            format!(
                " from {}, with CLAUDE_CONFIG_DIR set to {}",
                json!(cwd),
                json!(dir)
            )
        })
        .unwrap_or_default();
    format!(
        "Claude could not authenticate. Sign in to Claude Code in this provider's settings, or run `claude auth login` on this environment's machine{configuration}, then start a new thread. For API-key authentication, check this instance's configured credentials."
    )
}

impl ClaudeTurn {
    pub(crate) fn turn_item(
        &self,
        native_id: &str,
        native: Value,
        status: &str,
        fields: Value,
    ) -> Value {
        let now = now_iso();
        let mut item = json!({
            "id": turn_item_id(native_id),
            "threadId": self.ctx.thread_id,
            "runId": self.ctx.run_id,
            "nodeId": self.ctx.root_node_id,
            "providerThreadId": self.ctx.provider_thread_id,
            "providerTurnId": self.ctx.provider_turn_id(),
            "nativeItemRef": native,
            "parentItemId": null,
            "ordinal": 0,
            "status": status,
            "startedAt": now,
            "completedAt": if status == "running" { Value::Null } else { json!(now) },
            "updatedAt": now,
        });
        if let (Value::Object(item), Value::Object(fields)) = (&mut item, fields) {
            item.extend(fields);
        }
        item
    }

    pub(crate) fn item_event(&self, item: Value) -> Event {
        self.event("turn-item.updated", Some(&self.ctx.root_node_id), item)
    }

    /// A `system_notice` row for a frame or a condition of this turn.
    pub(crate) fn notice_item(
        &self,
        native_id: &str,
        strength: &str,
        title: &str,
        text: &str,
    ) -> Event {
        self.item_event(self.turn_item(
            native_id,
            native_ref(native_id, strength),
            "completed",
            json!({"type": "system_notice", "title": title, "message": text}),
        ))
    }

    pub(crate) fn sign_in_notice(&self, server: &str) -> Event {
        let native_id = format!("mcp-sign-in:{}:{server}", self.ctx.provider_turn_id());
        self.item_event(self.turn_item(
            &native_id,
            native_ref(&native_id, "weak"),
            "completed",
            json!({"type": "system_notice", "title": format!("MCP server {server} needs a sign-in"),
                "message": format!("The {server} MCP server needs a sign-in before Claude can use it."),
                "mcpSignIn": {"server": server}}),
        ))
    }

    /// The turn's single retry or failure row (`makeProviderRetryTurnItem`).
    fn failure_row(&self, status: &str, failure: &Value, retry: Option<&Retry>) -> Event {
        let native_id = format!("terminal-failure:{}", self.ctx.provider_turn_id());
        let mut fields = json!({
            "type": "error",
            "title": failure::row_title(status, failure),
            "failure": failure,
        });
        if let Some(retry) = retry {
            fields["retry"] = retry.retry.clone();
            fields["startedAt"] = json!(retry.started_at);
        }
        self.item_event(self.turn_item(&native_id, Value::Null, status, fields))
    }

    /// Frames about the turn itself rather than its content. `None` leaves the frame to the
    /// content handlers.
    pub(crate) fn on_condition(&mut self, message: &Value) -> Option<Vec<Event>> {
        match (message["type"].as_str()?, message["subtype"].as_str()) {
            ("rate_limit_event", _) => Some(self.on_rate_limit(&message["rate_limit_info"])),
            // Every trigger discards the conversation.
            ("conversation_reset", _) => {
                self.outcome.compaction_tokens = Some(0);
                self.forget_stream_usage();
                Some(self.compacted_usage(0))
            }
            ("system", Some("status")) => Some(self.on_status(message)),
            ("system", Some("compact_boundary")) => Some(self.on_compacted(message)),
            ("system", Some("model_refusal_fallback")) => Some(self.on_notice(message)),
            ("system", Some("informational")) if message["level"] != "info" => {
                Some(self.on_notice(message))
            }
            ("system", Some("api_retry")) => Some(self.on_api_retry(message)),
            _ => None,
        }
    }

    fn on_rate_limit(&mut self, info: &Value) -> Vec<Event> {
        if !info.is_object() {
            return Vec::new();
        }
        let kind = info["rateLimitType"].as_str().unwrap_or("unknown");
        let allowed = overage_allowed(info);
        if info["status"] == "rejected" && !allowed {
            let reset = reset_time(&info["resetsAt"]);
            match self
                .outcome
                .limits
                .iter_mut()
                .find(|(name, _)| name == kind)
            {
                Some(limit) => limit.1 = reset,
                None => self.outcome.limits.push((kind.to_owned(), reset)),
            }
            let resets = match &info["resetsAt"] {
                Value::Null => "unknown".to_owned(),
                at => at.to_string(),
            };
            let key = format!("{kind}:{resets}");
            if self.outcome.announced.insert(key.clone()) {
                let native_id = format!("usage-limit:{}:{key}", self.ctx.provider_turn_id());
                let text = describe_limit(info, self.outcome.overage_model.as_deref(), now_ms());
                return vec![self.notice_item(&native_id, "weak", &text, &text)];
            }
        } else if allowed || matches!(info["status"].as_str(), Some("allowed" | "allowed_warning"))
        {
            self.outcome.limits.retain(|(name, _)| name != kind);
        }
        Vec::new()
    }

    fn on_status(&mut self, message: &Value) -> Vec<Event> {
        let outcome = &message["compact_result"];
        if !outcome.is_null()
            || (message.get("status") == Some(&Value::Null) && message["permissionMode"].is_null())
        {
            // The CLI reports a compaction it aborted for our Stop as failed.
            let failed = outcome == "failed" && !self.interrupted;
            let reason = message["compact_error"].as_str().map(str::to_owned);
            if !outcome.is_null() {
                self.outcome.compaction_failure = failed.then(|| reason.clone());
            }
            let Some(mut item) = self.outcome.compaction.take() else {
                return Vec::new();
            };
            if item["status"] != "running" {
                self.outcome.compaction = Some(item);
                return Vec::new();
            }
            let (status, title) = if outcome == "success" {
                ("completed", "Context compacted")
            } else if failed {
                ("failed", "Context compaction failed")
            } else {
                ("interrupted", "Context compaction stopped")
            };
            let now = now_iso();
            item["status"] = json!(status);
            item["title"] = json!(title);
            if failed && let Some(reason) = reason.filter(|reason| !reason.is_empty()) {
                item["summary"] = json!(reason);
            }
            item["completedAt"] = json!(now);
            item["updatedAt"] = json!(now);
            if status == "completed" {
                self.outcome.compaction = Some(item.clone());
            }
            return vec![self.item_event(item)];
        }
        let running = self
            .outcome
            .compaction
            .as_ref()
            .is_some_and(|item| item["status"] == "running");
        if message["status"] != "compacting" || running {
            return Vec::new();
        }
        let item = self.compaction_item(message);
        self.outcome.compaction = Some(item.clone());
        vec![self.item_event(item)]
    }

    fn compaction_item(&self, message: &Value) -> Value {
        let native_id = message["uuid"].as_str().unwrap_or_default();
        self.turn_item(
            native_id,
            native_ref(native_id, "strong"),
            "running",
            json!({"type": "compaction", "driver": super::claude_adapter::DRIVER,
                "title": "Compacting context"}),
        )
    }

    fn on_compacted(&mut self, message: &Value) -> Vec<Event> {
        let mut item = match self.outcome.compaction.take() {
            Some(item) => item,
            None => self.compaction_item(message),
        };
        let details = &message["compact_metadata"];
        self.forget_stream_usage();
        let after = details["post_tokens"]
            .as_f64()
            .filter(|tokens| *tokens > 0.0)
            .map(|tokens| tokens.round() as i64);
        self.outcome.compaction_tokens = after;
        let mut events = after.map_or_else(Vec::new, |tokens| self.compacted_usage(tokens));
        let now = now_iso();
        item["status"] = json!("completed");
        item["title"] = json!("Context compacted");
        if item["completedAt"].is_null() {
            item["completedAt"] = json!(now);
        }
        item["updatedAt"] = json!(now);
        if !details["pre_tokens"].is_null() {
            item["beforeTokenCount"] = details["pre_tokens"].clone();
        }
        if let Some(after) = after {
            item["afterTokenCount"] = json!(after);
        }
        events.push(self.item_event(item));
        events
    }

    fn on_notice(&mut self, message: &Value) -> Vec<Event> {
        let text = message["content"].as_str().unwrap_or_default();
        self.outcome.notices.insert(text.to_owned());
        // A Stop hook's own message arrives as a passive notice after every turn.
        if message["subtype"] == "informational"
            && message["level"] == "notice"
            && text.starts_with("Stop says: ")
            && message["prevent_continuation"] != true
        {
            return Vec::new();
        }
        let native_id = message["uuid"].as_str().unwrap_or_default();
        vec![self.notice_item(native_id, "strong", text, text)]
    }

    fn on_api_retry(&mut self, message: &Value) -> Vec<Event> {
        let whole = |key: &str, least: i64| {
            (message[key].as_f64().unwrap_or(0.0).trunc() as i64).max(least)
        };
        let name = message["error"].as_str().unwrap_or_default();
        let status = message["error_status"].as_f64();
        let code = status.map_or_else(
            || name.to_owned(),
            |status| format!("api_error_{}", status.trunc()),
        );
        let failure = Failure {
            class: Some(match status {
                Some(429.0) => "usage_limit",
                None => "transport_error",
                Some(_) => "provider_error",
            }),
            message: Some(&format!("Claude API {}.", name.replace('_', " "))),
            code: Some(&code),
            retryable: Some(true),
            reset_at: None,
        }
        .build();
        let retry = Retry {
            retry: json!({
                "attempt": whole("attempt", 1),
                "maxAttempts": whole("max_retries", 1),
                "retryDelayMs": whole("retry_delay_ms", 0),
            }),
            failure,
            started_at: self
                .outcome
                .retry
                .take()
                .map_or_else(now_iso, |previous| previous.started_at),
        };
        // A hung request can take minutes, so the budget is silence since the last attempt.
        self.outcome.retry_deadline = Some(tokio::time::Instant::now() + failure::RETRY_BUDGET);
        let row = self.failure_row("running", &retry.failure, Some(&retry));
        self.outcome.retry = Some(retry);
        vec![row]
    }

    /// `completeProviderRetry`: Claude has no recovered frame; the model's next output shows it.
    pub(crate) fn retry_recovered(&mut self) -> Vec<Event> {
        self.outcome.retry_deadline = None;
        match self.outcome.retry.take() {
            Some(retry) => vec![self.failure_row("completed", &retry.failure, Some(&retry))],
            None => Vec::new(),
        }
    }

    /// `failStalledTurn`: the retry or request that went silent becomes the turn's failure.
    pub(crate) fn expire_silence(&mut self) {
        self.outcome.budget_failure = Some(match self.outcome.retry.as_ref() {
            Some(retry) if self.outcome.retry_deadline.is_some() => {
                let mut failure = retry.failure.clone();
                failure["retryable"] = json!(false);
                failure
            }
            _ => Failure {
                class: Some("transport_error"),
                message: Some("Claude sent nothing for 10 minutes. The API or a gateway in front of it is not responding."),
                code: Some("claude_request_unanswered"),
                retryable: Some(false),
                reset_at: None,
            }
            .build(),
        });
        self.outcome.retry_deadline = None;
        self.outcome.request_deadline = None;
    }

    /// When the turn has been silent too long, whichever wait ends first.
    pub(crate) fn silence_deadline(&self) -> Option<tokio::time::Instant> {
        if self.interrupted {
            return None;
        }
        [self.outcome.retry_deadline, self.outcome.request_deadline]
            .into_iter()
            .flatten()
            .min()
    }

    /// Starts the wait for an answer when a request goes out, and ends it on the root's next
    /// frame. Background tasks keep streaming while the root request hangs.
    pub(crate) fn watch_request(&mut self, message: &Value, prompt: Option<&str>) {
        let subtype = message["subtype"].as_str().unwrap_or_default();
        let system = message["type"] == "system";
        if (system && subtype == "status" && message["status"] == "requesting")
            || (message["type"] == "command_lifecycle"
                && message["state"] == "started"
                && message["command_uuid"].as_str() == prompt)
        {
            self.outcome.request_deadline =
                Some(tokio::time::Instant::now() + failure::RETRY_BUDGET);
        } else if message["parent_tool_use_id"].is_null()
            && !(system
                && subtype.starts_with("task_")
                && !(subtype == "task_started"
                    && message["spawn_depth"].as_i64().unwrap_or(1) <= 1))
        {
            self.outcome.request_deadline = None;
        }
    }

    /// What a root assistant frame says about limits and sign-in.
    pub(crate) fn note_assistant_error(&mut self, message: &Value) {
        self.outcome.assistant_limit = None;
        if message["error"] == "rate_limit" {
            let info = &message["api_error_params"]["rate_limit_info"];
            let typed = info["status"] == "rejected" && !overage_allowed(info);
            self.outcome.assistant_limit = Some(if typed {
                (
                    Some(
                        info["rateLimitType"]
                            .as_str()
                            .unwrap_or("unknown")
                            .to_owned(),
                    ),
                    reset_time(&info["resetsAt"]),
                )
            } else {
                (None, None)
            });
        }
        if message["error"] == "authentication_failed" {
            self.outcome.auth_failure = true;
        }
    }

    /// Text the result only repeats: a goal's acknowledgement, or `/compact`'s own output.
    pub(crate) fn is_command_echo(&mut self, message: &Value, text: &str) -> bool {
        let trimmed = text.trim();
        if message["message"]["model"] == "<synthetic>"
            && (trimmed.starts_with("Goal set: ") || trimmed.starts_with("Goal cleared: "))
        {
            self.outcome.notices.insert(collapse(text));
            return true;
        }
        self.outcome.compact_command && message.get("local_command_source").is_some()
    }

    /// Keeps a result's text for a turn that showed no reply of its own.
    pub(crate) fn note_result_text(&mut self, result: &Value) {
        let text = result["result"].as_str().unwrap_or_default();
        if result["subtype"] != "success"
            || result["is_error"] == true
            || result["local_command"] == "compact"
            || terminal_status(result, None) == "failed"
            || self.outcome.emitted
            || self.outcome.fallback.is_some()
            || text.is_empty()
            || self.outcome.notices.contains(text)
            || self.outcome.notices.contains(&collapse(text))
        {
            return;
        }
        let id = result["uuid"].as_str().unwrap_or_default().to_owned();
        self.outcome.fallback = Some((id, text.to_owned()));
    }

    /// A held result's text joins what the next one says (`absorbHeldResult`).
    pub(crate) fn absorb_fallback(&mut self) {
        if let Some((_, text)) = self.outcome.fallback.take() {
            self.outcome.earlier_fallback = join_text(&self.outcome.earlier_fallback, &text);
        }
    }

    pub(crate) fn take_fallback(&mut self) -> Option<(String, String)> {
        let (id, text) = self.outcome.fallback.take().unwrap_or_default();
        let text = join_text(&self.outcome.earlier_fallback, &text);
        (!self.outcome.emitted && !text.is_empty()).then_some((id, text))
    }

    /// The status and failure a result gives the turn.
    pub(crate) fn settle_result(&self, result: &Value) -> (&'static str, Option<Value>) {
        if self.interrupted {
            return ("interrupted", None);
        }
        let state = &self.outcome;
        let success = result["subtype"] == "success";
        let api_status = &result["api_error_status"];
        let usage_limited = !state.auth_failure
            && (!state.limits.is_empty() || state.assistant_limit.is_some())
            && (!success || api_status.is_null() || *api_status == 429)
            && matches!(
                result["terminal_reason"].as_str(),
                None | Some("api_error" | "blocking_limit")
            );
        // Claude also labels a 403 as a sign-in failure, but signing in cannot grant access.
        let hint = if success && *api_status == 403 {
            result["result"].as_str()
        } else if state.auth_failure {
            Some(state.signed_out.as_str())
        } else {
            usage_limited.then_some(USAGE_LIMITED)
        };
        let limited_compaction = state
            .compaction_failure
            .as_ref()
            .filter(|_| usage_limited && success && result["local_command"] == "compact");
        let mut failure = match limited_compaction {
            Some(reason) => Some(
                Failure {
                    class: Some("usage_limit"),
                    message: reason.as_deref().or(hint),
                    code: Some("compaction_failed"),
                    ..Failure::default()
                }
                .build(),
            ),
            None => result_failure(result, hint, usage_limited),
        };
        if let Some(failure) = &mut failure
            && failure["class"] == "usage_limit"
        {
            let named = failure["resetAt"].as_str().map(str::to_owned);
            // An untyped rejection without a reset is the gateway's own; its text names it.
            let mut resets: Vec<Option<String>> = state
                .limits
                .iter()
                .filter(|(kind, at)| !(kind == "unknown" && at.is_none() && named.is_some()))
                .map(|(_, at)| at.clone())
                .collect();
            if let Some((Some(kind), at)) = &state.assistant_limit
                && !state.limits.iter().any(|(name, _)| name == kind)
            {
                resets.push(at.clone());
            }
            if named.is_some() {
                resets.push(named);
            }
            let latest = resets
                .into_iter()
                .collect::<Option<Vec<String>>>()
                .and_then(|times| times.into_iter().max());
            failure["resetAt"] = json!(latest);
        }
        let status = if limited_compaction.is_some() {
            "failed"
        } else {
            terminal_status(result, hint)
        };
        (status, failure)
    }

    /// A compaction the turn ended under never finished (`finalizeActiveTurn`).
    pub(crate) fn end_compaction(&mut self, status: &str, result: Option<&Value>) -> Vec<Event> {
        let Some(mut item) = self.outcome.compaction.take() else {
            return Vec::new();
        };
        if item["status"] != "running" {
            return Vec::new();
        }
        let now = now_iso();
        let failed = matches!(status, "completed" | "failed");
        item["status"] = json!(if status == "completed" {
            "failed"
        } else {
            status
        });
        item["title"] = json!(if failed {
            "Context compaction failed"
        } else {
            "Context compaction stopped"
        });
        let reason = result
            .filter(|result| result["subtype"] == "success")
            .and_then(|result| result["result"].as_str())
            .unwrap_or_default()
            .trim();
        if !reason.is_empty() {
            item["summary"] = json!(reason);
        }
        item["completedAt"] = json!(now);
        item["updatedAt"] = json!(now);
        vec![self.item_event(item)]
    }

    /// The retry row of a turn that ended without failing.
    pub(crate) fn end_retry(&mut self, status: &str) -> Vec<Event> {
        if status == "failed" {
            return Vec::new();
        }
        match self.outcome.retry.take() {
            Some(retry) => vec![self.failure_row(status, &retry.failure, Some(&retry))],
            None => Vec::new(),
        }
    }

    /// The failed turn's error row (`makeProviderFailureTurnItem`).
    pub(crate) fn failure_item(&mut self, failure: Option<Value>) -> Event {
        let retry = self.outcome.retry.take();
        let failure = failure.unwrap_or_else(|| {
            Failure {
                class: Some("provider_error"),
                ..Failure::default()
            }
            .build()
        });
        self.failure_row("failed", &failure, retry.as_ref())
    }
}
