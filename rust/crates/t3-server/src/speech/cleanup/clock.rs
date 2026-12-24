//! Clock times in a finished line: "meet at 2.30" is "meet at 2:30", "1830 UTC" is "18:30 UTC"
//! and "from 18 to 20, 30" is "from 18:00 to 20:30". Versions, prices, years and ports stay.

use std::sync::LazyLock;

use regex::Regex;

use super::itn::{
    MERIDIEMS, TIME_LEADS, ends_sentence, is_amount_word, is_clock_zone, norm,
};
use super::safety::ProtectedTerms;
use super::text::{trim_end, whitespace_words};

static CLOCK_DOT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)^([("'\[]*)(\p{Nd}{1,2})\.([0-5]\p{Nd})(am|pm)?([,.?!;:)"'\]]*)$"#)
        .expect("a valid expression")
});
static DOTTED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\p{Nd}+\.\p{Nd}").expect("a valid expression"));
static WITH_MERIDIEM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)[0-9](?:am|pm)(?-u:\b)").expect("a valid expression"));

/// Words before "at" that make a number a price or a measurement: "trading at 2.30".
const AMOUNT_LEADS: &[&str] = &[
    "priced",
    "trading",
    "trades",
    "traded",
    "valued",
    "sold",
    "selling",
    "costs",
    "cost",
    "rated",
    "capped",
    "pegged",
    "peaked",
    "pinned",
    "locked",
    "measured",
    "clocked",
    "benchmarked",
    "stayed",
];
/// Words after a number that make it an amount: "2.30 a share", "2.30 GB".
const AMOUNT_FOLLOWERS: &[&str] = &[
    "percent",
    "percentage",
    "per",
    "times",
    "x",
    "a",
    "an",
    "each",
    "apiece",
    "points",
    "point",
    "gb",
    "mb",
    "kb",
    "tb",
    "ms",
    "ns",
    "us",
    "ghz",
    "mhz",
    "khz",
    "hz",
    "fps",
    "db",
    "px",
    "rem",
    "em",
    "people",
    "words",
    "lines",
    "items",
    "requests",
    "records",
    "users",
    "files",
    "rows",
    "columns",
    "ports",
    "years",
    "dollars",
];
const NON_TIME_LEADS: &[&str] = &["in", "since", "year", "port", "rfc", "iso", "over", "under"];
/// Words before "at" that make a number a version: "pin the package at 2.30".
const VERSION_LEADS: &[&str] = &[
    "version", "versions", "package", "packages", "release", "pin", "bump",
];
const RANGE_WORDS: &[&str] = &["to", "until", "through", "and", "or"];

fn has(set: &[&str], word: &str) -> bool {
    set.contains(&word)
}

fn word<'a>(words: &[&'a str], at: usize) -> &'a str {
    words.get(at).copied().unwrap_or_default()
}

fn before<'a>(words: &[&'a str], at: usize, distance: usize) -> &'a str {
    at.checked_sub(distance).map_or("", |at| words[at])
}

fn amount(word: &str) -> bool {
    is_amount_word(word) || has(AMOUNT_FOLLOWERS, word)
}

/// "3.10 to 3.11" and "2.30 to 3 GB" are ranges of versions and amounts, never clock times.
fn other_range(ahead: &[&str]) -> bool {
    has(RANGE_WORDS, &norm(word(ahead, 0)))
        && (DOTTED.is_match(&norm(word(ahead, 1))) || amount(&norm(word(ahead, 2))))
}

fn clock_time(earlier: &str, lead: &str, text: &str, ahead: &[&str]) -> Option<String> {
    let found = CLOCK_DOT.captures(text)?;
    let group = |at| found.get(at).map_or("", |part| part.as_str());
    let (open, hour, minute, meridiem, trail) =
        (group(1), group(2), group(3), group(4), group(5));
    // Digits of other scripts do not parse.
    if !(1..=23).contains(&hour.parse::<u8>().ok()?) {
        return None;
    }
    let follows = if trail.is_empty() {
        norm(word(ahead, 0))
    } else {
        String::new()
    };
    if amount(&follows) {
        return None;
    }
    let timed = !meridiem.is_empty() || has(MERIDIEMS, &follows) || follows == "o'clock";
    let (earlier, lead) = (norm(earlier), norm(lead));
    if !timed
        && (!has(TIME_LEADS, &lead)
            || has(AMOUNT_LEADS, &earlier)
            || has(VERSION_LEADS, &earlier)
            || (has(RANGE_WORDS, &lead) && DOTTED.is_match(&earlier))
            || (trail.is_empty() && other_range(ahead)))
    {
        return None;
    }
    Some(format!("{open}{hour}:{minute}{meridiem}{trail}"))
}

fn time_anchor(next: &str, following: &str) -> bool {
    let bare = norm(next);
    is_clock_zone(&bare, Some(following))
        || (matches!(bare.as_str(), "your" | "my" | "our") && norm(following) == "time")
}

fn time_context(earlier: &str, lead: &str, ahead: &[&str]) -> bool {
    let (earlier, lead) = (norm(earlier), norm(lead));
    let next = word(ahead, 0);
    !has(NON_TIME_LEADS, &lead)
        && !has(NON_TIME_LEADS, &earlier)
        && !has(AMOUNT_LEADS, &earlier)
        && !has(VERSION_LEADS, &earlier)
        && !amount(&norm(next))
        && (has(TIME_LEADS, &lead) || time_anchor(next, word(ahead, 1)))
}

