//! The Codex T3 installs for managed instances (`apps/server/src/provider/CodexInstallation.ts`):
//! a usable `codex` on PATH, else OpenAI's own release package under `<base>/tools/codex`, checked
//! by SHA-256, with one download at a time and leases that keep a running version in place.

use std::collections::HashMap;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::process::Command;
use tokio::sync::{OnceCell, broadcast, mpsc};
use tokio::task::JoinHandle;

use super::lock;
use super::maintenance::resolve_command;
use super::status::compatibility_advisory;
use super::status_flavors::compare_versions;
use crate::time::now_ms;

const STAGING_STALE_AFTER_MS: i64 = 24 * 60 * 60_000;
const UPDATE_CHECK_INTERVAL_MS: i64 = 60 * 60_000;
const UPDATE_CHECK_TIMEOUT: Duration = Duration::from_secs(20);
const UPSTREAM_LATEST_URL: &str = "https://registry.npmjs.org/@openai/codex/latest";
const RELEASES_URL: &str = "https://github.com/openai/codex/releases/download";
/// An upstream release has no recorded size; current packages are about 160 MB.
const UPSTREAM_MAX_ARCHIVE_BYTES: u64 = 1024 * 1024 * 1024;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(45 * 60);
const VALIDATION_TIMEOUT: Duration = Duration::from_secs(90);
const LOCAL_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const LAUNCHER_TTL_MS: i64 = 5 * 60_000;
const RETRY_AFTER_MS: i64 = 60_000;
const COMPLETE: &str = ".install-complete.json";
const PINNED_VERSION: &str = "0.166.0";

static VERSION: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\d+\.\d+\.\d+(?:-[a-zA-Z0-9.-]+)?$").ok());

fn is_version(text: &str) -> bool {
    VERSION
        .as_ref()
        .is_some_and(|version| version.is_match(text))
}

/// `CodexInstallationError`.
#[derive(Clone, Debug)]
pub(crate) struct InstallError {
    pub operation: &'static str,
    pub detail: String,
}

pub(super) fn failed(operation: &'static str, detail: impl Into<String>) -> InstallError {
    InstallError {
        operation,
        detail: detail.into(),
    }
}

#[derive(Clone, Debug)]
struct Release {
    version: String,
    target: &'static str,
    url: String,
    sha256: String,
    /// `None` for an upstream release, whose package checksum is published without a size.
    archive_bytes: Option<u64>,
}

/// `RELEASES`: the package T3 pins for this platform.
fn pinned_release() -> Option<Release> {
    let (target, sha256, archive_bytes) = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => (
            "aarch64-apple-darwin",
            "55a440cb579f970abe7c79ab181e54b0ea4c419be99f333bbd868eebac9c21f0",
            165_951_869,
        ),
        ("macos", "x86_64") => (
            "x86_64-apple-darwin",
            "1cb65690230be5982c654ba2655e3a3b594dce9c55b780e78bfdfeff829d7ad9",
            180_076_524,
        ),
        ("linux", "aarch64") => (
            "aarch64-unknown-linux-musl",
            "7821b77dda2e6283fb1f63f3165177a271da8833e857cf673c6ca1c9db3bfcc6",
            187_370_368,
        ),
        ("linux", "x86_64") => (
            "x86_64-unknown-linux-musl",
            "1d44b28bc4ac9937d7d3532264baa68a507ce364956a0d4ebb856f331cdee254",
            199_694_962,
        ),
        _ => return None,
    };
    Some(Release {
        version: PINNED_VERSION.to_owned(),
        target,
        url: format!("{RELEASES_URL}/rust-v{PINNED_VERSION}/codex-package-{target}.tar.gz"),
        sha256: sha256.to_owned(),
        archive_bytes: Some(archive_bytes),
    })
}

/// `selectManagedRelease`: a fresh install gets the pin, an existing one the newest release above
/// it; `None` when nothing newer is known.
fn select_release(
    installed: Option<&str>,
    pinned: Option<&Release>,
    upstream: Option<&Release>,
) -> Option<Release> {
    let Some(installed) = installed else {
        return pinned.cloned();
    };
    let mut selected: Option<&Release> = None;
    for candidate in [pinned, upstream].into_iter().flatten() {
        let current = selected.map_or(installed, |release| &release.version);
        if compare_versions(&candidate.version, current).is_gt() {
            selected = Some(candidate);
        }
    }
    selected.cloned()
}

/// A Codex to run (`CodexExecutable`).
#[derive(Clone, Debug)]
pub(crate) struct Executable {
    pub path: String,
    pub version: String,
    /// Its release folder, for one T3 installed.
    managed_directory: Option<PathBuf>,
}

/// `ProviderInstallState`.
#[derive(Clone)]
struct State {
    operation_id: Option<String>,
    phase: &'static str,
    downloaded_bytes: u64,
    total_bytes: Option<u64>,
    version: Option<String>,
    installed_version: Option<String>,
    executable_path: Option<String>,
    /// `None` before it is known, `Some(None)` once it was removed.
    source: Option<Option<&'static str>>,
    can_remove: bool,
    message: Option<String>,
}

