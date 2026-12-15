//! `mergeProviderSnapshot` (`apps/server/src/provider/ProviderRegistry.ts`): a fresh probe is
//! merged into the instance's previous snapshot, so a check that could not list models keeps the
//! ones already known and select defaults survive a listing that omits them.

use serde_json::{Map, Value, json};

fn driver(provider: &Value) -> &str {
    provider["driver"].as_str().unwrap_or_default()
}

fn is(provider: &Value, key: &str) -> bool {
    provider[key] == true
}

fn status(provider: &Value) -> &str {
    provider["status"].as_str().unwrap_or_default()
}

fn auth_status(provider: &Value) -> &str {
    provider["auth"]["status"].as_str().unwrap_or_default()
}

/// `shouldRetainMissingProviderModels`.
fn retains_missing_models(provider: &Value) -> bool {
    let driver = driver(provider);
    match driver {
        "pi" => {
            return !(is(provider, "installed")
                && matches!(status(provider), "ready" | "warning")
                && auth_status(provider) != "unknown");
        }
        "acpRegistry" => {
            return !(is(provider, "installed")
                && status(provider) == "ready"
                && !provider["nativeSessions"].is_null());
        }
        "kiro" => return true,
        "claudeAgent" => return status(provider) != "ready" || is(provider, "modelsIncomplete"),
        _ => {}
    }
    let (antigravity, codex, opencode) = (
        driver == "antigravity",
        driver == "codex",
        driver == "opencode",
    );
    if !antigravity && !codex && !opencode {
        return !(is(provider, "installed") && status(provider) == "ready");
    }
    if (antigravity || codex)
        && (!is(provider, "enabled") || auth_status(provider) == "unauthenticated")
    {
        return false;
    }
    let pending_antigravity =
        antigravity && status(provider) == "warning" && auth_status(provider) == "unknown";
    let pending_initial =
        is(provider, "enabled") && !is(provider, "installed") && status(provider) == "warning";
    let incomplete = is(provider, "installed")
        && (status(provider) == "error" || ((codex || opencode) && status(provider) == "warning"));
    pending_antigravity || pending_initial || incomplete
}

fn descriptors(model: &Value) -> Option<&Vec<Value>> {
    model["capabilities"]["optionDescriptors"].as_array()
}

/// `hasModelCapabilities`.
fn has_capabilities(model: &Value) -> bool {
    descriptors(model).is_some_and(|d| !d.is_empty())
}

/// `retainSelectDefaults`: a select without a default keeps the cached one while still offered.
fn retain_select_defaults(capabilities: &Value, previous: &Value) -> Value {
    let (Some(current), Some(cached)) = (
        capabilities["optionDescriptors"].as_array(),
        previous["optionDescriptors"].as_array(),
    ) else {
        return capabilities.clone();
    };
    let mut changed = false;
    let descriptors: Vec<Value> = current
        .iter()
        .map(|descriptor| {
            if descriptor["type"] != "select" || descriptor.get("currentValue").is_some() {
                return descriptor.clone();
            }
            let value = cached
                .iter()
                .find(|c| c["id"] == descriptor["id"] && c["type"] == "select")
                .and_then(|c| c.get("currentValue"));
            let offered = value.is_some_and(|value| {
                descriptor["options"]
                    .as_array()
                    .is_some_and(|options| options.iter().any(|o| &o["id"] == value))
            });
            match value {
                Some(value) if offered => {
                    changed = true;
                    let mut descriptor = descriptor.clone();
                    descriptor["currentValue"] = value.clone();
                    descriptor
                }
                _ => descriptor.clone(),
            }
        })
        .collect();
    if !changed {
        return capabilities.clone();
    }
    let mut capabilities = capabilities.clone();
    capabilities["optionDescriptors"] = Value::Array(descriptors);
    capabilities
}

