//! `server.prepareAcpRegistryAgent` (`AcpRegistryCatalog.prepare`): the latest index, the agent's
//! compatible distribution, then a verified binary download unpacked under `<base>/tools`, or a
//! global npm/uv install under the same root recorded by a package receipt.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::acp_registry::{
    loaded_index, operation_error, platform_target, preferred_distribution,
    recent_index_for_prepare, resolve_distribution,
};

const MAX_ARCHIVE_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_ARCHIVE_LISTING_BYTES: usize = 64 * 1024 * 1024;
const MAX_COMMAND_OUTPUT_BYTES: usize = 1024 * 1024;
const MAX_COMMAND_ERROR_TAIL_CHARS: usize = 1_000;
const MAX_PACKAGE_MANIFEST_BYTES: u64 = 1024 * 1024;
const ARCHIVE_REQUEST_TIMEOUT: Duration = Duration::from_secs(20 * 60);
const PACKAGE_INSTALL_TIMEOUT: Duration = Duration::from_secs(20 * 60);
const PACKAGE_QUERY_TIMEOUT: Duration = Duration::from_secs(30);
const INSTALL_LOCK_RETRY_COUNT: usize = 300;
const INSTALL_LOCK_STALE: Duration = Duration::from_secs(5 * 60);

/// An `AcpRegistryError` before it becomes the RPC's `AcpRegistryOperationError`.
struct InstallError {
    reason: &'static str,
    detail: String,
    /// The underlying failure Node keeps as the error's own `cause` (an HTTP status, say).
    cause: Option<Value>,
}

fn error(reason: &'static str, detail: impl Into<String>) -> InstallError {
    InstallError {
        reason,
        detail: detail.into(),
        cause: None,
    }
}

impl InstallError {
    fn into_operation(self) -> Value {
        let mut value = operation_error(self.reason, &self.detail);
        // A Defect encodes an Error as its name and message (and its own cause).
        let mut cause = json!({"message": self.detail, "name": "AcpRegistryError"});
        if let Some(inner) = self.cause {
            cause["cause"] = inner;
        }
        value["cause"] = cause;
        value
    }
}

fn permits() -> &'static Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>> {
    static PERMITS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
        LazyLock::new(Default::default);
    &PERMITS
}

/// `withInstallPermit`: long installs only block operations on the same agent.
fn permit(agent_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    permits()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(agent_id.to_owned())
        .or_default()
        .clone()
}

/// `SpawnExecutableResolution` on POSIX: an explicit path if it is an executable file, else the
/// first executable match on `PATH`.
fn resolve_executable(command: &str, path_env: Option<&str>) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let executable = |path: &Path| {
        std::fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    };
    if command.contains('/') {
        let path = PathBuf::from(command);
        return executable(&path).then_some(path);
    }
    std::env::split_paths(path_env?)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(command))
        .find(|candidate| executable(candidate))
}

/// `normalizeRegistryCommandPath`.
fn command_segments(command: &str) -> Option<Vec<String>> {
    let normalized = command.trim().replace('\\', "/");
    let normalized = normalized
        .strip_prefix("./")
        .unwrap_or(&normalized)
        .to_owned();
    let segments: Vec<String> = normalized
        .split('/')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    let bytes = normalized.as_bytes();
    if segments.is_empty()
        || normalized.starts_with('/')
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || segments.iter().any(|s| s == "." || s == "..")
    {
        return None;
    }
    Some(segments)
}

