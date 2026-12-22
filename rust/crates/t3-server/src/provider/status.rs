//! Provider status probes (`ProviderRegistry`, `CodexProvider.checkCodexProviderStatus`,
//! `ClaudeProvider.checkClaudeProviderStatus`, the ACP registry probe): whether each configured
//! instance's CLI is installed, its version, account state, models and usage limits.
//!
//! Probes stay passive: Codex is asked over a bare `codex app-server` (no thread), Claude over a
//! stream-json process that only answers control requests (hooks disabled, no MCP, no session
//! persistence), ACP agents over `initialize` + `session/new`. Drivers this server cannot run yet
//! report their install state honestly with a warning instead of claiming readiness.
//! Snapshots are written to `<home>/caches/<instanceId>.json`, the cache the config reads.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::process::Command;
use tokio::sync::watch;

use super::acp::{AcpClient, Spawn};
use super::stream_json::StreamJsonClient;
use super::{claude, codex};
use crate::config::ServerConfig;
use crate::orchestration::str_field;
use crate::server_config::{self, read_settings};
use crate::time::now_iso;

/// The bundled model manifest (`apps/server/src/provider/model-manifest.json`).
const MODEL_MANIFEST: &str =
    include_str!("../../../../../apps/server/src/provider/model-manifest.json");

fn manifest() -> &'static Value {
    static MANIFEST: OnceLock<Value> = OnceLock::new();
    MANIFEST.get_or_init(|| serde_json::from_str(MODEL_MANIFEST).unwrap_or(Value::Null))
}

const PROBE_TIMEOUT: Duration = Duration::from_secs(25);

/// Each driver's presentation and static defaults (`*_PRESENTATION`, `buildServerProvider`
/// inputs that do not come from a probe).
pub fn apply_presentation(provider: &mut Value, instance_id: &str, driver: &str) {
    let modes = |list: &[&str]| json!(list);
    let fields = match driver {
        "codex" | "claudeAgent" => {
            json!({"showInteractionModeToggle": true, "reportsContextWindow": true})
        }
        "cursor" => {
            json!({"supportsConversationRollback": true, "showInteractionModeToggle": true})
        }
        "fx" => json!({"showInteractionModeToggle": false,
            "supportedRuntimeModes": modes(&["approval-required", "auto"]),
            "supportsTextGeneration": false}),
        "kiro" => json!({"showInteractionModeToggle": false,
            "supportedRuntimeModes": modes(&["approval-required", "full-access"])}),
        "muse" => json!({"showInteractionModeToggle": false, "reportsContextWindow": true,
            "supportedRuntimeModes": modes(&["approval-required", "auto", "full-access"])}),
        "pi" => json!({"showInteractionModeToggle": false, "reportsContextWindow": true,
            "supportedRuntimeModes": modes(&["approval-required", "auto-accept-edits", "full-access"])}),
        "antigravity" => {
            json!({"showInteractionModeToggle": false, "supportsConversationRollback": true,
            "supportsTextGeneration": false,
            "supportedRuntimeModes": modes(&["approval-required", "auto-accept-edits", "full-access"])})
        }
        "acpRegistry" => json!({}),
        _ => json!({"showInteractionModeToggle": false}),
    };
    let Value::Object(object) = provider else {
        return;
    };
    if let Value::Object(fields) = fields {
        for (key, value) in fields {
            object.entry(key).or_insert(value);
        }
    }
    match driver {
        "fx" if object["models"].as_array().is_some_and(Vec::is_empty) => {
            let efforts = [
                ("auto", "Auto"),
                ("low", "Low"),
                ("medium", "Medium"),
                ("high", "High"),
                ("xhigh", "Extra High"),
                ("max", "Max"),
            ];
            let options: Vec<Value> = efforts
                .iter()
                .map(|(id, label)| {
                    let mut option = json!({"id": id, "label": label});
                    if *id == "medium" {
                        option["isDefault"] = json!(true);
                    }
                    option
                })
                .collect();
            object.insert(
                "models".into(),
                json!([{"slug": "default", "name": "Default", "isCustom": false, "isDefault": true,
                    "capabilities": {"optionDescriptors": [{"id": "effort", "label": "Effort",
                        "type": "select", "options": options}]}}]),
            );
        }
        "kiro" | "pi" if object["models"].as_array().is_some_and(Vec::is_empty) => {
            let name = if driver == "kiro" {
                "Kiro default"
            } else {
                "Pi default"
            };
            object.insert(
                "models".into(),
                json!([{"slug": "default", "name": name, "isCustom": false,
                    "capabilities": {"optionDescriptors": []}}]),
            );
        }
        _ => {}
    }
    if driver == "kiro"
        && object["slashCommands"]
            .as_array()
            .is_some_and(Vec::is_empty)
    {
        object.insert(
            "slashCommands".into(),
            json!([{"name": "compact", "description": "Summarize the conversation and reduce context usage"}]),
        );
    }
    if driver == "cursor" {
        object
            .entry("setup")
            .or_insert_with(|| json!({"canAuthenticate": true, "canInstall": false}));
        if let Some(Value::Object(auth)) = object.get_mut("auth") {
            auth.entry("canLogout").or_insert(json!(true));
        }
    }
    if driver == "opencode" && !object.contains_key("usageLimits") {
        object.insert(
            "usageLimits".into(),
            json!({"checkedAt": now_iso(), "windows": [], "needsUsageAccess": true}),
        );
    }
    if !matches!(driver, "codex" | "claudeAgent") {
        object
            .entry("continuation")
            .or_insert_with(|| json!({"groupKey": format!("{driver}:instance:{instance_id}")}));
    }
}

/// The key two instances share when one can resume the other's native threads
/// (`continuationIdentity.continuationKey`): one Codex or Claude home, else the instance itself.
pub fn continuation_group_key(driver: &str, instance_id: &str, config: &Value) -> String {
    let home_setting = str_field(config, "homePath")
        .map(str::trim)
        .filter(|path| !path.is_empty());
    match driver {
        "codex" => format!(
            "codex:home:{}",
            codex::expand_home(home_setting.unwrap_or("~/.codex"))
        ),
        "claudeAgent" => {
            let home = match home_setting {
                Some(path) => codex::expand_home(path),
                None => std::env::var("CLAUDE_CONFIG_DIR")
                    .ok()
                    .map(|dir| dir.trim().to_owned())
                    .filter(|dir| !dir.is_empty())
                    .unwrap_or_else(|| codex::expand_home("~/.claude")),
            };
            // Two instances reaching one home through a symlink share sessions.
            let home = std::fs::canonicalize(&home).map_or(home, |path| path.display().to_string());
            format!("claude:home:{home}")
        }
        _ => format!("{driver}:instance:{instance_id}"),
    }
}

/// What a driver's initial snapshot carries before any probe (`makePending*Provider`,
/// `buildInitial*ProviderSnapshot`), beyond the presentation.
pub fn apply_placeholder(provider: &mut Value, driver: &str, instance: Option<&Value>) {
    let config = instance.map_or(&Value::Null, |instance| &instance["config"]);
    stamp_setup(provider, driver, config);
    match driver {
        "codex" => {
            provider["continuation"] =
                json!({"groupKey": continuation_group_key(driver, "codex", config)});
        }
        "claudeAgent" => {
            provider["continuation"] =
                json!({"groupKey": continuation_group_key(driver, "claudeAgent", config)});
            if provider["models"].as_array().is_some_and(Vec::is_empty) {
                let mut models = claude_catalog_models(None);
                mark_legacy(driver, &mut models);
                provider["models"] = Value::Array(models);
            }
        }
        "cursor" => super::status_cursor::initial(provider, instance),
        "antigravity" => {
            provider["auth"]["type"] = json!("oauth-personal");
            provider["workspaceSnapshots"] = json!([]);
        }
        "fx" | "kiro" => {
            provider["versionAdvisory"] = json!({"status": "unknown", "currentVersion": null,
                "latestVersion": null, "updateCommand": null, "canUpdate": false,
                "canInstallVersion": false, "checkedAt": provider["checkedAt"], "message": null});
        }
        _ => {}
    }
}

/// The `setup` every snapshot of a driver with in-app install carries (`stampIdentity`): the
/// vendor installer fills only the default binary path.
fn stamp_setup(provider: &mut Value, driver: &str, config: &Value) {
    let binary = str_field(config, "binaryPath").unwrap_or_default().trim();
    let can_install = match driver {
        "codex" => binary.is_empty() || binary == "codex",
        "claudeAgent" => binary.is_empty() || binary == "claude",
        "antigravity" => binary.is_empty(),
        _ => return,
    };
    provider["setup"] = json!({"canAuthenticate": true, "canInstall": can_install});
}

