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
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::process::Command;
use tokio::sync::{mpsc, watch};

use super::antigravity::{self, Instances};
use super::codex_managed::{ManagedCodex, is_managed};
use super::model_manifest::Refresh;
use super::opencode_catalog::{self, Notice};
use super::vendor_install::VendorInstalls;
use super::workspace_snapshots::Workspaces;
use super::{claude_catalog, codex, model_manifest, status_codex};
use crate::config::ServerConfig;
use crate::orchestration::str_field;
use crate::server_config::{self, read_settings};
use crate::time::now_iso;

/// How soon a failed periodic check is repeated.
const FAILED_CHECK_RECHECK_DELAY: Duration = Duration::from_secs(30);

/// Every probe bounds its own steps (an ACP agent's may install the agent first), so this only
/// ends one that hangs outside them.
const PROBE_TIMEOUT: Duration = Duration::from_secs(1_800);

/// `resolveProviderProbeTimeoutMs`: the instance's `T3CODE_<PROVIDER>_PROBE_TIMEOUT_MS`, which can
/// only extend a deadline.
pub(super) fn probe_timeout(default: Duration, chosen: Option<&str>) -> Duration {
    let chosen: f64 = chosen
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or_default();
    let is_longer = chosen > default.as_millis() as f64 && chosen <= f64::from(i32::MAX);
    if chosen.fract() == 0.0 && is_longer {
        Duration::from_millis(chosen as u64)
    } else {
        default
    }
}