fn archive_entries_safe(listing: &str) -> bool {
    listing
        .lines()
        .map(|line| line.trim_end_matches('\r').trim())
        .filter(|entry| !entry.is_empty())
        .all(|entry| entry == "./" || command_segments(entry).is_some())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ArchiveKind {
    Raw,
    TarBz2,
    TarGz,
    Zip,
}

fn archive_kind(url: &str) -> ArchiveKind {
    let path = url::Url::parse(url)
        .map(|u| u.path().to_lowercase())
        .unwrap_or_default();
    if path.ends_with(".tar.gz") || path.ends_with(".tgz") {
        ArchiveKind::TarGz
    } else if path.ends_with(".tar.bz2") || path.ends_with(".tbz2") {
        ArchiveKind::TarBz2
    } else if path.ends_with(".zip") {
        ArchiveKind::Zip
    } else {
        ArchiveKind::Raw
    }
}

/// `encodeURIComponent` for a version directory.
fn encode_component(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

struct Catalog {
    caches: PathBuf,
    tools: PathBuf,
    env_path: Option<String>,
    /// The instance's own variables, over the server's.
    env: Vec<(String, String)>,
}

impl Catalog {
    fn new(base_dir: &Path, caches: &Path, env: Vec<(String, String)>) -> Self {
        let env_path = env
            .iter()
            .rfind(|(name, _)| name == "PATH")
            .map(|(_, value)| value.clone())
            .or_else(|| std::env::var("PATH").ok());
        Self {
            caches: caches.to_owned(),
            tools: base_dir.join("tools"),
            env_path,
            env,
        }
    }

    fn agent_root(&self, agent: &Value) -> PathBuf {
        self.tools
            .join(agent["id"].as_str().unwrap_or_default())
            .join(encode_component(
                agent["version"].as_str().unwrap_or_default(),
            ))
    }

    fn package_root(&self, agent: &Value, distribution: &str) -> PathBuf {
        self.agent_root(agent).join(if distribution == "npx" {
            "npm"
        } else {
            "python"
        })
    }

    fn package_bin(&self, agent: &Value, distribution: &str) -> PathBuf {
        self.package_root(agent, distribution).join("bin")
    }

    fn receipt_path(&self, agent_id: &str, distribution: &str, manager: &str) -> PathBuf {
        let digest = Sha256::digest(format!("{distribution}\0{manager}").as_bytes());
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        self.caches
            .join("acp-registry")
            .join("package-installs")
            .join(format!("{agent_id}-{}.json", &hex[..16]))
    }
}

/// `runCommand`: stdout within its cap, a failing exit an `install_failed` with stderr's tail.
async fn run_command(
    command: &str,
    args: &[&str],
    env: Option<&[(String, String)]>,
    timeout: Option<Duration>,
    truncated_reason: &'static str,
    max_stdout: usize,
) -> Result<String, InstallError> {
    let mut child = tokio::process::Command::new(command);
    child.args(args).kill_on_drop(true);
    child.stdin(std::process::Stdio::null());
    child.stdout(std::process::Stdio::piped());
    child.stderr(std::process::Stdio::piped());
    if let Some(env) = env {
        child.env_clear();
        child.envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    }
    let run = async {
        let output = child
            .spawn()
            .map_err(|_| {
                error(
                    "install_failed",
                    format!("Could not run ACP Registry install command '{command}'."),
                )
            })?
            .wait_with_output()
            .await
            .map_err(|_| {
                error(
                    "install_failed",
                    format!("Could not run ACP Registry install command '{command}'."),
                )
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            let units: Vec<u16> = stderr.encode_utf16().collect();
            let tail = String::from_utf16_lossy(
                &units[units.len().saturating_sub(MAX_COMMAND_ERROR_TAIL_CHARS)..],
            );
            return Err(error(
                "install_failed",
                format!(
                    "ACP Registry install command '{command}' exited with code {}: {}",
                    output.status.code().unwrap_or(-1),
                    tail.trim()
                ),
            ));
        }
        if output.stdout.len() > max_stdout {
            return Err(error(
                truncated_reason,
                format!(
                    "ACP Registry install command '{command}' produced more output than expected."
                ),
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    };
    match timeout {
        None => run.await,
        Some(limit) => tokio::time::timeout(limit, run).await.unwrap_or_else(|_| {
            Err(error(
                "install_failed",
                format!("Timed out running ACP Registry install command '{command}'."),
            ))
        }),
    }
}

/// `assertExecutableInRoot`: the command's real path stays inside the install and is executable.
fn assert_executable_in_root(
    root: &Path,
    executable: &Path,
    make_executable: bool,
) -> Result<PathBuf, InstallError> {
    use std::os::unix::fs::PermissionsExt;
    let io = || error("install_failed", "");
    let root_real = std::fs::canonicalize(root).map_err(|_| io())?;
    let real = std::fs::canonicalize(executable).map_err(|_| io())?;
    if !real.starts_with(&root_real) {
        return Err(error(
            "archive_invalid",
            "ACP Registry archive command resolves outside its installation directory.",
        ));
    }
    if make_executable {
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755))
            .map_err(|_| io())?;
    }
    let meta = std::fs::metadata(&real).map_err(|_| io())?;
    if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
        return Err(error(
            "archive_invalid",
            "ACP Registry archive command is not a regular executable file.",
        ));
    }
    Ok(real)
}

/// `acquireInstallLock`: an exclusive lock file, stolen once it is stale.
async fn acquire_lock(path: &Path) -> Result<LockFile, InstallError> {
    for _ in 0..INSTALL_LOCK_RETRY_COUNT {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(_) => return Ok(LockFile(path.to_owned())),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let stale = std::fs::metadata(path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|m| m.elapsed().ok())
                    .is_some_and(|age| age > INSTALL_LOCK_STALE);
                if stale {
                    let _ = std::fs::remove_file(path);
                    continue;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(_) => return Err(error("install_failed", "")),
        }
    }
    Err(error(
        "install_failed",
        format!(
            "Timed out waiting for ACP Registry install lock {}.",
            path.display()
        ),
    ))
}

struct LockFile(PathBuf);

impl Drop for LockFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn install_binary(
    catalog: &Catalog,
    agent: &Value,
    target: &Value,
) -> Result<PathBuf, InstallError> {
    let id = agent["id"].as_str().unwrap_or_default();
    let version = agent["version"].as_str().unwrap_or_default();
    let Some(platform) = platform_target() else {
        return Err(error(
            "unsupported_platform",
            "ACP Registry does not support this platform.",
        ));
    };
    let cmd = target["cmd"].as_str().unwrap_or_default();
    let Some(segments) = command_segments(cmd) else {
        return Err(error(
            "archive_invalid",
            format!("ACP Registry agent {id} declares an unsafe command path '{cmd}'."),
        ));
    };
    let install_root = catalog.agent_root(agent).join(&platform);
    let executable = segments.iter().fold(install_root.clone(), |p, s| p.join(s));
    let wrap = |e: InstallError| {
        if e.detail.is_empty() {
            error(
                "install_failed",
                format!("Could not validate cached ACP Registry agent {id}."),
            )
        } else {
            e
        }
    };
    if executable.exists() {
        return assert_executable_in_root(&install_root, &executable, false).map_err(wrap);
    }
    let parent = install_root
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    std::fs::create_dir_all(&parent).map_err(|_| {
        error(
            "install_failed",
            format!("Could not create ACP Registry cache for {id}."),
        )
    })?;
    let installing = async {
        let mut lock_name = install_root.as_os_str().to_owned();
        lock_name.push(".lock");
        let _lock = acquire_lock(Path::new(&lock_name)).await.map_err(|e| {
            if e.detail.is_empty() {
                error(
                    "install_failed",
                    format!("Could not acquire install lock for ACP Registry agent {id}."),
                )
            } else {
                e
            }
        })?;
        if executable.exists() {
            return assert_executable_in_root(&install_root, &executable, false);
        }
        let temporary = TempDir(
            tempfile::Builder::new()
                .prefix(&format!(".{id}-install-"))
                .tempdir_in(&parent)
                .map_err(|_| error("install_failed", ""))?
                .keep(),
        );
        let extraction = temporary.0.join("extracted");
        std::fs::create_dir_all(&extraction).map_err(|_| error("install_failed", ""))?;
        let archive_url = target["archive"].as_str().unwrap_or_default();
        let kind = archive_kind(archive_url);
        let archive_path = temporary.0.join(match kind {
            ArchiveKind::TarGz => "agent.tar.gz",
            ArchiveKind::TarBz2 => "agent.tar.bz2",
            ArchiveKind::Zip => "agent.zip",
            ArchiveKind::Raw => "agent.bin",
        });
        let download_failed = || {
            error(
                "download_failed",
                format!("Could not download ACP Registry agent {id} {version}."),
            )
        };
        let client = crate::http_client::builder()
            .build()
            .map_err(|_| download_failed())?;
        let download = async {
            let mut response = client
                .get(archive_url)
                .send()
                .await
                .map_err(|_| download_failed())?;
            if !response.status().is_success() {
                let mut failure = download_failed();
                failure.cause = Some(json!({
                    "message": format!(
                        "StatusCode: non 2xx status code ({} GET {archive_url})",
                        response.status().as_u16()
                    ),
                    "name": "HttpClientError",
                }));
                return Err(failure);
            }
            let mut hasher = Sha256::new();
            let mut bytes: u64 = 0;
            let mut file = std::fs::File::create(&archive_path).map_err(|_| {
                error(
                    "download_failed",
                    format!("Could not save ACP Registry agent {id} {version}."),
                )
            })?;
            while let Some(chunk) = response.chunk().await.map_err(|_| {
                error(
                    "download_failed",
                    format!("Could not save ACP Registry agent {id} {version}."),
                )
            })? {
                if bytes + chunk.len() as u64 > MAX_ARCHIVE_BYTES {
                    return Err(error(
                        "archive_invalid",
                        format!(
                            "ACP Registry agent {id} archive exceeds {MAX_ARCHIVE_BYTES} bytes."
                        ),
                    ));
                }
                bytes += chunk.len() as u64;
                hasher.update(&chunk);
                std::io::Write::write_all(&mut file, &chunk).map_err(|_| {
                    error(
                        "download_failed",
                        format!("Could not save ACP Registry agent {id} {version}."),
                    )
                })?;
            }
            Ok(hasher.finalize())
        };
        let digest = tokio::time::timeout(ARCHIVE_REQUEST_TIMEOUT, download)
            .await
            .unwrap_or_else(|_| {
                Err(error(
                    "download_failed",
                    format!("Timed out downloading ACP Registry agent {id} {version}."),
                ))
            })?;
        if let Some(expected) = target["sha256"].as_str() {
            let actual: String = digest.iter().map(|b| format!("{b:02x}")).collect();
            if actual != expected.to_lowercase() {
                return Err(error(
                    "checksum_mismatch",
                    format!("ACP Registry agent {id} download did not match its declared SHA-256."),
                ));
            }
        }
        let archive = archive_path.to_string_lossy().into_owned();
        let destination = extraction.to_string_lossy().into_owned();
        if kind == ArchiveKind::Raw {
            let staged = segments.iter().fold(extraction.clone(), |p, s| p.join(s));
            if let Some(dir) = staged.parent() {
                std::fs::create_dir_all(dir).map_err(|_| error("install_failed", ""))?;
            }
            std::fs::rename(&archive_path, &staged).map_err(|_| error("install_failed", ""))?;
        } else {
            let listing = match kind {
                ArchiveKind::TarGz => {
                    run_command(
                        "tar",
                        &["-tzf", &archive],
                        None,
                        None,
                        "archive_invalid",
                        MAX_ARCHIVE_LISTING_BYTES,
                    )
                    .await?
                }
                ArchiveKind::TarBz2 => {
                    run_command(
                        "tar",
                        &["-tjf", &archive],
                        None,
                        None,
                        "archive_invalid",
                        MAX_ARCHIVE_LISTING_BYTES,
                    )
                    .await?
                }
                _ => {
                    run_command(
                        "unzip",
                        &["-Z1", &archive],
                        None,
                        None,
                        "archive_invalid",
                        MAX_ARCHIVE_LISTING_BYTES,
                    )
                    .await?
                }
            };
            if !archive_entries_safe(&listing) {
                return Err(error(
                    "archive_invalid",
                    format!("ACP Registry agent {id} archive contains an unsafe path."),
                ));
            }
            match kind {
                ArchiveKind::Zip => {
                    run_command(
                        "unzip",
                        &["-q", &archive, "-d", &destination],
                        None,
                        None,
                        "archive_invalid",
                        MAX_COMMAND_OUTPUT_BYTES,
                    )
                    .await?;
                }
                _ => {
                    let flag = if kind == ArchiveKind::TarGz {
                        "-xzf"
                    } else {
                        "-xjf"
                    };
                    run_command(
                        "tar",
                        &[flag, &archive, "-C", &destination],
                        None,
                        None,
                        "archive_invalid",
                        MAX_COMMAND_OUTPUT_BYTES,
                    )
                    .await?;
                }
            }
        }
        let staged = segments.iter().fold(extraction.clone(), |p, s| p.join(s));
        if !staged.exists() {
            return Err(error(
                "archive_invalid",
                format!("ACP Registry archive for {id} did not contain '{cmd}'."),
            ));
        }
        assert_executable_in_root(&extraction, &staged, true)?;
        let _ = std::fs::remove_dir_all(&install_root);
        std::fs::rename(&extraction, &install_root).map_err(|_| error("install_failed", ""))?;
        assert_executable_in_root(&install_root, &executable, false)
    };
    installing.await.map_err(|e| {
        if e.detail.is_empty() {
            error(
                "install_failed",
                format!("Could not install ACP Registry agent {id}."),
            )
        } else {
            e
        }
    })
}

fn parse_npx_spec(spec: &str) -> (String, String) {
    let at = spec.rfind('@').unwrap_or(0);
    let version = &spec[at + 1..];
    let version = if version.starts_with(['v', 'V']) {
        &version[1..]
    } else {
        version
    };
    (spec[..at].to_owned(), version.to_owned())
}

fn parse_uvx_spec(spec: &str) -> (String, String) {
    let (at, length) = match spec.rfind("==") {
        Some(at) => (at, 2),
        None => (spec.rfind('@').unwrap_or(0), 1),
    };
    let version = &spec[at + length..];
    let version = if version.starts_with(['v', 'V']) {
        &version[1..]
    } else {
        version
    };
    (spec[..at].to_owned(), version.to_owned())
}

fn parse_manager_path(manager: &str, output: &str) -> Result<String, InstallError> {
    let lines: Vec<&str> = output
        .lines()
        .map(|l| l.trim_end_matches('\r').trim())
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() != 1 || !lines[0].starts_with('/') {
        return Err(error(
            "install_failed",
            format!("ACP Registry package manager '{manager}' returned an invalid global path."),
        ));
    }
    Ok(lines[0].to_owned())
}

fn same_path(left: &str, right: &Path) -> bool {
    let normalize = |p: &Path| {
        crate::workspace::paths::normalize(&p.to_string_lossy())
            .trim_end_matches('/')
            .to_owned()
    };
    if normalize(Path::new(left)) == normalize(right) {
        return true;
    }
    matches!((std::fs::canonicalize(left), std::fs::canonicalize(right)), (Ok(a), Ok(b)) if a == b)
}

fn package_command_candidates(agent: &Value, package: &str) -> Vec<String> {
    let unscoped = package.rsplit('/').next().unwrap_or(package);
    let mut out: Vec<String> = Vec::new();
    for candidate in [
        agent["id"].as_str().unwrap_or_default(),
        unscoped,
        unscoped.strip_suffix("-acp").unwrap_or(unscoped),
    ] {
        let valid = !candidate.is_empty()
            && candidate
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            && !candidate.starts_with(['.', '-']);
        if valid && !out.iter().any(|known| known == candidate) {
            out.push(candidate.to_owned());
        }
    }
    out
}

/// `npmCommandName`: the manifest's command for the package.
fn npm_command_name(agent: &Value, package: &str, manifest: &Value) -> Option<String> {
    let base = package.rsplit('/').next().unwrap_or(package);
    match &manifest["bin"] {
        Value::String(_) => Some(base.to_owned()),
        Value::Object(bins) => {
            let mut entries: Vec<(&String, &Value)> = bins.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            if entries.len() == 1 {
                return Some(entries[0].0.clone());
            }
            if bins.contains_key(base) {
                return Some(base.to_owned());
            }
            if let Some(id) = agent["id"].as_str().filter(|id| bins.contains_key(*id)) {
                return Some(id.to_owned());
            }
            let distinct: std::collections::HashSet<&Value> =
                entries.iter().map(|(_, v)| *v).collect();
            (distinct.len() == 1).then(|| entries[0].0.clone())
        }
        _ => None,
    }
}

fn read_manifest(path: &Path) -> Option<Value> {
    let manifest: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    (manifest["name"].is_string()
        && manifest["version"].is_string()
        && (manifest["bin"].is_string() || manifest["bin"].is_object()))
    .then_some(manifest)
}

async fn discover_npm(
    catalog: &Catalog,
    agent: &Value,
    spec: &str,
    manager: &str,
    prefix: &Path,
    env: &[(String, String)],
) -> Result<Option<Value>, InstallError> {
    let (name, version) = parse_npx_spec(spec);
    let prefix_text = prefix.to_string_lossy().into_owned();
    let root = run_command(
        manager,
        &["root", "--global", "--prefix", &prefix_text],
        Some(env),
        Some(PACKAGE_QUERY_TIMEOUT),
        "install_failed",
        MAX_COMMAND_OUTPUT_BYTES,
    )
    .await
    .and_then(|output| parse_manager_path(manager, &output))?;
    let global_prefix = run_command(
        manager,
        &["prefix", "--global", "--prefix", &prefix_text],
        Some(env),
        Some(PACKAGE_QUERY_TIMEOUT),
        "install_failed",
        MAX_COMMAND_OUTPUT_BYTES,
    )
    .await
    .and_then(|output| parse_manager_path(manager, &output))?;
    if !same_path(&global_prefix, prefix) {
        return Err(error(
            "install_failed",
            format!(
                "'{manager}' reported global prefix {global_prefix} instead of T3's managed prefix {prefix_text}. It may be a shim that ignores --prefix; put a real npm first on PATH."
            ),
        ));
    }
    let package_root = name.split('/').fold(PathBuf::from(&root), |p, s| p.join(s));
    let manifest_path = package_root.join("package.json");
    if std::fs::metadata(&manifest_path).map_or(true, |m| m.len() > MAX_PACKAGE_MANIFEST_BYTES) {
        return Ok(None);
    }
    let Some(manifest) = read_manifest(&manifest_path) else {
        return Ok(None);
    };
    if manifest["name"] != name.as_str() || manifest["version"] != version.as_str() {
        return Ok(None);
    }
    let Some(command) = npm_command_name(agent, &name, &manifest) else {
        return Ok(None);
    };
    let bin = Path::new(&global_prefix).join("bin");
    let path_env = env
        .iter()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| v.as_str());
    let Some(executable) = resolve_executable(&bin.join(&command).to_string_lossy(), path_env)
    else {
        return Ok(None);
    };
    let _ = catalog;
    Ok(Some(json!({
        "agentId": agent["id"],
        "agentVersion": agent["version"],
        "distribution": "npx",
        "packageSpec": spec,
        "managerPath": manager,
        "binDirectory": bin.to_string_lossy(),
        "executablePath": executable.to_string_lossy(),
        "packageRoot": package_root.to_string_lossy(),
        "packageVersion": manifest["version"],
    })))
}

async fn discover_uv(
    agent: &Value,
    spec: &str,
    manager: &str,
    env: &[(String, String)],
) -> Result<Option<Value>, InstallError> {
    let (name, version) = parse_uvx_spec(spec);
    let tools = run_command(
        manager,
        &["tool", "list"],
        Some(env),
        Some(PACKAGE_QUERY_TIMEOUT),
        "install_failed",
        MAX_COMMAND_OUTPUT_BYTES,
    )
    .await?;
    let normalize = |text: &str| {
        let mut out = String::new();
        let mut last_sep = false;
        for c in text.to_lowercase().chars() {
            if matches!(c, '.' | '_' | '-') {
                if !last_sep {
                    out.push('-');
                }
                last_sep = true;
            } else {
                out.push(c);
                last_sep = false;
            }
        }
        out
    };
    let wanted = normalize(&name);
    let installed = tools.lines().any(|line| {
        let mut words = line.split_whitespace();
        let (Some(tool), Some(tool_version)) = (words.next(), words.next()) else {
            return false;
        };
        !line.starts_with(char::is_whitespace)
            && tool_version.strip_prefix('v').is_some_and(|v| v == version)
            && normalize(tool) == wanted
    });
    if !installed {
        return Ok(None);
    }
    let bin = run_command(
        manager,
        &["tool", "dir", "--bin"],
        Some(env),
        Some(PACKAGE_QUERY_TIMEOUT),
        "install_failed",
        MAX_COMMAND_OUTPUT_BYTES,
    )
    .await
    .and_then(|output| parse_manager_path(manager, &output))?;
    let executable = package_command_candidates(agent, &name)
        .iter()
        .find_map(|candidate| resolve_executable(candidate, Some(&bin)));
    Ok(executable.map(|executable| {
        json!({
            "agentId": agent["id"],
            "agentVersion": agent["version"],
            "distribution": "uvx",
            "packageSpec": spec,
            "managerPath": manager,
            "binDirectory": bin,
            "executablePath": executable.to_string_lossy(),
            "packageVersion": version,
        })
    }))
}

fn read_receipt(
    catalog: &Catalog,
    agent: &Value,
    distribution: &str,
    spec: &str,
    manager: &str,
) -> Option<Value> {
    let path = catalog.receipt_path(
        agent["id"].as_str().unwrap_or_default(),
        distribution,
        manager,
    );
    let receipt: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let bin = catalog.package_bin(agent, distribution);
    let executable = receipt["executablePath"].as_str()?;
    if receipt["agentId"] != agent["id"]
        || receipt["agentVersion"] != agent["version"]
        || receipt["distribution"] != distribution
        || receipt["packageSpec"] != spec
        || receipt["managerPath"] != manager
        || receipt["binDirectory"].as_str() != bin.to_str()
        || Path::new(executable).parent().and_then(Path::to_str) != receipt["binDirectory"].as_str()
        || !Path::new(executable).exists()
    {
        return None;
    }
    if distribution == "npx" {
        let (name, version) = parse_npx_spec(spec);
        let manifest =
            read_manifest(&Path::new(receipt["packageRoot"].as_str()?).join("package.json"))?;
        if manifest["name"] != name.as_str()
            || manifest["version"] != version.as_str()
            || receipt["packageVersion"] != version.as_str()
        {
            return None;
        }
    }
    Some(receipt)
}

fn write_receipt(catalog: &Catalog, receipt: &Value) -> Result<(), InstallError> {
    let failed = || {
        error(
            "install_failed",
            "Could not record the globally installed ACP Registry command.",
        )
    };
    let path = catalog.receipt_path(
        receipt["agentId"].as_str().unwrap_or_default(),
        receipt["distribution"].as_str().unwrap_or_default(),
        receipt["managerPath"].as_str().unwrap_or_default(),
    );
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".{}.tmp", std::process::id()));
    let temporary = PathBuf::from(temporary);
    std::fs::create_dir_all(path.parent().unwrap_or(Path::new("."))).map_err(|_| failed())?;
    let _ = std::fs::remove_file(&temporary);
    std::fs::write(&temporary, format!("{receipt}\n")).map_err(|_| failed())?;
    let _ = std::fs::remove_file(&path);
    std::fs::rename(&temporary, &path).map_err(|_| failed())
}

