//! `ServerSettingsService` (`apps/server/src/serverSettings.ts`): the full settings (encoded
//! defaults under the sparse `settings.json`), updates that persist credentials to the secret
//! store and write the sparse file atomically, and a change feed for `subscribeServerConfig`.
//!
//! Not ported: load-time migrations of legacy provider settings, and the file watcher (edits by
//! another process show on next read).

use std::path::PathBuf;
use std::sync::LazyLock;

use serde_json::{Map, Value, json};
use tokio::sync::{Mutex, broadcast};

use super::managed_policy;
use super::managed_providers::Refused;
use super::settings_patch;
use super::settings_secrets::{self, Change};
use crate::secrets::SecretStore;
use crate::settings_redaction::{self, SettingsClient};

static DEFAULTS_FIXTURE: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("settings_defaults.json")).expect("settings defaults")
});

/// `ENCODED_DEFAULT_SERVER_SETTINGS`, generated from the contracts (see
/// `.t3/tc/tools/gen-defaults.ts` in the evidence).
pub fn defaults() -> &'static Map<String, Value> {
    DEFAULTS_FIXTURE["defaults"].as_object().expect("defaults")
}

/// Rebuilds decoded settings in `ServerSettings` field order, as Schema decoding does; unknown
/// keys follow.
fn in_schema_order(settings: Map<String, Value>) -> Map<String, Value> {
    let mut rest = settings;
    let mut ordered = Map::new();
    for key in DEFAULTS_FIXTURE["order"].as_array().into_iter().flatten() {
        if let Some(key) = key.as_str()
            && let Some(value) = rest.shift_remove(key)
        {
            ordered.insert(key.to_owned(), value);
        }
    }
    ordered.extend(rest);
    ordered
}

/// `SERVER_SETTINGS_DEFAULTS_DIGEST`: sparse wire forms apply only when the client's matches.
pub fn defaults_digest() -> &'static str {
    DEFAULTS_FIXTURE["digest"].as_str().expect("digest")
}

const SPARSE_NESTED_KEYS: &[&str] = &[
    "storageCleanup",
    "agentFeedback",
    "cloudSpeechCredentials",
    "observability",
    "sourceControlWritingStyle",
];

const LEGACY_PROJECT_KEYS: &[&str] = &[
    "projectAgentBrowserAccessOverrides",
    "projectAutoPullOverrides",
    "projectScriptOverrides",
];

/// Keys written whole when they differ from the default (`ATOMIC_SETTINGS_KEYS`).
pub(super) fn is_atomic(key: &str) -> bool {
    matches!(
        key,
        "backgroundActivity"
            | "automaticGitFetchInterval"
            | "providerHealthRefreshInterval"
            | "sourceControlWriterModelSelection"
            | "reviewGuideModelSelection"
            | "textGenerationModelSelection"
            | "fallbackModelSelection"
            | "pullRequestMergeMethod"
    ) || defaults().get(key).is_some_and(Value::is_null)
}

/// `sameJsonValue`: structural equality where an absent key equals `undefined`.
fn same(left: &Value, right: &Value) -> bool {
    left == right
}

/// `stripDefaultServerSettings` (the file form): nested objects strip per key, except atomic keys.
fn strip_for_file(current: &Value, default: Option<&Value>, top: bool) -> Option<Value> {
    match (current, default) {
        (Value::Array(_), _) | (_, Some(Value::Array(_))) => {
            (Some(current) != default).then(|| current.clone())
        }
        (Value::Object(record), Some(Value::Object(defaults))) => {
            let mut next = Map::new();
            for (key, value) in record {
                if top && is_atomic(key) {
                    if Some(value) != defaults.get(key) {
                        next.insert(key.clone(), value.clone());
                    }
                } else if let Some(stripped) = strip_for_file(value, defaults.get(key), false) {
                    next.insert(key.clone(), stripped);
                }
            }
            (!next.is_empty()).then_some(Value::Object(next))
        }
        _ => (Some(current) != default).then(|| current.clone()),
    }
}