/// [`probe_timeout`] with what the instance's environment, or else the server's, sets.
pub(super) fn probe_limit(env: &[(String, String)], provider: &str, default: Duration) -> Duration {
    let name = format!("T3CODE_{provider}_PROBE_TIMEOUT_MS");
    let chosen = env
        .iter()
        .rfind(|(key, _)| *key == name)
        .map(|(_, value)| value.clone())
        .or_else(|| std::env::var(&name).ok());
    probe_timeout(default, chosen.as_deref())
}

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
pub fn continuation_group_key(driver: &str, instance_id: &str, instance: &Value) -> String {
    match driver {
        "codex" => {
            let home = super::codex_home::Layout::of(instance).shared;
            format!("codex:home:{}", home.display())
        }
        "claudeAgent" => {
            let home = str_field(&instance["config"], "homePath")
                .map(|path| path.trim().to_owned())
                .filter(|path| !path.is_empty())
                .or_else(|| {
                    super::acp_flavor::instance_env(instance)
                        .into_iter()
                        .rev()
                        .find(|(name, _)| name == "CLAUDE_CONFIG_DIR")
                        .map(|(_, dir)| dir)
                        .or_else(|| std::env::var("CLAUDE_CONFIG_DIR").ok())
                        .map(|dir| dir.trim().to_owned())
                })
                .filter(|path| !path.is_empty());
            let home = codex::expand_home(home.as_deref().unwrap_or("~/.claude"));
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
    let instance = instance.unwrap_or(&Value::Null);
    let config = &instance["config"];
    stamp_setup(provider, driver, config);
    match driver {
        "codex" => {
            provider["continuation"] =
                json!({"groupKey": continuation_group_key(driver, "codex", instance)});
            let mut commands = status_codex::slash_commands();
            if is_managed(instance) {
                if let Some(commands) = commands.as_array_mut() {
                    commands.retain(|command| command["name"] != "feedback");
                }
            } else if provider["models"].as_array().is_some_and(Vec::is_empty) {
                provider["models"] = json!(status_codex::with_custom(Vec::new(), config));
            }
            if provider["enabled"] == true {
                provider["slashCommands"] = commands;
            }
        }
        "claudeAgent" => {
            provider["continuation"] =
                json!({"groupKey": continuation_group_key(driver, "claudeAgent", instance)});
            if provider["models"].as_array().is_some_and(Vec::is_empty) {
                provider["models"] = json!(claude_catalog::all_models(config));
            }
        }
        "cursor" => super::status_cursor::initial(provider, Some(instance)),
        "acpRegistry" => super::status_acp::initial(provider, instance),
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
        "codex" => binary.is_empty() || binary == "codex" || config["setupMode"] == "managed",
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
    reading_usage: tokio::sync::Mutex<()>,
    /// A periodic check failed and has not been shown.
    recheck: std::sync::Mutex<bool>,
    enrichment: std::sync::Mutex<Enrichment>,
    /// The newest enrichment generation that ended (published or superseded).
    done: watch::Sender<u64>,
    /// The last test session of an ACP agent that worked.
    tested: std::sync::Mutex<Option<Tested>>,
    /// Moves when a running test session no longer counts.
    superseded: watch::Sender<u64>,
    /// The last account-wide usage a running CLI reported; probes of that driver cannot fetch it.
    reported_usage: std::sync::Mutex<Option<UsageReport>>,
    /// The plan as the last usage read named it. It stays for as long as that read's limits do.
    usage_label: std::sync::Mutex<Option<Value>>,
}

/// `AcpRegistryEnrichmentCache`: which agent was tested, and until when that counts.
struct Tested {
    agent: String,
    until: tokio::time::Instant,
}

impl Tested {
    /// `acpRegistryProbeTtlMs`: an agent that listed no models yet is asked again soon.
    fn new(agent: String, snapshot: &Value) -> Option<Self> {
        let listed = snapshot["models"].as_array().into_iter().flatten();
        let few = listed.filter(|model| model["isCustom"] != true).count() <= 1;
        let kept = Duration::from_secs(if few { 30 } else { 15 * 60 });
        (snapshot["status"] == "ready").then(|| Self {
            agent,
            until: tokio::time::Instant::now() + kept,
        })
    }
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

#[derive(PartialEq)]
enum Progress {
    Done,
    /// The agent shows as installed; its test session is still to come, and nobody waits for it.
    Testing,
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
    /// The newest snapshot with its version looked up, before a watched catalog replaced its
    /// models.
    enriched: Option<Value>,
}

/// What the probes and the background version lookups share.
struct Shared {
    workspaces: Arc<Workspaces>,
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
        let known = cached_snapshot(&self.caches, instance_id);
        if known.is_some_and(|known| known["models"] != snapshot["models"]) {
            self.workspaces.expect_models(instance_id);
        }
        let mut kept = None;
        if snapshot["driver"] == "antigravity" {
            self.workspaces.report(instance_id, snapshot);
            kept = Some(snapshot.clone());
        }
        if let Some(kept) = &mut kept {
            kept["workspaceSnapshots"] = json!([]);
        }
        let snapshot = kept.as_ref().unwrap_or(snapshot);
        if let Ok(text) = serde_json::to_string_pretty(snapshot) {
            let path = self.caches.join(format!("{instance_id}.json"));
            let _ = crate::ownership::write_atomically(&path, text.as_bytes());
        }
        self.round.send_modify(|round| *round += 1);
    }

    /// `publishEnrichedSnapshot`: the looked-up snapshot replaces the checked one unless a newer
    /// check started meanwhile.
    fn finish_enrichment(
        &self,
        instance_id: &str,
        generation: u64,
        enriched: &Value,
        config: &Value,
    ) {
        let instance = self.instance(instance_id);
        {
            let mut enrichment = super::lock(&instance.enrichment);
            if enrichment.generation == generation {
                enrichment.pending = None;
                let mut enriched = enriched.clone();
                // Limits read or reported during the lookup are not undone by it.
                let current = cached_snapshot(&self.caches, instance_id);
                if let (Some(current), Some(usage)) = (&current, enriched.get_mut("usageLimits")) {
                    let known = &current["usageLimits"];
                    *usage = super::status_merge::resolve_usage(known, usage.take());
                }
                if enriched["driver"] == "opencode" {
                    enrichment.enriched = Some(enriched.clone());
                    if let Some(newer) = opencode_catalog::over(instance_id, config, &enriched) {
                        enriched = super::status_merge::merge(current.as_ref(), newer);
                    }
                }
                self.publish_probe(instance_id, enriched);
            }
        }
        instance
            .done
            .send_modify(|done| *done = (*done).max(generation));
    }

    /// A watched OpenCode catalog changed, or is not to be used any longer.
    fn publish_catalog(&self, instance_id: &str, config: &Value) {
        let instance = self.instance(instance_id);
        let enrichment = super::lock(&instance.enrichment);
        // The version lookup still running publishes the catalog with its answer.
        if *instance.done.borrow() < enrichment.generation {
            return;
        }
        let (Some(enriched), Some(held)) = (
            &enrichment.enriched,
            cached_snapshot(&self.caches, instance_id),
        ) else {
            return;
        };
        let newer = opencode_catalog::over(instance_id, config, enriched);
        let newer = newer.as_ref().unwrap_or(enriched);
        let mut next = held.clone();
        for key in ["status", "auth", "message", "models"] {
            next[key] = newer[key].clone();
        }
        let next = super::status_merge::merge(Some(&held), next);
        if next != held {
            self.write(instance_id, &next);
        }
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
    pub(super) workspaces: Arc<Workspaces>,
    pub(super) codex_helpers: Arc<status_codex::Helpers>,
    /// Folders an instance reported a change of.
    rescans: mpsc::UnboundedSender<(String, String)>,
    reported: std::sync::Mutex<Option<mpsc::UnboundedReceiver<(String, String)>>>,
    pub(super) managed: Arc<ManagedCodex>,
    pub(crate) antigravity: Arc<Instances>,
    pub(super) vendors: VendorInstalls,
    me: Weak<Self>,
    shared: Arc<Shared>,
}

impl Status {
    pub fn new(config: ServerConfig) -> Arc<Self> {
        model_manifest::load(&config);
        let workspaces = Arc::<Workspaces>::default();
        let shared = Arc::new(Shared {
            workspaces: workspaces.clone(),
            caches: config.caches_dir(),
            round: watch::channel(0).0,
            instances: std::sync::Mutex::default(),
        });
        let managed = Arc::new(ManagedCodex::new(&config));
        let (rescans, reported) = mpsc::unbounded_channel();
        Arc::new_cyclic(|me| Self {
            antigravity: Arc::new(Instances::new(&config)),
            vendors: VendorInstalls::new(),
            me: me.clone(),
            rescans,
            reported: std::sync::Mutex::new(Some(reported)),
            config,
            checked_catalog: std::sync::Mutex::new(catalog_date()),
            workspaces,
            codex_helpers: Arc::default(),
            managed,
            shared,
        })
    }

    /// Acts on what running providers report: a folder whose skills changed is scanned again, one
    /// after the other, and OpenCode's servers are followed.
    pub(super) fn follow_reports(self: &Arc<Self>) {
        let Some(mut reported) = super::lock(&self.reported).take() else {
            return;
        };
        let status = self.clone();
        tokio::spawn(async move {
            while let Some((instance_id, cwd)) = reported.recv().await {
                status.rescan_workspace(&instance_id, &cwd).await;
            }
        });
        let status = self.clone();
        let mut notices = opencode_catalog::notices();
        tokio::spawn(async move {
            while let Some(notice) = notices.recv().await {
                match notice {
                    Notice::Connected(id, conn) => {
                        let cwd = status.config.cwd.display().to_string();
                        let directory = (!conn.external).then_some(cwd);
                        opencode_catalog::follow_machine(&id, &conn, directory.as_deref());
                    }
                    Notice::Catalog(id) => {
                        let config = status.instance_entry(&id)["config"].take();
                        status.shared.publish_catalog(&id, &config);
                    }
                    Notice::Rescan(id, cwd) => status.report_change(&id, &cwd),
                }
            }
        });
    }

    /// An instance's folder has other skills or commands than its last scan found.
    pub(super) fn report_change(&self, instance_id: &str, cwd: &str) {
        let _ = self.rescans.send((instance_id.to_owned(), cwd.to_owned()));
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.shared.round.subscribe()
    }

    pub(super) fn caches_dir(&self) -> std::path::PathBuf {
        self.config.caches_dir()
    }

    pub(super) fn instance_entry(&self, instance_id: &str) -> Value {
        super::instance_entry(&self.config, instance_id)
    }

    /// The Antigravity instance of an id, `None` when it is another driver's or none.
    pub(crate) fn antigravity(&self, instance_id: &str) -> Option<Arc<antigravity::Instance>> {
        let settings = read_settings(&self.config.settings_path());
        let entry = settings.get("providerInstances")?.get(instance_id)?;
        (entry["driver"] == "antigravity").then(|| {
            let entry = self.instance_entry(instance_id);
            self.antigravity.of(&self.me, instance_id, &entry)
        })
    }

    /// An instance's snapshot before anything was checked.
    pub(super) fn placeholder(&self, instance_id: &str) -> Value {
        let settings = read_settings(&self.config.settings_path());
        server_config::read_providers(Path::new("/nonexistent"), &settings)
            .into_iter()
            .find(|placeholder| placeholder["instanceId"] == instance_id)
            .unwrap_or(Value::Null)
    }

    /// The snapshot an instance made of its own accord. Without `with_usage` the limits shown stay.
    pub(super) fn publish_card(&self, instance_id: &str, snapshot: Value, with_usage: bool) {
        let state = self.shared.instance(instance_id);
        let _snapshot = super::lock(&state.enrichment);
        let known = cached_snapshot(&self.config.caches_dir(), instance_id);
        let known = known.filter(|known| {
            known["driver"] == snapshot["driver"] && known["enabled"] == snapshot["enabled"]
        });
        let mut next = super::status_merge::merge(known.as_ref(), snapshot);
        if !with_usage && let Some(fields) = next.as_object_mut() {
            match known.as_ref().and_then(|known| known.get("usageLimits")) {
                Some(usage) => fields.insert("usageLimits".into(), usage.clone()),
                None => fields.shift_remove("usageLimits"),
            };
        }
        self.shared.publish_probe(instance_id, next);
    }

    /// Shows other limits, whatever was known.
    pub(super) fn replace_usage(&self, instance_id: &str, usage: Value) {
        self.report_session(instance_id, |snapshot, _| {
            snapshot["usageLimits"] = usage;
        });
    }

    /// Adds what is known of single project folders to a provider list.
    pub fn attach_workspaces(&self, providers: &mut [Value]) {
        self.workspaces.attach(providers);
    }

    /// `ManagedServerProvider.refreshUsage`: Codex, Claude and Cursor read their usage without a whole
    /// check.
    pub async fn refresh_usage(&self, instance_id: &str) {
        self.read_usage(instance_id, false).await;
    }

    /// `fresh`: the user asked, so a recent read does not count.
    async fn read_usage(&self, instance_id: &str, fresh: bool) {
        if let Some(instance) = self.antigravity(instance_id) {
            instance.refresh_usage(fresh).await;
            return;
        }
        let caches = self.config.caches_dir();
        let Some(mut snapshot) = cached_snapshot(&caches, instance_id) else {
            return;
        };
        let driver = str_field(&snapshot, "driver")
            .unwrap_or_default()
            .to_owned();
        let instance = super::instance_entry(&self.config, instance_id);
        // A managed Codex reads no usage of its own.
        let driver = if is_managed(&instance) {
            String::new()
        } else {
            driver
        };
        // `canRefreshUsage`.
        let can_refresh = match driver.as_str() {
            "codex" | "cursor" | "claudeAgent" => {
                snapshot["installed"] == true && snapshot["auth"]["status"] != "unauthenticated"
            }
            _ => {
                let usage = &snapshot["usageLimits"];
                !usage.is_null() && usage["unavailable"]["reason"] != "unsupported"
            }
        };
        if snapshot["enabled"] != true || !can_refresh {
            return;
        }
        let state = self.shared.instance(instance_id);
        match driver.as_str() {
            "codex" | "claudeAgent" => {
                let _reading = state.reading_usage.lock().await;
                let read = if driver == "codex" {
                    let helpers = &self.codex_helpers;
                    status_codex::probe_usage(helpers, instance_id, &instance).await
                } else {
                    let folder = &self.config.state_dir;
                    super::claude_probe::usage(instance_id, &instance, folder, &snapshot).await
                };
                let Some((usage, auth)) = read else {
                    return;
                };
                let _snapshot = super::lock(&state.enrichment);
                let before = snapshot;
                let Some(mut snapshot) = cached_snapshot(&caches, instance_id) else {
                    return;
                };
                let label = auth.get("label").cloned();
                if super::status_merge::apply_usage_read(&before, &mut snapshot, usage, auth) {
                    if label.is_some() {
                        *super::lock(&state.usage_label) = label;
                    }
                    self.shared.write(instance_id, &snapshot);
                }
            }
            "cursor" => {
                let _probing = state.probing.lock().await;
                let secrets = self.config.secrets_dir();
                let key = super::cursor_auth::api_key(&secrets, instance_id, &instance);
                snapshot["usageLimits"] =
                    super::status_cursor::usage_limits(&instance, key.as_deref()).await;
                self.shared.write(instance_id, &snapshot);
            }
            _ => {
                self.probe(Some(instance_id), Check::Background).await;
            }
        }
    }

    /// `refreshUsageLimits`.
    pub(super) async fn refresh_limits(&self, only: Option<&str>, fresh: bool) {
        let providers = self.providers();
        let ids = providers
            .iter()
            .filter_map(|provider| str_field(provider, "instanceId"))
            .filter(|id| only.is_none_or(|only| only == *id));
        futures_util::future::join_all(ids.map(|id| self.read_usage(id, fresh))).await;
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

    /// Changes an instance's snapshot by what its running session reports.
    pub(super) fn report_session(&self, instance_id: &str, change: impl FnOnce(&mut Value, &Path)) {
        let caches = self.config.caches_dir();
        let state = self.shared.instance(instance_id);
        let _snapshot = super::lock(&state.enrichment);
        let Some(known) = cached_snapshot(&caches, instance_id) else {
            return;
        };
        let mut snapshot = known.clone();
        change(&mut snapshot, &caches);
        if snapshot != known {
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
    /// `secrets_read` runs once the secrets that hold instances back were asked for.
    pub async fn refresh_initial(&self, secrets_read: impl FnOnce()) {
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
                secrets_read();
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

    /// `invalidateEnrichmentCache`: the next check of this ACP agent opens a test session.
    pub(super) fn forget_test(&self, instance_id: &str) {
        let state = self.shared.instance(instance_id);
        *super::lock(&state.tested) = None;
        state.superseded.send_modify(|count| *count += 1);
    }

    /// A rebuilt instance's first check: published before its version lookup ends.
    pub async fn recheck(&self, instance_id: &str) {
        self.forget_test(instance_id);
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
        for provider in self.providers() {
            let id = str_field(&provider, "instanceId").unwrap_or_default();
            if provider["driver"] == "acpRegistry" && only.is_none_or(|only| only == id) {
                super::status_acp::forget_learned(&self.config.caches_dir(), id);
                self.forget_test(id);
            }
            if provider["driver"] == "antigravity" && only.is_none_or(|only| only == id) {
                self.antigravity.installation().invalidate();
            }
            if provider["driver"] == "claudeAgent" && only.is_none_or(|only| only == id) {
                super::claude_probe::forget_answer(id);
            }
        }
        let Some(instance_id) = only else {
            super::maintenance::invalidate_all();
            return;
        };
        if let Some(instance) = self.antigravity(instance_id) {
            super::maintenance::invalidate(&instance.maintenance().await);
            return;
        }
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
                async move {
                    let check = |how| {
                        let (config, shared) = (self.config.clone(), self.shared.clone());
                        let managed = self.managed.clone();
                        let antigravity = (placeholder["driver"] == "antigravity")
                            .then(|| self.antigravity.of(&self.me, &instance_id, &instance));
                        let (placeholder, id) = (placeholder.clone(), instance_id.clone());
                        let instance = instance.clone();
                        Self::probe_one(
                            config,
                            shared,
                            managed,
                            antigravity,
                            placeholder,
                            id,
                            instance,
                            enable_checks,
                            how,
                        )
                    };
                    if check(how).await == Progress::Testing {
                        tokio::spawn(check(Check::Background));
                    }
                }
            });
        futures_util::future::join_all(probes).await;
        if only.is_none() {
            *super::lock(&self.checked_catalog) = catalog;
        }
        self.shared.round.send_modify(|round| *round += 1);
        server_config::read_providers(&caches, &settings)
    }

    #[allow(clippy::too_many_arguments)]
    async fn probe_one(
        config: ServerConfig,
        shared: Arc<Shared>,
        managed: Arc<ManagedCodex>,
        antigravity: Option<Arc<antigravity::Instance>>,
        placeholder: Value,
        instance_id: String,
        instance: Value,
        enable_checks: bool,
        how: Check,
    ) -> Progress {
        let requested = how == Check::Requested;
        let caches = config.caches_dir();
        let state = shared.instance(&instance_id);
        let is_acp = placeholder["driver"] == "acpRegistry" && placeholder["enabled"] == true;
        if is_acp && requested {
            state.superseded.send_modify(|count| *count += 1);
        }
        let mut superseded = state.superseded.subscribe();
        let generation = {
            let _probing = state.probing.lock().await;
            // The snapshot this probe updates: the last one written, else the pending one.
            let previous = cached_snapshot(&caches, &instance_id)
                .filter(|cached| {
                    cached["driver"] == placeholder["driver"]
                        && cached["enabled"] == placeholder["enabled"]
                })
                .unwrap_or_else(|| placeholder.clone());
            let mut agent = None;
            if is_acp {
                let fields = super::status_acp::readiness(&instance_id, &instance, &config).await;
                let known = cached_snapshot(&caches, &instance_id);
                let current = format!("{} {instance}", fields["version"]);
                if fields["installed"] == true {
                    let tested = super::lock(&state.tested).as_ref().is_some_and(|tested| {
                        tested.agent == current && tested.until > tokio::time::Instant::now()
                    });
                    if let Some(mut known) = known.clone().filter(|_| tested) {
                        known["checkedAt"] = json!(now_iso());
                        shared.write(&instance_id, &known);
                        return Progress::Done;
                    }
                }
                let testing = requested && fields["installed"] == true;
                if known.is_none() || testing {
                    let mut first = placeholder.clone();
                    add_checked(&mut first, fields);
                    if known.is_some() {
                        first["slashCommands"] = previous["slashCommands"].clone();
                        first["skills"] = previous["skills"].clone();
                        // Only a test session tells the version of a local executable.
                        if first["version"].is_null() {
                            first["version"] = previous["version"].clone();
                        }
                        first = super::status_merge::merge(Some(&previous), first);
                    }
                    shared.write(&instance_id, &first);
                }
                if testing {
                    return Progress::Testing;
                }
                agent = Some(current);
            }
            let is_managed = is_managed(&instance) && placeholder["driver"] == "codex";
            let probed = async {
                if let Some(antigravity) = antigravity {
                    let check = antigravity.check(placeholder, how == Check::Periodic);
                    Some(check.await)
                } else if is_managed && placeholder["enabled"] == true {
                    let check = managed.check(&instance_id, &instance, placeholder, &config.cwd);
                    let mut snapshot = check.await?;
                    snapshot["checkedAt"] = json!(now_iso());
                    Some(snapshot)
                } else {
                    Some(probe_instance(placeholder, &instance, &config).await)
                }
            };
            let snapshot = tokio::select! {
                snapshot = probed => snapshot,
                Ok(()) = superseded.changed() => None,
            };
            let Some(snapshot) = snapshot else {
                return Progress::Done;
            };
            if let Some(agent) = agent {
                *super::lock(&state.tested) = Tested::new(agent, &snapshot);
            }
            // One failed periodic check over a ready provider is often transient, so it is
            // repeated before it shows.
            if how == Check::Periodic
                && previous["status"] == "ready"
                && snapshot["status"] == "error"
                && snapshot["auth"]["status"] != "unauthenticated"
            {
                *super::lock(&state.recheck) = true;
                return Progress::Done;
            }
            let driver = str_field(&snapshot, "driver")
                .unwrap_or_default()
                .to_owned();
            let mut snapshot = super::status_merge::merge(Some(&previous), snapshot);
            let current = cached_snapshot(&caches, &instance_id).unwrap_or(Value::Null);
            let is_first = super::lock(&state.enrichment).generation == 0;
            super::status_merge::keep_usage(&previous, &current, is_first, &mut snapshot);
            {
                let mut label = super::lock(&state.usage_label);
                if snapshot["usageLimits"]["checkedAt"] != current["usageLimits"]["checkedAt"] {
                    *label = None;
                } else if let Some(label) = &*label {
                    snapshot["auth"]["label"] = label.clone();
                }
            }
            let enriches = snapshot["enabled"] == true
                && !is_managed
                && super::maintenance::package_managed(&driver);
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
                    shared.publish_probe(&instance_id, snapshot.clone());
                }
                enrichment.generation
            };
            if !enriches {
                state
                    .done
                    .send_modify(|done| *done = (*done).max(generation));
                return Progress::Done;
            }
            let shared = shared.clone();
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
                shared.finish_enrichment(&id, generation, &snapshot, &instance["config"]);
            });
            generation
        };
        if !requested {
            return Progress::Done;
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
            shared.publish_pending(&instance_id, generation);
        }
        Progress::Done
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

/// Puts what a check found over the snapshot it started from.
fn add_checked(snapshot: &mut Value, fields: Value) {
    if let (Value::Object(snapshot), Value::Object(fields)) = (snapshot, fields) {
        snapshot.shift_remove("message");
        snapshot.extend(fields);
        snapshot.insert("checkedAt".into(), json!(now_iso()));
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
    let _checked = (driver == "claudeAgent").then(|| super::claude_routes::Check::of(&instance_id));
    if snapshot["enabled"] != true {
        return snapshot;
    }
    let probed = tokio::time::timeout(PROBE_TIMEOUT, async {
        match driver.as_str() {
            "codex" => status_codex::probe(instance, cwd).await,
            "claudeAgent" => super::claude_probe::check(&instance_id, instance, cwd).await,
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
            "message": format!("Timed out after {}s while checking provider status.", PROBE_TIMEOUT.as_secs()),
        }),
    };
    add_checked(&mut snapshot, fields);
    if driver == "codex" {
        model_manifest::apply_to_codex(&mut snapshot);
    }
    stamp_setup(&mut snapshot, &driver, config);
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
    limit: Duration,
) -> Result<(bool, Option<String>), std::io::Error> {
    let output = tokio::time::timeout(
        limit,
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
    match run_version(&binary, cwd, &[], Duration::from_secs(20)).await {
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
}
