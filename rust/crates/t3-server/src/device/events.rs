//! What was done to simulators through the panel, as serve-sim's event log records it.

use std::collections::VecDeque;
use std::sync::Mutex;

use serde_json::{Map, Value, json};
use tokio::sync::broadcast;

use super::lock;

const KEPT: usize = 500;
/// A touch that moves less than this fraction of the screen is a tap.
const DRAG: f64 = 0.004;

pub struct EventLog {
    entries: Mutex<(u64, VecDeque<Value>)>,
    added: broadcast::Sender<Value>,
}

impl Default for EventLog {
    fn default() -> Self {
        Self {
            entries: Mutex::new((1, VecDeque::new())),
            added: broadcast::channel(256).0,
        }
    }
}

impl EventLog {
    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.added.subscribe()
    }

    /// The newest `limit` events, of one device and after `since` when given.
    pub fn list(&self, device: Option<&str>, since: Option<f64>, limit: Option<f64>) -> Vec<Value> {
        let limit = limit.filter(|limit| limit.is_finite());
        let limit = limit.map_or(KEPT, |limit| limit.clamp(1.0, KEPT as f64) as usize);
        let entries = lock(&self.entries);
        let mut found: Vec<Value> = entries
            .1
            .iter()
            .rev()
            .filter(|event| device.is_none_or(|device| event["device"] == device))
            .filter(|event| {
                since.is_none_or(|since| event["id"].as_f64().is_some_and(|id| id > since))
            })
            .take(limit)
            .cloned()
            .collect();
        found.reverse();
        found
    }

    fn add(&self, mut event: Value) -> u64 {
        let summary: String = event["summary"]
            .as_str()
            .unwrap_or_default()
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(256)
            .collect();
        let mut entries = lock(&self.entries);
        let id = entries.0;
        entries.0 += 1;
        event["id"] = json!(id);
        event["timestamp"] = json!(crate::time::now_iso());
        event["msg"] = json!(summary);
        event["summary"] = json!(summary);
        entries.1.push_back(event.clone());
        if entries.1.len() > KEPT {
            entries.1.pop_front();
        }
        drop(entries);
        drop(self.added.send(event));
        id
    }

    /// Rewrites a drag as it goes on; watchers hear of it once it ends.
    fn update(&self, id: u64, change: &Value, ended: bool) {
        let mut entries = lock(&self.entries);
        let Some(event) = entries.1.iter_mut().find(|event| event["id"] == id) else {
            return;
        };
        event["summary"] = change["summary"].clone();
        event["msg"] = change["summary"].clone();
        event["details"] = change["details"].clone();
        let event = event.clone();
        drop(entries);
        if ended {
            drop(self.added.send(event));
        }
    }
}

struct Touch {
    start: (f64, f64),
    current: (f64, f64),
    moves: u64,
    edge: Value,
    event: Option<u64>,
}

/// One input connection's part of the log.
pub struct Recorder<'a> {
    pub log: &'a EventLog,
    pub device: &'a str,
    pub screen: (u32, u32),
    touch: Option<Touch>,
}