/// In "10 to 20, 30 to 40", 30 starts another range.
fn split_time_context(earlier: &str, lead: &str, ahead: &[&str]) -> bool {
    let another = has(RANGE_WORDS, &norm(word(ahead, 0)))
        && norm(word(ahead, 1)).starts_with(|c: char| c.is_ascii_digit());
    !another && time_context(earlier, lead, ahead)
}

fn is_digits(text: &str, lengths: std::ops::RangeInclusive<usize>) -> bool {
    lengths.contains(&text.len()) && text.bytes().all(|b| b.is_ascii_digit())
}

fn military_time(text: &str, anchored: bool) -> Option<String> {
    let core = trim_end(text, ",.?!;:");
    if !is_digits(core, 4..=4) {
        return None;
    }
    let (hour, minute) = core.split_at(2);
    let h: u8 = hour.parse().ok()?;
    let m: u8 = minute.parse().ok()?;
    (h <= 23 && m <= 59 && (anchored || !matches!(h, 19 | 20)))
        .then(|| format!("{hour}:{minute}{}", &text[core.len()..]))
}

/// Up to four words after `at`, within its sentence.
fn lookahead<'a, 'b>(words: &'b [&'a str], at: usize) -> &'b [&'a str] {
    let mut end = at;
    while end < at + 4 && end + 1 < words.len() && !ends_sentence(words[end]) {
        end += 1;
    }
    &words[at + 1..=end]
}

fn time_at(words: &[&str], at: usize, terms: &ProtectedTerms) -> Option<String> {
    let text = words[at];
    if !text.contains(|c: char| c.is_ascii_digit()) || terms.contains(text) {
        return None;
    }
    let mut lead = before(words, at, 1);
    let mut earlier = before(words, at, 2);
    if !lead.is_empty() && ends_sentence(lead) {
        lead = "";
        earlier = "";
    }
    let ahead = lookahead(words, at);
    let (next, following) = (word(ahead, 0), word(ahead, 1));
    // A preposition alone also comes before addresses, years, multipliers and versions.
    let anchored = time_anchor(next, following)
        || (has(RANGE_WORDS, &norm(next))
            && is_digits(&norm(following), 4..=4)
            && time_anchor(word(ahead, 2), word(ahead, 3)));
    let meeting = norm(earlier) == "meet" && norm(lead) == "at" && next.is_empty();
    let next = norm(next);
    if !anchored
        && !meeting
        && !has(MERIDIEMS, &next)
        && next != "o'clock"
        && !WITH_MERIDIEM.is_match(text)
    {
        return None;
    }
    time_context(earlier, lead, ahead)
        .then(|| military_time(text, anchored))
        .flatten()
        .or_else(|| clock_time(earlier, lead, text, ahead))
}

/// "18 to 20, 30" at `at`: the start, and the end with its minutes.
fn split_range(words: &[&str], at: usize, terms: &ProtectedTerms) -> Option<(String, String)> {
    let [first, range, second, last] = *words.get(at..at + 4)? else {
        return None;
    };
    let hour = second.strip_suffix(',')?;
    let minute = trim_end(last, ",.?!;:");
    let number = |text: &str| text.parse::<u8>().ok();
    let fits = matches!(range, "to" | "until" | "through")
        && is_digits(first, 1..=2)
        && number(first).is_some_and(|h| h <= 23)
        && is_digits(hour, 1..=2)
        && number(hour).is_some_and(|h| h <= 23)
        && is_digits(minute, 2..=2)
        && number(minute).is_some_and(|m| m <= 55 && m.is_multiple_of(5))
        && !words[at..at + 4].iter().any(|word| terms.contains(word));
    let lead = before(words, at, 1);
    (fits
        && !ends_sentence(lead)
        && split_time_context(before(words, at, 2), lead, lookahead(words, at + 3)))
    .then(|| {
        (
            format!("{first}:00"),
            format!("{hour}:{minute}{}", &last[minute.len()..]),
        )
    })
}

/// Formats clock times and keeps the white space between all other words.
pub(crate) fn format_clock_text(text: &str, terms: &ProtectedTerms) -> String {
    let raw = whitespace_words(text);
    let heard: Vec<_> = raw.iter().map(|(word, _)| *word).collect();
    let mut written: Vec<Option<String>> = (0..heard.len())
        .map(|at| time_at(&heard, at, terms))
        .collect();
    let mut at = 0;
    while at + 3 < heard.len() {
        if let Some((start, end)) = split_range(&heard, at, terms) {
            written[at] = Some(start);
            written[at + 2] = Some(end);
            written[at + 3] = Some(String::new());
            at += 4;
        } else {
            at += 1;
        }
    }
    let mut out = String::new();
    let mut end = 0;
    for ((word, start), written) in raw.iter().zip(&written) {
        if written.as_deref() != Some("") {
            out.push_str(&text[end..*start]);
            out.push_str(written.as_deref().unwrap_or(word));
        }
        end = start + word.len();
    }
    out + &text[end..]
}
