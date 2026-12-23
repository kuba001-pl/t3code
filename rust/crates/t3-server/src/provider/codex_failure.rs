//! What Codex's errors and rate limits mean: failure classes, ChatGPT-sharing codes
//! (`CodexManagedErrors.ts`) and usage windows with their resets (`codexUsageLimits.ts`).

use std::sync::LazyLock;

use jiff::civil::date;
use jiff::tz::{Disambiguation, TimeZone};
use regex::Regex;
use serde_json::{Map, Value, json};

use super::failure::Failure;
use crate::time::{format_iso, parse_iso};

/// `codexErrorInfoCode`.
pub(crate) fn info_code(info: &Value) -> Option<&str> {
    info.as_str()
        .or_else(|| info.as_object()?.keys().next().map(String::as_str))
}

fn exhaustion_status(info: &Value) -> Option<i64> {
    info["responseTooManyFailedAttempts"]["httpStatusCode"].as_i64()
}

/// `codexErrorHttpStatus`.
pub(crate) fn http_status(info: &Value) -> Option<i64> {
    info.as_object()?.values().next()?["httpStatusCode"].as_i64()
}

/// `codexUsageLimitError`: exhaustion on 429 is a limit; other statuses are not.
pub(crate) fn is_usage_limit(code: Option<&str>, info: &Value) -> bool {
    matches!(code, Some("usageLimitExceeded" | "rateLimitExceeded"))
        || exhaustion_status(info) == Some(429)
}

/// `codexTerminalFailureClass`.
pub(crate) fn terminal_class(info: &Value, code: Option<&str>) -> &'static str {
    if is_usage_limit(code, info) {
        return "usage_limit";
    }
    let transport = [
        "responseStreamDisconnected",
        "responseStreamConnectionFailed",
        "httpConnectionFailed",
    ]
    .into_iter()
    .find_map(|kind| info.get(kind));
    if transport.is_some_and(|detail| detail["httpStatusCode"].is_null()) {
        "transport_error"
    } else {
        "provider_error"
    }
}

/// `codexTerminalErrorNeedsEvidence`: codes that do not say why the turn failed.
pub(crate) fn needs_evidence(info: &Value, code: Option<&str>) -> bool {
    code == Some("other")
        || (code == Some("responseTooManyFailedAttempts") && exhaustion_status(info).is_none())
}

const SHARING_LIMIT: &str = "subscription_sharing_usage_limit_exceeded";
const WORKPLACE_LIMIT: &str = "subscription_sharing_workplace_individual_usage_limit_exceeded";
const UNSUPPORTED: &str = "subscription_sharing_unsupported_capability";

fn managed_message(code: &str) -> Option<&'static str> {
    Some(match code {
        "invalid_encrypted_content" => {
            "Codex could not verify this session's encrypted conversation history. Send another message to continue in a fresh session with the visible conversation history."
        }
        "subscription_sharing_v2_user_not_eligible" | "subscription_sharing_user_not_eligible" => {
            "ChatGPT sharing is unavailable for this account or workspace. Use another provider or check its sharing policy."
        }
        SHARING_LIMIT => {
            "Your ChatGPT usage limit was reached. Check ChatGPT Usage settings for your available allowance."
        }
        WORKPLACE_LIMIT => {
            "You reached your workspace's limit for using ChatGPT in other apps. Ask your workspace admin to increase it."
        }
        "subscription_sharing_usage_unavailable" => {
            "ChatGPT usage is temporarily unavailable. Try again shortly."
        }
        UNSUPPORTED => {
            "Codex used a feature that ChatGPT sharing does not support. Use another provider for this request."
        }
        "subscription_sharing_v2_client_not_enabled" => {
            "This app is not enabled for this ChatGPT connection. Use your existing CLI or another provider."
        }
        "subscription_sharing_v2_route_not_supported"
        | "subscription_sharing_route_not_supported" => {
            "ChatGPT does not support this request route."
        }
        "subscription_sharing_v2_invalid_user" | "subscription_sharing_invalid_user" => {
            "ChatGPT could not validate this connection. Check the selected account and sharing permissions."
        }
        "subscription_sharing_v2_user_unavailable" | "subscription_sharing_user_unavailable" => {
            "ChatGPT is temporarily unavailable. Try again shortly."
        }
        "chatpass_v2_scope_not_authorized" => {
            "This ChatGPT grant does not authorize the request. Check the connection's sharing permissions."
        }
        "chatpass_v2_invalid_authorization_context" => {
            "ChatGPT could not authorize this connection. Check the client and sharing permissions."
        }
        _ => return None,
    })
}

fn unwrap_error(value: &Value) -> Value {
    let parsed = value
        .as_str()
        .and_then(|text| serde_json::from_str::<Value>(text).ok());
    let value = parsed.as_ref().unwrap_or(value);
    value.get("error").unwrap_or(value).clone()
}

fn managed_code(value: &Value) -> Option<String> {
    let error = unwrap_error(value);
    let code = error.get("code").unwrap_or(&error).as_str()?;
    managed_message(code).map(|_| code.to_owned())
}

