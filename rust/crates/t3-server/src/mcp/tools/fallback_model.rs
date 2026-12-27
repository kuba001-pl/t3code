//! `resolveNewThreadModelSelection` (`packages/shared/src/usageLimits.ts`): the model a new thread
//! starts with when nobody picked one, which is the fallback while the default's plan is used up.

use serde_json::{Map, Value};

use crate::orchestration::str_field;
use crate::server_config;

fn named(list: &Value, name: &str) -> bool {
    list.as_array()
        .is_some_and(|list| list.iter().any(|one| one == name))
}

/// `exhaustedUsageWindow` for a model.
fn is_exhausted(provider: &Value, now: i64, model: &str) -> bool {
    let windows = provider["usageLimits"]["windows"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let used_up: Vec<&Value> = windows
        .iter()
        .filter(|window| {
            window["usedPercent"].as_f64().unwrap_or(0.0) >= 100.0
                && (window["modelIds"].is_null() || named(&window["modelIds"], model))
                && (window["providerIds"].is_null()
                    || named(
                        &window["providerIds"],
                        model.split('/').next().unwrap_or_default(),
                    ))
                && str_field(window, "resetsAt")
                    .and_then(crate::time::parse_date)
                    .is_none_or(|resets_at| resets_at > now)
        })
        .collect();
    let id = |window: &Value| str_field(window, "id").unwrap_or_default().to_owned();
    let has = |wanted: &str| used_up.iter().any(|window| id(window) == wanted);
    match str_field(provider, "driver").unwrap_or_default() {
        "cursor" => {
            let own = ["auto", "default", "grok", "composer"]
                .iter()
                .any(|name| model.starts_with(name));
            has("apiPercentUsed") && (!own || has("autoPercentUsed"))
        }
        "antigravity" => {
            // A saved default is an alias of the model the instance advertises as its default.
            let slug = provider["models"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|entry| named(&entry["aliases"], model))
                .and_then(|entry| str_field(entry, "slug"))
                .unwrap_or(model);
            let gemini = slug.starts_with("gemini-");
            let known = gemini || slug.starts_with("claude-") || slug.starts_with("gpt-");
            used_up.iter().any(|window| {
                let id = id(window);
                let pooled = id.starts_with("gemini-") || id.starts_with("3p-");
                !pooled || !known || id.starts_with("gemini-") == gemini
            })
        }
        "codex" => {
            // Seat-based plans spend credits only past their plan windows.
            let has_plan = windows
                .iter()
                .any(|window| matches!(id(window).as_str(), "primary" | "secondary"));
            used_up
                .iter()
                .any(|window| id(window) != "individual" || !has_plan)
        }
        "opencode" => used_up
            .iter()
            .any(|window| !id(window).starts_with("go_") || model.starts_with("opencode-go/")),
        _ => !used_up.is_empty(),
    }
}

pub fn new_thread_model(
    settings: &Map<String, Value>,
    project_id: &str,
    default: Value,
    providers: &[Value],
    now: i64,
) -> Value {
    let Some(fallback) = settings
        .get("fallbackModelSelection")
        .filter(|fallback| fallback.is_object())
    else {
        return default;
    };
    let instance = |selection: &Value| {
        let id = str_field(selection, "instanceId")?;
        providers
            .iter()
            .find(|provider| provider["instanceId"] == id)
    };
    let used_up = |provider: &Value, selection: &Value| {
        is_exhausted(
            provider,
            now,
            str_field(selection, "model").unwrap_or_default(),
        )
    };
    let default_used_up = instance(&default).is_some_and(|provider| used_up(provider, &default));
    let fallback_ready = instance(fallback).is_some_and(|provider| {
        provider["enabled"] == true
            && provider["installed"] == true
            && provider["auth"]["status"] != "unauthenticated"
            && provider["availability"] != "unavailable"
            && !used_up(provider, fallback)
            && server_config::project_instance_enabled(
                settings,
                Some(project_id),
                str_field(fallback, "instanceId").unwrap_or_default(),
            )
    });
    if default_used_up && fallback_ready {
        fallback.clone()
    } else {
        default
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_used_up_plan_window_counts_only_for_its_models() {
        let now = crate::time::parse_iso("2026-12-26T12:00:00.000Z").unwrap();
        let provider = |driver: &str, id: &str, more: Value| {
            let mut window = json!({"id": id, "usedPercent": 100});
            window
                .as_object_mut()
                .unwrap()
                .extend(more.as_object().cloned().unwrap());
            json!({"driver": driver, "usageLimits": {"windows": [window]}})
        };
        let used = |provider: &Value, model: &str| is_exhausted(provider, now, model);
        let past = json!({"resetsAt": "2026-12-26T11:00:00.000Z"});
        assert!(used(&provider("claudeAgent", "weekly", json!({})), "opus"));
        assert!(!used(&provider("claudeAgent", "weekly", past), "opus"));
        assert!(!used(
            &provider("claudeAgent", "weekly", json!({"modelIds": ["opus"]})),
            "haiku"
        ));
        assert!(!used(
            &provider("cursor", "apiPercentUsed", json!({})),
            "auto"
        ));
        assert!(used(
            &provider("cursor", "apiPercentUsed", json!({})),
            "gpt"
        ));
        let gemini = provider("antigravity", "gemini-5h", json!({}));
        assert!(used(&gemini, "gemini-3"));
        assert!(!used(&gemini, "claude-opus"));
        assert!(used(&provider("codex", "individual", json!({})), "gpt"));
        assert!(!used(&provider("opencode", "go_month", json!({})), "zen/x"));
    }
}
