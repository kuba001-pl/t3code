//! `orchestrator_capabilities` (`OrchestratorMcpService.capabilities`): the providers and models a
//! caller can delegate to, and the modes it may not exceed.

use std::collections::HashSet;

use serde_json::{Map, Value, json};

use super::ok;
use super::threads::service_caller;
use crate::SharedState;
use crate::mcp::{Caller, ToolResult};
use crate::orchestration::str_field;
use crate::server_config::{project_instance_enabled, read_providers, read_settings};

const FULL_CATALOG_DRIVERS: [&str; 3] = ["codex", "claudeAgent", "muse"];
const LISTED_MODEL_LIMIT: usize = 8;

fn models(provider: &Value) -> Vec<&Value> {
    provider["models"]
        .as_array()
        .into_iter()
        .flatten()
        .collect()
}

/// `visibleModels`: the models the user has not hidden, in their chosen order.
pub(super) fn visible_models<'a>(provider: &'a Value, preferences: &Value) -> Vec<&'a Value> {
    let order: Vec<&str> = preferences["modelOrder"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let hidden: Vec<&str> = preferences["hiddenModels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let rank = |model: &Value| {
        let slug = str_field(model, "slug").unwrap_or_default();
        order.iter().position(|s| *s == slug).unwrap_or(order.len())
    };
    let mut visible: Vec<&Value> = models(provider)
        .into_iter()
        .filter(|model| {
            model["isCustom"] == true
                || !hidden.contains(&str_field(model, "slug").unwrap_or_default())
        })
        .collect();
    visible.sort_by_key(|model| rank(model));
    visible
}

/// `resolveModelFavoriteSlug`: a favorite may name a model by an alias.
pub(super) fn favorite_slug(provider: &Value, model: &str) -> String {
    let all = models(provider);
    if all.iter().any(|m| str_field(m, "slug") == Some(model)) {
        return model.to_owned();
    }
    all.iter()
        .find(|m| {
            m["aliases"]
                .as_array()
                .is_some_and(|aliases| aliases.iter().any(|a| a == model))
        })
        .and_then(|m| str_field(m, "slug"))
        .unwrap_or(model)
        .to_owned()
}

/// `listCapabilityModels`: pinned models always, large catalogs cut, search terms filter.
fn list_models<'a>(
    provider: &'a Value,
    preferences: &Value,
    pinned: &dyn Fn(&Value) -> bool,
    terms: &[String],
) -> (Vec<&'a Value>, usize) {
    let visible = visible_models(provider, preferences);
    let provider_text = format!(
        "{} {} {}",
        str_field(provider, "instanceId").unwrap_or_default(),
        str_field(provider, "driver").unwrap_or_default(),
        str_field(provider, "displayName").unwrap_or_default()
    )
    .to_lowercase();
    let mut words: HashSet<&str> = provider_text.split_whitespace().collect();
    words.extend(provider_text.split(|c: char| !c.is_alphanumeric()));
    let model_text = |model: &Value| {
        format!(
            "{} {} {}",
            str_field(model, "slug").unwrap_or_default(),
            str_field(model, "name").unwrap_or_default(),
            str_field(model, "subProvider").unwrap_or_default()
        )
        .to_lowercase()
    };
    let model_terms: Vec<&String> = terms
        .iter()
        .filter(|term| {
            !words.contains(term.as_str())
                && (!provider_text.contains(term.as_str())
                    || visible
                        .iter()
                        .any(|m| model_text(m).contains(term.as_str())))
        })
        .collect();
    if !model_terms.is_empty() {
        let matches: Vec<&Value> = visible
            .iter()
            .copied()
            .filter(|m| {
                let text = model_text(m);
                model_terms.iter().all(|term| text.contains(term.as_str()))
            })
            .collect();
        let listed: Vec<&Value> = matches.iter().copied().take(LISTED_MODEL_LIMIT).collect();
        let omitted = matches.len() - listed.len();
        return (listed, omitted);
    }
    let current: Vec<&Value> = visible
        .iter()
        .copied()
        .filter(|m| m["isLegacy"] != true)
        .collect();
    let full = FULL_CATALOG_DRIVERS.contains(&str_field(provider, "driver").unwrap_or_default());
    let shown: Vec<&Value> = if full {
        current
    } else {
        current.into_iter().take(LISTED_MODEL_LIMIT).collect()
    };
    let listed: Vec<&Value> = visible
        .iter()
        .copied()
        .filter(|m| pinned(m) || shown.iter().any(|s| std::ptr::eq(*s, *m)))
        .collect();
    let omitted = visible.len() - listed.len();
    (listed, omitted)
}

