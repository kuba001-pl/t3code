//! What each machine last sent, kept in the config directory, so its threads, settings and icon
//! are there before it answers, or while it is away.

use std::path::PathBuf;
use std::time::Duration;

use gpui_kit::{AppContext, Context};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use t3_client::t3_protocol::config::ServerConfigEvent;
use t3_client::t3_protocol::shell::{ProjectShell, ServerKey, ThreadShell};

use super::Session;
use super::machine::Machine;
use crate::credentials;

const VERSION: u32 = 1;
/// A working machine sends changes all the time; one write covers them.
const WRITE_DELAY: Duration = Duration::from_secs(20);

#[derive(Serialize, Deserialize)]
struct Kept {
    version: u32,
    projects: Vec<ProjectShell>,
    threads: Vec<ThreadShell>,
    config: Value,
}

/// `None` for an id that is no plain file name: the server picked it.
fn path(id: &str) -> Option<PathBuf> {
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    if id.is_empty() || !id.chars().all(plain) {
        return None;
    }
    Some(
        credentials::config_dir()?
            .join("environment-cache")
            .join(format!("{id}.json")),
    )
}

fn read(id: &str) -> Option<Kept> {
    let kept: Kept = serde_json::from_slice(&std::fs::read(path(id)?).ok()?).ok()?;
    (kept.version == VERSION).then_some(kept)
}

fn write(id: &str, kept: &Kept) {
    let Some(path) = path(id) else { return };
    let written = serde_json::to_vec(kept)
        .map_err(std::io::Error::from)
        .and_then(|bytes| credentials::write_private(&path, &bytes));
    if let Err(error) = written {
        eprintln!("the environment cache could not be written: {error}");
    }
}

pub(super) fn forget(id: &str) {
    if let Some(path) = path(id) {
        let _ = std::fs::remove_file(path);
    }
}

impl Machine {
    /// The config stream's snapshot, brought up to date with what came after it.
    fn kept_config(&self) -> Value {
        let mut config = self.server_config.clone();
        if config.is_object() {
            config["settings"] = self.server_settings.clone();
            config["providers"] = serde_json::to_value(&self.providers).unwrap_or_default();
            config["keybindings"] = self.keybindings.clone().unwrap_or_default().into();
        }
        config
    }
}

impl Session {
    /// Shows what the machines last sent, except where one has already answered.
    pub(super) fn restore_kept(&self, cx: &mut Context<Self>) {
        let ids = (self.machines.iter())
            .filter_map(|machine| Some((machine.key, machine.saved.id.clone()?)))
            .collect::<Vec<_>>();
        let read = cx.background_spawn(async move {
            ids.into_iter()
                .filter_map(|(key, id)| Some((key, read(&id)?)))
                .collect::<Vec<_>>()
        });
        cx.spawn(async move |this, cx| {
            let kept = read.await;
            let _ = this.update(cx, |this, cx| {
                for (key, kept) in kept {
                    this.restore(key, kept);
                }
                this.load_favicons(cx);
                this.open_first_draft(cx);
                cx.notify();
            });
        })
        .detach();
        cx.on_app_quit(|this, _| {
            let due: Vec<_> = (this.links.iter())
                .filter(|(_, link)| link.keep.is_some())
                .filter_map(|(key, _)| this.kept(*key))
                .collect();
            for (id, kept) in due {
                write(&id, &kept);
            }
            async {}
        })
        .detach();
    }

    fn restore(&mut self, key: ServerKey, kept: Kept) {
        let machine = self.machine_mut(key);
        if machine.server_config.is_null()
            && let Ok(config) = serde_json::from_value(kept.config)
        {
            machine.apply(ServerConfigEvent::Snapshot { config });
            self.config_version += 1;
        }
        if self.machine(key).saved.enabled && !self.shell.is_synchronized(key) {
            self.shell.hold(key, kept.projects, kept.threads);
            self.shell_version += 1;
        }
    }

    /// Writes what a machine sent, a while after the first change not yet written.
    pub(super) fn keep_soon(&mut self, key: ServerKey, cx: &mut Context<Self>) {
        let Some(link) = self.links.get_mut(&key).filter(|link| link.keep.is_none()) else {
            return;
        };
        link.keep = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(WRITE_DELAY).await;
            let kept = this.update(cx, |this, _| {
                if let Some(link) = this.links.get_mut(&key)
                    && let Some(this_task) = link.keep.take()
                {
                    this_task.detach();
                }
                this.kept(key)
            });
            if let Ok(Some((id, kept))) = kept {
                cx.background_spawn(async move { write(&id, &kept) }).await;
            }
        }));
    }

    fn kept(&self, key: ServerKey) -> Option<(String, Kept)> {
        let machine = self.machine(key);
        let id = machine.saved.id.clone()?;
        let mine = self.shell.of_server(key);
        let kept = Kept {
            version: VERSION,
            projects: mine.projects,
            threads: mine.threads.into_values().collect(),
            config: machine.kept_config(),
        };
        Some((id, kept))
    }
}
