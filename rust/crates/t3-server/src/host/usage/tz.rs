//! IANA time zones read from the system zoneinfo, for `Intl.DateTimeFormat("en-CA", { timeZone })`
//! day formatting. An unknown zone falls back to UTC, as the Node formatter does.

use std::fs;

const ZONEINFO_DIRS: [&str; 3] = [
    "/usr/share/zoneinfo",
    "/usr/lib/zoneinfo",
    "/usr/share/lib/zoneinfo",
];

#[derive(Clone, Copy, Debug)]
struct LocalType {
    offset: i32,
}

#[derive(Clone, Copy, Debug)]
enum RuleDay {
    /// `Mm.w.d`: month, week (5 is last), weekday (0 is Sunday).
    Month(u32, u32, u32),
    /// `Jn`: 1..=365 ignoring February 29.
    Julian(u32),
    /// `n`: 0..=365 counting February 29.
    Zero(u32),
}

#[derive(Clone, Copy, Debug)]
struct Rule {
    day: RuleDay,
    seconds: i64,
}

#[derive(Clone, Debug)]
struct Posix {
    std_offset: i32,
    dst: Option<(i32, Rule, Rule)>,
}

#[derive(Clone, Debug)]
pub struct Zone {
    transitions: Vec<i64>,
    indices: Vec<u8>,
    types: Vec<LocalType>,
    footer: Option<Posix>,
}

impl Zone {
    pub fn utc() -> Self {
        Self {
            transitions: Vec::new(),
            indices: Vec::new(),
            types: vec![LocalType { offset: 0 }],
            footer: None,
        }
    }

    /// The zone, or UTC when it is unknown or unreadable.
    pub fn load(name: &str) -> Self {
        Self::try_load(name).unwrap_or_else(Self::utc)
    }

    fn try_load(name: &str) -> Option<Self> {
        if name.is_empty()
            || name.starts_with('/')
            || name.split('/').any(|part| part == ".." || part == ".")
            || name.contains('\0')
        {
            return None;
        }
        for dir in ZONEINFO_DIRS {
            if let Ok(bytes) = fs::read(format!("{dir}/{name}")) {
                return Self::parse(&bytes);
            }
        }
        if name.eq_ignore_ascii_case("utc") || name.eq_ignore_ascii_case("gmt") {
            return Some(Self::utc());
        }
        None
    }

    fn parse(bytes: &[u8]) -> Option<Self> {
        let header = |at: usize| -> Option<[usize; 6]> {
            if bytes.get(at..at + 4)? != b"TZif" {
                return None;
            }
            let mut counts = [0usize; 6];
            for (index, count) in counts.iter_mut().enumerate() {
                let start = at + 20 + index * 4;
                *count = u32::from_be_bytes(bytes.get(start..start + 4)?.try_into().ok()?) as usize;
            }
            Some(counts)
        };
        let version = *bytes.get(4)?;
        let [isut, isstd, leap, timecnt, typecnt, charcnt] = header(0)?;
        let v1_len = timecnt * 5 + typecnt * 6 + charcnt + leap * 8 + isstd + isut;
        let (base, time_size, counts) = if version >= b'2' {
            let second = 44 + v1_len;
            (second + 44, 8usize, header(second)?)
        } else {
            (44, 4usize, [isut, isstd, leap, timecnt, typecnt, charcnt])
        };
        let [isut, isstd, leap, timecnt, typecnt, charcnt] = counts;
        let mut at = base;
        let mut transitions = Vec::with_capacity(timecnt);
        for _ in 0..timecnt {
            let raw = bytes.get(at..at + time_size)?;
            transitions.push(if time_size == 8 {
                i64::from_be_bytes(raw.try_into().ok()?)
            } else {
                i64::from(i32::from_be_bytes(raw.try_into().ok()?))
            });
            at += time_size;
        }
        let indices = bytes.get(at..at + timecnt)?.to_vec();
        at += timecnt;
        let mut types = Vec::with_capacity(typecnt);
        for _ in 0..typecnt {
            let raw = bytes.get(at..at + 6)?;
            types.push(LocalType {
                offset: i32::from_be_bytes(raw[0..4].try_into().ok()?),
            });
            at += 6;
        }
        at += charcnt + leap * (time_size + 4) + isstd + isut;
        let footer = if version >= b'2' {
            let tail = bytes.get(at..)?;
            let text = std::str::from_utf8(tail).ok()?.trim_matches('\n');
            if text.is_empty() {
                None
            } else {
                parse_posix(text)
            }
        } else {
            None
        };
        if types.is_empty() {
            return None;
        }
        Some(Self {
            transitions,
            indices,
            types,
            footer,
        })
    }

    pub fn offset_at(&self, seconds: i64) -> i64 {
        let past_last = self.transitions.last().is_none_or(|last| seconds >= *last);
        if past_last && let Some(footer) = &self.footer {
            return i64::from(footer.offset_at(seconds));
        }
        let index = self.transitions.partition_point(|at| *at <= seconds);
        let kind = if index == 0 {
            0
        } else {
            usize::from(self.indices[index - 1])
        };
        i64::from(self.types.get(kind).map_or(0, |kind| kind.offset))
    }

    /// `YYYY-MM-DD` of epoch milliseconds in this zone.
    pub fn day(&self, timestamp_ms: i64) -> String {
        let seconds = timestamp_ms.div_euclid(1000);
        let local = seconds + self.offset_at(seconds);
        let (year, month, day) = civil_from_days(local.div_euclid(86_400));
        format!("{year:04}-{month:02}-{day:02}")
    }
}