/// `getProviderOptionCurrentValue` without a selection.
fn option_default(descriptor: &Value) -> Option<Value> {
    if descriptor["type"] == "boolean" {
        return descriptor.get("currentValue").cloned();
    }
    match descriptor.get("currentValue") {
        Some(Value::String(value)) if !value.is_empty() => return Some(json!(value)),
        Some(Value::Bool(true)) => return Some(json!(true)),
        _ => {}
    }
    descriptor["options"]
        .as_array()?
        .iter()
        .find(|o| o["isDefault"] == true)
        .map(|o| o["id"].clone())
}

/// `capabilityModelOption`.
fn model_option(descriptor: &Value) -> Value {
    let values = if descriptor["type"] == "boolean" {
        json!([false, true])
    } else {
        Value::Array(
            descriptor["options"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|o| o["id"].clone())
                .collect(),
        )
    };
    let mut out = Map::new();
    out.insert("id".into(), descriptor["id"].clone());
    out.insert("values".into(), values);
    if let Some(default) = option_default(descriptor) {
        out.insert("default".into(), default);
    }
    Value::Object(out)
}

/// `providerConstraints`.
pub(super) fn constraints(provider: &Value, enabled: bool) -> Vec<String> {
    let mut out = Vec::new();
    if provider["availability"] == "unavailable" {
        out.push(
            str_field(provider, "unavailableReason")
                .unwrap_or("Provider driver is unavailable.")
                .to_owned(),
        );
    }
    if !enabled {
        out.push("Provider instance is disabled.".into());
        return out;
    }
    if provider["installed"] != true {
        out.push("Provider executable is not installed.".into());
    }
    let status = str_field(provider, "status").unwrap_or_default();
    if status == "error" || status == "disabled" {
        out.push(
            str_field(provider, "message")
                .map_or_else(|| format!("Provider status is {status}."), str::to_owned),
        );
    }
    if provider["auth"]["status"] == "unauthenticated" {
        out.push("Provider is not authenticated.".into());
    }
    out
}

/// `knownOptions`: options the model no longer declares are dropped.
fn known_options(options: Option<&Value>, descriptors: Option<&Value>) -> Value {
    let Some(options) = options.and_then(Value::as_array) else {
        return json!([]);
    };
    let Some(descriptors) = descriptors.and_then(Value::as_array) else {
        return Value::Array(options.clone());
    };
    Value::Array(
        options
            .iter()
            .filter(|o| descriptors.iter().any(|d| d["id"] == o["id"]))
            .cloned()
            .collect(),
    )
}