async fn ensure_global_package(
    catalog: &Catalog,
    agent: &Value,
    distribution: &str,
    spec: &str,
) -> Result<Value, InstallError> {
    let id = agent["id"].as_str().unwrap_or_default();
    let manager_name = if distribution == "npx" { "npm" } else { "uv" };
    let Some(manager_path) = resolve_executable(manager_name, catalog.env_path.as_deref()) else {
        return Err(error(
            "runner_unavailable",
            format!(
                "ACP Registry agent {id} requires '{manager_name}', but it is not available on this environment's PATH."
            ),
        ));
    };
    let manager = manager_path.to_string_lossy().into_owned();
    let receipt = read_receipt(catalog, agent, distribution, spec, &manager);
    if distribution == "npx"
        && let Some(receipt) = receipt.clone()
    {
        return Ok(receipt);
    }
    let package_root = catalog.package_root(agent, distribution);
    std::fs::create_dir_all(&package_root).map_err(|_| {
        error(
            "install_failed",
            format!("Could not create the managed install directory for {id}."),
        )
    })?;
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    let set = |env: &mut Vec<(String, String)>, key: &str, value: String| match env
        .iter_mut()
        .find(|(k, _)| k == key)
    {
        Some(entry) => entry.1 = value,
        None => env.push((key.to_owned(), value)),
    };
    for (key, value) in &catalog.env {
        set(&mut env, key, value.clone());
    }
    if distribution == "npx" {
        set(
            &mut env,
            "npm_config_prefix",
            package_root.to_string_lossy().into_owned(),
        );
    } else {
        set(
            &mut env,
            "UV_TOOL_DIR",
            package_root.to_string_lossy().into_owned(),
        );
        set(
            &mut env,
            "UV_TOOL_BIN_DIR",
            catalog
                .package_bin(agent, distribution)
                .to_string_lossy()
                .into_owned(),
        );
    }
    if receipt.is_some()
        && let Some(found) = discover_uv(agent, spec, &manager, &env).await?
    {
        return Ok(found);
    }
    let discover = async |env: &[(String, String)]| {
        if distribution == "npx" {
            discover_npm(catalog, agent, spec, &manager, &package_root, env).await
        } else {
            discover_uv(agent, spec, &manager, env).await
        }
    };
    if let Some(existing) = discover(&env).await? {
        write_receipt(catalog, &existing)?;
        return Ok(existing);
    }
    // `managerBinDirectory`: a wrapper symlink can name the toolchain's bin directory.
    let manager_dir = match std::fs::read_link(&manager_path) {
        Ok(target) => {
            let target = if target.is_absolute() {
                target
            } else {
                manager_path.parent().unwrap_or(Path::new("/")).join(target)
            };
            if target.file_name() == manager_path.file_name() {
                target.parent().map(Path::to_path_buf)
            } else {
                manager_path.parent().map(Path::to_path_buf)
            }
        }
        Err(_) => manager_path.parent().map(Path::to_path_buf),
    }
    .unwrap_or_default();
    let mut install_env = env.clone();
    let current_path = install_env
        .iter()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| v.clone());
    let merged = merge_path(&manager_dir.to_string_lossy(), current_path.as_deref());
    set(&mut install_env, "PATH", merged);
    let root_text = package_root.to_string_lossy().into_owned();
    if distribution == "npx" {
        run_command(
            &manager,
            &["install", "--global", spec, "--prefix", &root_text],
            Some(&install_env),
            Some(PACKAGE_INSTALL_TIMEOUT),
            "install_failed",
            MAX_COMMAND_OUTPUT_BYTES,
        )
        .await?;
    } else {
        run_command(
            &manager,
            &["tool", "install", "--force", spec],
            Some(&install_env),
            Some(PACKAGE_INSTALL_TIMEOUT),
            "install_failed",
            MAX_COMMAND_OUTPUT_BYTES,
        )
        .await?;
    }
    let Some(installed) = discover(&env).await? else {
        return Err(error(
            "install_failed",
            format!("ACP Registry installed {spec}, but could not resolve its global command."),
        ));
    };
    write_receipt(catalog, &installed)?;
    Ok(installed)
}

