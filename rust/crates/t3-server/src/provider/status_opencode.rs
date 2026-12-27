//! OpenCode's status probe (`checkOpenCodeProviderStatus`): the CLI's or the configured server's
//! version picks the generation. A 2.x server lists the catalog through the instance's shared
//! server, a 1.x one its inventory through the instance's helper server.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use super::opencode_catalog;
use super::opencode_server::{self, Conn, HttpError, Launch, location};
use super::opencode_usage;
use super::opencode1_server::{self, CallError, Client};
use super::status::{PROBE_ENV, parse_version, probe_limit};
use super::workspace_snapshots::{Found, Models, SCAN_TIMEOUT};

/// `OPENCODE_2_CATALOG_SETTLE_TIMEOUT_MS`.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(5);
const SETTLE_PAUSE: Duration = Duration::from_millis(250);
/// `PLUGIN_ACTIVATION_DEADLINE`.
const ACTIVATION_DEADLINE: Duration = Duration::from_secs(120);
/// How long a 1.x server may take for one list of a folder.
const LIST_TIMEOUT: Duration = Duration::from_secs(10);
const PROVIDER_NAME_TIMEOUT: Duration = Duration::from_secs(3);
/// Stops a hung `--version`; wrapped installs can take several seconds to start cold.
const VERSION_TIMEOUT: Duration = Duration::from_secs(10);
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

/// `loadOpenCode2Catalog`: `model.list` named by `provider.list`, when that answers in time.
async fn read_catalog(
    conn: &Conn,
    directory: Option<&str>,
) -> Result<Vec<CatalogModel>, HttpError> {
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
    Ok(catalog(&models?, &providers))
}

fn catalog(models: &Value, providers: &Value) -> Vec<CatalogModel> {
    let names: HashMap<String, String> = entries(&providers["data"])
        .filter_map(|provider| {
            Some((
                provider["id"].as_str()?.to_owned(),
                provider["name"].as_str()?.to_owned(),
            ))
        })
        .collect();
    entries(&models["data"])
        .map(|model| catalog_model(model, &names))
        .collect()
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
        price: base_cost.map(price),
        window: model["limit"]["input"]
            .as_i64()
            .or_else(|| model["limit"]["context"].as_i64()),
    }
}

/// `openCodePrice`.
fn price(cost: &Value) -> String {
    let number = super::cursor_adapter::number;
    format!("{}/{}", number(&cost["input"]), number(&cost["output"]))
}

