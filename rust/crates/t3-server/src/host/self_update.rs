//! A server's part of its own update (`cloud/selfUpdate.ts`, `cloud/serviceLauncherClient.ts`):
//! it unpacks the release a client asked for and leaves the switch to the service launcher, whose
//! socket it has as its standard input. The launcher starts the new version as a trial, which
//! says here that it is prepared and runs no thread before the launcher selected it.

use std::os::fd::AsFd as _;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{Mutex, mpsc, oneshot};

use super::release::{ReleaseError, Source};
use super::{desktop_app, managed_policy};
use crate::SharedState;
use crate::cli::launcher::{self, Machine};
use crate::cli::prune::prune;
use crate::cli::service::manager::{Host, compare_versions, is_exact_version};
use crate::cli::service::state::{CONTEXT_ENV, Context, Reply as Answer, Request, State};
use crate::cli::update::{channel_of, refusal};
use crate::config::{Mode, ServerConfig};
use crate::persistence::MIGRATION_HEAD;
use crate::rpc::Reply;
use crate::workspace::wire::{fail, success};

const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);
/// `DESKTOP_UPDATE_IN_PROGRESS_TTL_MS`.
pub const UPDATE_TTL_MS: i64 = 60_000;
pub const UPDATE_MARKER: &str = "desktop-update-in-progress";

/// The launcher that started this server.
pub struct Launcher {
    context: Context,
    socket: Mutex<BufReader<UnixStream>>,
    updating: AtomicBool,
}

static LAUNCHER: OnceLock<Launcher> = OnceLock::new();

pub fn launcher() -> Option<&'static Launcher> {
    LAUNCHER.get()
}

/// Finds the launcher, once and before anything else is started. The agents of a server inherit
/// its environment, so the launcher named there must be this very process's parent.
pub fn find_launcher() -> Result<(), String> {
    let Ok(context) = std::env::var(CONTEXT_ENV) else {
        return Ok(());
    };
    let context: Context = serde_json::from_str(&context)
        .map_err(|_| "The service launcher supplied invalid startup context.")?;
    let parent = rustix::process::getppid().map(|pid| pid.as_raw_nonzero().get());
    if parent != Some(context.launcher) {
        return Ok(());
    }
    if context.child_version != crate::server_version() {
        return Err("The service launcher started a different t3 version.".into());
    }
    let socket = std::io::stdin()
        .as_fd()
        .try_clone_to_owned()
        .map(std::os::unix::net::UnixStream::from)
        .and_then(|socket| {
            socket.set_nonblocking(true)?;
            UnixStream::from_std(socket)
        })
        .map_err(|_| "The service launcher supplied invalid startup context.")?;
    let _ = LAUNCHER.set(Launcher {
        context,
        socket: Mutex::new(BufReader::new(socket)),
        updating: AtomicBool::new(false),
    });
    Ok(())
}

impl Launcher {
    async fn ask(
        &self,
        request: &Request,
        answers: impl Fn(&Answer) -> bool,
    ) -> Result<Answer, &'static str> {
        const GONE: &str = "The service launcher disconnected before acknowledging the request.";
        let mut socket = self.socket.lock().await;
        let exchange = async {
            let line = serde_json::to_string(request).map_err(|_| GONE)?;
            let sent = socket.write_all(format!("{line}\n").as_bytes()).await;
            sent.map_err(|_| "Could not send a request to the service launcher.")?;
            loop {
                let mut line = String::new();
                if !matches!(socket.read_line(&mut line).await, Ok(1..)) {
                    return Err(GONE);
                }
                if let Ok(answer) = serde_json::from_str(&line)
                    && answers(&answer)
                {
                    return Ok(answer);
                }
            }
        };
        tokio::time::timeout(ANSWER_TIMEOUT, exchange)
            .await
            .unwrap_or(Err(
                "The service launcher did not respond within 30 seconds.",
            ))
    }

    /// `prepareTrial`: has a trial selected, and says how the last update went. Threads run only
    /// after this: until then the launcher may put the database back.
    pub async fn settle(&self, base_dir: &Path) -> Result<Option<Value>, &'static str> {
        let Some(update) = &self.context.update else {
            return Ok(None);
        };
        let mut outcome = json!({
            "id": update.id,
            "fromVersion": update.from_version,
            "targetVersion": update.target_version,
            "status": update.status,
        });
        if let Some(reason) = &update.reason {
            outcome["reason"] = json!(reason);
        }
        if update.is_pending() {
            let prepared = Request::Prepared {
                update_id: update.id.clone(),
            };
            let is_ours = |answer: &Answer| matches!(answer, Answer::Committed { update_id } if *update_id == update.id);
            self.ask(&prepared, is_ours).await?;
            repoint_launchers(base_dir, &update.target_version);
            outcome["status"] = json!("committed");
        }
        Ok(Some(outcome))
    }
}

