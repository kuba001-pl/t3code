//! The relay client (`packages/shared/src/relayClient.ts`): which `cloudflared` the tunnel runs,
//! found locally (override, managed install, PATH), and the pinned release this server installs.

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use t3_protocol::rpc::{CauseReason, Exit};

use crate::rpc::Reply;

pub const CLOUDFLARED_VERSION: &str = "2026.10.4";
const CLOUDFLARED_MIN_VERSION: &str = "2026.10.3";

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// A scanner can hold the first launch of a fresh binary for half a minute.
const INSTALL_VALIDATION_TIMEOUT: Duration = Duration::from_secs(120);
const LOCK_RETRIES: u32 = 100;
const LOCK_RETRY_DELAY: Duration = Duration::from_millis(100);
/// Older locks are plain files that name no owner.
const LEGACY_LOCK_STALE: Duration = Duration::from_secs(30 * 60);

#[derive(Clone)]
pub struct ReleaseAsset {
    pub url: String,
    pub sha256: String,
    /// A `.tgz` with the binary in it, not the binary itself.
    pub archive: bool,
}

fn release_asset(platform: &str, arch: &str) -> Option<ReleaseAsset> {
    let (name, sha256) = match (platform, arch) {
        ("darwin", "arm64") => (
            "cloudflared-darwin-arm64.tgz",
            "68b6bc4080ac1330234db2a9002d07f98b000537a1bd531a687b660d4160fa7f",
        ),
        ("darwin", "x64") => (
            "cloudflared-darwin-amd64.tgz",
            "f11fbef4207d715892331917dafd437f032cf4b7137ed64dea3008338c1c613d",
        ),
        ("linux", "arm64") => (
            "cloudflared-linux-arm64",
            "2b7203b4fb0ba28a0c1e12f8855ce2c25f76d266a8d5edafac5540b6812acff6",
        ),
        ("linux", "x64") => (
            "cloudflared-linux-amd64",
            "ae5e8add7884b0531d66bbca4570d1de491ff6da51e4ebe7eb160cdf241d9e42",
        ),
        _ => return None,
    };
    Some(ReleaseAsset {
        url: format!(
            "https://github.com/cloudflare/cloudflared/releases/download/{CLOUDFLARED_VERSION}/{name}"
        ),
        sha256: sha256.into(),
        archive: Path::new(name).extension().is_some_and(|ext| ext == "tgz"),
    })
}

/// A `cloudflared` that can run the tunnel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Client {
    pub path: PathBuf,
    pub source: &'static str,
    pub version: String,
}

impl Client {
    pub fn is_pinned(&self) -> bool {
        self.source == "managed" && self.version == CLOUDFLARED_VERSION
    }

