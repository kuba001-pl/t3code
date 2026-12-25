//! Relative timestamps for sidebar rows ("5m", "2h", "3d"), from the server's ISO-8601 UTC times.

use crate::i18n::t;
use crate::locale;
use std::time::{SystemTime, UNIX_EPOCH};

/// Seconds since the epoch for `YYYY-MM-DDTHH:MM:SS[.fff]Z`.
pub fn parse_iso(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() < 19 || bytes[4] != b'-' || bytes[10] != b'T' {
        return None;
    }
    let number = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second)
}

/// Howard Hinnant's `civil_from_days`: (year, month 1-12, day 1-31).
pub fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (year_of_era + era * 400 + i64::from(month <= 2), month, day)
}

/// The first weekday of the system locale's calendar week as a `Date#getDay` index (0 is
/// Sunday), like the web's `weekStartsOn` from `Intl.Locale#getWeekInfo`: CLDR's Sunday- and
/// Saturday-first regions, Monday elsewhere.
pub fn week_starts_on() -> i64 {
    static FIRST: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *FIRST.get_or_init(|| {
        let locale = locale::system();
        let tag = locale.split(['.', '@']).next().unwrap_or_default();
        let region = tag.split(['_', '-']).nth(1).unwrap_or_default();
        match region {
            "AG" | "AS" | "BD" | "BR" | "BS" | "BT" | "BW" | "BZ" | "CA" | "CN" | "CO" | "DM"
            | "DO" | "ET" | "GT" | "GU" | "HK" | "HN" | "ID" | "IL" | "IN" | "JM" | "JP" | "KE"
            | "KH" | "KR" | "LA" | "MH" | "MM" | "MO" | "MT" | "MX" | "MZ" | "NI" | "NP" | "PA"
            | "PE" | "PH" | "PK" | "PR" | "PT" | "PY" | "SA" | "SG" | "SV" | "TH" | "TT" | "TW"
            | "UM" | "US" | "VE" | "VI" | "WS" | "YE" | "ZA" | "ZW" => 0,
            "AE" | "AF" | "BH" | "DJ" | "DZ" | "EG" | "IQ" | "IR" | "JO" | "KW" | "LY" | "OM"
            | "QA" | "SD" | "SY" => 6,
            // A bare `C`/`POSIX`/`en` locale resolves to en-US in a browser.
            "" if matches!(tag, "" | "C" | "POSIX" | "en") => 0,
            _ => 1,
        }
    })
}

/// Howard Hinnant's `days_from_civil`.
pub fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Milliseconds since the epoch, keeping the fraction the server writes.
pub fn parse_iso_ms(text: &str) -> Option<i64> {
    let seconds = parse_iso(text)?;
    let millis = text
        .get(19..)
        .and_then(|rest| rest.strip_prefix('.'))
        .map(|rest| {
            let digits: String = rest
                .chars()
                .take_while(char::is_ascii_digit)
                .take(3)
                .collect();
            format!("{digits:0<3}").parse::<i64>().unwrap_or(0)
        })
        .unwrap_or(0);
    Some(seconds * 1000 + millis)
}

/// `YYYY-MM-DDTHH:MM:SS.mmmZ` (`Date.prototype.toISOString`).
pub fn iso_from_ms(ms: i64) -> String {
    let (days, day_ms) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        day_ms / 3_600_000,
        day_ms / 60_000 % 60,
        day_ms / 1000 % 60,
        day_ms % 1000
    )
}