/// `repointLaunchers`: the `t3` commands that run a version of this home run the new one.
fn repoint_launchers(base_dir: &Path, version: &str) {
    let machine = Machine::this();
    let runtime = base_dir.join("runtime");
    let versions = runtime.join("versions");
    // The first `t3` on PATH, as a shell would find it.
    let on_path = machine
        .search_path()
        .filter(|dir| !dir.is_empty())
        .map(|dir| Path::new(dir).join("t3"))
        .find(|path| path.exists());
    let known = launcher::recorded(&runtime)
        .into_iter()
        .filter(|path| path.is_absolute() && path.ends_with("t3"));
    let program = versions.join(version).join("t3");
    for path in std::iter::once(machine.bin_dir().join("t3"))
        .chain(on_path)
        .chain(known)
    {
        let is_ours =
            !launcher::is_version_executable(&versions, &path) && launcher::owns(&path, &versions);
        if is_ours && let Err(error) = launcher::write_script(&path, &program, false) {
            eprintln!(
                "Could not move the t3 command at {} to the updated version: {error}",
                path.display()
            );
        }
    }
}

/// `pruneRuntimesOnStart`: a server that runs from the version its launcher settled on makes the
/// ones left by earlier updates unnecessary.
pub fn prune_on_start(config: &ServerConfig) {
    let versions = config.base_dir.join("runtime").join("versions");
    let own = versions.join(crate::server_version()).join("t3");
    let machine = Machine::this();
    if launcher().is_none() && launcher::real(&own).as_ref() != Some(&machine.executable) {
        return;
    }
    let config = config.clone();
    std::thread::spawn(move || {
        let host = Host::this();
        let unit = crate::cli::service::service_of(&config, &host).unit_program();
        let keep = [crate::server_version()];
        let removed = prune(&machine, &config.base_dir, &keep, unit.as_deref());
        if !removed.is_empty() {
            println!("Removed unused t3 runtimes: {}", removed.join(", "));
        }
    });
}

/// Whether the background service of this home is in the middle of an update, which a server
/// started by hand must not get into: a restore would go over what it wrote.
pub fn service_is_updating(base_dir: &Path) -> bool {
    let pending = State::read(base_dir)
        .ok()
        .flatten()
        .and_then(|state| state.update)
        .is_some_and(|update| update.is_pending());
    pending && launcher().is_none() && crate::ownership::is_service_serving(base_dir)
}

/// `resolveServerSelfUpdateCapability` and what goes with it.
pub fn capabilities(mode: Mode) -> Vec<(&'static str, Value)> {
    if mode == Mode::Desktop {
        let mut known = vec![("serverSelfUpdate", json!("desktop-managed"))];
        if desktop_app::app().is_some() {
            known.push(("serverSelfUpdateProgress", json!(true)));
            known.push(("desktopAppUpdate", json!(true)));
            known.push(("desktopAppChannelSwitch", json!(true)));
        }
        return known;
    }
    if launcher().is_some() {
        return vec![
            ("serverSelfUpdate", json!("boot-service")),
            ("serverSelfUpdateProgress", json!(true)),
            ("serverUpdateStaging", json!(true)),
        ];
    }
    let installation = crate::cli::invocation::installation();
    let installation = installation.map(|found| ("serverInstallation", found));
    installation.into_iter().collect()
}

pub fn refused(reason: impl std::fmt::Display) -> Value {
    json!({"_tag": "ServerSelfUpdateError", "reason": reason.to_string()})
}

/// `trackSwitchBlockReason`: Stable and Nightly are built from different commits, so the target
/// has to know every migration of this database.
fn track_switch_block(input: &Value, target: &str) -> Option<String> {
    let (from, to) = (channel_of(crate::server_version()), channel_of(target));
    if from == to || from == "preview" || to == "preview" {
        return None;
    }
    match input["targetDatabaseMigration"].as_i64() {
        None => Some(format!(
            "Cannot confirm this database works with t3@{target}. Switch tracks from Settings → About → Update track, which checks it first."
        )),
        Some(known) => (known < MIGRATION_HEAD).then(|| {
            format!("This database has changes t3@{target} does not support yet; it stays on this release.")
        }),
    }
}

