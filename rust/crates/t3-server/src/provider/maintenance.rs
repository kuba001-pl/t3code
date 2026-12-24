//! Provider maintenance (`@t3tools/provider-core/server/maintenanceResolver`): which package
//! manager or native updater owns a provider's executable, the command that updates it, where
//! its latest installable version comes from, and the `versionAdvisory` built from both.
//!
//! Ownership is proven from the executable's resolved and real paths plus read-only probes of
//! the owning package manager (`npm outdated`, `pnpm outdated`, `bun outdated`, `mise which`,
//! `brew --prefix`, `port provides`, ...). Nothing here installs anything: the update command
//! only runs from [`super::maintenance_runner`] when a user asks for it.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::antigravity::install::Installation;
use super::lock;

const LATEST_VERSION_TIMEOUT: Duration = Duration::from_secs(4);
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_MAX_BYTES: usize = 256 * 1_024;
const WRAPPER_SCRIPT_MAX_BYTES: u64 = 16 * 1_024;
const UPDATE_ACTION_MESSAGE: &str = "Install the update now or review provider settings.";
const CAPABILITIES_TTL: Duration = Duration::from_secs(60 * 60);
const FOUND_TTL: Duration = Duration::from_secs(60 * 60);
const MISSING_TTL: Duration = Duration::from_secs(60);
pub(crate) const HOMEBREW_LOCK_KEY: &str = "homebrew";

pub(crate) type Env = Vec<(String, String)>;

/// `ProviderMaintenanceCommandAction`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct UpdateAction {
    pub command: String,
    pub executable: String,
    pub args: Vec<String>,
    pub lock_key: String,
    pub env: Option<Env>,
}

/// How the installer itself names its latest installable version (`lookupLatestVersion`).
#[derive(Clone)]
pub(crate) enum Lookup {
    /// Google's channel for `agy`.
    Antigravity(Arc<Installation>),
    /// `runProbe` whose trimmed stdout is the version (`mise latest`).
    MiseLatest {
        mise: String,
        tool: String,
        env: Env,
    },
    Homebrew {
        brew: String,
        name: String,
        cask: bool,
        env: Env,
    },
    NpmGlobal {
        package: String,
        prefix: String,
        env: Env,
    },
    Pnpm {
        package: String,
        env: Env,
    },
    Bun {
        package: String,
        env: Env,
    },
    VitePlus {
        package: String,
        env: Env,
    },
    /// A release channel answering with the bare version (Claude's native updater).
    PlainHttp(String),
    /// Codex's native channel (`{"tag_name": "rust-v1.2.3"}`).
    CodexChannel(String),
    /// `npm view --global --json <pkg>@latest version` through the user's own npm, after
    /// `first` when it answers nothing.
    ConfiguredNpm {
        npm: String,
        package: String,
        env: Env,
        cache_dir: Option<PathBuf>,
        first: Option<Box<Lookup>>,
    },
}

/// `ProviderMaintenanceCapabilities`.
#[derive(Clone, Default)]
pub(crate) struct Capabilities {
    pub package_name: Option<String>,
    pub update: Option<UpdateAction>,
    /// `latestVersion`: `None` is unset (npm's registry tag may answer), `Some(None)` is an
    /// explicit `null` (only the installer's own answer counts).
    pub latest_version: Option<Option<String>>,
    pub lookup: Option<Lookup>,
    pub latest_version_cache_key: Option<String>,
    pub install_path: Option<String>,
    pub manual_command: Option<String>,
    /// `managedUpdate`: T3's own installer brings the latest version.
    pub managed: Option<Arc<Installation>>,
    /// `requireVerifiedLatestVersion`: no update without knowing which version it brings.
    pub verifies_latest: bool,
}

impl Capabilities {
    pub fn can_update(&self) -> bool {
        self.update.is_some() || self.managed.is_some()
    }
}

/// `ProviderMaintenanceResolutionContext`.
#[derive(Clone, Debug)]
pub(crate) struct Context {
    pub resolved: String,
    pub real: String,
    pub env: Env,
}

/// The `nativeUpdate` of a `PackageManagedProviderMaintenanceDefinition`.
pub(crate) struct NativeUpdate {
    pub args: &'static [&'static str],
    pub is_command_path: Option<fn(&str) -> bool>,
    pub requires_command_path: bool,
    pub env: Option<fn(&Context) -> Env>,
}

