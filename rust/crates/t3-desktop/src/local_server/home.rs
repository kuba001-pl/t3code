//! The T3 home this app's own server uses, the settings the Electron app keeps there, and who
//! else has the home open (`DesktopHomeOwner.ts`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::app_update::Track;
use crate::i18n::t;

#[derive(Clone, Debug)]
pub struct Home {
    pub base: PathBuf,
    pub state: PathBuf,
}

impl Home {
    /// `T3CODE_HOME`, else `~/.t3`. A run with its own `T3_DESKTOP_CONFIG_DIR` is a test or an
    /// isolated one: it never opens the user's home unless it names it.
    pub fn own() -> Option<Self> {
        let user = std::env::var_os("HOME").map(PathBuf::from);
        let named = std::env::var("T3CODE_HOME").ok();
        let named = named
            .as_deref()
            .map(str::trim)
            .filter(|home| !home.is_empty());
        let base = match named {
            Some("~") => user?,
            Some(home) => match home.strip_prefix("~/") {
                Some(rest) => user?.join(rest),
                None => std::path::absolute(home).ok()?,
            },
            None if std::env::var_os("T3_DESKTOP_CONFIG_DIR").is_some() => return None,
            None => user?.join(".t3"),
        };
        Some(Self::at(base))
    }

    pub fn at(base: PathBuf) -> Self {
        let state = base.join("userdata");
        Self { base, state }
    }

    pub fn logs(&self) -> PathBuf {
        self.state.join("logs")
    }

    fn settings_path(&self) -> PathBuf {
        self.state.join("desktop-settings.json")
    }

    pub fn has_settings(&self) -> bool {
        self.settings_path().exists()
    }

    fn settings_document(&self) -> Map<String, Value> {
        std::fs::read(self.settings_path())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn settings(&self) -> Settings {
        Settings::read(&self.settings_document())
    }

    /// Changes some of the settings, leaving the ones this app does not know as they are.
    pub fn save_settings(&self, changes: Value) -> std::io::Result<()> {
        let mut document = self.settings_document();
        document.extend(changes.as_object().cloned().unwrap_or_default());
        let text = serde_json::to_vec_pretty(&document)?;
        crate::credentials::write_private(&self.settings_path(), &text)
    }

    /// The address pairing links use from now on.
    pub fn choose_endpoint(&self, key: &str) -> std::io::Result<()> {
        self.save_settings(serde_json::json!({ ENDPOINT: key }))
    }

    pub fn owner(&self) -> Option<Owner> {
        let text = std::fs::read(self.state.join("server-runtime.json")).ok()?;
        let owner: Owner = serde_json::from_slice(&text).ok()?;
        is_alive(owner.pid).then_some(owner)
    }
}

pub const ENDPOINT: &str = "defaultAdvertisedEndpointKey";

/// `DesktopAppSettings.ts`: `desktop-settings.json`, as far as it is about the local server.
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub local_server: bool,
    pub network_access: bool,
    pub tailscale_serve: bool,
    pub tailscale_port: u16,
    /// The address pairing links use, when the user chose one.
    pub endpoint: Option<String>,
    pub update_track: Track,
}

impl Settings {
    fn read(document: &Map<String, Value>) -> Self {
        let on = |name: &str| document.get(name).and_then(Value::as_bool);
        let port = document.get("tailscaleServePort").and_then(Value::as_u64);
        Self {
            local_server: on("localEnvironmentEnabled").unwrap_or(true),
            network_access: document.get("serverExposureMode").and_then(Value::as_str)
                == Some("network-accessible"),
            tailscale_serve: on("tailscaleServeEnabled").unwrap_or(false),
            tailscale_port: port
                .and_then(|port| u16::try_from(port).ok())
                .filter(|port| *port > 0)
                .unwrap_or(443),
            endpoint: (document.get(ENDPOINT).and_then(Value::as_str)).map(str::to_owned),
            update_track: update_track(document),
        }
    }
}

