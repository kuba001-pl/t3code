//! `PreviewManager` (`apps/server/src/preview/Manager.ts`): the browser tabs clients have open per
//! thread. The tabs live in the clients; the server only keeps their state in step.

use std::sync::{Mutex, MutexGuard};

use indexmap::IndexMap;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::url;
use crate::time::now_iso;

pub struct Previews {
    epoch: String,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// By thread and tab, in opening order.
    sessions: IndexMap<(String, String), Value>,
    revision: u64,
    opened: u64,
    listeners: Vec<mpsc::UnboundedSender<Value>>,
}

pub enum PreviewError {
    Unknown { thread_id: String, tab_id: String },
    ControlRequired { tab_id: String },
    InvalidUrl(url::InvalidUrl),
}

impl PreviewError {
    pub fn to_wire(&self) -> Value {
        match self {
            Self::Unknown { thread_id, tab_id } => json!({
                "_tag": "PreviewSessionLookupError",
                "threadId": thread_id,
                "tabId": tab_id,
            }),
            Self::ControlRequired { tab_id } => {
                json!({"_tag": "PreviewControlRequiredError", "tabId": tab_id})
            }
            Self::InvalidUrl(error) => error.to_wire(),
        }
    }
}

impl Default for Previews {
    fn default() -> Self {
        Self {
            epoch: uuid::Uuid::new_v4().to_string(),
            state: Mutex::default(),
        }
    }
}

fn base36(mut number: u64) -> String {
    let mut digits = Vec::new();
    loop {
        digits.push(char::from_digit((number % 36) as u32, 36).expect("a base 36 digit"));
        number /= 36;
        if number == 0 {
            break;
        }
    }
    digits.iter().rev().collect()
}

impl State {
    /// Sends an event under the lock, so listeners see changes in order.
    fn publish(&mut self, epoch: &str, mut event: Value) {
        self.revision += 1;
        event["revision"] = json!(self.revision);
        event["serverEpoch"] = json!(epoch);
        self.listeners
            .retain(|listener| listener.send(event.clone()).is_ok());
    }
}

