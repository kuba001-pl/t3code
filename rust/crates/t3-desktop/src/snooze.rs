//! Snooze rules from `client-runtime/state/threadSettled.ts`: which threads are snoozed, the
//! preset menu, and the wake label. Local time uses the fixed offset from `time::local_offset`.

use serde_json::Value;
use t3_client::t3_protocol::shell::{ThreadShell, ThreadStatus};

use crate::i18n::t;
use crate::time;

const DAY: i64 = 86_400;
/// `INDEFINITE_SNOOZE_UNTIL`.
pub const INDEFINITE: &str = "9999-12-31T23:59:59.000Z";

fn field<'a>(thread: &'a ThreadShell, name: &str) -> Option<&'a str> {
    thread.extra.get(name).and_then(Value::as_str)
}

pub fn snoozed_until(thread: &ThreadShell) -> Option<&str> {
    field(thread, "snoozedUntil")
}

/// `effectiveSnoozed`: a wake still ahead, and nothing raised a hand since the snooze.
pub fn effective(thread: &ThreadShell, now_ms: i64) -> bool {
    let Some(until) = snoozed_until(thread).and_then(time::parse_iso_ms) else {
        return false;
    };
    if until <= now_ms {
        return false;
    }
    let snoozed_at = field(thread, "snoozedAt").and_then(time::parse_iso_ms);
    if let Some(request) = &thread.pending_runtime_request {
        if request.kind != "user_input" {
            return false;
        }
        let asked = time::parse_iso_ms(&request.created_at);
        match (snoozed_at, asked) {
            (Some(snoozed), Some(asked)) if asked <= snoozed => {}
            _ => return false,
        }
    }
    if t3_client::status::guest_waiting(thread) {
        return false;
    }
    if matches!(thread.status, ThreadStatus::Failed) {
        let failed = field(thread, "latestRunCompletedAt")
            .and_then(time::parse_iso_ms)
            .or_else(|| time::parse_iso_ms(&thread.updated_at));
        match (snoozed_at, failed) {
            (Some(snoozed), Some(failed)) if failed <= snoozed => {}
            _ => return false,
        }
    }
    true
}

/// `threadWokeAt`: when the thread's snooze ended, by its timer or by something new.
pub fn woke_at(thread: &ThreadShell, now_ms: i64) -> Option<String> {
    let until = snoozed_until(thread)?;
    let wakes = time::parse_iso_ms(until)?;
    if effective(thread, now_ms) {
        return None;
    }
    let snoozed = field(thread, "snoozedAt").and_then(time::parse_iso_ms);
    let since = |at: &str| {
        let at = time::parse_iso_ms(at);
        at.is_some_and(|at| snoozed.is_none_or(|snoozed| at > snoozed))
    };
    let failed = matches!(thread.status, ThreadStatus::Failed)
        .then(|| field(thread, "latestRunCompletedAt"))
        .flatten()
        .filter(|at| since(at));
    let question = thread.pending_runtime_request.as_ref();
    let question = question
        .filter(|request| request.kind == "user_input")
        .map(|request| request.created_at.as_str())
        .filter(|at| since(at));
    let raised = failed.max(question).or_else(|| {
        let asks = thread.pending_runtime_request.is_some();
        (asks || t3_client::status::guest_waiting(thread)).then_some(thread.updated_at.as_str())
    });
    match raised {
        Some(at) => Some(at.to_owned()),
        None => (wakes <= now_ms).then(|| until.to_owned()),
    }
}

/// `canSnooze`: nothing waiting on the user but a question, and no turn about to start.
pub fn can_snooze(thread: &ThreadShell) -> bool {
    if thread
        .pending_runtime_request
        .as_ref()
        .is_some_and(|request| request.kind != "user_input")
    {
        return false;
    }
    // A waiting guest message would wake it at once.
    !t3_client::status::guest_waiting(thread)
        && !matches!(
            thread.status,
            ThreadStatus::Preparing | ThreadStatus::Queued | ThreadStatus::Starting
        )
}