/// `stripDefaultEncodedServerSettings` (the sparse wire form).
pub fn encode_sparse(settings: &Map<String, Value>) -> Map<String, Value> {
    let mut derived = settings.clone();
    settings_patch::derive_legacy_project_overrides(&mut derived);
    let defaults = defaults();
    let mut sparse = Map::new();
    for (key, value) in settings {
        if LEGACY_PROJECT_KEYS.contains(&key.as_str()) {
            if !same(value, &derived[key]) {
                sparse.insert(key.clone(), value.clone());
            }
            continue;
        }
        let default = defaults.get(key);
        if SPARSE_NESTED_KEYS.contains(&key.as_str())
            && let (Value::Object(nested), Some(Value::Object(default))) = (value, default)
        {
            let kept: Map<String, Value> = nested
                .iter()
                .filter(|(sub, v)| default.get(*sub) != Some(*v))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            if !kept.is_empty() {
                sparse.insert(key.clone(), Value::Object(kept));
            }
            continue;
        }
        if default != Some(value) {
            sparse.insert(key.clone(), value.clone());
        }
    }
    sparse
}

/// `diffServerSettingsWire`: the `settingsPatched` payload between two full settings.
pub fn diff_wire(previous: &Map<String, Value>, next: &Map<String, Value>) -> Value {
    let before = encode_sparse(previous);
    let after = encode_sparse(next);
    let mut set = Map::new();
    for (key, value) in &after {
        if before.get(key) != Some(value) {
            set.insert(key.clone(), value.clone());
        }
    }
    let reset: Vec<&String> = before.keys().filter(|k| !after.contains_key(*k)).collect();
    if reset.is_empty() {
        json!({"set": set})
    } else {
        json!({"set": set, "reset": reset})
    }
}

fn enabled_instance(settings: &Map<String, Value>, instance_id: &str) -> bool {
    if let Some(generator) = settings
        .get("textGenerators")
        .and_then(|g| g.get(instance_id))
    {
        return generator.get("enabled") != Some(&json!(false));
    }
    match settings
        .get("providerInstances")
        .and_then(|p| p.get(instance_id))
    {
        Some(instance) => {
            let driver = instance
                .get("driver")
                .and_then(Value::as_str)
                .unwrap_or(instance_id);
            let explicit = instance.get("enabled").and_then(Value::as_bool);
            let config = instance
                .get("config")
                .and_then(|c| c.get("enabled"))
                .and_then(Value::as_bool);
            if driver == "grok" || explicit == Some(false) || config == Some(false) {
                return false;
            }
            explicit.or(config).unwrap_or(!matches!(
                driver,
                "cursor" | "fx" | "kiro" | "muse" | "pi" | "opencode" | "antigravity"
            ))
        }
        None => matches!(instance_id, "codex" | "claudeAgent"),
    }
}

fn text_generation_model(driver: &str) -> &'static str {
    match driver {
        "codex" => "gpt-6-luna",
        "antigravity" => "antigravity-default",
        "claudeAgent" => "claude-haiku-5-5",
        "cursor" => "composer-2.5",
        "opencode" => "opencode/big-pickle",
        "muse" | "pi" => "default",
        _ => "gpt-6-luna",
    }
}

/// `resolveTextGenerationProvider`: a disabled text generation provider falls back to the first
/// enabled default instance (then configured instances) of a text-capable driver.
pub fn resolve_text_generation(settings: &mut Map<String, Value>) {
    let allowed = |settings: &Map<String, Value>, instance_id: &str| {
        let driver = settings
            .get("providerInstances")
            .and_then(|instances| instances.get(instance_id))
            .and_then(|instance| instance["driver"].as_str())
            .unwrap_or(instance_id);
        managed_policy::driver_allowed(driver)
    };
    let instance_id = settings
        .get("textGenerationModelSelection")
        .and_then(|s| s.get("instanceId"))
        .and_then(Value::as_str)
        .unwrap_or("codex")
        .to_owned();
    if enabled_instance(settings, &instance_id) && allowed(settings, &instance_id) {
        return;
    }
    const DRIVERS: [&str; 7] = [
        "codex",
        "claudeAgent",
        "cursor",
        "muse",
        "pi",
        "opencode",
        "antigravity",
    ];
    let mut candidates: Vec<(String, String)> = DRIVERS
        .iter()
        .map(|d| ((*d).to_owned(), (*d).to_owned()))
        .collect();
    if let Some(Value::Object(instances)) = settings.get("providerInstances") {
        for (id, instance) in instances {
            if let Some(driver) = instance.get("driver").and_then(Value::as_str)
                && DRIVERS.contains(&driver)
            {
                candidates.push((id.clone(), driver.to_owned()));
            }
        }
    }
    for (id, driver) in candidates {
        let configured_driver = settings
            .get("providerInstances")
            .and_then(|p| p.get(&id))
            .and_then(|i| i.get("driver"))
            .and_then(Value::as_str);
        if configured_driver.is_some_and(|d| d != driver) {
            continue;
        }
        if enabled_instance(settings, &id) && allowed(settings, &id) {
            settings.insert(
                "textGenerationModelSelection".into(),
                json!({"instanceId": id, "model": text_generation_model(&driver)}),
            );
            return;
        }
    }
}