/// The saved track counts when the user picked it. Older versions wrote it down without that, and
/// only a nightly one was a choice then.
fn update_track(document: &Map<String, Value>) -> Track {
    let saved = match document.get("updateChannel").and_then(Value::as_str) {
        Some("latest") => Some(Track::Stable),
        Some("nightly") => Some(Track::Nightly),
        _ => None,
    };
    let is_chosen = match document.get("updateChannelConfiguredByUser") {
        Some(chosen) => chosen.as_bool() == Some(true),
        None => saved == Some(Track::Nightly),
    };
    saved.filter(|_| is_chosen).unwrap_or_else(Track::own)
}

/// `server-runtime.json`, as far as it says who has the home.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Owner {
    pub pid: i32,
    port: u16,
    #[serde(default)]
    service_managed: bool,
    server_version: Option<String>,
}

pub fn is_alive(pid: i32) -> bool {
    pid > 0 && kill(Pid::from_raw(pid), None) != Err(nix::errno::Errno::ESRCH)
}

/// `homeOwnedMessage`.
pub fn owned_message(owner: Option<&Owner>) -> String {
    let Some(owner) = owner else {
        return t("Another T3 Code server, such as the background service, is using this data directory, or an older background service is set up for it. Stop that server or try `t3 update`. If the older launcher cannot update, run `t3 service uninstall` and optionally reinstall with `t3 service install` from a current CLI. Use `npx t3@latest` if `t3` is missing or outdated, and pass `--base-dir` with the service's T3 home to each command. Then reopen T3 Code. You can also set a separate T3CODE_HOME and pair with the running server.").into();
    };
    let (pid, port) = (owner.pid.to_string(), owner.port.to_string());
    match (owner.service_managed, &owner.server_version) {
        (true, Some(version)) => tr!(
            "The T3 Code background service is using this T3 home (PID {pid}, port {port}, version {version}). Stop it with `t3 service uninstall`, passing `--base-dir` with this T3 home, and reopen T3 Code. You can also set a separate T3CODE_HOME and pair with the running server.",
            pid,
            port,
            version
        ),
        (true, None) => tr!(
            "The T3 Code background service is using this T3 home (PID {pid}, port {port}). Stop it with `t3 service uninstall`, passing `--base-dir` with this T3 home, and reopen T3 Code. You can also set a separate T3CODE_HOME and pair with the running server.",
            pid,
            port
        ),
        (false, Some(version)) => tr!(
            "Another T3 Code server (for example `t3 serve`, or one started over SSH) is using this T3 home (PID {pid}, port {port}, version {version}). If a T3 Code app on another machine started it over SSH, that app restarts it: remove or disconnect that SSH environment there, or quit that app. Then stop the server, and reopen T3 Code. You can also set a separate T3CODE_HOME and pair with the running server.",
            pid,
            port,
            version
        ),
        (false, None) => tr!(
            "Another T3 Code server (for example `t3 serve`, or one started over SSH) is using this T3 home (PID {pid}, port {port}). If a T3 Code app on another machine started it over SSH, that app restarts it: remove or disconnect that SSH environment there, or quit that app. Then stop the server, and reopen T3 Code. You can also set a separate T3CODE_HOME and pair with the running server.",
            pid,
            port
        ),
    }
}

const LAUNCH_LOCK_WAIT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(250);

/// `<home>/ssh-launch/.launch.lock`: while it is held, an app on another machine cannot start its
/// server on this home over SSH again.
pub struct LaunchLock {
    path: PathBuf,
    contents: String,
}

impl LaunchLock {
    async fn take(home: &Home) -> Option<Self> {
        let lock = Self {
            path: home.base.join("ssh-launch").join(".launch.lock"),
            contents: format!("{}\n", std::process::id()),
        };
        let deadline = tokio::time::Instant::now() + LAUNCH_LOCK_WAIT;
        loop {
            let created = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock.path);
            if let Ok(mut file) = created {
                std::io::Write::write_all(&mut file, lock.contents.as_bytes()).ok()?;
                return Some(lock);
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(POLL).await;
        }
    }
}

