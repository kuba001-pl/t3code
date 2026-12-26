//! Updates the T3 server of a connected machine (`updateServer` in client-runtime's
//! `state/server.ts`) and follows its restart until it reports the outcome.

use std::time::Duration;

use gpui_kit::{Context, SharedString, Task};
use serde::Deserialize;
use serde_json::{Value, json};
use t3_client::t3_protocol::errors::RpcError;
use t3_client::t3_protocol::semver::compare_versions;
use t3_client::t3_protocol::shell::ServerKey;
use t3_client::{CallError, Client, ConnectionStatus, StreamEvent, Subscription};
use tokio::sync::mpsc::UnboundedSender;
use tokio::time::{Instant, sleep, timeout, timeout_at};

use super::{Machine, Session};
use crate::app_update::{Track, mismatch_text};
use crate::bridge;
use crate::i18n::t;
use crate::toast::{self, Kind, Toast};

/// Covers a service launcher's 30-minute trial of the new version.
const RESUME_TIME: Duration = Duration::from_secs(32 * 60);
/// A live server says it is ready within a round trip.
const READY_TIME: Duration = Duration::from_secs(5);
const NUDGE: Duration = Duration::from_secs(1);
const COMMIT_ATTEMPTS: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Downloading,
    Restarting,
}

impl Stage {
    pub fn label(self) -> &'static str {
        match self {
            Self::Downloading => t("Downloading…"),
            Self::Restarting => t("Restarting…"),
        }
    }
}

/// How far an update is.
#[derive(Clone, Debug)]
pub struct Progress {
    pub stage: Stage,
    /// What the server comes back with.
    pub version: String,
    /// The launcher's name for it, by which a restarted app asks how it ended.
    pub id: Option<String>,
}

/// `ServerUpdateState` of a machine that is not idle.
#[derive(Clone, Debug)]
pub enum Update {
    Running(Progress),
    Failed {
        message: SharedString,
        /// The version that stayed; another one ends the failure.
        from: Option<String>,
        /// Its notice on the composer was closed.
        dismissed: bool,
    },
}

/// What a server is asked for (`ServerUpdateTarget`).
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub key: ServerKey,
    pub label: String,
    /// How it updates itself (`serverSelfUpdate`).
    pub method: String,
    pub version: String,
    /// The track its desktop app moves to. Only a change of the track names one.
    pub track: Option<Track>,
    /// The database that release knows; the server checks its own against it.
    pub migration: Option<i64>,
    /// It runs the newest build of the track already and only saves the track.
    pub is_track_only: bool,
}

/// `ServerUpdateOutcome`.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Updated(String),
    Skipped,
    Failed(String),
}

/// What the web offers for a machine whose server is older than this app.
pub enum Offer {
    Update {
        /// Its desktop app closes and opens again, which is asked about first.
        relaunches: bool,
        allowed: bool,
    },
    /// The command to run there; `true` when it updates an installed `t3`.
    Command(String, bool),
    /// Why there is no button.
    Note(SharedString),
    /// The button is locked for this reason.
    Managed(SharedString),
}

/// `cliReleaseChannelOf`.
pub fn channel(version: &str) -> &'static str {
    let build = version.split_once('-').map_or("", |(_, build)| build);
    let parts: Vec<&str> = build.split('.').collect();
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    match parts.as_slice() {
        [name, day, number] if day.len() == 8 && digits(day) && digits(number) => match *name {
            "nightly" => "nightly",
            "preview" => "preview",
            _ => "stable",
        },
        _ => "stable",
    }
}

pub fn crosses_track(from: &str, to: &str) -> bool {
    let (from, to) = (channel(from), channel(to));
    from != to && from != "preview" && to != "preview"
}

