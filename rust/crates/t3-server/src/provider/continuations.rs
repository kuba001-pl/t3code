//! `ProviderContinuationRequests`: runs an adapter asks for when its agent starts work on its own
//! (a wake after background work), dispatched by the orchestrator as they arrive.

use std::sync::Arc;

use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::orchestration::engine::CommitError;

/// The work a run was asked for, in the adapter that holds it.
#[async_trait::async_trait]
pub trait Waiting: Send + Sync {
    /// `dispatchIfCurrent`: dispatches unless the work is gone, which it cannot be meanwhile.
    async fn dispatch(
        &self,
        dispatch: BoxFuture<'_, Result<i64, CommitError>>,
    ) -> Option<Result<i64, CommitError>>;

    /// `clearIfCurrent`: no run will take the work.
    async fn clear(&self);

    /// `onRunEndedWithoutStarting`: a queued run that is cancelled lets go of the work too.
    fn clears_unstarted(&self) -> bool {
        false
    }
}

/// A run to dispatch, and the work it is for when that can go away first.
pub struct Offer {
    pub command: Value,
    pub work: Option<Arc<dyn Waiting>>,
}

impl From<Value> for Offer {
    fn from(command: Value) -> Self {
        Self {
            command,
            work: None,
        }
    }
}

pub struct Continuations {
    tx: mpsc::UnboundedSender<Offer>,
    rx: std::sync::Mutex<Option<mpsc::UnboundedReceiver<Offer>>>,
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
    pub fn offer(&self, offer: impl Into<Offer>) {
        let _ = self.tx.send(offer.into());
    }

    /// The queue's one consumer, taken once by the orchestrator.
    pub fn take_receiver(&self) -> Option<mpsc::UnboundedReceiver<Offer>> {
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