/// `migrateProviderDisplayNames`: older builds named these providers "Cursor" and "Grok"; the
/// flag is saved with the next write so the rename happens once.
fn migrate_provider_display_names(settings: &mut Map<String, Value>) {
    if settings.get("providerDisplayNamesMigrated") == Some(&Value::Bool(true)) {
        return;
    }
    if let Some(Value::Object(instances)) = settings.get_mut("providerInstances") {
        for instance in instances.values_mut() {
            let renamed = match (
                instance["driver"].as_str(),
                instance["displayName"].as_str(),
            ) {
                (Some("cursor"), Some("Cursor")) => "Grok Build",
                (Some("grok"), Some("Grok")) => "Grok Build (legacy ACP)",
                _ => continue,
            };
            instance["displayName"] = json!(renamed);
        }
    }
    settings.insert("providerDisplayNamesMigrated".into(), json!(true));
}

#[derive(Debug)]
pub struct SettingsError {
    pub operation: &'static str,
    pub provider_instance_id: Option<String>,
    pub cause: Option<Box<str>>,
    /// The policy's refusal: the locked setting, or the provider's label, and who manages it.
    pub managed_setting: Option<String>,
    pub provider_label: Option<String>,
    pub managed_by: Option<Box<str>>,
}

impl SettingsError {
    fn new(operation: &'static str) -> Self {
        Self {
            operation,
            provider_instance_id: None,
            cause: None,
            managed_setting: None,
            provider_label: None,
            managed_by: None,
        }
    }

    /// A write the managed policy refuses.
    fn refused(refusal: Refused, organization: &str) -> Self {
        let refused = match refusal {
            Refused::Locked { path } => Self {
                managed_setting: Some(path),
                ..Self::new("write-managed-setting")
            },
            Refused::Disallowed { instance_id, label } => Self {
                provider_instance_id: Some(instance_id),
                provider_label: Some(label),
                ..Self::new("use-disallowed-provider")
            },
        };
        Self {
            managed_by: Some(organization.into()),
            ..refused
        }
    }

    /// The wire `ServerSettingsError`.
    pub fn to_wire(&self, settings_path: &str) -> Value {
        let mut error = json!({
            "_tag": "ServerSettingsError",
            "settingsPath": settings_path,
            "operation": self.operation,
        });
        if let Some(id) = &self.provider_instance_id {
            error["providerInstanceId"] = json!(id);
        }
        if let Some(cause) = &self.cause {
            error["cause"] = json!({"name": "Error", "message": cause});
        }
        for (key, value) in [
            ("managedSetting", self.managed_setting.as_deref()),
            ("providerLabel", self.provider_label.as_deref()),
            ("managedBy", self.managed_by.as_deref()),
        ] {
            if let Some(value) = value {
                error[key] = json!(value);
            }
        }
        error
    }
}

/// Each touched secret with its previous bytes, restored when the file write fails.
type Rollback = Vec<(String, Option<Vec<u8>>)>;

pub struct SettingsStore {
    path: PathBuf,
    secrets: SecretStore,
    /// The state database, read for the one-time fold of legacy per-project settings.
    database: Option<PathBuf>,
    lock: Mutex<()>,
    changes: broadcast::Sender<Map<String, Value>>,
    /// The settings subscribers last heard of.
    published: std::sync::Mutex<Option<Map<String, Value>>>,
}

