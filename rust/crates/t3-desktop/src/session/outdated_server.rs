//! Updates a server too old to connect to (`updateOutdatedHost` in client-runtime's
//! `connection/outdatedHostUpdate.ts`), over a socket that carries only the calls for that.

use std::time::Duration;

use gpui_kit::{Context, Task};
use serde_json::{Value, json};
use t3_client::t3_protocol::http::EnvironmentDescriptor;
use t3_client::t3_protocol::shell::ServerKey;
use t3_client::{Client, ConnectError, ConnectOptions, Route, describe, protocol_error};
use tokio::sync::mpsc::UnboundedSender;
use tokio::time::{Instant, sleep};

use super::Session;
use super::server_update::{
    Progress, Stage, Target, Update, failure, is_lost, request, server_label,
};
use crate::bridge;
use crate::i18n::t;
use crate::toast::{self, Kind, Toast};

/// Such a server moves its whole database to the new format before it answers again.
const RESTART_TIME: Duration = Duration::from_secs(4 * 60);
const DESCRIBE_TIME: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_secs(1);

/// The first of its addresses that answers as this environment.
async fn reach(routes: &[Route], id: &str) -> Result<(Route, EnvironmentDescriptor), String> {
    let mut first: Option<ConnectError> = None;
    for route in routes {
        match describe(&route.base_url, DESCRIBE_TIME).await {
            Ok(descriptor) if descriptor.environment_id == id => {
                return Ok((route.clone(), descriptor));
            }
            Ok(_) => {}
            Err(error) => {
                first.get_or_insert(error);
            }
        }
    }
    Err(first.map_or_else(
        || t("Server update failed.").to_owned(),
        |error| error.to_string(),
    ))
}

/// The answer is the version that runs in the end.
async fn run(
    routes: Vec<Route>,
    mut target: Target,
    id: String,
    restarting: UnboundedSender<Progress>,
) -> Result<String, String> {
    let (route, descriptor) = reach(&routes, &id).await?;
    if protocol_error(&descriptor).is_none() {
        // Somebody updated it by hand meanwhile.
        return Ok(descriptor.server_version);
    }
    let host = descriptor.label.clone();
    let can = |name: &str| descriptor.capabilities.extra.get(name) == Some(&Value::Bool(true));
    let method = descriptor.capabilities.extra.get("serverSelfUpdate");
    let method = method.and_then(Value::as_str).unwrap_or_default();
    if method.is_empty() || method == "desktop-managed" && !can("desktopAppUpdate") {
        return Err(tr!(
            "Update T3 Code on {host} manually; it cannot update itself.",
            host
        ));
    }
    target.method = method.to_owned();
    let options = ConnectOptions {
        routes: vec![route],
        environment_id: Some(id.clone()),
        reconnect: false,
        any_protocol: true,
        ..ConnectOptions::default()
    };
    let client = Client::connect(options)
        .await
        .map_err(|error| error.to_string())?;
    let accepted = request(&client, &target, can("serverSelfUpdateProgress")).await?;
    if let Some(token) = &accepted.token {
        let payload = json!({ "requestId": token });
        // The app over there closes on this, often before it can answer.
        if let Err(error) = client
            .call::<Value>("server.commitDesktopUpdate", payload)
            .await
            && !is_lost(&error)
        {
            return Err(failure(&error));
        }
    }
    drop(client);
    let _ = restarting.send(Progress {
        stage: Stage::Restarting,
        version: accepted.version,
        id: None,
    });
    let until = Instant::now() + RESTART_TIME;
    while Instant::now() < until {
        if let Ok((_, descriptor)) = reach(&routes, &id).await
            && protocol_error(&descriptor).is_none()
        {
            return Ok(descriptor.server_version);
        }
        sleep(POLL).await;
    }
    Err(tr!(
        "{host} did not come back on a compatible T3 Code version.",
        host
    ))
}

impl Session {
    /// `OutdatedServerUpdateAction`: updates a server this app cannot connect to, and connects.
    pub fn update_outdated_server(&mut self, key: ServerKey, cx: &mut Context<Self>) {
        let machine = self.machine(key);
        let is_running = matches!(self.server_updates.get(&key), Some(Update::Running(_)));
        let Some(id) = machine.saved.id.clone().filter(|_| !is_running) else {
            return;
        };
        let from = machine.server_version().map(str::to_owned);
        let label = server_label(machine);
        let version = crate::VERSION.to_owned();
        let target = Target {
            key,
            label: machine.saved.label.clone(),
            method: String::new(),
            version: version.clone(),
            track: None,
            migration: None,
            is_track_only: false,
        };
        let (restarting, mut restarted) = tokio::sync::mpsc::unbounded_channel();
        let done = bridge::spawn(run(machine.saved.client_routes(), target, id, restarting));
        let first = Update::Running(Progress {
            stage: Stage::Downloading,
            version,
            id: None,
        });
        self.server_updates.insert(key, first);
        cx.notify();
        let task: Task<Option<()>> = cx.spawn(async move |this, cx| {
            if let Some(progress) = restarted.recv().await {
                this.update(cx, |this, cx| {
                    this.server_updates.insert(key, Update::Running(progress));
                    cx.notify();
                })
                .ok()?;
            }
            let done = (done.await).unwrap_or_else(|| Err(t("Server update failed.").to_owned()));
            this.update(cx, |this, cx| {
                this.server_updates.remove(&key);
                let toast = match done {
                    Ok(version) => {
                        let title = tr!("{serverLabel} updated", serverLabel = label);
                        let toast = Toast::new(Kind::Success, title);
                        if this.machine(key).saved.enabled {
                            this.retry(key, cx);
                            toast.description(tr!("Reconnected on t3@{version}.", version))
                        } else {
                            toast
                        }
                    }
                    Err(message) => {
                        let failed = Update::Failed {
                            message: message.clone().into(),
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
            })
            .ok()
        });
        task.detach();
    }
}
