//! `WorktreeSetupTracker` (`apps/server/src/project/WorktreeSetupTracker.ts`): the latest setup
//! snapshot per thread while a worktree thread's folder is prepared. Launch code publishes
//! snapshots and registers a cancel hook; clients follow them with `subscribeWorktreeSetup`.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use serde_json::Value;
use tokio::sync::{broadcast, mpsc};

type CancelHook = Box<dyn FnOnce() + Send>;
type Shared = (Mutex<Tracker>, broadcast::Sender<(String, Value)>);

#[derive(Default)]
struct Tracker {
    latest: HashMap<String, Value>,
    cancels: HashMap<String, CancelHook>,
}

fn tracker() -> &'static Shared {
    static TRACKER: OnceLock<Shared> = OnceLock::new();
    TRACKER.get_or_init(|| (Mutex::default(), broadcast::channel(256).0))
}

fn lock() -> std::sync::MutexGuard<'static, Tracker> {
    tracker()
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Publishes a thread's setup snapshot (`WorktreeSetupSnapshot`), with an optional cancel hook
/// while it runs.
pub fn publish(thread_id: &str, snapshot: Value, cancel: Option<CancelHook>) {
    let running = snapshot["phase"] == "running";
    {
        let mut state = lock();
        state.latest.insert(thread_id.to_owned(), snapshot.clone());
        if let Some(cancel) = cancel {
            state.cancels.insert(thread_id.to_owned(), cancel);
        } else if !running {
            state.cancels.remove(thread_id);
        }
    }
    let _ = tracker().1.send((thread_id.to_owned(), snapshot));
}

/// `worktreeSetup.cancel`: whether a running setup was cancelled.
pub fn cancel(thread_id: &str) -> bool {
    let hook = lock().cancels.remove(thread_id);
    match hook {
        Some(hook) => {
            hook();
            true
        }
        None => false,
    }
}

/// `subscribeWorktreeSetup`: the current snapshot (or null), then each one published.
pub fn subscribe(thread_id: &str) -> mpsc::Receiver<Vec<Value>> {
    let mut updates = tracker().1.subscribe();
    let current = lock().latest.get(thread_id).cloned().unwrap_or(Value::Null);
    let (tx, rx) = mpsc::channel(16);
    let _ = tx.try_send(vec![current]);
    let thread_id = thread_id.to_owned();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = tx.closed() => break,
                update = updates.recv() => match update {
                    Ok((id, snapshot)) if id == thread_id => {
                        if tx.send(vec![snapshot]).await.is_err() {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let latest = lock().latest.get(&thread_id).cloned().unwrap_or(Value::Null);
                        if tx.send(vec![latest]).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
            }
        }
    });
    rx
}