pub(super) fn fingerprint(models: &[CatalogModel]) -> Option<String> {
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

/// `loadOpenCode2DirectoryCatalog`: missing provider names would relabel every model, so a read
/// nothing settles needs them.
pub(super) async fn read_named_catalog(
    conn: &Conn,
    directory: Option<&str>,
) -> Result<Vec<CatalogModel>, HttpError> {
    let query: Vec<(&str, &str)> = directory.map(location).into_iter().flatten().collect();
    let providers = async {
        tokio::time::timeout(PROVIDER_NAME_TIMEOUT, conn.get("/api/provider", &query))
            .await
            .unwrap_or(Err(HttpError {
                status: 0,
                body: Value::Null,
            }))
    };
    let (models, providers) = tokio::try_join!(conn.get("/api/model", &query), providers)?;
    Ok(catalog(&models, &providers))
}

/// `readSettledOpenCode2Catalog`: `None` when the reads fail or never agree, so a partial catalog
/// never passes for a settled one.
pub(super) async fn read_settled(
    conn: &Conn,
    directory: Option<&str>,
) -> Option<Vec<CatalogModel>> {
    let settle = async {
        let mut previous = None;
        loop {
            let models = read_named_catalog(conn, directory).await.ok()?;
            let current = fingerprint(&models);
            if current.is_some() && current == previous {
                return Some(models);
            }
            previous = current;
            tokio::time::sleep(SETTLE_PAUSE).await;
        }
    };
    tokio::time::timeout(conn.probe_timeout(SETTLE_TIMEOUT), settle)
        .await
        .ok()?
}

/// `makeOpenCode2ModelLoader`: reads the machine's catalog until two reads agree. One that does
/// not settle in time gives its newest models, and one without any those of the last check.
async fn load_machine(
    instance_id: &str,
    conn: &Arc<Conn>,
    directory: Option<&str>,
) -> Option<Vec<CatalogModel>> {
    let read = || {
        opencode_catalog::follow_machine(instance_id, conn, directory);
        read_catalog(conn, directory)
    };
    let first = tokio::time::timeout(ACTIVATION_DEADLINE, async {
        loop {
            match read().await {
                Err(error) if is_activating(&error) => {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                read => return read.ok(),
            }
        }
    })
    .await;
    let mut latest = Vec::new();
    if let Ok(first) = first {
        let first = first?;
        let mut previous = fingerprint(&first);
        latest = first;
        let settle = async {
            loop {
                tokio::time::sleep(SETTLE_PAUSE).await;
                let Ok(models) = read().await else {
                    return (!latest.is_empty()).then_some(());
                };
                let current = fingerprint(&models);
                if current.is_some() {
                    latest = models;
                    if current == previous {
                        return Some(());
                    }
                }
                previous = current;
            }
        };
        let settled = tokio::time::timeout(conn.probe_timeout(SETTLE_TIMEOUT), settle).await;
        settled.unwrap_or(Some(()))?;
    }
    if latest.is_empty() {
        return Some(opencode_catalog::last_loaded(instance_id));
    }
    opencode_catalog::keep_loaded(instance_id, &latest);
    Some(latest)
}

/// A cold OpenCode answers 503 for about a minute while its plugins activate.
fn is_activating(error: &HttpError) -> bool {
    error.tag() == Some("ServiceUnavailableError") && error.body["service"] == "plugin"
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

/// `probeOpenCodeBinary`: the installed CLI's version.
pub async fn binary_version(launch: &Launch) -> Result<String, String> {
    let mut command = tokio::process::Command::new(&launch.binary);
    command
        .arg("--version")
        .current_dir(&launch.cwd)
        .envs(launch.env.iter().map(|(key, value)| (key, value)))
        .env(PROBE_ENV.0, PROBE_ENV.1)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let limit = probe_limit(&launch.env, "OPENCODE", VERSION_TIMEOUT);
    let output = tokio::time::timeout(limit, command.output())
        .await
        .map_err(|_| {
            let seconds = limit.as_millis() as f64 / 1000.0;
            format!("OpenCode CLI version probe timed out after {seconds} seconds.")
        })?
        .map_err(|error| {
            let reason = if error.kind() == std::io::ErrorKind::NotFound {
                format!("spawn {} ENOENT", launch.binary)
            } else {
                error.to_string()
            };
            format!("Failed to execute '{} --version': {reason}", launch.binary)
        })?;
    parse_version(&String::from_utf8_lossy(&output.stdout)).ok_or_else(|| {
        "Unable to determine OpenCode version from `opencode --version` output.".to_owned()
    })
}

/// `isLocalOpenCodeServerUrl`: a server on this machine can outlive the CLI it was started from.
fn is_local(server_url: &str) -> bool {
    url::Url::parse(server_url).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && match url.host() {
                Some(url::Host::Domain(name)) => name == "localhost",
                Some(url::Host::Ipv4(address)) => address.is_loopback(),
                Some(url::Host::Ipv6(address)) => address.is_loopback(),
                None => false,
            }
    })
}

pub fn broken_version(version: &str) -> Option<String> {
    super::status::broken_version("opencode", "OpenCode", version)
}

fn unusable(config: &Value, installed: bool, version: Option<&str>, message: &str) -> Value {
    json!({"installed": installed, "version": version, "status": "error",
        "auth": {"status": "unknown"}, "models": with_custom_models(Vec::new(), config),
        "message": message})
}

/// `formatOpenCodeProbeError` around the snapshot it goes into.
fn probe_failure(
    launch: &Launch,
    config: &Value,
    version: Option<&str>,
    label: &str,
    detail: &str,
) -> Value {
    static REJECTED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?:^|\s)(?:status(?:\s+code)?(?:\s*[:=]\s*|\s+)|http(?:/\d(?:\.\d)?)?\s+)(?:401|403)\b|\b(?:unauthorized|forbidden)\b",
        )
        .expect("rejection pattern")
    });
    let detail = detail.trim();
    let lower = detail.to_lowercase();
    let has = |texts: &[&str]| texts.iter().any(|text| lower.contains(text));
    if !launch.server_url.is_empty() {
        if REJECTED.is_match(&lower) {
            let mut fields = unusable(
                config,
                true,
                version,
                "OpenCode server rejected authentication. Check the server URL and password.",
            );
            fields["auth"]["status"] = json!("unauthenticated");
            return fields;
        }
        let message = if has(&[
            "econnrefused",
            "enotfound",
            "fetch failed",
            "networkerror",
            "timed out",
            "timeout",
            "socket hang up",
        ]) {
            format!(
                "Couldn't reach the configured OpenCode server at {}. Check that the server is running and the URL is correct.",
                config["serverUrl"].as_str().unwrap_or_default()
            )
        } else if detail.is_empty() {
            "Failed to connect to the configured OpenCode server.".to_owned()
        } else {
            detail.to_owned()
        };
        return unusable(config, true, version, &message);
    }
    if has(&["enoent", "notfound"]) {
        return unusable(
            config,
            false,
            version,
            "OpenCode CLI (`opencode`) is not installed or not on PATH.",
        );
    }
    let message = if has(&["quarantine"]) {
        "macOS is blocking the OpenCode binary (quarantine). Run `xattr -d com.apple.quarantine $(which opencode)` to fix this.".to_owned()
    } else if has(&["invalid code signature", "corrupted"]) {
        "macOS killed the OpenCode process due to an invalid code signature. The binary may be corrupted. Try reinstalling OpenCode.".to_owned()
    } else if detail.is_empty() {
        format!("{label}.")
    } else {
        format!("{label}: {detail}")
    };
    unusable(config, true, version, &message)
}

