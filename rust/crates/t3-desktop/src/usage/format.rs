//! Figures and dates of the Usage page (`usageFormat.ts`).

use crate::time::{self, MONTHS};

/// `Intl.NumberFormat("en-US")` for whole numbers.
pub fn count(value: f64) -> String {
    let value = value.round() as i64;
    let digits = value.abs().to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    if value < 0 { format!("-{out}") } else { out }
}

/// `formatUsd`: en-US currency with two decimals.
pub fn usd(value: f64) -> String {
    let cents = (value.abs() * 100.).round() as i64;
    let sign = if value < 0. && cents > 0 { "-" } else { "" };
    format!("{sign}${}.{:02}", count((cents / 100) as f64), cents % 100)
}

/// Three figures at most: "1.25", "12.5", "125".
fn trim(value: f64) -> String {
    let digits = match value.abs() {
        100.0.. => 0,
        10.0.. => 1,
        _ => 2,
    };
    let fixed = format!("{value:.digits$}");
    match fixed.split_once('.') {
        Some((whole, decimals)) if decimals.bytes().all(|digit| digit == b'0') => whole.to_owned(),
        _ => fixed,
    }
}

/// `formatTokens`: 999, 1.25K, 12.5M.
pub fn tokens(value: f64) -> String {
    if value.round().abs() < 1e3 {
        return count(value);
    }
    let (mut scaled, mut unit) = (value / 1e3, 0);
    // The unit is chosen after rounding, so 999,999 reads 1M rather than 1000K.
    while trim(scaled).parse::<f64>().unwrap_or_default().abs() >= 1e3 && unit < 3 {
        scaled /= 1e3;
        unit += 1;
    }
    format!("{}{}", trim(scaled), ["K", "M", "B", "T"][unit])
}

/// `formatPercent`: a share never rounds to nothing or to the whole.
pub fn percent(share: f64) -> String {
    let percent = share * 100.;
    if percent > 0. && percent < 0.1 {
        return "<0.1%".into();
    }
    if percent < 100. && percent > 99.9 {
        return ">99.9%".into();
    }
    format!("{percent:.1}%")
}

/// `formatDayShort`: "Dec 4".
pub fn day(key: &str) -> String {
    let mut parts = key.split('-').filter_map(|part| part.parse::<usize>().ok());
    let (_, month, day) = (parts.next(), parts.next(), parts.next());
    match (month, day) {
        (Some(month @ 1..=12), Some(day)) => format!("{} {day}", MONTHS[month - 1]),
        _ => key.to_owned(),
    }
}

/// `makeWindow`'s day `offset` days from today, as `YYYY-MM-DD`.
pub fn local_day(offset: i64) -> String {
    let local = time::now() + time::local_offset();
    let (year, month, day) = time::civil_from_days(local.div_euclid(86_400) + offset);
    format!("{year:04}-{month:02}-{day:02}")
}

/// `enumerateDays`: the days from `since` to `until`.
pub fn days(since: &str, until: &str) -> Vec<String> {
    let number = |key: &str| {
        let mut parts = key.split('-').filter_map(|part| part.parse::<i64>().ok());
        let (year, month, day) = (parts.next()?, parts.next()?, parts.next()?);
        Some(time::days_from_civil(year, month, day))
    };
    let (Some(since), Some(until)) = (number(since), number(until)) else {
        return Vec::new();
    };
    (since..=until)
        .map(|day| {
            let (year, month, day) = time::civil_from_days(day);
            format!("{year:04}-{month:02}-{day:02}")
        })
        .collect()
}

/// The local day and hour of an instant.
fn local(iso: &str) -> Option<(i64, i64)> {
    let at = time::parse_iso(iso)? + time::local_offset();
    Some((at.div_euclid(86_400), at.rem_euclid(86_400) / 3600))
}

fn hour_of(hour: i64) -> String {
    if !time::hour12() {
        return format!("{hour:02}:00");
    }
    let twelve = if hour % 12 == 0 { 12 } else { hour % 12 };
    format!("{twelve} {}", if hour < 12 { "AM" } else { "PM" })
}

/// `formatHourShort`: "3 PM" or "15:00".
pub fn hour(iso: &str) -> String {
    local(iso).map_or_else(|| iso.to_owned(), |(_, hour)| hour_of(hour))
}

/// `formatDateTimeShort`: "Dec 4, 3 PM".
pub fn date_hour(iso: &str) -> String {
    let Some((days, hour)) = local(iso) else {
        return iso.to_owned();
    };
    let (_, month, day) = time::civil_from_days(days);
    format!("{} {day}, {}", MONTHS[month as usize - 1], hour_of(hour))
}

/// `formatRelativeHourShort`: "3 PM today", "3 PM yesterday".
pub fn relative_hour(iso: &str, to: &str) -> String {
    let (Some((day, hour)), Some((today, _))) = (local(iso), local(to)) else {
        return date_hour(iso);
    };
    match today - day {
        0 => format!("{} today", hour_of(hour)),
        1 => format!("{} yesterday", hour_of(hour)),
        _ => date_hour(iso),
    }
}

/// `breakdownHourLabel`: the window's first and last hour carry their date when both read alike.
pub fn breakdown_hour(iso: &str, hours: &[String]) -> String {
    match hours {
        [first, .., last] if hour(first) == hour(last) && (iso == first || iso == last) => {
            date_hour(iso)
        }
        _ => hour(iso),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn figures_read_as_on_the_web() {
        let all = [999., 1_250., 12_540., 125_400., 999_999., 3_000_000.].map(tokens);
        assert_eq!(all, ["999", "1.25K", "12.5K", "125K", "1M", "3M"]);
        assert_eq!([1234.5, 0., -2.].map(usd), ["$1,234.50", "$0.00", "-$2.00"]);
        let shares = [0., 0.0004, 0.123, 0.9996, 1.].map(percent);
        assert_eq!(shares, ["0.0%", "<0.1%", "12.3%", ">99.9%", "100.0%"]);
    }
}