impl Posix {
    fn offset_at(&self, seconds: i64) -> i32 {
        let Some((dst_offset, start, end)) = self.dst else {
            return self.std_offset;
        };
        let year = civil_from_days((seconds + i64::from(self.std_offset)).div_euclid(86_400)).0;
        let start_at = rule_instant(year, start) - i64::from(self.std_offset);
        let end_at = rule_instant(year, end) - i64::from(dst_offset);
        let in_dst = if start_at < end_at {
            seconds >= start_at && seconds < end_at
        } else {
            !(seconds >= end_at && seconds < start_at)
        };
        if in_dst { dst_offset } else { self.std_offset }
    }
}

fn is_leap(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn rule_instant(year: i64, rule: Rule) -> i64 {
    let days_before_year = days_from_civil(year, 1, 1);
    let day_of_year = match rule.day {
        RuleDay::Zero(n) => i64::from(n),
        RuleDay::Julian(n) => i64::from(n) - 1 + i64::from(is_leap(year) && n >= 60),
        RuleDay::Month(month, week, weekday) => {
            let first = days_from_civil(year, i64::from(month), 1);
            let first_weekday = (first + 4).rem_euclid(7);
            let mut day = 1 + (i64::from(weekday) - first_weekday).rem_euclid(7);
            day += i64::from(week - 1) * 7;
            let length = month_length(year, month);
            while day > length {
                day -= 7;
            }
            first - days_before_year + day - 1
        }
    };
    (days_before_year + day_of_year) * 86_400 + rule.seconds
}

fn month_length(year: i64, month: u32) -> i64 {
    match month {
        2 => 28 + i64::from(is_leap(year)),
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn parse_posix(text: &str) -> Option<Posix> {
    let mut rest = text;
    skip_name(&mut rest)?;
    let std = parse_offset(&mut rest)?;
    if rest.is_empty() {
        return Some(Posix {
            std_offset: -std,
            dst: None,
        });
    }
    skip_name(&mut rest)?;
    let dst = if rest.starts_with(',') || rest.is_empty() {
        std - 3600
    } else {
        parse_offset(&mut rest)?
    };
    let mut rules = rest.strip_prefix(',')?.split(',');
    let start = parse_rule(rules.next()?)?;
    let end = parse_rule(rules.next()?)?;
    Some(Posix {
        std_offset: -std,
        dst: Some((-dst, start, end)),
    })
}

fn skip_name(rest: &mut &str) -> Option<()> {
    if let Some(stripped) = rest.strip_prefix('<') {
        let end = stripped.find('>')?;
        *rest = &stripped[end + 1..];
    } else {
        let end = rest
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(rest.len());
        if end < 3 {
            return None;
        }
        *rest = &rest[end..];
    }
    Some(())
}

fn parse_offset(rest: &mut &str) -> Option<i32> {
    let (sign, body) = match rest.as_bytes().first()? {
        b'-' => (-1, &rest[1..]),
        b'+' => (1, &rest[1..]),
        _ => (1, *rest),
    };
    let end = body
        .find(|c: char| !(c.is_ascii_digit() || c == ':'))
        .unwrap_or(body.len());
    let mut total = 0i32;
    for (index, part) in body[..end].split(':').enumerate() {
        let value: i32 = part.parse().ok()?;
        total += value * [3600, 60, 1].get(index).copied()?;
    }
    *rest = &body[end..];
    Some(sign * total)
}

fn parse_rule(text: &str) -> Option<Rule> {
    let (day, time) = text
        .split_once('/')
        .map_or((text, None), |(d, t)| (d, Some(t)));
    let day = if let Some(spec) = day.strip_prefix('M') {
        let mut parts = spec.split('.');
        RuleDay::Month(
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
        )
    } else if let Some(spec) = day.strip_prefix('J') {
        RuleDay::Julian(spec.parse().ok()?)
    } else {
        RuleDay::Zero(day.parse().ok()?)
    };
    let seconds = match time {
        Some(time) => {
            let mut rest = time;
            i64::from(parse_offset(&mut rest)?)
        }
        None => 7200,
    };
    Some(Rule { day, seconds })
}

pub fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let shifted = (month + 9) % 12;
    let day_of_year = (153 * shifted + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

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
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AUG_7_2026_0405Z: i64 = 1_786_075_513_944;

    #[test]
    fn utc_days_cross_midnight() {
        let zone = Zone::utc();
        assert_eq!(zone.day(AUG_7_2026_0405Z), "2026-08-07");
        assert_eq!(zone.day(0), "1970-01-01");
        assert_eq!(zone.day(-1), "1969-12-31");
    }

    #[test]
    fn named_zones_follow_their_rules() {
        let new_york = Zone::load("America/New_York");
        assert_eq!(new_york.day(AUG_7_2026_0405Z), "2026-08-07");
        assert_eq!(new_york.offset_at(AUG_7_2026_0405Z / 1000), -4 * 3600);
        assert_eq!(new_york.offset_at(1_800_000_000), -5 * 3600);
        let tokyo = Zone::load("Asia/Tokyo");
        assert_eq!(tokyo.day(AUG_7_2026_0405Z), "2026-08-07");
        assert_eq!(tokyo.day(AUG_7_2026_0405Z - 14 * 3_600_000), "2026-08-06");
        assert_eq!(Zone::load("Not/AZone").offset_at(0), 0);
    }

    #[test]
    fn footer_rules_apply_past_the_last_transition() {
        let zone = parse_posix("EST5EDT,M3.2.0,M11.1.0").expect("rule");
        // 2090-07-01 is in daylight time, 2090-01-15 is not.
        assert_eq!(zone.offset_at(3_802_593_600), -4 * 3600);
        assert_eq!(zone.offset_at(3_788_121_600), -5 * 3600);
        let south = parse_posix("<+10>-10<+11>-11,M10.1.0,M4.1.0/3").expect("rule");
        assert_eq!(south.offset_at(3_788_121_600), 11 * 3600);
    }
}
