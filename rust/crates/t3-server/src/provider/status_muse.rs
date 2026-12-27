//! Muse Code's status probe (`checkMuseProviderStatus` in `packages/provider-muse`): `muse
//! --version`, then a read-only `muse serve` host for its `model/list` catalog.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::process::Command;

use super::muse_adapter::LATEST_DATE_MS;
use super::muse_rpc;
use super::status::{PROBE_ENV, UsageReport, parse_version, probe_limit};

/// `DEFAULT_TIMEOUT_MS`.
const VERSION_TIMEOUT: Duration = Duration::from_secs(4);
/// `resolveMuseStartupTimeoutMs` plus the catalog's own 4 seconds.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(8);
/// What reading the catalog may take on top of the start.
const CATALOG_TIMEOUT: Duration = Duration::from_secs(4);
const REASONING_EFFORTS: &[(&str, &str)] = &[
    ("none", "None"),
    ("minimal", "Minimal"),
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("xhigh", "Extra High"),
    ("max", "Max"),
    ("ultra", "Ultra"),
];
const FALLBACK_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const FALLBACK_DEFAULT_EFFORT: &str = "high";

/// `parseMuseVersion`: Muse's `x.y.z-R<rev>` build versions, else the first `x.y.z`.
pub(crate) fn parse_muse_version(text: &str) -> Option<String> {
    for token in text.split(|c: char| c.is_whitespace() || c == '(' || c == ')') {
        let token = token.trim_start_matches('v');
        let Some((base, revision)) = token.split_once("-R") else {
            continue;
        };
        let base_ok = base.split('.').count() == 3
            && base
                .split('.')
                .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()));
        let mut parts = revision.splitn(2, '.');
        let revision_ok = parts
            .next()
            .is_some_and(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
            && parts
                .next()
                .is_none_or(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()));
        if base_ok && revision_ok {
            return Some(token.to_owned());
        }
    }
    parse_version(text)
}

/// `museModelCapabilities`: the reasoning efforts a catalog entry reports, else the fallbacks.
pub(crate) fn model_capabilities(model: Option<&Value>) -> Value {
    let reported = model.and_then(|model| model["variants"].as_array());
    let efforts: Vec<&str> = match reported {
        Some(variants) => variants
            .iter()
            .filter_map(Value::as_str)
            .filter(|tier| REASONING_EFFORTS.iter().any(|(id, _)| id == tier))
            .collect(),
        None => FALLBACK_EFFORTS.to_vec(),
    };
    let preferred = match reported {
        Some(_) => model.and_then(|model| model["defaultReasoningEffort"].as_str()),
        None => Some(FALLBACK_DEFAULT_EFFORT),
    };
    let Some(default) = efforts
        .iter()
        .find(|tier| Some(**tier) == preferred)
        .or_else(|| efforts.first())
        .copied()
    else {
        return json!({"optionDescriptors": []});
    };
    let options: Vec<Value> = efforts
        .iter()
        .map(|id| {
            let label = REASONING_EFFORTS
                .iter()
                .find(|(tier, _)| tier == id)
                .map_or(*id, |(_, label)| label);
            let mut option = json!({"id": id, "label": label});
            if *id == default {
                option["isDefault"] = json!(true);
            }
            let description = model
                .and_then(|model| model["reasoningEffortVariants"].as_array())
                .and_then(|variants| variants.iter().find(|variant| variant["tier"] == *id))
                .and_then(|variant| variant["description"].as_str())
                .filter(|description| !description.is_empty());
            if let Some(description) = description {
                option["description"] = json!(description);
            }
            option
        })
        .collect();
    json!({"optionDescriptors": [{"id": "reasoningEffort", "label": "Reasoning", "type": "select",
        "currentValue": default, "options": options}]})
}