/// Manifest models a provider marks legacy.
fn mark_legacy(driver: &str, models: &mut [Value]) {
    let legacy: Vec<&str> = manifest()["providers"][driver]["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|model| model["status"] == "legacy")
        .filter_map(|model| model["slug"].as_str())
        .collect();
    for model in models {
        if model["slug"]
            .as_str()
            .is_some_and(|slug| legacy.contains(&slug))
            && let Value::Object(object) = model
        {
            object.insert("isLegacy".into(), json!(true));
        }
    }
}

/// The last snapshot a probe wrote for an instance.
pub fn cached_snapshot(caches_dir: &Path, instance_id: &str) -> Option<Value> {
    std::fs::read_to_string(caches_dir.join(format!("{instance_id}.json")))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
}

/// `providerRuntimeMode`'s test: a provider that names no modes takes them all.
pub fn supports_runtime_mode(
    caches_dir: &Path,
    instance_id: &str,
    driver: &str,
    mode: &str,
) -> bool {
    let mut snapshot = cached_snapshot(caches_dir, instance_id).unwrap_or_else(|| json!({}));
    apply_presentation(&mut snapshot, instance_id, driver);
    snapshot["supportedRuntimeModes"]
        .as_array()
        .is_none_or(|modes| modes.is_empty() || modes.iter().any(|known| known == mode))
}

/// Drivers this server can run turns for.
fn runnable(driver: &str, config: &Value) -> bool {
    match driver {
        "codex" | "claudeAgent" => true,
        "acpRegistry" => str_field(config, "commandPath").is_some(),
        "fx" | "kiro" | "pi" | "muse" | "cursor" | "opencode" => true,
        _ => false,
    }
}

/// `ENRICHMENT_REFRESH_TIMEOUT`: how long a requested refresh waits for the version lookup
/// before it publishes the checked snapshot without it.
const ENRICHMENT_REFRESH_TIMEOUT: Duration = Duration::from_secs(25);

/// One instance's probe state (`ManagedServerProvider`): checks are serialised per instance, and
/// the version lookup runs after the check, outside that lock, so a slow package manager never
/// holds up the next check (a sign-in's re-probe, a settings change).
#[derive(Default)]
struct Instance {
    probing: tokio::sync::Mutex<()>,
    enrichment: std::sync::Mutex<Enrichment>,
    /// The newest enrichment generation that ended (published or superseded).
    done: watch::Sender<u64>,
    /// The last account-wide usage a running CLI reported; probes of that driver cannot fetch it.
    reported_usage: std::sync::Mutex<Option<UsageReport>>,
}

/// `ProviderUsageLimitsReport`: every window of the account, and its plan.
pub(super) struct UsageReport {
    pub checked_at: String,
    pub windows: Vec<Value>,
    pub plan: Option<String>,
}

impl UsageReport {
    fn apply(&self, snapshot: &mut Value) {
        snapshot["usageLimits"] = json!({"checkedAt": self.checked_at,
            "windows": sorted_windows(self.windows.clone())});
        match (&self.plan, snapshot["auth"].as_object_mut()) {
            (Some(plan), Some(auth)) => {
                auth.insert("label".into(), json!(plan));
            }
            (None, Some(auth)) => {
                auth.remove("label");
            }
            _ => {}
        }
    }
}

#[derive(Default)]
struct Enrichment {
    generation: u64,
    /// A checked snapshot a requested refresh holds back until its version lookup ends.
    pending: Option<Value>,
}

/// What the probes and the background version lookups share.
struct Shared {
    caches: std::path::PathBuf,
    round: watch::Sender<u64>,
    instances: std::sync::Mutex<HashMap<String, Arc<Instance>>>,
}

impl Shared {
    fn instance(&self, instance_id: &str) -> Arc<Instance> {
        super::lock(&self.instances)
            .entry(instance_id.to_owned())
            .or_default()
            .clone()
    }

    /// Publishes a probed snapshot, with the usage only a running CLI can report.
    fn publish_probe(&self, instance_id: &str, mut snapshot: Value) {
        if let Some(report) = &*super::lock(&self.instance(instance_id).reported_usage) {
            report.apply(&mut snapshot);
        }
        self.write(instance_id, &snapshot);
    }

    fn write(&self, instance_id: &str, snapshot: &Value) {
        if let Ok(text) = serde_json::to_string_pretty(snapshot) {
            let _ = std::fs::write(self.caches.join(format!("{instance_id}.json")), text);
        }
        self.round.send_modify(|round| *round += 1);
    }

    /// `publishEnrichedSnapshot`: the looked-up snapshot replaces the checked one unless a newer
    /// check started meanwhile.
    fn finish_enrichment(&self, instance_id: &str, generation: u64, enriched: &Value) {
        let instance = self.instance(instance_id);
        {
            let mut enrichment = super::lock(&instance.enrichment);
            if enrichment.generation == generation {
                enrichment.pending = None;
                self.publish_probe(instance_id, enriched.clone());
            }
        }
        instance
            .done
            .send_modify(|done| *done = (*done).max(generation));
    }

    /// `publishPendingSnapshot`: a held-back snapshot whose lookup is still running goes out.
    fn publish_pending(&self, instance_id: &str, generation: u64) {
        let instance = self.instance(instance_id);
        let mut enrichment = super::lock(&instance.enrichment);
        if enrichment.generation == generation
            && let Some(snapshot) = enrichment.pending.take()
        {
            self.publish_probe(instance_id, snapshot);
        }
    }
}

/// The provider statuses and a counter that moves whenever a probe round finishes.
pub struct Status {
    config: ServerConfig,
    shared: Arc<Shared>,
}

impl Status {
    pub fn new(config: ServerConfig) -> Arc<Self> {
        let shared = Arc::new(Shared {
            caches: config.caches_dir(),
            round: watch::channel(0).0,
            instances: std::sync::Mutex::default(),
        });
        Arc::new(Self { config, shared })
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.shared.round.subscribe()
    }

    /// `ManagedServerProvider.refreshUsage` after a turn hit a usage limit: only the instance's
    /// usage windows are read again (drivers with a usage probe of their own).
    pub async fn refresh_usage(&self, instance_id: &str) {
        let state = self.shared.instance(instance_id);
        let _probing = state.probing.lock().await;
        let caches = self.config.caches_dir();
        let Some(mut snapshot) = cached_snapshot(&caches, instance_id) else {
            return;
        };
        // `canRefreshUsage`.
        if snapshot["driver"] != "cursor"
            || snapshot["enabled"] != true
            || snapshot["installed"] != true
            || snapshot["auth"]["status"] == "unauthenticated"
        {
            return;
        }
        let instance = super::instance_entry(&self.config, instance_id);
        let key = super::cursor_auth::api_key(&self.config.secrets_dir(), instance_id, &instance);
        snapshot["usageLimits"] =
            super::status_cursor::usage_limits(&instance, key.as_deref()).await;
        self.shared.write(instance_id, &snapshot);
    }

    /// `applyUsageLimits`: usage windows an agent reported during a turn.
    pub fn apply_usage(&self, instance_id: &str, windows: Vec<Value>) {
        let state = self.shared.instance(instance_id);
        let _snapshot = super::lock(&state.enrichment);
        let Some(mut snapshot) = cached_snapshot(&self.config.caches_dir(), instance_id) else {
            return;
        };
        if let Some(usage) = usage_update(&snapshot["usageLimits"], windows) {
            snapshot["usageLimits"] = usage;
            self.shared.write(instance_id, &snapshot);
        }
    }

    /// The Muse driver's `onUsageLimits`: a complete report replaces the known windows.
    pub(super) fn report_usage(&self, instance_id: &str, report: UsageReport) {
        let state = self.shared.instance(instance_id);
        let _snapshot = super::lock(&state.enrichment);
        let mut latest = super::lock(&state.reported_usage);
        if latest
            .as_ref()
            .is_some_and(|latest| report.checked_at < latest.checked_at)
        {
            return;
        }
        if let Some(mut snapshot) = cached_snapshot(&self.config.caches_dir(), instance_id) {
            report.apply(&mut snapshot);
            self.shared.write(instance_id, &snapshot);
        }
        *latest = Some(report);
    }

    pub(super) fn claude_overage_model(&self, instance_id: &str) -> Option<String> {
        let snapshot = cached_snapshot(&self.config.caches_dir(), instance_id)?;
        super::claude_usage::overage_model(&snapshot["usageLimits"]).map(str::to_owned)
    }

    /// Republishes the provider list (an update state changed).
    pub fn publish(&self) {
        self.shared.round.send_modify(|round| *round += 1);
    }

    /// The provider list as clients see it.
    pub fn providers(&self) -> Vec<Value> {
        let settings = read_settings(&self.config.settings_path());
        server_config::read_providers(&self.config.caches_dir(), &settings)
    }

    /// Probes every instance, writes the caches and returns the provider list. Like every
    /// requested refresh, installer metadata resolves fresh.
    pub async fn refresh(&self) -> Vec<Value> {
        self.refresh_only(None).await
    }

    /// The startup probe round: installer metadata resolved within the hour is reused, and each
    /// checked snapshot is published before its version lookup ends.
    pub async fn refresh_initial(&self) -> Vec<Value> {
        self.probe(None, false).await
    }

    /// `refreshInstance`: probes one instance (all of them for `None`), waiting up to
    /// [`ENRICHMENT_REFRESH_TIMEOUT`] for its version lookup before publishing.
    pub async fn refresh_only(&self, only: Option<&str>) -> Vec<Value> {
        self.probe(only, true).await
    }

    /// `refuseBroken` (`ProviderAdapterRegistryV2`): why no session of this instance can open. The
    /// last probe may predate an update, so it looks again before refusing.
    pub(super) async fn refuse_broken(&self, instance_id: &str) -> Option<String> {
        let refused = |snapshot: &Value| {
            let driver = str_field(snapshot, "driver")?;
            let name = str_field(snapshot, "displayName").unwrap_or(driver);
            broken_version(driver, name, str_field(snapshot, "version")?)
        };
        let find = |providers: &[Value]| {
            providers
                .iter()
                .find(|snapshot| snapshot["instanceId"] == instance_id)
                .and_then(refused)
        };
        find(&self.providers())?;
        find(&self.refresh_only(Some(instance_id)).await)
    }

    /// A rebuilt instance's first check: published before its version lookup ends.
    pub async fn recheck(&self, instance_id: &str) {
        self.probe(Some(instance_id), false).await;
    }

    async fn probe(&self, only: Option<&str>, requested: bool) -> Vec<Value> {
        let settings = read_settings(&self.config.settings_path());
        let caches = self.config.caches_dir();
        let _ = std::fs::create_dir_all(&caches);
        let placeholders = server_config::read_providers(Path::new("/nonexistent"), &settings);
        let configured = {
            let mut hydrated = settings.clone();
            super::hydrate_settings(&self.config, &mut hydrated);
            match hydrated.remove("providerInstances") {
                Some(Value::Object(instances)) => instances,
                _ => Map::new(),
            }
        };
        let enable_checks = settings
            .get("enableProviderUpdateChecks")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let probes = placeholders
            .into_iter()
            .filter(|placeholder| only.is_none_or(|id| placeholder["instanceId"] == id))
            .map(|placeholder| {
                let instance_id = str_field(&placeholder, "instanceId")
                    .unwrap_or_default()
                    .to_owned();
                let instance = configured.get(&instance_id).cloned().unwrap_or(Value::Null);
                self.probe_one(placeholder, instance_id, instance, enable_checks, requested)
            });
        futures_util::future::join_all(probes).await;
        self.shared.round.send_modify(|round| *round += 1);
        server_config::read_providers(&caches, &settings)
    }

    async fn probe_one(
        &self,
        placeholder: Value,
        instance_id: String,
        instance: Value,
        enable_checks: bool,
        requested: bool,
    ) {
        let caches = self.config.caches_dir();
        // Claude's machine probe runs in the state dir (`checkClaudeProviderStatus(stateDir)`).
        let cwd = if placeholder["driver"] == "claudeAgent" {
            self.config.state_dir.clone()
        } else if placeholder["driver"] == "pi" {
            caches.join("pi-status-probe")
        } else {
            self.config.cwd.clone()
        };
        let state = self.shared.instance(&instance_id);
        let generation = {
            let _probing = state.probing.lock().await;
            // The snapshot this probe updates: the last one written, else the pending one.
            let previous = cached_snapshot(&caches, &instance_id)
                .filter(|cached| {
                    cached["driver"] == placeholder["driver"]
                        && cached["enabled"] == placeholder["enabled"]
                })
                .unwrap_or_else(|| placeholder.clone());
            let snapshot =
                probe_instance(placeholder, &instance, &cwd, &self.config.secrets_dir()).await;
            let driver = str_field(&snapshot, "driver")
                .unwrap_or_default()
                .to_owned();
            let mut snapshot = super::status_merge::merge(Some(&previous), snapshot);
            let enriches =
                snapshot["enabled"] == true && super::maintenance::package_managed(&driver);
            if enriches {
                keep_known_latest_version(&previous, &mut snapshot);
            }
            let generation = {
                let mut enrichment = super::lock(&state.enrichment);
                enrichment.generation += 1;
                enrichment.pending = None;
                if enriches && requested {
                    enrichment.pending = Some(snapshot.clone());
                } else {
                    self.shared.publish_probe(&instance_id, snapshot.clone());
                }
                enrichment.generation
            };
            if !enriches {
                state
                    .done
                    .send_modify(|done| *done = (*done).max(generation));
                return;
            }
            let shared = self.shared.clone();
            let id = instance_id.clone();
            let npm_cache = caches.join("npm");
            // Not cancelled by a newer check: a lookup in flight is shared through the
            // latest-version cache, and its answer is dropped if the generation moved on.
            // OpenCode resolves within the generation it runs (`openCodeUpdateFor`).
            let opencode_v2 = (driver == "opencode")
                .then(|| {
                    snapshot["installedVersion"]
                        .as_str()
                        .or(snapshot["version"].as_str())
                        .map(|version| !version.starts_with("1.") && !version.starts_with("0."))
                })
                .flatten();
            tokio::spawn(async move {
                let capabilities = super::maintenance::instance_capabilities(
                    &id,
                    &driver,
                    &instance,
                    &npm_cache,
                    opencode_v2,
                    requested,
                )
                .await;
                super::maintenance::enrich(&mut snapshot, &capabilities, enable_checks, true).await;
                // The latest version's compatibility follows the looked-up version.
                apply_compatibility(&mut snapshot, &driver);
                shared.finish_enrichment(&id, generation, &snapshot);
            });
            generation
        };
        if !requested {
            return;
        }
        // `awaitEnrichment`: a requested refresh shows the looked-up version when it comes in
        // time, else the checked snapshot as it is.
        let mut done = state.done.subscribe();
        let finished = tokio::time::timeout(
            ENRICHMENT_REFRESH_TIMEOUT,
            done.wait_for(|done| *done >= generation),
        )
        .await;
        if !matches!(finished, Ok(Ok(_))) {
            self.shared.publish_pending(&instance_id, generation);
        }
    }
}

/// `keepKnownLatestVersion`: a check cannot know the latest version, so until the lookup
/// answers again the last answer for the same installed version stays.
fn keep_known_latest_version(previous: &Value, probed: &mut Value) {
    let known = &previous["versionAdvisory"];
    let current = match probed.get("installedVersion") {
        Some(installed) => installed.clone(),
        None => probed["version"].clone(),
    };
    let has_latest = |advisory: &Value| {
        advisory["latestVersion"]
            .as_str()
            .is_some_and(|latest| !latest.is_empty())
    };
    if probed["enabled"] == true
        && probed["installed"] == true
        && has_latest(known)
        && !has_latest(&probed["versionAdvisory"])
        && known["currentVersion"] == current
    {
        probed["versionAdvisory"] = known.clone();
    }
}

async fn probe_instance(
    placeholder: Value,
    instance: &Value,
    cwd: &Path,
    secrets_dir: &Path,
) -> Value {
    let config = &instance["config"];
    let driver = str_field(&placeholder, "driver")
        .unwrap_or_default()
        .to_owned();
    let instance_id = str_field(&placeholder, "instanceId")
        .unwrap_or_default()
        .to_owned();
    let mut snapshot = placeholder;
    if snapshot["enabled"] != true {
        return snapshot;
    }
    let probed = tokio::time::timeout(PROBE_TIMEOUT, async {
        match driver.as_str() {
            "codex" => probe_codex(instance, cwd).await,
            "claudeAgent" => probe_claude(instance, cwd).await,
            "acpRegistry" if runnable(&driver, config) => probe_acp(instance, cwd).await,
            "fx" => super::status_flavors::probe_fx(instance, cwd).await,
            "kiro" => super::status_flavors::probe_kiro(instance, cwd).await,
            "pi" => super::status_pi::probe_pi(instance, cwd).await,
            "muse" => super::status_muse::probe_muse(instance, cwd).await,
            "cursor" => {
                super::status_cursor::probe_cursor(&instance_id, instance, secrets_dir).await
            }
            "opencode" => super::status_opencode::probe_opencode(&instance_id, instance, cwd).await,
            _ => probe_binary_only(&driver, config, cwd).await,
        }
    })
    .await;
    let fields = match probed {
        Ok(fields) => fields,
        Err(_) => json!({
            "installed": true,
            "status": "error",
            "auth": {"status": "unknown"},
            "message": format!("Timed out after {}s while checking provider status.", PROBE_TIMEOUT.as_secs()),
        }),
    };
    if let (Value::Object(snapshot), Value::Object(fields)) = (&mut snapshot, fields) {
        snapshot.remove("message");
        snapshot.extend(fields);
        snapshot.insert("checkedAt".into(), json!(now_iso()));
        snapshot.insert("instanceId".into(), json!(instance_id));
        snapshot.insert("driver".into(), json!(driver));
    }
    if let Some(models) = snapshot["models"].as_array_mut() {
        mark_legacy(&driver, models);
    }
    stamp_setup(&mut snapshot, &driver, config);
    apply_compatibility(&mut snapshot, &driver);
    snapshot
}

/// `parseCliVersionResult`: the first `x.y.z` in a version banner.
pub(super) fn parse_version(text: &str) -> Option<String> {
    text.split(|c: char| c.is_whitespace() || c == '(' || c == ')')
        .map(|token| token.trim_start_matches('v'))
        .find(|token| {
            let parts: Vec<&str> = token.split('.').collect();
            parts.len() >= 3
                && parts[..3]
                    .iter()
                    .all(|p| p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty())
        })
        .map(str::to_owned)
}

/// `providerProbeEnvironment`: a mise shim for a missing tool must not download it on every probe.
pub(super) const PROBE_ENV: (&str, &str) = ("MISE_OFFLINE", "1");

pub(super) async fn run_version(
    binary: &str,
    cwd: &Path,
    env: &[(String, String)],
) -> Result<(bool, Option<String>), std::io::Error> {
    let output = tokio::time::timeout(
        Duration::from_secs(20),
        Command::new(binary)
            .arg("--version")
            .current_dir(cwd)
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .env(PROBE_ENV.0, PROBE_ENV.1)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out"))??;
    let text = String::from_utf8_lossy(&output.stdout);
    Ok((output.status.success(), parse_version(&text)))
}

/// `parseSemverPrefix`: `major[.minor[.patch]]` with missing parts as zero.
fn version_triple(text: &str) -> Option<((u64, u64, u64), bool, bool)> {
    let mut parts = text.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().map(str::parse).transpose().ok()?;
    let patch = parts.next().map(str::parse).transpose().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((
        (major, minor.unwrap_or(0), patch.unwrap_or(0)),
        minor.is_some(),
        patch.is_some(),
    ))
}

/// `satisfiesSemverRange`: `||` groups of space-separated comparators.
fn in_range(version: &str, range: &str) -> bool {
    static VERSION: OnceLock<regex::Regex> = OnceLock::new();
    let pattern = VERSION.get_or_init(|| {
        regex::Regex::new(
            r"^(\d+)(?:\.(\d+))?(?:\.(\d+))?(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$",
        )
        .expect("version pattern")
    });
    let normalized = version.trim().trim_start_matches('v');
    let Some(captures) = pattern.captures(normalized) else {
        return false;
    };
    let number = |index: usize| {
        captures
            .get(index)
            .and_then(|m| m.as_str().parse::<u64>().ok())
            .unwrap_or(0)
    };
    let version = (number(1), number(2), number(3));
    range.split("||").any(|group| {
        let mut comparators: Vec<String> = Vec::new();
        let mut pending_op: Option<String> = None;
        for token in group.split_whitespace() {
            if ["^", ">=", ">", "<=", "<", "="].contains(&token) {
                pending_op = Some(token.to_owned());
                continue;
            }
            comparators.push(format!("{}{token}", pending_op.take().unwrap_or_default()));
        }
        if let Some(op) = pending_op {
            comparators.push(op);
        }
        !comparators.is_empty()
            && comparators.iter().all(|comparator| {
                let (op, rest) = ["^", ">=", "<=", ">", "<", "="]
                    .iter()
                    .find_map(|op| comparator.strip_prefix(op).map(|rest| (*op, rest)))
                    .unwrap_or(("=", comparator.as_str()));
                let Some((target, has_minor, has_patch)) =
                    version_triple(rest.trim().trim_start_matches('v'))
                else {
                    return false;
                };
                match op {
                    "^" => {
                        if version < target {
                            false
                        } else if target.0 > 0 || !has_minor {
                            version.0 == target.0
                        } else if target.1 > 0 || !has_patch {
                            version.0 == 0 && version.1 == target.1
                        } else {
                            version.0 == 0 && version.1 == 0 && version.2 == target.2
                        }
                    }
                    ">=" => version >= target,
                    ">" => version > target,
                    "<=" => version <= target,
                    "<" => version < target,
                    _ => version == target,
                }
            })
    })
}

/// `resolveProviderCompatibility` against the bundled manifest's policies for this release.
/// `brokenVersionDetail`: why a version the policy rates broken is refused.
pub(super) fn broken_version(driver: &str, name: &str, version: &str) -> Option<String> {
    let advisory = compatibility_advisory(driver, Some(version))?;
    if advisory["status"] != "broken" {
        return None;
    }
    let target = advisory["recommendedVersion"]
        .as_str()
        .or(advisory["recommendedRange"].as_str())
        .unwrap_or("a newer version");
    Some(format!(
        "{name} {version} does not work with this T3 Code release. Update {name} to {target}, then retry."
    ))
}

pub(super) fn compatibility_advisory(driver: &str, version: Option<&str>) -> Option<Value> {
    let policy = manifest()["compatibility"]
        .as_array()?
        .iter()
        .find(|entry| {
            entry["driver"] == driver
                && in_range(
                    codex::CLIENT_VERSION,
                    entry["t3CodeRange"].as_str().unwrap_or_default(),
                )
        })?;
    let unprefixed = version.map(|version| version.strip_prefix('v').unwrap_or(version));
    let stable = match (policy["versionPattern"].as_str(), unprefixed) {
        (Some(pattern), Some(text)) => regex::Regex::new(pattern)
            .ok()
            .and_then(|re| re.captures(text))
            .and_then(|captures| captures.get(1))
            .map(|m| m.as_str())
            .filter(|matched| !matched.is_empty())
            .or(Some(text)),
        (_, text) => text,
    };
    let plain = |text: &str| {
        let parts: Vec<&str> = text.split('.').collect();
        parts.len() == 3
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
    };
    let status = stable
        .filter(|stable| plain(stable))
        .and_then(|stable| {
            policy["ranges"]
                .as_array()?
                .iter()
                .find(|range| in_range(stable, range["range"].as_str().unwrap_or_default()))
                .and_then(|range| range["status"].as_str())
        })
        .unwrap_or("unknown");
    let message = match status {
        "broken" => {
            Some("This provider version is known to be incompatible with this T3 Code release.")
        }
        "unsupported" => {
            Some("This provider version is outside the supported range for this T3 Code release.")
        }
        "graceful" => {
            Some("This provider version has limited compatibility with this T3 Code release.")
        }
        _ => None,
    };
    let recommended_version = policy
        .get("recommendedVersion")
        .cloned()
        .unwrap_or(Value::Null);
    let recommended_range = policy
        .get("recommendedRange")
        .cloned()
        .unwrap_or(Value::Null);
    let recommendation = recommended_version.as_str().or(recommended_range.as_str());
    let message = match (message, recommendation) {
        (Some(message), Some(recommendation)) => json!(format!("{message} Use {recommendation}.")),
        (message, _) => json!(message),
    };
    Some(json!({
        "status": status,
        "message": message,
        "recommendedVersion": recommended_version,
        "recommendedRange": recommended_range,
    }))
}

/// `applyProviderCompatibility`: enabled, installed snapshots carry the advisory for their
/// version, and for the latest version when one is known.
fn apply_compatibility(snapshot: &mut Value, driver: &str) {
    let Value::Object(object) = snapshot else {
        return;
    };
    object.remove("compatibilityAdvisory");
    if object.get("enabled") != Some(&json!(true)) || object.get("installed") != Some(&json!(true))
    {
        return;
    }
    let version = object.get("version").and_then(Value::as_str);
    let Some(mut advisory) = compatibility_advisory(driver, version) else {
        return;
    };
    let latest = object
        .get("versionAdvisory")
        .and_then(|advisory| advisory["latestVersion"].as_str())
        .filter(|latest| !latest.is_empty());
    if let Some(latest) = latest.and_then(|latest| compatibility_advisory(driver, Some(latest))) {
        advisory["latestVersionStatus"] = latest["status"].clone();
    }
    object.insert("compatibilityAdvisory".into(), advisory);
}

/// Manifest models that need a newer CLI than the installed one.
fn update_required_models(driver: &str, adapter: &str, version: Option<&str>) -> Vec<Value> {
    let Some(version) = version else {
        return Vec::new();
    };
    manifest()["providers"][driver]["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|model| {
            let min = model["adapter"][adapter]["minVersion"].as_str()?;
            (!in_range(version, &format!(">={min}")))
                .then(|| json!({"slug": model["slug"], "name": model["name"], "minVersion": min}))
        })
        .collect()
}

// ---------------------------------------------------------------- Codex

const REASONING_LABELS: [(&str, &str); 8] = [
    ("none", "None"),
    ("minimal", "Minimal"),
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("xhigh", "Extra High"),
    ("max", "Max"),
    ("ultra", "Ultra"),
];

fn label_for(table: &[(&str, &str)], id: &str) -> String {
    table
        .iter()
        .find(|(key, _)| *key == id)
        .map_or_else(|| id.to_owned(), |(_, label)| (*label).to_owned())
}

/// `mapCodexModelCapabilities`.
pub fn codex_model_capabilities(model: &Value) -> Value {
    let slug = model["model"].as_str().unwrap_or_default();
    let default_effort = if slug.contains("astra") && slug.starts_with("gpt-6-astra") {
        Some("medium")
    } else {
        model["defaultReasoningEffort"].as_str()
    };
    let efforts: Vec<Value> = model["supportedReasoningEfforts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|effort| effort["reasoningEffort"].as_str())
        .map(|id| {
            let mut option = json!({"id": id, "label": label_for(&REASONING_LABELS, id)});
            if Some(id) == default_effort {
                option["isDefault"] = json!(true);
            }
            option
        })
        .collect();
    let mut descriptors = Vec::new();
    if !efforts.is_empty() {
        let mut descriptor = json!({"id": "reasoningEffort", "label": "Reasoning", "type": "select", "options": efforts});
        if let Some(default) = descriptor["options"]
            .as_array()
            .and_then(|o| o.iter().find(|o| o["isDefault"] == true))
            .map(|o| o["id"].clone())
        {
            descriptor["currentValue"] = default;
        }
        descriptors.push(descriptor);
    }
    let tiers: Vec<Value> = match model["serviceTiers"].as_array() {
        Some(tiers) if !tiers.is_empty() => tiers.clone(),
        _ => model["additionalSpeedTiers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|id| json!({"id": id, "name": if id == "fast" { "Fast" } else { id }, "description": ""}))
            .collect(),
    };
    if !tiers.is_empty() {
        let catalog_default = model["defaultServiceTier"]
            .as_str()
            .filter(|tier| tiers.iter().any(|t| t["id"] == *tier));
        let default = catalog_default.unwrap_or("default");
        let mut options = vec![json!({"id": "default", "label": "Standard"})];
        if default == "default" {
            options[0]["isDefault"] = json!(true);
        }
        for tier in &tiers {
            let id = tier["id"].as_str().unwrap_or_default();
            let mut option = json!({"id": id, "label": tier["name"]});
            let description = if id == "ultrafast" {
                "Even faster, more expensive"
            } else {
                tier["description"].as_str().unwrap_or_default()
            };
            if !description.is_empty() {
                option["description"] = json!(description);
            }
            if id == default {
                option["isDefault"] = json!(true);
            }
            options.push(option);
        }
        descriptors.push(
            json!({"id": "serviceTier", "label": "Service Tier", "type": "select",
            "options": options, "currentValue": default}),
        );
    }
    let programs: Vec<&str> = model["availableAccessPrograms"]["cyber"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !programs.is_empty() {
        let has_standard = programs.contains(&"standard");
        let default = if has_standard {
            "standard"
        } else {
            programs[0]
        };
        let mut list = programs.clone();
        if !has_standard {
            list.insert(0, "standard");
        }
        let labels = [
            ("standard", "Standard"),
            ("daybreakBlue", "Daybreak Blue"),
            ("daybreakRed", "Daybreak Red"),
        ];
        let options: Vec<Value> = list
            .iter()
            .map(|program| {
                let mut option = json!({"id": program, "label": label_for(&labels, program)});
                if *program == default {
                    option["isDefault"] = json!(true);
                }
                option
            })
            .collect();
        descriptors.push(json!({"id": "cyberAccessProgram", "label": "Cyber Access",
            "type": "select", "options": options, "currentValue": default}));
    }
    json!({"optionDescriptors": descriptors})
}

/// `codexPlanLabel`.
fn codex_plan_label(plan: Option<&str>) -> Option<&'static str> {
    Some(match plan? {
        "free" => "ChatGPT Free Subscription",
        "go" => "ChatGPT Go Subscription",
        "plus" => "ChatGPT Plus Subscription",
        "pro" => "ChatGPT Pro 200 Subscription",
        "prolite" => "ChatGPT Pro 100 Subscription",
        "promax" => "ChatGPT Pro 500 Subscription",
        "self_serve_business_prolite" => "ChatGPT Business Premium Subscription",
        "team" | "self_serve_business_usage_based" | "business" => "ChatGPT Business Subscription",
        "ent26" | "enterprise_cbp_automation" | "enterprise_cbp_usage_based" | "enterprise" => {
            "ChatGPT Enterprise Subscription"
        }
        "edu" | "edu_plus" | "edu_pro" => "ChatGPT Edu Subscription",
        "unknown" => "ChatGPT Subscription",
        _ => return None,
    })
}

/// `applyUsageLimitsUpdate`: reported windows over the known ones; `None` when nothing changed.
fn usage_update(previous: &Value, windows: Vec<Value>) -> Option<Value> {
    if previous["unavailable"]["reason"] == "unsupported" {
        return None;
    }
    let mut merged = previous["windows"].as_array().cloned().unwrap_or_default();
    let mut changed = previous.is_null();
    for mut window in windows {
        let known = merged.iter_mut().find(|known| known["id"] == window["id"]);
        let Some(known) = known else {
            merged.push(window);
            changed = true;
            continue;
        };
        for key in ["resetsAt", "windowDurationMins"] {
            if window.get(key).is_none()
                && let Some(value) = known.get(key)
            {
                window[key] = value.clone();
            }
        }
        if *known != window {
            *known = window;
            changed = true;
        }
    }
    if !changed {
        return None;
    }
    let mut usage = previous.clone();
    if usage.is_null() {
        usage = json!({"unavailable": {"reason": "probeFailed"}});
    }
    usage["checkedAt"] = json!(now_iso());
    usage["windows"] = Value::Array(sorted_windows(merged));
    Some(usage)
}

/// `sortWindows`.
pub(super) fn sorted_windows(mut windows: Vec<Value>) -> Vec<Value> {
    let rank = |window: &Value| match window["kind"].as_str() {
        Some("session") => 0,
        Some("weekly") => 1,
        Some("monthly") => 2,
        _ => 3,
    };
    windows.sort_by(|left, right| {
        (rank(left), left["id"].as_str()).cmp(&(rank(right), right["id"].as_str()))
    });
    windows
}

/// `codexResetCreditsToContract`.
fn codex_reset_credits(summary: &Value) -> Option<Value> {
    let count = summary["availableCount"].as_i64()?;
    let next = summary["credits"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|credit| credit["status"] == "available")
        .filter_map(|credit| credit["expiresAt"].as_i64())
        .min();
    let mut credits = json!({"availableCount": count.max(0)});
    if let Some(next) = next.filter(|next| *next > 0) {
        credits["nextExpiresAt"] = json!(crate::time::format_iso(next * 1000));
    }
    Some(credits)
}

async fn probe_codex(instance: &Value, cwd: &Path) -> Value {
    let mut launch = codex::launch(instance);
    launch
        .env
        .push((PROBE_ENV.0.to_owned(), PROBE_ENV.1.to_owned()));
    let spawned = AcpClient::spawn_with(&Spawn {
        command: &launch.binary,
        args: &launch.args,
        cwd,
        env: launch.env,
        env_remove: Vec::new(),
        jsonrpc_member: false,
        log_label: "codex probe",
    });
    let Ok((client, _inbound)) = spawned else {
        return json!({"installed": false, "version": null, "status": "error",
            "auth": {"status": "unknown"},
            "message": "Codex CLI (`codex`) was not found on PATH."});
    };
    let result = probe_codex_client(&client, cwd).await;
    client.shutdown(Duration::from_secs(5)).await;
    result
}

/// `CODEX_SLASH_COMMANDS`.
fn codex_slash_commands() -> Value {
    json!([
        {"name": "compact", "description": "Summarize the conversation and reduce context usage"},
        {"name": "goal", "description": "Set a goal Codex keeps working toward until it is done",
            "input": {"hint": "Objective, or pause, resume, clear"}},
        {"name": "feedback", "description": "Send this thread and Codex logs to OpenAI",
            "input": {"hint": "Describe the issue (optional)"}},
    ])
}

async fn probe_codex_client(client: &AcpClient, cwd: &Path) -> Value {
    let initialize = match client
        .request("initialize", codex::initialize_params(false))
        .await
    {
        Ok(initialize) => initialize,
        Err(error) => {
            return json!({"installed": true, "version": null, "status": "error",
                "auth": {"status": "unknown"},
                "message": format!("Codex app-server failed to start: {error}")});
        }
    };
    let _ = client.notify("initialized", Value::Null).await;
    let version = initialize["userAgent"]
        .as_str()
        .and_then(|agent| agent.split_once('/'))
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .map(str::to_owned);
    let account = match client.request("account/read", json!({})).await {
        Ok(account) => account,
        // `checkCodexProviderStatus`: a failed probe reports why, with the built-in commands.
        Err(error) => {
            let detail = match &error {
                super::acp::AcpError::Rpc { message, .. } => message.clone(),
                other => other.to_string(),
            };
            let mut fields = json!({"installed": true, "version": version, "status": "error",
                "auth": {"status": "unknown"},
                "message": format!("Codex app-server provider probe failed: {detail}."),
                "models": [], "skills": [], "slashCommands": codex_slash_commands()});
            let required = update_required_models("codex", "codex", version.as_deref());
            if !required.is_empty() {
                fields["updateRequiredModels"] = Value::Array(required);
            }
            return fields;
        }
    };
    let account_info = &account["account"];
    let authenticated = !account_info.is_null() || account["requiresOpenaiAuth"] == false;
    if !authenticated {
        // `probeCodexAppServerProvider` stops at a missing login, before any discovery.
        return json!({"installed": true, "version": version, "status": "error",
            "auth": {"status": "unauthenticated"},
            "message": "Codex is not signed in. Run `codex login`, then try again."});
    }
    let cwd_text = cwd.display().to_string();
    let (skills, models, config) = tokio::join!(
        client.request("skills/list", json!({"cwds": [cwd_text]})),
        async {
            let mut models = Vec::new();
            let mut cursor: Option<String> = None;
            loop {
                let params = cursor
                    .as_ref()
                    .map_or_else(|| json!({}), |c| json!({"cursor": c}));
                let Ok(page) = client.request("model/list", params).await else {
                    break;
                };
                models.extend(page["data"].as_array().cloned().unwrap_or_default());
                cursor = page["nextCursor"].as_str().map(str::to_owned);
                if cursor.is_none() {
                    break;
                }
            }
            models
        },
        client.request("config/read", json!({"includeLayers": false})),
    );
    // Only a confirmed native route reads the login's quota (`codexRoutesSpendNativeQuota`); an
    // unread config confirms nothing.
    let native_usage =
        config.is_ok() && account["requiresOpenaiAuth"] == true && account_info["type"] != "apiKey";
    let config = config.map(|c| c["config"].clone()).unwrap_or(Value::Null);
    let rate_limits = if native_usage && account_info["type"] == "chatgpt" {
        client
            .request("account/rateLimits/read", Value::Null)
            .await
            .ok()
    } else {
        None
    };
    let mut fields = Map::new();
    fields.insert("installed".into(), json!(true));
    fields.insert("version".into(), json!(version));
    let compat = compatibility_advisory("codex", version.as_deref());
    let mut auth = json!({"status": "authenticated"});
    match account_info["type"].as_str() {
        Some("chatgpt") => {
            auth["type"] = json!("chatgpt");
            let usage_plan = rate_limits
                .as_ref()
                .and_then(|r| r["rateLimits"]["planType"].as_str())
                .filter(|plan| *plan != "unknown");
            if let Some(label) =
                codex_plan_label(usage_plan).or(codex_plan_label(account_info["planType"].as_str()))
            {
                auth["label"] = json!(label);
            }
            if let Some(email) = account_info["email"].as_str() {
                auth["email"] = json!(email);
            }
            if let Some(workspace) = account["workspaceRouting"]["chatgptAccountId"].as_str() {
                auth["workspaceId"] = json!(workspace);
            }
        }
        Some("apiKey") => {
            auth["type"] = json!("apiKey");
            auth["label"] = json!("OpenAI API Key");
        }
        Some("amazonBedrock") => {
            auth["type"] = json!("amazonBedrock");
            auth["label"] = json!("Amazon Bedrock");
        }
        _ => {}
    }
    let mut model_list: Vec<Value> = models
        .iter()
        .map(|model| {
            let mut entry =
                json!({"slug": model["model"], "name": model["displayName"], "isCustom": false});
            if model["isDefault"] == true {
                entry["isDefault"] = json!(true);
            }
            if model["inputModalities"]
                .as_array()
                .is_some_and(|m| m.iter().any(|m| m == "audio"))
            {
                entry["supportsAudioInput"] = json!(true);
            }
            entry["capabilities"] = codex_model_capabilities(model);
            entry
        })
        .collect();
    // The configured service tier is each model's default (`applyConfiguredCodexServiceTier`).
    if let Some(tier) = config["service_tier"].as_str() {
        for model in &mut model_list {
            if let Some(descriptor) = model["capabilities"]["optionDescriptors"]
                .as_array_mut()
                .and_then(|d| d.iter_mut().find(|d| d["id"] == "serviceTier"))
            {
                let pick = descriptor["options"].as_array().and_then(|options| {
                    options
                        .iter()
                        .find(|o| o["id"] == tier || (tier == "fast" && o["id"] == "priority"))
                        .map(|o| o["id"].clone())
                });
                if let Some(pick) = pick {
                    descriptor["currentValue"] = pick.clone();
                    for option in descriptor["options"].as_array_mut().into_iter().flatten() {
                        if let Value::Object(option) = option {
                            option.remove("isDefault");
                            if option.get("id") == Some(&pick) {
                                option.insert("isDefault".into(), json!(true));
                            }
                        }
                    }
                }
            }
        }
    }
    let skill_entries = skills.ok().map(|response| {
        let data = response["data"].as_array().cloned().unwrap_or_default();
        let matching = data.iter().find(|entry| entry["cwd"] == cwd_text);
        let list: Vec<Value> = match matching {
            Some(entry) => entry["skills"].as_array().cloned().unwrap_or_default(),
            None => data
                .iter()
                .flat_map(|entry| entry["skills"].as_array().cloned().unwrap_or_default())
                .collect(),
        };
        list.iter()
            .map(|skill| {
                let mut entry = json!({"name": skill["name"], "path": skill["path"], "enabled": skill["enabled"]});
                if let Some(d) = skill["description"].as_str().filter(|d| !d.is_empty()) {
                    entry["description"] = json!(d);
                }
                if let Some(scope) = skill["scope"].as_str() {
                    entry["scope"] = json!(scope);
                }
                if let Some(name) = skill["interface"]["displayName"].as_str() {
                    entry["displayName"] = json!(name);
                }
                if let Some(short) = skill["shortDescription"]
                    .as_str()
                    .or(skill["interface"]["shortDescription"].as_str())
                {
                    entry["shortDescription"] = json!(short);
                }
                entry
            })
            .collect::<Vec<_>>()
    });
    fields.insert("status".into(), json!("ready"));
    fields.insert("auth".into(), auth);
    fields.insert(
        "setup".into(),
        json!({"canAuthenticate": true, "canInstall": false}),
    );
    fields.insert("models".into(), Value::Array(model_list));
    fields.insert("slashCommands".into(), codex_slash_commands());
    fields.insert("skills".into(), json!(skill_entries.unwrap_or_default()));
    if let Some(limits) = rate_limits {
        let by_id = &limits["rateLimitsByLimitId"]["codex"];
        let snapshot = if by_id.is_null() {
            &limits["rateLimits"]
        } else {
            by_id
        };
        let windows = sorted_windows(super::codex_failure::usage_windows(snapshot));
        let mut usage = json!({"checkedAt": now_iso(), "windows": windows});
        if let Some(credits) = codex_reset_credits(&limits["rateLimitResetCredits"]) {
            usage["resetCredits"] = credits;
        }
        fields.insert("usageLimits".into(), usage);
    }
    let required = update_required_models("codex", "codex", version.as_deref());
    if !required.is_empty() {
        fields.insert("updateRequiredModels".into(), Value::Array(required));
    }
    let home = initialize["codexHome"].as_str().unwrap_or("~/.codex");
    fields.insert(
        "continuation".into(),
        json!({"groupKey": format!("codex:home:{home}")}),
    );
    if let Some(compat) = compat {
        fields.insert("compatibilityAdvisory".into(), compat);
    }
    Value::Object(fields)
}

// ---------------------------------------------------------------- Claude

/// `withUltracodeToggle`: Ultracode is its own switch, not a reasoning level.
fn with_ultracode_toggle(capabilities: &Value) -> Value {
    let mut descriptors = Vec::new();
    for descriptor in capabilities["optionDescriptors"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if descriptor["id"] == "effort"
            && descriptor["options"]
                .as_array()
                .is_some_and(|options| options.iter().any(|o| o["id"] == "ultracode"))
        {
            let mut effort = descriptor.clone();
            if let Some(options) = effort["options"].as_array_mut() {
                options.retain(|o| o["id"] != "ultracode");
            }
            descriptors.push(effort);
            descriptors.push(json!({"id": "ultracode", "label": "Ultracode", "type": "boolean"}));
        } else {
            descriptors.push(descriptor.clone());
        }
    }
    json!({"optionDescriptors": descriptors})
}

/// The bundled Claude catalog models the installed CLI can run.
pub fn claude_catalog_models(version: Option<&str>) -> Vec<Value> {
    let provider = &manifest()["providers"]["claudeAgent"];
    let default = provider["defaults"]["chat"].as_str().unwrap_or_default();
    provider["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|model| {
            match (
                version,
                model["adapter"]["claudeCode"]["minVersion"].as_str(),
            ) {
                (Some(version), Some(min)) => in_range(version, &format!(">={min}")),
                _ => true,
            }
        })
        .map(|model| {
            let profile = model["profile"].as_str().unwrap_or_default();
            let capabilities = &provider["profiles"][profile]["capabilities"];
            let mut entry = json!({"slug": model["slug"], "name": model["name"]});
            if let Some(aliases) = model.get("aliases") {
                entry["aliases"] = aliases.clone();
            }
            entry["isCustom"] = json!(false);
            if model["slug"] == default {
                entry["isDefault"] = json!(true);
            }
            entry["capabilities"] = if capabilities.is_null() {
                json!({"optionDescriptors": []})
            } else {
                with_ultracode_toggle(capabilities)
            };
            entry
        })
        .collect()
}

fn claude_catalog_entry(model: &str) -> Option<(&'static Value, &'static Value)> {
    let provider = &manifest()["providers"]["claudeAgent"];
    let entry = provider["models"].as_array()?.iter().find(|m| {
        m["slug"] == model
            || m["aliases"]
                .as_array()
                .is_some_and(|a| a.iter().any(|x| x == model))
    })?;
    Some((entry, &provider["profiles"][entry["profile"].as_str()?]))
}

pub fn claude_in_catalog(model: &str) -> bool {
    claude_catalog_entry(model).is_some()
}

/// `resolveClaudeCatalogModel(...).model.slug`: exact slugs first, then aliases ignoring case.
pub fn claude_model_slug(model: &str) -> Option<String> {
    let value = model.trim();
    if value.is_empty() {
        return None;
    }
    let models = manifest()["providers"]["claudeAgent"]["models"].as_array()?;
    models
        .iter()
        .find(|m| m["slug"] == value)
        .or_else(|| {
            models.iter().find(|m| {
                m["aliases"].as_array().is_some_and(|aliases| {
                    aliases
                        .iter()
                        .filter_map(Value::as_str)
                        .any(|alias| alias.eq_ignore_ascii_case(value))
                })
            })
        })
        .and_then(|m| m["slug"].as_str())
        .map(str::to_owned)
}

/// Whether the model's select option `id` offers `value` (`claudeSubagentModelSelection`).
pub fn claude_offers_option(model: &str, id: &str, value: &str) -> bool {
    let Some((_, profile)) = claude_catalog_entry(model) else {
        return false;
    };
    profile["capabilities"]["optionDescriptors"]
        .as_array()
        .and_then(|descriptors| descriptors.iter().find(|d| d["id"] == id))
        .filter(|descriptor| descriptor["type"] == "select")
        .and_then(|descriptor| descriptor["options"].as_array())
        .is_some_and(|options| options.iter().any(|option| option["id"] == value))
}

/// A select option's current value: the selection when the model offers it, else its default.
fn claude_option_value(profile: &Value, id: &str, options: &Value) -> Option<String> {
    let descriptor = profile["capabilities"]["optionDescriptors"]
        .as_array()?
        .iter()
        .find(|d| d["id"] == id)?;
    let choices = descriptor["options"].as_array()?;
    let selected = options
        .as_array()
        .and_then(|list| list.iter().find(|o| o["id"] == id))
        .and_then(|o| o["value"].as_str())
        .filter(|value| choices.iter().any(|c| c["id"] == *value));
    selected
        .or_else(|| {
            choices
                .iter()
                .find(|c| c["isDefault"] == true)
                .and_then(|c| c["id"].as_str())
        })
        .map(str::to_owned)
}

/// `resolveClaudeCatalogContextWindowTokens`: the fixed window, else the selected window's size.
pub fn claude_context_window(model: &str, options: &Value) -> Option<i64> {
    let (_, profile) = claude_catalog_entry(model)?;
    let runtime = &profile["adapter"]["claudeCode"];
    if let Some(fixed) = runtime["fixedContextWindowTokens"].as_i64() {
        return Some(fixed);
    }
    let window = claude_option_value(profile, "contextWindow", options)?;
    runtime["contextWindowTokens"][window.as_str()].as_i64()
}

/// `resolveClaudeCatalogEffort` then `normalizeClaudeCatalogEffort`: the effort Claude Code is
/// launched with (the catalog's `effortMap` renames or drops some levels).
pub fn claude_effort(model: &str, options: &Value) -> Option<String> {
    let raw = options
        .as_array()
        .and_then(|list| list.iter().find(|o| o["id"] == "effort"))
        .and_then(|o| o["value"].as_str());
    let Some((_, profile)) = claude_catalog_entry(model) else {
        return raw
            .map(str::trim)
            .filter(|e| ["low", "medium", "high", "xhigh", "max"].contains(e))
            .map(str::to_owned);
    };
    let effort = claude_option_value(profile, "effort", options)?;
    match profile["adapter"]["claudeCode"]["effortMap"].get(&effort) {
        Some(mapped) => mapped.as_str().map(str::to_owned),
        None => Some(effort),
    }
}

/// `compileClaudeModelSelection(...).settings`: the selection's switches as Claude settings.
pub fn claude_selection_settings(model: &str, options: &Value) -> Map<String, Value> {
    let selected = |id: &str| {
        options
            .as_array()
            .and_then(|list| list.iter().find(|o| o["id"] == id))
            .map(|o| o["value"].clone())
    };
    let entry = claude_catalog_entry(model);
    let descriptor = |id: &str| {
        entry.and_then(|(_, profile)| {
            profile["capabilities"]["optionDescriptors"]
                .as_array()?
                .iter()
                .find(|d| d["id"] == id && d["type"] == "boolean")
        })
    };
    let mut settings = Map::new();
    if (entry.is_none() || descriptor("thinking").is_some())
        && let Some(thinking) = selected("thinking").filter(Value::is_boolean)
    {
        settings.insert("alwaysThinkingEnabled".into(), thinking);
    }
    if descriptor("fastMode").is_some() {
        let fast = selected("fastMode").filter(Value::is_boolean);
        settings.insert("fastMode".into(), fast.unwrap_or(Value::Bool(false)));
    }
    if let Some(descriptor) = descriptor("ultracode") {
        let raw = if selected("effort").is_some_and(|effort| effort == "ultracode") {
            selected("ultracode").or(Some(Value::Bool(true)))
        } else {
            selected("ultracode")
        };
        let ultracode = raw.unwrap_or_else(|| descriptor["currentValue"].clone());
        if ultracode.is_boolean() {
            settings.insert("ultracode".into(), ultracode);
        }
    }
    settings
}

/// `claudeLiveSelectionFlagSettings(compileClaudeModelSelection(...))`: what
/// `apply_flag_settings` carries for a live selection change.
pub fn claude_flag_settings(model: &str, options: &Value) -> Value {
    let selection = claude_selection_settings(model, options);
    let switch = |id: &str| selection.get(id).cloned().unwrap_or(Value::Null);
    let mut settings = Map::new();
    if let Some(effort) = claude_effort(model, options) {
        settings.insert("effortLevel".into(), Value::String(effort));
    }
    settings.insert("fastMode".into(), switch("fastMode"));
    settings.insert("ultracode".into(), switch("ultracode"));
    Value::Object(settings)
}

/// `resolveClaudeCatalogApiModelId`: the canonical slug plus any option suffix (`[1m]`).
pub fn claude_api_model(model: &str, options: &Value) -> String {
    let Some((entry, profile)) = claude_catalog_entry(model) else {
        return model.to_owned();
    };
    let slug = entry["slug"].as_str().unwrap_or(model);
    if let Some(suffixes) = profile["adapter"]["claudeCode"]["modelSuffixes"].as_object() {
        for (option, values) in suffixes {
            if let Some(suffix) = claude_option_value(profile, option, options)
                .and_then(|value| values[value.as_str()].as_str().map(str::to_owned))
            {
                return format!("{slug}{suffix}");
            }
        }
    }
    slug.to_owned()
}

const CLAUDE_EFFORT_LABELS: [(&str, &str); 5] = [
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("xhigh", "Extra High"),
    ("max", "Max"),
];

/// `claudeReportedModels`: models the CLI lists that the catalog does not.
fn claude_reported_models(catalog: &[Value], reported: &[Value]) -> Vec<Value> {
    let strip = |id: &str| id.trim_end_matches("[1m]").to_lowercase();
    let mut known: std::collections::HashSet<String> = catalog
        .iter()
        .flat_map(|model| {
            let mut ids = vec![model["slug"].as_str().unwrap_or_default().to_owned()];
            ids.extend(
                model["aliases"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|a| a.as_str().map(str::to_owned)),
            );
            ids
        })
        .map(|id| strip(&id))
        .collect();
    let mut models = Vec::new();
    for info in reported {
        let slug = info["value"].as_str().unwrap_or_default().trim();
        if slug.is_empty() || slug == "default" {
            continue;
        }
        let ids: Vec<String> = [Some(slug), info["resolvedModel"].as_str()]
            .into_iter()
            .flatten()
            .map(strip)
            .filter(|id| !id.is_empty())
            .collect();
        if ids.iter().any(|id| known.contains(id)) {
            continue;
        }
        known.extend(ids);
        let efforts: Vec<&str> = if info["supportsEffort"] == true {
            info["supportedEffortLevels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect()
        } else {
            Vec::new()
        };
        let descriptors = if efforts.is_empty() {
            json!([])
        } else {
            let mut options = vec![json!({"id": "default", "label": "Default", "isDefault": true})];
            options.extend(
                efforts
                    .iter()
                    .map(|id| json!({"id": id, "label": label_for(&CLAUDE_EFFORT_LABELS, id)})),
            );
            json!([{"id": "effort", "label": "Reasoning", "type": "select", "options": options}])
        };
        let name = info["displayName"]
            .as_str()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .unwrap_or(slug);
        models.push(json!({"slug": slug, "name": name, "isCustom": false,
            "capabilities": {"optionDescriptors": descriptors}}));
    }
    models
}

async fn probe_claude(instance: &Value, cwd: &Path) -> Value {
    let launch = claude::launch_base(instance);
    // `mergeClaudeProcessEnvironment`: every Claude process carries T3's entrypoint unless the
    // user's Claude settings name another (already in `launch.env`, which wins).
    let mut version_env = vec![("CLAUDE_CODE_ENTRYPOINT".to_owned(), "t3-code".to_owned())];
    version_env.extend(launch.env.iter().cloned());
    let version = match run_version(&launch.binary, cwd, &version_env).await {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return json!({"installed": false, "version": null, "status": "error",
                "auth": {"status": "unknown"},
                "models": claude_catalog_models(None),
                "message": "Claude Agent CLI (`claude`) was not found on PATH."});
        }
        Err(_) => {
            return json!({"installed": true, "version": null, "status": "error",
                "auth": {"status": "unknown"},
                "message": "Failed to execute Claude Agent CLI health check."});
        }
        Ok((false, version)) => {
            return json!({"installed": true, "version": version, "status": "error",
                "auth": {"status": "unknown"},
                "message": "Claude Agent CLI is installed but failed to run."});
        }
        Ok((true, version)) => version,
    };
    let catalog = claude_catalog_models(version.as_deref());
    let mut fields = Map::new();
    fields.insert("installed".into(), json!(true));
    fields.insert("version".into(), json!(version));
    fields.insert(
        "setup".into(),
        json!({"canAuthenticate": true, "canInstall": false}),
    );
    let home = launch
        .env
        .iter()
        .find(|(k, _)| k == "CLAUDE_CONFIG_DIR")
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| codex::expand_home("~/.claude"));
    fields.insert(
        "continuation".into(),
        json!({"groupKey": format!("claude:home:{home}")}),
    );
    if let Some(compat) = compatibility_advisory("claudeAgent", version.as_deref()) {
        fields.insert("compatibilityAdvisory".into(), compat);
    }
    let compact = json!({"name": "compact", "description": "Summarize the conversation and reduce context usage"});
    let required = claude_update_required_models(version.as_deref());
    if !required.is_empty() {
        fields.insert("updateRequiredModels".into(), Value::Array(required));
    }
    // The capabilities probe: a stream-json process that only answers control requests.
    let mut args = claude::stream_json_args();
    args.extend([
        "--setting-sources=user,project,local".to_owned(),
        "--strict-mcp-config".to_owned(),
        "--no-session-persistence".to_owned(),
        "--settings".to_owned(),
        r#"{"disableAllHooks":true}"#.to_owned(),
    ]);
    let mut probe_env = launch.env.clone();
    probe_env.push((PROBE_ENV.0.to_owned(), PROBE_ENV.1.to_owned()));
    // claude.ai MCP servers are discovered outside filesystem config.
    probe_env.push(("ENABLE_CLAUDEAI_MCP_SERVERS".to_owned(), "false".to_owned()));
    probe_env.push(("CLAUDE_CODE_AUTO_CONNECT_IDE".to_owned(), "0".to_owned()));
    probe_env.push((
        "CLAUDE_CODE_IDE_SKIP_AUTO_INSTALL".to_owned(),
        "1".to_owned(),
    ));
    probe_env.push((
        "CLAUDE_AGENT_SDK_VERSION".to_owned(),
        claude::AGENT_SDK_VERSION.to_owned(),
    ));
    probe_env.push((
        "CLAUDE_CODE_SDK_READS_SESSION_STATE".to_owned(),
        "1".to_owned(),
    ));
    let probe = async {
        let (client, _inbound) = StreamJsonClient::spawn(&launch.binary, &args, cwd, &probe_env)?;
        let initialize = client
            .control(json!({"subtype": "initialize", "systemPrompt": [""]}))
            .await;
        let usage = client
            .control(json!({"subtype": "get_usage", "skip_behaviors": true}))
            .await;
        let settings = client.control(json!({"subtype": "get_settings"})).await;
        client.close().await;
        Ok::<_, super::stream_json::StreamError>((initialize?, usage.ok(), settings.ok()))
    };
    let Ok((initialize, usage, settings)) = probe.await else {
        fields.insert("status".into(), json!("warning"));
        fields.insert("auth".into(), json!({"status": "unknown"}));
        fields.insert("models".into(), Value::Array(catalog));
        fields.insert("slashCommands".into(), json!([compact]));
        fields.insert(
            "message".into(),
            json!("Claude Agent CLI failed while checking account status."),
        );
        return Value::Object(fields);
    };
    let reported = initialize["models"].as_array().cloned().unwrap_or_default();
    let mut models = catalog.clone();
    models.extend(claude_reported_models(&catalog, &reported));
    // `parseClaudeInitializationCommands` + `dedupeSlashCommands`: names match case-blind, and
    // a later duplicate fills a description or hint the first lacked.
    let mut commands = vec![compact];
    for command in initialize["commands"].as_array().into_iter().flatten() {
        let trimmed = |key: &str| {
            command[key]
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
        };
        let Some(name) = trimmed("name") else {
            continue;
        };
        let mut entry = json!({"name": name});
        if let Some(description) = trimmed("description") {
            entry["description"] = json!(description);
        }
        if let Some(hint) = trimmed("argumentHint") {
            entry["input"] = json!({"hint": hint});
        }
        let key = name.to_lowercase();
        match commands
            .iter_mut()
            .find(|c| c["name"].as_str().is_some_and(|n| n.to_lowercase() == key))
        {
            Some(existing) => {
                if existing["description"].is_null() && !entry["description"].is_null() {
                    existing["description"] = entry["description"].clone();
                }
                if existing["input"]["hint"].is_null() && !entry["input"].is_null() {
                    existing["input"] = entry["input"].clone();
                }
            }
            None => commands.push(entry),
        }
    }
    let account = &initialize["account"];
    let base_url = settings
        .as_ref()
        .and_then(|s| s["effective"]["env"]["ANTHROPIC_BASE_URL"].as_str())
        .map(str::to_owned)
        .or_else(|| std::env::var("ANTHROPIC_BASE_URL").ok());
    let endpoint = base_url
        .as_deref()
        .and_then(|url| url::Url::parse(url.trim()).ok())
        .filter(|url| {
            !url.host_str()
                .is_some_and(|host| host == "api.anthropic.com" || host.ends_with(".anthropic.com"))
        })
        .map(|url| url.origin().ascii_serialization());
    let token_source = account["tokenSource"].as_str();
    let api_key_source = account["apiKeySource"].as_str();
    let api_provider = account["apiProvider"].as_str();
    let subscription = account["subscriptionType"]
        .as_str()
        .or(usage.as_ref().and_then(|u| u["subscription_type"].as_str()));
    let email = account["email"].as_str();
    let has_key = api_key_source.is_some_and(|s| s != "none");
    let authenticated = api_provider.is_some_and(|p| p != "firstParty")
        || token_source != Some("none")
        || has_key
        || email.is_some()
        || subscription.is_some();
    if endpoint.is_none() && !authenticated {
        fields.insert("status".into(), json!("error"));
        fields.insert("auth".into(), json!({"status": "unauthenticated"}));
        fields.insert("models".into(), Value::Array(models));
        fields.insert("slashCommands".into(), Value::Array(commands));
        fields.insert("message".into(), json!("Claude Code is not signed in. Sign in to Claude Code in this provider's settings, or run `claude auth login`, then try again."));
        return Value::Object(fields);
    }
    let mut auth = json!({"status": "authenticated"});
    if let Some(email) = email {
        auth["email"] = json!(email);
    }
    if api_provider == Some("bedrock") {
        auth["type"] = json!("bedrock");
        auth["label"] = json!("Amazon Bedrock");
    } else if let Some(endpoint) = &endpoint {
        auth["type"] = json!("customEndpoint");
        auth["label"] = json!("Custom API endpoint");
        auth["endpoint"] = json!(endpoint);
    } else if has_key || matches!(token_source, Some("apiKey" | "ANTHROPIC_API_KEY")) {
        auth["type"] = json!("apiKey");
        auth["label"] = json!("Claude API Key");
    } else if let Some(subscription) = subscription {
        auth["type"] = json!(subscription);
        auth["label"] = json!(format!("Claude {} Subscription", title_case(subscription)));
    }
    let usage_limits = super::claude_usage::limits(usage.as_ref());
    fields.insert("status".into(), json!("ready"));
    fields.insert("auth".into(), auth);
    if let Some(message) = claude_upgrade_message(version.as_deref()) {
        fields.insert("message".into(), json!(message));
    }
    // Claude Code lists gateway models only while its gateway cache holds this base URL.
    if models.len() == catalog.len() {
        fields.insert("modelsIncomplete".into(), json!(true));
    }
    fields.insert("models".into(), Value::Array(models));
    fields.insert("slashCommands".into(), Value::Array(commands));
    fields.insert("usageLimits".into(), usage_limits);
    Value::Object(fields)
}

/// `resolveClaudeUpdateRequiredModels`: current models the installed CLI is too old for.
fn claude_update_required_models(version: Option<&str>) -> Vec<Value> {
    let Some(version) = version else {
        return Vec::new();
    };
    manifest()["providers"]["claudeAgent"]["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|model| model["status"] != "legacy")
        .filter_map(|model| {
            let min = model["adapter"]["claudeCode"]["minVersion"].as_str()?;
            if in_range(version, &format!(">={min}")) {
                return None;
            }
            let mut entry = json!({"slug": model["slug"], "name": model["name"]});
            if let Some(badge) = model.get("badge") {
                entry["badge"] = badge.clone();
            }
            entry["minVersion"] = json!(min);
            Some(entry)
        })
        .collect()
}

/// `formatClaudeVersionUpgradeMessage` without an install channel: the model with the lowest
/// minimum version the CLI is too old for.
fn claude_upgrade_message(version: Option<&str>) -> Option<String> {
    let parse = |text: &str| -> Option<(u64, u64, u64)> {
        let mut parts = text.split('.').map(|p| p.parse::<u64>().ok());
        Some((parts.next()??, parts.next()??, parts.next()??))
    };
    let (model, min) = manifest()["providers"]["claudeAgent"]["models"]
        .as_array()?
        .iter()
        .filter_map(|model| {
            let min = model["adapter"]["claudeCode"]["minVersion"].as_str()?;
            let too_old = version.is_none_or(|version| !in_range(version, &format!(">={min}")));
            too_old.then_some((model, min))
        })
        .min_by_key(|(_, min)| parse(min))?;
    let label = version.map_or("the installed version".to_owned(), |v| format!("v{v}"));
    Some(format!(
        "Claude Code {label} is too old for {}. Upgrade to v{min} or newer to access it.",
        model["name"].as_str().unwrap_or_default()
    ))
}

fn title_case(value: &str) -> String {
    value
        .split(|c: char| c.is_whitespace() || c == '_' || c == '-')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let mut chars = p.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase()
            })
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------- ACP and the rest

/// The probes' `clientCapabilities` (`AcpRegistryProviderAuth`, `probeAcpRegistryConfiguration`).
fn acp_probe_initialize(client_name: &str) -> Value {
    super::acp_flavor::initialize_params(
        json!({
            "fs": {"readTextFile": false, "writeTextFile": false},
            "terminal": false,
            "session": {"notices": {}, "compaction": {}},
            "auth": {"terminal": true},
            "elicitation": {"url": {}},
        }),
        json!({"name": client_name, "version": "0.0.0"}),
    )
}

/// `modelsFromDiscovery` for an agent's `models` state ("Default" when it lists none).
fn acp_discovered_models(setup: &Value) -> Vec<Value> {
    let current = setup["models"]["currentModelId"].as_str();
    let models: Vec<Value> = setup["models"]["availableModels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|model| {
            let slug = model["modelId"].as_str()?;
            let mut entry = json!({"slug": slug, "name": model["name"].as_str().unwrap_or(slug),
                "isCustom": false});
            if Some(slug) == current {
                entry["isDefault"] = json!(true);
            }
            entry["capabilities"] = json!({"optionDescriptors": []});
            Some(entry)
        })
        .collect();
    if models.is_empty() {
        return vec![
            json!({"slug": "default", "name": "Default", "isCustom": false,
            "isDefault": true, "capabilities": {"optionDescriptors": []}}),
        ];
    }
    models
}

