//! `ProviderContinuationRequests`: runs an adapter asks for when its agent starts work on its own
//! (a wake after background work), dispatched by the orchestrator as they arrive.

use serde_json::Value;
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
