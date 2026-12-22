//! Modes and models a caller may start work with (`delegatedTaskModes.ts`, the model checks in
//! `OrchestratorMcpService.ts`).

use serde_json::{Value, json};

use super::failure;
use crate::orchestration::str_field;

const LISTED_MODEL_LIMIT: usize = 8;
/// `ACP_SESSION_MODE_OPTION_ID`: the synthetic option that sets an ACP agent's session mode.
const ACP_SESSION_MODE_OPTION_ID: &str = "mode";

/// `runtimeModeRank`.
pub fn runtime_rank(mode: &str) -> u8 {
    match mode {
        "approval-required" => 0,
        "auto-accept-edits" => 1,
        "auto" => 2,
        _ => 3,
    }
}

/// `resolveRuntimeMode`: the mode asked for, never broader than the parent's. An inherited mode
/// the provider does not offer steps down; an explicitly requested one is refused.
pub fn resolve_runtime_mode(
    parent: &str,
    requested: Option<&str>,
    target: Option<(&str, &[Value])>,
) -> Result<String, Value> {
    let inherited = requested.is_none_or(|r| r == "inherit");
    let resolved = if inherited {
        parent
    } else {
        requested.unwrap_or(parent)
    };
    if runtime_rank(resolved) > runtime_rank(parent) {
        return Err(failure(
            "runtime_mode_escalation_denied",
            &format!("Child runtime mode {resolved} is broader than parent mode {parent}."),
        ));
    }
    let Some((instance, supported)) = target.filter(|(_, s)| !s.is_empty()) else {
        return Ok(resolved.to_owned());
    };
    let supported: Vec<&str> = supported.iter().filter_map(Value::as_str).collect();
    if supported.contains(&resolved) {
        return Ok(resolved.to_owned());
    }
    if !inherited {
        return Err(failure(
            "invalid_request",
            &format!(
                "Provider {instance} does not offer runtime mode {resolved}, so it would run as approval-required. Use one of: {}.",
                supported.join(", ")
            ),
        ));
    }
    Ok(supported
        .iter()
        .filter(|mode| runtime_rank(mode) <= runtime_rank(resolved))
        .max_by_key(|mode| runtime_rank(mode))
        .map_or("approval-required", |m| *m)
        .to_owned())
}

/// `resolveInteractionMode`.
pub fn resolve_interaction_mode(parent: &str, requested: Option<&str>) -> Result<String, Value> {
    let resolved = match requested {
        None | Some("inherit") => parent,
        Some(mode) => mode,
    };
    let rank = |mode: &str| u8::from(mode != "plan");
    if rank(resolved) > rank(parent) {
        return Err(failure(
            "interaction_mode_escalation_denied",
            &format!("Child interaction mode {resolved} is broader than parent mode {parent}."),
        ));
    }
    Ok(resolved.to_owned())
}

/// `providerOptionDescriptors`: every option a provider instance advertises, across its models.
pub fn provider_option_descriptors(provider: Option<&Value>) -> Vec<&Value> {
    provider
        .and_then(|p| p["models"].as_array())
        .into_iter()
        .flatten()
        .flat_map(|m| {
            m["capabilities"]["optionDescriptors"]
                .as_array()
                .into_iter()
                .flatten()
        })
        .collect()
}

fn is_agent_mode_pick(selection: &Value, descriptors: &[&Value]) -> bool {
    selection["id"] == ACP_SESSION_MODE_OPTION_ID
        || descriptors
            .iter()
            .any(|d| d["id"] == selection["id"] && d["role"] == "mode")
}

/// `withoutAgentModePicks`.
pub fn without_agent_mode_picks(options: &Value, descriptors: &[&Value]) -> Value {
    options
        .as_array()
        .into_iter()
        .flatten()
        .filter(|selection| !is_agent_mode_pick(selection, descriptors))
        .cloned()
        .collect()
}

/// `refuseAgentModePick`: only a full-access caller may set an agent's own session mode.
pub fn refuse_agent_mode_pick(
    caller_runtime_mode: &str,
    picked: Option<&Value>,
    descriptors: &[&Value],
    held: Option<&Value>,
) -> Result<(), Value> {
    if caller_runtime_mode == "full-access" {
        return Ok(());
    }
    let held: Vec<&Value> = held
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .collect();
    let pick = picked
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|selection| {
            is_agent_mode_pick(selection, descriptors)
                && !held
                    .iter()
                    .any(|h| h["id"] == selection["id"] && h["value"] == selection["value"])
        });
    match pick {
        None => Ok(()),
        Some(pick) => Err(failure(
            "runtime_mode_escalation_denied",
            &format!(
                "Option {} sets the agent's own mode, which T3 cannot hold to {caller_runtime_mode}. Only a full-access caller may set it; leave it out.",
                str_field(pick, "id").unwrap_or_default()
            ),
        )),
    }
}

