//! Closed grammars for the spans the model tags. A span no grammar knows stays as it was heard,
//! and so does a number beyond `u128`; a formatter never adds a word.

use std::sync::LazyLock;

use regex::Regex;

use super::atoms::DASHES;
use super::code::code;
use super::text::{trim, trim_end, trim_start};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Number,
    Email,
    Url,
    Code,
    Unit,
}

const ONES: [&str; 20] = [
    "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten",
    "eleven", "twelve", "thirteen", "fourteen", "fifteen", "sixteen", "seventeen", "eighteen",
    "nineteen",
];
const TENS: [&str; 8] = [
    "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
];
const ORDINALS: [(&str, u128, &str); 27] = [
    ("first", 1, "st"),
    ("second", 2, "nd"),
    ("third", 3, "rd"),
    ("fourth", 4, "th"),
    ("fifth", 5, "th"),
    ("sixth", 6, "th"),
    ("seventh", 7, "th"),
    ("eighth", 8, "th"),
    ("ninth", 9, "th"),
    ("tenth", 10, "th"),
    ("eleventh", 11, "th"),
    ("twelfth", 12, "th"),
    ("thirteenth", 13, "th"),
    ("fourteenth", 14, "th"),
    ("fifteenth", 15, "th"),
    ("sixteenth", 16, "th"),
    ("seventeenth", 17, "th"),
    ("eighteenth", 18, "th"),
    ("nineteenth", 19, "th"),
    ("twentieth", 20, "th"),
    ("thirtieth", 30, "th"),
    ("fortieth", 40, "th"),
    ("fiftieth", 50, "th"),
    ("sixtieth", 60, "th"),
    ("seventieth", 70, "th"),
    ("eightieth", 80, "th"),
    ("ninetieth", 90, "th"),
];
const CURRENCIES: &[(&str, &str)] = &[
    ("dollar", "$"),
    ("dollars", "$"),
    ("buck", "$"),
    ("bucks", "$"),
    ("euro", "€"),
    ("euros", "€"),
    ("pound", "£"),
    ("pounds", "£"),
];
const UNITS: &[(&str, &str)] = &[
    ("millisecond", "millisecond"),
    ("milliseconds", "milliseconds"),
    ("ms", "ms"),
    ("second", "second"),
    ("seconds", "seconds"),
    ("sec", "s"),
    ("secs", "s"),
    ("minute", "minute"),
    ("minutes", "minutes"),
    ("min", "min"),
    ("mins", "min"),
    ("hour", "hour"),
    ("hours", "hours"),
    ("hr", "hr"),
    ("hrs", "hrs"),
    ("kilogram", "kg"),
    ("kilograms", "kg"),
    ("kilo", "kg"),
    ("kilos", "kg"),
    ("gram", "g"),
    ("grams", "g"),
    ("milligram", "milligram"),
    ("milligrams", "milligrams"),
    ("pound", "lb"),
    ("pounds", "lb"),
    ("ounce", "oz"),
    ("ounces", "oz"),
    ("kilometer", "km"),
    ("kilometers", "km"),
    ("kilometre", "km"),
    ("kilometres", "km"),
    ("meter", "m"),
    ("meters", "m"),
    ("metre", "m"),
    ("metres", "m"),
    ("centimeter", "cm"),
    ("centimeters", "cm"),
    ("millimeter", "mm"),
    ("millimeters", "mm"),
    ("mile", "mi"),
    ("miles", "mi"),
    ("foot", "ft"),
    ("feet", "ft"),
    ("inch", "in"),
    ("inches", "in"),
    ("byte", "B"),
    ("bytes", "B"),
    ("kilobyte", "KB"),
    ("kilobytes", "KB"),
    ("megabyte", "MB"),
    ("megabytes", "MB"),
    ("meg", "MB"),
    ("megs", "MB"),
    ("gigabyte", "GB"),
    ("gigabytes", "GB"),
    ("gig", "GB"),
    ("gigs", "GB"),
    ("terabyte", "TB"),
    ("terabytes", "TB"),
    ("hertz", "Hz"),
    ("kilohertz", "kHz"),
    ("megahertz", "MHz"),
    ("gigahertz", "GHz"),
    ("watt", "W"),
    ("watts", "W"),
    ("kilowatt", "kW"),
    ("kilowatts", "kW"),
    ("volt", "V"),
    ("volts", "V"),
    ("amp", "A"),
    ("amps", "A"),
    ("pixel", "px"),
    ("pixels", "px"),
    ("mph", "mph"),
];
const SYMBOLS: &[(&str, &str)] = &[
    ("at", "@"),
    ("dot", "."),
    ("period", "."),
    ("point", "."),
    ("slash", "/"),
    ("backslash", "\\"),
    ("colon", ":"),
    ("dash", "-"),
    ("hyphen", "-"),
    ("minus", "-"),
    ("underscore", "_"),
    ("plus", "+"),
    ("hash", "#"),
    ("pound", "#"),
    ("question", "?"),
    ("equals", "="),
    ("ampersand", "&"),
    ("tilde", "~"),
];
const WEB_TLDS: &[&str] = &[
    "com",
    "org",
    "net",
    "io",
    "dev",
    "ai",
    "co",
    "app",
    "edu",
    "gov",
    "ly",
    "gg",
    "xyz",
    "me",
    "uk",
    "ca",
    "de",
    "fr",
    "jp",
    "sh",
    "so",
    "to",
];

