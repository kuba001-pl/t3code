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
        self.holds_at(Instant::now(), heard, ends_with_session)
    }

    fn holds_at(&mut self, now: Instant, heard: Instant, ends_with_session: bool) -> bool {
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

    #[test]
    fn silent_work_keeps_a_session_for_four_hours() {
        let second = Duration::from_secs(1);
        let start = Instant::now();
        let mut pin = Pin::default();
        assert!(pin.holds_at(start, start, false));
        assert!(pin.holds_at(start + MAX_PIN - second, start, false));
        // A word from the provider restarts the time.
        let heard = start + MAX_PIN - second;
        let again = heard + second * 2;
        assert!(pin.holds_at(again, heard, false));
        assert!(pin.holds_at(again + MAX_PIN, heard, true));
        assert!(!pin.holds_at(again + MAX_PIN, heard, false));
    }
}