/// `discoverMuseModels`' mapping of a `model/list` answer; `None` for another provider's catalog.
fn catalog_models(catalog: &Value) -> Option<Vec<Value>> {
    if catalog["providerId"] != "meta" {
        return None;
    }
    let mut seen = std::collections::HashSet::new();
    let mut models = Vec::new();
    for model in catalog["models"].as_array()? {
        let Some(id) = model["modelId"].as_str().filter(|id| !id.is_empty()) else {
            continue;
        };
        if model["providerId"] != "meta" || !seen.insert(id.to_owned()) {
            continue;
        }
        let label = model["displayLabel"]
            .as_str()
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .unwrap_or(id);
        let name = if label == id && label.starts_with("muse-") {
            label
                .replace('-', " ")
                .split(' ')
                .map(|word| {
                    let mut chars = word.chars();
                    match chars.next() {
                        Some(first) if first.is_ascii_lowercase() => {
                            first.to_ascii_uppercase().to_string() + chars.as_str()
                        }
                        _ => word.to_owned(),
                    }
                })
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            label.to_owned()
        };
        models.push(json!({"slug": id, "name": name, "isCustom": false,
            "isDefault": model["isDefault"] == true, "capabilities": model_capabilities(Some(model))}));
    }
    Some(models)
}

/// `museUsageToLimits`: a `usage/changed` report as Limits windows, with its tier as the plan.
/// `None` when it does not fit `MuseSubscriptionUsage`.
pub(super) fn usage_report(usage: &Value) -> Option<UsageReport> {
    let date = |value: &Value| {
        value
            .as_f64()
            .filter(|ms| *ms > 0.0 && *ms <= LATEST_DATE_MS)
            .map(|ms| crate::time::format_iso(ms as i64))
    };
    let used = |window: &Value| {
        window["usedPercent"]
            .as_f64()
            .filter(|used| *used >= 0.0)
            .map(|used| {
                if used > 100.0 {
                    json!(100)
                } else {
                    window["usedPercent"].clone()
                }
            })
    };
    let (window, weekly) = (&usage["window"], &usage["weekly"]);
    let duration = window["windowDurationMins"]
        .as_f64()
        .filter(|mins| *mins > 0.0)?;
    let tier = usage["tier"].as_str()?.trim();
    Some(UsageReport {
        checked_at: date(&usage["observedAtMs"])?,
        windows: vec![
            json!({"id": "session", "kind": "session", "label": "Session",
                "usedPercent": used(window)?, "resetsAt": date(&window["resetsAtMs"])?,
                "windowDurationMins": if duration.fract() == 0.0 { json!(duration as i64) } else { json!(duration) }}),
            json!({"id": "weekly", "kind": "weekly", "label": "Weekly",
                "usedPercent": used(weekly)?, "resetsAt": date(&weekly["resetsAtMs"])?,
                "windowDurationMins": 7 * 24 * 60}),
        ],
        plan: (!tier.is_empty()).then(|| tier.to_owned()),
    })
}

fn fields(installed: bool, version: Option<&str>, status: &str, message: Option<&str>) -> Value {
    let mut fields = json!({"installed": installed, "version": version, "status": status,
        "auth": {"status": "unknown"}, "setup": {"canAuthenticate": false, "canInstall": false},
        "slashCommands": [{"name": "compact",
            "description": "Summarize the conversation and reduce context usage"}]});
    if let Some(message) = message {
        fields["message"] = json!(message);
    }
    fields
}

pub async fn probe_muse(instance: &Value, cwd: &Path) -> Value {
    let mut fields = probe_muse_fields(instance, cwd).await;
    fields["versionAdvisory"] = super::status_advisory::muse(
        &muse_rpc::binary(&instance["config"]),
        &muse_rpc::environment(instance),
        fields["version"].as_str(),
        fields["installed"] == true,
    )
    .await;
    fields
}

/// `museHome` of a read-only host: where this installation keeps its sessions.
pub(crate) async fn usage_home(
    config: Option<&Value>,
    environment: &HashMap<String, String>,
    startup: Duration,
) -> Option<String> {
    let binary =
        crate::workspace::paths::expand_home(&muse_rpc::binary(config.unwrap_or(&Value::Null)));
    let mut env: Vec<(String, String)> = environment.clone().into_iter().collect();
    for (name, value) in [("MUSE_NO_AUTO_UPDATE", "1"), PROBE_ENV] {
        if !environment.contains_key(name) {
            env.push((name.to_owned(), value.to_owned()));
        }
    }
    let cwd = crate::workspace::paths::home_dir();
    let args = muse_rpc::read_only_args();
    let host = muse_rpc::MuseHost::start(&binary, &args, Path::new(&cwd), &env, true, None);
    let host = tokio::time::timeout(startup, host).await.ok()?.ok()?;
    let home = host.home.clone();
    host.close().await;
    home
}

