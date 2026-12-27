//! UTC timestamps in the one format the TS server writes everywhere: JS `toISOString()`,
//! `YYYY-MM-DDTHH:mm:ss.sssZ`.

use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ms() -> i64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock is after 1970");
    i64::try_from(elapsed.as_millis()).expect("epoch millis fit in i64")
}

pub fn now_iso() -> String {
    format_iso(now_ms())
}

/// Formats epoch milliseconds like JS `Date.prototype.toISOString`.
pub fn format_iso(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let ms_of_day = ms.rem_euclid(86_400_000);
    let (year, month, day) = civil_from_days(days);
    let (h, rem) = (ms_of_day / 3_600_000, ms_of_day % 3_600_000);
    let (m, rem) = (rem / 60_000, rem % 60_000);
    let (s, millis) = (rem / 1000, rem % 1000);
    format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}.{millis:03}Z")
}

/// Parses an ISO-8601 UTC timestamp (`Z` or `±HH:MM`, optional fraction) to epoch millis.
pub fn parse_iso(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    let num = |range: std::ops::Range<usize>| -> Option<i64> {
        let part = text.get(range)?;
        part.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| part.parse().ok())?
    };
    if bytes.len() < 19 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' {
        return None;
    }
    let (year, month, day) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hour, minute, second) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let mut index = 19;
    let mut millis = 0;
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        let start = index;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        let fraction = text.get(start..index)?;
        let padded: String = fraction.chars().chain("000".chars()).take(3).collect();
        millis = padded.parse().ok()?;
    }
    let offset_minutes = match text.get(index..)? {
        "Z" | "z" => 0,
        rest if rest.len() == 6 && (rest.starts_with('+') || rest.starts_with('-')) => {
            let sign = if rest.starts_with('-') { -1 } else { 1 };
            sign * (num(index + 1..index + 3)? * 60 + num(index + 4..index + 6)?)
        }
        _ => return None,
    };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(
        days * 86_400_000 + hour * 3_600_000 + minute * 60_000 + second * 1000 + millis
            - offset_minutes * 60_000,
    )
}

/// `DateTime.make(text)` for what old databases hold beside ISO timestamps: a day, or a time
/// without a zone, which counts as UTC.
pub fn parse_date(text: &str) -> Option<i64> {
    parse_iso(text)
        .or_else(|| parse_iso(&format!("{text}T00:00:00Z")))
        .or_else(|| parse_iso(&format!("{}Z", text.replacen(' ', "T", 1))))
}

/// Re-encodes a `DateTimeUtc` value the way Effect does on the wire; anything unparsable passes
/// through unchanged.
pub fn normalize_iso(text: &str) -> String {
    parse_iso(text).map_or_else(|| text.to_owned(), format_iso)
}

// Howard Hinnant's civil calendar algorithms.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year.rem_euclid(400);
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_js_iso_strings() {
        for text in [
            "1970-01-01T00:00:00.000Z",
            "2026-12-12T13:00:12.654Z",
            "2000-02-29T23:59:59.999Z",
        ] {
            assert_eq!(format_iso(parse_iso(text).unwrap()), text);
        }
        assert_eq!(
            normalize_iso("2026-12-12T13:00:12Z"),
            "2026-12-12T13:00:12.000Z"
        );
        assert_eq!(
            normalize_iso("2026-12-12T14:00:12.5+01:00"),
            "2026-12-12T13:00:12.500Z"
        );
        assert_eq!(normalize_iso("not a date"), "not a date");
    }
}
