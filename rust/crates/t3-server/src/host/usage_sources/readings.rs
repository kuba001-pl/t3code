//! How a hub's raw answers become usage windows (`codexUsageLimits.ts`, `claudeUsageLimits.ts`,
//! and Grok's part of `cliproxyApi.ts`).

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use super::decode::{self, Decoded};
use crate::orchestration::locale_compare;
use crate::time::format_iso;

const SESSION_MINS: f64 = 5.0 * 60.0;
const WEEK_MINS: f64 = 7.0 * 24.0 * 60.0;
const MONTH_MINS: f64 = 30.0 * 24.0 * 60.0;

pub fn js_number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

/// `Date.parse` for the ISO forms quota endpoints send; a bare date is UTC midnight.
pub fn date_ms(text: &str) -> Option<i64> {
    use crate::orchestration::search::js::date_parse;
    static END_OF_DAY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(\d{4}-\d\d-\d\dT)24:00(?::00(?:\.0+)?)?(Z|[+-]\d\d:\d\d)$")
            .expect("end of day")
    });
    let ms = if text.len() == 10 {
        date_parse(&format!("{text}T00:00:00Z"))
    } else if let Some(parts) = END_OF_DAY.captures(text) {
        date_parse(&format!("{}00:00:00{}", &parts[1], &parts[2])) + 86_400_000.0
    } else {
        date_parse(text)
    };
    ms.is_finite().then_some(ms as i64)
}

fn iso(text: &Value) -> Option<String> {
    date_ms(text.as_str()?).map(format_iso)
}

fn iso_from_seconds(value: Option<f64>) -> Option<String> {
    let ms = value.filter(|v| *v > 0.0)? * 1000.0;
    (ms <= 8.64e15).then(|| format_iso(ms as i64))
}

fn window(
    id: &str,
    kind: &str,
    label: &str,
    used: f64,
    minutes: Option<f64>,
    resets_at: Option<String>,
) -> Value {
    let mut out = json!({
        "id": id,
        "kind": kind,
        "label": label,
        "usedPercent": js_number(used.clamp(0.0, 100.0)),
    });
    if let Some(minutes) = minutes {
        out["windowDurationMins"] = js_number(minutes);
    }
    if let Some(at) = resets_at {
        out["resetsAt"] = json!(at);
    }
    out
}

/// `makeUsageLimits`: session windows first, then weekly, monthly and the rest, each by id.
fn limits(checked_at: &str, mut windows: Vec<Value>) -> Value {
    let rank = |window: &Value| match window["kind"].as_str() {
        Some("session") => 0,
        Some("weekly") => 1,
        Some("monthly") => 2,
        _ => 3,
    };
    let id = |window: &Value| window["id"].as_str().unwrap_or_default().to_owned();
    windows.sort_by(|a, b| {
        rank(a)
            .cmp(&rank(b))
            .then_with(|| locale_compare(&id(a), &id(b)))
    });
    json!({"checkedAt": checked_at, "windows": windows})
}

/// `makeUnavailableUsageLimits` of a read that failed.
pub fn unreadable(checked_at: &str, message: &str) -> Value {
    json!({
        "checkedAt": checked_at,
        "windows": [],
        "unavailable": {"reason": "probeFailed", "message": message},
    })
}

/// The upstream `usage` answer of a Codex account: its plan, and its limits by window length.
/// Free and Go plans have one monthly window; a hub that omits lengths gets the plan's usual one.
pub fn codex(
    body: &str,
    listed_plan: Option<&str>,
    checked_at: &str,
) -> Decoded<(Option<String>, Value)> {
    let usage = decode::parse(body)?;
    decode::object(&usage)?;
    let plan = decode::optional_str(&usage, "plan_type")?.or(listed_plan);
    let rate_limit = decode::required(&usage, "rate_limit")?;
    let monthly = matches!(plan, Some("free" | "go"));
    let mut windows = Vec::new();
    if !rate_limit.is_null() {
        decode::object(rate_limit)?;
        for (id, key, fallback) in [
            (
                "primary",
                "primary_window",
                if monthly { MONTH_MINS } else { SESSION_MINS },
            ),
            ("secondary", "secondary_window", WEEK_MINS),
        ] {
            let raw = &rate_limit[key];
            if raw.is_null() {
                continue;
            }
            decode::object(raw)?;
            let used = decode::number(decode::required(raw, "used_percent")?)?;
            let resets_at = decode::nullable_number(raw, "reset_at")?;
            let minutes = match raw.get("limit_window_seconds") {
                None => fallback,
                Some(seconds) => decode::number(seconds)? / 60.0,
            };
            let (kind, label) = if minutes >= MONTH_MINS {
                ("monthly", "Monthly")
            } else if minutes >= WEEK_MINS {
                ("weekly", "Weekly")
            } else {
                ("session", "Session")
            };
            windows.push(window(
                id,
                kind,
                label,
                used,
                Some(minutes),
                iso_from_seconds(resets_at),
            ));
        }
    }
    Ok((plan.map(str::to_owned), limits(checked_at, windows)))
}

