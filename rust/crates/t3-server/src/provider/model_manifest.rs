//! The model catalogue and compatibility policy (`ModelManifest`): the bundled file, replaced by
//! the newer one T3 Code publishes. Reading it never waits for the network.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, OnceLock, PoisonError, RwLock};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

use super::status::in_range;
use super::status_flavors::compare_versions;
use crate::config::ServerConfig;
use crate::server_config::read_settings;
use crate::time::{now_ms, parse_iso};

const URL: &str = "https://raw.githubusercontent.com/pingdotgg/t3code/main/apps/server/src/provider/model-manifest.json";
const TTL_MS: i64 = 60 * 60_000;
/// GitHub's raw CDN caches about this long, so a shorter window buys nothing.
const ON_DEMAND_TTL_MS: i64 = 5 * 60_000;
const RETRY_MS: i64 = 5 * 60_000;
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
const NEW_BADGE_MS: i64 = 7 * 24 * 60 * 60_000;

static BUNDLED: LazyLock<Arc<Value>> = LazyLock::new(|| {
    let text = include_str!("../../../../../apps/server/src/provider/model-manifest.json");
    Arc::new(serde_json::from_str(text).unwrap_or(Value::Null))
});
static CURRENT: LazyLock<RwLock<Arc<Value>>> = LazyLock::new(|| RwLock::new(BUNDLED.clone()));
static FETCHES: tokio::sync::Mutex<Fetches> = tokio::sync::Mutex::const_new(Fetches {
    fetched_at: None,
    attempted_at: None,
});

