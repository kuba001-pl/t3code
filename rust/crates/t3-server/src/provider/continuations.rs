//! `ProviderContinuationRequests`: runs an adapter asks for when its agent starts work on its own
//! (a wake after background work), dispatched by the orchestrator as they arrive.

use serde_json::{Value, json};
use tokio::sync::mpsc;

pub struct Continuations {
    tx: mpsc::UnboundedSender<Value>,
    rx: std::sync::Mutex<Option<mpsc::UnboundedReceiver<Value>>>,
}

impl Default for Continuations {
    fn default() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            tx,
            rx: std::sync::Mutex::new(Some(rx)),
        }
    }
}

impl Continuations {
    /// Queues a `message.dispatch` command for the orchestrator.
    pub fn offer(&self, command: Value) {
        let _ = self.tx.send(command);
    }

    /// The queue's one consumer, taken once by the orchestrator.
    pub fn take_receiver(&self) -> Option<mpsc::UnboundedReceiver<Value>> {
        self.rx.lock().ok()?.take()
    }
}

/// `ProviderContinuationService.dispatchContinuation`'s command: a queued agent message on the
/// thread. Buffered wakes are `provider`-created; a wake whose text is the whole message
/// (`delivery: "message_text"`) is `server`-created.
pub fn dispatch_command(
    thread_id: &str,
    text: &str,
    notification: Value,
    creation_source: &str,
) -> Value {
    let message_id = format!(
        "message:thread:{}:ordinal:1:{}",
        crate::orchestration::ids::enc(thread_id),
        crate::orchestration::ids::uuid()
    );
    json!({
        "type": "message.dispatch",
        "commandId": format!("provider-continuation:{message_id}"),
        "threadId": thread_id,
        "messageId": message_id,
        "text": text,
        "notification": notification,
        "attachments": [],
        "dispatchMode": {"type": "queue_after_active"},
        "createdBy": "agent",
        "creationSource": creation_source,
    })
}