fn percent_of(used: Option<f64>, limit: Option<f64>) -> Option<f64> {
    let (used, limit) = (used?, limit?);
    (used >= 0.0 && limit > 0.0).then(|| (used / limit * 100.0).clamp(0.0, 100.0))
}

/// `readSpendPercent`: amounts compare only in one currency and scale, since the reported percent
/// is rounded; extra usage is the older form.
fn spend_percent(spend: &Value, extra: &Value) -> Option<f64> {
    let money = |value: &Value| {
        let natural = |key: &str| {
            value[key]
                .as_f64()
                .filter(|n| *n >= 0.0 && n.fract() == 0.0)
        };
        let currency = value["currency"].as_str().filter(|c| !c.is_empty())?;
        Some((
            natural("amount_minor")?,
            currency.trim().to_owned(),
            natural("exponent")?,
        ))
    };
    if spend["enabled"] == json!(true)
        && let (Some(used), Some(limit)) = (money(&spend["used"]), money(&spend["limit"]))
        && !used.1.is_empty()
        && used.1 == limit.1
        && used.2 == limit.2
        && let Some(percent) = percent_of(Some(used.0), Some(limit.0))
    {
        return Some(percent);
    }
    if extra["is_enabled"] != json!(true) {
        return None;
    }
    percent_of(
        extra["used_credits"].as_f64(),
        extra["monthly_limit"].as_f64(),
    )
    .or_else(|| extra["utilization"].as_f64())
    .filter(|percent| *percent >= 0.0)
    .map(|percent| percent.clamp(0.0, 100.0))
}

/// The upstream OAuth usage answer of a Claude account (`claudeUsageResponseToLimits`).
pub fn claude(body: &str, checked_at: &str) -> Decoded<Value> {
    static NOT_ALNUM: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("[^a-z0-9]+").expect("scope token pattern"));
    let usage = decode::parse(body)?;
    decode::object(&usage)?;
    let mut windows = Vec::new();
    for (key, kind, label, minutes) in [
        ("five_hour", "session", "Session", SESSION_MINS),
        ("seven_day", "weekly", "Weekly", WEEK_MINS),
    ] {
        let raw = &usage[key];
        if raw.is_null() {
            continue;
        }
        decode::object(raw)?;
        let used = decode::required(raw, "utilization")?;
        let resets = decode::required(raw, "resets_at")?;
        if !resets.is_null() {
            decode::string(resets)?;
        }
        if !used.is_null() {
            let used = decode::number(used)?;
            windows.push(window(key, kind, label, used, Some(minutes), iso(resets)));
        }
    }
    let extra = &usage["extra_usage"];
    if !extra.is_null() {
        decode::object(extra)?;
        if !decode::required(extra, "is_enabled")?.is_boolean() {
            return Err(());
        }
        for key in ["monthly_limit", "used_credits", "utilization"] {
            decode::required(extra, key)?;
            decode::nullable_number(extra, key)?;
        }
    }
    for limit in decode::optional_array(&usage, "limits")? {
        decode::object(limit)?;
        let kind = decode::string(decode::required(limit, "kind")?)?;
        let percent = decode::nullable_number(limit, "percent")?;
        if !limit["resets_at"].is_null() {
            decode::string(&limit["resets_at"])?;
        }
        if limit["scope"].is_null() {
            continue;
        }
        decode::object(&limit["scope"])?;
        let model = &limit["scope"]["model"];
        if model.is_null() {
            continue;
        }
        decode::object(model)?;
        let name = decode::string(decode::required(model, "display_name")?)?;
        if kind == "weekly_scoped"
            && let Some(percent) = percent
        {
            let token = name.to_lowercase();
            let id = format!("seven_day_{}", NOT_ALNUM.replace_all(&token, "_"));
            windows.push(window(
                &id,
                "weekly",
                &format!("Weekly · {name}"),
                percent,
                Some(WEEK_MINS),
                iso(&limit["resets_at"]),
            ));
        }
    }
    if let Some(percent) = spend_percent(&usage["spend"], extra) {
        windows.push(window(
            "monthly_spend",
            "monthly",
            "Monthly spend",
            percent,
            None,
            None,
        ));
    }
    let mut out = limits(checked_at, windows);
    if extra["is_enabled"] == json!(true) && extra["monthly_limit"].as_f64() == Some(0.0) {
        out["zeroSpendCap"] = json!(true);
    }
    Ok(out)
}