    pub fn encode(&self) -> Value {
        json!({
            "status": "available",
            "executablePath": self.path.display().to_string(),
            "source": self.source,
            "version": self.version,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Available(Client),
    Missing,
    Unsupported {
        platform: &'static str,
        arch: &'static str,
    },
}

impl Status {
    pub fn encode(&self) -> Value {
        match self {
            Self::Available(client) => client.encode(),
            Self::Missing => json!({"status": "missing", "version": CLOUDFLARED_VERSION}),
            Self::Unsupported { platform, arch } => json!({
                "status": "unsupported",
                "platform": platform,
                "arch": arch,
                "version": CLOUDFLARED_VERSION,
            }),
        }
    }
}

/// `RelayClientInstallError`; the cause is for the log only.
#[derive(Debug)]
pub struct InstallError {
    pub reason: &'static str,
    pub message: String,
    pub cause: Option<String>,
}

fn failed(reason: &'static str, message: &str) -> InstallError {
    InstallError {
        reason,
        message: message.to_owned(),
        cause: None,
    }
}

/// Names a failed step the way Node does.
fn wrap<E: std::fmt::Display>(
    reason: &'static str,
    message: &'static str,
) -> impl FnOnce(E) -> InstallError {
    move |cause| InstallError {
        cause: Some(cause.to_string()),
        ..failed(reason, message)
    }
}

/// `cloud.installRelayClient`: the stages of an install, then what it installed.
pub fn install_with_progress(state: &crate::SharedState) -> Reply {
    let (send, feed) = tokio::sync::mpsc::channel(16);
    let (end, exit) = tokio::sync::oneshot::channel();
    let state = state.clone();
    tokio::spawn(async move {
        let refused = |reason: &str, message: &str| {
            let error = json!({
                "_tag": "RelayClientInstallFailedError",
                "reason": reason,
                "message": message,
            });
            Exit::Failure {
                cause: vec![CauseReason::Fail { error }],
            }
        };
        if let Err(error) = state.connect.check_allowed() {
            let _ = end.send(refused("managed_by_policy", &error.to_string()));
            return;
        }
        let report = |stage: &'static str| {
            // There are fewer stages than places.
            let _ = send.try_send(vec![json!({"type": "progress", "stage": stage})]);
        };
        tokio::select! {
            installed = state.connect.client.install(&report) => match installed {
                Ok(client) => {
                    let complete = json!({"type": "complete", "status": client.encode()});
                    let _ = send.send(vec![complete]).await;
                }
                Err(error) => {
                    let _ = end.send(refused(error.reason, &error.message));
                }
            },
            () = send.closed() => {}
        }
    });
    Reply::FeedThenExit(feed, exit)
}

static VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(\d{4})\.(\d{1,2})\.(\d+)\b").expect("version pattern"));
static MANAGED_VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d{4}\.\d{1,2}\.\d+$").expect("managed version pattern"));

/// Successful probes per file revision (path, size, mtime).
type ProbeCache = Vec<((PathBuf, u64, i128), String)>;
static PROBES: LazyLock<Mutex<ProbeCache>> = LazyLock::new(|| Mutex::new(Vec::new()));

fn parse_version(value: &str) -> Option<(u64, u64, u64)> {
    let c = VERSION.captures(value)?;
    Some((c[1].parse().ok()?, c[2].parse().ok()?, c[3].parse().ok()?))
}

fn compare_versions(left: &str, right: &str) -> std::cmp::Ordering {
    parse_version(left)
        .unwrap_or_default()
        .cmp(&parse_version(right).unwrap_or_default())
}

pub fn platform_key() -> (&'static str, &'static str) {
    let platform = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    (platform, arch)
}

fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

async fn run_version(path: &Path, timeout: Duration) -> Option<String> {
    let output = tokio::process::Command::new(path)
        .arg("version")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(timeout, output).await.ok()?.ok()?;
    let (a, b, c) = parse_version(&String::from_utf8_lossy(&output.stdout))?;
    Some(format!("{a}.{b}.{c}"))
}

async fn probe_version(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
        return None;
    }
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i128);
    let key = (path.to_path_buf(), meta.len(), mtime);
    if let Some((_, version)) = PROBES
        .lock()
        .expect("probes")
        .iter()
        .find(|(k, _)| *k == key)
    {
        return Some(version.clone());
    }
    let version = run_version(path, VERSION_PROBE_TIMEOUT).await?;
    PROBES.lock().expect("probes").push((key, version.clone()));
    Some(version)
}

async fn compatible(path: &Path, source: &'static str, expected: Option<&str>) -> Option<Client> {
    let version = probe_version(path).await?;
    if compare_versions(&version, CLOUDFLARED_MIN_VERSION).is_lt() {
        return None;
    }
    if expected.is_some_and(|expected| expected != version) {
        eprintln!("Ignoring a managed relay client that reports another version: {version}");
        return None;
    }
    Some(Client {
        path: path.to_owned(),
        source,
        version,
    })
}

/// `T3CODE_CLOUDFLARED_PATH`.
fn chosen_by_user() -> Option<PathBuf> {
    let path = std::env::var("T3CODE_CLOUDFLARED_PATH").ok()?;
    let path = path.trim();
    (!path.is_empty()).then(|| PathBuf::from(path))
}