/// A local ACP Registry agent's status (`checkAcpRegistryProviderStatus`): a test session in the
/// server's folder.
async fn probe_acp(instance: &Value, cwd: &Path) -> Value {
    let config = &instance["config"];
    let mut env = super::acp_flavor::instance_env(instance);
    env.push((PROBE_ENV.0.to_owned(), PROBE_ENV.1.to_owned()));
    let command = str_field(config, "commandPath").unwrap_or_default();
    let args: Vec<String> = config["commandArgs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|arg| arg.as_str().map(str::to_owned))
        .collect();
    let Ok((client, _inbound)) = AcpClient::spawn_with(&Spawn {
        command,
        args: &args,
        cwd,
        env,
        env_remove: Vec::new(),
        jsonrpc_member: true,
        log_label: "acp agent",
    }) else {
        return json!({"installed": false, "version": null, "status": "error",
            "auth": {"status": "unknown", "canLogout": false},
            "setup": {"canInstall": false, "canAuthenticate": false},
            "message": format!("{command} could not be started.")});
    };
    let result = async {
        let initialize = client
            .request("initialize", acp_probe_initialize("t3-code-provider-test"))
            .await?;
        let session = client
            .request(
                "session/new",
                json!({"cwd": cwd.display().to_string(), "mcpServers": []}),
            )
            .await;
        Ok::<_, super::acp::AcpError>((initialize, session))
    }
    .await;
    client.kill().await;
    match result {
        Ok((initialize, Ok(session))) => {
            let capabilities = &initialize["agentCapabilities"];
            let session_capabilities = &capabilities["sessionCapabilities"];
            let auth_methods = initialize["authMethods"].as_array().map_or(0, Vec::len);
            let version = initialize["agentInfo"]["version"]
                .as_str()
                .map(str::trim)
                .filter(|v| !v.is_empty());
            json!({
                "installed": true,
                "version": version,
                "status": "ready",
                "auth": {"status": "unknown", "canLogout": !capabilities["auth"]["logout"].is_null()},
                "setup": {"canInstall": false, "canAuthenticate": auth_methods > 0},
                "models": acp_discovered_models(&session),
                "nativeSessions": {
                    "canList": !session_capabilities["list"].is_null(),
                    "canLoad": capabilities["loadSession"] == true,
                    "canResume": !session_capabilities["resume"].is_null(),
                    "canDelete": !session_capabilities["delete"].is_null(),
                },
                "configurableProviders": !capabilities["providers"].is_null(),
                "slashCommands": [],
                "skills": [],
            })
        }
        Ok((initialize, Err(error))) => {
            let message = error.to_string();
            let auth = matches!(error, super::acp::AcpError::Rpc { code: -32000, .. })
                || ["authenticat", "credential", "login", "log in", "log-in"]
                    .iter()
                    .any(|word| message.to_lowercase().contains(word));
            let methods = initialize["authMethods"].as_array().map_or(0, Vec::len);
            json!({"installed": true, "version": initialize["agentInfo"]["version"], "status": "warning",
                "auth": {"status": if auth { "unauthenticated" } else { "unknown" }, "canLogout": false},
                "setup": {"canInstall": false, "canAuthenticate": methods > 0},
                "models": acp_discovered_models(&Value::Null),
                "slashCommands": [], "skills": [],
                "message": if auth { "The ACP agent could not complete authentication." }
                    else { "The ACP agent could not create a test session." }})
        }
        Err(_) => json!({"installed": true, "version": null, "status": "warning",
            "auth": {"status": "unknown", "canLogout": false},
            "setup": {"canInstall": false, "canAuthenticate": false},
            "models": acp_discovered_models(&Value::Null),
            "slashCommands": [], "skills": [],
            "message": "The ACP agent could not create a test session."}),
    }
}

fn default_binary(driver: &str) -> Option<&'static str> {
    Some(match driver {
        "fx" => "fx",
        "muse" => "muse",
        "kiro" => "kiro-cli",
        "pi" => "pi",
        "opencode" => "opencode",
        "cursor" => "cursor-agent",
        "antigravity" => "agy",
        _ => return None,
    })
}

