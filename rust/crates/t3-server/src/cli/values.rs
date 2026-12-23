//! The values of flags and arguments: their types, and the words of what a value should have been.

use std::sync::LazyLock;

use regex::Regex;

use super::spec::{Check, Param, Type};

/// One accepted value.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Text(String),
    Int(i64),
    Flag(bool),
}

const TRUE: [&str; 5] = ["true", "yes", "on", "1", "y"];
const FALSE: [&str; 5] = ["false", "no", "off", "0", "n"];

pub fn is_boolean_literal(text: &str) -> bool {
    TRUE.contains(&text) || FALSE.contains(&text)
}

/// The names of a choice as a refusal lists them.
fn quoted(values: &[impl AsRef<str>]) -> String {
    let quoted: Vec<String> = values
        .iter()
        .map(|value| serde_json::Value::from(value.as_ref()).to_string())
        .collect();
    quoted.join(" | ")
}

/// `Schema.Int` read from a string, or what it should have been.
pub fn integer(text: &str) -> Result<i64, &'static str> {
    static FINITE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[+-]?(?:\d+(?:\.\d+)?|\.\d+)(?:[Ee][+-]?\d+)?$").expect("number pattern")
    });
    if !FINITE.is_match(text) {
        return Err("Expected a string representing a finite number");
    }
    let number: f64 = text
        .parse()
        .map_err(|_| "Expected a string representing a finite number")?;
    if number.fract() != 0.0 || number.abs() > 9_007_199_254_740_991.0 {
        return Err("Expected an integer");
    }
    Ok(number as i64)
}

/// `DurationFromString`, in milliseconds: `5m`, `1h`, `30d`, or `15 minutes`.
pub fn duration_ms(text: &str) -> Option<i64> {
    static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:(?<short>\d+)(?<unit>(?i:ms|s|m|h|d|w))|(?<long>-?\d+(?:\.\d+)?)\s+(?<name>nanos?|micros?|millis?|seconds?|minutes?|hours?|days?|weeks?))$")
            .expect("duration pattern")
    });
    let text = text.trim();
    if text == "Infinity" {
        return Some(i64::MAX);
    }
    let found = PATTERN.captures(text)?;
    let group = |name: &str| found.name(name).map(|found| found.as_str());
    let (amount, unit) = match (group("short"), group("long")) {
        (Some(amount), _) => (amount, group("unit")?.to_ascii_lowercase()),
        (_, amount) => (amount?, group("name")?.trim_end_matches('s').to_owned()),
    };
    let factor = match unit.as_str() {
        "nano" => 1e-6,
        "micro" => 1e-3,
        "ms" | "milli" => 1.0,
        "s" | "second" => 1e3,
        "m" | "minute" => 6e4,
        "h" | "hour" => 3.6e6,
        "d" | "day" => 8.64e7,
        "w" | "week" => 6.048e8,
        _ => return None,
    };
    let amount: f64 = amount.parse().ok()?;
    // A negative duration is none.
    Some((amount * factor).max(0.0) as i64)
}

fn failed(expected: &str) -> String {
    format!("Schema validation failed: {expected}")
}

/// Reads `text` as `param` wants it, or says what was expected.
pub fn read(param: &Param, text: &str) -> Result<Value, String> {
    let value = match param.kind_of_value {
        Type::String => Value::Text(text.to_owned()),
        Type::Int => Value::Int(integer(text)?),
        Type::Boolean if TRUE.contains(&text) => Value::Flag(true),
        Type::Boolean if FALSE.contains(&text) => Value::Flag(false),
        Type::Boolean => {
            let literals: Vec<&str> = TRUE.iter().chain(&FALSE).copied().collect();
            return Err(format!("Expected {}", quoted(&literals)));
        }
        Type::Choice if param.values.iter().any(|value| value == text) => {
            Value::Text(text.to_owned())
        }
        Type::Choice => return Err(quoted(&param.values)),
    };
    let Some(check) = param.check else {
        return Ok(value);
    };
    let between = |low: i64, high: i64| match value {
        Value::Int(number) if (low..=high).contains(&number) => Ok(value.clone()),
        _ if high == i64::MAX => Err(failed(&format!(
            "Expected a value greater than or equal to {low}"
        ))),
        _ => Err(failed(&format!(
            "Expected a value between {low} and {high}"
        ))),
    };
    match check {
        Check::Port => between(1, 65_535),
        Check::NonNegative => between(0, i64::MAX),
        Check::Positive => between(1, i64::MAX),
        Check::UpTo500 => between(1, 500),
        Check::NonBlank if text.trim().is_empty() => Err(failed("Expected a non-blank string")),
        Check::NonBlank => Ok(Value::Text(text.trim().to_owned())),
        Check::Duration => duration_ms(text)
            .map(Value::Int)
            .ok_or_else(|| failed("Invalid duration. Use values like 5m, 1h, 30d, or 15 minutes.")),
        Check::Url | Check::HttpUrl => {
            let url = url::Url::parse(text).map_err(|_| failed("Expected a valid URL string"))?;
            if check == Check::HttpUrl && !matches!(url.scheme(), "http" | "https") {
                return Err(failed("Expected an http:// or https:// URL"));
            }
            Ok(Value::Text(url.to_string()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_read_as_effect_reads_them() {
        let read: Vec<_> = [
            "5m",
            "2W",
            "15 minutes",
            "1.5 hours",
            " 1 day ",
            "5x",
            "5",
            "5 m",
            "",
        ]
        .map(duration_ms)
        .to_vec();
        assert_eq!(
            read,
            [
                Some(300_000),
                Some(1_209_600_000),
                Some(900_000),
                Some(5_400_000),
                Some(86_400_000),
                None,
                None,
                None,
                None
            ]
        );
    }
}