/// `PackageManagedProviderMaintenanceDefinition`.
pub(crate) struct Definition {
    pub provider: &'static str,
    pub package: &'static str,
    pub native: Option<NativeUpdate>,
    /// The mise tool and whether `mise upgrade` may move it.
    pub mise: Option<(&'static str, bool)>,
}

fn quote_shell_word(word: &str) -> String {
    if !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_./:@=-".contains(c))
    {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// `makeProviderMaintenanceCapabilities` with an update command.
fn with_update(
    package: Option<&str>,
    executable: &str,
    args: Vec<String>,
    lock_key: &str,
    command: Option<String>,
    env: Option<Env>,
) -> Capabilities {
    let command = command.unwrap_or_else(|| {
        std::iter::once(quote_shell_word(executable))
            .chain(args.iter().map(|arg| quote_shell_word(arg)))
            .collect::<Vec<_>>()
            .join(" ")
    });
    Capabilities {
        package_name: package.map(str::to_owned),
        update: Some(UpdateAction {
            command,
            executable: executable.to_owned(),
            args,
            lock_key: lock_key.to_owned(),
            env,
        }),
        ..Capabilities::default()
    }
}

/// `makeManualOnlyProviderMaintenanceCapabilities`.
pub(crate) fn manual(
    provider: &str,
    package: Option<&str>,
    install_path: Option<&str>,
) -> Capabilities {
    let _ = provider;
    Capabilities {
        package_name: package.map(str::to_owned),
        install_path: install_path.map(str::to_owned),
        ..Capabilities::default()
    }
}

/// `makeTargetedProviderUpdateAction`.
pub(crate) fn targeted_update(capabilities: &Capabilities, version: &str) -> Option<UpdateAction> {
    let parts: Vec<&str> = version.split('.').collect();
    if parts.len() != 3
        || parts
            .iter()
            .any(|part| part.is_empty() || !part.chars().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    let update = capabilities.update.as_ref()?;
    let package = capabilities.package_name.as_deref()?;
    let key = update.lock_key.as_str();
    if !(key.starts_with("npm-global:")
        || [
            "bun-global",
            "pnpm-global",
            "vite-plus-global",
            "yarn-global",
            "volta",
        ]
        .contains(&key))
    {
        return None;
    }
    let latest = format!("{package}@latest");
    let index = update
        .args
        .iter()
        .position(|arg| *arg == latest || arg == package)?;
    let pinned = format!("{package}@{version}");
    let previous = update.args[index].clone();
    let mut args = update.args.clone();
    args[index] = pinned.clone();
    let command = match update.command.rfind(&previous) {
        Some(at) => format!(
            "{}{}{}",
            &update.command[..at],
            pinned,
            &update.command[at + previous.len()..]
        ),
        None => update.command.clone(),
    };
    Some(UpdateAction {
        command,
        args,
        ..update.clone()
    })
}

/// `resolveLatestProviderUpdateAction`: pnpm installs an exact release, since `@latest` honours
/// `minimumReleaseAge` and would never reach the advertised one.
pub(crate) fn latest_update(
    capabilities: &Capabilities,
    latest: Option<&str>,
) -> Option<UpdateAction> {
    let update = capabilities.update.as_ref()?;
    match latest {
        Some(latest) if update.lock_key == "pnpm-global" => {
            targeted_update(capabilities, latest).or_else(|| Some(update.clone()))
        }
        _ => Some(update.clone()),
    }
}

pub(crate) fn normalize(path: &str) -> String {
    path.replace('\\', "/").to_lowercase()
}

fn is_vite_plus_path(path: &str) -> bool {
    let normalized = normalize(path);
    [
        "/.vite-plus/bin/",
        "/.local/share/vite-plus/bin/",
        "/appdata/local/vite-plus/bin/",
    ]
    .iter()
    .any(|segment| normalized.contains(segment))
}

fn is_bun_global_path(path: &str) -> bool {
    let normalized = normalize(path);
    normalized
        .rsplit_once("/.bun/bin/")
        .is_some_and(|(_, name)| !name.is_empty() && !name.contains('/'))
}

fn is_yarn_global_path(path: &str) -> bool {
    let normalized = normalize(path);
    normalized.contains("/yarn/global/node_modules/")
        || normalized.contains("/yarn/data/global/node_modules/")
}

fn env_get<'a>(env: &'a Env, name: &str) -> Option<&'a str> {
    env.iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn is_mise_path(path: &str, env: &Env) -> bool {
    let normalized = normalize(path);
    let dir = |root: Option<&str>, segments: &[&str]| -> Option<String> {
        let root = root.filter(|root| !root.is_empty())?;
        let mut parts = vec![normalize(root).trim_end_matches('/').to_owned()];
        parts.extend(segments.iter().map(|s| (*s).to_owned()));
        Some(parts.join("/"))
    };
    let data = env_get(env, "MISE_DATA_DIR");
    let system = env_get(env, "MISE_SYSTEM_DATA_DIR");
    let install_roots = [
        dir(data, &["installs"]),
        dir(data, &["i"]),
        dir(system, &["installs"]),
        dir(env_get(env, "MISE_INSTALLS_DIR"), &[]),
        dir(env_get(env, "MISE_INSTALL_STORE_DIR"), &[]),
        dir(env_get(env, "MISE_SYSTEM_INSTALLS_DIR"), &[]),
    ];
    let other_roots = [
        dir(data, &["shims"]),
        dir(data, &["command-wrappers"]),
        dir(system, &["shims"]),
    ];
    let under = |root: &Option<String>| {
        root.as_ref()
            .is_some_and(|root| normalized.starts_with(&format!("{root}/")))
    };
    (normalized.contains("/mise/installs/") && !normalized.contains("/mise/installs/node/"))
        || normalized.contains("/mise/shims/")
        || normalized.contains("/mise/command-wrappers/")
        || install_roots
            .iter()
            .any(|root| under(root) && !under(&root.as_ref().map(|r| format!("{r}/node"))))
        || other_roots.iter().any(under)
}

fn is_mise_executable(path: &str) -> bool {
    let normalized = normalize(path);
    let name = normalized.rsplit('/').next().unwrap_or_default();
    name == "mise" || name == "mise.exe"
}

pub(crate) fn is_nix_store_path(path: &str) -> bool {
    normalize(path).starts_with("/nix/store/")
}

fn is_pnpm_global_path(path: &str) -> bool {
    let normalized = normalize(path);
    [
        "/.local/share/pnpm/",
        "/library/pnpm/",
        "/local/share/pnpm/",
        "/appdata/local/pnpm/",
        "/pnpm/global/",
    ]
    .iter()
    .any(|segment| normalized.contains(segment))
}

/// `npmGlobalPrefixFromCommandPath`.
pub(crate) fn npm_global_prefix(real: &str, package: &str) -> Option<String> {
    let slash = real.replace('\\', "/");
    let normalized = slash.to_lowercase();
    let segment = format!("/lib/node_modules/{}/", package.to_lowercase());
    let index = normalized.rfind(&segment)?;
    let before = &normalized[..index];
    if before.contains("/node_modules/") {
        return None;
    }
    // Mise tool layouts resemble npm globals; only globals under its Node install belong to npm.
    if let Some(at) = before.rfind("/mise/installs/") {
        let rest = &before[at + "/mise/installs/".len()..];
        let mut parts = rest.split('/');
        if let (Some(tool), Some(version), None) = (parts.next(), parts.next(), parts.next())
            && !version.is_empty()
            && tool != "node"
        {
            return None;
        }
    }
    Some(if index == 0 {
        "/".to_owned()
    } else {
        slash[..index].to_owned()
    })
}

struct HomebrewOwnership {
    cask: bool,
    name: String,
    prefix: String,
}

/// `homebrewOwnershipFromCommandPath` finds an owner.
pub(crate) fn is_homebrew_path(real: &str) -> bool {
    homebrew_ownership(real).is_some()
}

fn homebrew_ownership(real: &str) -> Option<HomebrewOwnership> {
    let slash = real.replace('\\', "/");
    let lower = slash.to_lowercase();
    // `^(.*)\/(cellar|caskroom)\/([^/]+)\/[^/]+\/` — the first (greedy, so the last) keg.
    for (kind, cask) in [("/cellar/", false), ("/caskroom/", true)] {
        let mut search = lower.len();
        while let Some(at) = lower[..search].rfind(kind) {
            let rest = &slash[at + kind.len()..];
            let mut parts = rest.splitn(3, '/');
            if let (Some(name), Some(version), Some(_)) = (parts.next(), parts.next(), parts.next())
                && !name.is_empty()
                && !version.is_empty()
            {
                return Some(HomebrewOwnership {
                    cask,
                    name: name.to_owned(),
                    prefix: slash[..at].to_owned(),
                });
            }
            search = at;
        }
    }
    None
}

/// `parseHomebrewLatestVersion`.
fn homebrew_latest(info: &str, cask: bool) -> Option<String> {
    let info: Value = serde_json::from_str(info).ok()?;
    let raw = if cask {
        info["casks"][0]["version"]
            .as_str()
            .map(|version| version.split(',').next().unwrap_or_default().to_owned())
    } else {
        info["formulae"][0]["versions"]["stable"]
            .as_str()
            .map(str::to_owned)
    };
    non_empty(raw.as_deref()).filter(|version| version != "latest")
}

/// `stripAppImageRuntimeEnv`: an AppImage's runtime variables never reach a provider tool.
fn is_appimage_runtime_var(key: &str) -> bool {
    matches!(key, "APPIMAGE" | "APPDIR" | "ARGV0" | "OWD")
}

/// The process environment probes and updaters see: the server's, then the context's.
pub(crate) fn merged_env(env: &Env) -> Vec<(String, String)> {
    let mut merged: Vec<(String, String)> = std::env::vars()
        .filter(|(key, _)| !is_appimage_runtime_var(key))
        .collect();
    for (key, value) in env {
        merged.retain(|(existing, _)| existing != key);
        merged.push((key.clone(), value.clone()));
    }
    merged
}

/// `resolveCommandPath`: an absolute or relative path as given, else the first executable on
/// the environment's `PATH`.
pub(crate) fn resolve_command(command: &str, env: &Env) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    let executable = |path: &Path| {
        std::fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    };
    if command.contains('/') {
        return executable(Path::new(command)).then(|| command.to_owned());
    }
    let path = env_get(env, "PATH")
        .map(str::to_owned)
        .or_else(|| std::env::var("PATH").ok())?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(command))
        .find(|candidate| executable(candidate))
        .map(|found| found.display().to_string())
}

fn real_path(path: &str) -> String {
    std::fs::canonicalize(path).map_or_else(|_| path.to_owned(), |real| real.display().to_string())
}

/// `runProbe`: stdout of a successful (by `ok_codes`) run within the size limit, else `None`.
async fn run_probe(
    command: &str,
    args: &[&str],
    env: &Env,
    ok_codes: &[i32],
    timeout: Option<Duration>,
) -> Option<String> {
    use tokio::io::AsyncReadExt;
    let merged = merged_env(env);
    let resolved = resolve_command(command, &merged)?;
    let mut child = tokio::process::Command::new(&resolved)
        .args(args)
        .env_clear()
        .envs(merged)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let mut stderr = child.stderr.take()?;
    let run = async {
        let mut out = Vec::new();
        let drain = async {
            let mut sink = Vec::new();
            let _ = stderr.read_to_end(&mut sink).await;
        };
        let read = async {
            let mut chunk = [0u8; 8192];
            loop {
                match stdout.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        out.extend_from_slice(&chunk[..n]);
                        if out.len() > PROBE_MAX_BYTES {
                            break;
                        }
                    }
                }
            }
        };
        tokio::join!(read, drain);
        let status = child.wait().await.ok()?;
        if out.len() > PROBE_MAX_BYTES || !ok_codes.contains(&status.code().unwrap_or(-1)) {
            return None;
        }
        Some(String::from_utf8_lossy(&out).into_owned())
    };
    match timeout {
        Some(timeout) => tokio::time::timeout(timeout, run).await.ok().flatten(),
        None => run.await,
    }
}

fn outdated_latest(entry: &Value) -> Option<String> {
    let entry = match entry {
        Value::Array(rows) => rows.first()?,
        other => other,
    };
    non_empty(entry["latest"].as_str())
}

/// Provider packages npm may own; one `npm outdated` names every one installed in the prefix.
fn npm_package_names() -> &'static Mutex<Vec<String>> {
    static NAMES: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    NAMES.get_or_init(|| {
        Mutex::new(
            [
                "@openai/codex",
                "@anthropic-ai/claude-code",
                "@earendil-works/pi-coding-agent",
            ]
            .map(str::to_owned)
            .to_vec(),
        )
    })
}