/// `mergeProviderModels`.
fn merge_models(provider: &Value, previous: &[Value], next: &[Value]) -> Vec<Value> {
    let retain = retains_missing_models(provider);
    let update_required: Vec<&Value> = provider["updateRequiredModels"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|model| &model["slug"])
        .collect();
    let unavailable: Vec<&Value> = provider["subProviders"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|sub| !sub["unavailableReason"].is_null())
        .map(|sub| &sub["name"])
        .collect();
    let retainable: Vec<&Value> = previous
        .iter()
        .filter(|model| {
            model["isCustom"] != true
                && !update_required.contains(&&model["slug"])
                && !unavailable.contains(&&model["subProvider"])
        })
        .collect();
    if retain && next.is_empty() && !retainable.is_empty() {
        return retainable.into_iter().cloned().collect();
    }
    let preserve_default = !next.is_empty() && !next.iter().any(|m| m["isDefault"] == true);
    let mut merged: Vec<Value> = next
        .iter()
        .map(|model| {
            let Some(previous) = previous.iter().find(|p| p["slug"] == model["slug"]) else {
                return model.clone();
            };
            let capabilities = if !has_capabilities(model) && has_capabilities(previous) {
                previous["capabilities"].clone()
            } else {
                retain_select_defaults(&model["capabilities"], &previous["capabilities"])
            };
            let retain_default = preserve_default && previous["isDefault"] == true;
            let mut model = model.clone();
            if capabilities != model["capabilities"] {
                model["capabilities"] = capabilities;
            }
            if retain_default {
                let mut aliases: Vec<Value> = Vec::new();
                for alias in model["aliases"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .chain(previous["aliases"].as_array().into_iter().flatten())
                {
                    if !aliases.contains(alias) {
                        aliases.push(alias.clone());
                    }
                }
                model["isDefault"] = json!(true);
                if !aliases.is_empty() {
                    model["aliases"] = Value::Array(aliases);
                }
            }
            model
        })
        .collect();
    if retain {
        merged.extend(
            retainable
                .into_iter()
                .filter(|model| !next.iter().any(|n| n["slug"] == model["slug"]))
                .cloned(),
        );
    }
    merged
}

/// `retainsReadyCatalog`: one failed check after a ready one keeps offering its catalog.
fn retains_ready_catalog(previous: &Value, next: &Value, models: &[Value]) -> bool {
    is(next, "enabled")
        && is(next, "installed")
        && matches!(status(next), "error" | "warning")
        && auth_status(next) != "unauthenticated"
        && !models.is_empty()
        && (status(previous) == "ready"
            || (is(previous, "modelsRetained") && previous["checkedAt"] == next["checkedAt"]))
}

/// `mergeProviderSnapshot` without workspace snapshots or saved Antigravity accounts.
pub fn merge(previous: Option<&Value>, next: Value) -> Value {
    let Some(previous) = previous else {
        return next;
    };
    let empty = Vec::new();
    let models = merge_models(
        &next,
        previous["models"].as_array().unwrap_or(&empty),
        next["models"].as_array().unwrap_or(&empty),
    );
    let retained = retains_ready_catalog(previous, &next, &models);
    let opencode_metadata = driver(&next) == "opencode" && retains_missing_models(&next);
    let mut merged = match next {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    if opencode_metadata {
        for key in ["slashCommands", "skills"] {
            if merged
                .get(key)
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty)
            {
                merged.insert(key.into(), previous[key].clone());
            }
        }
    }
    merged.insert("models".into(), Value::Array(models));
    if retained {
        merged.insert("modelsRetained".into(), json!(true));
    }
    Value::Object(merged)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_claude_listing_keeps_known_models_after_the_new_ones() {
        let previous = json!({"driver": "claudeAgent", "status": "warning", "models": [
            {"slug": "a", "isCustom": false}, {"slug": "old", "isCustom": false},
            {"slug": "new", "isCustom": false}]});
        let next = json!({"driver": "claudeAgent", "status": "ready", "modelsIncomplete": true,
            "enabled": true, "installed": true, "auth": {"status": "authenticated"},
            "updateRequiredModels": [{"slug": "new"}],
            "models": [{"slug": "a", "isCustom": false}]});
        let merged = merge(Some(&previous), next);
        let slugs: Vec<&str> = merged["models"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["slug"].as_str())
            .collect();
        assert_eq!(slugs, ["a", "old"]);
    }
}
