//! The Antigravity runtime T3 uses (`AntigravityInstallation.ts`): an `agy` on PATH that this
//! release can run, else Google's own CLI under `<base>/tools/antigravity-acp`, checked by its
//! SHA-512 and by starting it, with one download at a time and leases that keep a running version
//! in place.

use std::collections::HashMap;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256, Sha512};
use tokio::process::Command;
use tokio::sync::{OnceCell, broadcast, mpsc};
use tokio::task::JoinHandle;

use super::super::codex_installation::{
    InstallError, failed, fingerprint, is_executable, is_launcher, or_failed, unforeseen,
};
use super::super::lock;
use super::super::maintenance::resolve_command;
use super::super::status::compatibility_advisory;
use super::super::status_flavors::compare_versions;
use super::profile::{Auth, Env, Profile};
use crate::time::now_ms;

const MANIFESTS: &str =
    "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests";
const DOWNLOADS: &str = "https://storage.googleapis.com/antigravity-public/antigravity-cli";
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(45 * 60);
const VALIDATION_TIMEOUT: Duration = Duration::from_secs(90);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BYTES: u64 = 512 * 1024 * 1024;
const FREE_SPACE_MARGIN: u64 = 256 * 1024 * 1024;
const RECORD_MAX_BYTES: u64 = 8 * 1024;
const UPDATE_CHECK_INTERVAL_MS: i64 = 60 * 60_000;
const LAUNCHER_TTL_MS: i64 = 5 * 60_000;
const RETRY_AFTER_MS: i64 = 60_000;
const COMPLETE: &str = ".install-complete.json";
const CLI: &str = "antigravity";
/// `agy acp` 1.5.1 offers every model to every ACP client; older ones allow only some editors.
pub(crate) const OPEN_MODEL_ACCESS: &str = "1.5.1";

const INVALID_RECORD: &str = "The managed runtime record is invalid. Reinstall Antigravity.";
const INCOMPLETE: &str = "The managed Antigravity runtime is incomplete. Reinstall it.";
const COULD_NOT_READ: &str =
    "Could not read the Antigravity installation. Reinstall it or set a custom executable path.";
const COULD_NOT_ACTIVATE: &str = "Could not activate Antigravity. The previous runtime is unchanged. Check for locked files and try again.";
const COULD_NOT_PUBLISH: &str =
    "Could not publish the Antigravity runtime. The previous release is unchanged. Try again.";
const PROTECTED: &str = "A provider instance has a custom path inside this managed runtime. Clear that path before removing it.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    Override,
    Managed,
    Path,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Executable {
    pub path: String,
    pub source: Source,
    pub version: Option<String>,
    /// Its release folder, for one T3 installed.
    managed: Option<PathBuf>,
}

/// `AntigravityCliReleaseAsset`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Asset {
    version: String,
    url: String,
    sha512: String,
}

impl Asset {
    /// Release folders are named by the start of their checksum.
    fn release_id(&self) -> &str {
        &self.sha512[..64]
    }
}

#[derive(Clone)]
struct State {
    operation_id: Option<String>,
    phase: &'static str,
    downloaded_bytes: u64,
    total_bytes: Option<u64>,
    version: Option<String>,
    installed_version: Option<String>,
    /// `None` until it is known, `Some(None)` once nothing is installed.
    executable_path: Option<Option<String>>,
    source: Option<Option<&'static str>>,
    can_remove: bool,
    message: Option<String>,
}

impl State {
    fn is_running(&self) -> bool {
        matches!(self.phase, "downloading" | "extracting" | "verifying")
    }

    fn wire(&self) -> Value {
        let mut state = json!({"driver": "antigravity", "operationId": self.operation_id,
            "phase": self.phase, "downloadedBytes": self.downloaded_bytes,
            "totalBytes": self.total_bytes, "version": self.version,
            "installedVersion": self.installed_version});
        if let Some(path) = &self.executable_path {
            state["executablePath"] = json!(path);
        }
        if let Some(source) = self.source {
            state["source"] = json!(source);
        }
        state["canRemove"] = json!(self.can_remove);
        state["message"] = json!(self.message);
        state
    }
}

/// What a managed release folder holds.
enum Release {
    Whole(Executable),
    /// A reinstall mends it. A runtime from before the CLI cannot start, but its version lets an
    /// update be offered.
    Broken {
        error: InstallError,
        legacy: Option<String>,
    },
}

#[derive(Clone)]
struct Probe {
    fingerprint: String,
    /// The version, and whether it speaks ACP; `None` when it is not the CLI.
    found: Option<(Option<String>, bool)>,
    expires_at: Option<i64>,
}

enum OnPath {
    Compatible(Executable),
    Incompatible(Executable),
}

pub(crate) struct Installation {
    directory: PathBuf,
    versions: PathBuf,
    active: PathBuf,
    probe_path: PathBuf,
    /// Google publishes a runtime for this platform.
    pub supported: bool,
    asset: Mutex<Option<Asset>>,
    /// The version Google's channel offers and this release accepts.
    latest: tokio::sync::watch::Sender<Option<String>>,
    checked_at: Mutex<Option<i64>>,
    checking: tokio::sync::Mutex<()>,
    state: Mutex<State>,
    changes: broadcast::Sender<Value>,
    /// One of leasing, starting, cancelling, removing and pruning at a time.
    gate: tokio::sync::Mutex<()>,
    leases: Mutex<HashMap<PathBuf, usize>>,
    probes: Mutex<HashMap<String, Probe>>,
    running: Mutex<Option<(String, JoinHandle<()>)>>,
    prepared: OnceCell<()>,
}

/// Keeps a managed runtime in place while something runs it.
pub(crate) struct Lease {
    installation: Arc<Installation>,
    pub executable: Executable,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let Some(directory) = &self.executable.managed else {
            return;
        };
        let mut leases = lock(&self.installation.leases);
        if let Some(uses) = leases.get_mut(directory) {
            *uses -= 1;
            if *uses == 0 {
                leases.remove(directory);
            }
        }
    }
}

/// Node's names for this platform.
fn platform() -> (&'static str, &'static str) {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        os => os,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        arch => arch,
    };
    (os, arch)
}

fn is_supported_platform((os, arch): (&str, &str)) -> bool {
    matches!(os, "darwin" | "linux") && matches!(arch, "x64" | "arm64")
}

fn is_musl((os, arch): (&str, &str)) -> bool {
    let library = if arch == "arm64" {
        "/lib/libc.musl-aarch64.so.1"
    } else {
        "/lib/libc.musl-x86_64.so.1"
    };
    os == "linux" && Path::new(library).exists()
}

/// `antigravityCliTarget`.
fn target((os, arch): (&str, &str), musl: bool) -> String {
    let arch = if arch == "x64" { "amd64" } else { arch };
    format!("{os}_{arch}{}", if musl { "_musl" } else { "" })
}

