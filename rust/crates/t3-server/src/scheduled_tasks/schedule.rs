//! `scheduledTasks/Schedule.ts`: when a schedule next fires. Fixed times are wall-clock times in
//! the server's own zone (`DateTime.withCurrentZoneLocal`); everything else is elapsed time.

use jiff::civil::Date;
use jiff::tz::{Disambiguation, TimeZone};
use serde_json::Value;

use crate::orchestration::str_field;

const MINUTE_MS: i64 = 60_000;
/// `MIN_SCHEDULED_TASK_INTERVAL_MS`.
pub const MIN_INTERVAL_MS: i64 = 60_000;
const MISSED_FIXED_TIME_GRACE_MS: i64 = 10 * MINUTE_MS;

/// The server's zone: the one Node's `Intl` resolves (`TZ`, else the system zone).
pub fn local_zone() -> TimeZone {
    TimeZone::system()
}

/// `DateTime.zoneToString(DateTime.zoneMakeLocal())`.
pub fn local_zone_name() -> String {
    local_zone().iana_name().unwrap_or("UTC").to_owned()
}

/// `parseTimeOfDay`: `H:MM` or `HH:MM`.
pub fn parse_time_of_day(value: &str) -> Option<(i8, i8)> {
    let (hour, minute) = value.trim().split_once(':')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(hour) || hour.len() > 2 || minute.len() != 2 || !digits(minute) {
        return None;
    }
    let (hour, minute): (i8, i8) = (hour.parse().ok()?, minute.parse().ok()?);
    let valid_hour = if hour_text_len(value) == 1 {
        hour <= 9
    } else {
        hour <= 23
    };
    (valid_hour && minute <= 59).then_some((hour, minute))
}

fn hour_text_len(value: &str) -> usize {
    value
        .trim()
        .split_once(':')
        .map_or(0, |(hour, _)| hour.len())
}

fn effective_interval_ms(every_ms: i64) -> i64 {
    every_ms.max(MIN_INTERVAL_MS)
}

/// Epoch millis of an ISO date and time with an offset, seconds optional (`DateTime.make`).
pub fn parse_instant(text: &str) -> Option<i64> {
    let text = text.trim();
    if let Some(ms) = crate::time::parse_iso(text) {
        return Some(ms);
    }
    // `YYYY-MM-DDTHH:MM` followed by an offset: add the seconds the strict parser needs.
    let (head, tail) = text.split_at_checked(16)?;
    if head.as_bytes().get(13) != Some(&b':') {
        return None;
    }
    crate::time::parse_iso(&format!("{head}:00{tail}"))
}

/// `isIsoWithOffset` (the `once` schedule's `runAt` filter).
pub fn is_iso_with_offset(value: &str) -> bool {
    let re = regex::Regex::new(
        r"^(\d{4})-(\d{2})-(\d{2})T([01]\d|2[0-3]):[0-5]\d(:[0-5]\d(\.\d+)?)?(Z|[+-]\d{2}:\d{2})$",
    )
    .expect("valid pattern");
    let Some(captures) = re.captures(value) else {
        return false;
    };
    if parse_instant(value).is_none() {
        return false;
    }
    let number = |i: usize| captures[i].parse::<i64>().unwrap_or_default();
    let (year, month, day) = (number(1), number(2), number(3));
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    usize::try_from(month - 1)
        .ok()
        .and_then(|index| days.get(index))
        .is_some_and(|limit| (1..=*limit).contains(&day))
}

