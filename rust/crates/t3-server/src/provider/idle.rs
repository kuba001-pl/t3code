//! How long a session that runs no turn stays open (`ProviderSessionManager.releaseIfStillIdle`).

use std::time::Duration;

use tokio::time::Instant;

/// `NO_RESUME_IDLE_TIMEOUT_MS`: closing a session its provider cannot resume loses its context.
pub(super) const NO_RESUME_TIMEOUT: Duration = Duration::from_mins(30);
/// `DEFAULT_MAX_IDLE_PIN_MS`.
const MAX_PIN: Duration = Duration::from_hours(4);

/// Work that outlives its session keeps it open only so long after the provider's last word.
#[derive(Default)]
pub(super) struct Pin(Option<Instant>);

impl Pin {
    /// Whether the work still keeps the session. `ends_with_session` work always does, but the
    /// time it took counts.
    pub fn holds(&mut self, heard: Instant, ends_with_session: bool) -> bool {
        let now = Instant::now();
        let since = *self.0.get_or_insert(now);
        if since < heard {
            self.0 = Some(now);
            return true;
        }
        ends_with_session || now.duration_since(since) < MAX_PIN
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn silent_work_keeps_a_session_for_four_hours() {
        let mut pin = Pin::default();
        let mut heard = Instant::now();
        assert!(pin.holds(heard, false));
        tokio::time::advance(MAX_PIN - Duration::from_secs(1)).await;
        assert!(pin.holds(heard, false));
        // A word from the provider restarts the time.
        heard = Instant::now();
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(pin.holds(heard, false));
        tokio::time::advance(MAX_PIN).await;
        assert!(pin.holds(heard, true));
        assert!(!pin.holds(heard, false));
    }
}
