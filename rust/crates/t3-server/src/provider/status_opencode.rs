//! OpenCode's status probe (`checkOpenCodeProviderStatus` → `checkOpenCode2`,
//! `loadOpenCode2Catalog`, `openCode2ProviderModels`): the CLI version picks the generation, and
//! a 2.x server lists the catalog through the instance's shared server.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use super::opencode_server::{self, Conn, Launch, location};
use super::status::run_version;

/// `OPENCODE_2_CATALOG_SETTLE_TIMEOUT_MS`.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(5);
const PROVIDER_NAME_TIMEOUT: Duration = Duration::from_secs(3);
const COMPACT: &str = "Summarize the conversation and reduce context usage";
const DEFAULT_VARIANT: &str = "t3:default";

/// One catalog entry (`OpenCode2Model`).
#[derive(Clone, PartialEq)]
pub struct CatalogModel {
    pub provider_id: String,
    pub id: String,
    pub name: String,
    pub provider_name: Option<String>,
    pub variants: Vec<String>,
    pub family: Option<String>,
    pub released: Option<f64>,
    pub deprecated: bool,
    pub price: Option<String>,
    /// `limit.input ?? limit.context`, the turn's context window.
    pub window: Option<i64>,
}

/// `readCatalog`: `model.list` named by `provider.list`.
pub async fn read_catalog(conn: &Conn, directory: Option<&str>) -> Option<Vec<CatalogModel>> {
    let query: Vec<(&str, &str)> = directory.map(location).into_iter().flatten().collect();
    let models = conn.get("/api/model", &query);
    let providers = async {
        tokio::time::timeout(PROVIDER_NAME_TIMEOUT, conn.get("/api/provider", &query))
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(Value::Null)
    };
    let (models, providers) = tokio::join!(models, providers);
    let models = models.ok()?;
    let names: HashMap<String, String> = providers["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|provider| {
            Some((
                provider["id"].as_str()?.to_owned(),
                provider["name"].as_str()?.to_owned(),
            ))
        })
        .collect();
    Some(
        models["data"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|model| catalog_model(model, &names))
            .collect(),
    )
}

/// One `model.list` entry.
pub fn catalog_model(model: &Value, names: &HashMap<String, String>) -> CatalogModel {
    let provider_id = model["providerID"].as_str().unwrap_or_default().to_owned();
    let base_cost = model["cost"]
        .as_array()
        .and_then(|costs| costs.iter().find(|cost| cost.get("tier").is_none()));
    CatalogModel {
        provider_name: names.get(&provider_id).cloned(),
        provider_id,
        id: model["id"].as_str().unwrap_or_default().to_owned(),
        name: model["name"].as_str().unwrap_or_default().to_owned(),
        variants: model["variants"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|variant| variant["id"].as_str().map(str::to_owned))
            .collect(),
        family: model["family"].as_str().map(str::to_owned),
        released: model["time"]["released"].as_f64(),
        deprecated: model["status"] == "deprecated",
        price: base_cost.map(|cost| {
            format!(
                "{}/{}",
                super::cursor_adapter::number(&cost["input"]),
                super::cursor_adapter::number(&cost["output"])
            )
        }),
        window: model["limit"]["input"]
            .as_i64()
            .or_else(|| model["limit"]["context"].as_i64()),
    }
}

fn fingerprint(models: &[CatalogModel]) -> Option<String> {
    if models.is_empty() {
        return None;
    }
    let mut lines: Vec<String> = models
        .iter()
        .map(|model| {
            let mut variants = model.variants.clone();
            variants.sort();
            json!([
                model.provider_id,
                model.id,
                model.name,
                model.provider_name,
                variants,
                model.family,
                model.released,
                model.deprecated,
                model.price
            ])
            .to_string()
        })
        .collect();
    lines.sort();
    Some(lines.join("\n"))
}

/// `makeOpenCode2ModelLoader` + `settleOpenCode2Catalog`: reads until two agree.
pub async fn load_settled(conn: &Conn, directory: Option<&str>) -> Option<Vec<CatalogModel>> {
    let first = read_catalog(conn, directory).await?;
    let mut latest = first.clone();
    let mut previous = fingerprint(&first);
    let settled = tokio::time::timeout(SETTLE_TIMEOUT, async {
        loop {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let Some(models) = read_catalog(conn, directory).await else {
                continue;
            };
            let current = fingerprint(&models);
            if !models.is_empty() {
                latest.clone_from(&models);
            }
            if current.is_some() && current == previous {
                return models;
            }
            previous = current;
        }
    })
    .await;
    Some(settled.unwrap_or(latest))
}