impl State {
    fn is_running(&self) -> bool {
        matches!(self.phase, "downloading" | "extracting" | "verifying")
    }

    /// A local Codex is used as is, so only a managed install is ever updated.
    fn managed_version(&self) -> Option<&str> {
        self.installed_version
            .as_deref()
            .filter(|_| self.source == Some(Some("managed")))
    }

    fn wire(&self) -> Value {
        let mut state = json!({"driver": "codex", "operationId": self.operation_id,
            "phase": self.phase, "downloadedBytes": self.downloaded_bytes,
            "totalBytes": self.total_bytes, "version": self.version,
            "installedVersion": self.installed_version, "executablePath": self.executable_path});
        if let Some(source) = self.source {
            state["source"] = json!(source);
        }
        state["canRemove"] = json!(self.can_remove);
        state["message"] = json!(self.message);
        state
    }
}

struct LocalProbe {
    fingerprint: String,
    version: Option<String>,
    expires_at: Option<i64>,
}

#[derive(Default)]
struct Upstream {
    release: Option<Release>,
    checked_at: Option<i64>,
}

pub(crate) struct CodexInstallation {
    directory: PathBuf,
    active_path: PathBuf,
    local_probe_path: PathBuf,
    pinned: Option<Release>,
    state: Mutex<State>,
    changes: broadcast::Sender<Value>,
    /// One of resolving, starting, cancelling, removing and pruning at a time.
    gate: tokio::sync::Mutex<()>,
    checking: tokio::sync::Mutex<()>,
    upstream: Mutex<Upstream>,
    /// Uses of each version folder or local executable.
    leases: Mutex<HashMap<String, usize>>,
    local: Mutex<HashMap<String, LocalProbe>>,
    running: Mutex<Option<(String, JoinHandle<()>)>>,
    prepared: OnceCell<()>,
}

/// Keeps a Codex in place while something runs it (`acquire`).
pub(crate) struct Lease {
    installation: Arc<CodexInstallation>,
    key: String,
    pub executable: Executable,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut leases = lock(&self.installation.leases);
        if let Some(uses) = leases.get_mut(&self.key) {
            *uses -= 1;
            if *uses == 0 {
                leases.remove(&self.key);
            }
        }
    }
}

const INVALID_RECORD: &str = "The managed Codex installation record is invalid. Reinstall Codex.";
const WITHDRAWN: &str = "This Codex release was withdrawn. Check for updates and try again.";
const COULD_NOT_INSTALL: &str =
    "Could not install Codex. Check disk space and directory access, then try again.";

/// A small JSON record, `None` when it cannot be read as one.
fn read_record(path: &Path) -> Result<Value, InstallError> {
    let unreadable = || failed("", String::new());
    let info = std::fs::metadata(path).map_err(|_| unreadable())?;
    if !info.is_file() || info.len() > 8192 {
        return Err(failed("resolve", INVALID_RECORD));
    }
    let text = std::fs::read(path).map_err(|_| unreadable())?;
    serde_json::from_slice(&text).map_err(|_| unreadable())
}

/// `wrapFailure`: an unforeseen failure in the words of the step it stopped.
pub(super) fn or_failed(
    error: InstallError,
    operation: &'static str,
    detail: &str,
) -> InstallError {
    if error.operation.is_empty() {
        failed(operation, detail)
    } else {
        error
    }
}

pub(super) fn unforeseen<E>(_: E) -> InstallError {
    failed("", String::new())
}

pub(super) fn is_executable(info: &std::fs::Metadata) -> bool {
    info.is_file() && info.len() > 0 && info.permissions().mode() & 0o111 != 0
}

fn is_supported(version: &str) -> bool {
    compatibility_advisory("codex", Some(version))
        .is_some_and(|advisory| advisory["status"] == "supported")
}

fn write_new(path: &Path, record: &Value) -> Result<(), InstallError> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(unforeseen)?;
    file.write_all(record.to_string().as_bytes())
        .map_err(unforeseen)
}

