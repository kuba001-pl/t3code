//! `subscribeServerLifecycle` (`apps/server/src/serverLifecycleEvents.ts`): what this server said
//! about its start. A subscriber gets the last event of each type in sequence order, then what
//! follows.

use std::sync::{Mutex, PoisonError};

use serde_json::{Map, Value, json};
use tokio::sync::{broadcast, mpsc};

use crate::SharedState;
use crate::config::ServerConfig;
use crate::orchestration::live::Chunks;

pub struct Lifecycle {
    /// The last event of each type, oldest first.
    events: Mutex<Vec<Value>>,
    published: broadcast::Sender<Value>,
}

impl Default for Lifecycle {
    fn default() -> Self {
        Self {
            events: Mutex::default(),
            published: broadcast::channel(8).0,
        }
    }
}

impl Lifecycle {
    pub fn publish(&self, kind: &str, payload: Value) {
        let mut events = self.events.lock().unwrap_or_else(PoisonError::into_inner);
        let last = events.last().and_then(|event| event["sequence"].as_u64());
        let event = json!({
            "version": 1,
            "sequence": last.unwrap_or(0) + 1,
            "type": kind,
            "payload": payload,
        });
        events.retain(|event| event["type"] != kind);
        events.push(event.clone());
        let _ = self.published.send(event);
    }

    pub fn subscribe(&self) -> (Vec<Value>, Chunks) {
        let events = self.events.lock().unwrap_or_else(PoisonError::into_inner);
        let mut published = self.published.subscribe();
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                let event = tokio::select! {
                    () = tx.closed() => return,
                    event = published.recv() => event,
                };
                let Ok(event) = event else { return };
                if tx.send(vec![event]).is_err() {
                    return;
                }
            }
        });
        (events.clone(), rx)
    }

    /// The import of threads of T3 Code before 0.1, `running` or `complete`.
    pub fn legacy_threads(&self, status: &str, threads: usize) {
        let payload = json!({"status": status, "totalThreadCount": threads});
        self.publish("legacyThreadMigration", payload);
    }
}

/// `resolveWelcomeBase`: the last segment of the server's cwd names the project.
pub fn project_name(config: &ServerConfig) -> String {
    let cwd = config.cwd.display().to_string();
    cwd.split(['/', '\\'])
        .rfind(|segment| !segment.is_empty())
        .unwrap_or("project")
        .to_owned()
}

/// The last steps of a start: `opened` is what it opened for the folder it runs in, `update` how
/// the update went that led to this server.
pub fn announce(state: &SharedState, opened: Map<String, Value>, update: Option<Value>) {
    let environment = state.descriptor();
    let mut welcome = json!({
        "environment": environment,
        "cwd": state.config.cwd.display().to_string(),
        "projectName": project_name(&state.config),
    });
    if let Some(welcome) = welcome.as_object_mut() {
        welcome.extend(opened);
    }
    state.host.lifecycle.publish("welcome", welcome);
    let mut ready = json!({"at": crate::time::now_iso(), "environment": environment});
    if let Some(update) = update {
        ready["updateOutcome"] = update;
    }
    state.host.lifecycle.publish("ready", ready);
}