fn title_case(value: &str) -> String {
    value
        .split(['-', '_', '/'])
        .filter(|segment| !segment.is_empty())
        .map(|segment| {
            let mut chars = segment.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_uppercase().collect::<String>() + chars.as_str()
            })
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn variant_label(value: &str) -> String {
    if value == "xhigh" {
        "Extra High".to_owned()
    } else {
        title_case(value)
    }
}

fn default_variant<'a>(provider_id: &str, variants: &'a [String]) -> Option<&'a str> {
    if variants.len() == 1 {
        return Some(&variants[0]);
    }
    let has = |id: &str| {
        variants
            .iter()
            .find(|variant| *variant == id)
            .map(String::as_str)
    };
    if provider_id == "anthropic" || provider_id.starts_with("google") {
        return has("high");
    }
    if matches!(provider_id, "openai" | "opencode" | "opencode-go") {
        return has("medium").or_else(|| has("high"));
    }
    None
}

/// `openCodeVariantDescriptors`.
fn variant_descriptors(provider_id: &str, variants: &[String]) -> Vec<Value> {
    if variants.is_empty() {
        return Vec::new();
    }
    let inferred = default_variant(provider_id, variants);
    let mut options = vec![json!({"id": DEFAULT_VARIANT, "label": "Default"})];
    options.extend(variants.iter().map(|id| {
        let mut option = json!({"id": id, "label": variant_label(id)});
        if Some(id.as_str()) == inferred {
            option["isDefault"] = json!(true);
        }
        option
    }));
    vec![
        json!({"id": "variant", "label": "Reasoning", "type": "select",
        "options": options, "currentValue": DEFAULT_VARIANT}),
    ]
}

/// `DEFAULT_OPENCODE_MODEL_CAPABILITIES`, for custom models.
fn default_capabilities() -> Value {
    json!({"optionDescriptors": [
        {"id": "variant", "label": "Reasoning", "type": "select", "options": [
            {"id": "low", "label": "Low"},
            {"id": "medium", "label": "Medium", "isDefault": true},
            {"id": "high", "label": "High"},
            {"id": "xhigh", "label": "Extra High"}], "currentValue": "medium"},
        {"id": "agent", "label": "Agent", "type": "select", "options": [
            {"id": "build", "label": "Build", "isDefault": true},
            {"id": "plan", "label": "Plan"}], "currentValue": "build"}]})
}

fn release_line(id: &str) -> String {
    let size = regex::Regex::new(r"^\d+(\.\d+)?[bm]$").expect("size pattern");
    let digits = regex::Regex::new(r"[\d.]+").expect("digits pattern");
    id.to_lowercase()
        .split(['-', '_'])
        .map(|token| {
            if size.is_match(token) {
                token.to_owned()
            } else {
                digits.replace_all(token, "").into_owned()
            }
        })
        .collect()
}

/// `markOpenCodeLegacy`.
fn legacy(catalog: &[CatalogModel]) -> Vec<bool> {
    let family_key = |model: &CatalogModel| {
        model
            .family
            .as_ref()
            .filter(|family| !family.is_empty())
            .map(|family| format!("{}/{family}", model.provider_id))
    };
    let mut active: HashMap<String, Vec<(f64, String, Option<String>)>> = HashMap::new();
    for model in catalog {
        let (Some(key), Some(released)) = (family_key(model), model.released) else {
            continue;
        };
        if model.deprecated {
            continue;
        }
        active.entry(key).or_default().push((
            released,
            release_line(&model.id),
            model.price.clone(),
        ));
    }
    catalog
        .iter()
        .map(|model| {
            let line = release_line(&model.id);
            let superseded = match (family_key(model), model.released) {
                (Some(key), Some(released)) => active.get(&key).is_some_and(|others| {
                    others.iter().any(|(other, other_line, other_price)| {
                        *other > released
                            && (*other_line == line
                                || (model.price.is_some() && *other_price == model.price))
                    })
                }),
                _ => false,
            };
            model.deprecated || superseded
        })
        .collect()
}

fn locale_order(left: &str, right: &str) -> std::cmp::Ordering {
    left.to_lowercase()
        .cmp(&right.to_lowercase())
        .then_with(|| right.cmp(left))
}

/// `openCode2ProviderModels`.
pub fn provider_models(config: &Value, catalog: &[CatalogModel]) -> Vec<Value> {
    let legacy = legacy(catalog);
    let mut models: Vec<Value> = catalog
        .iter()
        .zip(legacy)
        .map(|(model, legacy)| {
            let label = model
                .provider_name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or(&model.provider_id);
            let mut entry = json!({
                "slug": format!("{}/{}", model.provider_id, model.id),
                "name": model.name,
            });
            if !label.eq_ignore_ascii_case("opencode") {
                entry["subProvider"] = json!(label);
            }
            entry["isCustom"] = json!(false);
            entry["capabilities"] = json!({"optionDescriptors":
                variant_descriptors(&model.provider_id, &model.variants)});
            if legacy {
                entry["isLegacy"] = json!(true);
            }
            entry
        })
        .collect();
    models.sort_by(|a, b| {
        locale_order(
            a["name"].as_str().unwrap_or_default(),
            b["name"].as_str().unwrap_or_default(),
        )
    });
    with_custom_models(models, config)
}