/// `nextScheduledRunAt`: the first run strictly after `from` (epoch millis), if any.
pub fn next_scheduled_run_at(schedule: &Value, from: i64) -> Option<i64> {
    match str_field(schedule, "type")? {
        "webhook" => None,
        "once" => {
            let run_at = parse_instant(str_field(schedule, "runAt")?)?;
            (run_at > from).then_some(run_at)
        }
        "interval" => {
            let every = schedule["everyMs"].as_i64()?;
            from.checked_add(effective_interval_ms(every))
        }
        "fixed_time" => {
            let (hour, minute) = parse_time_of_day(str_field(schedule, "timeOfDay")?)?;
            let weekdays: Option<Vec<i64>> = schedule["weekdays"]
                .as_array()
                .filter(|days| !days.is_empty())
                .map(|days| days.iter().filter_map(Value::as_i64).collect());
            let zone = local_zone();
            let start = jiff::Timestamp::from_millisecond(from)
                .ok()?
                .to_zoned(zone.clone());
            let day: Date = start.date();
            for offset in -1..=7 {
                let target = day.checked_add(jiff::Span::new().days(offset)).ok()?;
                let weekday = i64::from(target.weekday().to_sunday_zero_offset());
                if weekdays
                    .as_ref()
                    .is_some_and(|days| !days.contains(&weekday))
                {
                    continue;
                }
                let civil = target.at(hour, minute, 0, 0);
                let candidate = zone
                    .to_ambiguous_zoned(civil)
                    .disambiguate(Disambiguation::Compatible)
                    .ok()?
                    .timestamp()
                    .as_millisecond();
                if candidate <= from {
                    continue;
                }
                return Some(candidate);
            }
            None
        }
        _ => None,
    }
}

fn weekday_key(weekdays: &Value) -> String {
    let mut unique: Vec<i64> = weekdays
        .as_array()
        .map(|days| days.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    unique.sort_unstable();
    unique.dedup();
    if unique.is_empty() || unique.len() == 7 {
        return "daily".into();
    }
    unique
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// `isSameSchedule`.
pub fn is_same_schedule(a: &Value, b: &Value) -> bool {
    let kind = |s: &Value| str_field(s, "type").unwrap_or_default().to_owned();
    match kind(a).as_str() {
        "interval" => {
            kind(b) == "interval"
                && a["everyMs"].as_i64().map(effective_interval_ms)
                    == b["everyMs"].as_i64().map(effective_interval_ms)
        }
        "webhook" => kind(b) == "webhook",
        "once" => {
            kind(b) == "once"
                && match (
                    str_field(a, "runAt").and_then(parse_instant),
                    str_field(b, "runAt").and_then(parse_instant),
                ) {
                    (Some(x), Some(y)) => x == y,
                    _ => false,
                }
        }
        _ => {
            if kind(b) != "fixed_time" {
                return false;
            }
            let time = |s: &Value| str_field(s, "timeOfDay").and_then(parse_time_of_day);
            matches!((time(a), time(b)), (Some(x), Some(y)) if x == y)
                && weekday_key(&a["weekdays"]) == weekday_key(&b["weekdays"])
        }
    }
}

/// `isMissedFixedTimeRun`.
pub fn is_missed_fixed_time_run(schedule: &Value, due_at: i64, now: i64) -> bool {
    schedule["type"] == "fixed_time" && now - due_at > MISSED_FIXED_TIME_GRACE_MS
}

/// `currentFixedTimeSlot`: the fixed-time slot `now` is no more than the grace period past.
pub fn current_fixed_time_slot(schedule: &Value, now: i64) -> Option<i64> {
    if schedule["type"] != "fixed_time" {
        return None;
    }
    next_scheduled_run_at(schedule, now - MISSED_FIXED_TIME_GRACE_MS - 1)
        .filter(|slot| *slot <= now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn times_of_day_follow_the_pattern() {
        assert_eq!(parse_time_of_day("9:05"), Some((9, 5)));
        assert_eq!(parse_time_of_day("09:05"), Some((9, 5)));
        assert_eq!(parse_time_of_day("23:59"), Some((23, 59)));
        assert_eq!(parse_time_of_day("24:00"), None);
        assert_eq!(parse_time_of_day("9:5"), None);
    }

    #[test]
    fn intervals_never_run_more_than_once_a_minute() {
        let schedule = json!({"type": "interval", "everyMs": 1000});
        assert_eq!(next_scheduled_run_at(&schedule, 0), Some(60_000));
        assert!(is_same_schedule(
            &schedule,
            &json!({"type": "interval", "everyMs": 60_000})
        ));
    }

    #[test]
    fn once_accepts_minutes_without_seconds() {
        assert_eq!(parse_instant("1970-01-01T00:01Z"), Some(60_000));
        assert!(is_iso_with_offset("2026-02-28T10:00+01:00"));
        assert!(!is_iso_with_offset("2026-02-30T10:00Z"));
        assert!(!is_iso_with_offset("2026-02-03 10:00Z"));
    }
}
