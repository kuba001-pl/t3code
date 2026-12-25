//! An Antigravity instance as its settings describe it (`AntigravityDriver.ts`): which `agy` it
//! runs, its health check, its card, its sign-in and its quota.

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::sync::broadcast;

use super::super::acp_flavor::ConfigState;
use super::super::auth_flow::SetupError;
use super::super::maintenance::{self, Capabilities, UpdateAction};
use super::super::status::{Status, broken_version, compatibility_advisory};
use super::super::{lock, model_manifest};
use super::agent::{Helper, StartError};
use super::card::{self, Card, Checked, Seen};
use super::install::{Executable, Installation, Source, serves_t3};
use super::profile::{Auth, Env};
use super::sign_in::SignIn;
use super::{session_files, skills, usage};
use crate::config::ServerConfig;
use crate::orchestration::native_child_work::profile_dir;

/// `USAGE_REFRESH_INTERVAL_MS`: each read launches agy.
const USAGE_INTERVAL: Duration = Duration::from_secs(5 * 60);
const HEALTH_CHECK_TIMEOUT: Duration = Duration::from_secs(90);
const REFRESH_FAILED: &str =
    "Could not refresh Antigravity models. The previous model list is unchanged.";
const SOCKS: &str = "python-socks is required to use a SOCKS proxy";

/// Which file an executable is, to know a replaced one.
#[derive(Clone, PartialEq)]
struct Identity {
    path: String,
    target: PathBuf,
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
}

impl Identity {
    fn of(path: &str) -> Option<Self> {
        let target = fs::canonicalize(path).ok()?;
        let info = fs::metadata(&target).ok()?;
        Some(Self {
            path: path.to_owned(),
            target,
            device: info.dev(),
            inode: info.ino(),
            size: info.size(),
            modified: (info.mtime(), info.mtime_nsec() / 1_000_000),
        })
    }
}

/// A launch of an executable that only tells its version once it runs.
pub(crate) struct Attempt {
    number: u64,
    identity: Option<Identity>,
}

#[derive(Default)]
struct Attempts {
    next: u64,
    completed: u64,
    /// The last such executable this release refused.
    rejected: Option<(Identity, String)>,
}

/// What the check that shaped the card found.
#[derive(Clone)]
struct Observation {
    executable: Executable,
    path_compatible: bool,
    maintenance: Capabilities,
}

#[derive(Default)]
struct UsageRead {
    last: Option<Instant>,
    running: Option<tokio::task::AbortHandle>,
    /// A session of another account has not published its cleared limits yet.
    clearing: usize,
}

pub(crate) struct Instance {
    pub(super) id: String,
    entry: Value,
    enabled: bool,
    config: ServerConfig,
    status: Weak<Status>,
    pub(super) installation: Arc<Installation>,
    pub(crate) binary: String,
    pub(super) auth: Auth,
    pub(super) env: Env,
    pub(super) user_home: PathBuf,
    pub(crate) profile: PathBuf,
    card: Card,
    attempts: Mutex<Attempts>,
    observation: Mutex<Option<Observation>>,
    usage: Mutex<UsageRead>,
    pub(crate) sign_in: SignIn,
    retired: AtomicBool,
}

/// The instances by id, each with the settings it was built from.
pub(crate) struct Instances {
    config: ServerConfig,
    installation: OnceLock<Arc<Installation>>,
    built: Mutex<HashMap<String, Arc<Instance>>>,
}

/// The instances by id, for a command that only has the settings.
static LATEST: LazyLock<Mutex<HashMap<String, Weak<Instance>>>> = LazyLock::new(Mutex::default);

/// Whether the instance's agent runs `/goal` itself.
pub(crate) fn runs_goals(instance_id: &str) -> bool {
    let latest = lock(&LATEST).get(instance_id).and_then(Weak::upgrade);
    latest.is_some_and(|instance| instance.has_goals())
}

impl Instances {
    pub(crate) fn new(config: &ServerConfig) -> Self {
        Self {
            config: config.clone(),
            installation: OnceLock::new(),
            built: Mutex::default(),
        }
    }

    pub(crate) fn installation(&self) -> &Arc<Installation> {
        self.installation
            .get_or_init(|| Installation::new(&self.config.base_dir))
    }