/// `checkOpenCodeProviderStatus` for an enabled instance.
pub async fn probe_opencode(instance_id: &str, instance: &Value, cwd: &Path) -> Value {
    let launch = launch_of(instance, cwd);
    let config = &instance["config"];
    let installed = async {
        if is_local(&launch.server_url) {
            binary_version(&launch).await.ok()
        } else {
            None
        }
    };
    let probe = async {
        let version = if launch.server_url.is_empty() {
            binary_version(&launch).await
        } else {
            opencode1_server::server_version(&launch).await
        };
        let found = version.as_deref().ok();
        let v2 = opencode1_server::record(instance_id, &launch, found);
        match version {
            Ok(version) if v2 => probe_v2(instance_id, instance, &launch, cwd, version).await,
            Ok(version) => {
                let (mut fields, usage) = tokio::join!(
                    probe_v1(instance_id, config, &launch, cwd, version),
                    opencode_usage::of_saved_key(instance, &launch),
                );
                fields["usageLimits"] = usage;
                fields
            }
            Err(detail) => {
                let mut fields = probe_failure(
                    &launch,
                    config,
                    None,
                    "Failed to execute OpenCode CLI health check",
                    &detail,
                );
                fields["usageLimits"] = opencode_usage::workspace_failed();
                fields
            }
        }
    };
    let (installed, mut fields) = tokio::join!(installed, probe);
    if let Some(installed) = installed {
        fields["installedVersion"] = json!(installed);
    }
    fields
}

/// `checkOpenCode2`.
async fn probe_v2(
    instance_id: &str,
    instance: &Value,
    launch: &Launch,
    cwd: &Path,
    version: String,
) -> Value {
    let config = &instance["config"];
    let directory = launch
        .server_url
        .is_empty()
        .then(|| cwd.display().to_string());
    let served = &version;
    let read = opencode_server::with_conn(instance_id, launch, |conn| async move {
        let directory = directory.as_deref();
        let models = load_machine(instance_id, &conn, directory).await;
        let usage =
            opencode_usage::of_server(instance_id, instance, launch, served, &conn, directory)
                .await;
        (models, usage)
    })
    .await;
    let (models, usage) = match read {
        Ok((models, usage)) => (models, usage),
        Err(_) => (None, opencode_usage::workspace_failed()),
    };
    let mut fields = match models {
        Some(models) => {
            let count = models.len();
            json!({
                "installed": true,
                "version": version,
                "status": if count > 0 { "ready" } else { "warning" },
                "auth": {"status": if count > 0 { "authenticated" } else { "unknown" }},
                "models": provider_models(config, &models),
                "slashCommands": compact(),
                "message": if count > 0 {
                    opencode_catalog::ready_message(&version, count)
                } else {
                    "OpenCode 2 is running, but it did not list any models yet.".to_owned()
                },
            })
        }
        None => json!({
            "installed": true,
            "version": version,
            "status": "error",
            "auth": {"status": "unknown"},
            "models": with_custom_models(Vec::new(), config),
            "slashCommands": compact(),
            "message": "OpenCode could not load its model list.",
        }),
    };
    fields["usageLimits"] = usage;
    fields["showInteractionModeToggle"] = json!(true);
    fields["supportedRuntimeModes"] = json!([
        "approval-required",
        "auto-accept-edits",
        "auto",
        "full-access"
    ]);
    fields
}