/// Drivers this server cannot run yet: install state only, never ready.
async fn probe_binary_only(driver: &str, config: &Value, cwd: &Path) -> Value {
    let name = str_field(config, "displayName")
        .unwrap_or(driver)
        .to_owned();
    let binary = str_field(config, "binaryPath")
        .filter(|path| !path.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| default_binary(driver).map(str::to_owned));
    let unsupported = format!("This T3 Code server cannot run {name} sessions yet.");
    let Some(binary) = binary else {
        return json!({"installed": false, "version": null, "status": "warning",
            "auth": {"status": "unknown"}, "message": unsupported});
    };
    match run_version(&binary, cwd, &[]).await {
        Ok((_, version)) => json!({"installed": true, "version": version, "status": "warning",
            "auth": {"status": "unknown"}, "message": unsupported}),
        Err(_) => json!({"installed": false, "version": null, "status": "warning",
            "auth": {"status": "unknown"},
            "message": format!("`{binary}` was not found on PATH. {unsupported}")}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_ranges_match_the_manifest_policy() {
        assert!(in_range("0.174.0", ">=0.156.0"));
        assert!(!in_range("0.150.0", ">=0.156.0"));
        assert!(in_range("0.150.0", ">=0.149.0 <0.156.0"));
        // `satisfiesSemverRange`: partial bounds pad with zeros, `||` alternatives, `=` exact.
        assert!(!in_range("2.0.1", ">=1.5.1 <2"));
        assert!(in_range("1.4.1", "=1.4.5 || =1.4.1"));
        assert!(in_range("2026.05.09", ">=2026.05.09"));
        assert!(!in_range("abc", ">=0.0.0"));
        assert_eq!(
            parse_version("2.1.337 (Claude Code)").as_deref(),
            Some("2.1.337")
        );
        assert_eq!(
            parse_version("codex-cli 0.174.0").as_deref(),
            Some("0.174.0")
        );
    }

    #[test]
    fn codex_models_map_like_the_ts_probe() {
        let caps = codex_model_capabilities(&json!({
            "model": "gpt-6-luna",
            "defaultReasoningEffort": "medium",
            "supportedReasoningEfforts": [{"reasoningEffort": "low"}, {"reasoningEffort": "medium"}],
            "availableAccessPrograms": {"cyber": ["standard"]},
        }));
        assert_eq!(
            caps,
            json!({"optionDescriptors": [
                {"id": "reasoningEffort", "label": "Reasoning", "type": "select",
                 "options": [{"id": "low", "label": "Low"}, {"id": "medium", "label": "Medium", "isDefault": true}],
                 "currentValue": "medium"},
                {"id": "cyberAccessProgram", "label": "Cyber Access", "type": "select",
                 "options": [{"id": "standard", "label": "Standard", "isDefault": true}],
                 "currentValue": "standard"}
            ]})
        );
    }

    #[test]
    fn claude_catalog_splits_ultracode() {
        let models = claude_catalog_models(Some("2.1.337"));
        let opus = models
            .iter()
            .find(|m| m["slug"] == "claude-opus-5-5")
            .unwrap();
        assert_eq!(opus["isDefault"], true);
        let descriptors = opus["capabilities"]["optionDescriptors"]
            .as_array()
            .unwrap();
        assert_eq!(descriptors[1]["id"], "ultracode");
        assert!(
            !descriptors[0]["options"]
                .as_array()
                .unwrap()
                .iter()
                .any(|o| o["id"] == "ultracode")
        );
    }
}
