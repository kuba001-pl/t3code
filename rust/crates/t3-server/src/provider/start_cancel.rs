//! A run whose provider start is still opening a session or loading a thread can be abandoned
//! (Node interrupts the start's effect) until it commits, right before the running transition;
//! after that Stop reaches the provider turn.

use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Default)]
struct Start {
    committed: bool,
    cancelled: bool,
}

#[derive(Default)]
pub struct Starts(Mutex<HashMap<String, Start>>);

impl Starts {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Start>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn begin(&self, run_id: &str) {
        self.lock().insert(run_id.to_owned(), Start::default());
    }

    pub fn end(&self, run_id: &str) {
        self.lock().remove(run_id);
    }

    /// The start passes the point it can still be undone at; false once it was abandoned.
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

    /// Abandons the run's start if it has not committed yet.
    pub fn cancel(&self, run_id: &str) -> bool {
        match self.lock().get_mut(run_id) {
            Some(start) if !start.committed => {
                start.cancelled = true;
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
    fn only_an_uncommitted_start_is_abandoned() {
        let starts = Starts::default();
        starts.begin("r1");
        assert!(starts.cancel("r1"));
        assert!(!starts.commit("r1"));
        starts.begin("r2");
        assert!(starts.commit("r2"));
        assert!(!starts.cancel("r2"));
        assert!(!starts.cancel("unknown"));
    }
}