/// `mergePathEntries`: `directory` first, without a duplicate later on.
fn merge_path(directory: &str, current: Option<&str>) -> String {
    let mut entries = vec![directory.to_owned()];
    for entry in current.unwrap_or_default().split(':') {
        if !entry.is_empty() && !entries.iter().any(|known| known == entry) {
            entries.push(entry.to_owned());
        }
    }
    entries.join(":")
}

/// `compatibleDistribution`'s failure.
fn incompatible(agent_id: &str, preference: &str) -> InstallError {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        os => os,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        arch => arch,
    };
    let wanted = if preference == "auto" {
        "compatible"
    } else {
        preference
    };
    error(
        if platform_target().is_none() {
            "unsupported_platform"
        } else {
            "unsupported_distribution"
        },
        format!("ACP Registry agent {agent_id} has no {wanted} distribution for {os}-{arch}."),
    )
}

/// What an instance's settings say to launch.
struct Settings<'a> {
    agent_id: &'a str,
    preference: &'a str,
    /// `commandPath`: the user's executable in place of the distribution's.
    executable: &'a str,
}

impl<'a> Settings<'a> {
    /// `None` for a local command.
    fn of(config: &'a Value) -> Option<Self> {
        let text = |key: &str| config[key].as_str().unwrap_or_default().trim();
        (config["source"] != "local").then(|| Self {
            agent_id: text("agentId"),
            preference: Some(text("distribution"))
                .filter(|preference| !preference.is_empty())
                .unwrap_or("auto"),
            executable: text("commandPath"),
        })
    }