/// A `projection_projects` row's legacy per-project settings (`LegacyProjectSettingsRow`).
struct LegacyProjectRow {
    project_id: String,
    default_model_selection: Option<String>,
    default_thread_env_mode: Option<String>,
    auto_pull: i64,
    scripts: String,
}

fn read_legacy_project_rows(database: &std::path::Path) -> rusqlite::Result<Vec<LegacyProjectRow>> {
    let connection = rusqlite::Connection::open_with_flags(
        database,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let mut statement = connection.prepare(
        "SELECT project_id, default_model_selection_json, default_thread_env_mode, auto_pull,
           scripts_json
         FROM projection_projects WHERE deleted_at IS NULL",
    )?;
    statement
        .query_map([], |row| {
            Ok(LegacyProjectRow {
                project_id: row.get(0)?,
                default_model_selection: row.get(1)?,
                default_thread_env_mode: row.get(2)?,
                auto_pull: row.get(3)?,
                scripts: row.get(4)?,
            })
        })?
        .collect()
}

/// Every project row, deleted or not, with its `deleted_at`.
fn read_project_deletions(
    database: &std::path::Path,
) -> rusqlite::Result<std::collections::HashMap<String, Option<String>>> {
    let connection = rusqlite::Connection::open_with_flags(
        database,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let mut statement =
        connection.prepare("SELECT project_id, deleted_at FROM projection_projects")?;
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect()
}

/// `ModelSelection` decoding of a stored JSON selection (`provider` names the instance on old rows).
fn decode_model_selection(text: &str) -> Option<Value> {
    let raw: Map<String, Value> = serde_json::from_str(text).ok()?;
    let instance_id = match raw.get("instanceId") {
        Some(Value::String(id)) => id.clone(),
        Some(_) => return None,
        None => raw.get("provider")?.as_str()?.to_owned(),
    };
    let model = raw.get("model")?.as_str()?;
    if instance_id.trim().is_empty() || model.trim().is_empty() {
        return None;
    }
    let mut selection = json!({"instanceId": instance_id, "model": model});
    match raw.get("options") {
        None | Some(Value::Null) => {}
        Some(options @ Value::Array(_)) => selection["options"] = options.clone(),
        Some(_) => return None,
    }
    Some(selection)
}

/// `Schema.Array(ProjectScript)` decoding of a stored scripts list, reduced to its shape.
fn decode_project_scripts(text: &str) -> Option<Vec<Value>> {
    let scripts: Vec<Value> = serde_json::from_str(text).ok()?;
    scripts.iter().all(Value::is_object).then_some(scripts)
}

/// `foldLegacyProjectSettings`: per-project choices kept in the legacy maps and project rows move
/// into `projectSettingsOverrides` once; `projectSettingsFolded` keeps a restart from undoing
/// later UI resets. Returns whether anything changed.
fn fold_legacy_project_settings(
    settings: &mut Map<String, Value>,
    stored: &Map<String, Value>,
    rows: &[LegacyProjectRow],
) -> bool {
    if settings.get("projectSettingsFolded") == Some(&Value::Bool(true)) {
        return false;
    }
    // The legacy maps as the file holds them; decoding derives them from the canonical entries.
    let empty = |key: &str| {
        stored
            .get(key)
            .and_then(Value::as_object)
            .is_none_or(Map::is_empty)
    };
    if rows.is_empty()
        && empty("projectAgentBrowserAccessOverrides")
        && empty("projectAutoPullOverrides")
        && empty("projectScriptOverrides")
    {
        return false;
    }
    let mut entries = settings
        .get("projectSettingsOverrides")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut set = |project_id: &str, key: &str, value: Value| {
        let entry = entries
            .entry(project_id.to_owned())
            .or_insert_with(|| json!({}));
        if let Some(entry) = entry.as_object_mut()
            && !entry.contains_key(key)
        {
            entry.insert(key.to_owned(), value);
        }
    };
    let legacy = |key: &str| {
        stored
            .get(key)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    };
    for (project_id, value) in legacy("projectAgentBrowserAccessOverrides") {
        set(&project_id, "enableAgentBrowserAccess", value);
    }
    for (project_id, value) in legacy("projectAutoPullOverrides") {
        set(&project_id, "defaultAutoPull", value);
    }
    // A stored null resets to machine defaults, so the project's aggregate scripts must not resurface.
    let mut reset_scripts = std::collections::HashSet::new();
    for (project_id, value) in legacy("projectScriptOverrides") {
        if value.is_null() {
            reset_scripts.insert(project_id);
        } else {
            set(&project_id, "defaultProjectScripts", value);
        }
    }
    for row in rows {
        if let Some(model) =
            decode_model_selection(row.default_model_selection.as_deref().unwrap_or("null"))
        {
            set(&row.project_id, "defaultModelSelection", model);
        }
        if let Some(mode @ ("local" | "worktree")) = row.default_thread_env_mode.as_deref() {
            set(&row.project_id, "defaultThreadEnvMode", json!(mode));
        }
        if row.auto_pull == 1 {
            set(&row.project_id, "defaultAutoPull", json!(true));
        }
        if let Some(scripts) = decode_project_scripts(&row.scripts)
            && !scripts.is_empty()
            && !reset_scripts.contains(&row.project_id)
        {
            set(
                &row.project_id,
                "defaultProjectScripts",
                Value::Array(scripts),
            );
        }
    }
    entries.retain(|_, entry| entry.as_object().is_some_and(|e| !e.is_empty()));
    settings.insert("projectSettingsOverrides".into(), Value::Object(entries));
    settings.insert("projectSettingsFolded".into(), json!(true));
    settings_patch::derive_legacy_project_overrides(settings);
    true
}

impl SettingsStore {
    pub fn new(path: PathBuf, secrets_dir: PathBuf) -> Self {
        Self {
            path,
            secrets: SecretStore::new(secrets_dir),
            database: None,
            lock: Mutex::new(()),
            changes: broadcast::channel(16).0,
            published: std::sync::Mutex::default(),
        }
    }

    /// Folds legacy per-project settings from this database's project rows on each load.
    pub fn with_database(mut self, database: PathBuf) -> Self {
        self.database = Some(database);
        self
    }

    pub fn path(&self) -> String {
        self.path.display().to_string()
    }

    /// `loadSettingsFromDisk`'s fold: a trusted file that has not folded its legacy per-project
    /// settings yet folds them and is rewritten. A file that fails to parse stays as it is.
    fn load_folded(&self) -> Result<Map<String, Value>, SettingsError> {
        let stored = self.read_file()?;
        let mut settings = Self::decode(&stored);
        let Some(database) = &self.database else {
            return Ok(settings);
        };
        if settings.get("projectSettingsFolded") == Some(&Value::Bool(true)) {
            return Ok(settings);
        }
        let rows = read_legacy_project_rows(database).map_err(|error| SettingsError {
            cause: Some(error.to_string().into()),
            ..SettingsError::new("read-project-settings")
        })?;
        if fold_legacy_project_settings(&mut settings, &stored, &rows) {
            self.write_file(&settings)?;
        }
        Ok(settings)
    }

    /// `ProjectSettingsOverrideSweep.sweep`: overrides of projects this database never had are
    /// removed; a deleted project keeps only its worktree cleanup policy
    /// (`deletedProjectOverridePatch`).
    pub async fn sweep_orphaned_project_overrides(&self) {
        let Some(database) = self.database.clone() else {
            return;
        };
        let settings = self.get();
        let Some(entries) = settings
            .get("projectSettingsOverrides")
            .and_then(Value::as_object)
            .filter(|entries| !entries.is_empty())
        else {
            return;
        };
        let projects = match read_project_deletions(&database) {
            Ok(projects) => projects,
            Err(error) => {
                eprintln!("Failed to sweep orphaned project settings overrides: {error}");
                return;
            }
        };
        let mut overrides = Map::new();
        for (project_id, entry) in entries {
            let project = projects.get(project_id);
            if matches!(project, Some(None)) {
                continue;
            }
            let patch = match (project, entry.get("worktreeCleanup")) {
                (Some(_), Some(cleanup)) => {
                    json!({"worktreeCleanup": cleanup, "providerInstances": {}})
                }
                _ => Value::Null,
            };
            if *entry != patch {
                overrides.insert(project_id.clone(), patch);
            }
        }
        if overrides.is_empty() {
            return;
        }
        let mut patch = Map::new();
        patch.insert("projectSettingsOverrides".into(), Value::Object(overrides));
        if let Err(error) = self.update(&patch, None).await {
            eprintln!(
                "Failed to sweep orphaned project settings overrides: {:?}",
                error.cause
            );
        }
    }

    /// The startup load (`ServerSettings.start`), which folds and persists legacy settings.
    pub async fn start(&self) {
        let _guard = self.lock.lock().await;
        if let Err(error) = self.load_folded() {
            eprintln!(
                "settings: startup load failed ({}): {:?}",
                error.operation, error.cause
            );
        }
    }

    fn write_file(&self, settings: &Map<String, Value>) -> Result<(), SettingsError> {
        let managed = managed_policy::current().map(|policy| &policy.settings);
        let built_in = managed.map_or_else(defaults, |managed| &managed.built_in);
        let mut stripped = strip_for_file(
            &Value::Object(settings.clone()),
            Some(&Value::Object(built_in.clone())),
            true,
        )
        .unwrap_or_else(|| json!({}));
        if let Some(managed) = managed {
            managed.keep_stored(&mut stripped, settings, || {
                self.read_file().ok().map(Value::Object)
            });
        }
        let text = format!(
            "{}\n",
            serde_json::to_string_pretty(&stripped).expect("settings encode")
        );
        write_atomically(&self.path, &text).map_err(|error| SettingsError {
            cause: Some(error.to_string().into()),
            ..SettingsError::new("write-file")
        })
    }

    fn read_file(&self) -> Result<Map<String, Value>, SettingsError> {
        match std::fs::read_to_string(&self.path) {
            Ok(text) if text.trim().is_empty() => Ok(Map::new()),
            Ok(text) => match serde_json::from_str::<Value>(&text) {
                Ok(Value::Object(map)) => Ok(map),
                Ok(_) => Ok(Map::new()),
                Err(error) => Err(SettingsError {
                    cause: Some(error.to_string().into()),
                    ..SettingsError::new("read-file")
                }),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
            Err(error) => Err(SettingsError {
                cause: Some(error.to_string().into()),
                ..SettingsError::new("read-file")
            }),
        }
    }

    /// Stored settings with defaults under them, normalized (no fallback resolution).
    fn decode(stored: &Map<String, Value>) -> Map<String, Value> {
        let mut stored = stored.clone();
        if let Some(policy) = managed_policy::current() {
            policy.settings.with_defaults(&mut stored);
        }
        let mut merged = settings_patch::deep_merge(
            &Value::Object(defaults().clone()),
            &Value::Object(stored.clone()),
        )
        .as_object()
        .cloned()
        .unwrap_or_default();
        // A stored ModelSelection decodes whole: its optional `options` never come from the
        // default selection.
        if let Some(selection @ Value::Object(_)) = stored.get("textGenerationModelSelection") {
            merged.insert("textGenerationModelSelection".into(), selection.clone());
        }
        let mut settings = in_schema_order(merged);
        settings_patch::order_provider_instances(&mut settings, None);
        settings_patch::normalize_provider_instances(&mut settings);
        migrate_provider_display_names(&mut settings);
        settings_patch::normalize(&mut settings);
        settings
    }

    /// The effective full settings (`getSettings`), credentials still as stored markers.
    pub fn get(&self) -> Map<String, Value> {
        let mut settings = Self::decode(&self.read_file().unwrap_or_default());
        managed_policy::apply_to(&mut settings);
        resolve_text_generation(&mut settings);
        settings
    }

    /// The effective settings with saved credentials read back from the secret store, for the
    /// server's own use (text generators, checks); never for the wire.
    pub fn get_hydrated(&self) -> Map<String, Value> {
        let mut settings = self.get();
        settings_secrets::hydrate(&mut settings, &|name| {
            self.secrets
                .get(name)
                .ok()
                .flatten()
                .and_then(|bytes| String::from_utf8(bytes).ok())
        });
        settings
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Map<String, Value>> {
        self.changes.subscribe()
    }

    /// `updateSettings` / `updateProviderInstance`.
    pub async fn update(
        &self,
        patch: &Map<String, Value>,
        mutation: Option<&Value>,
    ) -> Result<Map<String, Value>, SettingsError> {
        let _guard = self.lock.lock().await;
        let current = self.load_folded()?;
        for (id, entry) in patch
            .get("secretProviders")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            if entry.is_null() {
                continue;
            }
            let kind = entry
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let problem = if kind != "one_password" {
                format!("Unsupported secret provider kind: {kind}.")
            } else if !entry.get("config").is_some_and(Value::is_object) {
                format!("Invalid {kind} config for secret provider {id}.")
            } else {
                continue;
            };
            return Err(SettingsError {
                cause: Some(problem.into()),
                ..SettingsError::new("write-secret-provider")
            });
        }
        let mut updated = settings_patch::apply_patch(&current, patch);
        if let Some(mutation) = mutation {
            let instance_id = mutation["instanceId"].as_str().unwrap_or_default();
            if mutation["operation"] == "create"
                && current
                    .get("providerInstances")
                    .and_then(|p| p.get(instance_id))
                    .is_some()
            {
                return Err(SettingsError {
                    provider_instance_id: Some(instance_id.to_owned()),
                    ..SettingsError::new("create-provider-instance")
                });
            }
            settings_patch::apply_provider_instance_mutation(&mut updated, mutation);
        }
        // Instances that arrive on the wire decode in schema field order.
        let mut touched: Vec<String> = patch
            .get("providerInstances")
            .and_then(Value::as_object)
            .map(|instances| instances.keys().cloned().collect())
            .unwrap_or_default();
        if let Some(id) = mutation.and_then(|m| m["instanceId"].as_str()) {
            touched.push(id.to_owned());
        }
        settings_patch::order_provider_instances(&mut updated, Some(&touched));
        echo_observability_urls(&current, &mut updated);
        settings_secrets::with_echoed_references(&current, &mut updated);
        updated = in_schema_order(updated);
        settings_patch::normalize(&mut updated);
        // Vetted before secrets: a variable the policy hides from clients is not one they removed.
        if let Some(policy) = managed_policy::current() {
            updated = policy
                .settings
                .vet_write(&current, updated, patch)
                .map_err(|path| Refused::Locked { path })
                .and_then(|updated| policy.providers.vet_write(&current, updated))
                .map_err(|refusal| SettingsError::refused(refusal, policy.organization()))?;
        }
        let (mut next, changes) = settings_secrets::plan(&current, &updated);
        settings_patch::normalize(&mut next);
        let rollback = self.apply_secret_changes(&changes)?;
        if let Err(error) = self.write_file(&next) {
            self.rollback(rollback);
            return Err(error);
        }
        let mut effective = next;
        managed_policy::apply_to(&mut effective);
        resolve_text_generation(&mut effective);
        self.publish(&effective);
        Ok(effective)
    }

    fn publish(&self, settings: &Map<String, Value>) {
        let mut published = self
            .published
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *published = Some(settings.clone());
        let _ = self.changes.send(settings.clone());
    }

    /// Tells subscribers about edits other programs make to the settings file. Checks its times
    /// each second rather than watching the folder, where the database writes all the time. A
    /// file that is unreadable, or half written, changes nothing until it parses again.
    pub async fn watch_file(&self) {
        let stamp = || {
            let file = std::fs::metadata(&self.path).ok()?;
            Some((file.modified().ok()?, file.len()))
        };
        let mut seen = stamp();
        self.published
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert_with(|| self.get());
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            let now = stamp();
            if now == seen {
                continue;
            }
            let _guard = self.lock.lock().await;
            if self.read_file().is_err() {
                continue;
            }
            seen = now;
            let settings = self.get();
            let known = self
                .published
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                == Some(&settings);
            if !known {
                self.publish(&settings);
            }
        }
    }

    fn apply_secret_changes(&self, changes: &[Change]) -> Result<Rollback, SettingsError> {
        let mut sources = std::collections::HashMap::new();
        for change in changes {
            if let Change::Copy(_, from) = change {
                sources.insert(from.clone(), self.secrets.get(from).ok().flatten());
            }
        }
        let mut applied = Vec::new();
        for change in changes {
            let (name, result) = match change {
                Change::Write(name, bytes) => (name, Some(bytes.clone())),
                Change::Copy(name, from) => (name, sources.get(from).cloned().flatten()),
                Change::Remove(name) => (name, None),
            };
            let previous = self.secrets.get(name).ok().flatten();
            let outcome = match &result {
                Some(bytes) => self.secrets.set(name, bytes),
                None => self.secrets.remove(name),
            };
            if let Err(error) = outcome {
                self.rollback(applied);
                return Err(SettingsError {
                    cause: Some(error.to_string().into()),
                    ..SettingsError::new(if result.is_some() {
                        "write-secret"
                    } else {
                        "remove-secret"
                    })
                });
            }
            applied.push((name.clone(), previous));
        }
        Ok(applied)
    }

    fn rollback(&self, applied: Vec<(String, Option<Vec<u8>>)>) {
        for (name, previous) in applied.into_iter().rev() {
            let _ = match previous {
                Some(bytes) => self.secrets.set(&name, &bytes),
                None => self.secrets.remove(&name),
            };
        }
    }
}

/// `withEchoedObservabilityUrls`: a client sends back the redacted URL it was shown.
fn echo_observability_urls(current: &Map<String, Value>, next: &mut Map<String, Value>) {
    let Some(Value::Object(observability)) = next.get_mut("observability") else {
        return;
    };
    for key in ["otlpTracesUrl", "otlpMetricsUrl", "otlpLogsUrl"] {
        let saved = current
            .get("observability")
            .and_then(|o| o.get(key))
            .and_then(Value::as_str);
        if let (Some(Value::String(url)), Some(saved)) = (observability.get_mut(key), saved)
            && url != saved
            && *url == settings_redaction::redact_url(saved)
        {
            *url = saved.to_owned();
        }
    }
}

fn write_atomically(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let temp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    {
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
    }
    std::fs::rename(&temp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&temp);
    })
}