/// `runCommand`: what a command printed when it succeeded.
async fn run_command(command: &str, args: &[&str]) -> Result<String, InstallError> {
    let output = Command::new(command)
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(unforeseen)?;
    if !output.status.success() {
        return Err(failed(
            "verify",
            "Could not unpack or start the downloaded Codex package.",
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// `validate`: the runtime starts and is the release it should be.
async fn validate(executable: &Executable) -> Result<(), InstallError> {
    let version = run_command(&executable.path, &["--version"]);
    let version = tokio::time::timeout(VALIDATION_TIMEOUT, version)
        .await
        .map_err(|_| failed("verify", "Codex runtime verification timed out after 90 seconds. Check this environment's server logs for startup errors, then retry installation."))?
        .map_err(|error| or_failed(error, "verify", "The downloaded Codex runtime could not start."))?;
    if version.trim() != format!("codex-cli {}", executable.version) {
        return Err(failed(
            "verify",
            "The downloaded Codex executable has the wrong version.",
        ));
    }
    Ok(())
}

/// `fromDirectory`: an unpacked release that is whole and the one expected.
fn from_directory(
    directory: &Path,
    version: &str,
    target: &str,
) -> Result<Executable, InstallError> {
    let manifest = read_record(&directory.join("codex-package.json"))?;
    if manifest["layoutVersion"] != 1 || !manifest["target"].is_string() {
        return Err(unforeseen(()));
    }
    if manifest["version"] != version
        || manifest["target"] != target
        || manifest["entrypoint"] != "bin/codex"
    {
        return Err(failed(
            "verify",
            "The downloaded Codex package does not match the expected release.",
        ));
    }
    for name in ["bin/codex", "bin/codex-code-mode-host", "codex-path/rg"] {
        let info = std::fs::metadata(directory.join(name)).map_err(unforeseen)?;
        if !is_executable(&info) {
            return Err(failed(
                "verify",
                "The managed Codex package is incomplete. Reinstall Codex.",
            ));
        }
    }
    Ok(Executable {
        path: directory.join("bin/codex").display().to_string(),
        version: version.to_owned(),
        managed_directory: Some(directory.to_owned()),
    })
}

/// `isLauncherExecutable`: a script or a version manager's shim, whose own file does not show
/// which Codex it runs.
pub(super) fn is_launcher(real: &Path) -> bool {
    use std::io::Read;
    let shim = real.file_name().and_then(|name| name.to_str());
    if shim.is_some_and(|name| {
        ["volta-shim", "mise", "aqua-proxy"].contains(&name.to_lowercase().as_str())
    }) {
        return true;
    }
    let mut head = [0; 2];
    std::fs::File::open(real).is_ok_and(|mut file| file.read_exact(&mut head).is_ok())
        && head == *b"#!"
}

/// `npmCodexVersion`: npm's bin symlink stays the same across upgrades; its package does not.
fn npm_version(path: &Path, real: &Path) -> Option<String> {
    let beside = path
        .parent()?
        .join("node_modules/@openai/codex/package.json");
    [beside, real.parent()?.join("../package.json")]
        .iter()
        .find_map(|manifest| {
            let package: Value = serde_json::from_slice(&std::fs::read(manifest).ok()?).ok()?;
            (package["name"] == "@openai/codex")
                .then(|| package["version"].as_str().map(str::to_owned))?
        })
}

/// `localBinaryFingerprint`.
pub(super) fn fingerprint(real: &Path, info: &std::fs::Metadata, extra: Option<&str>) -> String {
    let mtime = info.mtime() * 1000 + (info.mtime_nsec() + 500_000) / 1_000_000;
    let (size, ino) = (info.size(), info.ino());
    format!(
        "{}:{size}:{mtime}:{ino}:{}",
        real.display(),
        extra.unwrap_or_default()
    )
}

impl CodexInstallation {
    pub fn new(base_dir: &Path) -> Arc<Self> {
        let directory = base_dir.join("tools").join("codex");
        let pinned = pinned_release();
        Arc::new(Self {
            active_path: directory.join("active.json"),
            directory,
            local_probe_path: base_dir.join("caches").join("codex-local-probe.json"),
            state: Mutex::new(State {
                operation_id: None,
                phase: "idle",
                downloaded_bytes: 0,
                total_bytes: pinned.as_ref().and_then(|release| release.archive_bytes),
                version: pinned.as_ref().map(|release| release.version.clone()),
                installed_version: None,
                executable_path: None,
                source: None,
                can_remove: false,
                message: None,
            }),
            pinned,
            changes: broadcast::channel(256).0,
            gate: tokio::sync::Mutex::default(),
            checking: tokio::sync::Mutex::default(),
            upstream: Mutex::default(),
            leases: Mutex::default(),
            local: Mutex::default(),
            running: Mutex::default(),
            prepared: OnceCell::new(),
        })
    }

    fn update(&self, change: impl FnOnce(&mut State)) -> Value {
        let mut state = lock(&self.state);
        change(&mut state);
        let wire = state.wire();
        let _ = self.changes.send(wire.clone());
        wire
    }

    /// `offer`: what `start` installs next. Clients compare `version` with `installedVersion` to
    /// offer an update.
    fn offer(&self, state: &mut State, installed: Option<&str>) {
        let upstream = lock(&self.upstream);
        let release = select_release(installed, self.pinned.as_ref(), upstream.release.as_ref());
        state.total_bytes = release.as_ref().and_then(|release| release.archive_bytes);
        state.version = release
            .map(|release| release.version)
            .or_else(|| installed.map(str::to_owned));
    }

    /// `completedRelease`.
    fn completed(&self, version: &str) -> Result<Executable, InstallError> {
        if !is_version(version) {
            return Err(unforeseen(()));
        }
        let directory = self.directory.join(version);
        let record = read_record(&directory.join(COMPLETE))?;
        let target = record["target"].as_str().ok_or_else(|| unforeseen(()))?;
        if record["version"] != version {
            return Err(failed(
                "resolve",
                "The managed Codex installation record has the wrong version.",
            ));
        }
        from_directory(&directory, version, target)
    }

    fn active_version(&self) -> Result<String, InstallError> {
        let active = read_record(&self.active_path)?;
        let version = active["version"]
            .as_str()
            .filter(|version| is_version(version));
        version.map(str::to_owned).ok_or_else(|| unforeseen(()))
    }

    /// `keptInstall`: forgets what the catalogue withdrew after it was seen, so the pin replaces
    /// a withdrawn install.
    fn kept(&self, installed: Option<&str>) -> Option<String> {
        let mut upstream = lock(&self.upstream);
        if upstream
            .release
            .as_ref()
            .is_some_and(|release| !is_supported(&release.version))
        {
            upstream.release = None;
        }
        installed
            .filter(|installed| is_supported(installed))
            .map(str::to_owned)
    }

    /// `lookupUpstream`: npm names the latest release, whose GitHub release lists the checksums.
    async fn look_up_upstream(&self) -> Option<Option<Release>> {
        let Some(pinned) = &self.pinned else {
            return Some(None);
        };
        let get = |url: String| async move {
            let client = crate::http_client::builder().build().ok()?;
            let answer = client.get(url).send().await.ok()?;
            answer.error_for_status().ok()
        };
        let latest: Value = get(UPSTREAM_LATEST_URL.to_owned())
            .await?
            .json()
            .await
            .ok()?;
        let version = latest["version"]
            .as_str()
            .filter(|version| is_version(version))?;
        // Managed resolution refuses anything else, so offering it would break sessions.
        if !is_supported(version) {
            return Some(None);
        }
        let release = format!("{RELEASES_URL}/rust-v{version}");
        let checksums = get(format!("{release}/codex-package_SHA256SUMS")).await?;
        let checksums = checksums.text().await.ok()?;
        let file = format!("codex-package-{}.tar.gz", pinned.target);
        // `parseChecksums`.
        let sha256 = checksums.lines().rev().find_map(|line| {
            let (sha256, name) = line.trim().split_once(char::is_whitespace)?;
            let name = name.trim_start();
            let name = name.strip_prefix('*').unwrap_or(name);
            let valid = sha256.len() == 64 && sha256.bytes().all(|byte| byte.is_ascii_hexdigit());
            (valid && name == file).then(|| sha256.to_lowercase())
        });
        Some(sha256.map(|sha256| Release {
            version: version.to_owned(),
            target: pinned.target,
            url: format!("{release}/{file}"),
            sha256,
            archive_bytes: None,
        }))
    }

    /// `checkForUpdate`: a newer Codex release is offered, looked up at most hourly.
    pub async fn check_for_update(&self) {
        let Ok(_checking) = self.checking.try_lock() else {
            return;
        };
        let now = now_ms();
        let due = {
            let mut upstream = lock(&self.upstream);
            let due = upstream
                .checked_at
                .is_none_or(|checked| now - checked >= UPDATE_CHECK_INTERVAL_MS);
            if due {
                // A failed lookup counts too, and keeps whatever release was offered before.
                upstream.checked_at = Some(now);
            }
            due
        };
        if due
            && let Ok(Some(found)) =
                tokio::time::timeout(UPDATE_CHECK_TIMEOUT, self.look_up_upstream()).await
        {
            lock(&self.upstream).release = found;
        }
        let current = lock(&self.state).clone();
        let kept = self.kept(current.managed_version());
        self.update(|state| {
            // A running install already published the release it is installing.
            if !state.is_running() {
                self.offer(state, kept.as_deref());
            }
        });
    }

    /// `resolveManaged`.
    fn resolve_managed(&self) -> Result<Executable, InstallError> {
        let resolve = || {
            let executable = self.completed(&self.active_version()?)?;
            let advisory = compatibility_advisory("codex", Some(&executable.version));
            let advisory = advisory.unwrap_or_default();
            if advisory["status"] == "supported" {
                return Ok(executable);
            }
            let message = advisory["message"].as_str();
            Err(failed(
                "resolve",
                message.unwrap_or("Update the managed Codex installation to continue."),
            ))
        };
        resolve().map_err(|error| {
            or_failed(
                error,
                "resolve",
                "Codex is not installed in T3 Code. Install it to continue.",
            )
        })
    }

    /// `resolveLocal`: the `codex` on PATH when it is whole and this release supports it.
    async fn resolve_local(&self) -> Option<Executable> {
        let path = resolve_command("codex", &std::env::vars().collect())?;
        let real = std::fs::canonicalize(&path).ok()?;
        let managed = std::fs::canonicalize(&self.directory);
        if real.starts_with(managed.unwrap_or_else(|_| self.directory.clone())) {
            return None;
        }
        // Native Codex needs its adjacent host; launchers resolve their own payloads.
        let launcher = is_launcher(&real);
        if !launcher {
            let host = real.parent()?.join("codex-code-mode-host");
            std::fs::metadata(host).ok().filter(is_executable)?;
        }
        let npm = launcher
            .then(|| npm_version(Path::new(&path), &real))
            .flatten();
        let persists = !launcher || npm.is_some();
        let fingerprint = fingerprint(&real, &std::fs::metadata(&path).ok()?, npm.as_deref());
        let version = self.probe_local(&path, fingerprint, persists).await?;
        is_supported(&version).then_some(Executable {
            path,
            version,
            managed_directory: None,
        })
    }

    /// `makeLocalBinaryProbeCache`: the version of an executable that has not changed since it
    /// last told it. A failed check can be temporary, so it is tried again after a while.
    async fn probe_local(&self, path: &str, fingerprint: String, persists: bool) -> Option<String> {
        if let Some(known) = lock(&self.local).get(path)
            && known.fingerprint == fingerprint
            && known.expires_at.is_none_or(|expires| now_ms() < expires)
        {
            return known.version.clone();
        }
        let keep = |version: Option<String>, expires_at| {
            let probe = LocalProbe {
                fingerprint: fingerprint.clone(),
                version: version.clone(),
                expires_at,
            };
            lock(&self.local).insert(path.to_owned(), probe);
            version
        };
        if persists
            && let Ok(text) = std::fs::read(&self.local_probe_path)
            && let Ok(saved) = serde_json::from_slice::<Value>(&text)
            && saved["executablePath"] == path
            && saved["fingerprint"] == fingerprint.as_str()
            && let Some(version) = saved["version"].as_str().filter(|text| is_version(text))
        {
            return keep(Some(version.to_owned()), None);
        }
        let read = async {
            let output = run_command(path, &["--version"]).await.ok()?;
            let version = output.trim().strip_prefix("codex-cli ")?.to_owned();
            if !is_version(&version) || version.contains('-') {
                return None;
            }
            run_command(path, &["app-server", "--help"]).await.ok()?;
            Some(version)
        };
        let version = tokio::time::timeout(LOCAL_PROBE_TIMEOUT, read).await;
        let version = version.ok().flatten();
        if let Some(version) = version.as_ref().filter(|_| persists) {
            if let Some(folder) = self.local_probe_path.parent() {
                let _ = std::fs::create_dir_all(folder);
            }
            let record = json!({"executablePath": path, "fingerprint": fingerprint,
                "version": version});
            let _ = std::fs::write(&self.local_probe_path, record.to_string());
        }
        let ttl = match &version {
            None => Some(RETRY_AFTER_MS),
            Some(_) if persists => None,
            Some(_) => Some(LAUNCHER_TTL_MS),
        };
        keep(version, ttl.map(|ttl| now_ms() + ttl))
    }

    async fn resolve_now(&self) -> Result<Executable, InstallError> {
        match self.resolve_local().await {
            Some(local) => Ok(local),
            None => self.resolve_managed(),
        }
    }

    /// `resolve`.
    pub async fn resolve(self: &Arc<Self>) -> Result<Executable, InstallError> {
        self.prepare().await;
        self.resolve_now().await
    }

    /// `acquire`: a Codex to run, kept in place until the lease is dropped.
    pub async fn acquire(self: &Arc<Self>) -> Result<Lease, InstallError> {
        self.prepare().await;
        let _gate = self.gate.lock().await;
        let executable = self.resolve_now().await?;
        let managed = executable.managed_directory.as_ref();
        let key = managed.map_or_else(
            || executable.path.clone(),
            |directory| directory.display().to_string(),
        );
        *lock(&self.leases).entry(key.clone()).or_default() += 1;
        Ok(Lease {
            installation: self.clone(),
            key,
            executable,
        })
    }

    /// `reuseLocal`.
    async fn reuse_local(&self) -> bool {
        let Some(local) = self.resolve_local().await else {
            return false;
        };
        self.update(|state| {
            state.phase = "succeeded";
            state.source = Some(Some("local"));
            state.operation_id = None;
            state.installed_version = Some(local.version);
            state.executable_path = Some(local.path);
            state.downloaded_bytes = 0;
            state.total_bytes = None;
            state.message = None;
        });
        true
    }

    /// `pruneInactiveReleases`: each update lands in its own folder. The caller holds the gate or
    /// is the only one running.
    fn prune(&self) {
        let (Ok(active), Ok(entries)) = (self.active_version(), std::fs::read_dir(&self.directory))
        else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let directory = self.directory.join(&name);
            let leased = lock(&self.leases).contains_key(&directory.display().to_string());
            if name != active && is_version(&name) && !leased {
                let _ = std::fs::remove_dir_all(directory);
            }
        }
    }

    fn ensure_eligible(&self, release: &Release) -> Result<(), InstallError> {
        let pinned = self.pinned.as_ref();
        if pinned.is_some_and(|pinned| pinned.version == release.version)
            || is_supported(&release.version)
        {
            return Ok(());
        }
        Err(failed("verify", WITHDRAWN))
    }

    /// `activate`: without an await, so a cancel cannot stop it halfway.
    fn activate(&self, release: &Release) -> Result<(), InstallError> {
        let executable = self.completed(&release.version)?;
        let temporary = tempfile::Builder::new()
            .prefix(".active-")
            .tempdir_in(&self.directory)
            .map_err(unforeseen)?;
        let pointer = temporary.path().join("active.json");
        write_new(&pointer, &json!({"version": release.version}))?;
        self.ensure_eligible(release)?;
        std::fs::rename(&pointer, &self.active_path).map_err(unforeseen)?;
        // A busy gate means a session is resolving; the next start or update finishes this.
        if let Ok(_gate) = self.gate.try_lock() {
            self.prune();
        }
        self.show_installed(executable, Some(&release.version));
        Ok(())
    }

    fn show_installed(&self, executable: Executable, offered_over: Option<&str>) {
        self.update(|state| {
            self.offer(state, offered_over);
            state.phase = "succeeded";
            state.source = Some(Some("managed"));
            state.installed_version = Some(executable.version);
            state.executable_path = Some(executable.path);
            state.message = None;
        });
    }

    /// `install`.
    async fn install(&self, release: &Release) -> Result<(), InstallError> {
        std::fs::create_dir_all(&self.directory).map_err(unforeseen)?;
        self.update(|state| state.can_remove = true);
        let destination = self.directory.join(&release.version);
        if destination.exists() {
            let existing = self.completed(&release.version)?;
            let record = read_record(&destination.join(COMPLETE))?;
            if record["sha256"] != release.sha256.as_str() || record["target"] != release.target {
                return Err(failed(
                    "verify",
                    "The existing managed Codex release differs from the official package. Remove it and reinstall.",
                ));
            }
            self.ensure_eligible(release)?;
            validate(&existing).await?;
            return self.activate(release);
        }
        let staging = tempfile::Builder::new()
            .prefix(".install-")
            .tempdir_in(&self.directory)
            .map_err(unforeseen)?;
        let archive = staging.path().join("download.tar.gz");
        let runtime = staging.path().join("runtime");
        std::fs::create_dir(&runtime).map_err(unforeseen)?;
        self.download(release, &archive).await?;
        self.update(|state| {
            state.phase = "extracting";
            state.message = Some("Extracting Codex.".to_owned());
        });
        let archive = archive.display().to_string();
        let entries = run_command("tar", &["-tzf", &archive]).await?;
        let types = run_command("tar", &["-tvzf", &archive]).await?;
        if !are_safe(entries.trim(), types.trim()) {
            return Err(failed(
                "extract",
                "The Codex archive contains unsafe entries.",
            ));
        }
        let into = runtime.display().to_string();
        run_command("tar", &["-xzf", &archive, "-C", &into]).await?;
        self.update(|state| {
            state.phase = "verifying";
            state.message = Some("Checking Codex.".to_owned());
        });
        let executable = from_directory(&runtime, &release.version, release.target)?;
        self.ensure_eligible(release)?;
        validate(&executable).await?;
        let record = json!({"version": release.version, "target": release.target,
            "sha256": release.sha256});
        write_new(&runtime.join(COMPLETE), &record)?;
        std::fs::rename(&runtime, &destination).map_err(unforeseen)?;
        self.activate(release)
    }

    async fn download(&self, release: &Release, archive: &Path) -> Result<(), InstallError> {
        const INTERRUPTED: &str = "The Codex download was interrupted. Check your internet connection, then retry installation.";
        let interrupted = |_| failed("download", INTERRUPTED);
        let client = crate::http_client::builder().build().map_err(interrupted)?;
        let request = client.get(&release.url);
        let mut response = request.send().await.map_err(interrupted)?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            return Err(failed(
                "download",
                format!("The Codex download server returned HTTP {status}. Try again later."),
            ));
        }
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(archive)
            .map_err(unforeseen)?;
        let limit = release.archive_bytes.unwrap_or(UPSTREAM_MAX_ARCHIVE_BYTES);
        let mut hash = Sha256::new();
        let mut downloaded = 0;
        let mut shown_at = now_ms();
        let transfer = async {
            while let Some(chunk) = response.chunk().await.map_err(interrupted)? {
                downloaded += chunk.len() as u64;
                if downloaded > limit {
                    return Err(failed(
                        "download",
                        "The Codex download exceeded the expected release size.",
                    ));
                }
                hash.update(&chunk);
                if now_ms() - shown_at >= 250 || Some(downloaded) == release.archive_bytes {
                    shown_at = now_ms();
                    self.update(|state| state.downloaded_bytes = downloaded);
                }
                file.write_all(&chunk).map_err(unforeseen)?;
            }
            Ok(())
        };
        let transferred = tokio::time::timeout(DOWNLOAD_TIMEOUT, transfer).await;
        transferred.map_err(|_| {
            failed(
                "download",
                "The Codex download timed out. Retry installation.",
            )
        })??;
        let whole = release
            .archive_bytes
            .is_none_or(|bytes| bytes == downloaded);
        if !whole || crate::host::assets::store::hex(&hash.finalize()) != release.sha256 {
            return Err(failed(
                "download",
                "The Codex download failed its size or SHA-256 check. Nothing was installed.",
            ));
        }
        Ok(())
    }

    /// `reverify`: nothing newer is known, so a reinstall checks the runtime in use rather than
    /// replacing it with an older pin.
    async fn reverify(&self) -> Result<(), InstallError> {
        let executable = self.completed(&self.active_version()?)?;
        validate(&executable).await?;
        let kept = self.kept(Some(&executable.version));
        if kept.is_none() {
            self.update(|state| self.offer(state, None));
            return Err(failed("verify", WITHDRAWN));
        }
        self.show_installed(executable, kept.as_deref());
        Ok(())
    }

    /// `start`.
    pub async fn start(self: &Arc<Self>) -> Result<Value, InstallError> {
        self.prepare().await;
        let _gate = self.gate.lock().await;
        self.start_now().await
    }

    async fn start_now(self: &Arc<Self>) -> Result<Value, InstallError> {
        let current = lock(&self.state).clone();
        if current.is_running() {
            return Ok(current.wire());
        }
        if self.reuse_local().await {
            return Ok(lock(&self.state).wire());
        }
        let installed = self.kept(current.managed_version());
        let release = {
            let upstream = lock(&self.upstream);
            select_release(
                installed.as_deref(),
                self.pinned.as_ref(),
                upstream.release.as_ref(),
            )
        };
        if release.is_none() && installed.is_none() {
            let (platform, arch) = (std::env::consts::OS, std::env::consts::ARCH);
            return Err(failed(
                "start",
                format!(
                    "OpenAI does not publish a Codex runtime for {platform}-{arch}. Use a supported remote environment or a custom executable."
                ),
            ));
        }
        let id = uuid::Uuid::new_v4().to_string();
        let next = self.update(|state| {
            state.operation_id = Some(id.clone());
            state.phase = if release.is_some() {
                "downloading"
            } else {
                "verifying"
            };
            state.downloaded_bytes = 0;
            self.offer(state, installed.as_deref());
            let message = if release.is_some() {
                "Downloading Codex."
            } else {
                "Checking Codex."
            };
            state.message = Some(message.to_owned());
        });
        let mut running = lock(&self.running);
        let installation = self.clone();
        let operation = id.clone();
        let work = tokio::spawn(async move {
            let done = match &release {
                Some(release) => installation
                    .install(release)
                    .await
                    .map_err(|error| or_failed(error, "install", COULD_NOT_INSTALL)),
                None => installation.reverify().await.map_err(|error| {
                    let detail =
                        "The installed Codex runtime could not start. Remove it and reinstall.";
                    or_failed(error, "verify", detail)
                }),
            };
            if let Err(error) = done {
                installation.end(&operation, "failed", error.detail);
            }
            let mut running = lock(&installation.running);
            if running.as_ref().is_some_and(|(id, _)| *id == operation) {
                *running = None;
            }
        });
        *running = Some((id, work));
        Ok(next)
    }

    fn end(&self, operation: &str, phase: &'static str, message: String) {
        let is_current = {
            let state = lock(&self.state);
            state.operation_id.as_deref() == Some(operation) && state.phase != "succeeded"
        };
        if is_current {
            self.update(|state| {
                state.phase = phase;
                state.message = Some(message);
            });
        }
    }

    /// `cancel`.
    pub async fn cancel(self: &Arc<Self>, operation: &str) -> Result<Value, InstallError> {
        self.prepare().await;
        let _gate = self.gate.lock().await;
        let current = lock(&self.state).clone();
        if current.operation_id.as_deref() != Some(operation) {
            return Err(failed(
                "cancel",
                "This installation is no longer current. Refresh its status before cancelling.",
            ));
        }
        let work = lock(&self.running).take_if(|(id, _)| id == operation);
        if let Some((_, work)) = work.filter(|_| current.is_running()) {
            work.abort();
            let _ = work.await;
            let message = "Installation cancelled. The previous runtime is unchanged.";
            self.end(operation, "cancelled", message.to_owned());
        }
        Ok(lock(&self.state).wire())
    }

    /// `remove`: `protected` are the executables provider instances name themselves.
    pub async fn remove(self: &Arc<Self>, protected: &[String]) -> Result<Value, InstallError> {
        self.prepare().await;
        let _gate = self.gate.lock().await;
        if lock(&self.state).is_running() || !lock(&self.leases).is_empty() {
            return Err(failed(
                "remove",
                "Stop Codex sessions and sign-in flows before removing its managed runtime.",
            ));
        }
        if let Ok(managed) = std::fs::canonicalize(&self.directory) {
            let inside = |binary: &String| {
                let real = std::fs::canonicalize(binary).or_else(|_| std::path::absolute(binary));
                real.is_ok_and(|real| real != managed && real.starts_with(&managed))
            };
            if protected.iter().any(inside) {
                return Err(failed(
                    "remove",
                    "A provider instance uses a custom path inside managed Codex. Clear that path before removing it.",
                ));
            }
            std::fs::remove_dir_all(&self.directory).map_err(|_| {
                failed("remove", "Could not remove the managed Codex runtime. Check for open processes and try again.")
            })?;
        }
        self.update(|state| {
            self.offer(state, None);
            state.operation_id = None;
            state.phase = "idle";
            state.downloaded_bytes = 0;
            state.installed_version = None;
            state.executable_path = None;
            state.source = Some(None);
            state.can_remove = false;
            state.message = None;
        });
        self.reuse_local().await;
        Ok(lock(&self.state).wire())
    }

    /// The state now and every change.
    pub async fn subscribe(self: &Arc<Self>) -> mpsc::Receiver<Vec<Value>> {
        self.prepare().await;
        let (tx, rx) = mpsc::channel(64);
        let (mut changes, current) = {
            let state = lock(&self.state);
            (self.changes.subscribe(), state.wire())
        };
        tokio::spawn(async move {
            let mut next = current;
            while tx.send(vec![next]).await.is_ok() {
                next = loop {
                    let change = tokio::select! {
                        change = changes.recv() => change,
                        () = tx.closed() => return,
                    };
                    match change {
                        Ok(change) => break change,
                        Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => return,
                    }
                };
            }
        });
        rx
    }

    /// What Node does as the service starts: once, when something first needs a managed Codex.
    async fn prepare(self: &Arc<Self>) {
        let prepared = self.prepared.get_or_init(|| async {
            self.remove_stale_staging();
            if self.reuse_local().await {
                self.prune();
                return;
            }
            if !self.active_path.exists() {
                return;
            }
            let shown = self.active_version().and_then(|version| {
                let executable = self.completed(&version)?;
                let kept = self.kept(Some(&version));
                self.update(|state| {
                    self.offer(state, kept.as_deref());
                    state.installed_version = Some(version.clone());
                    state.executable_path = Some(executable.path);
                    state.source = Some(Some("managed"));
                });
                Ok(version)
            });
            let Ok(version) = shown else {
                self.update(|state| {
                    state.phase = "failed";
                    state.message = Some(
                        "The managed Codex runtime is incomplete. Remove it and reinstall."
                            .to_owned(),
                    );
                });
                return;
            };
            // A supported older runtime still resolves, so a raised pin needs its own update.
            let outdated = self
                .pinned
                .as_ref()
                .is_some_and(|pinned| compare_versions(&version, &pinned.version).is_lt());
            if outdated {
                let _ = self.start_now().await;
            }
            // The install prunes when it activates; now that could delete what it is verifying.
            if !lock(&self.state).is_running() {
                self.prune();
            }
        });
        prepared.await;
    }

    /// Staging folders far older than a download may take are left over from a crash.
    fn remove_stale_staging(&self) {
        let mut can_remove = false;
        if let Ok(entries) = std::fs::read_dir(&self.directory) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let staging = name.starts_with(".install-") || name.starts_with(".active-");
                let modified = entry.metadata().map(|info| info.mtime() * 1000);
                let stale = modified.is_ok_and(|at| now_ms() - at >= STAGING_STALE_AFTER_MS);
                if !(staging && stale && std::fs::remove_dir_all(entry.path()).is_ok()) {
                    can_remove = true;
                }
            }
        } else {
            can_remove = self.directory.exists();
        }
        self.update(|state| state.can_remove = can_remove);
    }
}

/// Whether an archive has only files and folders, all inside the folder it is unpacked in.
fn are_safe(entries: &str, types: &str) -> bool {
    let (entries, types): (Vec<_>, Vec<_>) = (entries.lines().collect(), types.lines().collect());
    entries.len() <= 10_000
        && entries.len() == types.len()
        && types.iter().all(|line| line.starts_with(['-', 'd']))
        && entries.iter().all(|entry| {
            let entry = entry.strip_suffix('/').unwrap_or(entry);
            let unsafe_part = |part: &str| matches!(part, "" | "." | "..") || part.contains(':');
            !entry.contains('\\') && !entry.split('/').any(unsafe_part)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archives_cannot_write_outside_their_folder() {
        assert!(are_safe("bin/\nbin/codex", "drwx bin/\n-rwx bin/codex"));
        for entry in ["/etc/passwd", "../up", "a/../../b", "a//b", "c:/x", "a\\b"] {
            assert!(!are_safe(entry, "-rw- file"), "{entry}");
        }
        assert!(!are_safe("bin/codex", "lrwx bin/codex -> /bin/sh"));
    }
}
