//! `ThreadLiveEventCoalescer`: a guest's live thread events, batched as the owner's subscription
//! batches them. Updates that replace a streaming entity wait up to 50 ms, and a newer update of
//! the same entity takes the older one's place at the end; any other event sends what waits,
//! then itself.

use std::collections::HashMap;
use std::time::Duration;

use serde_json::Value;

pub const WINDOW: Duration = Duration::from_millis(50);
const MAX_PENDING_UPDATES: usize = 512;

/// `coalescibleUpdateKey`.
fn update_key(item: &Value) -> Option<String> {
    let event = &item["event"];
    let kind = event["type"].as_str().unwrap_or_default();
    let prefix = format!(
        "{}\u{0}{}\u{0}{kind}",
        event["threadId"].as_str().unwrap_or_default(),
        event["runId"].as_str().unwrap_or_default()
    );
    let payload = &event["payload"];
    let id = payload["id"].as_str().unwrap_or_default();
    if kind == "message.updated" {
        return (payload["role"] == "assistant" && payload["streaming"] == true)
            .then(|| format!("{prefix}\u{0}{id}"));
    }
    if kind != "turn-item.updated" || payload["status"] != "running" {
        return None;
    }
    let item_type = payload["type"].as_str().unwrap_or_default();
    match item_type {
        "assistant_message" | "reasoning" if payload["streaming"] != true => return None,
        "assistant_message" | "reasoning" | "command_execution" | "file_change" | "file_search"
        | "web_search" | "dynamic_tool" => {}
        _ => return None,
    }
    Some(format!("{prefix}\u{0}{item_type}\u{0}{id}"))
}

#[derive(Default)]
pub struct Coalescer {
    pending: Vec<Option<Value>>,
    held: usize,
    latest: HashMap<String, usize>,
    keys: HashMap<String, String>,
}

pub enum Offer {
    /// Held; `true` when it opened a new window.
    Held(bool),
    Flush(Vec<Value>),
}

impl Coalescer {
    pub fn offer(&mut self, item: Value) -> Offer {
        let Some(key) = update_key(&item) else {
            self.pending.push(Some(item));
            return Offer::Flush(self.take());
        };
        let starts = self.held == 0;
        let kind = item["event"]["type"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if self.keys.get(&kind).is_some_and(|pending| *pending != key) {
            self.latest.clear();
        }
        self.keys.insert(kind, key.clone());
        if let Some(previous) = self.latest.get(&key).copied() {
            self.pending[previous] = None;
            self.held -= 1;
        }
        self.pending.push(Some(item));
        self.held += 1;
        self.latest.insert(key, self.pending.len() - 1);
        if self.held >= MAX_PENDING_UPDATES {
            return Offer::Flush(self.take());
        }
        Offer::Held(starts)
    }

    /// Everything held, in order.
    pub fn take(&mut self) -> Vec<Value> {
        self.latest.clear();
        self.keys.clear();
        self.held = 0;
        self.pending.drain(..).flatten().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn update(id: &str, text: &str) -> Value {
        json!({"kind": "event", "event": {"type": "turn-item.updated", "threadId": "t", "runId": "r",
            "payload": {"id": id, "type": "assistant_message", "status": "running", "streaming": true, "text": text}}})
    }

    #[test]
    fn newer_updates_replace_older_ones_until_another_event_flushes() {
        let mut coalescer = Coalescer::default();
        assert!(matches!(
            coalescer.offer(update("a", "1")),
            Offer::Held(true)
        ));
        assert!(matches!(
            coalescer.offer(update("a", "12")),
            Offer::Held(false)
        ));
        // Another entity of the same family keeps both, so order between them holds.
        assert!(matches!(
            coalescer.offer(update("b", "x")),
            Offer::Held(false)
        ));
        assert!(matches!(
            coalescer.offer(update("a", "123")),
            Offer::Held(false)
        ));
        let Offer::Flush(items) =
            coalescer.offer(json!({"kind": "event", "event": {"type": "run.updated"}}))
        else {
            panic!("a run update flushes");
        };
        let texts: Vec<_> = items
            .iter()
            .map(|i| i["event"]["payload"]["text"].clone())
            .collect();
        assert_eq!(texts, [json!("12"), json!("x"), json!("123"), Value::Null]);
    }
}