async fn probe_muse_fields(instance: &Value, cwd: &Path) -> Value {
    let binary = muse_rpc::binary(&instance["config"]);
    let mut env = muse_rpc::environment(instance);
    env.push((PROBE_ENV.0.to_owned(), PROBE_ENV.1.to_owned()));
    let version_run = tokio::time::timeout(
        probe_limit(&env, "MUSE", VERSION_TIMEOUT),
        Command::new(&binary)
            .arg("--version")
            .current_dir(cwd)
            .env_remove("META_API_KEY")
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await;
    let output = match version_run {
        Err(_) => {
            return fields(
                true,
                None,
                "error",
                Some("Muse Code CLI version check timed out."),
            );
        }
        Ok(Err(error)) => {
            let missing = error.kind() == std::io::ErrorKind::NotFound;
            return fields(
                !missing,
                None,
                "error",
                Some(if missing {
                    "Muse Code CLI (`muse`) was not found. Install Muse Code and run `muse login` on this T3 server host."
                } else {
                    "Failed to execute Muse Code CLI. Check its binary path on this T3 server host."
                }),
            );
        }
        Ok(Ok(output)) => output,
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let version = parse_muse_version(&stdout).or_else(|| parse_muse_version(&stderr));
    if !output.status.success() {
        // T3 runs Muse with MUSE_NO_AUTO_UPDATE=1, so a launcher whose runtime was never fetched
        // refuses to install it; a manual run completes setup.
        let message = if stderr.contains("installed binary is missing") {
            "Muse Code has not finished installing. Run `muse --version` on this T3 server host, then refresh its status."
        } else {
            "Muse Code CLI is installed but failed to run."
        };
        return fields(true, version.as_deref(), "error", Some(message));
    }
    let startup = probe_limit(&env, "MUSE", STARTUP_TIMEOUT);
    let catalog = tokio::time::timeout(startup + CATALOG_TIMEOUT, async {
        let args = muse_rpc::read_only_args();
        let host = muse_rpc::MuseHost::start(&binary, &args, cwd, &env, true, None);
        let host = tokio::time::timeout(startup, host).await.ok()?.ok()?;
        let listed = host.client.request("model/list", json!({})).await.ok();
        host.close().await;
        catalog_models(&listed?)
    })
    .await
    .ok()
    .flatten();
    let Some(models) = catalog else {
        return fields(
            true,
            version.as_deref(),
            "error",
            Some(
                "Muse Code SDK could not read the model catalog. Check your Muse installation and run `muse login` on this T3 server host.",
            ),
        );
    };
    // MSP has no auth signal and serves cached models while logged out.
    let mut out = if models.is_empty() {
        fields(
            true,
            version.as_deref(),
            "warning",
            Some(
                "Muse Code returned no models. Run `muse login` on this T3 server host and refresh its status.",
            ),
        )
    } else {
        fields(true, version.as_deref(), "ready", None)
    };
    out["models"] = Value::Array(models);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn muse_versions_keep_their_build_revision() {
        assert_eq!(
            parse_muse_version("muse 1.4.3-R5018.1").as_deref(),
            Some("1.4.3-R5018.1")
        );
        assert_eq!(parse_muse_version("muse 1.0.0").as_deref(), Some("1.0.0"));
    }

    #[test]
    fn unlabelled_muse_models_get_title_case_names() {
        let models = catalog_models(&json!({"providerId": "meta", "models": [
            {"modelId": "muse-lite", "displayLabel": "muse-lite", "providerId": "meta",
             "isDefault": false, "variants": "unknown"}]}))
        .unwrap();
        assert_eq!(models[0]["name"], "Muse Lite");
        assert_eq!(
            models[0]["capabilities"]["optionDescriptors"][0]["currentValue"],
            "high"
        );
    }
}
