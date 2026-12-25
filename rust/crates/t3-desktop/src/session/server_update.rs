//! Updates the T3 server of a connected machine (`updateServer` in client-runtime's
//! `state/server.ts`) and follows its restart until it reports the outcome.

use std::time::Duration;

use gpui_kit::{Context, SharedString};
use serde_json::{Value, json};
use t3_client::t3_protocol::shell::ServerKey;
use t3_client::{CallError, Client, ConnectionStatus, StreamEvent, Subscription};
use tokio::sync::mpsc::UnboundedSender;
use tokio::time::{Instant, sleep, timeout, timeout_at};

use super::{Machine, Session};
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

/// `ServerUpdateState` of a machine that is not idle.
#[derive(Clone, Debug)]
pub enum Update {
    Running(Stage),
    Failed {
        message: SharedString,
        /// The version that stayed; another one ends the failure.
        from: Option<String>,
        /// Its notice on the composer was closed.
        dismissed: bool,
    },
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
fn channel(version: &str) -> &'static str {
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

fn crosses_track(from: &str, to: &str) -> bool {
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
        let ours = env!("CARGO_PKG_VERSION");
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
struct Accepted {
    version: String,
    method: String,
    id: Option<String>,
    token: Option<String>,
}

/// Whether the socket went away with the answer, which a restarting server does.
fn is_lost(error: &CallError) -> bool {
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

/// Asks the server to update itself and returns what it accepted.
async fn request(
    client: &Client,
    version: &str,
    method: &str,
    progress: bool,
    stage: &UnboundedSender<Stage>,
) -> Result<Accepted, String> {
    let restarts = matches!(method, "boot-service" | "respawn");
    let taken = || Accepted {
        version: version.to_owned(),
        method: method.to_owned(),
        id: None,
        token: None,
    };
    let result = if progress {
        let mut events = client
            .stream_once::<Value>(
                "server.updateServerWithProgress",
                json!({ "targetVersion": version }),
            )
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
                Some(Err(error)) => return Err(error.to_string()),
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
        let payload = json!({ "targetVersion": version });
        match client.call::<Value>("server.updateServer", payload).await {
            Ok(result) => Some(result),
            Err(error) if restarts && is_lost(&error) => None,
            Err(error) => return Err(error.to_string()),
        }
    };
    let Some(result) = result else {
        let _ = stage.send(Stage::Restarting);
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
    version: String,
    method: String,
    progress: bool,
    stage: UnboundedSender<Stage>,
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
    let accepted = request(&client, &version, &method, progress, &stage).await?;
    let commit = || async {
        let token = accepted.token.as_deref()?;
        let payload = json!({ "requestId": token });
        let done = client.call::<Value>("server.commitDesktopUpdate", payload);
        done.await.err()
    };
    if let Some(error) = commit().await
        && !is_lost(&error)
    {
        return Err(error.to_string());
    }
    let _ = stage.send(Stage::Restarting);
    let until = Instant::now() + RESUME_TIME;
    let timed_out = || {
        tr!(
            "Could not confirm that the server resumed on t3@{version}. Reconnect to check the update outcome.",
            version = accepted.version
        )
    };
    let runs = |ready: &Value| ready["environment"]["serverVersion"] == accepted.version.as_str();
    let is_new = |ready: &Value| started.as_ref().is_none_or(|at| ready["at"] != *at);

    if accepted.method == "desktop-app" && accepted.token.is_some() {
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
                    Some(error) => return Err(error.to_string()),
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

    /// `single`: the toasts say "Laptop server", not "Laptop" as among several machines.
    pub fn update_server(&mut self, key: ServerKey, single: bool, cx: &mut Context<Self>) {
        let machine = self.machine(key);
        let running = matches!(self.server_updates.get(&key), Some(Update::Running(_)));
        let Some(client) = machine.client().cloned().filter(|_| !running) else {
            return;
        };
        let label = if single {
            server_label(machine)
        } else {
            machine.saved.label.clone()
        };
        let from = machine.server_version().map(str::to_owned);
        let capabilities = &machine.server_config["environment"]["capabilities"];
        let method = capabilities["serverSelfUpdate"].as_str();
        let method = method.unwrap_or_default().to_owned();
        let progress = capabilities["serverSelfUpdateProgress"] == true;
        let relaunches = method == "desktop-managed";
        let version = env!("CARGO_PKG_VERSION").to_owned();

        let (stages, mut stage) = tokio::sync::mpsc::unbounded_channel();
        let done = bridge::spawn(run(client, version, method, progress, stages));
        let first = Update::Running(Stage::Downloading);
        self.server_updates.insert(key, first);
        cx.notify();
        cx.spawn(async move |this, cx| {
            // The sender goes with the update, which ends this loop.
            while let Some(stage) = stage.recv().await {
                let shown = this.update(cx, |this, cx| {
                    this.server_updates.insert(key, Update::Running(stage));
                    cx.notify();
                });
                if shown.is_err() {
                    return;
                }
            }
            let done = done.await;
            let _ = this.update(cx, |this, cx| {
                this.server_updates.remove(&key);
                let toast = match done {
                    Some(Ok(version)) => {
                        let title = tr!("{serverLabel} updated", serverLabel = label);
                        Toast::new(Kind::Success, title).description(if relaunches {
                            tr!("Desktop app relaunched on {version}.", version)
                        } else {
                            tr!("Reconnected on t3@{version}.", version)
                        })
                    }
                    failed => {
                        let message = failed
                            .and_then(Result::err)
                            .unwrap_or_else(|| t("Server update failed.").to_owned());
                        let shown = SharedString::from(message.clone());
                        let failed = Update::Failed {
                            message: shown,
                            from,
                            dismissed: false,
                        };
                        this.server_updates.insert(key, failed);
                        let title = tr!("{serverLabel} update failed", serverLabel = label);
                        Toast::new(Kind::Error, title).description(message)
                    }
                };
                toast::show(toast, cx);
                cx.notify();
            });
        })
        .detach();
    }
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
    fn only_stable_and_nightly_are_kept_apart() {
        assert!(crosses_track("0.1.0-nightly.20260101.4", "0.2.0"));
        assert!(!crosses_track("0.1.0-preview.20260101.4", "0.2.0"));
        assert!(!crosses_track("0.1.0-beta.1", "0.2.0"));
    }
}
