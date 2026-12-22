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
use super::model_manifest::Refresh;
use super::stream_json::StreamJsonClient;
use super::workspace_snapshots::{Found, Models, SCAN_TIMEOUT, Workspaces};
use super::{claude, claude_catalog, codex, model_manifest};
use crate::config::ServerConfig;
use crate::orchestration::str_field;
use crate::server_config::{self, read_settings};
use crate::time::now_iso;

/// How soon a failed periodic check is repeated.
const FAILED_CHECK_RECHECK_DELAY: Duration = Duration::from_secs(30);
const PROBE_TIMEOUT: Duration = Duration::from_secs(25);
/// An ACP agent's probe may install the agent first and bounds each of its steps itself.
const ACP_PROBE_TIMEOUT: Duration = Duration::from_secs(1_800);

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
            if provider["models"].as_array().is_some_and(Vec::is_empty) {
                provider["models"] = json!(codex_models(Vec::new(), config));
            }
        }
        "claudeAgent" => {
            provider["continuation"] =
                json!({"groupKey": continuation_group_key(driver, "claudeAgent", config)});
            if provider["models"].as_array().is_some_and(Vec::is_empty) {
                provider["models"] = json!(claude_catalog::all_models(config));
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

/// `ENRICHMENT_REFRESH_TIMEOUT`: how long a requested refresh waits for the version lookup
/// before it publishes the checked snapshot without it.
const ENRICHMENT_REFRESH_TIMEOUT: Duration = Duration::from_secs(25);

/// One instance's probe state (`ManagedServerProvider`): checks are serialised per instance, and
/// the version lookup runs after the check, outside that lock, so a slow package manager never
/// holds up the next check (a sign-in's re-probe, a settings change).
#[derive(Default)]
struct Instance {
    probing: tokio::sync::Mutex<()>,
    /// A periodic check failed and has not been shown.
    recheck: std::sync::Mutex<bool>,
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

#[derive(Clone, Copy, PartialEq)]
enum Check {
    /// Published before its version lookup ends.
    Background,
    /// Like `Background`, but a first failure stays unpublished.
    Periodic,
    /// Someone waits for it, version lookup included.
    Requested,
}

/// `refreshOnInterval`: OpenCode is looked at again only while its state is not known.
fn checks_on_interval(provider: &Value) -> bool {
    provider["driver"] != "opencode"
        || (provider["installed"] == true
            && provider["status"] != "ready"
            && provider["auth"]["status"] == "unknown")
}

fn catalog_date() -> Value {
    model_manifest::current()["updatedAt"].clone()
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
        apply_compatibility(&mut snapshot);
        self.write(instance_id, &snapshot);
    }

    /// `refreshCompatibility`: rates every known version by a catalogue that just came in.
    fn reclassify(&self) {
        let instances: Vec<(String, Arc<Instance>)> = super::lock(&self.instances)
            .iter()
            .map(|(id, instance)| (id.clone(), instance.clone()))
            .collect();
        for (id, instance) in instances {
            let _snapshot = super::lock(&instance.enrichment);
            let Some(held) = cached_snapshot(&self.caches, &id) else {
                continue;
            };
            let mut rated = held.clone();
            apply_compatibility(&mut rated);
            if rated != held {
                self.write(&id, &rated);
            }
        }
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
    /// The catalogue the last check of every instance ran with (`probedManifestUpdatedAt`).
    checked_catalog: std::sync::Mutex<Value>,
    pub(super) workspaces: Workspaces,
    shared: Arc<Shared>,
}

impl Status {
    pub fn new(config: ServerConfig) -> Arc<Self> {
        model_manifest::load(&config);
        let shared = Arc::new(Shared {
            caches: config.caches_dir(),
            round: watch::channel(0).0,
            instances: std::sync::Mutex::default(),
        });
        Arc::new(Self {
            config,
            checked_catalog: std::sync::Mutex::new(catalog_date()),
            workspaces: Workspaces::default(),
            shared,
        })
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.shared.round.subscribe()
    }

    pub(super) fn instance_entry(&self, instance_id: &str) -> Value {
        super::instance_entry(&self.config, instance_id)
    }

    /// Adds what is known of single project folders to a provider list.
    pub fn attach_workspaces(&self, providers: &mut [Value]) {
        self.workspaces.attach(providers);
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

    /// `refreshUsageLimits`. Cursor alone reads its usage without a whole check here.
    pub(super) async fn refresh_limits(&self, only: Option<&str>) {
        let providers = self.providers();
        let checks = providers.iter().filter_map(|provider| {
            let id = str_field(provider, "instanceId")?;
            let is_usable = provider["enabled"] == true
                && provider["installed"] == true
                && provider["auth"]["status"] != "unauthenticated";
            if !is_usable || only.is_some_and(|only| only != id) {
                return None;
            }
            Some(async move {
                if provider["driver"] == "cursor" {
                    self.refresh_usage(id).await;
                } else {
                    self.probe(Some(id), Check::Background).await;
                }
            })
        });
        futures_util::future::join_all(checks).await;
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
    pub async fn refresh_initial(&self) {
        let settings = read_settings(&self.config.settings_path());
        let waiting: Vec<&String> = settings
            .get("providerInstances")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter(|(_, instance)| {
                super::secret_references::blocked(&settings, instance).is_some()
            })
            .map(|(id, _)| id)
            .collect();
        // Reading secrets can wait on a vault unlock, which holds up no other instance.
        let secrets = async {
            if !waiting.is_empty() {
                super::secret_references::read(&settings, None, false).await;
                let checks = waiting
                    .iter()
                    .map(|id| self.probe(Some(id), Check::Background));
                futures_util::future::join_all(checks).await;
            }
        };
        tokio::join!(self.probe(None, Check::Background), secrets);
    }

    /// `refreshInstance`: probes one instance (all of them for `None`), waiting up to
    /// [`ENRICHMENT_REFRESH_TIMEOUT`] for its version lookup before publishing.
    pub async fn refresh_only(&self, only: Option<&str>) -> Vec<Value> {
        self.probe(only, Check::Requested).await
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
        let settings = read_settings(&self.config.settings_path());
        super::secret_references::read(&settings, Some(instance_id), false).await;
        self.probe(Some(instance_id), Check::Background).await;
    }

    /// Downloads a newer catalogue when one is due and rates the known versions by it. Its new
    /// models show with the next check.
    async fn refresh_catalog(config: &ServerConfig, shared: &Shared, how: Refresh) {
        if model_manifest::refresh(config, how).await {
            shared.reclassify();
        }
    }

    /// `manifestService.forceRefresh`, before a check that must see today's catalogue.
    pub(super) async fn reload_catalog(&self) {
        Self::refresh_catalog(&self.config, &self.shared, Refresh::Forced).await;
    }

    /// `invalidateModelCaches`.
    pub(super) async fn forget_models(&self, only: Option<&str>) {
        self.reload_catalog().await;
        let Some(instance_id) = only else {
            super::maintenance::invalidate_all();
            return;
        };
        let instance = self.instance_entry(instance_id);
        let driver = str_field(&instance, "driver")
            .unwrap_or_default()
            .to_owned();
        let npm_cache = self.config.caches_dir().join("npm");
        let capabilities = super::maintenance::instance_capabilities(
            instance_id,
            &driver,
            &instance,
            &npm_cache,
            None,
            true,
        );
        super::maintenance::invalidate(&capabilities.await);
    }

    /// `refreshModelCatalog`: a client opened its model list. A catalogue newer than the last
    /// check's has every instance checked again.
    pub(super) async fn refresh_model_catalog(&self) {
        Self::refresh_catalog(&self.config, &self.shared, Refresh::OnDemand).await;
        let wanted = catalog_date();
        // The first round can be one that started before the download.
        for _ in 0..2 {
            if *super::lock(&self.checked_catalog) == wanted {
                return;
            }
            // A new model usually ships with the CLI release that supports it.
            super::maintenance::invalidate_all();
            self.refresh().await;
        }
    }

    /// The periodic check of `ManagedServerProvider`, while a client watches the provider status.
    pub async fn check_on_interval(&self) {
        let interval = || {
            let settings = read_settings(&self.config.settings_path());
            crate::host::settings_patch::provider_health_interval(&settings)
        };
        let mut rechecks: Vec<String> = Vec::new();
        loop {
            let wait = match interval() {
                Some(_) if !rechecks.is_empty() => FAILED_CHECK_RECHECK_DELAY,
                Some(interval) => interval,
                None => Duration::from_secs(60),
            };
            tokio::time::sleep(wait).await;
            if interval().is_none() {
                continue;
            }
            let settings = read_settings(&self.config.settings_path());
            let watched = |scope: Value| {
                crate::host::background::get().should_run_scope_work(&scope, &settings)
            };
            let everyone = watched(json!({"type": "provider-status"}));
            let failed = std::mem::take(&mut rechecks);
            let due: Vec<String> = self
                .providers()
                .iter()
                .filter(|provider| provider["enabled"] == true && checks_on_interval(provider))
                .filter_map(|provider| str_field(provider, "instanceId"))
                .filter(|id| failed.is_empty() || failed.iter().any(|failed| failed == id))
                .filter(|id| {
                    everyone || watched(json!({"type": "provider-status", "instanceId": id}))
                })
                .map(str::to_owned)
                .collect();
            let checks = due.iter().map(|id| {
                let how = if failed.contains(id) {
                    Check::Background
                } else {
                    Check::Periodic
                };
                self.probe(Some(id), how)
            });
            futures_util::future::join_all(checks).await;
            rechecks = due
                .into_iter()
                .filter(|id| std::mem::take(&mut *super::lock(&self.shared.instance(id).recheck)))
                .collect();
        }
    }

    async fn probe(&self, only: Option<&str>, how: Check) -> Vec<Value> {
        let (config, shared) = (self.config.clone(), self.shared.clone());
        tokio::spawn(async move { Self::refresh_catalog(&config, &shared, Refresh::Stale).await });
        let catalog = catalog_date();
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
            .filter(|placeholder| {
                only.is_none_or(|id| placeholder["instanceId"] == id)
                    && placeholder["availability"] != "unavailable"
            })
            .map(|placeholder| {
                let instance_id = str_field(&placeholder, "instanceId")
                    .unwrap_or_default()
                    .to_owned();
                let instance = configured.get(&instance_id).cloned().unwrap_or(Value::Null);
                self.probe_one(placeholder, instance_id, instance, enable_checks, how)
            });
        futures_util::future::join_all(probes).await;
        if only.is_none() {
            *super::lock(&self.checked_catalog) = catalog;
        }
        self.shared.round.send_modify(|round| *round += 1);
        server_config::read_providers(&caches, &settings)
    }

    async fn probe_one(
        &self,
        placeholder: Value,
        instance_id: String,
        instance: Value,
        enable_checks: bool,
        how: Check,
    ) {
        let requested = how == Check::Requested;
        let caches = self.config.caches_dir();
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
            let snapshot = probe_instance(placeholder, &instance, &self.config).await;
            // One failed periodic check over a ready provider is often transient, so it is
            // repeated before it shows.
            if how == Check::Periodic
                && previous["status"] == "ready"
                && snapshot["status"] == "error"
                && snapshot["auth"]["status"] != "unauthenticated"
            {
                *super::lock(&state.recheck) = true;
                return;
            }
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
                if driver == "claudeAgent" {
                    claude_catalog::scope_upgrade_message(&mut snapshot);
                }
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

async fn probe_instance(placeholder: Value, instance: &Value, server: &ServerConfig) -> Value {
    let config = &instance["config"];
    let driver = str_field(&placeholder, "driver")
        .unwrap_or_default()
        .to_owned();
    // Claude's machine probe runs in the state dir (`checkClaudeProviderStatus(stateDir)`).
    let cwd = match driver.as_str() {
        "claudeAgent" => server.state_dir.clone(),
        "pi" => server.caches_dir().join("pi-status-probe"),
        _ => server.cwd.clone(),
    };
    let cwd = cwd.as_path();
    let instance_id = str_field(&placeholder, "instanceId")
        .unwrap_or_default()
        .to_owned();
    let mut snapshot = placeholder;
    if snapshot["enabled"] != true {
        return snapshot;
    }
    let limit = if driver == "acpRegistry" {
        ACP_PROBE_TIMEOUT
    } else {
        PROBE_TIMEOUT
    };
    let probed = tokio::time::timeout(limit, async {
        match driver.as_str() {
            "codex" => probe_codex(instance, cwd).await,
            "claudeAgent" => probe_claude(instance, cwd).await,
            "acpRegistry" => super::status_acp::probe(&instance_id, instance, server).await,
            "fx" => super::status_flavors::probe_fx(instance, cwd).await,
            "kiro" => super::status_flavors::probe_kiro(instance, cwd).await,
            "pi" => super::status_pi::probe_pi(instance, cwd).await,
            "muse" => super::status_muse::probe_muse(instance, cwd).await,
            "cursor" => {
                super::status_cursor::probe_cursor(&instance_id, instance, &server.secrets_dir())
                    .await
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
            "message": format!("Timed out after {}s while checking provider status.", limit.as_secs()),
        }),
    };
    if let (Value::Object(snapshot), Value::Object(fields)) = (&mut snapshot, fields) {
        snapshot.remove("message");
        snapshot.extend(fields);
        snapshot.insert("checkedAt".into(), json!(now_iso()));
        snapshot.insert("instanceId".into(), json!(instance_id));
        snapshot.insert("driver".into(), json!(driver));
    }
    if driver == "codex" {
        let listed = snapshot["models"].as_array().cloned().unwrap_or_default();
        snapshot["models"] = json!(codex_models(listed, config));
        model_manifest::apply_to_codex(&mut snapshot);
    }
    stamp_setup(&mut snapshot, &driver, config);
    snapshot
}

/// `appendCustomCodexModels`: a model the user added borrows the first listed one's options.
fn codex_models(models: Vec<Value>, config: &Value) -> Vec<Value> {
    let mut known = models.iter().map(|model| &model["capabilities"]);
    let borrowed = known.find(|capabilities| !capabilities.is_null()).cloned();
    super::status_cursor::models_with_custom(models, config, &borrowed.unwrap_or_default())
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
pub(super) fn in_range(version: &str, range: &str) -> bool {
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
    let rate = |manifest: &Value| rate_version(manifest, driver, version);
    rate(&model_manifest::current()).or_else(|| rate(&model_manifest::bundled()))
}

fn rate_version(manifest: &Value, driver: &str, version: Option<&str>) -> Option<Value> {
    let policy = manifest["compatibility"].as_array()?.iter().find(|entry| {
        let releases = entry["t3CodeRange"].as_str().unwrap_or_default();
        entry["driver"] == driver && in_range(codex::CLIENT_VERSION, releases)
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
    let status = stable
        .filter(|stable| model_manifest::is_release(stable))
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
fn apply_compatibility(snapshot: &mut Value) {
    let driver = &str_field(snapshot, "driver").unwrap_or_default().to_owned();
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

/// `parseCodexSkillsListResponse`.
fn codex_skills(response: &Value, cwd: &str) -> Vec<Value> {
    let entries = response["data"].as_array().map_or(&[][..], Vec::as_slice);
    let own = entries.iter().find(|entry| entry["cwd"] == cwd);
    let listed = match own {
        Some(entry) => std::slice::from_ref(entry),
        None => entries,
    };
    let skills = listed
        .iter()
        .flat_map(|entry| entry["skills"].as_array().into_iter().flatten());
    skills
        .map(|skill| {
            let mut entry = json!({"name": skill["name"], "path": skill["path"],
                "enabled": skill["enabled"]});
            let interface = &skill["interface"];
            let short = skill["shortDescription"]
                .as_str()
                .or(interface["shortDescription"].as_str());
            for (key, value) in [
                ("description", skill["description"].as_str()),
                ("scope", skill["scope"].as_str()),
                ("displayName", interface["displayName"].as_str()),
                ("shortDescription", short),
            ] {
                if let Some(value) = value.filter(|value| !value.is_empty()) {
                    entry[key] = json!(value);
                }
            }
            entry
        })
        .collect()
}

/// The skills Codex offers in `cwd`; `None` when it did not answer.
pub(super) async fn scan_codex(instance: &Value, cwd: &Path) -> Option<Vec<Value>> {
    let mut launch = codex::launch(instance);
    launch
        .env
        .push((PROBE_ENV.0.to_owned(), PROBE_ENV.1.to_owned()));
    let here = std::env::current_dir().ok()?;
    let (client, _inbound) = AcpClient::spawn_with(&Spawn {
        command: &launch.binary,
        args: &launch.args,
        cwd: &here,
        env: launch.env,
        env_remove: Vec::new(),
        jsonrpc_member: false,
        log_label: "codex skills",
    })
    .ok()?;
    let cwd = cwd.display().to_string();
    let read = async {
        let initialize = codex::initialize_params(false);
        client.request("initialize", initialize).await.ok()?;
        client.notify("initialized", Value::Null).await.ok()?;
        let params = json!({"cwds": [cwd], "forceReload": true});
        client.request("skills/list", params).await.ok()
    };
    let listed = tokio::time::timeout(SCAN_TIMEOUT, read).await;
    client.shutdown(Duration::from_secs(5)).await;
    Some(codex_skills(&listed.ok()??, &cwd))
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
            return json!({"installed": true, "version": version, "status": "error",
                "auth": {"status": "unknown"},
                "message": format!("Codex app-server provider probe failed: {detail}."),
                "models": [], "skills": [], "slashCommands": codex_slash_commands()});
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
    let skill_entries = skills
        .ok()
        .map(|response| codex_skills(&response, &cwd_text));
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
    let home = initialize["codexHome"].as_str().unwrap_or("~/.codex");
    fields.insert(
        "continuation".into(),
        json!({"groupKey": format!("codex:home:{home}")}),
    );
    Value::Object(fields)
}

// ---------------------------------------------------------------- Claude

/// The capabilities probe: a stream-json process that only answers control requests.
fn claude_control(
    launch: &claude::Launch,
    cwd: &Path,
) -> Result<Arc<StreamJsonClient>, super::stream_json::StreamError> {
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
    let (client, _inbound) = StreamJsonClient::spawn(&launch.binary, &args, cwd, &probe_env)?;
    Ok(client)
}

/// `parseClaudeInitializationCommands` + `dedupeSlashCommands`: names match case-blind, and a
/// later duplicate fills a description or hint the first lacked.
fn claude_commands(listed: &Value) -> Vec<Value> {
    let compact = json!({"name": "compact", "description": "Summarize the conversation and reduce context usage"});
    let mut commands = vec![compact];
    for command in listed.as_array().into_iter().flatten() {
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
    commands
}

/// `probeClaudeWorkspaceSnapshot`: the skills in Claude's files and the commands it names in
/// `cwd`. A deleted folder can never answer, so it is not left pending.
pub(super) async fn scan_claude(instance: Value, cwd: &Path) -> Option<Found> {
    let launch = Arc::new(claude::launch_base(&instance));
    let (files, folder) = (launch.clone(), cwd.to_owned());
    let read = move || super::claude_skills::discover(&files, &folder);
    let skills = tokio::task::spawn_blocking(read).await.ok()?;
    let exists = cwd.exists();
    let commands = async {
        let client = claude_control(&launch, cwd).ok()?;
        let initialize = json!({"subtype": "initialize", "systemPrompt": [""]});
        let initialize = client.control(initialize).await;
        client.close().await;
        Some(claude_commands(&initialize.ok()?["commands"]))
    };
    let commands = if exists { commands.await } else { None };
    Some(Found {
        skills,
        pending: Some(exists && commands.is_none()),
        slash_commands: commands,
        models: Models::Machine,
    })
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
                "models": claude_catalog::all_models(&instance["config"]),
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
    let required = claude_catalog::update_required_models(version.as_deref());
    if !required.is_empty() {
        fields.insert("updateRequiredModels".into(), Value::Array(required));
    }
    let probe = async {
        let client = claude_control(&launch, cwd)?;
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
        let config = &instance["config"];
        let (models, _) = claude_catalog::installed_models(version.as_deref(), config, &[], None);
        fields.insert("models".into(), json!(models));
        fields.insert("slashCommands".into(), json!(claude_commands(&Value::Null)));
        fields.insert(
            "message".into(),
            json!("Claude Agent CLI failed while checking account status."),
        );
        return Value::Object(fields);
    };
    let reported = initialize["models"].as_array().cloned().unwrap_or_default();
    let (models, reports_gateway) = claude_catalog::installed_models(
        version.as_deref(),
        &instance["config"],
        &reported,
        settings.as_ref(),
    );
    let commands = claude_commands(&initialize["commands"]);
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
        .filter(|subscription| !subscription.is_empty());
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
        let own = launch
            .env
            .iter()
            .rev()
            .find(|(key, _)| key == "CLAUDE_CONFIG_DIR");
        let config_dir = own
            .map(|(_, dir)| dir.clone())
            .or_else(|| std::env::var("CLAUDE_CONFIG_DIR").ok());
        let message = match config_dir {
            Some(dir) => super::claude_outcome::signed_out_message(Some(&dir), &cwd.to_string_lossy()),
            None => "Claude Code is not signed in. Sign in to Claude Code in this provider's settings, or run `claude auth login`, then try again.".to_owned(),
        };
        fields.insert("message".into(), json!(message));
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
    } else if has_key || is_api_key(token_source.unwrap_or_default()) {
        auth["type"] = json!("apiKey");
        auth["label"] = json!("Claude API Key");
    } else if let Some(subscription) = subscription {
        auth["type"] = json!(subscription);
        auth["label"] = json!(subscription_label(subscription));
    }
    let usage_limits = super::claude_usage::limits(usage.as_ref());
    fields.insert("status".into(), json!("ready"));
    fields.insert("auth".into(), auth);
    if let Some(message) = claude_catalog::upgrade_message(version.as_deref(), None) {
        fields.insert("message".into(), json!(message));
    }
    // Claude Code lists gateway models only while its gateway cache holds this base URL.
    if !reports_gateway {
        fields.insert("modelsIncomplete".into(), json!(true));
    }
    fields.insert("models".into(), Value::Array(models));
    fields.insert("slashCommands".into(), Value::Array(commands));
    fields.insert("usageLimits".into(), usage_limits);
    Value::Object(fields)
}

/// Lowercase, without the separators the CLI's versions spell differently.
fn squashed(value: &str) -> String {
    let is_separator = |c: &char| c.is_whitespace() || matches!(c, '_' | '-');
    value
        .to_lowercase()
        .chars()
        .filter(|c| !is_separator(c))
        .collect()
}

/// `normalizeClaudeAuthMethod`.
fn is_api_key(token_source: &str) -> bool {
    let source = squashed(token_source);
    ["apikey", "anthropicapikey", "anthropicauthtoken"].contains(&source.as_str())
}

/// `formatClaudeSubscriptionAuthLabel`.
fn subscription_label(subscription: &str) -> String {
    let plan = match squashed(subscription).as_str() {
        "claudemaxsubscription" | "claudemax5xsubscription" | "max" | "maxplan" | "max5" => {
            "Max".to_owned()
        }
        "claudemax20xsubscription" | "max20" => "Ultra".to_owned(),
        "claudeenterprisesubscription" | "enterprise" => "Enterprise".to_owned(),
        "claudeteamsubscription" | "team" => "Team".to_owned(),
        "claudeprosubscription" | "pro" => "Pro".to_owned(),
        "claudefreesubscription" | "free" => "Free".to_owned(),
        _ => title_case(subscription),
    };
    let known = squashed(&plan);
    match (known.starts_with("claude"), known.ends_with("subscription")) {
        (true, true) => plan,
        (true, false) => format!("{plan} Subscription"),
        (false, true) => format!("Claude {plan}"),
        (false, false) => format!("Claude {plan} Subscription"),
    }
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
}