/// `manualServerUpdateCommand`.
fn command(version: &str, installation: &Value) -> (String, bool) {
    let quote = |name: &str| {
        let value = installation[name].as_str().unwrap_or_default();
        format!("'{}'", value.replace('\'', "'\\''"))
    };
    let runner = match installation["kind"].as_str() {
        Some("npm-global") => {
            let prefix = quote("prefix");
            return (
                format!("npm install --global --prefix {prefix} t3@{version}"),
                true,
            );
        }
        Some("t3-launcher") => {
            let (launcher, base) = (quote("launcher"), quote("baseDir"));
            return (
                format!("{launcher} update --base-dir {base} {version}"),
                true,
            );
        }
        Some("pnpm-dlx") => "pnpm dlx",
        Some("bunx") => "bunx",
        _ => "npx",
    };
    (format!("{runner} t3@{version}"), false)
}

/// `resolveVersionMismatch`: nightly builds of one version are told apart, others are not.
pub fn is_behind(server: &str, client: &str) -> bool {
    let core = |version: &str| {
        let core = version.split(['-', '+']).next()?;
        let parts: Option<Vec<u64>> = core.split('.').map(|part| part.parse().ok()).collect();
        parts.filter(|parts| parts.len() == 3)
    };
    let (Some(ours), Some(theirs)) = (core(client), core(server)) else {
        return !server.is_empty() && server != client;
    };
    if channel(server) == "nightly" && channel(client) == "nightly" {
        return compare_versions(server, client).is_lt();
    }
    theirs < ours
}

impl Machine {
    /// Whether its server can be updated from another machine.
    pub fn updates_itself(&self) -> bool {
        let capabilities = &self.server_config["environment"]["capabilities"];
        match capabilities["serverSelfUpdate"].as_str() {
            Some("desktop-managed") => capabilities["desktopAppUpdate"] == true,
            method => method.is_some(),
        }
    }

    /// How its outdated server can be updated, or `None` when it is not older than this app.
    pub fn update_offer(&self) -> Option<Offer> {
        let version = self.outdated_version()?;
        let policy = &self.server_config["managedPolicy"];
        if policy["limits"]["updates"]["mode"] == "off" {
            let organization = policy["organization"].as_str().unwrap_or_default();
            return Some(Offer::Managed(
                tr!("{organization} manages T3 Code updates.", organization).into(),
            ));
        }
        let ours = crate::VERSION;
        let capabilities = &self.server_config["environment"]["capabilities"];
        let Some(method) = capabilities["serverSelfUpdate"].as_str() else {
            let (command, installed) = command(ours, &capabilities["serverInstallation"]);
            return Some(Offer::Command(command, installed));
        };
        let relaunches = method == "desktop-managed";
        Some(if relaunches && capabilities["desktopAppUpdate"] != true {
            Offer::Note(t("Update the desktop app on that machine to update this server.").into())
        } else if crosses_track(version, ours) {
            Offer::Note(t("Switch tracks in About → Update track").into())
        } else {
            Offer::Update {
                relaunches,
                allowed: self.may("environment:maintain"),
            }
        })
    }
}

/// `ServerSelfUpdateResult`, as far as it is followed.
pub(super) struct Accepted {
    pub version: String,
    method: String,
    id: Option<String>,
    pub token: Option<String>,
}

/// Whether the socket went away with the answer, which a restarting server does.
pub(super) fn is_lost(error: &CallError) -> bool {
    matches!(
        error,
        CallError::Disconnected | CallError::Interrupted | CallError::Closed
    )
}

/// The next `ready` of the server, and `None` when the time is up. Meanwhile a waiting client is
/// told to try again at once.
async fn next_ready(
    client: &Client,
    life: &mut Subscription<Value>,
    until: Instant,
    accept: impl Fn(&Value) -> bool,
) -> Option<Value> {
    let nudge = async {
        loop {
            sleep(NUDGE).await;
            let waits = match &*client.status().borrow() {
                ConnectionStatus::Reconnecting { retry_at, .. } => retry_at.is_some(),
                ConnectionStatus::Blocked(error) => error.is_refusal(),
                _ => false,
            };
            if waits {
                client.retry();
            }
        }
    };
    let ready = async {
        loop {
            match life.next().await? {
                Ok(StreamEvent::Item(event)) if event["type"] == "ready" => {
                    let payload = event["payload"].clone();
                    if accept(&payload) {
                        return Some(payload);
                    }
                }
                _ => {}
            }
        }
    };
    tokio::select! {
        ready = timeout_at(until, ready) => ready.ok().flatten(),
        () = nudge => None,
    }
}

