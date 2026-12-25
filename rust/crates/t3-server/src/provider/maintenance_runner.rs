//! `server.updateProvider` (`ProviderMaintenanceRunner.updateProvider`): runs the update command
//! [`super::maintenance`] resolved for a provider instance, with its progress as the snapshot's
//! `updateState` on every instance sharing the installation, then verifies the new version.
//!
//! The command only runs on a user's request. Installers are never killed mid-install: the update
//! outlives a disconnecting caller and has no timeout.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Value, json};

use super::maintenance::{self, Capabilities, UpdateAction};
use super::{Providers, lock};
use crate::orchestration::str_field;
use crate::server_config::read_settings;
use crate::time::now_iso;

const OUTPUT_MAX_BYTES: usize = 10_000;
const PROGRESS_INTERVAL: Duration = Duration::from_secs(1);
const PROGRESS_MAX_LENGTH: usize = 200;
const PARTIAL_LINE_MAX_LENGTH: usize = 4_096;
const OPENCODE_SERVER_RESTART_MESSAGE: &str =
    "OpenCode CLI updated. Restart the configured local OpenCode server to use the new version.";
const UNVERIFIED: &str =
    "Could not verify the latest provider version. Check the network connection and try again.";
const INCOMPATIBLE: &str = "The latest provider version is incompatible with this T3 Code release. Review provider settings.";
const CHANGED: &str = "Provider installation changed. Refresh and try again.";

/// An instance's `updateState` and the version a targeted update asked for.
type UpdateStates = HashMap<String, (Value, Option<String>)>;

/// Per-instance update states.
fn states() -> &'static Mutex<UpdateStates> {
    static STATES: OnceLock<Mutex<UpdateStates>> = OnceLock::new();
    STATES.get_or_init(Mutex::default)
}

/// Installation targets with an update running (`runningTargetsRef`).
fn running_targets() -> &'static Mutex<HashSet<String>> {
    static RUNNING: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    RUNNING.get_or_init(Mutex::default)
}

/// One update at a time per package manager location (`KeyedLock` on the lock key).
fn lock_for(key: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    lock(LOCKS.get_or_init(Mutex::default))
        .entry(key.to_owned())
        .or_default()
        .clone()
}

/// `applyProviderUpdateState` for every snapshot in a provider list; a `current` advisory
/// clears a failed or unchanged latest-version update (`syncProvider`).
pub(crate) fn apply_update_states(providers: &mut [Value]) {
    let mut states = lock(states());
    for provider in providers.iter_mut() {
        let Some(instance_id) = provider["instanceId"].as_str().map(str::to_owned) else {
            continue;
        };
        if provider["versionAdvisory"]["status"] == "current"
            && let Some((state, target)) = states.get(&instance_id)
            && target.is_none()
            && matches!(state["status"].as_str(), Some("unchanged" | "failed"))
        {
            states.remove(&instance_id);
        }
        match states.get(&instance_id) {
            Some((state, _)) => provider["updateState"] = state.clone(),
            None => {
                if let Value::Object(object) = provider {
                    object.remove("updateState");
                }
            }
        }
    }
}

fn update_state(
    status: &str,
    started_at: Option<&str>,
    finished_at: Option<&str>,
    message: Option<&str>,
    output: Option<String>,
) -> Value {
    json!({"status": status, "startedAt": started_at, "finishedAt": finished_at,
        "message": message, "output": output})
}

fn lock_key(capabilities: &Capabilities) -> Option<&str> {
    let command = capabilities.update.as_ref();
    let managed = capabilities.managed.as_ref();
    command
        .map(|update| update.lock_key.as_str())
        .or(managed.map(|_| "antigravity-managed"))
}

/// `installationTargetKey`.
fn target_key(provider: &str, capabilities: &Capabilities) -> Option<String> {
    let mut parts = vec![
        "installation".to_owned(),
        provider.to_owned(),
        lock_key(capabilities)?.to_owned(),
    ];
    if let Some(update) = &capabilities.update {
        parts.push(update.executable.clone());
        parts.extend(update.args.iter().cloned());
    }
    Some(parts.join("\0"))
}

