//! The model a new thread starts with while the default one's provider is out of usage
//! (`resolveNewThreadModelSelection`).

use gpui_kit::App;
use serde_json::Value;
use t3_client::t3_protocol::common::{ModelSelection, ProjectId};
use t3_client::t3_protocol::config::ServerProvider;

use super::{Machine, Selection, Session};
use crate::time;

pub struct Fallback {
    pub selection: ModelSelection,
    /// As the picker names them.
    pub model: String,
    pub default_model: String,
    pub default_provider: String,
    /// What the project would use otherwise.
    pub default: ModelSelection,
    pub resets_at: Option<String>,
}

/// `exhaustedUsageWindow`: the used-up allowance `model` draws on.
fn exhausted<'a>(provider: &'a ServerProvider, model: &str, now: i64) -> Option<&'a Value> {
    let windows = provider.extra.get("usageLimits")?["windows"].as_array()?;
    let id = |window: &Value| window["id"].as_str().unwrap_or_default().to_owned();
    let lists = |window: &Value, field: &str, value: &str| {
        let listed = window[field].as_array();
        listed.is_none_or(|all| all.iter().any(|one| one == value))
    };
    let family = model.split('/').next().unwrap_or_default();
    let spent: Vec<&Value> = windows
        .iter()
        .filter(|window| {
            let resets = window["resetsAt"].as_str().and_then(time::parse_iso_ms);
            window["usedPercent"].as_f64().unwrap_or_default() >= 100.
                && lists(window, "modelIds", model)
                && lists(window, "providerIds", family)
                && resets.is_none_or(|at| at > now)
        })
        .collect();
    let find =
        |wanted: &dyn Fn(&str) -> bool| spent.iter().copied().find(|window| wanted(&id(window)));
    match &*provider.driver {
        "cursor" => {
            let api = find(&|id| id == "apiPercentUsed");
            let own = ["auto", "default", "grok", "composer"];
            if own.iter().any(|name| model.starts_with(name)) {
                find(&|id| id == "autoPercentUsed").and(api)
            } else {
                api
            }
        }
        // Gemini and the other models ("3p-") are metered apart. A saved default may be an alias.
        "antigravity" => {
            let slug = provider.models.iter().find(|entry| {
                let aliases = entry.extra.get("aliases").and_then(Value::as_array);
                aliases.is_some_and(|all| all.iter().any(|alias| alias == model))
            });
            let slug = slug.map_or(model, |entry| &entry.slug);
            let family = ["gemini", "claude", "gpt"].into_iter().find(|family| {
                slug.strip_prefix(family)
                    .is_some_and(|rest| rest.starts_with('-'))
            });
            find(&|id| {
                let pool = ["gemini-", "3p-"].into_iter().find(|p| id.starts_with(p));
                match (pool, family) {
                    (Some(pool), Some(family)) => (pool == "gemini-") == (family == "gemini"),
                    _ => true,
                }
            })
        }
        // Seat-based plans spend credits only past their own windows.
        "codex" => {
            let has_plan = windows
                .iter()
                .any(|window| matches!(&*id(window), "primary" | "secondary"));
            find(&|id| id != "individual" || !has_plan)
        }
        "opencode" => find(&|id| !id.starts_with("go_") || model.starts_with("opencode-go/")),
        _ => spent.first().copied(),
    }
}

fn model_name(provider: &ServerProvider, slug: &str) -> String {
    let known = provider.models.iter().find(|model| model.slug == slug);
    known.map_or_else(|| slug.to_owned(), |model| model.name.clone())
}

fn provider<'a>(machine: &'a Machine, selection: &ModelSelection) -> Option<&'a ServerProvider> {
    let mut all = machine.providers.iter();
    all.find(|entry| entry.instance_id == selection.instance_id)
}

impl Session {
    pub(super) fn fallback_for(
        &self,
        project: &ProjectId,
        default: ModelSelection,
    ) -> Option<Fallback> {
        let machine = self.machine_of_project(project);
        let settings = &machine.server_settings;
        let selection: ModelSelection =
            serde_json::from_value(settings["fallbackModelSelection"].clone()).ok()?;
        let now = time::now_ms();
        let out = provider(machine, &default)?;
        let window = exhausted(out, &default.model, now)?;
        let instead = provider(machine, &selection)?;
        let own = &settings["projectSettingsOverrides"][project]["providerInstances"];
        let usable = instead.enabled
            && instead.installed
            && instead.auth.status != "unauthenticated"
            && instead.availability.as_deref() != Some("unavailable")
            && own[&selection.instance_id]["enabled"] != false
            && exhausted(instead, &selection.model, now).is_none();
        usable.then(|| Fallback {
            model: model_name(instead, &selection.model),
            default_model: model_name(out, &default.model),
            default_provider: (out.display_name.clone()).unwrap_or_else(|| out.driver.clone()),
            resets_at: window["resetsAt"].as_str().map(str::to_owned),
            selection,
            default,
        })
    }

    /// The fallback the open draft uses, unless its model was picked.
    pub fn draft_fallback(&self, cx: &App) -> Option<Fallback> {
        if !matches!(self.selection, Selection::Draft { .. }) {
            return None;
        }
        let picks = self.picks(cx)?;
        let project = self.current_project(cx)?;
        let fallback = self.fallback_for(&project, self.default_model(&project)?)?;
        (!picks.explicit && picks.model.as_ref() == Some(&fallback.selection)).then_some(fallback)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn runs_out(driver: &str, model: &str, windows: Value) -> bool {
        let provider = json!({
            "instanceId": driver, "driver": driver, "enabled": true, "installed": true,
            "version": null, "status": "ready", "auth": {"status": "authenticated"},
            "checkedAt": "2026-12-12T10:00:00Z", "models": [],
            "usageLimits": {"windows": windows},
        });
        let provider: ServerProvider = serde_json::from_value(provider).unwrap();
        exhausted(&provider, model, 0).is_some()
    }

    #[test]
    fn a_model_runs_out_with_the_allowance_it_draws_on() {
        let spent = |id: &str| json!({"id": id, "usedPercent": 100});
        let gemini = json!([spent("gemini-weekly")]);
        assert!(runs_out("antigravity", "gemini-3-pro", gemini.clone()));
        assert!(!runs_out("antigravity", "claude-opus", gemini));
        assert!(!runs_out(
            "cursor",
            "composer-2",
            json!([spent("apiPercentUsed")])
        ));
        assert!(runs_out(
            "cursor",
            "gpt-6",
            json!([spent("apiPercentUsed")])
        ));
        let credits = json!([{"id": "primary", "usedPercent": 20}, spent("individual")]);
        assert!(!runs_out("codex", "gpt-6", credits));
        let past =
            json!([{"id": "five_hour", "usedPercent": 100, "resetsAt": "1969-01-01T00:00:00Z"}]);
        assert!(!runs_out("claudeAgent", "opus", past));
    }
}