/// `localizeServerSelfUpdateError`.
pub(super) fn failure(error: &CallError) -> String {
    let mismatch = match error {
        CallError::Failed(error) => match &**error {
            RpcError::Other(value) => Mismatch::deserialize(&value["trackMismatch"]).ok(),
            _ => None,
        },
        _ => None,
    };
    let Some(mismatch) = mismatch else {
        return error.to_string();
    };
    let text = mismatch_text(mismatch.build_channel, mismatch.saved_channel);
    format!("{} {text}", t("Server update failed:"))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Mismatch {
    build_channel: Track,
    saved_channel: Track,
}

/// Asks the server to update itself and returns what it accepted.
pub(super) async fn request(
    client: &Client,
    target: &Target,
    progress: bool,
) -> Result<Accepted, String> {
    let (version, method) = (target.version.as_str(), target.method.as_str());
    let mut payload = json!({ "targetVersion": version });
    if let Some(track) = target.track {
        payload["channel"] = json!(track);
    }
    if let Some(migration) = target.migration {
        payload["targetDatabaseMigration"] = migration.into();
    }
    let restarts = matches!(method, "boot-service" | "respawn");
    let taken = || Accepted {
        version: version.to_owned(),
        method: method.to_owned(),
        id: None,
        token: None,
    };
    let result = if progress {
        let mut events = client
            .stream_once::<Value>("server.updateServerWithProgress", payload)
            .map_err(|error| error.to_string())?;
        let mut progressed = false;
        let mut done = None;
        loop {
            match events.next().await {
                Some(Ok(StreamEvent::Item(event))) if event["type"] == "complete" => {
                    done = Some(event["result"].clone());
                }
                Some(Ok(StreamEvent::Item(event))) => progressed |= event["type"] == "progress",
                Some(Ok(StreamEvent::Resubscribed)) => {}
                Some(Err(error))
                    if is_lost(&error) && (done.is_some() || progressed && restarts) =>
                {
                    break;
                }
                Some(Err(error)) => return Err(failure(&error)),
                None if done.is_some() => break,
                None => {
                    return Err(tr!(
                        "The t3@{version} update ended before the server accepted the restart.",
                        version
                    ));
                }
            }
        }
        done
    } else {
        match client.call::<Value>("server.updateServer", payload).await {
            Ok(result) => Some(result),
            Err(error) if restarts && is_lost(&error) => None,
            Err(error) => return Err(failure(&error)),
        }
    };
    let Some(result) = result else {
        return Ok(taken());
    };
    let text = |name: &str| result[name].as_str().map(str::to_owned);
    let accepted = Accepted {
        version: text("targetVersion").unwrap_or_else(|| version.to_owned()),
        method: text("method").unwrap_or_else(|| method.to_owned()),
        id: text("updateId"),
        token: text("desktopUpdateToken"),
    };
    Ok(accepted)
}

/// Runs the whole update; the answer is the version the server came back with.
async fn run(
    client: Client,
    target: Target,
    from: Option<String>,
    progress: bool,
    stage: UnboundedSender<Progress>,
) -> Result<String, String> {
    let mut life = client
        .stream::<Value>("subscribeServerLifecycle", json!({}))
        .map_err(|error| error.to_string())?;
    // When the process that takes the request says it started. Another one after it is the outcome.
    let started = timeout(READY_TIME, async {
        let until = Instant::now() + READY_TIME;
        next_ready(&client, &mut life, until, |_| true).await
    })
    .await
    .ok()
    .flatten()
    .map(|ready| ready["at"].clone());
    let accepted = request(&client, &target, progress).await?;
    let is_app = accepted.method == "desktop-app";
    if is_app && accepted.token.is_none() && from.as_ref() == Some(&accepted.version) {
        // It only saved the track, and nothing restarts.
        return Ok(accepted.version);
    }
    let commit = || async {
        let token = accepted.token.as_deref()?;
        let payload = json!({ "requestId": token });
        let done = client.call::<Value>("server.commitDesktopUpdate", payload);
        done.await.err()
    };
    if let Some(error) = commit().await
        && !is_lost(&error)
    {
        return Err(failure(&error));
    }
    let _ = stage.send(Progress {
        stage: Stage::Restarting,
        version: accepted.version.clone(),
        id: accepted.id.clone(),
    });
    let until = Instant::now() + RESUME_TIME;
    let timed_out = || {
        tr!(
            "Could not confirm that the server resumed on t3@{version}. Reconnect to check the update outcome.",
            version = accepted.version
        )
    };
    let runs = |ready: &Value| ready["environment"]["serverVersion"] == accepted.version.as_str();
    let is_new = |ready: &Value| started.as_ref().is_none_or(|at| ready["at"] != *at);

    if is_app && accepted.token.is_some() {
        for attempt in 1..=COMMIT_ATTEMPTS {
            let ready = next_ready(&client, &mut life, until, |ready| {
                runs(ready) || is_new(ready)
            });
            let ready = ready.await.ok_or_else(timed_out)?;
            if runs(&ready) {
                return Ok(accepted.version);
            }
            if attempt < COMMIT_ATTEMPTS {
                match commit().await {
                    Some(error) if is_lost(&error) => {}
                    Some(error) => return Err(failure(&error)),
                    None => break,
                }
            }
        }
        return Err(t("The desktop app resumed without installing the prepared update.").into());
    }

    let Some(id) = accepted.id.as_deref() else {
        let ready = next_ready(&client, &mut life, until, runs).await;
        return ready
            .map(|_| accepted.version.clone())
            .ok_or_else(timed_out);
    };
    let is_ours = |ready: &Value| ready["updateOutcome"]["id"] == id;
    let ready = next_ready(&client, &mut life, until, |ready| {
        is_ours(ready) || (started.is_some() && is_new(ready))
    });
    let ready = ready.await.ok_or_else(timed_out)?;
    let outcome = &ready["updateOutcome"];
    if is_ours(&ready)
        && outcome["status"] == "committed"
        && outcome["targetVersion"] == accepted.version.as_str()
        && runs(&ready)
    {
        return Ok(accepted.version);
    }
    let reason = outcome["reason"].as_str().filter(|_| is_ours(&ready));
    Err(reason.map_or_else(
        || {
            // The web leaves this one in English too.
            "The service launcher resumed without committing the requested server version."
                .to_owned()
        },
        str::to_owned,
    ))
}

/// "Laptop server", as the toasts name it.
pub fn server_label(machine: &Machine) -> String {
    tr!("{label} server", label = machine.saved.label)
}

impl Session {
    /// The machine's update, while one runs or after it failed.
    pub fn server_update(&self, key: ServerKey) -> Option<&Update> {
        let update = self.server_updates.get(&key)?;
        let now = self.machine(key).server_version();
        match update {
            // It got another version some other way.
            Update::Failed { from, .. } if now.is_some() && from.as_deref() != now => None,
            _ => Some(update),
        }
    }

    pub fn dismiss_update_failure(&mut self, key: ServerKey, cx: &mut Context<Self>) {
        if let Some(Update::Failed { dismissed, .. }) = self.server_updates.get_mut(&key) {
            *dismissed = true;
            cx.notify();
        }
    }

    /// Updates one server to this app's version and says how it went. `single`: the toasts say
    /// "Laptop server", not "Laptop" as among several machines.
    pub fn update_server(&mut self, key: ServerKey, single: bool, cx: &mut Context<Self>) {
        let machine = self.machine(key);
        let label = if single {
            server_label(machine)
        } else {
            machine.saved.label.clone()
        };
        let method =
            machine.server_config["environment"]["capabilities"]["serverSelfUpdate"].as_str();
        let target = Target {
            key,
            label: machine.saved.label.clone(),
            method: method.unwrap_or_default().to_owned(),
            version: crate::VERSION.to_owned(),
            track: None,
            migration: None,
            is_track_only: false,
        };
        let relaunches = target.method == "desktop-managed";
        let done = self.start_update(target, cx);
        cx.spawn(async move |_, cx| {
            let toast = match done.await {
                Outcome::Skipped => return,
                Outcome::Updated(version) => {
                    let title = tr!("{serverLabel} updated", serverLabel = label);
                    Toast::new(Kind::Success, title).description(if relaunches {
                        tr!("Desktop app relaunched on {version}.", version)
                    } else {
                        tr!("Reconnected on t3@{version}.", version)
                    })
                }
                Outcome::Failed(message) => {
                    let title = tr!("{serverLabel} update failed", serverLabel = label);
                    Toast::new(Kind::Error, title).description(message)
                }
            };
            cx.update(|cx| toast::show(toast, cx));
        })
        .detach();
    }

    /// Runs a server's update to its end, which the machine's row and its notices show.
    pub fn start_update(&mut self, target: Target, cx: &mut Context<Self>) -> Task<Outcome> {
        let key = target.key;
        let machine = self.machine(key);
        let policy = &machine.server_config["managedPolicy"];
        if policy["limits"]["updates"]["mode"] == "off" {
            let organization = policy["organization"].as_str().unwrap_or_default();
            let denial = tr!("{organization} manages T3 Code updates.", organization);
            return Task::ready(Outcome::Failed(denial));
        }
        let is_running = matches!(self.server_updates.get(&key), Some(Update::Running(_)));
        let may = machine.may("environment:maintain") && !is_running;
        let Some(client) = machine.client().cloned().filter(|_| may) else {
            return Task::ready(Outcome::Skipped);
        };
        let from = machine.server_version().map(str::to_owned);
        let capabilities = &machine.server_config["environment"]["capabilities"];
        let progress = capabilities["serverSelfUpdateProgress"] == true;
        let first = Update::Running(Progress {
            stage: Stage::Downloading,
            version: target.version.clone(),
            id: None,
        });
        let (stages, mut stage) = tokio::sync::mpsc::unbounded_channel();
        let done = bridge::spawn(run(client, target, from.clone(), progress, stages));
        self.server_updates.insert(key, first);
        cx.notify();
        cx.spawn(async move |this, cx| {
            // The sender goes with the update, which ends this loop.
            while let Some(progress) = stage.recv().await {
                let shown = this.update(cx, |this, cx| {
                    this.server_updates.insert(key, Update::Running(progress));
                    cx.notify();
                });
                if shown.is_err() {
                    return Outcome::Skipped;
                }
            }
            let done = done.await;
            let _ = this.update(cx, |this, cx| {
                this.server_updates.remove(&key);
                cx.notify();
            });
            let message = match done {
                Some(Ok(version)) => return Outcome::Updated(version),
                Some(Err(message)) => message,
                None => t("Server update failed.").to_owned(),
            };
            let failed = Update::Failed {
                message: message.clone().into(),
                from,
                dismissed: false,
            };
            let _ = this.update(cx, |this, cx| {
                this.server_updates.insert(key, failed);
                cx.notify();
            });
            Outcome::Failed(message)
        })
    }

    /// Lets a server download an update while its providers still update; one that cannot does it
    /// later with the rest.
    pub fn stage_update(&self, target: &Target) -> impl Future<Output = ()> + use<> {
        let machine = self.machine(target.key);
        let capabilities = &machine.server_config["environment"]["capabilities"];
        let stages = capabilities["serverUpdateStaging"] == true;
        let client = machine.client().cloned().filter(|_| stages);
        let payload = json!({ "targetVersion": target.version, "stageOnly": true });
        async move {
            if let Some(client) = client {
                let staged =
                    async move { client.call::<Value>("server.updateServer", payload).await };
                bridge::spawn(staged).await;
            }
        }
    }

    /// Follows an update this app handed over before it restarted (`followHandedOffServers`).
    pub fn follow_update(
        &mut self,
        key: ServerKey,
        progress: Progress,
        started_at: i64,
        cx: &mut Context<Self>,
    ) -> Task<Outcome> {
        self.server_updates
            .insert(key, Update::Running(progress.clone()));
        cx.notify();
        let spent = crate::time::now_ms() - started_at;
        let left = RESUME_TIME.saturating_sub(Duration::from_millis(spent.max(0) as u64));
        cx.spawn(async move |this, cx| {
            let client = async {
                // The connection opens after the window does.
                loop {
                    let client = this.read_with(cx, |this, _| this.machine(key).client().cloned());
                    if let Some(client) = client.ok()? {
                        return Some(client);
                    }
                    cx.background_executor().timer(NUDGE).await;
                }
            };
            let until = cx.background_executor().timer(left);
            let late = || {
                let minutes = RESUME_TIME.as_secs() / 60;
                Outcome::Failed(tr!("Not back after {minutes} minutes", minutes))
            };
            let outcome = tokio::select! {
                () = until => late(),
                client = client => match client {
                    Some(client) => {
                        let done = bridge::spawn(resumed(client, progress, left)).await;
                        done.flatten().unwrap_or_else(late)
                    }
                    None => return Outcome::Skipped,
                }
            };
            let _ = this.update(cx, |this, cx| {
                this.server_updates.remove(&key);
                cx.notify();
            });
            outcome
        })
    }
}

/// How an update ended that another process of this app started.
async fn resumed(client: Client, progress: Progress, left: Duration) -> Option<Outcome> {
    let life = client.stream::<Value>("subscribeServerLifecycle", json!({}));
    let mut life = life.ok()?;
    let runs = |ready: &Value| ready["environment"]["serverVersion"] == progress.version.as_str();
    let id = progress.id.as_deref();
    let is_ours = |ready: &Value| id.is_some_and(|id| ready["updateOutcome"]["id"] == id);
    let ready = next_ready(&client, &mut life, Instant::now() + left, |ready| {
        // One that went back to the old version never runs this one.
        runs(ready) || is_ours(ready) && ready["updateOutcome"]["status"] != "committed"
    });
    let ready = ready.await?;
    if runs(&ready) {
        return Some(Outcome::Updated(progress.version));
    }
    let outcome = &ready["updateOutcome"];
    let version = &progress.version;
    let message = match (outcome["reason"].as_str(), outcome["status"].as_str()) {
        (Some(reason), _) => reason.to_owned(),
        (None, Some("rolled-back")) => tr!("The t3@{version} update rolled-back.", version),
        _ => tr!("The t3@{version} update failed.", version),
    };
    Some(Outcome::Failed(message))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_keeps_odd_paths_in_one_word() {
        let installed = json!({ "kind": "npm-global", "prefix": "/home/a b/it's" });
        assert_eq!(
            command("1.2.3", &installed),
            (
                r"npm install --global --prefix '/home/a b/it'\''s' t3@1.2.3".to_owned(),
                true
            )
        );
        assert_eq!(command("1.2.3", &Value::Null).0, "npx t3@1.2.3");
    }

    #[test]
    fn nightly_builds_of_one_version_are_told_apart() {
        let (old, new) = ("0.1.0-nightly.20260101.4", "0.1.0-nightly.20260102.1");
        assert!(is_behind(old, new) && !is_behind(new, old));
        assert!(!is_behind("0.1.0-beta.1", "0.1.0") && !is_behind(old, "0.1.0"));
    }

    #[test]
    fn only_stable_and_nightly_are_kept_apart() {
        assert!(crosses_track("0.1.0-nightly.20260101.4", "0.2.0"));
        assert!(!crosses_track("0.1.0-preview.20260101.4", "0.2.0"));
        assert!(!crosses_track("0.1.0-beta.1", "0.2.0"));
    }
}