    fn agent<'i>(&self, index: &'i Value) -> Option<&'i Value> {
        index["agents"]
            .as_array()?
            .iter()
            .find(|agent| agent["id"] == self.agent_id)
    }

    fn distribution(&self, agent: &Value) -> Option<(&'static str, Value)> {
        preferred_distribution(
            agent,
            platform_target().as_deref(),
            self.preference,
            !self.executable.is_empty(),
        )
    }
}

/// Whether an instance's agent can start here (`AcpRegistryCatalog.inspect`), as its status says it.
pub(super) struct Inspection {
    pub ready: bool,
    pub installed: bool,
    pub version: Value,
    pub status: &'static str,
    pub message: Option<String>,
    pub documentation_url: Option<String>,
    /// The icon the registry lists for the agent.
    pub icon: Option<String>,
}

pub(super) async fn inspect(base_dir: &Path, caches: &Path, instance: &Value) -> Inspection {
    let not_ready = |status: &'static str, version: Value, message: String| Inspection {
        ready: false,
        installed: false,
        version,
        status,
        message: Some(message),
        documentation_url: None,
        icon: None,
    };
    let ready = |version: Value, agent: &Value| Inspection {
        ready: true,
        installed: true,
        version,
        status: "ready",
        message: None,
        documentation_url: ["website", "repository"]
            .iter()
            .find_map(|key| agent[*key].as_str())
            .map(str::to_owned),
        icon: agent["icon"].as_str().map(str::to_owned),
    };
    let config = &instance["config"];
    let catalog = Catalog::new(base_dir, caches, super::acp_flavor::instance_env(instance));
    let runs = |command: &str| resolve_executable(command, catalog.env_path.as_deref()).is_some();
    let unconfigured = || {
        let message = "Select an ACP Registry agent or configure a local ACP executable before starting a thread.";
        not_ready("warning", Value::Null, message.into())
    };
    let Some(settings) = Settings::of(config) else {
        let command = config["commandPath"].as_str().unwrap_or_default().trim();
        if command.is_empty() {
            return unconfigured();
        }
        if !runs(command) {
            let message = "Local ACP executable is not available on this environment's PATH.";
            return not_ready("error", Value::Null, message.into());
        }
        return ready(Value::Null, &Value::Null);
    };
    let id = settings.agent_id;
    if id.is_empty() {
        return unconfigured();
    }
    let index = match loaded_index(caches).await {
        Ok(index) => index,
        Err(error) => {
            let reason = error["message"].as_str().unwrap_or_default();
            let message = format!("Could not inspect ACP Registry agent: {reason}");
            return not_ready("error", Value::Null, message);
        }
    };
    let Some(agent) = settings.agent(&index) else {
        let message = format!("ACP Registry does not contain agent '{id}'.");
        return not_ready("error", Value::Null, message);
    };
    let version = agent["version"].clone();
    let Some((kind, entry)) = settings.distribution(agent) else {
        let message = format!(
            "ACP Registry agent '{id}' has no compatible distribution for this environment."
        );
        return not_ready("error", version, message);
    };
    let missing = |runner: &str| {
        let message =
            format!("ACP executable '{runner}' is not available on this environment's PATH.");
        not_ready("error", version.clone(), message)
    };
    if !settings.executable.is_empty() {
        return if runs(settings.executable) {
            ready(Value::Null, agent)
        } else {
            missing(settings.executable)
        };
    }
    if kind != "binary" {
        let runner = if kind == "npx" { "npm" } else { "uv" };
        return if runs(runner) {
            ready(version, agent)
        } else {
            missing(runner)
        };
    }
    let platform = platform_target().unwrap_or_default();
    let segments = command_segments(entry["cmd"].as_str().unwrap_or_default());
    let Some(segments) = segments else {
        let message = format!(
            "ACP Registry agent '{id}' has no compatible distribution for this environment."
        );
        return not_ready("error", version, message);
    };
    let root = catalog.agent_root(agent).join(&platform);
    let executable = segments.iter().fold(root.clone(), |path, s| path.join(s));
    // Any prepared version keeps the agent ready; a launch installs the current one.
    let prepared = || {
        std::fs::read_dir(catalog.tools.join(id))
            .into_iter()
            .flatten()
            .flatten()
            .any(|version| version.path().join(&platform).exists())
    };
    if !executable.exists() {
        if prepared() {
            return ready(version, agent);
        }
        let message =
            format!("ACP Registry agent '{id}' has not been prepared on this environment.");
        return not_ready("warning", version, message);
    }
    match assert_executable_in_root(&root, &executable, false) {
        Ok(_) => ready(version, agent),
        Err(error) => {
            let detail = if error.detail.is_empty() {
                format!("Could not validate cached ACP Registry agent {id}.")
            } else {
                error.detail
            };
            let message = format!("Could not inspect ACP Registry agent: {detail}");
            not_ready("error", Value::Null, message)
        }
    }
}