/// Finds and installs relay clients for one T3 home.
pub struct RelayClient {
    root: PathBuf,
    platform: &'static str,
    arch: &'static str,
    asset: Option<ReleaseAsset>,
    installing: tokio::sync::Mutex<()>,
}

impl RelayClient {
    pub fn new(base_dir: &Path) -> Self {
        let (platform, arch) = platform_key();
        Self {
            root: base_dir.join("tools").join("cloudflared"),
            platform,
            arch,
            asset: release_asset(platform, arch),
            installing: tokio::sync::Mutex::new(()),
        }
    }

    fn managed_path(&self, version: &str) -> PathBuf {
        self.root
            .join(version)
            .join(format!("{}-{}", self.platform, self.arch))
            .join("cloudflared")
    }

    /// Managed releases older than the pin, newest first. Newer ones may be another server's.
    fn older_versions(&self) -> Vec<String> {
        let mut older: Vec<String> = std::fs::read_dir(&self.root)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.path().is_dir())
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| {
                MANAGED_VERSION.is_match(name)
                    && compare_versions(name, CLOUDFLARED_VERSION).is_lt()
            })
            .collect();
        older.sort_by(|a, b| compare_versions(b, a));
        older
    }

    pub async fn resolve(&self) -> Status {
        if let Some(path) = chosen_by_user() {
            if let Some(client) = compatible(&path, "override", None).await {
                return Status::Available(client);
            }
            eprintln!(
                "T3CODE_CLOUDFLARED_PATH must point to cloudflared {CLOUDFLARED_MIN_VERSION} or newer: {}",
                path.display()
            );
            return Status::Missing;
        }
        let pinned = self.managed_path(CLOUDFLARED_VERSION);
        if let Some(client) = compatible(&pinned, "managed", None).await {
            return Status::Available(client);
        }
        for version in self.older_versions() {
            let path = self.managed_path(&version);
            if let Some(client) = compatible(&path, "managed", None).await {
                return Status::Available(client);
            }
        }
        if let Some(client) = on_path().await {
            return Status::Available(client);
        }
        if self.asset.is_some() {
            Status::Missing
        } else {
            Status::Unsupported {
                platform: self.platform,
                arch: self.arch,
            }
        }
    }

    /// `pruneManagedVersions`: keeps the newest older release, for a rollback or an older server.
    pub fn prune(&self) {
        for version in self.older_versions().into_iter().skip(1) {
            if std::fs::remove_dir_all(self.root.join(&version)).is_ok() {
                eprintln!("Removed an older managed relay client: {version}");
            }
        }
    }

    /// Installs the pinned release unless a usable one is there, naming each stage it enters.
    pub async fn install(
        &self,
        report: &(dyn Fn(&'static str) + Sync),
    ) -> Result<Client, InstallError> {
        let _one = self.installing.lock().await;
        report("checking");
        if let Some(path) = chosen_by_user() {
            return compatible(&path, "override", None).await.ok_or_else(|| {
                failed(
                    "override_missing",
                    &format!(
                        "T3CODE_CLOUDFLARED_PATH must point to cloudflared {CLOUDFLARED_MIN_VERSION} or newer."
                    ),
                )
            });
        }
        let path = self.managed_path(CLOUDFLARED_VERSION);
        let expected = Some(CLOUDFLARED_VERSION);
        if let Some(client) = compatible(&path, "managed", expected).await {
            return Ok(client);
        }
        let Some(asset) = &self.asset else {
            return Err(failed(
                "unsupported_platform",
                &format!(
                    "T3 Code does not provide a managed relay client binary for {}-{}.",
                    self.platform, self.arch
                ),
            ));
        };
        let directory = path.parent().expect("a managed path has a directory");
        std::fs::create_dir_all(directory).map_err(wrap(
            "write_failed",
            "Could not create the relay client tool directory.",
        ))?;
        report("waiting_for_lock");
        let _lock = InstallLock::acquire(path.with_extension("lock"), directory).await?;
        if let Some(client) = compatible(&path, "managed", expected).await {
            return Ok(client);
        }
        let temp = tempfile::Builder::new()
            .prefix(".install-")
            .tempdir_in(directory)
            .map_err(wrap("write_failed", "Could not install the relay client."))?;
        let bytes = download(asset, report).await?;
        report("installing");
        let executable = temp.path().join("cloudflared");
        let written = if asset.archive {
            temp.path().join("cloudflared.tgz")
        } else {
            executable.clone()
        };
        tokio::fs::write(&written, bytes).await.map_err(wrap(
            "write_failed",
            "Could not write the relay client download.",
        ))?;
        if asset.archive {
            let unpacked = tokio::process::Command::new("tar")
                .arg("-xzf")
                .arg(&written)
                .arg("-C")
                .arg(temp.path())
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .status()
                .await
                .and_then(|status| {
                    if status.success() {
                        Ok(())
                    } else {
                        Err(io::Error::other(status.to_string()))
                    }
                });
            unpacked.map_err(wrap("write_failed", "Could not extract the relay client."))?;
        }
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).map_err(
            wrap(
                "write_failed",
                "Could not make the relay client executable.",
            ),
        )?;
        report("validating");
        // Checked against the pin, so a mislabelled release is not downloaded over and over.
        match run_version(&executable, INSTALL_VALIDATION_TIMEOUT).await {
            Some(version) if version == CLOUDFLARED_VERSION => {}
            version => {
                let message = version.map_or_else(
                    || "The downloaded relay client binary did not run.".to_owned(),
                    |version| {
                        format!(
                            "The downloaded relay client reports version {version}, not {CLOUDFLARED_VERSION}."
                        )
                    },
                );
                return Err(failed("validation_failed", &message));
            }
        }
        report("activating");
        std::fs::rename(&executable, &path)
            .map_err(wrap("write_failed", "Could not activate the relay client."))?;
        Ok(Client {
            path,
            source: "managed",
            version: CLOUDFLARED_VERSION.into(),
        })
    }
}