/// `classifyCodexManagedError`: the code, its safe message, and whether it is a usage limit.
fn managed(native: &Value) -> Option<(String, &'static str, bool)> {
    let error = unwrap_error(native);
    let messages: Vec<&str> = match &error {
        Value::String(text) => vec![text],
        error => ["message", "additionalDetails"]
            .into_iter()
            .filter_map(|key| error[key].as_str())
            .collect(),
    };
    let code = managed_code(&error)
        .or_else(|| messages.iter().find_map(|text| managed_code(&json!(text))))
        .or_else(|| {
            // Codex can stream ChatGPT's sharing-limit prose without its code.
            messages
                .iter()
                .any(|text| text.contains("has reached their Subscription Sharing usage limit"))
                .then(|| SHARING_LIMIT.to_owned())
        })?;
    let text = messages.join(" ");
    let message = if code == UNSUPPORTED && text.contains("tool 'namespace'") {
        "Codex sent a tool namespace that ChatGPT sharing does not support. Use another provider for this request."
    } else if code == UNSUPPORTED && text.contains("additional_tools") {
        "Codex sent an input item that ChatGPT sharing does not support. Use another provider for this request."
    } else {
        managed_message(&code)?
    };
    let limit = matches!(code.as_str(), SHARING_LIMIT | WORKPLACE_LIMIT);
    Some((code, message, limit))
}

/// `makeProviderFailure` and `withCodexManagedFailure`: `native` is the error Codex reported.
pub(crate) fn describe(failure: Failure<'_>, native: &Value) -> Value {
    let mut failure = failure.build();
    if let Some((code, message, limit)) = managed(native) {
        failure["message"] = json!(message);
        failure["code"] = json!(code);
        if limit {
            failure["class"] = json!("usage_limit");
        }
    }
    failure
}

/// A sharing cap has no reset in the ordinary Codex allowance.
pub(crate) fn is_sharing_cap(failure: &Value) -> bool {
    managed(&failure["code"]).is_some_and(|(_, _, limit)| limit)
}

const SESSION_MINS: i64 = 5 * 60;
const WEEK_MINS: i64 = 7 * 24 * 60;
const MONTH_MINS: i64 = 30 * 24 * 60;

fn epoch_iso(value: &Value) -> Option<String> {
    let ms = value.as_f64().filter(|seconds| *seconds > 0.0)? * 1000.0;
    (ms <= 8.64e15).then(|| format_iso(ms as i64))
}

fn percent(value: f64) -> Value {
    let clamped = value.clamp(0.0, 100.0);
    if clamped.fract() == 0.0 {
        json!(clamped as i64)
    } else {
        json!(clamped)
    }
}

/// `codexRateLimitsToWindows`: model-specific limits stay out of the main allowance.
pub(crate) fn usage_windows(snapshot: &Value) -> Vec<Value> {
    if snapshot["limitId"]
        .as_str()
        .is_some_and(|id| !id.is_empty() && id != "codex")
    {
        return Vec::new();
    }
    let monthly = matches!(snapshot["planType"].as_str(), Some("free" | "go"));
    let positions = [
        ("primary", if monthly { MONTH_MINS } else { SESSION_MINS }),
        ("secondary", WEEK_MINS),
    ];
    let mut windows = Vec::new();
    for (id, fallback) in positions {
        let window = &snapshot[id];
        let Some(used) = window["usedPercent"].as_f64() else {
            continue;
        };
        let minutes = window["windowDurationMins"].as_i64().unwrap_or(fallback);
        let (kind, label) = match minutes {
            MONTH_MINS.. => ("monthly", "Monthly"),
            WEEK_MINS.. => ("weekly", "Weekly"),
            _ => ("session", "Session"),
        };
        let mut entry = json!({"id": id, "kind": kind, "label": label,
            "usedPercent": percent(used), "windowDurationMins": minutes});
        if let Some(resets_at) = epoch_iso(&window["resetsAt"]) {
            entry["resetsAt"] = json!(resets_at);
        }
        windows.push(entry);
    }
    let individual = &snapshot["individualLimit"];
    if let Some(remaining) = individual["remainingPercent"].as_f64() {
        let mut entry = json!({"id": "individual", "kind": "monthly",
            "label": "Monthly credit limit", "usedPercent": percent(100.0 - remaining)});
        if let Some(resets_at) = epoch_iso(&individual["resetsAt"]) {
            entry["resetsAt"] = json!(resets_at);
        }
        windows.push(entry);
    }
    windows
}

/// `codexRateLimitsToUpdate`: the windows that changed; token ticks repeat the others.
pub(crate) fn changed_windows(snapshot: &Value, previous: &Value) -> Vec<Value> {
    let known = usage_windows(previous);
    usage_windows(snapshot)
        .into_iter()
        .filter(|window| !known.contains(window))
        .collect()
}