impl Drop for LaunchLock {
    fn drop(&mut self) {
        if std::fs::read_to_string(&self.path).is_ok_and(|held| held == self.contents) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn is_newer(version: &str, than: &str) -> bool {
    let number = |version: &str| -> Vec<u64> {
        let core = version.split(['-', '+']).next().unwrap_or_default();
        core.split('.')
            .map(|part| part.parse().unwrap_or(0))
            .collect()
    };
    number(version) > number(than)
}

/// The SSH launch script starts exactly this command line.
async fn is_ssh_launched(pid: i32) -> bool {
    let shown = tokio::process::Command::new("ps")
        .args(["-ww", "-o", "args=", "-p", &pid.to_string()])
        .output()
        .await;
    shown.is_ok_and(|shown| {
        let args = String::from_utf8_lossy(&shown.stdout);
        let port = args.split_once(" serve --host 127.0.0.1 --port ");
        port.is_some_and(|(_, port)| port.starts_with(|first: char| first.is_ascii_digit()))
    })
}

/// Whether a T3 Code app on another machine started `owner` over SSH: such a server makes way
/// for this app, unless it is newer and may have changed the database past what this one reads.
async fn makes_way(home: &Home, owner: &Owner, version: &str) -> bool {
    let known = owner.server_version.as_deref();
    if owner.service_managed || known.is_none_or(|theirs| is_newer(theirs, version)) {
        return false;
    }
    let read = |path: PathBuf| {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    let launches = std::fs::read_dir(home.base.join("ssh-launch"));
    let recorded = launches.into_iter().flatten().flatten().any(|launch| {
        let folder = launch.path();
        read(folder.join("managed")) == "managed"
            && read(folder.join("pid")) == owner.pid.to_string()
    });
    recorded && is_ssh_launched(owner.pid).await
}

/// `reclaimHomeFromSshServer`: stops such a server. The returned lock keeps it from coming back
/// until this app's server has the home, which the other app then uses instead.
pub async fn reclaim(home: &Home, version: &str) -> Option<LaunchLock> {
    let owner = home.owner()?;
    if !makes_way(home, &owner, version).await {
        return None;
    }
    let lock = LaunchLock::take(home).await?;
    // A launch that held the lock may have replaced that server.
    if home.owner()?.pid != owner.pid {
        return None;
    }
    let _ = kill(Pid::from_raw(owner.pid), Signal::SIGTERM);
    Some(lock)
}

/// The version that last started here, which a broken release offers to go back to.
pub fn last_started_version(state: &Path) -> Option<String> {
    let text = std::fs::read_to_string(state.join(LAST_STARTED)).ok()?;
    Some(text.trim().to_owned()).filter(|version| !version.is_empty())
}

const LAST_STARTED: &str = "desktop-last-started-version";

pub fn remember_started_version(state: &Path, version: &str) {
    if last_started_version(state).as_deref() != Some(version)
        && let Err(error) = std::fs::write(state.join(LAST_STARTED), version)
    {
        eprintln!("could not record the started version: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_setting_leaves_the_electron_apps_own_ones_alone() {
        let dir = std::env::temp_dir().join(format!("t3-home-{}", uuid::Uuid::new_v4()));
        let home = Home::at(dir.clone());
        std::fs::create_dir_all(&home.state).unwrap();
        let theirs = r#"{"wslOnly":true,"tailscaleServePort":8443,"localEnvironmentEnabled":3}"#;
        std::fs::write(home.settings_path(), theirs).unwrap();
        home.save_settings(serde_json::json!({"serverExposureMode": "network-accessible"}))
            .unwrap();
        assert_eq!(
            home.settings(),
            Settings {
                local_server: true,
                network_access: true,
                tailscale_serve: false,
                tailscale_port: 8443,
                endpoint: None,
                update_track: Track::Stable,
            }
        );
        assert_eq!(home.settings_document()["wslOnly"], true);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
