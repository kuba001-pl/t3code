//! What each provider offers in one project folder: its commands, skills and models there
//! (`ProviderRegistry.refreshWorkspaceSnapshot`). Scanned when a client asks, kept five minutes.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use sha2::Digest;
use tokio::sync::watch;

use super::codex_managed::is_managed;
use super::status::Status;
use super::{lock, status_opencode, status_pi};
use crate::SharedState;
use crate::workspace::worktree_restore;

const TTL_MS: i64 = 5 * 60_000;
const MAX_PER_PROVIDER: usize = 16;
/// How long a provider's process may take to answer for a folder.
pub(super) const SCAN_TIMEOUT: Duration = Duration::from_secs(20);

/// What a scan found. A failed one leaves the snapshot held as it is.
pub(super) struct Found {
    pub skills: Vec<Value>,
    /// `None` keeps the machine's commands.
    pub slash_commands: Option<Vec<Value>>,
    /// The commands are not known yet; `None` when only the provider's health tells.
    pub pending: Option<bool>,
    pub models: Models,
}

pub(super) enum Models {
    /// Those of the machine.
    Machine,
    Pending,
    Own(Vec<Value>),
}

impl Found {
    fn skills(skills: Vec<Value>) -> Self {
        Self {
            skills,
            slash_commands: None,
            pending: None,
            models: Models::Machine,
        }
    }
}

type Key = (String, String);

#[derive(Default)]
pub struct Workspaces {
    held: Mutex<HashMap<String, Vec<Value>>>,
    /// When a report last changed a snapshot of an instance (`workspaceRescannedAt`).
    rescanned: Mutex<HashMap<String, Value>>,
    /// The scan that may publish for an instance and folder; later callers wait for it.
    running: Mutex<HashMap<Key, watch::Receiver<bool>>>,
}

fn is_pending(snapshot: &Value) -> bool {
    snapshot["slashCommandsPending"] == true || snapshot["modelsPending"] == true
}

fn is_current(snapshot: &Value) -> bool {
    snapshot["checkedAt"]
        .as_str()
        .and_then(crate::time::parse_iso)
        .is_some_and(|checked| crate::time::now_ms() - checked < TTL_MS)
}

/// Drivers with a scan of their own (`snapshotForCwd`).
fn scans(provider: &Value) -> bool {
    provider["availability"] != "unavailable"
        && matches!(
            provider["driver"].as_str(),
            Some("antigravity" | "claudeAgent" | "codex" | "cursor" | "fx" | "opencode" | "pi")
        )
}

impl Workspaces {
    fn get(&self, instance_id: &str, cwd: &str) -> Option<Value> {
        let held = lock(&self.held);
        let snapshots = held.get(instance_id)?;
        snapshots.iter().find(|held| held["cwd"] == cwd).cloned()
    }

    /// A rebuilt instance starts without snapshots, and a scan of the old one publishes nothing.
    pub fn forget(&self, instance_id: &str) {
        lock(&self.held).remove(instance_id);
        lock(&self.running).retain(|(id, _), _| id != instance_id);
    }

    /// The instance lists other models than before: what its folders have of their own was found
    /// against the old list, so clients ask for them again.
    pub fn expect_models(&self, instance_id: &str) {
        let mut held = lock(&self.held);
        for snapshot in held.get_mut(instance_id).into_iter().flatten() {
            snapshot["modelsPending"] = json!(true);
        }
    }

    /// The folders an instance's own sessions saw. Those scanned for a client stay beside them while
    /// the instance can be used.
    pub fn report(&self, instance_id: &str, provider: &Value) {
        let Some(seen) = provider["workspaceSnapshots"].as_array() else {
            return;
        };
        let is_unusable = provider["enabled"] != true
            || provider["auth"]["status"] == "unauthenticated"
            || (provider["installed"] != true && provider["status"] == "error");
        let mut held = lock(&self.held);
        let snapshots = held.entry(instance_id.to_owned()).or_default();
        snapshots
            .retain(|held| !is_unusable && !seen.iter().any(|seen| seen["cwd"] == held["cwd"]));
        snapshots.extend(seen.iter().cloned());
        if !is_unusable {
            let excess = snapshots.len().saturating_sub(MAX_PER_PROVIDER);
            snapshots.drain(..excess);
        }
    }