pub async fn capabilities(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let context = service_caller(state, caller).await?;
    let settings = read_settings(&state.config.settings_path());
    let providers = read_providers(&state.config.caches_dir(), &settings);
    let parent = context.shell.as_ref();
    let project = parent.and_then(|p| str_field(p, "projectId"));
    let inherited = parent.map(|p| &p["modelSelection"]);
    let inherited_instance = inherited.and_then(|s| str_field(s, "instanceId"));
    let inherited_model = inherited.and_then(|s| str_field(s, "model"));
    let terms: Vec<String> = str_field(args, "search")
        .map(str::to_lowercase)
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    let favorites: Vec<(String, String)> = settings
        .get("favorites")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|f| {
            Some((
                str_field(f, "provider")?.to_owned(),
                str_field(f, "model")?.to_owned(),
            ))
        })
        .collect();
    let inherited_descriptors = providers
        .iter()
        .find(|p| str_field(p, "instanceId") == inherited_instance)
        .and_then(|p| {
            models(p)
                .into_iter()
                .find(|m| str_field(m, "slug") == inherited_model)
        })
        .and_then(|m| m["capabilities"].get("optionDescriptors"));
    let listed: Vec<Value> = providers
        .iter()
        .map(|provider| {
            let instance = str_field(provider, "instanceId").unwrap_or_default();
            // Snapshots list instances any project enables; delegate_task checks the caller's.
            let enabled = provider["enabled"] == true
                && (parent.is_none() || project_instance_enabled(&settings, project, instance));
            let constraints = constraints(provider, enabled);
            let is_favorite = |model: &Value| {
                let slug = str_field(model, "slug").unwrap_or_default();
                favorites
                    .iter()
                    .any(|(p, m)| p == instance && favorite_slug(provider, m) == slug)
            };
            let pinned = |model: &Value| {
                model["isCustom"] == true
                    || (inherited_instance == Some(instance)
                        && inherited_model == str_field(model, "slug"))
                    || is_favorite(model)
            };
            let preferences = settings
                .get("providerModelPreferences")
                .and_then(|p| p.get(instance))
                .cloned()
                .unwrap_or(Value::Null);
            let (models, omitted) = list_models(provider, &preferences, &pinned, &terms);
            let models: Vec<Value> = models
                .into_iter()
                .map(|model| {
                    let slug = str_field(model, "slug").unwrap_or_default();
                    let name = str_field(model, "name").unwrap_or_default();
                    let mut out = Map::new();
                    out.insert("id".into(), json!(slug));
                    if name.to_lowercase() != slug.to_lowercase() {
                        out.insert("label".into(), json!(name));
                    }
                    let options: Vec<Value> = model["capabilities"]["optionDescriptors"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(model_option)
                        .collect();
                    if !options.is_empty() {
                        out.insert("options".into(), Value::Array(options));
                    }
                    if is_favorite(model) {
                        out.insert("favorite".into(), json!(true));
                    }
                    Value::Object(out)
                })
                .collect();
            let mut out = Map::new();
            out.insert("providerInstanceId".into(), json!(instance));
            out.insert("driverKind".into(), provider["driver"].clone());
            out.insert(
                "displayName".into(),
                provider.get("displayName").cloned().unwrap_or(Value::Null),
            );
            out.insert("models".into(), Value::Array(models));
            if omitted > 0 {
                out.insert("omittedModels".into(), json!(omitted));
            }
            if let Some(modes) = provider["supportedRuntimeModes"]
                .as_array()
                .filter(|m| !m.is_empty())
            {
                out.insert("runtimeModes".into(), Value::Array(modes.clone()));
            }
            out.insert("canRunChildTask".into(), json!(constraints.is_empty()));
            out.insert(
                "canRunCrossProviderChildTask".into(),
                json!(constraints.is_empty()),
            );
            out.insert("constraints".into(), json!(constraints));
            Value::Object(out)
        })
        .collect();
    ok(json!({
        "parentThreadId": parent.map_or(Value::Null, |p| p["id"].clone()),
        "inheritedProviderInstanceId": inherited_instance,
        "inheritedModel": inherited_model,
        "inheritedOptions": known_options(inherited.and_then(|s| s.get("options")), inherited_descriptors),
        "runtimeMode": context.limits.runtime_mode,
        "interactionMode": context.limits.interaction_mode,
        "providers": listed,
        "features": {
            "appOwnedSubagents": true,
            "asyncPolling": true,
            "cancellation": true,
            "batchThreadCreation": true,
            "threadManagement": true,
            "incrementalThreadRead": true,
            "scheduledTasks": true,
            "maxBatchThreads": 20,
        },
    }))
}