/// `AcpRegistryCatalog.resolve`: the instance as the local command that launches its agent, which
/// installs a registry agent's current version when it is not there yet.
pub(super) async fn launchable(
    base_dir: &Path,
    caches: &Path,
    instance: &Value,
) -> Result<Value, Value> {
    let Some(settings) = Settings::of(&instance["config"]) else {
        return Ok(instance.clone());
    };
    if settings.agent_id.is_empty() {
        let detail = "ACP Registry provider requires a registry agent ID.";
        return Err(error("agent_not_configured", detail).into_operation());
    }
    let catalog = Catalog::new(base_dir, caches, super::acp_flavor::instance_env(instance));
    let index = loaded_index(caches).await?;
    let failure = match resolve(&catalog, &settings, &index, instance).await {
        Ok(resolved) => return Ok(resolved),
        Err(failure) => failure,
    };
    // A cached index can pin a version whose archive was since removed upstream.
    if failure.reason == "download_failed"
        && let Ok(latest) = recent_index_for_prepare(caches).await
    {
        let identity = |index: &Value| {
            let agent = settings.agent(index)?;
            Some((agent["version"].clone(), settings.distribution(agent)?))
        };
        if identity(&latest) != identity(&index) {
            return resolve(&catalog, &settings, &latest, instance)
                .await
                .map_err(InstallError::into_operation);
        }
    }
    Err(failure.into_operation())
}

