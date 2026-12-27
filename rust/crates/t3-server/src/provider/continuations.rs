//! `ProviderContinuationRequests`: runs an adapter asks for when its agent starts work on its own
//! (a wake after background work), dispatched by the orchestrator as they arrive.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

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

/// A wake its adapter holds. The run asked for it starts only while the adapter still does
/// (`dispatchIfCurrent`).
#[derive(Default)]
pub struct Held(Arc<AtomicBool>);

struct WhileHeld(Weak<AtomicBool>);

impl Held {
    pub fn offer(&self, command: Value) -> Offer {
        Offer {
            command,
            work: Some(Arc::new(WhileHeld(Arc::downgrade(&self.0)))),
        }
    }

    /// No run will take the wake (`clearIfCurrent`).
    pub fn is_refused(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl Waiting for WhileHeld {
    async fn dispatch(
        &self,
        dispatch: BoxFuture<'_, Result<i64, CommitError>>,
    ) -> Option<Result<i64, CommitError>> {
        if self.0.strong_count() == 0 {
            return None;
        }
        Some(dispatch.await)
    }

    async fn clear(&self) {
        if let Some(refused) = self.0.upgrade() {
            refused.store(true, Ordering::SeqCst);
        }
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

/// Threads with a wake on its way, and how many.
type Coming = watch::Sender<HashMap<String, usize>>;

/// A wake that is about to be offered, or was and is not dispatched yet.
pub struct Announced {
    coming: Arc<Coming>,
    thread_id: String,
}

impl Drop for Announced {
    fn drop(&mut self) {
        self.coming.send_modify(|coming| {
            if let Some(count) = coming.get_mut(&self.thread_id) {
                *count -= 1;
                if *count == 0 {
                    coming.remove(&self.thread_id);
                }
            }
        });
    }
}

pub struct Continuations {
    tx: mpsc::UnboundedSender<(Offer, Announced)>,
    rx: std::sync::Mutex<Option<mpsc::UnboundedReceiver<(Offer, Announced)>>>,
    coming: Arc<Coming>,
}

impl Default for Continuations {
    fn default() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            tx,
            rx: std::sync::Mutex::new(Some(rx)),
            coming: Arc::new(watch::Sender::new(HashMap::new())),
        }
    }
}

impl Continuations {
    /// Queues a `message.dispatch` command for the orchestrator.
    pub fn offer(&self, offer: impl Into<Offer>) {
        let offer = offer.into();
        let announced = self.announce(offer.command["threadId"].as_str().unwrap_or_default());
        let _ = self.tx.send((offer, announced));
    }

    /// Says that the events about to be written may bring a wake: whoever reads from them that a
    /// thread's work is over waits for it ([`Self::dispatched`]).
    pub fn announce(&self, thread_id: &str) -> Announced {
        self.coming
            .send_modify(|coming| *coming.entry(thread_id.to_owned()).or_default() += 1);
        Announced {
            coming: self.coming.clone(),
            thread_id: thread_id.to_owned(),
        }
    }

    /// Waits until no wake of the thread is on its way.
    pub async fn dispatched(&self, thread_id: &str) {
        let _ = self
            .coming
            .subscribe()
            .wait_for(|coming| !coming.contains_key(thread_id))
            .await;
    }

    /// The queue's one consumer, taken once by the orchestrator.
    pub fn take_receiver(&self) -> Option<mpsc::UnboundedReceiver<(Offer, Announced)>> {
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