/// The commands, skills and models OpenCode offers in `cwd` (`snapshotForCwd`).
pub(super) async fn scan(instance_id: &str, instance: &Value, cwd: &Path) -> Option<Found> {
    let launch = launch_of(instance, &super::opencode::host_cwd());
    let config = &instance["config"];
    let folder = cwd.display().to_string();
    if opencode1_server::runs_v2(instance_id, &launch).await.ok()? {
        // A project's opencode.jsonc can define its own providers.
        let models = opencode_server::with_conn(instance_id, &launch, |conn| {
            let folder = &folder;
            async move {
                let settled = read_settled(&conn, Some(folder)).await;
                opencode_catalog::follow_folder(instance_id, &conn, folder, settled.as_deref());
                settled
            }
        });
        let lists = opencode_server::with_conn(instance_id, &launch, |conn| {
            let folder = &folder;
            async move {
                let limit = conn.probe_timeout(SCAN_TIMEOUT / 2) * 2;
                let list = opencode_catalog::list_workspace(instance_id, &conn, folder);
                tokio::time::timeout(limit, list).await.ok()?.ok()
            }
        });
        let (models, lists) = tokio::join!(models, lists);
        let (models, (skills, commands)) = (models.ok().flatten(), lists.ok()??);
        return Some(Found {
            skills: skills_v2(&skills),
            // A finished scan lists at least the built-ins; the provider's health decides for one
            // that timed out.
            pending: entries(&commands).next().map(|_| false),
            slash_commands: Some(commands_v2(&commands)),
            models: models.map_or(Models::Pending, |models| {
                Models::Own(provider_models(config, &models))
            }),
        });
    }
    let wait = probe_limit(&launch.env, "OPENCODE", LIST_TIMEOUT);
    let read =
        opencode1_server::with_client(instance_id, &launch, &folder, |client, _| async move {
            let limit = |path: &'static str| {
                let client = &client;
                async move { tokio::time::timeout(wait, client.get(path)).await }
            };
            tokio::join!(
                client.get("/skill"),
                limit("/command"),
                limit("/provider"),
                limit("/agent")
            )
        });
    let (skills, commands, providers, agents) =
        tokio::time::timeout(wait * 2, read).await.ok()?.ok()?;
    let models = match (providers, agents) {
        (Ok(Ok(providers)), Ok(agents)) => {
            let models = models_v1(&providers, &agents.unwrap_or_default());
            Models::Own(with_custom_models(models, config))
        }
        _ => Models::Pending,
    };
    Some(Found {
        skills: skills_v1(&skills.ok()?),
        pending: match &commands {
            Ok(Ok(_)) => Some(false),
            Ok(Err(_)) => None,
            Err(_) => Some(true),
        },
        slash_commands: Some(list_of(commands_v1(
            &commands.ok().and_then(Result::ok).unwrap_or_default(),
        ))),
        models,
    })
}

fn list_of(value: Value) -> Vec<Value> {
    match value {
        Value::Array(list) => list,
        _ => Vec::new(),
    }
}

/// `openCode2SkillsToServerProviderSkills`.
fn skills_v2(skills: &Value) -> Vec<Value> {
    let mut listed: Vec<Value> = entries(skills)
        .map(|skill| {
            let mut entry = json!({"name": skill["id"], "path": skill["path"], "enabled": true});
            if skill["name"] != skill["id"] {
                entry["displayName"] = skill["name"].clone();
            }
            if let Some(description) = trimmed(&skill["description"]) {
                entry["description"] = json!(description);
                entry["shortDescription"] = json!(description);
            }
            entry
        })
        .collect();
    let name = |skill: &Value| skill["name"].as_str().unwrap_or_default().to_owned();
    listed.sort_by(|a, b| locale_order(&name(a), &name(b)));
    listed
}