async fn resolve(
    catalog: &Catalog,
    settings: &Settings<'_>,
    index: &Value,
    instance: &Value,
) -> Result<Value, InstallError> {
    let id = settings.agent_id;
    let agent = settings.agent(index).ok_or_else(|| {
        error(
            "agent_not_found",
            format!("ACP Registry does not contain agent '{id}'."),
        )
    })?;
    let (kind, entry) = settings
        .distribution(agent)
        .ok_or_else(|| incompatible(id, settings.preference))?;
    let mut env = catalog.env.clone();
    for (name, value) in entry["env"].as_object().into_iter().flatten() {
        env.push((name.clone(), value.as_str().unwrap_or_default().to_owned()));
    }
    let command = if settings.executable.is_empty() {
        let lock = permit(id);
        let _held = lock.lock().await;
        if kind == "binary" {
            install_binary(catalog, agent, &entry).await?
        } else {
            let package = entry["package"].as_str().unwrap_or_default();
            let installed = ensure_global_package(catalog, agent, kind, package).await?;
            let path = env
                .iter()
                .rfind(|(name, _)| name == "PATH")
                .map(|(_, value)| value.clone())
                .or_else(|| catalog.env_path.clone());
            let directory = installed["binDirectory"].as_str().unwrap_or_default();
            env.push(("PATH".into(), merge_path(directory, path.as_deref())));
            PathBuf::from(installed["executablePath"].as_str().unwrap_or_default())
        }
    } else {
        let executable = settings.executable;
        resolve_executable(executable, catalog.env_path.as_deref()).ok_or_else(|| {
            error(
                "runner_unavailable",
                format!(
                    "ACP Registry agent {id} requires '{executable}', but it is not available on this provider instance's PATH."
                ),
            )
        })?
    };
    let mut resolved = instance.clone();
    resolved["config"]["commandPath"] = json!(command);
    resolved["config"]["commandArgs"] = match &entry["args"] {
        Value::Null => json!([]),
        args => args.clone(),
    };
    resolved["environment"] = env
        .into_iter()
        .map(|(name, value)| json!({"name": name, "value": value}))
        .collect();
    Ok(resolved)
}