async fn on_path() -> Option<Client> {
    let path = std::env::var("PATH").ok().filter(|path| !path.is_empty())?;
    let cwd = std::env::current_dir().unwrap_or_default();
    for entry in path.split(':') {
        // POSIX shells search the working directory for an empty entry.
        let candidate = if entry.is_empty() {
            cwd.join("cloudflared")
        } else {
            Path::new(entry).join("cloudflared")
        };
        if !is_executable_file(&candidate) {
            continue;
        }
        if let Some(client) = compatible(&candidate, "path", None).await {
            return Some(client);
        }
        eprintln!(
            "Skipping an incompatible relay client on PATH: {} (needs {CLOUDFLARED_MIN_VERSION})",
            candidate.display()
        );
    }
    None
}

async fn download(
    asset: &ReleaseAsset,
    report: &(dyn Fn(&'static str) + Sync),
) -> Result<Vec<u8>, InstallError> {
    let unread = "Could not read the downloaded relay client binary.";
    report("downloading");
    let request = crate::http_client::builder()
        .build()
        .expect("a default client builds")
        .get(&asset.url)
        .send();
    let response = tokio::time::timeout(DOWNLOAD_TIMEOUT, request)
        .await
        .map_err(|_| failed("download_failed", "Could not download the relay client."))?
        .and_then(reqwest::Response::error_for_status)
        .map_err(wrap(
            "download_failed",
            "Could not download the relay client.",
        ))?;
    let bytes = tokio::time::timeout(DOWNLOAD_TIMEOUT, response.bytes())
        .await
        .map_err(|_| failed("download_failed", unread))?
        .map_err(wrap("download_failed", unread))?;
    report("verifying");
    if format!("{:x}", Sha256::digest(&bytes)) != asset.sha256 {
        return Err(failed(
            "invalid_checksum",
            "Downloaded relay client checksum did not match the pinned release.",
        ));
    }
    Ok(bytes.to_vec())
}

/// `<executable>.lock/`: a directory naming its owner, moved into place whole, so it never exists
/// without one. A lock whose owner is gone is taken over.
struct InstallLock {
    path: PathBuf,
    owner: String,
}

impl InstallLock {
    async fn acquire(path: PathBuf, directory: &Path) -> Result<Self, InstallError> {
        let message = "Could not acquire the relay client installation lock.";
        let owner = format!("{}-{}", std::process::id(), uuid::Uuid::new_v4());
        let candidate = tempfile::Builder::new()
            .prefix(".lock-")
            .tempdir_in(directory)
            .map_err(wrap("write_failed", message))?;
        std::fs::write(candidate.path().join(&owner), "").map_err(wrap("write_failed", message))?;
        for _ in 0..LOCK_RETRIES {
            match std::fs::rename(candidate.path(), &path) {
                Ok(()) => return Ok(Self { path, owner }),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::AlreadyExists
                            | io::ErrorKind::DirectoryNotEmpty
                            | io::ErrorKind::NotADirectory
                    ) => {}
                Err(error) => return Err(wrap("write_failed", message)(error)),
            }
            if !clear_abandoned(&path) {
                tokio::time::sleep(LOCK_RETRY_DELAY).await;
            }
        }
        Err(failed(
            "install_locked",
            "Another relay client installation is still in progress.",
        ))
    }
}

/// Whether the lock may be free now.
fn clear_abandoned(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return true;
    };
    if !meta.is_dir() {
        let age = std::time::SystemTime::now()
            .duration_since(meta.modified().unwrap_or(std::time::SystemTime::now()));
        let stale = age.is_ok_and(|age| age > LEGACY_LOCK_STALE);
        return stale && std::fs::remove_file(path).is_ok();
    }
    let owners: Vec<String> = std::fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    let mut cleared = owners.is_empty();
    for owner in &owners {
        let pid = owner.split_once('-').and_then(|(pid, _)| pid.parse().ok());
        if pid.is_some_and(|pid| pid > 0 && !crate::ownership::is_pid_alive(pid)) {
            let _ = std::fs::remove_file(path.join(owner));
            cleared = true;
        }
    }
    if cleared {
        // Another owner's entry keeps the directory.
        let _ = std::fs::remove_dir(path);
    }
    cleared
}