/// `advertisedModel`: by slug, else by alias.
pub fn advertised_model<'a>(provider: &'a Value, model: &str) -> Option<&'a Value> {
    let models = provider["models"].as_array()?;
    models
        .iter()
        .find(|m| str_field(m, "slug") == Some(model))
        .or_else(|| {
            models.iter().find(|m| {
                m["aliases"].as_array().is_some_and(|aliases| {
                    aliases
                        .iter()
                        .filter_map(Value::as_str)
                        .any(|a| a.to_lowercase() == model.to_lowercase())
                })
            })
        })
}

fn last_segment(slug: &str) -> String {
    slug.rsplit('/').next().unwrap_or(slug).to_lowercase()
}

/// `advertisedModelsHint`.
fn advertised_models_hint(models: &[Value], requested: &str) -> String {
    let wanted = last_segment(requested);
    let close: Vec<&str> = models
        .iter()
        .filter_map(|m| str_field(m, "slug"))
        .filter(|slug| last_segment(slug) == wanted)
        .collect();
    if !close.is_empty() {
        return format!(
            "Did you mean {}?",
            close
                .iter()
                .take(LISTED_MODEL_LIMIT)
                .copied()
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    let mut sorted: Vec<&Value> = models.iter().collect();
    sorted.sort_by_key(|m| m["isLegacy"] == true);
    let listed: Vec<&str> = sorted
        .iter()
        .take(LISTED_MODEL_LIMIT)
        .filter_map(|m| str_field(m, "slug"))
        .collect();
    let omitted = models.len() - listed.len();
    format!(
        "Advertised models: {}{}.",
        listed.join(", "),
        if omitted > 0 {
            format!(" and {omitted} more; orchestrator_capabilities with search finds them")
        } else {
            String::new()
        }
    )
}

fn with_v(version: &str) -> String {
    if version.starts_with('v') {
        version.to_owned()
    } else {
        format!("v{version}")
    }
}

/// `requireAdvertisedModel`: a provider that lists no models accepts any slug.
pub fn require_advertised_model(provider: &Value, model: &str) -> Result<(), Value> {
    let models = provider["models"].as_array().cloned().unwrap_or_default();
    if models.is_empty() || advertised_model(provider, model).is_some() {
        return Ok(());
    }
    let instance = str_field(provider, "instanceId").unwrap_or_default();
    let update_required = provider["updateRequiredModels"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|m| str_field(m, "slug") == Some(model));
    let message = match update_required {
        None => format!(
            "Model {model} is not advertised by provider {instance}. {}",
            advertised_models_hint(&models, model)
        ),
        Some(required) => {
            let detected =
                str_field(provider, "installedVersion").or(str_field(provider, "version"));
            format!(
                "Model {model} needs provider {instance} at {} or newer, but the detected CLI is {}. Ask the user to update it or point the provider's binary path at a newer install.",
                with_v(str_field(required, "minVersion").unwrap_or_default()),
                detected.map_or_else(|| "an unknown version".to_owned(), with_v)
            )
        }
    };
    Err(failure("model_unavailable", &message))
}

/// `invalidOptionSelections`.
fn invalid_option_selections(
    selections: &[Value],
    descriptors: Option<&Vec<Value>>,
) -> Vec<String> {
    let mut problems = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    for selection in selections {
        let id = str_field(selection, "id").unwrap_or_default();
        if seen.contains(&id) {
            problems.push(format!("Option {id} was specified more than once."));
            continue;
        }
        seen.push(id);
        let Some(descriptors) = descriptors else {
            continue;
        };
        let Some(descriptor) = descriptors.iter().find(|d| d["id"] == id) else {
            let known: Vec<&str> = descriptors
                .iter()
                .filter_map(|d| str_field(d, "id"))
                .collect();
            let known = if known.is_empty() {
                "none".to_owned()
            } else {
                known.join(", ")
            };
            problems.push(format!("Unknown option {id}; supported options: {known}."));
            continue;
        };
        if descriptor["type"] == "boolean" && !selection["value"].is_boolean() {
            problems.push(format!("Option {id} expects a boolean value."));
            continue;
        }
        let choices: Vec<&str> = descriptor["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| str_field(c, "id"))
            .collect();
        if descriptor["type"] == "select" && !choices.iter().any(|c| selection["value"] == json!(c))
        {
            problems.push(format!(
                "Option {id} must be one of: {}.",
                choices.join(", ")
            ));
        }
    }
    problems
}

/// `withLegacyUltracodeEffort`: ultracode was a Claude effort level that ran at xhigh.
fn with_legacy_ultracode_effort(
    descriptors: Option<&Vec<Value>>,
    selections: &[Value],
) -> Vec<Value> {
    let raw = |id: &str| {
        selections
            .iter()
            .find(|s| s["id"] == id)
            .map(|s| &s["value"])
    };
    let offers_toggle = descriptors.is_some_and(|descriptors| {
        descriptors
            .iter()
            .any(|d| d["id"] == "ultracode" && d["type"] == "boolean")
    });
    if raw("effort") != Some(&json!("ultracode")) || !offers_toggle {
        return selections.to_vec();
    }
    let mut normalized: Vec<Value> = selections
        .iter()
        .map(|s| {
            if s["id"] == "effort" && s["value"] == "ultracode" {
                json!({"id": "effort", "value": "xhigh"})
            } else {
                s.clone()
            }
        })
        .collect();
    if raw("ultracode").is_none() {
        normalized.push(json!({"id": "ultracode", "value": true}));
    }
    normalized
}

/// `modelCatalogSwitchedByOptions`: on the generic ACP driver an unlisted model can belong to the
/// catalog another picked option switches to; returns the listed model offering that switch.
pub fn model_catalog_switched_by_options<'a>(
    provider: &'a Value,
    model: &str,
    options: Option<&Value>,
) -> Option<&'a Value> {
    let options = options?.as_array()?;
    if provider["driver"] != "acpRegistry" || advertised_model(provider, model).is_some() {
        return None;
    }
    provider["models"].as_array()?.iter().find(|candidate| {
        options.iter().any(|selection| {
            candidate["capabilities"]["optionDescriptors"]
                .as_array()
                .and_then(|d| d.iter().find(|entry| entry["id"] == selection["id"]))
                .is_some_and(|d| {
                    d["type"] == "select"
                        && d.get("role").is_none_or(Value::is_null)
                        && d["currentValue"] != selection["value"]
                        && d["options"].as_array().is_some_and(|choices| {
                            choices.iter().any(|c| c["id"] == selection["value"])
                        })
                })
        })
    })
}

/// `validateModelOptions`.
pub fn validate_model_options(
    provider: &Value,
    model: &str,
    options: Option<&Value>,
    descriptor_model: Option<&Value>,
) -> Result<Option<Value>, Value> {
    let Some(options) = options.and_then(Value::as_array) else {
        return Ok(None);
    };
    let descriptors = descriptor_model
        .or_else(|| advertised_model(provider, model))
        .and_then(|m| m["capabilities"]["optionDescriptors"].as_array());
    let options = with_legacy_ultracode_effort(descriptors, options);
    let invalid = invalid_option_selections(&options, descriptors);
    if invalid.is_empty() {
        Ok(Some(Value::Array(options)))
    } else {
        Err(failure(
            "invalid_request",
            &format!(
                "Model {model} on provider {} rejected options: {}",
                str_field(provider, "instanceId").unwrap_or_default(),
                invalid.join(" ")
            ),
        ))
    }
}

/// `firstLineTitle`: the first non-blank line, trimmed.
pub fn first_line_title(title: Option<&str>) -> Option<String> {
    title?
        .split(['\r', '\n', '\u{2028}', '\u{2029}'])
        .find(|line| !line.trim().is_empty())
        .map(|line| line.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inherited_modes_step_down_to_what_the_provider_offers() {
        let modes = [json!("approval-required"), json!("auto")];
        assert_eq!(
            resolve_runtime_mode("full-access", None, Some(("p", &modes))).unwrap(),
            "auto"
        );
        assert!(resolve_runtime_mode("auto", Some("full-access"), None).is_err());
        assert!(resolve_interaction_mode("plan", Some("default")).is_err());
    }

    #[test]
    fn titles_keep_their_first_line() {
        assert_eq!(
            first_line_title(Some("\n  a b \nc")).as_deref(),
            Some("a b")
        );
        assert_eq!(first_line_title(Some("  ")), None);
    }
}
