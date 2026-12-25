//! The status probe of an ACP agent (`checkAcpRegistryProviderStatus`,
//! `probeAcpRegistryConfiguration`): whether it can start here, then a test session in the server's
//! folder for the models, options, commands and sign-in it reports. Agents report the options of a
//! model only while the session runs it, so the probe opens each model once and keeps what it read.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

use super::acp::{AcpClient, AcpError, Inbound, Spawn};
use super::acp_flavor::{self, ConfigState, choice_id};
use super::acp_registry_install as registry;
use super::acp_sign_in::Confirmed;
use crate::agent_scope::Agent;
use crate::config::ServerConfig;
use crate::orchestration::str_field;

const SETUP_TIMEOUT_MS: u64 = 60_000;
/// Agents that fetch their models or load skills after the session opened report them this late.
const ADVERTISEMENT_GRACE: Duration = Duration::from_secs(5);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
const DISCOVERY_BATCH: usize = 24;
const DISCOVERY_BATCH_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ID: usize = 128;
const MAX_NAME: usize = 160;
const MAX_DESCRIPTION: usize = 1_024;
const NO_SESSION: &str = "The ACP agent could not create a test session.";

fn bounded(value: &Value, max: usize) -> String {
    let text = value.as_str().unwrap_or_default().trim();
    text.chars().take(max).collect()
}

/// `boundedOpaqueValue`: ids are taken as they are or not at all.
fn opaque(value: &Value, max: usize) -> Option<&str> {
    let text = value.as_str()?;
    (!text.is_empty() && text == text.trim() && text.encode_utf16().count() <= max).then_some(text)
}

fn or_text(text: String, fallback: &str) -> String {
    if text.is_empty() {
        fallback.to_owned()
    } else {
        text
    }
}

/// `flattenSelectChoices`.
fn flat_choices(option: &Value) -> impl Iterator<Item = &Value> {
    option["options"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|entry| match entry["options"].as_array() {
            Some(group) if entry.get("value").is_none() => group.iter().collect(),
            _ => vec![entry],
        })
}

/// `isAcpThoughtLevelOption`.
fn is_thought_level(option: &Value) -> bool {
    option["category"] == "thought_level"
        || (option["category"] == "thinking" && option["type"] == "select")
}

fn select_choices<'a>(
    candidates: impl Iterator<Item = (&'a Value, &'a Value, &'a Value)>,
) -> Vec<Value> {
    let mut choices: Vec<Value> = Vec::new();
    for (value, name, description) in candidates {
        let value = value.as_str().unwrap_or_default();
        let Some(id) = choice_id(value) else { continue };
        if choices.iter().any(|choice| choice["id"] == id.as_str()) {
            continue;
        }
        let label = or_text(bounded(name, 256), or_text(value.to_owned(), &id).as_str());
        let mut choice = json!({"id": id, "label": label});
        let description = bounded(description, MAX_DESCRIPTION);
        if !description.is_empty() {
            choice["description"] = json!(description);
        }
        choices.push(choice);
        if choices.len() == 64 {
            break;
        }
    }
    choices
}

fn select_descriptor(
    mut descriptor: Value,
    choices: Vec<Value>,
    current: &Value,
    role: Option<&str>,
) -> Value {
    let current = current
        .as_str()
        .and_then(choice_id)
        .filter(|id| choices.iter().any(|choice| choice["id"] == id.as_str()));
    descriptor["type"] = json!("select");
    descriptor["options"] = Value::Array(choices);
    if let Some(current) = current {
        descriptor["currentValue"] = json!(current);
    }
    if let Some(role) = role {
        descriptor["role"] = json!(role);
    }
    descriptor
}

