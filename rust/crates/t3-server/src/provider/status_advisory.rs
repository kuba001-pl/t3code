//! Version advisories for Pi and Muse Code (`PiMaintenanceResolver`, `museMaintenance` and
//! `enrichMuseSnapshot`): where the binary came from decides whether T3 can update it, and a free
//! registry lookup names the latest release.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use super::status_flavors::{quote_shell_word, resolve_command, version_advisory};

const PI_NPM_PACKAGE: &str = "@earendil-works/pi-coding-agent";
const MUSE_CHANNELS: &[&str] = &["muse-stable", "muse-canary"];
/// Install roots a package manager owns: T3 leaves those updates to it.
const MANAGED_MARKERS: &[&str] = &[
    "/node_modules/",
    "/mise/installs/",
    "/nix/store/",
    "/Cellar/",
    "/home/linuxbrew/",
    "/opt/homebrew/",
];

async fn fetch_json(url: &str) -> Option<Value> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(4))
        .build()
        .ok()?;
    let response = client.get(url).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.json().await.ok()
}

struct Install {
    resolved: Option<PathBuf>,
    real: Option<PathBuf>,
}

impl Install {
    fn of(binary: &str) -> Self {
        let resolved = resolve_command(binary);
        let real = resolved
            .as_ref()
            .and_then(|path| std::fs::canonicalize(path).ok());
        Self { resolved, real }
    }

    fn managed(&self) -> bool {
        [self.resolved.as_ref(), self.real.as_ref()]
            .iter()
            .flatten()
            .any(|path| {
                let text = path.display().to_string();
                MANAGED_MARKERS.iter().any(|marker| text.contains(marker))
            })
    }

    fn real_text(&self) -> Option<String> {
        self.real.as_ref().map(|path| path.display().to_string())
    }
}

/// Pi's bun-binary release ships `export-html/` beside the executable; `pi update --self`
/// refuses it.
fn is_bun_binary_release(real: &Path) -> bool {
    real.parent()
        .is_some_and(|dir| dir.join("export-html").exists())
}

/// Pi updates itself (`pi update --self`) unless a package manager owns the install.
pub(super) async fn pi(binary: &str, version: Option<&str>, installed: bool) -> Value {
    let install = Install::of(binary);
    let manual = install.managed() || install.real.as_deref().is_some_and(is_bun_binary_release);
    let update_command = match (&install.resolved, manual) {
        (Some(path), false) => Some(format!(
            "{} update --self",
            quote_shell_word(&path.display().to_string())
        )),
        _ => None,
    };
    let latest = if installed && version.is_some() {
        let url = format!(
            "https://registry.npmjs.org/{}/latest",
            PI_NPM_PACKAGE.replace('/', "%2f")
        );
        fetch_json(&url)
            .await
            .and_then(|manifest| manifest["version"].as_str().map(str::to_owned))
    } else {
        None
    };
    let install_path = if manual { install.real_text() } else { None };
    version_advisory(
        version,
        latest.as_deref(),
        update_command.as_deref(),
        install_path.as_deref(),
    )
}

/// OpenCode 2.x (`openCodeUpdateFor("v2")`): the npm `@opencode/cli` release names the latest;
/// an install T3 cannot attribute to a package manager is updated by whatever installed it.
pub(super) async fn opencode(binary: &str, version: Option<&str>, installed: bool) -> Value {
    let install = Install::of(binary);
    let latest = if installed && version.is_some() {
        fetch_json("https://registry.npmjs.org/@opencode%2fcli/latest")
            .await
            .and_then(|manifest| manifest["version"].as_str().map(str::to_owned))
    } else {
        None
    };
    version_advisory(
        version,
        latest.as_deref(),
        None,
        install.real_text().as_deref(),
    )
}

/// The official Muse launcher refreshes its own install when asked to (`MUSE_SYNC_UPDATE`).
fn muse_launcher_update(install: &Install, channel: Option<&str>) -> Option<String> {
    let real = install.real.as_ref()?;
    let resolved = install.resolved.as_ref()?;
    if std::fs::metadata(real).ok()?.len() > 128 * 1_024 {
        return None;
    }
    let source = std::fs::read_to_string(real).ok()?;
    if !(source.contains("muse-code/launcher-") && source.contains("MUSE_SYNC_UPDATE")) {
        return None;
    }
    let mut words: Vec<String> = Vec::new();
    if let Some(channel) = channel {
        words.push(format!("MUSE_CHANNEL={}", quote_shell_word(channel)));
    }
    words.extend(
        [
            "MUSE_NO_AUTO_UPDATE=0",
            "MUSE_SYNC_UPDATE=1",
            "MUSE_UPDATE_INTERVAL_SECONDS=0",
        ]
        .map(str::to_owned),
    );
    words.push(quote_shell_word(&resolved.display().to_string()));
    words.push("--version".into());
    Some(words.join(" "))
}

/// Muse's channel manifest names the latest build; only its launcher can update in place.
pub(super) async fn muse(
    binary: &str,
    env: &[(String, String)],
    version: Option<&str>,
    installed: bool,
) -> Value {
    let install = Install::of(binary);
    let channel = env
        .iter()
        .rev()
        .find(|(key, _)| key == "MUSE_CHANNEL")
        .map(|(_, value)| value.clone())
        .or_else(|| std::env::var("MUSE_CHANNEL").ok())
        .filter(|channel| !channel.is_empty());
    let update_command = muse_launcher_update(&install, channel.as_deref());
    let channel = channel.unwrap_or_else(|| "muse-stable".to_owned());
    let latest = if installed && version.is_some() && MUSE_CHANNELS.contains(&channel.as_str()) {
        fetch_json(&format!("https://api.meta.ai/muse-code/channels/{channel}"))
            .await
            .and_then(|manifest| manifest["version"].as_str().map(str::to_owned))
            .and_then(|version| super::status_muse::parse_muse_version(&version))
    } else {
        None
    };
    version_advisory(version, latest.as_deref(), update_command.as_deref(), None)
}
