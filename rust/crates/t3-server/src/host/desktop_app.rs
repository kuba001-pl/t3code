//! The desktop app that started this server, which updates itself and with that the server when a
//! client on another machine asks (`desktopUpdate/DesktopAppUpdate.ts`). The two talk in lines of
//! JSON over a socket, the server's standard input.

use std::os::fd::AsFd as _;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{Mutex, broadcast};

use super::self_update::refused;
use crate::config::ServerConfig;

const UPDATE_TIMEOUT: Duration = Duration::from_secs(20 * 60);
const INSTALL_TIMEOUT: Duration = Duration::from_secs(2 * 60);
const REPORTS_KEPT: usize = 256;

pub struct DesktopApp {
    requests: Mutex<OwnedWriteHalf>,
    /// Never read itself: it ends when the app is gone, which holding a sender would hide.
    reports: broadcast::Receiver<Value>,
    is_updating: AtomicBool,
}

static APP: OnceLock<DesktopApp> = OnceLock::new();

/// The app, when it can install updates.
pub fn app() -> Option<&'static DesktopApp> {
    APP.get()
}

/// Takes over the socket, once and before anything else is started: what this server starts
/// would inherit it as its own input.
pub fn find(config: &ServerConfig) -> std::io::Result<()> {
    let answers = config.desktop.as_ref().is_some_and(|app| app.takes_updates);
    if !answers || !crate::cli::app_release::can_update(&config.base_dir.join("runtime")) {
        return Ok(());
    }
    let socket = std::io::stdin().as_fd().try_clone_to_owned()?;
    let nothing = std::fs::File::open("/dev/null")?;
    rustix::stdio::dup2_stdin(&nothing)?;
    let socket = std::os::unix::net::UnixStream::from(socket);
    socket.set_nonblocking(true)?;
    let (answers, requests) = UnixStream::from_std(socket)?.into_split();
    let (heard, reports) = broadcast::channel(REPORTS_KEPT);
    tokio::spawn(listen(answers, heard));
    let _ = APP.set(DesktopApp {
        requests: Mutex::new(requests),
        reports,
        is_updating: AtomicBool::new(false),
    });
    Ok(())
}

async fn listen(answers: OwnedReadHalf, heard: broadcast::Sender<Value>) {
    let mut lines = BufReader::new(answers).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        match serde_json::from_str::<Value>(&line) {
            Ok(report) if report["type"] == "desktopUpdateStatus" => {
                let _ = heard.send(report);
            }
            _ => {}
        }
    }
}

/// The next report about `request`; `None` when the app is gone.
async fn next(reports: &mut broadcast::Receiver<Value>, request: &str) -> Option<Value> {
    loop {
        match reports.recv().await {
            Ok(report) if report["requestId"] == request => return Some(report),
            Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => return None,
        }
    }
}

/// `desktopUpdateProgressStage`.
fn stage(state: &Value) -> Option<&'static str> {
    match state["status"].as_str()? {
        "checking" | "available" | "downloading" => Some("downloading"),
        "downloaded" => Some("installing"),
        _ => None,
    }
}

/// How the app ended a request, as this server answers its client.
fn result(report: &Value, request: &str, switches: bool) -> Result<Value, Value> {
    let state = &report["state"];
    let current = state["currentVersion"].as_str().unwrap_or_default();
    let message = state["message"].as_str();
    match report["outcome"].as_str() {
        Some("ready-to-install") => {
            let version = [&state["downloadedVersion"], &state["availableVersion"]];
            let version = version.into_iter().find_map(Value::as_str);
            Ok(json!({
                "targetVersion": version.unwrap_or(current),
                "method": "desktop-app",
                "desktopUpdateToken": report["preparedRequestId"].as_str().unwrap_or(request),
            }))
        }
        // An app on the newest build of its new track only saved the track.
        Some("up-to-date") if switches => {
            Ok(json!({ "targetVersion": current, "method": "desktop-app" }))
        }
        Some("up-to-date") => Err(refused(format!(
            "The T3 Code desktop app on this machine is already up to date on {current}."
        ))),
        _ => {
            let reason = report["reason"].as_str().or(message);
            let mut error = refused(reason.unwrap_or("The desktop app update failed."));
            let mismatch = &state["trackMismatch"];
            if mismatch.is_object() && reason == message {
                error["trackMismatch"] = json!({
                    "buildChannel": mismatch["buildChannel"],
                    "savedChannel": state["channel"],
                });
            }
            Err(error)
        }
    }
}