/// Settings as a client sees them.
pub fn for_client(settings: &Map<String, Value>, client: SettingsClient) -> Value {
    Value::Object(settings_redaction::redact(settings, client))
}

/// `server.updateSettings`'s result: sparse when asked and the defaults digest matches.
pub fn update_result(
    settings: &Map<String, Value>,
    client: SettingsClient,
    payload: &Value,
) -> Value {
    let redacted = settings_redaction::redact(settings, client);
    if payload.get("sparseResult") == Some(&json!(true))
        && payload
            .get("settingsDefaultsDigest")
            .and_then(Value::as_str)
            == Some(defaults_digest())
    {
        json!({"_tag": "SparseServerSettings", "settings": encode_sparse(&redacted)})
    } else {
        Value::Object(redacted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_strip_to_an_empty_file() {
        let decoded = SettingsStore::decode(&Map::new());
        let stripped = strip_for_file(
            &Value::Object(decoded.clone()),
            Some(&Value::Object(defaults().clone())),
            true,
        );
        // Loading migrates display names and normalization adds the mode next to the legacy
        // switch, as Node's first write does.
        let expected = json!({"providerDisplayNamesMigrated": true, "idleCompaction": "onReturn"});
        assert_eq!(stripped, Some(expected.clone()));
        assert_eq!(Value::Object(encode_sparse(&decoded)), expected);
    }

    #[tokio::test]
    async fn update_writes_sparse_file_and_secrets() {
        let dir = std::env::temp_dir().join(format!("t3-settings-{}", uuid::Uuid::new_v4()));
        let store = SettingsStore::new(dir.join("settings.json"), dir.join("secrets"));
        let patch = json!({"defaultAutoPull": true, "textGenerators": {"g": {
            "kind": "openai-compatible", "apiKey": "sk-x", "baseUrl": "https://x"}}});
        let settings = store
            .update(patch.as_object().unwrap(), None)
            .await
            .unwrap();
        assert_eq!(settings["defaultAutoPull"], true);
        let file: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(file["defaultAutoPull"], true);
        assert_eq!(
            file["textGenerators"]["g"]["apiKey"],
            settings_redaction::SECRET_REDACTED
        );
        let secrets: Vec<_> = std::fs::read_dir(dir.join("secrets")).unwrap().collect();
        assert_eq!(secrets.len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