    /// The instance of a settings entry, rebuilt when the entry changed.
    pub(crate) fn of(&self, status: &Weak<Status>, id: &str, entry: &Value) -> Arc<Instance> {
        let entry = super::super::reconfigure::runtime_entry(entry);
        let mut built = lock(&self.built);
        if let Some(known) = built.get(id).filter(|known| known.entry == entry) {
            return known.clone();
        }
        let installation = self.installation().clone();
        let instance = Instance::new(&self.config, status.clone(), installation, id, entry);
        lock(&LATEST).insert(id.to_owned(), Arc::downgrade(&instance));
        if let Some(old) = built.insert(id.to_owned(), instance.clone()) {
            old.retire();
        }
        instance
    }

    pub(crate) fn remove(&self, id: &str) {
        if let Some(old) = lock(&self.built).remove(id) {
            old.retire();
        }
    }
}

impl Instance {
    fn new(
        config: &ServerConfig,
        status: Weak<Status>,
        installation: Arc<Installation>,
        id: &str,
        entry: Value,
    ) -> Arc<Self> {
        let auth = Auth::of(&entry["config"]);
        let mut env = maintenance::merged_env(&super::super::acp_flavor::instance_env(&entry));
        super::super::vendor_path::append(&mut env);
        let home = super::profile::value(&env, "HOME").filter(|home| !home.is_empty());
        let user_home = home.map_or_else(
            || PathBuf::from(super::super::codex::expand_home("~")),
            PathBuf::from,
        );
        let profile = profile_dir(&config.state_dir, id);
        let enabled = entry["enabled"] != false;
        let cached = super::super::status::cached_snapshot(&config.caches_dir(), id);
        let cached = cached
            .filter(|cached| cached["instanceId"] == id)
            .unwrap_or(Value::Null);
        let card = Card::new(
            enabled,
            &auth,
            profile.join("t3-runtime-modes.json"),
            &cached,
        );
        let binary = entry["config"]["binaryPath"].as_str().unwrap_or_default();
        let binary = binary.trim().to_owned();
        let instance = Arc::new_cyclic(|me| Self {
            id: id.to_owned(),
            binary,
            sign_in: SignIn::new(me.clone(), id, auth.uses_browser()),
            enabled,
            config: config.clone(),
            status,
            installation,
            auth,
            env,
            user_home,
            profile,
            card,
            attempts: Mutex::default(),
            observation: Mutex::default(),
            usage: Mutex::default(),
            retired: AtomicBool::new(false),
            entry,
        });
        instance.clean_up();
        instance.follow_installation();
        instance
    }

    /// What earlier launches unpacked is moved aside now and deleted in the background.
    fn clean_up(&self) {
        let key: String = Sha256::digest(self.id.as_bytes())
            .iter()
            .take(6)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let mut left = Vec::new();
        for folder in [
            self.config.state_dir.join("antigravity-tmp").join(key),
            self.profile.join("antigravity-acp").join("tmp"),
        ] {
            left.extend(session_files::retire_runtime_temp(&folder));
        }
        if !left.is_empty() {
            tokio::task::spawn_blocking(move || {
                for folder in left {
                    let _ = fs::remove_dir_all(folder);
                }
            });
        }
    }