/// `server.prepareAcpRegistryAgent`.
pub(crate) async fn prepare(base_dir: &Path, caches: &Path, input: &Value) -> Result<Value, Value> {
    let index = recent_index_for_prepare(caches).await?;
    let agent_id = input["agentId"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_owned();
    let Some(agent) = index["agents"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|agent| agent["id"] == agent_id.as_str())
        .cloned()
    else {
        return Err(error(
            "agent_not_found",
            format!("ACP Registry does not contain agent '{agent_id}'."),
        )
        .into_operation());
    };
    let target = platform_target();
    let Some((kind, entry)) = resolve_distribution(&agent, target.as_deref()) else {
        return Err(incompatible(&agent_id, "auto").into_operation());
    };
    let catalog = Catalog::new(base_dir, caches, Vec::new());
    let lock = permit(&agent_id);
    let _held = lock.lock().await;
    let installed = if kind == "binary" {
        install_binary(&catalog, &agent, &entry).await.map(|_| ())
    } else {
        let spec = entry["package"].as_str().unwrap_or_default().to_owned();
        ensure_global_package(&catalog, &agent, kind, &spec)
            .await
            .map(|_| ())
    };
    installed.map_err(InstallError::into_operation)?;
    Ok(
        json!({"agentId": agent["id"], "version": agent["version"], "distribution": kind, "prepared": true}),
    )
}