/// `providerModelsFromSettings` with OpenCode's default capabilities for custom models.
fn with_custom_models(models: Vec<Value>, config: &Value) -> Vec<Value> {
    let known: HashSet<String> = models
        .iter()
        .filter_map(|model| model["slug"].as_str().map(str::to_owned))
        .collect();
    let mut models = super::status_cursor::with_custom_models(models, config);
    for model in &mut models {
        if model["isCustom"] == true && !known.contains(model["slug"].as_str().unwrap_or_default())
        {
            model["capabilities"] = default_capabilities();
        }
    }
    models
}

fn compact() -> Value {
    json!([{"name": "compact", "description": COMPACT}])
}

/// The launch for an instance (`OpenCode2Server.make` input).
pub fn launch_of(instance: &Value, cwd: &Path) -> Launch {
    let mut launch = Launch::of(&instance["config"], cwd);
    launch.env = super::acp_flavor::instance_env(instance);
    launch
}

/// The installed CLI's generation (`probeOpenCodeBinary`): 2.x speaks the HTTP API this probes.
pub fn is_v2(version: &str) -> bool {
    version
        .split('.')
        .next()
        .and_then(|major| major.parse::<u64>().ok())
        .is_some_and(|major| major >= 2)
}

/// `checkOpenCodeProviderStatus` for an enabled instance.
pub async fn probe_opencode(instance_id: &str, instance: &Value, cwd: &Path) -> Value {
    let config = &instance["config"];
    let launch = launch_of(instance, cwd);
    let version = match run_version(&launch.binary, cwd, &launch.env).await {
        Ok((_, Some(version))) => version,
        Ok((_, None)) => {
            return json!({"installed": true, "version": null, "status": "error",
                "auth": {"status": "unknown"}, "models": with_custom_models(Vec::new(), config),
                "message": "Could not read the OpenCode version."});
        }
        Err(_) => {
            return json!({"installed": false, "version": null, "status": "error",
                "auth": {"status": "unknown"}, "models": with_custom_models(Vec::new(), config),
                "message": "OpenCode CLI (`opencode`) is not installed or not on PATH."});
        }
    };
    if !is_v2(&version) {
        return json!({"installed": true, "version": version, "status": "warning",
            "auth": {"status": "unknown"}, "models": with_custom_models(Vec::new(), config),
            "message": "This T3 Code server cannot run OpenCode 1.x sessions yet."});
    }
    let directory = launch
        .server_url
        .is_empty()
        .then(|| cwd.display().to_string());
    let read = opencode_server::with_conn(instance_id, &launch, |conn| async move {
        let models = load_settled(&conn, directory.as_deref()).await;
        let usage = usage_limits(&conn, directory.as_deref()).await;
        (models, usage)
    })
    .await;
    let advisory = super::status_advisory::opencode(&launch.binary, Some(&version), true).await;
    let mut fields = match read {
        Ok((Some(models), usage)) => {
            let count = models.len();
            let mut fields = json!({
                "installed": true,
                "version": version,
                "status": if count > 0 { "ready" } else { "warning" },
                "auth": {"status": if count > 0 { "authenticated" } else { "unknown" }},
                "models": provider_models(config, &models),
                "slashCommands": compact(),
                "message": if count > 0 {
                    format!("OpenCode {version} lists {count} model{}.", if count == 1 { "" } else { "s" })
                } else {
                    "OpenCode 2 is running, but it did not list any models yet.".to_owned()
                },
            });
            if let Some(usage) = usage {
                fields["usageLimits"] = usage;
            }
            fields
        }
        _ => json!({
            "installed": true,
            "version": version,
            "status": "error",
            "auth": {"status": "unknown"},
            "models": with_custom_models(Vec::new(), config),
            "slashCommands": compact(),
            "message": "OpenCode could not load its model list.",
        }),
    };
    fields["showInteractionModeToggle"] = json!(true);
    fields["supportedRuntimeModes"] = json!([
        "approval-required",
        "auto-accept-edits",
        "auto",
        "full-access"
    ]);
    fields["versionAdvisory"] = advisory;
    fields
}

/// `connection.usageLimits`: a server without the route (404) leaves the legacy reader's result.
async fn usage_limits(conn: &Conn, directory: Option<&str>) -> Option<Value> {
    let query: Vec<(&str, &str)> = directory.map(location).into_iter().flatten().collect();
    let limits = conn
        .get("/api/experimental/usage/limits", &query)
        .await
        .ok()?;
    from_server(&limits)
}

/// The server's usage report as T3's `usageLimits`; unsupported reports fall back to the legacy
/// reader like Node.
fn from_server(limits: &Value) -> Option<Value> {
    let data = if limits["data"].is_object() {
        &limits["data"]
    } else {
        limits
    };
    if data["unavailable"]["reason"] == "unsupported" {
        return None;
    }
    let mut usage = json!({"checkedAt": crate::time::now_iso(), "windows": data["windows"].as_array().cloned().unwrap_or_default()});
    if data["unavailable"].is_object() {
        usage["unavailable"] = data["unavailable"].clone();
    }
    Some(usage)
}