/// `openCode2CommandsToServerProviderSlashCommands`.
fn commands_v2(commands: &Value) -> Vec<Value> {
    let mut listed = list_of(compact());
    let mut names = HashSet::from(["compact"]);
    for command in entries(commands) {
        if let Some(name) = trimmed(&command["name"]).filter(|name| names.insert(name)) {
            let mut entry = json!({"name": name});
            if let Some(description) = trimmed(&command["description"]) {
                entry["description"] = json!(description);
            }
            listed.push(entry);
        }
    }
    listed
}

/// 1.x's providers, agents, skills and commands (`OpenCodeInventory`).
struct Inventory {
    providers: Value,
    agents: Value,
    skills: Value,
    commands: Value,
}

/// `loadOpenCodeInventory`: only the provider list has to be read.
async fn inventory(client: Client) -> Result<Inventory, CallError> {
    let (providers, agents, skills, commands) = tokio::join!(
        client.get("/provider"),
        client.get("/agent"),
        client.get("/skill"),
        client.get("/command")
    );
    Ok(Inventory {
        providers: providers?,
        agents: agents.unwrap_or_default(),
        skills: skills.unwrap_or_default(),
        commands: commands.unwrap_or_default(),
    })
}

fn entries(list: &Value) -> impl Iterator<Item = &Value> {
    list.as_array().into_iter().flatten()
}

