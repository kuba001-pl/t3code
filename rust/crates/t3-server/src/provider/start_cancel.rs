//! Interrupting a run while its provider start is still opening a session or loading a thread
//! (Node interrupts the start fiber). A start is cancellable until it commits, which it does
//! right before the running transition; after that the interrupt reaches the provider turn.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;

struct Start {
    thread_id: String,
    committed: bool,
    cancelled: bool,
    notify: Arc<Notify>,
}

#[derive(Default)]
pub struct Starts(Mutex<HashMap<String, Start>>);

impl Starts {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Start>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Registers a start; the returned notify fires when an interrupt cancels it.
    pub fn begin(&self, run_id: &str, thread_id: &str) -> Arc<Notify> {
        let notify = Arc::new(Notify::new());
        self.lock().insert(
            run_id.to_owned(),
            Start {
                thread_id: thread_id.to_owned(),
                committed: false,
                cancelled: false,
                notify: notify.clone(),
            },
        );
        notify
    }

    /// A run of the thread is being started: its provider has not taken the prompt yet.
    pub fn is_starting(&self, thread_id: &str) -> bool {
        self.lock()
            .values()
            .any(|start| start.thread_id == thread_id)
    }

    pub fn end(&self, run_id: &str) {
        self.lock().remove(run_id);
    }

    /// The start passes the point an interrupt can still undo; false once one did.
    pub fn commit(&self, run_id: &str) -> bool {
        match self.lock().get_mut(run_id) {
            Some(start) if start.cancelled => false,
            Some(start) => {
                start.committed = true;
                true
            }
            None => true,
        }
    }

    /// Cancels the run's start if it has not committed yet.
    pub fn cancel(&self, run_id: &str) -> bool {
        match self.lock().get_mut(run_id) {
            Some(start) if !start.committed => {
                start.cancelled = true;
                start.notify.notify_one();
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_interrupt_only_undoes_an_uncommitted_start() {
        let starts = Starts::default();
        starts.begin("r1", "t");
        assert!(starts.cancel("r1"));
        assert!(!starts.commit("r1"));
        starts.begin("r2", "t");
        assert!(starts.commit("r2"));
        assert!(!starts.cancel("r2"));
        assert!(!starts.cancel("unknown"));
    }
}
