//! The network runs on a small tokio runtime; GPUI's foreground only applies results.
//!
//! Stream items are decoded on tokio threads and handed over in batches: one batch is every
//! item that was ready at once, so a burst of streamed text costs one store update and one
//! frame, not one per item.

use std::future::Future;
use std::sync::OnceLock;

use futures_util::FutureExt as _;
use serde::de::DeserializeOwned;
use t3_client::{CallError, Client, ConnectOptions, StreamEvent, Subscription};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

pub type Batch<T> = Vec<Result<StreamEvent<T>, CallError>>;

fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("t3-net")
            .enable_all()
            .build()
            .expect("tokio runtime")
    })
}

/// Runs `future` on the network runtime; await the result from any executor.
pub fn spawn<F>(future: F) -> impl Future<Output = Option<F::Output>> + use<F>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    runtime().spawn(future).map(Result::ok)
}

/// [`Client::start`] on the network runtime.
pub fn start(options: ConnectOptions) -> Client {
    let _runtime = runtime().enter();
    Client::start(options)
}

/// Runs `future` on the network runtime until the returned handle is dropped.
pub fn spawn_task<F>(future: F) -> Pump
where
    F: Future<Output = ()> + Send + 'static,
{
    Pump(runtime().spawn(future).abort_handle())
}

/// Stops the pumping task (and so unsubscribes) when dropped.
pub struct Pump(AbortHandle);

impl Drop for Pump {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Moves a subscription onto the network runtime and forwards its events in batches.
/// The receiver closes when the stream ends.
pub fn pump<T>(mut subscription: Subscription<T>) -> (Pump, mpsc::UnboundedReceiver<Batch<T>>)
where
    T: DeserializeOwned + Send + 'static,
{
    let (tx, rx) = mpsc::unbounded_channel();
    let task = runtime().spawn(async move {
        while let Some(first) = subscription.next().await {
            let mut batch = vec![first];
            while let Some(Some(next)) = subscription.next().now_or_never() {
                batch.push(next);
            }
            if tx.send(batch).is_err() {
                return;
            }
        }
    });
    (Pump(task.abort_handle()), rx)
}