/// A coordinate to three places, without trailing zeros.
fn place(value: f64) -> String {
    let text = format!("{value:.3}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

fn point((x, y): (f64, f64)) -> String {
    format!("{},{}", place(x), place(y))
}

/// Whether a key types a character, which the log leaves out.
fn is_character(usage: u64) -> bool {
    matches!(usage, 4..=39 | 44..=56 | 84..=87 | 89..=99)
}

fn key_name(usage: u64) -> String {
    const NAMES: [&str; 27] = [
        "PrintScreen",
        "ScrollLock",
        "Pause",
        "Insert",
        "Home",
        "PageUp",
        "Delete",
        "End",
        "PageDown",
        "ArrowRight",
        "ArrowLeft",
        "ArrowDown",
        "ArrowUp",
        "NumLock",
        "NumpadDivide",
        "NumpadMultiply",
        "NumpadSubtract",
        "NumpadAdd",
        "NumpadEnter",
        "Numpad1",
        "Numpad2",
        "Numpad3",
        "Numpad4",
        "Numpad5",
        "Numpad6",
        "Numpad7",
        "Numpad8",
    ];
    const MODIFIERS: [&str; 8] = [
        "ControlLeft",
        "ShiftLeft",
        "AltLeft",
        "MetaLeft",
        "ControlRight",
        "ShiftRight",
        "AltRight",
        "MetaRight",
    ];
    let named = |names: &[&str], from: u64| {
        let index = usize::try_from(usage.checked_sub(from)?).ok()?;
        names.get(index).map(|name| (*name).to_owned())
    };
    match usage {
        40 => Some("Enter".into()),
        41 => Some("Escape".into()),
        42 => Some("Backspace".into()),
        43 => Some("Tab".into()),
        57 => Some("CapsLock".into()),
        58..=69 => Some(format!("F{}", usage - 57)),
        224.. => named(&MODIFIERS, 224),
        _ => named(&NAMES, 70),
    }
    .unwrap_or_else(|| format!("usage {usage}"))
}

impl<'a> Recorder<'a> {
    pub fn new(log: &'a EventLog, device: &'a str) -> Self {
        Self {
            log,
            device,
            screen: (0, 0),
            touch: None,
        }
    }

    fn event(&self, kind: &str, action: &str, summary: String, details: Value) -> Value {
        json!({
            "device": self.device, "source": "hid", "kind": kind, "action": action,
            "summary": summary, "details": details,
        })
    }

    /// Records one message of the input socket.
    pub fn record(&mut self, message: &[u8]) {
        let Some((tag, payload)) = message.split_first() else {
            return;
        };
        let Ok(Value::Object(payload)) = serde_json::from_slice(payload) else {
            return;
        };
        match *tag {
            super::http::TAG_TOUCH => self.touched(&payload),
            super::http::TAG_BUTTON => {
                let Some(button) = payload.get("button").and_then(Value::as_str) else {
                    return;
                };
                let phase = payload.get("phase").and_then(Value::as_str);
                let phase = phase.unwrap_or("press");
                let summary = if phase == "press" {
                    format!("Button {button}")
                } else {
                    format!("Button {button} {phase}")
                };
                let mut details = payload.clone();
                details.insert("phase".into(), json!(phase));
                self.log
                    .add(self.event("button", button, summary, Value::Object(details)));
            }
            super::http::TAG_KEY => {
                let action = payload.get("type").and_then(Value::as_str);
                let usage = payload.get("usage").and_then(Value::as_u64);
                let (Some(action @ ("down" | "up")), Some(usage)) = (action, usage) else {
                    return;
                };
                let mut details = payload.clone();
                let name = if is_character(usage) {
                    details.remove("usage");
                    details.insert("redacted".into(), json!(true));
                    "character".to_owned()
                } else {
                    key_name(usage)
                };
                details.insert("key".into(), json!(name));
                let summary = format!("Key {action} {name}");
                self.log
                    .add(self.event("key", action, summary, Value::Object(details)));
            }
            super::http::TAG_ORIENTATION => {
                let Some(orientation) = payload.get("orientation").and_then(Value::as_str) else {
                    return;
                };
                let summary = format!("Rotate {orientation}");
                let details = Value::Object(payload.clone());
                self.log
                    .add(self.event("rotate", orientation, summary, details));
            }
            _ => {}
        }
    }

    fn touched(&mut self, payload: &Map<String, Value>) {
        let number = |key: &str| payload.get(key).and_then(Value::as_f64);
        let (Some(phase), Some(x), Some(y)) = (
            payload.get("type").and_then(Value::as_str),
            number("x"),
            number("y"),
        ) else {
            return;
        };
        let begun = || Touch {
            start: (x, y),
            current: (x, y),
            moves: 0,
            edge: Value::Null,
            event: None,
        };
        let ended = match phase {
            "begin" => {
                self.touch = Some(Touch {
                    edge: payload.get("edge").cloned().unwrap_or_default(),
                    ..begun()
                });
                return;
            }
            "move" => false,
            "end" => true,
            _ => return,
        };
        let mut touch = match self.touch.take() {
            Some(touch) => touch,
            None if ended => return,
            None => begun(),
        };
        touch.current = (x, y);
        touch.moves += u64::from(!ended);
        if let Some(edge) = payload.get("edge").filter(|edge| !edge.is_null()) {
            touch.edge = edge.clone();
        }
        let (dx, dy) = (x - touch.start.0, y - touch.start.1);
        let is_drag = touch.moves > 0 && dx.hypot(dy) > DRAG;
        if is_drag {
            let details = self.gesture(&touch, "drag", Some(if ended { "end" } else { "move" }));
            let summary = format!("Drag {} -> {}", point(touch.start), point(touch.current));
            let event = self.event("drag", "drag", summary, details);
            match touch.event {
                Some(id) => self.log.update(id, &event, ended),
                None => touch.event = Some(self.log.add(event)),
            }
        } else if ended {
            let details = self.gesture(&touch, "tap", None);
            let summary = format!("Tap {}", point((x, y)));
            self.log.add(self.event("tap", "tap", summary, details));
        }
        if !ended {
            self.touch = Some(touch);
        }
    }

    fn gesture(&self, touch: &Touch, kind: &str, phase: Option<&str>) -> Value {
        let at = |(x, y): (f64, f64)| json!({"x": x, "y": y});
        let mut details = json!({
            "type": kind,
            "start": at(touch.start),
            "current": at(touch.current),
            "moveCount": touch.moves,
        });
        if let Some(phase) = phase {
            details["phase"] = json!(phase);
        }
        if !touch.edge.is_null() {
            details["edge"] = touch.edge.clone();
        }
        let (width, height) = self.screen;
        if width > 0 && height > 0 {
            details["screen"] = json!({"width": width, "height": height});
        }
        details
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_gestures_and_hides_typed_text() {
        let log = EventLog::default();
        let mut recorder = Recorder::new(&log, "phone");
        for message in [
            "\x03{\"type\":\"begin\",\"x\":0.5,\"y\":0.25}",
            "\x03{\"type\":\"end\",\"x\":0.5,\"y\":0.25}",
            "\x03{\"type\":\"begin\",\"x\":0.5,\"y\":0.9}",
            "\x03{\"type\":\"move\",\"x\":0.5,\"y\":0.5}",
            "\x03{\"type\":\"end\",\"x\":0.5,\"y\":0.125}",
            "\x06{\"type\":\"down\",\"usage\":4}",
            "\x06{\"type\":\"down\",\"usage\":40}",
        ] {
            recorder.record(message.as_bytes());
        }
        let events = log.list(Some("phone"), None, None);
        let summaries: Vec<&str> = events
            .iter()
            .filter_map(|event| event["summary"].as_str())
            .collect();
        assert_eq!(
            summaries,
            [
                "Tap 0.5,0.25",
                "Drag 0.5,0.9 -> 0.5,0.125",
                "Key down character",
                "Key down Enter"
            ]
        );
        assert!(events[2]["details"].get("usage").is_none());
        assert_eq!(log.list(Some("phone"), Some(2.0), Some(1.0)).len(), 1);
        assert!(log.list(Some("other"), None, None).is_empty());
    }
}