const INTEGER: &str = r"(?:\p{Nd}{1,3}(?:,\p{Nd}{3})+|\p{Nd}+)";
static IS_INTEGER: LazyLock<Regex> = LazyLock::new(|| expression(&format!("^{INTEGER}$")));
static IS_DECIMAL: LazyLock<Regex> =
    LazyLock::new(|| expression(&format!(r"^{INTEGER}\.\p{{Nd}}+$")));
static IS_WRITTEN: LazyLock<Regex> = LazyLock::new(|| {
    expression(
        r"^(?:[$€£]?\p{Nd}[\p{Nd},]*(?:\.\p{Nd}+)?(?:%|k|st|nd|rd|th)?|\p{Nd}{1,2}:\p{Nd}{2}(?:am|pm)?)$",
    )
});
static DIGITS: LazyLock<Regex> = LazyLock::new(|| expression(r"^\p{Nd}+$"));
static HOST_TLD: LazyLock<Regex> = LazyLock::new(|| expression(r"[a-z0-9]\.([a-z]{2,})$"));

fn expression(source: &str) -> Regex {
    Regex::new(source).expect("a valid expression")
}

fn is_digit(word: &str) -> bool {
    word.chars().count() == 1 && DIGITS.is_match(word)
}

fn lookup(table: &[(&str, &'static str)], word: &str) -> Option<&'static str> {
    table
        .iter()
        .find(|(name, _)| *name == word)
        .map(|(_, value)| *value)
}

pub(crate) fn code_mark(text: &str) -> bool {
    super::text::contains_any(text, r"_/-.:@#=~+&\")
}

pub(crate) fn identifier(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_lowercase())
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// A word without quotes, brackets and the punctuation after it.
pub(crate) fn bare(token: &str) -> &str {
    trim_end(trim(token, "\"'()[]{}“”‘’`"), ",.?!;:")
}

/// A word as the grammars read it: [`bare`] in lower case.
pub(crate) fn norm(token: &str) -> String {
    bare(token).to_lowercase()
}

fn norms(tokens: &[&str]) -> Vec<String> {
    tokens
        .iter()
        .map(|token| norm(token))
        .filter(|word| !word.is_empty())
        .collect()
}

pub(crate) fn is_amount_word(word: &str) -> bool {
    lookup(UNITS, word).is_some() || lookup(CURRENCIES, word).is_some()
}

fn ones(word: &str) -> Option<u128> {
    if word == "oh" {
        return Some(0);
    }
    ONES.iter()
        .position(|name| *name == word)
        .map(|at| at as u128)
}

fn tens(word: &str) -> Option<u128> {
    TENS.iter()
        .position(|name| *name == word)
        .map(|at| (at as u128 + 2) * 10)
}

fn scale(word: &str) -> Option<u128> {
    match word {
        "thousand" => Some(1_000),
        "million" => Some(1_000_000),
        "billion" => Some(1_000_000_000),
        _ => None,
    }
}

fn digit_word(word: &str) -> Option<u128> {
    ones(word).filter(|value| *value < 10)
}

fn parse_integer(text: &str) -> Option<u128> {
    let digits = text.replace(',', "");
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

fn grouped(value: u128) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn money(value: u128) -> String {
    if value >= 1000 {
        grouped(value)
    } else {
        value.to_string()
    }
}

fn is_digit_string(words: &[String]) -> bool {
    words.len() >= 2
        && words
            .iter()
            .all(|word| digit_word(word).is_some() || is_digit(word))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Last {
    One,
    Teen,
    Ten,
    Hundred,
    Scale,
    Digits,
}

/// English cardinals; single digits spoken one after another are a digit string instead.
fn int_words(words: &[String]) -> Option<u128> {
    if let [word] = words
        && IS_INTEGER.is_match(word)
    {
        return parse_integer(word);
    }
    if is_digit_string(words) || words.last()? == "and" {
        return None;
    }
    let mut total = 0_u128;
    let mut current = 0_u128;
    let mut last = None;
    for word in words {
        if word == "and" {
            if !matches!(last, Some(Last::Hundred | Last::Scale)) {
                return None;
            }
            continue;
        }
        if DIGITS.is_match(word) {
            if last.is_some() {
                return None;
            }
            current = parse_integer(word)?;
            last = Some(Last::Digits);
        } else if let Some(one) = ones(word) {
            if word == "oh"
                || matches!(last, Some(Last::One | Last::Teen | Last::Digits))
                || (last == Some(Last::Ten) && one >= 10)
            {
                return None;
            }
            current = current.checked_add(one)?;
            last = Some(if one >= 10 { Last::Teen } else { Last::One });
        } else if let Some(ten) = tens(word) {
            if matches!(
                last,
                Some(Last::One | Last::Teen | Last::Ten | Last::Digits)
            ) {
                return None;
            }
            current = current.checked_add(ten)?;
            last = Some(Last::Ten);
        } else if word == "hundred" {
            current = match last {
                Some(Last::Hundred) => return None,
                None | Some(Last::Scale) => 100,
                _ if (1..100).contains(&current) => current * 100,
                _ => return None,
            };
            last = Some(Last::Hundred);
        } else {
            let scale = scale(word)?;
            if last == Some(Last::Scale) || (current == 0 && last.is_some()) {
                return None;
            }
            let count = if last.is_none() { 1 } else { current };
            total = total.checked_add(count.checked_mul(scale)?)?;
            current = 0;
            last = Some(Last::Scale);
        }
    }
    last?;
    total.checked_add(current)
}

struct Parsed {
    whole: Option<u128>,
    written: String,
}

fn number_value(words: &[String]) -> Option<Parsed> {
    if let [word] = words
        && IS_DECIMAL.is_match(word)
    {
        return Some(Parsed {
            whole: None,
            written: word.replace(',', ""),
        });
    }
    if let Some(point) = words.iter().position(|word| word == "point") {
        let right = &words[point + 1..];
        if right.is_empty() {
            return None;
        }
        let left = if point == 0 {
            0
        } else {
            int_words(&words[..point])?
        };
        let mut written = format!("{left}.");
        for word in right {
            match digit_word(word) {
                Some(digit) => written.push_str(&digit.to_string()),
                None if DIGITS.is_match(word) => written.push_str(word),
                None => return None,
            }
        }
        return Some(Parsed {
            whole: None,
            written,
        });
    }
    let value = int_words(words)?;
    Some(Parsed {
        whole: Some(value),
        written: value.to_string(),
    })
}

fn amount(symbol: &str, parsed: &Parsed) -> String {
    match parsed.whole {
        None => format!("{symbol}{}", parsed.written),
        Some(whole) => format!("{symbol}{}", money(whole)),
    }
}

/// A number with nothing known around it.
pub(crate) fn number(tokens: &[&str]) -> Option<String> {
    number_in_context(tokens, None, None)
}

fn dollars_and_cents(words: &[String]) -> Option<String> {
    let at = words
        .iter()
        .position(|word| lookup(CURRENCIES, word).is_some())
        .filter(|at| *at > 0)?;
    let symbol = lookup(CURRENCIES, &words[at])?;
    let mut cents = words.get(at + 1..words.len() - 1)?;
    if let [and, rest @ ..] = cents
        && and == "and"
    {
        cents = rest;
    }
    let whole = int_words(&words[..at])?;
    let cents = int_words(cents).filter(|cents| *cents < 100)?;
    Some(format!("{symbol}{}.{cents:02}", money(whole)))
}

fn number_in_context(
    tokens: &[&str],
    previous: Option<&str>,
    next: Option<&str>,
) -> Option<String> {
    let words = norms(tokens);
    let count = words.len();
    let next_word = next.map(norm);
    let last = words.last()?.as_str();
    if matches!(
        next_word.as_deref(),
        Some("hundred" | "thousand" | "million" | "billion" | "trillion")
    ) {
        return None;
    }
    if count == 1 && IS_WRITTEN.is_match(last) {
        return Some(tokens[0].into());
    }
    let before = &words[..count - 1];
    if count >= 4
        && matches!(last, "cent" | "cents")
        && let Some(written) = dollars_and_cents(&words)
    {
        return Some(written);
    }
    if count >= 2
        && let Some(symbol) = lookup(CURRENCIES, last)
        && let Some(parsed) = number_value(before)
    {
        return Some(amount(symbol, &parsed));
    }
    if count >= 2
        && matches!(last, "percent" | "percentage")
        && let Some(parsed) = number_value(before)
    {
        return Some(format!("{}%", parsed.written));
    }
    let led = previous.is_some_and(is_time_lead)
        && !next_word.as_deref().is_some_and(is_amount_word);
    if let Some(clock) = time(&words, led, next) {
        return Some(clock);
    }
    if let Some((_, value, suffix)) = ORDINALS.iter().find(|(name, ..)| *name == last) {
        if count == 1 {
            let pronoun = matches!(next_word.as_deref(), Some("one" | "ones"));
            let duration = last == "second"
                && previous.is_some_and(|word| {
                    matches!(
                        norm(word).as_str(),
                        "a" | "another" | "each" | "every" | "one" | "per" | "split"
                    )
                });
            return (!pronoun && !duration).then(|| format!("{value}{suffix}"));
        }
        if let Some(prefix) = int_words(before) {
            return prefix
                .checked_add(*value)
                .map(|sum| format!("{sum}{suffix}"));
        }
    }
    if count >= 2
        && matches!(last, "k" | "grand")
        && let Some(value) = int_words(before)
    {
        return Some(format!("{value}k"));
    }
    if is_digit_string(&words) {
        return Some(
            words
                .iter()
                .map(|word| digit_word(word).map_or_else(|| word.clone(), |d| d.to_string()))
                .collect(),
        );
    }
    if count >= 3 && words[count - 2] == "oh" {
        let digit = digit_word(last).or_else(|| {
            is_digit(last)
                .then(|| parse_integer(last))
                .flatten()
        });
        if let Some(prefix) = int_words(&words[..count - 2])
            && let Some(digit) = digit
            && (10..=99).contains(&prefix)
        {
            return Some(format!("{prefix}0{digit}"));
        }
    }
    number_value(&words).map(|parsed| parsed.written)
}

/// "two hundred fifty kilometers" is "250 km".
fn unit(tokens: &[&str]) -> Option<String> {
    let words = norms(tokens);
    let count = words.len();
    if count < 2 {
        return None;
    }
    let last = words[count - 1].as_str();
    if count >= 3
        && matches!(words[count - 2].as_str(), "degree" | "degrees")
        && matches!(last, "fahrenheit" | "celsius")
        && let Some(parsed) = number_value(&words[..count - 2])
    {
        let sign = if last == "fahrenheit" { "°F" } else { "°C" };
        return Some(format!("{} {sign}", parsed.written));
    }
    let written = lookup(UNITS, last)?;
    let parsed = number_value(&words[..count - 1])?;
    if matches!(last, "second" | "minute" | "hour" | "milligram")
        && parsed.whole.is_some_and(|whole| whole != 1)
    {
        return None;
    }
    Some(format!("{} {written}", parsed.written))
}

fn symbol_join(words: &[String], cased: &[&str]) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < words.len() {
        let next = words.get(i + 1).map(String::as_str);
        match (words[i].as_str(), next) {
            ("forward", Some("slash")) => {
                out.push('/');
                i += 1;
            }
            ("colon", Some("colon")) => {
                out.push_str("::");
                i += 1;
            }
            (word, _) => out.push_str(lookup(SYMBOLS, word).unwrap_or(cased[i])),
        }
        i += 1;
    }
    out
}

/// "john at foo dot com" is "john@foo.com".
fn email(tokens: &[&str]) -> Option<String> {
    let cased: Vec<_> = tokens
        .iter()
        .map(|token| bare(token))
        .filter(|word| !word.is_empty())
        .collect();
    let words: Vec<_> = cased.iter().map(|word| word.to_lowercase()).collect();
    match words.iter().position(|word| word == "at") {
        Some(at) => {
            let is_symbol = |word: &String| lookup(SYMBOLS, word).is_some();
            if at == 0
                || words[..at]
                    .windows(2)
                    .any(|pair| !is_symbol(&pair[0]) && !is_symbol(&pair[1]))
            {
                return None;
            }
        }
        None if !words.iter().any(|word| word.contains('@')) => return None,
        None => {}
    }
    let joined = symbol_join(&words, &cased);
    let (local, domain) = joined.split_once('@')?;
    if local.is_empty() || domain.contains('@') {
        return None;
    }
    let (_, tld) = domain.rsplit_once('.')?;
    (tld.chars().count() >= 2 && tld.chars().all(char::is_alphabetic))
        .then(|| format!("{local}@{}", domain.to_lowercase()))
}

/// "foo dot com slash docs" is "foo.com/docs".
fn url(tokens: &[&str]) -> Option<String> {
    let cased: Vec<_> = tokens
        .iter()
        .map(|token| bare(token))
        .filter(|word| !word.is_empty())
        .collect();
    let words: Vec<_> = cased.iter().map(|word| word.to_lowercase()).collect();
    let lower: Vec<_> = words.iter().map(String::as_str).collect();
    let joined = symbol_join(&words, &lower);
    let scheme = ["http://", "https://", "www."]
        .iter()
        .any(|prefix| joined.starts_with(prefix));
    let host = joined.split('/').next().unwrap_or_default();
    let known = HOST_TLD
        .captures(host)
        .is_some_and(|found| WEB_TLDS.contains(&&found[1]));
    if !scheme && !(known && (joined.contains('/') || lower.contains(&"dot"))) {
        return None;
    }
    // Hosts have no case; paths, queries and fragments keep what was dictated.
    let cased = symbol_join(&words, &cased);
    let start = ["http://", "https://"]
        .iter()
        .find(|prefix| {
            cased
                .get(..prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        })
        .map_or(0, |prefix| prefix.len());
    let end = cased[start..]
        .find(['/', '?', '#'])
        .map_or(cased.len(), |at| start + at);
    Some(cased[..end].to_lowercase() + &cased[end..])
}

const CLOCK_EDGE: &str = "\"'()[]}”’";

pub(crate) fn ends_sentence(word: &str) -> bool {
    trim_end(word, CLOCK_EDGE).ends_with(['.', '?', '!'])
}

pub(crate) const TIME_LEADS: &[&str] = &[
    "at", "by", "around", "until", "till", "til", "before", "after", "from", "between",
];
pub(crate) const MERIDIEMS: &[&str] = &["am", "pm", "a.m", "p.m", "a.m.", "p.m."];

/// A preposition of time, without punctuation, before a spoken clock time.
fn is_time_lead(previous: &str) -> bool {
    !previous.is_empty()
        && !ends_sentence(previous)
        && !trim_end(previous, CLOCK_EDGE).ends_with([',', ';', ':'])
        && TIME_LEADS.contains(&norm(previous).as_str())
}

pub(crate) fn is_clock_zone(word: &str, next: Option<&str>) -> bool {
    matches!(word, "hours" | "utc" | "gmt" | "est" | "pst" | "cet")
        || (word == "local" && next.is_some_and(|next| norm(next) == "time"))
}

fn is_time_follower(next: &str) -> bool {
    let word = norm(next);
    MERIDIEMS.contains(&word.as_str()) || word == "o'clock" || is_clock_zone(&word, None)
}

fn hour(word: &String) -> Option<u128> {
    int_words(std::slice::from_ref(word)).filter(|value| (1..=12).contains(value))
}

/// `HH:MM`, or `H am`, when something marks the words as a clock time.
fn time(words: &[String], led: bool, next: Option<&str>) -> Option<String> {
    if words.len() < 2 {
        return None;
    }
    let mut core = words;
    let mut meridiem = String::new();
    match core {
        [rest @ .., tail] if matches!(tail.as_str(), "am" | "pm" | "a.m" | "p.m") => {
            meridiem = tail.replace('.', "");
            core = rest;
        }
        [rest @ .., half, m] if !rest.is_empty() && matches!(half.as_str(), "a" | "p") && m == "m" => {
            meridiem = format!("{half}m");
            core = rest;
        }
        _ => {}
    }
    let mut anchor = "";
    if let [rest @ .., tail] = core
        && is_clock_zone(tail, next)
    {
        anchor = tail;
        core = rest;
    }
    let zone = if matches!(anchor, "hours" | "local") {
        anchor.to_owned()
    } else {
        anchor.to_uppercase()
    };
    let suffixed = |mut text: String| {
        for part in [&meridiem, &zone] {
            if !part.is_empty() {
                text.push(' ');
                text.push_str(part);
            }
        }
        text
    };
    match core {
        [value, clock] if clock == "o'clock" => {
            return hour(value).map(|hh| suffixed(format!("{hh}:00")));
        }
        [value] if !meridiem.is_empty() => {
            return hour(value).map(|hh| suffixed(hh.to_string()));
        }
        [] | [_] => return None,
        _ => {}
    }
    let anchored =
        !meridiem.is_empty() || !anchor.is_empty() || next.is_some_and(is_time_follower);
    if !anchored && !led {
        return None;
    }
    let (hours, minutes) = if core.len() >= 3
        && core[0] == "twenty"
        && matches!(core[1].as_str(), "one" | "two" | "three")
    {
        core.split_at(2)
    } else {
        core.split_at(1)
    };
    let hh = if meridiem.is_empty() {
        int_words(hours).filter(|value| *value <= 23)
    } else {
        hour(&core[0])
    }?;
    if !anchored && matches!(hh, 19 | 20) {
        return None;
    }
    if let [oh, digit] = minutes
        && oh == "oh"
    {
        if meridiem.is_empty() {
            return None;
        }
        let mm = int_words(std::slice::from_ref(digit)).filter(|mm| (1..=9).contains(mm))?;
        return Some(suffixed(format!("{hh}:{mm:02}")));
    }
    let explicit = matches!(minutes, [word] if word.len() == 2 && word.bytes().all(|b| b.is_ascii_digit()));
    let mm = int_words(minutes).filter(|mm| *mm <= 59 && (explicit || *mm >= 10))?;
    Some(suffixed(format!("{hh}:{mm:02}")))
}

fn format_in_context(
    kind: Kind,
    tokens: &[&str],
    previous: Option<&str>,
    next: Option<&str>,
) -> Option<String> {
    match kind {
        Kind::Number => number_in_context(tokens, previous, next),
        Kind::Unit => unit(tokens),
        Kind::Email => email(tokens),
        Kind::Url => url(tokens),
        Kind::Code => code(tokens),
    }
}

/// Formats a span and keeps the punctuation around it: "(two hundred fifty dollars)," is
/// "($250),". The words beside it keep partial numbers and ordinals in prose as they are.
pub(crate) fn format_with_context(
    kind: Kind,
    tokens: &[&str],
    previous: Option<&str>,
    next: Option<&str>,
) -> Option<String> {
    let mut cores = tokens.to_vec();
    let mut lead = "";
    let mut trail = "";
    if let Some(first) = cores.first_mut() {
        let rest = trim_start(first, &format!("([{{\"'`“‘{DASHES}"));
        if !rest.is_empty() {
            lead = &first[..first.len() - rest.len()];
            *first = rest;
        }
    }
    if let Some(last) = cores.last_mut() {
        let rest = trim_end(last, ",.?!:;)]}”’\"'`");
        if !rest.is_empty() {
            trail = &last[rest.len()..];
            *last = rest;
        }
    }
    let previous = previous.filter(|word| {
        !trim_end(word, "\"'”’)]}").ends_with([',', '.', '?', '!', ';', ':'])
    });
    let next = next.filter(|_| !super::text::contains_any(trail, ",.?!;:"));
    format_in_context(kind, &cores, previous, next)
        .map(|formatted| format!("{lead}{formatted}{trail}"))
}