pub fn unix_ms(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

pub fn now_ms() -> i64 {
    unix_ms(SystemTime::now())
}

/// The wait until the clock's next multiple of `every` milliseconds. Views that count on the clock
/// repaint together, in one frame.
pub fn until_next(every: i64) -> std::time::Duration {
    let wait = every - now_ms().rem_euclid(every);
    std::time::Duration::from_millis(wait as u64 + 1)
}

/// `formatDuration` (`packages/shared/src/orchestrationTimingCopy.ts`).
pub fn format_duration(seconds: f64) -> String {
    if seconds < 1. {
        return tr!("{ms}ms", ms = ((seconds * 1000.).round() as i64).max(1));
    }
    if seconds < 10. {
        let tenths = (seconds * 10.).round() / 10.;
        return meant!(0x714f_c585_94f9_60e9, "{seconds}s", seconds = tenths);
    }
    if seconds < 59.5 {
        return meant!(
            0x714f_c585_94f9_60e9,
            "{seconds}s",
            seconds = seconds.round()
        );
    }
    let total = seconds.round() as i64;
    let (hours, minutes, secs) = (total / 3600, (total % 3600) / 60, total % 60);
    if hours == 0 {
        return meant!(
            0xe52d_745d_b2bf_c09c,
            "{minutes}m {seconds}s",
            minutes,
            seconds = secs
        );
    }
    match (minutes, secs) {
        (0, 0) => meant!(0x410d_2daf_a1c2_4692, "{hours}h", hours),
        (0, _) => tr!("{hours}h {seconds}s", hours, seconds = secs),
        _ => tr!(
            "{hours}h {minutes}m {seconds}s",
            hours,
            minutes,
            seconds = secs
        ),
    }
}

/// The live "Working for" timer: whole seconds, then `format_duration` from a minute.
pub fn format_timer(elapsed_ms: i64) -> String {
    let seconds = elapsed_ms.max(0) / 1000;
    if seconds < 60 {
        meant!(0x714f_c585_94f9_60e9, "{seconds}s", seconds)
    } else {
        format_duration(seconds as f64)
    }
}

/// The local UTC offset in seconds, read once from `date +%z` (std has no time zones).
pub fn local_offset() -> i64 {
    static OFFSET: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *OFFSET.get_or_init(|| {
        let output = std::process::Command::new("date").arg("+%z").output();
        let text = output
            .ok()
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .unwrap_or_default();
        let text = text.trim();
        let sign = if text.starts_with('-') { -1 } else { 1 };
        let digits = text.trim_start_matches(['+', '-']);
        let hours = digits
            .get(0..2)
            .and_then(|h| h.parse::<i64>().ok())
            .unwrap_or(0);
        let minutes = digits
            .get(2..4)
            .and_then(|m| m.parse::<i64>().ok())
            .unwrap_or(0);
        sign * (hours * 3600 + minutes * 60)
    })
}

/// The local time zone's name ("Europe/Warsaw").
pub fn zone() -> String {
    let named = std::env::var("TZ").ok().filter(|zone| zone.contains('/'));
    let linked = || {
        let path = std::fs::read_link("/etc/localtime").ok()?;
        let path = path.to_str()?;
        path.split_once("zoneinfo/")
            .map(|(_, zone)| zone.to_owned())
    };
    named.or_else(linked).unwrap_or_else(|| "UTC".to_owned())
}

/// Whether times are on a 12-hour clock: the "Time format" setting, else the system locale. The desktop web app formats times
/// with the host's locale then, so `pl_PL` reads "9:00" and `en_US`
/// "9:00 AM". The list is CLDR's locales whose default hour cycle is `h12`.
pub fn hour12() -> bool {
    crate::prefs::hour12().unwrap_or_else(locale_hour12)
}

fn locale_hour12() -> bool {
    static HOUR12: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *HOUR12.get_or_init(|| locale_uses_12_hour(&locale::system()))
}

fn locale_uses_12_hour(locale: &str) -> bool {
    let tag = locale
        .split(['.', '@'])
        .next()
        .unwrap_or_default()
        .replace('-', "_");
    if tag.is_empty() || tag == "C" || tag == "POSIX" {
        return true;
    }
    let language = tag.split('_').next().unwrap_or_default();
    match language {
        "en" => !matches!(
            tag.as_str(),
            "en_GB" | "en_IE" | "en_DK" | "en_ZA" | "en_SG" | "en_HK" | "en_150"
        ),
        "es" => matches!(
            tag.as_str(),
            "es_US" | "es_MX" | "es_CO" | "es_PE" | "es_VE"
        ),
        "zh" => matches!(tag.as_str(), "zh_TW" | "zh_HK"),
        "ar" | "hi" | "bn" | "ur" | "ko" | "el" | "fil" | "pa" | "mr" | "ta" | "te" => true,
        _ => false,
    }
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// `dateStyle: "medium", timeStyle: "short"` in local time: "Dec 22, 2026, 5:04 PM", or
/// "22 Dec 2026, 17:04" where the day comes first.
pub fn date_time(iso: &str) -> String {
    let Some(at) = parse_iso(iso) else {
        return String::new();
    };
    let (year, month, day) = civil_from_days((at + local_offset()).div_euclid(86_400));
    let time = clock(iso);
    if let Some(date) = crate::i18n::system_medium_date(&locale::system(), (year, month, day)) {
        return date + &time;
    }
    let month = MONTHS[(month - 1) as usize];
    if locale_hour12() {
        format!("{month} {day}, {year}, {time}")
    } else {
        format!("{day} {month} {year}, {time}")
    }
}

/// "4:49 PM" or "16:49": the web app's `hour: numeric, minute: 2-digit` in local time.
pub fn clock(iso: &str) -> String {
    let Some(at) = parse_iso(iso) else {
        return String::new();
    };
    let local = (at + local_offset()).rem_euclid(86_400);
    let (hour, minute) = (local / 3600, (local % 3600) / 60);
    // `hour: "numeric"`: ICU drops the leading zero in 24-hour locales too ("9:05").
    if !hour12() {
        return format!("{hour}:{minute:02}");
    }
    let suffix = if hour < 12 { "AM" } else { "PM" };
    let hour12 = match hour % 12 {
        0 => 12,
        h => h,
    };
    format!("{hour12}:{minute:02} {suffix}")
}

/// `formatDayAwareTimestamp`: the time alone today, "yesterday at 16:49", then "12/18 16:49".
pub fn day_clock(iso: &str) -> String {
    let Some(at) = parse_iso(iso) else {
        return String::new();
    };
    let clock = clock(iso);
    let day = (at + local_offset()).div_euclid(86_400);
    let today = (now() + local_offset()).div_euclid(86_400);
    match today - day {
        ..=0 => clock,
        1 => tr!("yesterday at {time}", time = clock),
        _ => dated([day, today], &clock),
    }
}

/// `formatChatTimestampTooltip`: "16:49, 3rd January 2026" in English, and the language's own long
/// date in the others.
pub fn full(iso: &str) -> String {
    let Some(at) = parse_iso(iso) else {
        return String::new();
    };
    let date = civil_from_days((at + local_offset()).div_euclid(86_400));
    let time = clock(iso);
    if crate::i18n::language() != "en" {
        return tr!("{time}, {date}", time, date = crate::i18n::long_date(date));
    }
    let (year, month, day) = date;
    let suffix = match (day % 10, day % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    let month = crate::i18n::month_name(month);
    format!("{time}, {day}{suffix} {month} {year}")
}

/// `formatUpcomingTimestamp`: the time alone today, "tomorrow at 16:49", then "12/25 16:49".
pub fn upcoming(iso: &str) -> String {
    let Some(at) = parse_iso(iso) else {
        return String::new();
    };
    let days = [at, now()].map(|at| (at + local_offset()).div_euclid(86_400));
    match days[0] - days[1] {
        1 => tr!("tomorrow at {time}", time = clock(iso)),
        2.. => dated(days, &clock(iso)),
        _ => day_clock(iso),
    }
}

/// A day's numeric date, with its year when that is not the current one, before `clock`.
fn dated([day, today]: [i64; 2], clock: &str) -> String {
    let (year, month, date) = civil_from_days(day);
    let year = (civil_from_days(today).0 != year).then_some(year);
    format!("{} {clock}", locale::date(year, month, date))
}

/// `toLocaleDateString()` of a time in seconds, in this machine's zone or in UTC.
pub fn day_of(at: i64, local: bool) -> String {
    let offset = if local { local_offset() } else { 0 };
    let (year, month, day) = civil_from_days((at + offset).div_euclid(86_400));
    locale::word_date(year, month, day)
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

/// The web sidebar's compact age: "now", "5m", "2h", "30d".
pub fn relative(iso: &str, now: i64) -> String {
    let Some(at) = parse_iso(iso) else {
        return String::new();
    };
    let seconds = (now - at).max(0);
    match seconds {
        0..60 => crate::i18n::meaning(0xe919_52ce_5869_d80c, "now").into(),
        60..3_600 => meant!(0xa97d_902d_2ae1_5d65, "{count}m", count = seconds / 60),
        3_600..86_400 => meant!(0x0cb3_ef0a_31d3_78bd, "{count}h", count = seconds / 3_600),
        _ => meant!(0x1c5b_bc27_975d_e5fd, "{count}d", count = seconds / 86_400),
    }
}

/// The command palette's age (`formatRelativeTimeLabel`): "just now", "5m ago", "2h ago", "3d ago".
pub fn relative_ago(iso: &str, now: i64) -> String {
    let Some(at) = parse_iso(iso) else {
        return String::new();
    };
    let seconds = (now - at).max(0);
    match seconds {
        0..60 => t("just now").into(),
        60..3_600 => tr!("{count}m ago", count = seconds / 60),
        3_600..86_400 => tr!("{count}h ago", count = seconds / 3_600),
        _ => tr!("{count}d ago", count = seconds / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hour_cycle_follows_the_locale() {
        assert!(locale_uses_12_hour("en_US.UTF-8"));
        assert!(locale_uses_12_hour("C"));
        assert!(!locale_uses_12_hour("pl_PL.UTF-8"));
        assert!(!locale_uses_12_hour("en_GB.UTF-8"));
        assert!(!locale_uses_12_hour("de_DE@euro"));
    }

    #[test]
    fn parses_server_timestamps() {
        assert_eq!(parse_iso("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(parse_iso("2026-12-12T12:30:29.965Z"), Some(1_797_078_629));
        assert_eq!(parse_iso("garbage"), None);
    }

    #[test]
    fn formats_durations_like_the_web() {
        assert_eq!(format_duration(0.45), "450ms");
        assert_eq!(format_duration(5.21), "5.2s");
        assert_eq!(format_duration(5.0), "5s");
        assert_eq!(format_duration(42.4), "42s");
        assert_eq!(format_duration(78.), "1m 18s");
        assert_eq!(format_duration(3605.), "1h 5s");
        assert_eq!(format_timer(28_900), "28s");
        assert_eq!(parse_iso_ms("1970-01-01T00:00:01.250Z"), Some(1250));
    }

    #[test]
    fn formats_compact_ages() {
        let at = parse_iso("2026-12-12T12:00:00Z").unwrap();
        assert_eq!(relative("2026-12-12T12:00:00Z", at + 30), "now");
        assert_eq!(relative("2026-12-12T12:00:00Z", at + 300), "5m");
        assert_eq!(relative("2026-12-12T12:00:00Z", at + 7_200), "2h");
        assert_eq!(relative("2026-12-12T12:00:00Z", at + 3 * 86_400), "3d");
        assert_eq!(relative("2026-12-12T12:00:00Z", at + 45 * 86_400), "45d");
    }
}