/// `parsePeriodBoundary`: a full ISO instant with its zone; 24:00 is the next midnight.
fn period_boundary(text: Option<&str>) -> Option<i64> {
    static SHAPE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"^(\d{4}-(?:0[1-9]|1[0-2])-(?:0[1-9]|[12]\d|3[01]))T(?:((?:[01]\d|2[0-3]):[0-5]\d)(:[0-5]\d(?:\.\d+)?)?|24:00(?::00(?:\.0+)?)?)(Z|[+-](?:[01]\d|2[0-3]):[0-5]\d)$",
        )
        .expect("period boundary pattern")
    });
    let text = text?;
    let parts = SHAPE.captures(text)?;
    if parts.get(2).is_none() {
        return date_ms(text);
    }
    let (date, zone) = (&parts[1], &parts[4]);
    let seconds = parts.get(3).map_or(":00", |m| m.as_str());
    date_ms(&format!("{date}T{}{seconds}{zone}", &parts[2]))
}

/// `grokUsageResponseToLimits`.
pub fn grok(body: &str, checked_at: &str) -> Decoded<Value> {
    let response = decode::parse(body)?;
    decode::object(&response)?;
    let empty = json!({});
    let section = |parent: &Value, key: &str| -> Decoded<Value> {
        match parent.get(key) {
            None => Ok(empty.clone()),
            Some(value) => decode::object(value).map(|_| value.clone()),
        }
    };
    let config = section(&response, "config")?;
    let mut used = match config.get("creditUsagePercent") {
        None => None,
        Some(percent) => Some(decode::number(percent)?),
    };
    let period = section(&config, "currentPeriod")?;
    let period_type = decode::optional_str(&period, "type")?;
    let end_text = decode::optional_str(&period, "end")?;
    let (kind, label) = match period_type.map(|t| t.strip_prefix("USAGE_PERIOD_TYPE_").unwrap_or(t))
    {
        Some("WEEKLY") => ("weekly", "Weekly"),
        Some("MONTHLY") => ("monthly", "Monthly"),
        _ => ("other", "Subscription"),
    };
    let start = period_boundary(period["start"].as_str());
    let end = period_boundary(end_text);
    let span = start.zip(end).map(|(start, end)| end - start);
    if used.is_none() && kind != "other" && span.is_some_and(|span| span > 0) {
        // Grok omits a zero percentage while it still names the whole period.
        used = Some(0.0);
    }
    let Some(used) = used else {
        return Ok(limits(checked_at, Vec::new()));
    };
    let minutes = span
        .map(|span| (span as f64 / 60_000.0 + 0.5).floor())
        .filter(|minutes| *minutes > 0.0);
    let resets_at = end_text.and_then(date_ms).map(format_iso);
    Ok(limits(
        checked_at,
        vec![window(
            "subscription",
            kind,
            label,
            used,
            minutes,
            resets_at,
        )],
    ))
}

/// The credits a Codex account can redeem now, soonest to expire first: `(id, expiry)`.
pub fn credits(body: &str, now: i64) -> Decoded<Vec<(String, i64)>> {
    let list = decode::parse(body)?;
    decode::object(&list)?;
    let rows = decode::required(&list, "credits")?.as_array().ok_or(())?;
    let mut out = Vec::new();
    for row in rows {
        decode::object(row)?;
        let field = |key: &str| -> Decoded<String> {
            Ok(decode::string(decode::required(row, key)?)?.to_owned())
        };
        let (id, status) = (field("id")?, field("status")?);
        let (kind, expires) = (field("reset_type")?, field("expires_at")?);
        if kind == "codex_rate_limits"
            && status == "available"
            && let Some(at) = date_ms(&expires).filter(|at| *at > now)
        {
            out.push((id, at));
        }
    }
    out.sort_by_key(|(_, at)| *at);
    Ok(out)
}

pub fn reset_credits(available: &[(String, i64)]) -> Value {
    let mut out = Map::new();
    out.insert("availableCount".into(), json!(available.len()));
    if let Some((id, at)) = available.first() {
        out.insert("nextCreditId".into(), json!(id));
        out.insert("nextExpiresAt".into(), json!(format_iso(*at)));
    }
    Value::Object(out)
}