/// `describeCommand`: the executable's name and arguments.
fn describe(command: &UpdateAction) -> String {
    let executable = command
        .executable
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(&command.executable);
    std::iter::once(executable.to_owned())
        .chain(command.args.iter().cloned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// `stripVTControlCharacters` for the escape sequences installers print.
fn strip_vt(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' || c == '\u{9b}' {
            if c == '\u{1b}' && chars.peek() == Some(&']') {
                chars.next();
                while let Some(next) = chars.next() {
                    if next == '\u{7}' {
                        break;
                    }
                    if next == '\u{1b}' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
                continue;
            }
            if c == '\u{1b}' && chars.peek() == Some(&'[') {
                chars.next();
            }
            while let Some(&next) = chars.peek() {
                chars.next();
                if next.is_ascii_alphabetic() || next == '~' {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// `toProgressLine`.
fn progress_line(line: &str) -> Option<String> {
    let trailing_escape = line.ends_with('\u{1b}')
        || line.rfind('\u{1b}').is_some_and(|at| {
            line[at + 1..]
                .strip_prefix('[')
                .is_some_and(|rest| rest.chars().all(|c| c.is_ascii_digit()))
        });
    if trailing_escape {
        return None;
    }
    let text = strip_vt(line)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if text.is_empty() {
        return None;
    }
    Some(if text.chars().count() <= PROGRESS_MAX_LENGTH {
        text
    } else {
        format!(
            "{}…",
            text.chars()
                .take(PROGRESS_MAX_LENGTH - 1)
                .collect::<String>()
        )
    })
}

fn split_lines(text: &str) -> Vec<String> {
    let text = text
        .replace("\u{1b}[1G", "\r")
        .replace("\u{1b}[G", "\r")
        .replace("\u{1b}[0G", "\r")
        .replace("\u{1b}[999D", "\r");
    text.split("\r\n")
        .flat_map(|part| part.split(['\r', '\n']))
        .map(str::to_owned)
        .collect()
}

struct CommandResult {
    stdout: String,
    stderr: String,
    exit_code: Option<i32>,
}

/// `commandOutput`.
fn command_output(result: &CommandResult) -> Option<String> {
    let joined = [result.stderr.as_str(), result.stdout.as_str()]
        .iter()
        .filter(|text| !text.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("\n\n");
    let trimmed = joined.trim();
    (!trimmed.is_empty()).then(|| trimmed.chars().take(OUTPUT_MAX_BYTES).collect())
}

/// `failureReason`: the last line naming an error, else the last line.
fn failure_reason(result: &CommandResult) -> Option<String> {
    let streams: Vec<Vec<String>> = [&result.stderr, &result.stdout]
        .iter()
        .map(|output| {
            split_lines(output)
                .iter()
                .filter_map(|line| progress_line(line))
                .collect()
        })
        .collect();
    streams
        .iter()
        .find_map(|lines| {
            lines
                .iter()
                .rev()
                .find(|line| {
                    let lower = line.to_lowercase();
                    lower.contains("error") || lower.contains("fail")
                })
                .cloned()
        })
        .or_else(|| streams.iter().find_map(|lines| lines.last().cloned()))
}

fn failure_message(result: &CommandResult) -> String {
    let summary = match result.exit_code {
        Some(code) if code != 0 => format!("Update command exited with code {code}"),
        _ => "Update command failed".to_owned(),
    };
    match failure_reason(result) {
        Some(reason) => format!("{summary}: {reason}"),
        None => format!("{summary}."),
    }
}

/// The instances configured for a driver: `(instance id, settings entry, enabled)`.
fn instances_of(providers: &Providers, driver: &str) -> Vec<(String, Value, bool)> {
    let settings = read_settings(&providers.engine().config.settings_path());
    crate::server_config::read_providers(std::path::Path::new("/nonexistent"), &settings)
        .into_iter()
        .filter(|placeholder| placeholder["driver"] == driver)
        .map(|placeholder| {
            let id = str_field(&placeholder, "instanceId")
                .unwrap_or_default()
                .to_owned();
            let instance = settings
                .get("providerInstances")
                .and_then(|instances| instances.get(&id))
                .cloned()
                .unwrap_or(Value::Null);
            (id, instance, placeholder["enabled"] == true)
        })
        .collect()
}

/// `getProviderMaintenanceCapabilitiesForInstance`.
async fn capabilities_for(
    providers: &Providers,
    instance_id: &str,
    driver: &str,
    fresh: bool,
) -> Capabilities {
    let Some((_, instance, _)) = instances_of(providers, driver)
        .into_iter()
        .find(|(id, _, _)| id == instance_id)
    else {
        return maintenance::manual(driver, None, None);
    };
    if let Some(instance) = providers.status.antigravity(instance_id) {
        return instance.maintenance().await;
    }
    let npm_cache = providers.engine().config.caches_dir().join("npm");
    let opencode_v2 =
        (driver == "opencode").then(|| opencode_generation_v2(providers, instance_id));
    maintenance::instance_capabilities(
        instance_id,
        driver,
        &instance,
        &npm_cache,
        opencode_v2.flatten(),
        fresh,
    )
    .await
}

fn opencode_generation_v2(providers: &Providers, instance_id: &str) -> Option<bool> {
    let cached =
        super::status::cached_snapshot(&providers.engine().config.caches_dir(), instance_id)?;
    let version = cached["installedVersion"]
        .as_str()
        .or(cached["version"].as_str())?;
    Some(!version.starts_with("1.") && !version.starts_with("0."))
}

/// `siblingInstances`: the instance and every other one of its driver whose capabilities match.
async fn siblings(
    providers: &Providers,
    instance_id: &str,
    driver: &str,
    enabled_only: bool,
    matches: impl Fn(&Capabilities) -> bool,
) -> Vec<String> {
    let mut ids = vec![instance_id.to_owned()];
    for (id, _, enabled) in instances_of(providers, driver) {
        if id == instance_id || (enabled_only && !enabled) {
            continue;
        }
        if matches(&capabilities_for(providers, &id, driver, false).await) {
            ids.push(id);
        }
    }
    ids
}

fn set_state(
    providers: &Providers,
    instance_ids: &[String],
    state: Option<Value>,
    target: Option<&str>,
) {
    {
        let mut states = lock(states());
        for id in instance_ids {
            match &state {
                Some(state) if state["status"] != "idle" => {
                    states.insert(id.clone(), (state.clone(), target.map(str::to_owned)));
                }
                _ => {
                    states.remove(id);
                }
            }
        }
    }
    providers.status.publish();
}

fn snapshot_of(providers: &Providers, instance_id: &str) -> Option<Value> {
    providers
        .status
        .providers()
        .into_iter()
        .find(|provider| provider["instanceId"] == instance_id)
}

/// `verifyFromRefresh`: the refreshed instance's snapshot with an advisory that must come from a
/// live lookup.
async fn verify(
    providers: &Providers,
    instance_id: &str,
    capabilities: &Capabilities,
) -> Vec<Value> {
    let enable = read_settings(&providers.engine().config.settings_path())
        .get("enableProviderUpdateChecks")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut verified = Vec::new();
    if let Some(mut snapshot) = snapshot_of(providers, instance_id) {
        maintenance::enrich(&mut snapshot, capabilities, enable, false).await;
        verified.push(snapshot);
    }
    verified
}

fn needs_opencode_restart(snapshots: &[Value]) -> bool {
    snapshots.iter().any(|provider| {
        provider["driver"] == "opencode"
            && provider["installedVersion"].is_string()
            && provider["version"].is_string()
            && provider["installedVersion"] != provider["version"]
    })
}

/// `installationGate.update`: waits until no run of these instances is starting or running.
async fn drain(providers: &Providers, instance_ids: &[String]) {
    let engine = providers.engine().clone();
    let mut commits = engine.subscribe();
    loop {
        let ids = instance_ids.to_vec();
        let busy = engine
            .read(move |connection| {
                let mut statement = connection.prepare(
                    "SELECT COUNT(*) FROM orchestration_v2_projection_runs
                     WHERE status IN ('starting', 'running')
                       AND json_extract(payload_json, '$.providerInstanceId') = ?1",
                )?;
                let mut total = 0i64;
                for id in &ids {
                    total += statement.query_row([id], |row| row.get::<_, i64>(0))?;
                }
                Ok(total)
            })
            .await
            .unwrap_or(0);
        if busy == 0 {
            return;
        }
        if commits.recv().await.is_err() {
            return;
        }
    }
}

/// Runs the update command with its output tail as progress (`runProviderMaintenanceCommand`).
async fn run_command(
    update: &UpdateAction,
    on_progress: impl Fn(String) + Send + Sync,
) -> Result<CommandResult, String> {
    use tokio::io::AsyncReadExt;
    let mut env = maintenance::merged_env(&update.env.clone().unwrap_or_default());
    let mut curlrc = None;
    if update.lock_key == maintenance::HOMEBREW_LOCK_KEY
        && !env.iter().any(|(k, _)| k == "HOMEBREW_CURLRC")
    {
        let path = std::env::temp_dir().join(format!("t3-homebrew-curl-{}", uuid::Uuid::new_v4()));
        std::fs::write(
            &path,
            "connect-timeout = 30\nspeed-limit = 1\nspeed-time = 120\n",
        )
        .map_err(|_| "Could not configure Homebrew download timeouts.".to_owned())?;
        env.push(("HOMEBREW_CURLRC".into(), path.display().to_string()));
        curlrc = Some(path);
    }
    let executable = maintenance::resolve_command(&update.executable, &env)
        .unwrap_or_else(|| update.executable.clone());
    let spawned = tokio::process::Command::new(&executable)
        .args(&update.args)
        .env_clear()
        .envs(env)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => {
            if let Some(path) = &curlrc {
                let _ = std::fs::remove_file(path);
            }
            return Err(format!(
                "Failed to run update command {}: {error}",
                update.executable
            ));
        }
    };
    let pending: Arc<Mutex<Option<String>>> = Arc::default();
    let collect = |stream: Option<Box<dyn tokio::io::AsyncRead + Unpin + Send>>,
                   pending: Arc<Mutex<Option<String>>>| async move {
        let Some(mut stream) = stream else {
            return String::new();
        };
        let mut out: Vec<u8> = Vec::new();
        let mut partial = String::new();
        let mut chunk = [0u8; 8192];
        loop {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if out.len() < OUTPUT_MAX_BYTES {
                        out.extend_from_slice(&chunk[..n.min(OUTPUT_MAX_BYTES - out.len())]);
                    }
                    let text = String::from_utf8_lossy(&chunk[..n]);
                    let mut parts = split_lines(&format!("{partial}{text}"));
                    partial = parts.pop().unwrap_or_default();
                    if partial.chars().count() > PARTIAL_LINE_MAX_LENGTH {
                        partial = partial
                            .chars()
                            .rev()
                            .take(PARTIAL_LINE_MAX_LENGTH)
                            .collect::<Vec<_>>()
                            .into_iter()
                            .rev()
                            .collect();
                    }
                    let line = progress_line(&partial)
                        .or_else(|| parts.iter().rev().find_map(|line| progress_line(line)));
                    if let Some(line) = line {
                        *lock(&pending) = Some(line);
                    }
                }
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    let stdout: Option<Box<dyn tokio::io::AsyncRead + Unpin + Send>> =
        child.stdout.take().map(|s| Box::new(s) as _);
    let stderr: Option<Box<dyn tokio::io::AsyncRead + Unpin + Send>> =
        child.stderr.take().map(|s| Box::new(s) as _);
    let reading = async {
        tokio::join!(
            collect(stdout, pending.clone()),
            collect(stderr, pending.clone()),
            child.wait()
        )
    };
    tokio::pin!(reading);
    let mut ticker = tokio::time::interval(PROGRESS_INTERVAL);
    ticker.tick().await;
    let (stdout, stderr, status) = loop {
        tokio::select! {
            done = &mut reading => break done,
            _ = ticker.tick() => {
                if let Some(line) = lock(&pending).take() {
                    on_progress(line);
                }
            }
        }
    };
    if let Some(path) = &curlrc {
        let _ = std::fs::remove_file(path);
    }
    let status = status.map_err(|error| error.to_string())?;
    Ok(CommandResult {
        stdout,
        stderr,
        exit_code: status.code(),
    })
}

fn update_error(provider: &str, reason: &str) -> Value {
    json!({"_tag": "ServerProviderUpdateError", "provider": provider, "reason": reason})
}

/// `updateProvider`: the provider list after the update settles, or a `ServerProviderUpdateError`.
pub(crate) async fn update_provider(
    providers: Arc<Providers>,
    input: &Value,
) -> Result<Value, Value> {
    let provider = str_field(input, "provider").unwrap_or_default().to_owned();
    let instance_id = str_field(input, "instanceId")
        .unwrap_or(&provider)
        .to_owned();
    let target_version = str_field(input, "targetVersion").map(str::to_owned);
    let capabilities = capabilities_for(&providers, &instance_id, &provider, false).await;
    let (Some(lock_key), Some(target)) = (
        lock_key(&capabilities).map(str::to_owned),
        target_key(&provider, &capabilities),
    ) else {
        return Err(update_error(
            &provider,
            "This provider does not support one-click updates.",
        ));
    };
    if !lock(running_targets()).insert(target.clone()) {
        return Err(update_error(
            &provider,
            "An update is already running for this provider.",
        ));
    }
    // Installers cannot be safely killed mid-install, so the update outlives the caller.
    let task = tokio::spawn({
        let providers = providers.clone();
        let target = target.clone();
        async move {
            let result = run_update(
                &providers,
                &provider,
                &instance_id,
                target_version.as_deref(),
                &target,
                &lock_key,
            )
            .await;
            lock(running_targets()).remove(&target);
            result
        }
    });
    let providers_list = task.await.map_err(|_| {
        update_error(
            str_field(input, "provider").unwrap_or_default(),
            "Update command failed.",
        )
    })?;
    Ok(json!({"providers": providers_list}))
}

async fn run_update(
    providers: &Arc<Providers>,
    provider: &str,
    instance_id: &str,
    target_version: Option<&str>,
    target: &str,
    lock_key: &str,
) -> Vec<Value> {
    let same_target = |key: String| {
        move |capabilities: &Capabilities| {
            target_key(provider, capabilities).as_deref() == Some(key.as_str())
        }
    };
    let recipients = Arc::new(Mutex::new(
        siblings(
            providers,
            instance_id,
            provider,
            true,
            same_target(target.to_owned()),
        )
        .await,
    ));
    let set = |state: Value| {
        let ids = lock(&recipients).clone();
        set_state(providers, &ids, Some(state), target_version);
    };
    set(update_state(
        "queued",
        None,
        None,
        Some("Waiting for another provider update to finish."),
        None,
    ));
    let key_lock = lock_for(lock_key);
    let _guard = key_lock.lock().await;
    let started_at = now_iso();
    let running = |message: &str| {
        set(update_state(
            "running",
            Some(&started_at),
            None,
            Some(message),
            None,
        ));
    };
    let finish = |status: &str, message: &str, output: Option<String>| {
        set(update_state(
            status,
            Some(&started_at),
            Some(&now_iso()),
            Some(message),
            output,
        ));
        providers.status.providers()
    };
    running("Checking for the latest version");

    let fresh = capabilities_for(providers, instance_id, provider, true).await;
    if self::lock_key(&fresh) != Some(lock_key) {
        return finish("failed", CHANGED, None);
    }
    let fresh_target = target_key(provider, &fresh);
    if let Some(fresh_target) = fresh_target.as_deref().filter(|key| *key != target) {
        let previous = lock(&recipients).clone();
        let next = siblings(
            providers,
            instance_id,
            provider,
            true,
            same_target(fresh_target.to_owned()),
        )
        .await;
        let dropped: Vec<String> = previous
            .into_iter()
            .filter(|id| !next.contains(id))
            .collect();
        set_state(providers, &dropped, None, None);
        *lock(&recipients) = next;
        running("Checking for the latest version");
    }
    let find_candidate = async || {
        let candidate = match target_version {
            Some(version) => Some(version.to_owned()),
            None => {
                maintenance::invalidate(&fresh);
                maintenance::latest_version(&fresh, false).await
            }
        };
        let is_unverified =
            target_version.is_none() && fresh.verifies_latest && candidate.is_none();
        let compatibility = super::status::compatibility_advisory(provider, candidate.as_deref());
        (candidate, is_unverified, compatibility)
    };
    let (candidate, is_unverified, compatibility) = find_candidate().await;
    let command = match target_version {
        Some(version) => maintenance::targeted_update(&fresh, version),
        None => maintenance::latest_update(&fresh, candidate.as_deref()),
    };
    let compat_status = compatibility
        .as_ref()
        .and_then(|c| c["status"].as_str())
        .unwrap_or_default()
        .to_owned();
    let rejected = match target_version {
        Some(version) => {
            command.is_none()
                || compatibility
                    .as_ref()
                    .and_then(|c| c["recommendedVersion"].as_str())
                    != Some(version)
                || compat_status != "supported"
        }
        None => is_unverified || compat_status == "broken" || compat_status == "unsupported",
    };
    let managed = fresh.managed.as_ref().filter(|_| target_version.is_none());
    if rejected || (command.is_none() && managed.is_none()) {
        let message = if target_version.is_some() {
            "This version is no longer recommended or this installer cannot install a specific version. Refresh provider settings."
        } else if is_unverified {
            UNVERIFIED
        } else {
            INCOMPATIBLE
        };
        return finish("failed", message, None);
    }

    if target_version.is_none() {
        let prior = snapshot_of(providers, instance_id);
        providers.status.refresh_only(Some(instance_id)).await;
        let verified = verify(providers, instance_id, &fresh).await;
        let already_current = prior.is_some_and(|prior| {
            !verified.is_empty()
                && verified.iter().all(|snapshot| {
                    snapshot["checkedAt"] != prior["checkedAt"]
                        && snapshot["installed"] == true
                        && snapshot["status"] != "error"
                        && snapshot["versionAdvisory"]["status"] == "current"
                })
        });
        if already_current {
            let message = if needs_opencode_restart(&verified) {
                OPENCODE_SERVER_RESTART_MESSAGE
            } else {
                "Already up to date."
            };
            return finish("succeeded", message, None);
        }
    }

    let result = if let Some(command) = &command {
        running("Waiting for running provider work to finish.");
        let sharing = siblings(providers, instance_id, provider, false, |capabilities| {
            capabilities
                .update
                .as_ref()
                .is_some_and(|update| update.lock_key == lock_key)
        })
        .await;
        drain(providers, &sharing).await;
        let current = capabilities_for(providers, instance_id, provider, true).await;
        if self::lock_key(&current) != Some(lock_key)
            || target_key(provider, &current) != target_key(provider, &fresh)
        {
            return finish("failed", CHANGED, None);
        }
        if target_version.is_none() && fresh.verifies_latest {
            running("Checking for the latest version");
            let (_, is_unverified, compatibility) = find_candidate().await;
            if is_unverified {
                return finish("failed", UNVERIFIED, None);
            }
            if compatibility.is_some_and(|found| {
                matches!(found["status"].as_str(), Some("broken" | "unsupported"))
            }) {
                return finish("failed", INCOMPATIBLE, None);
            }
        }
        running(&format!("Running {}", describe(command)));
        run_command(command, |line| running(&line)).await
    } else if let Some(managed) = managed {
        // A managed install lands beside the runtime that open sessions hold, so nothing waits.
        running("Installing the latest version");
        let installed = managed.finish(|message| running(message)).await;
        installed
            .map_err(|error| error.detail)
            .map(|()| CommandResult {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: Some(0),
            })
    } else {
        return finish("failed", INCOMPATIBLE, None);
    };
    let result = match result {
        Ok(result) => result,
        Err(message) => return finish("failed", &message, None),
    };
    if result.exit_code != Some(0) {
        eprintln!(
            "provider update command failed: {provider} {} exited {:?}",
            command.as_ref().map(describe).unwrap_or_default(),
            result.exit_code
        );
        return finish("failed", &failure_message(&result), command_output(&result));
    }

    running("Verifying the installed version");
    let verified_caps = capabilities_for(providers, instance_id, provider, true).await;
    maintenance::invalidate(&verified_caps);
    providers.status.reload_catalog().await;
    for (id, _, enabled) in instances_of(providers, provider) {
        if enabled || id == instance_id {
            let caps = capabilities_for(providers, &id, provider, true).await;
            maintenance::invalidate(&caps);
            providers.status.refresh_only(Some(&id)).await;
        }
    }
    let verified = verify(providers, instance_id, &verified_caps).await;
    let could_not_verify = verified.is_empty()
        || verified.iter().any(|snapshot| {
            let installed_version = snapshot
                .get("installedVersion")
                .map_or_else(|| snapshot["version"].as_str(), Value::as_str);
            snapshot["installed"] != true
                || (snapshot["status"] == "error"
                    && (snapshot["auth"]["status"] != "unauthenticated"
                        || !snapshot["version"].is_string()))
                || target_version.is_some_and(|target| {
                    installed_version.map(|v| v.trim_start_matches('v')) != Some(target)
                })
        });
    let startup_failure = verified
        .iter()
        .find(|snapshot| {
            snapshot["status"] == "error"
                && snapshot["message"]
                    .as_str()
                    .is_some_and(|m| !m.trim().is_empty())
        })
        .and_then(|snapshot| snapshot["message"].as_str().map(|m| m.trim().to_owned()));
    let still_outdated = target_version.is_none()
        && verified
            .iter()
            .any(|snapshot| snapshot["versionAdvisory"]["status"] == "behind_latest");
    let message = if could_not_verify {
        match startup_failure {
            Some(failure) => {
                format!("Update command completed, but the provider cannot start: {failure}")
            }
            None => "Update command completed, but T3 Code could not verify the provider version."
                .to_owned(),
        }
    } else if still_outdated {
        "Update command completed, but T3 Code still detects an outdated provider version."
            .to_owned()
    } else if needs_opencode_restart(&verified) {
        OPENCODE_SERVER_RESTART_MESSAGE.to_owned()
    } else {
        "Provider updated.".to_owned()
    };
    let status = if could_not_verify || still_outdated {
        "unchanged"
    } else {
        "succeeded"
    };
    finish(status, &message, command_output(&result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_prefers_error_lines() {
        let result = CommandResult {
            stdout: "ok\n".into(),
            stderr: "npm error code EACCES\nnpm error permission denied\nTry again\n".into(),
            exit_code: Some(243),
        };
        assert_eq!(
            failure_message(&result),
            "Update command exited with code 243: npm error permission denied"
        );
        assert_eq!(
            progress_line("\u{1b}[32m  done \u{1b}[0m"),
            Some("done".into())
        );
    }
}
