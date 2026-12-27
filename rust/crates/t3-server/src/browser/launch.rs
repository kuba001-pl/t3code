//! Starts Chromium with Playwright's switches and speaks to it over a pipe, so no port of the
//! browser is open to other programs on this machine.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::sync::watch;

use super::connection::{Connection, lock};
use super::error::{Error, Result};

const DISABLED_FEATURES: &str = "AvoidUnnecessaryBeforeUnloadCheckSync,\
DestroyProfileOnBrowserClose,DialMediaRouteProvider,GlobalMediaControls,HttpsUpgrades,LensOverlay,\
MediaRouter,PaintHolding,ThirdPartyStoragePartitioning,BlockOriginHeaderModificationOnRedirect,\
AvoidCorsURLLoaderRestartOnRedirect,Translate,AutoDeElevate,OptimizationHints,\
NetworkTimeServiceQuerying,AimEnabled,msForceBrowserSignIn,\
msEdgeUpdateLaunchServicesPreferredVersion";

const SWITCHES: [&str; 22] = [
    "--allow-pre-commit-input",
    "--disable-hang-monitor",
    "--disable-ipc-flooding-protection",
    "--disable-popup-blocking",
    "--disable-prompt-on-repost",
    "--disable-renderer-backgrounding",
    "--disable-updater-scheduler",
    "--force-color-profile=srgb",
    "--metrics-recording-only",
    "--no-first-run",
    "--password-store=basic",
    "--use-mock-keychain",
    "--no-service-autorun",
    "--export-tagged-pdf",
    "--disable-search-engine-choice-screen",
    "--unsafely-disable-devtools-self-xss-warnings",
    "--edge-skip-compat-layer-relaunch",
    "--disable-infobars",
    "--disable-sync",
    "--enable-unsafe-swiftshader",
    "--headless",
    "--hide-scrollbars",
];

const EARLY_SWITCHES: [&str; 14] = [
    "--disable-field-trial-config",
    "--disable-background-networking",
    "--disable-background-timer-throttling",
    "--disable-backgrounding-occluded-windows",
    "--disable-back-forward-cache",
    "--disable-breakpad",
    "--disable-client-side-phishing-detection",
    "--disable-component-extensions-with-background-pages",
    "--disable-component-update",
    "--no-default-browser-check",
    "--disable-default-apps",
    "--disable-dev-shm-usage",
    "--disable-edgeupdater",
    "--disable-extensions",
];

const LAUNCH_TIMEOUT: Duration = Duration::from_secs(180);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(30);
const LOG_LINES: usize = 150;

pub struct LaunchOptions {
    pub executable: PathBuf,
    pub args: Vec<String>,
    /// `None` keeps the environment of this process.
    pub env: Option<Vec<(OsString, OsString)>>,
    pub sandbox: bool,
    /// The profile kept between launches; without one, a folder that goes with the browser.
    pub profile: Option<PathBuf>,
    /// The name of a scope that keeps the browser out of the server's memory protection.
    pub scope: Option<&'static str>,
}

/// A started browser process and the folders that belong to it.
pub(super) struct Process {
    pid: Option<u32>,
    exited: watch::Receiver<bool>,
    pub(super) downloads: PathBuf,
    _folders: Vec<tempfile::TempDir>,
}

fn arguments(options: &LaunchOptions, profile: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = EARLY_SWITCHES.iter().map(OsString::from).collect();
    args.push(format!("--disable-features={DISABLED_FEATURES}").into());
    args.push("--enable-features=CDPScreenshotNewSurface".into());
    args.extend(SWITCHES.iter().map(OsString::from));
    args.push("--mute-audio".into());
    args.push(
        "--blink-settings=primaryHoverType=2,availableHoverTypes=2,primaryPointerType=4,\
         availablePointerTypes=4"
            .into(),
    );
    if !options.sandbox {
        args.push("--no-sandbox".into());
    }
    args.extend(options.args.iter().map(OsString::from));
    let mut folder = OsString::from("--user-data-dir=");
    folder.push(profile);
    args.push(folder);
    args.push("--remote-debugging-pipe".into());
    args.push(if options.profile.is_some() {
        "about:blank".into()
    } else {
        "--no-startup-window".into()
    });
    args
}

fn temporary(prefix: &str) -> Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir()
        .map_err(|error| Error::other(error.to_string()))
}

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<VecDeque<String>>>);

impl Logs {
    fn push(&self, line: String) {
        let mut lines = lock(&self.0);
        if lines.len() == LOG_LINES {
            lines.pop_front();
        }
        lines.push_back(line);
    }