    /// The card names the managed runtime's versions, so it follows them.
    fn follow_installation(self: &Arc<Self>) {
        let instance = Arc::downgrade(self);
        let mut changes = self.installation.changes();
        let mut latest = self.installation.latest();
        latest.mark_unchanged();
        tokio::spawn(async move {
            let versions =
                |state: &Value| (state["version"].clone(), state["installedVersion"].clone());
            let mut known = None;
            loop {
                let changed = tokio::select! {
                    change = changes.recv() => match change {
                        Ok(state) => {
                            let next = Some(versions(&state));
                            let changed = known != next;
                            known = next;
                            changed
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => true,
                        Err(broadcast::error::RecvError::Closed) => return,
                    },
                    change = latest.changed() => {
                        if change.is_err() {
                            return;
                        }
                        true
                    }
                };
                let Some(instance) = instance.upgrade().filter(|instance| !instance.is_retired())
                else {
                    return;
                };
                if changed {
                    instance.publish(false).await;
                }
            }
        });
    }

    fn is_retired(&self) -> bool {
        self.retired.load(Ordering::Relaxed)
    }

    fn retire(&self) {
        self.retired.store(true, Ordering::Relaxed);
        self.stop_usage();
        self.sign_in.close();
    }

    fn checks_for_updates(&self) -> bool {
        let settings = crate::server_config::read_settings(&self.config.settings_path());
        settings.get("enableProviderUpdateChecks") != Some(&Value::Bool(false))
    }

    /// `installation.checkForUpdate`, which looks no more often than it should.
    fn look_for_update(&self) {
        if self.checks_for_updates() {
            let installation = self.installation.clone();
            tokio::spawn(async move { installation.check_for_update().await });
        }
    }

    pub(super) fn attempt(&self, path: &str) -> Attempt {
        let mut attempts = lock(&self.attempts);
        attempts.next += 1;
        Attempt {
            number: attempts.next,
            identity: Identity::of(path),
        }
    }

    /// A late or unversioned handshake does not replace what a newer one told.
    pub(super) fn settle(&self, attempt: &Attempt, version: &str, refused: bool) {
        let mut attempts = lock(&self.attempts);
        if let Some(identity) = &attempt.identity
            && attempt.number > attempts.completed
        {
            attempts.completed = attempt.number;
            attempts.rejected = refused.then(|| (identity.clone(), version.to_owned()));
        }
    }

    /// `runtimeIncompatibility`.
    pub(super) fn incompatibility(&self, executable: &Executable, version: &str) -> Option<String> {
        let action = match executable.source {
            Source::Managed => "Update it in Antigravity setup".to_owned(),
            _ => format!("Update the Antigravity executable at {}", executable.path),
        };
        let advisory = compatibility_advisory("antigravity", Some(version));
        if advisory.is_some_and(|advisory| advisory["status"] == "broken") {
            // The shared text names the update by the program's name.
            let refusal = broken_version("antigravity", "Antigravity", version)?;
            return Some(refusal.replacen("Update Antigravity", &action, 1));
        }
        (!serves_t3(version)).then(|| {
            format!(
                "Antigravity {version} only serves allowlisted editors, not T3 Code. {action} to {} or newer, then retry.",
                super::install::OPEN_MODEL_ACCESS
            )
        })
    }

    /// The managed runtime counts only without a custom path.
    async fn managed_versions(&self) -> Option<(Option<String>, Option<String>)> {
        if self.binary.is_empty() {
            Some(self.installation.versions().await)
        } else {
            None
        }
    }

    /// The local health check: no session is opened, so it says nothing about the account.
    async fn look(&self, deferring: bool) -> Checked {
        let failed = |message: String, missing| Checked::Failed {
            version: None,
            message,
            missing,
        };
        if let Some(issue) = self.auth.issue() {
            return failed(issue.to_owned(), false);
        }
        // Before the runtime is resolved: one this release refuses is still offered its update.
        let managed = self.managed_versions().await;
        let has_managed = matches!(&managed, Some((Some(_), _)));
        if has_managed {
            self.look_for_update();
        }
        let resolved = self.installation.resolve(&self.binary, &self.env).await;
        let executable = match resolved {
            Ok(executable) => executable,
            Err(error) => {
                if !deferring {
                    *lock(&self.observation) = None;
                }
                let detail = error.detail.to_lowercase();
                let missing = [
                    "not installed",
                    "missing",
                    "incomplete",
                    "changed on disk",
                    "does not publish",
                ];
                let missing = missing.iter().any(|text| detail.contains(text));
                return failed(error.detail, missing);
            }
        };
        let on_path = matches!(executable.source, Source::Path);
        let maintenance = if on_path {
            self.path_maintenance(&executable.path)
        } else {
            Capabilities::default()
        };
        if on_path && managed.is_some() && !has_managed {
            self.look_for_update();
        }
        let (remembered, invalidated) = {
            let mut attempts = lock(&self.attempts);
            let mut remembered = None;
            let mut invalidated = None;
            if executable.version.is_none()
                && let Some((identity, version)) = &attempts.rejected
            {
                match Identity::of(&executable.path) {
                    Some(now) if now == *identity => remembered = Some(version.clone()),
                    Some(_) => invalidated = Some(version.clone()),
                    None => {}
                }
            }
            if invalidated.is_some() || executable.version.is_some() {
                attempts.rejected = None;
            }
            (remembered, invalidated)
        };
        let version = executable.version.clone().or(remembered);
        let refused = version
            .as_deref()
            .and_then(|version| self.incompatibility(&executable, version));
        let path_compatible = refused.is_none() && on_path && executable.version.is_some();
        if refused.is_none() || !deferring {
            *lock(&self.observation) = Some(Observation {
                executable,
                path_compatible,
                maintenance,
            });
        }
        match refused {
            Some(message) => Checked::Failed {
                version,
                message,
                missing: false,
            },
            None => Checked::Ready {
                version,
                invalidated,
                generates_text: super::text::is_available(&self.profile),
            },
        }
    }

    /// `checkProvider`, for the server's round of checks. `deferring`: a first failure over a ready
    /// card is told to the caller and not kept.
    pub(crate) async fn check(self: &Arc<Self>, placeholder: Value, deferring: bool) -> Value {
        self.checked(placeholder, deferring, true).await
    }

    async fn checked(
        self: &Arc<Self>,
        placeholder: Value,
        deferring: bool,
        reads_usage: bool,
    ) -> Value {
        if !self.enabled {
            return self.stamped(placeholder, self.card.draft()).await;
        }
        let account = self.card.account();
        let limit = super::super::status::probe_timeout(
            HEALTH_CHECK_TIMEOUT,
            super::profile::value(&self.env, "T3CODE_ANTIGRAVITY_PROBE_TIMEOUT_MS"),
        );
        let checked = tokio::time::timeout(limit, self.look(deferring)).await;
        let checked = checked.unwrap_or_else(|_| Checked::Failed {
            version: None,
            message: format!(
                "Antigravity did not respond to its local health check within {} seconds.",
                limit.as_millis() as f64 / 1000.0
            ),
            missing: false,
        });
        let email = self.account_email();
        let other_account = self.card.is_other_account(email.as_deref());
        if other_account {
            self.reset_usage();
        }
        let mut draft = self
            .card
            .check(&checked, account, email.as_deref(), deferring);
        if reads_usage && matches!(checked, Checked::Ready { .. }) {
            self.read_usage(!other_account);
            // A refused read is known at once, also on the first check, which has no card to add it to.
            let usage = &self.card.draft()["usageLimits"];
            if usage["needsUsageAccess"] == true {
                draft["usageLimits"] = usage.clone();
            }
        }
        self.stamped(placeholder, draft).await
    }

    /// `classifyModels`: the draft as clients get it.
    async fn stamped(&self, mut snapshot: Value, mut draft: Value) -> Value {
        if let Some(models) = draft["models"].as_array_mut() {
            let listed: Vec<String> = models
                .iter()
                .filter_map(|model| model["slug"].as_str().map(str::to_owned))
                .collect();
            let listed: Vec<&str> = listed.iter().map(String::as_str).collect();
            model_manifest::classify("antigravity", models, &|slug| {
                let own = listed.iter().find(|known| **known == slug).copied();
                own.or_else(|| card::legacy_family(&listed, slug))
                    .unwrap_or(slug)
                    .to_owned()
            });
        }
        let observation = lock(&self.observation)
            .clone()
            .filter(|_| draft["installed"] == true);
        let is_path_enough = observation
            .as_ref()
            .is_some_and(|observation| observation.path_compatible);
        let can_install = self.installation.supported && self.binary.is_empty() && !is_path_enough;
        let Some(fields) = snapshot.as_object_mut() else {
            return snapshot;
        };
        fields.shift_remove("message");
        fields.shift_remove("usageLimits");
        if let Value::Object(draft) = draft {
            fields.extend(draft);
        }
        fields.insert(
            "setup".into(),
            json!({"canAuthenticate": true, "canInstall": can_install}),
        );
        fields.shift_remove("versionAdvisory");
        if let Some(advisory) = self.advisory(&snapshot, observation.as_ref()).await {
            snapshot["versionAdvisory"] = advisory;
        }
        snapshot
    }

    /// `withVersionAdvisory`: by whichever runtime T3 resolves.
    async fn advisory(&self, snapshot: &Value, seen: Option<&Observation>) -> Option<Value> {
        if !self.checks_for_updates() {
            return None;
        }
        let (installed, offered) = self.managed_versions().await?;
        let checked_at = snapshot["checkedAt"].clone();
        if let Some(seen) = seen.filter(|seen| matches!(seen.executable.source, Source::Path)) {
            let known = seen.executable.version.as_deref();
            let current = known.or(snapshot["version"].as_str())?;
            let latest = self.installation.latest().borrow().clone()?;
            let maintenance = &seen.maintenance;
            return Some(maintenance::advisory(
                Some(current).filter(|current| !current.is_empty()),
                Some(&latest),
                checked_at,
                maintenance,
            ));
        }
        let (installed, offered) = (installed?, offered?);
        let managed = self.managed_maintenance(Some(offered.clone()));
        Some(maintenance::advisory(
            Some(&installed),
            Some(&offered),
            checked_at,
            &managed,
        ))
    }

    fn managed_maintenance(&self, offered: Option<String>) -> Capabilities {
        Capabilities {
            latest_version: Some(offered),
            managed: Some(self.installation.clone()),
            ..Capabilities::default()
        }
    }

    /// `resolveAntigravityPathMaintenance`: only Google's own standalone install updates itself.
    fn path_maintenance(&self, path: &str) -> Capabilities {
        let manual = |path: &str| maintenance::manual("antigravity", None, Some(path));
        let Ok(real) = fs::canonicalize(path) else {
            return manual(path);
        };
        let shown = real.display().to_string();
        let packaged = [path, &shown]
            .iter()
            .any(|path| maintenance::is_nix_store_path(path))
            || maintenance::is_homebrew_path(&shown)
            || super::super::codex_installation::is_launcher(&real);
        let homes = [
            Some(self.user_home.clone()),
            fs::canonicalize(&self.user_home).ok(),
        ];
        let is_standalone = homes
            .iter()
            .flatten()
            .any(|home| home.join(".local/bin/agy") == real);
        let can_write =
            |path: &Path| rustix::fs::access(path, rustix::fs::Access::WRITE_OK).is_ok();
        if packaged || !is_standalone || !can_write(&real) || !real.parent().is_some_and(can_write)
        {
            return manual(&shown);
        }
        let mut env = self.env.clone();
        env.retain(|(name, _)| name.to_uppercase() != "AGY_CLI_DISABLE_AUTO_UPDATE");
        Capabilities {
            update: Some(UpdateAction {
                command: "agy update".to_owned(),
                executable: shown.clone(),
                args: vec!["update".to_owned()],
                lock_key: format!("antigravity-path:{}", maintenance::normalize(&shown)),
                env: Some(env),
            }),
            latest_version: Some(None),
            lookup: Some(maintenance::Lookup::Antigravity(self.installation.clone())),
            latest_version_cache_key: Some("antigravity-cli-manifest".to_owned()),
            verifies_latest: true,
            ..Capabilities::default()
        }
    }

    /// `resolveMaintenance`: how this instance updates now.
    pub(crate) async fn maintenance(&self) -> Capabilities {
        if !self.binary.is_empty() {
            return Capabilities::default();
        }
        if self.enabled
            && let Ok(executable) = self.installation.resolve("", &self.env).await
            && matches!(executable.source, Source::Path)
        {
            return self.path_maintenance(&executable.path);
        }
        match self.installation.versions().await {
            (Some(_), offered) => self.managed_maintenance(offered),
            _ => Capabilities::default(),
        }
    }

    /// The state clients see becomes the card's. Only a check changes the published limits.
    pub(super) async fn publish(self: &Arc<Self>, with_usage: bool) {
        if self.is_retired() {
            return;
        }
        let Some(status) = self.status.upgrade() else {
            return;
        };
        let placeholder = status.placeholder(&self.id);
        if placeholder.is_null() {
            return;
        }
        let snapshot = self.stamped(placeholder, self.card.draft()).await;
        status.publish_card(&self.id, snapshot, with_usage);
    }

    /// The card's own changes go out in the background.
    fn announce(&self) {
        if let Some(instance) = self.sign_in.instance() {
            tokio::spawn(async move { instance.publish(false).await });
        }
    }

    /// `republish`: a check that publishes the limits, and does not read them again.
    async fn republish(self: &Arc<Self>) {
        let Some(status) = self.status.upgrade() else {
            return;
        };
        let placeholder = status.placeholder(&self.id);
        if placeholder.is_null() || self.is_retired() {
            return;
        }
        let snapshot = self.checked(placeholder, false, false).await;
        status.publish_card(&self.id, snapshot, true);
    }

    fn may_read_usage(&self) -> bool {
        // API keys and Agent Platform have no quota, and the read touches no sign-in for them.
        if !self.auth.uses_browser() {
            return true;
        }
        let entry = super::super::instance_entry(&self.config, &self.id);
        entry["usageAccess"] == "allowed"
    }

    fn account_email(&self) -> Option<String> {
        (self.auth.uses_browser() && self.may_read_usage())
            .then(|| usage::account_email(&self.profile))
            .flatten()
    }

    fn stop_usage(&self) {
        let mut read = lock(&self.usage);
        read.last = None;
        if let Some(running) = read.running.take() {
            running.abort();
        }
    }

    fn reset_usage(&self) {
        self.stop_usage();
        usage::clear(&self.profile);
    }

    /// `refreshUsage`. The read can take half a minute, so nothing waits for it.
    pub(crate) fn read_usage(self: &Arc<Self>, throttled: bool) {
        if !self.enabled {
            return;
        }
        if !self.may_read_usage() {
            self.reset_usage();
            if let (Some(denied), Some(status)) = (self.card.deny_usage(), self.status.upgrade()) {
                status.replace_usage(&self.id, denied);
            }
            return;
        }
        let mut read = lock(&self.usage);
        let is_recent = read
            .last
            .is_some_and(|last| last.elapsed() < USAGE_INTERVAL);
        if read.clearing > 0 || (throttled && is_recent) {
            return;
        }
        read.last = Some(Instant::now());
        if read
            .running
            .as_ref()
            .is_some_and(|task| !task.is_finished())
        {
            return;
        }
        let instance = self.clone();
        let task = tokio::spawn(async move {
            let probed = usage::probe(&instance).await;
            if !instance.may_read_usage() {
                return;
            }
            instance.card.usage_read(probed);
            let publishing = instance.clone();
            tokio::spawn(async move { publishing.republish().await });
        });
        read.running = Some(task.abort_handle());
    }

    /// `snapshot.refreshUsage`: `fresh` when the user asked, which does not wait for the interval.
    pub(crate) async fn refresh_usage(self: &Arc<Self>, fresh: bool) {
        if self.enabled && !self.may_read_usage() {
            self.read_usage(false);
            return;
        }
        if fresh {
            lock(&self.usage).last = None;
        }
        self.read_usage(true);
    }

    /// `onSessionStarted`.
    pub(super) async fn session_started(
        self: &Arc<Self>,
        initialize: &Value,
        setup: &Value,
        cwd: Option<&str>,
        seen: Seen,
    ) {
        if !self.enabled {
            return;
        }
        let account = self.card.account();
        let email = self.account_email();
        let other_account = self.card.is_other_account(email.as_deref());
        if other_account {
            self.reset_usage();
            lock(&self.usage).clearing += 1;
        }
        let reads_usage = self.card.session_started(
            initialize["agentInfo"]["version"].as_str(),
            &ConfigState::from_setup(setup),
            cwd,
            seen,
            super::card::Account {
                count: account,
                email: email.as_deref(),
            },
            super::text::is_available(&self.profile),
        );
        self.publish(false).await;
        if other_account {
            // The cleared limits go out before the new account's are read: a failed read would
            // bring the old ones back under this address.
            let instance = self.clone();
            tokio::spawn(async move {
                instance.republish().await;
                lock(&instance.usage).clearing -= 1;
                if instance.card.draft()["auth"]["status"] != "unauthenticated" {
                    instance.read_usage(false);
                }
            });
        } else if reads_usage {
            self.read_usage(false);
        }
    }

    /// `onConfigOptionsUpdated`.
    pub(super) fn models_changed(&self, options: &[Value], seen: Seen) {
        if self.card.options_changed(options, seen) {
            self.announce();
        }
    }

    /// The options a thread's session answers with when T3 sets one.
    pub(crate) fn options_chosen(&self, options: &[Value]) {
        self.models_changed(options, Seen::Chosen);
    }

    /// `onAvailableCommands`.
    pub(crate) fn commands_changed(&self, commands: &Value, cwd: Option<&str>) {
        let commands = commands.as_array().map(Vec::as_slice).unwrap_or_default();
        self.card.commands_changed(commands, cwd);
        self.announce();
    }

    /// `onSignedOut` and `onAuthRequired`.
    pub(crate) fn signed_out(&self) {
        self.reset_usage();
        self.card.signed_out();
        if let Some(instance) = self.sign_in.instance() {
            tokio::spawn(async move {
                instance.publish(false).await;
                instance.republish().await;
            });
        }
    }

    /// `onSignedIn`: the new sign-in may be another account's.
    pub(super) async fn signed_in(self: &Arc<Self>) {
        self.reset_usage();
        self.card.forget_usage();
        self.republish().await;
    }

    pub(crate) fn has_goals(&self) -> bool {
        self.card.has_goals()
    }

    /// The model the "default" alias asks for: what the picker shows, else the catalogue's.
    pub(crate) async fn default_model(&self) -> Option<String> {
        let shown = self.stamped(json!({}), self.card.draft()).await;
        let shown = shown["models"].as_array().and_then(|models| {
            models
                .iter()
                .find(|model| {
                    let aliases = model["aliases"].as_array();
                    aliases.is_some_and(|names| names.iter().any(|n| n == card::DEFAULT_MODEL))
                })
                .and_then(|model| model["slug"].as_str().map(str::to_owned))
        });
        shown.or_else(|| {
            let catalog = &model_manifest::current()["providers"]["antigravity"];
            catalog["defaults"]["chat"].as_str().map(str::to_owned)
        })
    }

    /// `snapshotForCwd`: the skills and commands of a folder, `None` when they cannot be read.
    pub(crate) async fn scan(
        self: &Arc<Self>,
        cwd: &Path,
    ) -> Option<(Vec<Value>, Option<Vec<Value>>)> {
        let (folder, home) = (cwd.to_owned(), self.user_home.clone());
        let profile = self.profile.clone();
        let discover = move || skills::discover(&folder, &home, &profile);
        let found = tokio::task::spawn_blocking(discover).await.ok()?.ok()?;
        let commands = self.card.scanned(&cwd.display().to_string(), &json!(found));
        let commands = commands.and_then(|commands| commands.as_array().cloned());
        Some((found, commands))
    }

    /// `refreshModels`.
    pub(crate) async fn refresh_models(self: &Arc<Self>) -> Result<(), String> {
        const NO_FOLDER: &str = "Could not create an Antigravity setup workspace.";
        let refresh = self.sign_in.with_process(async {
            let mut session = Helper::start(self, "t3-antigravity-setup-", NO_FOLDER).await?;
            self.publish_catalog(&mut session).await;
            session.close().await;
            Ok(())
        });
        let refreshed = tokio::time::timeout(HEALTH_CHECK_TIMEOUT, refresh).await;
        let Ok(refreshed) = refreshed else {
            return Err(
                "Antigravity model refresh timed out. Try again or check Google sign-in.".into(),
            );
        };
        let Err(error) = refreshed else {
            return Ok(());
        };
        if let StartError::Setup(SetupError { operation, .. }) = &error
            && operation != "runtime"
        {
            // The check reports setup failures too, so it puts this one on the card.
            self.republish().await;
        }
        Err(match error {
            _ if error.wants_sign_in() => {
                "Sign in to Antigravity in provider settings before refreshing models.".to_owned()
            }
            StartError::Setup(SetupError {
                operation, detail, ..
            }) if matches!(
                operation.as_str(),
                "configure" | "resolve" | "start" | "runtime"
            ) =>
            {
                detail
            }
            StartError::Acp {
                error: super::super::acp::AcpError::Rpc { data, .. },
                ..
            } if data["details"]
                .as_str()
                .is_some_and(|text| text.contains(SOCKS)) =>
            {
                format!("{REFRESH_FAILED} Antigravity reported: {SOCKS}")
            }
            _ => REFRESH_FAILED.to_owned(),
        })
    }
}