struct Fetches {
    fetched_at: Option<i64>,
    attempted_at: Option<i64>,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Refresh {
    /// At most once an hour.
    Stale,
    /// For a user looking at the model list.
    OnDemand,
    Forced,
}

pub(super) fn current() -> Arc<Value> {
    CURRENT
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

pub(super) fn bundled() -> Arc<Value> {
    BUNDLED.clone()
}

fn updated_at(manifest: &Value) -> i64 {
    manifest["updatedAt"].as_str().and_then(date).unwrap_or(0)
}

/// `Date.parse` of an ISO date or timestamp.
fn date(text: &str) -> Option<i64> {
    parse_iso(text).or_else(|| parse_iso(&format!("{text}T00:00:00Z")))
}

/// The badge of a current model released within the week.
pub(super) fn is_new(model: &Value) -> bool {
    let released = model["releasedAt"].as_str().and_then(date);
    model["status"] == "current"
        && released.is_some_and(|released| (0..NEW_BADGE_MS).contains(&(now_ms() - released)))
}

/// A model the installed agent is too old for.
pub(super) fn update_required(model: &Value, min_version: &str) -> Value {
    let mut entry = json!({"slug": model["slug"], "name": model["name"]});
    if is_new(model) {
        entry["badge"] = json!("new");
    }
    entry["minVersion"] = json!(min_version);
    entry
}

/// `codexModelFamily`.
pub(super) fn codex_family(slug: &str) -> &str {
    slug.strip_prefix("openai.")
        .filter(|family| family.starts_with("gpt-"))
        .unwrap_or(slug)
}

/// `applyModelCatalog`: marks the legacy models an agent lists and moves its default to the
/// catalogue's. `family` is the catalogue's name for a listed model.
pub(super) fn classify(driver: &str, models: &mut [Value], family: &dyn Fn(&str) -> String) {
    let manifest = current();
    let catalog = &manifest["providers"][driver];
    let Some(known) = catalog["models"].as_array() else {
        return;
    };
    let slug_of = |model: &Value| model["slug"].as_str().unwrap_or_default().to_owned();
    let own = |model: &Value| model["isCustom"] != true;
    for model in models.iter_mut().filter(|model| own(model)) {
        let slug = slug_of(model);
        let find = |slug: &str| known.iter().find(|entry| entry["slug"] == slug);
        let legacy = find(&slug)
            .or_else(|| find(&family(&slug)))
            .is_some_and(|entry| entry["status"] == "legacy");
        if legacy {
            model["isLegacy"] = json!(true);
        }
    }
    let Some(wanted) = catalog["defaults"]["chat"].as_str() else {
        return;
    };
    let exact = models
        .iter()
        .position(|model| own(model) && model["slug"] == wanted);
    let next = exact.or_else(|| {
        let is_family = |model: &Value| family(&slug_of(model)) == family(wanted);
        models
            .iter()
            .position(|model| own(model) && is_family(model))
    });
    let previous = models.iter().position(|model| model["isDefault"] == true);
    if let (Some(next), Some(previous)) = (next, previous)
        && next != previous
    {
        let mut aliases = models[next]["aliases"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if let Some(previous) = models[previous].as_object_mut() {
            previous.remove("isDefault");
            let moved = previous.remove("aliases");
            for alias in moved.iter().filter_map(Value::as_array).flatten() {
                if !aliases.contains(alias) {
                    aliases.push(alias.clone());
                }
            }
        }
        models[next]["isDefault"] = json!(true);
        if !aliases.is_empty() {
            models[next]["aliases"] = json!(aliases);
        }
    }
}

/// `applyCodexModelCatalog`: [`classify`], and the current models Codex is too old to list.
pub(super) fn apply_to_codex(snapshot: &mut Value) {
    let manifest = current();
    let Some(known) = manifest["providers"]["codex"]["models"].as_array() else {
        return;
    };
    let slug_of = |model: &Value| model["slug"].as_str().unwrap_or_default().to_owned();
    let version = snapshot["version"]
        .as_str()
        .map(|version| version.trim_start_matches('v').to_owned());
    let Some(models) = snapshot["models"].as_array_mut() else {
        return;
    };
    classify("codex", models, &|slug| codex_family(slug).to_owned());
    let Some(version) = version.filter(|version| is_version(version)) else {
        return;
    };
    let listed: HashSet<String> = models
        .iter()
        .map(|model| codex_family(&slug_of(model)).to_owned())
        .collect();
    let required: Vec<Value> = known
        .iter()
        .filter(|entry| {
            entry["status"] == "current" && !listed.contains(codex_family(&slug_of(entry)))
        })
        .filter_map(|entry| {
            let min = entry["adapter"]["codex"]["minVersion"].as_str()?;
            let is_newer = is_version(min) && compare_versions(&version, min).is_lt();
            is_newer.then(|| update_required(entry, min))
        })
        .collect();
    if !required.is_empty() {
        snapshot["updateRequiredModels"] = json!(required);
    }
}

fn cache_path(config: &ServerConfig) -> PathBuf {
    config.state_dir.join("model-manifest.json")
}

/// Takes the last download, unless this release bundles a newer catalogue.
pub(super) fn load(config: &ServerConfig) {
    let cached = std::fs::read_to_string(cache_path(config))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    let Some(mut cached) = cached else {
        return;
    };
    let manifest = cached["manifest"].take();
    let Some(fetched_at) = cached["fetchedAtMs"].as_f64() else {
        return;
    };
    if !is_valid(&manifest) || updated_at(&BUNDLED) > updated_at(&manifest) {
        return;
    }
    if let Ok(mut fetches) = FETCHES.try_lock() {
        fetches.fetched_at = Some(fetched_at as i64);
        *CURRENT.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(manifest);
    }
}

/// Downloads the catalogue when the one held is too old. Whether it changed.
pub(super) async fn refresh(config: &ServerConfig, how: Refresh) -> bool {
    let mut fetches = FETCHES.lock().await;
    let now = now_ms();
    // A clock set back leaves a future timestamp, which counts as expired.
    let within = |since: Option<i64>, window: i64| {
        since.is_some_and(|since| (0..window).contains(&(now - since)))
    };
    let ttl = if how == Refresh::OnDemand {
        ON_DEMAND_TTL_MS
    } else {
        TTL_MS
    };
    if how != Refresh::Forced
        && (within(fetches.fetched_at, ttl) || within(fetches.attempted_at, RETRY_MS))
    {
        return false;
    }
    if read_settings(&config.settings_path()).get("enableProviderUpdateChecks")
        == Some(&json!(false))
    {
        return false;
    }
    fetches.attempted_at = Some(now);
    let Some(fetched) = fetch().await else {
        return false;
    };
    let held = current();
    if updated_at(&fetched) < updated_at(&held) {
        return false;
    }
    fetches.fetched_at = Some(now);
    let changed = fetched != *held;
    let cache = json!({"fetchedAtMs": now, "manifest": fetched});
    let _ = crate::ownership::write_atomically(&cache_path(config), cache.to_string().as_bytes());
    if let (true, Value::Object(mut cache)) = (changed, cache) {
        let fetched = Arc::new(cache.remove("manifest").unwrap_or_default());
        *CURRENT.write().unwrap_or_else(PoisonError::into_inner) = fetched;
    }
    changed
}

async fn fetch() -> Option<Value> {
    static CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    let client = CLIENT
        .get_or_init(|| {
            crate::http_client::builder()
                .timeout(FETCH_TIMEOUT)
                .build()
                .ok()
        })
        .as_ref()?;
    let response = client.get(URL).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let manifest: Value = serde_json::from_slice(&response.bytes().await.ok()?).ok()?;
    is_valid(&manifest).then_some(manifest)
}

/// `TrimmedNonEmptyString`.
struct Name(String);

impl<'de> Deserialize<'de> for Name {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        let text = String::deserialize(from)?;
        let name = text.trim();
        if name.is_empty() {
            return Err(serde::de::Error::custom("empty"));
        }
        Ok(Self(name.to_owned()))
    }
}

/// An optional key may be missing, but not null.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(from: D) -> Result<Option<T>, D::Error> {
    T::deserialize(from).map(Some)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    version: i64,
    #[serde(default, deserialize_with = "present", rename = "updatedAt")]
    _updated_at: Option<String>,
    #[serde(default, deserialize_with = "present")]
    compatibility: Option<Vec<Policy>>,
    #[serde(rename = "currentModels")]
    _current_models: HashMap<String, Vec<String>>,
    #[serde(default, deserialize_with = "present")]
    providers: Option<HashMap<String, Catalog>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Policy {
    #[serde(rename = "driver")]
    _driver: Name,
    t3_code_range: String,
    #[serde(default, deserialize_with = "present")]
    version_pattern: Option<Name>,
    #[serde(default, deserialize_with = "present")]
    recommended_range: Option<String>,
    #[serde(default, deserialize_with = "present")]
    recommended_version: Option<String>,
    ranges: Vec<Range>,
}

#[derive(Deserialize)]
struct Range {
    range: String,
    status: Status,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
enum Status {
    Supported,
    Graceful,
    Unsupported,
    Broken,
    Unknown,
}

#[derive(Deserialize)]
struct Catalog {
    #[serde(default, deserialize_with = "present")]
    defaults: Option<Defaults>,
    profiles: HashMap<String, Profile>,
    models: Vec<Model>,
}

#[derive(Deserialize)]
struct Defaults {
    #[serde(default, deserialize_with = "present")]
    chat: Option<Name>,
}

#[derive(Deserialize)]
struct Profile {
    #[serde(default, deserialize_with = "present", rename = "capabilities")]
    _capabilities: Option<Capabilities>,
    #[serde(default)]
    adapter: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Capabilities {
    #[serde(default, deserialize_with = "present", rename = "optionDescriptors")]
    _option_descriptors: Option<Vec<Descriptor>>,
    #[serde(default, deserialize_with = "present", rename = "optionProfileId")]
    _option_profile_id: Option<Name>,
}

#[derive(Deserialize)]
struct Described {
    #[serde(rename = "id")]
    _id: Name,
    #[serde(rename = "label")]
    _label: Name,
    #[serde(default, deserialize_with = "present", rename = "description")]
    _description: Option<Name>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum Descriptor {
    #[serde(rename_all = "camelCase")]
    Select {
        #[serde(flatten)]
        _described: Described,
        #[serde(rename = "options")]
        _options: Vec<Choice>,
        #[serde(default, deserialize_with = "present", rename = "currentValue")]
        _current_value: Option<Name>,
        #[serde(default, deserialize_with = "present", rename = "promptInjectedValues")]
        _prompt_injected_values: Option<Vec<Name>>,
    },
    #[serde(rename_all = "camelCase")]
    Boolean {
        #[serde(flatten)]
        _described: Described,
        #[serde(default, deserialize_with = "present", rename = "currentValue")]
        _current_value: Option<bool>,
    },
}

#[derive(Deserialize)]
struct Choice {
    #[serde(flatten)]
    _described: Described,
    #[serde(default, deserialize_with = "present", rename = "isDefault")]
    _is_default: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Model {
    slug: Name,
    #[serde(rename = "name")]
    _name: Name,
    #[serde(default, deserialize_with = "present", rename = "shortName")]
    _short_name: Option<Name>,
    #[serde(default, deserialize_with = "present", rename = "subProvider")]
    _sub_provider: Option<Name>,
    #[serde(default, deserialize_with = "present", rename = "aliases")]
    _aliases: Option<Vec<Name>>,
    #[serde(rename = "status")]
    _status: ModelStatus,
    #[serde(default, deserialize_with = "present", rename = "releasedAt")]
    _released_at: Option<String>,
    #[serde(default, deserialize_with = "present")]
    profile: Option<Name>,
    #[serde(default)]
    adapter: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum ModelStatus {
    Current,
    Legacy,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeProfile {
    #[serde(default, deserialize_with = "present", rename = "effortMap")]
    _effort_map: Option<HashMap<Name, Option<Name>>>,
    #[serde(default, deserialize_with = "present", rename = "modelSuffixes")]
    _model_suffixes: Option<HashMap<Name, HashMap<Name, Name>>>,
    #[serde(default, deserialize_with = "present", rename = "contextWindowTokens")]
    _context_window_tokens: Option<HashMap<Name, f64>>,
    #[serde(
        default,
        deserialize_with = "present",
        rename = "fixedContextWindowTokens"
    )]
    _fixed_context_window_tokens: Option<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeVersions {
    #[serde(default, deserialize_with = "present")]
    min_version: Option<String>,
    #[serde(default, deserialize_with = "present")]
    max_version_exclusive: Option<String>,
}

impl PartialEq for Name {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}
impl Eq for Name {}
impl std::hash::Hash for Name {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

/// `ModelManifestSchema`.
fn is_valid(manifest: &Value) -> bool {
    let Ok(manifest) = Manifest::deserialize(manifest) else {
        return false;
    };
    manifest.version == 1
        && manifest.compatibility.iter().flatten().all(policy_is_valid)
        && manifest
            .providers
            .iter()
            .flatten()
            .all(|(driver, catalog)| {
                references_resolve(catalog) && (driver != "claudeAgent" || claude_is_valid(catalog))
            })
}

fn policy_is_valid(policy: &Policy) -> bool {
    static RANGE: LazyLock<Option<regex::Regex>> = LazyLock::new(|| {
        let token = r"(?:\^|>=|>|<=|<|=)?v?\d+(?:\.\d+){0,2}";
        regex::Regex::new(&format!(r"^\s*{token}(?:\s+{token})*\s*$")).ok()
    });
    let is_range = |text: &str| {
        let pattern = RANGE.as_ref();
        pattern.is_some_and(|pattern| text.split("||").all(|group| pattern.is_match(group)))
    };
    let mut ranges = policy.ranges.iter().map(|entry| entry.range.as_str());
    let ranges_are_valid = is_range(&policy.t3_code_range)
        && policy.recommended_range.as_deref().is_none_or(is_range)
        && ranges.all(is_range);
    let pattern = policy.version_pattern.as_ref();
    let recommends_supported = policy.recommended_version.as_deref().is_none_or(|version| {
        let rated = policy
            .ranges
            .iter()
            .find(|entry| in_range(version, &entry.range));
        is_release(version)
            && policy
                .recommended_range
                .as_deref()
                .is_none_or(|range| in_range(version, range))
            && rated.is_some_and(|entry| entry.status == Status::Supported)
    });
    ranges_are_valid
        && pattern.is_none_or(|pattern| regex::Regex::new(&pattern.0).is_ok())
        && recommends_supported
}

/// A plain `X.Y.Z`.
pub(super) fn is_release(version: &str) -> bool {
    let is_number = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    version.split('.').count() == 3 && version.split('.').all(is_number)
}

/// `parseSemver(version) !== null`.
fn is_version(version: &str) -> bool {
    let core = version.trim().trim_start_matches('v');
    is_release(core.split(['-', '+']).next().unwrap_or_default())
}

/// `hasValidProviderCatalogReferences`.
fn references_resolve(catalog: &Catalog) -> bool {
    let mut slugs = HashSet::new();
    let default = catalog
        .defaults
        .as_ref()
        .and_then(|defaults| defaults.chat.as_ref());
    catalog.models.iter().all(|model| {
        let profile = model.profile.as_ref();
        slugs.insert(&model.slug.0)
            && profile.is_none_or(|profile| catalog.profiles.contains_key(&profile.0))
    }) && default.is_none_or(|default| slugs.contains(&default.0))
}

/// Claude's own part of a profile's or a model's adapter; `Err` when it is malformed.
fn claude_part<T: DeserializeOwned>(adapter: &Value) -> Result<Option<T>, ()> {
    match adapter {
        Value::Null => Ok(None),
        Value::Object(parts) => {
            let own = parts.get("claudeCode").map(T::deserialize);
            own.transpose().map_err(drop)
        }
        _ => Err(()),
    }
}

/// `hasValidClaudeManifestAdapters`.
fn claude_is_valid(catalog: &Catalog) -> bool {
    let versions_are_valid = |adapter: &Value| {
        let Ok(versions) = claude_part::<ClaudeVersions>(adapter) else {
            return false;
        };
        let Some(ClaudeVersions {
            min_version: min,
            max_version_exclusive: max,
        }) = versions
        else {
            return true;
        };
        let ordered = match (&min, &max) {
            (Some(min), Some(max)) => compare_versions(min, max).is_lt(),
            _ => true,
        };
        ordered && min.iter().chain(&max).all(|version| is_version(version))
    };
    let mut profiles = catalog.profiles.values();
    profiles.all(|profile| claude_part::<ClaudeProfile>(&profile.adapter).is_ok())
        && catalog
            .models
            .iter()
            .all(|model| versions_are_valid(&model.adapter))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_download_must_hold_together() {
        assert!(is_valid(&bundled()));
        let broken = |edit: fn(&mut Value)| {
            let mut manifest = (*bundled()).clone();
            edit(&mut manifest);
            !is_valid(&manifest)
        };
        assert!(broken(|m| m["version"] = json!(2)));
        assert!(broken(
            |m| m["providers"]["codex"]["defaults"]["chat"] = json!("gone")
        ));
        assert!(broken(
            |m| m["providers"]["claudeAgent"]["models"][0]["profile"] = json!("gone")
        ));
        assert!(broken(
            |m| m["providers"]["codex"]["models"][1] = m["providers"]["codex"]["models"][0].clone()
        ));
        assert!(broken(
            |m| m["providers"]["claudeAgent"]["models"][0]["adapter"]["claudeCode"]["minVersion"] =
                json!("new")
        ));
        assert!(broken(
            |m| m["compatibility"][0]["recommendedVersion"] = json!("0.1.0")
        ));
        assert!(broken(|m| m["updatedAt"] = Value::Null));
    }
}
