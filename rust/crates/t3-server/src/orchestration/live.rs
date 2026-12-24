//! Live events after a thread stream's snapshot (`ThreadStream.ts`): a subscription is taken
//! before the snapshot is read, and anything at or before the snapshot's sequence is skipped, so
//! no commit falls between the two. They go out as `event` items, which `thread_stream` encodes
//! per subscriber.

use std::sync::Arc;

use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};

use super::engine::Published;

pub type Chunks = mpsc::UnboundedReceiver<Vec<Value>>;

/// One thread's events after `after`, as `event` items.
pub fn thread(
    mut published: broadcast::Receiver<Arc<Published>>,
    thread_id: String,
    after: i64,
) -> Chunks {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let Ok(message) = published.recv().await else {
                break;
            };
            let Published::Thread {
                thread_id: committed,
                events,
            } = message.as_ref()
            else {
                continue;
            };
            if *committed != thread_id {
                continue;
            }
            let items: Vec<Value> = events
                .iter()
                .filter(|stored| stored.sequence > after)
                .map(|stored| {
                    json!({"kind": "event", "sequence": stored.sequence, "event": wire_event(&stored.event)})
                })
                .collect();
            if !items.is_empty() && tx.send(items).is_err() {
                break;
            }
        }
    });
    rx
}

/// `projectDomainEventForWire`, plus the decoding defaults the RPC encoder fills.
fn wire_event(event: &super::sink::Event) -> Value {
    let mut wire = event.wire();
    let projected = wire_payload(event.kind, &wire["payload"]);
    if let Some(projected) = projected {
        wire["payload"] = projected;
    }
    wire
}

/// The payload of an event of `kind` as the wire carries it, when that differs from the stored one.
pub(super) fn wire_payload(kind: &str, payload: &Value) -> Option<Value> {
    match kind {
        "turn-item.updated" => Some(super::wire::project_turn_item(payload)),
        "context-handoff.updated" => Some(super::wire::project_context_handoff(payload)),
        "checkpoint.captured" => Some(super::wire::project_rewind_checkpoint(payload)),
        "provider-session.attached" | "provider-session.updated" => {
            Some(super::sink::session_row(payload))
        }
        "provider-thread.updated" => {
            let mut row = payload.clone();
            super::thread::decode_provider_thread(&mut row);
            Some(row)
        }
        _ => None,
    }
}