async fn run(
    state: &SharedState,
    input: &Value,
    progress: impl Fn(&'static str) + Sync,
) -> Result<Value, Value> {
    let target = input["targetVersion"].as_str().unwrap_or_default().trim();
    let launcher = launcher();
    let policy = managed_policy::current();
    // The desktop app keeps to its channel itself.
    let channel = launcher.map_or("stable", |_| channel_of(target));
    if let Some(reason) = policy.and_then(|policy| refusal(&policy.document, channel)) {
        return Err(refused(reason));
    }
    if state.config.mode == Mode::Desktop {
        let track = input.get("channel");
        if track.is_some()
            && let Some(reason) = track_switch_block(input, target)
        {
            return Err(refused(reason));
        }
        if let Some(app) = desktop_app::app() {
            return app
                .prepare(track.map(|track| (track, target)), progress)
                .await;
        }
        return Err(refused(
            "This server is managed by the T3 Code desktop app on its machine; update the desktop app to update it.",
        ));
    }
    let Some(launcher) = launcher else {
        return Err(refused(
            "Remote updates require the T3 Code background service. Run `t3 service install` on the server machine.",
        ));
    };
    if let Some(reason) = track_switch_block(input, target) {
        return Err(refused(reason));
    }
    if !is_exact_version(target) {
        return Err(refused(format!("'{target}' is not an exact t3 version.")));
    }
    if launcher.updating.swap(true, Ordering::Relaxed) {
        return Err(refused("A server update is already in progress."));
    }
    let updated = update(state, launcher, input, target, progress).await;
    // An accepted update ends with this server; one that was only unpacked may be followed by it.
    if updated
        .as_ref()
        .map_or(true, |done| done.get("updateId").is_none())
    {
        launcher.updating.store(false, Ordering::Relaxed);
    }
    updated
}

async fn update(
    state: &SharedState,
    launcher: &Launcher,
    input: &Value,
    target: &str,
    progress: impl Fn(&'static str) + Sync,
) -> Result<Value, Value> {
    let config = &state.config;
    if compare_versions(target, crate::server_version()).is_le() {
        return Err(refused(
            "Remote updates must select a newer server version.",
        ));
    }
    progress("downloading");
    let runtime = config.base_dir.join("runtime");
    let database = config.db_path();
    let prepared = async {
        let source = Source::configured(managed_policy::current())?;
        let manifest = source.exact(target).await?;
        source
            .install(&manifest, &runtime, Some(&database), &|_| {})
            .await
    };
    prepared.await.map_err(|error| match error {
        ReleaseError::NotFound(_) => refused(format!(
            "No release of t3@{target} was found for this machine."
        )),
        error => refused(error),
    })?;
    if input["stageOnly"] == true {
        return Ok(json!({"targetVersion": target, "method": "boot-service"}));
    }
    progress("installing");
    let request = Request::RequestUpdate {
        target_version: target.to_owned(),
        db_path: database,
    };
    let is_answer = |answer: &Answer| !matches!(answer, Answer::Committed { .. });
    match launcher.ask(&request, is_answer).await {
        Ok(Answer::UpdateAccepted { update_id }) => {
            mark_update(&runtime);
            Ok(json!({
                "targetVersion": target,
                "method": "boot-service",
                "updateId": update_id,
            }))
        }
        Ok(Answer::UpdateRejected { reason }) => Err(refused(reason)),
        _ => Err(refused(
            "Could not ask the service launcher to activate the prepared update.",
        )),
    }
}

/// `DesktopUpdateMarker.publish`: an SSH launch waits for the next server instead of starting one.
fn mark_update(runtime: &Path) {
    let now = crate::time::now_ms();
    let marker = json!({"startedAt": now, "expiresAt": now + UPDATE_TTL_MS});
    let _ = crate::ownership::write_atomically(
        &runtime.join(UPDATE_MARKER),
        marker.to_string().as_bytes(),
    );
}

/// `server.updateServer`.
pub async fn update_server(state: &SharedState, input: &Value) -> Reply {
    let (state, input) = (state.clone(), input.clone());
    // It goes on when the client that asked is gone.
    let updated = tokio::spawn(async move { run(&state, &input, |_| {}).await }).await;
    match updated.unwrap_or_else(|_| Err(refused("The update stopped unexpectedly."))) {
        Ok(result) => success(result),
        Err(error) => fail(error),
    }
}

/// `server.updateServerWithProgress`.
pub fn update_server_with_progress(state: &SharedState, input: &Value) -> Reply {
    let (state, input) = (state.clone(), input.clone());
    let (events, received) = mpsc::channel(4);
    let (exit, exited) = oneshot::channel();
    tokio::spawn(async move {
        let report = |stage| {
            let _ = events.try_send(vec![json!({"type": "progress", "stage": stage})]);
        };
        match run(&state, &input, report).await {
            Ok(result) => {
                let done = json!({"type": "complete", "result": result});
                let _ = events.send(vec![done]).await;
            }
            Err(error) => {
                if let Reply::Exit(failure) = fail(error) {
                    let _ = exit.send(failure);
                }
            }
        }
    });
    Reply::FeedThenExit(received, exited)
}
