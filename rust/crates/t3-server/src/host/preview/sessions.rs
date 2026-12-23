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

/// `PreviewSessionSnapshot`'s fields, in the order they are sent.
const SNAPSHOT_KEYS: [&str; 15] = [
    "threadId",
    "tabId",
    "navStatus",
    "canGoBack",
    "canGoForward",
    "viewport",
    "colorScheme",
    "zoomFactor",
    "profileId",
    "runtime",
    "headless",
    "automationOwner",
    "reveal",
    "revealRequest",
    "openerTabId",
];

const EVENT_KEYS: [&str; 7] = [
    "threadId",
    "tabId",
    "createdAt",
    "serverEpoch",
    "revision",
    "type",
    "snapshot",
];

/// Puts an object's `keys` first and in this order, as a struct schema encodes them.
pub(crate) fn in_schema_order(value: &mut Value, keys: &[&str]) {
    let Some(fields) = value.as_object_mut() else {
        return;
    };
    let mut rest = std::mem::take(fields);
    for key in keys {
        if let Some(value) = rest.shift_remove(*key) {
            fields.insert((*key).to_owned(), value);
        }
    }
    fields.extend(rest);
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

    pub fn message(&self) -> String {
        match self {
            Self::Unknown { thread_id, tab_id } => {
                format!("Unknown preview session: thread={thread_id}, tab={tab_id}")
            }
            Self::ControlRequired { .. } => {
                "Take control of the server browser and use its viewer controls.".to_owned()
            }
            Self::InvalidUrl(error) => error.message(),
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

pub fn base36(mut number: u64) -> String {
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
        in_schema_order(&mut event, &EVENT_KEYS);
        self.listeners
            .retain(|listener| listener.send(event.clone()).is_ok());
    }
}

impl Previews {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("preview tabs")
    }

    pub fn open(&self, input: &Value) -> Result<Value, PreviewError> {
        self.open_with(input, |_| {})
    }

    /// `before` runs before anyone hears of the tab, so they find what it keeps under the tab's id.
    pub fn open_with(
        &self,
        input: &Value,
        before: impl FnOnce(&Value),
    ) -> Result<Value, PreviewError> {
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
            "automationOwner",
            "reveal",
            "openerTabId",
        ] {
            if let Some(value) = input.get(key) {
                snapshot[key] = value.clone();
            }
        }
        snapshot["updatedAt"] = json!(now_iso());
        in_schema_order(&mut snapshot, &SNAPSHOT_KEYS);
        before(&snapshot);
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
        in_schema_order(&mut next, &SNAPSHOT_KEYS);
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

    /// `by_server` when the browser of this server reports on its own tab.
    pub fn report_status(&self, input: &Value, by_server: bool) -> Result<(), PreviewError> {
        self.change(input, |snapshot| {
            if snapshot["runtime"] == "server" && !by_server {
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

    /// Records that a server tab runs without a window. It stays that way until it closes.
    pub fn mark_headless(&self, tab: &Value) {
        let known = self.find(tab);
        if known.is_none_or(|snapshot| snapshot["headless"] == true) {
            return;
        }
        let _ = self.change(tab, |snapshot| {
            snapshot["headless"] = json!(true);
            Ok(json!({"type": "resized"}))
        });
    }

    pub fn request_reveal(&self, tab: &Value, force: bool) -> Result<(), PreviewError> {
        self.change(tab, |snapshot| {
            snapshot["reveal"] = json!(true);
            snapshot["revealRequest"] =
                json!({"id": uuid::Uuid::new_v4().to_string(), "force": force});
            Ok(json!({"type": "navigated"}))
        })?;
        Ok(())
    }

    pub fn find(&self, tab: &Value) -> Option<Value> {
        let key = (
            tab["threadId"].as_str()?.to_owned(),
            tab["tabId"].as_str()?.to_owned(),
        );
        self.lock().sessions.get(&key).cloned()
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

    /// The tabs a close of one tab, or of the whole thread, is about.
    pub fn targets(&self, thread_id: &str, tab_id: Option<&str>) -> Vec<String> {
        self.lock()
            .sessions
            .keys()
            .filter(|(thread, tab)| thread == thread_id && tab_id.is_none_or(|id| id == tab))
            .map(|(_, tab)| tab.clone())
            .collect()
    }

    /// Closes tabs of one thread. `ServerBrowser::close_tabs` ends what runs in them first.
    pub fn close(&self, thread_id: &str, tabs: &[String]) {
        let mut state = self.lock();
        let created_at = now_iso();
        for tab in tabs {
            let target = (thread_id.to_owned(), tab.clone());
            if state.sessions.shift_remove(&target).is_none() {
                continue;
            }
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