/// `parseAntigravityCliRelease`: a release whose download is where Google keeps this platform's.
fn parse_release(manifest: &Value, (os, arch): (&str, &str), musl: bool) -> Option<Asset> {
    let version = manifest["version"].as_str()?;
    let numbers = version.split('.').collect::<Vec<_>>();
    let is_number = |part: &&str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    let url = manifest["url"].as_str()?;
    let sha512 = manifest["sha512"].as_str()?;
    let rest = url.strip_prefix(&format!("{DOWNLOADS}/{version}-"))?;
    let (build, file) = rest.split_once('/')?;
    let folder = format!(
        "{os}-{}{}",
        if arch == "arm64" { "arm" } else { "x64" },
        if musl { "-musl" } else { "" }
    );
    let name = format!(
        "cli_{}_{arch}{}.tar.gz",
        if os == "darwin" { "mac" } else { "linux" },
        if musl { "_musl" } else { "" }
    );
    (numbers.len() == 3
        && numbers.iter().all(is_number)
        && is_number(&build)
        && file == format!("{folder}/{name}")
        && sha512.len() == 128
        && sha512.bytes().all(|byte| byte.is_ascii_hexdigit()))
    .then(|| Asset {
        version: version.to_owned(),
        url: url.to_owned(),
        sha512: sha512.to_lowercase(),
    })
}

fn parse_version(output: &str) -> Option<String> {
    static VERSION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:v|agy_acp_server_)?(\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)$").expect("regex")
    });
    Some(VERSION.captures(output.trim())?[1].to_owned())
}

/// `antigravityServesT3Code`: whether a runtime serves T3 Code, not only the editors it allows.
pub(crate) fn serves_t3(version: &str) -> bool {
    let start = version
        .trim()
        .trim_start_matches("agy_acp_server_")
        .trim_start_matches('v');
    let numbers: Vec<u64> = start
        .splitn(3, '.')
        .map_while(|part| {
            let digits = part
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(part.len());
            part[..digits].parse().ok()
        })
        .collect();
    numbers.len() < 3 || numbers >= vec![1, 5, 1]
}

fn is_withdrawn(version: &str) -> bool {
    compatibility_advisory("antigravity", Some(version)).is_some_and(|advisory| {
        matches!(advisory["status"].as_str(), Some("broken" | "unsupported"))
    })
}

fn is_cli(candidate: &Path, real: &Path) -> bool {
    [candidate, real].iter().any(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| matches!(name.to_lowercase().as_str(), "agy" | "antigravity"))
    })
}

fn is_link(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|info| info.file_type().is_symlink())
}

fn is_file_to_run(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|info| info.is_file() && is_executable(&info))
}

/// `hashProbeEnvironment`: what an instance's variables add to the server's, or all of them.
fn hash_env(env: &Env, whole: bool) -> Option<String> {
    let mut entries: Vec<(&String, &String)> = env
        .iter()
        .filter(|(key, value)| whole || std::env::var(key).ok().as_ref() != Some(value))
        .map(|(key, value)| (key, value))
        .collect();
    entries.sort();
    entries.dedup_by_key(|(key, _)| *key);
    if entries.is_empty() {
        return None;
    }
    let digest = Sha256::digest(json!(entries).to_string().as_bytes());
    Some(crate::host::assets::store::hex(&digest))
}

/// Runs `agy` for a check of what it is: its output, and whether a failure may pass.
async fn probe_command(path: &str, args: &[&str], env: &Env) -> Result<String, bool> {
    let mut command = Command::new(path);
    command
        .args(args)
        .env_clear()
        .envs(env.iter().map(|(key, value)| (key, value)))
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(PROBE_TIMEOUT, command.output()).await {
        Ok(Ok(output)) if output.status.success() => {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        }
        // Not a program this system can run.
        Ok(Err(error)) if error.raw_os_error() == Some(8) => Err(false),
        _ => Err(true),
    }
}

/// `proper-lockfile`'s folder beside the managed one, so Node servers honour it too.
struct ManagedLock(PathBuf);

impl Drop for ManagedLock {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.0);
    }
}