impl DesktopApp {
    async fn send(&self, kind: &str, request: &str, track: Option<(&Value, &str)>) -> bool {
        let mut message = json!({ "version": 1, "type": kind, "requestId": request });
        if let Some((channel, version)) = track {
            message["channel"] = channel.clone();
            message["targetVersion"] = json!(version);
        }
        let mut requests = self.requests.lock().await;
        let sent = requests.write_all(format!("{message}\n").as_bytes()).await;
        sent.is_ok()
    }

    /// Has the app find and download its update. The client restarts it with
    /// [`DesktopApp::commit`]. `track`: the app changes to it, and what it needs at least.
    pub async fn prepare(
        &self,
        track: Option<(&Value, &str)>,
        progress: impl Fn(&'static str) + Sync,
    ) -> Result<Value, Value> {
        if self.is_updating.swap(true, Ordering::Relaxed) {
            return Err(refused("A desktop app update is already in progress."));
        }
        let request = uuid::Uuid::new_v4().to_string();
        let prepared = async {
            // Before the request, so that no fast report is missed.
            let mut reports = self.reports.resubscribe();
            if !self.send("requestDesktopUpdate", &request, track).await {
                return Err(refused(
                    "Could not reach the T3 Code desktop app on this machine.",
                ));
            }
            let mut last = None;
            loop {
                let Some(report) = next(&mut reports, &request).await else {
                    return Err(refused("The desktop app stopped reporting its update."));
                };
                let stage = match report["outcome"].as_str() {
                    None => stage(&report["state"]),
                    Some("ready-to-install") => Some("installing"),
                    Some(_) => None,
                };
                if let Some(stage) = stage.filter(|stage| last != Some(*stage)) {
                    last = Some(stage);
                    progress(stage);
                }
                if report["outcome"].is_string() {
                    return result(&report, &request, track.is_some());
                }
            }
        };
        let done = match tokio::time::timeout(UPDATE_TIMEOUT, prepared).await {
            Ok(done) => done,
            Err(_) => {
                self.send("cancelDesktopUpdate", &request, None).await;
                Err(refused(
                    "The desktop app did not finish the update in time.",
                ))
            }
        };
        self.is_updating.store(false, Ordering::Relaxed);
        done
    }

    /// Has the app restart into the update. It takes this server with it, so only an error ever
    /// comes back.
    pub async fn commit(&self, request: &str) -> Value {
        let mut reports = self.reports.resubscribe();
        if !self.send("commitDesktopUpdate", request, None).await {
            return refused("Could not reach the T3 Code desktop app.");
        }
        let failed = async {
            loop {
                match next(&mut reports, request).await {
                    Some(report) if report["outcome"] != "failed" => {}
                    end => return end,
                }
            }
        };
        match tokio::time::timeout(INSTALL_TIMEOUT, failed).await {
            Err(_) => refused("The desktop app did not report an install result in time."),
            Ok(None) => refused("The desktop app stopped reporting the install."),
            Ok(Some(report)) => {
                let reason = report["reason"].as_str();
                let reason = reason.or(report["state"]["message"].as_str());
                refused(reason.unwrap_or("The desktop app failed to install the update."))
            }
        }
    }
}

/// `server.commitDesktopUpdate`.
pub async fn commit(input: &Value) -> crate::rpc::Reply {
    let request = input["requestId"].as_str().unwrap_or_default();
    crate::workspace::wire::fail(match app() {
        Some(app) => app.commit(request).await,
        None => refused("This server cannot commit a desktop app update."),
    })
}