    fn text(&self) -> String {
        let lines = lock(&self.0);
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        format!("\nBrowser logs:\n\n{}", lines.join("\n"))
    }
}

#[cfg(unix)]
async fn command(options: &LaunchOptions, args: &[OsString]) -> tokio::process::Command {
    use crate::agent_scope::{Agent, as_it_is, wrap};
    let executable = options.executable.to_string_lossy();
    let launch = match options.scope {
        Some(name) => wrap(&Agent::named(name), &executable, &[], &[]).await,
        None => as_it_is(&executable, &[]),
    };
    // Chromium reads commands on descriptor 3 and answers on 4; the shell moves the pipes there.
    let mut command = tokio::process::Command::new("/bin/sh");
    command
        .args(["-c", "exec \"$@\" 3<&0 4>&1 </dev/null >&2", "sh"])
        .arg(&launch.command)
        .args(&launch.args)
        .args(args)
        .process_group(0);
    command
}

#[cfg(not(unix))]
async fn command(options: &LaunchOptions, args: &[OsString]) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(&options.executable);
    command.args(args);
    command
}

pub(super) async fn start(options: &LaunchOptions) -> Result<(Connection, Process)> {
    if cfg!(not(unix)) {
        return Err(Error::other(
            "T3's headless browser cannot be started by this server on Windows yet.",
        ));
    }
    let downloads = temporary("playwright-artifacts-")?;
    let downloads_path = downloads.path().to_owned();
    let mut folders = vec![downloads];
    let profile = if let Some(profile) = &options.profile {
        profile.clone()
    } else {
        let folder = temporary("playwright_chromiumdev_profile-")?;
        let path = folder.path().to_owned();
        folders.push(folder);
        path
    };
    let args = arguments(options, &profile);
    let logs = Logs::default();
    let mut command = command(options, &args).await;
    if let Some(env) = &options.env {
        command.env_clear().envs(env.iter().cloned());
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|error| Error::other(format!("Failed to launch: Error: {error}")))?;
    let pid = child.id();
    logs.push(format!("<launched> pid={}", pid.unwrap_or_default()));
    let (Some(stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err(Error::other("Failed to launch: the browser has no pipes."));
    };
    let log = logs.clone();
    let reading = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            log.push(format!("[pid={}][err] {line}", pid.unwrap_or_default()));
        }
    });
    let (exited, watch_exit) = watch::channel(false);
    tokio::spawn(async move {
        let _ = child.wait().await;
        exited.send_replace(true);
    });
    let connection = Connection::over_pipe(stdout, stdin);
    let process = Process {
        pid,
        exited: watch_exit,
        downloads: downloads_path,
        _folders: folders,
    };
    let hello = tokio::time::timeout(
        LAUNCH_TIMEOUT,
        connection.root().send("Browser.getVersion", json!({})),
    )
    .await;
    let failed = match hello {
        Ok(Ok(_)) => return Ok((connection, process)),
        Ok(Err(error)) => {
            let _ = tokio::time::timeout(Duration::from_secs(1), reading).await;
            Error::new(error.kind, format!("{}{}", error.message, logs.text()))
        }
        Err(_) => Error::new(
            super::error::Kind::Timeout,
            format!(
                "Timeout {}ms exceeded.{}",
                LAUNCH_TIMEOUT.as_millis(),
                logs.text()
            ),
        ),
    };
    connection.close();
    process.kill().await;
    Err(failed)
}

impl Process {
    async fn exited(&self) {
        let _ = self.exited.clone().wait_for(|exited| *exited).await;
    }

    fn kill_group(&self) {
        #[cfg(unix)]
        if !*self.exited.borrow()
            && let Some(pid) = self.pid.and_then(|pid| i32::try_from(pid).ok())
            && let Some(group) = rustix::process::Pid::from_raw(pid)
        {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
    }

    pub(super) async fn kill(&self) {
        self.kill_group();
        self.exited().await;
    }

    /// Asks the browser to go, and ends it when it does not.
    pub(super) async fn close(&self, connection: &Connection) {
        let asked = connection.root().post("Browser.close", json!({}));
        let gone = tokio::time::timeout(CLOSE_TIMEOUT, async {
            if connection.is_closed() {
                return false;
            }
            drop(asked);
            self.exited().await;
            true
        })
        .await;
        if !matches!(gone, Ok(true)) {
            self.kill().await;
        }
        connection.close();
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.kill_group();
    }
}