fn trimmed(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

async fn probe_v1(
    instance_id: &str,
    config: &Value,
    launch: &Launch,
    cwd: &Path,
    probed: String,
) -> Value {
    if let Some(message) = broken_version(&probed) {
        return unusable(config, true, Some(&probed), &message);
    }
    let external = !launch.server_url.is_empty();
    let read = opencode1_server::with_client(
        instance_id,
        launch,
        &cwd.display().to_string(),
        |client, version| async move { (version, inventory(client).await) },
    )
    .await;
    // The server that answered can differ from the CLI the probe ran.
    let (version, read) = match read {
        Ok((version, read)) => (version, read.map_err(|error| error.to_string())),
        Err(error) => (probed.clone(), Err(error)),
    };
    let broken = (version != probed)
        .then(|| broken_version(&version))
        .flatten();
    let mut fields = match (broken, read) {
        (Some(message), _) => unusable(config, true, Some(&version), &message),
        (None, Ok(inventory)) => inventory_fields(config, external, &version, &inventory),
        (None, Err(detail)) => probe_failure(
            launch,
            config,
            Some(&version),
            "Failed to load OpenCode provider inventory",
            &detail,
        ),
    };
    if !external {
        fields["installedVersion"] = json!(probed);
    }
    fields
}

fn inventory_fields(config: &Value, external: bool, version: &str, inventory: &Inventory) -> Value {
    let models = models_v1(&inventory.providers, &inventory.agents);
    let connected = entries(&inventory.providers["connected"]).count();
    let ready = connected > 0 && !models.is_empty();
    let message = if ready {
        format!(
            "{connected} upstream provider{} connected through {}.",
            if connected == 1 { "" } else { "s" },
            if external {
                "the configured OpenCode server"
            } else {
                "OpenCode"
            }
        )
    } else if connected > 0 {
        "OpenCode upstream providers are connected, but it did not list any models yet.".to_owned()
    } else if external {
        "Connected to the configured OpenCode server, but it did not report any connected upstream providers.".to_owned()
    } else {
        "OpenCode is available, but it did not report any connected upstream providers.".to_owned()
    };
    json!({
        "installed": true,
        "version": version,
        "status": if ready { "ready" } else { "warning" },
        "auth": {"status": if ready { "authenticated" } else { "unknown" }, "type": "opencode"},
        "models": with_custom_models(models, config),
        "slashCommands": commands_v1(&inventory.commands),
        "skills": skills_v1(&inventory.skills),
        "message": message,
    })
}

/// `flattenOpenCodeModels`: the connected providers' models.
fn models_v1(providers: &Value, agents: &Value) -> Vec<Value> {
    let agent = agent_descriptor(agents);
    let connected: HashSet<&str> = entries(&providers["connected"])
        .filter_map(Value::as_str)
        .collect();
    let mut catalog = Vec::new();
    let mut models = Vec::new();
    for provider in entries(&providers["all"]) {
        let id = provider["id"].as_str().unwrap_or_default();
        if !connected.contains(id) {
            continue;
        }
        let sub_provider = trimmed(&provider["name"]);
        for model in provider["models"]
            .as_object()
            .into_iter()
            .flat_map(|all| all.values())
        {
            let Some(name) = trimmed(&model["name"]) else {
                continue;
            };
            let entry = CatalogModel {
                provider_id: id.to_owned(),
                id: model["id"].as_str().unwrap_or_default().to_owned(),
                name: name.to_owned(),
                provider_name: None,
                variants: model["variants"]
                    .as_object()
                    .map(|variants| variants.keys().cloned().collect())
                    .unwrap_or_default(),
                family: model["family"].as_str().map(str::to_owned),
                released: release_date(&model["release_date"]),
                deprecated: model["status"] == "deprecated",
                price: model["cost"].is_object().then(|| price(&model["cost"])),
                window: None,
            };
            let mut value = json!({"slug": format!("{id}/{}", entry.id), "name": name});
            if let Some(label) = sub_provider {
                value["subProvider"] = json!(label);
            }
            value["isCustom"] = json!(false);
            let mut descriptors = variant_descriptors(id, &entry.variants);
            descriptors.extend(agent.clone());
            value["capabilities"] = json!({"optionDescriptors": descriptors});
            models.push(value);
            catalog.push(entry);
        }
    }
    for (model, legacy) in models.iter_mut().zip(legacy(&catalog)) {
        if legacy {
            model["isLegacy"] = json!(true);
        }
    }
    models.sort_by(|a, b| {
        locale_order(
            a["name"].as_str().unwrap_or_default(),
            b["name"].as_str().unwrap_or_default(),
        )
    });
    models
}

/// `Date.parse` of a `YYYY`, `YYYY-MM` or `YYYY-MM-DD` date.
fn release_date(value: &Value) -> Option<f64> {
    let date = value.as_str()?;
    let day = match date.len() {
        4 => format!("{date}-01-01"),
        7 => format!("{date}-01"),
        _ => date.to_owned(),
    };
    crate::time::parse_iso(&format!("{day}T00:00:00.000Z")).map(|ms| ms as f64)
}

/// The primary agents a turn can pick from.
fn agent_descriptor(agents: &Value) -> Option<Value> {
    let names: Vec<&str> = entries(agents)
        .filter(|agent| agent["hidden"] != true)
        .filter(|agent| agent["mode"] == "primary" || agent["mode"] == "all")
        .filter_map(|agent| agent["name"].as_str())
        .collect();
    let default = names
        .iter()
        .find(|name| **name == "build")
        .or(names.first())?;
    let options: Vec<Value> = names
        .iter()
        .map(|name| {
            let mut option = json!({"id": name, "label": title_case(name)});
            if name == default {
                option["isDefault"] = json!(true);
            }
            option
        })
        .collect();
    Some(
        json!({"id": "agent", "label": "Agent", "type": "select", "options": options,
        "currentValue": default}),
    )
}

/// `openCodeSkillsToServerProviderSkills`.
fn skills_v1(skills: &Value) -> Vec<Value> {
    let mut listed: Vec<Value> = entries(skills)
        .filter_map(|skill| {
            let mut entry = json!({"name": trimmed(&skill["name"])?,
                "path": trimmed(&skill["location"])?, "enabled": true});
            if let Some(description) = trimmed(&skill["description"]) {
                entry["description"] = json!(description);
                entry["shortDescription"] = json!(description);
            }
            Some(entry)
        })
        .collect();
    listed.sort_by(|a, b| {
        locale_order(
            a["name"].as_str().unwrap_or_default(),
            b["name"].as_str().unwrap_or_default(),
        )
    });
    listed
}

/// `openCodeCommandsToServerProviderSlashCommands`.
fn commands_v1(commands: &Value) -> Value {
    let mut listed = compact();
    let mut names = HashSet::from(["compact"]);
    for command in entries(commands) {
        let Some(name) = trimmed(&command["name"]) else {
            continue;
        };
        if command["source"] == "skill" || !names.insert(name) {
            continue;
        }
        let mut entry = json!({"name": name});
        if let Some(description) = trimmed(&command["description"]) {
            entry["description"] = json!(description);
        }
        let hints: Vec<&str> = entries(&command["hints"])
            .filter_map(Value::as_str)
            .collect();
        let hint = hints.join(" ");
        if !hint.trim().is_empty() {
            entry["input"] = json!({"hint": hint.trim()});
        }
        if let Some(listed) = listed.as_array_mut() {
            listed.push(entry);
        }
    }
    listed
}