    /// Adds the snapshots held to the providers they belong to.
    pub fn attach(&self, providers: &mut [Value]) {
        let (held, rescanned) = (lock(&self.held), lock(&self.rescanned));
        for provider in providers {
            let id = provider["instanceId"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            if let Some(snapshots) = held.get(&id) {
                provider["workspaceSnapshots"] = json!(snapshots);
            }
            if let Some(at) = rescanned.get(&id) {
                provider["workspaceRescannedAt"] = at.clone();
            }
        }
    }

    /// `upsertProviderWorkspaceSnapshot`, unless another scan took over or the snapshot changed
    /// since `base`. `changed` tells clients to fetch it again.
    fn publish(
        &self,
        key: &Key,
        claim: &watch::Receiver<bool>,
        base: Option<&Value>,
        next: Value,
        changed: bool,
    ) {
        let running = lock(&self.running);
        let owned = running
            .get(key)
            .is_some_and(|running| running.same_channel(claim));
        if !owned || self.get(&key.0, &key.1).as_ref() != base {
            return;
        }
        let mut held = lock(&self.held);
        if changed {
            let at = next["checkedAt"].clone();
            lock(&self.rescanned).insert(key.0.clone(), at);
        }
        let snapshots = held.entry(key.0.clone()).or_default();
        snapshots.retain(|held| held["cwd"] != key.1.as_str());
        snapshots.push(next);
        let excess = snapshots.len().saturating_sub(MAX_PER_PROVIDER);
        snapshots.drain(..excess);
    }
}

fn snapshot(
    cwd: &str,
    checked_at: &str,
    machine: &Value,
    base: Option<&Value>,
    found: Found,
) -> Value {
    let pending = found.pending.unwrap_or(machine["status"] == "error");
    let commands = match (pending, base) {
        (true, Some(base)) => base["slashCommands"].clone(),
        _ => match found.slash_commands {
            Some(commands) => json!(commands),
            None => machine["slashCommands"].clone(),
        },
    };
    let mut snapshot = json!({"cwd": cwd, "checkedAt": checked_at, "slashCommands": commands});
    if pending {
        snapshot["slashCommandsPending"] = json!(true);
    }
    snapshot["skills"] = json!(found.skills);
    match found.models {
        Models::Machine => {}
        Models::Own(models) if json!(models) == machine["models"] => {}
        Models::Own(models) => snapshot["models"] = json!(models),
        Models::Pending => {
            if let Some(models) = base.and_then(|base| base.get("models")) {
                snapshot["models"] = models.clone();
            }
            snapshot["modelsPending"] = json!(true);
        }
    }
    snapshot
}

async fn scan(
    status: &Status,
    driver: &str,
    instance_id: &str,
    instance: Value,
    cwd: &Path,
) -> Option<Found> {
    match driver {
        "claudeAgent" => super::claude_probe::scan(instance, cwd).await,
        "codex" if is_managed(&instance) => {
            match status.managed.resolve(instance_id, &instance).await {
                Ok(runtime) => {
                    let skills = super::status_codex::scan_once(&runtime.entry, cwd).await?;
                    Some(Found::skills(skills))
                }
                // Signed out, there is nothing to find.
                Err(_) => {
                    let snapshot =
                        super::status::cached_snapshot(&status.caches_dir(), instance_id)?;
                    (snapshot["auth"]["status"] == "unauthenticated")
                        .then(|| Found::skills(Vec::new()))
                }
            }
        }
        "codex" => {
            let helpers = &status.codex_helpers;
            let skills = super::status_codex::scan(helpers, instance_id, &instance, cwd).await?;
            Some(Found::skills(skills))
        }
        "cursor" => {
            let cwd = cwd.to_string_lossy().into_owned();
            let probe = move || super::cursor_skills::probe(&cwd);
            let skills = tokio::task::spawn_blocking(probe).await.ok()??;
            Some(Found::skills(skills))
        }
        "fx" => {
            let env = super::acp_flavor::instance_env(&instance);
            let own = env.into_iter().rev().find(|(name, _)| name == "HOME");
            let home = own
                .map(|(_, home)| home)
                .or_else(|| std::env::var("HOME").ok());
            let cwd = cwd.to_owned();
            let probe = move || super::fx_skills::discover(home.as_deref(), &cwd);
            let skills = tokio::task::spawn_blocking(probe).await.ok()?;
            Some(Found::skills(skills))
        }
        "antigravity" => {
            let (skills, slash_commands) = status.antigravity(instance_id)?.scan(cwd).await?;
            Some(Found {
                slash_commands,
                ..Found::skills(skills)
            })
        }
        "opencode" => status_opencode::scan(instance_id, &instance, cwd).await,
        "pi" => {
            let (commands, skills) = status_pi::scan(&instance, cwd).await?;
            Some(Found {
                slash_commands: Some(commands),
                ..Found::skills(skills)
            })
        }
        _ => None,
    }
}

impl Status {
    /// Scans `scan_cwd` for the snapshot of `cwd`, unless a current one is held or a scan is
    /// already running. `fresh` checks the instance first and drops the folder's other snapshots.
    pub async fn refresh_workspace(
        self: &Arc<Self>,
        instance_id: &str,
        cwd: &str,
        scan_cwd: &str,
        fresh: bool,
    ) {
        if fresh {
            let mut held = lock(&self.workspaces.held);
            for (_, snapshots) in held.iter_mut().filter(|(id, _)| *id != instance_id) {
                snapshots.retain(|held| held["cwd"] != cwd);
            }
        }
        let find = |providers: Vec<Value>| {
            let mut providers = providers.into_iter();
            providers.find(|provider| provider["instanceId"] == instance_id)
        };
        let Some(machine) = find(self.providers()) else {
            return;
        };
        let held = self.workspaces.get(instance_id, cwd);
        let usable = held
            .as_ref()
            .is_some_and(|held| !is_pending(held) && is_current(held));
        if machine["enabled"] != true || !scans(&machine) || (!fresh && usable) {
            return;
        }
        let key: Key = (instance_id.to_owned(), cwd.to_owned());
        let kind = if fresh { Scan::Fresh } else { Scan::Asked };
        self.run_scan(key, machine, scan_cwd, kind).await;
    }