/// `mergeCodexRateLimits`: a notification is partial, so what it omits stays.
pub(crate) fn merge_limits(previous: &mut Value, update: &Value) {
    if update["limitId"]
        .as_str()
        .is_some_and(|id| !id.is_empty() && id != "codex")
    {
        return;
    }
    if !previous.is_object() {
        *previous = Value::Object(Map::new());
    }
    for key in [
        "limitId",
        "planType",
        "rateLimitReachedType",
        "primary",
        "secondary",
        "individualLimit",
    ] {
        if let Some(value) = update.get(key) {
            previous[key] = value.clone();
        }
    }
}

/// `codexUsageLimitResetAt`: a turn can run again once every exhausted window has reset.
fn snapshot_reset(snapshot: &Value) -> Option<String> {
    usage_windows(snapshot)
        .iter()
        .filter(|window| window["usedPercent"].as_f64() >= Some(100.0))
        .map(|window| window["resetsAt"].as_str().map(str::to_owned))
        .collect::<Option<Vec<String>>>()?
        .into_iter()
        .max()
}

/// `failureResetAt` from the snapshot alone.
pub(crate) fn reset_at(failure: &Value, snapshot: &Value) -> Option<String> {
    if is_sharing_cap(failure) {
        return None;
    }
    snapshot_reset(snapshot)
}

static RESET_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    #[allow(clippy::expect_used)]
    Regex::new(r"[Tt]ry again at (?:([A-Z][a-z]{2}) ([0-9]{1,2})(?:st|nd|rd|th), ([0-9]{4}) )?([0-9]{1,2}):([0-9]{2}) ([AP]M)\.")
        .expect("a valid built-in pattern")
});
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// `codexTimeZone`: Codex prints reset times in its own `TZ`, else the server's zone.
pub(crate) fn time_zone(env: &[(String, String)]) -> TimeZone {
    env.iter()
        .rev()
        .find(|(name, _)| name == "TZ")
        .map(|(_, zone)| zone.clone())
        .or_else(|| std::env::var("TZ").ok())
        .and_then(|name| TimeZone::get(name.strip_prefix(':').unwrap_or(&name)).ok())
        .unwrap_or_else(TimeZone::system)
}

/// `codexMessageResetAt`: "try again at 3:37 PM." for the day of the failure, or with a date.
pub(crate) fn message_reset(message: &str, failed_at: &str, zone: &TimeZone) -> Option<String> {
    let found = RESET_TEXT.captures(message)?;
    let part = |at: usize| found.get(at).map(|part| part.as_str());
    let number = |at: usize| part(at)?.parse::<i16>().ok();
    let failed_ms = parse_iso(failed_at)?;
    let day = match part(1) {
        Some(month) => {
            let month = MONTHS.iter().position(|name| *name == month)? as i8 + 1;
            jiff::civil::Date::new(number(3)?, month, number(2)? as i8).ok()?
        }
        None => {
            let today = jiff::Timestamp::from_millisecond(failed_ms)
                .ok()?
                .to_zoned(zone.clone());
            date(today.year(), today.month(), today.day())
        }
    };
    let hour = number(4)? % 12 + if part(6) == Some("PM") { 12 } else { 0 };
    let clock = jiff::civil::Time::new(hour as i8, number(5)? as i8, 0, 0).ok()?;
    // A repeated hour takes its later instant, so a resume never fires early.
    let reset = zone
        .to_ambiguous_zoned(day.to_datetime(clock))
        .disambiguate(Disambiguation::Later)
        .ok()?;
    // Codex drops the seconds, so the next minute is the first one past the reset.
    let reset_ms = reset.timestamp().as_millisecond() + 60_000;
    (reset_ms > failed_ms).then(|| format_iso(reset_ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_text_is_read_in_codex_zone() {
        let zone = TimeZone::get("America/New_York").unwrap();
        let failed = "2026-11-01T04:30:00.000Z";
        assert_eq!(
            message_reset("Usage limit. Try again at 1:30 AM.", failed, &zone).as_deref(),
            Some("2026-11-01T06:31:00.000Z"),
            "the repeated hour takes its later instant"
        );
        assert_eq!(
            message_reset("try again at Nov 11th, 2026 3:37 PM.", failed, &zone).as_deref(),
            Some("2026-11-11T20:38:00.000Z")
        );
        assert_eq!(
            message_reset("Try again at 1:00 AM.", "2026-11-03T12:00:00.000Z", &zone),
            None
        );
    }

    #[test]
    fn a_limit_resets_once_every_exhausted_window_has() {
        let mut snapshot = Value::Null;
        merge_limits(
            &mut snapshot,
            &json!({"primary": {"usedPercent": 100, "resetsAt": 1_800_000_000}}),
        );
        merge_limits(
            &mut snapshot,
            &json!({"limitId": "other", "primary": {"usedPercent": 0}}),
        );
        merge_limits(
            &mut snapshot,
            &json!({"secondary": {"usedPercent": 100, "resetsAt": 1_800_600_000}}),
        );
        assert_eq!(
            reset_at(&Value::Null, &snapshot),
            Some(format_iso(1_800_600_000_000))
        );
        merge_limits(&mut snapshot, &json!({"secondary": {"usedPercent": 100}}));
        assert_eq!(reset_at(&Value::Null, &snapshot), None);
    }
}