fn remember_npm_package(package: &str) {
    let mut names = lock(npm_package_names());
    if !names.iter().any(|name| name == package) {
        names.push(package.to_owned());
    }
}

const NPM_IGNORED: fn(&str) -> bool =
    |name| name.to_uppercase().starts_with("CLAUDE") || name == "ELECTRON_RUN_AS_NODE";

/// `runNpmGlobalLatestVersions` for one package.
async fn npm_global_latest(package: &str, prefix: &str, env: &Env) -> Option<String> {
    let npm = resolve_command("npm", &merged_env(env))?;
    let env: Env = env
        .iter()
        .filter(|(k, _)| !NPM_IGNORED(k))
        .cloned()
        .collect();
    let others: Vec<String> = lock(npm_package_names())
        .iter()
        .filter(|name| *name != package)
        .filter(|name| {
            [Path::new(prefix).join("lib"), PathBuf::from(prefix)]
                .iter()
                .any(|root| {
                    root.join("node_modules")
                        .join(name)
                        .join("package.json")
                        .exists()
                })
        })
        .cloned()
        .collect();
    let mut names = vec![package.to_owned()];
    names.extend(others);
    let mut args = vec!["outdated", "-g", "--prefix", prefix, "--json"];
    args.extend(names.iter().map(String::as_str));
    let outdated = run_probe(&npm, &args, &env, &[0, 1], None).await?;
    let entries: Value = serde_json::from_str(&outdated).ok()?;
    if !entries.is_object() || entries.get("error").is_some() {
        return None;
    }
    if let Some(latest) = outdated_latest(&entries[package]) {
        return Some(latest);
    }
    let current: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|name| outdated_latest(&entries[*name]).is_none())
        .collect();
    let mut args = vec!["ls", "-g", "--prefix", prefix, "--depth", "0", "--json"];
    args.extend(current);
    let listed = run_probe(&npm, &args, &env, &[0, 1], Some(PROBE_TIMEOUT)).await?;
    let listed: Value = serde_json::from_str(&listed).ok()?;
    non_empty(listed["dependencies"][package]["version"].as_str())
}

/// `resolvePnpmGlobalLatestVersion`.
async fn pnpm_latest(package: &str, env: &Env) -> Option<String> {
    let pnpm = resolve_command("pnpm", &merged_env(env))?;
    let outdated = run_probe(
        &pnpm,
        &[
            "outdated",
            "-g",
            "--reporter=silent",
            "--format",
            "json",
            package,
        ],
        env,
        &[0, 1],
        Some(PROBE_TIMEOUT),
    )
    .await?;
    let entries: Value = serde_json::from_str(&outdated).ok()?;
    if !entries.is_object() {
        return None;
    }
    if let Some(latest) = outdated_latest(&entries[package]) {
        return Some(latest);
    }
    let listed = run_probe(
        &pnpm,
        &[
            "ls",
            "-g",
            "--reporter=silent",
            "--depth",
            "0",
            "--json",
            package,
        ],
        env,
        &[0],
        Some(PROBE_TIMEOUT),
    )
    .await?;
    let listed: Value = serde_json::from_str(&listed).ok()?;
    non_empty(listed[0]["dependencies"][package]["version"].as_str())
}

/// `parseBunOutdatedLatestVersion`.
fn bun_outdated_latest(output: &str, package: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let cells: Vec<&str> = line.split('|').map(str::trim).collect();
        (cells.len() == 6 && cells[1] == package)
            .then(|| non_empty(Some(cells[4].trim_end_matches(" *"))))
            .flatten()
    })
}

async fn bun_latest(package: &str, env: &Env) -> Option<String> {
    let bun = resolve_command("bun", &merged_env(env))?;
    let mut env = env.clone();
    env.push(("FORCE_COLOR".into(), "0".into()));
    let outdated = run_probe(
        &bun,
        &["outdated", "-g", package],
        &env,
        &[0],
        Some(PROBE_TIMEOUT),
    )
    .await?;
    bun_outdated_latest(&outdated, package)
}

/// `parseNpmPackVersion`.
fn npm_pack_version(stdout: &str, package: &str) -> Option<String> {
    let prefix = format!("{}-", package.trim_start_matches('@').replacen('/', "-", 1));
    let name = stdout.trim();
    let version = name.strip_prefix(&prefix)?.strip_suffix(".tgz")?;
    (!version.is_empty() && !version.contains(char::is_whitespace)).then(|| version.to_owned())
}

async fn vite_plus_latest(package: &str, env: &Env) -> Option<String> {
    let current = run_probe(
        "vp",
        &["env", "current", "--json"],
        env,
        &[0],
        Some(PROBE_TIMEOUT),
    )
    .await?;
    let current: Value = serde_json::from_str(&current).ok()?;
    let node = &current["node"];
    let bin = node["bin_path"].as_str()?;
    if node["installed"] != true || node["source"] == "system PATH" || !Path::new(bin).is_absolute()
    {
        return None;
    }
    let npm = Path::new(bin).parent()?.join("npm");
    let spec = format!("{package}@latest");
    let packed = run_probe(
        &npm.display().to_string(),
        &["pack", "--dry-run", "--json=false", "--global", &spec],
        env,
        &[0],
        Some(PROBE_TIMEOUT),
    )
    .await?;
    npm_pack_version(&packed, package)
}

async fn http_text(url: &str) -> Option<String> {
    let client = crate::http_client::builder()
        .timeout(LATEST_VERSION_TIMEOUT)
        .build()
        .ok()?;
    let response = client.get(url).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.text().await.ok()
}

/// `fetchNpmLatestVersion`: the registry's `latest` tag.
async fn npm_registry_latest(package: &str) -> Option<String> {
    let url = format!(
        "https://registry.npmjs.org/{}/latest",
        urlencoding_component(package)
    );
    let client = crate::http_client::builder()
        .timeout(LATEST_VERSION_TIMEOUT)
        .build()
        .ok()?;
    let response = client
        .get(url)
        .header("accept", "application/json")
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let body: Value = response.json().await.ok()?;
    non_empty(body["version"].as_str())
}

