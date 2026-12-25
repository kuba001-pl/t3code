//! Whether this machine is one that stays on (`cloud/alwaysOn.ts`): which of the last days' five
//! minute slots had a working check, kept beside the secrets because both servers reach it there.

use serde_json::{Value, json};

use crate::secrets::SecretStore;
use crate::time;

const UPTIME_HISTORY: &str = "environment-uptime";
const SLOT_MS: i64 = 5 * 60_000;
const SLOTS_PER_DAY: i64 = 288;
const HISTORY_DAYS: i64 = 3;
/// 22 of 24 hours: a portable machine rarely stays awake that long; a restart or an update fits.
const ALWAYS_ON_SLOTS_PER_DAY: usize = 264;

#[derive(Debug, Clone, PartialEq, Eq)]
struct History {
    /// The first slot measured. Days before it are unknown, not offline.
    since: i64,
    slots: Vec<i64>,
}

impl History {
    fn parse(bytes: &[u8]) -> Option<Self> {
        let history: Value = serde_json::from_slice(bytes).ok()?;
        let slots = history["slots"].as_array()?;
        Some(Self {
            since: history["since"].as_i64()?,
            slots: slots.iter().map(Value::as_i64).collect::<Option<_>>()?,
        })
    }

    fn read(secrets: &SecretStore) -> std::io::Result<Option<Self>> {
        let bytes = secrets.get(UPTIME_HISTORY)?;
        Ok(bytes.and_then(|bytes| Self::parse(&bytes)))
    }

    /// The history with `now` answered, or `None` when it already is.
    fn record(history: Option<&Self>, now_ms: i64) -> Option<Self> {
        let slot = now_ms.div_euclid(SLOT_MS);
        if history.is_some_and(|history| history.slots.last() == Some(&slot)) {
            return None;
        }
        let oldest = slot - SLOTS_PER_DAY * HISTORY_DAYS;
        // A slot after this one comes from a clock that moved back.
        let kept = history.map_or(&[][..], |history| &history.slots);
        let kept = kept.iter().filter(|kept| (oldest..slot).contains(*kept));
        Some(Self {
            since: history.map_or(slot, |history| history.since.min(slot)),
            slots: kept.copied().chain([slot]).collect(),
        })
    }

    /// Two of the last three days decide, so one day of maintenance changes nothing. The current
    /// slot does not count, as its check may still come.
    fn classify(&self, now_ms: i64) -> Option<bool> {
        let end = now_ms.div_euclid(SLOT_MS);
        let (mut on, mut off) = (0, 0);
        for day in 1..=HISTORY_DAYS {
            let from = end - SLOTS_PER_DAY * day;
            if from < self.since {
                break;
            }
            let hours = from..from + SLOTS_PER_DAY;
            let answered = self.slots.iter().filter(|slot| hours.contains(*slot));
            if answered.count() >= ALWAYS_ON_SLOTS_PER_DAY {
                on += 1;
            } else {
                off += 1;
            }
        }
        match (on, off) {
            (2.., _) => Some(true),
            (_, 2..) => Some(false),
            _ => None,
        }
    }
}

/// `saveUptime`: this machine answered now. A failed write loses one slot; writing after a failed
/// read would lose the saved days.
pub fn save(secrets: &SecretStore) {
    let saved = History::read(secrets).and_then(|history| {
        match History::record(history.as_ref(), time::now_ms()) {
            None => Ok(()),
            Some(next) => {
                let encoded = json!({"since": next.since, "slots": next.slots});
                secrets.set(UPTIME_HISTORY, encoded.to_string().as_bytes())
            }
        }
    });
    if let Err(error) = saved {
        eprintln!("Could not save this machine's uptime: {error}");
    }
}

/// `readAlwaysOn`: `None` until two full days have been measured.
pub fn read(secrets: &SecretStore) -> Option<bool> {
    History::read(secrets)
        .ok()
        .flatten()?
        .classify(time::now_ms())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_of_three_days_decide() {
        let day = SLOTS_PER_DAY;
        let history = |slots: Vec<i64>| History { since: 0, slots };
        let now = 3 * day * SLOT_MS;
        assert_eq!(history((0..3 * day).collect()).classify(now), Some(true));
        assert_eq!(history((day..3 * day).collect()).classify(now), Some(true));
        assert_eq!(
            history((2 * day..3 * day).collect()).classify(now),
            Some(false)
        );
        let young = History {
            since: 2 * day - 1,
            slots: Vec::new(),
        };
        assert_eq!(young.classify(now), None);

        let next = History::record(Some(&history(vec![0, 5, 9_999])), day * 3 * SLOT_MS + 1);
        assert_eq!(next.unwrap().slots, [0, 5, 3 * day]);
    }
}