impl Installation {
    pub(crate) fn new(base_dir: &Path) -> Arc<Self> {
        let (os, arch) = platform();
        let directory = base_dir
            .join("tools")
            .join("antigravity-acp")
            .join(format!("{os}-{arch}"));
        let can_remove = fs::symlink_metadata(&directory).is_ok();
        Arc::new(Self {
            versions: directory.join("versions"),
            active: directory.join("active.json"),
            probe_path: base_dir.join("tools").join("antigravity-local-probe.json"),
            directory,
            supported: is_supported_platform((os, arch)),
            asset: Mutex::default(),
            latest: tokio::sync::watch::channel(None).0,
            checked_at: Mutex::default(),
            checking: tokio::sync::Mutex::default(),
            state: Mutex::new(State {
                operation_id: None,
                phase: "idle",
                downloaded_bytes: 0,
                total_bytes: None,
                version: None,
                installed_version: None,
                executable_path: None,
                source: None,
                can_remove,
                message: None,
            }),
            changes: broadcast::channel(256).0,
            gate: tokio::sync::Mutex::default(),
            leases: Mutex::default(),
            probes: Mutex::default(),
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

    pub(crate) fn changes(&self) -> broadcast::Receiver<Value> {
        self.changes.subscribe()
    }

    pub(crate) fn latest(&self) -> tokio::sync::watch::Receiver<Option<String>> {
        self.latest.subscribe()
    }

    /// The managed runtime's version, and the one an install would bring.
    pub(crate) async fn versions(self: &Arc<Self>) -> (Option<String>, Option<String>) {
        self.prepare().await;
        let state = lock(&self.state);
        (state.installed_version.clone(), state.version.clone())
    }

    async fn lock_managed(&self, operation: &'static str) -> Result<ManagedLock, InstallError> {
        const STALE: Duration = Duration::from_secs(30);
        let mut folder = self.directory.as_os_str().to_owned();
        folder.push(".lock");
        let folder = PathBuf::from(folder);
        let mut delay = 25;
        for _ in 0..=60 {
            match fs::create_dir(&folder) {
                Ok(()) => return Ok(ManagedLock(folder)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let age = fs::metadata(&folder)
                        .and_then(|info| info.modified())
                        .ok()
                        .and_then(|at| at.elapsed().ok());
                    if age.is_some_and(|age| age > STALE) {
                        let _ = fs::remove_dir(&folder);
                        continue;
                    }
                }
                Err(_) => {
                    return Err(failed(
                        operation,
                        "Could not lock the managed Antigravity directory. Try again.",
                    ));
                }
            }
            tokio::time::sleep(Duration::from_millis(delay)).await;
            delay = (delay * 2).min(150);
        }
        Err(failed(
            operation,
            "Another Antigravity installation is already in progress. Try again.",
        ))
    }

    fn ensure_real_root(&self, operation: &'static str) -> Result<(), InstallError> {
        if is_link(&self.directory) || is_link(&self.versions) {
            return Err(failed(
                operation,
                "The managed Antigravity directory is a symbolic link. Remove it and reinstall.",
            ));
        }
        Ok(())
    }

    fn read_record(path: &Path) -> Result<Value, InstallError> {
        let invalid = |_| failed("resolve", INVALID_RECORD);
        let info = fs::metadata(path).map_err(unforeseen)?;
        if !info.is_file() || info.len() > RECORD_MAX_BYTES {
            return Err(invalid(()));
        }
        let text = fs::read(path).map_err(unforeseen)?;
        serde_json::from_slice(&text).map_err(unforeseen)
    }

    fn active_release(&self) -> Result<String, InstallError> {
        let record = Self::read_record(&self.active)?;
        let id = record["releaseId"].as_str().filter(|id| is_release_id(id));
        id.map(str::to_owned).ok_or_else(|| unforeseen(()))
    }

    /// `inspectRelease`.
    fn inspect(&self, id: &str) -> Release {
        let broken = |detail: &str| Release::Broken {
            error: failed("resolve", detail),
            legacy: None,
        };
        let directory = self.versions.join(id);
        let record_path = directory.join(COMPLETE);
        let is_real_folder =
            fs::symlink_metadata(&directory).is_ok_and(|info| info.file_type().is_dir());
        if self.ensure_real_root("resolve").is_err() || !is_real_folder || is_link(&record_path) {
            return broken(INCOMPLETE);
        }
        let Ok(info) = fs::metadata(&record_path) else {
            return broken(INCOMPLETE);
        };
        let record: Option<Value> = (info.is_file() && info.len() <= RECORD_MAX_BYTES)
            .then(|| serde_json::from_slice(&fs::read(&record_path).ok()?).ok())
            .flatten();
        let fields = record.as_ref().and_then(|record| {
            let executable = &record["executable"];
            Some((
                record["releaseId"]
                    .as_str()
                    .filter(|id| is_release_id(id))?,
                record["version"].as_str()?,
                executable["name"].as_str()?,
                executable["bytes"].as_f64()?,
            ))
        });
        let Some((release, version, name, bytes)) = fields else {
            return broken(INVALID_RECORD);
        };
        if release == id && name != CLI {
            return Release::Broken {
                error: failed(
                    "resolve",
                    format!(
                        "Antigravity {version} predates the Antigravity CLI and no longer works with this T3 Code release. Update it in Antigravity setup."
                    ),
                ),
                legacy: Some(version.trim().to_owned()).filter(|version| !version.is_empty()),
            };
        }
        if release != id || bytes <= 0.0 || bytes.fract() != 0.0 || version.trim().is_empty() {
            return broken(INCOMPLETE);
        }
        let path = directory.join(name);
        match fs::symlink_metadata(&path) {
            Ok(info) if info.is_file() && is_executable(&info) => {
                if info.len() != bytes as u64 {
                    return broken(
                        "The managed Antigravity runtime changed on disk. Reinstall it in Antigravity setup.",
                    );
                }
            }
            _ => return broken(INCOMPLETE),
        }
        Release::Whole(Executable {
            path: path.display().to_string(),
            source: Source::Managed,
            version: Some(version.to_owned()),
            managed: Some(directory),
        })
    }

    fn completed(&self, id: &str) -> Result<Executable, InstallError> {
        match self.inspect(id) {
            Release::Whole(executable) => Ok(executable),
            Release::Broken { error, .. } => Err(error),
        }
    }

    /// `lockReleaseDirectory`: keeps agy's own updater from replacing the managed binary in place.
    fn protect(&self, directory: &Path, executable: &Path) -> Result<(), InstallError> {
        let record = directory.join(COMPLETE);
        if self.ensure_real_root("activate").is_err()
            || [directory, executable, &record]
                .iter()
                .any(|path| is_link(path))
        {
            return Err(failed(
                "activate",
                "The managed Antigravity runtime contains an unexpected symbolic link. Reinstall it.",
            ));
        }
        for (path, mode) in [(executable, 0o555), (&record, 0o400), (directory, 0o500)] {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(unforeseen)?;
        }
        Ok(())
    }

    /// Makes a protected folder and those inside it writable again.
    fn unprotect(directory: &Path) {
        if !fs::symlink_metadata(directory).is_ok_and(|info| info.file_type().is_dir()) {
            return;
        }
        let _ = fs::set_permissions(directory, fs::Permissions::from_mode(0o700));
        for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
            Self::unprotect(&entry.path());
        }
    }

    fn remove_folder(directory: &Path) -> std::io::Result<()> {
        if is_link(directory) {
            return fs::remove_file(directory);
        }
        Self::unprotect(directory);
        match fs::remove_dir_all(directory) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    /// The release folder an executable is in, when it is one of T3's.
    fn release_of(&self, real: &Path) -> Option<String> {
        let versions = fs::canonicalize(&self.versions).ok()?;
        let folder = real.parent()?;
        let id = folder.file_name()?.to_str()?;
        (folder.parent() == Some(versions.as_path()) && is_release_id(id)).then(|| id.to_owned())
    }

    /// Every executable `command` can name, in the order PATH offers them.
    fn candidates(command: &str, env: &Env) -> Vec<PathBuf> {
        if command.contains('/') {
            return resolve_command(command, env)
                .and_then(|path| std::path::absolute(path).ok())
                .into_iter()
                .collect();
        }
        super::profile::value(env, "PATH")
            .unwrap_or_default()
            .split(':')
            .filter(|entry| !entry.is_empty())
            .filter_map(|entry| std::path::absolute(Path::new(entry).join(command)).ok())
            .filter(|path| is_file_to_run(path))
            .collect()
    }

    /// `resolveOverride`: a custom executable. Waits for the lock before it says one inside a
    /// managed release is missing, as a repair moves the folder aside for a moment.
    async fn resolve_override(&self, command: &str, env: &Env) -> Result<Executable, InstallError> {
        let external = |path: &Path| Executable {
            path: path.display().to_string(),
            source: Source::Override,
            version: None,
            managed: None,
        };
        let mut held = None;
        loop {
            for candidate in Self::candidates(command, env) {
                let Ok(real) = fs::canonicalize(&candidate) else {
                    continue;
                };
                if !is_file_to_run(&candidate) {
                    continue;
                }
                if let Some(id) = self.release_of(&real) {
                    if held.is_none() {
                        break;
                    }
                    return Ok(Executable {
                        source: Source::Override,
                        ..self.completed(&id)?
                    });
                }
                // Version managers' shims work by the name they are called by, so links stay.
                if is_cli(&candidate, &real) {
                    return Ok(external(&candidate));
                }
            }
            if held.is_some() || !self.directory.exists() {
                return Err(failed(
                    "resolve",
                    "The custom Antigravity executable is missing or not executable, or it is not the agy CLI.",
                ));
            }
            held = Some(self.lock_managed("resolve").await?);
        }
    }

    /// `probeExternalVersion`.
    async fn probe(&self, path: &Path, real: &Path, env: &Env) -> Option<(String, bool)> {
        let launcher = is_launcher(real);
        // Instances share the answers, so they count only for what can change them.
        let hash = hash_env(env, launcher);
        let path = path.display().to_string();
        let key = match &hash {
            Some(hash) => format!("{path}\0{hash}"),
            None => path.clone(),
        };
        let fingerprint = fingerprint(real, &fs::metadata(&path).ok()?, hash.as_deref());
        let known = lock(&self.probes).get(&key).cloned().filter(|known| {
            known.fingerprint == fingerprint
                && known.expires_at.is_none_or(|expires| now_ms() < expires)
        });
        let found = match known {
            Some(known) => known.found,
            None => {
                let (found, passing) = match self.saved_probe(&path, &fingerprint, launcher) {
                    Some(version) => (Some((Some(version), true)), false),
                    None => ask_version(&path, env).await,
                };
                let whole = matches!(&found, Some((Some(_), true))) && !passing;
                if whole && !launcher {
                    self.save_probe(&path, &fingerprint, &found);
                }
                let ttl = match (whole, launcher) {
                    (false, _) => Some(RETRY_AFTER_MS),
                    (true, true) => Some(LAUNCHER_TTL_MS),
                    (true, false) => None,
                };
                let probe = Probe {
                    fingerprint,
                    found: found.clone(),
                    expires_at: ttl.map(|ttl| now_ms() + ttl),
                };
                lock(&self.probes).insert(key, probe);
                found
            }
        };
        let (version, speaks_acp) = found?;
        Some((version?, speaks_acp))
    }

    fn saved_probe(&self, path: &str, fingerprint: &str, launcher: bool) -> Option<String> {
        let saved: Value = serde_json::from_slice(&fs::read(&self.probe_path).ok()?).ok()?;
        let version = saved["version"].as_str().and_then(parse_version)?;
        (!launcher && saved["executablePath"] == path && saved["fingerprint"] == fingerprint)
            .then_some(version)
    }

    fn save_probe(&self, path: &str, fingerprint: &str, found: &Option<(Option<String>, bool)>) {
        let Some((Some(version), _)) = found else {
            return;
        };
        let record =
            json!({"executablePath": path, "fingerprint": fingerprint, "version": version});
        if let Some(folder) = self.probe_path.parent() {
            let _ = fs::create_dir_all(folder);
        }
        let _ = fs::write(&self.probe_path, record.to_string());
    }

    async fn resolve_path(&self, env: &Env) -> Option<OnPath> {
        let managed = fs::canonicalize(&self.directory).unwrap_or_else(|_| self.directory.clone());
        let (mut incompatible, mut unversioned) = (None, None);
        for candidate in Self::candidates("agy", env) {
            let Ok(real) = fs::canonicalize(&candidate) else {
                continue;
            };
            if real.starts_with(&managed) || !is_cli(&candidate, &real) {
                continue;
            }
            let executable = |version| Executable {
                path: candidate.display().to_string(),
                source: Source::Path,
                version,
                managed: None,
            };
            // A failed or slow check must not hide a CLI; the handshake still tells its version.
            let Some((version, speaks_acp)) = self.probe(&candidate, &real, env).await else {
                unversioned.get_or_insert_with(|| executable(None));
                continue;
            };
            let compatible = !is_withdrawn(&version) && serves_t3(&version);
            match (speaks_acp, compatible) {
                (true, true) => return Some(OnPath::Compatible(executable(Some(version)))),
                (false, true) => {
                    unversioned.get_or_insert_with(|| executable(None));
                }
                // Older CLIs stay known, so that setup can offer `agy update`.
                (_, false) => {
                    incompatible.get_or_insert_with(|| executable(Some(version)));
                }
            }
        }
        incompatible.or(unversioned).map(OnPath::Incompatible)
    }

    async fn resolve_managed(&self) -> Result<Option<Executable>, InstallError> {
        if !self.active.exists() {
            return Ok(None);
        }
        let _held = self.lock_managed("resolve").await?;
        if !self.active.exists() {
            return Ok(None);
        }
        self.ensure_real_root("resolve")?;
        let installed = self.completed(&self.active_release()?)?;
        let version = installed.version.as_deref().unwrap_or_default();
        if is_withdrawn(version) {
            return Err(failed(
                "resolve",
                format!(
                    "Antigravity {version} no longer works with this T3 Code release. Update it in Antigravity setup."
                ),
            ));
        }
        Ok(Some(installed))
    }

    /// `resolve`: a custom path, else a usable `agy` on PATH, else the managed runtime.
    pub(crate) async fn resolve(
        self: &Arc<Self>,
        binary: &str,
        env: &Env,
    ) -> Result<Executable, InstallError> {
        let found = async {
            let custom = super::super::codex::expand_home(binary.trim());
            if !custom.is_empty() {
                return self.resolve_override(&custom, env).await;
            }
            let on_path = self.resolve_path(env).await;
            if let Some(OnPath::Compatible(executable)) = on_path {
                return Ok(executable);
            }
            if let Some(managed) = self.resolve_managed().await? {
                return Ok(managed);
            }
            if let Some(OnPath::Incompatible(executable)) = on_path {
                return Ok(executable);
            }
            let (os, arch) = platform();
            Err(failed(
                "resolve",
                if self.supported {
                    "Antigravity ACP runtime is not installed. Install it in this environment's provider settings or set a custom ACP executable path. The Antigravity app, IDE, and CLI are separate installations.".to_owned()
                } else {
                    format!(
                        "Google does not publish an Antigravity runtime for {os}-{arch}. Use a supported environment or a custom executable."
                    )
                },
            ))
        };
        found
            .await
            .map_err(|error| or_failed(error, "resolve", COULD_NOT_READ))
    }

    /// `resolveCompatiblePath`: the `agy` on the PATH when this release can run it.
    pub(crate) async fn compatible_path(&self, env: &Env) -> Option<Executable> {
        match self.resolve_path(env).await? {
            OnPath::Compatible(executable) => Some(executable),
            OnPath::Incompatible(_) => None,
        }
    }

    pub(crate) fn state(&self) -> Value {
        lock(&self.state).wire()
    }

    /// `acquire`: [`Self::resolve`], kept in place until the lease ends.
    pub(crate) async fn acquire(
        self: &Arc<Self>,
        binary: &str,
        env: &Env,
    ) -> Result<Lease, InstallError> {
        let _gate = self.gate.lock().await;
        let executable = self.resolve(binary, env).await?;
        if let Some(directory) = &executable.managed {
            *lock(&self.leases).entry(directory.clone()).or_default() += 1;
        }
        Ok(Lease {
            installation: self.clone(),
            executable,
        })
    }

    fn eligible(&self) -> Option<Asset> {
        lock(&self.asset)
            .clone()
            .filter(|asset| !is_withdrawn(&asset.version))
    }

    /// `refreshRelease`: Google's current release. The version of its channel, `None` when it
    /// could not be read.
    async fn refresh_release(&self, explicit: bool) -> Option<String> {
        let _checking = self.checking.lock().await;
        if !self.supported {
            self.latest.send_replace(None);
            return None;
        }
        let known = || self.latest.borrow().clone();
        let now = now_ms();
        let recent = lock(&self.checked_at).is_some_and(|at| now - at < UPDATE_CHECK_INTERVAL_MS);
        if !explicit && recent {
            return known();
        }
        *lock(&self.checked_at) = Some(now);
        let platform = platform();
        let musl = is_musl(platform);
        let read = async {
            let client = crate::http_client::builder().build().ok()?;
            let url = format!("{MANIFESTS}/{}.json", target(platform, musl));
            let answer = client.get(url).send().await.ok()?.error_for_status().ok()?;
            parse_release(&answer.json().await.ok()?, platform, musl)
        };
        let found = tokio::time::timeout(MANIFEST_TIMEOUT, read)
            .await
            .ok()
            .flatten();
        let Some(asset) = found else {
            let kept = self.eligible().map(|asset| asset.version);
            self.latest.send_replace(kept);
            return None;
        };
        let version = asset.version.clone();
        let withdrawn = is_withdrawn(&version);
        *lock(&self.asset) = (!withdrawn).then_some(asset);
        self.latest
            .send_replace((!withdrawn).then(|| version.clone()));
        if !lock(&self.state).is_running() {
            self.update(|state| {
                let installed = state
                    .installed_version
                    .clone()
                    .filter(|installed| !is_withdrawn(installed));
                state.version = if withdrawn {
                    installed
                } else {
                    state.total_bytes = None;
                    installed
                        .filter(|installed| compare_versions(installed, &version).is_gt())
                        .or_else(|| Some(version.clone()))
                };
            });
        }
        Some(version)
    }

    pub(crate) async fn check_for_update(self: &Arc<Self>) {
        self.prepare().await;
        self.refresh_release(false).await;
    }

    /// `fetchChannelVersion`: read again now, also when it is withdrawn.
    pub(crate) async fn channel_version(self: &Arc<Self>) -> Option<String> {
        self.prepare().await;
        self.refresh_release(true).await
    }

    pub(crate) fn invalidate(&self) {
        *lock(&self.checked_at) = None;
        lock(&self.probes).clear();
    }

    fn ensure_eligible(asset: &Asset) -> Result<(), InstallError> {
        if is_withdrawn(&asset.version) {
            return Err(failed(
                "verify",
                "This Antigravity release was withdrawn. Check for updates and try again.",
            ));
        }
        Ok(())
    }

    /// `writeAndActivate`, for a caller that holds the gate and the managed lock.
    fn activate(&self, asset: &Asset) -> Result<(), InstallError> {
        self.ensure_real_root("activate")?;
        Self::ensure_eligible(asset)?;
        let id = asset.release_id();
        let installed = match self.inspect(id) {
            Release::Whole(executable)
                if executable.version.as_deref() == Some(asset.version.as_str()) =>
            {
                executable
            }
            _ => return Err(failed("activate", COULD_NOT_ACTIVATE)),
        };
        self.protect(&self.versions.join(id), Path::new(&installed.path))?;
        let pointer = tempfile::Builder::new()
            .prefix("active.json.")
            .tempdir_in(&self.directory)
            .map_err(unforeseen)?;
        let contents = pointer.path().join("contents.tmp");
        write_new(&contents, json!({"releaseId": id}).to_string().as_bytes())
            .map_err(unforeseen)?;
        fs::rename(&contents, &self.active).map_err(unforeseen)?;
        self.prune_now(id);
        self.update(|state| {
            state.phase = "succeeded";
            state.source = Some(Some("managed"));
            state.installed_version = Some(asset.version.clone());
            state.executable_path = Some(Some(installed.path));
            state.message = None;
        });
        Ok(())
    }

    fn prune_now(&self, active: &str) {
        for entry in fs::read_dir(&self.versions).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name != active
                && is_release_id(&name)
                && !lock(&self.leases).contains_key(&entry.path())
            {
                let _ = Self::remove_folder(&entry.path());
            }
        }
    }

    async fn activate_whole(&self, asset: &Asset) -> Result<(), InstallError> {
        let _gate = self.gate.lock().await;
        let _held = self.lock_managed("activate").await?;
        self.activate(asset)
            .map_err(|error| or_failed(error, "activate", COULD_NOT_ACTIVATE))
    }

    fn report(&self, phase: &'static str, message: &str) {
        self.update(|state| {
            state.phase = phase;
            state.message = Some(message.to_owned());
        });
    }

    async fn install(&self, asset: &Asset) -> Result<(), InstallError> {
        Self::ensure_eligible(asset)?;
        self.ensure_real_root("install")?;
        fs::create_dir_all(&self.versions).map_err(unforeseen)?;
        self.ensure_real_root("install")?;
        self.update(|state| state.can_remove = true);
        let destination = self.versions.join(asset.release_id());
        if let Release::Whole(existing) = self.inspect(asset.release_id()) {
            if existing.version.as_deref() != Some(asset.version.as_str()) {
                return Err(failed(
                    "verify",
                    "The existing managed release has the wrong version. Remove it before reinstalling.",
                ));
            }
            self.report("verifying", "Checking the installed runtime.");
            validate(&existing, &asset.version).await?;
            return self.activate_whole(asset).await;
        }
        let required = 2 * MAX_BYTES + FREE_SPACE_MARGIN;
        if let Ok(space) = rustix::fs::statvfs(&self.versions)
            && space.f_bavail.saturating_mul(space.f_frsize) < required
        {
            return Err(failed(
                "download",
                format!(
                    "Antigravity needs at least {} MiB of free space to install.",
                    required.div_ceil(1024 * 1024)
                ),
            ));
        }
        let staging = tempfile::Builder::new()
            .prefix(".install-")
            .tempdir_in(&self.versions)
            .map_err(unforeseen)?;
        let archive = staging.path().join("download");
        let runtime = staging.path().join("runtime");
        fs::create_dir(&runtime).map_err(unforeseen)?;
        self.download(asset, &archive).await?;
        self.report("extracting", "Extracting the verified runtime.");
        let executable = runtime.join(CLI);
        extract(&archive, &executable).await?;
        fs::remove_file(&archive).map_err(unforeseen)?;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).map_err(unforeseen)?;
        self.report("verifying", "Checking the downloaded runtime.");
        let staged = Executable {
            path: executable.display().to_string(),
            source: Source::Managed,
            version: Some(asset.version.clone()),
            managed: Some(runtime.clone()),
        };
        validate(&staged, &asset.version).await?;
        let record = json!({
            "releaseId": asset.release_id(),
            "version": asset.version,
            "executable": {
                "name": CLI,
                "bytes": fs::metadata(&executable).map_err(unforeseen)?.len(),
            },
        });
        write_new(&runtime.join(COMPLETE), record.to_string().as_bytes()).map_err(unforeseen)?;
        // The folder itself is protected once it is in place: macOS needs to write to one it moves.
        for (path, mode) in [(&executable, 0o555), (&runtime.join(COMPLETE), 0o400)] {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(unforeseen)?;
        }
        let existing = {
            let _gate = self.gate.lock().await;
            let _held = self.lock_managed("activate").await?;
            self.publish(
                asset,
                &runtime,
                &destination,
                &staging.path().join("displaced"),
            )
            .map_err(|error| or_failed(error, "activate", COULD_NOT_PUBLISH))?
        };
        if let Some(existing) = existing {
            validate(&existing, &asset.version).await?;
            self.activate_whole(asset).await?;
        }
        Ok(())
    }

    /// Moves the checked runtime in place and makes it the active one. The release another server
    /// published meanwhile is returned instead.
    fn publish(
        &self,
        asset: &Asset,
        runtime: &Path,
        destination: &Path,
        displaced: &Path,
    ) -> Result<Option<Executable>, InstallError> {
        self.ensure_real_root("activate")?;
        if fs::symlink_metadata(destination).is_err() {
            fs::rename(runtime, destination).map_err(unforeseen)?;
            return match self.activate(asset) {
                Ok(()) => Ok(None),
                Err(error) => {
                    let _ = Self::remove_folder(destination);
                    Err(or_failed(error, "activate", COULD_NOT_PUBLISH))
                }
            };
        }
        if let Release::Whole(executable) = self.inspect(asset.release_id()) {
            if executable.version.as_deref() != Some(asset.version.as_str()) {
                return Err(failed(
                    "activate",
                    "Another installation published a different Antigravity release.",
                ));
            }
            return Ok(Some(executable));
        }
        // Nobody can lease a broken release, but a session that already runs may hold one.
        if lock(&self.leases).contains_key(destination) {
            return Err(failed(
                "activate",
                "Stop Antigravity sessions and sign-in flows before reinstalling its managed runtime.",
            ));
        }
        // The damaged release moves aside, so that a failure can bring it back.
        if !is_link(destination) {
            Self::unprotect(destination);
        }
        fs::rename(destination, displaced).map_err(|_| {
            failed(
                "activate",
                "Could not replace the damaged Antigravity runtime. Check for open processes and try again.",
            )
        })?;
        if fs::rename(runtime, destination).is_err() {
            let restored = fs::rename(displaced, destination).is_ok();
            return Err(failed(
                "activate",
                if restored {
                    "Could not replace the damaged Antigravity runtime. The previous files were restored. Try again."
                } else {
                    "Could not replace the damaged Antigravity runtime, and the damaged files could not be restored. Reinstall Antigravity."
                },
            ));
        }
        if self.activate(asset).is_err() {
            let restored = Self::remove_folder(destination).is_ok()
                && fs::rename(displaced, destination).is_ok();
            return Err(failed(
                "activate",
                if restored {
                    "Could not activate the repaired Antigravity runtime. The previous files were restored. Try again."
                } else {
                    "Could not activate the repaired Antigravity runtime, and the damaged files could not be restored. Reinstall Antigravity."
                },
            ));
        }
        Self::unprotect(displaced);
        Ok(None)
    }

    async fn download(&self, asset: &Asset, archive: &Path) -> Result<(), InstallError> {
        let interrupted = |_| {
            failed(
                "download",
                "Could not download Antigravity from Google. Check the network connection and any proxy settings, then try again.",
            )
        };
        let checksum = || {
            failed(
                "download",
                "The Antigravity download failed its size or checksum check. Nothing was installed.",
            )
        };
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(archive)
            .map_err(unforeseen)?;
        let mut hash = Sha512::new();
        let transfer = async {
            let client = crate::http_client::builder().build().map_err(interrupted)?;
            let response = client.get(&asset.url).send().await.map_err(interrupted)?;
            let mut response = response.error_for_status().map_err(interrupted)?;
            let total = response
                .content_length()
                .filter(|total| (1..=MAX_BYTES).contains(total));
            if total.is_some() {
                self.update(|state| state.total_bytes = total);
            }
            let (mut downloaded, mut shown_at) = (0, now_ms());
            while let Some(chunk) = response.chunk().await.map_err(interrupted)? {
                downloaded += chunk.len() as u64;
                if downloaded > MAX_BYTES {
                    return Err(checksum());
                }
                hash.update(&chunk);
                if now_ms() - shown_at >= 250 {
                    shown_at = now_ms();
                    self.update(|state| state.downloaded_bytes = downloaded);
                }
                file.write_all(&chunk).map_err(unforeseen)?;
            }
            Ok(())
        };
        tokio::time::timeout(DOWNLOAD_TIMEOUT, transfer)
            .await
            .map_err(|_| interrupted_by_time())??;
        if crate::host::assets::store::hex(&hash.finalize()) != asset.sha512 {
            return Err(checksum());
        }
        Ok(())
    }

    /// `start`: installs Google's current release, or checks the installed one when it is not
    /// older.
    pub(crate) async fn start(self: &Arc<Self>) -> Result<Value, InstallError> {
        self.prepare().await;
        {
            let state = lock(&self.state);
            if state.is_running() {
                return Ok(state.wire());
            }
        }
        self.refresh_release(true).await;
        let _gate = self.gate.lock().await;
        if lock(&self.state).is_running() {
            return Ok(lock(&self.state).wire());
        }
        if !self.supported {
            let (os, arch) = platform();
            return Err(failed(
                "start",
                format!(
                    "Google does not publish an Antigravity runtime for {os}-{arch}. Use a supported remote environment or a custom executable."
                ),
            ));
        }
        let asset = self.eligible();
        let reuse = self
            .resolve_managed()
            .await
            .ok()
            .flatten()
            .filter(|installed| {
                let version = installed.version.as_deref().unwrap_or_default();
                asset
                    .as_ref()
                    .is_none_or(|asset| compare_versions(version, &asset.version).is_gt())
            });
        if asset.is_none() && reuse.is_none() {
            return Err(failed(
                "start",
                "Could not find a native Antigravity CLI release. Check the network connection and try again.",
            ));
        }
        let id = uuid::Uuid::new_v4().to_string();
        let next = self.update(|state| {
            state.operation_id = Some(id.clone());
            state.phase = if reuse.is_some() {
                "verifying"
            } else {
                "downloading"
            };
            state.downloaded_bytes = 0;
            state.total_bytes = None;
            state.version = reuse
                .as_ref()
                .and_then(|reuse| reuse.version.clone())
                .or_else(|| Some(asset.as_ref()?.version.clone()));
            state.source = Some(state.source.flatten());
            state.executable_path = Some(state.executable_path.clone().flatten());
            let message = if reuse.is_some() {
                "Checking the installed runtime."
            } else {
                "Downloading Google's official Antigravity runtime."
            };
            state.message = Some(message.to_owned());
        });
        let installation = self.clone();
        let operation = id.clone();
        let mut running = lock(&self.running);
        let work = tokio::spawn(async move {
            let done = match (reuse, asset) {
                (Some(reuse), _) => installation.verify_installed(reuse).await.map_err(|error| {
                    let detail = "Could not verify the installed Antigravity runtime.";
                    or_failed(error, "verify", detail)
                }),
                (None, Some(asset)) => installation.install(&asset).await.map_err(|error| {
                    let detail = "Could not install Antigravity. Check free disk space and directory access, then try again.";
                    or_failed(error, "install", detail)
                }),
                (None, None) => Ok(()),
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

    async fn verify_installed(&self, installed: Executable) -> Result<(), InstallError> {
        let version = installed.version.clone().unwrap_or_default();
        validate(&installed, &version).await?;
        if is_withdrawn(&version) {
            return Err(failed(
                "verify",
                "This Antigravity release was withdrawn. Check for updates and try again.",
            ));
        }
        self.update(|state| {
            state.phase = "succeeded";
            state.source = Some(Some("managed"));
            state.installed_version = Some(version);
            state.executable_path = Some(Some(installed.path));
            state.message = None;
        });
        Ok(())
    }

    fn end(&self, operation: &str, phase: &'static str, message: String) {
        let is_current = {
            let state = lock(&self.state);
            state.operation_id.as_deref() == Some(operation) && state.phase != "succeeded"
        };
        if !is_current {
            return;
        }
        // A release withdrawn meanwhile cannot be tried again; offer what still can.
        let offered = self.eligible().map(|asset| asset.version);
        self.update(|state| {
            if state.version.as_deref().is_some_and(is_withdrawn) {
                let installed = state.installed_version.clone();
                state.version =
                    offered.or_else(|| installed.filter(|version| !is_withdrawn(version)));
            }
            state.phase = phase;
            state.message = Some(message);
        });
    }

    pub(crate) async fn cancel(self: &Arc<Self>, operation: &str) -> Result<Value, InstallError> {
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
    pub(crate) async fn remove(
        self: &Arc<Self>,
        protected: &[String],
    ) -> Result<Value, InstallError> {
        const COULD_NOT: &str = "Could not remove the managed Antigravity runtime. Check for open processes and try again.";
        self.prepare().await;
        let _gate = self.gate.lock().await;
        if lock(&self.state).is_running() || !lock(&self.leases).is_empty() {
            return Err(failed(
                "remove",
                "Stop Antigravity sessions and sign-in flows before removing its managed runtime.",
            ));
        }
        if fs::symlink_metadata(&self.directory).is_ok() {
            let _held = self.lock_managed("remove").await?;
            if !is_link(&self.directory)
                && let Ok(managed) = fs::canonicalize(&self.directory)
            {
                let inside = |binary: &String| {
                    let real = fs::canonicalize(binary).or_else(|_| std::path::absolute(binary));
                    real.is_ok_and(|real| real != managed && real.starts_with(&managed))
                };
                if protected.iter().any(inside) {
                    return Err(failed("remove", PROTECTED));
                }
            }
            Self::remove_folder(&self.directory).map_err(|_| failed("remove", COULD_NOT))?;
        }
        Ok(self.update(|state| {
            state.operation_id = None;
            state.phase = "idle";
            state.downloaded_bytes = 0;
            state.total_bytes = None;
            state.source = Some(None);
            state.installed_version = None;
            state.executable_path = Some(None);
            state.can_remove = false;
            state.message = None;
        }))
    }

    /// The state now and every change.
    pub(crate) async fn subscribe(self: &Arc<Self>) -> mpsc::Receiver<Vec<Value>> {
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

    /// Ends once the running install does, telling its messages; the error of one that failed.
    pub(crate) async fn finish(
        self: &Arc<Self>,
        mut progress: impl FnMut(&str),
    ) -> Result<(), InstallError> {
        let mut changes = self.changes.subscribe();
        let started = self.start().await?;
        let mut state = started.clone();
        let mut shown = Value::Null;
        while matches!(
            state["phase"].as_str(),
            Some("downloading" | "extracting" | "verifying")
        ) && state["operationId"] == started["operationId"]
        {
            if let Some(message) = state["message"]
                .as_str()
                .filter(|_| state["message"] != shown)
            {
                progress(message);
            }
            shown = state["message"].take();
            state = match changes.recv().await {
                Ok(next) => next,
                Err(broadcast::error::RecvError::Lagged(_)) => lock(&self.state).wire(),
                Err(broadcast::error::RecvError::Closed) => break,
            };
        }
        if state["phase"] == "succeeded" {
            return Ok(());
        }
        let message = state["message"].as_str();
        Err(failed(
            "update",
            message.unwrap_or("Could not update the Antigravity runtime."),
        ))
    }

    /// What Node does as the service starts: once, when something first needs Antigravity.
    async fn prepare(self: &Arc<Self>) {
        let prepared = self.prepared.get_or_init(|| async {
            if !self.active.exists() {
                return;
            }
            let _gate = self.gate.lock().await;
            // Another server at work on it decides; this one resolves again when asked.
            let Ok(_held) = self.lock_managed("activate").await else {
                return;
            };
            let shown = self
                .ensure_real_root("activate")
                .and_then(|()| self.active_release())
                .and_then(|id| match self.inspect(&id) {
                    Release::Whole(executable) => Ok((id, executable)),
                    Release::Broken { error, legacy } => {
                        if legacy.is_some() {
                            self.update(|state| state.installed_version = legacy);
                        }
                        Err(error)
                    }
                });
            match shown {
                Ok((id, executable)) => {
                    let _ = self.protect(&self.versions.join(&id), Path::new(&executable.path));
                    self.update(|state| {
                        state.source = Some(Some("managed"));
                        state.installed_version = executable.version;
                        state.executable_path = Some(Some(executable.path));
                    });
                    self.prune_now(&id);
                }
                Err(error) => {
                    let detail =
                        "The managed Antigravity runtime is incomplete. Remove it and reinstall.";
                    let error = or_failed(error, "activate", detail);
                    self.update(|state| {
                        state.phase = "failed";
                        state.message = Some(error.detail);
                    });
                }
            }
        });
        prepared.await;
    }
}

fn interrupted_by_time() -> InstallError {
    failed(
        "download",
        "Could not download Antigravity from Google. Check the network connection and any proxy settings, then try again.",
    )
}

fn is_release_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn write_new(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(contents)
}

/// The version of a CLI and whether it speaks ACP; `true` when the answer may change by itself.
async fn ask_version(path: &str, env: &Env) -> (Option<(Option<String>, bool)>, bool) {
    let version = match probe_command(path, &["--version"], env).await {
        Err(true) => return (Some((None, false)), true),
        Err(false) => None,
        Ok(output) => parse_version(&output),
    };
    let Some(version) = version else {
        return (None, false);
    };
    let acp = probe_command(path, &["acp", "--help"], env).await;
    let passing = acp == Err(true);
    (Some((Some(version), acp.is_ok())), passing)
}

/// Unpacks the one file Google's archive holds.
async fn extract(archive: &Path, executable: &Path) -> Result<(), InstallError> {
    let archive = archive.display().to_string();
    let run = |args: &[&str]| {
        let mut command = Command::new("tar");
        command
            .args(args)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        command
    };
    let list = async |flags: &str| {
        let output = run(&[flags, &archive]).output().await.map_err(unforeseen)?;
        Ok::<_, InstallError>(String::from_utf8_lossy(&output.stdout).into_owned())
    };
    let (names, kinds) = (list("-tzf").await?, list("-tvzf").await?);
    if names.trim() != CLI || kinds.trim().lines().count() != 1 || !kinds.starts_with('-') {
        return Err(failed(
            "extract",
            "The Antigravity archive must contain one regular executable.",
        ));
    }
    let mut child = run(&["-xOzf", &archive, CLI])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .map_err(unforeseen)?;
    let output = child.stdout.take().ok_or_else(|| unforeseen(()))?;
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(executable)
        .await
        .map_err(unforeseen)?;
    let mut limited = tokio::io::AsyncReadExt::take(output, MAX_BYTES + 1);
    let copied = tokio::io::copy(&mut limited, &mut file)
        .await
        .map_err(unforeseen)?;
    if copied > MAX_BYTES {
        return Err(failed(
            "extract",
            "The Antigravity executable exceeded its size limit.",
        ));
    }
    if !child.wait().await.map_err(unforeseen)?.success() || copied == 0 {
        return Err(failed(
            "extract",
            "Could not extract the Antigravity executable.",
        ));
    }
    tokio::io::AsyncWriteExt::flush(&mut file)
        .await
        .map_err(unforeseen)
}

/// `validate`: starts the runtime in a profile of its own and asks it who it is.
async fn validate(executable: &Executable, expected: &str) -> Result<(), InstallError> {
    let start = async {
        let folder = tempfile::Builder::new()
            .prefix("t3-antigravity-validate-")
            .tempdir()
            .map_err(unforeseen)?;
        let could_not = |detail: String| failed("verify", detail);
        let base: Env = std::env::vars().collect();
        let home = super::profile::value(&base, "HOME")
            .unwrap_or("/")
            .to_owned();
        let auth = Auth::of(&Value::Null);
        let profile =
            Profile::prepare(folder.path(), &auth, Path::new(&home)).map_err(could_not)?;
        let mut command = Command::new(&executable.path);
        command
            .args(profile.args(None))
            .current_dir(folder.path())
            .env_clear()
            .envs(profile.env(&base, &auth));
        ask_identity(command).await.and_then(|answer| {
            let agent = &answer["agentCapabilities"];
            let known = answer["agentInfo"]["name"] == "Antigravity ACP Server"
                && answer["agentInfo"]["version"] == expected
                && matches!(answer["protocolVersion"].as_i64(), Some(1 | 2))
                && agent["loadSession"] == true
                && !agent["sessionCapabilities"]["resume"].is_null()
                && !agent["auth"]["logout"].is_null()
                && answer["authMethods"]
                    .as_array()
                    .is_some_and(|methods| methods.iter().any(|m| m["id"] == "oauth-personal"));
            known.then_some(()).ok_or_else(|| {
                failed(
                    "verify",
                    "The downloaded runtime did not identify as the expected Google Antigravity release.",
                )
            })
        })
    };
    tokio::time::timeout(VALIDATION_TIMEOUT, start)
        .await
        .map_err(|_| {
            failed(
                "verify",
                "Antigravity runtime verification timed out after 90 seconds. Check this environment's server logs for startup errors, then retry installation.",
            )
        })?
}

/// The runtime's answer to `initialize`; what its last words say when it ends before that.
async fn ask_identity(mut command: Command) -> Result<Value, InstallError> {
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
    command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let could_not = || {
        failed(
            "verify",
            "The downloaded Antigravity runtime could not start in this environment.",
        )
    };
    let mut child =
        super::super::child::GroupChild::spawn(&mut command).map_err(|_| could_not())?;
    let inner = child.inner();
    let (stdin, stdout, stderr) = (inner.stdin.take(), inner.stdout.take(), inner.stderr.take());
    let (Some(mut stdin), Some(stdout), Some(mut stderr)) = (stdin, stdout, stderr) else {
        return Err(could_not());
    };
    let flavor = super::super::acp_flavor::initialize_params(
        json!({"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false}),
        super::client_info(),
    );
    let request =
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": flavor}).to_string();
    let _ = stdin.write_all(format!("{request}\n").as_bytes()).await;
    let _ = stdin.flush().await;
    let last_words = tokio::spawn(async move {
        let mut text = Vec::new();
        let _ = (&mut stderr).take(64 * 1024).read_to_end(&mut text).await;
        String::from_utf8_lossy(&text).into_owned()
    });
    let mut lines = BufReader::new(stdout).lines();
    let mut answer = None;
    while let Ok(Some(line)) = lines.next_line().await {
        if let Ok(message) = serde_json::from_str::<Value>(&line)
            && message["id"] == 1
        {
            answer = Some(message);
            break;
        }
    }
    child.kill().await;
    if let Some(answer) = answer {
        return match answer.get("result") {
            Some(result) => Ok(result.clone()),
            None => Err(could_not()),
        };
    }
    let words = last_words.await.unwrap_or_default();
    Err(
        if words.contains("AF_INET6") || words.contains("enforce_kernel_ipv6_support") {
            failed(
                "verify",
                "Antigravity requires IPv6 socket support. Enable IPv6 in this environment. On WSL, remove ipv6.disable=1 from .wslconfig and run wsl --shutdown.",
            )
        } else if words.contains("page-size.cc")
            || words.contains("Compile-time page size does not match")
        {
            failed(
                "verify",
                "Google's linux-arm64 Antigravity runtime needs a kernel with 4 KiB memory pages, and this kernel uses larger pages (as on Asahi Linux or Raspberry Pi 5). Use a remote environment or a custom Antigravity executable.",
            )
        } else {
            could_not()
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_googles_own_download_for_this_platform_is_a_release() {
        let manifest = |path: &str| {
            json!({"version": "1.6.2", "sha512": "Ab".repeat(64),
                "url": format!("{DOWNLOADS}/1.6.2-5551/{path}")})
        };
        let linux = ("linux", "x64");
        let whole = parse_release(&manifest("linux-x64/cli_linux_x64.tar.gz"), linux, false);
        assert_eq!(whole.expect("a release").release_id(), "ab".repeat(32));
        assert!(
            parse_release(&manifest("linux-arm/cli_linux_arm64.tar.gz"), linux, false).is_none()
        );
        assert!(
            parse_release(&manifest("x/linux-x64/cli_linux_x64.tar.gz"), linux, false).is_none()
        );
        let musl = manifest("linux-x64-musl/cli_linux_x64_musl.tar.gz");
        assert!(parse_release(&musl, linux, true).is_some());
        assert!(serves_t3("agy_acp_server_1.5.22") && serves_t3("nightly") && !serves_t3("1.4.9"));
    }
}