/// `acpProviderOptionDescriptors`: a session's options and modes as T3's model options.
pub(super) fn option_descriptors(options: &[Value], modes: Option<&Value>) -> Vec<Value> {
    const MAX_DESCRIPTORS: usize = 16;
    let mut descriptors: Vec<Value> = Vec::new();
    let mut thought_choices: Vec<Vec<Value>> = Vec::new();
    let mut has_mode = false;
    let ids = |choices: &[Value]| -> HashSet<String> {
        choices
            .iter()
            .filter_map(|choice| choice["id"].as_str().map(str::to_owned))
            .collect()
    };
    for option in options {
        let category = option["category"].as_str();
        if matches!(category, Some("model" | "collaboration_mode")) {
            continue;
        }
        let Some(id) = opaque(&option["id"], 256) else {
            continue;
        };
        if descriptors.iter().any(|known| known["id"] == id) {
            continue;
        }
        let mut base = json!({"id": id, "label": or_text(bounded(&option["name"], 256), id)});
        let description = bounded(&option["description"], MAX_DESCRIPTION);
        if !description.is_empty() {
            base["description"] = json!(description);
        }
        let is_mode = category == Some("mode");
        if option["type"] == "boolean" {
            base["type"] = json!("boolean");
            base["currentValue"] = option["currentValue"].clone();
            if is_mode {
                base["role"] = json!("mode");
            }
            descriptors.push(base);
        } else {
            let choices = select_choices(
                flat_choices(option)
                    .map(|choice| (&choice["value"], &choice["name"], &choice["description"])),
            );
            if choices.is_empty() {
                continue;
            }
            let role = if is_thought_level(option) {
                thought_choices.push(choices.clone());
                Some("reasoning")
            } else {
                is_mode.then_some("mode")
            };
            descriptors.push(select_descriptor(
                base,
                choices,
                &option["currentValue"],
                role,
            ));
        }
        has_mode |= is_mode;
        if descriptors.len() == MAX_DESCRIPTORS {
            return descriptors;
        }
    }
    let named = |mode: &&Value| {
        ["id", "name"]
            .iter()
            .all(|key| !mode[*key].as_str().unwrap_or_default().trim().is_empty())
    };
    if let Some(modes) = modes.filter(|modes| !has_mode && modes["currentModeId"].is_string()) {
        let choices = select_choices(
            modes["availableModes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(named)
                .map(|mode| (&mode["id"], &mode["name"], &mode["description"])),
        );
        // Some agents list their modes again as an option.
        let mirrored = thought_choices
            .iter()
            .any(|known| ids(known) == ids(&choices));
        let id = acp_flavor::SESSION_MODE_OPTION;
        if choices.len() > 1 && !mirrored && descriptors.iter().all(|known| known["id"] != id) {
            let base = json!({"id": id, "label": "Mode",
                "description": "Session mode advertised by the ACP agent."});
            descriptors.push(select_descriptor(
                base,
                choices,
                &modes["currentModeId"],
                Some("mode"),
            ));
        }
    }
    descriptors
}

/// `advertisedReasoningEffort`: the reasoning levels a model names in its `_meta`. The inner `None`
/// is a model without any.
fn advertised_effort(option: Option<&Value>, meta: &Value) -> Option<Option<Value>> {
    let option = option.filter(|option| option["type"] == "select")?;
    if meta["supportsReasoningEffort"] == false {
        return Some(None);
    }
    let levels: Vec<Value> = meta["reasoningEfforts"]
        .as_array()?
        .iter()
        .filter(|level| level["value"].is_string())
        .map(|level| {
            let label = Some(&level["label"]).filter(|label| label.is_string());
            json!({"value": level["value"], "name": label.unwrap_or(&level["value"])})
        })
        .collect();
    let mut option = option.clone();
    option["options"] = Value::Array(levels);
    option["currentValue"] = json!(meta["reasoningEffort"].as_str().unwrap_or_default());
    Some(option_descriptors(&[option], None).into_iter().next())
}

#[derive(Clone)]
struct Model {
    id: String,
    name: String,
    effort: Option<Option<Value>>,
}

/// What a session reports about its models and options (`AcpRegistryLiveConfiguration`).
#[derive(Default)]
struct Configuration {
    models: Vec<Model>,
    current: Option<String>,
    descriptors: Vec<Value>,
    /// The descriptors that describe the current model only.
    model_option_ids: Vec<String>,
    /// The agent listed its models in a model option of its own.
    from_select: bool,
}

impl Configuration {
    fn of(state: &ConfigState) -> Self {
        const MAX_MODELS: usize = 256;
        let option = state.model_option();
        let listed = state
            .models
            .as_ref()
            .map_or(&Value::Null, |models| &models["availableModels"]);
        let current = match (option, &state.models) {
            (Some(option), _) => &option["currentValue"],
            (None, Some(models)) => &models["currentModelId"],
            (None, None) => &Value::Null,
        };
        let candidates: Vec<(&Value, &Value)> = match option {
            Some(option) => flat_choices(option)
                .map(|choice| (&choice["value"], &choice["name"]))
                .collect(),
            None => listed
                .as_array()
                .into_iter()
                .flatten()
                .map(|model| (&model["modelId"], &model["name"]))
                .collect(),
        };
        let effort_option = state
            .config_options
            .iter()
            .find(|option| option["category"] == "thought_level")
            .or_else(|| state.config_options.iter().find(|o| is_thought_level(o)));
        let model = |id: &str, name: &Value| Model {
            id: id.to_owned(),
            name: or_text(bounded(name, MAX_NAME), id),
            effort: listed
                .as_array()
                .into_iter()
                .flatten()
                .find(|model| model["modelId"] == id)
                .and_then(|model| advertised_effort(effort_option, &model["_meta"])),
        };
        let current = opaque(current, MAX_ID);
        let mut seen = HashSet::new();
        let mut models: Vec<Model> = candidates
            .iter()
            .filter_map(|(id, name)| Some((opaque(id, MAX_ID)?, *name)))
            .filter(|(id, _)| seen.insert(*id))
            .take(MAX_MODELS)
            .map(|(id, name)| model(id, name))
            .collect();
        // The running model stays visible even when it is listed behind the cap.
        if let Some(id) = current
            && models.len() == MAX_MODELS
            && models.iter().all(|model| model.id != id)
            && let Some((_, name)) = candidates.iter().find(|(known, _)| **known == id)
        {
            models[MAX_MODELS - 1] = model(id, name);
        }
        let descriptors = option_descriptors(&state.config_options, state.modes.as_ref());
        Self {
            from_select: option.is_some(),
            current: current
                .filter(|id| models.iter().any(|model| model.id == *id))
                .map(str::to_owned),
            models,
            model_option_ids: state
                .config_options
                .iter()
                .filter(|option| is_thought_level(option) || option["category"] == "model_config")
                .filter_map(|option| option["id"].as_str().map(str::to_owned))
                .collect(),
            descriptors,
        }
    }

    fn is_model_option(&self, descriptor: &Value) -> bool {
        self.model_option_ids
            .iter()
            .any(|id| descriptor["id"] == id.as_str())
    }

    /// `modelsFromDiscovery` with the options learned for the other models.
    fn provider_models(&self, config: &Value, learned: &Learned, previous: &[Value]) -> Vec<Value> {
        let own = json!({"optionDescriptors": self.descriptors});
        let mut models: Vec<Value> = self
            .models
            .iter()
            .map(|model| {
                let mut entry = json!({"slug": model.id, "name": model.name, "isCustom": false});
                if self.current.as_ref() == Some(&model.id) {
                    entry["isDefault"] = json!(true);
                    entry["capabilities"] = own.clone();
                    return entry;
                }
                let mut options: Vec<Value> = self
                    .descriptors
                    .iter()
                    .filter(|descriptor| !self.is_model_option(descriptor))
                    .cloned()
                    .collect();
                // What the model was known to offer stays, but for levels it now names itself.
                let known = previous
                    .iter()
                    .find(|known| known["slug"] == model.id.as_str());
                let known =
                    known.and_then(|known| known["capabilities"]["optionDescriptors"].as_array());
                let kept: Vec<Value> = known
                    .into_iter()
                    .flatten()
                    .filter(|option| options.iter().all(|shared| shared["id"] != option["id"]))
                    .filter(|option| {
                        model.effort.is_none()
                            || option["type"] != "select"
                            || option["role"] != "reasoning"
                    })
                    .cloned()
                    .collect();
                options.extend(kept);
                options.extend(model.effort.clone().flatten());
                for option in learned.models.get(&model.id).into_iter().flatten() {
                    if options.iter().all(|known| known["id"] != option["id"]) {
                        options.push(option.clone());
                    }
                }
                entry["capabilities"] = json!({"optionDescriptors": options});
                entry
            })
            .collect();
        if models.is_empty() {
            models.push(
                json!({"slug": "default", "name": "Default", "isCustom": false,
                "isDefault": true, "capabilities": own}),
            );
        }
        super::status_cursor::models_with_custom(models, config, &own)
    }
}

/// The options each model of an agent reported, kept for the agent version they were read from
/// (`makeAcpRegistryLearnedModelOptionsStore`).
struct Learned {
    path: PathBuf,
    binding: String,
    version: Value,
    models: BTreeMap<String, Vec<Value>>,
    changed: bool,
}

impl Learned {
    fn path(caches: &Path, instance_id: &str) -> PathBuf {
        let instance = sha256_hex(&json!(instance_id).to_string());
        caches.join(format!("acp-model-options-{instance}.json"))
    }

    fn load(caches: &Path, instance_id: &str, config: &Value, version: &Value) -> Self {
        let hash = |value: Value| sha256_hex(&value.to_string());
        let path = Self::path(caches, instance_id);
        let or = |key: &str, default: Value| match &config[key] {
            Value::Null => default,
            value => value.clone(),
        };
        let binding = hash(json!({
            "source": or("source", json!("registry")),
            "agentId": or("agentId", json!("")),
            "commandPath": or("commandPath", json!("")),
            "commandArgs": or("commandArgs", json!([])),
            "distribution": or("distribution", json!("auto")),
        }));
        let saved: Value = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or(Value::Null);
        let same = saved["binding"] == binding.as_str() && saved["version"] == *version;
        let models = serde_json::from_value(saved["models"].clone()).ok();
        Self {
            path,
            binding,
            version: version.clone(),
            models: models.filter(|_| same).unwrap_or_default(),
            changed: false,
        }
    }

    fn learn(&mut self, configuration: &Configuration) {
        let Some(model) = &configuration.current else {
            return;
        };
        let options: Vec<Value> = configuration
            .descriptors
            .iter()
            .filter(|descriptor| configuration.is_model_option(descriptor))
            .cloned()
            .collect();
        self.changed |= self.models.insert(model.clone(), options.clone()) != Some(options);
    }

    fn save(&self) {
        if !self.changed {
            return;
        }
        let saved =
            json!({"binding": self.binding, "version": self.version, "models": self.models});
        if let Err(error) =
            crate::ownership::write_atomically(&self.path, saved.to_string().as_bytes())
        {
            eprintln!("acp: could not save model options: {error}");
        }
    }

    /// `acpRegistryModelsToDiscover`: the visible models nothing is known about, favourites first.
    fn missing(&self, instance_id: &str, settings: &Value, models: &[Value]) -> Vec<String> {
        let preferences = &settings["providerModelPreferences"][instance_id];
        let position = |list: &Value, slug: &str| {
            let found = list
                .as_array()
                .and_then(|list| list.iter().position(|known| known == slug));
            found.unwrap_or(usize::MAX)
        };
        let favorites: Value = settings["favorites"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|favorite| favorite["provider"] == instance_id)
            .map(|favorite| favorite["model"].clone())
            .collect();
        let has_levels = |model: &Value| {
            model["capabilities"]["optionDescriptors"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|option| option["type"] == "select" && option["role"] == "reasoning")
        };
        let mut missing: Vec<String> = models
            .iter()
            .filter(|model| {
                model["isCustom"] != true && model["isDefault"] != true && !has_levels(model)
            })
            .filter_map(|model| model["slug"].as_str())
            .filter(|slug| {
                position(&preferences["hiddenModels"], slug) == usize::MAX
                    && !self.models.contains_key(*slug)
            })
            .map(str::to_owned)
            .collect();
        missing.sort_by_key(|slug| {
            (
                position(&favorites, slug),
                position(&preferences["modelOrder"], slug),
            )
        });
        missing
    }
}

/// `normalizeAcpRegistryCommands`: an agent's slash commands, with its skills apart.
fn commands(update: &Value) -> (Vec<Value>, Vec<Value>) {
    let mut seen = HashSet::new();
    let (mut slash, mut skills) = (Vec::new(), Vec::new());
    for command in update["availableCommands"].as_array().into_iter().flatten() {
        let Some(name) = opaque(&command["name"], MAX_ID) else {
            continue;
        };
        if !seen.insert(name.to_lowercase()) {
            continue;
        }
        let mut entry = json!({"name": name});
        let description = bounded(&command["description"], MAX_DESCRIPTION);
        if !description.is_empty() {
            entry["description"] = json!(description);
        }
        let dollar = name.strip_prefix('$');
        if dollar.is_none() && command["_meta"]["cognition.ai/category"] != "Skills" {
            let hint = bounded(&command["input"]["hint"], MAX_DESCRIPTION);
            if !hint.is_empty() {
                entry["input"] = json!({"hint": hint});
            }
            slash.push(entry);
            continue;
        }
        let skill = dollar.unwrap_or(name);
        if skill.is_empty() || skill != skill.trim() {
            continue;
        }
        entry["name"] = json!(skill);
        entry["path"] = json!(format!(
            "acp://skill/{}",
            crate::auth::encode_uri_component(skill)
        ));
        entry["scope"] = json!("agent");
        entry["enabled"] = json!(true);
        skills.push(entry);
    }
    (slash, skills)
}

/// `applyAcpRegistryAvailableCommands`: a live session lists its commands anew.
pub(super) fn apply_commands(snapshot: &mut Value, update: &Value) {
    let (slash, skills) = commands(update);
    snapshot["slashCommands"] = json!(slash);
    snapshot["skills"] = json!(skills);
}

/// `applyAcpRegistryLiveConfiguration`: what a live session offers now, over what the probe found.
pub(super) fn apply_configuration(
    snapshot: &mut Value,
    instance_id: &str,
    config: &Value,
    state: &ConfigState,
    caches: &Path,
) {
    let mut live = Configuration::of(state);
    let mut learned = Learned::load(caches, instance_id, config, &snapshot["version"]);
    learned.learn(&live);
    learned.save();
    if snapshot["enabled"] == true {
        snapshot["status"] = json!("ready");
    }
    if let Value::Object(fields) = snapshot {
        fields.shift_remove("message");
    }
    let probed: Vec<&Value> = snapshot["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|model| model["isCustom"] != true)
        .collect();
    // A session that lists one model may not have read its catalogue yet.
    let provisional = live.models.len() == 1 && !live.from_select && probed.len() > 1;
    // A model picked outside an unchanged list leaves the list's default as it was.
    let is_same = live.models.len() == probed.len()
        && live
            .models
            .iter()
            .zip(&probed)
            .all(|(live, known)| known["slug"] == *live.id && known["name"] == *live.name);
    if live.models.is_empty() || provisional || is_same {
        let slug = |model: &&Value| model["slug"].as_str().map(str::to_owned);
        let current = live
            .current
            .take()
            .filter(|id| probed.iter().any(|model| model["slug"] == id.as_str()))
            .or_else(|| {
                probed
                    .iter()
                    .find(|m| m["isDefault"] == true)
                    .and_then(slug)
            });
        live.models = probed
            .iter()
            .filter_map(|model| {
                Some(Model {
                    id: slug(model)?,
                    name: model["name"].as_str().unwrap_or_default().to_owned(),
                    effort: None,
                })
            })
            .collect();
        live.current = current;
        if live.descriptors.is_empty() {
            let Some(current) = &live.current else {
                return;
            };
            for model in snapshot["models"].as_array_mut().into_iter().flatten() {
                let Value::Object(model) = model else {
                    continue;
                };
                if model["isCustom"] == true {
                    continue;
                }
                model.shift_remove("isDefault");
                if model["slug"] == current.as_str() {
                    model.insert("isDefault".into(), json!(true));
                }
            }
            return;
        }
    }
    let previous = snapshot["models"].as_array().cloned().unwrap_or_default();
    snapshot["models"] = json!(live.provider_models(config, &learned, &previous));
}

/// `normalizeAcpRegistryAuthMethods`, with the command a terminal sign-in runs.
fn auth_methods(initialize: &Value) -> Vec<Value> {
    // ACP 1 knows no sign-in by variables.
    let names_variables = initialize["protocolVersion"] == 2;
    initialize["authMethods"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|method| {
            let id = opaque(&method["id"], MAX_ID)?;
            let variables: Vec<&str> = method["vars"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|variable| opaque(&variable["name"], MAX_ID))
                .take(16)
                .collect();
            let kind = method["type"].as_str();
            let kind = kind.filter(|kind| *kind != "env_var" || names_variables);
            Some(
                json!({"id": id, "name": or_text(bounded(&method["name"], MAX_NAME), id),
                "type": kind.unwrap_or("agent"), "variables": variables}),
            )
        })
        .take(32)
        .collect()
}

pub(super) fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;
    Sha256::digest(text)
        .iter()
        .fold(String::new(), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// Why the test session failed, as the provider shows it (`acpRegistryProbeFailure`).
struct Failure {
    message: String,
    unauthenticated: bool,
    methods: Vec<Value>,
}

impl Failure {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            unauthenticated: false,
            methods: Vec::new(),
        }
    }

    fn of(error: &AcpError, methods: Vec<Value>) -> Self {
        let text = match error {
            AcpError::Rpc { message, .. } => message.to_lowercase(),
            _ => String::new(),
        };
        let mut words = text.split(|c: char| !c.is_alphanumeric()).peekable();
        let mut about_sign_in = false;
        while let Some(word) = words.next() {
            about_sign_in |= matches!(
                word,
                "authenticate"
                    | "authenticated"
                    | "authenticates"
                    | "authenticating"
                    | "authentication"
                    | "credential"
                    | "credentials"
                    | "login"
            ) || (word == "log" && words.peek() == Some(&"in"));
        }
        let unauthenticated = about_sign_in || matches!(error, AcpError::Rpc { code: -32000, .. });
        Self {
            message: if unauthenticated {
                "The ACP agent could not complete authentication.".into()
            } else {
                NO_SESSION.into()
            },
            unauthenticated,
            methods,
        }
    }

    fn fields(self, config: &Value) -> Value {
        let picked = self.unauthenticated.then(|| {
            let configured = self
                .methods
                .iter()
                .find(|method| method["id"] == config["authMethodId"]);
            configured.or(self.methods.first())
        });
        let mut auth = json!({"status": "unknown", "canLogout": false});
        let mut message = self.message;
        if self.unauthenticated {
            auth["status"] = json!("unauthenticated");
        }
        if let Some(method) = picked.flatten() {
            let name = method["name"].as_str().unwrap_or_default();
            let variables: Vec<&str> = method["variables"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            message = match method["type"].as_str() {
                Some("terminal") => format!(
                    "Sign in in provider settings using \"{name}\". The login terminal runs on this environment."
                ),
                Some("env_var") if !variables.is_empty() => format!(
                    "Set {} under this instance's environment variables in provider settings. T3 Code will detect it on the next provider refresh.",
                    variables.join(", ")
                ),
                _ => format!("Sign in in provider settings using \"{name}\"."),
            };
            auth["type"] = method["type"].clone();
            auth["label"] = method["name"].clone();
        }
        let can_authenticate = config["source"] != "local" || !self.methods.is_empty();
        json!({"installed": true, "version": null, "status": "warning", "auth": auth,
            "setup": {"canInstall": false, "canAuthenticate": can_authenticate},
            "models": Configuration::default().provider_models(config, &Learned::none(), &[]),
            "slashCommands": [], "skills": [], "message": message})
    }
}

impl Learned {
    fn none() -> Self {
        Self {
            path: PathBuf::new(),
            binding: String::new(),
            version: Value::Null,
            models: BTreeMap::new(),
            changed: false,
        }
    }
}

/// What the agent told on its own while the test session was open.
#[derive(Default)]
struct Advertised {
    commands: Option<(Vec<Value>, Vec<Value>)>,
}

/// Reads the agent's own messages until it exits; a probe takes no requests from it.
async fn listen(
    client: &AcpClient,
    mut inbound: mpsc::UnboundedReceiver<Inbound>,
    advertised: &watch::Sender<Advertised>,
) {
    while let Some(message) = inbound.recv().await {
        match message {
            Inbound::Notification { params, .. } => {
                let update = &params["update"];
                advertised.send_modify(|seen| {
                    if update["sessionUpdate"] == "available_commands_update" {
                        seen.commands = Some(commands(update));
                    }
                });
            }
            Inbound::Request { id, method, .. } => {
                let answered = if method == "elicitation/create" {
                    client.respond(id, json!({"action": "decline"})).await
                } else {
                    client.respond_error(id, -32601, "Method not found").await
                };
                if answered.is_err() {
                    return;
                }
            }
            _ => {}
        }
    }
}

struct Opened {
    initialize: Value,
    session_id: String,
}

async fn open(
    client: &AcpClient,
    cwd: &Path,
    advertised: &mut watch::Receiver<Advertised>,
) -> Result<Opened, Failure> {
    let params = acp_flavor::initialize_params(
        json!({
            "fs": {"readTextFile": false, "writeTextFile": false},
            "terminal": false,
            "session": {"notices": {}, "compaction": {}},
            "auth": {"terminal": true},
            "elicitation": {"url": {}},
        }),
        json!({"name": "t3-code-provider-test", "version": "0.0.0"}),
    );
    let initialize = client
        .request("initialize", params)
        .await
        .map_err(|error| Failure::of(&error, Vec::new()))?;
    let setup = client
        .request("session/new", json!({"cwd": cwd, "mcpServers": []}))
        .await
        .map_err(|error| Failure::of(&error, auth_methods(&initialize)))?;
    let lists_models = |state: &ConfigState| {
        let offered = state
            .model_option()
            .is_some_and(|option| flat_choices(option).count() > 1);
        let listed = state.models.as_ref().is_some_and(|models| {
            let models = models["availableModels"].as_array();
            models.is_some_and(|models| models.len() > 1)
        });
        offered || listed
    };
    let settled = advertised
        .wait_for(|seen| seen.commands.is_some() && lists_models(&super::lock(&client.config)));
    let _ = timeout(ADVERTISEMENT_GRACE, settled).await;
    Ok(Opened {
        session_id: str_field(&setup, "sessionId").unwrap_or_default().into(),
        initialize,
    })
}

/// `discoverAcpRegistryModelOptions`: runs each model nothing is known about once.
async fn discover(
    client: &AcpClient,
    session_id: &str,
    configuration: &Configuration,
    learned: &mut Learned,
    missing: Vec<String>,
) {
    let state = super::lock(&client.config).clone();
    let (Some(option), Some(original)) = (state.model_option(), &configuration.current) else {
        return;
    };
    let select = |model: &str| {
        let params = json!({"sessionId": session_id, "configId": option["id"], "value": model});
        client.request("session/set_config_option", params)
    };
    let missing: Vec<&String> = missing.iter().filter(|model| *model != original).collect();
    for batch in missing.chunks(DISCOVERY_BATCH) {
        let opened = timeout(DISCOVERY_BATCH_TIMEOUT, async {
            for model in batch {
                // A model the agent refuses keeps no options; the rest still count.
                if select(model).await.is_err() {
                    continue;
                }
                let reported = Configuration::of(&super::lock(&client.config).clone());
                if reported.current.as_ref() == Some(*model) {
                    learned.learn(&reported);
                }
            }
        });
        // An agent too slow for one batch is left for a later probe.
        if opened.await.is_err() {
            break;
        }
    }
    // Some agents save the selected model as the user's default.
    if !missing.is_empty() {
        let _ = timeout(CLEANUP_TIMEOUT, select(original)).await;
    }
}

/// DeepSeek Harness saves a session as soon as it is opened and cannot delete one, so a test
/// session's history goes to a folder that is removed with it (`isolateDeepSeekProbeHistory`).
fn isolate_history(command: &str, args: &mut Vec<String>) -> std::io::Result<Option<TempDir>> {
    let executable = command.rsplit(['/', '\\']).next().unwrap_or_default();
    let executable = executable.to_lowercase();
    if !matches!(executable.as_str(), "dsh" | "dsh.cmd" | "dsh.exe") {
        return Ok(None);
    }
    let end = args
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(args.len());
    let own = &args[..end];
    let is_acp = own.first().is_some_and(|arg| arg == "acp")
        || own.iter().any(|arg| arg == "--profile=acp")
        || own.windows(2).any(|pair| pair == ["--profile", "acp"]);
    if !is_acp {
        return Ok(None);
    }
    let folder = tempfile::Builder::new()
        .prefix("t3-dsh-acp-probe-")
        .tempdir()?;
    let patch = folder.path().join("probe.json");
    let changes = json!([
        {"id": "session-persistence-jsonl", "config": {"root": folder.path().join("sessions")}},
        {"id": "session-projection-cache", "disabled": true},
    ]);
    std::fs::write(&patch, changes.to_string())?;
    let patch = patch.to_string_lossy().into_owned();
    args.splice(end..end, ["--patch".to_owned(), patch]);
    Ok(Some(folder))
}

/// A test session of an ACP agent in the server's folder. `own` is the instance's configuration as
/// saved, `instance` with the command its agent is started by.
async fn test_session(
    instance_id: &str,
    own: &Value,
    instance: &Value,
    version: &Value,
    server: &ServerConfig,
) -> Result<Value, Failure> {
    let config = &instance["config"];
    let mut env = acp_flavor::instance_env(instance);
    let probe_env = super::status::PROBE_ENV;
    env.push((probe_env.0.to_owned(), probe_env.1.to_owned()));
    let limit = env
        .iter()
        .rfind(|(name, _)| name == "T3CODE_ACP_REGISTRY_PROBE_TIMEOUT_MS")
        .map(|(_, value)| value.clone())
        .or_else(|| std::env::var("T3CODE_ACP_REGISTRY_PROBE_TIMEOUT_MS").ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|limit| *limit > SETUP_TIMEOUT_MS && *limit <= 2_147_483_647)
        .unwrap_or(SETUP_TIMEOUT_MS);
    let mut args: Vec<String> = config["commandArgs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|arg| arg.as_str().map(str::to_owned))
        .collect();
    let command = str_field(config, "commandPath").unwrap_or_default();
    let configured = str_field(&own["config"], "commandPath").filter(|path| !path.is_empty());
    let _history = isolate_history(configured.unwrap_or(command), &mut args).map_err(|_| {
        Failure::new(
            "Could not prepare temporary history for the DeepSeek Harness probe.".to_owned(),
        )
    })?;
    let (client, inbound) = AcpClient::spawn_with(&Spawn {
        command,
        args: &args,
        cwd: &server.cwd,
        env,
        env_remove: Vec::new(),
        clean_env: false,
        watch: None,
        jsonrpc_member: true,
        log_label: "acp agent",
        agent: Some(Agent::named("acp")),
    })
    .await
    .map_err(|error| Failure::of(&error, Vec::new()))?;
    // A newer check can end this one at any point.
    let mut unfinished = super::KillOnDrop(Some(client.clone()));
    let (advertise, mut advertised) = watch::channel(Advertised::default());
    let probe = async {
        let setup = open(&client, &server.cwd, &mut advertised);
        let opened = timeout(Duration::from_millis(limit), setup)
            .await
            .map_err(|_| {
                Failure::new(format!(
                    "The ACP agent did not create a test session within {} seconds. Agent startup may be slow; this check retries on the next provider refresh.",
                    limit as f64 / 1_000.0
                ))
            })??;
        let configuration = Configuration::of(&super::lock(&client.config).clone());
        let agent = &opened.initialize["agentCapabilities"];
        let sessions = &agent["sessionCapabilities"];
        let version = if config["source"] == "local" {
            let reported = bounded(&opened.initialize["agentInfo"]["version"], MAX_ID);
            if reported.is_empty() {
                Value::Null
            } else {
                json!(reported)
            }
        } else {
            version.clone()
        };
        let mut learned = Learned::load(&server.caches_dir(), instance_id, own, &version);
        let settings = Value::Object(crate::server_config::read_settings(&server.settings_path()));
        let models = configuration.provider_models(config, &learned, &[]);
        let missing = learned.missing(instance_id, &settings, &models);
        discover(
            &client,
            &opened.session_id,
            &configuration,
            &mut learned,
            missing,
        )
        .await;
        learned.save();
        if !sessions["delete"].is_null() {
            let request = client.request("session/delete", json!({"sessionId": opened.session_id}));
            let _ = timeout(CLEANUP_TIMEOUT, request).await;
        }
        let (slash, skills) = advertised.borrow().commands.clone().unwrap_or_default();
        let methods = auth_methods(&opened.initialize);
        Ok(json!({
            "installed": true,
            "version": version,
            "status": "ready",
            "auth": {"status": "unknown", "canLogout": !agent["auth"]["logout"].is_null()},
            "setup": {"canInstall": false, "canAuthenticate": !methods.is_empty()},
            "models": configuration.provider_models(config, &learned, &[]),
            "nativeSessions": {
                "canList": !sessions["list"].is_null(),
                "canLoad": agent["loadSession"] == true,
                "canResume": !sessions["resume"].is_null(),
                "canDelete": !sessions["delete"].is_null(),
            },
            "configurableProviders": !agent["providers"].is_null(),
            "slashCommands": slash,
            "skills": skills,
        }))
    };
    let result = tokio::select! {
        result = probe => result,
        () = async {
            listen(&client, inbound, &advertise).await;
            std::future::pending::<()>().await;
        } => Err(Failure::new(NO_SESSION)),
    };
    client.kill().await;
    unfinished.0 = None;
    result
}

/// `resolveOfficialAcpRegistryIconUrl`: a listed icon counts only from the registry's own host.
fn listed_icon(icon: &str) -> Option<String> {
    let url = url::Url::parse(icon).ok()?;
    (url.scheme() == "https"
        && url.host_str() == Some("cdn.agentclientprotocol.com")
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none())
    .then(|| url.into())
}

/// `officialAcpRegistryIconUrlForAgentId`.
fn icon_url(agent_id: &str) -> Option<String> {
    let known = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    let first = *agent_id.as_bytes().first()?;
    (known(first)
        && agent_id
            .bytes()
            .all(|c| known(c) || matches!(c, b'.' | b'_' | b'-')))
    .then(|| format!("https://cdn.agentclientprotocol.com/registry/v1/latest/{agent_id}.svg"))
}

/// Another account may be offered other options.
pub(super) fn forget_learned(caches: &Path, instance_id: &str) {
    let _ = std::fs::remove_file(Learned::path(caches, instance_id));
}

/// The snapshot of an instance not checked yet, or turned off.
pub(super) fn initial(provider: &mut Value, instance: &Value) {
    let config = &instance["config"];
    provider["models"] =
        json!(Configuration::default().provider_models(config, &Learned::none(), &[]));
    if provider["enabled"] == true {
        provider["message"] = json!("Checking ACP Registry agent readiness...");
    } else {
        provider["message"] = json!("ACP Registry is disabled in T3 Code settings.");
        provider["auth"]["canLogout"] = json!(false);
    }
    if let Some(url) = own_icon(config) {
        provider["iconUrl"] = json!(url);
    }
}

fn own_icon(config: &Value) -> Option<String> {
    let agent_id = str_field(config, "agentId").unwrap_or_default().trim();
    icon_url(agent_id).filter(|_| config["source"] != "local")
}

fn untested(found: &registry::Inspection, config: &Value) -> Value {
    json!({"installed": found.installed, "version": found.version, "status": found.status,
        "auth": {"status": "unknown", "canLogout": false},
        "setup": {"canInstall": false, "canAuthenticate": false},
        "models": Configuration::default().provider_models(config, &Learned::none(), &[]),
        "slashCommands": [], "skills": [], "message": found.message})
}

/// `checkAcpRegistryProviderReadiness`: an installed agent can run before its test session ends.
pub(super) async fn readiness(id: &str, instance: &Value, server: &ServerConfig) -> Value {
    let caches = server.caches_dir();
    let found = registry::inspect(&server.base_dir, &caches, instance).await;
    let mut fields = untested(&found, &instance["config"]);
    if found.ready {
        fields["message"] =
            json!("Checking ACP authentication, models, and commands in the background...");
        if Confirmed::of(&caches, id, instance).get() {
            fields["auth"]["status"] = json!("authenticated");
        }
    }
    if let Some(url) = found.documentation_url {
        fields["setup"]["documentationUrl"] = json!(url);
    }
    fields
}

pub(super) async fn probe(instance_id: &str, instance: &Value, server: &ServerConfig) -> Value {
    let caches = server.caches_dir();
    let config = &instance["config"];
    let found = registry::inspect(&server.base_dir, &caches, instance).await;
    let mut icon = None;
    let mut snapshot = if found.ready {
        let tested = match registry::launchable(&server.base_dir, &caches, instance).await {
            Ok(launched) => {
                test_session(instance_id, config, &launched, &found.version, server).await
            }
            Err(error) => Err(Failure::new(error["message"].as_str().unwrap_or_default())),
        };
        if tested.is_ok() {
            icon = found.icon.as_deref().and_then(listed_icon);
        }
        tested.unwrap_or_else(|failure| {
            let mut fields = failure.fields(config);
            fields["version"] = found.version.clone();
            fields
        })
    } else {
        untested(&found, config)
    };
    if let Some(url) = found.documentation_url {
        snapshot["setup"]["documentationUrl"] = json!(url);
    }
    if let Some(url) = own_icon(config) {
        snapshot["iconUrl"] = json!(icon.unwrap_or(url));
    }
    let signed_in = Confirmed::of(&caches, instance_id, instance);
    if snapshot["auth"]["status"] == "unauthenticated" {
        signed_in.set(false);
    } else if snapshot["installed"] == true
        && snapshot["auth"]["status"] == "unknown"
        && signed_in.get()
    {
        snapshot["auth"]["status"] = json!("authenticated");
    }
    snapshot
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_test_of_deepseek_harness_keeps_its_history_apart() {
        let args = |line: &str| -> Vec<String> { line.split(' ').map(str::to_owned).collect() };
        for (command, line) in [
            ("/opt/dsh", "chat"),
            ("npx", "acp"),
            ("dsh", "run -- --profile=acp"),
        ] {
            let mut given = args(line);
            assert!(isolate_history(command, &mut given).unwrap().is_none());
            assert_eq!(given, args(line));
        }
        let mut given = args("--profile acp -- --patch x");
        let folder = isolate_history("C:\\tools\\DSH.exe", &mut given)
            .unwrap()
            .expect("a folder of its own");
        let patch = folder.path().join("probe.json");
        assert_eq!(
            given,
            args(&format!(
                "--profile acp --patch {} -- --patch x",
                patch.display()
            ))
        );
        let changes: Value = serde_json::from_slice(&std::fs::read(patch).unwrap()).unwrap();
        assert_eq!(
            changes[0]["config"]["root"],
            json!(folder.path().join("sessions"))
        );
    }
}