    /// `refreshWorkspaceSnapshot` for an instance's own report (`rescan`): it never enrolls a
    /// folder nobody asked for, and clients that keep what they fetched are told when it changed.
    pub(super) async fn rescan_workspace(self: &Arc<Self>, instance_id: &str, cwd: &str) {
        let key: Key = (instance_id.to_owned(), cwd.to_owned());
        // What clients saw before the scan awaited here, which may publish the change already.
        let shown = self.workspaces.get(instance_id, cwd);
        let running = lock(&self.workspaces.running).get(&key).cloned();
        let awaited = running.is_some();
        if let Some(mut running) = running {
            let _ = running.wait_for(|done| *done).await;
        }
        let held = self.workspaces.get(instance_id, cwd);
        if !awaited && held.is_none() {
            return;
        }
        let mut providers = self.providers().into_iter();
        let machine = providers.find(|provider| provider["instanceId"] == instance_id);
        if let Some(machine) =
            machine.filter(|machine| machine["enabled"] == true && scans(machine))
        {
            self.run_scan(key, machine, cwd, Scan::Reported(shown.or(held)))
                .await;
        }
    }

    /// Scans for `key` and waits for it, or for the scan already running.
    async fn run_scan(self: &Arc<Self>, key: Key, machine: Value, scan_cwd: &str, kind: Scan) {
        let fresh = matches!(kind, Scan::Fresh);
        let (done, claim) = watch::channel(false);
        let joined = {
            let mut running = lock(&self.workspaces.running);
            let joined = running.get(&key).filter(|_| !fresh).cloned();
            if joined.is_none() {
                running.insert(key.clone(), claim.clone());
            }
            joined
        };
        let mut waiting = joined.clone().unwrap_or_else(|| claim.clone());
        if joined.is_none() {
            let (status, scan_cwd) = (self.clone(), scan_cwd.to_owned());
            // Detached: a caller that leaves cannot cancel what the others wait for.
            tokio::spawn(async move {
                let checked_at = crate::time::now_iso();
                let mut machine = machine;
                if fresh {
                    super::opencode_server::forget(&key.0).await;
                    let mut providers = status.refresh_only(Some(&key.0)).await.into_iter();
                    if let Some(checked) = providers.find(|p| p["instanceId"] == key.0.as_str()) {
                        machine = checked;
                    }
                }
                let base = status.workspaces.get(&key.0, &key.1);
                let driver = machine["driver"].as_str().unwrap_or_default();
                let instance = status.instance_entry(&key.0);
                if let Some(found) =
                    scan(&status, driver, &key.0, instance, Path::new(&scan_cwd)).await
                {
                    let next = snapshot(&key.1, &checked_at, &machine, base.as_ref(), found);
                    let changed = match &kind {
                        Scan::Reported(shown) => !same_lists(shown.as_ref(), &next),
                        _ => false,
                    };
                    status
                        .workspaces
                        .publish(&key, &claim, base.as_ref(), next, changed);
                    status.publish();
                }
                let mut running = lock(&status.workspaces.running);
                if running
                    .get(&key)
                    .is_some_and(|own| own.same_channel(&claim))
                {
                    running.remove(&key);
                }
                drop(running);
                done.send_replace(true);
            });
        }
        let _ = waiting.wait_for(|done| *done).await;
    }
}

/// Why a folder is scanned.
enum Scan {
    /// A client wants to see it.
    Asked,
    /// A client wants the instance checked with it.
    Fresh,
    /// The instance reported a change of what clients were shown.
    Reported(Option<Value>),
}

fn same_lists(shown: Option<&Value>, next: &Value) -> bool {
    shown.is_some_and(|shown| {
        ["skills", "models", "slashCommands"]
            .iter()
            .all(|key| shown.get(key) == next.get(key))
    })
}

/// `machineCatalogNames`: names and labels keep skill links working until a client has the folder's
/// own catalog.
fn names(provider: &Value) -> (Vec<Value>, Vec<Value>) {
    let list = |key: &str| provider[key].as_array().cloned().unwrap_or_default();
    let commands = list("slashCommands")
        .iter()
        .map(|command| json!({"name": command["name"]}))
        .collect();
    let mut skills = list("skills");
    for skill in skills.iter_mut().filter_map(Value::as_object_mut) {
        skill.remove("description");
        skill.remove("shortDescription");
    }
    (commands, skills)
}

/// `machineCatalogDigest`: changes whenever the full lists do.
fn digest(provider: &Value) -> String {
    let lists = json!([provider["slashCommands"], provider["skills"]]).to_string();
    let hash = sha2::Sha256::digest(lists.as_bytes());
    hash.iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// What a client asked to fetch per folder rather than be sent.
#[derive(Clone, Copy)]
pub struct OnDemand {
    snapshots: bool,
    catalogs: bool,
    digests: bool,
}

impl OnDemand {
    pub fn of(payload: &Value) -> Self {
        Self {
            snapshots: payload["workspaceSnapshotsOnDemand"] == true,
            catalogs: payload["providerCatalogsOnDemand"] == true,
            digests: payload["providerCatalogDigests"] == true,
        }
    }

    /// `withoutWorkspaceSnapshots`, for the clients that fetch them.
    pub fn trim(self, providers: &mut [Value]) {
        if !self.snapshots {
            return;
        }
        for provider in providers {
            if let Some(fields) = provider.as_object_mut() {
                fields.remove("workspaceSnapshots");
            }
            if !self.catalogs || !scans(provider) {
                continue;
            }
            let (commands, skills) = names(provider);
            if self.digests {
                // Compaction is offered before the catalog is loaded.
                let compact = commands.into_iter().filter(|c| c["name"] == "compact");
                provider["catalogDigest"] = json!(digest(provider));
                provider["slashCommands"] = compact.collect();
                provider["skills"] = json!([]);
            } else {
                provider["slashCommands"] = json!(commands);
                provider["skills"] = json!(skills);
            }
        }
    }

    /// The reply to a refresh of one folder: only that instance and that folder's snapshot.
    pub fn reply(
        self,
        providers: Vec<Value>,
        instance_id: &str,
        cwd: &str,
        names_too: bool,
    ) -> Vec<Value> {
        providers
            .into_iter()
            .filter(|provider| provider["instanceId"] == instance_id)
            .map(|mut provider| {
                let per_folder = self.catalogs && scans(&provider);
                let mut held: Vec<Value> = provider["workspaceSnapshots"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|snapshot| snapshot["cwd"] == cwd)
                    .cloned()
                    .collect();
                // A failed scan leaves none; the machine's lists stand in while the client retries.
                if held.is_empty() && per_folder {
                    held.push(json!({"cwd": cwd, "checkedAt": provider["checkedAt"],
                        "slashCommands": provider["slashCommands"], "slashCommandsPending": true,
                        "skills": provider["skills"]}));
                }
                let mut lists = (Vec::new(), Vec::new());
                if per_folder && names_too {
                    lists = names(&provider);
                    provider["catalogDigest"] = json!(digest(&provider));
                }
                provider["models"] = json!([]);
                provider["slashCommands"] = json!(lists.0);
                provider["skills"] = json!(lists.1);
                provider["workspaceSnapshots"] = json!(held);
                provider
            })
            .collect()
    }
}

/// `server.refreshProviders`: what the client asked to have checked again, and the providers
/// it wants back. Fails with a `ProviderSetupError` when a model list cannot be read again.
pub async fn refresh_providers(state: &SharedState, payload: &Value) -> Result<Vec<Value>, Value> {
    let registry = &state.orchestrator.providers;
    let status = &registry.status;
    if payload["modelCatalogOnly"] == true {
        status.refresh_model_catalog().await;
        return Ok(Vec::new());
    }
    let instance_id = payload["instanceId"].as_str();
    let folder = payload["cwd"]
        .as_str()
        .and_then(|cwd| Some((instance_id?, cwd)));
    // The sources belong to no instance, so a refresh of one leaves them alone.
    let sources = async {
        if instance_id.is_none() {
            crate::host::usage_sources::refresh(state).await;
        }
    };
    if payload["limitsOnly"] == true {
        tokio::join!(
            sources,
            status.refresh_limits(instance_id, payload["fresh"] == true)
        );
        return Ok(Vec::new());
    }
    if payload["refreshModels"] == true {
        status.forget_models(instance_id).await;
    }
    sources.await;
    let mut providers = if let Some((instance_id, cwd)) = folder {
        let scan_cwd = worktree_restore::scan_directory(&state.orchestrator.engine, cwd).await;
        let fresh = payload["fresh"] == true;
        status
            .refresh_workspace(instance_id, cwd, &scan_cwd, fresh)
            .await;
        status.providers()
    } else {
        if payload["reloadSecrets"] == true {
            super::reconfigure::reload_secrets(registry, instance_id).await;
        }
        super::auth::refresh(registry, instance_id).await
    };
    if payload["refreshModels"] == true {
        for id in instance_ids(&providers) {
            let Some(instance) = status.antigravity(&id) else {
                continue;
            };
            let is_usable = providers.iter().any(|provider| {
                provider["instanceId"] == id.as_str()
                    && provider["enabled"] == true
                    && provider["installed"] == true
            });
            if is_usable && instance_id.is_none_or(|only| only == id) {
                instance.refresh_models().await.map_err(|detail| {
                    json!({"_tag": "ProviderSetupError", "instanceId": id,
                        "operation": "refresh-models", "detail": detail})
                })?;
                providers = super::auth::refresh(registry, Some(&id)).await;
            }
        }
    }
    if payload["omitProviders"] == true && folder.is_none() {
        return Ok(Vec::new());
    }
    status.attach_workspaces(&mut providers);
    let on_demand = OnDemand::of(payload);
    if !on_demand.snapshots {
        return Ok(providers);
    }
    if payload["usageLimitsCommand"] == true {
        let sources = state.host.usage_sources.subscribe();
        crate::host::usage_sources::with_commands(&mut providers, &sources.borrow());
    }
    Ok(match folder {
        Some((instance_id, cwd)) => {
            let names_too = payload["machineCatalog"] == true;
            on_demand.reply(providers, instance_id, cwd, names_too)
        }
        None => {
            // Only the config stream trims the catalogs too.
            let snapshots_only = OnDemand {
                catalogs: false,
                ..on_demand
            };
            snapshots_only.trim(&mut providers);
            providers
        }
    })
}

fn instance_ids(providers: &[Value]) -> Vec<String> {
    let ids = providers.iter().filter_map(|p| p["instanceId"].as_str());
    ids.map(str::to_owned).collect()
}