impl Previews {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("preview tabs")
    }

    pub fn open(&self, input: &Value) -> Result<Value, PreviewError> {
        let thread_id = input["threadId"].as_str().unwrap_or_default();
        let mut state = self.lock();
        // A refused address still uses up its tab id.
        state.opened += 1;
        let nav_status = match input["url"].as_str() {
            Some(typed) => json!({
                "_tag": "Loading",
                "url": url::normalize(typed).map_err(PreviewError::InvalidUrl)?,
                "title": "",
            }),
            None => json!({"_tag": "Idle"}),
        };
        let mut tab_id = format!("tab_{}", base36(state.opened));
        // Persisted client surfaces must not bind to a different tab after a server restart.
        if input["runtime"] == "server" {
            tab_id = format!("{tab_id}_{}", self.epoch);
        }
        let mut snapshot = json!({
            "threadId": thread_id,
            "tabId": tab_id,
            "navStatus": nav_status,
            "canGoBack": false,
            "canGoForward": false,
            "viewport": input.get("viewport").cloned().unwrap_or_else(|| json!({"_tag": "fill"})),
        });
        for key in [
            "profileId",
            "runtime",
            "colorScheme",
            "zoomFactor",
            "reveal",
        ] {
            if let Some(value) = input.get(key) {
                snapshot[key] = value.clone();
            }
        }
        snapshot["updatedAt"] = json!(now_iso());
        state
            .sessions
            .insert((thread_id.to_owned(), tab_id.clone()), snapshot.clone());
        state.publish(
            &self.epoch,
            json!({
                "type": "opened",
                "threadId": thread_id,
                "tabId": tab_id,
                "createdAt": snapshot["updatedAt"],
                "snapshot": snapshot,
            }),
        );
        Ok(snapshot)
    }

    /// Changes one tab and publishes what `change` returns, completed with the tab's identity.
    fn change(
        &self,
        input: &Value,
        change: impl FnOnce(&mut Value) -> Result<Value, PreviewError>,
    ) -> Result<Value, PreviewError> {
        let thread_id = input["threadId"].as_str().unwrap_or_default().to_owned();
        let tab_id = input["tabId"].as_str().unwrap_or_default().to_owned();
        let mut state = self.lock();
        let Some(session) = state.sessions.get_mut(&(thread_id.clone(), tab_id.clone())) else {
            return Err(PreviewError::Unknown { thread_id, tab_id });
        };
        let mut next = session.clone();
        let mut event = change(&mut next)?;
        next["updatedAt"] = json!(now_iso());
        session.clone_from(&next);
        event["threadId"] = json!(thread_id);
        event["tabId"] = json!(tab_id);
        event["createdAt"] = next["updatedAt"].clone();
        if event["type"] != "failed" {
            event["snapshot"] = next.clone();
        }
        state.publish(&self.epoch, event);
        Ok(next)
    }

    pub fn report_status(&self, input: &Value) -> Result<(), PreviewError> {
        self.change(input, |snapshot| {
            if snapshot["runtime"] == "server" {
                return Err(PreviewError::ControlRequired {
                    tab_id: input["tabId"].as_str().unwrap_or_default().to_owned(),
                });
            }
            let status = &input["navStatus"];
            for key in ["navStatus", "canGoBack", "canGoForward"] {
                snapshot[key] = input[key].clone();
            }
            if status["_tag"] != "LoadFailed" {
                return Ok(json!({"type": "navigated"}));
            }
            let mut event = json!({"type": "failed"});
            for key in ["url", "title", "code", "description", "download"] {
                if let Some(value) = status.get(key) {
                    event[key] = value.clone();
                }
            }
            for key in ["canGoBack", "canGoForward"] {
                event[key] = input[key].clone();
            }
            Ok(event)
        })?;
        Ok(())
    }

    pub fn resize(&self, input: &Value) -> Result<Value, PreviewError> {
        self.change(input, |snapshot| {
            snapshot["viewport"] = input["viewport"].clone();
            Ok(json!({"type": "resized"}))
        })
    }

    pub fn adjust(&self, input: &Value) -> Result<Value, PreviewError> {
        self.change(input, |snapshot| {
            for key in ["colorScheme", "zoomFactor"] {
                if let Some(value) = input.get(key) {
                    snapshot[key] = value.clone();
                }
            }
            let mut event = json!({"type": "resized"});
            if input["hardReload"] == true {
                event["request"]["hardReload"] = json!(true);
            }
            if let Some(clear) = input.get("clear") {
                event["request"]["clear"] = clear.clone();
            }
            Ok(event)
        })
    }

    /// Closes one tab, or every tab of the thread.
    pub fn close(&self, thread_id: &str, tab_id: Option<&str>) {
        let mut state = self.lock();
        let targets: Vec<_> = state
            .sessions
            .keys()
            .filter(|(thread, tab)| thread == thread_id && tab_id.is_none_or(|id| id == tab))
            .cloned()
            .collect();
        let created_at = now_iso();
        for target in targets {
            state.sessions.shift_remove(&target);
            state.publish(
                &self.epoch,
                json!({
                    "type": "closed",
                    "threadId": target.0,
                    "tabId": target.1,
                    "createdAt": created_at,
                }),
            );
        }
    }

    pub fn list(&self, thread_id: &str) -> Value {
        let state = self.lock();
        let mut sessions: Vec<&Value> = state
            .sessions
            .iter()
            .filter(|((thread, _), _)| thread == thread_id)
            .map(|(_, snapshot)| snapshot)
            .collect();
        sessions.sort_by_key(|snapshot| snapshot["updatedAt"].as_str().unwrap_or_default());
        json!({
            "sessions": sessions,
            "serverEpoch": self.epoch,
            "revision": state.revision,
        })
    }

    /// Every event from now on.
    pub fn events(&self) -> mpsc::UnboundedReceiver<Value> {
        let (sender, receiver) = mpsc::unbounded_channel();
        let mut state = self.lock();
        state.listeners.retain(|listener| !listener.is_closed());
        state.listeners.push(sender);
        receiver
    }
}