fn urlencoding_component(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn is_semver(version: &str) -> bool {
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

impl Lookup {
    fn run(&self) -> std::pin::Pin<Box<dyn Future<Output = Option<String>> + Send + '_>> {
        Box::pin(async move {
            match self {
                Lookup::MiseLatest { mise, tool, env } => {
                    let latest =
                        run_probe(mise, &["latest", tool], env, &[0], Some(PROBE_TIMEOUT)).await;
                    non_empty(latest.as_deref()).filter(|v| !v.contains(char::is_whitespace))
                }
                Lookup::Homebrew {
                    brew,
                    name,
                    cask,
                    env,
                } => {
                    let info = run_probe(
                        brew,
                        &["info", "--json=v2", name],
                        env,
                        &[0],
                        Some(PROBE_TIMEOUT),
                    )
                    .await?;
                    homebrew_latest(&info, *cask)
                }
                Lookup::NpmGlobal {
                    package,
                    prefix,
                    env,
                } => npm_global_latest(package, prefix, env).await,
                Lookup::Pnpm { package, env } => pnpm_latest(package, env).await,
                Lookup::Bun { package, env } => bun_latest(package, env).await,
                Lookup::VitePlus { package, env } => vite_plus_latest(package, env).await,
                Lookup::Antigravity(installation) => installation.channel_version().await,
                Lookup::PlainHttp(url) => {
                    let text = http_text(url).await?;
                    let text = text.trim();
                    is_semver(text).then(|| text.to_owned())
                }
                Lookup::CodexChannel(url) => {
                    let text = http_text(url).await?;
                    let release: Value = serde_json::from_str(&text).ok()?;
                    let tag = release["tag_name"].as_str()?;
                    let version = tag.strip_prefix("rust-v").unwrap_or(tag);
                    let version = version.strip_prefix('v').unwrap_or(version);
                    non_empty(Some(version))
                }
                Lookup::ConfiguredNpm {
                    npm,
                    package,
                    env,
                    cache_dir,
                    first,
                } => {
                    if let Some(first) = first
                        && let Some(found) = first.run().await
                    {
                        return Some(found);
                    }
                    let mut env = env.clone();
                    if let Some(dir) = cache_dir {
                        env.push(("npm_config_cache".into(), dir.display().to_string()));
                    }
                    let spec = format!("{package}@latest");
                    let out = run_probe(
                        npm,
                        &["view", "--global", "--json", &spec, "version"],
                        &env,
                        &[0],
                        None,
                    )
                    .await?;
                    let value: Value = serde_json::from_str(out.trim()).ok()?;
                    let version = match &value {
                        Value::String(v) => Some(v.as_str()),
                        Value::Array(items) if items.len() == 1 => items[0].as_str(),
                        _ => None,
                    };
                    let version = non_empty(version);
                    if version.is_none() {
                        eprintln!(
                            "maintenance: configured npm version lookup failed for {package}"
                        );
                    }
                    version
                }
            }
        })
    }
}

/// `followVitePlusSystemFirstShim`, `followOmarchyAccountDispatcher` and `resolveNextOnPath`.
fn resolve_next_on_path(context: &Context) -> Context {
    let shim_dir = Path::new(&context.resolved)
        .parent()
        .map(|dir| {
            normalize(&dir.display().to_string())
                .trim_end_matches('/')
                .to_owned()
        })
        .unwrap_or_default();
    let mut env = context.env.clone();
    let path = env_get(&env, "PATH")
        .map(str::to_owned)
        .or_else(|| std::env::var("PATH").ok())
        .unwrap_or_default();
    let filtered: Vec<&str> = path
        .split(':')
        .filter(|entry| normalize(entry).trim_end_matches('/') != shim_dir)
        .collect();
    env.retain(|(key, _)| key != "PATH");
    env.push(("PATH".into(), filtered.join(":")));
    let command = Path::new(&context.resolved)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    match resolve_command(&command, &env) {
        Some(resolved) => Context {
            real: real_path(&resolved),
            resolved,
            env: context.env.clone(),
        },
        None => context.clone(),
    }
}

fn follow_shims(context: Context) -> Context {
    let context =
        if normalize(&context.resolved).contains("/.local/share/omarchy/agent-accounts/bin/") {
            resolve_next_on_path(&context)
        } else {
            context
        };
    if !is_vite_plus_path(&context.resolved) {
        return context;
    }
    let shim_dir = Path::new(&context.resolved)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let data_dir = shim_dir.parent().map(Path::to_path_buf).unwrap_or_default();
    let data_text = data_dir.display().to_string().replace('\\', "/");
    let home = if env_get(&context.env, "VP_HOME").is_some_and(|v| !v.is_empty()) {
        None
    } else {
        data_text
            .strip_suffix("/.local/share/vite-plus")
            .map(str::to_owned)
    };
    let mut config_paths = Vec::new();
    if let Some(home) = home {
        let config = env_get(&context.env, "XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| Path::new(&home).join(".config"));
        config_paths.push(config.join("vite-plus").join("config.json"));
    }
    config_paths.push(data_dir.join("config.json"));
    let config = config_paths
        .iter()
        .find_map(|path| std::fs::read_to_string(path).ok())
        .unwrap_or_default();
    let system_first = serde_json::from_str::<Value>(&config)
        .is_ok_and(|config| config["shimMode"] == "system_first");
    if system_first {
        resolve_next_on_path(&context)
    } else {
        context
    }
}

/// `readWrapperScript`.
pub(crate) fn read_wrapper_script(path: &str) -> String {
    match std::fs::metadata(path) {
        Ok(meta) if meta.len() <= WRAPPER_SCRIPT_MAX_BYTES => {
            std::fs::read_to_string(path).unwrap_or_default()
        }
        _ => String::new(),
    }
}

fn is_mise_wrapper_script(context: &Context) -> bool {
    let script = read_wrapper_script(&context.real);
    script.starts_with("#!")
        && script
            .split_whitespace()
            .collect::<Vec<_>>()
            .windows(2)
            .any(|pair| {
                pair[0].ends_with("mise")
                    && (pair[0] == "mise" || pair[0].ends_with("/mise"))
                    && (pair[1] == "x" || pair[1] == "exec")
            })
}

fn mise_tool_installs(listing: &str, tool: &str) -> Vec<Value> {
    let Ok(value) = serde_json::from_str::<Value>(listing) else {
        return Vec::new();
    };
    match value {
        Value::Array(installs) if installs.iter().all(|i| i["install_path"].is_string()) => {
            installs
        }
        Value::Object(by_tool) if by_tool.keys().all(|key| key == tool) => by_tool
            .get(tool)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// `resolveMiseProviderMaintenance`: `None` when mise does not own the executable.
async fn resolve_mise(
    provider: &str,
    package: Option<&str>,
    mise: Option<(&str, bool)>,
    context: &Context,
) -> Option<Capabilities> {
    let is_shim = is_mise_executable(&context.real);
    let looks_mise = is_shim
        || [&context.resolved, &context.real]
            .iter()
            .any(|path| is_mise_path(path, &context.env))
        || is_mise_wrapper_script(context);
    let manual_at = |path: &str| Some(manual(provider, package, Some(path)));
    let not_owned = |path: &str| if looks_mise { manual_at(path) } else { None };
    let command_name = normalize(&context.resolved)
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .trim_end_matches(".exe")
        .trim_end_matches(".cmd")
        .trim_end_matches(".bat")
        .trim_end_matches(".ps1")
        .to_owned();
    let Some((tool, upgrade)) = mise else {
        return not_owned(&context.real);
    };
    if is_shim && command_name != tool {
        return manual_at(&context.real);
    }
    let mise_path = resolve_command("mise", &merged_env(&context.env))
        .or_else(|| is_shim.then(|| context.real.clone()));
    let Some(mise_path) = mise_path else {
        return not_owned(&context.real);
    };
    let which = run_probe(
        &mise_path,
        &["which", tool],
        &context.env,
        &[0],
        Some(PROBE_TIMEOUT),
    )
    .await;
    let resolved_path = non_empty(which.as_deref()).map(|path| real_path(&path));
    let binary_path = if is_shim {
        resolved_path.clone()
    } else {
        Some(context.real.clone())
    };
    let Some(binary_path) = binary_path else {
        return manual_at(&context.real);
    };
    let binary = normalize(&binary_path);
    let runs_binary = resolved_path
        .as_deref()
        .is_some_and(|path| normalize(path) == binary);
    let Some(listing) = run_probe(
        &mise_path,
        &["ls", "--json", "--installed", tool],
        &context.env,
        &[0],
        Some(PROBE_TIMEOUT),
    )
    .await
    else {
        return if runs_binary {
            manual_at(&binary_path)
        } else {
            not_owned(&binary_path)
        };
    };
    let is_under = |path: &str, dir: &str| {
        path.starts_with(&format!("{}/", normalize(dir).trim_end_matches('/')))
    };
    let owning: Vec<Value> = mise_tool_installs(&listing, tool)
        .into_iter()
        .filter(|install| {
            install["install_path"]
                .as_str()
                .is_some_and(|path| is_under(&binary, &real_path(path)))
        })
        .collect();
    if owning.is_empty() {
        return not_owned(&binary_path);
    }
    if !runs_binary {
        return manual_at(&binary_path);
    }
    let install = owning.iter().find(|candidate| {
        candidate["active"] == true && candidate["requested_version"] == "latest"
    });
    let Some(install) = install.filter(|_| upgrade) else {
        return manual_at(&binary_path);
    };
    let install_path = install["install_path"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    if !is_shim {
        let trimmed = install_path.replace('\\', "/");
        let trimmed = trimmed.trim_end_matches('/');
        let tool_dir = trimmed
            .rsplit_once('/')
            .map_or(trimmed, |(dir, _)| dir)
            .to_owned();
        let latest_dirs =
            [tool_dir.clone(), real_path(&tool_dir)].map(|dir| format!("{dir}/latest"));
        let resolved = normalize(&context.resolved);
        if !latest_dirs.iter().any(|dir| is_under(&resolved, dir)) {
            return manual_at(&binary_path);
        }
    }
    let configured = run_probe(
        &mise_path,
        &["ls", "--json", "--installed"],
        &context.env,
        &[0],
        Some(PROBE_TIMEOUT),
    )
    .await
    .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    let configured_tool = configured
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|by_tool| {
            by_tool.iter().find_map(|(name, installs)| {
                installs
                    .as_array()?
                    .iter()
                    .any(|candidate| {
                        candidate["install_path"].as_str() == Some(install_path.as_str())
                    })
                    .then(|| name.clone())
            })
        })
        .unwrap_or_else(|| tool.to_owned());
    let args = vec!["upgrade".to_owned(), configured_tool];
    let mut capabilities = with_update(
        package,
        &mise_path,
        args.clone(),
        "mise",
        Some(format!("mise {}", args.join(" "))),
        Some(context.env.clone()),
    );
    capabilities.latest_version = Some(None);
    capabilities.lookup = Some(Lookup::MiseLatest {
        mise: mise_path.clone(),
        tool: tool.to_owned(),
        env: context.env.clone(),
    });
    capabilities.latest_version_cache_key = Some(format!(
        "mise\0{mise_path}\0{tool}\0{}",
        env_key(&context.env)
    ));
    Some(capabilities)
}

/// `resolveMacPortsOwner`: the port's name, "" when unusable or unreadable, `None` when MacPorts
/// does not own the command.
async fn macports_owner(context: &Context) -> Option<String> {
    let mut command_paths = vec![context.resolved.clone()];
    if context.real != context.resolved {
        command_paths.push(context.real.clone());
    }
    let mut port_paths: Vec<PathBuf> = Vec::new();
    for path in &command_paths {
        let mut dir = Path::new(path).parent();
        while let Some(current) = dir {
            let candidate = current.join("bin").join("port");
            if !port_paths.contains(&candidate) {
                port_paths.push(candidate);
            }
            dir = current.parent();
        }
    }
    for port in port_paths {
        if !port.exists() {
            continue;
        }
        let prefix = port
            .parent()
            .and_then(Path::parent)
            .map(|dir| {
                format!(
                    "{}/",
                    normalize(&dir.display().to_string()).trim_end_matches('/')
                )
            })
            .unwrap_or_default();
        let owned: Vec<&str> = command_paths
            .iter()
            .map(String::as_str)
            .filter(|path| normalize(path).starts_with(&prefix))
            .collect();
        if owned.is_empty() {
            continue;
        }
        let mut args = vec!["provides"];
        args.extend(owned);
        let Some(output) = run_probe(
            &port.display().to_string(),
            &args,
            &context.env,
            &[0],
            Some(PROBE_TIMEOUT),
        )
        .await
        else {
            return Some(String::new());
        };
        if let Some((_, rest)) = output.split_once("is provided by: ") {
            let name = rest.split_whitespace().next().unwrap_or_default();
            let usable = !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_.+-".contains(c));
            return Some(if usable {
                name.to_owned()
            } else {
                String::new()
            });
        }
    }
    None
}

fn is_volta_install(context: &Context, package: &str) -> bool {
    let Some(volta_home) = Path::new(&context.resolved).parent().and_then(Path::parent) else {
        return false;
    };
    let mut dir = volta_home.join("tools").join("image").join("packages");
    for part in package.split('/') {
        dir = dir.join(part);
    }
    if !dir.exists() {
        return false;
    }
    let real_name = normalize(&context.real);
    let base = real_name.rsplit('/').next().unwrap_or_default();
    if base == "volta-shim" || base == "volta-shim.exe" {
        return true;
    }
    let script = read_wrapper_script(&context.real).replace("\r\n", "\n");
    let script = script.strip_suffix('\n').unwrap_or(&script);
    script == "@echo off\nvolta run %~n0 %*"
        || script == "#!/bin/bash\nvolta run \"$(basename $0)\" \"$@\""
}

/// `resolveHomebrewProviderMaintenance`.
async fn resolve_homebrew(
    package: Option<&str>,
    homebrew: &HomebrewOwnership,
    context: &Context,
) -> Option<Capabilities> {
    let keg_brew = Path::new(&homebrew.prefix).join("bin").join("brew");
    let brew = if keg_brew.exists() {
        keg_brew.display().to_string()
    } else {
        resolve_command("brew", &merged_env(&context.env))?
    };
    let prefix = run_probe(
        &brew,
        &["--prefix"],
        &context.env,
        &[0],
        Some(PROBE_TIMEOUT),
    )
    .await;
    let prefix = non_empty(prefix.as_deref()).map(|prefix| real_path(&prefix))?;
    if normalize(&prefix) != normalize(&homebrew.prefix) {
        return None;
    }
    let args: Vec<String> = if homebrew.cask {
        vec!["upgrade".into(), "--cask".into(), homebrew.name.clone()]
    } else {
        vec!["upgrade".into(), homebrew.name.clone()]
    };
    let mut capabilities = with_update(
        package,
        &brew,
        args.clone(),
        HOMEBREW_LOCK_KEY,
        Some(format!("brew {}", args.join(" "))),
        None,
    );
    capabilities.latest_version = Some(None);
    capabilities.lookup = Some(Lookup::Homebrew {
        brew,
        name: homebrew.name.clone(),
        cask: homebrew.cask,
        env: context.env.clone(),
    });
    Some(capabilities)
}

/// `resolvePackageManagedProviderMaintenance`.
pub(crate) async fn resolve_package_managed(
    definition: &Definition,
    context: Option<Context>,
) -> Capabilities {
    let provider = definition.provider;
    let package = definition.package;
    remember_npm_package(package);
    let Some(context) = context else {
        return manual(provider, Some(package), None);
    };
    let context = follow_shims(context);
    let manual_caps = manual(provider, Some(package), Some(&context.real));
    let command_paths = [context.resolved.clone(), context.real.clone()];
    if let Some(mise) = resolve_mise(provider, Some(package), definition.mise, &context).await {
        return mise;
    }
    if command_paths.iter().any(|path| is_nix_store_path(path)) {
        return manual_caps;
    }
    if let Some(port) = macports_owner(&context).await {
        let mut capabilities = manual(provider, Some(package), Some(&context.real));
        if !port.is_empty() {
            capabilities.manual_command = Some(format!("sudo port upgrade {port}"));
        }
        return capabilities;
    }
    let native = match &definition.native {
        Some(native) => with_update(
            Some(package),
            &context.resolved,
            native.args.iter().map(|arg| (*arg).to_owned()).collect(),
            &format!("{provider}-native"),
            None,
            native.env.map(|env| env(&context)),
        ),
        None => manual_caps.clone(),
    };
    if let Some(native_update) = &definition.native
        && let Some(is_command_path) = native_update.is_command_path
        && command_paths.iter().any(|path| is_command_path(path))
        && npm_global_prefix(&context.real, package).is_none()
    {
        return native;
    }
    let fallback = if definition
        .native
        .as_ref()
        .is_some_and(|n| n.requires_command_path)
        || command_paths
            .iter()
            .any(|path| normalize(path).contains("/node_modules/"))
    {
        manual_caps.clone()
    } else {
        native
    };
    if command_paths.iter().any(|path| is_vite_plus_path(path)) {
        let mut capabilities = with_update(
            Some(package),
            "vp",
            vec!["i".into(), "-g".into(), package.into()],
            "vite-plus-global",
            None,
            Some(context.env.clone()),
        );
        capabilities.lookup = Some(Lookup::VitePlus {
            package: package.into(),
            env: context.env.clone(),
        });
        capabilities.latest_version_cache_key = Some(format!(
            "vite-plus-global\0{package}\0{}",
            env_key(&context.env)
        ));
        return capabilities;
    }
    if let Some(bun_command) = command_paths.iter().find(|path| is_bun_global_path(path)) {
        let install = Path::new(bun_command)
            .parent()
            .and_then(Path::parent)
            .map(|dir| dir.display().to_string())
            .unwrap_or_default();
        let mut env = context.env.clone();
        env.retain(|(key, _)| key != "BUN_INSTALL");
        env.push(("BUN_INSTALL".into(), install));
        let mut capabilities = with_update(
            Some(package),
            "bun",
            vec!["i".into(), "-g".into(), format!("{package}@latest")],
            "bun-global",
            None,
            Some(env.clone()),
        );
        capabilities.lookup = Some(Lookup::Bun {
            package: package.into(),
            env,
        });
        return capabilities;
    }
    if command_paths.iter().any(|path| is_pnpm_global_path(path)) {
        let version = run_probe(
            "pnpm",
            &["--version"],
            &context.env,
            &[0],
            Some(PROBE_TIMEOUT),
        )
        .await;
        let allow_build = version
            .as_deref()
            .is_some_and(|v| super::status_flavors::compare_versions(v.trim(), "10.4.0").is_ge());
        let mut args = vec!["add".to_owned(), "-g".to_owned()];
        if allow_build {
            args.push(format!("--allow-build={package}"));
        }
        args.push(format!("{package}@latest"));
        let mut capabilities = with_update(
            Some(package),
            "pnpm",
            args,
            "pnpm-global",
            None,
            Some(context.env.clone()),
        );
        capabilities.lookup = Some(Lookup::Pnpm {
            package: package.into(),
            env: context.env.clone(),
        });
        return capabilities;
    }
    if command_paths.iter().any(|path| is_yarn_global_path(path)) {
        return with_update(
            Some(package),
            "yarn",
            vec!["global".into(), "add".into(), format!("{package}@latest")],
            "yarn-global",
            None,
            Some(context.env.clone()),
        );
    }
    if is_volta_install(&context, package) {
        return with_update(
            Some(package),
            "volta",
            vec!["install".into(), format!("{package}@latest")],
            "volta",
            None,
            Some(context.env.clone()),
        );
    }
    if let Some(prefix) = npm_global_prefix(&context.real, package) {
        let mut capabilities = with_update(
            Some(package),
            "npm",
            vec![
                "install".into(),
                "-g".into(),
                "--prefix".into(),
                prefix.clone(),
                format!("--allow-scripts={package}"),
                format!("{package}@latest"),
            ],
            &format!("npm-global:{}", normalize(&prefix)),
            None,
            Some(context.env.clone()),
        );
        capabilities.latest_version = Some(None);
        capabilities.lookup = Some(Lookup::NpmGlobal {
            package: package.into(),
            prefix: prefix.clone(),
            env: context.env.clone(),
        });
        capabilities.latest_version_cache_key = Some(format!(
            "npm-global\0{}\0{package}\0{}",
            normalize(&prefix),
            env_key(&context.env)
        ));
        return capabilities;
    }
    if let Some(homebrew) = homebrew_ownership(&context.real) {
        return resolve_homebrew(Some(package), &homebrew, &context)
            .await
            .unwrap_or(fallback);
    }
    fallback
}

fn env_key(env: &Env) -> String {
    use sha2::Digest;
    let mut sorted = env.clone();
    sorted.sort();
    let text = serde_json::to_string(&sorted).unwrap_or_default();
    format!("{:x}", sha2::Sha256::digest(text.as_bytes()))
}

/// `withConfiguredNpmVersionLookup`: npm owns the registry, scoped auth and proxies, so an
/// install without an installer lookup of its own asks the user's npm.
pub(crate) fn with_configured_npm(
    mut capabilities: Capabilities,
    npm_cache_dir: Option<&Path>,
) -> Capabilities {
    let Some(package) = capabilities.package_name.clone() else {
        return capabilities;
    };
    if capabilities.latest_version.is_some() {
        return capabilities;
    }
    let mut env: Env = capabilities
        .update
        .as_ref()
        .and_then(|update| update.env.clone())
        .unwrap_or_default();
    let Some(npm) = resolve_command("npm", &merged_env(&env)) else {
        return capabilities;
    };
    env.retain(|(key, _)| !is_appimage_runtime_var(key));
    let installer = installer_key(&capabilities).unwrap_or_default();
    capabilities.latest_version_cache_key = Some(format!(
        "configured-npm\0{npm}\0{package}\0{}\0{installer}",
        env_key(&env)
    ));
    capabilities.latest_version = Some(None);
    capabilities.lookup = Some(Lookup::ConfiguredNpm {
        npm,
        package: package.clone(),
        env,
        cache_dir: npm_cache_dir.map(|dir| dir.join(urlencoding_component(&package))),
        first: capabilities.lookup.take().map(Box::new),
    });
    capabilities
}

/// `installerLatestVersionKey`.
fn installer_key(capabilities: &Capabilities) -> Option<String> {
    capabilities.lookup.as_ref()?;
    if let Some(key) = &capabilities.latest_version_cache_key {
        return Some(key.clone());
    }
    if let Some(update) = &capabilities.update {
        let mut parts = vec![update.lock_key.clone(), update.executable.clone()];
        parts.extend(update.args.iter().cloned());
        return Some(parts.join("\0"));
    }
    match (&capabilities.install_path, &capabilities.package_name) {
        (Some(path), _) => Some(format!("manual\0{path}")),
        (None, Some(package)) => Some(format!("npm-registry\0{package}")),
        _ => None,
    }
}

/// `latestProviderVersionCacheKeys`.
pub(crate) fn cache_keys(capabilities: &Capabilities) -> Vec<String> {
    capabilities
        .package_name
        .iter()
        .cloned()
        .chain(installer_key(capabilities))
        .collect()
}

#[derive(Default)]
struct LatestVersions {
    entries: HashMap<String, (Instant, Option<String>)>,
    last_known: HashMap<String, String>,
}

fn latest_versions() -> &'static Mutex<LatestVersions> {
    static CACHE: OnceLock<Mutex<LatestVersions>> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

/// One lookup per key at a time, so concurrent snapshots share an answer.
fn key_lock(key: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>> =
        OnceLock::new();
    lock(LOCKS.get_or_init(Mutex::default))
        .entry(key.to_owned())
        .or_default()
        .clone()
}

/// `ProviderLatestVersions.cached`.
async fn cached<F>(key: &str, lookup: F, fallback_to_stale: bool) -> Option<String>
where
    F: Future<Output = Option<String>>,
{
    let key_lock = key_lock(key);
    let _guard = key_lock.lock().await;
    let hit = lock(latest_versions())
        .entries
        .get(key)
        .filter(|(expires, _)| *expires > Instant::now())
        .map(|(_, version)| version.clone());
    let version = match hit {
        Some(version) => version,
        None => {
            let version = lookup.await;
            let ttl = if version.is_some() {
                FOUND_TTL
            } else {
                MISSING_TTL
            };
            let mut cache = lock(latest_versions());
            cache
                .entries
                .insert(key.to_owned(), (Instant::now() + ttl, version.clone()));
            if let Some(found) = &version {
                cache.last_known.insert(key.to_owned(), found.clone());
            }
            version
        }
    };
    if version.is_some() || !fallback_to_stale {
        return version;
    }
    lock(latest_versions()).last_known.get(key).cloned()
}

fn last_known(key: &str) -> Option<String> {
    lock(latest_versions()).last_known.get(key).cloned()
}

/// `invalidateLatestProviderVersion`.
pub(crate) fn invalidate(capabilities: &Capabilities) {
    let mut cache = lock(latest_versions());
    for key in cache_keys(capabilities) {
        cache.entries.remove(&key);
    }
}

/// `ProviderLatestVersions.invalidateAll`.
pub(crate) fn invalidate_all() {
    lock(latest_versions()).entries.clear();
}

/// `resolveLatestProviderVersion`.
pub(crate) async fn latest_version(
    capabilities: &Capabilities,
    fallback_to_stale: bool,
) -> Option<String> {
    let installer = installer_key(capabilities);
    let npm_fallback = capabilities.latest_version.is_none() && capabilities.package_name.is_some();
    if let (Some(key), Some(lookup)) = (&installer, &capabilities.lookup) {
        let found = cached(key, lookup.run(), fallback_to_stale && !npm_fallback).await;
        if found.is_some() {
            return found;
        }
    }
    if let Some(latest) = &capabilities.latest_version {
        return latest.clone();
    }
    let package = capabilities.package_name.as_deref()?;
    let npm = cached(package, npm_registry_latest(package), false).await;
    if npm.is_some() {
        return npm;
    }
    if fallback_to_stale {
        if let Some(key) = &installer
            && let Some(stale) = last_known(key)
        {
            return Some(stale);
        }
        return last_known(package);
    }
    None
}

/// `createProviderVersionAdvisory`.
pub(crate) fn advisory(
    current: Option<&str>,
    latest: Option<&str>,
    checked_at: Value,
    capabilities: &Capabilities,
) -> Value {
    let is_behind = |current: &str, latest: &str| {
        // The managed runtime can only move to the release on offer, so any other is behind it.
        if capabilities.managed.is_some() {
            current != latest
        } else {
            super::status_flavors::compare_versions(current, latest).is_lt()
        }
    };
    let (status, message) = match (current, latest) {
        (Some(current), Some(latest)) if is_behind(current, latest) => {
            let message = if !capabilities.can_update() {
                match &capabilities.install_path {
                    Some(path) => format!(
                        "Version {latest} is out. T3 Code runs {path}; update it with the app or tool that installed it."
                    ),
                    None => format!(
                        "Version {latest} is out. Update it with the app or tool that installed it."
                    ),
                }
            } else {
                UPDATE_ACTION_MESSAGE.to_owned()
            };
            ("behind_latest", json!(message))
        }
        (Some(_), Some(_)) => ("current", Value::Null),
        _ => ("unknown", Value::Null),
    };
    let update_command = latest_update(capabilities, latest)
        .map(|update| update.command)
        .or_else(|| capabilities.manual_command.clone());
    json!({
        "status": status,
        "currentVersion": current,
        "latestVersion": latest,
        "updateCommand": update_command,
        "canUpdate": capabilities.can_update(),
        "canInstallVersion": targeted_update(capabilities, "0.0.0").is_some(),
        "checkedAt": checked_at,
        "message": message,
    })
}

/// `enrichProviderSnapshotWithVersionAdvisory`.
pub(crate) async fn enrich(
    snapshot: &mut Value,
    capabilities: &Capabilities,
    enable_checks: bool,
    fallback_to_stale: bool,
) {
    let current = match snapshot.get("installedVersion") {
        Some(installed) => installed.as_str().map(str::to_owned),
        None => snapshot["version"].as_str().map(str::to_owned),
    };
    let resolve = enable_checks
        && snapshot["enabled"] == true
        && snapshot["installed"] == true
        && current.as_deref().is_some_and(|v| !v.is_empty());
    let current = current.filter(|v| !v.is_empty());
    if !resolve {
        let checked_at = snapshot.get("checkedAt").cloned().unwrap_or(Value::Null);
        snapshot["versionAdvisory"] = advisory(current.as_deref(), None, checked_at, capabilities);
        return;
    }
    let latest = latest_version(capabilities, fallback_to_stale).await;
    snapshot["versionAdvisory"] = advisory(
        current.as_deref(),
        latest.as_deref(),
        json!(crate::time::now_iso()),
        capabilities,
    );
}

// ---- Driver definitions -------------------------------------------------------------------

/// `codexStandaloneHome`: the home a standalone Codex install lives in.
pub(crate) fn codex_standalone_home(path: &str) -> Option<String> {
    let slash = path.replace('\\', "/");
    let at = slash.to_lowercase().find("/packages/standalone/")?;
    let home = &path[..at];
    let is_root = home.is_empty() || (home.len() == 2 && home.ends_with(':'));
    Some(path[..at + usize::from(is_root)].to_owned())
}

fn codex_native_env(context: &Context) -> Env {
    let home = codex_standalone_home(&context.real)
        .or_else(|| codex_standalone_home(&context.resolved))
        .unwrap_or_else(|| super::codex::expand_home("~/.codex"));
    vec![("CODEX_HOME".into(), home)]
}

pub(crate) const CODEX: Definition = Definition {
    provider: "codex",
    package: "@openai/codex",
    native: Some(NativeUpdate {
        args: &["update"],
        is_command_path: Some(|path| codex_standalone_home(path).is_some()),
        requires_command_path: true,
        env: Some(codex_native_env),
    }),
    mise: Some(("codex", true)),
};

fn is_claude_native_path(path: &str) -> bool {
    let normalized = normalize(path);
    normalized.ends_with("/.local/bin/claude.exe")
        || normalized.contains("/.local/share/claude/")
        || normalized.contains("/claude/versions/")
}

pub(crate) const CLAUDE: Definition = Definition {
    provider: "claudeAgent",
    package: "@anthropic-ai/claude-code",
    native: Some(NativeUpdate {
        args: &["update"],
        is_command_path: Some(is_claude_native_path),
        requires_command_path: true,
        env: None,
    }),
    mise: Some(("claude", true)),
};

pub(crate) const PI: Definition = Definition {
    provider: "pi",
    package: "@earendil-works/pi-coding-agent",
    native: Some(NativeUpdate {
        args: &["update", "--self"],
        is_command_path: None,
        requires_command_path: false,
        env: None,
    }),
    mise: Some(("pi", true)),
};

fn is_opencode_native_path(path: &str) -> bool {
    let normalized = normalize(path);
    normalized.ends_with("/.opencode/bin/opencode")
        || normalized.ends_with("/.opencode/bin/opencode.exe")
}

fn opencode_native_home(path: &str) -> Option<String> {
    let slash = path.replace('\\', "/");
    let lower = slash.to_lowercase();
    let at = ["/.opencode/bin/opencode.exe", "/.opencode/bin/opencode"]
        .iter()
        .find_map(|suffix| lower.ends_with(suffix).then(|| lower.len() - suffix.len()))?;
    Some(if at == 0 {
        "/".to_owned()
    } else {
        slash[..at].to_owned()
    })
}

fn opencode_native_env(context: &Context) -> Env {
    opencode_native_home(&context.real)
        .or_else(|| opencode_native_home(&context.resolved))
        .map(|home| vec![("HOME".to_owned(), home)])
        .unwrap_or_default()
}

/// `openCodeUpdateFor`: only within the installed generation; mise's `opencode` crosses into 2.x.
pub(crate) fn opencode(v2: bool) -> Definition {
    Definition {
        provider: "opencode",
        package: if v2 { "@opencode/cli" } else { "opencode-ai" },
        native: Some(NativeUpdate {
            args: &["upgrade", "--method", "curl"],
            is_command_path: Some(is_opencode_native_path),
            requires_command_path: true,
            env: Some(opencode_native_env),
        }),
        mise: Some(("opencode", v2)),
    }
}

const CODEX_NATIVE_CHANNEL: &str = "https://releases.openai.com/codex/channels/latest";
const CLAUDE_NATIVE_RELEASES: &str = "https://downloads.claude.ai/claude-code-releases";

/// Claude's updater channel (`autoUpdatesChannel`), last setting wins.
fn claude_update_channel() -> String {
    let managed = if cfg!(target_os = "macos") {
        PathBuf::from("/Library/Application Support/ClaudeCode")
    } else {
        PathBuf::from("/etc/claude-code")
    };
    let config_dir = std::env::var("CLAUDE_CONFIG_DIR")
        .ok()
        .filter(|dir| !dir.trim().is_empty())
        .unwrap_or_else(|| super::codex::expand_home("~/.claude"));
    let mut paths = vec![
        Path::new(&config_dir).join("settings.json"),
        managed.join("managed-settings.json"),
    ];
    let mut drop_ins: Vec<String> = std::fs::read_dir(managed.join("managed-settings.d"))
        .map(|dir| {
            dir.flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.ends_with(".json") && !name.starts_with('.'))
                .collect()
        })
        .unwrap_or_default();
    drop_ins.sort();
    paths.extend(
        drop_ins
            .into_iter()
            .map(|name| managed.join("managed-settings.d").join(name)),
    );
    paths
        .iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .filter_map(|text| json5_value(&text))
        .filter_map(|settings| {
            settings["autoUpdatesChannel"]
                .as_str()
                .filter(|channel| *channel == "latest" || *channel == "stable")
                .map(str::to_owned)
        })
        .next_back()
        .unwrap_or_else(|| "latest".to_owned())
}

fn json5_value(text: &str) -> Option<Value> {
    serde_json::from_str(text).ok()
}

/// `PiMaintenanceResolver`: `pi update --self` refuses the bun-binary release unless a self
/// update command is configured.
fn pi_has_self_update_command(context: &Context) -> bool {
    if env_get(&context.env, "PI_SELF_UPDATE_COMMAND").is_some_and(|v| !v.trim().is_empty()) {
        return true;
    }
    let home = env_get(&context.env, "HOME")
        .map(str::to_owned)
        .unwrap_or_else(|| super::codex::expand_home("~"));
    let agent_dir = env_get(&context.env, "PI_CODING_AGENT_DIR")
        .filter(|dir| !dir.is_empty())
        .map(|dir| {
            dir.strip_prefix("~/")
                .map_or_else(|| dir.to_owned(), |rest| format!("{home}/{rest}"))
        })
        .unwrap_or_else(|| format!("{home}/.pi/agent"));
    std::fs::read_to_string(Path::new(&agent_dir).join("settings.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|settings| settings["selfUpdateCommand"].as_array().map(Vec::len))
        .is_some_and(|len| len > 0)
}

fn pi_is_bun_binary_release(command: &str) -> bool {
    let has_export_html = |binary: &str| {
        std::fs::canonicalize(binary)
            .ok()
            .and_then(|real| real.parent().map(|dir| dir.join("export-html").exists()))
            .unwrap_or(false)
    };
    if has_export_html(command) {
        return true;
    }
    let script = read_wrapper_script(command);
    if !script.starts_with("#!") {
        return false;
    }
    script
        .lines()
        .find_map(|line| {
            let rest = line.trim_start_matches([' ', '\t']).strip_prefix("exec")?;
            if !rest.starts_with([' ', '\t']) {
                return None;
            }
            let rest = rest.trim_start_matches([' ', '\t']);
            let target = if let Some(quoted) = rest.strip_prefix('"') {
                quoted.split('"').next()
            } else if let Some(quoted) = rest.strip_prefix('\'') {
                quoted.split('\'').next()
            } else {
                rest.split_whitespace().next()
            }?;
            target.starts_with('/').then(|| has_export_html(target))
        })
        .unwrap_or(false)
}

/// The instance's executable and environment as its driver resolves them
/// (`resolveProviderMaintenanceCapabilitiesEffect`): `None` when it is not found.
pub(crate) fn context_for(binary: &str, env: Env) -> Option<Context> {
    let binary = binary.trim();
    if binary.is_empty() {
        return None;
    }
    let merged = merged_env(&env);
    let resolved = resolve_command(binary, &merged)?;
    let real = std::fs::canonicalize(&resolved).ok()?.display().to_string();
    Some(Context {
        resolved,
        real,
        env: merged,
    })
}

/// Maintenance capabilities for a provider instance (`snapshot.resolveMaintenance`).
pub(crate) async fn resolve_instance(
    driver: &str,
    instance: &Value,
    npm_cache_dir: &Path,
    opencode_v2: Option<bool>,
) -> Option<Capabilities> {
    let config = &instance["config"];
    let binary = |default: &str| {
        config["binaryPath"]
            .as_str()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            // Pi's driver starts its binary path as it is written.
            .map(|path| match driver {
                "pi" => path.to_owned(),
                _ => super::codex::expand_home(path),
            })
            .unwrap_or_else(|| default.to_owned())
    };
    let mut env = super::acp_flavor::instance_env(instance);
    if matches!(driver, "codex" | "claudeAgent" | "antigravity") {
        super::vendor_path::append(&mut env);
    }
    let capabilities = match driver {
        "codex" if super::codex_managed::is_managed(instance) => manual(driver, None, None),
        "codex" => {
            let context = context_for(&binary("codex"), env);
            let mut capabilities = resolve_package_managed(&CODEX, context).await;
            capabilities = with_configured_npm(capabilities, Some(npm_cache_dir));
            if capabilities
                .update
                .as_ref()
                .is_some_and(|u| u.lock_key == "codex-native")
            {
                capabilities.latest_version = Some(None);
                capabilities.latest_version_cache_key = Some(CODEX_NATIVE_CHANNEL.to_owned());
                capabilities.lookup = Some(Lookup::CodexChannel(CODEX_NATIVE_CHANNEL.to_owned()));
            }
            capabilities
        }
        "claudeAgent" => {
            let context = context_for(&binary("claude"), env);
            let mut capabilities = resolve_package_managed(&CLAUDE, context).await;
            capabilities = with_configured_npm(capabilities, Some(npm_cache_dir));
            if capabilities
                .update
                .as_ref()
                .is_some_and(|u| u.lock_key == "claudeAgent-native")
            {
                let url = format!("{CLAUDE_NATIVE_RELEASES}/{}", claude_update_channel());
                capabilities.latest_version = Some(None);
                capabilities.latest_version_cache_key = Some(url.clone());
                capabilities.lookup = Some(Lookup::PlainHttp(url));
            }
            capabilities
        }
        "pi" => {
            let context = context_for(&binary("pi"), env);
            let mut capabilities = resolve_package_managed(&PI, context.clone()).await;
            if let Some(context) = &context
                && let Some(update) = &capabilities.update
                && update.lock_key == "pi-native"
                && pi_is_bun_binary_release(&update.executable)
                && !pi_has_self_update_command(context)
            {
                capabilities = manual("pi", Some(PI.package), Some(&context.real));
            }
            with_configured_npm(capabilities, Some(npm_cache_dir))
        }
        "opencode" => {
            let v2 = opencode_v2?;
            let context = context_for(&binary("opencode"), env);
            let capabilities = resolve_package_managed(&opencode(v2), context).await;
            with_configured_npm(capabilities, Some(npm_cache_dir))
        }
        _ => return None,
    };
    Some(capabilities)
}

// ---- Per-instance resolution cache ---------------------------------------------------------

struct CachedResolution {
    at: Instant,
    key: String,
    capabilities: Capabilities,
}

fn resolutions() -> &'static Mutex<HashMap<String, CachedResolution>> {
    static CACHE: OnceLock<Mutex<HashMap<String, CachedResolution>>> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

/// `makeCachedProviderMaintenanceResolution`: one resolution per instance for an hour; `fresh`
/// resolves again. The instance's settings are part of the key, so a changed binary resolves anew.
pub(crate) async fn instance_capabilities(
    instance_id: &str,
    driver: &str,
    instance: &Value,
    npm_cache_dir: &Path,
    opencode_v2: Option<bool>,
    fresh: bool,
) -> Capabilities {
    let key = format!("{driver}\0{instance}\0{opencode_v2:?}");
    if !fresh {
        let cache = lock(resolutions());
        if let Some(cached) = cache.get(instance_id)
            && cached.key == key
            && cached.at.elapsed() < CAPABILITIES_TTL
        {
            return cached.capabilities.clone();
        }
    }
    let capabilities = resolve_instance(driver, instance, npm_cache_dir, opencode_v2)
        .await
        .unwrap_or_else(|| manual(driver, None, None));
    lock(resolutions()).insert(
        instance_id.to_owned(),
        CachedResolution {
            at: Instant::now(),
            key,
            capabilities: capabilities.clone(),
        },
    );
    capabilities
}

/// Whether the driver resolves its maintenance through this module.
pub(crate) fn package_managed(driver: &str) -> bool {
    matches!(driver, "codex" | "claudeAgent" | "pi" | "opencode")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn npm_prefix_from_real_path() {
        assert_eq!(
            npm_global_prefix(
                "/usr/local/lib/node_modules/@openai/codex/bin/codex.js",
                "@openai/codex"
            )
            .as_deref(),
            Some("/usr/local")
        );
        assert_eq!(
            npm_global_prefix(
                "/p/node_modules/x/lib/node_modules/@openai/codex/bin/codex.js",
                "@openai/codex"
            ),
            None
        );
        assert_eq!(
            npm_global_prefix(
                "/h/.local/share/mise/installs/node/22.1.0/lib/node_modules/@openai/codex/bin/codex.js",
                "@openai/codex"
            )
            .as_deref(),
            Some("/h/.local/share/mise/installs/node/22.1.0")
        );
        assert_eq!(
            npm_global_prefix(
                "/h/mise/installs/codex/1.0.0/lib/node_modules/@openai/codex/x",
                "@openai/codex"
            ),
            None
        );
    }

    #[test]
    fn homebrew_keg() {
        let owner = homebrew_ownership("/opt/homebrew/Cellar/codex/0.1.0/bin/codex").unwrap();
        assert_eq!(
            (owner.cask, owner.name.as_str(), owner.prefix.as_str()),
            (false, "codex", "/opt/homebrew")
        );
        let cask = homebrew_ownership("/opt/homebrew/Caskroom/claude-code/1.0/claude").unwrap();
        assert!(cask.cask);
        assert_eq!(
            homebrew_latest(r#"{"casks":[{"version":"2.1.0,abc"}]}"#, true).as_deref(),
            Some("2.1.0")
        );
    }

    #[test]
    fn targeted_pnpm_update() {
        let caps = with_update(
            Some("pkg"),
            "pnpm",
            vec!["add".into(), "-g".into(), "pkg@latest".into()],
            "pnpm-global",
            None,
            None,
        );
        let update = latest_update(&caps, Some("2.0.0")).unwrap();
        assert_eq!(update.command, "pnpm add -g pkg@2.0.0");
        assert_eq!(
            advisory(Some("1.0.0"), Some("2.0.0"), Value::Null, &caps)["canInstallVersion"],
            true
        );
    }

    #[test]
    fn bun_table() {
        let table = "| Package | Current | Update | Latest |\n| pkg | 1.0.0 | 1.0.0 | 2.0.0 * |\n";
        assert_eq!(bun_outdated_latest(table, "pkg").as_deref(), Some("2.0.0"));
        assert_eq!(
            npm_pack_version("scope-name-1.2.3.tgz\n", "@scope/name").as_deref(),
            Some("1.2.3")
        );
    }

    #[test]
    fn codex_home() {
        assert_eq!(
            codex_standalone_home("/h/.codex/packages/standalone/bin/codex").as_deref(),
            Some("/h/.codex")
        );
        assert_eq!(
            codex_standalone_home("/packages/standalone/codex").as_deref(),
            Some("/")
        );
    }
}
