//! Claude's usage windows (`claudeUsageLimits.ts`): the `get_usage` reply and the rate limits a
//! running CLI reports.

use serde_json::{Value, json};

use super::claude_outcome::reset_time;
use super::status::sorted_windows;
use crate::time::{format_iso, now_iso, parse_iso};

const SCOPED: &str = "Weekly · ";

fn scope_token(name: &str) -> String {
    let mut token = String::new();
    for character in name.to_lowercase().chars() {
        if character.is_ascii_lowercase() || character.is_ascii_digit() {
            token.push(character);
        } else if !token.ends_with('_') {
            token.push('_');
        }
    }
    token
}

fn window(id: &str, kind: &str, label: &str, used: f64, resets_at: Option<String>) -> Value {
    let minutes = match kind {
        "session" => Some(5 * 60),
        "weekly" => Some(7 * 24 * 60),
        _ => None,
    };
    let mut window = json!({"id": id, "kind": kind, "label": label});
    if let Some(minutes) = minutes {
        window["windowDurationMins"] = json!(minutes);
    }
    window["usedPercent"] = number(used.clamp(0.0, 100.0));
    if let Some(resets_at) = resets_at {
        window["resetsAt"] = json!(resets_at);
    }
    window
}

/// JavaScript writes a whole number without its fraction.
fn number(value: f64) -> Value {
    if value.fract() == 0.0 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

fn scoped(name: &str, used: f64, resets_at: Option<String>) -> Value {
    let id = format!("seven_day_{}", scope_token(name));
    window(&id, "weekly", &format!("{SCOPED}{name}"), used, resets_at)
}

fn listed(id: &str, used: f64, resets_at: Option<String>) -> Option<Value> {
    match id {
        "five_hour" => Some(window(id, "session", "Session", used, resets_at)),
        "seven_day" => Some(window(id, "weekly", "Weekly", used, resets_at)),
        _ => None,
    }
}

fn percent(used: &Value, limit: &Value) -> Option<f64> {
    let (used, limit) = (used.as_f64()?, limit.as_f64()?);
    (used >= 0.0 && limit > 0.0).then(|| (used / limit * 100.0).min(100.0))
}

fn spend_percent(limits: &Value) -> Option<f64> {
    let spend = &limits["spend"];
    let currency = |money: &Value| {
        let name = money["currency"].as_str()?.trim();
        (!name.is_empty()).then(|| name.to_owned())
    };
    let (used, limit) = (&spend["used"], &spend["limit"]);
    // Minor-unit ratios need the same currency and scale; `spend.percent` is rounded.
    if spend["enabled"] == true
        && currency(used).is_some()
        && currency(used) == currency(limit)
        && used["exponent"].is_u64()
        && used["exponent"] == limit["exponent"]
        && let Some(percent) = percent(&used["amount_minor"], &limit["amount_minor"])
    {
        return Some(percent);
    }
    let extra = &limits["extra_usage"];
    if extra["is_enabled"] != true {
        return None;
    }
    percent(&extra["used_credits"], &extra["monthly_limit"])
        .or_else(|| extra["utilization"].as_f64())
        .filter(|percent| *percent >= 0.0)
}

/// `claudeUsageResponseToLimits` of a reply and when it was asked for; `None` when there was none.
pub(super) fn limits(response: Option<&(Value, String)>) -> Value {
    let checked_at = response.map_or_else(now_iso, |(_, checked_at)| checked_at.clone());
    let unavailable = |reason: &str| json!({"checkedAt": checked_at, "windows": [], "unavailable": {"reason": reason}});
    let Some((response, _)) = response else {
        return unavailable("probeFailed");
    };
    if response["rate_limits_available"] != true {
        return unavailable("unsupported");
    }
    let limits = &response["rate_limits"];
    if !limits.is_object() {
        return unavailable("probeFailed");
    }
    let resets = |value: &Value| value.as_str().and_then(parse_iso).map(format_iso);
    let mut windows: Vec<Value> = ["five_hour", "seven_day"]
        .iter()
        .filter_map(|id| {
            let limit = &limits[*id];
            listed(
                id,
                limit["utilization"].as_f64()?,
                resets(&limit["resets_at"]),
            )
        })
        .collect();
    windows.extend(
        limits["model_scoped"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                let name = entry["display_name"].as_str()?;
                Some(scoped(
                    name,
                    entry["utilization"].as_f64()?,
                    resets(&entry["resets_at"]),
                ))
            }),
    );
    if let Some(percent) = spend_percent(limits) {
        windows.push(window(
            "monthly_spend",
            "monthly",
            "Monthly spend",
            percent,
            None,
        ));
    }
    let mut usage = json!({"checkedAt": checked_at, "windows": sorted_windows(windows)});
    let extra = &limits["extra_usage"];
    if extra["is_enabled"] == true && extra["monthly_limit"].as_f64() == Some(0.0) {
        usage["zeroSpendCap"] = json!(true);
    }
    usage
}

/// The model whose weekly allowance the CLI reports as `seven_day_overage_included`, by the last
/// probe. The CLI lists one such model.
pub(super) fn overage_model(usage: &Value) -> Option<&str> {
    usage["windows"]
        .as_array()?
        .iter()
        .find_map(|window| window["label"].as_str()?.strip_prefix(SCOPED))
}

/// `claudeRateLimitEventToUpdate`: a stream's utilization is a fraction, a probe's a percentage.
pub(super) fn reported(info: &Value, overage: Option<&str>) -> Option<Value> {
    let kind = info["rateLimitType"].as_str()?;
    let used = info["utilization"].as_f64()? * 100.0;
    let resets_at = reset_time(&info["resetsAt"]);
    if kind == "seven_day_overage_included" {
        return overage.map(|model| scoped(model, used, resets_at));
    }
    listed(kind, used, resets_at)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_every_allowance() {
        let usage = limits(Some(&(
            json!({"rate_limits_available": true, "rate_limits": {
            "five_hour": {"utilization": 12.5, "resets_at": "2026-12-22T15:00:00+00:00"},
            "seven_day": {"utilization": 130, "resets_at": null},
            "model_scoped": [{"display_name": "Opus 5.6", "utilization": 40, "resets_at": null}],
            "extra_usage": {"is_enabled": true, "monthly_limit": 0, "used_credits": 0, "utilization": null},
            "spend": {"enabled": true, "used": {"amount_minor": 50, "currency": "EUR", "exponent": 2},
                "limit": {"amount_minor": 200, "currency": "EUR", "exponent": 2}}}}),
            now_iso(),
        )));
        let rows: Vec<_> = usage["windows"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|window| {
                (
                    window["id"].as_str().unwrap_or_default(),
                    window["usedPercent"].clone(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("five_hour", json!(12.5)),
                ("seven_day", json!(100)),
                ("seven_day_opus_5_6", json!(40)),
                ("monthly_spend", json!(25)),
            ]
        );
        assert_eq!(usage["windows"][0]["resetsAt"], "2026-12-22T15:00:00.000Z");
        assert_eq!(usage["zeroSpendCap"], true);
        assert_eq!(overage_model(&usage), Some("Opus 5.6"));
        let event = json!({"rateLimitType": "seven_day_overage_included", "utilization": 0.5});
        assert_eq!(
            reported(&event, Some("Opus 5.6")).map(|w| w["usedPercent"].clone()),
            Some(json!(50))
        );
        assert_eq!(reported(&event, None), None);
    }
}
