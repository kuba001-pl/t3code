//! `cloud.getRelayClientStatus` (`packages/shared/src/relayClient.ts` `resolve`): which
//! `cloudflared` the tunnel would run, found locally (override, managed install, PATH). Installing
//! one (`cloud.installRelayClient`) downloads a release and belongs to the relay port.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};

pub const CLOUDFLARED_VERSION: &str = "2026.10.4";
const CLOUDFLARED_MIN_VERSION: &str = "2026.10.3";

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

fn platform_key() -> (&'static str, &'static str) {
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
    let output = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::process::Command::new(path)
            .arg("version")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    let (a, b, c) = parse_version(&String::from_utf8_lossy(&output.stdout))?;
    let version = format!("{a}.{b}.{c}");
    PROBES.lock().expect("probes").push((key, version.clone()));
    Some(version)
}

async fn compatible(path: &Path, source: &str, expected: Option<&str>) -> Option<Value> {
    let version = probe_version(path).await?;
    if compare_versions(&version, CLOUDFLARED_MIN_VERSION).is_lt() {
        return None;
    }
    if expected.is_some_and(|expected| expected != version) {
        return None;
    }
    Some(json!({
        "status": "available",
        "executablePath": path.display().to_string(),
        "source": source,
        "version": version,
    }))
}

/// `RelayClient.resolve`.
pub async fn resolve(base_dir: &Path) -> Value {
    let (platform, arch) = platform_key();
    let missing = json!({"status": "missing", "version": CLOUDFLARED_VERSION});
    if let Some(path) = std::env::var("T3CODE_CLOUDFLARED_PATH")
        .ok()
        .map(|p| p.trim().to_owned())
        .filter(|p| !p.is_empty())
    {
        return compatible(Path::new(&path), "override", None)
            .await
            .unwrap_or(missing);
    }
    let root = base_dir.join("tools").join("cloudflared");
    let managed = |version: &str| {
        root.join(version)
            .join(format!("{platform}-{arch}"))
            .join("cloudflared")
    };
    if let Some(found) = compatible(&managed(CLOUDFLARED_VERSION), "managed", None).await {
        return found;
    }
    let mut older: Vec<String> = std::fs::read_dir(&root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| {
            MANAGED_VERSION.is_match(name) && compare_versions(name, CLOUDFLARED_VERSION).is_lt()
        })
        .collect();
    older.sort_by(|a, b| compare_versions(b, a));
    for version in older {
        if let Some(found) = compatible(&managed(&version), "managed", None).await {
            return found;
        }
    }
    let path = std::env::var("PATH").unwrap_or_default();
    if !path.is_empty() {
        let cwd = std::env::current_dir().unwrap_or_default();
        for entry in path.split(':') {
            let candidate = if entry.is_empty() {
                cwd.join("cloudflared")
            } else {
                Path::new(entry).join("cloudflared")
            };
            if !is_executable_file(&candidate) {
                continue;
            }
            if let Some(found) = compatible(&candidate, "path", None).await {
                return found;
            }
        }
    }
    let supported = matches!(
        (platform, arch),
        ("darwin" | "linux" | "win32", "arm64" | "x64")
    );
    if supported {
        missing
    } else {
        json!({"status": "unsupported", "platform": platform, "arch": arch, "version": CLOUDFLARED_VERSION})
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
}