impl Drop for InstallLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.path.join(&self.owner));
        let _ = std::fs::remove_dir(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_numerically() {
        assert!(compare_versions("2026.9.10", "2026.10.3").is_lt());
        assert_eq!(
            parse_version("cloudflared version 2026.10.4 (built x)"),
            Some((2026, 10, 4))
        );
    }

    /// Only the pinned bytes may run: a changed download leaves nothing behind.
    #[tokio::test]
    async fn installs_only_what_matches_its_pin() {
        let script = format!(
            "#!/bin/sh
echo cloudflared version {CLOUDFLARED_VERSION}
"
        );
        let sha256 = format!("{:x}", Sha256::digest(&script));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/cloudflared", listener.local_addr().unwrap());
        let app =
            axum::Router::new().route("/cloudflared", axum::routing::get(move || async { script }));
        tokio::spawn(async move { axum::serve(listener, app).await });

        let home = tempfile::tempdir().unwrap();
        let client = |sha256: &str| RelayClient {
            asset: Some(ReleaseAsset {
                url: url.clone(),
                sha256: sha256.into(),
                archive: false,
            }),
            ..RelayClient::new(home.path())
        };
        let wrong = client("00").install(&|_| {}).await.unwrap_err();
        assert_eq!(wrong.reason, "invalid_checksum");
        let path = client("00").managed_path(CLOUDFLARED_VERSION);
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            0
        );

        let stages = Mutex::new(Vec::new());
        let report = |stage| stages.lock().unwrap().push(stage);
        let good = client(&sha256);
        assert_eq!(good.install(&report).await.unwrap().path, path);
        assert_eq!(
            good.install(&report).await.unwrap().version,
            CLOUDFLARED_VERSION
        );
        assert_eq!(
            stages.into_inner().unwrap(),
            [
                "checking",
                "waiting_for_lock",
                "downloading",
                "verifying",
                "installing",
                "validating",
                "activating",
                "checking"
            ]
        );
    }
}