/// `snoozeWakeLabel`: "∞", "now", "45m", "3h", "2d".
pub fn wake_label(until: &str, now_ms: i64) -> String {
    let now = || crate::i18n::meaning(0x2f6c_81d7_5732_1d23, "now").to_owned();
    let Some(wake) = time::parse_iso_ms(until) else {
        return now();
    };
    if wake >= time::parse_iso_ms(INDEFINITE).unwrap_or(i64::MAX) {
        return "∞".into();
    }
    if wake <= now_ms {
        return now();
    }
    let minutes = (wake / 60_000 - now_ms / 60_000).max(1);
    if minutes < 60 {
        meant!(0x8d96_2e28_492f_3fd6, "{minutes}m", minutes)
    } else if minutes < 24 * 60 {
        meant!(
            0x410d_2daf_a1c2_4692,
            "{hours}h",
            hours = (minutes + 59) / 60
        )
    } else {
        let days = (minutes + 24 * 60 - 1) / (24 * 60);
        meant!(0x82e0_6f1c_9780_e8ed, "{days}d", days)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Preset {
    pub id: String,
    pub label: String,
    pub when: String,
    pub until: String,
}

#[derive(Clone, Copy)]
enum Day {
    Today,
    Tomorrow,
    Weekday(i64),
}

enum Setting {
    After(i64),
    At(Day, i64, i64),
}

const WEEKDAYS: [&str; 7] = [
    "sunday",
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
];

/// `DEFAULT_SNOOZE_PRESETS`.
fn defaults() -> Vec<Setting> {
    vec![
        Setting::After(60),
        Setting::After(180),
        Setting::At(Day::Today, 18, 0),
        Setting::At(Day::Tomorrow, 9, 0),
        Setting::At(Day::Weekday(1), 9, 0),
    ]
}

fn parse_settings(value: Option<&Value>) -> Vec<Setting> {
    let Some(list) = value.and_then(Value::as_array) else {
        return defaults();
    };
    list.iter()
        .filter_map(|entry| match entry["kind"].as_str()? {
            "after" => Some(Setting::After(entry["minutes"].as_i64()?)),
            "at" => {
                let day = match entry["day"].as_str()? {
                    "today" => Day::Today,
                    "tomorrow" => Day::Tomorrow,
                    name => Day::Weekday(WEEKDAYS.iter().position(|d| *d == name)? as i64),
                };
                let (hour, minute) = entry["time"].as_str()?.split_once(':')?;
                Some(Setting::At(day, hour.parse().ok()?, minute.parse().ok()?))
            }
            _ => None,
        })
        .collect()
}

fn plural(count: i64, unit: &str) -> String {
    let one = format!("In {{n}} {unit}");
    crate::i18n::counted(count as usize, &one, &format!("{one}s"))
}

/// Seconds since the epoch, in local wall-clock time.
fn local(secs: i64) -> i64 {
    secs + time::local_offset()
}

fn weekday(local_secs: i64) -> i64 {
    // 1970-01-01 was a Thursday.
    (local_secs.div_euclid(DAY) + 4).rem_euclid(7)
}

fn short_weekday(local_secs: i64) -> &'static str {
    crate::i18n::short_weekday(weekday(local_secs) as usize)
}

/// `resolveSnoozePresets`: soonest first, one per wake minute, then Indefinitely.
pub fn presets(settings: Option<&Value>, now_ms: i64) -> Vec<Preset> {
    let now = now_ms.div_euclid(1000);
    let today = local(now).div_euclid(DAY);
    let mut presets: Vec<(i64, Preset)> = Vec::new();
    for setting in parse_settings(settings) {
        let (id, wake_ms, label, names_day) = match setting {
            Setting::After(minutes) => {
                let label = if minutes % (24 * 60) == 0 {
                    plural(minutes / (24 * 60), "day")
                } else if minutes % 60 == 0 {
                    plural(minutes / 60, "hour")
                } else {
                    plural(minutes, "minute")
                };
                (
                    format!("after:{minutes}"),
                    now_ms + minutes * 60_000,
                    label,
                    false,
                )
            }
            Setting::At(day, hour, minute) => {
                let ahead = match day {
                    Day::Today => 0,
                    Day::Tomorrow => 1,
                    Day::Weekday(index) => match (index - weekday(local(now))).rem_euclid(7) {
                        0 => 7,
                        ahead => ahead,
                    },
                };
                let wake_local = (today + ahead) * DAY + hour * 3600 + minute * 60;
                let wake_ms = (wake_local - time::local_offset()) * 1000;
                if wake_ms <= now_ms {
                    continue;
                }
                let label = match (ahead, day) {
                    (0, _) if hour < 12 => t("This morning").to_owned(),
                    (0, _) if hour < 17 => t("This afternoon").to_owned(),
                    (0, _) => t("This evening").to_owned(),
                    (1, _) => t("Tomorrow").to_owned(),
                    (_, Day::Weekday(1)) => t("Next week").to_owned(),
                    (7, Day::Weekday(index)) => [
                        t("Next Sunday"),
                        t("Next Monday"),
                        t("Next Tuesday"),
                        t("Next Wednesday"),
                        t("Next Thursday"),
                        t("Next Friday"),
                        t("Next Saturday"),
                    ][index as usize % 7]
                        .to_owned(),
                    (_, Day::Weekday(index)) => crate::i18n::weekday(index as usize).to_owned(),
                    _ => String::new(),
                };
                let names_day = !(ahead > 1 && matches!(day, Day::Weekday(1)));
                let (name, hh, mm) = match day {
                    Day::Today => ("today".to_owned(), hour, minute),
                    Day::Tomorrow => ("tomorrow".to_owned(), hour, minute),
                    Day::Weekday(index) => (WEEKDAYS[index as usize].to_owned(), hour, minute),
                };
                (
                    format!("at:{name}:{hh:02}:{mm:02}"),
                    wake_ms,
                    label,
                    names_day,
                )
            }
        };
        let until = time::iso_from_ms(wake_ms);
        // The menu formats in the app's own locale, which keeps a 24-hour clock's leading zero.
        let clock = format!("{:0>5}", time::clock(&until));
        let wake_local = local(wake_ms.div_euclid(1000));
        let when = if names_day || wake_local.div_euclid(DAY) == today {
            clock
        } else {
            format!("{} {clock}", short_weekday(wake_local))
        };
        presets.push((
            wake_ms / 60_000,
            Preset {
                id,
                label,
                when,
                until,
            },
        ));
    }
    presets.sort_by_key(|(minute, _)| *minute);
    presets.dedup_by_key(|(minute, _)| *minute);
    presets
        .into_iter()
        .map(|(_, preset)| preset)
        .chain(std::iter::once(Preset {
            id: "indefinite".into(),
            label: t("Indefinitely").into(),
            when: String::new(),
            until: INDEFINITE.into(),
        }))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_labels_round_up_like_the_web() {
        let now = time::parse_iso_ms("2026-12-15T10:00:00.000Z").unwrap();
        assert_eq!(wake_label("2026-12-15T10:45:00.000Z", now), "45m");
        assert_eq!(wake_label("2026-12-15T12:30:00.000Z", now), "3h");
        assert_eq!(wake_label("2026-12-17T10:00:00.000Z", now), "2d");
        assert_eq!(wake_label(INDEFINITE, now), "∞");
        assert_eq!(wake_label("2026-12-15T09:00:00.000Z", now), "now");
    }

    #[test]
    fn presets_are_sorted_and_end_with_indefinitely() {
        let now = time::parse_iso_ms("2026-12-15T10:00:00.000Z").unwrap();
        let presets = presets(None, now);
        assert_eq!(presets[0].label, "In 1 hour");
        assert_eq!(presets[1].label, "In 3 hours");
        assert_eq!(presets.last().unwrap().label, "Indefinitely");
        let wakes: Vec<i64> = presets
            .iter()
            .map(|p| time::parse_iso_ms(&p.until).unwrap())
            .collect();
        assert!(wakes.windows(2).all(|pair| pair[0] <= pair[1]));
    }
}
